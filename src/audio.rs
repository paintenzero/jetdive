//! Receive-only JetKVM sound. The speaker callback never waits for the network.
use anyhow::{bail, Context, Result};
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, SizedSample,
};
use nanoaudio_g722::G722Decoder;
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, AtomicU8, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};

pub const G722: u8 = 9;
pub const PCMU: u8 = 0;

pub struct Audio {
    pub muted: AtomicBool,
    volume: AtomicU8,
    status: Mutex<Status>,
}

impl Default for Audio {
    fn default() -> Self {
        Self {
            muted: AtomicBool::new(false),
            volume: AtomicU8::new(100),
            status: Mutex::default(),
        }
    }
}

#[derive(Default)]
enum Status {
    #[default]
    Waiting,
    Unavailable,
    UsbDisabled,
    StreamingOff,
    Playing(&'static str, Instant),
    Error(String),
}

impl Audio {
    pub fn volume(&self) -> u8 {
        self.volume.load(Ordering::Relaxed)
    }

    pub fn set_volume(&self, percent: u8) {
        self.volume.store(percent.min(100), Ordering::Relaxed);
    }

    fn gain(&self) -> f32 {
        if self.muted.load(Ordering::Relaxed) {
            0.0
        } else {
            f32::from(self.volume()) / 100.0
        }
    }

    pub fn configuration(&self, event: &serde_json::Value) {
        if event["id"] == "stream-audio" {
            tracing::debug!(
                "JetKVM audio streaming enabled: {:?}",
                event["result"]["enabled"].as_bool()
            );
        }
        let mut status = self.status.lock().unwrap();
        match event["id"].as_str() {
            Some("enable-audio") if !event["error"].is_null() => {
                *status = Status::Error(
                    "JetKVM rejected audio streaming. Check the USB Audio permission.".into(),
                );
            }
            Some("stream-audio")
                if event["result"]["enabled"] == true
                    && matches!(*status, Status::StreamingOff) =>
            {
                *status = Status::Waiting;
            }
            Some("usb-audio") if event["result"]["audio"] == false => *status = Status::UsbDisabled,
            Some("stream-audio")
                if event["result"]["enabled"] == false
                    && !matches!(*status, Status::UsbDisabled) =>
            {
                *status = Status::StreamingOff
            }
            _ => {}
        }
    }

    pub fn can_enable(&self) -> bool {
        matches!(*self.status.lock().unwrap(), Status::StreamingOff)
    }

    pub fn negotiated(&self, sdp: &str) {
        let mut lines = sdp.lines().skip_while(|line| !line.starts_with("m=audio "));
        let active = lines
            .next()
            .is_some_and(|m| m.split_whitespace().nth(1) != Some("0"))
            && !lines
                .take_while(|line| !line.starts_with("m="))
                .any(|line| matches!(line, "a=inactive" | "a=recvonly"));
        *self.status.lock().unwrap() = if active {
            Status::Waiting
        } else {
            Status::Unavailable
        };
    }

    pub fn reset(&self) {
        *self.status.lock().unwrap() = Status::Waiting;
    }

    pub fn status(&self) -> (&'static str, String) {
        match &*self.status.lock().unwrap() {
            Status::Playing(codec, when) if when.elapsed() < Duration::from_secs(2) =>
                ("Audio", format!("JetKVM audio · {codec}. Uncheck to mute locally.")),
            Status::Error(error) => ("Audio error", error.clone()),
            Status::Unavailable => ("No audio track", "Enable USB Audio and audio streaming on JetKVM, then reconnect.".into()),
            Status::UsbDisabled => ("USB Audio off", "Allow USB Audio under USB Devices on JetKVM, then enable streaming and reconnect.".into()),
            Status::StreamingOff => ("Enable audio", "Turn on streaming for connected clients. JetKVM saves this setting. Older devices may need a reconnect.".into()),
            _ => ("Audio waiting", "No audio packets. Check the remote computer's output device and JetKVM streaming settings.".into()),
        }
    }

    pub async fn receive(self: Arc<Self>, track: Arc<dyn TrackRemote>) {
        if let Err(e) = self.play(track).await {
            tracing::warn!("JetKVM audio: {e:#}");
            *self.status.lock().unwrap() = Status::Error(format!("{e:#}"));
        }
    }

