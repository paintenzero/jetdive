# JetKVM Remote

A JetKVM remote control client for macOS and desktop Linux, written in Rust.

It connects to the JetKVM over WebRTC, decodes the H.264 video stream and
shows it in a window. It plays JetKVM audio through the default local output.
Keyboard and mouse input travel over WebRTC. In Direct mode, the viewer
skips identical pointer reports while preserving each press and release,
including fast double-clicks and drags.

## Requirements

- Recent stable Rust and the SQLite 3 development library (`pkg-config sqlite3`).
- A JetKVM running firmware 0.5.12 or newer (Mini: 0.5.25 or newer).
- macOS with CoreAudio or Linux with Wayland or X11 and ALSA development
  headers (`libasound2-dev` on Debian or Ubuntu).
- A C++ compiler, CMake and `make` for the Opus and OpenH264 codecs.

## Build and run

```sh
cargo build --release
cp config.toml.example config.toml   # if you do not have config.toml yet
$EDITOR config.toml                  # set the JetKVM URL
./target/release/jetkvm-remote
```

Use another config file with `--config path/to/config.toml`. Run `jetkvm-remote --version` to check the build.

On macOS, run `./macos/package.sh` to build and ad hoc sign
`target/release/JetKVM Remote.app` with the microphone permission description.
The launcher looks for `config.toml` in the project root or beside the app.

The local cursor overlay shows where mouse reports are sent, not a cursor position
read back from the target OS. Each press leaves a ring for 0.5 seconds (cyan for
left, amber for right). In AI mode the pointer starts at the estimated screen
center until the first mouse report. **Test cursor** previews the ring locally
without sending a click. The overlay isn't included in frames sent to AI.

### Sound and event logs

If the top bar shows **Enable audio**, click it to turn on streaming for
connected clients. JetKVM saves this setting. Once enabled, the **Audio**
checkbox mutes or unmutes playback on this computer only. The slider beside
it adjusts JetKVM sound from 0% to 100%. The viewer remembers this level
for each JetKVM address. Muting preserves the selected level. The slider
leaves system volume, microphone input and AI voice playback unchanged.

