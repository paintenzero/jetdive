//! JetKVM connection: WebRTC signaling, audio and video playback and the
//! "rpc" and "hidrpc" data channels.

use crate::audio::{Audio, G722, PCMU};
use crate::config::Config;
use crate::video::Receiver;
use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use base64::Engine as _;
use eframe::egui;
use futures_util::{SinkExt, StreamExt};
use openh264::formats::YUVSource;
use rtc::peer_connection::configuration::media_engine::MediaEngine;
use rtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
use rtc::rtp_transceiver::rtp_sender::{
    RTCPFeedback, RTCRtpCodec, RTCRtpCodecParameters, RtpCodecKind,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{mpsc, watch};
use tokio::time::{interval, timeout, Instant};
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::Message;
use webrtc::data_channel::{DataChannel, DataChannelEvent};
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};
use webrtc::peer_connection::{
    register_default_interceptors, MediaEngine as WebrtcMediaEngine, PeerConnection,
    PeerConnectionBuilder, PeerConnectionEventHandler, RTCConfigurationBuilder,
    RTCIceCandidateInit, RTCIceGatheringState, RTCPeerConnectionState, RTCSessionDescription,
    Registry,
};
use webrtc::rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit};

/// One decoded RGBA video frame.
pub struct VideoFrame {
    pub decoded_at: std::time::Instant,
    pub width: usize,
    pub height: usize,
    pub rgba: Vec<u8>,
}

/// The data channel can connect several seconds before the video track. A
/// silent track after playback starts is a different failure from slow startup.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VideoHealth {
    Waiting,
    Live,
    Stalled,
}

const STALE: Duration = Duration::from_secs(2);
const RECOVER_AFTER: Duration = Duration::from_secs(15);
const STARTUP_LIMIT: Duration = Duration::from_secs(18);
const DECODE_FAILURE_LIMIT: Duration = Duration::from_secs(3);
const DECODE_FAILURE_GAP: Duration = Duration::from_secs(1);
const MIN_DECODE_ERRORS: u64 = 30;

fn health(age: Option<Duration>) -> VideoHealth {
    match age {
        None => VideoHealth::Waiting,
        Some(age) if age >= STALE => VideoHealth::Stalled,
        Some(_) => VideoHealth::Live,
    }
}

// HDMI may still report the last resolution after the host display sleeps.
fn video_hint(
    state: VideoHealth,
    no_signal: bool,
    hdmi: Option<bool>,
    elapsed: Duration,
    packets: u64,
) -> Option<&'static str> {
    if state == VideoHealth::Live {
        None
    } else if no_signal {
        Some("No HDMI signal. Waiting for the host display…")
    } else if hdmi == Some(true) && packets == 0 && elapsed >= STALE {
        Some("HDMI ready, but JetKVM is sending no video packets.")
    } else {
        None
    }
}

fn reconnect_reason(
    age: Option<Duration>,
    connected_for: Duration,
    hdmi: Option<bool>,
    reacquiring: bool,
    decoder_failing: bool,
) -> Option<&'static str> {
    if hdmi == Some(false) || health(age) == VideoHealth::Live {
        return None;
    }
    // A stream of rejected frames is different from waiting for HDMI to start.
    if decoder_failing {
        return Some("sustained H.264 decode failures");
    }
    if reacquiring {
        return None;
    }
    match age {
        Some(elapsed) if elapsed >= RECOVER_AFTER => Some("video stalled for 15 s"),
        None if connected_for >= STARTUP_LIMIT => Some("no video after 18 s"),
        _ => None,
    }
}

/// State shared between the WebRTC worker thread and the GUI.
pub struct Shared {
    pub audio: Arc<Audio>,
    pub frame: Mutex<Option<Arc<VideoFrame>>>,
    pub frame_gen: AtomicU64,
    pub video_diagnostic: Mutex<Option<String>>,
    pub cursor: Mutex<crate::cursor::Trace>,
    pub status: Mutex<String>,
    pub connected: AtomicBool,
}

impl Shared {
    fn frame_age(&self) -> Option<Duration> {
        self.frame
            .lock()
            .unwrap()
            .as_ref()
            .map(|frame| frame.decoded_at.elapsed())
    }

    pub fn video_health(&self) -> VideoHealth {
        health(self.frame_age())
    }

    pub fn new() -> Self {
        Self {
            audio: Arc::default(),
            frame: Mutex::new(None),
            frame_gen: AtomicU64::new(0),
            video_diagnostic: Mutex::default(),
            cursor: Mutex::default(),
            status: Mutex::new(String::from("Starting...")),
            connected: AtomicBool::new(false),
        }
    }
}

fn set_status(shared: &Shared, ctx: &egui::Context, text: impl Into<String>) {
    *shared.status.lock().unwrap() = text.into();
    ctx.request_repaint();
}

/// Input events that the GUI sends to the JetKVM data channel.
#[derive(Debug, Clone)]
pub enum InputEvent {
    Agent {
        cancelled: Arc<AtomicBool>,
        report: Box<InputEvent>,
    },
    EnableAudio,
    Keyboard {
        modifier: u8,
        keys: Vec<u8>,
    },
    AbsMouse {
        x: u16,
        y: u16,
        buttons: u8,
    },
    Wheel {
        x: i16,
        y: i16,
    },
}

// A command can be cancelled while the data channel is still draining.
// Discard stale input, but always release a transmitted press at its last
// transmitted position, never at the cancelled drag destination.
#[derive(Default)]
pub(crate) struct InputFilter {
    held: Option<(u16, u16)>,
}

impl InputFilter {
    pub fn dispatch(&mut self, input: InputEvent) -> Option<InputEvent> {
        let InputEvent::Agent { cancelled, report } = input else {
            return Some(input);
        };
        if cancelled.load(Ordering::Acquire) {
            return match *report {
                InputEvent::Keyboard {
                    modifier: 0,
                    ref keys,
                } if keys.is_empty() => Some(*report),
                InputEvent::AbsMouse { buttons: 0, .. } => self
                    .held
                    .take()
                    .map(|(x, y)| InputEvent::AbsMouse { x, y, buttons: 0 }),
                _ => None,
            };
        }
        if let InputEvent::AbsMouse { x, y, buttons } = *report {
            self.held = (buttons != 0).then_some((x, y));
        }
        Some(*report)
    }
}

