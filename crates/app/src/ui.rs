//! The main window: send panel, nearby devices, transfers, and settings.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::progress::Progress;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme, Disableable, Selectable, Sizable, Theme, ThemeMode, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use rqs_lib::channel::{MessageClient, TransferAction, TransferKind};
use rqs_lib::hdl::info::{TransferMedium, TransferMetadata, TransferPayload};
use rqs_lib::{BluetoothState, DeviceType, EndpointInfo, OutboundPayload, SendInfo, TransferState};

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

    show_settings: bool,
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

        let this = Self {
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
            show_settings: false,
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
        if self.show_settings {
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
        window_bounds: Some(WindowBounds::centered(size(px(520.), px(680.)), cx)),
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
                    Theme::sync_system_appearance(Some(window), cx);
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

fn apply_appearance(a: Appearance, window: &mut Window, cx: &mut App) {
    match a {
        Appearance::System => Theme::sync_system_appearance(Some(window), cx),
        Appearance::Light => Theme::change(ThemeMode::Light, Some(window), cx),
        Appearance::Dark => Theme::change(ThemeMode::Dark, Some(window), cx),
    }
}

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

fn device_glyph(t: Option<&DeviceType>) -> &'static str {
    match t {
        Some(DeviceType::Phone) => "📱",
        Some(DeviceType::Tablet) => "📲",
        Some(DeviceType::Laptop) => "💻",
        _ => "📡",
    }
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

// --------------------------------------------------------------------- render

impl Render for QuickShareApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_tray();
        let theme = cx.theme().clone();

        v_flex()
            .key_context(KEY_CONTEXT)
            .track_focus(&self.focus)
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(|_, _: &Quit, _, cx| cx.quit()))
            .size_full()
            .bg(theme.background)
            .text_color(theme.foreground)
            .child(self.render_header(cx))
            .child(
                div()
                    .id("body")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(if self.show_settings {
                        let input = self.ensure_name_input(window, cx);
                        self.render_settings(input, cx).into_any_element()
                    } else {
                        self.render_main(cx).into_any_element()
                    }),
            )
    }
}

impl QuickShareApp {
    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let name = self.settings.device_name.clone().unwrap_or_else(hostname);
        let (dot, status) = match self.status {
            EngineStatus::Starting => (theme.warning, "Starting…".to_string()),
            EngineStatus::Running if self.settings.visible => {
                (theme.success, format!("Visible to nearby devices as “{name}”"))
            }
            EngineStatus::Running => (theme.muted_foreground, "Hidden from nearby devices".into()),
            EngineStatus::Failed => (
                theme.danger,
                format!("Couldn't start: {}", self.status_detail.clone().unwrap_or_default()),
            ),
        };

