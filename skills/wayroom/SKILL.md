---
name: wayroom
description: Use Wayroom to control Linux GUI apps in the background via CLI or MCP, test workflows, take screenshots and record video without moving the user's desktop pointer.
---

## Choose how to interact

- **Start with a screenshot** for an unfamiliar screen, a one-off click, a visual check, a canvas or an empty area. Reuse a current screenshot when available. Capture again after layout changes.
- **Use a filtered observe** when you know the control's label, especially for repeated steps or controls that move. Click a reference only when exactly one enabled match fits the intended action.
- **Switch to a fresh screenshot immediately** if a lookup fails, returns no unique match, or a reference is stale. Continue visually for that view. Check what changed before retrying a click, especially if it could submit, overwrite or delete something.
- Respect the user's chosen method. If it fails and they disallow alternatives, report the failure.

## Choose an interface

Follow the user's interface preference. Otherwise, choose based on the task.

- Prefer MCP when available for interactive work with frequent screenshots. Inline images can save a separate file-reading step.
- Prefer the CLI for repeatable automation, scripts and shell pipelines. Both interfaces manage sessions and record video.
- If MCP is unavailable, use the standalone CLI without setting up a server.

Either interface can use screenshots or observe controls. When switching, use the same session and confirm the window ID with `status` or `wayroom_status` before acting.

## Command reference

Run `wayroom --session NAME COMMAND`. The table shows the command after the session name and the equivalent MCP tool. Omit `--session NAME` for the shared default. Use `wayroom COMMAND --help` for options.

| CLI | MCP |
| --- | --- |
| `status` | `wayroom_status` |
| `spawn -- PROGRAM ARGS...` | `wayroom_spawn` with a command array |
| `wait --app-id APP` or `wait --title TITLE` | `wayroom_wait_window` |
| `capture ID -o FILE.png` | `wayroom_capture` |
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

## Manage MCP sessions

Use `wayroom_session` with `{"action":"list"}` to check the selected session. `{"action":"create","name":"qa"}` starts or reuses a session and selects it. Choose a unique name for independent work. Switch with `{"action":"select","name":"qa"}` or omit name to return to the initial connection. Check `wayroom_status` again after switching. IDs can repeat across sessions.

## Run a task

Use a distinct session per task and check window IDs. Keep windows detached unless the user wants to watch. Sessions share user files. Use temporary profiles for single-instance apps.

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

With MCP, `wayroom_act` returns a screenshot by default. Use `coord_space: "image_px"` for its pixels. Set `capture: false` for known steps that need no image. Use the same filters with `wayroom_observe`.

## Record and finish

Start after a window opens. Omit the window ID to follow focus.

Keep the default overlays for demonstrations. For app-only video use `record --clean` or pass `"clean":true` on MCP start. App content remains visible.
To hide selected overlays, combine `--no-cursor`, `--no-actions` and `--no-title` on the CLI or set the corresponding MCP booleans `no_cursor`, `no_actions` and `no_title` to true.

- MCP: call `wayroom_record` with `{"action":"start","path":"/tmp/qa.mp4","fps":30}` using a fresh absolute path. Wait for success before interacting. Optionally add `id`, `duration` in seconds or `encoder`. A recording stays in its original session.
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