// JetKVM HID RPC v1. A successful handshake selects one transport for the
// entire connection. Never replay a possibly delivered press on another one.
async fn negotiate_pointer(hid: &dyn DataChannel) -> Result<()> {
    const HELLO: &[u8] = &[0x01, 0x01];
    timeout(Duration::from_millis(1500), async {
        while let Some(event) = hid.poll().await {
            match event {
                DataChannelEvent::OnOpen => hid.send(HELLO.into()).await?,
                DataChannelEvent::OnMessage(msg) if msg.data.as_ref() == HELLO => return Ok(()),
                DataChannelEvent::OnClose | DataChannelEvent::OnError => break,
                _ => {}
            }
        }
        bail!("HID channel closed during handshake")
    })
    .await
    .context("HID handshake timed out")?
}

fn display_wake_request() -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0", "id": "wake-display", "method": "relMouseReport",
        "params": {"dx": 1, "dy": 0, "buttons": 0}
    })
}

fn pointer_report(x: u16, y: u16, buttons: u8) -> [u8; 10] {
    // TypePointerReport, two big-endian int32 coordinates, button mask.
    let mut report = [0; 10];
    report[0] = 0x03;
    report[1..5].copy_from_slice(&u32::from(x).to_be_bytes());
    report[5..9].copy_from_slice(&u32::from(y).to_be_bytes());
    report[9] = buttons;
    report
}

async fn send_input(
    rpc: &dyn DataChannel,
    hid: Option<&dyn DataChannel>,
    rpc_id: u64,
    event: &InputEvent,
) -> Result<()> {
    if let (Some(hid), InputEvent::AbsMouse { x, y, buttons }) = (hid, event) {
        let report = pointer_report(*x, *y, *buttons);
        hid.send(report.as_slice().into())
            .await
            .context("send HID pointer report")?;
        return Ok(());
    }

    let (method, params) = match event {
        InputEvent::Agent { .. } => bail!("Unfiltered agent input"),
        InputEvent::Keyboard { modifier, keys } => (
            "keyboardReport",
            serde_json::json!({"modifier": modifier, "keys": keys}),
        ),
        InputEvent::AbsMouse { x, y, buttons } => (
            "absMouseReport",
            serde_json::json!({"x": x, "y": y, "buttons": buttons}),
        ),
        InputEvent::Wheel { x, y } => {
            ("wheelReport", serde_json::json!({"wheelY": y, "wheelX": x}))
        }
        InputEvent::EnableAudio => (
            "setAudioConfig",
            serde_json::json!({"params":{"enabled":true}}),
        ),
    };
    let id = if matches!(event, InputEvent::EnableAudio) {
        serde_json::json!("enable-audio")
    } else {
        serde_json::json!(rpc_id)
    };
    tracing::debug!("send input: {method} {params}");
    let request = serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": method,
        "params": params,
    });
    rpc.send_text(&request.to_string())
        .await
        .context("send input report")?;
    Ok(())
}

type Ws =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

#[derive(Clone)]
struct PcHandler {
    gather_done: watch::Sender<bool>,
    state: watch::Sender<Option<RTCPeerConnectionState>>,
    video_tx: mpsc::UnboundedSender<Arc<dyn TrackRemote>>,
    audio_tx: mpsc::UnboundedSender<Arc<dyn TrackRemote>>,
}

#[async_trait]
impl PeerConnectionEventHandler for PcHandler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.gather_done.send_replace(true);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        tracing::info!("peer connection state: {state:?}");
        self.state.send_replace(Some(state));
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        let kind = track.kind().await;
        tracing::debug!("Received {kind:?} track");
        let tx = match kind {
            RtpCodecKind::Video => &self.video_tx,
            RtpCodecKind::Audio => &self.audio_tx,
            _ => return,
        };
        let _ = tx.send(track);
    }
}

/// Start the background thread that keeps a WebRTC connection to the JetKVM alive.
pub fn spawn_worker(
    config: Config,
    shared: Arc<Shared>,
    input_rx: mpsc::UnboundedReceiver<InputEvent>,
    ctx: egui::Context,
) {
    let spawned = std::thread::Builder::new()
        .name("jetkvm-webrtc".into())
        .spawn(move || {
            let rt = match tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    set_status(&shared, &ctx, format!("Runtime error: {e}"));
                    return;
                }
            };
            rt.block_on(async move {
                let mut input_rx = input_rx;
                loop {
                    let result = run_connection(&config, &shared, &mut input_rx, &ctx, true).await;
                    shared.connected.store(false, Ordering::Relaxed);
                    *shared.frame.lock().unwrap() = None;
                    let detail = match result {
                        Ok(()) => "connection closed".to_string(),
                        Err(e) => format!("{e:#}"),
                    };
                    set_status(
                        &shared,
                        &ctx,
                        format!(
                            "Disconnected: {detail}. Reconnecting in {} ms...",
                            config.reconnect_delay_ms
                        ),
                    );
                    tokio::time::sleep(Duration::from_millis(config.reconnect_delay_ms)).await;
                }
            });
        });
    if let Err(e) = spawned {
        eprintln!("cannot start WebRTC worker thread: {e}");
    }
}

pub(crate) async fn peer(
    socket: std::net::UdpSocket,
    media: WebrtcMediaEngine,
    registry: Registry,
    handler: Arc<dyn PeerConnectionEventHandler>,
) -> Result<Arc<dyn PeerConnection>> {
    let runtime = webrtc::runtime::default_runtime().context("missing WebRTC runtime")?;
    let provider = webrtc::peer_connection::crypto::default_provider()
        .map_err(|e| anyhow!("WebRTC provider: {e}"))?;
    let mux = webrtc::peer_connection::transport::udp_mux::UDPMuxDefault::new(
        runtime.clone(),
        socket,
        provider,
    )?;
    let pc_impl = PeerConnectionBuilder::<&'static str>::new()
        .with_runtime(runtime)
        .with_udp_mux(mux)
        .with_configuration(RTCConfigurationBuilder::new().build())
        .with_media_engine(media)
        .with_interceptor_registry(registry)
        .with_handler(handler)
        .build()
        .await
        .context("build peer connection")?;
    Ok(Arc::new(pc_impl))
}

