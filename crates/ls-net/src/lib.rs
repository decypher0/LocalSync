//! Pure transport layer for LocalSync.
//!
//! Moves opaque bytes between two peers over an encrypted WebRTC data
//! channel, using a signaling server (`apps/signaling-server`) only to
//! exchange SDP offer/answer during connection setup. This crate knows
//! nothing about snapshots, manifests, diffs, or containers - callers hand
//! it `&[u8]` and get `Vec<u8>` back.
//!
//! ## NAT traversal
//! Connections use a public STUN server (Google's) to discover reachable
//! addresses. That's enough for peers on the same LAN or behind
//! "easy" NATs, which is what the MVP demo needs. A TURN relay fallback for
//! strict/symmetric NATs is now wired in via `ice_config` - see there for the
//! `LOCALSYNC_TURN_*` environment variables that configure it. TURN is
//! fallback-only: [`DataChannelConn::connection_path`] reports whether an
//! established connection actually went direct or through the relay, so
//! that claim is verifiable rather than assumed.
//!
//! ## ICE strategy
//! Candidates are *not* trickled over the signaling channel as they're
//! discovered. Instead each side waits (up to [`ICE_GATHERING_TIMEOUT`]) for
//! ICE gathering to complete before sending its SDP, so the offer/answer
//! carries every candidate gathered by then. This means exactly one
//! signaling round-trip per side (simpler, and avoids a class of "candidate
//! arrived before remote description was set" races) at the cost of added
//! connect latency vs. trickle ICE. Fine for the MVP; revisit if connection
//! setup time on real NATs becomes a problem.
//!
//! The wait is bounded rather than unconditional: `webrtc-ice` hardcodes a
//! 5s timeout per STUN query attempt with no way to configure it through
//! this crate's dependency, so an unreachable/filtered STUN or TURN server
//! (a real scenario on restrictive LANs) could otherwise block the
//! offer/answer for several multiples of that even though a same-LAN peer
//! never needs anything beyond the near-instant host candidate. See
//! [`ICE_GATHERING_TIMEOUT`]'s doc comment for the measurements behind this.

mod discovery;
mod mdns_discovery;
mod signaling;

pub use discovery::{
    decode_room_code, detect_lan_ip, encode_room_code, generate_room_id, host_ephemeral_relay,
};
pub use mdns_discovery::{
    announce, announce_with_id, resolved_peer, start_browsing, stop_announcing, stop_browsing, DiscoveredPeer, DiscoveryEvents, SERVICE_TYPE,
};
// Re-exported rather than making the desktop crate depend on mdns-sd
// directly - same boundary this crate already keeps for webrtc/
// tokio-tungstenite (callers see `ls_net::DataChannelConn`, never `webrtc`'s
// own types).
pub use mdns_sd::{ServiceDaemon, ServiceEvent};

use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use anyhow::{Context, Result};
use bytes::Bytes;
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::MediaEngine;
use webrtc::api::{APIBuilder, API};
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice::candidate::CandidateType;
use webrtc::ice_transport::ice_credential_type::RTCIceCredentialType;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::stats::StatsReportType;

use signaling::{recv_sdp, SignalMsg, SignalingClient};

/// A message-size chunk. WebRTC data channels are commonly capped around
/// 16KB per message across implementations; this stays comfortably under
/// that regardless of peer.
const CHUNK_SIZE: usize = 16 * 1024;

/// Ceiling on how much unacknowledged data (`RTCDataChannel::buffered_amount`)
/// `send_payload` lets pile up in the data channel's local send queue before
/// pausing to let SCTP actually flush and get it acknowledged. This is the
/// backpressure every serious WebRTC implementation (browsers included)
/// requires a sender to observe: `webrtc-sctp`'s outbound `pending_queue` is
/// unbounded and `RTCDataChannel::send` never blocks on it, so a sender that
/// just fires chunks in a tight loop can hand hundreds of KB to the SCTP
/// layer in a few microseconds - a burst that, on the same host across two
/// real OS processes, provoked real UDP packet loss in testing (verified via
/// `RUST_LOG=webrtc_sctp=trace`: dozens of fast-retransmits per transfer,
/// concentrated right after cwnd ramps up). Four chunks' worth caps that
/// burst while still keeping the channel busy.
const MAX_BUFFERED_AMOUNT: usize = 4 * CHUNK_SIZE;

/// How often [`wait_for_buffered_amount_below`] re-checks `buffered_amount`
/// while backpressure is holding it back from queuing more.
const BUFFERED_AMOUNT_POLL_INTERVAL: Duration = Duration::from_millis(2);

/// Sent by the receiver, as its own message, once it has reassembled the
/// full payload - `send_payload` waits for this instead of trusting its own
/// `buffered_amount` alone (see its doc comment for why). Distinct from any
/// real payload byte: it's never mistaken for chunk data because it's only
/// ever sent *after* `receive_payload`'s loop has already collected `total`
/// bytes, as a message (or messages - see [`DONE_ACK_REPEATS`]) of its own.
const DONE_ACK: &[u8] = b"LSNET:DONE";

