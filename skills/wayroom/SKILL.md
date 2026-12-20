---
name: wayroom
description: Use Wayroom to control Linux GUI apps in the background via CLI or MCP, test workflows, take screenshots and record video without moving the user's desktop pointer.
---

## Choose how to interact

- **Start with a screenshot** for an unfamiliar screen, a one-off click, a visual check, a canvas or an empty area. Reuse a current screenshot when available. Capture again after layout changes.
- **Use a filtered observe** when you know the control's label, especially for repeated steps or controls that move. Click a reference only when exactly one enabled match fits the intended action.
- **Switch to a fresh screenshot immediately** if a lookup fails, returns no unique match, or a reference is stale. Continue visually for that view. Check what changed before retrying a click, especially if it could submit, overwrite or delete something.
- Before showing or recording a cursor, give your own seat a short, recognizable name, even when working alone. Keep any name the user chose. Otherwise use your agent name or a task label such as `Budget` or `Files`. Avoid personal or client details. Use `wayroom_seat` with `{"action":"acquire","name":"Budget"}` for your current MCP seat, or `wayroom --session NAME seat name ID Budget` for the CLI seat you control. Keep the name stable across windows.
- For a user handoff, call `wayroom_wait_for_detach` with the attached window ID. It returns immediately if already detached. On timeout (default 60 s), check status before continuing. Never force a detach to end the wait. Capture again after handoff.
- When a window is attached, the user can resize it or interact with it. After a pause, resize or user interaction, take a fresh screenshot or check the current accessibility information before reusing coordinates.
- Respect the user's chosen method. If it fails and they disallow alternatives, report the failure.

## Choose an interface

Follow the user's interface preference. Otherwise, choose based on the task.

- Prefer MCP for interactive tasks where the next step depends on what you see, especially when windows are attached to the desktop. `wayroom_act` can batch actions and pauses and return a screenshot inline.
- Prefer the CLI for known sequences you want to repeat, script or combine with shell tools. Both interfaces can record video.
- If MCP is unavailable, use the standalone CLI without setting up a server.

Either interface can use screenshots or observe controls. When switching, use the same session and confirm the window ID with `status` or `wayroom_status` before acting.

## Command reference

Run `wayroom --session NAME COMMAND`. The table shows the command after the session name and the equivalent MCP tool. Omit `--session NAME` for the shared default. Use `wayroom COMMAND --help` for options.

| CLI | MCP |
| --- | --- |
| `seat list`, `seat create`, `seat name ID NAME`, `seat remove ID` | `wayroom_seat` with list, acquire, create, name or release |
| `status` | `wayroom_status` |
| `spawn -- PROGRAM ARGS...` | `wayroom_spawn` with a command array |
| `wait --detached ID` | `wayroom_wait_for_detach` |
| `wait --app-id APP` or `wait --title TITLE` | `wayroom_wait_window` |
| `capture ID -o FILE.png` | `wayroom_capture` with `id` |
| `record --windows 1,2 -o FILE.png` | `wayroom_capture` with `{"windows":"1,2"}` |
| `observe ID [--name NAME] [--text TEXT] [--role ROLE] [--enabled true]` | `wayroom_observe` |
| `click ID X Y [--button right]` or `click ID --ref REF` | `wayroom_act` with a click action |
| `key ID KEY` or `type ID TEXT [--submit]` | `wayroom_act` with key or type |
| `wait-for ID --text TEXT` | `wayroom_act` with wait_for |
| `act ID JSON [--capture after.png]` | `wayroom_act` with an actions array |
| `resize ID WIDTH HEIGHT` | `wayroom_resize` |
| `attach ID`, `detach ID`, `close ID` | `wayroom_attach`, `wayroom_detach`, `wayroom_close` |
| `run -- PROGRAM ARGS...` | Spawn and attach |
| `record [ID] -o FILE.mp4` | `wayroom_record` with start, status or stop |
| `session list`, `session create NAME`, `session stop NAME` | `wayroom_session` with list, create or stop |
| `--session NAME` | `wayroom_session` with select and name |

