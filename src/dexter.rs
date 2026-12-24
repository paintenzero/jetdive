//! Dexter-1 v106 (Steelman-Labs/dexter, src/interfaces/vla_{protocol,client}).
use crate::jetkvm::{InputEvent, Shared, VideoFrame};
use crate::mouse::{Command, Focus, Kind, Region};
use anyhow::{bail, ensure, Context, Result};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{
    collections::VecDeque,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::{connect_async, tungstenite::Message, MaybeTlsStream, WebSocketStream};

type Socket = WebSocketStream<MaybeTlsStream<tokio::net::TcpStream>>;
type Row = [f64; 5];
pub type Position = (u16, u16);
const VERSION: u64 = 106;

#[derive(Clone)]
pub struct Server {
    url: String,
    key: String,
}
impl From<&crate::config::Config> for Server {
    fn from(cfg: &crate::config::Config) -> Self {
        Self {
            url: cfg.dexter_url.clone(),
            key: cfg.dexter_api_key.clone(),
        }
    }
}
impl Server {
    async fn connect(&self) -> Result<Socket> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut req = self.url.as_str().into_client_request()?;
        if !self.key.is_empty() {
            let mut auth = tokio_tungstenite::tungstenite::http::HeaderValue::from_str(&format!(
                "Bearer {}",
                self.key
            ))?;
            auth.set_sensitive(true);
            req.headers_mut().insert("Authorization", auth);
        }
        let (ws, _) = tokio::time::timeout(Duration::from_secs(6), connect_async(req))
            .await
            .context("Dexter connect timeout")??;
        Ok(ws)
    }
}

// Stop and input dispatch share this lock. Once stop returns, even a late
// prediction from an old socket cannot enqueue input after manual control.
pub(crate) struct Output {
    key_down: bool,
    tx: mpsc::UnboundedSender<InputEvent>,
    position: Position,
    buttons: u8,
    stopped: bool,
    cancelled: Arc<AtomicBool>,
    pub live: Option<crate::live::Bridge>,
}
impl Output {
    fn new(tx: mpsc::UnboundedSender<InputEvent>, position: Position) -> Self {
        Self {
            tx,
            position,
            buttons: 0,
            key_down: false,
            stopped: false,
            cancelled: Default::default(),
            live: None,
        }
    }
    fn send(&self, report: InputEvent) -> Result<()> {
        ensure!(
            !self.stopped && !self.cancelled.load(Ordering::Acquire),
            "Interrupted"
        );
        self.queue(report)
    }
    fn queue(&self, report: InputEvent) -> Result<()> {
        self.tx.send(InputEvent::Agent {
            cancelled: self.cancelled.clone(),
            report: Box::new(report),
        })?;
        Ok(())
    }
    fn interrupt(&mut self) {
        self.cancelled.store(true, Ordering::Release);
        if self.key_down {
            let _ = self.queue(InputEvent::Keyboard {
                modifier: 0,
                keys: vec![],
            });
            self.key_down = false;
        }
        self.release_mouse();
    }
    pub fn resume(&mut self) -> Result<()> {
        ensure!(!self.stopped, "Stopped");
        self.cancelled = Default::default();
        Ok(())
    }
    pub fn key(&mut self, modifier: u8, code: u8) -> Result<()> {
        ensure!(!self.stopped, "Stopped");
        let keys = if code == 0 { Vec::new() } else { vec![code] };
        self.send(InputEvent::Keyboard { modifier, keys })?;
        self.key_down = modifier != 0 || code != 0;
        Ok(())
    }
    fn stop(&mut self) -> Position {
        if !self.stopped {
            self.interrupt();
            self.stopped = true;
        }
        self.position
    }
    pub fn release_mouse(&mut self) {
        if self.buttons != 0 {
            let (x, y) = self.position;
            let _ = self.queue(InputEvent::AbsMouse { x, y, buttons: 0 });
            self.buttons = 0;
        }
    }
}

pub struct Job {
    pub started: Instant,
    pub logs: mpsc::UnboundedReceiver<crate::history::Entry>,
    pub lesson: oneshot::Receiver<String>,
    pub usage: mpsc::UnboundedReceiver<crate::usage::Call>,
    updates: mpsc::UnboundedSender<String>,
    cancel: Option<oneshot::Sender<()>>,
    output: Arc<Mutex<Output>>,
}
impl Job {
    pub fn start(
        mut task: crate::agent::Task,
        shared: Arc<Shared>,
        tx: mpsc::UnboundedSender<InputEvent>,
        position: Position,
        ctx: eframe::egui::Context,
    ) -> Result<Self> {
        let started = Instant::now();
        let (cancel, cancelled) = oneshot::channel();
        let (save, lesson) = oneshot::channel();
        let (updates, mut inbox) = mpsc::unbounded_channel();
        let (log_tx, logs) = mpsc::unbounded_channel();
        let (meter, usage) = mpsc::unbounded_channel();
        let mut output = Output::new(tx, position);
        output.live = task.live.take();
        let output = Arc::new(Mutex::new(output));
        let sink = output.clone();
        std::thread::Builder::new()
            .name("agent".into())
            .spawn(move || {
                let log = |line| {
                    let _ = log_tx.send((time::OffsetDateTime::now_utc(), line));
                    ctx.request_repaint();
                };
                let result = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .map_err(anyhow::Error::from)
                    .and_then(|rt| {
                        rt.block_on(async {
                            tokio::select! {
                                biased;
                                _ = cancelled => Ok("Stopped".to_owned()),
                                answer = task.run(&shared, &sink, &log, save, meter, &mut inbox) => answer,
                            }
                        })
                    });
                let mut out = sink.lock().unwrap();
                inbox.close();
                if !out.stopped {
                    if out.key_down {
                        let _ = out.key(0, 0);
                    }
                    out.release_mouse();
                    out.stopped = true;
                    if let Some(live) = out.live.as_ref() {
                        live.reply(result.as_deref().unwrap_or("The planner failed. See the app for details."));
                    }
                }
                drop(out);
                let status = result.unwrap_or_else(|e| format!("Error: {e:#}"));
                log(format!(
                    "{status} · {:.2} s total",
                    started.elapsed().as_secs_f32()
                ));
            })?;
        Ok(Self {
            started,
            logs,
            usage,
            lesson,
            output,
            updates,
            cancel: Some(cancel),
        })
    }
    pub fn voice_task(&self) -> bool {
        self.output
            .lock()
            .unwrap()
            .live
            .as_ref()
            .is_some_and(|b| b.delegation.is_some())
    }
    pub fn attach(&self, live: crate::live::Bridge) {
        self.output.lock().unwrap().live = Some(live);
    }

    pub fn update(&self, live: Option<crate::live::Bridge>, prompt: String) -> Result<()> {
        // Close the input gate synchronously, including queued reports. The
        // worker opens a new gate only after dropping the previous future.
        let mut out = self.output.lock().unwrap();
        ensure!(
            !out.stopped && !self.updates.is_closed(),
            "Planner finished"
        );
        out.interrupt();
        if let Some(b) = &out.live {
            b.end_task();
        }
        out.live = live;
        self.updates.send(prompt)?;
        Ok(())
    }

