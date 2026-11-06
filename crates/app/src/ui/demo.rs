//! Sample transfers and devices for working on the UI without a phone.
//! Debug builds only: `GUICKSHARE_DEMO=1 guickshare [files…]` (or `=settings`,
//! `=activity` to open on that page).

use std::time::Instant;

use rqs_lib::hdl::info::{TransferMedium, TransferMetadata, TransferPayload, TransferPayloadKind};
use rqs_lib::hdl::route::RouteNote;
use rqs_lib::utils::RemoteDeviceInfo;

use super::*;

pub fn enabled() -> bool {
    std::env::var_os("GUICKSHARE_DEMO").is_some()
}

/// `GUICKSHARE_DEMO=settings` or `=activity` opens on that page.
pub fn page() -> Page {
    match std::env::var("GUICKSHARE_DEMO").as_deref() {
        Ok("settings") => Page::Settings,
        Ok("activity") => Page::Activity,
        _ => Page::Send,
    }
}

fn meta(id: &str, from: &str, kind: DeviceType, payload: TransferPayload, total: u64, ack: u64) -> TransferMetadata {
    TransferMetadata {
        id: id.into(),
        source: Some(RemoteDeviceInfo { name: from.into(), device_type: kind }),
        pin_code: None,
        payload_kind: match payload {
            TransferPayload::Files(_) => TransferPayloadKind::Files,
            TransferPayload::Text(_) => TransferPayloadKind::Text,
            TransferPayload::Url(_) => TransferPayloadKind::Url,
            TransferPayload::Wifi { .. } => TransferPayloadKind::WiFi,
        },
        payload_preview: None,
        payload: Some(payload),
        destination: Some("/home/user/Downloads".into()),
        saved_paths: None,
        total_bytes: total,
        ack_bytes: ack,
        medium: None,
        route_note: None,
    }
}

fn transfer(id: &str, kind: TransferKind, state: TransferState, meta: TransferMetadata) -> Transfer {
    Transfer {
        id: id.into(),
        kind,
        state,
        fallback_name: meta.source.as_ref().map(|s| s.name.clone()).unwrap_or_default(),
        meta: Some(meta),
        rate: None,
        trust_sender: false,
        last_progress: Some((0, Instant::now())),
        switched_at: None,
    }
}

pub fn transfers() -> Vec<Transfer> {
    let files = |names: &[&str]| TransferPayload::Files(names.iter().map(|s| s.to_string()).collect());

    let mut done = meta("d1", "Pixel 8", DeviceType::Phone, files(&["IMG_20261106_101500.jpg"]), 4_200_000, 4_200_000);
    done.saved_paths = Some(vec!["/home/user/Downloads/IMG_20261106_101500.jpg".into()]);
    done.medium = Some(TransferMedium::Bluetooth);

    let text = meta(
        "d2",
        "Galaxy S22 Ultra",
        DeviceType::Phone,
        TransferPayload::Url("https://example.com/some/long/article".into()),
        0,
        0,
    );

    let failed = meta("d3", "Galaxy Tab S9", DeviceType::Tablet, files(&["notes.pdf"]), 900_000, 0);

    let mut sending = meta(
        "a1",
        "Galaxy S22 Ultra",
        DeviceType::Phone,
        files(&["holiday.mp4", "a.jpg", "b.jpg"]),
        314_572_800,
        196_083_712,
    );
    sending.medium = Some(TransferMedium::HostedHotspot);
    sending.route_note = Some(RouteNote::NoSharedNetwork);
    let mut sending = transfer("a1", TransferKind::Outbound, TransferState::SendingFiles, sending);
    sending.rate = Some(Rate { at: Instant::now(), bytes: 196_083_712, bytes_per_sec: 47_000_000.0 });

    let mut asking = meta(
        "c1",
        "Pixel 8",
        DeviceType::Phone,
        files(&["Screenshot_20261106.png", "voice-note.m4a"]),
        2_500_000,
        0,
    );
    asking.pin_code = Some("4821".into());

    vec![
        transfer("d1", TransferKind::Inbound, TransferState::Finished, done),
        transfer("d2", TransferKind::Inbound, TransferState::Finished, text),
        transfer("d3", TransferKind::Outbound, TransferState::Disconnected, failed),
        sending,
        transfer("c1", TransferKind::Inbound, TransferState::WaitingForUserConsent, asking),
    ]
}

pub fn endpoints() -> Vec<EndpointInfo> {
    vec![
        EndpointInfo {
            id: "e1".into(),
            name: Some("Galaxy S22 Ultra".into()),
            rtype: Some(DeviceType::Phone),
            ble_addr: Some("00:00:00:00:00:01".into()),
            ..Default::default()
        },
        EndpointInfo {
            id: "e2".into(),
            name: Some("Work laptop".into()),
            rtype: Some(DeviceType::Laptop),
            ip: Some("192.168.1.20".into()),
            port: Some("5200".into()),
            ..Default::default()
        },
    ]
}
