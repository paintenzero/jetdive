use crate::{
    audio::{Audio, Output, Queue},
    jetkvm::VideoFrame,
};
use anyhow::{bail, ensure, Context, Result};
use cpal::{
    traits::{DeviceTrait, HostTrait, StreamTrait},
    FromSample, SizedSample,
};
use openh264::{
    encoder::{Encoder, EncoderConfig, FrameRate, IntraFramePeriod, RateControlMode},
    formats::{RgbaSliceU8, YUVBuffer},
    OpenH264API,
};
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;
use webrtc::media_stream::track_remote::{TrackRemote, TrackRemoteEvent};

const RATE: u32 = 48_000;
pub const FRAME_MS: u64 = 20;

pub struct Mic {
    _input: Option<cpal::Stream>,
    samples: Arc<Mutex<Queue>>,
    encoder: opus::Encoder,
}

impl Mic {
    pub fn open(enabled: bool, errors: mpsc::UnboundedSender<String>) -> Result<Self> {
        let samples = Arc::new(Mutex::new(Queue::new(RATE)));
        let input = if enabled {
            let device = cpal::default_host()
                .default_input_device()
                .context("No default microphone")?;
            let config = device.default_input_config()?;
            let build = match config.sample_format() {
                cpal::SampleFormat::F32 => capture::<f32>,
                cpal::SampleFormat::I16 => capture::<i16>,
                cpal::SampleFormat::I32 => capture::<i32>,
                cpal::SampleFormat::U16 => capture::<u16>,
                format => bail!("Unsupported microphone format {format}"),
            };
            let stream = build(&device, &config.config(), samples.clone(), errors)?;
            stream.play()?;
            Some(stream)
        } else {
            None
        };
        Ok(Self {
            _input: input,
            samples,
            encoder: opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::Voip)?,
        })
    }

    pub fn packet(&mut self) -> Result<Vec<u8>> {
        // Live's session clock needs continuous audio, including silence in watch-only mode.
        let mut frame = [0f32; 960];
        self.samples.lock().unwrap().render(&mut frame, 1, 1.0);
        Ok(self.encoder.encode_vec_float(&frame, 4000)?)
    }
}

fn capture<T: SizedSample>(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    samples: Arc<Mutex<Queue>>,
    errors: mpsc::UnboundedSender<String>,
) -> Result<cpal::Stream>
where
    i16: FromSample<T>,
{
    let channels = config.channels as usize;
    let rate = config.sample_rate.0;
    Ok(device.build_input_stream(
        config,
        move |data: &[T], _| {
            if let Ok(mut queue) = samples.try_lock() {
                for frame in data.chunks_exact(channels) {
                    queue.push(&[cpal::Sample::from_sample(frame[0])], rate);
                }
            }
        },
        move |e| {
            let _ = errors.send(e.to_string());
        },
        None,
    )?)
}

pub async fn play(track: Arc<dyn TrackRemote>) -> Result<()> {
    let mut decoder = opus::Decoder::new(RATE, opus::Channels::Mono)?;
    let mut output = None;
    let mut samples = [0i16; 5760];
    let mut last = None;
    while let Some(event) = track.poll().await {
        match event {
            TrackRemoteEvent::OnRtpPacket(packet) if !packet.payload.is_empty() => {
                let seq = packet.header.sequence_number;
                if last.is_some_and(|prev| seq.wrapping_sub(prev) as i16 <= 0) {
                    continue;
                }
                last = Some(seq);
                let count = decoder.decode(&packet.payload, &mut samples, false)?;
                let speaker = match &mut output {
                    Some(s) => s,
                    slot => slot.insert(Output::open(Arc::new(Audio::default()))?),
                };
                speaker.queue.lock().unwrap().push(&samples[..count], RATE);
            }
            TrackRemoteEvent::OnEnded | TrackRemoteEvent::OnError => break,
            _ => {}
        }
    }
    bail!("Live speaker track ended")
}

pub const VIDEO_MS: u64 = 250;

pub fn video_encoder() -> Result<Encoder> {
    let config = EncoderConfig::new()
        .rate_control_mode(RateControlMode::Off)
        .max_frame_rate(FrameRate::from_hz(1000.0 / VIDEO_MS as f32))
        .intra_frame_period(IntraFramePeriod::from_num_frames(8))
        .skip_frames(false);
    Ok(Encoder::with_api_config(
        OpenH264API::from_source(),
        config,
    )?)
}

pub fn video_packet(encoder: &mut Encoder, frame: &VideoFrame) -> Result<Vec<u8>> {
    let (w, h) = (frame.width as u32, frame.height as u32);
    ensure!(w >= 2 && h >= 2, "Invalid JetKVM frame size");
    let scale = (960.0 / w as f32).min(720.0 / h as f32).min(1.0);
    let even = |n: u32| ((n as f32 * scale) as u32 & !1).max(2);
    let (width, height) = (even(w), even(h));
    let src = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(w, h, frame.rgba.as_slice())
        .context("Invalid video frame")?;
    let pixels = image::imageops::resize(&src, width, height, image::imageops::FilterType::Nearest);
    let rgba = RgbaSliceU8::new(&pixels, (width as usize, height as usize));
    Ok(encoder
        .encode(&YUVBuffer::from_rgba8_source(rgba))?
        .to_vec())
}
