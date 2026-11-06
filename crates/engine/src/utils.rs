use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};

use anyhow::anyhow;
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use get_if_addrs::{IfAddr, get_if_addrs};
use hkdf::Hkdf;
use num_bigint::{BigUint, ToBigInt};
use p256::elliptic_curve::rand_core::OsRng;
use p256::{PublicKey, SecretKey};
use rand::{Rng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use tokio::io::AsyncReadExt;

use crate::CUSTOM_DOWNLOAD;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[allow(dead_code)]
pub enum DeviceType {
    Unknown = 0,
    Phone = 1,
    Tablet = 2,
    Laptop = 3,
}

#[allow(dead_code)]
impl DeviceType {
    pub fn from_raw_value(value: u8) -> Self {
        match value {
            0 => DeviceType::Unknown,
            1 => DeviceType::Phone,
            2 => DeviceType::Tablet,
            3 => DeviceType::Laptop,
            _ => DeviceType::Unknown,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RemoteDeviceInfo {
    pub name: String,
    pub device_type: DeviceType,
}

impl RemoteDeviceInfo {
    pub fn serialize(&self) -> Vec<u8> {
        // 1 byte: Version(3 bits)|Visibility(1 bit)|Device Type(3 bits)|Reserved(1 bit)
        let mut endpoint_info: Vec<u8> = vec![((self.device_type.clone() as u8) << 1) & 0b111];

        // 16 bytes: unknown random bytes
        endpoint_info.extend((0..16).map(|_| rand::rng().random_range(0..=255)));

        // Device name in UTF-8 prefixed with 1-byte length
        let mut name_chars = self.name.as_bytes().to_vec();
        if name_chars.len() > 255 {
            name_chars.truncate(255);
        }
        endpoint_info.push(name_chars.len() as u8);
        endpoint_info.extend(name_chars);

        endpoint_info
    }
}

pub fn gen_mdns_name(endpoint_id: [u8; 4]) -> String {
    let mut name_b = Vec::new();

    let pcp: [u8; 1] = [0x23];
    name_b.extend_from_slice(&pcp);

    name_b.extend_from_slice(&endpoint_id);

    let service_id: [u8; 3] = [0xFC, 0x9F, 0x5E];
    name_b.extend_from_slice(&service_id);

    let unknown_bytes: [u8; 2] = [0x00, 0x00];
    name_b.extend_from_slice(&unknown_bytes);

    URL_SAFE_NO_PAD.encode(&name_b)
}

/// The 16 identity bytes (2-byte salt + 14-byte metadata-key hash) this run
/// presents in every advertisement. Random per run, but the *same* over mDNS
/// and BLE: the phone can't tell that two advertisements with different
/// identity bytes are the same device, and lists it twice.
pub static ENDPOINT_IDENTITY: once_cell::sync::Lazy<[u8; 16]> =
    once_cell::sync::Lazy::new(|| rand::rng().random());

pub fn gen_mdns_endpoint_info(device_type: u8, device_name: &str) -> String {
    let mut record = Vec::new();

    // 1 byte: Version(3 bits)|Visibility(1 bit)|Device Type(3 bits)|Reserved(1 bits)
    // Device types: unknown=0, phone=1, tablet=2, laptop=3
    record.push(device_type << 1);

    record.extend_from_slice(ENDPOINT_IDENTITY.as_slice());

    let device_name = device_name.as_bytes();
    let length = device_name.len() as u8;
    record.push(length);
    record.extend_from_slice(device_name);

    URL_SAFE_NO_PAD.encode(&record)
}

/// Parses the `n` TXT record of a Quick Share mDNS advertisement.
///
/// Layout: `[header][16 bytes salt + encrypted metadata key][name_len][name]`.
/// The name part is optional: Android omits it when the advertisement is
/// "hidden" (header bit 4), which current Samsung/Android 16 phones do even on
/// the "Everyone" receive screen. Upstream required >= 19 bytes and silently
/// dropped those phones, so they could never be sent to. A missing name is
/// returned as `None`; the real name arrives in the handshake.
pub fn parse_mdns_endpoint_info(
    encoded_str: &str,
) -> Result<(DeviceType, Option<String>), anyhow::Error> {
    let decoded_bytes = URL_SAFE_NO_PAD.decode(encoded_str)?;
    if decoded_bytes.len() < 17 {
        return Err(anyhow!("Invalid data length"));
    }

    let device_type = (decoded_bytes[0] >> 1) & 0x7;
    if decoded_bytes.len() == 17 {
        return Ok((DeviceType::from_raw_value(device_type), None));
    }
    let name_length = decoded_bytes[17] as usize;
    if 18 + name_length > decoded_bytes.len() {
        return Err(anyhow!("Invalid name length"));
    }

    let device_name_bytes = &decoded_bytes[18..18 + name_length];
    let device_name = String::from_utf8(device_name_bytes.to_vec())?;

    Ok((DeviceType::from_raw_value(device_type), Some(device_name)))
}

pub async fn stream_read_exact<S: tokio::io::AsyncRead + Unpin>(
    socket: &mut S,
    buf: &mut [u8],
) -> Result<(), anyhow::Error> {
    match socket.read_exact(buf).await {
        Ok(_) => Ok(()),
        Err(e) => Err(e.into()),
    }
}

/// Largest single read `read_raw_frame` issues; bounds the scratch buffer.
const RAW_FRAME_READ_CHUNK: usize = 64 * 1024;

/// Reads one `[u32 BE length][frame]` message and returns the frame,
/// **cancel-safely**.
///
/// The session loops race socket reads against other events in `select!`
/// (the user's consent, an upgrade's TCP accept, a deadline). `read_exact`
/// is not cancel-safe: if it loses the race mid-frame, the bytes it already
/// read are gone and the stream is out of sync for good. Here the partial
/// frame lives in `pending`, which the session owns, and every await is a
/// single `read`, which is cancel-safe. A cancelled call loses nothing and
/// the next call carries on where it stopped.
///
/// It never reads past the end of the frame, so `pending` is empty whenever
/// a frame has been returned and the socket can be swapped safely between
/// frames.
pub async fn read_raw_frame<S: tokio::io::AsyncRead + Unpin>(
    socket: &mut S,
    pending: &mut Vec<u8>,
    max_len: usize,
) -> Result<Vec<u8>, anyhow::Error> {
    loop {
        let want = if pending.len() < 4 {
            4
        } else {
            let len = u32::from_be_bytes([pending[0], pending[1], pending[2], pending[3]]) as usize;
            if len > max_len {
                pending.clear();
                return Err(anyhow!("frame length {len} exceeds {max_len}"));
            }
            if pending.len() == 4 + len {
                let frame = pending.split_off(4);
                pending.clear();
                return Ok(frame);
            }
            pending.reserve(4 + len - pending.len());
            4 + len
        };
        let mut chunk = vec![0u8; (want - pending.len()).min(RAW_FRAME_READ_CHUNK)];
        let n = socket.read(&mut chunk).await?;
        if n == 0 {
            return Err(std::io::Error::from(std::io::ErrorKind::UnexpectedEof).into());
        }
        pending.extend_from_slice(&chunk[..n]);
    }
}

#[cfg(test)]
mod read_raw_frame_tests {
    use super::read_raw_frame;
    use tokio::io::AsyncWriteExt;

    fn framed(body: &[u8]) -> Vec<u8> {
        let mut v = (body.len() as u32).to_be_bytes().to_vec();
        v.extend_from_slice(body);
        v
    }

    #[tokio::test]
    async fn reads_back_to_back_frames_without_over_reading() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        let mut wire = framed(b"hello");
        wire.extend(framed(b""));
        wire.extend(framed(b"world!"));
        a.write_all(&wire).await.unwrap();
        let mut pending = Vec::new();
        assert_eq!(read_raw_frame(&mut b, &mut pending, 64).await.unwrap(), b"hello");
        assert!(pending.is_empty());
        assert_eq!(read_raw_frame(&mut b, &mut pending, 64).await.unwrap(), b"");
        assert_eq!(read_raw_frame(&mut b, &mut pending, 64).await.unwrap(), b"world!");
        assert!(pending.is_empty());
    }

    #[tokio::test]
    async fn survives_cancellation_mid_frame() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        let wire = framed(b"split across a cancellation");
        let mut pending = Vec::new();
        // Header plus half the body, then the read is cancelled waiting for more.
        a.write_all(&wire[..10]).await.unwrap();
        let r = tokio::time::timeout(
            std::time::Duration::from_millis(50),
            read_raw_frame(&mut b, &mut pending, 64),
        )
        .await;
        assert!(r.is_err(), "should still be waiting for the rest");
        assert_eq!(pending, wire[..10]);
        a.write_all(&wire[10..]).await.unwrap();
        assert_eq!(
            read_raw_frame(&mut b, &mut pending, 64).await.unwrap(),
            b"split across a cancellation"
        );
    }

    #[tokio::test]
    async fn rejects_oversized_and_reports_eof() {
        let (mut a, mut b) = tokio::io::duplex(1024);
        a.write_all(&framed(&[0u8; 65])).await.unwrap();
        let mut pending = Vec::new();
        assert!(read_raw_frame(&mut b, &mut pending, 64).await.is_err());
        drop(a);
        let (a2, mut b2) = tokio::io::duplex(16);
        drop(a2);
        let e = read_raw_frame(&mut b2, &mut pending, 64).await.unwrap_err();
        assert_eq!(
            e.downcast_ref::<std::io::Error>().map(|e| e.kind()),
            Some(std::io::ErrorKind::UnexpectedEof)
        );
    }
}

pub fn gen_ecdsa_keypair() -> (SecretKey, PublicKey) {
    let secret_key = SecretKey::random(&mut OsRng);
    let public_key = secret_key.public_key();

    (secret_key, public_key)
}

pub fn encode_point(unsigned: Bytes) -> Result<Vec<u8>, anyhow::Error> {
    let big_int = BigUint::from_bytes_be(&unsigned)
        .to_bigint()
        .ok_or_else(|| anyhow!("Failed to convert to bigint"))?;

    Ok(big_int.to_signed_bytes_be())
}

pub fn hkdf_extract_expand(
    salt: &[u8],
    input: &[u8],
    info: &[u8],
    output_len: usize,
) -> Result<Vec<u8>, anyhow::Error> {
    let hkdf = Hkdf::<Sha256>::new(Some(salt), input);
    let mut okm = vec![0u8; output_len];
    hkdf.expand(info, &mut okm)
        .map_err(|e| anyhow!("HKDF expand failed: {}", e))?;
    Ok(okm)
}

pub fn to_four_digit_string(bytes: &Vec<u8>) -> String {
    let k_hash_modulo = 9973;
    let k_hash_base_multiplier = 31;

    let mut hash = 0;
    let mut multiplier = 1;
    for &byte in bytes {
        let byte = byte as i8 as i32;
        hash = (hash + byte * multiplier) % k_hash_modulo;
        multiplier = (multiplier * k_hash_base_multiplier) % k_hash_modulo;
    }

    format!("{:04}", hash.abs())
}

pub fn gen_random(size: usize) -> Vec<u8> {
    let mut data = vec![0; size];
    rand::rng().fill_bytes(&mut data);

    data
}

/// CPU time (user + system) this process has used so far, all threads.
pub fn process_cpu_time() -> std::time::Duration {
    let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
    // SAFETY: `ru` is a writable rusage.
    if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) } != 0 {
        return std::time::Duration::ZERO;
    }
    let tv = |t: libc::timeval| {
        std::time::Duration::from_secs(t.tv_sec as u64) + std::time::Duration::from_micros(t.tv_usec as u64)
    };
    tv(ru.ru_utime) + tv(ru.ru_stime)
}

