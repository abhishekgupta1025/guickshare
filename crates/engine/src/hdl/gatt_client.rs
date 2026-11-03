//! GATT client for sending to phones that offer no L2CAP channel.
//!
//! Observed on a Galaxy S22 Ultra (Android 16): after our Fast Init nudge the
//! phone advertises a *v2 header* in its 0xFEF3 service data (base64 text:
//! version, slot count, service-id Bloom filter, advertisement hash, PSM=0) and
//! serves the real advertisement from GATT "slot" characteristics on the
//! copresence service. With PSM 0 the data channel is the BLE "weave" socket
//! over two GATT characteristics: the client side of what [`super::gatt`]
//! implements as a server (Android calls it MultiplexBleSocket).

use std::time::Duration;

use base64::Engine;
use bluer::gatt::remote::Characteristic;
use bluer::{Adapter, Address, Device, Uuid, UuidExt};
use futures::{Stream, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::hdl::{MigratableStream, ReceiverAdvert, decode_receiver_advert};

const INNER_NAME: &str = "GattClient";

const COPRESENCE_SERVICE: u16 = 0xFEF3;
/// Advertisement slot `n` is `00000000-0000-3000-8000-00000000000n`
/// (google/nearby `bleutils::GenerateAdvertisementUuid`).
const SLOT_UUID_PREFIX: u128 = 0x0000_0000_0000_3000_8000_0000_0000_0000;
const WEAVE_TO_PERIPHERAL: &str = "00000100-0004-1000-8000-001a11000101";
const WEAVE_FROM_PERIPHERAL: &str = "00000100-0004-1000-8000-001a11000102";

const WEAVE_CONTROL: u8 = 0b1000_0000;
const WEAVE_CMD_MASK: u8 = 0b0000_1111;
const WEAVE_FIRST_BIT: u8 = 0b0000_1000;
const WEAVE_LAST_BIT: u8 = 0b0000_0100;
const WEAVE_CMD_CONN_REQUEST: u8 = 0;
const WEAVE_CMD_CONN_CONFIRM: u8 = 1;
const WEAVE_CMD_ERROR: u8 = 2;
const WEAVE_VERSION: u16 = 1;
/// Largest weave packet we ask for; the server picks min(ours, its own).
const WEAVE_MAX_PACKET: u16 = 509;

const SVC_HASH: [u8; 3] = [0xfc, 0x9f, 0x5e];
const SOCKET_CTRL_DISCONNECTION: u8 = 2;
const NEARBY_SERVICE_ID: &[u8] = b"NearbySharing";

const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const RESOLVE_TIMEOUT: Duration = Duration::from_secs(10);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(10);

/// A decoded v2 advertisement header (google/nearby ble_advertisement_header).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct V2Header {
    pub num_slots: u8,
    pub bloom: [u8; 10],
    pub advertisement_hash: [u8; 4],
    /// `None` when absent or 0: no L2CAP, use the GATT socket.
    pub psm: Option<u16>,
}

impl V2Header {
    /// Whether the header's service-id Bloom filter may contain Quick Share.
    pub fn may_be_nearby_sharing(&self) -> bool {
        let nbits = self.bloom.len() * 8;
        crate::hdl::bloom_positions(NEARBY_SERVICE_ID, nbits)
            .iter()
            .all(|&p| self.bloom[p / 8] & (1 << (p % 8)) != 0)
    }
}

/// Parses 0xFEF3 service data as a v2 header. Android base64-encodes it;
/// raw bytes are accepted too (google/nearby does the same fallback).
pub fn decode_v2_header(sd: &[u8]) -> Option<V2Header> {
    use base64::engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD};
    // Seen in the wild with the URL-safe alphabet ("..._AAA"), so try both.
    let trimmed = sd.strip_suffix(b"=").unwrap_or(sd);
    let raw = STANDARD_NO_PAD
        .decode(trimmed)
        .or_else(|_| URL_SAFE_NO_PAD.decode(trimmed))
        .or_else(|_| STANDARD.decode(sd))
        .or_else(|_| URL_SAFE.decode(sd))
        .unwrap_or_else(|_| sd.to_vec());
    if raw.len() < 15 || raw[0] >> 5 != 2 {
        return None;
    }
    let psm = if raw.len() >= 17 {
        Some(u16::from_be_bytes([raw[15], raw[16]])).filter(|p| *p != 0)
    } else {
        None
    };
    Some(V2Header {
        num_slots: raw[0] & 0x0f,
        bloom: raw[1..11].try_into().ok()?,
        advertisement_hash: raw[11..15].try_into().ok()?,
        psm,
    })
}

