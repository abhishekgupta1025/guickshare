//! How a transfer picks its link, and why: the user's connection preference,
//! the memory of networks that block phone-to-PC connections, and the notes
//! the UI shows to explain each choice.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU8, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// The user's choice of link for transfers that start over Bluetooth (no
/// shared network found, or the phone came to us over BLE).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ConnectionPreference {
    /// Bluetooth for small payloads, the shared Wi-Fi if it works, otherwise a
    /// direct Wi-Fi link.
    #[default]
    Automatic,
    /// Never leave Bluetooth. Slow (~25 KB/s), but this PC stays on its Wi-Fi.
    BluetoothOnly,
    /// Only the shared Wi-Fi network; stay on Bluetooth if it doesn't work.
    SameWifi,
    /// Always a direct phone-to-PC Wi-Fi link, even when a network is shared.
    DirectWifi,
}

static PREFERENCE: AtomicU8 = AtomicU8::new(0);

pub fn set_connection_preference(p: ConnectionPreference) {
    PREFERENCE.store(p as u8, Ordering::Relaxed);
}

pub fn connection_preference() -> ConnectionPreference {
    match PREFERENCE.load(Ordering::Relaxed) {
        1 => ConnectionPreference::BluetoothOnly,
        2 => ConnectionPreference::SameWifi,
        3 => ConnectionPreference::DirectWifi,
        _ => ConnectionPreference::Automatic,
    }
}

/// Why a transfer is on the link it's on, for the UI to explain.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteNote {
    /// Small payload: Bluetooth finishes it before Wi-Fi could be set up.
    SmallPayload,
    /// The user chose Bluetooth only.
    PreferBluetooth,
    /// The user chose the shared Wi-Fi only, and it didn't work.
    SameWifiUnavailable,
    /// The user chose a direct Wi-Fi link.
    PreferDirect,
    /// This network blocked phone-to-PC connections in recent transfers, so
    /// the shared Wi-Fi was skipped.
    NetworkBlockedBefore,
    /// The shared Wi-Fi was tried and didn't work this time.
    SameWifiFailed,
    /// No shared network with the phone.
    NoSharedNetwork,
}

// ---------------------------------------------------------------------------
// Networks that block phone-to-PC connections (e.g. guest Wi-Fi with client
// isolation). A failure counts only when the phone said it was on this PC's
// subnet: then the network itself got in the way, not a phone that was off
// Wi-Fi for a moment (its share sheet often drops Wi-Fi briefly). One per
// transfer, two needed before the shared Wi-Fi is skipped, forgotten after
// 30 minutes or on any successful same-network transfer.

/// Failures needed before the shared Wi-Fi is skipped.
const BLOCK_THRESHOLD: u32 = 2;
/// How long failures are remembered.
const BLOCK_MEMORY: Duration = Duration::from_secs(30 * 60);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Strikes {
    count: u32,
    last: SystemTime,
}

static BLOCKED: std::sync::LazyLock<std::sync::Mutex<HashMap<[u8; 3], Strikes>>> =
    std::sync::LazyLock::new(|| std::sync::Mutex::new(load()));

/// This PC's network, by its /24.
pub(crate) fn network_key() -> Option<[u8; 3]> {
    crate::utils::local_ipv4().map(|ip| [ip[0], ip[1], ip[2]])
}

fn fresh(s: &Strikes, now: SystemTime) -> bool {
    now.duration_since(s.last).is_ok_and(|age| age < BLOCK_MEMORY)
}

/// Records a failed same-network upgrade on this network.
pub(crate) fn record_lan_failure() {
    let (Some(key), Ok(mut map)) = (network_key(), BLOCKED.lock()) else { return };
    let now = SystemTime::now();
    let count = match map.get(&key) {
        Some(s) if fresh(s, now) => s.count + 1,
        _ => 1,
    };
    map.insert(key, Strikes { count, last: now });
    info!("BWU: same-network upgrade failure {count}/{BLOCK_THRESHOLD} recorded for this network");
    save(&map);
}

/// A same-network upgrade worked: this network doesn't block.
pub(crate) fn record_lan_success() {
    let (Some(key), Ok(mut map)) = (network_key(), BLOCKED.lock()) else { return };
    if map.remove(&key).is_some() {
        save(&map);
    }
}