/// How many times `receive_payload` sends [`DONE_ACK`] back-to-back.
/// Redundancy, not a retry loop: testing (`RUST_LOG=webrtc_sctp=trace`
/// against real two-process transfers) showed that the *last* message sent
/// before a side goes idle can need several T3-rtx retransmissions to get
/// through - or fail to arrive within nat_peer's 60s transfer timeout at
/// all - even on an otherwise healthy connection that had just finished
/// moving the whole payload without issue. Sending a few redundant copies
/// up front is cheap (a few dozen bytes) and turns "one message that has to
/// survive" into "one of several", which is what actually made this
/// reliable in testing - see `send_payload`, which only needs to see one.
const DONE_ACK_REPEATS: usize = 5;

/// How long connection setup is allowed to take before giving up. Doesn't
/// apply to the payload transfer itself, which has no timeout - large
/// payloads just take longer.
///
/// Round 12 root cause: this doesn't just cover network/ICE negotiation
/// (which, once both sides are actually exchanging SDP, is fast - seconds).
/// `connect_as_sender` is called immediately on clicking Send, before a
/// human has copied the room code anywhere - the clock was already running
/// while they were still typing it into a chat app for a teammate to paste
/// back in. The old 30s value covered essentially none of that real human
/// handoff window, so a completely normal share would time out before the
/// receiver ever got a chance to paste the code and click Receive. Bumped
/// to a genuinely generous window rather than restructuring connection
/// setup into separate "wait for a peer"/"negotiate" phases - the simpler
/// fix given everything downstream (signaling, ICE, DTLS) already tolerates
/// waiting this long, it just never got the chance to before now. See
/// `commands::start_send_session`'s `code_expires_in_seconds`, which
/// exposes this same value to the UI for a visible countdown rather than a
/// silent background timer.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(300);

/// The wire format this build speaks, exchanged as [`ControlMessage::Version`]
/// before a payload. Raise it when a peer from before the change can no
/// longer read what this build sends (as with `Manifest::project_id`, which
/// an older receiver drops and then fails the signature on). Builds from
/// before version 1 never answer the question at all.
///
/// Version 2: a push may carry `FolderInfo::branch_switch` and a delta
/// payload (`Manifest::delta`), and `BaseCheckResponse` says whether the
/// receiver keeps a copy to build a delta onto (`has_base`). A sender only
/// sends those to a receiver that answered 2 or more; to a version-1 one it
/// sends what version 1 did.
pub const PROTOCOL_VERSION: u32 = 2;
/// The first [`PROTOCOL_VERSION`] that reads branch switches and deltas.
pub const PROTOCOL_DELTA: u32 = 2;

/// Ceiling on how long each side waits for ICE gathering to fully complete
/// before sending its SDP anyway (see the module doc comment on "ICE
/// strategy" for why gathering isn't trickled).
///
/// Measured directly (a same-box `connect_as_sender`/`connect_as_receiver`
/// pair against the embedded relay, timed with `std::time::Instant` - see
/// this round's own report for the exact numbers, not kept as a permanent
/// test): against a real, reachable STUN server, gathering completes in
/// well under a second (~300-460ms observed for a full connect including
/// signaling and data-channel open). But `webrtc-ice` 0.9.1 hardcodes a 5s
/// timeout per
/// STUN query attempt (`STUN_GATHER_TIMEOUT` in `agent_gather.rs`) with no
/// way to configure it via `RTCConfiguration`/`AgentConfig` exposed through
/// this crate's `webrtc = "0.8"` dependency - so when the configured STUN
/// server (`ice_config`) is unreachable or filtered (a real scenario on
/// restrictive LANs/corporate networks/some routers - exactly where a user
/// would be trying a "Local network" share), gathering can block for many
/// multiples of that 5s figure before `gathering_complete_promise` ever
/// resolves. Measured directly here: pointing the STUN server at a
/// non-responding address inflated total connect time from ~300ms to
/// ~10.3s.
///
/// For a same-LAN connection, the host candidate (gathered essentially
/// instantly - no network round trip) is the only one that actually gets
/// used anyway, so waiting on an unreachable STUN/TURN server buys nothing
/// but latency. This bounds that wait: once it elapses, whatever
/// candidates have gathered so far (in practice, always at least the host
/// candidate) are sent as-is instead of continuing to block. This is a
/// deliberately small, contained change - not a switch to trickle ICE - see
/// the module doc comment for why full trickle ICE (which would let
/// candidates arrive over the signaling channel after the offer/answer,
/// rather than being bounded like this) is a larger change left for later.
const ICE_GATHERING_TIMEOUT: Duration = Duration::from_secs(2);

