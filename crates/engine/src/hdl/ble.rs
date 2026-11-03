//! "Someone nearby is sharing" listener.
//!
//! Watches for the 0xFE2C beacon a phone broadcasts while its Quick Share
//! sheet is open, and pokes the mDNS server (which can become temporarily
//! visible) and the UI ("turn on visibility to receive").
//!
//! Built on bluer, like every other BLE component. It used to use btleplug;
//! two client libraries running BlueZ discovery in one process starved the
//! bluer recipient scanner (0 device events vs 64-107 alone) and left BlueZ
//! answering "operation already in progress", which broke sending over BLE.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use bluer::{Adapter, AdapterEvent, AddressType, DiscoveryFilter, DiscoveryTransport, Uuid, UuidExt};
use futures::stream::StreamExt;
use tokio::sync::broadcast::Sender;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

const SERVICE_UUID_SHARING: u16 = 0xFE2C;

const INNER_NAME: &str = "BleListener";

// The radio cannot scan and advertise at the same time.
//
// With LL privacy enabled (BlueZ's KernelExperimental UUID
// 15c0a148-c273-11ea-b3de-0242ac130004) the kernel pauses *every* advertising
// instance for as long as an active scan is running, because active scanning
// turns off address resolution and RPA generation depends on it. Even without
// it, one antenna time-shares scanning against advertising and against any live
// connection.
//
// Scanning back-to-back therefore keeps us permanently off the air as a Quick
// Share receiver: the phone lists us from a cached advertisement but has no
// window to connect into. So duty-cycle instead. A phone that is sharing
// repeats its 0xFE2C beacon for as long as its share sheet is open, so a short
// window every few seconds still catches it well within the 10s alert rate
// limit below.
const SCAN_WINDOW: Duration = Duration::from_secs(3);
const SCAN_PAUSE: Duration = Duration::from_secs(7);
/// How often an open window checks whether it should yield the radio.
const YIELD_CHECK: Duration = Duration::from_millis(500);
/// Hard cap on any single D-Bus round-trip: an unbounded await on a wedged
/// BlueZ call would freeze the listener loop for good.
const DBUS_CALL_TIMEOUT: Duration = Duration::from_secs(5);

/// Quick Share seems to emit an LE advert every 10 seconds, so don't alert more
/// often than that.
const ALERT_RATE_LIMIT: Duration = Duration::from_secs(10);

/// Number of things currently asking us to stay off the air (an in-progress
/// GATT session, an outgoing-share advertisement, a recipient scan, ...).
static SCAN_SUPPRESSORS: AtomicUsize = AtomicUsize::new(0);

/// Suppresses this listener's scanning for as long as it is held, so that the
/// advertising, connection or other scan the radio is busy with gets the
/// whole antenna.
#[derive(Debug)]
pub struct BleScanSuppressor(());

impl BleScanSuppressor {
    pub fn new() -> Self {
        SCAN_SUPPRESSORS.fetch_add(1, Ordering::SeqCst);
        Self(())
    }
}

impl Default for BleScanSuppressor {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for BleScanSuppressor {
    fn drop(&mut self) {
        SCAN_SUPPRESSORS.fetch_sub(1, Ordering::SeqCst);
    }
}

pub(crate) fn scanning_suppressed() -> bool {
    SCAN_SUPPRESSORS.load(Ordering::SeqCst) > 0
}

pub struct BleListener {
    adapter: Adapter,
    sender: Sender<()>,
}

impl BleListener {
    pub async fn new(sender: Sender<()>) -> Result<Self, anyhow::Error> {
        let session = bluer::Session::new().await?;
        let adapter = session.default_adapter().await?;
        Ok(Self { adapter, sender })
    }

    pub async fn run(self, ctk: CancellationToken) -> Result<(), anyhow::Error> {
        info!("{INNER_NAME}: service starting");
        let mut last_alert = SystemTime::UNIX_EPOCH;

        loop {
            // Pause between windows (and skip a window entirely while the radio
            // is needed elsewhere).
            tokio::select! {
                _ = ctk.cancelled() => break,
                _ = tokio::time::sleep(SCAN_PAUSE) => {}
            }
            if scanning_suppressed() || self.phone_connected().await {
                // Something else needs the radio, or a phone is connected to us
                // (a Quick Share GATT fetch or transfer in flight: scan windows
                // stretched its ATT round-trips from ~30 ms to ~370 ms, enough to
                // blow the phone-side fetch timeout).
                continue;
            }
            if let Err(e) = self.scan_window(&ctk, &mut last_alert).await {
                debug!("{INNER_NAME}: scan window failed: {e}");
            }
            if ctk.is_cancelled() {
                break;
            }
        }
        info!("{INNER_NAME}: tracker cancelled, breaking");
        Ok(())
    }

