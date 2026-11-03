//! Desktop notifications (freedesktop D-Bus) for when the window isn't in
//! front: incoming requests get Accept / Decline buttons and the PIN, and
//! finished transfers get an Open action. Button presses come back to the UI
//! as [`NotifyAction`]s.

use std::collections::HashMap;
use std::path::PathBuf;

use notify_rust::{Hint, Notification, NotificationResponse, Timeout, Urgency};

const APP_NAME: &str = "GuickShare";
const ICON: &str = "folder-remote";
/// Quick Share senders give up after about a minute without an answer.
const CONSENT_TIMEOUT_MS: u32 = 60_000;

#[derive(Debug, Clone)]
pub enum NotifyAction {
    Accept(String),
    Decline(String),
    /// The notification body was clicked: bring the window forward.
    Focus,
    Open(PathBuf),
}

pub struct Notifier {
    tx: async_channel::Sender<NotifyAction>,
    /// Whether the notification server actually shows action buttons.
    /// cosmic-notifications 1.11 advertises the "actions" capability but
    /// renders no buttons (verified on COSMIC), so it's treated as button-less.
    buttons: bool,
    /// Transfer id -> notification id of its pending consent request, so it
    /// can be replaced once answered elsewhere.
    consent: HashMap<String, u32>,
}

impl Notifier {
    pub fn new() -> (Self, async_channel::Receiver<NotifyAction>) {
        let (tx, rx) = async_channel::unbounded();
        let buttons = server_shows_buttons();
        tracing::info!("Notification action buttons: {}", if buttons { "supported" } else { "not shown by this desktop" });
        (Self { tx, buttons, consent: HashMap::new() }, rx)
    }

    /// When buttons aren't shown, an incoming request can't be answered from
    /// the notification, so the UI should raise its window instead.
    pub fn has_buttons(&self) -> bool {
        self.buttons
    }

    /// Ask the UI to bring its window forward.
    pub fn request_focus(&self) {
        let _ = self.tx.send_blocking(NotifyAction::Focus);
    }

    /// An incoming request waiting for the user.
    pub fn consent(&mut self, transfer_id: &str, from: &str, what: &str, pin: Option<&str>) {
        let mut body = match pin {
            Some(pin) => format!("{what}\nPIN {pin}: check it matches the other device"),
            None => what.to_string(),
        };
        if !self.buttons {
            body.push_str("\nOpen GuickShare to accept or decline.");
        }
        let mut n = Notification::new();
        n.appname(APP_NAME)
            .icon(ICON)
            .summary(&format!("{from} wants to share with you"))
            .body(&body)
            .action("default", "Show")
            .urgency(Urgency::Critical)
            .hint(Hint::Resident(true))
            .timeout(Timeout::Milliseconds(CONSENT_TIMEOUT_MS));
        if self.buttons {
            n.action("decline", "Decline").action("accept", "Accept");
        }
        let id = transfer_id.to_string();
        let tx = self.tx.clone();
        match n.show() {
            Ok(handle) => {
                self.consent.insert(id.clone(), handle.id());
                std::thread::spawn(move || {
                    let _ = handle.wait_for_response(|r: &NotificationResponse| {
                        let action = match r {
                            NotificationResponse::Action(a) if a == "accept" => {
                                Some(NotifyAction::Accept(id.clone()))
                            }
                            NotificationResponse::Action(a) if a == "decline" => {
                                Some(NotifyAction::Decline(id.clone()))
                            }
                            NotificationResponse::Default => Some(NotifyAction::Focus),
                            NotificationResponse::Action(a) if a == "default" => {
                                Some(NotifyAction::Focus)
                            }
                            _ => None,
                        };
                        if let Some(a) = action {
                            let _ = tx.send_blocking(a);
                        }
                    });
                });
            }
            Err(e) => tracing::warn!("Couldn't show notification: {e}"),
        }
    }

    /// The request was answered (here, in the window, or by the sender
    /// giving up): replace its notification so stale buttons don't linger.
    pub fn resolve(&mut self, transfer_id: &str, summary: &str) {
        let Some(nid) = self.consent.remove(transfer_id) else { return };
        let _ = Notification::new()
            .id(nid)
            .appname(APP_NAME)
            .icon(ICON)
            .summary(summary)
            .timeout(Timeout::Milliseconds(3000))
            .show();
    }

    /// A plain informational notification.
    pub fn info(&self, summary: &str, body: &str) {
        let _ = Notification::new()
            .appname(APP_NAME)
            .icon(ICON)
            .summary(summary)
            .body(body)
            .timeout(Timeout::Milliseconds(8000))
            .show();
    }

    /// A finished incoming transfer.
    pub fn received(&self, from: &str, what: &str, open: Option<PathBuf>) {
        let mut n = Notification::new();
        n.appname(APP_NAME)
            .icon(ICON)
            .summary(&format!("Received from {from}"))
            .body(what)
            .timeout(Timeout::Milliseconds(8000));
        if open.is_some() {
            n.action("open", "Open");
        }
        let tx = self.tx.clone();
        match n.show() {
            Ok(handle) => {
                std::thread::spawn(move || {
                    let _ = handle.wait_for_response(|r: &NotificationResponse| {
                        let action = match (r, &open) {
                            (NotificationResponse::Action(a), Some(p)) if a == "open" => {
                                Some(NotifyAction::Open(p.clone()))
                            }
                            (NotificationResponse::Default, _) => Some(NotifyAction::Focus),
                            _ => None,
                        };
                        if let Some(a) = action {
                            let _ = tx.send_blocking(a);
                        }
                    });
                });
            }
            Err(e) => tracing::warn!("Couldn't show notification: {e}"),
        }
    }
}

/// Whether the running notification server displays action buttons.
fn server_shows_buttons() -> bool {
    let caps = notify_rust::get_capabilities().unwrap_or_default();
    if !caps.iter().any(|c| c == "actions") {
        return false;
    }
    match notify_rust::get_server_information() {
        // Advertises "actions" but shows no buttons (cosmic-notifications 1.11).
        Ok(info) if info.name == "cosmic-notifications" => false,
        _ => true,
    }
}