fn slot_uuid(slot: u8) -> Uuid {
    Uuid::from_u128(SLOT_UUID_PREFIX | slot as u128)
}

async fn connect(adapter: &Adapter, addr: Address) -> Result<Device, anyhow::Error> {
    let dev = adapter.device(addr)?;
    if !dev.is_connected().await.unwrap_or(false) {
        match tokio::time::timeout(CONNECT_TIMEOUT, dev.connect()).await {
            Ok(r) => r?,
            Err(_) => {
                // Cancel the pending connect: left alone, BlueZ answers every
                // later operation on this device with "In Progress".
                let _ = dev.disconnect().await;
                anyhow::bail!("GATT connect to {addr} timed out");
            }
        }
    }
    let deadline = tokio::time::Instant::now() + RESOLVE_TIMEOUT;
    while !dev.is_services_resolved().await.unwrap_or(false) {
        if tokio::time::Instant::now() >= deadline {
            anyhow::bail!("{addr}: GATT services never resolved");
        }
        tokio::time::sleep(Duration::from_millis(200)).await;
    }
    Ok(dev)
}

async fn copresence_characteristics(dev: &Device) -> Result<Vec<Characteristic>, anyhow::Error> {
    let want = Uuid::from_u16(COPRESENCE_SERVICE);
    for s in dev.services().await? {
        if s.uuid().await? == want {
            return Ok(s.characteristics().await?);
        }
    }
    anyhow::bail!("no 0xFEF3 copresence service")
}

async fn find(chars: &[Characteristic], uuid: Uuid) -> Option<Characteristic> {
    for c in chars {
        if c.uuid().await.ok() == Some(uuid) {
            return Some(c.clone());
        }
    }
    None
}

/// Connects, reads the advertisement from the first decodable slot, and
/// leaves the link up (the caller may dial right after). Disconnects on error.
pub async fn read_advertisement(
    adapter: &Adapter,
    addr: Address,
    header: &V2Header,
) -> Result<ReceiverAdvert, anyhow::Error> {
    let mut dev = connect(adapter, addr).await?;
    // A quick reconnect can come up with a stale/empty view of the phone's
    // private GATT table (slot characteristics missing). Retry once on a
    // fresh connection before giving up.
    let mut chars = copresence_characteristics(&dev).await.unwrap_or_default();
    let has_slot = |chars: &Vec<Characteristic>| {
        let chars = chars.clone();
        async move { find(&chars, slot_uuid(0)).await.is_some() }
    };
    if !has_slot(&chars).await {
        let mut uuids = Vec::new();
        for c in &chars {
            if let Ok(u) = c.uuid().await {
                uuids.push(u.to_string());
            }
        }
        debug!("{INNER_NAME}: {addr}: no slot characteristic (have {uuids:?}); reconnecting");
        let _ = dev.disconnect().await;
        tokio::time::sleep(Duration::from_millis(800)).await;
        dev = connect(adapter, addr).await?;
        chars = copresence_characteristics(&dev).await?;
    }
    let result = async {
        for slot in 0..header.num_slots.max(1) {
            let Some(c) = find(&chars, slot_uuid(slot)).await else { continue };
            let bytes = c.read().await?;
            debug!("{INNER_NAME}: {addr} slot {slot}: {}", hex::encode(&bytes));
            if let Some(mut adv) = decode_receiver_advert(&bytes) {
                adv.psm = adv.psm.or(header.psm);
                return Ok(adv);
            }
        }
        anyhow::bail!("{addr}: no decodable Quick Share advertisement in {} slot(s)", header.num_slots)
    }
    .await;
    if result.is_err() {
        let _ = dev.disconnect().await;
    }
    result
}