/// Throughput and CPU use of the Wi-Fi part of a transfer, logged at the end
/// to tell a CPU-bound transfer (crypto, copies) from a network-bound one.
#[derive(Debug, Clone, Copy)]
pub struct ThroughputMeter {
    start: std::time::Instant,
    cpu: std::time::Duration,
    bytes: u64,
}

impl ThroughputMeter {
    pub fn start(bytes_so_far: u64) -> Self {
        Self { start: std::time::Instant::now(), cpu: process_cpu_time(), bytes: bytes_so_far }
    }

    pub fn report(&self, label: &str, bytes_now: u64) {
        let secs = self.start.elapsed().as_secs_f64();
        let mb = bytes_now.saturating_sub(self.bytes) as f64 / 1e6;
        let cpu = (process_cpu_time() - self.cpu).as_secs_f64();
        if secs > 0.0 {
            info!(
                "{label}: {mb:.1} MB over Wi-Fi in {secs:.2}s = {:.2} MB/s; process CPU {cpu:.2}s ({:.0}% of one core)",
                mb / secs,
                100.0 * cpu / secs
            );
        }
    }
}

/// This machine's hostname (`gethostname(2)`).
pub fn hostname() -> Option<String> {
    let mut buf = [0u8; 256];
    // SAFETY: `buf` is writable for its full length.
    if unsafe { libc::gethostname(buf.as_mut_ptr().cast(), buf.len()) } != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = String::from_utf8_lossy(&buf[..end]).trim().to_string();
    (!name.is_empty()).then_some(name)
}