    pub fn stop(&mut self) -> Position {
        let mut out = self.output.lock().unwrap();
        if let Some(b) = &out.live {
            b.end_task();
        }
        let position = out.stop();
        self.cancel.take();
        position
    }
}
impl Drop for Job {
    fn drop(&mut self) {
        self.stop();
    }
}

async fn send(ws: &mut Socket, msg: &impl Serialize) -> Result<()> {
    ws.send(Message::Binary(rmp_serde::to_vec_named(msg)?.into()))
        .await?;
    Ok(())
}
async fn receive(ws: &mut Socket) -> Result<Value> {
    loop {
        match ws.next().await.context("Dexter disconnected")?? {
            Message::Binary(data) => return Ok(rmp_serde::from_slice(&data)?),
            Message::Ping(_) | Message::Pong(_) => continue,
            other => bail!("Unexpected Dexter message: {other}"),
        }
    }
}
async fn expect(ws: &mut Socket, kind: &str) -> Result<Value> {
    let msg = receive(ws).await?;
    ensure!(msg["type"] == kind, "Expected {kind}, got {msg}");
    Ok(msg)
}

#[derive(Deserialize)]
struct Play {
    button_threshold: f64,
    cursor_deadzone: f64,
    scroll_threshold: f64,
    scroll_gain: f64,
}
#[derive(Deserialize)]
struct Actions {
    rows: Vec<Row>,
    first_frame_id: u64,
    read_frame_id: u64,
    inference_ms: f64,
    step_status: String,
}
#[derive(Serialize)]
struct Observation<'a> {
    r#type: &'static str,
    session_id: &'a str,
    #[serde(with = "serde_bytes")]
    frame: &'a [u8],
    state: Row,
    frame_id: u64,
    t: f64,
    request: bool,
}
#[derive(Serialize)]
struct Warmup<'a> {
    r#type: &'static str,
    #[serde(with = "serde_bytes")]
    frame: &'a [u8],
}
pub fn latest(shared: &Shared) -> Result<Arc<VideoFrame>> {
    ensure!(
        shared.connected.load(Ordering::Relaxed),
        "JetKVM disconnected"
    );
    let frame = shared.frame.lock().unwrap().clone().context("No video")?;
    ensure!(
        frame.decoded_at.elapsed() < Duration::from_secs(2),
        "JetKVM video stalled"
    );
    Ok(frame)
}
pub fn jpeg(frame: &VideoFrame) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    jpeg_encoder::Encoder::new(&mut bytes, 85).encode(
        &frame.rgba,
        frame.width.try_into()?,
        frame.height.try_into()?,
        jpeg_encoder::ColorType::Rgba,
    )?;
    Ok(bytes)
}

fn preview_jpeg(frame: &VideoFrame, focus: Option<Focus>) -> Result<Vec<u8>> {
    let Some(area) = focus else {
        return jpeg(frame);
    };
    let (left, top, span) = area.crop();
    let (w, h) = (frame.width as u32, frame.height as u32);
    let src = image::ImageBuffer::<image::Rgba<u8>, _>::from_raw(w, h, frame.rgba.as_slice())
        .context("Invalid frame")?;
    let crop = image::imageops::crop_imm(
        &src,
        w * left as u32 / 1000,
        h * top as u32 / 1000,
        (w * span as u32 / 1000).max(1),
        (h * span as u32 / 1000).max(1),
    );
    let zoom = image::imageops::resize(&*crop, w, h, image::imageops::FilterType::Nearest);
    jpeg(&VideoFrame {
        width: frame.width,
        height: frame.height,
        rgba: zoom.into_raw(),
        decoded_at: frame.decoded_at,
    })
}

/// One Dexter instruction describes one gesture. A model chunk can contain
/// more clicks, even after the UI has already reacted to the first one.
struct Gesture {
    max_releases: u8,
    releases: u8,
    inside_start: bool,
    last_press: Option<Position>,
    last_release: Option<Position>,
}
impl Gesture {
    fn new(instruction: &str) -> Self {
        let text = instruction.to_ascii_lowercase();
        Self {
            max_releases: if text.starts_with("double-click") {
                2
            } else {
                1
            },
            releases: 0,
            inside_start: text.contains("start menu")
                && !text.contains("taskbar")
                && (text.contains("pinned")
                    || text.contains("in the start menu")
                    || text.contains("from the start menu")),
            last_press: None,
            last_release: None,
        }
    }
    fn done(&self) -> bool {
        self.releases >= self.max_releases
    }

    fn check(&self, before: u8, buttons: u8, y: u16) -> Result<()> {
        ensure!(!self.done(), "Gesture already released");
        // A Start menu item isn't on the bottom taskbar. Reject the press
        // before it can dismiss the menu; never guess a replacement point.
        let in_bottom_strip = u32::from(y) * 100 > 96 * 32767;
        ensure!(!(self.inside_start && before == 0 && buttons != 0 && in_bottom_strip),
            "Rejected bottom-edge click ({:.1}% down) for a Start menu item. Use keyboard search instead", y as f64 * 100. / 32767.);
        Ok(())
    }
    fn record(&mut self, before: u8, buttons: u8, position: Position) {
        if before == 0 && buttons != 0 {
            self.last_press = Some(position);
            self.last_release = None;
        }
        if before != 0 && buttons == 0 {
            self.releases += 1;
            self.last_release = Some(position);
        }
    }
    fn report(&self, kind: Kind, size: (usize, usize)) -> String {
        if let Some((x, y)) = self.last_press {
            let px = x as usize * size.0 / 32768;
            let py = y as usize * size.1 / 32768;
            if kind == Kind::Drag {
                let Some(end) = self.last_release else {
                    return format!("Dexter: drag interrupted after press ({px}, {py}). Check the screen before retrying.");
                };
                let dx = end.0 as usize * size.0 / 32768;
                let dy = end.1 as usize * size.1 / 32768;
                let hint = if distance((x, y), end, size) < drag_minimum(size) {
                    "Released near the source. This may have selected the item like a click. Check for click-to-place."
                } else {
                    "Wait for any animation and verify the drop."
                };
                return format!(
                    "Dexter: drag press ({px}, {py}), release ({dx}, {dy}) on {}×{}. {hint}",
                    size.0, size.1
                );
            }
            format!(
                "Dexter: {} release(s); last press ({px}, {py}) on {}×{}. Verify the result",
                self.releases, size.0, size.1
            )
        } else if kind == Kind::Drag {
            "Dexter: no button press, no drag. Identify the source by color and screen position before retrying.".into()
        } else {
            "Dexter: ended without a button press".into()
        }
    }
}

// Distances are in remote pixels, not in 0..32767 HID units. Compare to
// the last emitted point so a sequence of deliberate small moves accumulates.
fn distance(a: Position, b: Position, size: (usize, usize)) -> f64 {
    let dx = a.0.abs_diff(b.0) as f64 * size.0 as f64;
    let dy = a.1.abs_diff(b.1) as f64 * size.1 as f64;
    dx.hypot(dy) / 32767.
}

fn drag_minimum(size: (usize, usize)) -> f64 {
    (size.0.min(size.1) as f64 * 0.01).max(8.)
}

fn hid(n: f64) -> u16 {
    (n * 32767.).round().clamp(1., 32767.) as u16
}

