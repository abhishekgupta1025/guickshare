//! Headless test driver for the engine, for interop testing without the GUI.
//!
//!   cargo run -p rqs_lib --example qs_test -- discover [secs]
//!   cargo run -p rqs_lib --example qs_test -- send <file>... --to <name-substring> [--ble]
//!   cargo run -p rqs_lib --example qs_test -- receive [--dir <dir>] [--accept|--decline] [--secs N]
//!
//! Exit code 0 means the transfer reached `Finished` (or discovery found
//! something); anything else is a failure, with the reason in the log.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use rqs_lib::channel::{ChannelMessage, Message, TransferAction};
use rqs_lib::{EndpointInfo, OutboundPayload, RQS, SendInfo, TransferState, Visibility};
use tokio::sync::broadcast;

fn usage() -> ! {
    eprintln!(
        "usage: qs_test discover [secs]\n       qs_test send <file>... --to <name> [--ble] [--secs N]\n       qs_test receive [--dir D] [--accept|--decline] [--secs N]"
    );
    std::process::exit(2)
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,mdns_sd=warn".into()),
        )
        .init();

    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(mode) = args.first().cloned() else { usage() };
    let flag = |name: &str| args.iter().position(|a| a == name).and_then(|i| args.get(i + 1)).cloned();
    let secs: u64 = flag("--secs").and_then(|s| s.parse().ok()).unwrap_or(match mode.as_str() {
        "discover" => args.get(1).and_then(|s| s.parse().ok()).unwrap_or(15),
        _ => 120,
    });
    let name = std::env::var("QS_NAME").unwrap_or_else(|_| "GuickShare-test".into());

    let code = match mode.as_str() {
        "discover" => discover(&name, secs).await,
        "send" => {
            let to = flag("--to").unwrap_or_else(|| usage());
            let files: Vec<String> = args[1..]
                .iter()
                .take_while(|a| !a.starts_with("--"))
                .map(|f| std::fs::canonicalize(f).unwrap_or_else(|_| PathBuf::from(f)).to_string_lossy().into_owned())
                .collect();
            if files.is_empty() {
                usage()
            }
            send(&name, files, &to, args.iter().any(|a| a == "--ble"), secs).await
        }
        "receive" => {
            let dir = flag("--dir").map(PathBuf::from);
            let decision = if args.iter().any(|a| a == "--decline") {
                Some(TransferAction::ConsentDecline)
            } else if args.iter().any(|a| a == "--accept") {
                Some(TransferAction::ConsentAccept)
            } else {
                None
            };
            receive(&name, dir, decision, secs).await
        }
        _ => usage(),
    };
    std::process::exit(code);
}

async fn start(name: &str, visible: bool, dir: Option<PathBuf>) -> (RQS, tokio::sync::mpsc::Sender<SendInfo>) {
    let vis = if visible { Visibility::Visible } else { Visibility::Invisible };
    let mut rqs = RQS::new(vis, None, dir, Some(name.to_string()));
    let (tx, _ble) = rqs.run().await.expect("engine failed to start");
    (rqs, tx)
}

async fn discover(name: &str, secs: u64) -> i32 {
    let (mut rqs, _tx) = start(name, false, None).await;
    let (dtx, mut drx) = broadcast::channel::<EndpointInfo>(64);
    rqs.discovery(dtx).expect("discovery");
    let deadline = Instant::now() + Duration::from_secs(secs);
    let mut found = 0;
    while let Ok(Ok(ei)) = tokio::time::timeout_at(deadline.into(), drx.recv()).await {
        found += 1;
        println!(
            "FOUND id={} name={:?} type={:?} ip={:?} port={:?} ble={} present={:?}",
            ei.id, ei.name, ei.rtype, ei.ip, ei.port, ei.ble_addr.is_some(), ei.present
        );
    }
    rqs.stop().await;
    if found > 0 { 0 } else { 1 }
}

