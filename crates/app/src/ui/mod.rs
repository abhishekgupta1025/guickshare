//! The main window: send panel, nearby devices, transfers, and settings.
//!
//! State and engine plumbing live here; drawing is in [`view`], the look in
//! [`style`].

#[cfg(debug_assertions)]
mod demo;
mod style;
mod view;

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::component::input::InputState;
use gpui_kit::*;
use rqs_lib::channel::{MessageClient, TransferAction, TransferKind};
use rqs_lib::hdl::info::{TransferMedium, TransferMetadata, TransferPayload};
use rqs_lib::{BluetoothState, DeviceType, EndpointInfo, OutboundPayload, SendInfo, TransferState};

pub use style::Assets;

use crate::bridge::{Command, EngineEvent, EngineHandle};
use crate::firewall::{self, Firewall};
use crate::notifier::{Notifier, NotifyAction};
use crate::tray::{PendingRequest, Tray, TrayAction, TrayState};
use crate::settings::{Appearance, Connection, Settings};
use rqs_lib::hdl::route::RouteNote;

actions!(quickshare, [Paste, Quit]);

pub const KEY_CONTEXT: &str = "QuickShare";

/// Trust is by device name (Quick Share's "Everyone" mode offers no verifiable
/// identity), and names can be spoofed. Bound the damage: anything larger
/// than this still asks, even from a trusted name.
const AUTO_ACCEPT_MAX_BYTES: u64 = 1024 * 1024 * 1024;

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-v", Paste, Some(KEY_CONTEXT)),
        KeyBinding::new("ctrl-q", Quit, Some(KEY_CONTEXT)),
    ]);
}

#[derive(Clone, Copy, PartialEq)]
enum EngineStatus {
    Starting,
    Running,
    Failed,
}

/// What the main column shows.
#[derive(Clone, Copy, PartialEq)]
enum Page {
    Send,
    Activity,
    Settings,
}

/// Rolling transfer-speed estimate (exponential moving average).
#[derive(Clone, Copy)]
struct Rate {
    at: Instant,
    bytes: u64,
    bytes_per_sec: f64,
}

struct Transfer {
    id: String,
    kind: TransferKind,
    state: TransferState,
    meta: Option<TransferMetadata>,
    /// Name to show before the handshake delivers metadata.
    fallback_name: String,
    rate: Option<Rate>,
    /// Inbound: "always accept from this device" checkbox.
    trust_sender: bool,
    /// Bytes acknowledged at the last progress, and when, to spot pauses.
    last_progress: Option<(u64, Instant)>,
    /// When the transfer moved from Bluetooth to Wi-Fi. Phones keep reading
    /// the old channel for ~10 s after that, so a pause here is expected.
    switched_at: Option<Instant>,
}

impl Transfer {
    fn peer_name(&self) -> String {
        self.meta
            .as_ref()
            .and_then(|m| m.source.as_ref())
            .map(|s| s.name.clone())
            .unwrap_or_else(|| self.fallback_name.clone())
    }

    fn is_done(&self) -> bool {
        matches!(
            self.state,
            TransferState::Finished
                | TransferState::Cancelled
                | TransferState::Rejected
                | TransferState::Disconnected
        )
    }

    fn is_active(&self) -> bool {
        matches!(self.state, TransferState::SendingFiles | TransferState::ReceivingFiles)
    }
}

pub struct QuickShareApp {
    engine: EngineHandle,
    settings: Settings,
    status: EngineStatus,
    status_detail: Option<String>,

    /// Raw discovery results, keyed by endpoint id.
    endpoints: Vec<EndpointInfo>,
    transfers: Vec<Transfer>,
    /// Files queued to send.
    outgoing: Vec<PathBuf>,
    /// One outbound at a time: a second parallel session wedges the phone's
    /// Nearby stack. Cleared on the transfer's first event or its failure.
    connecting_id: Option<String>,
    nearby_hint: bool,
    /// Names of empty files left out of the last add (phones refuse them).
    skipped_empty: Vec<String>,
    bluetooth: Option<BluetoothState>,
    bluetooth_busy: bool,
    lan_port: u32,
    firewall: Firewall,
    firewall_busy: bool,
    firewall_msg: Option<String>,