struct Mouse {
    size: (usize, usize),
    held: Option<(f64, f64)>,
    scroll: f64,
    gesture: Gesture,
    region: Option<Region>,
    anchor: Option<Position>,
    advanced: bool,
    idle_batches: usize,
    batches: usize,
    scrolled: bool,
}
impl Mouse {
    fn new(instruction: &str, size: (usize, usize)) -> Self {
        Self {
            size,
            held: None,
            scroll: 0.,
            gesture: Gesture::new(instruction),
            region: None,
            anchor: None,
            advanced: false,
            idle_batches: 0,
            batches: 0,
            scrolled: false,
        }
    }

    // Count complete predictions, not duplicate rows inside one prediction
    // or ticks waiting for the server. Never infer a click from a stable hover.
    fn end_batch(&mut self) -> bool {
        self.batches += 1;
        if std::mem::take(&mut self.advanced) {
            self.idle_batches = 0;
        } else {
            self.idle_batches += 1;
        }
        self.idle_batches >= 4
            || (self.batches >= 12 && self.gesture.last_press.is_none() && !self.scrolled)
    }

    // Dexter supplies the path and press timing. Constrain the prediction
    // to the tool's button, with no incidental clicks on hover or wheel moves.
    fn play_row(
        &mut self,
        kind: Kind,
        [x, y, left, right, _]: Row,
        play: &Play,
        out: &mut Output,
    ) -> Result<(f64, Option<String>)> {
        let press = left.max(right);
        let (left, right) = match kind {
            Kind::Hover => (0., 0.),
            Kind::RightClick => (0., press),
            Kind::LeftClick | Kind::DoubleClick => (press, 0.),
            Kind::Drag => bail!("Drag requires two located endpoints"),
        };
        self.apply([x, y, left, right, 0.], play, out)
    }

    fn apply(
        &mut self,
        [x, y, left, right, wheel]: Row,
        play: &Play,
        out: &mut Output,
    ) -> Result<(f64, Option<String>)> {
        ensure!(!out.stopped, "Stopped");
        let buttons =
            u8::from(left > play.button_threshold) | (u8::from(right > play.button_threshold) << 1);
        let scroll = if wheel.abs() >= play.scroll_threshold {
            wheel
        } else {
            0.0
        };
        self.scroll += scroll * play.scroll_gain;
        let ticks = self.scroll.trunc().clamp(-5., 5.) as i16;
        self.scroll = self.scroll.fract();
        let (x, y) = self
            .held
            .filter(|(a, b)| (x - a).hypot(y - b) < play.cursor_deadzone)
            .unwrap_or((x, y));
        self.held = Some((x, y));
        // A release lands at the last commanded point, not the next move.
        let (x, y) = if out.buttons & !buttons != 0 {
            out.position
        } else {
            (hid(x), hid(y))
        };
        let transition = buttons != out.buttons;
        let moved = (x, y) != out.position
            && (buttons != 0 || distance(out.position, (x, y), self.size) >= 1.5);
        // Do not suppress button edges, precise drags, or wheel ticks. Keep
        // reporting the actual (filtered) pointer state to the model.
        if !transition && !moved && ticks == 0 {
            return Ok((scroll, None));
        }
        let (x, y) = if transition || moved {
            (x, y)
        } else {
            out.position
        };
        if let Some(region) = self.region {
            if out.buttons == 0 && buttons != 0 {
                ensure!(region.contains(x,y),"No click sent: predicted point ({:.0}%, {:.0}%) is outside the requested {} region. Select a distinct visible landmark.",x as f64*100./32767.,y as f64*100./32767.,region.label());
            }
        }
        self.gesture.check(out.buttons, buttons, y)?;
        if transition || moved {
            out.send(InputEvent::AbsMouse { x, y, buttons })?;
        }
        if transition
            || ticks != 0
            || self
                .anchor
                .is_none_or(|p| distance(p, (x, y), self.size) >= 4.)
        {
            self.anchor = Some((x, y));
            self.advanced = true;
        }
        self.gesture.record(out.buttons, buttons, (x, y));
        let px = x as usize * self.size.0 / 32768;
        let py = y as usize * self.size.1 / 32768;
        let mut action = format!("Pointer ({px}, {py}) px");
        for (bit, name) in [(1, "left"), (2, "right")] {
            if (out.buttons ^ buttons) & bit != 0 {
                action += &format!(
                    " · {name} {}",
                    if buttons & bit != 0 { "down" } else { "up" }
                );
            }
        }
        out.position = (x, y);
        out.buttons = buttons;
        if ticks != 0 {
            out.send(InputEvent::Wheel { x: 0, y: ticks })?;
            self.scrolled = true;
            action += &format!(" · wheel {ticks:+}");
        }
        Ok((scroll, Some(action)))
    }
}

