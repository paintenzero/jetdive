use super::{append, media, session, Conversation, Notice, Request};
use crate::{
    dexter,
    jetkvm::{self, Shared},
};
use anyhow::{bail, ensure, Context, Result};
use async_trait::async_trait;
use rtc::{
    media::Sample,
    media_stream::MediaStreamTrack,
    rtp_transceiver::rtp_sender::{
        RTCRtpCodec, RTCRtpCodecParameters, RTCRtpCodingParameters, RTCRtpEncodingParameters,
        RtpCodecKind,
    },
};
use serde_json::{json, Value};
use std::{
    sync::Arc,
    time::{Duration, Instant},
};
use tokio::{
    sync::{mpsc, oneshot, watch},
    time::{interval, timeout, MissedTickBehavior},
};
use webrtc::{
    data_channel::{DataChannel, DataChannelEvent},
    media_stream::{track_local::static_sample::TrackLocalStaticSample, track_remote::TrackRemote},
    peer_connection::{
        register_default_interceptors, MediaEngine, PeerConnection, PeerConnectionEventHandler,
        RTCIceGatheringState, RTCPeerConnectionState, RTCSessionDescription, Registry,
    },
    rtp_transceiver::{RTCRtpTransceiverDirection, RTCRtpTransceiverInit},
};

struct Handler {
    gathered: watch::Sender<bool>,
    errors: mpsc::UnboundedSender<String>,
    tracks: mpsc::UnboundedSender<Arc<dyn TrackRemote>>,
}

#[async_trait]
impl PeerConnectionEventHandler for Handler {
    async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
        if state == RTCIceGatheringState::Complete {
            self.gathered.send_replace(true);
        }
    }

    async fn on_connection_state_change(&self, state: RTCPeerConnectionState) {
        if matches!(
            state,
            RTCPeerConnectionState::Failed
                | RTCPeerConnectionState::Closed
                | RTCPeerConnectionState::Disconnected
        ) {
            let _ = self.errors.send(format!("Connection {state:?}"));
        }
    }

    async fn on_track(&self, track: Arc<dyn TrackRemote>) {
        if track.kind().await == RtpCodecKind::Audio {
            let _ = self.tracks.send(track);
        }
    }
}

struct Sender {
    track: Arc<TrackLocalStaticSample>,
    ssrc: u32,
    payload: u8,
}

impl Sender {
    async fn add(
        pc: &dyn PeerConnection,
        kind: RtpCodecKind,
        codec: RTCRtpCodecParameters,
    ) -> Result<Self> {
        let ssrc = rand::random::<u32>();
        let track = Arc::new(TrackLocalStaticSample::new(
            Instant::now(),
            MediaStreamTrack::new(
                "jetkvm".into(),
                format!("live-{kind}"),
                format!("live-{kind}"),
                kind,
                vec![RTCRtpEncodingParameters {
                    rtp_coding_parameters: RTCRtpCodingParameters {
                        ssrc: Some(ssrc),
                        ..Default::default()
                    },
                    codec: codec.rtp_codec,
                    ..Default::default()
                }],
            ),
        )?);
        pc.add_transceiver_from_track(
            track.clone(),
            Some(RTCRtpTransceiverInit {
                direction: if kind == RtpCodecKind::Audio {
                    RTCRtpTransceiverDirection::Sendrecv
                } else {
                    RTCRtpTransceiverDirection::Sendonly
                },
                streams: vec![],
                send_encodings: vec![],
            }),
        )
        .await?;
        Ok(Self {
            track,
            ssrc,
            payload: codec.payload_type,
        })
    }

    async fn send(&self, data: Vec<u8>, ms: u64) -> Result<()> {
        self.track
            .sample_writer(self.ssrc, self.payload)
            .write_sample(&Sample {
                data: data.into(),
                duration: Duration::from_millis(ms),
                ..Sample::new(Instant::now())
            })
            .await?;
        Ok(())
    }
}

struct Call {
    pc: Arc<dyn PeerConnection>,
    data: Arc<dyn DataChannel>,
    audio: Sender,
    video: Sender,
    gathered: watch::Receiver<bool>,
}