/// Bytes available to this user on the filesystem holding `path`.
pub fn free_bytes(path: &Path) -> Option<u64> {
    use std::os::unix::ffi::OsStrExt;
    let c = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    // SAFETY: `c` is a valid NUL-terminated path and `st` a writable statvfs.
    if unsafe { libc::statvfs(c.as_ptr(), &mut st) } != 0 {
        return None;
    }
    Some((st.f_bavail as u64).saturating_mul(st.f_frsize as u64))
}

pub fn get_download_dir() -> PathBuf {
    // A poisoned lock still holds the user's choice; use it.
    let custom = CUSTOM_DOWNLOAD.read().unwrap_or_else(|e| e.into_inner()).clone();
    if let Some(dir) = custom {
        return dir;
    }

    if let Some(user_dirs) = directories::UserDirs::new() {
        if let Some(dd) = user_dirs.download_dir() {
            return dd.to_path_buf();
        }

        return user_dirs.home_dir().to_path_buf();
    }

    Path::new("/").to_path_buf()
}

/// First non-loopback IPv4 address of this host (used to advertise our Wi-Fi-LAN
/// endpoint in a bandwidth-upgrade). Prefers private LAN ranges when several exist.
pub fn local_ipv4() -> Option<[u8; 4]> {
    let addrs = get_if_addrs().ok()?;
    let mut fallback: Option<[u8; 4]> = None;
    for ia in addrs {
        if let std::net::IpAddr::V4(v4) = ia.ip() {
            if v4.is_loopback() || v4.is_link_local() {
                continue;
            }
            if v4.is_private() {
                return Some(v4.octets());
            }
            fallback.get_or_insert(v4.octets());
        }
    }
    fallback
}

