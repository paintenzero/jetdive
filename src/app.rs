use crate::jetkvm::{InputEvent, Shared, VideoHealth};
use crate::{
    agent,
    config::Config,
    dexter,
    history::{History, Journal},
    keymap,
    live::{Live, Notice},
};
use eframe::egui::{
    self, Color32, ColorImage, Event, MouseWheelUnit, PointerButton, Pos2, Rect, TextureHandle,
    TextureOptions, Vec2,
};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;

const HID_MAX: f32 = 32767.0;

pub struct RemoteApp {
    shared: Arc<Shared>,
    input_tx: UnboundedSender<InputEvent>,
    texture: Option<TextureHandle>,
    texture_gen: u64,
    frame_size: Option<(usize, usize)>,
    video_rect: Rect,
    video_health: Option<VideoHealth>,
    cursor: crate::cursor::Cursor,
    held_keys: Vec<u8>,
    modifiers: u8,
    buttons: u8,
    last_mouse_report: Option<(u16, u16, u8)>,
    last_pointer: Option<Pos2>,
    scroll_acc: f32,
    position: dexter::Position,
    config: Config,
    ai: bool,
    web: bool,
    live: Option<Live>,
    prompt: String,
    job: Option<dexter::Job>,
    journal: Journal,
}

impl RemoteApp {
    pub fn new(
        shared: Arc<Shared>,
        input_tx: UnboundedSender<InputEvent>,
        config: Config,
        history: History,
    ) -> Self {
        let mut app = Self {
            shared,
            input_tx,
            texture: None,
            texture_gen: 0,
            frame_size: None,
            video_rect: Rect::NOTHING,
            video_health: None,
            cursor: Default::default(),
            held_keys: Vec::new(),
            modifiers: 0,
            buttons: 0,
            last_mouse_report: None,
            last_pointer: None,
            scroll_acc: 0.0,
            position: (16384, 16384),
            web: !config.tavily_api_key.trim().is_empty(),
            config,
            ai: false,
            live: None,
            prompt: String::new(),
            job: None,
            journal: Journal::new(history),
        };
        app.note("Direct control");
        app
    }