If you see **USB Audio off** or **No audio track**, check the
[JetKVM audio settings](https://jetkvm.com/changelog/jetkvm-0.5.9).
Allow USB Audio under USB Devices, enable streaming and reconnect.
If **Audio waiting** persists, check that the remote computer sends sound to
JetKVM's USB audio output. The client never grants USB permissions. The local
microphone is controlled separately in AI mode.

Event timestamps use the viewer computer's local time, including the offset
that applied when each saved event occurred. Drag across text and press
**Cmd+C** on macOS or **Ctrl+C** on Linux. Right-click a line for **Copy event**.
**Copy log** copies up to 500 loaded events from the selected session.

## Autonomous AI control

The app starts in **Direct control**. Once video is live, choose **Switch to AI**,
describe a task (e.g. `Open Notepad and write a haiku about snow`) and press
**Enter** or **Run**. The agent operates without confirmation, including for
irreversible actions. Supervise it: models can misread a screen or follow
misleading content. **Stop** cancels the task; **Esc** also returns to Direct.
Both release held keys and mouse buttons. Local input isn't forwarded in AI mode.

While the planner is running, type a correction and press **Send** or **Enter**.
A new command interrupts the current action, including typing, dragging, a
Dexter prediction, web research or a pending model response. The app drops
queued input from the old command, releases held keys and buttons and checks a
fresh frame. The latest command becomes the active task. Earlier requests
provide context for compatible follow-ups. The app cannot undo input already
sent to JetKVM. Releasing a drag can drop the item at its current position.

Tasks have no overall time limit. The app ignores `agent_timeout_seconds` in
older configurations. The step limit and individual request timeouts still
apply, including a 45-second timeout for each mouse action.

Each step sends the task, selected history, learned tips, recent actions and a
fresh JPEG of the remote display to the configured vision model via OpenAI-style
`POST /chat/completions`. Each turn requires exactly one native function call
(`keys`, `type`, `mouse`, `scroll`, `wait` or `wait_until`, `finish`, `blocked`, or an available
web tool). Assistant text is never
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

For drags, Dexter locates the source and destination in separate previews.
Neither preview sends mouse input. Each requires a predicted press. The
client rejects a changed layout, a source outside its requested region, or
points closer than 1% of the shorter screen dimension (minimum 8 pixels).
It then moves to the source, holds the left button along a straight path,
and releases at the destination. The log shows both points. The planner
checks the game or app for the actual effect after the gesture. In interfaces
that support click-to-place it can select and place in separate steps.

For small or ambiguous controls, the planner can mark a `target_box` for a
left click or drag and a `destination_box` for a drag. Each is a visible
rectangle in thousandths of the full screen, ordered left, top, right, bottom.
Dexter sees a magnified view with context around the rectangle. The app maps
the predicted press back to the full display and rejects misses before sending
input. These previews leave the displayed video unchanged.

After a missed location the planner can explicitly request `drag_centers`
for a drag between two clearly visible objects. This uses the centers of the
planner's boxes directly and logs the choice. It requires two separate,
non-overlapping boxes, each at most 18% of the screen width and 20% of its
height. A changed layout or a source outside its requested region cancels
the gesture. A failed Dexter prediction never triggers this automatically.

If Dexter's network connection times out or fails, the event log shows
**Dexter unavailable**. The next planner step can use keyboard shortcuts or
explicitly request a left click with `click_center` on a clearly visible,
safe target. This uses the same box size and region limits as a center
drag. The app compares the target and its center with the latest frame.
It can tolerate background animation when the surrounding controls stay
stable. Two consecutive rejected gestures pause the mouse until the planner
uses the keyboard. The app never replays the failed click. Right clicks, double
clicks, hovering and wheel scrolling require Dexter. Each new task tries
Dexter again on its first ordinary mouse action. If failures persist, check
that the service is running and reachable at `dexter_url` from the Mac.

Drags and mouse actions marked `animated` wait at least 2.2 seconds before
the next observation. After two consecutive attempts with the same mouse
gesture and no substantial visual change, the planner must change methods.

For `scroll`, Dexter only positions the pointer over the requested panel. The
app then sends 1–8 vertical HID wheel ticks (default 4) without clicking. The
log shows the wheel direction, tick count and position. Mouse hover does not
transfer keyboard focus: if the panel doesn't move, the agent is instructed
to focus a safe empty area before trying PageDown or PageUp. The input log
records sent reports, not a guarantee that the target app acted on them.

After acting, the agent checks fresh video for changes and asks
for an alternative if a sequence would repeat on the same screens. On Windows,
the model is instructed to prefer keyboard search for launching apps. The UI shows steps, local times, inference/round-trip latency, total tokens
and provider-reported cost when available. `ws://` is unencrypted: use only on
a trusted network. Keep `config.toml` private.

### GPT-Live voice and visual waits

Set `openai_api_key` in your private `config.toml` or export `OPENAI_API_KEY`
before launching. Use an OpenAI project key with access to
[GPT-Live-1.2](https://developers.openai.com/api/docs/models/gpt-live-1.2)
and `gpt-6-luna`. Live starts disconnected. GPT-Live handles speech and uses
[native Responses delegation](https://developers.openai.com/api/docs/guides/live-delegation)
to let Luna plan each spoken desktop task. Typed commands use `llm_model`,
including when Live is connected.

1. Switch to **AI** with JetKVM video connected. Click **Start Live** or
   press **⌘⇧M** on Mac (**Ctrl+Shift+M** on Linux) in the focused app.
   Allow microphone access if prompted. Live enables microphone commands,
   spoken replies and video during visual waits together.
2. Wait for **Listening**, then speak normally. No wake word is required.
   Try “Wait for the End Turn button to turn yellow, then tell me what I can play.”
3. Check **Planner running** or **Planner idle** beside the button. In Events,
   **You:** marks a new request and **Follow-up:** confirms the running
   planner received a correction. Say “Stop”, “Cancel that” or “Stop Dexter”
   to halt the task and keep Live connected. To change direction, say something
   like “Don't play that card. End the turn instead.” A new command interrupts
   the current action immediately after the app recognizes the request.
4. Click **End Live** or use the same shortcut to release the microphone and
   close the billed connection. Ending Live stops voice tasks. Typed tasks
   can continue. **Esc** ends both and returns to Direct. Losing video also
   ends both.

After `inspect_desktop` matches a fresh spoken request, Luna receives a JetKVM
screenshot. It chooses one tool per step. The app validates and runs each tool
using the same keyboard, Dexter, progress checks and Web permissions as typed
tasks. Each result includes an updated screenshot, scaled down as needed to
fit the WebRTC data channel. Luna calls `finish` or `blocked` to end the task.
The Events panel shows the model and each step.

The app asks GPT-Live to stay silent until it receives a result. If speech arrives
without a planner request, the app reminds GPT-Live once. Speech alone cannot
start a task without a Live delegation. The app also recognizes standalone
English stop phrases locally from the microphone transcript if delegation
is delayed. This can only cancel work. Voice recognition takes time, so use
the **Stop** button for the fastest cancellation. If matching fails, check
Events and repeat the command or type it.

For a check specific to the remote computer, ask the planner to use its
browser, for example “Check the public IP in the browser.” This uses the
remote desktop even when **Web** is off. Tavily is for general research.
The result can appear in the local journal and in spoken replies.

When Live is connected, the planner calls
`wait_until` with a visible condition. The app streams the same JetKVM feed
at four frames per second over [WebRTC](https://developers.openai.com/api/docs/guides/voice-webrtc?api=live)
only during that wait. It sends no webcam or direct game audio. A Live
notification wakes the planner to verify a fresh frame. If no notification
arrives within 15 seconds, the planner checks again. Without Live the planner
uses timed waits. Brief settling delays after physical input still apply.

Use headphones to reduce feedback. While listening, nearby speech can trigger
actions. The app sends microphone audio, screenshots for voice task steps,
video during visual waits and planner results to OpenAI. It requests `store: false` and keeps no local audio recordings.
It saves accepted command text in the local journal. Live can paraphrase
answers. [Live session charges](https://developers.openai.com/api/docs/pricing#live-session-duration)
apply while connected. Luna Responses calls incur separate charges. The
usage panel tracks the configured Chat Completions planner only.

### Web research with Tavily

Set `tavily_api_key` in your private `config.toml` or set the `TAVILY_API_KEY`
environment variable before starting the app. In AI mode, **Web** starts checked
when a key is present. Uncheck it before running a task to disable Tavily.
The agent still needs a connected JetKVM with live video.

Try asking “Look up current Hearthstone Standard Mage builds. Read two guides,
compare their opening strategies, and cite the sources. Don't control the game.”
For gameplay, try “Check how targeting works in the Hearthstone tutorial, then
use that information to play the next turn.”

The planner can use [Tavily Search](https://docs.tavily.com/documentation/api-reference/endpoint/search)
(`web_search`) for up to four results per query. It can then use
[Tavily Extract](https://docs.tavily.com/documentation/api-reference/endpoint/extract)
(`web_read`) to get relevant passages from a numbered result. Searches and reads
share a limit of six requests per task. Each uses one planner step and sends no
keyboard or mouse input.

Tavily receives model-generated search terms and the selected URL for a read.
The client sends no screenshot or history fields to Tavily. The model sees the
screen and history, so disable **Web** for sensitive tasks. The planner receives
snippets and excerpts as untrusted data for this task. The journal stores goals,
status messages and the final answer, which may include links or findings.

### Planner thinking

Set `llm_thinking = false` in `config.toml` and restart the app to request
reasoning off. OpenRouter's `meta/muse-ember-1.1` requires reasoning, so the
app requests `minimal` for that model. Reasoning tokens may still appear in
usage. Events shows the requested effort at the start of each typed task.

To turn thinking on, set `llm_thinking = true` and choose a supported
`llm_reasoning_effort`. These settings apply to typed tasks. The Live
session uses Luna’s default reasoning settings.
The app sends [OpenRouter's reasoning effort](https://openrouter.ai/docs/guides/best-practices/reasoning-tokens)
as `reasoning.effort` and uses `reasoning_effort` for other Chat Completions
endpoints. Model support varies.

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
**partial** means some replies were missing data. The tracker excludes Dexter
and Tavily charges. Web results can increase the planner's input token count.

### Sessions and best practices

The last session reopens on startup without resuming automation. Use **New**
for a separate conversation or select an old session for follow-up tasks. The
typed planner receives up to 24 recent task/result events and 12 steps, not the entire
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
`cargo test live_luna_tool -- --ignored --nocapture` runs a billed OpenAI
test with synthetic text, green and blue screenshots and a mock keyboard.
It uses no microphone or real desktop.

## Configuration (`config.toml`)

| Key | Default | Meaning |
| --- | --- | --- |
| `url` | `http://jetkvm.local` | Base URL of the JetKVM. No trailing slash. |
| `password` | `""` | Local web-interface password. Empty if no password is set. |
| `dexter_url` | `ws://192.168.2.50:8765/ws` | Dexter-1 WebSocket endpoint. |
| `dexter_api_key` | `""` | Optional bearer token; `DEXTER_API_KEY` overrides it. |
| `llm_base_url` | `https://openrouter.ai/api/v1` | Chat API base, without `/chat/completions`. |
| `llm_model` | `meta/muse-ember-1.1` | Vision model supporting image data URLs and required native tool calls. |
| `llm_thinking` | `false` | Request reasoning off, with minimum effort for Muse Ember 1.1 on OpenRouter. |
| `llm_reasoning_effort` | `"medium"` | When enabled, choose `minimal`, `low`, `medium`, `high`, `xhigh` or `max`. |
| `llm_api_key` | `""` | Optional bearer token; `LLM_API_KEY` overrides it. |
| `openai_api_key` | `""` | GPT-Live and Luna key. `OPENAI_API_KEY` overrides it. |
| `tavily_api_key` | `""` | Optional web research key. `TAVILY_API_KEY` overrides it. |
| `llm_input_usd_per_million` | unset | Optional fallback price per million input tokens. |
| `llm_output_usd_per_million` | unset | Optional fallback price per million output tokens. |
| `agent_max_steps` | `50` | Maximum planner steps per task. |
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
   SDP offer with receive-only H.264 video and G.722/PCMU audio and reliable
   data channels named `rpc` and `hidrpc`. If the WebSocket fails, it falls back to the legacy
   `POST /webrtc/session` endpoint.
3. Incoming RTP packets are depacketized (RFC 6184: single NAL, STAP-A,
   FU-A) and passed to a separate decode task. This keeps the RTP queue empty
   and avoids packet drops during large keyframes. Frames are decoded with
   OpenH264 and published to the window at about 30 fps. The client sends RTCP
   PLI requests until the first keyframe arrives, and again after a lost RTP
   packet or a decode error, so the stream recovers quickly.
   The RGBA texture is reused; the client does not allocate a new texture for
   every frame.
4. If the device confirms HID RPC v1, the client sends pointer coordinates
   (0..32767) and mouse button states in order on `hidrpc`. Otherwise it uses
   JSON-RPC `absMouseReport` on `rpc` for that connection. Each report goes
   over one channel only. Keyboard and scroll events use `keyboardReport`
   and `wheelReport` on `rpc`.

The device only chooses H.264 when the offer does not contain H.265, so the
client registers only H.264 for video.

The control channel can open several seconds before the first video frame.
On each connection, including automatic reconnects, the viewer sends one
relative pointer movement to wake a sleeping display. It moves one step to
the right with all mouse buttons released. The passive `live_video` test
skips this movement.

The client requests a keyframe after one second without new video. After two
seconds it marks the stream stalled, clears the frozen display and stops active
AI input. The receiver requests a 4 MiB UDP buffer, reorders packets for up to
25 ms, discards broken frames, and limits the decoder queue to 12 frames. During
recovery it can restart OpenH264 on a self-contained keyframe without dropping
control. The event journal records HDMI state, packet counts, losses, decoder
errors and queue drops at recovery and timeout. For a run of decoder failures,
it includes the exact first OpenH264 error and the latest one if it changed.

The client reconnects early when at least 30 decoder errors span three seconds
without a decoded frame. A good frame or a one-second gap between errors resets
the count. If the stream is silent, the client waits 15 seconds after the last
frame or 18 seconds for an initial frame. It reconnects if the track ends.
While HDMI explicitly reports no signal, the client keeps control connected.
When the signal returns, it allows 18 seconds for startup unless the decoder
begins failing continuously again.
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
- Audio is optional. Playback uses a short buffer and discards old samples after a stall.
- Absolute mouse coordinates map to the whole video picture. If the target
  has letterbox bars, the pointer may be slightly off near the edges.
- The keyboard sends USB HID usage codes for a US layout. The target
  operating system applies its own layout. The Super/Windows key is not sent
  as a modifier.
- The video is decoded at the stream rate (60 fps) but shown in the window at
  about 30 fps to keep CPU load low.
- The app always uses dark mode, independent of the desktop appearance.
- On Linux the window requests an alpha channel for fullscreen compatibility.
  A fully opaque fullscreen window lets Hyprland try direct scanout. On this
  Raspberry Pi (Mesa/V3D) with `render:direct_scanout = 1`, that made the
  display go black in fullscreen while the app kept drawing: Hyprland
  reconfigured its swapchain and modeset the panel every frame. With the
  transparent window the compositor always composites the window.
- Tested against a physical JetKVM v2 (firmware 0.5.13): video, fullscreen,
  keyboard input, and the RPC data channel.