/// An open, encrypted P2P connection to one peer, carrying two independent
/// WebRTC data channels:
///
/// - the original bulk-transfer channel ("data") - callers only ever see
///   bytes in and bytes out via [`send_payload`] / [`receive_payload`],
///   unchanged since round 2.
/// - a second, separate "control" channel (round 11), for small session-
///   level signals ([`send_control`] / [`recv_control`]) that need to be
///   exchanged *after* the initial transfer, while the connection is kept
///   open - a round-11 sender's targeted push or a receiver's pull request.
///
/// These are deliberately two different `RTCDataChannel`s, not one shared
/// stream multiplexed by convention: `send_payload`/`receive_payload`'s
/// `incoming` queue is a single-consumer channel that a caller may block on
/// for a long time waiting for the next payload chunk or the completion ack
/// (see their doc comments) - a control message arriving mid-transfer, or a
/// listener parked waiting for a control message while a push is about to
/// start, would otherwise race the *same* queue for the *same* messages.
/// Separate channels make that race structurally impossible instead of
/// requiring careful protocol discipline to avoid it.
pub struct DataChannelConn {
    dc: Arc<RTCDataChannel>,
    incoming: AsyncMutex<mpsc::UnboundedReceiver<Bytes>>,
    control_dc: Arc<RTCDataChannel>,
    control_incoming: AsyncMutex<mpsc::UnboundedReceiver<Bytes>>,
    // Kept alive for the lifetime of the connection; dropping it tears down
    // ICE/DTLS/SCTP. Never read directly except by `connection_path`.
    _pc: Arc<RTCPeerConnection>,
}

