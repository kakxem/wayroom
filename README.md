# <img src="assets/wayroom.svg" width="48" alt=""> Wayroom

Let agents use Linux apps in the background while you keep your mouse and keyboard. Bring a window onto your Wayland desktop to watch or take over, then send it back without restarting the app.

[Install](#install) · [Usage](docs/usage.md) · [Architecture](docs/architecture.md) · [MCP](docs/usage.md#connect-an-agent)

- Run Wayland and X11 apps even on a headless server. Wayroom provides its own Wayland compositor.
- Give each agent [its own pointer and keyboard](docs/multiseat.md) in one session.
- Control apps through the CLI or MCP using screenshots, clicks and accessible controls.
- Record the focused window or [show several windows together](docs/multiseat.md#record-multiple-windows) with named cursors and action labels. Save the grid as an MP4 or PNG.

| Two agents in the background | Take over a window |
| :---: | :---: |
| [![Vega and Leo use separate cursors in Nautilus and Writer.](assets/demo.gif)](assets/demo.mp4) | [![A user enters a discount in Calc on the right, clicks Detach and returns to the chat.](assets/handoff.gif)](assets/handoff.mp4) |
| A script simulates two agents working in one session. | A real agent waits while you edit a spreadsheet, then checks the result. |
| [Watch the demo (27 s)](assets/demo.mp4) · [Walkthrough](docs/multiseat.md#demo-walkthrough) | [Watch the full session in real time (1:47)](assets/handoff.mp4) |

Use `wayroom attach 1` to bring a running app onto your desktop. Click **Detach** to send it back to the background without closing it. An agent can [wait for you to finish](docs/usage.md) with `wayroom wait --detached 1`.

## Known limitations

- Some apps ignore a second cursor or share a single text caret. Check the [compatibility table](docs/multiseat.md#why-does-the-second-cursor-move-but-do-nothing) before retrying.
- **Apps run as you and can access your files.** By default, Wayroom keeps the session’s clipboard separate from your desktop.
- Some apps reuse a running process, so launching them again may open a window outside Wayroom. If the app supports multiple profiles or instances, start a separate one.
- Some menus and canvases require screenshots because they expose few accessible controls.
- The agent can drag and drop items within a single window only.

## Install

### Ask your agent

Copy this prompt into your agent’s chat.

```text
Install Wayroom and its agent skill using this guide:
https://raw.githubusercontent.com/kakxem/wayroom/main/docs/install.md
Then run wayroom doctor and tell me if anything is missing.
```

### Install manually

For Linux x86_64 or ARM64 with glibc. On NixOS, use the [flake](docs/install.md#nixos).

```sh
(
  installer=$(mktemp) || exit 1
  trap 'rm -f "$installer"' EXIT
  url=https://github.com/kakxem/wayroom/releases/latest/download
  curl -fsSL "$url/install.sh" -o "$installer" && sh "$installer"
)
```

Add `~/.local/bin` to your `PATH` and run `wayroom doctor`.

[Runtime packages](docs/install.md#runtime-packages) · [Build from source](docs/install.md#from-source)

### Install the agent skill

The skill is optional but recommended. It teaches your agent when to use screenshots or accessibility controls. If you installed Wayroom manually, run

```sh
wayroom skill show
wayroom skill install
```

Start a new agent session. The skill works with the CLI alone or with [MCP](docs/usage.md#connect-an-agent) for inline screenshots.

[Update Wayroom](docs/install.md#updates) · [Manage the skill](docs/install.md#agent-skill) · [Credits](docs/acknowledgments.md) · [MIT license](LICENSE)