/// Opens the weave socket over GATT and returns a stream the outbound
/// handshake can drive, exactly like the L2CAP dial does.
pub async fn dial(adapter: &Adapter, addr: Address) -> Result<MigratableStream, anyhow::Error> {
    let dev = connect(adapter, addr).await?;
    match dial_inner(&dev, addr).await {
        Ok(s) => Ok(s),
        Err(e) => {
            let _ = dev.disconnect().await;
            Err(e)
        }
    }
}

async fn dial_inner(dev: &Device, addr: Address) -> Result<MigratableStream, anyhow::Error> {
    let chars = copresence_characteristics(dev).await?;
    let to_peer = find(&chars, WEAVE_TO_PERIPHERAL.parse()?)
        .await
        .ok_or_else(|| anyhow::anyhow!("{addr}: no weave write characteristic"))?;
    let from_peer = find(&chars, WEAVE_FROM_PERIPHERAL.parse()?)
        .await
        .ok_or_else(|| anyhow::anyhow!("{addr}: no weave notify characteristic"))?;
    let mut notes = Box::pin(from_peer.notify().await?);

    // Weave connection request: [ctrl|REQ][min ver][max ver][max packet size].
    let mut req = vec![WEAVE_CONTROL | WEAVE_CMD_CONN_REQUEST];
    req.extend_from_slice(&WEAVE_VERSION.to_be_bytes());
    req.extend_from_slice(&WEAVE_VERSION.to_be_bytes());
    req.extend_from_slice(&WEAVE_MAX_PACKET.to_be_bytes());
    to_peer.write(&req).await?;

    let selected = tokio::time::timeout(CONFIRM_TIMEOUT, async {
        while let Some(pkt) = notes.next().await {
            if !pkt.is_empty() && pkt[0] & WEAVE_CONTROL != 0 {
                match pkt[0] & WEAVE_CMD_MASK {
                    WEAVE_CMD_CONN_CONFIRM if pkt.len() >= 5 => {
                        return Ok(u16::from_be_bytes([pkt[3], pkt[4]]));
                    }
                    WEAVE_CMD_ERROR => anyhow::bail!("{addr} refused the weave connection"),
                    _ => {}
                }
            }
        }
        anyhow::bail!("{addr} closed before confirming")
    })
    .await
    .map_err(|_| anyhow::anyhow!("{addr}: no weave confirm within {CONFIRM_TIMEOUT:?}"))??;
    let max_payload = (selected as usize).saturating_sub(1).max(19);
    info!("{INNER_NAME}: weave connected to {addr} (packet size {selected})");

    // Socket-layer INTRODUCTION (both sides send one; counter 1 after the
    // request's 0), same bytes our GATT server sends.
    let intro: &[u8] = &[0, 0, 0, 0x08, 0x01, 0x12, 0x07, 0x0a, 0x03, 0xfc, 0x9f, 0x5e, 0x10, 0x02];
    let mut wp = vec![(1u8 << 4) | WEAVE_FIRST_BIT | WEAVE_LAST_BIT];
    wp.extend_from_slice(intro);
    to_peer.write(&wp).await?;

    let (outbound_side, local) = tokio::io::duplex(64 * 1024);
    let dev = dev.clone();
    tokio::spawn(async move {
        shuttle(local, to_peer, notes, max_payload).await;
        let _ = dev.disconnect().await;
        debug!("{INNER_NAME}: weave session with {addr} ended");
    });
    Ok(MigratableStream::Ble(outbound_side))
}

