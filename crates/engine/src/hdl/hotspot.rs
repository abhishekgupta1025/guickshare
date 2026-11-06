//! Temporary Wi-Fi networks for the bandwidth upgrade when the phone and PC
//! share no LAN: either we host a hotspot (the phone asks the *sender* to host,
//! as Quick Share for Windows does) or we join the phone's Wi-Fi Direct group.
//!
//! Hardening over the original open-quickshare implementation:
//! - The Wi-Fi password never appears on a command line (where any local
//!   process could read it from `/proc/*/cmdline`). Profiles are created with
//!   `psk-flags=2` (never stored) and the secret is handed to NetworkManager
//!   through a 0600 file in `$XDG_RUNTIME_DIR` that is removed immediately.
//! - Profiles are in-memory only (`save no`): nothing lands in
//!   `/etc/NetworkManager/system-connections`, and [`cleanup_stale`] removes
//!   leftovers from a crashed run at startup.
//! - Unmanaged Wi-Fi interfaces are never picked.
//! - Teardown in `Drop` doesn't stall the async runtime's worker threads.
use std::io::Write;
use std::net::Ipv4Addr;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;

use rand::Rng;
use tokio::process::Command;

const CON_NAME: &str = "guickshare-hotspot";
const JOIN_CON_NAME: &str = "guickshare-join";
/// Fixed listener port on the hotspot, so a firewall rule can be added once.
pub const HOTSPOT_TCP_PORT: u16 = 61812;

/// Runs a blocking teardown command from `Drop` without stalling a tokio
/// worker thread (and without panicking on a current-thread runtime).
fn run_blocking_teardown(f: impl FnOnce()) {
    match tokio::runtime::Handle::try_current() {
        Ok(h) if h.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

fn nmcli_blocking(args: &[&str]) {
    let _ = std::process::Command::new("nmcli").args(args).output();
}

/// Removes profiles left behind by a previous run that didn't exit cleanly
/// (crash, SIGKILL, power loss). Safe to call any time no transfer is active.
pub async fn cleanup_stale() {
    for name in [CON_NAME, JOIN_CON_NAME] {
        if nmcli(&["connection", "delete", name]).await.is_ok() {
            warn!("Removed a stale '{name}' network profile from a previous run");
        }
    }
}

/// A live hotspot; dropping it tears the network down (and NetworkManager
/// then reconnects the interface to its previous network).
pub struct HotspotGuard {
    pub ssid: String,
    pub password: String,
    pub gateway: Ipv4Addr,
    pub frequency: i32,
}

impl std::fmt::Debug for HotspotGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the password.
        f.debug_struct("HotspotGuard")
            .field("ssid", &self.ssid)
            .field("gateway", &self.gateway)
            .field("frequency", &self.frequency)
            .finish_non_exhaustive()
    }
}

impl Drop for HotspotGuard {
    fn drop(&mut self) {
        // `delete` also deactivates an active connection.
        run_blocking_teardown(|| nmcli_blocking(&["connection", "delete", CON_NAME]));
        info!("Hotspot: '{}' torn down", self.ssid);
    }
}

/// A temporary membership of a peer-hosted network (the phone's Wi-Fi Direct
/// group / hotspot); dropping it leaves that network and restores the previous
/// Wi-Fi connection.
pub struct JoinGuard {
    ssid: String,
    prior: Option<String>,
}

impl std::fmt::Debug for JoinGuard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("JoinGuard")
            .field("ssid", &self.ssid)
            .finish_non_exhaustive()
    }
}

impl Drop for JoinGuard {
    fn drop(&mut self) {
        let prior = self.prior.clone();
        run_blocking_teardown(move || {
            nmcli_blocking(&["connection", "delete", JOIN_CON_NAME]);
            if let Some(prior) = &prior {
                nmcli_blocking(&["connection", "up", "id", prior]);
            }
        });
        info!("Join: left '{}'", self.ssid);
    }
}

/// A secret file NetworkManager reads via `passwd-file`; removed on drop.
struct SecretFile(PathBuf);

impl SecretFile {
    fn new(psk: &str) -> Result<Self, anyhow::Error> {
        // $XDG_RUNTIME_DIR is a per-user tmpfs with mode 0700; fall back to the
        // temp dir, still with a 0600, create-new file.
        let dir = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        let tag: String = {
            let mut rng = rand::rng();
            (0..12)
                .map(|_| rng.sample(rand::distr::Alphanumeric) as char)
                .collect()
        };
        let path = dir.join(format!("guickshare-{tag}.psk"));
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)?;
        writeln!(f, "802-11-wireless-security.psk:{psk}")?;
        Ok(Self(path))
    }

    fn path(&self) -> &str {
        self.0.to_str().unwrap_or_default()
    }
}