/// Build the WebRTC peer connection and the RPC data channel, then serve input
/// events until the connection fails or closes.
async fn run_connection(
    config: &Config,
    shared: &Arc<Shared>,
    input_rx: &mut mpsc::UnboundedReceiver<InputEvent>,
    ctx: &egui::Context,
    wake_on_connect: bool,
) -> Result<()> {
    let base = config.url.trim_end_matches('/').to_string();
    set_status(shared, ctx, format!("Connecting to {base}..."));

    let http = reqwest::Client::builder()
        .danger_accept_invalid_certs(config.accept_invalid_certs)
        .build()
        .context("build HTTP client")?;

    // Optional local login. The web UI cookie unlocks /webrtc/signaling/client.
    let mut cookie: Option<String> = None;
    if !config.password.is_empty() {
        let resp = http
            .post(format!("{base}/auth/login-local"))
            .json(&serde_json::json!({ "password": config.password }))
            .send()
            .await
            .context("login request")?;
        if !resp.status().is_success() {
            bail!("login failed with HTTP {}", resp.status());
        }
        if let Some(sc) = resp
            .headers()
            .get("set-cookie")
            .and_then(|v| v.to_str().ok())
        {
            let pair = sc.split(';').next().unwrap_or("").trim();
            if !pair.is_empty() {
                cookie = Some(pair.to_string());
            }
        }
    }

    // Only H.264 is offered for video. Otherwise JetKVM would prefer H.265.
    let mut media: WebrtcMediaEngine = MediaEngine::default();
    let feedback = vec![
        RTCPFeedback {
            typ: "goog-remb".into(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "ccm".into(),
            parameter: "fir".into(),
        },
        RTCPFeedback {
            typ: "nack".into(),
            parameter: String::new(),
        },
        RTCPFeedback {
            typ: "nack".into(),
            parameter: "pli".into(),
        },
    ];
    media.register_codec(
        RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: "video/H264".to_string(),
                clock_rate: 90_000,
                channels: 0,
                sdp_fmtp_line:
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f"
                        .to_string(),
                rtcp_feedback: feedback,
            },
            payload_type: 102,
        },
        RtpCodecKind::Video,
    )?;
    for (payload_type, mime) in [(G722, "audio/G722"), (PCMU, "audio/PCMU")] {
        media.register_codec(
            RTCRtpCodecParameters {
                rtp_codec: RTCRtpCodec {
                    mime_type: mime.into(),
                    clock_rate: 8000,
                    ..Default::default()
                },
                payload_type,
            },
            RtpCodecKind::Audio,
        )?;
    }
    let registry = register_default_interceptors(Registry::new(), &mut media)?;

    let (gather_tx, mut gather_rx) = watch::channel(false);
    let (state_tx, mut state_rx) = watch::channel(None);
    let (video_tx, mut video_rx) = mpsc::unbounded_channel();
    let (audio_tx, mut audio_rx) = mpsc::unbounded_channel();
    let handler = Arc::new(PcHandler {
        gather_done: gather_tx,
        state: state_tx,
        video_tx,
        audio_tx,
    });

    // A 1080p IDR can arrive as hundreds of UDP datagrams in a single burst.
    // Tune only our own socket; no system-wide sysctl or firewall changes.
    let socket = std::net::UdpSocket::bind("0.0.0.0:0")?;
    let sock = socket2::SockRef::from(&socket);
    if let Err(e) = sock.set_recv_buffer_size(4 * 1024 * 1024) {
        tracing::warn!("UDP buffer unchanged: {e}");
    }
    tracing::debug!("WebRTC UDP receive buffer: {:?}", sock.recv_buffer_size());
    let pc = peer(socket, media, registry, handler).await?;

    let rpc = pc
        .create_data_channel("rpc", None)
        .await
        .context("create rpc data channel")?;
    // The default data channel is reliable and ordered. JetKVM processes
    // pointer reports from this channel serially on its HID queue.
    let hid = pc
        .create_data_channel("hidrpc", None)
        .await
        .context("create HID data channel")?;
    for kind in [RtpCodecKind::Video, RtpCodecKind::Audio] {
        pc.add_transceiver_from_kind(
            kind,
            Some(RTCRtpTransceiverInit {
                direction: RTCRtpTransceiverDirection::Recvonly,
                streams: vec![],
                send_encodings: vec![],
            }),
        )
        .await
        .with_context(|| format!("add receive-only {kind:?} transceiver"))?;
    }

    // Create the offer and wait for local ICE gathering to finish (no trickle ICE).
    let offer = pc.create_offer(None).await.context("create offer")?;
    pc.set_local_description(offer)
        .await
        .context("set local description")?;
    if !*gather_rx.borrow() {
        let gathered = timeout(Duration::from_secs(10), async {
            while !*gather_rx.borrow() {
                if gather_rx.changed().await.is_err() {
                    break;
                }
            }
        })
        .await
        .is_ok();
        if !gathered {
            tracing::warn!("ICE gathering timed out, using partial candidates");
        }
    }
    let local = pc
        .local_description()
        .await
        .ok_or_else(|| anyhow!("no local description"))?;
    let offer_b64 = base64::engine::general_purpose::STANDARD.encode(serde_json::to_vec(&local)?);

    // Signaling: WebSocket first, legacy HTTP POST as a fallback.
    set_status(shared, ctx, "Signaling...".to_string());
    let ws_url = to_ws_url(&base);
    let ws = match try_ws_signaling(&ws_url, &base, cookie.as_deref(), &pc, &offer_b64).await {
        Ok(ws) => Some(ws),
        Err(e) => {
            tracing::warn!("WebSocket signaling failed ({e:#}), trying /webrtc/session");
            legacy_http_signaling(&http, &base, cookie.as_deref(), &offer_b64, &pc)
                .await
                .context("HTTP signaling failed")?;
            None
        }
    };

    // Keep reading the WebSocket for late, trickled ICE candidates from the device.
    let ws_task = ws.map(|mut ws| {
        let pc = pc.clone();
        tokio::spawn(async move {
            while let Some(msg) = ws.next().await {
                match msg {
                    Ok(Message::Text(text)) => {
                        let text = text.to_string();
                        if text == "ping" {
                            let _ = ws.send(Message::Text("pong".into())).await;
                            continue;
                        }
                        if let Some(candidate) = parse_candidate_message(&text) {
                            if let Err(e) = pc.add_ice_candidate(candidate).await {
                                tracing::debug!("add remote candidate: {e}");
                            }
                        }
                    }
                    Ok(Message::Close(_)) | Err(_) => break,
                    _ => {}
                }
            }
        })
    });

    if let Some(answer) = pc.remote_description().await {
        shared.audio.negotiated(&answer.sdp);
    }

    // Start video decoding as soon as the device sends its video track.
    let stats = Arc::new(VideoStats::default());
    let mut video_task = {
        let stats = stats.clone();
        let shared = shared.clone();
        let ctx = ctx.clone();
        tokio::spawn(async move {
            let track = video_rx
                .recv()
                .await
                .context("video track channel closed")?;
            video_loop(track, shared, ctx, stats).await
        })
    };

    // Wait for the rpc data channel to open.
    set_status(shared, ctx, "Waiting for data channel...".to_string());
    let opened = timeout(Duration::from_secs(15), async {
        loop {
            match rpc.poll().await {
                Some(DataChannelEvent::OnOpen) => return Some(true),
                Some(DataChannelEvent::OnClose) | None => return Some(false),
                _ => {}
            }
        }
    })
    .await;

    if !matches!(opened, Ok(Some(true))) {
        if let Some(task) = ws_task {
            task.abort();
        }
        video_task.abort();
        let _ = video_task.await;
        let _ = timeout(Duration::from_secs(2), pc.close()).await;
        bail!(if opened.is_err() {
            "data channel open timed out"
        } else {
            "data channel closed before it opened"
        });
    }

    // A sleeping display may send no RTP at all. Wake it once per connection
    // as soon as RPC opens, before waiting for video or forwarding user input.
    if wake_on_connect {
        let request = display_wake_request();
        if let Err(e) = rpc.send_text(&request.to_string()).await {
            tracing::warn!("Initial pointer movement failed: {e}");
        } else {
            tracing::debug!("Sent one relative pointer movement on connect");
        }
    }

    let use_hid = match negotiate_pointer(hid.as_ref()).await {
        Ok(()) => {
            tracing::info!("Using ordered JetKVM HID RPC v1 for pointer reports");
            true
        }
        Err(e) => {
            tracing::warn!("{e:#}. Using legacy mouse RPC");
            false
        }
    };
    let mut hid_open = true;
    // Drop stale input events that piled up while disconnected.
    while input_rx.try_recv().is_ok() {}

    *shared.cursor.lock().unwrap() = Default::default();
    shared.connected.store(true, Ordering::Relaxed);
    let connected_at = Instant::now();
    let mut watchdog = interval(Duration::from_millis(500));
    let mut last_health = None;
    let mut no_signal = false;
    let mut hdmi = None;
    let mut hdmi_resumed = None;
    let mut last_packets = 0;
    let mut rpc_id: u64 = 0;
    let mut filter = InputFilter::default();
    // Older firmware may ignore these read-only diagnostics. Never block
    // session startup waiting for a configuration response.
    for (id, method) in [
        ("video-state", "getVideoState"),
        ("usb-audio", "getUsbDevices"),
        ("stream-audio", "getAudioConfig"),
    ] {
        let request = serde_json::json!({"jsonrpc":"2.0","id":id,"method":method,"params":{}});
        if let Err(e) = rpc.send_text(&request.to_string()).await {
            tracing::debug!("{method} unavailable: {e}");
        }
    }

    // CoreAudio streams are thread-bound. Poll on the connection worker so
    // playback stays on that thread and is dropped with this connection.
    let mut audio = Box::pin(async {
        while let Some(track) = audio_rx.recv().await {
            shared.audio.clone().receive(track).await;
        }
    });
    let mut audio_open = true;
    let result: Result<()> = loop {
        tokio::select! {
            _ = &mut audio, if audio_open => audio_open = false,
            ended = &mut video_task => {
                break Err(match ended {
                    Ok(Ok(())) => anyhow!("video track ended"),
                    Ok(Err(e)) => e.context("video receiver stopped"),
                    Err(e) => anyhow!("video task stopped: {e}"),
                });
            }
            _ = watchdog.tick() => {
                let age = shared.frame_age();
                let state = health(age);
                let packets = stats.packets.load(Ordering::Relaxed);
                let recent = packets.saturating_sub(last_packets);
                last_packets = packets;
                let elapsed = age.unwrap_or_else(||connected_at.elapsed());
                let hint = video_hint(state, no_signal, hdmi, elapsed, packets);
                let health_key = (state, hint);
                if last_health != Some(health_key) {
                    let status = match (state, hint) {
                        (_, Some(hint)) => hint.into(),
                        (VideoHealth::Waiting, _) => "Control connected. Waiting for the first video frame…".into(),
                        (VideoHealth::Live, _) => format!("Video live · {base}"),
                        (VideoHealth::Stalled, _) => "Video stalled. Requesting a keyframe…".into(),
                    };
                    set_status(shared,ctx,status);
                    last_health=Some(health_key);
                }
                // Keep the control channel alive while HDMI is explicitly offline.
                if state == VideoHealth::Live { hdmi_resumed = None; }
                let reacquiring = hdmi_resumed.is_some_and(|at: Instant| at.elapsed() < STARTUP_LIMIT);
                let failures = stats.failures.lock().unwrap().clone();
                let failing = failures.as_ref().is_some_and(|f| f.sustained(Instant::now()));
                let reconnect = reconnect_reason(age, connected_at.elapsed(), hdmi, reacquiring, failing);
                if (elapsed >= STALE && !stats.recovering.swap(true,Ordering::AcqRel)) || reconnect.is_some() {
                    let mut line = stats.diagnostic(hdmi, packets, recent, reconnect, failures.as_ref());
                    if let Some(hint) = hint {
                        line.push_str(" · ");
                        line.push_str(hint);
                    }
                    tracing::warn!("{line}");
                    *shared.video_diagnostic.lock().unwrap() = Some(line);
                    ctx.request_repaint();
                }
                if let Some(reason) = reconnect {
                    break Err(anyhow!(reason));
                }
            }
            event = hid.poll(), if hid_open => {
                // Drain unsolicited keyboard status notifications as well.
                if matches!(event, None | Some(DataChannelEvent::OnClose | DataChannelEvent::OnError)) {
                    if use_hid {
                        break Err(anyhow!("HID data channel closed"));
                    }
                    hid_open = false;
                }
            }
            maybe_event = rpc.poll() => {
                match maybe_event {
                    Some(DataChannelEvent::OnClose) | None => break Err(anyhow!("data channel closed")),
                    Some(DataChannelEvent::OnMessage(msg)) => {
                        if let Ok(event) = serde_json::from_slice::<serde_json::Value>(&msg.data) {
                            if event["id"].is_string() {
                                shared.audio.configuration(&event);
                                if event["id"] == "enable-audio" && event["error"].is_null() {
                                    let query = serde_json::json!({"jsonrpc":"2.0","id":"stream-audio","method":"getAudioConfig","params":{}});
                                    let _ = rpc.send_text(&query.to_string()).await;
                                }
                            }
                            if event["id"] == "wake-display" && !event["error"].is_null() {
                                tracing::warn!("JetKVM rejected the initial pointer movement");
                            }
                            if event["method"] == "videoInputState" || (event["id"] == "video-state" && hdmi.is_none()) {
                                let input = if event["id"] == "video-state" { &event["result"] } else { &event["params"] };
                                if let Some(ready) = input["ready"].as_bool() {
                                    no_signal = !ready && input["error"] == "no_signal";
                                    if ready && hdmi == Some(false) {
                                        hdmi_resumed = Some(Instant::now());
                                        stats.failures.lock().unwrap().take();
                                    }
                                    hdmi = Some(ready);
                                }
                                tracing::debug!("HDMI ready={} {}x{} at {} Hz streaming={} error={}", input["ready"],input["width"],input["height"],input["fps"],input["streaming"],input["error"]);
                            }
                        }
                    }
                    _ => {}
                }
            }
            changed = state_rx.changed() => {
                if changed.is_err() {
                    break Err(anyhow!("peer connection ended"));
                }
                let state = *state_rx.borrow();
                if matches!(state, Some(RTCPeerConnectionState::Failed) | Some(RTCPeerConnectionState::Closed)) {
                    break Err(anyhow!("peer connection {:?}", state.unwrap()));
                }
            }
            maybe_input = input_rx.recv() => {
                let Some(event) = maybe_input else { break Ok(()); };
                let Some(event) = filter.dispatch(event) else { continue };
                rpc_id = rpc_id.wrapping_add(1);
                let pointer = use_hid.then_some(hid.as_ref());
                if let Err(e) = send_input(rpc.as_ref(), pointer, rpc_id, &event).await {
                    break Err(e);
                }
                if let InputEvent::AbsMouse { x, y, buttons } = event {
                    shared.cursor.lock().unwrap().report(x,y,buttons,std::time::Instant::now());
                    ctx.request_repaint();
                }
            }
        }
    };

    if let Some(task) = ws_task {
        task.abort();
    }
    shared.connected.store(false, Ordering::Relaxed);
    drop(audio);
    shared.audio.reset();
    if !video_task.is_finished() {
        video_task.abort();
        let _ = video_task.await;
    }
    let _ = timeout(Duration::from_secs(2), pc.close()).await;
    result
}

