//! One GuickShare per user. The first instance listens on a private Unix
//! socket; a later launch (`guickshare file.png`, "Open with" in a file
//! manager) hands its files to it and exits, instead of starting a second
//! engine that would fight over ports and the Bluetooth adapter.
//!
//! Wire format: file paths as raw bytes, each followed by a NUL. No paths
//! means "just show the window".

use std::io::{Read, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;

pub enum Launch {
    /// We're the running instance; hand-offs from later launches arrive here.
    Primary(async_channel::Receiver<Vec<PathBuf>>),
    /// Another instance took our files; exit.
    Secondary,
}

/// `$XDG_RUNTIME_DIR/guickshare.sock`: per-user and mode 0700, so other
/// users can't reach it.
fn socket_path() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .filter(|d| !d.is_empty())
        .map(|d| PathBuf::from(d).join("guickshare.sock"))
}

/// Sends `files` and waits for the running instance to confirm it took
/// them. No confirmation means it's shutting down (or wedged), not running.
fn hand_off(path: &std::path::Path, files: &[PathBuf]) -> std::io::Result<()> {
    let mut s = UnixStream::connect(path)?;
    let mut msg = Vec::new();
    for f in files {
        msg.extend_from_slice(f.as_os_str().as_bytes());
        msg.push(0);
    }
    s.write_all(&msg)?;
    s.shutdown(std::net::Shutdown::Write)?;
    s.set_read_timeout(Some(std::time::Duration::from_secs(3)))?;
    let mut ack = [0u8; 1];
    s.read_exact(&mut ack)?;
    Ok(())
}

/// Stops taking hand-offs: called when shutdown starts, so a launch during
/// our exit starts a fresh instance instead of handing its files to us.
pub fn release() {
    if let Some(p) = socket_path() {
        let _ = std::fs::remove_file(p);
    }
}

/// Becomes the running instance, or hands `files` to the one already running.
pub fn claim(files: &[PathBuf]) -> Launch {
    let (tx, rx) = async_channel::unbounded();
    let Some(path) = socket_path() else {
        // No runtime dir (unusual session): run without single-instance.
        tracing::warn!("XDG_RUNTIME_DIR unset; not enforcing a single instance");
        return Launch::Primary(rx);
    };
    // A few tries: an instance that is just exiting holds the socket for a
    // moment without confirming.
    for attempt in 0..5 {
        match hand_off(&path, files) {
            Ok(()) => {
                tracing::info!("GuickShare is already running; handed {} file(s) to it", files.len());
                return Launch::Secondary;
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound
                || e.kind() == std::io::ErrorKind::ConnectionRefused => break,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(200 * (attempt + 1))),
        }
    }
    // Nobody listening: a leftover socket from a crash, or none at all.
    let _ = std::fs::remove_file(&path);
    let listener = match UnixListener::bind(&path) {
        Ok(l) => l,
        Err(e) => {
            // Lost a race with another instance starting right now.
            if hand_off(&path, files).is_ok() {
                return Launch::Secondary;
            }
            tracing::warn!("couldn't listen on {}: {e}; not enforcing a single instance", path.display());
            return Launch::Primary(rx);
        }
    };
    std::thread::Builder::new()
        .name("instance".into())
        .spawn(move || {
            for conn in listener.incoming() {
                let Ok(mut conn) = conn else { continue };
                let mut buf = Vec::new();
                // Bounded: a hand-off is a list of paths, not a payload.
                if (&mut conn).take(1 << 20).read_to_end(&mut buf).is_err() {
                    continue;
                }
                let files: Vec<PathBuf> = buf
                    .split(|&b| b == 0)
                    .filter(|p| !p.is_empty())
                    .map(|p| PathBuf::from(std::ffi::OsString::from_vec(p.to_vec())))
                    .collect();
                if tx.send_blocking(files).is_err() {
                    break;
                }
                let _ = conn.write_all(&[1]);
            }
        })
        .ok();
    Launch::Primary(rx)
}

/// Files named on the command line that exist, as absolute paths. Flags are
/// ignored; `--` ends them.
pub fn files_from_args() -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut flags = true;
    for a in std::env::args_os().skip(1) {
        if flags && a == "--" {
            flags = false;
            continue;
        }
        if flags && a.as_bytes().starts_with(b"-") {
            continue;
        }
        // "Open with" may pass file:// URIs despite %F.
        let p = match a.to_str().and_then(|s| s.strip_prefix("file://")) {
            Some(rest) => PathBuf::from(percent_decode(rest)),
            None => PathBuf::from(a),
        };
        if let Ok(abs) = std::fs::canonicalize(&p) {
            out.push(abs);
        }
    }
    out
}

fn percent_decode(s: &str) -> std::ffi::OsString {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Some(v) = std::str::from_utf8(&b[i + 1..i + 3])
                .ok()
                .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            out.push(v);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    std::ffi::OsString::from_vec(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_file_uris() {
        assert_eq!(percent_decode("/home/a/My%20File.png"), "/home/a/My File.png");
        assert_eq!(percent_decode("/x/100%"), "/x/100%");
    }

    #[test]
    fn hands_files_to_a_running_listener() {
        let dir = std::env::temp_dir().join(format!("gs-inst-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let files = vec![PathBuf::from("/tmp/a b.png"), PathBuf::from("/tmp/c")];
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            conn.read_to_end(&mut buf).unwrap();
            conn.write_all(&[1]).unwrap();
            buf
        });
        hand_off(&sock, &files).unwrap();
        assert_eq!(server.join().unwrap(), b"/tmp/a b.png\0/tmp/c\0");
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[cfg(test)]
mod ack_tests {
    use super::*;

    #[test]
    fn no_confirmation_is_not_a_hand_off() {
        let dir = std::env::temp_dir().join(format!("gs-inst-noack-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("s.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        // Accepts and reads, but never confirms: like an instance exiting.
        let server = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            let mut buf = Vec::new();
            let _ = conn.read_to_end(&mut buf);
        });
        assert!(hand_off(&sock, &[]).is_err());
        server.join().unwrap();
        let _ = std::fs::remove_dir_all(dir);
    }
}
