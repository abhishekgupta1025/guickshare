//! BLE *initiator* for sending (PC -> phone), the mirror image of the receiver
//! stack in `blea`/`gatt`/`l2cap`.
//!
//! A phone on its Quick Share receive screen advertises itself as a Nearby
//! Connections endpoint on service 0xFEF3 (see `blea::receiver_service_data`
//! for the byte layout we emit; the phone's is the same shape). This module
//!
//!   1. scans for that advertisement and decodes the endpoint id, device
//!      name/type and the L2CAP PSM (`scan_once` / `decode_receiver_advert`),
//!   2. opens an LE CoC to that PSM and drives the *client* half of the GmsCore
//!      u32-framed dialect -- send `RequestDataConnection`, await
//!      `DataConnectionReady`, send our socket INTRODUCTION (`dial`),
//!   3. bridges that socket to an in-memory duplex so the transport-agnostic
//!      `OutboundRequest` can run its ConnectionRequest + Ukey2 + payload
//!      handshake over it, exactly as it does over TCP.
//!
//! Stage-0 ground truth (Pixel 9 Pro): the CoC connects in ~350-475ms, the
//! client must speak first (reading first is reset by the phone), and the
//! `03`->`17` handshake is symmetric with what the phone sent us as a client.

use std::collections::HashMap;
use std::time::Duration;

use bluer::l2cap::{Security, SecurityLevel, Socket, SocketAddr, Stream};
use bluer::{
    Adapter, AdapterEvent, Address, AddressType, DiscoveryFilter, DiscoveryTransport, Uuid, UuidExt,
};
use futures::StreamExt;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::Instant;

use tokio::sync::broadcast::Sender;
use tokio_util::sync::CancellationToken;

use crate::hdl::{
    CMD_REQUEST_DATA_CONNECTION, CMD_RESPONSE_DATA_CONNECTION_READY, EndpointInfo,
    MigratableStream, SOCKET_CTRL_DISCONNECTION, SVC_HASH, build_ack_frame, build_intro_frame,
    read_frame, send_frame,
};
use crate::utils::{DeviceType, RemoteDeviceInfo};

const INNER_NAME: &str = "BleClient";

const QS_SERVICE_UUID: u16 = 0xFEF3;
/// Android caps its L2CAP transmit at 1024 bytes; extra receive room is free.
const RECV_MTU: u16 = 4096;
/// Hard cap on the CoC connect itself (Stage 0 measured ~0.5s; a phone that
/// wandered out of range should fail fast, not hang the send).
const CONNECT_TIMEOUT: Duration = Duration::from_secs(6);
/// How much longer a scan keeps hoping for a live advert once a cached
/// candidate is already in hand -- the cache entry is usually still valid,
/// so waiting out the whole window before trying it just burns seconds.
const GHOST_WAIT: Duration = Duration::from_secs(6);
/// How long to wait for the phone's `DataConnectionReady` after we ask.
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// A phone discovered over BLE that we can send to.
#[derive(Debug, Clone)]
pub struct BleTarget {
    pub addr: Address,
    pub addr_type: AddressType,
    /// L2CAP channel; `None` means connect over the GATT weave socket
    /// (phones whose v2 advert header carries PSM 0, e.g. Samsung/Android 16).
    pub psm: Option<u16>,
    /// The 4-byte Nearby endpoint id from the advertisement.
    pub endpoint_id: [u8; 4],
    /// Device name + type parsed from the advertisement's endpoint_info.
    pub rdi: RemoteDeviceInfo,
}

/// The interesting fields of a decoded 0xFEF3 receiver advertisement.
#[derive(Debug, Clone)]
pub struct ReceiverAdvert {
    pub endpoint_id: [u8; 4],
    pub device_type: DeviceType,
    pub name: Option<String>,
    pub psm: Option<u16>,
    /// endpoint_info visibility bit clear == visible to "Everyone".
    pub visible: bool,
}

