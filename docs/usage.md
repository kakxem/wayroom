# Using Wayroom

Live window attachment has been tested on Niri, Hyprland, KDE Plasma, GNOME and Sway. You can run apps, inspect them and record them without any of these desktops.

## Try it

With Nautilus installed, start a disposable session and inspect the window it creates.

```sh
wayroom --session demo spawn -- nautilus --new-window
wayroom --session demo wait --app-id org.gnome.Nautilus
wayroom --session demo status
```

Use the reported window ID in place of `1`. The first two commands below work in the background. Attach and detach require a running Wayland desktop.

```sh
wayroom --session demo capture 1 -o files.png
wayroom --session demo observe 1 --role button
wayroom --session demo attach 1
wayroom --session demo detach 1
```

An attached window has a small control at the top. Its number and color match the window in a grid recording. Drag the number to move the control out of the way. Click the arrow marked **Detach** to send the window back to the session and keep the app running.

Attached windows show the same agent names, pointers and action labels as grid videos and grid PNGs. Ordinary single-window captures stay clean.

To hand control to the user, attach the window and wait for them to press **Detach**.

```sh
wayroom --session demo attach 1
wayroom --session demo wait --detached 1 --timeout-ms 60000
```

With MCP, call `wayroom_attach` and then `wayroom_wait_for_detach` with `{"id":1,"timeout_ms":60000}`. This waits for the window to return to the background, including when another client detaches it. It returns immediately if already detached. The default timeout is 60 seconds, configurable from 1 ms to one hour. A timeout leaves the window alone. A closed or missing window returns an error. The waiting MCP connection handles one request at a time. Other clients and the desktop stay responsive. Capture again before resuming input.

Record the focused window with `wayroom --session demo record --duration 10 -o demo.mp4`. Stop the session and its apps with `wayroom session stop demo`.

On a headless server, skip attach and detach. For example, test a terminal without a desktop:

```sh
wayroom --session smoke spawn -- foot sh
wayroom --session smoke wait --app-id foot
wayroom --session smoke capture 1 -o terminal.png
wayroom session stop smoke
```

