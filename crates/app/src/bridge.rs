//! Bridge between the tokio-based Quick Share engine and the GPUI frontend.
//!
//! The engine runs on its own multi-threaded tokio runtime. The UI talks to it
//! through [`EngineHandle::send`] (fire-and-forget commands) and receives
//! [`EngineEvent`]s on an `async_channel`, which GPUI's executor can await.

use std::path::PathBuf;
use std::thread;

use rqs_lib::channel::{ChannelMessage, Message, MessageClient, TransferAction};
use rqs_lib::{BluetoothState, EndpointInfo, RQS, SendInfo, Visibility};
use tokio::sync::{broadcast, mpsc};

/// Commands from the UI to the engine.
#[derive(Debug)]
pub enum Command {
    StartDiscovery,
    StopDiscovery,
    SetVisible(bool),
    SetDownloadDir(PathBuf),
    /// Changing the advertised name requires restarting the services.
    Rename(String),
    Send(SendInfo),
    Action { id: String, action: TransferAction },
    /// Power the Bluetooth adapter on, then restart services so the BLE
    /// listeners that failed while it was off come up.
    EnableBluetooth,
}

/// Events from the engine to the UI.
#[derive(Debug, Clone)]
pub enum EngineEvent {
    /// Services are up; `port` is the LAN TCP port actually bound, which
    /// differs from the configured one if that was taken.
    Started { port: u32 },
    Bluetooth(BluetoothState),
    StartFailed(String),
    Endpoint(EndpointInfo),
    Transfer { id: String, client: MessageClient },
    /// A nearby device is trying to share; we may want to become visible.
    NearbySharing,
}

#[derive(Clone)]
pub struct EngineHandle {
    tx: mpsc::UnboundedSender<Command>,
}

impl EngineHandle {
    pub fn send(&self, cmd: Command) {
        if self.tx.send(cmd).is_err() {
            tracing::error!("Engine is gone; command dropped");
        }
    }
}

pub struct EngineConfig {
    pub device_name: Option<String>,
    pub download_dir: PathBuf,
    pub visible: bool,
    /// Fixed LAN port (so a firewall rule can target it). Falls back to a
    /// random port if it's taken.
    pub port: u16,
}

/// Start the engine on a dedicated runtime thread.
pub fn start(config: EngineConfig) -> (EngineHandle, async_channel::Receiver<EngineEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let (ev_tx, ev_rx) = async_channel::unbounded();

    thread::Builder::new()
        .name("guickshare-engine".into())
        .spawn(move || {
            let rt = tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .thread_name("guickshare-rt")
                .build()
                .expect("failed to build tokio runtime");
            rt.block_on(run(config, cmd_rx, ev_tx));
        })
        .expect("failed to spawn engine thread");

    (EngineHandle { tx: cmd_tx }, ev_rx)
}

fn visibility(visible: bool) -> Visibility {
    if visible {
        Visibility::Visible
    } else {
        Visibility::Invisible
    }
}

