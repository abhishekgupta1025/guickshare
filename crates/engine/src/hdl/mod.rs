use std::collections::HashMap;

use info::{InternalFileInfo, TransferMetadata};
use p256::{PublicKey, SecretKey};

use crate::securegcm::ukey2_client_init::CipherCommitment;
use crate::sharing_nearby::wifi_credentials_metadata::SecurityType;
use crate::utils::RemoteDeviceInfo;

#[cfg(all(feature = "experimental", target_os = "linux"))]
mod ble;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use ble::*;
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod blea;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use blea::*;
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod gatt;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use gatt::*;
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod l2cap;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use l2cap::*;
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod migratable;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use migratable::*;
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod gatt_client;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use gatt_client::{V2Header, decode_v2_header, read_advertisement as read_gatt_advertisement, dial as dial_gatt};
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod ble_client;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use ble_client::*;
#[cfg(all(feature = "experimental", target_os = "linux"))]
mod hotspot;
#[cfg(all(feature = "experimental", target_os = "linux"))]
pub use hotspot::*;
mod inbound;
pub use inbound::*;
pub mod info;
pub mod route;
mod mdns_discovery;
pub use mdns_discovery::*;
mod mdns;
pub use mdns::*;
mod outbound;
pub use outbound::*;

#[allow(dead_code)]
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize, serde::Deserialize)]
pub enum TransferState {
    #[default]
    Initial,
    ReceivedConnectionRequest,
    SentUkeyServerInit,
    SentUkeyClientInit,
    SentUkeyClientFinish,
    SentPairedKeyEncryption,
    ReceivedUkeyClientFinish,
    SentConnectionResponse,
    SentPairedKeyResult,
    SentIntroduction,
    ReceivedPairedKeyResult,
    WaitingForUserConsent,
    ReceivingFiles,
    SendingFiles,
    Disconnected,
    Rejected,
    Cancelled,
    Finished,
}

#[derive(Debug, Default)]
pub struct InnerState {
    /// Started when the transfer moves to Wi-Fi; reported when it ends.
    pub wifi_meter: Option<crate::utils::ThroughputMeter>,
    pub id: String,
    pub server_seq: i32,
    pub client_seq: i32,
    pub encryption_done: bool,

    // Subject to be used-facing for progress, ...
    pub state: TransferState,
    pub remote_device_info: Option<RemoteDeviceInfo>,
    pub pin_code: Option<String>,
    pub transfer_metadata: Option<TransferMetadata>,
    pub transferred_files: HashMap<i64, InternalFileInfo>,

    // Everything needed for encryption/decryption/verif
    pub cipher_commitment: Option<CipherCommitment>,
    pub private_key: Option<SecretKey>,
    pub public_key: Option<PublicKey>,
    pub server_init_data: Option<Vec<u8>>,
    pub client_init_msg_data: Option<Vec<u8>>,
    pub ukey_client_finish_msg_data: Option<Vec<u8>>,
    pub decrypt_key: Option<Vec<u8>>,
    pub recv_hmac_key: Option<Vec<u8>>,
    pub encrypt_key: Option<Vec<u8>>,
    pub send_hmac_key: Option<Vec<u8>>,

    // Used to handle/track ingress transfer
    pub text_payload: Option<TextPayloadInfo>,
    /// Data chunks received per payload id — answers the sender's
    /// AUTO_RESUME (payload resume) question after a mid-transfer channel switch.
    pub payload_chunk_counts: HashMap<i64, i32>,
    // pub text_payload_id: i64,
    // pub text_is_url: bool,
    // pub wifi_ssid: Option<String>,
    pub payload_buffers: HashMap<i64, Vec<u8>>,
    /// Last state/time a progress update went out, for throttling.
    pub last_inform: Option<(TransferState, std::time::Instant)>,
    /// The link this session currently runs over.
    pub medium: Option<info::TransferMedium>,
}

/// Progress updates go out at most this often per transfer; state changes
/// and completion always go out. The UI can't show more, and every message
/// lands on a shared broadcast bus that each session must drain.
/// A session with no inbound bytes for this long is dead. Peers send
/// KEEP_ALIVE every 5-10 s (observed: Android GMS), so this only fires when
/// the other side is gone; it releases the partial file, any hosted
/// hotspot, and stops the UI from showing "Receiving..." forever.
pub(crate) const IDLE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);

/// After a session moves to Wi-Fi, the phone keeps its reader on the old BLE
/// channel until that channel ends; with no clean end it times out after 10 s
/// ("Closed BlockingQueueStream"), and meanwhile nothing reads the Wi-Fi
/// socket, so our writes stall. So the bridges close the prior channel
/// *gracefully*: a socket-level DISCONNECTION control frame, a short grace,
/// then hang up. These are its bytes after the 3-byte control "hash" 00 00 00:
/// SocketControlFrame { type: DISCONNECTION, disconnection { service_id_hash } }.
///
/// The service hash is required. The phone multiplexes virtual sockets per
/// service over one BLE link and silently drops a DISCONNECTION that doesn't
/// name one. It then waits out the 10 s timeout above. Byte-for-byte the
/// frame the phone itself sends (btmon, S22 Ultra, 2026-11-05):
/// `08 02` type=DISCONNECTION, `1a 05` disconnection submessage,
/// `0a 03 fc9f5e` service id hash.
pub(crate) const SOCKET_DISCONNECTION: [u8; 12] =
    [0, 0, 0, 0x08, 0x02, 0x1a, 0x05, 0x0a, 0x03, 0xfc, 0x9f, 0x5e];