impl DataChannelConn {
    /// Closes the connection now, so the other side sees it end at once
    /// (dropping it alone leaves them waiting until ICE gives up). Waits a
    /// moment first for anything still being sent to go out.
    pub async fn close(&self) {
        for dc in [&self.control_dc, &self.dc] {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
            while dc.buffered_amount().await > 0 && tokio::time::Instant::now() < deadline {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        let _ = self.control_dc.close().await;
        let _ = self.dc.close().await;
        let _ = self._pc.close().await;
    }
}

/// A small session-level signal exchanged over [`DataChannelConn`]'s control
/// channel, after the initial [`send_payload`]/[`receive_payload`] exchange,
/// for round 11's multi-receiver sessions: targeted push and pull requests.
///
/// **Deliberately payload-free.** [`PullRequest`](ControlMessage::PullRequest)
/// is a unit variant - there is no field here a receiver could put file
/// bytes, a project path, or anything else into. The one-way trust model
/// (sender -> receiver only, since round 1) depends on this: a pull request
/// can only ever *ask* the sender to send again, never carry data back. See
/// `tests/pull_request_no_payload_test.rs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
pub enum ControlMessage {
    /// Receiver -> sender: "do you have anything new?"
    PullRequest,
    /// Sender -> receiver, only ever sent in reply to a `PullRequest`.
    PullResponse { accepted: bool },
    /// Sender -> receiver: "a fresh snapshot follows immediately as a raw
    /// `send_payload`/`receive_payload` transfer on the *other* (bulk-data)
    /// channel." Sent right before calling `send_payload` again, so the
    /// receiver's control-channel listener knows to call `receive_payload`
    /// next rather than keep waiting on this channel.
    IncomingUpdate,
    /// Round 23 (Cloud drop transport): receiver -> sender, "I have this
    /// Google account, please grant it access to what you uploaded." Carries
    /// only an email address - an identity announcement, not a payload
    /// channel, same class of message `PullRequest` already established.
    /// The sender's own Cloud-drop upload (which Drive file this refers to)
    /// is looked up server-side by the connection's own room/peer id, never
    /// sent by the receiver - a request can only ever *name who's asking*,
    /// never *what they should receive*.
    ///
    /// `protocol` is the receiver's [`PROTOCOL_VERSION`]; a receiver from
    /// before it sends none (0), so the sender can tell it is too old.
    CloudAccessRequest {
        google_email: String,
        #[serde(default)]
        protocol: u32,
    },
    /// Sender -> receiver, only ever sent in reply to a `CloudAccessRequest`.
    /// `accepted: true` means the sender has already called the Drive API to
    /// grant that account real read access - by the time this arrives, the
    /// permission is live, not merely promised. `drive_file_id` is `Some`
    /// exactly when `accepted` is `true` - the receiver has no other way to
    /// learn which Drive file to download (they never had it, and `drive.file`
    /// scope means they can't discover it by listing/searching their own
    /// Drive either - see `docs/google-drive-setup.md`).
    CloudAccessResponse { accepted: bool, drive_file_id: Option<String> },
    /// Receiver -> sender, sent once the receiver has successfully
    /// downloaded the file from Drive. Purely a signal (no payload, same
    /// shape as `PullRequest`) - lets the sender apply "delete immediately
    /// after a confirmed download" retention without polling Drive.
    CloudDownloadConfirmed,
    /// Round 37 (LAN discovery): sender -> receiver, sent immediately once a
    /// discovery-initiated connection is established, before any payload
    /// transfer begins. Unlike a manually-pasted room code (where clicking
    /// Receive is itself the receiver's consent to *this* connection), a
    /// discoverable device never took any action for this specific
    /// connection - it was just sitting there, opted in generally. This is
    /// what lets it see who's asking and decide, same Accept/Reject shape
    /// every other request in this app already uses - discovery only
    /// replaces the manual code-copy-paste step with a click, it does not
    /// weaken the consent model.
    ConnectionRequest { sender_name: String },
    /// Receiver -> sender, only ever sent in reply to a `ConnectionRequest`.
    /// `accepted: false` means the sender's `share_snapshot_wizard` call
    /// returns an error and nothing further happens; `true` means the exact
    /// same bundle-then-send that already runs for a manually-entered room
    /// code proceeds next, unmodified.
    ConnectionResponse { accepted: bool },
    /// Sender -> receiver, before a push that diffs against what this device
    /// was last sent: "which version of this project do you hold?"
    /// `project_id` is `Manifest::project_id`; the receiver matches it with
    /// the sender's key the same way an incoming update is matched.
    BaseCheck { project_id: String, sender_pubkey_hex: String },
    /// Receiver -> sender, only ever sent in reply to a `BaseCheck`: the
    /// per-folder commits (`Manifest::folders` order) of the version it holds
    /// for that project, `None` if it has no such session. Only ids the
    /// sender itself produced - nothing of the receiver's.
    /// `has_base`: it also keeps that version's payload, so a delta onto it
    /// ([`PROTOCOL_DELTA`]) can be put together. An older receiver doesn't
    /// send it (false).
    BaseCheckResponse {
        commits: Option<Vec<String>>,
        #[serde(default)]
        has_base: bool,
    },
    /// Both ways, before a payload: the sender asks with its
    /// [`PROTOCOL_VERSION`], the receiver answers with its own. A receiver
    /// that never answers is from before version 1. Only a number.
    Version { protocol: u32 },
}

/// Sends one [`ControlMessage`] on `conn`'s control channel. Independent of
/// (never touches) the bulk-transfer channel `send_payload`/`receive_payload`
/// use.
pub async fn send_control(conn: &DataChannelConn, msg: &ControlMessage) -> Result<()> {
    let bytes = serde_json::to_vec(msg).context("failed to encode control message")?;
    conn.control_dc
        .send(&Bytes::from(bytes))
        .await
        .context("failed to send control message")?;
    Ok(())
}

/// Waits for and decodes the next [`ControlMessage`] on `conn`'s control
/// channel. A non-JSON or unrecognized message is a hard error rather than
/// silently ignored - the control channel only ever carries
/// [`ControlMessage`]s by construction on both ends of this crate, so
/// anything else means a protocol bug worth surfacing, not swallowing.
pub async fn recv_control(conn: &DataChannelConn) -> Result<ControlMessage> {
    let mut incoming = conn.control_incoming.lock().await;
    let bytes = incoming
        .recv()
        .await
        .context("control channel closed before a message arrived")?;
    serde_json::from_slice(&bytes).context("received bytes were not a valid control message")
}

/// Sends `msg` on `conn`'s control channel and waits up to `timeout` for the
/// next control message, its reply. `Ok(None)` if none came in time - an
/// older peer that doesn't know `msg` never answers it (it can't even decode
/// it), so a caller asking something new must have a default for that.
pub async fn request_control(conn: &DataChannelConn, msg: &ControlMessage, timeout: Duration) -> Result<Option<ControlMessage>> {
    send_control(conn, msg).await?;
    match tokio::time::timeout(timeout, recv_control(conn)).await {
        Ok(reply) => reply.map(Some),
        Err(_) => Ok(None),
    }
}

/// Which path an established [`DataChannelConn`] actually took. TURN is
/// meant to be a fallback used only when a direct path isn't reachable;
/// this makes that contract checkable instead of assumed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectionPath {
    /// Selected candidate pair used a host, server-reflexive, or
    /// peer-reflexive local candidate - i.e. no relay involved.
    Direct,
    /// Selected candidate pair's local candidate was a TURN relay
    /// allocation.
    Relayed,
    /// No nominated candidate pair was found in the stats report (e.g.
    /// called before ICE finished selecting a pair), or its local candidate
    /// stats were missing. Should not happen for a connection returned by
    /// `connect_as_sender`/`connect_as_receiver`, since those don't return
    /// until the data channel has opened.
    Unknown,
}

impl DataChannelConn {
    /// Reports whether this connection is going direct (host/srflx/prflx)
    /// or through a TURN relay, by reading WebRTC stats and cross-referencing
    /// the nominated ICE candidate pair against its local candidate's type.
    pub async fn connection_path(&self) -> ConnectionPath {
        let report = self._pc.get_stats().await;

        let Some(local_candidate_id) = report.reports.values().find_map(|r| match r {
            StatsReportType::CandidatePair(pair) if pair.nominated => {
                Some(pair.local_candidate_id.clone())
            }
            _ => None,
        }) else {
            return ConnectionPath::Unknown;
        };

        match report.reports.get(&local_candidate_id) {
            Some(StatsReportType::LocalCandidate(c))
                if c.candidate_type == CandidateType::Relay =>
            {
                ConnectionPath::Relayed
            }
            Some(StatsReportType::LocalCandidate(_)) => ConnectionPath::Direct,
            _ => ConnectionPath::Unknown,
        }
    }
}

fn build_api() -> Result<API> {
    let mut media_engine = MediaEngine::default();
    // No media tracks are ever added; registering default codecs just
    // keeps SDP generation on the well-trodden path the examples use.
    media_engine.register_default_codecs()?;
    let registry = register_default_interceptors(Registry::new(), &mut media_engine)?;
    Ok(APIBuilder::new()
        .with_media_engine(media_engine)
        .with_interceptor_registry(registry)
        .build())
}

/// Reads `LOCALSYNC_TURN_URL`, `LOCALSYNC_TURN_USERNAME`, and
/// `LOCALSYNC_TURN_CREDENTIAL` from the environment. All three must be set
/// and non-empty, or TURN is left out entirely (this is what keeps
/// `connect_as_*` STUN-only by default, unmodified from round 1). Configured
/// via env vars rather than function parameters so `connect_as_sender` /
/// `connect_as_receiver` signatures stay untouched - callers (and tests)
/// control TURN by setting process environment, not by passing it through.
fn turn_server_from_env() -> Option<RTCIceServer> {
    let url = std::env::var("LOCALSYNC_TURN_URL")
        .ok()
        .filter(|s| !s.is_empty())?;
    let username = std::env::var("LOCALSYNC_TURN_USERNAME")
        .ok()
        .filter(|s| !s.is_empty())?;
    let credential = std::env::var("LOCALSYNC_TURN_CREDENTIAL")
        .ok()
        .filter(|s| !s.is_empty())?;
    Some(RTCIceServer {
        urls: vec![url],
        username,
        credential,
        // Required explicitly: RTCIceServer's Default leaves this
        // Unspecified, which webrtc-rs rejects at connect time
        // ("invalid turn server credentials") for any turn:/turns: URL.
        credential_type: RTCIceCredentialType::Password,
    })
}

fn ice_config() -> RTCConfiguration {
    let mut ice_servers = vec![RTCIceServer {
        urls: vec!["stun:stun.l.google.com:19302".to_owned()],
        ..Default::default()
    }];
    // TURN relay fallback for strict/symmetric NATs where STUN alone can't
    // find a reachable address. Listed second: webrtc-rs still tries every
    // server and picks the best working candidate pair, so this only gets
    // used when nothing cheaper (host/srflx) succeeds - see
    // `DataChannelConn::connection_path` for how that's verified rather than
    // assumed.
    if let Some(turn) = turn_server_from_env() {
        ice_servers.push(turn);
    }
    RTCConfiguration {
        ice_servers,
        ..Default::default()
    }
}

/// Registers on_open/on_message on a data channel and returns receivers for
/// each. Must be called synchronously within (or immediately after)
/// whatever creates `dc`, before yielding control, so no open/message event
/// can fire before we're listening for it.
fn wire_data_channel(
    dc: &Arc<RTCDataChannel>,
) -> (oneshot::Receiver<()>, mpsc::UnboundedReceiver<Bytes>) {
    let (open_tx, open_rx) = oneshot::channel::<()>();
    dc.on_open(Box::new(move || {
        let _ = open_tx.send(());
        Box::pin(async {})
    }));

    let (msg_tx, msg_rx) = mpsc::unbounded_channel::<Bytes>();
    // The sender half is dropped when the channel closes (the peer closed it,
    // or the connection died - see `close_when_failed`), so a waiting recv
    // ends with an error instead of hanging forever. Messages already queued
    // are still delivered first.
    let tx = Arc::new(StdMutex::new(Some(msg_tx)));
    let on_message_tx = tx.clone();
    dc.on_message(Box::new(move |msg: DataChannelMessage| {
        if let Ok(guard) = on_message_tx.lock() {
            if let Some(t) = guard.as_ref() {
                let _ = t.send(msg.data);
            }
        }
        Box::pin(async {})
    }));
    dc.on_close(Box::new(move || {
        if let Ok(mut guard) = tx.lock() {
            guard.take();
        }
        Box::pin(async {})
    }));

    (open_rx, msg_rx)
}

/// When the connection dies (the peer vanished and ICE gave up), close it:
/// its data channels then close, and anything waiting on them returns an
/// error instead of hanging forever.
fn close_when_failed(pc: &Arc<RTCPeerConnection>) {
    let weak = Arc::downgrade(pc);
    pc.on_peer_connection_state_change(Box::new(move |state: RTCPeerConnectionState| {
        if state == RTCPeerConnectionState::Failed {
            if let Some(pc) = weak.upgrade() {
                tokio::spawn(async move {
                    let _ = pc.close().await;
                });
            }
        }
        Box::pin(async {})
    }));
}

/// Connects to the signaling server as the WebRTC offerer: creates the data
/// channel and sends the initial offer. Room-code pairing means it doesn't
/// matter whether the sender or receiver connects first.
pub async fn connect_as_sender(signaling_url: &str, room_code: &str) -> Result<DataChannelConn> {
    let result = tokio::time::timeout(
        CONNECT_TIMEOUT,
        connect_as_sender_inner(signaling_url, room_code),
    )
    .await;
    if result.is_err() {
        log::warn!("sender: connect timed out after {CONNECT_TIMEOUT:?}");
    }
    result.context("timed out connecting to peer")?
}

async fn connect_as_sender_inner(signaling_url: &str, room_code: &str) -> Result<DataChannelConn> {
    let api = build_api()?;
    let pc = Arc::new(api.new_peer_connection(ice_config()).await?);
    close_when_failed(&pc);
    log::info!("sender: connecting to signaling server {signaling_url} (room {room_code})");
    let (signaling, mut inbound_rx) = SignalingClient::connect(signaling_url, room_code).await?;
    log::info!("sender: connected to signaling server");

    // The offerer creates both channels; the answerer receives both via
    // on_data_channel (see connect_as_receiver_inner). Created before the
    // offer so both are already described in the SDP - no separate
    // renegotiation round-trip needed for the second channel.
    let dc = pc.create_data_channel("data", None).await?;
    let (open_rx, msg_rx) = wire_data_channel(&dc);
    let control_dc = pc.create_data_channel("control", None).await?;
    let (control_open_rx, control_msg_rx) = wire_data_channel(&control_dc);

    // Non-trickle ICE: wait for gathering to finish before sending the
    // offer, so it already carries every local candidate - but only up to
    // ICE_GATHERING_TIMEOUT (see its doc comment). A same-LAN peer only
    // ever uses the host candidate anyway, which gathers near-instantly;
    // this just stops an unreachable/filtered STUN or TURN server from
    // blocking the offer for several multiples of that.
    let mut gather_complete = pc.gathering_complete_promise().await;
    let offer = pc.create_offer(None).await?;
    pc.set_local_description(offer).await?;
    log::info!("sender: offer created");
    if tokio::time::timeout(ICE_GATHERING_TIMEOUT, gather_complete.recv())
        .await
        .is_err()
    {
        log::warn!(
            "sender: ICE gathering did not finish within {ICE_GATHERING_TIMEOUT:?}; \
             sending offer with whatever candidates have gathered so far"
        );
    } else {
        log::info!("sender: ICE gathering complete");
    }
    let local_desc = pc
        .local_description()
        .await
        .context("no local description after ICE gathering completed")?;
    signaling.send(SignalMsg::Offer { data: local_desc })?;
    log::info!("sender: offer (SDP) sent");

    let answer = recv_sdp(&mut inbound_rx)
        .await
        .context("signaling closed before an answer arrived")?;
    log::info!("sender: answer received");
    pc.set_remote_description(answer).await?;

    open_rx
        .await
        .context("data channel closed before it finished opening")?;
    log::info!("sender: data channel open");
    control_open_rx
        .await
        .context("control channel closed before it finished opening")?;
    log::info!("sender: control channel open");

    Ok(DataChannelConn {
        dc,
        incoming: AsyncMutex::new(msg_rx),
        control_dc,
        control_incoming: AsyncMutex::new(control_msg_rx),
        _pc: pc,
    })
}

/// Connects to the signaling server as the WebRTC answerer: waits for the
/// peer's offer, replies with an answer, and receives the data channel the
/// peer created.
pub async fn connect_as_receiver(signaling_url: &str, room_code: &str) -> Result<DataChannelConn> {
    let result = tokio::time::timeout(
        CONNECT_TIMEOUT,
        connect_as_receiver_inner(signaling_url, room_code),
    )
    .await;
    if result.is_err() {
        log::warn!("receiver: connect timed out after {CONNECT_TIMEOUT:?}");
    }
    result.context("timed out connecting to peer")?
}

async fn connect_as_receiver_inner(
    signaling_url: &str,
    room_code: &str,
) -> Result<DataChannelConn> {
    let api = build_api()?;
    let pc = Arc::new(api.new_peer_connection(ice_config()).await?);
    close_when_failed(&pc);
    log::info!("receiver: connecting to signaling server {signaling_url} (room {room_code})");
    let (signaling, mut inbound_rx) = SignalingClient::connect(signaling_url, room_code).await?;
    log::info!("receiver: connected to signaling server");

    // Two remote data channels arrive asynchronously via this callback, one
    // per label ("data", "control") - order isn't guaranteed, so each is
    // routed to its own oneshot by label rather than assumed to arrive
    // first/second. Handlers MUST be registered inside the callback,
    // synchronously, before it returns - the underlying transport awaits
    // this callback's future to completion and only then flips the channel
    // to "open" and starts delivering messages. Wiring up handlers any
    // later than that risks missing the open event or dropping early
    // messages (see webrtc-rs sctp_transport.rs: on_data_channel_handler is
    // awaited, then handle_open() runs).
    type DcReady = (
        Arc<RTCDataChannel>,
        oneshot::Receiver<()>,
        mpsc::UnboundedReceiver<Bytes>,
    );
    let (dc_ready_tx, dc_ready_rx) = oneshot::channel::<DcReady>();
    let (control_ready_tx, control_ready_rx) = oneshot::channel::<DcReady>();
    let dc_ready_tx = StdMutex::new(Some(dc_ready_tx));
    let control_ready_tx = StdMutex::new(Some(control_ready_tx));
    pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
        let (open_rx, msg_rx) = wire_data_channel(&dc);
        let slot = match dc.label() {
            "data" => &dc_ready_tx,
            "control" => &control_ready_tx,
            other => {
                log::warn!("receiver: ignoring data channel with unexpected label {other:?}");
                return Box::pin(async {});
            }
        };
        if let Some(tx) = slot.lock().unwrap().take() {
            let _ = tx.send((dc, open_rx, msg_rx));
        }
        Box::pin(async {})
    }));

    let offer = recv_sdp(&mut inbound_rx)
        .await
        .context("signaling closed before an offer arrived")?;
    log::info!("receiver: offer received");
    pc.set_remote_description(offer).await?;

    // See the matching comment in connect_as_sender_inner: bounded, not
    // unbounded, non-trickle ICE.
    let mut gather_complete = pc.gathering_complete_promise().await;
    let answer = pc.create_answer(None).await?;
    pc.set_local_description(answer).await?;
    if tokio::time::timeout(ICE_GATHERING_TIMEOUT, gather_complete.recv())
        .await
        .is_err()
    {
        log::warn!(
            "receiver: ICE gathering did not finish within {ICE_GATHERING_TIMEOUT:?}; \
             sending answer with whatever candidates have gathered so far"
        );
    } else {
        log::info!("receiver: ICE gathering complete");
    }
    let local_desc = pc
        .local_description()
        .await
        .context("no local description after ICE gathering completed")?;
    signaling.send(SignalMsg::Answer { data: local_desc })?;
    log::info!("receiver: answer (SDP) sent");

    let (dc, open_rx, msg_rx) = dc_ready_rx
        .await
        .context("peer never opened a data channel")?;
    open_rx
        .await
        .context("data channel closed before it finished opening")?;
    log::info!("receiver: data channel open");

    let (control_dc, control_open_rx, control_msg_rx) = control_ready_rx
        .await
        .context("peer never opened a control channel")?;
    control_open_rx
        .await
        .context("control channel closed before it finished opening")?;
    log::info!("receiver: control channel open");

    Ok(DataChannelConn {
        dc,
        incoming: AsyncMutex::new(msg_rx),
        control_dc,
        control_incoming: AsyncMutex::new(control_msg_rx),
        _pc: pc,
    })
}

