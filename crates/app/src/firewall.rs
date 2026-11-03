//! Firewall detection and a one-click rule for the two fixed Quick Share ports.
//!
//! open-quickshare listened on a random LAN port and only documented a manual
//! firewalld command. Here both ports are fixed, ufw and firewalld are detected,
//! and the rule is added through `pkexec` (the desktop's polkit password
//! prompt), never with stored credentials.

use std::process::Command;

/// TCP port for same-network (mDNS) transfers.
pub const LAN_TCP_PORT: u16 = 61811;
/// TCP port the engine listens on when it hosts a hotspot.
pub const HOTSPOT_TCP_PORT: u16 = rqs_lib::hdl::HOTSPOT_TCP_PORT;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Firewall {
    Ufw,
    Firewalld,
    None,
}

impl Firewall {
    pub fn name(self) -> &'static str {
        match self {
            Firewall::Ufw => "ufw",
            Firewall::Firewalld => "firewalld",
            Firewall::None => "none",
        }
    }
}

fn unit_active(unit: &str) -> bool {
    Command::new("systemctl")
        .args(["is-active", "--quiet", unit])
        .status()
        .is_ok_and(|s| s.success())
}

/// Detects an active firewall without needing root.
pub fn detect() -> Firewall {
    if unit_active("firewalld") {
        Firewall::Firewalld
    } else if unit_active("ufw") {
        Firewall::Ufw
    } else {
        Firewall::None
    }
}

/// Adds permanent rules for both ports. Blocks until the user answers the
/// polkit prompt, so call it off the UI thread.
pub fn allow_ports(fw: Firewall) -> Result<(), String> {
    let lan = LAN_TCP_PORT.to_string();
    let hot = HOTSPOT_TCP_PORT.to_string();
    let script = match fw {
        Firewall::Ufw => format!(
            "ufw allow proto tcp to any port {lan} comment 'Quick Share (LAN)' && \
             ufw allow proto tcp to any port {hot} comment 'Quick Share (hotspot)'"
        ),
        // The hotspot interface lands in NetworkManager's `nm-shared` zone.
        Firewall::Firewalld => format!(
            "firewall-cmd --permanent --add-port={lan}/tcp && \
             firewall-cmd --permanent --zone=nm-shared --add-port={hot}/tcp && \
             firewall-cmd --reload"
        ),
        Firewall::None => return Ok(()),
    };
    let out = Command::new("pkexec")
        .args(["sh", "-c", &script])
        .output()
        .map_err(|e| format!("couldn't run pkexec: {e}"))?;
    match out.status.code() {
        Some(0) => Ok(()),
        // pkexec: 126 = dismissed / not authorized, 127 = auth failed.
        Some(126) | Some(127) => Err("Authorization was cancelled.".into()),
        _ => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
    }
}