impl Drop for SecretFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Picks the Wi-Fi interface NetworkManager actually manages, preferring a
/// connected one. Unmanaged interfaces (e.g. a virtual AP left by another
/// tool) are skipped.
async fn wifi_interface() -> Result<String, anyhow::Error> {
    let devs = nmcli(&["-t", "-f", "DEVICE,TYPE,STATE", "device"]).await?;
    let candidates: Vec<(&str, &str)> = devs
        .lines()
        .filter_map(|l| {
            let mut it = l.split(':');
            let (dev, ty, state) = (it.next()?, it.next()?, it.next()?);
            (ty == "wifi" && state != "unmanaged" && state != "unavailable").then_some((dev, state))
        })
        .collect();
    candidates
        .iter()
        .find(|(_, s)| s.starts_with("connected"))
        .or_else(|| candidates.first())
        .map(|(d, _)| d.to_string())
        .ok_or_else(|| anyhow::anyhow!("no usable Wi-Fi interface (is Wi-Fi turned on?)"))
}

async fn wait_for_ipv4(ifname: &str, tries: u32, every_ms: u64) -> Option<Ipv4Addr> {
    for _ in 0..tries {
        if let Ok(out) = nmcli(&["-g", "IP4.ADDRESS", "device", "show", ifname]).await
            && let Some(ip) = out
                .split('/')
                .next()
                .and_then(|s| s.trim().parse::<Ipv4Addr>().ok())
        {
            return Some(ip);
        }
        tokio::time::sleep(std::time::Duration::from_millis(every_ms)).await;
    }
    None
}

/// Joins a peer-hosted Wi-Fi network (the phone's Wi-Fi Direct group appears
/// as a WPA2 AP) and waits for an address. Takes the Wi-Fi interface off its
/// current network for the duration; the guard restores it on drop.
pub async fn join_wifi(ssid: &str, password: &str) -> Result<JoinGuard, anyhow::Error> {
    let ifname = wifi_interface().await?;

    // Remember the current Wi-Fi connection so it can be restored afterwards.
    let suffix = format!(":{ifname}");
    let prior = nmcli(&["-t", "-f", "NAME,DEVICE", "connection", "show", "--active"])
        .await
        .ok()
        .and_then(|out| {
            out.lines()
                .find_map(|l| l.strip_suffix(suffix.as_str()).map(str::to_owned))
        });

    let _ = nmcli(&["connection", "delete", JOIN_CON_NAME]).await;
    nmcli(&[
        "connection", "add", "save", "no",
        "type", "wifi", "ifname", &ifname, "con-name", JOIN_CON_NAME,
        "autoconnect", "no", "ssid", ssid,
        "802-11-wireless.hidden", "yes",
        "wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.psk-flags", "2",
    ])
    .await?;
    let guard = JoinGuard {
        ssid: ssid.to_string(),
        prior,
    };
    let secret = SecretFile::new(password)?;

    // The group's beacon can take a moment to appear; retry the join.
    let mut last_err = None;
    for attempt in 1..=5u8 {
        let _ = nmcli(&["device", "wifi", "rescan", "ifname", &ifname]).await;
        tokio::time::sleep(std::time::Duration::from_millis(1200)).await;
        match nmcli(&[
            "--wait", "20", "connection", "up", "id", JOIN_CON_NAME, "passwd-file", secret.path(),
        ])
        .await
        {
            Ok(_) => {
                last_err = None;
                break;
            }
            Err(e) => {
                debug!("Join: attempt {attempt} to join '{ssid}' failed: {e}");
                last_err = Some(e);
            }
        }
    }
    drop(secret);
    if let Some(e) = last_err {
        drop(guard); // restores the prior connection
        anyhow::bail!("couldn't join '{ssid}': {e}");
    }

    // Wait for an IPv4 address (DHCP from the phone).
    if wait_for_ipv4(&ifname, 25, 400).await.is_some() {
        info!("Join: on '{ssid}'");
        return Ok(guard);
    }
    drop(guard);
    anyhow::bail!("joined '{ssid}' but got no address")
}