#[derive(Default)]
struct VideoStats {
    packets: AtomicU64,
    dropped: AtomicU64,
    recovering: AtomicBool,
    markers: AtomicU64,
    decoded: AtomicU64,
    decode_errors: AtomicU64,
    gaps: AtomicU64,
    out_of_order: AtomicU64,
    pli: AtomicU64,
    queued: AtomicU64,
    failures: Mutex<Option<DecodeFailures>>,
}

#[derive(Clone, Debug)]
struct DecodeFailures {
    started: Instant,
    latest: Instant,
    count: u64,
    first_error: String,
    last_error: String,
}

impl DecodeFailures {
    fn sustained(&self, now: Instant) -> bool {
        self.count >= MIN_DECODE_ERRORS
            && self.latest.duration_since(self.started) >= DECODE_FAILURE_LIMIT
            && now.duration_since(self.latest) < DECODE_FAILURE_GAP
    }

    fn diagnostic(&self) -> String {
        let mut detail = format!(
            " · {} decoder failures · first: {}",
            self.count, self.first_error
        );
        if self.last_error != self.first_error {
            detail.push_str(" · latest: ");
            detail.push_str(&self.last_error);
        }
        detail
    }
}

impl VideoStats {
    fn diagnostic(
        &self,
        hdmi: Option<bool>,
        packets: u64,
        recent: u64,
        reason: Option<&str>,
        failures: Option<&DecodeFailures>,
    ) -> String {
        let hdmi = match hdmi {
            Some(true) => "ready",
            Some(false) => "offline",
            None => "unknown",
        };
        let event = match reason {
            Some(reason) => format!("timeout · {reason}"),
            None => "recovery".into(),
        };
        let mut line = format!(
            "Video {event} · HDMI {hdmi} · RTP {packets} (+{recent} last tick) · lost {} · late/duplicate {} · decoded {} · errors {} · queue drops {} · keyframe requests {}",
            self.gaps.load(Ordering::Relaxed),
            self.out_of_order.load(Ordering::Relaxed),
            self.decoded.load(Ordering::Relaxed),
            self.decode_errors.load(Ordering::Relaxed),
            self.dropped.load(Ordering::Relaxed),
            self.pli.load(Ordering::Relaxed),
        );
        if let Some(failures) = failures {
            line.push_str(&failures.diagnostic());
        }
        line
    }

