# GuickShare development notes

Status and findings as of 2026-11-05 (testing against a Samsung Galaxy S22
Ultra, Android 16, Quick Share 13.8.53, Play Services 26.43.30, on CachyOS /
COSMIC, rtw89 Wi-Fi+BT).

## What works (verified with checksums)

| Scenario | Result |
|---|---|
| Phone -> PC, shared Wi-Fi | 300 MB, ~6.9 MB/s (release) |
| PC -> phone, shared Wi-Fi | 20 MB |
| Phone -> PC, no shared network (BLE, then our hotspot) | 300 MB, ~3.5-4.7 MB/s on the hotspot leg |
| PC -> phone, no shared network (BLE GATT, then our hotspot) | 20 MB, 3 of the last 4 runs |
| Cancel from phone | Cancelled state, partial file deleted |
| Tray accept on COSMIC, background mode, notifications | works |
| Phone -> PC, 2 MB, no shared network (guest Wi-Fi), 2026-11-05 | request 0.6-1.0 s after connect; 12-26 s tap-to-done (was 69 s); swap to Wi-Fi 0.1-0.3 s |
| PC -> phone, 2 MB, no shared network, phone in background, 2026-11-05 | 3/3 OK, 11-14 s incl. handshake (plus 17-52 s to discover the phone) |
| Phone -> PC, 2 MB, no shared network, 2026-11-06 | 10.1-13.6 s tap-to-done (one 23.7 s: phone took 16.6 s to join the hotspot); no BLE drain |
| Phone -> PC, 64 KB, 2026-11-06 | 3.8 s over BLE, no hotspot |
| PC -> phone, start to connected, phone idle 60 s, 2026-11-06 | 3.0-4.0 s with 4 nudge instances (was 8.4-15.6 s), 7/7 OK |
| Phone -> PC, 64 KB, BLE only (`GUICKSHARE_NO_BWU=1`) | 2.4 s, ~27 KB/s over L2CAP |

## Hard-won protocol facts (from the phone's own logcat)

- Samsung/Android 16 mDNS adverts are often "hidden" (17-byte endpoint info,
  no name), even in Everyone mode. Upstream dropped them.
- In the background the phone sends only a non-connectable, nameless BLE
  beacon and listens on Bluetooth Classic. Our Fast Init nudge (0xFE2C)
  switches it to MIDGROUND / EVERYONE with a connectable v2 *header* advert:
  base64 (standard OR URL-safe), PSM 0, real advert in GATT slot
  characteristics `00000000-0000-3000-8000-00000000000n`.
- The phone hosts TWO 0xFEF3 GATT services (advert slots / weave socket);
  read characteristics from all of them.
- With PSM 0 the data channel is the GATT "weave" socket (MultiplexBleSocket).
- Role switch: label our access point WIFI_HOTSPOT. Labelled WIFI_DIRECT,
  Samsung joins with real Wi-Fi P2P and times out.
- After a channel switch the phone keeps reading the old BLE channel for a
  fixed ~10 s ("Closed BlockingQueueStream"), even after a clean socket
  DISCONNECTION. Writes block that long; stall limit is now 45 s.
- The phone pauses BLE payload while an upgrade negotiation is in flight,
  and holds back the transfer request (file list) for ~20-25 s after connect
  regardless of our offers (cause not yet found).
- BANDWIDTH_UPGRADE_RETRY (frame 12) is sent by Android; handle it.
- **Phone "slow mode" (the old 1.4 KB/s and 20-25 s request delay).** Play
  Services can get into a state where every message the phone *sends* on
  the BLE socket takes exactly 2 s (logcat: `wrote ConnectionRequestFrame`,
  `wrote UKEY2 Message 1` 2 s apart). The handshake is ~12 messages, so the
  request appears ~24 s late. It survives a phone Bluetooth restart and our
  app/build changes; `adb shell am force-stop com.google.android.gms` clears
  it at once. On 2026-11-05 it began right after a session that died with a
  garbled frame ("implausible frame length"), which a cancel-unsafe read
  caused (fixed, see below). Not yet proven to be the only trigger.