        h_flex()
            .px_4()
            .py_3()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .child(
                v_flex()
                    .flex_1()
                    .child(div().text_lg().font_weight(FontWeight::SEMIBOLD).child("GuickShare"))
                    .child(
                        h_flex()
                            .gap_2()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(div().size_2().rounded_full().bg(dot))
                            .child(status),
                    ),
            )
            .child(
                Switch::new("visible")
                    .label("Visible")
                    .checked(self.settings.visible)
                    .on_change(cx.listener(|this, v: &bool, _, cx| {
                        this.set_visible(*v);
                        cx.notify();
                    })),
            )
            .child(
                Button::new("settings")
                    .ghost()
                    .label(if self.show_settings { "Done" } else { "Settings" })
                    .on_click(cx.listener(|this, _, _, cx| {
                        if this.show_settings {
                            this.save_device_name(cx);
                        }
                        this.show_settings = !this.show_settings;
                        cx.notify();
                    })),
            )
    }

    fn render_main(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();

        let mut body = v_flex().p_4().gap_4();

        if self.bluetooth == Some(BluetoothState::Off) {
            body = body.child(
                h_flex()
                    .p_3()
                    .gap_3()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.warning)
                    .child(div().flex_1().text_sm().child(
                        "Bluetooth is off. You can only share with devices on the same Wi-Fi network.",
                    ))
                    .child(
                        Button::new("bt-on")
                            .small()
                            .label("Turn on")
                            .loading(self.bluetooth_busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.enable_bluetooth();
                                cx.notify();
                            })),
                    ),
            );
        }

        if self.firewall != Firewall::None && !self.firewall_rules_current() {
            body = body.child(
                v_flex()
                    .p_3()
                    .gap_2()
                    .rounded_lg()
                    .border_1()
                    .border_color(theme.warning)
                    .child(
                        h_flex()
                            .gap_3()
                            .child(div().flex_1().text_sm().child(format!(
                                "{} is active and may block files sent to this PC.",
                                self.firewall.name()
                            )))
                            .child(
                                Button::new("fw-allow")
                                    .small()
                                    .label("Allow Quick Share")
                                    .loading(self.firewall_busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.allow_firewall(cx);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                Button::new("fw-dismiss")
                                    .ghost()
                                    .small()
                                    .label("Dismiss")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.settings.firewall_rule_added = true;
                                        this.settings.firewall_rules_version = firewall::RULES_VERSION;
                                        this.settings.save();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .when_some(self.firewall_msg.clone(), |d, m| {
                        d.child(div().text_xs().text_color(theme.muted_foreground).child(m))
                    }),
            );
        }

        if !self.skipped_empty.is_empty() {
            body = body.child(
                h_flex()
                    .p_3()
                    .gap_3()
                    .rounded_lg()
                    .bg(theme.accent)
                    .child(div().flex_1().text_sm().child(format!(
                        "Left out {}: it's empty, and phones refuse empty files.",
                        self.skipped_empty.join(", ")
                    )))
                    .child(
                        Button::new("dismiss-empty")
                            .ghost()
                            .small()
                            .label("OK")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.skipped_empty.clear();
                                cx.notify();
                            })),
                    ),
            );
        }

        if self.nearby_hint {
            body = body.child(
                h_flex()
                    .p_3()
                    .gap_3()
                    .rounded_lg()
                    .bg(theme.accent)
                    .child(div().flex_1().text_sm().child("A nearby device is trying to share. Turn on visibility to receive."))
                    .child(
                        Button::new("make-visible")
                            .primary()
                            .small()
                            .label("Turn on")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.set_visible(true);
                                cx.notify();
                            })),
                    ),
            );
        }

        // ---- send panel
        let drop_zone = div()
            .id("drop-zone")
            .p_4()
            .rounded_lg()
            .border_2()
            .border_dashed()
            .border_color(theme.border)
            .drag_over::<ExternalPaths>(|style, _, _, cx| style.border_color(cx.theme().primary).bg(cx.theme().accent))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, _, cx| {
                this.add_outgoing(paths.paths().iter().cloned());
                cx.notify();
            }))
            .child(if self.outgoing.is_empty() {
                v_flex()
                    .items_center()
                    .gap_2()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Send files"))
                    .child(
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child("Drop files here, paste with Ctrl+V, or choose them"),
                    )
                    .child(
                        Button::new("choose")
                            .primary()
                            .label("Choose files…")
                            .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx))),
                    )
                    .into_any_element()
            } else {
                let total: u64 = self
                    .outgoing
                    .iter()
                    .filter_map(|p| std::fs::metadata(p).ok())
                    .map(|m| m.len())
                    .sum();
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(
                                div().flex_1().font_weight(FontWeight::SEMIBOLD).child(format!(
                                    "{} file{} · {}",
                                    self.outgoing.len(),
                                    if self.outgoing.len() == 1 { "" } else { "s" },
                                    human_bytes(total as f64)
                                )),
                            )
                            .child(
                                Button::new("add-more")
                                    .ghost()
                                    .small()
                                    .label("Add…")
                                    .on_click(cx.listener(|this, _, _, cx| this.pick_files(cx))),
                            )
                            .child(
                                Button::new("clear")
                                    .ghost()
                                    .small()
                                    .label("Clear")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.clear_outgoing();
                                        cx.notify();
                                    })),
                            ),
                    )
                    .children(self.outgoing.iter().take(6).map(|p| {
                        div()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .truncate()
                            .child(
                                p.file_name()
                                    .map(|n| n.to_string_lossy().into_owned())
                                    .unwrap_or_default(),
                            )
                    }))
                    .when(self.outgoing.len() > 6, |d| {
                        d.child(
                            div()
                                .text_sm()
                                .text_color(theme.muted_foreground)
                                .child(format!("…and {} more", self.outgoing.len() - 6)),
                        )
                    })
                    .into_any_element()
            });
        body = body.child(drop_zone);

        // ---- nearby devices
        if !self.outgoing.is_empty() {
            let devices = self.visible_devices();
            let mut list = v_flex().gap_2().child(
                h_flex()
                    .gap_2()
                    .child(div().font_weight(FontWeight::SEMIBOLD).child("Nearby devices"))
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("searching…"),
                    ),
            );
            if devices.is_empty() {
                list = list.child(
                    div().text_sm().text_color(theme.muted_foreground).child(
                        "Open Quick Share on your phone (or pull down Quick Settings → Quick Share) and keep the screen on.",
                    ),
                );
            }
            for ei in devices {
                let id = ei.id.clone();
                let ble = ei.ble_addr.is_some();
                let connecting = self.connecting_id.as_deref() == Some(id.as_str());
                let busy = self.connecting_id.is_some();
                list = list.child(
                    h_flex()
                        .id(SharedString::from(format!("dev-{id}")))
                        .p_3()
                        .gap_3()
                        .rounded_lg()
                        .border_1()
                        .border_color(theme.border)
                        .when(!busy, |d| {
                            d.cursor_pointer()
                                .hover(|s| s.bg(theme.accent))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.send_to(&id);
                                    cx.notify();
                                }))
                        })
                        .child(div().text_xl().child(device_glyph(ei.rtype.as_ref())))
                        .child(
                            v_flex()
                                .flex_1()
                                .child(endpoint_label(ei))
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(theme.muted_foreground)
                                        .child(match (ble, ei.name.is_some()) {
                                            (true, _) => "via Bluetooth",
                                            (false, true) => "on this network",
                                            (false, false) => "on this network · name appears once connected",
                                        }),
                                ),
                        )
                        .when(connecting, |d| {
                            d.child(div().text_sm().text_color(theme.muted_foreground).child("Connecting…"))
                        }),
                );
            }
            body = body.child(list);
        }

        // ---- transfers
        if !self.transfers.is_empty() {
            body = body.child(
                h_flex()
                    .child(div().flex_1().font_weight(FontWeight::SEMIBOLD).child("Transfers"))
                    .when(self.transfers.iter().any(|t| t.is_done()), |d| {
                        d.child(
                            Button::new("clear-done")
                                .ghost()
                                .small()
                                .label("Clear finished")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.transfers.retain(|t| !t.is_done());
                                    cx.notify();
                                })),
                        )
                    }),
            );
            for (i, t) in self.transfers.iter().enumerate() {
                body = body.child(self.render_transfer(i, t, cx));
            }
        }

        body
    }

    fn render_transfer(&self, ix: usize, t: &Transfer, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let id = t.id.clone();
        let inbound = t.kind == TransferKind::Inbound;
        let meta = t.meta.as_ref();

        let mut card = v_flex()
            .p_3()
            .gap_2()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .child(div().text_xl().child(device_glyph(
                        meta.and_then(|m| m.source.as_ref()).map(|s| &s.device_type),
                    )))
                    .child(
                        v_flex()
                            .flex_1()
                            .child(
                                div().font_weight(FontWeight::SEMIBOLD).child(format!(
                                    "{} {}",
                                    if inbound { "From" } else { "To" },
                                    t.peer_name()
                                )),
                            )
                            .child(
                                div()
                                    .text_sm()
                                    .text_color(match t.state {
                                        TransferState::Finished => theme.success,
                                        TransferState::Disconnected | TransferState::Rejected => theme.danger,
                                        _ => theme.muted_foreground,
                                    })
                                    .child(state_label(t)),
                            ),
                    ),
            );

        if let Some(note) = link_note(t) {
            card = card.child(div().text_xs().text_color(theme.muted_foreground).child(note));
        }

        // Why this link: explain the routing choice and offer to change it.
        if let Some(rn) = meta.and_then(|m| m.route_note)
            && t.is_active()
        {
            let mut row = h_flex()
                .gap_2()
                .items_center()
                .child(div().flex_1().text_xs().text_color(theme.muted_foreground).child(route_note_text(rn)));
            if rn == RouteNote::NetworkBlockedBefore {
                row = row.child(
                    Button::new(SharedString::from(format!("route-forget-{ix}")))
                        .ghost()
                        .xsmall()
                        .label("Try same Wi-Fi next time")
                        .on_click(cx.listener(|_, _, _, cx| {
                            rqs_lib::hdl::route::forget_blocking_networks();
                            cx.notify();
                        })),
                );
            }
            row = row.child(
                Button::new(SharedString::from(format!("route-change-{ix}")))
                    .ghost()
                    .xsmall()
                    .label("Change")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.show_settings = true;
                        cx.notify();
                    })),
            );
            card = card.child(row);
        }

        if let Some(summary) = meta.and_then(payload_summary) {
            card = card.child(div().text_sm().truncate().child(summary));
        }

        // PIN: both sides must show the same code.
        if let Some(pin) = meta.and_then(|m| m.pin_code.clone())
            && !t.is_done()
            && !t.is_active()
        {
            card = card.child(
                h_flex()
                    .gap_2()
                    .text_sm()
                    .child(div().text_color(theme.muted_foreground).child("PIN"))
                    .child(div().font_weight(FontWeight::BOLD).child(pin))
                    .child(
                        div()
                            .text_color(theme.muted_foreground)
                            .child("· make sure it matches the other device"),
                    ),
            );
        }

        // Progress.
        if let Some(m) = meta
            && t.is_active()
            && m.total_bytes > 0
        {
            let pct = (m.ack_bytes as f32 / m.total_bytes as f32 * 100.0).clamp(0.0, 100.0);
            let mut detail = format!(
                "{} of {}",
                human_bytes(m.ack_bytes as f64),
                human_bytes(m.total_bytes as f64)
            );
            if let Some(r) = t.rate
                && r.bytes_per_sec > 0.0
            {
                detail.push_str(&format!(" · {}/s", human_bytes(r.bytes_per_sec)));
                // On Bluetooth the rate is a trickle until the switch to
                // Wi-Fi; an estimate from it ("5h left") would mislead.
                if m.medium != Some(TransferMedium::Bluetooth) {
                    let remaining =
                        (m.total_bytes.saturating_sub(m.ack_bytes)) as f64 / r.bytes_per_sec;
                    detail.push_str(&format!(" · {} left", human_duration(remaining)));
                }
            }
            card = card
                .child(Progress::new(SharedString::from(format!("progress-{ix}"))).value(pct))
                .child(div().text_xs().text_color(theme.muted_foreground).child(detail));
        }

        // Actions.
        let mut actions = h_flex().gap_2().justify_end();
        if inbound && t.state == TransferState::WaitingForUserConsent {
            let trust = t.trust_sender;
            let id_a = id.clone();
            let id_d = id.clone();
            let id_t = id.clone();
            actions = actions
                .child(
                    div().flex_1().child(
                        Checkbox::new(SharedString::from(format!("trust-{ix}")))
                            .label("Always accept from this device")
                            .checked(trust)
                            .on_click(cx.listener(move |this, v: &bool, _, cx| {
                                if let Some(t) = this.transfers.iter_mut().find(|t| t.id == id_t) {
                                    t.trust_sender = *v;
                                }
                                cx.notify();
                            })),
                    ),
                )
                .child(
                    Button::new(SharedString::from(format!("decline-{ix}")))
                        .label("Decline")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.respond(&id_d, false);
                            cx.notify();
                        })),
                )
                .child(
                    Button::new(SharedString::from(format!("accept-{ix}")))
                        .primary()
                        .label("Accept")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.respond(&id_a, true);
                            cx.notify();
                        })),
                );
        } else if !t.is_done() && t.state != TransferState::Initial {
            let id_c = id.clone();
            actions = actions.child(
                Button::new(SharedString::from(format!("cancel-{ix}")))
                    .small()
                    .label("Cancel")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.engine.send(Command::Action {
                            id: id_c.clone(),
                            action: TransferAction::TransferCancel,
                        });
                        cx.notify();
                    })),
            );
        } else if t.state == TransferState::Finished && inbound {
            if let Some(m) = meta {
                match &m.payload {
                    Some(TransferPayload::Files(_)) => {
                        if let Some(first) = m.saved_paths.as_ref().and_then(|p| p.first()).cloned() {
                            let single = m.saved_paths.as_ref().is_some_and(|p| p.len() == 1);
                            if single {
                                let f = PathBuf::from(&first);
                                actions = actions.child(
                                    Button::new(SharedString::from(format!("open-{ix}")))
                                        .small()
                                        .label("Open")
                                        .on_click(move |_, _, cx| cx.open_with_system(&f)),
                                );
                            }
                            let f = PathBuf::from(first);
                            actions = actions.child(
                                Button::new(SharedString::from(format!("reveal-{ix}")))
                                    .small()
                                    .label("Show in folder")
                                    .on_click(move |_, _, cx| cx.reveal_path(&f)),
                            );
                        } else if let Some(dir) = m.destination.clone() {
                            let d = PathBuf::from(dir);
                            actions = actions.child(
                                Button::new(SharedString::from(format!("folder-{ix}")))
                                    .small()
                                    .label("Open folder")
                                    .on_click(move |_, _, cx| cx.open_with_system(&d)),
                            );
                        }
                    }
                    Some(TransferPayload::Text(s)) | Some(TransferPayload::Url(s)) => {
                        card = card.child(
                            div()
                                .p_2()
                                .rounded_md()
                                .bg(theme.muted)
                                .text_sm()
                                .child(s.chars().take(500).collect::<String>()),
                        );
                        let text = s.clone();
                        actions = actions.child(
                            Button::new(SharedString::from(format!("copy-{ix}")))
                                .small()
                                .label("Copy")
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(text.clone()))
                                }),
                        );
                        if matches!(m.payload, Some(TransferPayload::Url(_))) {
                            let url = s.clone();
                            actions = actions.child(
                                Button::new(SharedString::from(format!("openurl-{ix}")))
                                    .small()
                                    .label("Open link")
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            );
                        }
                    }
                    Some(TransferPayload::Wifi { ssid, password, .. }) => {
                        card = card.child(
                            div().text_sm().child(format!("Network: {ssid}")),
                        );
                        let pw = password.clone();
                        actions = actions.child(
                            Button::new(SharedString::from(format!("copypw-{ix}")))
                                .small()
                                .label("Copy password")
                                .on_click(move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(pw.clone()))
                                }),
                        );
                    }
                    None => {}
                }
            }
        }

        card.child(actions)
    }

    fn render_settings(&self, name_input: Entity<InputState>, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let download_dir = self.settings.effective_download_dir();

        let section = |title: &'static str, desc: &'static str| {
            v_flex()
                .gap_1()
                .child(div().font_weight(FontWeight::SEMIBOLD).child(title))
                .child(div().text_sm().text_color(theme.muted_foreground).child(desc))
        };

        let mut trusted = v_flex().gap_2();
        if self.settings.trusted_devices.is_empty() {
            trusted = trusted.child(
                div()
                    .text_sm()
                    .text_color(theme.muted_foreground)
                    .child("None yet. Tick “Always accept” on an incoming request to add one."),
            );
        }
        for (i, name) in self.settings.trusted_devices.iter().enumerate() {
            let n = name.clone();
            trusted = trusted.child(
                h_flex()
                    .gap_2()
                    .child(div().flex_1().child(name.clone()))
                    .child(
                        Button::new(SharedString::from(format!("untrust-{i}")))
                            .ghost()
                            .small()
                            .label("Remove")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.settings.trusted_devices.retain(|x| x != &n);
                                this.settings.save();
                                cx.notify();
                            })),
                    ),
            );
        }

        let connection_button = |id: &'static str, label: &'static str, value: Connection| {
            Button::new(id)
                .small()
                .label(label)
                .selected(self.settings.connection == value)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.settings.connection = value;
                    this.settings.save();
                    rqs_lib::hdl::route::set_connection_preference(value.to_engine());
                    cx.notify();
                }))
        };
        let connection_desc = match self.settings.connection {
            Connection::Automatic => {
                "Bluetooth for small files, your shared Wi-Fi when it works, otherwise a direct Wi-Fi link."
            }
            Connection::Bluetooth => {
                "Never switches to Wi-Fi. Your PC stays online, but it's slow: about 25 KB/s (2 MB takes over a minute)."
            }
            Connection::SameWifi => {
                "Only your shared Wi-Fi network. If phone and PC can't reach each other on it, the transfer stays on Bluetooth."
            }
            Connection::DirectWifi => {
                "Always a direct phone-to-PC Wi-Fi link, even on a shared network. Your PC leaves its Wi-Fi during the transfer."
            }
        };
        let blocked = rqs_lib::hdl::route::blocking_networks();
        let mut blocked_row = v_flex().gap_1();
        if !blocked.is_empty() {
            blocked_row = blocked_row.child(
                h_flex()
                    .gap_2()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "Skipping the shared Wi-Fi on {} for now: it blocked phone-to-PC connections twice in the last 30 minutes.",
                                blocked.join(", ")
                            )),
                    )
                    .child(
                        Button::new("forget-blocked")
                            .ghost()
                            .small()
                            .label("Forget")
                            .on_click(cx.listener(|_, _, _, cx| {
                                rqs_lib::hdl::route::forget_blocking_networks();
                                cx.notify();
                            })),
                    ),
            );
        }

        let appearance_button = |id: &'static str, label: &'static str, value: Appearance| {
            Button::new(id)
                .small()
                .label(label)
                .selected(self.settings.appearance == value)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.settings.appearance = value;
                    this.settings.save();
                    apply_appearance(value, window, cx);
                    cx.notify();
                }))
        };

        v_flex()
            .p_4()
            .gap_6()
            .child(
                v_flex()
                    .gap_2()
                    .child(section("Appearance", ""))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(appearance_button("appearance-system", "System", Appearance::System))
                            .child(appearance_button("appearance-light", "Light", Appearance::Light))
                            .child(appearance_button("appearance-dark", "Dark", Appearance::Dark)),
                    ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section("Connection", "For transfers without a shared network, or that start over Bluetooth."))
                    .child(
                        h_flex()
                            .gap_2()
                            .flex_wrap()
                            .child(connection_button("conn-auto", "Automatic", Connection::Automatic))
                            .child(connection_button("conn-bt", "Bluetooth only", Connection::Bluetooth))
                            .child(connection_button("conn-lan", "Same Wi-Fi network", Connection::SameWifi))
                            .child(connection_button("conn-direct", "Direct Wi-Fi", Connection::DirectWifi)),
                    )
                    .child(div().text_sm().text_color(theme.muted_foreground).child(connection_desc))
                    .child(blocked_row),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section(
                        "Background",
                        if self.tray.is_some() {
                            "Keep receiving after the window is closed. Open or quit GuickShare from its tray icon."
                        } else {
                            "No system tray is available, so closing the window quits GuickShare."
                        },
                    ))
                    .child(
                        Switch::new("start-at-login")
                            .label("Start at login, in the tray")
                            .checked(crate::autostart::is_enabled())
                            .disabled(self.tray.is_none())
                            .on_change(cx.listener(|_, v: &bool, _, cx| {
                                if let Err(e) = crate::autostart::set_enabled(*v) {
                                    tracing::warn!("autostart: {e}");
                                }
                                cx.notify();
                            })),
                    )
                    .child(
                        Switch::new("background-on-close")
                            .label("Keep running in the tray when closed")
                            .checked(self.runs_in_background())
                            .disabled(self.tray.is_none())
                            .on_change(cx.listener(|this, v: &bool, _, cx| {
                                this.settings.background_on_close = *v;
                                this.settings.save();
                                this.apply_quit_mode(cx);
                                cx.notify();
                            })),
                    ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section(
                        "Device name",
                        "How this PC appears on phones. Applied when you press Done (restarts sharing).",
                    ))
                    .child(Input::new(&name_input)),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section("Save received files to", ""))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().flex_1().text_sm().truncate().child(download_dir.display().to_string()))
                            .child(
                                Button::new("pick-dir")
                                    .small()
                                    .label("Change…")
                                    .on_click(cx.listener(|this, _, _, cx| this.pick_download_dir(cx))),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .gap_2()
                    .child(section(
                        "Trusted devices",
                        "Transfers up to 1 GB from these devices are accepted without asking. Matching is by device name, which anyone can copy, so larger transfers still ask.",
                    ))
                    .child(trusted),
            )
            .child(self.render_connectivity(cx))
            .child(
                h_flex().child(
                    Button::new("open-logs")
                        .small()
                        .label("Open log folder")
                        .on_click(|_, _, cx| {
                            if let Some(dir) = crate::log_dir() {
                                let _ = std::fs::create_dir_all(&dir);
                                cx.open_with_system(&dir);
                            }
                        }),
                ),
            )
            .child(
                v_flex().gap_1().child(section(
                    "About",
                    "Sending over Bluetooth or without a shared Wi-Fi network uses NetworkManager to join or host a temporary hotspot; your PC's Wi-Fi may briefly disconnect.",
                )),
            )
    }
}