/// Whether `remote` falls inside the subnet of any of our non-loopback IPv4
/// interfaces — i.e. whether a peer at that address is reachable over the
/// local network (used to pick the bandwidth-upgrade path).
pub fn same_subnet(remote: [u8; 4]) -> bool {
    let Ok(addrs) = get_if_addrs() else {
        return false;
    };
    let r = u32::from(Ipv4Addr::from(remote));
    for ia in addrs {
        if let IfAddr::V4(v4) = &ia.addr {
            if v4.ip.is_loopback() || v4.ip.is_link_local() {
                continue;
            }
            let ip = u32::from(v4.ip);
            let mask = u32::from(v4.netmask);
            if mask != 0 && (ip & mask) == (r & mask) {
                return true;
            }
        }
    }
    false
}

pub fn is_not_self_ip(ip_address: &Ipv4Addr) -> bool {
    if let Ok(if_addrs) = get_if_addrs() {
        for if_addr in if_addrs {
            if if_addr.ip() == *ip_address {
                return false;
            }
        }
    }

    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_nameless_hidden_advert() {
        // Captured from a Galaxy S22 Ultra (Android 16) on its receive screen.
        let (dt, name) = parse_mdns_endpoint_info("Mo7di73fJFdN-sI6_FcFh8s").unwrap();
        assert_eq!(dt as u8, DeviceType::Phone as u8);
        assert_eq!(name, None);
    }

    #[test]
    fn rejects_truncated_advert() {
        assert!(parse_mdns_endpoint_info("Mo7di73f").is_err());
    }

    #[test]
    fn test_gen_and_parse_mdns_info() {
        let device_name = "a_device_name";
        let device_type = DeviceType::Laptop;

        dbg!(&device_type);
        dbg!(device_type.clone() as u8);

        let info = gen_mdns_endpoint_info(device_type.clone() as u8, device_name);
        let parse_info = parse_mdns_endpoint_info(&info).unwrap();

        assert_eq!(parse_info.1.as_deref(), Some(device_name));
        assert_eq!(parse_info.0, device_type);
    }
}

#[cfg(test)]
mod free_bytes_tests {
    #[test]
    fn reports_space_for_real_paths_only() {
        let free = super::free_bytes(&std::env::temp_dir()).expect("statvfs on the temp dir");
        assert!(free > 0);
        assert!(super::free_bytes(std::path::Path::new("/definitely/not/here")).is_none());
    }
}