    fn decode_failed(&self, now: Instant, error: String) {
        self.decode_errors.fetch_add(1, Ordering::Relaxed);
        let mut failures = self.failures.lock().unwrap();
        if let Some(f) = failures.as_mut() {
            if now.duration_since(f.latest) < DECODE_FAILURE_GAP {
                f.latest = now;
                f.count += 1;
                f.last_error = error;
                return;
            }
        }
        *failures = Some(DecodeFailures {
            started: now,
            latest: now,
            count: 1,
            first_error: error.clone(),
            last_error: error,
        });
    }

    fn frame_decoded(&self) {
        self.failures.lock().unwrap().take();
        self.decoded.fetch_add(1, Ordering::Relaxed);
        self.recovering.store(false, Ordering::Release);
    }
}

async fn video_loop(
    track: Arc<dyn TrackRemote>,
    shared: Arc<Shared>,
    ctx: egui::Context,
    stats: Arc<VideoStats>,
) -> Result<()> {
    let mut media_ssrc = track.ssrcs().await.first().copied().unwrap_or(0);
    // Set after a lost packet or a decode error. A PLI asks the device for a
    // new keyframe so the decoder can recover.
    let need_keyframe = Arc::new(AtomicBool::new(true));

    // The WebRTC driver drops RTP packets when its small track queue is full,
    // so this loop must only depacketize and pass complete frames on. Decoding
    // runs in a separate task and does not block packet reading.
    let (au_tx, mut au_rx) = mpsc::channel::<Vec<u8>>(12);
    // Abort the decoder when this receiver is cancelled on reconnect. A
    // detached decoder must never publish a backlog into a later session.
    let mut decoder = tokio::task::JoinSet::new();
    {
        let shared = shared.clone();
        let ctx = ctx.clone();
        let need_keyframe = need_keyframe.clone();
        let stats = stats.clone();
        decoder.spawn(async move {
            decode_loop(&mut au_rx, shared, ctx, need_keyframe, stats).await;
        });
    }

    let mut receiver = Receiver::default();
    let mut pli = interval(Duration::from_millis(500));
    let mut stats_tick = interval(Duration::from_secs(2));
    loop {
        let deadline = receiver.deadline();
        tokio::select! {
            _ = tokio::time::sleep_until(deadline.unwrap_or_else(Instant::now)), if deadline.is_some() => {}
            ended = decoder.join_next() => bail!("H.264 decoder stopped: {ended:?}"),
            _ = stats_tick.tick() => {
                tracing::debug!(
                    "video stats: packets={} markers={} decoded={} errors={} gaps={} out_of_order={} pli={} queued={} last_error={:?}",
                    stats.packets.load(Ordering::Relaxed),
                    stats.markers.load(Ordering::Relaxed),
                    stats.decoded.load(Ordering::Relaxed),
                    stats.decode_errors.load(Ordering::Relaxed),
                    stats.gaps.load(Ordering::Relaxed),
                    stats.out_of_order.load(Ordering::Relaxed),
                    stats.pli.load(Ordering::Relaxed),
                    stats.queued.load(Ordering::Relaxed),
                    stats.failures.lock().unwrap().as_ref().map(|f| &f.last_error),
                );
            }
            maybe_event = track.poll() => {
                match maybe_event {
                    Some(TrackRemoteEvent::OnRtpPacket(packet)) => {
                        stats.packets.fetch_add(1, Ordering::Relaxed);
                        if media_ssrc != packet.header.ssrc {
                            media_ssrc = packet.header.ssrc;
                            receiver = Receiver::default();
                            need_keyframe.store(true,Ordering::Release);
                        }
                        if !receiver.push(packet,Instant::now()) {
                            stats.out_of_order.fetch_add(1, Ordering::Relaxed);
                        }
                    }
                    Some(TrackRemoteEvent::OnEnded) | None => {
                        tracing::info!("video track ended");
                        break;
                    }
                    _ => {}
                }
            }
            _ = pli.tick() => {
                // JetKVM sends a keyframe when it gets a PLI. Ask for one until
                // the first frame, and again after a lost packet or decode error.
                // A frozen stream can have neither sequence gaps nor errors.
                if need_keyframe.load(Ordering::Acquire)
                    || shared.frame_age().is_none_or(|age|age >= Duration::from_secs(1)) {
                    stats.pli.fetch_add(1, Ordering::Relaxed);
                    let _ = track
                        .write_rtcp(vec![
                            Box::new(PictureLossIndication { sender_ssrc: 0, media_ssrc })
                                as Box<dyn rtc::rtcp::Packet>,
                        ])
                        .await;
                }
            }
        }
        while let Some(item) = receiver.pop(Instant::now()) {
            if item.lost > 0 || item.damaged {
                stats.gaps.fetch_add(item.lost as u64, Ordering::Relaxed);
                need_keyframe.store(true, Ordering::Release);
            }
            if let Some(frame) = item.frame {
                stats.markers.fetch_add(1, Ordering::Relaxed);
                if let Ok(permit) = au_tx.try_reserve() {
                    stats.queued.fetch_add(1, Ordering::Relaxed);
                    permit.send(frame);
                } else {
                    stats.dropped.fetch_add(1, Ordering::Relaxed);
                    need_keyframe.store(true, Ordering::Release);
                }
            }
        }
    }
    decoder.shutdown().await;
    Ok(())
}

