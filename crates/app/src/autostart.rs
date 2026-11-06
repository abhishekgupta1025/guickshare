//! "Start at login": an XDG autostart entry that launches GuickShare in the
//! background (tray only, no window).

use std::path::PathBuf;

fn entry_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("autostart").join("guickshare.desktop"))
}

pub fn is_enabled() -> bool {
    entry_path().is_some_and(|p| p.exists())
}

pub fn set_enabled(on: bool) -> std::io::Result<()> {
    let Some(path) = entry_path() else { return Ok(()) };
    if !on {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        };
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(
        &path,
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=GuickShare\n\
         Comment=Receive files from nearby phones\n\
         Exec=guickshare --background\n\
         Icon=guickshare\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
    )
}

/// Started by the autostart entry: stay in the tray, no window.
pub fn launched_in_background() -> bool {
    std::env::args().skip(1).any(|a| a == "--background")
}