- BLE link itself is fine: the phone sets 7.5-15 ms intervals, latency 0,
  251-byte data length; L2CAP credits are plentiful. Not the bottleneck.
- PACKET_ACK value: the phone acks the whole message after the socket's u32
  prefix, i.e. `[3-byte hash][u32 len][OfflineFrame]` (btmon: our 124-byte
  message -> ack 124). We now match it byte for byte (unit test).
- `MultiplexBleSocketImpl ... received an unexpected intro packet as a client
  socket` is logged for our INTRODUCTION in fast and slow sessions alike;
  harmless as far as measured.
- The phone holds back the transfer request while a bandwidth-upgrade offer
  is in flight, so offers now go out only after the Introduction arrives.
- **Post-switch 10 s stall (fixed 2026-11-05).** After SAFE_TO_CLOSE the
  phone closes its BLE input stream, which waits until its BLE read loop
  exits. That only happens when the loop receives a DISCONNECTION; without
  one it times out after exactly 10 s (`Closed BlockingQueueStream`). Our
  socket-level DISCONNECTION was `00 00 00 08 02` with no
  `disconnection { service_id_hash }` submessage, and the phone (multiplexed
  BLE sockets, routed per service) dropped it. The phone's own is
  `00 00 00 08 02 1a 05 0a 03 fc9f5e`; sending exactly that got swap-to-done
  down to 0.1-0.4 s. Keep the plaintext DISCONNECTION OfflineFrame as well:
  without it the swap took 2.2 s. Leaving BLE open for the phone to close
  doesn't help (still 10 s).
- Upgrade drain: the phone sends LAST_WRITE right after switching, but it
  queues behind payload already handed to BLE (~13 s of backlog at 25 KB/s).
- Peer cancel = PayloadTransfer CONTROL + PAYLOAD_CANCELED with no chunk.
- COSMIC's notification server advertises "actions" but shows no buttons
  and delivers no clicks; tray menu is the answer path there.
- Guest Wi-Fi isolates clients: ping works, mDNS/TCP between clients don't.
- ufw blocks DHCP for our hotspot unless 67/udp is allowed.
- NetworkManager can't host a second AP on this rtw89 card while the user's
  own `qs-hotspot` (hostapd on `qsap`) is running.

## Open problems / next steps

1. **Phone slow mode** (was "BLE 1.4 KB/s" and "request after 20-25 s"):
   root cause is phone-side state, see the protocol facts. Confirm whether
   clean sessions keep the phone out of it (run many back-to-back sends);
   find any other trigger. Workaround: force-stop Play Services.
2. **Discovering a background phone when sending** (PC -> phone). Measured
   2026-11-06, phone idle 60 s: start to connected is now 3.6-9.5 s. Stages:
   - Phone catching our 0xFE2C nudge: 0.2-7 s usually, 18 s once (and
     49-56 s on 2026-11-05). In the background the phone scans for it only
     in `SCAN_MODE_AMBIENT_DISCOVERY` (very low duty cycle); once caught it
     switches to MIDGROUND/EVERYONE within ~40 ms. Our nudge goes out every
     1.28 s (BlueZ default). Asking for 100-150 ms is accepted and silently
     ignored unless bluetoothd runs with `Experimental = true`. We now
     register 4 identical nudge instances, staggered across the interval.
     A/B, 6 cold runs each: catch 0-0.7 s (mean 0.3) vs 0.1-3.0 s (mean
     1.1) with one; start to connected 3.0-4.0 s vs 2.7-10.0 s. Not yet
     seen with 4 instances: the rare 18-50 s catches (cause unknown, maybe
     a deeper phone idle state).
   - Discovery now reads a new header advert as soon as it's seen (was:
     after the 3 s scan window), and keeps that GATT link for the send to
     reuse (was: a 2.5 s disconnect plus ~0.9 s reconnect). Unused links are
     dropped after 10 s, never during a send.