async fn decode_loop(
    au_rx: &mut mpsc::Receiver<Vec<u8>>,
    shared: Arc<Shared>,
    ctx: egui::Context,
    need_keyframe: Arc<AtomicBool>,
    stats: Arc<VideoStats>,
) {
    // Flush::Flush (the crate default) resets the decoder after an IDR frame,
    // so the next P-frames fail with "no parameter sets". Use NoFlush instead.
    let create_decoder = || {
        openh264::decoder::Decoder::with_api_config(
            openh264::OpenH264API::from_source(),
            openh264::decoder::DecoderConfig::new()
                .flush_after_decode(openh264::decoder::Flush::NoFlush),
        )
    };
    let mut decoder = match create_decoder() {
        Ok(decoder) => decoder,
        Err(e) => {
            tracing::warn!("cannot create OpenH264 decoder: {e}");
            return;
        }
    };
    let mut got_frame = false;
    // Converting 1080p YUV to RGBA costs more than decoding. Publish frames to
    // the window at about 30 fps, but still decode every frame so P-frames keep
    // their references and the decode queue stays empty.
    let publish_interval = Duration::from_millis(33);
    let mut last_publish: Option<std::time::Instant> = None;
    while let Some(au) = au_rx.recv().await {
        stats.queued.fetch_sub(1, Ordering::Relaxed);
        let is_idr = au_has_nal_type(&au, 5);
        // Only reset on self-contained keyframes: an IDR without SPS/PPS
        // still needs the old decoder's parameter sets.
        if is_idr
            && stats.recovering.load(Ordering::Acquire)
            && au_has_nal_type(&au, 7)
            && au_has_nal_type(&au, 8)
        {
            if let Ok(fresh) = create_decoder() {
                decoder = fresh;
            }
        }
        match decoder.decode(&au) {
            Ok(Some(yuv)) => {
                stats.frame_decoded();
                if is_idr {
                    need_keyframe.store(false, Ordering::Release);
                }
                let publish = last_publish
                    .map(|t| t.elapsed() >= publish_interval)
                    .unwrap_or(true);
                if publish {
                    let (width, height) = yuv.dimensions();
                    if width > 0 && height > 0 {
                        let mut rgba = vec![0u8; width * height * 4];
                        yuv.write_rgba8(&mut rgba);
                        let frame = Arc::new(VideoFrame {
                            width,
                            height,
                            rgba,
                            decoded_at: std::time::Instant::now(),
                        });
                        *shared.frame.lock().unwrap() = Some(frame);
                        shared.frame_gen.fetch_add(1, Ordering::Release);
                        last_publish = Some(std::time::Instant::now());
                        if !got_frame {
                            tracing::info!("first decoded video frame: {width}x{height}");
                            got_frame = true;
                        }
                        ctx.request_repaint();
                    }
                }
            }
            Ok(None) => {}
            Err(e) => {
                stats.decode_failed(Instant::now(), e.to_string());
                need_keyframe.store(true, Ordering::Release);
                tracing::debug!("H.264 decode error (kept going): {e}");
            }
        }
    }
}

#[test]
fn startup_pointer_motion_is_relative_and_button_free() {
    let request = display_wake_request();
    assert_eq!(request["method"], "relMouseReport");
    assert_eq!(
        request["params"],
        serde_json::json!({"dx":1,"dy":0,"buttons":0})
    );
}