    async fn play(self: &Arc<Self>, track: Arc<dyn TrackRemote>) -> Result<()> {
        let mut output = None;
        let mut decoder = G722Decoder::default();
        let mut last = None;
        let mut pcm = Vec::with_capacity(320);
        let mut signal = false;
        while let Some(event) = track.poll().await {
            let packet = match event {
                TrackRemoteEvent::OnRtpPacket(packet) => packet,
                TrackRemoteEvent::OnEnded => break,
                TrackRemoteEvent::OnError => bail!("JetKVM audio track failed"),
                _ => continue,
            };
            let header = &packet.header;
            if packet.payload.is_empty() {
                continue;
            }
            let seq = header.sequence_number;
            if let Some((ssrc, previous)) = last {
                if ssrc != header.ssrc {
                    decoder.reset();
                } else if seq.wrapping_sub(previous) as i16 <= 0 {
                    continue; // Never feed duplicate or late packets to the stateful decoder.
                }
            }
            last = Some((header.ssrc, seq));
            pcm.clear();
            let (codec, rate) = match header.payload_type {
                G722 => {
                    // G.722 uses an 8 kHz RTP clock but produces 16 kHz PCM.
                    pcm.extend(packet.payload.iter().flat_map(|&b| decoder.decode_byte(b)));
                    ("G.722", 16_000)
                }
                PCMU => {
                    pcm.extend(packet.payload.iter().map(|&b| mulaw(b)));
                    ("PCMU", 8_000)
                }
                pt => bail!("Unsupported audio payload {pt}"),
            };
            if !signal && pcm.iter().any(|s| s.unsigned_abs() > 32) {
                tracing::debug!("Received non-silent JetKVM audio");
                signal = true;
            }
            let output = match &mut output {
                Some(output) => output,
                slot @ None => {
                    let stream = Output::open(self.clone())?;
                    tracing::info!("JetKVM audio playing · {codec} · {rate} Hz");
                    slot.insert(stream)
                }
            };
            output.queue.lock().unwrap().push(&pcm, rate);
            let mut status = self.status.lock().unwrap();
            if matches!(*status, Status::Error(_)) {
                return Ok(());
            }
            *status = Status::Playing(codec, Instant::now());
        }
        self.reset();
        Ok(())
    }
}

fn mulaw(byte: u8) -> i16 {
    let code = !byte;
    let magnitude = ((i16::from(code & 15) * 8 + 132) << ((code >> 4) & 7)) - 132;
    if code & 128 == 0 {
        magnitude
    } else {
        -magnitude
    }
}

// Keep about two packets in reserve for jitter, and drop old sound after a
// scheduling stall instead of letting playback drift behind the video.
pub(crate) struct Queue {
    samples: VecDeque<f32>,
    output_rate: u32,
    phase: u32,
    previous: f32,
    primed: bool,
}

impl Queue {
    pub(crate) fn new(output_rate: u32) -> Self {
        Self {
            samples: VecDeque::with_capacity(output_rate as usize / 5),
            output_rate,
            phase: 0,
            previous: 0.0,
            primed: false,
        }
    }

    pub(crate) fn push(&mut self, pcm: &[i16], rate: u32) {
        for &sample in pcm {
            let next = f32::from(sample) / 32768.0;
            while self.phase < self.output_rate {
                let t = self.phase as f32 / self.output_rate as f32;
                if self.samples.len() >= self.output_rate as usize / 5 {
                    self.samples.pop_front();
                }
                self.samples
                    .push_back(self.previous + t * (next - self.previous));
                self.phase += rate;
            }
            self.phase -= self.output_rate;
            self.previous = next;
        }
    }