/// The shared Wi-Fi should be skipped on this network.
pub(crate) fn network_blocks_lan() -> bool {
    let (Some(key), Ok(map)) = (network_key(), BLOCKED.lock()) else { return false };
    map.get(&key)
        .is_some_and(|s| s.count >= BLOCK_THRESHOLD && fresh(s, SystemTime::now()))
}

/// Networks currently skipped, as `a.b.c.0/24`, for the settings screen.
pub fn blocking_networks() -> Vec<String> {
    let Ok(map) = BLOCKED.lock() else { return Vec::new() };
    let now = SystemTime::now();
    let mut v: Vec<String> = map
        .iter()
        .filter(|(_, s)| s.count >= BLOCK_THRESHOLD && fresh(s, now))
        .map(|(k, _)| format!("{}.{}.{}.0/24", k[0], k[1], k[2]))
        .collect();
    v.sort();
    v
}

/// Forget all recorded failures: the next transfer tries the shared Wi-Fi.
pub fn forget_blocking_networks() {
    if let Ok(mut map) = BLOCKED.lock() {
        map.clear();
        save(&map);
    }
}

/// `$XDG_STATE_HOME/guickshare/lan-failures` (default `~/.local/state/...`),
/// next to the app's logs.
fn path() -> Option<std::path::PathBuf> {
    let base = std::env::var_os("XDG_STATE_HOME")
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| std::path::PathBuf::from(h).join(".local/state")))?;
    Some(base.join("guickshare").join("lan-failures"))
}

/// `a.b.c <count> <unix seconds>` per line. The older two-field form
/// (`a.b.c <unix seconds>`) reads as one failure. Malformed or expired lines
/// are dropped.
fn parse(text: &str, now: SystemTime) -> HashMap<[u8; 3], Strikes> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split_whitespace().collect();
        let (net, count, secs) = match fields.as_slice() {
            [net, secs] => (*net, Some(1), *secs),
            [net, count, secs] => (*net, count.parse().ok(), *secs),
            _ => continue,
        };
        let octets: Vec<u8> = net.split('.').filter_map(|o| o.parse().ok()).collect();
        let (Ok(key), Some(count), Ok(secs)) = (<[u8; 3]>::try_from(octets), count, secs.parse::<u64>())
        else {
            continue;
        };
        let s = Strikes { count, last: UNIX_EPOCH + Duration::from_secs(secs) };
        if fresh(&s, now) {
            map.insert(key, s);
        }
    }
    map
}

fn format(map: &HashMap<[u8; 3], Strikes>) -> String {
    let mut out = String::new();
    for (k, s) in map {
        if let Ok(d) = s.last.duration_since(UNIX_EPOCH) {
            out.push_str(&format!("{}.{}.{} {} {}\n", k[0], k[1], k[2], s.count, d.as_secs()));
        }
    }
    out
}

fn load() -> HashMap<[u8; 3], Strikes> {
    path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|t| parse(&t, SystemTime::now()))
        .unwrap_or_default()
}

fn save(map: &HashMap<[u8; 3], Strikes>) {
    let Some(path) = path() else { return };
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    if let Err(e) = std::fs::write(&path, format(map)) {
        debug!("couldn't save {}: {e}", path.display());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_new_and_old_lines_and_drops_expired_or_bad() {
        let now = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        let mut map = HashMap::new();
        map.insert([10, 145, 85], Strikes { count: 2, last: now - Duration::from_secs(60) });
        let mut text = format(&map);
        text.push_str("172.16.0 1799999900\n"); // old format: one failure
        text.push_str("192.168.1 3 1799990000\n"); // 10 000 s old: expired
        text.push_str("garbage\n1.2.3.4 1 5\n");
        let back = parse(&text, now);
        assert_eq!(back.len(), 2);
        assert_eq!(back[&[10, 145, 85]].count, 2);
        assert_eq!(back[&[172, 16, 0]].count, 1);
    }

    #[test]
    fn preference_round_trips() {
        for p in [
            ConnectionPreference::BluetoothOnly,
            ConnectionPreference::SameWifi,
            ConnectionPreference::DirectWifi,
            ConnectionPreference::Automatic,
        ] {
            set_connection_preference(p);
            assert_eq!(connection_preference(), p);
        }
    }
}