/// Inverse of `blea::receiver_service_data` (and its fast/background form).
///
/// Two layouts appear on the air:
/// * **full** `[0x48][svc hash 3][u32 len][data][token 2][mask][psm 2]?` -- the
///   "Everyone" receive screen; carries the name and (bit 0 of the mask) a PSM.
/// * **fast** `[0x4a][u8 len][data][token 2]` -- the idle/contacts-only
///   background beacon; no name, no PSM.
///
/// `data` is `[0x23][svc hash 3]?[endpoint_id 4][einfo len][einfo][mac 6][extra 2]?`
/// (the service hash and MAC are present only in the full form).
pub fn decode_receiver_advert(sd: &[u8]) -> Option<ReceiverAdvert> {
    if sd.is_empty() || sd[0] >> 5 != 2 {
        return None;
    }
    // Bit 1 of the mediums header selects the fast (background) form.
    let fast = sd[0] & 0x02 != 0;
    let (data, trailer): (&[u8], &[u8]) = if fast {
        let len = *sd.get(1)? as usize;
        (sd.get(2..2 + len)?, sd.get(2 + len..)?)
    } else {
        if sd.len() < 8 || sd[1..4] != SVC_HASH {
            return None;
        }
        let len = u32::from_be_bytes([sd[4], sd[5], sd[6], sd[7]]) as usize;
        (sd.get(8..8 + len)?, sd.get(8 + len..)?)
    };

    let eid_at = if fast { 1 } else { 4 };
    if !fast && (data.len() < 4 || data[1..4] != SVC_HASH) {
        return None;
    }
    let endpoint_id: [u8; 4] = data.get(eid_at..eid_at + 4)?.try_into().ok()?;

    let elen = *data.get(eid_at + 4)? as usize;
    let einfo = data.get(eid_at + 5..eid_at + 5 + elen)?;
    // einfo: [ver 3b|visibility 1b|device_type 3b|reserved][identity 16][name len][name]
    let (device_type, visible) = match einfo.first() {
        Some(b) => (DeviceType::from_raw_value((b >> 1) & 0x7), b & 0x10 == 0),
        None => (DeviceType::Unknown, true),
    };
    let name = einfo.get(17).and_then(|nlen| {
        einfo
            .get(18..18 + *nlen as usize)
            .map(|n| String::from_utf8_lossy(n).into_owned())
    });

    // PSM lives in the mediums trailer: [token 2][mask][fields...], mask bit 0.
    let psm = if !fast && trailer.len() >= 5 && trailer[2] & 0x01 != 0 {
        Some(u16::from_be_bytes([trailer[3], trailer[4]])).filter(|p| *p != 0)
    } else {
        None
    };

    Some(ReceiverAdvert {
        endpoint_id,
        device_type,
        name,
        psm,
        visible,
    })
}

impl ReceiverAdvert {
    fn into_target(self, addr: Address, addr_type: AddressType) -> Option<BleTarget> {
        Some(BleTarget {
            addr,
            addr_type,
            psm: self.psm,
            endpoint_id: self.endpoint_id,
            rdi: RemoteDeviceInfo {
                name: self.name.unwrap_or_else(|| addr.to_string()),
                device_type: self.device_type,
            },
        })
    }
}

/// Scans (up to `timeout`) for visible receivers advertising a PSM.
///
/// Returns as soon as it has a usable target: the one whose device name equals
/// `want_name` if given (essential when several phones are in receive mode at
/// once — the phone's LE address rotates, so name is the stable selector), else
/// the first receiver seen. Each address is logged once so the duplicate-data
/// stream doesn't flood the log. The caller owns the adapter, so discovery is
/// stopped (the event stream dropped) before it connects.
/// Advertisements read over GATT, keyed by the header's advertisement hash
/// (`None` = hidden or undecodable). Shared by discovery and the send scan:
/// the send can skip receivers already known to be someone else, and dial a
/// known one without another GATT read (fewer back-to-back connections).
static GATT_ADVERTS: std::sync::LazyLock<std::sync::Mutex<HashMap<[u8; 4], Option<ReceiverAdvert>>>> =
    std::sync::LazyLock::new(Default::default);

fn cached_advert(hash: &[u8; 4]) -> Option<Option<ReceiverAdvert>> {
    GATT_ADVERTS.lock().ok()?.get(hash).cloned()
}