/// Blocks until `conn`'s data channel reports `buffered_amount() <=
/// threshold`. `buffered_amount` only drops when the peer's SCTP layer
/// actually acknowledges (SACKs) those bytes - see
/// `webrtc_sctp::stream::Stream::on_buffer_released`, called from the
/// association's read loop on SACK receipt - so waiting for it is a real
/// "the peer has this data" signal, not just "we handed it to a local
/// queue".
async fn wait_for_buffered_amount_below(conn: &DataChannelConn, threshold: usize) {
    tokio::task::yield_now().await;
    while conn.dc.buffered_amount().await > threshold {
        tokio::time::sleep(BUFFERED_AMOUNT_POLL_INTERVAL).await;
    }
}

/// Sends `data` over the channel, split into chunks of at most
/// [`CHUNK_SIZE`] bytes, preceded by an 8-byte big-endian length prefix
/// (its own message) so the receiver knows the total size up front.
/// `on_progress(bytes_sent, total)` fires after each chunk. Doesn't return
/// until the receiver has confirmed (see [`DONE_ACK`]) it has the whole
/// payload - callers that tear down the connection right after this
/// returns (as `nat_peer` does) are safe to do so.
///
/// Two things this deliberately does that a naive "loop calling `dc.send`"
/// doesn't, both load-bearing for reliability on payloads past a few KB
/// (see round 2's stall investigation, reproduced and root-caused with
/// `RUST_LOG=webrtc_sctp=trace` against two real `nat_peer` OS processes):
///
/// 1. Backpressure before each chunk ([`MAX_BUFFERED_AMOUNT`]): webrtc-sctp's
///    outbound queue is unbounded and never applies backpressure on its own,
///    so queuing the whole payload in a tight loop bursts it onto the wire
///    faster than the OS's UDP buffers reliably hold, causing real packet
///    loss (observed directly in testing: dozens of fast-retransmits per
///    transfer, concentrated right after `cwnd` ramps up).
/// 2. Waiting for an explicit [`DONE_ACK`] from the receiver (sent by
///    [`receive_payload`] only once it has reassembled every byte) instead
///    of trusting our own `buffered_amount() == 0`. `dc.send` only means
///    "handed to the local SCTP send queue", not "the peer has it" -
///    `buffered_amount` reaching zero is a step closer (it only drops once
///    the peer's SCTP layer SACKs those bytes), but testing showed even
///    that isn't reliable proof for the *last* message before a side goes
///    idle: waiting on our own last chunk's SACK left the sender stuck
///    retransmitting a chunk the receiver had, by every other measure,
///    already received correctly. An explicit ack the receiver only sends
///    after full reassembly sidesteps that - if we see it, the receiver
///    provably has everything, independent of our own SCTP-internal state.
pub async fn send_payload(
    conn: &DataChannelConn,
    data: &[u8],
    mut on_progress: impl FnMut(usize, usize),
) -> Result<()> {
    let total = data.len();
    log::info!("sender: transfer starting, total_bytes={total}");
    conn.dc
        .send(&Bytes::copy_from_slice(&(total as u64).to_be_bytes()))
        .await
        .context("failed to send length prefix")?;

    let mut sent = 0usize;
    let mut last_logged_decile = 0u8;
    for chunk in data.chunks(CHUNK_SIZE) {
        wait_for_buffered_amount_below(conn, MAX_BUFFERED_AMOUNT).await;
        conn.dc
            .send(&Bytes::copy_from_slice(chunk))
            .await
            .context("failed to send chunk")?;
        sent += chunk.len();
        on_progress(sent, total);
        // Coarse (every ~10%) progress logging - fine-grained per-chunk
        // logging would flood send.log on any payload past a few MB.
        let decile = if total == 0 { 10 } else { (10 * sent / total) as u8 };
        if decile > last_logged_decile {
            last_logged_decile = decile;
            log::info!("sender: transfer progress {sent}/{total} bytes");
        }
    }

    // Proof the receiver actually has everything - see the doc comment for
    // why this, and not our own buffered_amount, is what's waited on here.
    // DONE_ACK_REPEATS copies may arrive; only the first is needed.
    let mut incoming = conn.incoming.lock().await;
    let ack = incoming
        .recv()
        .await
        .context("channel closed before the receiver's completion ack arrived")?;
    anyhow::ensure!(
        ack == DONE_ACK,
        "expected the receiver's completion ack, got {} unexpected bytes",
        ack.len()
    );
    log::info!("sender: transfer done, receiver acked {total} bytes");
    Ok(())
}

