# GuickShare development notes

Status and findings as of 2026-11-04 (testing against a Samsung Galaxy S22
Ultra, Android 16, Quick Share 13.8.53, on CachyOS / COSMIC, rtw89 Wi-Fi+BT).

## What works (verified with checksums)

| Scenario | Result |
|---|---|
| Phone -> PC, shared Wi-Fi | 300 MB, ~6.9 MB/s (release) |
| PC -> phone, shared Wi-Fi | 20 MB |
| Phone -> PC, no shared network (BLE, then our hotspot) | 300 MB, ~3.5-4.7 MB/s on the hotspot leg |
| PC -> phone, no shared network (BLE GATT, then our hotspot) | 20 MB, 3 of the last 4 runs |
| Cancel from phone | Cancelled state, partial file deleted |
| Tray accept on COSMIC, background mode, notifications | works |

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
- Peer cancel = PayloadTransfer CONTROL + PAYLOAD_CANCELED with no chunk.
- COSMIC's notification server advertises "actions" but shows no buttons
  and delivers no clicks; tray menu is the answer path there.
- Guest Wi-Fi isolates clients: ping works, mDNS/TCP between clients don't.
- ufw blocks DHCP for our hotspot unless 67/udp is allowed.
- NetworkManager can't host a second AP on this rtw89 card while the user's
  own `qs-hotspot` (hostapd on `qsap`) is running.

## Open problems / next steps

1. **BLE L2CAP throughput ~1.4 KB/s**: one 4 KB chunk every ~2.6 s even
   with no upgrades (`GUICKSHARE_NO_BWU=1`). Not our acks (fixed format,
   no change). Suspect the phone's LE connection parameters (interval /
   latency). Next: `sudo btmon` during a transfer to read the connection
   interval; try requesting a connection parameter update from our side.
2. **Transfer request appears ~20-25 s after the phone connects** over BLE,
   even with no upgrade offers. Capture phone logcat around Introduction.
3. Intermittent stall right after a channel switch: now contained (45 s
   limit + idle watchdog), root cause not proven.
4. PC Bluetooth adapter jams after many rapid start/stop cycles (BlueZ stuck
   "Discovering", kernel `Opcode 0x2039 failed`); power-cycling fixes it.
   Watch in normal use.
5. Speed: LAN 6.9 MB/s vs ~11 MB/s raw; profile crypto and write path.
6. Hotspot while staying online: use hostapd on a virtual AP interface like
   the user's `qs-hotspot` script instead of NetworkManager on wlan0.
7. Private security reports (path traversal) to RQuickShare, Packet,
   open-quickshare, before making this repo public.
8. Packaging: AUR PKGBUILD, app icon, autostart; GitHub Actions CI.
9. **Frontend redesign: take design inspiration from the Sonora music
   player** (the user's chosen reference for the look and feel of the UI).
   Study its layout, visual style and interactions before reworking the GPUI
   views. Take inspiration only; don't copy its assets or branding.
10. Housekeeping on the test phone: delete Download/gs-test-20M.bin,
   big-300M.bin, small-512K.bin and Download/Quick Share/*.bin.

## Testing toolkit

- `cargo run --release -p rqs_lib --example qs_test -- receive|send|discover|blescan`
  (see the file header). `QS_WIDE=1` / `QS_GATT=1` for BLE probing.
- Env: `GUICKSHARE_BLE_LISTENER=off`, `GUICKSHARE_NO_BWU=1`, `RUST_LOG=...`.
- Logs: `~/.local/state/guickshare/`.
- Phone: `adb logcat` tags `NearbySharing`, `NearbyConnections`,
  `NearbyMediums`; the Samsung app is `com.samsung.android.app.sharelive`.