Session management commands use `wayroom session ...` without a session prefix. `doctor` checks prerequisites. The CLI starts the daemon on demand. `daemon` runs it manually and `mcp` serves a stdio client.

Pass `-` as JSON to read actions from stdin. Available actions include click, move, drag, scroll, key, type, wait, wait_for and expect. Example using the CLI:

```bash
wayroom --session qa act 1 - --capture menu.png <<'JSON'
[{"action":"click","x":270,"y":120,"button":"right"},{"action":"wait_for","popup_count":1,"timeout_ms":2000}]
JSON
```

For shortcuts use one action, e.g. `{"action":"key","key":"Ctrl+Shift+S"}` or `wayroom key 1 Ctrl+Shift+S`. Omit `modifiers` when using a shortcut string.

Use `move` without a click to hover. For real intermediate positions, move to the start, then move to the destination with `steps` (1–60) and `step_delay_ms` (1–50). For a held gesture, pair `mouse_down` and `mouse_up` around moves and waits. Supply x and y on press or use the last position. Pair `key_down` and `key_up` around other keys to hold a modifier. Keep all presses and releases in one batch on one window. They are released at batch end, including on errors.

Use `spawn --reduce-motion` or `"reduce_motion":true` only when a temporary configuration is appropriate. GTK apps may skip animations and may not see their usual preferences.

## Manage MCP sessions

Use `wayroom_session` with `{"action":"list"}` to check the selected session. `{"action":"create","name":"qa"}` starts or reuses a session and selects it. Choose a unique name for independent work. Switch with `{"action":"select","name":"qa"}` or omit name to return to the initial connection. Check `wayroom_status` again after switching. IDs can repeat across sessions.

## Coordinate agents in one session

- Select the same named session for cooperating agents. Use separate stdio connections for parallel work. Each unpinned MCP connection automatically gets a seat on its first spawn or input. Acquire and name your seat before opening apps so clients can see it at startup. Check `{"action":"list"}` if unsure.
- When agents share one MCP connection, reserve additional seats with `{"action":"create","name":"Notes"}`. Pass the returned number as the top-level `seat` on each `wayroom_act` batch for that agent. Calls on one connection are sequential. CLI input uses `--seat N` and defaults to seat 0.
- Prefer one window per agent. A shared-window warning allows input through. Coordinate typing, dialogs and saves. Check the actual result even when a cursor moved. Some apps, including Chromium, may accept only the first seat. Use separate sessions and profiles if needed.
- Release only your own leases with `wayroom_seat` and `{"action":"release","id":1}` using the actual ID. Session changes and disconnects release all leases on that connection. Explicitly pinned seats remain manual. Never stop a session that other agents are using.
- For a live grid use `wayroom_record` with `{"action":"start","windows":"active","adaptive":true,"path":"/tmp/team.mp4"}` and a fresh path. Use `"all"` or `"1,2"` for a fixed selection. `cursor` filters pointers only. Check every visible window before sharing. Grid recording cannot use deferred mode.

## Run a task

Use a distinct session per independent project and check window IDs. Keep windows detached unless the user wants to watch. Sessions share user files. Use temporary profiles for single-instance apps.

```bash
wayroom --session qa spawn -- nautilus --new-window
wayroom --session qa wait --app-id org.gnome.Nautilus
wayroom --session qa status
wayroom --session qa capture 1 -o before.png
```

Inspect the PNG. CLI clicks use logical coordinates. Convert pixels with `x = origin_x + pixel_x * logical_width / width` and likewise for y. Use the actual window ID and coordinates.

```bash
wayroom --session qa click 1 270 120 --button right
wayroom --session qa observe 1 --name Copy --role "menu item" --enabled true
wayroom --session qa click 1 --ref REF
```