impl Call {
    async fn new(
        errors: mpsc::UnboundedSender<String>,
        tracks: mpsc::UnboundedSender<Arc<dyn TrackRemote>>,
    ) -> Result<Self> {
        let mut engine = MediaEngine::default();
        let audio = RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: "audio/opus".into(),
                clock_rate: 48000,
                channels: 2,
                sdp_fmtp_line: "minptime=10;useinbandfec=1".into(),
                ..Default::default()
            },
            payload_type: 111,
        };
        let video = RTCRtpCodecParameters {
            rtp_codec: RTCRtpCodec {
                mime_type: "video/H264".into(),
                clock_rate: 90000,
                sdp_fmtp_line:
                    "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f".into(),
                ..Default::default()
            },
            payload_type: 102,
        };
        engine.register_codec(audio.clone(), RtpCodecKind::Audio)?;
        engine.register_codec(video.clone(), RtpCodecKind::Video)?;
        let registry = register_default_interceptors(Registry::new(), &mut engine)?;
        let (tx, gathered) = watch::channel(false);
        let handler = Arc::new(Handler {
            gathered: tx,
            errors,
            tracks,
        });
        let pc = jetkvm::peer(
            std::net::UdpSocket::bind("0.0.0.0:0")?,
            engine,
            registry,
            handler,
        )
        .await?;
        let audio = Sender::add(pc.as_ref(), RtpCodecKind::Audio, audio).await?;
        let video = Sender::add(pc.as_ref(), RtpCodecKind::Video, video).await?;
        let data = pc.create_data_channel("oai-events", None).await?;
        Ok(Self {
            pc,
            audio,
            video,
            data,
            gathered,
        })
    }

    async fn offer(&mut self) -> Result<String> {
        self.pc
            .set_local_description(self.pc.create_offer(None).await?)
            .await?;
        self.gathered.wait_for(|done| *done).await?;
        Ok(self
            .pc
            .local_description()
            .await
            .context("Missing Live offer")?
            .sdp)
    }

    async fn connect(&mut self, key: &str) -> Result<()> {
        let offer = self.offer().await?;
        let res = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .build()?
            .post("https://api.openai.com/v1/live/sessions")
            .bearer_auth(key)
            .json(&session(&offer))
            .send()
            .await
            .context("Live session request failed")?;
        ensure!(
            res.status().is_success(),
            "Live session returned {}. Check OpenAI key, quota and access to gpt-live-1.2 and gpt-6-luna.",
            res.status()
        );
        let reply: Value = res.json().await?;
        let sdp = reply["transport"]["sdp"]
            .as_str()
            .context("Missing Live SDP answer")?;
        self.pc
            .set_remote_description(RTCSessionDescription::answer(sdp.into())?)
            .await?;
        loop {
            let event = self.next().await?;
            if event["type"] == "session.started" {
                return Ok(());
            }
        }
    }

    async fn next(&self) -> Result<Value> {
        loop {
            match self.data.poll().await {
                Some(DataChannelEvent::OnMessage(msg)) => {
                    let event: Value = serde_json::from_slice(&msg.data)?;
                    #[cfg(test)]
                    if event["event"]["type"] == "response.output_item.done" {
                        let item = &event["event"]["item"];
                        eprintln!("Live response item {} {}", item["type"], item["name"]);
                    }
                    match event["type"].as_str() {
                        Some("error" | "session.error") => bail!(
                            "Live API error: {}",
                            event["error"]["code"].as_str().unwrap_or("unknown")
                        ),
                        Some("session.closed") => bail!("Live session closed"),
                        _ => return Ok(event),
                    }
                }
                Some(DataChannelEvent::OnClose | DataChannelEvent::OnError) | None => {
                    bail!("Live data channel closed")
                }
                _ => {}
            }
        }
    }

    async fn send(&self, event: Value) -> Result<()> {
        self.data.send_text(&event.to_string()).await?;
        Ok(())
    }

    async fn finish(&self) {
        let _ = timeout(Duration::from_secs(2), async {
            self.send(json!({"type":"session.close"})).await?;
            // Some pending context appends may be rejected during teardown.
            // Keep draining the data channel until the session actually closes.
            while let Some(event) = self.data.poll().await {
                match event {
                    DataChannelEvent::OnMessage(msg) => {
                        let event: Value = serde_json::from_slice(&msg.data)?;
                        if event["type"] == "session.closed" {
                            return Ok::<_, anyhow::Error>(());
                        }
                    }
                    DataChannelEvent::OnClose | DataChannelEvent::OnError => break,
                    _ => {}
                }
            }
            bail!("No Live close acknowledgement")
        })
        .await;
        let _ = timeout(Duration::from_secs(2), self.pc.close()).await;
    }

    async fn serve(
        &self,
        shared: Arc<Shared>,
        enable_mic: bool,
        mut requests: mpsc::UnboundedReceiver<Request>,
        notices: &mpsc::UnboundedSender<Notice>,
        errors: mpsc::UnboundedSender<String>,
    ) -> Result<()> {
        let mut conversation = Conversation::default();
        let mut mic = media::Mic::open(enable_mic, errors).context("Opening microphone")?;
        let mut audio = interval(Duration::from_millis(media::FRAME_MS));
        audio.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut video = interval(Duration::from_millis(media::VIDEO_MS));
        video.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut encoder = None;
        let mut previous: Option<crate::progress::Scene> = None;
        let mut check_at = Instant::now();
        notices.send(Notice::Ready)?;
        loop {
            tokio::select! {
                biased;
                _ = audio.tick() => {
                    self.audio.send(mic.packet()?, media::FRAME_MS).await?;
                    let now = Instant::now();
                    if let Some(reminder) = conversation.reminder(now) {
                        self.send(reminder).await?;
                    }
                    if let Some(notice) = conversation.poll(now) {
                        notices.send(notice)?;
                    }
                    while let Some(event) = conversation.responses.next() {
                        self.send(event).await?;
                    }
                }
                req = requests.recv() => {
                    let Some(req) = req else { return Ok(()) };
                    if let Some(event) = conversation.request(req) { self.send(event).await?; }
                }
                event = self.next() => {
                    let event = event?;
                    if let Some(notice) = conversation.event(&event, enable_mic) {
                        notices.send(notice)?;
                    }
                }
                _ = video.tick(), if conversation.watch.is_some() || encoder.is_some() => {
                    if conversation.watch.as_ref().is_none_or(|w| w.ready.is_closed()) {
                        conversation.watch = None;
                        encoder = None;
                        notices.send(Notice::Video(false))?;
                        self.send(append("instructions",None,"Visual watch ended. Ignore previous frames and stop monitoring silently.")).await?;
                        continue
                    }
                    let frame = dexter::latest(&shared)?;
                    if encoder.is_none() {
                        encoder = Some(media::video_encoder()?);
                        notices.send(Notice::Video(true))?;
                        previous = None;
                        check_at = Instant::now() + Duration::from_secs(5);
                    }
                    let data = media::video_packet(encoder.as_mut().unwrap(), &frame)?;
                    self.video.send(data, media::VIDEO_MS).await?;
                    // Video arrives independently of instructions. Ask again once a
                    // changed scene has had time to reach the remote model.
                    let now = Instant::now();
                    if previous.as_ref().is_some_and(|s| !s.same_layout(&frame)) {
                        check_at = check_at.min(now + Duration::from_millis(750));
                    }
                    previous = Some(crate::progress::Scene::sample(&frame));
                    if now >= check_at {
                        if let Some(watch) = &conversation.watch {
                            let check = format!("Inspect the latest video now. If this condition is visible, delegate a watch_ready notification to Responses immediately without speaking. Otherwise keep watching. Condition data: {}",json!(watch.condition));
                            self.send(append("instructions",None,&check)).await?;
                        }
                        check_at = now + Duration::from_secs(5);
                    }
                }
            }
        }
    }
}