fn cache_advert(hash: [u8; 4], advert: Option<ReceiverAdvert>) {
    if let Ok(mut m) = GATT_ADVERTS.lock() {
        m.insert(hash, advert);
    }
}

fn name_matches(name: &str, want: Option<&str>) -> bool {
    want.is_none_or(|w| name.to_lowercase().contains(&w.to_lowercase()))
}

/// A Quick Share v2 advert header (real advert behind GATT), if `bytes` is one.
fn quick_share_header(bytes: &[u8]) -> Option<crate::hdl::V2Header> {
    crate::hdl::decode_v2_header(bytes).filter(|h| h.may_be_nearby_sharing())
}

/// Reads a header-only receiver's advertisement over GATT. Hidden (contacts
/// only) receivers are dropped. `keep` leaves the link up for an immediate dial.
async fn resolve_header(
    adapter: &Adapter,
    addr: Address,
    addr_type: AddressType,
    header: &crate::hdl::V2Header,
    keep: bool,
) -> Option<ReceiverAdvert> {
    let result = crate::hdl::read_gatt_advertisement(adapter, addr, header).await;
    let disconnect = !keep || !matches!(&result, Ok(a) if a.visible);
    if disconnect && let Ok(dev) = adapter.device(addr) {
        let _ = dev.disconnect().await;
    }
    match result {
        Ok(a) if a.visible => {
            info!("{INNER_NAME}: GATT receiver {addr} ({addr_type}) name {:?}", a.name);
            Some(a)
        }
        Ok(_) => None,
        Err(e) => {
            debug!("{INNER_NAME}: GATT advert read from {addr} failed: {e}");
            None
        }
    }
}