#[test]
fn video_status_distinguishes_no_signal_and_no_packets_from_decode_errors() {
    use VideoHealth::{Live, Stalled, Waiting};
    assert!(video_hint(Waiting, true, Some(false), Duration::ZERO, 0).is_some());
    assert!(video_hint(Stalled, true, Some(false), STALE, 30).is_some());
    assert!(video_hint(Waiting, false, Some(true), STALE, 0).is_some());
    assert!(video_hint(Waiting, false, Some(true), Duration::ZERO, 0).is_none());
    assert!(video_hint(Waiting, false, Some(true), STALE, 397).is_none());
    assert!(video_hint(Waiting, false, None, STALE, 0).is_none());
    assert!(video_hint(Live, true, Some(false), STALE, 0).is_none());
}

#[test]
fn video_watchdog_allows_slow_start_and_reconnects_on_stall() {
    let secs = Duration::from_secs;
    let needs_reconnect =
        |age, connected_for| reconnect_reason(age, connected_for, None, false, false).is_some();
    assert_eq!(health(None), VideoHealth::Waiting);
    assert!(!needs_reconnect(None, secs(5)));
    assert!(needs_reconnect(None, STARTUP_LIMIT));
    assert_eq!(health(Some(secs(2))), VideoHealth::Stalled);
    assert!(!needs_reconnect(Some(secs(2)), secs(60)));
    assert!(!needs_reconnect(Some(secs(6)), secs(60)));
    assert!(needs_reconnect(Some(RECOVER_AFTER), secs(60)));
    assert_eq!(health(Some(Duration::ZERO)), VideoHealth::Live);
    assert!(!needs_reconnect(Some(Duration::ZERO), secs(60)));
}

#[test]
fn continuous_decoder_errors_reconnect_early_and_keep_exact_details() {
    let stats = VideoStats::default();
    let start = Instant::now();
    let first = openh264::Error::msg("missing parameter sets").to_string();
    let last = openh264::Error::msg("missing reference").to_string();
    stats.decode_failed(start, first.clone());
    for i in 1..=180 {
        let now = start + Duration::from_secs(i) / 60;
        stats.decode_failed(now, last.clone());
        let failures = stats.failures.lock().unwrap();
        let f = failures.as_ref().unwrap();
        assert_eq!(f.sustained(now), i == 180);
    }
    let failures = stats.failures.lock().unwrap();
    let f = failures.as_ref().unwrap();
    assert!(f.diagnostic().contains(&first));
    assert!(f.diagnostic().contains(&last));
    let age = Duration::from_secs(3);
    let failing = f.sustained(start + age);
    assert!(reconnect_reason(None, age, Some(true), false, failing).is_some());
    assert!(reconnect_reason(Some(age), age, None, false, failing).is_some());
    assert!(reconnect_reason(Some(age), age, Some(true), true, failing).is_some());
    assert!(!f.sustained(start + age + DECODE_FAILURE_GAP));
}

#[cfg(test)]
#[tokio::test]
async fn missing_parameter_sets_reach_the_recovery_log() {
    // Deliver a P-slice to a new decoder before any parameter sets arrive.
    let slice = vec![0, 0, 0, 1, 0x41, 0xe0, 0x20, 0x80];
    let stats = Arc::new(VideoStats::default());
    let need_keyframe = Arc::new(AtomicBool::new(false));
    let (tx, mut rx) = mpsc::channel(1);
    stats.queued.store(1, Ordering::Relaxed);
    tx.send(slice).await.unwrap();
    drop(tx);
    decode_loop(
        &mut rx,
        Arc::new(Shared::new()),
        egui::Context::default(),
        need_keyframe.clone(),
        stats.clone(),
    )
    .await;
    assert!(need_keyframe.load(Ordering::Acquire));
    let failures = stats.failures.lock().unwrap();
    let line = stats.diagnostic(Some(true), 1, 1, None, failures.as_ref());
    assert!(line.contains("decoded 0 · errors 1"), "{line}");
    assert!(
        line.contains("OpenH264") && line.contains("Native:16."),
        "{line}"
    );
}

#[test]
fn decoder_errors_reset_after_good_frame_or_interruption() {
    let stats = VideoStats::default();
    let start = Instant::now();
    for i in 0..10 {
        stats.decode_failed(start + Duration::from_millis(i * 500), "sporadic".into());
    }
    let now = start + Duration::from_secs(5);
    assert!(!stats
        .failures
        .lock()
        .unwrap()
        .as_ref()
        .unwrap()
        .sustained(now));
    stats.decode_failed(now + DECODE_FAILURE_GAP, "new".into());
    {
        let failures = stats.failures.lock().unwrap();
        let f = failures.as_ref().unwrap();
        assert_eq!(f.count, 1);
        assert_eq!(f.diagnostic().matches("new").count(), 1);
        assert!(!f.diagnostic().contains("sporadic"));
    }
    stats.frame_decoded();
    assert!(stats.failures.lock().unwrap().is_none());
    assert_eq!(stats.decode_errors.load(Ordering::Relaxed), 11);
}

#[test]
fn offline_hdmi_and_live_video_do_not_trigger_decoder_reconnects() {
    let long = Duration::from_secs(60);
    assert_eq!(reconnect_reason(None, long, Some(false), false, true), None);
    assert_eq!(
        reconnect_reason(Some(long), long, Some(false), false, false),
        None
    );
    assert_eq!(
        reconnect_reason(Some(long), long, Some(true), true, false),
        None
    );
    assert_eq!(
        reconnect_reason(Some(Duration::ZERO), long, Some(true), false, true),
        None
    );
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "connects to configured JetKVM to verify video, without sending input"]
async fn live_video() -> Result<()> {
    verify_stream(false).await
}

#[cfg(test)]
#[tokio::test(flavor = "multi_thread", worker_threads = 3)]
#[ignore = "moves the remote pointer one step on connect and checks live video"]
async fn wake_and_check_video() -> Result<()> {
    verify_stream(true).await
}