pub(super) async fn run(
    key: String,
    shared: Arc<Shared>,
    requests: mpsc::UnboundedReceiver<Request>,
    notices: &mpsc::UnboundedSender<Notice>,
    cancelled: oneshot::Receiver<()>,
) -> Result<()> {
    let (errors, mut failures) = mpsc::unbounded_channel();
    let (tracks, mut incoming) = mpsc::unbounded_channel();
    let mut call = Call::new(errors.clone(), tracks).await?;
    let result = tokio::select! {
        biased;
        _=cancelled=>Ok(()),
        Some(error)=failures.recv()=>Err(anyhow::anyhow!(error)),
        result=async {
            let track=incoming.recv().await.context("Missing Live audio track")?;
            media::play(track).await
        }=>result,
        result=async {
            timeout(Duration::from_secs(35),call.connect(&key)).await.context("Live connection timed out")??;
            call.serve(shared,true,requests,notices,errors).await
        }=>result,
    };
    call.finish().await;
    result
}
#[cfg(test)]
mod tests {
    use super::*;
    use crate::jetkvm::VideoFrame;
    use webrtc::media_stream::track_remote::TrackRemoteEvent;

    struct Mock {
        gathered: watch::Sender<bool>,
        data: mpsc::UnboundedSender<Arc<dyn DataChannel>>,
        tracks: mpsc::UnboundedSender<Arc<dyn TrackRemote>>,
    }