pub enum Request<'a> {
    Gesture(&'a Command),
    Locate(&'a Command),
    Scroll { target: &'a str, ticks: i16 },
}

// Probe predictions are virtual. Never move the real pointer (which can
// change a hover-sensitive layout), click, or infer a press from a hover.
fn locate_row([x, y, left, right, _]: Row, threshold: f64) -> Result<(Position, bool)> {
    ensure!(
        [x, y, left, right].iter().all(|v| v.is_finite())
            && (0.0..=1.0).contains(&x)
            && (0.0..=1.0).contains(&y),
        "Invalid drag prediction"
    );
    Ok(((hid(x), hid(y)), left.max(right) > threshold))
}

fn drag_path(from: Position, to: Position, size: (usize, usize)) -> Result<Vec<Position>> {
    let length = distance(from, to, size);
    ensure!(length >= drag_minimum(size),
        "No drag sent: endpoints only {length:.1} px apart. Choose distinct source and destination landmarks");
    let steps = (length / 24.).ceil().clamp(12., 36.) as usize;
    Ok((1..=steps)
        .map(|i| {
            let lerp = |a: u16, b: u16| {
                ((a as usize * (steps - i) + b as usize * i + steps / 2) / steps) as u16
            };
            (lerp(from.0, to.0), lerp(from.1, to.1))
        })
        .collect())
}

async fn send_positioned(
    from: Position,
    destination: Option<Position>,
    size: (usize, usize),
    shared: &Shared,
    sink: &Mutex<Output>,
    log: &impl Fn(String),
) -> Result<Outcome> {
    let (kind, path) = match destination {
        Some(to) => (Kind::Drag, drag_path(from, to, size)?),
        None => (Kind::LeftClick, Vec::new()),
    };
    let to = destination.unwrap_or(from);
    let mut gesture = Gesture::new("Positioned gesture");
    let mut emit = |(x, y): Position, buttons: u8| -> Result<()> {
        let frame = latest(shared)?;
        ensure!(
            (frame.width, frame.height) == size,
            "Display changed during gesture"
        );
        let mut out = sink.lock().unwrap();
        ensure!(!out.stopped, "Stopped");
        ensure!(
            out.buttons == u8::from(gesture.last_press.is_some()),
            "Pointer state changed during gesture"
        );
        out.send(InputEvent::AbsMouse { x, y, buttons })?;
        gesture.record(out.buttons, buttons, (x, y));
        if out.buttons != buttons {
            log(format!(
                "Pointer ({}, {}) px · left {}",
                x as usize * size.0 / 32768,
                y as usize * size.1 / 32768,
                if buttons == 1 { "down" } else { "up" }
            ));
        }
        out.position = (x, y);
        out.buttons = buttons;
        Ok(())
    };
    // Let the remote OS observe positioning, press, movement and release
    // on distinct frames. The caller also releases on timeout/cancellation.
    let result = async {
        emit(from, 0)?;
        tokio::time::sleep(Duration::from_millis(85)).await;
        emit(from, 1)?;
        tokio::time::sleep(Duration::from_millis(100)).await;
        for point in path {
            emit(point, 1)?;
            tokio::time::sleep(Duration::from_millis(17)).await;
        }
        if destination.is_some() {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        emit(to, 0)
    }
    .await;
    if let Err(e) = result {
        sink.lock().unwrap().release_mouse();
        return Err(e.context("Gesture interrupted; check current screen"));
    }
    ensure!(
        gesture.last_press == Some(from) && gesture.last_release == Some(to),
        "Gesture missed its planned endpoints"
    );
    Ok(Outcome {
        report: gesture
            .report(kind, size)
            .replacen("Dexter:", "Input sent:", 1),
        stalled: false,
        point: Some(from),
    })
}

// Wheel direction follows USB HID: positive is up. Keep ticks separate so
// the target app can observe them and cancellation can interrupt a burst.
async fn send_wheel(
    ticks: i16,
    size: (usize, usize),
    shared: &Shared,
    sink: &Mutex<Output>,
) -> Result<String> {
    ensure!(
        (1..=8).contains(&ticks.unsigned_abs()),
        "Invalid scroll amount"
    );
    let (x, y) = {
        let out = sink.lock().unwrap();
        ensure!(!out.stopped && out.buttons == 0, "Pointer not available");
        let (x, y) = out.position;
        // Reassert the absolute position even when the previous HID position
        // was only an estimate or a duplicate suppressed by the jitter filter.
        out.send(InputEvent::AbsMouse { x, y, buttons: 0 })?;
        (x, y)
    };
    for i in 0..ticks.unsigned_abs() {
        tokio::time::sleep(Duration::from_millis(if i == 0 { 150 } else { 75 })).await;
        let frame = latest(shared)?;
        ensure!(
            (frame.width, frame.height) == size,
            "Display changed during scroll"
        );
        let out = sink.lock().unwrap();
        ensure!(
            !out.stopped && out.buttons == 0 && out.position == (x, y),
            "Scroll cancelled"
        );
        out.send(InputEvent::Wheel {
            x: 0,
            y: ticks.signum(),
        })?;
    }
    Ok(format!(
        "Wheel {} · {} ticks at ({}, {}) px · no click",
        if ticks < 0 { "down" } else { "up" },
        ticks.unsigned_abs(),
        x as usize * size.0 / 32768,
        y as usize * size.1 / 32768
    ))
}

pub struct Outcome {
    pub report: String,
    pub stalled: bool,
    point: Option<Position>,
}

#[derive(Default)]
pub struct Pointer {
    connection: Option<(Socket, Value, (usize, usize))>,
    unavailable: bool,
}
impl Pointer {
    pub fn unavailable(&self) -> bool {
        self.unavailable
    }

    fn connection_failed(&mut self, error: &anyhow::Error) {
        // Authentication, protocol and prediction errors never enable direct clicks.
        self.unavailable = error.is::<tokio::time::error::Elapsed>()
            || matches!(
                error.downcast_ref::<tokio_tungstenite::tungstenite::Error>(),
                Some(tokio_tungstenite::tungstenite::Error::Io(_))
            );
    }

    pub async fn run(
        &mut self,
        server: &Server,
        request: Request<'_>,
        shared: &Shared,
        sink: &Mutex<Output>,
        log: &impl Fn(String),
    ) -> Result<Outcome> {
        if let Request::Gesture(command) = &request {
            if command.click_center {
                ensure!(
                    self.unavailable,
                    "Center click unavailable while Dexter is enabled"
                );
                command.validate()?;
                let point = command.click_point()?;
                let frame = latest(shared)?;
                Gesture::new(&command.instruction()).check(0, 1, point.1)?;
                return send_positioned(
                    point,
                    None,
                    (frame.width, frame.height),
                    shared,
                    sink,
                    log,
                )
                .await;
            }
            if command.drag_centers {
                command.validate()?;
                let [from, to] = command.centers()?;
                let frame = latest(shared)?;
                let size = (frame.width, frame.height);
                Gesture::new(&command.instruction()).check(0, 1, from.1)?;
                log(format!(
                    "Planner drag from {:?} to {:?}",
                    command.target_box.unwrap().0,
                    command.destination_box.unwrap().0
                ));
                return send_positioned(from, Some(to), size, shared, sink, log).await;
            }
            if command.gesture == Kind::Drag || command.target_box.is_some() {
                command.validate()?;
                let mut endpoints = vec![("source", (*command).clone())];
                if command.gesture == Kind::Drag {
                    let [source, drop] = command.drag_endpoints()?;
                    endpoints = vec![("source", source), ("destination", drop)];
                }
                let frame = latest(shared)?;
                let size = (frame.width, frame.height);
                let scene = crate::progress::Scene::sample(&frame);
                let mut points = [(0, 0); 2];
                for (i, (role, endpoint)) in endpoints.iter().enumerate() {
                    log(format!(
                        "Locate {role} (preview only): {}{}",
                        endpoint.instruction(),
                        endpoint
                            .target_box
                            .map(|area| format!(" · focus {:?}", area.0))
                            .unwrap_or_default()
                    ));
                    let result = self
                        .predict(server, Request::Locate(endpoint), shared, sink, log)
                        .await?;
                    let Some(point) = result.point else {
                        return Ok(Outcome {
                            report: format!("No input sent: {role} could not be located. Check the focus box or change the landmark."),
                            stalled: true,
                            point: None,
                        });
                    };
                    let current = latest(shared)?;
                    ensure!(
                        (current.width, current.height) == size && scene.same_layout(&current),
                        "No input sent: screen changed while locating {role}"
                    );
                    points[i] = point;
                    log(format!(
                        "Located {role} at ({}, {}) px",
                        point.0 as usize * size.0 / 32768,
                        point.1 as usize * size.1 / 32768
                    ));
                }
                let drop = (command.gesture == Kind::Drag).then_some(points[1]);
                return send_positioned(points[0], drop, size, shared, sink, log).await;
            }
        }
        self.predict(server, request, shared, sink, log).await
    }

    async fn predict(
        &mut self,
        server: &Server,
        request: Request<'_>,
        shared: &Shared,
        sink: &Mutex<Output>,
        log: &impl Fn(String),
    ) -> Result<Outcome> {
        let locating = matches!(request, Request::Locate(_));
        let focus = match &request {
            Request::Locate(cmd) => cmd.target_box,
            _ => None,
        };
        let mut virtual_pos = if focus.is_some() {
            (16384, 16384)
        } else {
            sink.lock().unwrap().position
        };
        let mut point = None;
        let (prompt, wheel, kind, region) = match request {
            Request::Gesture(command) | Request::Locate(command) => {
                (command.instruction(), None, command.gesture, command.region)
            }
            Request::Scroll { target, ticks } => (
                format!("Move the cursor over {target}"),
                Some(ticks),
                Kind::Hover,
                None,
            ),
        };
        let mut frame = latest(shared)?;
        let size = (frame.width, frame.height);
        let mut image = preview_jpeg(&frame, focus)?;
        // Take ownership until clean session_end. A timeout or protocol error
        // discards the connection rather than reusing an uncertain session.
        let (mut ws, cfg) = if let Some((ws, cfg, _)) =
            self.connection.take().filter(|c| c.2 == size)
        {
            (ws, cfg)
        } else {
            let mut ws = server
                .connect()
                .await
                .inspect_err(|error| self.connection_failed(error))?;
            send(&mut ws, &json!({"type":"config", "protocol_version":VERSION,"platform":std::env::consts::OS,"package_version":env!("CARGO_PKG_VERSION"),"features":[]})).await?;
            let cfg = expect(&mut ws, "server_config").await?;
            let rect = json!({"x":0,"y":0,"w":size.0,"h":size.1});
            send(
                &mut ws,
                &json!({"type":"view","display":rect,"wanted":rect}),
            )
            .await?;
            ensure!(
                expect(&mut ws, "view_set").await?["capture"] == rect,
                "Dexter did not accept the full display"
            );
            log(format!("{}×{} · warming up Dexter", size.0, size.1));
            send(
                &mut ws,
                &Warmup {
                    r#type: "warmup",
                    frame: &image,
                },
            )
            .await?;
            expect(&mut ws, "warmup_done").await?;
            (ws, cfg)
        };
        let schedule = &cfg["image_schedule"];
        ensure!(
            cfg["protocol_version"] == VERSION
                && cfg["combine"]["name"] == "play_steps"
                && schedule["image_on_every_capture"] == true,
            "Expected Dexter v106 play_steps"
        );
        let hz = cfg["control_hz"].as_u64().context("Missing control_hz")?;
        let stride = schedule["request_stride"]
            .as_u64()
            .context("Missing request_stride")?;
        ensure!((1..=240).contains(&hz) && stride > 0, "Invalid schedule");
        let play: Play = serde_json::from_value(cfg["play"].clone())?;
        let id = time::OffsetDateTime::now_utc()
            .unix_timestamp_nanos()
            .to_string();
        send(&mut ws, &json!({"type":"session_begin","session_id":id})).await?;
        ensure!(
            expect(&mut ws, "session_ready").await?["session_id"] == id,
            "Wrong session"
        );
        send(
            &mut ws,
            &json!({"type":"instruction","session_id":id,"text":prompt,"frame_id":0}),
        )
        .await?;
        let start = Instant::now();
        let mut timer = tokio::time::interval(Duration::from_secs_f64(1. / hz as f64));
        timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut mouse = Mouse::new(&prompt, size);
        mouse.region = region;
        let mut stalled = false;
        let mut queue = VecDeque::new();
        let mut pending = None;
        let mut next_request = 0;
        let mut frame_id = 0u64;
        let mut complete = false;
        loop {
            tokio::select! {
                reply = receive(&mut ws) => {
                    let msg = reply?;
                    ensure!(msg["session_id"] == id,"Wrong session");
                    if msg["type"] == "obs_ack" {continue;}
                    ensure!(msg["type"] == "actions", "Unexpected reply: {msg}");
                    let a: Actions = serde_json::from_value(msg)?;
                    let (requested, sent): (u64,Instant) = pending.take().context("Unsolicited actions")?;
                    ensure!(requested == a.read_frame_id && a.first_frame_id > requested && (1..=512).contains(&a.rows.len()),"Invalid prediction sequence");
                    log(format!("{} actions · {:.1} ms inference · {} ms round trip · {}",a.rows.len(),a.inference_ms,sent.elapsed().as_millis(),a.step_status));
                    match a.step_status.as_str() {
                        "complete" => complete = true,
                        "impossible" => return Ok(Outcome {
                            report: format!("Dexter: impossible. {}", mouse.gesture.report(kind, size)),
                            stalled: true,
                            point: None,
                        }),
                        "none" => (),
                        _ => bail!("Unknown step status"),
                    }
                    // Overlap inference with the tail of playback, except double clicks.
                    let twice = [2,3].iter().any(|&i| a.rows.split(|r| r[i] <= 0.5).filter(|s| !s.is_empty()).count() >= 2);
                    let lead = if twice {0} else {a.first_frame_id - requested};
                    let offset = (a.rows.len() as u64).saturating_sub(lead).max(1);
                    next_request = (frame_id + queue.len() as u64 + offset).max(requested.saturating_add(stride));
                    let len=a.rows.len();
                    queue.extend(a.rows.into_iter().enumerate().map(|(i,row)|(row,i+1==len)));
                }
                _ = timer.tick() => {
                    let current = latest(shared)?;
                    ensure!((current.width,current.height)==size,"Video resolution changed");
                    // Don't fill the socket with redundant screen uploads while
                    // the sole request is in flight and there's nothing to play.
                    // Each real observation still contains a fresh image.
                    if let Some((_,sent))=pending {
                        ensure!(sent.elapsed()<Duration::from_secs(8),"No Dexter prediction in 8 seconds");
                        if queue.is_empty() {
                            frame_id+=1;
                            continue;
                        }
                    }
                    let next=queue.pop_front();
                    let (state, command) = if locating {
                        if let Some((row,_))=next {
                            let (pos,press)=locate_row(row,play.button_threshold)?;
                            if press {
                                let pos = if let Some(area)=focus {area.unproject(pos)?} else {pos};
                                ensure!(region.is_none_or(|r| r.contains(pos.0,pos.1)),"No input sent: predicted source outside requested region");
                                mouse.gesture.check(0,1,pos.1)?;
                                point=Some(pos);
                                break;
                            }
                            mouse.advanced |= distance(virtual_pos,pos,size)>=4.;
                            virtual_pos=pos;
                        }
                        ([virtual_pos.0 as f64/32767.,virtual_pos.1 as f64/32767.,0.,0.,0.],None)
                    } else {
                        let mut out = sink.lock().unwrap();
                        let action = next.map(|(row,_)| mouse.play_row(kind,row, &play, &mut out)).transpose()?;
                        let (x, y) = out.position;
                        let state = [
                            x as f64 / 32767., y as f64 / 32767.,
                            (out.buttons & 1) as f64, (out.buttons >> 1) as f64,
                            action.as_ref().map_or(0., |a| a.0),
                        ];
                        (state, action)
                    };
                    if let Some((_, Some(line))) = command { log(line); }
                    if mouse.gesture.done() || (complete && queue.is_empty()) {break;}
                    if matches!(next,Some((_,true))) && mouse.end_batch() {
                        stalled=true;
                        break;
                    }
                    if !Arc::ptr_eq(&current,&frame) {
                        frame = current;
                        image = preview_jpeg(&frame,focus)?;
                    }
                    let request = !complete && pending.is_none() && frame_id >= next_request;
                    if request { pending = Some((frame_id,Instant::now())); }
                    send(&mut ws,&Observation {r#type:"obs",session_id:&id,frame:&image,state,frame_id,t:start.elapsed().as_secs_f64(),request}).await?;
                    frame_id += 1;
                }
            }
        }
        if !locating {
            sink.lock().unwrap().release_mouse();
        }
        send(&mut ws, &json!({"type":"session_end","session_id":id})).await?;
        loop {
            let msg = receive(&mut ws).await?;
            ensure!(msg["session_id"] == id, "Wrong session");
            if msg["type"] == "session_ended" {
                break;
            }
            // An overlapped prediction may be in flight when we finish on
            // release. Drain it but never play it against the next screen.
            ensure!(
                msg["type"] == "obs_ack" || msg["type"] == "actions",
                "Expected session_ended"
            );
        }
        self.connection = Some((ws, cfg, size));
        if locating {
            return Ok(Outcome {
                report: String::new(),
                stalled: point.is_none(),
                point,
            });
        }
        if let Some(ticks) = wheel {
            if complete && !stalled {
                let report = send_wheel(ticks, size, shared, sink).await?;
                return Ok(Outcome {
                    report,
                    stalled: false,
                    point: None,
                });
            }
            return Ok(Outcome {
                report: "Dexter could not position the pointer. No wheel ticks sent.".into(),
                stalled: true,
                point: None,
            });
        }
        let mut report = mouse.gesture.report(kind, size);
        if stalled {
            report = format!("Dexter stalled after {} predictions. {report} Check the screen; try keyboard navigation or a shorter target description.",mouse.batches);
        }
        stalled |= kind != Kind::Hover && !mouse.gesture.done();
        Ok(Outcome {
            report,
            stalled,
            point: mouse.gesture.last_press,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Exercise the same stale-input filter as the WebRTC sender.
    struct Reports {
        rx: mpsc::UnboundedReceiver<InputEvent>,
        filter: crate::jetkvm::InputFilter,
    }
    fn reports() -> (mpsc::UnboundedSender<InputEvent>, Reports) {
        let (tx, rx) = mpsc::unbounded_channel();
        (
            tx,
            Reports {
                rx,
                filter: Default::default(),
            },
        )
    }
    impl Reports {
        fn try_recv(&mut self) -> Result<InputEvent, mpsc::error::TryRecvError> {
            loop {
                if let Some(event) = self.filter.dispatch(self.rx.try_recv()?) {
                    return Ok(event);
                }
            }
        }
        async fn recv(&mut self) -> Option<InputEvent> {
            loop {
                if let Some(event) = self.filter.dispatch(self.rx.recv().await?) {
                    return Some(event);
                }
            }
        }
        fn is_empty(&self) -> bool {
            self.rx.is_empty()
        }
        fn len(&self) -> usize {
            self.rx.len()
        }
    }

    fn drag_fixture() -> (Shared, Mutex<Output>, Reports) {
        let shared = Shared::new();
        shared.connected.store(true, Ordering::Relaxed);
        *shared.frame.lock().unwrap() = Some(Arc::new(VideoFrame {
            width: 96,
            height: 54,
            rgba: vec![0; 96 * 54 * 4],
            decoded_at: Instant::now(),
        }));
        let (tx, rx) = reports();
        (shared, Mutex::new(Output::new(tx, (1, 1))), rx)
    }

    #[test]
    fn drag_requires_two_distinct_valid_predictions() {
        assert!(!locate_row([0.5, 0.5, 0., 0., 0.], 0.5).unwrap().1);
        assert!(locate_row([f64::NAN, 0.5, 1., 0., 0.], 0.5).is_err());
        let point = |x, y| {
            locate_row([x / 1920., y / 1080., 1., 0., 0.], 0.5)
                .unwrap()
                .0
        };
        // Previously a 7 px displacement within the hand was reported as a drop.
        assert!(drag_path(point(1000., 1017.), point(994., 1021.), (1920, 1080)).is_err());
    }

    #[tokio::test]
    async fn unreachable_dexter_requires_a_new_explicit_click() -> Result<()> {
        let (shared, sink, mut reports) = drag_fixture();
        let server = Server {
            url: String::new(),
            key: String::new(),
        };
        let mut pointer = Pointer::default();
        let decode = |offline, args: Value| -> Result<Command> {
            let tools = crate::planner::tools(&crate::tavily::Research::new(""), false, offline);
            let call = json!({"type":"function","function":{"name":"mouse","arguments":args}});
            let reply = json!({"choices":[{"message":{"tool_calls":[call]}}]});
            let mut action = crate::planner::action(&reply, &tools)?;
            let fields = action.as_object_mut().unwrap();
            fields.remove("action");
            fields.remove("goal");
            let command: Command = serde_json::from_value(action)?;
            command.validate()?;
            Ok(command)
        };
        let mut args = json!({"gesture":"left_click", "target":"new tab button","goal":"Open a fresh browser tab"});
        decode(false, args.clone())?;
        pointer.connection_failed(&anyhow::anyhow!("Invalid server response"));
        assert!(!pointer.unavailable());
        let timeout = tokio::time::timeout(Duration::ZERO, std::future::pending::<()>())
            .await
            .unwrap_err();
        pointer.connection_failed(&anyhow::Error::new(timeout).context("Dexter connect timeout"));
        assert!(pointer.unavailable());
        assert!(reports.try_recv().is_err());
        assert!(decode(true, args.clone()).is_err());
        args["click_center"] = json!(true);
        assert!(decode(true, args.clone()).is_err());
        args["target_box"] = json!([10, 10, 900, 600]);
        assert!(decode(true, args.clone()).is_err());
        args["target_box"] = json!([220, 10, 280, 50]);
        args["region"] = json!("right");
        assert!(decode(true, args.clone()).is_err());
        args["region"] = json!("upper_left");
        assert!(decode(false, args.clone()).is_err());
        let next = decode(true, args)?;
        pointer
            .run(&server, Request::Gesture(&next), &shared, &sink, &|_| {})
            .await?;
        for expected in [0, 1, 0] {
            assert!(
                matches!(reports.try_recv(), Ok(InputEvent::AbsMouse { x: 8192, y: 983, buttons }) if buttons == expected)
            );
        }
        assert!(reports.try_recv().is_err());
        assert!(!Pointer::default().unavailable());
        Ok(())
    }

    #[tokio::test]
    async fn drag_holds_to_destination_and_releases_once() {
        let (shared, sink, mut rx) = drag_fixture();
        let (a, b) = ((28000, 29000), (12200, 5500));
        let result = send_positioned(a, Some(b), (96, 54), &shared, &sink, &|_| {})
            .await
            .unwrap();
        assert!(!result.stalled);
        let mut reports = Vec::new();
        while let Ok(InputEvent::AbsMouse { x, y, buttons }) = rx.try_recv() {
            reports.push(((x, y), buttons));
        }
        assert_eq!(&reports[..2], &[(a, 0), (a, 1)]);
        assert_eq!(&reports[reports.len() - 2..], &[(b, 1), (b, 0)]);
        assert!(reports.len() >= 15);
        assert!(reports[1..reports.len() - 1]
            .windows(2)
            .all(|pair| pair[0].1 == 1
                && pair[0].0 .0 >= pair[1].0 .0
                && pair[0].0 .1 >= pair[1].0 .1));
    }

    #[tokio::test]
    async fn stop_during_drag_prevents_further_movement() {
        let (shared, sink, mut rx) = drag_fixture();
        let stop = async {
            while let Some(event) = rx.recv().await {
                if matches!(event, InputEvent::AbsMouse { buttons: 1, .. }) {
                    sink.lock().unwrap().stop();
                    break;
                }
            }
        };
        let (result, ()) = tokio::join!(
            send_positioned(
                (123, 234),
                Some((22000, 18000)),
                (96, 54),
                &shared,
                &sink,
                &|_| {}
            ),
            stop
        );
        assert!(result.is_err());
        assert!(matches!(
            rx.try_recv(),
            Ok(InputEvent::AbsMouse {
                x: 123,
                y: 234,
                buttons: 0
            })
        ));
        assert!(rx.is_empty());
    }

    #[test]
    fn cancellation_releases_keyboard_and_blocks_late_input() {
        let (tx, mut rx) = reports();
        let mut out = Output::new(tx, (1, 1));
        out.key(1, 22).unwrap();
        assert!(
            matches!(rx.try_recv(), Ok(InputEvent::Keyboard { modifier:1, keys }) if keys==[22])
        );
        out.stop();
        assert!(out.key(0, 40).is_err());
        assert!(
            matches!(rx.try_recv(), Ok(InputEvent::Keyboard { modifier:0, keys }) if keys.is_empty())
        );
        assert!(rx.is_empty());
    }

    #[test]
    fn rejects_center_press_for_upper_right_and_respects_button() {
        let (tx, mut rx) = reports();
        let mut out = Output::new(tx, (16384, 16384));
        let play = Play {
            button_threshold: 0.5,
            cursor_deadzone: 0.,
            scroll_threshold: 0.05,
            scroll_gain: 1.,
        };
        let mut mouse = Mouse::new(
            "Right click pale path in the upper right of the screen",
            (1920, 1080),
        );
        mouse.region = Some(Region::UpperRight);
        // Actual near-character point from the failed road navigation.
        let miss = [925. / 1920., 579. / 1080., 1., 0., 0.];
        assert!(mouse
            .play_row(Kind::RightClick, miss, &play, &mut out)
            .is_err());
        assert!(rx.is_empty());
        let hit = [0.7, 0.3, 1., 0., 2.];
        mouse.play_row(Kind::Hover, hit, &play, &mut out).unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(InputEvent::AbsMouse { buttons: 0, .. })
        ));
        mouse
            .play_row(Kind::RightClick, hit, &play, &mut out)
            .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(InputEvent::AbsMouse { buttons: 2, .. })
        ));
        assert!(rx.is_empty());
    }

    #[test]
    fn pinned_icon_taskbar_misses_are_not_sent() {
        let (tx, mut rx) = reports();
        let mut out = Output::new(tx, (16384, 16384));
        let play = Play {
            button_threshold: 0.5,
            cursor_deadzone: 0.,
            scroll_threshold: 0.05,
            scroll_gain: 1.,
        };
        let mut mouse = Mouse::new(
            "Click the Battle.net icon in the Pinned section of the Start menu",
            (1920, 1080),
        );
        for (x, y) in [
            (5902., 32024.),
            (8182., 31627.),
            (5899., 32016.),
            (5900., 32009.),
        ] {
            assert!(mouse
                .apply([x / 32767., y / 32767., 1., 0., 0.], &play, &mut out)
                .is_err());
        }
        assert!(rx.try_recv().is_err());
        assert!(Gesture::new("Click Start on the taskbar")
            .check(0, 1, 32024)
            .is_ok());
        assert!(mouse.gesture.check(0, 1, 16000).is_ok());
    }

    #[test]
    fn one_instruction_has_one_release_unless_double_click() {
        for (instruction, count) in [("Click", 1), ("Drag", 1), ("Double-click", 2)] {
            let mut gesture = Gesture::new(instruction);
            for _ in 0..count {
                assert!(!gesture.done());
                gesture.check(0, 1, 100).unwrap();
                gesture.record(0, 1, (100, 100));
                gesture.record(1, 0, (100, 100));
            }
            assert!(gesture.done());
            assert!(gesture.check(0, 1, 100).is_err());
        }
    }

    #[test]
    fn drag_feedback_distinguishes_hover_click_and_drop() {
        let size = (1920, 1080);
        let mut gesture = Gesture::new("Drag the green glowing card at the bottom to the board");
        gesture.record(0, 0, (16000, 25250));
        assert!(gesture.report(Kind::Drag, size).contains("no button press"));
        let card = (15787, 30100);
        gesture.record(0, 1, card);
        assert!(gesture.report(Kind::Drag, size).contains("interrupted"));
        gesture.record(1, 0, card);
        let report = gesture.report(Kind::Drag, size);
        assert!(report.contains("press (925, 992), release (925, 992)"));
        assert!(report.contains("click-to-place"));
        assert!(!gesture
            .report(Kind::LeftClick, size)
            .contains("click-to-place"));

        let mut drag = Gesture::new("Drag the card to the board");
        drag.record(0, 1, card);
        drag.record(1, 1, (16384, 18432));
        drag.record(1, 0, (16384, 18432));
        let report = drag.report(Kind::Drag, size);
        assert!(report.contains("press (925, 992), release (960, 607)"));
        assert!(!report.contains("click-to-place"));
    }

    #[test]
    fn stalled_tile_trace_stops_without_a_click() {
        let (tx, mut rx) = reports();
        let mut out = Output::new(tx, (9136, 2330));
        let play = Play {
            button_threshold: 0.5,
            cursor_deadzone: 0.,
            scroll_threshold: 0.05,
            scroll_gain: 1.,
        };
        let mut mouse = Mouse::new("Click the game tile", (1920, 1080));
        // Reproduce the actual four-row predictions from the stalled task.
        let batches = [
            (16964, 8586),
            (22528, 11224),
            (22513, 11183),
            (22507, 11200),
            (22509, 11196),
            (22508, 11193),
        ];
        for (i, (x, y)) in batches.into_iter().enumerate() {
            for _ in 0..4 {
                mouse
                    .apply(
                        [x as f64 / 32767., y as f64 / 32767., 0., 0., 0.],
                        &play,
                        &mut out,
                    )
                    .unwrap();
            }
            assert_eq!(mouse.end_batch(), i == 5);
        }
        assert!((2..=3).contains(&rx.len()));
        while let Ok(event) = rx.try_recv() {
            assert!(matches!(event, InputEvent::AbsMouse { buttons: 0, .. }));
        }
        assert!(mouse.gesture.last_press.is_none());
    }

    #[test]
    fn suppress_jitter_but_preserve_click_drag_and_scroll() {
        let (tx, mut rx) = reports();
        let mut out = Output::new(tx, (16384, 16384));
        let play = Play {
            button_threshold: 0.5,
            cursor_deadzone: 0.,
            scroll_threshold: 0.05,
            scroll_gain: 1.,
        };
        let mut mouse = Mouse::new("Drag", (1920, 1080));
        for x in [16384, 16386, 16381, 16390] {
            assert!(mouse
                .apply([x as f64 / 32767., 0.5, 0., 0., 0.], &play, &mut out)
                .unwrap()
                .1
                .is_none());
        }
        assert!(rx.is_empty());
        assert_eq!(out.position, (16384, 16384));
        for (x, button, wheel) in [
            (16385, 0., 1.),
            (16385, 1., 0.),
            (16386, 1., 0.),
            (16386, 0., 0.),
        ] {
            mouse
                .apply([x as f64 / 32767., 0.5, button, 0., wheel], &play, &mut out)
                .unwrap();
        }
        assert!(matches!(
            rx.try_recv(),
            Ok(InputEvent::Wheel { x: 0, y: 1 })
        ));
        for (expected, mask) in [(16385, 1), (16386, 1), (16386, 0)] {
            assert!(
                matches!(rx.try_recv(),Ok(InputEvent::AbsMouse{x,buttons,..}) if x==expected && buttons==mask)
            );
        }
        assert!(rx.is_empty());
    }

    #[test]
    fn replacement_discards_backlog_but_releases_at_last_transmitted_position() {
        let (tx, mut rx) = reports();
        let mut out = Output::new(tx, (10, 20));
        out.buttons = 1;
        out.send(InputEvent::AbsMouse {
            x: 10,
            y: 20,
            buttons: 1,
        })
        .unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(InputEvent::AbsMouse { buttons: 1, .. })
        ));
        out.position = (900, 800);
        out.send(InputEvent::AbsMouse {
            x: 900,
            y: 800,
            buttons: 1,
        })
        .unwrap();
        out.release_mouse();
        out.send(InputEvent::Wheel { x: 0, y: 1 }).unwrap();
        out.key(1, 22).unwrap();
        out.interrupt();
        assert!(out.key(0, 4).is_err());
        out.resume().unwrap();
        out.key(0, 5).unwrap();
        assert!(matches!(
            rx.try_recv(),
            Ok(InputEvent::AbsMouse {
                x: 10,
                y: 20,
                buttons: 0
            })
        ));
        assert!(
            matches!(rx.try_recv(),Ok(InputEvent::Keyboard {modifier:0,keys}) if keys.is_empty())
        );
        assert!(matches!(rx.try_recv(),Ok(InputEvent::Keyboard {modifier:0,keys}) if keys==[5]));
        assert!(rx.is_empty());
    }

    #[test]
    fn click_scroll_and_cancel() {
        let (tx, mut rx) = reports();
        let mut out = Output::new(tx, (1, 1));
        let play = Play {
            button_threshold: 0.5,
            cursor_deadzone: 0.,
            scroll_threshold: 0.05,
            scroll_gain: 1.,
        };
        let mut mouse = Mouse::new("Double-click", (1920, 1080));
        for row in [
            [0.5, 0., 0.9, 0., 0.6],
            [0.2, 0.2, 0., 0., 0.6],
            [1., 1., 0., 1., 0.],
        ] {
            mouse.apply(row, &play, &mut out).unwrap();
        }
        for buttons in [1, 0] {
            assert!(
                matches!(rx.try_recv(),Ok(InputEvent::AbsMouse{x:16384,y:1,buttons:b}) if b==buttons)
            );
        }
        assert!(matches!(
            rx.try_recv(),
            Ok(InputEvent::Wheel { x: 0, y: 1 })
        ));
        assert!(matches!(
            rx.try_recv(),
            Ok(InputEvent::AbsMouse {
                x: 32767,
                y: 32767,
                buttons: 2
            })
        ));
        out.stop();
        assert!(mouse.apply([1.; 5], &play, &mut out).is_err());
        assert!(matches!(
            rx.try_recv(),
            Ok(InputEvent::AbsMouse {
                x: 32767,
                y: 32767,
                buttons: 0
            })
        ));
        assert!(rx.is_empty());
    }

    #[tokio::test]
    #[ignore = "uses the configured Dexter server with a synthetic image and no JetKVM"]
    async fn live_inference() -> Result<()> {
        synthetic_pointer(false).await
    }

    #[tokio::test]
    #[ignore = "uses the configured Dexter server with two synthetic targets and no JetKVM"]
    async fn live_focused_drag() -> Result<()> {
        synthetic_pointer(true).await
    }

    async fn synthetic_pointer(drag: bool) -> Result<()> {
        let config = crate::config::Config::load(std::path::Path::new("config.toml"))?;
        let shared = Arc::new(Shared::new());
        shared.connected.store(true, Ordering::Relaxed);
        let mut rgba = vec![255; 1280 * 720 * 4];
        for y in 140..210 {
            for x in 820..980 {
                let i = (y * 1280 + x) * 4;
                rgba[i..i + 4].copy_from_slice(&[0, 60, 220, 255]);
            }
        }
        if drag {
            for y in 490..590 {
                for x in 700..820 {
                    let i = (y * 1280 + x) * 4;
                    rgba[i..i + 4].copy_from_slice(&[255, 120, 0, 255]);
                }
            }
        }
        let refresh = || {
            *shared.frame.lock().unwrap() = Some(Arc::new(VideoFrame {
                width: 1280,
                height: 720,
                rgba: rgba.clone(),
                decoded_at: Instant::now(),
            }))
        };
        refresh();
        let (tx, mut rx) = reports();
        let sink = Mutex::new(Output::new(tx, (16384, 16384)));
        let mut pointer = Pointer::default();
        let server = Server::from(&config);
        let command = if drag {
            Command {
                drag_centers: false,
                click_center: false,
                gesture: Kind::Drag,
                target: "orange button".into(),
                region: Some(Region::Bottom),
                target_box: Some(Focus([545, 680, 645, 825])),
                destination: Some("blue button".into()),
                destination_box: Some(Focus([635, 190, 770, 295])),
                animated: false,
                label: None,
            }
        } else {
            Command {
                drag_centers: false,
                click_center: false,
                target_box: None,
                destination_box: None,
                animated: false,
                gesture: Kind::LeftClick,
                target: "the blue button".into(),
                label: None,
                region: Some(Region::UpperRight),
                destination: None,
            }
        };
        let result = tokio::select! {
            res=tokio::time::timeout(Duration::from_secs(45),pointer.run(&server,Request::Gesture(&command),&shared,&sink,&|line|println!("{line}"))) => res??,
            _=async {loop {refresh();tokio::time::sleep(Duration::from_millis(200)).await;}}=>unreachable!(),
        };
        if drag {
            ensure!(!result.stalled, "{}", result.report);
            let mut reports = Vec::new();
            while let Ok(InputEvent::AbsMouse { x, y, buttons }) = rx.try_recv() {
                reports.push((x as usize * 1280 / 32768, y as usize * 720 / 32768, buttons));
            }
            ensure!(
                matches!(reports.get(1), Some((700..=819, 490..=589, 1))),
                "Missed source: {reports:?}"
            );
            ensure!(
                matches!(reports.last(), Some((820..=979, 140..=209, 0))),
                "Missed destination: {reports:?}"
            );
            ensure!(
                reports[0].2 == 0 && reports[1..reports.len() - 1].iter().all(|p| p.2 == 1),
                "Unexpected preview input or early release"
            );
            return Ok(());
        }
        let done = !result.stalled && result.report.starts_with("Dexter: 1 release");
        let mut clicked = false;
        while let Ok(event) = rx.try_recv() {
            if let InputEvent::AbsMouse { x, y, buttons: 1 } = event {
                let px = x as u32 * 1280 / 32767;
                let py = y as u32 * 720 / 32767;
                clicked = (820..980).contains(&px) && (140..210).contains(&py);
            }
        }
        ensure!(
            done && clicked,
            "No completed click on the synthetic button"
        );
        Ok(())
    }
}