    /// One scan window. Discovery stops when the event stream is dropped.
    async fn scan_window(
        &self,
        ctk: &CancellationToken,
        last_alert: &mut SystemTime,
    ) -> Result<(), anyhow::Error> {
        let filter = DiscoveryFilter {
            transport: DiscoveryTransport::Le,
            duplicate_data: true,
            ..Default::default()
        };
        // Best-effort: BlueZ rejects a filter change while a previous
        // discovery is still winding down; the previous filter is the same.
        let _ = tokio::time::timeout(DBUS_CALL_TIMEOUT, self.adapter.set_discovery_filter(filter)).await;
        let mut events = tokio::time::timeout(
            DBUS_CALL_TIMEOUT,
            self.adapter.discover_devices_with_changes(),
        )
        .await
        .map_err(|_| anyhow::anyhow!("start-discovery timed out"))??;

        let sharing = Uuid::from_u16(SERVICE_UUID_SHARING);
        let deadline = Instant::now() + SCAN_WINDOW;
        loop {
            let ev = tokio::select! {
                _ = ctk.cancelled() => break,
                _ = tokio::time::sleep_until(deadline) => break,
                // Yield promptly if a suppressor appears mid-window (a slot-0
                // fetch, weave session, or recipient scan starting).
                _ = tokio::time::sleep(YIELD_CHECK) => {
                    if scanning_suppressed() { break; }
                    continue;
                }
                ev = events.next() => match ev { Some(e) => e, None => break },
            };
            // `discover_devices_with_changes` re-emits DeviceAdded whenever a
            // known device's properties (its service data) change, so this also
            // catches a beacon from a device BlueZ already had cached.
            let AdapterEvent::DeviceAdded(addr) = ev else { continue };
            let Ok(dev) = self.adapter.device(addr) else { continue };
            let Ok(Some(sd)) = dev.service_data().await else { continue };
            if let Some(data) = sd.get(&sharing)
                && self.alert(last_alert)
            {
                debug!("{INNER_NAME}: A device ({addr}) is sharing ({}) nearby", hex::encode(data));
            }
        }
        Ok(())
    }

    /// Is a phone currently connected to us over LE?
    ///
    /// Phones use resolvable private addresses: type Random with the top two
    /// bits of the most significant octet reading 0b01. Static-random gadgets
    /// (mice, pads) read 0b11 there and public-address devices are excluded by
    /// the type, so neither keeps this true while idle-connected.
    async fn phone_connected(&self) -> bool {
        tokio::time::timeout(DBUS_CALL_TIMEOUT, self.phone_connected_inner())
            .await
            .unwrap_or(false)
    }

    async fn phone_connected_inner(&self) -> bool {
        let Ok(addrs) = self.adapter.device_addresses().await else {
            return false;
        };
        for addr in addrs {
            let Ok(dev) = self.adapter.device(addr) else { continue };
            if !dev.is_connected().await.unwrap_or(false) {
                continue;
            }
            if dev.address_type().await.ok() == Some(AddressType::LeRandom) && addr.0[0] & 0xC0 == 0x40 {
                return true;
            }
        }
        false
    }

    /// Pokes the mDNS server so it re-announces us, at most once per
    /// [`ALERT_RATE_LIMIT`]. Returns whether the alert was actually sent.
    fn alert(&self, last_alert: &mut SystemTime) -> bool {
        let now = SystemTime::now();
        // A clock that went backwards shouldn't wedge the listener, so treat an
        // un-orderable pair of timestamps as "long enough ago".
        if matches!(now.duration_since(*last_alert), Ok(d) if d <= ALERT_RATE_LIMIT) {
            return false;
        }
        *last_alert = now;
        // The only receivers are the mDNS server and the UI; if they're gone
        // there's nothing to poke, but that's no reason to stop listening.
        self.sender.send(()).is_ok()
    }
}