    #[async_trait]
    impl PeerConnectionEventHandler for Mock {
        async fn on_ice_gathering_state_change(&self, state: RTCIceGatheringState) {
            if state == RTCIceGatheringState::Complete {
                self.gathered.send_replace(true);
            }
        }
        async fn on_data_channel(&self, data: Arc<dyn DataChannel>) {
            let _ = self.data.send(data);
        }
        async fn on_track(&self, track: Arc<dyn TrackRemote>) {
            let _ = self.tracks.send(track);
        }
    }

    fn frame(green: bool) -> Arc<VideoFrame> {
        Arc::new(VideoFrame {
            decoded_at: Instant::now(),
            width: 640,
            height: 360,
            rgba: if green {
                [0, 255, 0, 255]
            } else {
                [255, 0, 0, 255]
            }
            .repeat(640 * 360),
        })
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "opens two local UDP sockets for WebRTC"]
    async fn local_webrtc_media_and_data() -> Result<()> {
        timeout(Duration::from_secs(12), async {
            let (errors, _) = mpsc::unbounded_channel();
            let (tracks, _) = mpsc::unbounded_channel();
            let mut call = Call::new(errors.clone(), tracks).await?;
            let sdp = call.offer().await?;
            ensure!(
                sdp.contains("m=audio")
                    && sdp.contains("m=video")
                    && sdp.contains("a=sendonly")
                    && sdp.contains("a=sendrecv"),
                "Missing media"
            );
            let mut media = MediaEngine::default();
            media.register_default_codecs()?;
            let registry = register_default_interceptors(Registry::new(), &mut media)?;
            let (tx, mut gathered) = watch::channel(false);
            let (data, mut incoming) = mpsc::unbounded_channel();
            let (tracks, mut packets) = mpsc::unbounded_channel();
            let handler = Arc::new(Mock {
                gathered: tx,
                data,
                tracks,
            });
            let mock = jetkvm::peer(
                std::net::UdpSocket::bind("0.0.0.0:0")?,
                media,
                registry,
                handler,
            )
            .await?;
            mock.set_remote_description(RTCSessionDescription::offer(sdp)?)
                .await?;
            mock.set_local_description(mock.create_answer(None).await?)
                .await?;
            gathered.wait_for(|done| *done).await?;
            call.pc
                .set_remote_description(mock.local_description().await.unwrap())
                .await?;
            let remote = incoming.recv().await.context("Missing data channel")?;
            loop {
                match remote.poll().await {
                    Some(DataChannelEvent::OnOpen) => break,
                    None | Some(DataChannelEvent::OnClose) => bail!("Mock data channel closed"),
                    _ => {}
                }
            }
            remote.send_text(r#"{"type":"session.started"}"#).await?;
            assert_eq!(call.next().await?["type"], "session.started");
            let mut mic = media::Mic::open(false, errors)?;
            let mut encoder = media::video_encoder()?;
            let packet = media::video_packet(&mut encoder, &frame(true))?;
            call.audio.send(mic.packet()?, media::FRAME_MS).await?;
            call.video.send(packet, media::VIDEO_MS).await?;
            let mut seen = vec![];
            for _ in 0..2 {
                let track = packets.recv().await.context("No media")?;
                let kind = track.kind().await;
                while let Some(event) = track.poll().await {
                    if let TrackRemoteEvent::OnRtpPacket(pkt) = event {
                        ensure!(!pkt.payload.is_empty(), "Empty media");
                        if kind == RtpCodecKind::Audio {
                            let mut decoder = opus::Decoder::new(48000, opus::Channels::Mono)?;
                            assert_eq!(decoder.decode(&pkt.payload, &mut [0; 960], false)?, 960);
                        }
                        seen.push(kind);
                        break;
                    }
                }
            }
            ensure!(
                seen.contains(&RtpCodecKind::Audio) && seen.contains(&RtpCodecKind::Video),
                "Missing track"
            );
            mock.close().await?;
            call.pc.close().await?;
            Ok::<_, anyhow::Error>(())
        })
        .await
        .context("Local WebRTC timeout")?
    }

    // Real managed Responses session, synthetic transcript and video. All
    // output goes to a private channel, never to JetKVM or a Dexter server.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "billed GPT-Live and Luna session with synthetic screenshots"]
    async fn live_luna_tool() -> Result<()> {
        use crate::{
            agent::Task,
            config::Config,
            history::History,
            jetkvm::{InputEvent, InputFilter},
            live::Bridge,
        };
        let key = Config::load(std::path::Path::new("config.toml"))
            .map_err(|_| anyhow::anyhow!("Check config.toml"))?
            .openai_api_key;
        let cfg = Config {
            llm_base_url: String::new(),
            dexter_url: String::new(),
            agent_max_steps: 4,
            ..Default::default()
        };
        let (errors, _failures) = mpsc::unbounded_channel();
        let (tracks, _incoming) = mpsc::unbounded_channel();
        let mut call = Call::new(errors, tracks).await?;
        let test = async {
            call.connect(key.trim()).await?;
            let prompt="Look at the remote screen and press the letter matching its color (R for red, G for green) once, then tell me the new color in English.";
            call.send(json!({"type":"response.item.create","event_id":"evt_test_request",
                "item":{"type":"message","role":"user","content":[{"type":"input_text","text":prompt}]}})).await?;
            call.send(json!({"type":"response.create","event_id":"evt_test_start"}))
                .await?;
            let mut c = Conversation::default();
            c.event(&json!({"type":"session.input_transcript.delta","delta":prompt,"start_ms":0,"end_ms":50}),true);
            loop {
                let mut e = call.next().await?;
                // This text-only fixture has no running input audio clock.
                if e["type"] == "session.delegation.created" {
                    e["offset_ms"] = json!(100);
                }
                ensure!(c.event(&e, true).is_none(), "Initial delegation failed");
                if e["event"]["type"] == "response.completed" {
                    break;
                }
            }
            let Some(Notice::Command { id, prompt: heard }) =
                c.poll(Instant::now() + Duration::from_secs(2))
            else {
                bail!("No inspection requested")
            };
            ensure!(heard == prompt, "Wrong task");
            let shared = Arc::new(Shared::new());
            shared
                .connected
                .store(true, std::sync::atomic::Ordering::Relaxed);
            let refresh = |blue: bool| {
                let color = if blue {
                    [0, 0, 255, 255]
                } else {
                    [0, 255, 0, 255]
                };
                *shared.frame.lock().unwrap() = Some(Arc::new(VideoFrame {
                    width: 1280,
                    height: 720,
                    rgba: color.repeat(1280 * 720),
                    decoded_at: Instant::now(),
                }));
            };
            refresh(false);
            let history = History::init(rusqlite::Connection::open_in_memory()?, "mock")?;
            let mut task = Task::new(&cfg, false, heard, &history)?;
            let (tx, mut requests) = mpsc::unbounded_channel();
            task.live = Some(Bridge {
                tx,
                delegation: Some(id),
            });
            let (input, mut hid) = mpsc::unbounded_channel();
            let _job = dexter::Job::start(task, shared.clone(), input, (0, 0), Default::default())?;
            let mut filter = InputFilter::default();
            let mut video = interval(Duration::from_millis(100));
            let mut reports = 0;
            let mut done = false;
            loop {
                tokio::select! {
                    _=video.tick()=>refresh(reports==2),
                    Some(input)=hid.recv()=> {
                        match filter.dispatch(input) {
                            Some(InputEvent::Keyboard{modifier:0,keys}) if reports==0 && keys==[10]=>reports=1,
                            Some(InputEvent::Keyboard{modifier:0,keys}) if reports==1 && keys.is_empty()=>reports=2,
                            _=>bail!("Unexpected simulated keyboard/mouse report"),
                        }
                    }
                    Some(req)=requests.recv()=>{
                        if let Request::Speak{text,..}=&req {
                            ensure!(reports==2 && text.starts_with("Done:") && text.to_lowercase().contains("blue"),"Unexpected result: {text}");
                            done=true;
                        }
                        if let Some(event)=c.request(req){call.send(event).await?;}
                    }
                    e=call.next()=>{
                        let e=e?;
                        ensure!(c.event(&e,true).is_none(),"Unexpected backend failure");
                        if done {
                            ensure!(e["event"]["item"]["type"]!="function_call","Repeated tool after finish");
                            if e["event"]["type"]=="response.completed" {return Ok::<_,anyhow::Error>(());}
                        }
                    }
                }
                while let Some(event) = c.responses.next() {
                    call.send(event).await?;
                }
            }
        };
        let result = timeout(Duration::from_secs(45), test).await;
        call.finish().await;
        result.context("Luna tool test timed out")?
    }

    // No KVM, microphone, speakers, planner API, or HID output in this test.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    #[ignore = "billed GPT-Live session with generated video and silent audio"]
    async fn live_color_change() -> Result<()> {
        let cfg = crate::config::Config::load(std::path::Path::new("config.toml"))
            .map_err(|_| anyhow::anyhow!("Check config.toml"))?;
        ensure!(!cfg.openai_api_key.is_empty(), "No key");
        let (errors, mut failures) = mpsc::unbounded_channel();
        let (tracks, mut incoming) = mpsc::unbounded_channel();
        let mut call = Call::new(errors.clone(), tracks).await?;
        let (tx, rx) = mpsc::unbounded_channel();
        let (notices, mut events) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared::new());
        shared
            .connected
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let screen = shared.clone();
        let test = async {
            call.connect(cfg.openai_api_key.trim()).await?;
            let planner = async {
                ensure!(
                    matches!(events.recv().await, Some(Notice::Ready)),
                    "No ready event"
                );
                let (ready, mut signal) = oneshot::channel();
                let start = Instant::now();
                let mut tick = interval(Duration::from_millis(100));
                *screen.frame.lock().unwrap() = Some(frame(false));
                tx.send(Request::Watch {
                    condition: "The full screen has changed from red to bright green.".into(),
                    ready,
                })?;
                loop {
                    tokio::select! {
                        _=tick.tick()=>{
                            let elapsed=start.elapsed().as_secs();
                            ensure!(elapsed<15,"No wake-up within 15 seconds");
                            *screen.frame.lock().unwrap()=Some(frame(elapsed>=6));
                        }
                        result=&mut signal=>{
                            result?;
                            ensure!(start.elapsed().as_secs()>=6,"Early notification");
                            eprintln!("Visual notification after {:?}",start.elapsed());
                            break
                        }
                    }
                }
                let track = incoming.recv().await.context("Missing remote audio")?;
                let _ = timeout(Duration::from_millis(800), async {
                    while track.poll().await.is_some() {}
                })
                .await;
                tx.send(Request::Speak {
                    id: None,
                    text: "The planner confirmed the screen is green. Report this result now."
                        .into(),
                })?;
                let mut decoder = opus::Decoder::new(48000, opus::Channels::Mono)?;
                let mut samples = [0i16; 5760];
                while let Some(event) = track.poll().await {
                    if let TrackRemoteEvent::OnRtpPacket(pkt) = event {
                        let n = decoder.decode(&pkt.payload, &mut samples, false)?;
                        if samples[..n].iter().any(|s| s.unsigned_abs() > 300) {
                            eprintln!("Received non-silent Opus after planner answer");
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            return Ok(());
                        }
                    }
                }
                bail!("No audio response")
            };
            tokio::select! {
                Some(error)=failures.recv()=>Err(anyhow::anyhow!(error)),
                result=call.serve(shared,false,rx,&notices,errors)=>result,
                result=planner=>result,
            }
        };
        let result = timeout(Duration::from_secs(42), test).await;
        call.finish().await;
        result.context("Synthetic Live test timed out")?
    }
}
