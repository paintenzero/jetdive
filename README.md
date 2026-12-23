# JetKVM Remote

A basic JetKVM remote control client for desktop Linux, written in Rust.

It connects to the JetKVM over WebRTC, decodes the H.264 video stream and
shows it in a window. Keyboard, mouse buttons, pointer movement and the
mouse wheel are sent back to the target computer over the WebRTC `rpc`
data channel as JSON-RPC calls.

## Requirements

- Recent stable Rust and the SQLite 3 development library (`pkg-config sqlite3`).
- A JetKVM running firmware 0.5.12 or newer (Mini: 0.5.25 or newer).
- Linux desktop with Wayland or X11 (uses eframe/egui with OpenGL).
- A C++ compiler and `make`. OpenH264 is compiled from source by the
  `openh264` crate.

## Build and run

```sh
cargo build --release
cp config.toml.example config.toml   # if you do not have config.toml yet
$EDITOR config.toml                  # set the JetKVM URL
./target/release/jetkvm-remote
```

Use another config file with `--config path/to/config.toml`. Run `jetkvm-remote --version` to check the build.

The local cursor overlay shows where mouse reports are sent, not a cursor position
read back from the target OS. Each press leaves a ring for 0.5 seconds (cyan for
left, amber for right). In AI mode the pointer starts at the estimated screen
center until the first mouse report. **Test cursor** previews the ring locally
without sending a click. The overlay isn't included in frames sent to AI.

## Autonomous AI control

The app starts in **Direct control**. Once video is live, choose **Switch to AI**,
describe a task (e.g. `Open Notepad and write a haiku about snow`) and press
**Enter** or **Run**. The agent operates without confirmation, including for
irreversible actions. Supervise it: models can misread a screen or follow
misleading content. **Stop** cancels the task; **Esc** also returns to Direct.
Both release held keys and mouse buttons. Local input isn't forwarded in AI mode.

Each step sends the task, selected history, learned tips, recent actions and a
fresh JPEG of the remote display to the configured vision model via OpenAI-style
`POST /chat/completions`. Each turn requires exactly one native function call
(`keys`, `type`, `mouse`, `scroll`, `wait`, `finish`, or `blocked`). Assistant text is never
parsed as an action. The model decides the OS (Windows if uncertain) and
chooses a validated keyboard shortcut sequence, US ASCII text, a mouse gesture,
a wait, or a final result. Keyboard reports go directly to JetKVM. For mouse
steps only, the planner selects one gesture (`left_click`, `right_click`,
`double_click`, `hover`, or `drag`), a short visible target (aim for 1–4 words,
maximum 8), and optionally an exact label and screen region. The app supplies
the verb and quotes the label: `Click the "Apply" button`. For similar targets,
use one visible landmark, e.g. `Click the checkbox beside "Audio"`. For scene navigation, each waypoint gets its own screenshot and
click. The button and screen direction are independent: a left click can target
`upper_right`. A press outside a specified region is rejected before dispatch.
The event log distinguishes **Goal** (planner context) from **Dexter** (the exact
gesture instruction). Dexter v106 receives full-size JPEGs, a short instruction and estimated
pointer state (last command or initially center). Its connection can be reused
within the task. A single click ends on release; explicit double clicks allow
two releases. Duplicate reports and idle motion under 1.5 remote pixels are
filtered without dropping button transitions, precise drags or wheel ticks.
The event panel shows remote pixel positions, not raw HID units. If four
prediction batches in a row make no meaningful progress, or twelve arrive
without a press or scroll, Dexter stops and returns control to the planner.
A hover never triggers an inferred click. After two consecutive stalls the
agent must use the keyboard or stop instead of repeating the same mouse step.

For `scroll`, Dexter only positions the pointer over the requested panel. The
app then sends 1–8 vertical HID wheel ticks (default 4) without clicking. The
log shows the wheel direction, tick count and position. Mouse hover does not
transfer keyboard focus: if the panel doesn't move, the agent is instructed
to focus a safe empty area before trying PageDown or PageUp. The input log
records sent reports, not a guarantee that the target app acted on them.

After acting, the agent checks fresh video for changes and asks
for an alternative if a sequence would repeat on the same screens. On Windows,
the model is instructed to prefer keyboard search for launching apps. The UI shows steps, UTC times, inference/round-trip latency, total tokens
and provider-reported cost when available. `ws://` is unencrypted: use only on
a trusted network. Keep `config.toml` private.

### LLM usage and cost

In the right panel, select **Task** (current or most recent prompt), **Session**,
or **All sessions** for this JetKVM URL. The tracker stores one row per received
LLM response in SQLite, including retries with invalid actions. The event log
shows each call's latency, tokens and cost. Cached and reasoning tokens are
subsets, not additional usage. Tracking starts with this version; it doesn't
backfill old logs or include requests cancelled before a response arrives.

Provider-reported `usage.cost` takes precedence, including zero. For APIs without
prices, optionally configure both rates below. `~` marks estimates (flat input
and output rates, ignoring discounts). Unknown costs aren't counted as free;
**partial** means some replies were missing data. Dexter is not included.

### Sessions and best practices

The last session reopens on startup without resuming automation. Use **New**
for a separate conversation or select an old session for follow-up tasks. The
agent receives up to 24 recent task/result events and 12 steps, not the entire
journal. On success after changing approaches it can save a tip describing the
situation, failed technique and working alternative. The newest 24 tips are
shared across sessions for that JetKVM URL. Review them under **Best practices**;
**Forget** removes a tip from future retrieval, not historical log entries.

