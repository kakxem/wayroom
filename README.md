# <img src="assets/wayroom.svg" width="48" alt=""> Wayroom

Let an agent use Linux apps in the background while you keep your mouse and keyboard. Bring a window onto your Wayland desktop to watch or take over, then send it back without restarting the app.

[Install](#install) · [Usage](docs/usage.md) · [Architecture](docs/architecture.md) · [MCP](docs/usage.md#connect-an-agent)

- Run Wayland and X11 apps even on a headless server. Wayroom provides its own Wayland compositor.
- Give concurrent agents separate sessions, each with its own pointer, keyboard and clipboard.
- Control apps through the CLI or MCP using screenshots, clicks and accessible controls.
- Record tasks as MP4 videos showing the active window, pointer and actions.

![An agent scrolls through Documents in Nautilus, drag-selects three files, copies them to Pictures and renames Icon.png to Wayroom.png](assets/demo.gif)

*Recorded with Wayroom using a scripted MCP workflow at real-time playback speed.*

## Known limitations

- **Apps run as you and can access your files.** Wayroom isolates graphical input and the clipboard by default. It provides no filesystem sandbox.
- Single-instance apps may reuse an existing process. Use a separate browser profile when needed.
- Some menus and canvases require screenshots because they expose few accessible controls.
- The agent can drag and drop items within a single window only.
- Wayroom does not display a floating preview of the file being dragged.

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
