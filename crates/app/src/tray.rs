//! System-tray icon (StatusNotifierItem via ksni).
//!
//! Its menu lists pending incoming requests with Accept / Decline, so a
//! request can be answered on desktops whose notifications show no buttons
//! (COSMIC) and without hunting for the window. Also: a visibility toggle,
//! Open, and Quit.

use std::thread;

use ksni::menu::{CheckmarkItem, MenuItem, StandardItem};
use ksni::{Status, ToolTip, TrayMethods};

#[derive(Debug, Clone)]
pub enum TrayAction {
    Open,
    Accept(String),
    Decline(String),
    SetVisible(bool),
    Quit,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PendingRequest {
    pub id: String,
    pub from: String,
    pub pin: Option<String>,
    pub what: String,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct TrayState {
    pub visible: bool,
    pub pending: Vec<PendingRequest>,
}

struct GuickTray {
    state: TrayState,
    tx: async_channel::Sender<TrayAction>,
}

impl GuickTray {
    fn send(&self, a: TrayAction) {
        let _ = self.tx.try_send(a);
    }
}

impl ksni::Tray for GuickTray {
    // Clicking the icon opens the menu: that's where pending requests are.
    const MENU_ON_ACTIVATE: bool = true;

    fn id(&self) -> String {
        "guickshare".into()
    }
    fn title(&self) -> String {
        "GuickShare".into()
    }
    fn icon_name(&self) -> String {
        // Our own icon once installed (package or `make install`-style copy),
        // a stock one otherwise.
        let installed = ["/usr/share", "/usr/local/share"]
            .iter()
            .map(std::path::PathBuf::from)
            .chain(dirs::data_dir())
            .any(|d| d.join("icons/hicolor/scalable/apps/guickshare.svg").exists());
        if installed { "guickshare".into() } else { "folder-remote".into() }
    }
    fn attention_icon_name(&self) -> String {
        "dialog-information".into()
    }
    fn status(&self) -> Status {
        if self.state.pending.is_empty() { Status::Active } else { Status::NeedsAttention }
    }
    fn tool_tip(&self) -> ToolTip {
        let description = match self.state.pending.len() {
            0 if self.state.visible => "Visible to nearby devices".to_string(),
            0 => "Hidden from nearby devices".to_string(),
            1 => format!("{} wants to share with you", self.state.pending[0].from),
            n => format!("{n} incoming requests"),
        };
        ToolTip { title: "GuickShare".into(), description, ..Default::default() }
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        let mut items: Vec<MenuItem<Self>> = Vec::new();
        for req in &self.state.pending {
            let label = match &req.pin {
                Some(pin) => format!("{} · PIN {pin}", req.from),
                None => req.from.clone(),
            };
            items.push(StandardItem { label, enabled: false, ..Default::default() }.into());
            if !req.what.is_empty() {
                items.push(
                    StandardItem { label: req.what.clone(), enabled: false, ..Default::default() }
                        .into(),
                );
            }
            let (a, d) = (req.id.clone(), req.id.clone());
            items.push(
                StandardItem {
                    label: "Accept".into(),
                    icon_name: "emblem-ok-symbolic".into(),
                    activate: Box::new(move |t: &mut Self| t.send(TrayAction::Accept(a.clone()))),
                    ..Default::default()
                }
                .into(),
            );
            items.push(
                StandardItem {
                    label: "Decline".into(),
                    icon_name: "window-close-symbolic".into(),
                    activate: Box::new(move |t: &mut Self| t.send(TrayAction::Decline(d.clone()))),
                    ..Default::default()
                }
                .into(),
            );
            items.push(MenuItem::Separator);
        }
        items.push(
            StandardItem {
                label: "Open GuickShare".into(),
                activate: Box::new(|t: &mut Self| t.send(TrayAction::Open)),
                ..Default::default()
            }
            .into(),
        );
        items.push(
            CheckmarkItem {
                label: "Visible to nearby devices".into(),
                checked: self.state.visible,
                activate: Box::new(|t: &mut Self| {
                    let v = !t.state.visible;
                    t.send(TrayAction::SetVisible(v));
                }),
                ..Default::default()
            }
            .into(),
        );
        items.push(MenuItem::Separator);
        items.push(
            StandardItem {
                label: "Quit".into(),
                icon_name: "application-exit-symbolic".into(),
                activate: Box::new(|t: &mut Self| t.send(TrayAction::Quit)),
                ..Default::default()
            }
            .into(),
        );
        items
    }
}

/// Handle for pushing state to the tray; cheap to clone.
#[derive(Clone)]
pub struct Tray {
    tx: async_channel::Sender<TrayState>,
}

impl Tray {
    /// Starts the tray on its own thread. Returns `None` (logged) if there's
    /// no tray host; the app works without one.
    pub fn start(initial: TrayState) -> (Option<Self>, async_channel::Receiver<TrayAction>) {
        let (action_tx, action_rx) = async_channel::unbounded();
        let (state_tx, state_rx) = async_channel::unbounded::<TrayState>();
        let tray = GuickTray { state: initial, tx: action_tx };
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let spawned = thread::Builder::new().name("guickshare-tray".into()).spawn(move || {
            futures_lite::future::block_on(async move {
                let handle = match tray.spawn().await {
                    Ok(h) => {
                        let _ = ready_tx.send(true);
                        h
                    }
                    Err(e) => {
                        tracing::warn!("No system tray available: {e}");
                        let _ = ready_tx.send(false);
                        return;
                    }
                };
                while let Ok(state) = state_rx.recv().await {
                    if handle.update(|t| t.state = state).await.is_none() {
                        break;
                    }
                }
            });
        });
        let ok = spawned.is_ok() && ready_rx.recv().unwrap_or(false);
        (ok.then_some(Self { tx: state_tx }), action_rx)
    }

    pub fn set_state(&self, state: TrayState) {
        let _ = self.tx.try_send(state);
    }
}