    /// Map a window position inside the video rect to HID absolute mouse coordinates.
    fn map_pos(&self, pos: Pos2) -> Option<(u16, u16)> {
        let rect = self.video_rect;
        if rect.width() <= 1.0 || rect.height() <= 1.0 {
            return None;
        }
        let nx = ((pos.x - rect.left()) / rect.width()).clamp(0.0, 1.0);
        let ny = ((pos.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
        // The device drops (0, 0) reports, so keep the minimum at 1.
        let x = (nx * HID_MAX).round().clamp(1.0, HID_MAX) as u16;
        let y = (ny * HID_MAX).round().clamp(1.0, HID_MAX) as u16;
        Some((x, y))
    }

    fn send_mouse(&mut self, pos: Pos2, buttons: u8) {
        if let Some((x, y)) = self.map_pos(pos) {
            // macOS emits a move before both mouseDown and mouseUp. In
            // particular, the latter repeats the old pressed state. Compare
            // complete HID reports, never elapsed time between clicks.
            if self.last_mouse_report == Some((x, y, buttons)) {
                return;
            }
            self.last_mouse_report = Some((x, y, buttons));
            self.position = (x, y);
            let _ = self.input_tx.send(InputEvent::AbsMouse { x, y, buttons });
        }
    }

    fn note(&mut self, text: impl Into<String>) {
        self.journal
            .record((time::OffsetDateTime::now_utc(), text.into()));
    }

    fn stop_job(&mut self, reason: &str) {
        if let Some(mut job) = self.job.take() {
            self.position = job.stop();
            self.journal.drain(&mut job);
            if let Ok(tip) = job.lesson.try_recv() {
                self.journal.learn(tip);
            }
            if !reason.is_empty() {
                self.note(format!(
                    "{reason} · {:.2} s total",
                    job.started.elapsed().as_secs_f32()
                ));
            }
            self.journal.reload();
        }
    }

    fn release_manual(&mut self) {
        self.last_mouse_report = None;
        if !self.held_keys.is_empty() || self.modifiers != 0 {
            self.held_keys.clear();
            self.modifiers = 0;
            self.send_keyboard();
        }
        if self.buttons != 0 {
            self.buttons = 0;
            let (x, y) = self.position;
            let _ = self
                .input_tx
                .send(InputEvent::AbsMouse { x, y, buttons: 0 });
        }
        self.scroll_acc = 0.;
    }

    fn status_question(prompt: &str) -> bool {
        let lower = prompt
            .trim_matches(|c: char| !c.is_alphanumeric())
            .to_ascii_lowercase();
        matches!(
            lower.as_str(),
            "what are you doing"
                | "are you doing anything"
                | "are you still working"
                | "are you working"
                | "what's the status"
                | "what is the status"
                | "i don't see you do anything"
                | "i don't see you doing anything"
        )
    }

    fn start_task(
        &mut self,
        ctx: &egui::Context,
        prompt: String,
        delegation: Option<String>,
    ) -> bool {
        let mut bridge = self
            .live
            .as_ref()
            .filter(|l| l.ready)
            .map(|l| l.bridge.clone());
        if let Some(b) = &mut bridge {
            if delegation.is_none() && !Self::status_question(&prompt) {
                b.interrupt();
            }
            b.delegation = delegation;
        }
        if crate::live::stop_request(&prompt) {
            let status = if self.job.is_some() {
                self.stop_job("Stopped");
                "Stopped."
            } else {
                self.note("No task is running.");
                "No task is running."
            };
            if let Some(b) = bridge {
                b.reply(status);
            }
            return true;
        }
        if Self::status_question(&prompt) {
            let status = match &self.job {
                Some(job) => format!(
                    "The planner has been running for {} seconds.",
                    job.started.elapsed().as_secs()
                ),
                None => "The planner is idle. No task is running.".to_owned(),
            };
            if let Some(b) = bridge {
                b.reply(&status);
            }
            self.note(status);
            return false;
        }
        if let Some(job) = &self.job {
            if job.update(bridge.clone(), prompt.clone()).is_ok() {
                self.note("Interrupted the previous action. Replanning.");
                return true;
            }
            // The previous command finished between draining its logs and
            // accepting this request. Start the new task normally.
            self.stop_job("");
        }
        let task = agent::Task::new(
            &self.config,
            self.web,
            prompt.clone(),
            &self.journal.history,
        );
        self.note(format!("You: {prompt}"));
        match task.and_then(|mut task| {
            task.live = bridge.clone();
            dexter::Job::start(
                task,
                self.shared.clone(),
                self.input_tx.clone(),
                self.position,
                ctx.clone(),
            )
        }) {
            Ok(job) => {
                self.job = Some(job);
                true
            }
            Err(e) => {
                self.note(format!("Error: {e}"));
                if let Some(b) = bridge {
                    b.reply("Could not start the task. See the app for details.");
                }
                false
            }
        }
    }

    fn end_live(&mut self) {
        if self.job.as_ref().is_some_and(dexter::Job::voice_task) {
            self.stop_job("Voice task stopped");
        }
        self.live = None;
    }

    fn live_controls(&mut self, ui: &mut egui::Ui, connected: bool) {
        let configured = !self.config.openai_api_key.trim().is_empty();
        let started = self.live.is_some();
        let ready = self.live.as_ref().is_some_and(|l| l.ready);
        let shortcut = egui::KeyboardShortcut::new(
            egui::Modifiers::COMMAND | egui::Modifiers::SHIFT,
            egui::Key::M,
        );
        let key = ui.input_mut(|i| {
            let fresh = i.events.iter().any(|e| {
                matches!(
                    e,
                    Event::Key {
                        key: egui::Key::M,
                        pressed: true,
                        repeat: false,
                        ..
                    }
                )
            });
            i.consume_shortcut(&shortcut) && fresh
        });
        let mut toggle = key;
        ui.horizontal_wrapped(|ui| {
            let button = if started { "End Live" } else { "Start Live" };
            toggle |= ui
                .add_enabled(started || (configured && connected), egui::Button::new(button))
                .on_hover_text(if started {
                    "Disconnect GPT-Live, release the microphone and cancel voice tasks. Typed tasks continue."
                } else {
                    "OpenAI receives microphone audio, a desktop screenshot for each voice task step, and video during visual waits."
                })
                .clicked();
            ui.weak(ui.ctx().format_shortcut(&shortcut));
            if ready {
                ui.label(if self.job.is_some() { "Listening · Planner running" } else { "Listening · Planner idle" });
                if self.live.as_ref().is_some_and(|l| l.sharing) {
                    ui.colored_label(Color32::LIGHT_BLUE, "Sharing JetKVM video");
                }
            } else if started {
                ui.spinner();
                ui.label("Connecting…");
            } else if configured {
                ui.weak("Mic + screenshots · video during waits");
            }
            ui.weak(if configured {
                "OpenAI · Live + Luna charges"
            } else {
                "Set OPENAI_API_KEY or openai_api_key to enable"
            });
        });
        if toggle && started {
            self.end_live();
            self.note("GPT-Live ended");
            return;
        }
        if !configured || !connected {
            return;
        }
        if toggle {
            match Live::start(&self.config.openai_api_key, self.shared.clone()) {
                Ok(live) => self.live = Some(live),
                Err(e) => self.note(format!("GPT-Live: {e}")),
            }
        }
        while let Some(live) = &mut self.live {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
            match live.notices.try_recv() {
                Ok(Notice::Video(sharing)) => live.sharing = sharing,
                Ok(Notice::Ready) => {
                    live.ready = true;
                    if let Some(job) = &self.job {
                        job.attach(live.bridge.clone());
                    }
                    self.note(format!(
                        "GPT-Live connected · Responses delegation · {}",
                        crate::live::MODEL
                    ));
                }
                Ok(Notice::Command { id, prompt }) => {
                    if live.ready && self.frame_size.is_some() {
                        self.start_task(ui.ctx(), prompt, Some(id));
                    } else {
                        let mut bridge = live.bridge.clone();
                        bridge.delegation = Some(id);
                        bridge.reply("No task started. Check the JetKVM video connection.");
                        self.note("GPT-Live: Request skipped. Check the video connection.");
                    }
                }
                Ok(Notice::Missed(reason)) => self.note(format!("GPT-Live: {reason}")),
                Ok(Notice::Stop { id }) => {
                    let mut bridge = live.bridge.clone();
                    bridge.delegation = id;
                    if self.job.is_some() {
                        self.stop_job("Stopped by voice");
                        bridge.reply("Stopped.");
                    } else if bridge.delegation.is_some() {
                        bridge.reply("No task is running.");
                    }
                }
                Ok(Notice::Error(error)) => {
                    self.note(error);
                    self.end_live();
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                    self.end_live();
                }
                Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
            }
        }
    }

    fn controls(&mut self, ui: &mut egui::Ui, connected: bool) {
        if let Some(job) = &mut self.job {
            ui.ctx().request_repaint_after(Duration::from_millis(50));
            self.journal.drain(job);
            if job.logs.is_closed() {
                self.stop_job("");
            } else if !connected {
                self.stop_job("Disconnected");
            }
        }
        let mut switch = self.ai && ui.input(|i| i.key_pressed(egui::Key::Escape));
        egui::Panel::bottom("commands")
            .resizable(false)
            .show(ui, |ui| {
                ui.add_space(4.);
                if self.ai && !switch {
                    self.live_controls(ui, connected);
                }
                ui.horizontal(|ui| {
                    switch |= ui
                        .button(if self.ai {
                            "Switch to Direct (Esc)"
                        } else {
                            "Switch to AI"
                        })
                        .clicked();
                    let running = self.job.is_some();
                    if self.ai {
                        let configured = !self.config.tavily_api_key.trim().is_empty();
                        ui.add_enabled(configured && !running, egui::Checkbox::new(&mut self.web, "Web"))
                            .on_hover_text("Allow the planner to send public search queries and read results via Tavily. Up to six requests per task. Tavily charges separately.")
                            .on_disabled_hover_text(if configured {
                                "Web access can be changed between tasks."
                            } else {
                                "Set tavily_api_key in config.toml or TAVILY_API_KEY and restart to enable web research."
                            });
                    }
                    let width = (ui.available_width() - if running { 114. } else { 68. }).max(40.);
                    let edit = ui.add_enabled(
                        self.ai,
                        egui::TextEdit::singleline(&mut self.prompt)
                            .desired_width(width)
                            .hint_text(if running {
                                "Interrupt with a new command…"
                            } else if self.ai {
                                "Describe a task for the autonomous agent…"
                            } else {
                                "Switch to AI to send a task"
                            }),
                    );
                    let ready = self.ai && (running || self.live.as_ref().is_none_or(|l| l.ready))
                        && connected && self.frame_size.is_some() && !self.prompt.trim().is_empty();
                    let submit = ui.add_enabled(ready, egui::Button::new(if running { "Send" } else { "Run" })).clicked()
                        || (edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)));
                    if running && ui.button("Stop").clicked() {
                        self.stop_job("Stopped");
                        if let Some(live) = &self.live {
                            live.bridge.interrupt();
                            live.bridge.reply("Stopped.");
                        }
                    } else if ready && submit && !switch {
                        let prompt = self.prompt.trim().to_owned();
                        if self.start_task(ui.ctx(), prompt, None) {
                            self.prompt.clear();
                        }
                    }
                });
                ui.add_space(4.);
            });
        if switch {
            self.live = None;
            self.stop_job("Stopped");
            self.release_manual();
            self.ai = !self.ai;
            self.note(if self.ai {
                "AI control"
            } else {
                "Direct control"
            });
        }
        egui::Panel::right("events")
            .default_size(320.)
            .size_range(115.0..=ui.available_width().max(230.) * 0.55)
            .show(ui, |ui| {
                if self.journal.controls(ui, self.job.is_some()) {
                    self.prompt.clear();
                    self.note("Session opened");
                }
                ui.horizontal_wrapped(|ui| {
                    ui.strong("Events · Local time");
                    if ui
                        .small_button("Copy log")
                        .on_hover_text("Copy all loaded events for this session (up to 500)")
                        .clicked()
                    {
                        let lines = self
                            .journal
                            .events
                            .iter()
                            .map(String::as_str)
                            .collect::<Vec<_>>();
                        ui.ctx().copy_text(lines.join("\n"));
                    }
                });
                if let Some(job) = &self.job {
                    ui.label(format!(
                        "Agent running · {:.1} s",
                        job.started.elapsed().as_secs_f32()
                    ));
                }
                ui.separator();
                egui::ScrollArea::vertical()
                    .stick_to_bottom(true)
                    .show(ui, |ui| {
                        for line in &self.journal.events {
                            ui.add(egui::Label::new(line).wrap().selectable(true))
                                .context_menu(|ui| {
                                    if ui.button("Copy event").clicked() {
                                        ui.ctx().copy_text(line.clone());
                                        ui.close();
                                    }
                                });
                        }
                    });
            });
    }