/// Grace between sending DISCONNECTION and dropping the link.
pub(crate) const DISCONNECT_GRACE: std::time::Duration = std::time::Duration::from_millis(300);
/// Backstop if the peer keeps an idle prior channel open.
pub(crate) const PRIOR_CHANNEL_LINGER: std::time::Duration = std::time::Duration::from_secs(30);

pub(crate) const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(100);

impl InnerState {
    /// Whether an update should be published now; records it if so.
    pub(crate) fn should_inform(&mut self) -> bool {
        let now = std::time::Instant::now();
        let complete = self
            .transfer_metadata
            .as_ref()
            .is_some_and(|m| m.total_bytes > 0 && m.ack_bytes >= m.total_bytes);
        let due = match &self.last_inform {
            None => true,
            Some((state, at)) => {
                *state != self.state || complete || now.duration_since(*at) >= PROGRESS_INTERVAL
            }
        };
        if due {
            self.last_inform = Some((self.state.clone(), now));
        }
        due
    }
}

#[derive(Debug, Clone)]
pub enum TextPayloadInfo {
    Url(i64),
    Text(i64),
    Wifi((i64, String, SecurityType)), // id, ssid, security type
}

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub enum TextPayloadType {
    Url,
    Text,
    Wifi,
}

impl TextPayloadInfo {
    fn get_i64_value(&self) -> i64 {
        match self {
            TextPayloadInfo::Url(value)
            | TextPayloadInfo::Text(value)
            | TextPayloadInfo::Wifi((value, _, _)) => value.to_owned(),
        }
    }
}

#[cfg(test)]
mod throttle_tests {
    use super::*;
    use crate::hdl::info::{TransferMetadata, TransferPayloadKind};

    fn state_with(ack: u64, total: u64) -> InnerState {
        InnerState {
            state: TransferState::ReceivingFiles,
            transfer_metadata: Some(TransferMetadata {
                id: String::new(),
                source: None,
                pin_code: None,
                payload_kind: TransferPayloadKind::Files,
                payload_preview: None,
                payload: None,
                destination: None,
                saved_paths: None,
                total_bytes: total,
                ack_bytes: ack,
                medium: None,
                route_note: None,
            }),
            ..Default::default()
        }
    }

    #[test]
    fn first_update_goes_out_then_progress_is_throttled() {
        let mut s = state_with(10, 100);
        assert!(s.should_inform());
        s.transfer_metadata.as_mut().unwrap().ack_bytes = 20;
        assert!(!s.should_inform(), "progress within the interval is dropped");
    }

    #[test]
    fn state_changes_and_completion_always_go_out() {
        let mut s = state_with(10, 100);
        assert!(s.should_inform());
        s.state = TransferState::Cancelled;
        assert!(s.should_inform(), "state change");

        let mut s = state_with(10, 100);
        assert!(s.should_inform());
        s.transfer_metadata.as_mut().unwrap().ack_bytes = 100;
        assert!(s.should_inform(), "completion");
    }
}

/// BANDWIDTH_UPGRADE_RETRY (frame type 12) support.
///
/// Not handled by the open-source google/nearby C++ stack; Android GMS sends
/// it (observed from a Galaxy S22 Ultra, Android 16) after a failed upgrade
/// and, in one case, right after a *successful* BLE -> Wi-Fi LAN switch,
/// listing the mediums it currently supports. With `is_request` set, the
/// sender expects our list back. Upstream treated it as an unhandled frame.
pub(crate) mod bwu_retry {
    use crate::location_nearby_connections::{
        BandwidthUpgradeRetryFrame, OfflineFrame, V1Frame, bandwidth_upgrade_retry_frame::Medium,
        offline_frame, v1_frame,
    };

    /// Mediums we can upgrade to: Wi-Fi LAN everywhere; on Linux with BLE
    /// support we can also host a hotspot or join the peer's Wi-Fi Direct group.
    pub fn our_mediums() -> Vec<Medium> {
        #[cfg(all(feature = "experimental", target_os = "linux"))]
        {
            vec![Medium::WifiLan, Medium::WifiHotspot, Medium::WifiDirect]
        }
        #[cfg(not(all(feature = "experimental", target_os = "linux")))]
        {
            vec![Medium::WifiLan]
        }
    }

    pub fn reply() -> OfflineFrame {
        OfflineFrame {
            version: Some(offline_frame::Version::V1.into()),
            v1: Some(V1Frame {
                r#type: Some(v1_frame::FrameType::BandwidthUpgradeRetry.into()),
                bandwidth_upgrade_retry: Some(BandwidthUpgradeRetryFrame {
                    supported_medium: our_mediums().into_iter().map(Into::into).collect(),
                    is_request: Some(false),
                }),
                ..Default::default()
            }),
        }
    }

    /// The peer's advertised mediums, and whether it asked for ours.
    pub fn parse(frame: &BandwidthUpgradeRetryFrame) -> (Vec<Medium>, bool) {
        let mediums = frame
            .supported_medium
            .iter()
            .filter_map(|m| Medium::try_from(*m).ok())
            .collect();
        (mediums, frame.is_request.unwrap_or(false))
    }
}