pub async fn scan_once(
    adapter: &Adapter,
    timeout: Duration,
    want_name: Option<&str>,
) -> Result<Vec<BleTarget>, anyhow::Error> {
    // See ble_discovery: the other scanner starves this one.
    let _quiet = crate::hdl::BleScanSuppressor::new();
    // Best-effort: BlueZ rejects a filter change while a previous discovery is
    // still winding down (rapid re-scans). The prior filter is already LE, so
    // proceeding is fine.
    if let Err(e) = adapter
        .set_discovery_filter(DiscoveryFilter {
            transport: DiscoveryTransport::Le,
            duplicate_data: true,
            ..Default::default()
        })
        .await
    {
        debug!("{INNER_NAME}: set_discovery_filter: {e} (proceeding)");
    }
    let mut events = adapter.discover_devices_with_changes().await?;
    let uuid = Uuid::from_u16(QS_SERVICE_UUID);
    let deadline = Instant::now() + timeout;
    // Pulled in when a cached candidate shows up: keep scanning for a live
    // advert only [`GHOST_WAIT`] longer, then settle for the cache entry.
    let mut wake = deadline;
    let mut targets: HashMap<Address, BleTarget> = HashMap::new();
    let mut logged: std::collections::HashSet<Address> = std::collections::HashSet::new();
    // A DeviceAdded served straight from BlueZ's cache can carry a
    // pre-rotation address/PSM the phone no longer answers on. A device with
    // a live RSSI is currently on the air; cache ghosts are kept only as a
    // deadline fallback when nothing live shows up.
    let mut ghost: Option<BleTarget> = None;
    let mut header_hit: Option<(Address, crate::hdl::V2Header)> = None;

    loop {
        let ev = tokio::select! {
            _ = tokio::time::sleep_until(wake) => break,
            ev = events.next() => match ev { Some(e) => e, None => break },
        };
        let addr = match ev {
            AdapterEvent::DeviceAdded(a) => a,
            _ => continue,
        };
        let Ok(dev) = adapter.device(addr) else {
            continue;
        };
        let Ok(Some(sd)) = dev.service_data().await else {
            continue;
        };
        let Some(bytes) = sd.get(&uuid) else { continue };
        let Some(advert) = decode_receiver_advert(bytes) else {
            if let Some(h) = quick_share_header(bytes) {
                match cached_advert(&h.advertisement_hash) {
                    // Hidden, or someone else's device: keep looking.
                    Some(None) => continue,
                    Some(Some(a)) => {
                        let name = a.name.clone().unwrap_or_default();
                        if !name_matches(&name, want_name) {
                            continue;
                        }
                        // Known receiver: dial straight away, no re-read.
                        let addr_type = dev.address_type().await.unwrap_or(AddressType::LeRandom);
                        if let Some(t) = a.into_target(addr, addr_type) {
                            info!("{INNER_NAME}: GATT receiver {addr} (cached) name {name:?}");
                            targets.insert(addr, t);
                            break;
                        }
                        continue;
                    }
                    None => {
                        header_hit.get_or_insert((addr, h));
                        // Stop scanning: never open a GATT link with discovery live.
                        break;
                    }
                }
            }
            continue;
        };
        if !advert.visible {
            continue;
        }
        // A PSM-less advert in service data is the phone's *fast* beacon,
        // which is not connectable (Android logs isConnectable=false). Only
        // its v2 header advert (handled above) can be dialled over GATT.
        if advert.psm.is_none() {
            continue;
        }
        let addr_type = dev.address_type().await.unwrap_or(AddressType::LeRandom);
        if let Some(t) = advert.into_target(addr, addr_type) {
            // Skip phones other than the one we're after (name is stable across
            // the LE address rotation; the address is not). Case-insensitive
            // substring so a distinctive fragment selects among several phones.
            if want_name.is_some_and(|w| !t.rdi.name.to_lowercase().contains(&w.to_lowercase())) {
                continue;
            }
            let live = dev.rssi().await.ok().flatten().is_some();
            if logged.insert(addr) {
                info!(
                    "{INNER_NAME}: receiver {} ({}) psm {:?} name {:?}{}",
                    addr,
                    addr_type,
                    t.psm,
                    t.rdi.name,
                    if live { "" } else { " (cached)" }
                );
            }
            if !live {
                if ghost.is_none() {
                    wake = wake.min(Instant::now() + GHOST_WAIT);
                }
                ghost.get_or_insert(t);
                continue;
            }
            targets.insert(addr, t);
            // Enough to connect; stop scanning so the CoC connect isn't racing
            // an active discovery (that returns a dead, ENOTCONN socket).
            break;
        }
    }

    drop(events);
    if targets.is_empty()
        && let Some((addr, h)) = header_hit
    {
        let addr_type = match adapter.device(addr) {
            Ok(d) => d.address_type().await.unwrap_or(AddressType::LeRandom),
            Err(_) => AddressType::LeRandom,
        };
        let advert = resolve_header(adapter, addr, addr_type, &h, true).await;
        cache_advert(h.advertisement_hash, advert.clone());
        if let Some(t) = advert.and_then(|a| a.into_target(addr, addr_type)) {
            if name_matches(&t.rdi.name, want_name) {
                targets.insert(addr, t);
            } else if let Ok(dev) = adapter.device(addr) {
                // Someone else's receiver; the next round skips it via the cache.
                let _ = dev.disconnect().await;
            }
        }
    }
    if targets.is_empty() {
        if let Some(g) = ghost {
            targets.insert(g.addr, g);
        }
    }
    Ok(targets.into_values().collect())
}

