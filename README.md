# GuickShare

A Quick Share-compatible client for Linux. Send and receive files with Android
phones (and Quick Share for Windows) using the phone's built-in sharing, with
nothing to install on the phone. Works over the same Wi-Fi network, and over
Bluetooth LE with a Wi-Fi Direct / hotspot upgrade when there is no shared
network.

GuickShare is an independent project, not affiliated with or endorsed by
Google. "Quick Share" is a trademark of Google LLC and is used here only to
describe compatibility.

- **Frontend:** [GPUI](https://github.com/zed-industries/zed) via
  [gpui-kit](https://gpui-kit.com) 0.9: native GPU-rendered UI, no WebKit.
- **Engine:** `crates/engine`, vendored from
  [open-quickshare](https://github.com/ignotusbucius/open-quickshare)
  (itself built on [rquickshare](https://github.com/Martichou/rquickshare)),
  with the security and robustness fixes listed below. See
  `crates/engine/VENDORED.md`.

## Changes from the upstream engine

Security:
- **Path traversal on receive fixed.** Incoming file names were joined to the
  download directory unchecked, so a sender could write anywhere the user can
  (`../` or an absolute path). Names are now reduced to a single safe
  component; files are created with `create_new` (no overwrite, no symlink
  follow), and duplicate names within a transfer are de-conflicted.
- **Malformed-peer panics removed:** invalid P-256 keys, negative or
  over-declared payload sizes, and out-of-order UKEY2 messages now fail the
  session instead of panicking.
- **Wi-Fi passwords never on the command line.** Hotspot/join profiles use
  `psk-flags=2` and receive the secret via a 0600 `passwd-file` in
  `$XDG_RUNTIME_DIR`. Profiles are in-memory only (`save no`) and stale ones
  from a crashed run are removed at startup.

Robustness:
- Fixed LAN port (61811) so firewall rules can target it, with fallback.
- ufw **and** firewalld detected; one-click rule via the polkit prompt.
- Bluetooth state detected; BLE services are skipped cleanly when it's off,
  with an in-app "Turn on" button.
- Unmanaged Wi-Fi interfaces are never used for hotspots.
- Network teardown no longer blocks async worker threads.
- Auto-accept from trusted (name-matched) devices is capped at 1 GB.
- Logs are kept in `~/.local/state/guickshare/` (5 days).

## Build

```sh
cargo build --release
./target/release/guickshare
```

Needs: Rust 1.88+, BlueZ 5, NetworkManager (`nmcli`), Vulkan-capable GPU
drivers, and the usual X11/Wayland dev libraries (xkbcommon, wayland,
fontconfig, freetype).

## Known limitations

- Interop has been validated upstream only on Pixel phones and Quick Share for
  Windows. Samsung's Quick Share is a modified fork; reports welcome.
- "Everyone" visibility only. Contacts / Your-devices modes need Google-account
  certificates a third-party client can't obtain.
- Hosting a hotspot briefly takes a single-radio PC off its Wi-Fi network.
- No system tray or desktop notifications yet.

## AI-assisted development

Parts of GuickShare, including the GPUI frontend and the engine security
fixes, were written with [Claude](https://www.anthropic.com/claude)
(Anthropic) under the maintainer's direction. The path-traversal issue in the
upstream engine was found during that work. Commits with AI involvement carry
a `Co-Authored-By: Claude` trailer.

## License

GPL-3.0-only (inherited from the engine). The `.proto` files in `crates/engine/src/proto_src` are Copyright Google LLC under Apache-2.0, which is GPL-3.0-compatible; their headers are kept.