impl QuickShareApp {
    fn render_connectivity(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme().clone();
        let bt = match &self.bluetooth {
            None => "Checking…".to_string(),
            Some(BluetoothState::On) => "On: phones can find this PC without a shared network".into(),
            Some(BluetoothState::Off) => "Off: same-network transfers only".into(),
            Some(BluetoothState::NoAdapter) => "No Bluetooth adapter found".into(),
            Some(BluetoothState::Unavailable(e)) => format!("Unavailable ({e})"),
        };
        let port = if self.lan_port == 0 {
            "not listening".to_string()
        } else if self.lan_port == firewall::LAN_TCP_PORT as u32 {
            format!("TCP {}", self.lan_port)
        } else {
            format!(
                "TCP {} (port {} was busy, so firewall rules won't match)",
                self.lan_port,
                firewall::LAN_TCP_PORT
            )
        };
        let row = |k: &'static str, v: String| {
            h_flex()
                .gap_2()
                .text_sm()
                .child(div().w(px(110.)).text_color(theme.muted_foreground).child(k))
                .child(div().flex_1().child(v))
        };

        v_flex()
            .gap_2()
            .child(div().font_weight(FontWeight::SEMIBOLD).child("Connectivity"))
            .child(row("Bluetooth", bt))
            .child(row("Listening on", port))
            .child(row(
                "Firewall",
                match self.firewall {
                    Firewall::None => "none detected".into(),
                    fw if self.firewall_rules_current() => format!("{} (rule added)", fw.name()),
                    fw => format!("{} (Quick Share ports may be blocked)", fw.name()),
                },
            ))
            .when(self.firewall != Firewall::None, |d| {
                d.child(
                    h_flex().child(
                        Button::new("fw-allow-settings")
                            .small()
                            .label(format!(
                                "Allow ports {} and {}",
                                firewall::LAN_TCP_PORT,
                                firewall::HOTSPOT_TCP_PORT
                            ))
                            .loading(self.firewall_busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.allow_firewall(cx);
                                cx.notify();
                            })),
                    ),
                )
            })
            .when_some(self.firewall_msg.clone(), |d, m| {
                d.child(div().text_xs().text_color(theme.muted_foreground).child(m))
            })
    }
}