#[cfg(test)]
async fn verify_stream(wake_on_connect: bool) -> Result<()> {
    let _ = tracing_subscriber::fmt()
        .with_env_filter("jetkvm_remote::jetkvm=debug,jetkvm_remote::audio=debug")
        .try_init();
    let config = Config::load(std::path::Path::new("config.toml"))?;
    let shared = Arc::new(Shared::new());
    let (tx, mut rx) = mpsc::unbounded_channel();
    let ctx = egui::Context::default();
    let monitor = async {
        let mut active = 0;
        let mut last = 0;
        for _ in 0..65 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let count = shared.frame_gen.load(Ordering::Acquire);
            println!(
                "{} | published {} (+{}) | {}",
                shared.status.lock().unwrap(),
                count,
                count - last,
                shared.audio.status().1
            );
            if shared.connected.load(Ordering::Relaxed) {
                if let Some(line) = shared.video_diagnostic.lock().unwrap().take() {
                    println!("{line}");
                }
                if count > last {
                    active += 1;
                } else {
                    active = 0;
                }
                if active >= 30 {
                    break;
                }
            }
            last = count;
        }
        assert_eq!(active, 30, "Expected 30 consecutive seconds of fresh video");
        drop(tx);
    };
    let ((), ()) = timeout(Duration::from_secs(70), async {
        tokio::try_join!(
            run_connection(&config, &shared, &mut rx, &ctx, wake_on_connect),
            async {
                monitor.await;
                Ok::<_, anyhow::Error>(())
            }
        )
    })
    .await??;
    anyhow::ensure!(
        shared.frame_gen.load(Ordering::Acquire) > 1 && shared.video_health() == VideoHealth::Live,
        "No sustained video"
    );
    Ok(())
}

/// Returns true if an Annex B access unit contains a NAL unit of the given type.
fn au_has_nal_type(au: &[u8], nal_type: u8) -> bool {
    au.windows(5)
        .any(|w| w[..4] == [0, 0, 0, 1] && (w[4] & 0x1F) == nal_type)
}

fn to_ws_url(base: &str) -> String {
    let ws_base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    format!("{ws_base}/webrtc/signaling/client")
}

async fn try_ws_signaling(
    ws_url: &str,
    origin: &str,
    cookie: Option<&str>,
    pc: &Arc<dyn PeerConnection>,
    offer_b64: &str,
) -> Result<Ws> {
    let mut request = ws_url.into_client_request()?;
    request
        .headers_mut()
        .insert("Origin", HeaderValue::from_str(origin)?);
    if let Some(cookie) = cookie {
        request
            .headers_mut()
            .insert("Cookie", HeaderValue::from_str(cookie)?);
    }
    let (mut ws, _response) = tokio_tungstenite::connect_async(request)
        .await
        .context("open signaling WebSocket")?;

    let offer_msg = serde_json::json!({ "type": "offer", "data": { "sd": offer_b64 } });
    ws.send(Message::Text(offer_msg.to_string().into()))
        .await
        .context("send offer")?;

    let mut early_candidates: Vec<RTCIceCandidateInit> = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(15);

    loop {
        let msg = tokio::time::timeout_at(deadline, ws.next())
            .await
            .map_err(|_| anyhow!("timed out waiting for WebRTC answer"))?
            .ok_or_else(|| anyhow!("signaling WebSocket closed"))??;

        let text = match msg {
            Message::Text(text) => text.to_string(),
            Message::Close(_) => bail!("signaling WebSocket closed"),
            _ => continue,
        };
        if text == "ping" {
            let _ = ws.send(Message::Text("pong".into())).await;
            continue;
        }
        if text == "pong" {
            continue;
        }
        let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
            continue;
        };
        let kind = value.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match kind {
            "answer" => {
                let answer_value = &value["data"];
                let sdp_json = decode_sdp_json(answer_value)?;
                let description: RTCSessionDescription = serde_json::from_value(sdp_json)?;
                pc.set_remote_description(description)
                    .await
                    .context("set remote description")?;
                for candidate in early_candidates.drain(..) {
                    let _ = pc.add_ice_candidate(candidate).await;
                }
                // The caller keeps reading the socket for trickled candidates.
                return Ok(ws);
            }
            "new-ice-candidate" => {
                // The device can send a candidate before its answer.
                if let Some(candidate) = candidate_from_value(&value["data"]) {
                    early_candidates.push(candidate);
                }
            }
            _ => {}
        }
    }
}

async fn legacy_http_signaling(
    http: &reqwest::Client,
    base: &str,
    cookie: Option<&str>,
    offer_b64: &str,
    pc: &Arc<dyn PeerConnection>,
) -> Result<()> {
    let mut request = http
        .post(format!("{base}/webrtc/session"))
        .json(&serde_json::json!({ "sd": offer_b64 }));
    if let Some(cookie) = cookie {
        request = request.header("Cookie", cookie);
    }
    let response = request.send().await.context("POST /webrtc/session")?;
    if !response.status().is_success() {
        bail!("/webrtc/session returned HTTP {}", response.status());
    }
    let body: serde_json::Value = response.json().await.context("parse session response")?;
    let sdp_json = decode_sdp_json(&body["sd"])?;
    let description: RTCSessionDescription = serde_json::from_value(sdp_json)?;
    pc.set_remote_description(description)
        .await
        .context("set remote description")?;
    Ok(())
}

/// Decode the base64-encoded SDP JSON that JetKVM sends in answer messages.
/// `data` is either a base64 string or an object with an `sd` field.
fn decode_sdp_json(data: &serde_json::Value) -> Result<serde_json::Value> {
    let encoded = match data {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Object(map) => map
            .get("sd")
            .and_then(|v| v.as_str())
            .ok_or_else(|| anyhow!("signaling data has no sd field"))?
            .to_string(),
        _ => bail!("unexpected signaling data"),
    };
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(encoded.trim())
        .context("decode base64 SDP")?;
    serde_json::from_slice(&bytes).context("parse SDP JSON")
}

fn candidate_from_value(value: &serde_json::Value) -> Option<RTCIceCandidateInit> {
    let raw = match value {
        serde_json::Value::String(s) => s.clone(),
        _ => value
            .get("candidate")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
    };
    if raw.is_empty() {
        return None; // end-of-candidates marker
    }
    Some(RTCIceCandidateInit {
        candidate: raw,
        sdp_mid: value
            .get("sdpMid")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        sdp_mline_index: value
            .get("sdpMLineIndex")
            .and_then(|v| v.as_u64())
            .map(|n| n as u16),
        username_fragment: value
            .get("usernameFragment")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        ..Default::default()
    })
}

fn parse_candidate_message(text: &str) -> Option<RTCIceCandidateInit> {
    let value: serde_json::Value = serde_json::from_str(text).ok()?;
    if value.get("type").and_then(|v| v.as_str()) != Some("new-ice-candidate") {
        return None;
    }
    candidate_from_value(&value["data"])
}

#[test]
fn ordered_pointer_reports_use_jetkvm_hid_v1_wire_format() {
    assert_eq!(
        pointer_report(0x1234, 32767, 3),
        [3, 0, 0, 0x12, 0x34, 0, 0, 0x7f, 0xff, 3]
    );
    assert_eq!(pointer_report(1, 256, 0), [3, 0, 0, 0, 1, 0, 0, 1, 0, 0]);
}