    pub(crate) fn render<T: SizedSample + FromSample<f32>>(
        &mut self,
        data: &mut [T],
        channels: usize,
        gain: f32,
    ) {
        if !self.primed && self.samples.len() < self.output_rate as usize / 25 {
            data.fill(T::EQUILIBRIUM);
            return;
        }
        self.primed = true;
        for frame in data.chunks_mut(channels) {
            let value = self.samples.pop_front().unwrap_or_else(|| {
                self.primed = false;
                0.0
            });
            frame.fill(T::from_sample(value * gain));
        }
    }
}

pub(crate) struct Output {
    _stream: cpal::Stream,
    pub(crate) queue: Arc<Mutex<Queue>>,
}

impl Output {
    pub(crate) fn open(audio: Arc<Audio>) -> Result<Self> {
        let device = cpal::default_host()
            .default_output_device()
            .context("No default speaker")?;
        let config = device.default_output_config()?;
        let queue = Arc::new(Mutex::new(Queue::new(config.sample_rate().0)));
        let build = match config.sample_format() {
            cpal::SampleFormat::F32 => stream::<f32>,
            cpal::SampleFormat::I16 => stream::<i16>,
            cpal::SampleFormat::U16 => stream::<u16>,
            cpal::SampleFormat::I32 => stream::<i32>,
            other => bail!("Unsupported speaker format {other}"),
        };
        let stream = build(&device, &config.config(), queue.clone(), audio)?;
        stream.play()?;
        Ok(Self {
            _stream: stream,
            queue,
        })
    }
}

fn stream<T: SizedSample + FromSample<f32>>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    queue: Arc<Mutex<Queue>>,
    audio: Arc<Audio>,
) -> Result<cpal::Stream> {
    let channels = usize::from(config.channels);
    let status = audio.clone();
    Ok(device.build_output_stream(
        config,
        move |data: &mut [T], _| {
            if let Ok(mut queue) = queue.try_lock() {
                queue.render(data, channels, audio.gain());
            } else {
                data.fill(T::EQUILIBRIUM);
            }
        },
        move |e| *status.status.lock().unwrap() = Status::Error(e.to_string()),
        None,
    )?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn streaming_can_be_enabled_only_when_usb_audio_is_available() {
        let audio = Audio::default();
        let off = serde_json::json!({"id":"stream-audio","result":{"enabled":false}});
        let on = serde_json::json!({"id":"stream-audio","result":{"enabled":true}});
        let denied = serde_json::json!({"id":"usb-audio","result":{"audio":false}});
        audio.configuration(&off);
        assert!(audio.can_enable());
        audio.configuration(&on);
        assert!(!audio.can_enable());
        audio.configuration(&denied);
        audio.configuration(&off);
        assert!(!audio.can_enable());
        assert_eq!(audio.status().0, "USB Audio off");
    }

    #[test]
    fn distinguishes_a_disabled_track_from_a_quiet_host() {
        let audio = Audio::default();
        for answer in [
            "m=video 9 RTP 102",
            "m=audio 0 RTP 9",
            "m=audio 9 RTP 9\r\na=inactive\r\n",
        ] {
            audio.negotiated(answer);
            assert_eq!(audio.status().0, "No audio track");
        }
        audio.negotiated("m=audio 9 RTP 9\r\na=sendonly\r\nm=video 9 RTP 102\r\na=inactive");
        assert_eq!(audio.status().0, "Audio waiting");
    }

    #[test]
    fn decode_and_resample_for_stereo_speakers() {
        assert_eq!([0, 127, 128, 255].map(mulaw), [-32124, 0, 32124, 0]);
        let mut decoder = G722Decoder::default();
        let pcm: Vec<i16> = [0x55; 320]
            .into_iter()
            .flat_map(|b| decoder.decode_byte(b))
            .collect();
        assert_eq!(pcm.len(), 640);
        for rate in [44_100, 48_000] {
            let mut queue = Queue::new(rate);
            queue.push(&pcm, 16_000);
            assert_eq!(queue.samples.len(), rate as usize / 25);
            let mut stereo = vec![0.0_f32; queue.samples.len() * 2];
            queue.render(&mut stereo, 2, 1.0);
            assert!(stereo.iter().any(|&v| v != 0.0));
            assert!(stereo.chunks_exact(2).all(|pair| pair[0] == pair[1]));
        }
    }

    #[test]
    fn volume_scales_queued_audio_and_survives_mute_and_reconnect() {
        let audio = Audio::default();
        let mut queue = Queue::new(8_000);
        queue.push(&[16384; 320], 8_000);
        let mut stereo = [0.0_f32; 4];
        queue.render(&mut stereo, 2, audio.gain());
        assert_eq!(stereo[2..], [0.5; 2]);
        audio.set_volume(25);
        queue.render(&mut stereo, 2, audio.gain());
        assert_eq!(stereo, [0.125; 4]);
        audio.muted.store(true, Ordering::Relaxed);
        queue.render(&mut stereo, 2, audio.gain());
        assert_eq!(stereo, [0.0; 4]);
        audio.reset();
        audio.muted.store(false, Ordering::Relaxed);
        assert_eq!(audio.gain(), 0.25);
        audio.set_volume(0);
        assert_eq!(audio.gain(), 0.0);
        audio.set_volume(255);
        assert_eq!(audio.gain(), 1.0);
    }

    #[test]
    fn bounded_buffer_rebuffers_after_starvation_and_drains_while_muted() {
        let mut q = Queue::new(48_000);
        let mut data = [1.0_f32; 960];
        q.push(&[1000; 160], 8000);
        q.render(&mut data, 1, 1.0);
        assert!(data.iter().all(|&v| v == 0.0));
        q.push(&[1000; 160], 8000);
        q.render(&mut data, 1, 0.0);
        assert_eq!(q.samples.len(), 960);
        assert!(data.iter().all(|&v| v == 0.0));
        q.render(&mut data, 1, 1.0);
        assert!(data.iter().all(|&v| v > 0.0));
        q.render(&mut data, 1, 1.0);
        assert!(!q.primed);
        assert!(data.iter().all(|&v| v == 0.0));
        q.push(&[100; 8000], 8000);
        assert_eq!(q.samples.len(), 9600);
    }

    #[test]
    #[ignore = "opens the default speaker with muted output"]
    fn local_output() -> Result<()> {
        let audio = Arc::new(Audio::default());
        audio.muted.store(true, Ordering::Relaxed);
        let output = Output::open(audio)?;
        output.queue.lock().unwrap().push(&[1000; 1600], 16_000);
        for _ in 0..50 {
            std::thread::sleep(Duration::from_millis(40));
            if output.queue.lock().unwrap().samples.is_empty() {
                return Ok(());
            }
        }
        bail!("Speaker callback did not consume samples")
    }
}