/// Bridges the outbound handshake's `[u32 len][frame]` byte stream to weave
/// packets and back. The client-role twin of the server's shuttle loop.
async fn shuttle(
    local: tokio::io::DuplexStream,
    to_peer: Characteristic,
    mut notes: std::pin::Pin<Box<impl Stream<Item = Vec<u8>>>>,
    max_payload: usize,
) {
    let (mut local_rd, mut local_wr) = tokio::io::split(local);
    let mut out_buf: Vec<u8> = Vec::new();
    let mut reasm: Vec<u8> = Vec::new();
    let mut counter: u8 = 2; // request was 0, introduction 1
    let mut rbuf = [0u8; 4096];
    loop {
        tokio::select! {
            pkt = notes.next() => {
                let Some(pkt) = pkt else { break };
                if pkt.is_empty() { continue; }
                let hdr = pkt[0];
                if hdr & WEAVE_CONTROL != 0 {
                    if hdr & WEAVE_CMD_MASK == WEAVE_CMD_ERROR { break; }
                    continue;
                }
                reasm.extend_from_slice(&pkt[1..]);
                if hdr & WEAVE_LAST_BIT == 0 { continue; }
                let msg = std::mem::take(&mut reasm);
                if msg.len() < 3 { continue; }
                if msg[0..3] == [0, 0, 0] {
                    // Socket control frame; DISCONNECTION ends the session.
                    if msg.len() >= 5 && msg[3] == 0x08 && msg[4] == SOCKET_CTRL_DISCONNECTION {
                        break;
                    }
                    continue;
                }
                if local_wr.write_all(&msg[3..]).await.is_err() { break; }
            }
            r = local_rd.read(&mut rbuf) => {
                let n = match r { Ok(0) | Err(_) => break, Ok(n) => n };
                out_buf.extend_from_slice(&rbuf[..n]);
                while out_buf.len() >= 4 {
                    let len = u32::from_be_bytes([out_buf[0], out_buf[1], out_buf[2], out_buf[3]]) as usize;
                    if out_buf.len() < 4 + len { break; }
                    let entry: Vec<u8> = out_buf.drain(0..4 + len).collect();
                    let mut message = Vec::with_capacity(3 + entry.len());
                    message.extend_from_slice(&SVC_HASH);
                    message.extend_from_slice(&entry);
                    let mut off = 0;
                    while off < message.len() {
                        let end = (off + max_payload).min(message.len());
                        let mut h = (counter & 0x07) << 4;
                        if off == 0 { h |= WEAVE_FIRST_BIT; }
                        if end == message.len() { h |= WEAVE_LAST_BIT; }
                        let mut wp = Vec::with_capacity(1 + end - off);
                        wp.push(h);
                        wp.extend_from_slice(&message[off..end]);
                        counter = counter.wrapping_add(1);
                        if let Err(e) = to_peer.write(&wp).await {
                            warn!("{INNER_NAME}: weave write failed: {e}");
                            return;
                        }
                        off = end;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_the_phones_header() {
        // Captured from a Galaxy S22 Ultra (Android 16) after a Fast Init nudge.
        let h = decode_v2_header(b"VSABABACMAADAGALSQDYAAA").unwrap();
        assert_eq!(h.num_slots, 5);
        assert_eq!(h.psm, None, "PSM 0 means no L2CAP");
        assert_eq!(h.advertisement_hash, [0x0b, 0x49, 0x00, 0xd8]);
        // Its Bloom filter matches ours for "NearbySharing", which also
        // validates our MurmurHash3-based filter against Android's.
        assert!(h.may_be_nearby_sharing());
    }

    #[test]
    fn rejects_fast_adverts_and_garbage() {
        // The phone's background (fast, v2 NC) advert is not a v2 header.
        let fast = hex::decode("4a172358374235113282551e5698179279566adeb74137ec8e5d6c").unwrap();
        assert!(decode_v2_header(&fast).is_none() || !decode_v2_header(&fast).unwrap().may_be_nearby_sharing());
        assert!(decode_v2_header(b"xx").is_none());
    }

    #[test]
    fn decodes_url_safe_header() {
        // Same phone, later: this one is URL-safe base64 ('_').
        let h = decode_v2_header(b"VTAAgBgCQAADAgDlNBx_AAA").unwrap();
        assert_eq!(h.num_slots, 5);
        assert!(h.may_be_nearby_sharing());
    }

    #[test]
    fn slot_uuids() {
        assert_eq!(slot_uuid(0).to_string(), "00000000-0000-3000-8000-000000000000");
        assert_eq!(slot_uuid(4).to_string(), "00000000-0000-3000-8000-000000000004");
    }
}