This example needs Foot, an EGL driver and a writable private `XDG_RUNTIME_DIR`. See [headless setup](install.md#paths-and-diagnostics) and [GTK 4.18 compatibility](#gtk-418-compatibility).

## Connect an agent

Wayroom works standalone with the CLI. MCP is optional. Both interfaces control the same compositor and support screenshots and accessibility queries.

- **CLI** works well for repeatable scripts, shell pipelines and recording video. A shell-capable agent can start with the [Wayroom skill and command reference](../skills/wayroom/SKILL.md).
- **MCP** is convenient for interactive tasks that need frequent screenshots. Structured tools return images directly to the agent, which can save a separate file-reading step.

To enable MCP, add this entry to a client that supports stdio. Use the absolute binary path if the client has a different PATH.

```json
{
  "mcpServers": {
    "wayroom": {
      "command": "wayroom",
      "args": ["--session", "agent", "mcp"]
    }
  }
}
```

The CLI and MCP share a session when given the same name. Omitting `--session` uses the shared default. To work side by side, start a separate MCP connection per agent with the same session name. By default, the first app launch or input batch on each connection reserves a pointer and keyboard. Some apps only accept the first seat. See [application compatibility and workarounds](multiseat.md#why-does-the-second-cursor-move-but-do-nothing).

### Record a test through MCP

The MCP tools include session management, seat allocation and recording. In one MCP connection, call the following tools in order. Each example shows the tool name and its arguments.

```text
wayroom_session  {"action":"create","name":"demo"}
wayroom_spawn    {"command":["foot","sh"],"wait_ms":5000}
wayroom_record   {"action":"start","path":"/tmp/wayroom-demo.mp4"}
wayroom_act      {"id":1,"actions":[{"action":"type","text":"echo hello","submit":true}]}
wayroom_record   {"action":"stop"}
wayroom_session  {"action":"stop","name":"demo"}
```

Choose an unused session name and a new absolute file path. Use the actual window ID from `wayroom_spawn`. Recording follows focus by default. Pass `id` to stay on one window or `windows` for a grid. Stop returns the finalized file path on the machine running Wayroom. Stopping a session closes its apps.

Use `wayroom_session` with `list` or `select` to switch between tasks. Recordings continue in their original sessions. [Session and recording options](#mcp-sessions-and-recordings).

## GTK 4.18 compatibility

Some GTK 4.18 clients crash on startup with linux-dmabuf v6 ([upstream report](https://github.com/niri-wm/niri/issues/4586)). Set `WAYROOM_DMABUF_VERSION=3` in the daemon environment before starting Wayroom, or in the MCP environment if it starts the daemon. Restart any existing daemon first. This advertises DMA-BUF formats and modifiers without per-device feedback for all clients of that daemon. Leave it unset for normal negotiation.

## X11 applications

Wayroom uses Smithay’s built-in X11 window manager. The Nix package includes `Xwayland`. For manual builds, put `Xwayland` on PATH to enable X11 apps. Wayland apps work without it.

The first X11 connection starts the server. The display stays reserved between launches. After two seconds without a mapped X11 window, Wayroom checks for connected X11 clients before stopping the server. Hidden applications and clipboard owners keep it running. It uses XRes to identify local X11 clients. An explicit MCP launch stays headless, while a child of a visible app can appear automatically. If parentage cannot be established (for example after D-Bus activation), use `wayroom_attach`.

## Session and clipboard

By default, apps launched by the same daemon share a private D-Bus session (`dbus`). This lets separate Dolphin windows exchange files. Single-instance apps may reuse a running process. Use `ephemeral` for a separate bus and temporary XDG profile per launch (file transfers across buses may fail), or `none` to inherit the daemon's session bus.

The Wayland clipboard bridge is **isolated by default**, even for attached windows. Set `WAYROOM_CLIPBOARD` before starting the daemon or the MCP server that starts it. Restart an existing daemon to change the policy.

Use `isolated` to keep the two clipboards separate or `shared` for bidirectional sharing.

Sharing depends on Wayland focus. Copies made in the background are not queued for export. For multiple agents, see [clipboard behavior across seats](multiseat.md#does-each-seat-have-its-own-clipboard). This setting controls only the desktop bridge. Apps can still use the filesystem and other IPC. Wayroom is not a security sandbox.

## Resource use

Each running session has a daemon. Its renderer starts on demand. After all windows and clients disconnect and XWayland stops, Wayroom waits at least ten seconds before releasing the graphics context. An app can keep a client connected after its last window closes. Check `status` and stop a disposable session to release its processes and buffers.

In a local Linux test with two Nautilus windows, the daemon used about 24 MiB PSS and reported 70 MiB of DRM client VRAM. Sixteen seconds after closing both windows the renderer was still active and reported 47 MiB. These figures exclude the apps and host desktop. GPU counters may include shared buffers. They are observations on one machine, not minimum requirements.

See [multiseat measurements](multiseat.md#comparing-the-single-seat-and-multiseat-builds) for the cost of running four agents and recording at 30 or 60 fps.

## Recording

By default, `wayroom record -o demo.mp4` follows focus and shows one window at a time, even with multiple seats. Use `wayroom record 7 -o fixed.mp4` to stay on window 7.

To follow windows as they open and close, run `wayroom record --windows all --adaptive -o team.mp4` in the session. The [Nautilus and Writer demo](../assets/demo.mp4) uses this layout. To keep just two windows, replace `all` with their IDs from `wayroom status`, such as `1,2`. [Grid recording](multiseat.md#record-multiple-windows) also supports recent activity and filtering cursors by seat.

For a PNG of the app alone use `wayroom capture 7 -o app.png` or `wayroom_capture` with `{"id":7}`. For an annotated PNG use `wayroom record --windows 7 -o annotated.png` or `wayroom_capture` with `{"windows":"7"}`. Choose `"windows":"all"` for a grid. Use an individual `id` capture before clicking at screenshot coordinates. An overview does not change the coordinate mapping of any window.

In single-window mode the window ID and title stay centered above the app. A small indicator follows the pointer for clicks, dragging, scrolling and keyboard actions. It stays centered below the pointer, flips above it near the bottom edge and moves into the header when there is no pointer. Check titles for sensitive information before sharing.

Hide individual overlays with `--no-cursor` (pointer and click effects), `--no-actions` (action icons and labels) or `--no-title` (window number and title). Combine them freely. For example, `wayroom record --no-actions --no-title -o demo.mp4` keeps only the pointer. The equivalent MCP start options are `"no_actions": true` and `"no_title": true`. Use `"no_cursor": true` to hide the pointer independently.

When following focus, Wayroom briefly zooms and blends the two windows. Use `--no-transitions` or `"no_transitions": true` for direct cuts. In a multi-window grid, windows grow and shrink by default. Direct cuts also disable the cursor handoff animation between windows. Positional fixed-window and clean recordings skip transitions.

For short demos on CPU-constrained machines, try `wayroom record --deferred -o demo.mp4` or pass `"deferred": true` on MCP start. Wayroom saves changed application images and tracks the compositor’s input events. It draws the cursor, labels and transitions after you stop. The MP4 holds still images until the next visible change. Direct clicks can show an approach animation without sending extra pointer events to the app.

Deferred mode uses a private temporary directory under `TMPDIR` (normally `/tmp`). Wayroom can scale large windows to fit the 1280×720 video before saving samples. It compresses the sampled pixels losslessly with LZ4. It saves only the changed strips for small updates and a complete image for larger changes or a window switch. During export it reconstructs the images in order, deletes each temporary file as it goes and streams the video to FFmpeg. Peak space can far exceed the MP4 size. If `/tmp` is on tmpfs, these files use memory. For longer sessions, point `TMPDIR` at a disk-backed directory before starting the CLI or MCP server, or record live.

Wait for the process to finish or for the MCP stop response before opening the video. The default live mode is preferable when disk space is limited or the file must be available immediately. Use matching daemon and recorder versions. `--clean` skips deferred rendering.

For app-only video, use `wayroom record --clean -o demo.mp4` or pass `"clean": true` to `wayroom_record` on start. This hides Wayroom’s caption, cursor and action indicators. App menus, dialogs and sensitive content remain visible.

Recording uses FFmpeg (included in the Nix wrapper) and writes silent 1280×720 MP4 files by default. Grid recordings can use `--adaptive` to fit the initial window layout. The default sampling limit is 60 fps. Wayroom uses variable frame rate, so unchanged images stay on screen until the next update. Omit the ID to follow focus, or specify an ID to stay on one window. Open a window first for single-window recording. Grids using `all` or `active` can start empty. Use Ctrl+C to finalize. Live recording reuses a private raw image file for each cached window. A grid keeps up to 32 MiB of these files and processes up to four additional images at a time.

For H.264, the default codec, `auto` tries VA-API, NVENC, Vulkan, V4L2 M2M and finally libx264. Each probe sends FFmpeg the same I420 Matroska stream format used for recording, with a gap between frames. Use `--encoder v4l2` to select V4L2 M2M directly. Use `--device` to select a different VA-API render node. Use `--codec av1` for AV1 on supported VA-API, NVENC or Vulkan devices. It fails if no compatible encoder is available.

To encode H.264 in software (libx264, CRF 19), use `wayroom record --encoder cpu -o demo.mp4` or pass `{"action":"start","path":"/tmp/demo.mp4","encoder":"cpu"}` to `wayroom_record` over MCP. This setting only affects video encoding. Applications and the Wayroom compositor can still use the GPU for rendering.

## MCP sessions and recordings

`wayroom_session` returns the selected name (null for the unnamed connection) and the list of running named sessions. CLI and MCP can use the same named sessions.

| Action | Behavior |
| --- | --- |
| `list` | Inspect the current selection and running names. |
| `create` | Start or reuse `name` and select it. Use 1–40 ASCII letters, digits, underscores or hyphens. |
| `select` | Switch to a running `name`. Omit it to restore the initial connection. Recheck IDs and capture coordinates. |
| `stop` | Stop a named daemon and its apps. Stopping the selected session restores the initial connection. |

`wayroom_record` operates on the selected session. One MCP connection can run one recording per session concurrently. Start with `{"action":"start","path":"/tmp/demo.mp4"}` after opening a window. Supply a new absolute path on the server. For a [grid](multiseat.md#record-multiple-windows), add `"windows":"1,2","adaptive":true` instead of a single `id`. Other options include `fps` (1–120), `duration` (1–86400 seconds), `codec` (h264 or av1), `encoder` (auto, vaapi, nvenc, vulkan, v4l2 or cpu) and `device` (VA-API render node). The response identifies the chosen encoder after the first frame is captured.

Use `{"action":"status"}` to check state. Switching sessions leaves the recording running. Switch back on the same connection and send `{"action":"stop"}` before stopping that session. Wait for `finished` before reading the MP4. A normal stdio disconnect finalizes open recordings and leaves the applications running. Another connection cannot manage those recordings. Explicitly stop before disconnecting to catch encoder errors.

## Accessible controls

Use a screenshot for a quick visual check. For repeated actions or a layout that changes, query only the controls you need.

```bash
wayroom observe 1 --name Copy --role "menu item" --enabled true
wayroom observe 1 --text ".png"
wayroom click 1 --ref REF
```

MCP `wayroom_observe` accepts the same filters. All supplied filters must match. `name` and `role` are exact, `text` is a case-sensitive substring of the name, and `enabled` is a boolean. Labels depend on the app language. Check for a unique match. A click rechecks the reference and targets the logical center. Observe again after opening a menu or changing views. A blank background may still require coordinates.

In an action batch, `wait_for` polls for up to 5000 ms by default (30000 maximum). `expect` checks once. Use the same filters, `ref` or `popup_count`. A failure stops the batch. Verify saved data separately. Use `wayroom wait-for 1 --text "Folder is Empty"` for a simple wait.

Wayroom reads AT-SPI2 over D-Bus. Some Chromium builds need `--force-renderer-accessibility`. Canvas content, custom widgets, ambiguous window titles and large trees can yield incomplete results. Use a capture if a match is missing or ambiguous. MCP `wayroom_act` skips accessibility queries for its response by default. Set `include_elements: true` to request controls alongside the result.

## MCP tools

Use `wayroom_status`, `wayroom_spawn` and `wayroom_wait_window` to locate a target. Use `wayroom_observe` for text or `wayroom_capture` for a PNG. Submit a batch to `wayroom_act` with a window ID and an actions array. For example:

```json
{"id":1,"actions":[{"action":"key","key":"l","modifiers":{"ctrl":true}},{"action":"type","text":"/tmp","submit":true}],"capture":true}
```

MCP image coordinates use the last capture. CLI coordinates are logical. Use `wayroom_resize`, `wayroom_attach`, `wayroom_detach` and `wayroom_close` for window management. See the [skill](../skills/wayroom/SKILL.md) for shell examples.

### Pointer paths and held inputs

Use `move` to hover without clicking. A single move sends the destination immediately. To deliver intermediate positions to the app, set `steps` (1–60) and optionally `step_delay_ms` (1–50, default 12). Set a starting position first when the window has no pointer. Timing depends on system load. Use `drag` for a straight drag between two points.

For a pause or a change of direction, send one batch to `wayroom_act` or pass its actions array to `wayroom act 1`. Here the left button stays down for a second between movements.

```json
{"id":1,"actions":[
  {"action":"mouse_down","x":900,"y":500},
  {"action":"move","x":700,"y":400,"steps":20},
  {"action":"wait","ms":1000},
  {"action":"move","x":300,"y":200,"steps":30},
  {"action":"mouse_up"}
]}
```

Mouse presses use the last pointer position if coordinates are omitted. Pair the same button on both actions (default left).

For a shortcut, use `wayroom key 1 Ctrl+Shift+S` or `{"action":"key","key":"Ctrl+Shift+S"}` in an actions array. Modifier names are case-insensitive. Use Ctrl, Alt, Shift and Super (also called Logo). The separate `modifiers` object still works with a single key. Choose one syntax per action.

Use `key_down` and `key_up` to hold a modifier across several steps.

```json
[{"action":"key_down","key":"Shift"},{"action":"key","key":"Right"},{"action":"key","key":"Right"},{"action":"key_up","key":"Shift"}]
```

Keep held inputs in one batch and one window. Wayroom releases remaining presses on completion, on error or when the window closes. A daemon watchdog clears abandoned presses after 60 seconds without input. Avoid overlapping agents in one session.

### Reduced motion

Use `wayroom session create quiet --reduce-motion` for a new session or `wayroom spawn --reduce-motion -- nautilus` for one launch. MCP accepts `"reduce_motion": true` or `false` on `wayroom_spawn`. You can also set `WAYROOM_REDUCE_MOTION=1` before starting a daemon or MCP server. Override it per launch with `spawn --env WAYROOM_REDUCE_MOTION=0`. Existing processes keep their settings. The default is off.

This opt-in mode gives launched apps a temporary XDG configuration directory and a private GSettings keyfile. Normal app preferences and profiles stored there may be unavailable, and changes there are temporary. Apps in the same session share this directory unless launched with the ephemeral preset. An explicit `XDG_CONFIG_HOME` takes precedence. Compatible GTK apps can skip transitions. Wayroom still animates its pointer and click feedback. This is not a sandbox.