/// Receives a full payload: the first message on the channel is always the
/// 8-byte big-endian total length, followed by chunks until that many bytes
/// have arrived. `on_progress(bytes_received, total)` fires after each
/// chunk. Before returning, sends [`send_payload`] [`DONE_ACK_REPEATS`]
/// redundant copies of a completion ack (see `send_payload`'s doc comment
/// for why one copy alone tested as unreliable) - callers that tear down
/// the connection right after this returns (as `nat_peer` does) are safe to
/// do so; by this point `buf` is already known-complete, so there is
/// nothing further worth blocking the receiver itself on.
pub async fn receive_payload(
    conn: &DataChannelConn,
    mut on_progress: impl FnMut(usize, usize),
) -> Result<Vec<u8>> {
    let mut incoming = conn.incoming.lock().await;

    let prefix = incoming
        .recv()
        .await
        .context("channel closed before the length prefix arrived")?;
    anyhow::ensure!(
        prefix.len() == 8,
        "expected an 8-byte length prefix, got {} bytes",
        prefix.len()
    );
    let total = u64::from_be_bytes(prefix[..8].try_into().unwrap()) as usize;
    log::info!("receiver: transfer starting, total_bytes={total}");

    let mut buf = Vec::with_capacity(total);
    let mut last_logged_decile = 0u8;
    while buf.len() < total {
        let chunk = incoming
            .recv()
            .await
            .context("channel closed before the full payload arrived")?;
        buf.extend_from_slice(&chunk);
        on_progress(buf.len(), total);
        // Coarse (every ~10%) progress logging - see send_payload's matching comment.
        let decile = if total == 0 { 10 } else { (10 * buf.len() / total) as u8 };
        if decile > last_logged_decile {
            last_logged_decile = decile;
            log::info!("receiver: transfer progress {}/{total} bytes", buf.len());
        }
    }
    drop(incoming);

    for _ in 0..DONE_ACK_REPEATS {
        conn.dc
            .send(&Bytes::from_static(DONE_ACK))
            .await
            .context("failed to send completion ack")?;
    }
    log::info!("receiver: transfer done, {} bytes", buf.len());

    Ok(buf)
}

