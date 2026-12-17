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

The CLI and MCP share a session when given the same name. Choose a different name per concurrent task. Omitting `--session` uses the shared default.

### Record a test through MCP

The 12 MCP tools include session management and recording. In one MCP connection, call the following tools in order. Each example shows the tool name and its arguments.

```text
wayroom_session  {"action":"create","name":"demo"}
wayroom_spawn    {"command":["foot","sh"],"wait_ms":5000}
wayroom_record   {"action":"start","path":"/tmp/wayroom-demo.mp4","fps":30}
wayroom_act      {"id":1,"actions":[{"action":"type","text":"echo hello","submit":true}]}
wayroom_record   {"action":"stop"}
wayroom_session  {"action":"stop","name":"demo"}
```

Choose an unused session name and a new absolute file path. Use the actual window ID from `wayroom_spawn`. Recording follows focus unless you pass a window `id`. Stop returns the finalized file path on the machine running Wayroom. Stopping a session closes its apps.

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

Sharing depends on Wayland focus. Copies made in the background are not queued for export. All apps in one daemon share its internal clipboard. These settings control the bridge, not filesystem access or other IPC. Wayroom is not a security sandbox.

## Resource use

Each running session has a daemon. Its renderer starts on demand. After all windows and clients disconnect and XWayland stops, Wayroom waits at least ten seconds before releasing the graphics context. An app can keep a client connected after its last window closes. Check `status` and stop a disposable session to release its processes and buffers.

In a local Linux test with two Nautilus windows, the daemon used about 24 MiB PSS and reported 70 MiB of DRM client VRAM. Sixteen seconds after closing both windows the renderer was still active and reported 47 MiB. These figures exclude the apps and host desktop. GPU counters may include shared buffers. They are observations on one machine, not minimum requirements.

## Recording

The window ID and title stay centered above the app. A small indicator follows the pointer for clicks, dragging, scrolling and keyboard actions. It stays centered below the pointer, flips above it near the bottom edge and moves into the header when there is no pointer. Check titles for sensitive information before sharing. [Watch the Nautilus demo](../assets/demo.mp4).

Hide individual overlays with `--no-cursor` (pointer and click effects), `--no-actions` (action icons and labels) or `--no-title` (window number and title). Combine them freely. For example, `wayroom record --no-actions --no-title -o demo.mp4` keeps only the pointer. The equivalent MCP start options are `"no_actions": true` and `"no_title": true`. Use `"no_cursor": true` to hide the pointer independently.

For app-only video, use `wayroom record --clean -o demo.mp4` or pass `"clean": true` to `wayroom_record` on start. This hides Wayroom’s caption, cursor and action indicators. App menus, dialogs and sensitive content remain visible.

Recording uses FFmpeg (included in the Nix wrapper) and writes silent H.264 MP4 at 1280×720, 30 fps by default. Omit the ID to follow focus, or specify an ID to stay on one window. Start after opening a window. Use Ctrl+C to finalize. Auto probes VA-API, NVENC, Vulkan and then libx264. Use `--encoder cpu` to force software or `--device` for another VA-API render node. Recording frames use uncompressed PAM in a private runtime directory before encoding.

## MCP sessions and recordings

`wayroom_session` returns the selected name (null for the unnamed connection) and the list of running named sessions. CLI and MCP can use the same named sessions.

| Action | Behavior |
| --- | --- |
| `list` | Inspect the current selection and running names. |
| `create` | Start or reuse `name` and select it. Use 1–40 ASCII letters, digits, underscores or hyphens. |
| `select` | Switch to a running `name`. Omit it to restore the initial connection. Recheck IDs and capture coordinates. |
| `stop` | Stop a named daemon and its apps. Stopping the selected session restores the initial connection. |

`wayroom_record` operates on the selected session. One MCP connection can run one recording per session concurrently. Start with `{"action":"start","path":"/tmp/demo.mp4"}` after opening a window. Supply a new absolute path on the server. Optional arguments are `id`, `fps` (1–60), `duration` (1–86400 seconds), `encoder` (auto, vaapi, nvenc, vulkan or cpu) and `device` (VA-API render node). The response identifies the chosen encoder after the first frame is sent.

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