SQLite stores sessions and logs in `$XDG_STATE_HOME/jetkvm-remote/history.sqlite3`
(default `~/.local/state/jetkvm-remote/history.sqlite3`). The panel shows the
last 500 events. No screenshots are stored locally. Logs are plaintext and can
contain sensitive prompts, action descriptions and model responses. Close the
app before copying or removing the state directory, including SQLite sidecars.

`cargo test` runs offline checks. `cargo test live_agent -- --ignored --nocapture`
uses the configured providers (may incur charges) with a synthetic screen and
mock HID receiver, never the real JetKVM.

## Configuration (`config.toml`)

| Key | Default | Meaning |
| --- | --- | --- |
| `url` | `http://jetkvm.local` | Base URL of the JetKVM. No trailing slash. |
| `password` | `""` | Local web-interface password. Empty if no password is set. |
| `dexter_url` | `ws://192.168.2.50:8765/ws` | Dexter-1 WebSocket endpoint. |
| `dexter_api_key` | `""` | Optional bearer token; `DEXTER_API_KEY` overrides it. |
| `llm_base_url` | `https://openrouter.ai/api/v1` | Chat API base, without `/chat/completions`. |
| `llm_model` | `meta/muse-ember-1.1` | Vision model supporting image data URLs and required native tool calls. |
| `llm_api_key` | `""` | Optional bearer token; `LLM_API_KEY` overrides it. |
| `llm_input_usd_per_million` | unset | Optional fallback price per million input tokens. |
| `llm_output_usd_per_million` | unset | Optional fallback price per million output tokens. |
| `agent_max_steps` | `50` | Maximum model calls per task. |
| `agent_timeout_seconds` | `300` | Overall timeout; individual mouse actions have a 45-second limit. |
| `agent_screenshot_width` | `1440` | Maximum image width sent to the LLM. |
| `agent_settle_ms` | `450` | Delay after input before observing the screen. |
| `window_title` | `JetKVM Remote` | Window title. |
| `window_width` | `1280` | Initial window width. |
| `window_height` | `720` | Initial window height. |
| `accept_invalid_certs` | `false` | Accept self-signed TLS certificates for `https://` URLs. |
| `reconnect_delay_ms` | `3000` | Delay before reconnecting after a disconnect. |

## How it works

1. If `password` is set, it calls `POST /auth/login-local` and keeps the
   `authToken` cookie.
2. It opens the signaling WebSocket at `/webrtc/signaling/client`, sends an
   SDP offer with a receive-only H.264 video transceiver and a reliable data
   channel named `rpc`. If the WebSocket fails, it falls back to the legacy
   `POST /webrtc/session` endpoint.
3. Incoming RTP packets are depacketized (RFC 6184: single NAL, STAP-A,
   FU-A) and passed to a separate decode task. This keeps the RTP queue empty
   and avoids packet drops during large keyframes. Frames are decoded with
   OpenH264 and published to the window at about 30 fps. The client sends RTCP
   PLI requests until the first keyframe arrives, and again after a lost RTP
   packet or a decode error, so the stream recovers quickly.
   The RGBA texture is reused; the client does not allocate a new texture for
   every frame.
4. Input is sent as JSON-RPC 2.0 text messages on the `rpc` data channel:
   - `keyboardReport` (`modifier`, `keys` with USB HID usage codes)
   - `absMouseReport` (`x`, `y` in 0..32767, `buttons` bitmask)
   - `wheelReport` (`wheelY`, `wheelX`)

The device only chooses H.264 when the offer does not contain H.265, so the
client registers H.264 only.

The control channel can open several seconds before the first video frame.
The client requests a keyframe after one second without new video. After two
seconds it marks the stream stalled, clears the frozen display and stops active
AI input. The receiver requests a 4 MiB UDP buffer, reorders packets for up to
25 ms, discards broken frames, and limits the decoder queue to 12 frames. During
recovery it can restart OpenH264 on a self-contained keyframe without dropping
control. The event journal records HDMI state, packet counts, losses, decoder
errors and queue drops at recovery and timeout.

The client reconnects after 15 seconds without fresh video, after 18 seconds
without an initial frame, or if the track ends. It waits while HDMI explicitly
reports no signal and allows another 18 seconds when the signal returns.
A stopped task does not automatically resume.

To check video without opening a window, close other clients and run
`cargo test live_video -- --ignored --nocapture`. This connects to the configured
JetKVM and prints connection, packet and frame counters without sending HID
input or saving screenshots.

## Notes and limits

- WebSocket signaling without TLS (`ws://`) works out of the box. With an
  `https://` URL the WebSocket path has no TLS support in this build and the
  client uses the legacy HTTP signaling endpoint instead, which needs the
  device to be able to reach this computer directly (same LAN).
- Only H.264 video is supported. Audio is not requested or played.
- Absolute mouse coordinates map to the whole video picture. If the target
  has letterbox bars, the pointer may be slightly off near the edges.
- The keyboard sends USB HID usage codes for a US layout. The target
  operating system applies its own layout. The Super/Windows key is not sent
  as a modifier.
- The video is decoded at the stream rate (60 fps) but shown in the window at
  about 30 fps to keep CPU load low.
- The window asks for an alpha channel on purpose (`with_transparent(true)`).
  A fully opaque fullscreen window lets Hyprland try direct scanout. On this
  Raspberry Pi (Mesa/V3D) with `render:direct_scanout = 1`, that made the
  display go black in fullscreen while the app kept drawing: Hyprland
  reconfigured its swapchain and modeset the panel every frame. With the
  transparent window the compositor always composites the window.
- Tested against a physical JetKVM v2 (firmware 0.5.13): video, fullscreen,
  keyboard input, and the RPC data channel.