3. Fixed 2026-11-05, watch for regressions: frame reads raced in `select!`
   lost half-read frames (`read_exact` isn't cancel-safe), desyncing the
   stream at the Wi-Fi switch. Probably the old "intermittent stall after a
   channel switch". All BLE/session frame reads now use the cancel-safe
   `utils::read_raw_frame`.
4. Done 2026-11-06: networks that block phone-to-PC connections are
   remembered on disk (`~/.local/state/guickshare/lan-failures`, see
   `hdl/route.rs`). To avoid false positives, a failed same-network
   upgrade counts only if the phone said it was on this PC's subnet (a
   phone briefly off Wi-Fi proves nothing), at most once per transfer;
   the shared Wi-Fi is skipped after 2 such failures within 30 minutes,
   and any same-network success clears it. Tested: guest Wi-Fi gives 1/2,
   2/2, then skipped; phone Wi-Fi off records nothing. Settings lists
   skipped networks with a Forget button; the transfer card explains it
   with "Try same Wi-Fi next time".
   **Connection setting** (Settings > Connection; engine
   `route::ConnectionPreference`): Automatic (default), Bluetooth only,
   Same Wi-Fi network (stays on Bluetooth if it can't connect), Direct
   Wi-Fi. Applies to receiving (which upgrade we offer) and sending (which
   mediums we advertise). Each transfer carries a `route_note` that the
   card shows with a Change button. All four tested on the phone
   (512 KB): Bluetooth only 22 s, no Wi-Fi; same Wi-Fi only tried LAN twice
   and stayed on BLE (22 s) without a hotspot; Direct went straight to the
   hotspot (9.7 s). Not yet: a per-transfer override in the send dialog.
5. Done 2026-11-06: on accept, the Accept response is held until the Wi-Fi
   upgrade settles (sent over Wi-Fi after the switch, or over BLE if no
   further attempt is due within 3 s; 60 s backstop). The phone joins our
   hotspot without it, so the payload never touches BLE: the drain went
   from ~13 s to ~0.05 s. Payloads up to 256 KB (and text) skip the
   upgrade entirely and go over BLE at once. The session loop also wakes
   for scheduled upgrade attempts now; before, with the phone silent while
   it waited, the hotspot start slipped by ~6.6 s.
   What's left is the phone joining our hotspot: 6-9 s typically, 0.3-27.6 s
   seen (its own `outgoing WIFI_HOTSPOT upgrade latency` log line).
   **Hotspot now on 5 GHz** (channel 36, 5180 MHz) with 2.4 GHz as
   fallback. Reason: 2.4 GHz shares the band with Bluetooth on this combo
   chip (rtw89 8852AE). Slow joins had coincided with `rtw89: timed out to
   flush queues`, and once the BLE link dropped with `Instant Passed
   (0x28)` 11 s after a 2.4 GHz hotspot came up. A/B, 4 runs each: no
   difference measured. Both bands joined in ~4.4 s and finished 2 MB in
   ~9-11 s, and the earlier slow joins and drops didn't recur on either
   band, so whether 5 GHz prevents them is still open.
6. The PC -> phone L2CAP client path (`ble_client.rs`) now also sends the
   socket DISCONNECTION on the swap. The phone chose GATT in every PC ->
   phone run so far, so that path is untested.
7. PC Bluetooth adapter jams after many rapid start/stop cycles (BlueZ stuck
   "Discovering", kernel `Opcode 0x2039 failed`, adverts fail to register);
   `btmgmt power off/on` fixes it. Seen again 2026-11-05 after ~15 app
   restarts in an hour. Watch in normal use.
8. Speed (2026-11-06): each transfer now logs its Wi-Fi throughput and the
   process CPU it used ("Receive/Send: N MB over Wi-Fi in Ts = X MB/s;
   process CPU ..."). On our hotspot the CPU was never the limit (11-52%
   of one core). The limit was NetworkManager's "auto" channel width,
   which picks 20 MHz: ~200-270 Mbit/s links, 9-13 MB/s. The hotspot now
   asks for 80 MHz first (`802-11-wireless.channel-width 80mhz`, NM 1.50+),
   falling back to auto width, then 2.4 GHz: 300 MB phone -> PC 48.2 MB/s,
   PC -> phone 44.6 MB/s, links 650-1134 Mbit/s (S22 Ultra, rtw89).
   Still to check: same-network (LAN) speed, last measured 6.9 MB/s; it
   needs a network that doesn't isolate clients (not the guest Wi-Fi).
9. Hotspot while staying online: use hostapd on a virtual AP interface like
   the user's `qs-hotspot` script instead of NetworkManager on wlan0.
10. Private security reports (path traversal) to RQuickShare, Packet,
   open-quickshare, before making this repo public.
11. Packaging: AUR PKGBUILD, app icon, autostart; GitHub Actions CI.
12. Done 2026-11-06: **frontend redesign after the Sonora music player**
   (nolight132/sonora, also GPUI; ideas only, no assets). `ui/mod.rs` holds
   state, `ui/view.rs` the layout, `ui/style.rs` the look. Sidebar (Send /
   Activity / Settings, "This PC" card with the Visible switch; icons only
   below 760 px), a page with a gradient tile header and pill buttons, an
   Activity panel on the right from 1000 px (sections Needs you / In
   progress / Recent; hideable), and a status bar along the bottom (a
   pending request with Accept/Decline, else the running transfer's
   progress, else ready/hidden). Accent: teal from the app icon over the
   stock neutral palette. Lucide icons replace the emoji. Inter is used
   when installed: GPUI draws the system font (Adwaita Sans) at one weight
   only, so headings came out flat. The device name now applies when you
   leave Settings (there's no Done button any more). Checked headless in
   light/dark at 640, 900 and 1280 px wide; not yet looked at by the user
   on the real desktop, nor the status bar during a real transfer.
13. Housekeeping: test files on the phone and PC were deleted on
   2026-11-05. Only `*.bin` test files go; the phone's `Quick Share/` folder
   also holds the user's own photos and videos.

## External audit (2026-11-06)

`~/Desktop/guickshare_comprehensive_audit_and_improvement_plan.md` was
checked claim by claim against the code. Fixed (commit "Audit fixes"):
ghost cards after an mDNS removal (PROT-02), empty-file sends (PROT-03;
Android refuses 0-byte files anyway, "File Size must be larger than 0", so
the UI now leaves them out with a notice), incoming connections blocked
while a send connects (PROT-05), non-UTF-8 file name panic (STAB-01),
missing download folder (STAB-04), pasted-text cache files (SEC-01), and
unbounded GATT weave reassembly (PROT-12/SEC-06). Judged wrong or
overstated: PROT-01 (mDNS does register at startup), DIFF-01 (the held
Accept window), SEC-02 (ufw's before.rules already allow mDNS), STAB-02
(the UI does get StartFailed), PROT-10/11 (no observed effect).
Second pass (commit "Audit fixes, second pass"): fixed PROT-04 (a send
failing in its first state never reported, so the send button stayed
locked), PROT-07 (unbounded TCP probe in mDNS discovery; on client-
isolating networks it stalled discovery ~2 min), PROT-08 (Wi-Fi
credentials now decoded as the WifiCredentials protobuf, with a test),
STAB-05 (file data before acceptance panicked; now refused), STAB-06
(a poisoned download-folder lock keeps the user's folder), SEC-04
(refuse with NotEnoughSpace when the files plus 64 MB won't fit) and
DEP-01 (sys_metrics git dependency replaced by gethostname).
Real but left: PROT-06 (no socket reads while sending file data, so a
phone cancel shows as a disconnect), PROT-09 (devices are merged by name,
by design: no stable identity), PERF-01/02/04 (allocations and sync
writes: profile first), PERF-03 (a thread waits per consent
notification). Not real: STAB-03 (exit runs after stop() and settings
save on change), SEC-05 (Bluetooth services and send discovery are
gated on Bluetooth already being on), DEP-02 (dirs and directories
share dirs-sys), PERF-05 (negligible).
Desktop integration (done 2026-11-06, `crates/app/src/instance.rs`): one
instance per user via `$XDG_RUNTIME_DIR/guickshare.sock`; a second launch
hands its files over (NUL-separated paths) and exits, and the running one
raises its window and queues them. `guickshare file...` works (file://
URIs too), and the .desktop file has `Exec=guickshare %F` and common
MimeTypes, so it appears under "Open with". Side effect: for a type with no
other handler (e.g. .apk), GuickShare can become the default opener.
Tested: hand-off, stale socket after kill -9, file argument at startup,
plain re-launch raising the window.

## Testing toolkit

- `cargo run --release -p rqs_lib --example qs_test -- receive|send|discover|blescan`
  (see the file header). `QS_WIDE=1` / `QS_GATT=1` for BLE probing.
- Env: `GUICKSHARE_BLE_LISTENER=off`, `GUICKSHARE_NO_BWU=1`, `RUST_LOG=...`.
- Logs: `~/.local/state/guickshare/`.
- Phone: `adb logcat` tags `NearbySharing`, `NearbyConnections`,
  `NearbyMediums`; the Samsung app is `com.samsung.android.app.sharelive`.
- Hands-off phone -> PC runs: open the share sheet with
  `am start -a android.intent.action.SEND --eu android.intent.extra.STREAM
  content://media/external/file/<id> -n com.samsung.android.app.sharelive/.presentation.main.MainActivity`,
  then tap the PC's tile (bounds from `uiautomator dump`). Add the phone's
  name to `trusted_devices` for auto-accept. Run hotspot tests inside one
  local command: hosting takes wlan0 off the normal network.
- Heavy builds: never in /tmp (RAM); run them via `~/.tools/safe-build.sh`
  (memory-capped, low priority, 4 jobs). An unbounded makepkg build in /tmp
  froze the PC once (2026-11-06).
- Link rate during a hotspot transfer: `iw dev wlan0 info` (channel width)
  and `iw dev wlan0 station dump` (rx/tx bitrate).
- `btmon -w file`, then `btmon -r file -t`: L2CAP SDUs show PACKET_ACK
  values, connection parameters and credits.
- Setting up a hands-off session (all of it was undone on 2026-11-05):
  1. add the phone's name ("Abhishek") to `trusted_devices` in
     `~/.config/guickshare/settings.json`, with the app stopped;
  2. keep the phone awake: `adb shell settings put global
     stay_on_while_plugged_in 7` (normal: 0; screen timeout normally 60000);
  3. start captures: `sudo -n /usr/bin/btmon -w /tmp/qs-cap/btmon.snoop` and
     `adb logcat -v threadtime > /tmp/qs-cap/logcat.txt`;
  4. restart the app with `RUST_LOG="info,rqs_lib=debug,mdns_sd=warn"`.
  Passwordless sudo is allowed only for that exact btmon command,
  `btmgmt power off|on` and `systemctl restart bluetooth.service`
  (`/etc/sudoers.d/guickshare-dev`; delete that file to revoke).
- Before trusting timings, check the phone isn't in slow mode: the first
  handshake frames should arrive milliseconds apart, not 2 s apart. If they
  don't, `adb shell am force-stop com.google.android.gms`.
- UI screenshots without touching the desktop: `~/.tools/qs-ui-shot.sh
  out.png dark|light [WxH] [files…]` runs the app in a private headless
  `cage` display (own XDG dirs, visibility off, no session D-Bus) and
  `grim`s only that. `QS_DEMO=1|settings|activity` fills in sample
  transfers and devices (debug builds, `GUICKSHARE_DEMO`). Needs `cage`
  and `wlr-randr`.
- Helper scripts (outside the repo): `~/.tools/qs-phone-send.sh <media id>`
  (phone -> PC over adb), `~/.tools/qs-run-variant.sh "<ENV=..>" <id>`
  (restart the app with env, run and print a summary line),
  `~/.tools/qs-pc-send.sh <file> --ble` (PC -> phone with qs_test, taps
  Accept on the phone).