    page: Page,
    /// The activity panel beside the page (wide windows only).
    show_aside: bool,
    /// Created lazily per window: an input is bound to the window it was
    /// made in, and the window can be closed and reopened.
    name_input: Option<(Entity<InputState>, WindowId)>,
    pub(crate) focus: FocusHandle,
    notifier: Notifier,
    /// The open main window, if any (it can be closed while we keep running).
    pub(crate) window: Option<AnyWindowHandle>,
    /// Notifications are only shown while the window isn't in front.
    pub(crate) window_active: bool,
    /// Told the user once this session that closing keeps us running.
    told_background: bool,
    _events: Task<()>,
    _notify_actions: Task<()>,
    tray: Option<Tray>,
    tray_state: TrayState,
    _tray_actions: Task<()>,
    /// Re-renders once a second during transfers, so pause hints and
    /// speed/ETA stay current even when no progress events arrive.
    _ticker: Task<()>,
}

impl QuickShareApp {
    pub fn new(
        engine: EngineHandle,
        events: async_channel::Receiver<EngineEvent>,
        settings: Settings,
        cx: &mut Context<Self>,
    ) -> Self {
        let events = cx.spawn(async move |this, cx| {
            while let Ok(ev) = events.recv().await {
                let alive = this.update(cx, |this, cx| {
                    this.on_engine_event(ev);
                    // Not only on render: the window may be closed or minimized.
                    this.sync_tray();
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        let (notifier, notify_rx) = Notifier::new();
        let notify_actions = cx.spawn(async move |this, cx| {
            while let Ok(action) = notify_rx.recv().await {
                if let NotifyAction::Focus = action {
                    show_window(&this, cx);
                    continue;
                }
                let alive = this.update(cx, |this, cx| {
                    match action {
                        NotifyAction::Accept(id) => this.respond(&id, true),
                        NotifyAction::Decline(id) => this.respond(&id, false),
                        NotifyAction::Open(p) => cx.open_with_system(&p),
                        NotifyAction::Focus => {}
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        });
        let tray_state = TrayState { visible: settings.visible, pending: Vec::new() };
        let (tray, tray_rx) = Tray::start(tray_state.clone());
        let tray_actions = cx.spawn(async move |this, cx| {
            while let Ok(action) = tray_rx.recv().await {
                if let TrayAction::Open = action {
                    show_window(&this, cx);
                    continue;
                }
                let alive = this.update(cx, |this, cx| {
                    match action {
                        TrayAction::Accept(id) => this.respond(&id, true),
                        TrayAction::Decline(id) => this.respond(&id, false),
                        TrayAction::SetVisible(v) => this.set_visible(v),
                        TrayAction::Quit => cx.quit(),
                        TrayAction::Open => {}
                    }
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(Duration::from_secs(1)).await;
                let alive = this.update(cx, |this, cx| {
                    if this.transfers.iter().any(|t| t.is_active()) {
                        cx.notify();
                    }
                });
                if alive.is_err() {
                    break;
                }
            }
        });

        let mut this = Self {
            engine,
            settings,
            status: EngineStatus::Starting,
            status_detail: None,
            endpoints: Vec::new(),
            transfers: Vec::new(),
            outgoing: Vec::new(),
            connecting_id: None,
            nearby_hint: false,
            skipped_empty: Vec::new(),
            bluetooth: None,
            bluetooth_busy: false,
            lan_port: 0,
            firewall: firewall::detect(),
            firewall_busy: false,
            firewall_msg: None,
            page: Page::Send,
            show_aside: true,
            name_input: None,
            focus: cx.focus_handle(),
            notifier,
            window: None,
            window_active: false,
            told_background: false,
            _events: events,
            _notify_actions: notify_actions,
            tray,
            tray_state,
            _tray_actions: tray_actions,
            _ticker: ticker,
        };
        #[cfg(debug_assertions)]
        if demo::enabled() {
            this.transfers = demo::transfers();
            this.endpoints = demo::endpoints();
            this.page = demo::page();
        }
        this.apply_quit_mode(cx);
        this
    }

    pub(crate) fn appearance(&self) -> Appearance {
        self.settings.appearance
    }

    /// Closing the window keeps us running only if there's a tray to come
    /// back through; otherwise the app would be unreachable.
    pub(crate) fn runs_in_background(&self) -> bool {
        self.tray.is_some() && self.settings.background_on_close
    }

    fn apply_quit_mode(&self, cx: &mut App) {
        cx.set_quit_mode(if self.runs_in_background() {
            QuitMode::Explicit
        } else {
            QuitMode::LastWindowClosed
        });
    }

    /// Called by the window shell when the window goes away.
    pub(crate) fn on_window_closed(&mut self) {
        self.window = None;
        self.window_active = false;
        self.name_input = None;
        if self.runs_in_background() && !self.told_background {
            self.told_background = true;
            self.notifier.info(
                "GuickShare is still running",
                "It keeps receiving in the background. Use the tray icon to open it again or quit.",
            );
        }
    }

    fn ensure_name_input(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Entity<InputState> {
        let wid = window.window_handle().window_id();
        if let Some((input, id)) = &self.name_input
            && *id == wid
        {
            return input.clone();
        }
        let current = self.settings.device_name.clone().unwrap_or_default();
        let input = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Leave empty to use the hostname")
                .default_value(current)
        });
        self.name_input = Some((input.clone(), wid));
        input
    }

    // ---------------------------------------------------------------- engine

    fn on_engine_event(&mut self, ev: EngineEvent) {
        match ev {
            EngineEvent::Started { port } => {
                self.lan_port = port;
                self.status = EngineStatus::Running;
                self.status_detail = None;
                // Discovery restarts after a rename-triggered restart.
                if !self.outgoing.is_empty() {
                    self.engine.send(Command::StartDiscovery);
                }
            }
            EngineEvent::StartFailed(e) => {
                self.status = EngineStatus::Failed;
                self.status_detail = Some(e);
            }
            EngineEvent::Bluetooth(state) => {
                self.bluetooth_busy = false;
                self.bluetooth = Some(state);
            }
            EngineEvent::NearbySharing => self.nearby_hint = !self.settings.visible,
            EngineEvent::Endpoint(ei) => self.on_endpoint(ei),
            EngineEvent::Transfer { id, client } => self.on_transfer(id, client),
        }
    }

    fn on_endpoint(&mut self, ei: EndpointInfo) {
        let idx = self.endpoints.iter().position(|e| e.id == ei.id);
        if ei.present == Some(false) {
            if let Some(i) = idx {
                self.endpoints.remove(i);
            }
            return;
        }
        match idx {
            Some(i) => self.endpoints[i] = ei,
            None => self.endpoints.push(ei),
        }
    }

    fn on_transfer(&mut self, id: String, client: MessageClient) {
        if self.connecting_id.as_deref() == Some(id.as_str()) {
            self.connecting_id = None;
        }

        let fallback_name = self
            .endpoints
            .iter()
            .find(|e| e.id == id)
            .map(endpoint_label)
            .unwrap_or_else(|| "Unknown device".into());

        let idx = match self.transfers.iter().position(|t| t.id == id && !t.is_done()) {
            Some(i) => i,
            None => {
                // A fresh session (or a reused id after a finished one).
                self.transfers.insert(
                    0,
                    Transfer {
                        id: id.clone(),
                        kind: client.kind.clone(),
                        state: TransferState::Initial,
                        meta: None,
                        fallback_name,
                        rate: None,
                        trust_sender: false,
                        last_progress: None,
                        switched_at: None,
                    },
                );
                0
            }
        };

        let t = &mut self.transfers[idx];
        let prev_state = t.state.clone();
        if let Some(state) = client.state {
            t.state = state;
        }
        if let Some(meta) = client.metadata {
            let now = Instant::now();
            let prev_medium = t.meta.as_ref().and_then(|m| m.medium);
            if prev_medium == Some(TransferMedium::Bluetooth)
                && meta.medium.is_some_and(|m| m != TransferMedium::Bluetooth)
            {
                t.switched_at = Some(now);
                // Start the speed average afresh on the new link.
                t.rate = None;
            }
            if t.last_progress.is_none_or(|(b, _)| meta.ack_bytes > b) {
                t.last_progress = Some((meta.ack_bytes, now));
            }
            // Speed bookkeeping.
            if t.is_active() {
                let now = Instant::now();
                t.rate = Some(match t.rate {
                    None => Rate { at: now, bytes: meta.ack_bytes, bytes_per_sec: 0.0 },
                    Some(r) => {
                        let dt = now.duration_since(r.at).as_secs_f64();
                        if dt >= 0.25 && meta.ack_bytes >= r.bytes {
                            let inst = (meta.ack_bytes - r.bytes) as f64 / dt;
                            let bps = if r.bytes_per_sec > 0.0 {
                                r.bytes_per_sec * 0.7 + inst * 0.3
                            } else {
                                inst
                            };
                            Rate { at: now, bytes: meta.ack_bytes, bytes_per_sec: bps }
                        } else {
                            r
                        }
                    }
                });
            }
            t.meta = Some(meta);
        }

        // A Wi-Fi endpoint that failed to connect is stale (the device left the
        // network). Drop it so the BLE entry for the same phone shows instead.
        if t.kind == TransferKind::Outbound && t.state == TransferState::Disconnected {
            let stale = self
                .endpoints
                .iter()
                .position(|e| e.id == id && e.ble_addr.is_none());
            if let Some(i) = stale {
                self.endpoints.remove(i);
            }
        }

        // Auto-accept from trusted devices.
        let t = &self.transfers[idx];
        let entered = |s: &TransferState| prev_state != *s && t.state == *s;
        let auto_accept = t.kind == TransferKind::Inbound
            && t.state == TransferState::WaitingForUserConsent
            && self.settings.is_trusted(&t.peer_name())
            && t.meta.as_ref().is_some_and(|m| m.total_bytes <= AUTO_ACCEPT_MAX_BYTES);
        if auto_accept {
            self.engine.send(Command::Action {
                id: t.id.clone(),
                action: TransferAction::ConsentAccept,
            });
        }

        // Notifications, when the window isn't in front.
        if t.kind == TransferKind::Inbound {
            let what = t.meta.as_ref().and_then(payload_summary).unwrap_or_default();
            if entered(&TransferState::WaitingForUserConsent) && !auto_accept && !self.window_active {
                let pin = t.meta.as_ref().and_then(|m| m.pin_code.clone());
                let (id, from) = (t.id.clone(), t.peer_name());
                self.notifier.consent(&id, &from, &what, pin.as_deref());
                // Without notification buttons the request can only be
                // answered in the window, so bring it forward.
                if !self.notifier.has_buttons() {
                    self.notifier.request_focus();
                }
            } else if prev_state == TransferState::WaitingForUserConsent
                && t.state != TransferState::WaitingForUserConsent
            {
                let summary = match t.state {
                    TransferState::Rejected => "Declined",
                    TransferState::Disconnected | TransferState::Cancelled => "Request withdrawn",
                    _ => "Accepted",
                };
                let id = t.id.clone();
                self.notifier.resolve(&id, summary);
            }
            if entered(&TransferState::Finished) && !self.window_active {
                let open = t.meta.as_ref().and_then(|m| match m.saved_paths.as_deref() {
                    Some([one]) => Some(PathBuf::from(one)),
                    _ => m.destination.as_ref().map(PathBuf::from),
                });
                let from = t.peer_name();
                self.notifier.received(&from, &what, open);
            }
        }
    }

    // ---------------------------------------------------------------- sending

    /// One card per physical device: the same phone often shows up over both
    /// mDNS and BLE. Prefer the Wi-Fi entry (direct TCP beats a BLE handshake),
    /// but never swap a card's identity while connecting to it.
    fn visible_devices(&self) -> Vec<&EndpointInfo> {
        let mut out: Vec<&EndpointInfo> = Vec::new();
        // Nameless (hidden) phones can't be matched up by name, so each stays
        // its own entry (keyed by endpoint id).
        let key = |e: &EndpointInfo| e.name.clone().unwrap_or_else(|| format!("id:{}", e.id));
        for ei in &self.endpoints {
            let name = key(ei);
            if let Some(pos) = out.iter().position(|o| key(o) == name) {
                let existing = out[pos];
                if self.connecting_id.as_deref() == Some(existing.id.as_str()) {
                    continue;
                }
                if existing.ble_addr.is_some() && ei.ble_addr.is_none() {
                    out[pos] = ei;
                }
                continue;
            }
            out.push(ei);
        }
        out
    }

    /// Files handed over by a later launch (`guickshare file.png`, "Open
    /// with"): bring the window forward and queue them to send.
    pub fn watch_handoffs(&mut self, rx: async_channel::Receiver<Vec<PathBuf>>, cx: &mut Context<Self>) {
        cx.spawn(async move |this, cx| {
            while let Ok(files) = rx.recv().await {
                show_window(&this, cx);
                let alive = this.update(cx, |this, cx| {
                    this.add_outgoing(files);
                    cx.notify();
                });
                if alive.is_err() {
                    break;
                }
            }
        })
        .detach();
    }

    pub fn has_tray(&self) -> bool {
        self.tray.is_some()
    }

    pub fn add_outgoing(&mut self, paths: impl IntoIterator<Item = PathBuf>) {
        let was_empty = self.outgoing.is_empty();
        self.skipped_empty.clear();
        for p in paths {
            if !p.is_file() || self.outgoing.contains(&p) {
                continue;
            }
            // Android rejects a 0-byte attachment outright ("File Size must
            // be larger than 0") and drops the whole transfer.
            if std::fs::metadata(&p).is_ok_and(|m| m.len() == 0) {
                self.skipped_empty.push(
                    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                );
                continue;
            }
            self.outgoing.push(p);
        }
        if was_empty && !self.outgoing.is_empty() {
            self.engine.send(Command::StartDiscovery);
        }
    }

    fn clear_outgoing(&mut self) {
        self.outgoing.clear();
        self.endpoints.clear();
        self.engine.send(Command::StopDiscovery);
    }

    fn remove_outgoing(&mut self, ix: usize) {
        if ix < self.outgoing.len() {
            self.outgoing.remove(ix);
        }
        if self.outgoing.is_empty() {
            self.clear_outgoing();
        }
    }

    fn send_to(&mut self, endpoint_id: &str) {
        if self.connecting_id.is_some() || self.outgoing.is_empty() {
            return;
        }
        let Some(ei) = self.endpoints.iter().find(|e| e.id == endpoint_id) else {
            return;
        };
        let ble = ei.ble_addr.is_some();
        let addr = match (&ei.ip, &ei.port) {
            (Some(ip), Some(port)) => format!("{ip}:{port}"),
            _ if ble => String::new(),
            _ => return,
        };
        let files = self
            .outgoing
            .iter()
            .map(|p| p.to_string_lossy().into_owned())
            .collect();
        self.connecting_id = Some(ei.id.clone());
        self.engine.send(Command::Send(SendInfo {
            id: ei.id.clone(),
            name: ei.name.clone().unwrap_or_else(|| "Unknown".into()),
            addr,
            ob: OutboundPayload::Files(files),
            ble,
        }));
    }

    fn pick_files(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Send".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                let _ = this.update(cx, |this, cx| {
                    this.add_outgoing(paths);
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Ctrl+V: copied files are shared as-is; copied text becomes a .txt file
    /// (same behaviour as Quick Share for Windows).
    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if self.page == Page::Settings {
            return;
        }
        let Some(item) = cx.read_from_clipboard() else { return };
        let mut paths = Vec::new();
        for entry in item.entries() {
            if let ClipboardEntry::ExternalPaths(p) = entry {
                paths.extend(p.paths().iter().cloned());
            }
        }
        if paths.is_empty() {
            if let Some(text) = item.text().filter(|t| !t.trim().is_empty()) {
                // A text that is a list of existing file paths (some file
                // managers copy that way) is treated as files.
                let as_paths: Vec<PathBuf> = text
                    .lines()
                    .map(|l| PathBuf::from(l.trim().trim_start_matches("file://")))
                    .collect();
                if as_paths.iter().all(|p| p.is_file()) {
                    paths = as_paths;
                } else if let Some(p) = write_text_payload(&text) {
                    paths.push(p);
                }
            }
        }
        self.add_outgoing(paths);
        cx.notify();
    }

    // ---------------------------------------------------------------- settings

    fn set_visible(&mut self, visible: bool) {
        self.settings.visible = visible;
        self.settings.save();
        self.nearby_hint = false;
        self.engine.send(Command::SetVisible(visible));
    }

    /// Switches pages. Leaving Settings applies a changed device name (which
    /// restarts sharing, so it isn't done on every keystroke).
    fn navigate(&mut self, page: Page, cx: &mut Context<Self>) {
        if self.page == Page::Settings && page != Page::Settings {
            self.save_device_name(cx);
        }
        self.page = page;
    }

    fn save_device_name(&mut self, cx: &mut Context<Self>) {
        let Some((input, _)) = &self.name_input else { return };
        let name = input.read(cx).value().trim().to_string();
        let new = (!name.is_empty()).then_some(name);
        if new == self.settings.device_name {
            return;
        }
        self.settings.device_name = new.clone();
        self.settings.save();
        let effective = new.unwrap_or_else(hostname);
        self.status = EngineStatus::Starting;
        self.endpoints.clear();
        self.engine.send(Command::Rename(effective));
    }

    fn pick_download_dir(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(mut paths))) = rx.await
                && let Some(dir) = paths.pop()
            {
                let _ = this.update(cx, |this, cx| {
                    this.settings.download_dir = Some(dir.clone());
                    this.settings.save();
                    this.engine.send(Command::SetDownloadDir(dir));
                    cx.notify();
                });
            }
        })
        .detach();
    }

    /// Pushes visibility and pending requests to the tray when they change.
    fn sync_tray(&mut self) {
        let Some(tray) = &self.tray else { return };
        let pending = self
            .transfers
            .iter()
            .filter(|t| t.kind == TransferKind::Inbound && t.state == TransferState::WaitingForUserConsent)
            .map(|t| PendingRequest {
                id: t.id.clone(),
                from: t.peer_name(),
                pin: t.meta.as_ref().and_then(|m| m.pin_code.clone()),
                what: t.meta.as_ref().and_then(payload_summary).unwrap_or_default(),
            })
            .collect();
        let state = TrayState { visible: self.settings.visible, pending };
        if state != self.tray_state {
            tray.set_state(state.clone());
            self.tray_state = state;
        }
    }

    fn firewall_rules_current(&self) -> bool {
        self.settings.firewall_rule_added
            && self.settings.firewall_rules_version >= firewall::RULES_VERSION
    }

    fn enable_bluetooth(&mut self) {
        self.bluetooth_busy = true;
        self.status = EngineStatus::Starting;
        self.endpoints.clear();
        self.engine.send(Command::EnableBluetooth);
    }

    fn allow_firewall(&mut self, cx: &mut Context<Self>) {
        let fw = self.firewall;
        self.firewall_busy = true;
        self.firewall_msg = None;
        let task = cx.background_executor().spawn(async move { firewall::allow_ports(fw) });
        cx.spawn(async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.firewall_busy = false;
                match result {
                    Ok(()) => {
                        this.settings.firewall_rule_added = true;
                        this.settings.firewall_rules_version = firewall::RULES_VERSION;
                        this.settings.save();
                        this.firewall_msg = Some("Firewall rules added.".into());
                    }
                    Err(e) => this.firewall_msg = Some(e),
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn respond(&mut self, id: &str, accept: bool) {
        let Some(t) = self.transfers.iter().find(|t| t.id == id && !t.is_done()) else {
            return;
        };
        if accept && t.trust_sender {
            let name = t.peer_name();
            if !self.settings.is_trusted(&name) {
                self.settings.trusted_devices.push(name);
                self.settings.save();
            }
        }
        self.engine.send(Command::Action {
            id: id.to_string(),
            action: if accept {
                TransferAction::ConsentAccept
            } else {
                TransferAction::ConsentDecline
            },
        });
    }
}

// -------------------------------------------------------------------- helpers

/// Brings the main window forward, reopening it if it was closed.
fn show_window(this: &WeakEntity<QuickShareApp>, cx: &mut AsyncApp) {
    let Some(app) = this.upgrade() else { return };
    let handle = app.read_with(cx, |a, _| a.window);
    let activated = handle
        .map(|h| cx.update_window(h, |_, window, _| window.activate_window()).is_ok())
        .unwrap_or(false);
    if !activated {
        cx.update(|cx| open_main_window(app, cx));
    }
}

/// Keeps the app state alive for the whole process. Without it the only
/// strong reference is the window's, so closing the window would drop the
/// state and stop the engine while the process (and tray) lived on.
#[allow(dead_code)] // held only to keep the state alive; never read
pub struct AppState(pub Entity<QuickShareApp>);
impl Global for AppState {}

/// Opens the main window for `app` (at startup, or again after it was closed).
pub fn open_main_window(app: Entity<QuickShareApp>, cx: &mut App) {
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::centered(size(px(1040.), px(700.)), cx)),
        window_min_size: Some(size(px(420.), px(480.))),
        app_id: Some("guickshare".into()),
        titlebar: Some(TitlebarOptions { title: Some("GuickShare".into()), ..Default::default() }),
        ..Default::default()
    };
    let shell_app = app.clone();
    match gpui_kit::open_window(options, cx, move |window, cx| {
        cx.new(|cx| Shell::new(shell_app, window, cx))
    }) {
        Ok((handle, _)) => app.update(cx, |a, _| a.window = Some(handle)),
        Err(e) => tracing::error!("Couldn't open the window: {e}"),
    }
}

/// The per-window wrapper. App state lives in [`QuickShareApp`], which
/// outlives any one window; this holds what's tied to the window itself.
pub struct Shell {
    app: Entity<QuickShareApp>,
    _subs: Vec<Subscription>,
}

impl Shell {
    fn new(app: Entity<QuickShareApp>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (appearance, focus) = app.read_with(cx, |a, _| (a.appearance(), a.focus.clone()));
        apply_appearance(appearance, window, cx);
        window.focus(&focus, cx);
        let active = window.is_window_active();
        app.update(cx, |a, _| a.window_active = active);

        let subs = vec![
            // Follow the desktop live when it switches light/dark.
            cx.observe_window_appearance(window, |this, window, cx| {
                if this.app.read(cx).appearance() == Appearance::System {
                    apply_appearance(Appearance::System, window, cx);
                }
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                let active = window.is_window_active();
                this.app.update(cx, |a, _| a.window_active = active);
            }),
            cx.on_release(|this, cx| {
                this.app.update(cx, |a, cx| {
                    a.on_window_closed();
                    cx.notify();
                });
            }),
        ];
        Self { app, _subs: subs }
    }
}

impl Render for Shell {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div().size_full().child(self.app.clone())
    }
}

use style::apply_appearance;

pub fn hostname() -> String {
    std::fs::read_to_string("/etc/hostname")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "Linux PC".into())
}

/// Writes pasted text to a private file to send. Readable only by this user,
/// never overwrites an earlier paste, and files older than a day are removed
/// on the way in (the transfer has long finished by then).
fn write_text_payload(text: &str) -> Option<PathBuf> {
    use std::io::Write;
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    let dir = dirs::cache_dir()?.join("guickshare").join("outgoing");
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(&dir).ok()?;
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let old = e
                .metadata()
                .and_then(|m| m.modified())
                .ok()
                .and_then(|t| t.elapsed().ok())
                .is_some_and(|age| age > std::time::Duration::from_secs(24 * 3600));
            if old {
                let _ = std::fs::remove_file(e.path());
            }
        }
    }
    let now = unix_secs();
    for n in 0..100 {
        let name = if n == 0 { format!("Shared text {now}.txt") } else { format!("Shared text {now} ({n}).txt") };
        let path = dir.join(name);
        match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&path) {
            Ok(mut f) => {
                f.write_all(text.as_bytes()).ok()?;
                return Some(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return None,
        }
    }
    None
}

/// Seconds since the epoch, for file names.
fn unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

fn human_bytes(b: f64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = b;
    let mut u = 0;
    while v >= 1024.0 && u < UNITS.len() - 1 {
        v /= 1024.0;
        u += 1;
    }
    if u == 0 { format!("{v:.0} {}", UNITS[u]) } else { format!("{v:.1} {}", UNITS[u]) }
}

fn human_duration(secs: f64) -> String {
    let s = secs.round() as u64;
    if s >= 3600 {
        format!("{}h {}m", s / 3600, (s % 3600) / 60)
    } else if s >= 60 {
        format!("{}m {}s", s / 60, s % 60)
    } else {
        format!("{s}s")
    }
}

/// A device-list label: the name, or its type for phones that hide it.
fn endpoint_label(ei: &EndpointInfo) -> String {
    ei.name.clone().unwrap_or_else(|| {
        match ei.rtype {
            Some(DeviceType::Phone) => "Android phone",
            Some(DeviceType::Tablet) => "Android tablet",
            Some(DeviceType::Laptop) => "Laptop",
            _ => "Nearby device",
        }
        .to_string()
    })
}

fn medium_label(m: TransferMedium) -> &'static str {
    match m {
        TransferMedium::WifiLan => "Wi-Fi (same network)",
        TransferMedium::Bluetooth => "Bluetooth",
        TransferMedium::HostedHotspot => "Wi-Fi hotspot from this PC",
        TransferMedium::PeerNetwork => "the phone's Wi-Fi",
    }
}

/// Why a transfer is on its link, in words.
fn route_note_text(n: RouteNote) -> &'static str {
    match n {
        RouteNote::SmallPayload => "Small file: Bluetooth is quicker than setting up Wi-Fi",
        RouteNote::PreferBluetooth => "Bluetooth only, as set in Connection. Slow for big files.",
        RouteNote::SameWifiUnavailable => {
            "The shared Wi-Fi isn't reachable, so this stays on Bluetooth (Connection: same Wi-Fi only)"
        }
        RouteNote::PreferDirect => {
            "Direct Wi-Fi, as set in Connection. This PC leaves its Wi-Fi during the transfer."
        }
        RouteNote::NetworkBlockedBefore => {
            "This network blocked phone-to-PC connections in recent transfers, so a direct Wi-Fi link is used"
        }
        RouteNote::SameWifiFailed => "The shared Wi-Fi didn't connect, so a direct Wi-Fi link is used",
        RouteNote::NoSharedNetwork => "No shared Wi-Fi with the phone, so a direct Wi-Fi link is used",
    }
}

/// "via <link>", plus why progress is paused when that's expected.
fn link_note(t: &Transfer) -> Option<String> {
    let medium = t.meta.as_ref().and_then(|m| m.medium)?;
    let via = format!("via {}", medium_label(medium));
    if !t.is_active() {
        return (t.state == TransferState::Finished).then_some(via);
    }
    let paused_for = t.last_progress.map(|(_, at)| at.elapsed()).unwrap_or_default();
    let just_switched = t.switched_at.is_some_and(|at| at.elapsed() < Duration::from_secs(25));
    let note = if just_switched && paused_for >= Duration::from_secs(2) {
        format!("{via} · switching to Wi-Fi; phones take about 10 seconds to move over…")
    } else if medium == TransferMedium::Bluetooth {
        format!("{via} · slow, until Wi-Fi is available")
    } else if paused_for >= Duration::from_secs(8) {
        format!("{via} · waiting for the other device…")
    } else {
        via
    };
    Some(note)
}

fn state_label(t: &Transfer) -> String {
    let inbound = t.kind == TransferKind::Inbound;
    match t.state {
        TransferState::Initial
        | TransferState::ReceivedConnectionRequest
        | TransferState::SentUkeyServerInit
        | TransferState::SentUkeyClientInit
        | TransferState::SentUkeyClientFinish
        | TransferState::SentPairedKeyEncryption
        | TransferState::ReceivedUkeyClientFinish
        | TransferState::SentConnectionResponse
        | TransferState::SentPairedKeyResult
        | TransferState::ReceivedPairedKeyResult => "Connecting…".into(),
        TransferState::SentIntroduction => "Waiting for the other device to accept…".into(),
        TransferState::WaitingForUserConsent => {
            if inbound { "Wants to share with you".into() } else { "Waiting for acceptance…".into() }
        }
        TransferState::ReceivingFiles => "Receiving…".into(),
        TransferState::SendingFiles => "Sending…".into(),
        TransferState::Finished => if inbound { "Received".into() } else { "Sent".into() },
        TransferState::Rejected => "Declined".into(),
        TransferState::Cancelled => "Cancelled".into(),
        TransferState::Disconnected => {
            if !inbound && t.meta.as_ref().is_none_or(|m| m.ack_bytes == 0) {
                // Typical causes: phone screen off, phone's Wi-Fi radio off,
                // or a stale network entry.
                "Couldn't connect. Keep the phone unlocked with Quick Share open, and its Wi-Fi turned on.".into()
            } else {
                "Connection lost".into()
            }
        }
    }
}

fn payload_summary(meta: &TransferMetadata) -> Option<String> {
    match meta.payload.as_ref()? {
        TransferPayload::Files(files) => Some(match files.len() {
            0 => "No files".into(),
            1 => files[0].clone(),
            n => format!("{} and {} more", files[0], n - 1),
        }),
        TransferPayload::Text(_) => Some("Text".into()),
        TransferPayload::Url(u) => Some(u.clone()),
        TransferPayload::Wifi { ssid, .. } => Some(format!("Wi-Fi network “{ssid}”")),
    }
}