    fn volume_slider(&self, ui: &mut egui::Ui, sound: bool) -> egui::Response {
        let audio = &self.shared.audio;
        let mut volume = audio.volume();
        let slider = ui
            .add_enabled(
                sound,
                egui::Slider::new(&mut volume, 0..=100)
                    .show_value(false)
                    .trailing_fill(true),
            )
            .on_hover_text("JetKVM playback volume on this computer");
        ui.monospace(format!("{volume:>3}%"));
        if slider.changed() {
            audio.set_volume(volume);
        }
        // Apply every movement, but write to disk only when the drag ends.
        if slider.drag_stopped() || (slider.changed() && !slider.dragged()) {
            if let Err(e) = self.journal.history.save_volume(volume) {
                tracing::warn!("Could not save JetKVM volume: {e}");
            }
        }
        slider
    }

    fn send_keyboard(&self) {
        let _ = self.input_tx.send(InputEvent::Keyboard {
            modifier: self.modifiers,
            keys: self.held_keys.clone(),
        });
    }
}

impl eframe::App for RemoteApp {
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] {
        visuals.panel_fill.to_normalized_gamma_f32()
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ctx = ui.ctx().clone();
        let status = self.shared.status.lock().unwrap().clone();
        let connected = self.shared.connected.load(Ordering::Relaxed);

        let diagnostic = self.shared.video_diagnostic.lock().unwrap().take();
        if let Some(line) = diagnostic {
            self.note(line);
        }
        let video = connected.then(|| self.shared.video_health());
        let live = video == Some(VideoHealth::Live);
        if video != self.video_health {
            self.video_health = video;
            if !live {
                self.live = None;
                self.stop_job(if connected {
                    "Video unavailable"
                } else {
                    "Disconnected"
                });
                self.release_manual();
                self.texture = None;
                self.frame_size = None;
            }
            self.note(match video {
                Some(VideoHealth::Live) => "Video live",
                Some(VideoHealth::Waiting) => "Control connected · waiting for video",
                Some(VideoHealth::Stalled) => "Video stalled · requesting a keyframe",
                None => "Disconnected · reconnecting",
            });
        }
        let was_ai = self.ai;
        self.controls(ui, live);
        let mut volume_drag = false;
        let mut volume_focus = false;
        egui::Panel::top("status").show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.strong(if self.ai {
                    "AI control"
                } else {
                    "Direct control"
                });
                ui.separator();
                let audio = &self.shared.audio;
                let (label, description) = audio.status();
                let mut sound = !audio.muted.load(Ordering::Relaxed);
                if connected && audio.can_enable() {
                    if ui.small_button(label).on_hover_text(description).clicked() {
                        let _ = self.input_tx.send(InputEvent::EnableAudio);
                    }
                } else if ui
                    .checkbox(&mut sound, label)
                    .on_hover_text(description)
                    .changed()
                {
                    audio.muted.store(!sound, Ordering::Relaxed);
                }
                let slider = self.volume_slider(ui, sound);
                volume_drag = slider.dragged() || slider.drag_stopped();
                volume_focus = slider.has_focus();
                ui.separator();
                if live {
                    ui.colored_label(Color32::from_rgb(90, 200, 90), "Connected");
                    if ui
                        .small_button("Test cursor")
                        .on_hover_text(
                            "Preview the local click ring without sending input to JetKVM",
                        )
                        .clicked()
                    {
                        self.cursor
                            .preview(self.position, std::time::Instant::now());
                    }
                } else {
                    ui.colored_label(
                        Color32::from_rgb(230, 170, 70),
                        if connected {
                            "No video"
                        } else {
                            "Disconnected"
                        },
                    );
                }
                ui.add(egui::Label::new(&status).truncate())
                    .on_hover_text(status);
            });
        });

        // Upload the newest decoded frame as a texture when a new frame arrived.
        let generation = self.shared.frame_gen.load(Ordering::Acquire);
        if live && (generation != self.texture_gen || self.texture.is_none()) {
            let frame = self.shared.frame.lock().unwrap().clone();
            if let Some(frame) = frame {
                let image =
                    ColorImage::from_rgba_unmultiplied([frame.width, frame.height], &frame.rgba);
                let size = (frame.width, frame.height);
                match &mut self.texture {
                    // Reuse the texture. Creating a new texture for every frame
                    // leaks GPU textures and floods Mesa with errors.
                    Some(texture) if self.frame_size == Some(size) => {
                        texture.set(image, TextureOptions::LINEAR);
                    }
                    _ => {
                        self.texture = Some(ui.ctx().load_texture(
                            "video",
                            image,
                            TextureOptions::LINEAR,
                        ));
                        self.frame_size = Some(size);
                    }
                }
                self.texture_gen = generation;
            }
        }

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::BLACK))
            .show(ui, |ui| {
                let area = ui.max_rect();
                if let (Some(texture), Some((fw, fh))) = (&self.texture, self.frame_size) {
                    let available = area.size();
                    let scale = (available.x / fw as f32).min(available.y / fh as f32);
                    let size = Vec2::new(fw as f32 * scale, fh as f32 * scale);
                    let rect = Rect::from_center_size(area.center(), size);
                    ui.painter().image(
                        texture.id(),
                        rect,
                        Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    self.video_rect = rect;
                    if connected {
                        let now = std::time::Instant::now();
                        let trace = self.shared.cursor.lock().unwrap().snapshot(now);
                        self.cursor.paint(ui, rect, trace, self.ai, now);
                    }
                } else {
                    self.video_rect = Rect::NOTHING;
                    ui.painter().text(
                        area.center(),
                        egui::Align2::CENTER_CENTER,
                        if video == Some(VideoHealth::Stalled) {
                            "Video stalled · recovering…"
                        } else {
                            "Waiting for video…"
                        },
                        egui::FontId::proportional(18.0),
                        Color32::GRAY,
                    );
                }
            });

        // Never forward prompt keystrokes or the events that switched modes.
        if self.ai || was_ai || !live {
            return;
        }
        // Send local keyboard and mouse events to the remote computer.
        let events = ctx.input(|i| i.events.clone());
        if !events.is_empty() {
            tracing::debug!(count = events.len(), "ui input events");
        }

        // Keep local selection shortcuts (including Cmd on macOS) off the KVM.
        // Always allow releases for keys already held on the remote computer.
        let selecting = ctx
            .plugin::<egui::text_selection::LabelSelectionState>()
            .lock()
            .has_selection();
        for event in events {
            match event {
                // A local volume drag may extend down into the video.
                Event::PointerMoved(_) | Event::PointerButton { .. }
                    if volume_drag && self.buttons == 0 =>
                {
                    continue
                }
                Event::Key {
                    key: egui::Key::ArrowLeft | egui::Key::ArrowRight,
                    pressed: true,
                    ..
                } if volume_focus => continue,
                Event::Key { .. } | Event::ModifiersChanged(_)
                    if selecting && self.held_keys.is_empty() && self.modifiers == 0 =>
                {
                    continue
                }
                Event::Key {
                    key,
                    pressed,
                    repeat,
                    modifiers,
                    ..
                } => {
                    let mut changed = false;
                    let bits = keymap::modifiers_bits(&modifiers);
                    if bits != self.modifiers {
                        self.modifiers = bits;
                        changed = true;
                    }
                    if repeat {
                        if changed && connected {
                            self.send_keyboard();
                        }
                        continue;
                    }
                    if let Some(code) = keymap::hid_usage(key) {
                        if pressed {
                            if !self.held_keys.contains(&code) && self.held_keys.len() < 6 {
                                self.held_keys.push(code);
                                changed = true;
                            }
                        } else {
                            let before = self.held_keys.len();
                            self.held_keys.retain(|&k| k != code);
                            if self.held_keys.len() != before {
                                changed = true;
                            }
                        }
                    }
                    // Send each state change now. egui can put a key press and
                    // its release into the same frame batch; sending only after
                    // the loop would lose that key press.
                    if changed && connected {
                        self.send_keyboard();
                    }
                }
                Event::ModifiersChanged(modifiers) => {
                    let bits = keymap::modifiers_bits(&modifiers);
                    if bits != self.modifiers {
                        self.modifiers = bits;
                        if connected {
                            self.send_keyboard();
                        }
                    }
                }
                Event::PointerMoved(pos) => {
                    self.last_pointer = Some(pos);
                    if connected && (self.video_rect.contains(pos) || self.buttons != 0) {
                        self.send_mouse(pos, self.buttons);
                    }
                }
                Event::PointerButton {
                    pos,
                    button,
                    pressed,
                    ..
                } => {
                    let bit = match button {
                        PointerButton::Primary => 0x01,
                        PointerButton::Secondary => 0x02,
                        PointerButton::Middle => 0x04,
                        _ => 0,
                    };
                    if bit == 0 || (self.buttons & bit != 0) == pressed {
                        continue;
                    }
                    if self.video_rect.contains(pos) || self.buttons != 0 {
                        if pressed {
                            self.buttons |= bit;
                        } else {
                            self.buttons &= !bit;
                        }
                        self.last_pointer = Some(pos);
                        if connected {
                            self.send_mouse(pos, self.buttons);
                        }
                    }
                }
                Event::MouseWheel { unit, delta, .. } => {
                    let over_video = self
                        .last_pointer
                        .map(|p| self.video_rect.contains(p))
                        .unwrap_or(false);
                    if !connected || !over_video {
                        continue;
                    }
                    let steps_y = match unit {
                        MouseWheelUnit::Line => delta.y.round() as i32,
                        MouseWheelUnit::Page if delta.y == 0. => 0,
                        MouseWheelUnit::Page => delta.y.signum() as i32,
                        MouseWheelUnit::Point => {
                            self.scroll_acc += delta.y;
                            let steps = (self.scroll_acc / 40.0).trunc() as i32;
                            self.scroll_acc -= steps as f32 * 40.0;
                            steps
                        }
                    };
                    // f32::signum(+0.0) is +1, not zero. Never inject a
                    // horizontal wheel tick on a vertical scroll.
                    let steps_x = if delta.x == 0. {
                        0
                    } else {
                        delta.x.signum() as i32
                    };
                    let y = steps_y.clamp(-5, 5) as i16;
                    let x = steps_x.clamp(-5, 5) as i16;
                    if x != 0 || y != 0 {
                        let _ = self.input_tx.send(InputEvent::Wheel { x, y });
                    }
                }
                Event::WindowFocused(false) => {
                    self.release_manual();
                }
                _ => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::jetkvm::VideoFrame;
    use eframe::App;
    use std::time::Instant;

    #[test]
    fn idle_voice_status_does_not_start_a_task() {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let history =
            History::init(rusqlite::Connection::open_in_memory().unwrap(), "fake").unwrap();
        let mut app = RemoteApp::new(Arc::new(Shared::new()), tx, Config::default(), history);
        let (live, _events) = Live::simulated();
        app.live = Some(live);
        assert!(!app.start_task(
            &Default::default(),
            "I don't see you do anything.".into(),
            Some("id".into())
        ));
        assert!(app.job.is_none() && rx.try_recv().is_err());
        assert!(!RemoteApp::status_question(
            "What are you doing? Open the game."
        ));
    }

    #[test]
    fn shortcut_ends_live_once_and_never_forwards_to_jetkvm() {
        let shared = Arc::new(Shared::new());
        shared.connected.store(true, Ordering::Relaxed);
        *shared.frame.lock().unwrap() = Some(Arc::new(VideoFrame {
            width: 160,
            height: 90,
            rgba: vec![0; 160 * 90 * 4],
            decoded_at: Instant::now(),
        }));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let cfg = Config {
            openai_api_key: "test".into(),
            ..Default::default()
        };
        let history =
            History::init(rusqlite::Connection::open_in_memory().unwrap(), "fake").unwrap();
        let mut app = RemoteApp::new(shared, tx, cfg, history);
        app.ai = true;
        let (live, notices) = Live::simulated();
        app.live = Some(live);
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut press = |key, pressed| {
            let modifiers = egui::Modifiers::COMMAND | egui::Modifiers::SHIFT;
            let raw = egui::RawInput {
                events: vec![Event::Key {
                    key,
                    physical_key: None,
                    pressed,
                    repeat: false,
                    modifiers,
                }],
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280., 720.))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw, |ui| app.ui(ui, &mut frame));
            output.textures_delta.clear();
            app.live.is_some()
        };
        assert!(!press(egui::Key::M, true));
        assert!(notices.is_closed());
        assert!(!press(egui::Key::M, true), "held key toggled twice");
        press(egui::Key::M, false);
        press(egui::Key::Escape, true);
        assert!(app.live.is_none() && !app.ai);
        assert!(rx.try_recv().is_err());
    }

    // Run the real viewer with an in-memory sink, including egui redraws.
    fn viewer() -> impl FnMut(Vec<Event>) -> Vec<(u16, u16, u8)> {
        viewer_with(Arc::new(Shared::new()))
    }

    fn viewer_with(shared: Arc<Shared>) -> impl FnMut(Vec<Event>) -> Vec<(u16, u16, u8)> {
        shared.connected.store(true, Ordering::Relaxed);
        *shared.frame.lock().unwrap() = Some(Arc::new(VideoFrame {
            width: 160,
            height: 90,
            rgba: vec![0; 160 * 90 * 4],
            decoded_at: Instant::now(),
        }));
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let history =
            History::init(rusqlite::Connection::open_in_memory().unwrap(), "fake").unwrap();
        let mut app = RemoteApp::new(shared, tx, Config::default(), history);
        let ctx = egui::Context::default();
        let mut frame = eframe::Frame::_new_kittest();
        let mut run = move |events| {
            let raw = egui::RawInput {
                events,
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(1280., 720.))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(raw, |ui| {
                app.ui(ui, &mut frame);
                if ui.ctx().current_pass_index() == 0 {
                    ui.ctx().request_discard("test redraw");
                }
            });
            output.textures_delta.clear();
            let mut reports = vec![];
            while let Ok(event) = rx.try_recv() {
                let InputEvent::AbsMouse { x, y, buttons } = event else {
                    panic!("unexpected input")
                };
                reports.push((x, y, buttons));
            }
            reports
        };
        // Let egui measure the toolbars before mapping the first pointer.
        assert!(run(vec![]).is_empty());
        run
    }

    fn mac_button(pos: Pos2, button: PointerButton, pressed: bool) -> Vec<Event> {
        vec![
            Event::PointerMoved(pos),
            Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: Default::default(),
            },
        ]
    }

    #[test]
    fn volume_drag_into_video_stays_local() {
        let shared = Arc::new(Shared::new());
        let mut run = viewer_with(shared.clone());
        // The slider is beside "Audio waiting" in the default toolbar.
        let start = Pos2::new(250., 12.);
        let end = Pos2::new(225., 250.);
        assert!(run(mac_button(start, PointerButton::Primary, true)).is_empty());
        let level = shared.audio.volume();
        assert!(
            (1..100).contains(&level),
            "expected a partial volume, got {level}"
        );
        assert!(run(vec![Event::PointerMoved(end)]).is_empty());
        assert!(shared.audio.volume() < level);
        assert!(run(mac_button(end, PointerButton::Primary, false)).is_empty());
        assert_eq!(run(vec![Event::PointerMoved(end)]).len(), 1);
    }

    #[test]
    fn mac_click_has_one_press_and_one_release_even_across_redraws() {
        let mut run = viewer();
        let pos = Pos2::new(460., 330.);
        let (x, y, _) = run(vec![Event::PointerMoved(pos)])[0];
        let down = mac_button(pos, PointerButton::Primary, true);
        let up = mac_button(pos, PointerButton::Primary, false);
        assert_eq!(run(down.clone()), [(x, y, 1)]);
        assert!(run(down.clone()).is_empty());
        assert_eq!(run(up.clone()), [(x, y, 0)]);
        assert!(run(up.clone()).is_empty());
        let click = [down, up].concat();
        assert_eq!(run(click.clone()), [(x, y, 1), (x, y, 0)]);
        assert_eq!(
            run([click.clone(), click].concat()),
            [(x, y, 1), (x, y, 0), (x, y, 1), (x, y, 0)]
        );
    }

    #[test]
    fn drags_keep_motion_and_button_changes_and_release_on_focus_loss() {
        let mut run = viewer();
        let start = Pos2::new(450., 330.);
        let end = Pos2::new(660., 310.);
        let (x, y, _) = run(vec![Event::PointerMoved(start)])[0];
        assert_eq!(
            run(mac_button(start, PointerButton::Primary, true)),
            [(x, y, 1)]
        );
        let moves = run(vec![Event::PointerMoved(end), Event::PointerMoved(end)]);
        assert_eq!(moves.len(), 1);
        let (a, b, buttons) = moves[0];
        assert_ne!((a, b), (x, y));
        assert_eq!(buttons, 1);
        assert_eq!(
            run(mac_button(end, PointerButton::Secondary, true)),
            [(a, b, 3)]
        );
        assert_eq!(
            run(mac_button(end, PointerButton::Primary, false)),
            [(a, b, 2)]
        );
        assert_eq!(run(vec![Event::WindowFocused(false)]), [(a, b, 0)]);
        assert_eq!(run(vec![Event::PointerMoved(end)]), [(a, b, 0)]);
        assert!(run(mac_button(end, PointerButton::Secondary, false)).is_empty());
    }
}
