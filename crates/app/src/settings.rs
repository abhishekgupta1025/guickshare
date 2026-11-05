//! Persistent user settings, stored as JSON in the XDG config directory.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    /// Follow the desktop's light/dark preference, live.
    #[default]
    System,
    Light,
    Dark,
}

/// How transfers that start over Bluetooth pick their link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum Connection {
    /// Bluetooth for small files, the shared Wi-Fi if it works, otherwise a
    /// direct Wi-Fi link.
    #[default]
    Automatic,
    /// Never leave Bluetooth.
    Bluetooth,
    /// Only the shared Wi-Fi network; Bluetooth if it doesn't work.
    SameWifi,
    /// Always a direct phone-to-PC Wi-Fi link.
    DirectWifi,
}

impl Connection {
    pub fn to_engine(self) -> rqs_lib::hdl::route::ConnectionPreference {
        use rqs_lib::hdl::route::ConnectionPreference as P;
        match self {
            Connection::Automatic => P::Automatic,
            Connection::Bluetooth => P::BluetoothOnly,
            Connection::SameWifi => P::SameWifi,
            Connection::DirectWifi => P::DirectWifi,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub appearance: Appearance,
    /// Name shown to phones. `None` means "use the hostname".
    pub device_name: Option<String>,
    /// Where received files go. `None` means `~/Downloads`.
    pub download_dir: Option<PathBuf>,
    /// Whether this PC is visible to nearby devices.
    pub visible: bool,
    /// Device names whose incoming transfers are accepted without asking.
    /// Quick Share exposes no stable device identity, so the name is all we have.
    pub trusted_devices: Vec<String>,
    /// Set once the user has added the firewall rule from the app, so the
    /// banner stops nagging. (Reading ufw's rules needs root, so we can't check.)
    pub firewall_rule_added: bool,
    /// Which rule set was added (see `firewall::RULES_VERSION`).
    pub firewall_rules_version: u32,
    /// Closing the window keeps GuickShare running in the tray.
    pub background_on_close: bool,
    /// Link choice for transfers that start over Bluetooth.
    pub connection: Connection,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            appearance: Appearance::System,
            device_name: None,
            download_dir: None,
            visible: true,
            trusted_devices: Vec::new(),
            firewall_rule_added: false,
            firewall_rules_version: 0,
            background_on_close: true,
            connection: Connection::Automatic,
        }
    }
}

impl Settings {
    fn path() -> Option<PathBuf> {
        dirs::config_dir().map(|d| d.join("guickshare").join("settings.json"))
    }

    pub fn load() -> Self {
        let Some(path) = Self::path() else {
            return Self::default();
        };
        match std::fs::read_to_string(&path) {
            Ok(s) => serde_json::from_str(&s).unwrap_or_else(|e| {
                tracing::warn!("Ignoring unreadable settings at {}: {e}", path.display());
                Self::default()
            }),
            Err(_) => Self::default(),
        }
    }

    pub fn save(&self) {
        let Some(path) = Self::path() else { return };
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        match serde_json::to_string_pretty(self) {
            Ok(s) => {
                // Write-then-rename so a crash never leaves a truncated file.
                let tmp = path.with_extension("json.tmp");
                if std::fs::write(&tmp, s).and_then(|_| std::fs::rename(&tmp, &path)).is_err() {
                    tracing::warn!("Couldn't save settings to {}", path.display());
                }
            }
            Err(e) => tracing::warn!("Couldn't serialize settings: {e}"),
        }
    }

    pub fn effective_download_dir(&self) -> PathBuf {
        self.download_dir
            .clone()
            .or_else(dirs::download_dir)
            .or_else(|| dirs::home_dir().map(|h| h.join("Downloads")))
            .unwrap_or_else(|| PathBuf::from("."))
    }

    pub fn is_trusted(&self, name: &str) -> bool {
        self.trusted_devices.iter().any(|n| n == name)
    }
}