async fn nmcli(args: &[&str]) -> Result<String, anyhow::Error> {
    let out = Command::new("nmcli").args(args).output().await?;
    if !out.status.success() {
        // Arguments never contain secrets, so they're safe to log.
        anyhow::bail!(
            "nmcli {args:?} failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

/// Brings up a WPA2 hotspot on the Wi-Fi interface and returns its live
/// credentials. Single-channel radios are taken off their current network for
/// the duration; NetworkManager reconnects them after teardown.
pub async fn start_hotspot() -> Result<HotspotGuard, anyhow::Error> {
    let ifname = wifi_interface().await?;

    // Scoped: ThreadRng is !Send and must not live across an await.
    let (ssid, password) = {
        let mut rng = rand::rng();
        let suffix: String = (0..2)
            .map(|_| rng.sample(rand::distr::Alphanumeric) as char)
            .collect();
        let password: String = (0..16)
            .map(|_| rng.sample(rand::distr::Alphanumeric) as char)
            .collect();
        // P2P-style name; the phone treats it as the group to join.
        (format!("DIRECT-{suffix}-guickshare"), password)
    };

    // 5 GHz first: 2.4 GHz shares the band with Bluetooth, and on a combined
    // Wi-Fi + Bluetooth chip (rtw89 here) that slowed phones joining (up to
    // 27 s) and once dropped the BLE link mid-upgrade. Channel 36 is a
    // non-DFS channel allowed for hotspots in most regions. 2.4 GHz is the
    // fallback if the card or regulatory domain won't host on 5 GHz.
    // A/B on an S22 Ultra (4 runs each, 2026-11-06): both bands joined in
    // ~4.4 s and finished 2 MB in ~10 s; 5 GHz keeps hotspot traffic out of
    // Bluetooth's band.
    // 80 MHz first: NetworkManager's "auto" width means the narrowest, and
    // at 20 MHz the link (Wi-Fi 6, 2 streams, ~200-270 Mbit/s) capped
    // transfers at ~9-13 MB/s with the CPU mostly idle. Older NetworkManager
    // (no channel-width) or a card that refuses 80 MHz falls through.
    let plan: &[(&str, Option<&str>, Option<&str>)] =
        &[("a", Some("36"), Some("80mhz")), ("a", Some("36"), None), ("bg", None, None)];
    let mut last_err = None;
    let mut up = None;
    for (band, channel, width) in plan {
        match bring_up(&ifname, &ssid, &password, band, *channel, *width).await {
            Ok(r) => {
                up = Some(r);
                break;
            }
            Err(e) => {
                warn!("Hotspot: couldn't host on band '{band}' (width {width:?}): {e}");
                last_err = Some(e);
            }
        }
    }
    let Some((guard, gateway)) = up else {
        return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("no hotspot band to try")));
    };

    // Operating frequency (MHz) for the credentials; best-effort.
    let mut frequency = guard.frequency;
    if let Ok(o) = Command::new("iw").args(["dev", &ifname, "info"]).output().await {
        let s = String::from_utf8_lossy(&o.stdout).into_owned();
        if let Some(pos) = s.find(" MHz") {
            let head = &s[..pos];
            if let Some(start) = head.rfind(|c: char| !c.is_ascii_digit())
                && let Ok(f) = head[start + 1..].parse::<i32>()
            {
                frequency = f;
            }
        }
    }

    info!("Hotspot: '{ssid}' up on {ifname}, gateway {gateway}, freq {frequency} MHz");

    let mut guard = guard;
    guard.gateway = gateway;
    guard.frequency = frequency;
    Ok(guard)
}

/// Defines and activates the hotspot on one band, returning its guard and
/// our gateway address. On failure the guard's drop removes the definition.
async fn bring_up(
    ifname: &str,
    ssid: &str,
    password: &str,
    band: &str,
    channel: Option<&str>,
    width: Option<&str>,
) -> Result<(HotspotGuard, Ipv4Addr), anyhow::Error> {
    // Drop any stale instance, then define and bring up the hotspot.
    let _ = nmcli(&["connection", "delete", CON_NAME]).await;
    let mut args = vec![
        "connection", "add", "save", "no",
        "type", "wifi", "ifname", ifname, "con-name", CON_NAME,
        "autoconnect", "no", "ssid", ssid,
        "802-11-wireless.mode", "ap", "802-11-wireless.band", band,
        "ipv4.method", "shared", "ipv6.method", "disabled",
        "wifi-sec.key-mgmt", "wpa-psk", "wifi-sec.proto", "rsn",
        "wifi-sec.pairwise", "ccmp", "wifi-sec.group", "ccmp",
        "wifi-sec.psk-flags", "2",
    ];
    if let Some(ch) = channel {
        args.extend(["802-11-wireless.channel", ch]);
    }
    if let Some(w) = width {
        args.extend(["802-11-wireless.channel-width", w]);
    }
    nmcli(&args).await?;
    let guard = HotspotGuard {
        ssid: ssid.to_string(),
        password: password.to_string(),
        gateway: Ipv4Addr::UNSPECIFIED,
        frequency: if band == "a" { 5180 } else { 2437 },
    };
    {
        let secret = SecretFile::new(password)?;
        nmcli(&["--wait", "20", "connection", "up", "id", CON_NAME, "passwd-file", secret.path()])
            .await?;
    }
    // Our address on the hotspot (the DHCP gateway) appears once activation
    // completes.
    let Some(gateway) = wait_for_ipv4(ifname, 20, 300).await else {
        drop(guard);
        anyhow::bail!("hotspot came up without an IPv4 gateway");
    };
    Ok((guard, gateway))
}