async fn run(
    config: EngineConfig,
    mut cmd_rx: mpsc::UnboundedReceiver<Command>,
    ev_tx: async_channel::Sender<EngineEvent>,
) {
    let mut rqs = RQS::new(
        visibility(config.visible),
        Some(config.port as u32),
        Some(config.download_dir),
        config.device_name,
    );

    // Engine -> UI: transfer state updates. `message_sender` lives as long as
    // `rqs`, so this survives stop()/run() restarts.
    {
        let mut rx = rqs.message_sender.subscribe();
        let ev_tx = ev_tx.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ChannelMessage { id, msg: Message::Client(client) }) => {
                        if ev_tx.send(EngineEvent::Transfer { id, client }).await.is_err() {
                            break;
                        }
                    }
                    // Lib messages are our own commands echoing back.
                    Ok(_) => {}
                    Err(broadcast::error::RecvError::Lagged(n)) => {
                        tracing::warn!("UI lagged behind {n} engine messages");
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    // Discovery results go through a broadcast channel the engine writes to.
    let (dch_tx, _) = broadcast::channel::<EndpointInfo>(64);
    {
        let mut rx = dch_tx.subscribe();
        let ev_tx = ev_tx.clone();
        tokio::spawn(async move {
            loop {
                match rx.recv().await {
                    Ok(ei) => {
                        if ev_tx.send(EngineEvent::Endpoint(ei)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });
    }

    let mut send_tx = match start_services(&mut rqs, &ev_tx).await {
        Some(tx) => tx,
        None => return,
    };
    let mut discovering = false;

    // SIGINT/SIGTERM (Ctrl-C, logout, `kill`) must still run teardown: a
    // session hosting a hotspot otherwise leaves the PC on it until the next
    // launch cleans up.
    let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        .expect("SIGTERM handler");
    loop {
        let cmd = tokio::select! {
            c = cmd_rx.recv() => match c { Some(c) => c, None => break },
            _ = tokio::signal::ctrl_c() => { tracing::info!("SIGINT: shutting down"); break }
            _ = sigterm.recv() => { tracing::info!("SIGTERM: shutting down"); break }
        };
        match cmd {
            Command::StartDiscovery => {
                if !discovering {
                    match rqs.discovery(dch_tx.clone()) {
                        Ok(()) => discovering = true,
                        Err(e) => tracing::error!("Couldn't start discovery: {e}"),
                    }
                }
            }
            Command::StopDiscovery => {
                rqs.stop_discovery();
                discovering = false;
            }
            Command::SetVisible(v) => rqs.change_visibility(visibility(v)),
            Command::SetDownloadDir(p) => rqs.set_download_path(Some(p)),
            Command::Rename(name) => {
                rqs.set_device_name(name);
                rqs.stop().await;
                discovering = false;
                send_tx = match start_services(&mut rqs, &ev_tx).await {
                    Some(tx) => tx,
                    None => return,
                };
            }
            Command::Send(info) => {
                if let Err(e) = send_tx.send(info).await {
                    tracing::error!("Couldn't queue send: {e}");
                }
            }
            Command::EnableBluetooth => {
                if let Err(e) = rqs_lib::set_bluetooth_powered(true).await {
                    tracing::error!("Couldn't power Bluetooth on: {e}");
                }
                // Give the adapter a moment to come up before BLE services bind.
                tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
                let _ = ev_tx.send(EngineEvent::Bluetooth(rqs_lib::bluetooth_state().await)).await;
                rqs.stop().await;
                discovering = false;
                send_tx = match start_services(&mut rqs, &ev_tx).await {
                    Some(tx) => tx,
                    None => return,
                };
            }
            Command::Action { id, action } => {
                let _ = rqs.message_sender.send(ChannelMessage {
                    id,
                    msg: Message::Lib { action },
                });
            }
        }
    }

    crate::instance::release();
    rqs.stop().await;
    // The signal arrived on the engine thread; the UI is still running.
    std::process::exit(0);
}

async fn start_services(
    rqs: &mut RQS,
    ev_tx: &async_channel::Sender<EngineEvent>,
) -> Option<mpsc::Sender<SendInfo>> {
    let mut result = rqs.run().await;
    if let Err(e) = &result
        && rqs.port_number.is_some()
    {
        tracing::warn!("Couldn't use the fixed port ({e}); falling back to a random one");
        rqs.port_number = None;
        result = rqs.run().await;
    }
    let _ = ev_tx.send(EngineEvent::Bluetooth(rqs_lib::bluetooth_state().await)).await;
    match result {
        Ok((send_tx, mut ble_rx)) => {
            let ev = ev_tx.clone();
            tokio::spawn(async move {
                loop {
                    match ble_rx.recv().await {
                        Ok(()) => {
                            if ev.send(EngineEvent::NearbySharing).await.is_err() {
                                break;
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {}
                        Err(broadcast::error::RecvError::Closed) => break,
                    }
                }
            });
            let port = rqs.port_number.unwrap_or_default();
            let _ = ev_tx.send(EngineEvent::Started { port }).await;
            Some(send_tx)
        }
        Err(e) => {
            tracing::error!("Engine failed to start: {e}");
            let _ = ev_tx.send(EngineEvent::StartFailed(e.to_string())).await;
            None
        }
    }
}