/// Collects every visible receiver seen during a full `window` (unlike
/// [`scan_once`], which stops at the first). Used by the discovery loop.
async fn scan_all(adapter: &Adapter, window: Duration) -> Result<Vec<BleTarget>, anyhow::Error> {
    if let Err(e) = adapter
        .set_discovery_filter(DiscoveryFilter {
            transport: DiscoveryTransport::Le,
            duplicate_data: true,
            ..Default::default()
        })
        .await
    {
        debug!("{INNER_NAME}: set_discovery_filter: {e} (proceeding)");
    }
    let mut events = adapter.discover_devices_with_changes().await?;
    let uuid = Uuid::from_u16(QS_SERVICE_UUID);
    let deadline = Instant::now() + window;
    let mut targets: HashMap<Address, BleTarget> = HashMap::new();
    let mut headers: HashMap<[u8; 4], (Address, crate::hdl::V2Header)> = HashMap::new();

    loop {
        let ev = tokio::select! {
            _ = tokio::time::sleep_until(deadline) => break,
            ev = events.next() => match ev { Some(e) => e, None => break },
        };
        // `discover_devices_with_changes` re-emits DeviceAdded whenever a known
        // device's properties (e.g. its service data) change.
        let AdapterEvent::DeviceAdded(addr) = ev else {
            continue;
        };
        let Ok(dev) = adapter.device(addr) else {
            continue;
        };
        let Ok(Some(sd)) = dev.service_data().await else {
            continue;
        };
        let Some(bytes) = sd.get(&uuid) else { continue };
        trace!("{INNER_NAME}: 0xFEF3 from {addr}: {}", hex::encode(bytes));
        let Some(advert) = decode_receiver_advert(bytes) else {
            if let Some(h) = quick_share_header(bytes) {
                let new = cached_advert(&h.advertisement_hash).is_none();
                headers.entry(h.advertisement_hash).or_insert((addr, h));
                // An unread advertisement: read it now rather than at the
                // end of the window (up to 3 s sooner). Other phones are
                // picked up by the next round.
                if new {
                    break;
                }
            } else {
                debug!("{INNER_NAME}: undecodable 0xFEF3 advert from {addr}: {}", hex::encode(bytes));
            }
            continue;
        };
        debug!(
            "{INNER_NAME}: receiver advert from {addr}: visible={} name={:?} psm={:?} type={:?}",
            advert.visible, advert.name, advert.psm, advert.device_type.clone() as u8
        );
        // Hidden adverts are contacts-only phones (often strangers' nearby);
        // they would refuse us anyway, and listing them leaks their presence.
        if !advert.visible {
            continue;
        }
        let addr_type = dev.address_type().await.unwrap_or(AddressType::LeRandom);
        if let Some(t) = advert.into_target(addr, addr_type) {
            targets.insert(addr, t);
        }
    }
    // Header-only receivers: their advert lives behind GATT. Read each new
    // advertisement once (keyed by its hash; the phone's address rotates but
    // the hash only changes with the content) after scanning has stopped.
    drop(events);
    for (hash, (addr, h)) in headers {
        let advert = match cached_advert(&hash) {
            Some(cached) => cached,
            None => {
                let addr_type = match adapter.device(addr) {
                    Ok(d) => d.address_type().await.unwrap_or(AddressType::LeRandom),
                    Err(_) => AddressType::LeRandom,
                };
                // Keep the link: a send to this phone usually follows within
                // seconds and reuses it. Disconnecting here took 2.5 s, and
                // the send then spent another ~0.9 s reconnecting.
                let a = resolve_header(adapter, addr, addr_type, &h, true).await;
                if a.is_some() {
                    disconnect_if_unused(adapter, addr);
                }
                cache_advert(hash, a.clone());
                a
            }
        };
        if let Some(t) = advert.and_then(|a| a.into_target(addr, AddressType::LeRandom)) {
            targets.insert(addr, t);
        }
    }
    Ok(targets.into_values().collect())
}

/// Outgoing BLE sends in progress. Recipient discovery pauses while any is:
/// its scans and GATT advert reads otherwise collide on the adapter with the
/// send's own scan and connect (observed: "GATT connect timed out" from
/// discovery while the send's scan kept missing the phone).
static SENDS_IN_PROGRESS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Held for the duration of an outgoing BLE scan + dial.
pub struct BleSendGuard(());
impl BleSendGuard {
    pub fn new() -> Self {
        SENDS_IN_PROGRESS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Self(())
    }
}
impl Default for BleSendGuard {
    fn default() -> Self {
        Self::new()
    }
}
impl Drop for BleSendGuard {
    fn drop(&mut self) {
        SENDS_IN_PROGRESS.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
    }
}
fn send_in_progress() -> bool {
    SENDS_IN_PROGRESS.load(std::sync::atomic::Ordering::SeqCst) > 0
}

/// How long discovery leaves a GATT link up for a send to reuse.
const UNUSED_LINK_GRACE: Duration = Duration::from_secs(10);