async fn send(name: &str, files: Vec<String>, to: &str, force_ble: bool, secs: u64) -> i32 {
    let (mut rqs, tx) = start(name, false, None).await;
    let mut msgs = rqs.message_sender.subscribe();
    let (dtx, mut drx) = broadcast::channel::<EndpointInfo>(64);
    rqs.discovery(dtx).expect("discovery");

    let deadline = Instant::now() + Duration::from_secs(secs);
    let target = loop {
        match tokio::time::timeout_at(deadline.into(), drx.recv()).await {
            Ok(Ok(ei)) => {
                let n = ei.name.clone().unwrap_or_default();
                println!("FOUND {n:?} ble={} ip={:?}", ei.ble_addr.is_some(), ei.ip);
                let ble = ei.ble_addr.is_some();
                if n.to_lowercase().contains(&to.to_lowercase()) && ei.present != Some(false) && (ble == force_ble || (!force_ble && ei.ip.is_some())) {
                    break ei;
                }
            }
            _ => {
                println!("RESULT no-device");
                return 3;
            }
        }
    };

    let ble = target.ble_addr.is_some();
    let addr = match (&target.ip, &target.port) {
        (Some(ip), Some(port)) => format!("{ip}:{port}"),
        _ => String::new(),
    };
    println!("SENDING to {:?} via {}", target.name, if ble { "BLE" } else { "LAN" });
    let started = Instant::now();
    tx.send(SendInfo {
        id: target.id.clone(),
        name: target.name.clone().unwrap_or_default(),
        addr,
        ob: OutboundPayload::Files(files),
        ble,
    })
    .await
    .expect("send queue");

    let code = follow(&mut msgs, None, deadline, started).await;
    rqs.stop().await;
    code
}

async fn receive(name: &str, dir: Option<PathBuf>, decision: Option<TransferAction>, secs: u64) -> i32 {
    let (mut rqs, _tx) = start(name, true, dir).await;
    let mut msgs = rqs.message_sender.subscribe();
    println!("READY visible as {name:?}");
    let deadline = Instant::now() + Duration::from_secs(secs);
    let sender = rqs.message_sender.clone();
    // On Ctrl-C / SIGINT, fall through to rqs.stop() so sessions drop and a
    // hosted hotspot is torn down (a hard kill would strand it).
    let code = tokio::select! {
        c = follow(&mut msgs, decision.map(|d| (d, sender)), deadline, Instant::now()) => c,
        _ = tokio::signal::ctrl_c() => {
            println!("RESULT interrupted");
            130
        }
    };
    // Stay up briefly, like the app would, so session teardown (e.g. the
    // incomplete-file cleanup) runs and logs before the engine stops.
    tokio::time::sleep(Duration::from_secs(3)).await;
    rqs.stop().await;
    code
}

/// Prints state changes until a terminal state; returns 0 on Finished.
async fn follow(
    msgs: &mut broadcast::Receiver<ChannelMessage>,
    decide: Option<(TransferAction, broadcast::Sender<ChannelMessage>)>,
    deadline: Instant,
    started: Instant,
) -> i32 {
    let mut last: Option<TransferState> = None;
    // Throughput is measured from the first byte-moving state, so consent
    // and handshake time don't count.
    let mut xfer_start: Option<Instant> = None;
    loop {
        let msg = match tokio::time::timeout_at(deadline.into(), msgs.recv()).await {
            Ok(Ok(m)) => m,
            Ok(Err(broadcast::error::RecvError::Lagged(_))) => continue,
            _ => {
                println!("RESULT timeout last={last:?}");
                return 4;
            }
        };
        let Message::Client(c) = &msg.msg else { continue };
        let Some(state) = c.state.clone() else { continue };
        if xfer_start.is_none()
            && matches!(state, TransferState::SendingFiles | TransferState::ReceivingFiles)
        {
            xfer_start = Some(Instant::now());
        }
        if last.as_ref() != Some(&state) {
            let meta = c.metadata.as_ref();
            println!(
                "STATE {:?} {:?} pin={:?} bytes={}/{} files={:?} saved={:?}",
                c.kind,
                state,
                meta.and_then(|m| m.pin_code.clone()),
                meta.map(|m| m.ack_bytes).unwrap_or(0),
                meta.map(|m| m.total_bytes).unwrap_or(0),
                meta.and_then(|m| m.payload.clone()),
                meta.and_then(|m| m.saved_paths.clone()),
            );
            last = Some(state.clone());
        }
        if state == TransferState::WaitingForUserConsent
            && let Some((action, tx)) = &decide
        {
            println!("DECIDE {action:?}");
            let _ = tx.send(ChannelMessage { id: msg.id.clone(), msg: Message::Lib { action: action.clone() } });
        }
        match state {
            TransferState::Finished => {
                let total = c.metadata.as_ref().map(|m| m.total_bytes).unwrap_or(0) as f64;
                let total_secs = started.elapsed().as_secs_f64();
                let xfer_secs = xfer_start.map(|t| t.elapsed().as_secs_f64()).unwrap_or(total_secs);
                println!(
                    "RESULT finished: {:.1} MB in {xfer_secs:.1}s = {:.1} MB/s (total incl. handshake {total_secs:.1}s)",
                    total / 1e6,
                    total / xfer_secs / 1e6
                );
                return 0;
            }
            TransferState::Rejected => { println!("RESULT rejected"); return 5; }
            TransferState::Cancelled => { println!("RESULT cancelled"); return 6; }
            TransferState::Disconnected => { println!("RESULT disconnected"); return 7; }
            _ => {}
        }
    }
}