Use the app's language and replace REF with a fresh reference. Batch predictable steps with `act`. Use `{"action":"wait_for","popup_count":1}` for a popup or `{"action":"wait_for","name":"Save","enabled":true,"timeout_ms":3000}` for a known accessible control. Verify the actual outcome independently.

With MCP, `wayroom_act` returns a screenshot by default. Coordinates default to `image_px` from the latest capture of that window. When reusing logical coordinates from the CLI, set `"coord_space":"logical"` on each coordinate-based action. Set `capture: false` for known steps that need no image. Use the same filters with `wayroom_observe`.

## Record and finish

By default, record one window at a time following focus. Open a window first. Specify an ID to stay on that window. Use `windows` for a grid, including `"all"` or `"active"` to start before any windows open. These modes show black while the selection is empty.

For an app PNG use `wayroom_capture` with `id` or `wayroom capture ID -o app.png`. For an overview use `wayroom_capture` with `{"windows":"all","adaptive":true}` or `wayroom record --windows 1,2 -o grid.png`. Use `"windows":"1"` for one window with seat labels. Pick either `id` with optional `max_dim` or `windows` with grid options. Omit the grid path or supply a fresh path. A grid leaves individual coordinate mappings unchanged. Capture the target by `id` before using `image_px` to act on it.

Recording targets 60 fps on every device. Omit `fps` to use the default. Set it explicitly for a requested frame rate or a lower recording load. Check the encoder reported at startup. Hardware encoding still uses CPU for grid composition.

Leave H.264 and automatic encoder selection enabled unless the user asks for a specific format. AV1 requires hardware support (`--codec av1` or `"codec":"av1"`).

For short single-window demos where interactive CPU use matters, use `--deferred` or `"deferred":true`. This needs extra temporary disk space. Wait for export to finish after stopping. Keep the default overlays for demonstrations. For direct window cuts use `--no-transitions` or `"no_transitions":true` on MCP recording start. For app-only video use `record --clean` or pass `"clean":true` on MCP start. App content remains visible.
To hide selected overlays, combine `--no-cursor`, `--no-actions` and `--no-title` on the CLI or set the corresponding MCP booleans `no_cursor`, `no_actions` and `no_title` to true.

- MCP: call `wayroom_record` with `{"action":"start","path":"/tmp/qa.mp4"}` using a fresh absolute path. Wait for success before interacting. Optionally add `id`, `duration` in seconds or `encoder`. A recording stays in its original session.
- In the same connection and session, use `{"action":"status"}` to check progress and `{"action":"stop"}` to finalize. Verify the file before sharing. Only then use `wayroom_session` with `{"action":"stop","name":"qa"}` for a disposable session you own.
- CLI: wait for encoder readiness on stderr before acting.

```bash
wayroom --session qa record -o test.mp4 --duration 20 &
recorder=$!
# Run the test here.
wait "$recorder"
```

For open-ended recording send SIGINT to the recorder PID and wait before reading the MP4. Check for sensitive content before sharing. Close only your own windows. Run `wayroom session stop qa` only for a disposable session you created.

## Updating Wayroom

Only update when the user asks. Check `wayroom --version` and `command -v wayroom`, then follow the [update guide](https://github.com/kakxem/wayroom/blob/main/docs/install.md#updates) for the original installation method.

- For releases, repeat the official installer with the same paths. For a Nix profile, look up the package with `nix profile list` and upgrade that entry. For a pinned flake, update its input and rebuild.
- For a source checkout, preserve local changes. Fast-forward a clean tracked branch and rebuild using the existing installation method.
- Run `wayroom doctor` and `wayroom skill status`. If a managed skill has an update, review `wayroom skill show` and refresh with `wayroom skill install`. Reuse any custom `--dir`. Leave external links and local edits intact.
- Reconnect MCP and start a fresh agent session to pick up changes. Ask before stopping active sessions or recordings. Stopping a session closes its apps.