/// Drops a discovery GATT link later, in the background, unless a send is
/// using it then. A send holds a [`BleSendGuard`] for its whole session, so
/// this never cuts a transfer.
fn disconnect_if_unused(adapter: &Adapter, addr: Address) {
    let adapter = adapter.clone();
    tokio::spawn(async move {
        tokio::time::sleep(UNUSED_LINK_GRACE).await;
        while send_in_progress() {
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
        if let Ok(dev) = adapter.device(addr)
            && dev.is_connected().await.unwrap_or(false)
        {
            debug!("{INNER_NAME}: dropping unused discovery link to {addr}");
            let _ = dev.disconnect().await;
        }
    });
}

const DISCOVERY_WINDOW: Duration = Duration::from_secs(3);
const DISCOVERY_PAUSE: Duration = Duration::from_secs(4);

/// Long-running discovery of phones on their Quick Share receive screen, for
/// the *send* side. Duty-cycles a short scan (so the 0xFE2C "nudge" advert the
/// send flow also runs still gets airtime) and emits an [`EndpointInfo`] for
/// each visible receiver, keyed by `ble://<name>` so it stays stable across the
/// phone's rotating LE address. Emits only "present" entries; the recipient
/// list is cleared when the dialog reopens, so no removal flicker from a scan
/// window that happens to miss a phone.
pub async fn ble_discovery(sender: Sender<EndpointInfo>, ctk: CancellationToken) {
    let adapter = match async {
        let session = bluer::Session::new().await?;
        session.default_adapter().await
    }
    .await
    {
        Ok(a) => a,
        Err(e) => {
            warn!("{INNER_NAME}: discovery couldn't open the adapter: {e}");
            return;
        }
    };
    let _ = adapter.set_powered(true).await;
    info!("{INNER_NAME}: BLE recipient discovery starting");
    // Keep the "someone is sharing" listener off the air while we look for
    // recipients: two discovery loops at once collide on the adapter.
    let _quiet = crate::hdl::BleScanSuppressor::new();

    loop {
        if ctk.is_cancelled() {
            break;
        }
        if send_in_progress() {
            tokio::select! {
                _ = ctk.cancelled() => break,
                _ = tokio::time::sleep(Duration::from_millis(500)) => continue,
            }
        }
        match scan_all(&adapter, DISCOVERY_WINDOW).await {
            Ok(found) => {
                for t in found {
                    let _ = sender.send(EndpointInfo {
                        id: format!("ble://{}", t.rdi.name),
                        name: Some(t.rdi.name.clone()),
                        rtype: Some(t.rdi.device_type),
                        present: Some(true),
                        ble_addr: Some(t.addr.to_string()),
                        ble_psm: t.psm,
                        ..Default::default()
                    });
                }
            }
            Err(e) => debug!("{INNER_NAME}: discovery scan failed: {e}"),
        }
        tokio::select! {
            _ = ctk.cancelled() => break,
            _ = tokio::time::sleep(DISCOVERY_PAUSE) => {}
        }
    }
    info!("{INNER_NAME}: BLE recipient discovery stopped");
}

/// Opens the LE CoC and runs the client half of the data-connection handshake,
/// returning a [`MigratableStream`] the outbound handshake can drive. A
/// background task bridges that stream to the raw socket (service-hash framing
/// + per-frame acknowledgements), mirroring the receiver's `serve_weave_messages`.
///
/// The caller MUST have stopped any discovery first: connecting while a scan is
/// live comes back as an instantly-"connected" but dead socket (ENOTCONN on
/// first I/O).
pub async fn dial(
    adapter: &Adapter,
    target: &BleTarget,
) -> Result<MigratableStream, anyhow::Error> {
    let Some(psm) = target.psm else {
        return crate::hdl::dial_gatt(adapter, target.addr).await;
    };
    let local = adapter.address().await?;

    // Drop any ACL link BlueZ still holds to the phone from discovery: while one
    // is up, the raw L2CAP `connect()` returns instant success on a channel that
    // isn't actually established. Best-effort -- the retry below is the backstop.
    if let Ok(dev) = adapter.device(target.addr) {
        let _ = dev.disconnect().await;
    }
    // Let BlueZ finish winding the scan/disconnect down before we connect.
    tokio::time::sleep(Duration::from_millis(500)).await;

    // `bluer`'s connect returns Ok without validating when the `connect()`
    // syscall succeeds *immediately* (SO_ERROR is only checked on the
    // EINPROGRESS path). Right after discovery, BlueZ often still holds a link
    // to the phone, so connect returns instantly but the CoC isn't really up --
    // the first write then fails ENOTCONN. So validate by sending the opening
    // RequestDataConnection frame, and retry the whole connect if it fails.
    let mut stream = None;
    for attempt in 1..=5 {
        let socket = Socket::<Stream>::new_stream()?;
        // The phone accepts an insecure (unbonded) channel; asking for more fails.
        socket.set_security(Security {
            level: SecurityLevel::Low,
            key_size: 0,
        })?;
        socket.set_recv_mtu(RECV_MTU)?;
        socket.bind(SocketAddr::new(local, AddressType::LePublic, 0))?;

        let t0 = Instant::now();
        let mut s = match tokio::time::timeout(
            CONNECT_TIMEOUT,
            socket.connect(SocketAddr::new(target.addr, target.addr_type, psm)),
        )
        .await
        {
            Ok(Ok(s)) => s,
            Ok(Err(e)) => {
                debug!("{INNER_NAME}: connect attempt {attempt} failed: {e}");
                tokio::time::sleep(Duration::from_millis(700)).await;
                continue;
            }
            Err(_) => {
                debug!(
                    "{INNER_NAME}: connect attempt {attempt} to {} timed out",
                    target.addr
                );
                continue;
            }
        };
        debug!(
            "{INNER_NAME}: connect returned in {:?} (attempt {attempt}); validating",
            t0.elapsed()
        );
        // Validate by sending the opening frame. When `connect()` returned
        // instantly (0), the CoC is still establishing and the first write can
        // race it (ENOTCONN); the socket usually becomes writable within a
        // moment, so retry the write on the SAME socket before giving up on it.
        let mut sent = false;
        for w in 1..=12 {
            match send_frame(&mut s, &[CMD_REQUEST_DATA_CONNECTION]).await {
                Ok(()) => {
                    sent = true;
                    break;
                }
                Err(e) => {
                    let enotconn = e
                        .downcast_ref::<std::io::Error>()
                        .and_then(|io| io.raw_os_error())
                        == Some(107);
                    if !enotconn {
                        debug!("{INNER_NAME}: opening frame errored (not ENOTCONN): {e}");
                        break;
                    }
                    trace!("{INNER_NAME}: channel not up yet (write {w}); waiting");
                    tokio::time::sleep(Duration::from_millis(300)).await;
                }
            }
        }
        if sent {
            info!(
                "{INNER_NAME}: connected to {} (psm {}) in {:?} (attempt {attempt})",
                target.addr,
                psm,
                t0.elapsed()
            );
            stream = Some(s);
            break;
        }
        debug!("{INNER_NAME}: attempt {attempt} never became writable; reconnecting");
        drop(s);
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    let mut stream = stream.ok_or_else(|| {
        anyhow::anyhow!("couldn't establish a live L2CAP channel to {}", target.addr)
    })?;

    // The opening RequestDataConnection is already sent; await DataConnectionReady.
    // (Stage 0: reading before speaking gets us reset.)
    let mut leftover: Vec<u8> = Vec::new();
    let ready_deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    loop {
        let msg = tokio::select! {
            _ = tokio::time::sleep_until(ready_deadline) => {
                anyhow::bail!("no DataConnectionReady from {} within {:?}", target.addr, HANDSHAKE_TIMEOUT);
            }
            frame = read_frame(&mut stream, &mut leftover) => match frame? {
                Some(m) => m,
                None => anyhow::bail!("{} closed during the data-connection handshake", target.addr),
            },
        };
        if msg == [CMD_RESPONSE_DATA_CONNECTION_READY] {
            break;
        }
        debug!(
            "{INNER_NAME}: pre-ready frame {}",
            hex::encode(&msg[..msg.len().min(16)])
        );
    }

    // Introduce our socket (both sides do this before data flows).
    stream.write_all(&build_intro_frame()).await?;

    let (outbound_side, local_dup) = tokio::io::duplex(64 * 1024);
    tokio::spawn(bridge(stream, local_dup, leftover));
    Ok(MigratableStream::Ble(outbound_side))
}

/// Bridges the L2CAP socket to the duplex the outbound handshake reads/writes:
/// outbound -> `[u32 len][OfflineFrame]` wrapped as `[u32][svc hash][entry]`;
/// phone -> service-hash entries unwrapped back to the duplex (and acked), the
/// client-role twin of `l2cap::serve_weave_messages`.
async fn bridge(mut stream: Stream, local: tokio::io::DuplexStream, mut leftover: Vec<u8>) {
    let (mut local_rd, mut local_wr) = tokio::io::split(local);
    let mut out_buf: Vec<u8> = Vec::new();
    let mut rbuf = [0u8; 2048];

    loop {
        tokio::select! {
            frame = read_frame(&mut stream, &mut leftover) => {
                let msg = match frame {
                    Ok(Some(m)) => m,
                    Ok(None) => break,
                    Err(e) => { debug!("{INNER_NAME}: read error: {e}"); break; }
                };
                if msg.len() < 3 {
                    continue;
                }
                if msg[..3] == [0, 0, 0] {
                    let ctrl = if msg.len() >= 5 && msg[3] == 0x08 { msg[4] } else { 0 };
                    if ctrl == SOCKET_CTRL_DISCONNECTION {
                        debug!("{INNER_NAME}: phone sent DISCONNECTION");
                        break;
                    }
                } else if msg[..3] == SVC_HASH {
                    // Payload is the [u32 len][OfflineFrame] the outbound handler reads.
                    if local_wr.write_all(&msg[3..]).await.is_err() {
                        break;
                    }
                    // Ack the whole message (hash + entry), or the phone's
                    // sender throttles; see l2cap::build_ack_frame.
                    if stream.write_all(&build_ack_frame(msg.len())).await.is_err() {
                        break;
                    }
                } else {
                    debug!("{INNER_NAME}: frame for foreign service {}", hex::encode(&msg[..3]));
                }
            }
            r = local_rd.read(&mut rbuf) => {
                match r {
                    Ok(0) => {
                        // Moved to Wi-Fi (or ended): close the BLE socket the
                        // way the phone does, or its reader waits out a 10 s
                        // timeout before using the new channel (see
                        // SOCKET_DISCONNECTION).
                        let msg = crate::hdl::SOCKET_DISCONNECTION;
                        let mut frame = Vec::with_capacity(4 + msg.len());
                        frame.extend_from_slice(&(msg.len() as u32).to_be_bytes());
                        frame.extend_from_slice(&msg);
                        let _ = stream.write_all(&frame).await;
                        tokio::time::sleep(crate::hdl::DISCONNECT_GRACE).await;
                        debug!("{INNER_NAME}: session moved on; sent DISCONNECTION on BLE");
                        break;
                    }
                    Ok(n) => {
                        out_buf.extend_from_slice(&rbuf[..n]);
                        // Re-frame each complete [u32 len][entry] the outbound side wrote.
                        loop {
                            if out_buf.len() < 4 { break; }
                            let len = u32::from_be_bytes(out_buf[..4].try_into().unwrap()) as usize;
                            if out_buf.len() < 4 + len { break; }
                            let entry: Vec<u8> = out_buf.drain(0..4 + len).collect();
                            let mut frame = Vec::with_capacity(4 + 3 + entry.len());
                            frame.extend_from_slice(&((3 + entry.len()) as u32).to_be_bytes());
                            frame.extend_from_slice(&SVC_HASH);
                            frame.extend_from_slice(&entry);
                            if let Err(e) = stream.write_all(&frame).await {
                                warn!(
                                    "{INNER_NAME}: L2CAP write of {}-byte frame failed: {e}",
                                    frame.len()
                                );
                                return;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
        }
    }
    info!("{INNER_NAME}: BLE send session ended");
}