/// [`receive_payload`], answering control messages that arrive while it
/// waits: `answer` maps each one to its reply (`None`: no reply). A sender
/// may ask something before it starts sending (a push asks
/// [`ControlMessage::BaseCheck`]) and wait for the reply; one that asks
/// nothing just starts sending, and this is then exactly `receive_payload` -
/// the two channels are independent, so neither waits on the other.
///
/// Answering stops when the payload is complete. A control message that is
/// not valid (from a newer peer) is skipped; a closed control channel just
/// ends the answering, and the payload side reports the connection's fate.
pub async fn receive_payload_answering(
    conn: &DataChannelConn,
    on_progress: impl FnMut(usize, usize),
    mut answer: impl FnMut(ControlMessage) -> Option<ControlMessage>,
) -> Result<Vec<u8>> {
    let answering = async {
        let mut incoming = conn.control_incoming.lock().await;
        while let Some(bytes) = incoming.recv().await {
            let msg = match serde_json::from_slice::<ControlMessage>(&bytes) {
                Ok(msg) => msg,
                Err(e) => {
                    log::warn!("receiver: skipping a control message it can't read: {e}");
                    continue;
                }
            };
            if let Some(reply) = answer(msg) {
                if let Err(e) = send_control(conn, &reply).await {
                    log::warn!("receiver: couldn't answer a control message: {e:#}");
                }
            }
        }
        // Control channel closed: nothing left to answer. Never finishes, so
        // the payload side decides the result.
        std::future::pending::<Result<Vec<u8>>>().await
    };
    tokio::select! {
        biased;
        received = receive_payload(conn, on_progress) => received,
        never = answering => never,
    }
}
