# How Wayroom works

Wayroom runs a small Wayland compositor inside a user process. When an agent opens Nautilus, the app connects to Wayroom’s display. The agent can click a file while you type in another app because Wayroom gives its clients a separate virtual pointer and keyboard.

```mermaid
flowchart TD
    Agent[Agent] --> CLI[Wayroom CLI]
    Agent -->|stdio| MCP[Wayroom MCP server]
    CLI <-->|Unix socket| Daemon
    MCP <-->|Unix socket| Daemon
    subgraph Session[One Wayroom session]
        Daemon[Daemon] <--> Compositor[Smithay compositor]
        Compositor <-->|Wayland| Apps[Wayland apps]
        Compositor <--> XWayland <-->|X11| XApps[X11 apps]
        Compositor <--> Bridge[Window bridge]
    end
    Bridge <-->|Only when attached| Host[Your Wayland desktop]
```

## From a command to a click

1. **Choose a session.** The CLI and MCP server send requests to the daemon over a local Unix socket. A named session has its own daemon, display, input devices and clipboard. Two agents using the same session share those resources, including focus and window IDs.
2. **Launch an app.** The daemon points the new process at its Wayland socket. X11 clients connect through XWayland, which starts on demand. Apps in a session share a private D-Bus session by default.
3. **Find a target.** A capture renders a window and its menus into an image. Observe queries the app’s AT-SPI2 accessibility tree over D-Bus. It can find a control by name or wait for text without analyzing pixels. If a custom widget exposes no useful information, the agent can still use the image.
4. **Send input.** For a right-click, Wayroom locates the surface under the requested window coordinates and delivers pointer events through its virtual seat. Nautilus opens its own menu. The agent can capture the result and click Copy, then paste into another window in the same session.

## What happens when you attach a window?

The app stays connected to Wayroom. The bridge creates a window on your desktop and presents the app’s content there. It forwards input and resize events back to Wayroom. This is how you can take over a running app without restarting it.

When supported, Wayroom renders into a DMA-BUF that the desktop compositor can import directly. Otherwise it presents pixels through Wayland shared memory. Detaching removes the desktop window and leaves the app running. On a headless machine the bridge can stay unused for the entire session.

Screenshots and recordings come from Wayroom’s renderer, so they work while detached. A recording follows focus or tracks one window ID. FFmpeg encodes the frames. See [recording options](usage.md#recording).

## What stays separate?

The desktop clipboard stays separate by default, even while a window is attached. Apps still run with your user permissions and can read and write your files. Separate sessions prevent input conflicts, but apps can still share configuration files or reuse the same browser profile. See [session and clipboard settings](usage.md#session-and-clipboard).

## Where to start in the code

| Area | Source |
| --- | --- |
| CLI and MCP requests | [control.rs](https://github.com/kakxem/wayroom/blob/main/src/control.rs), [mcp](https://github.com/kakxem/wayroom/tree/main/src/mcp), [protocol.rs](https://github.com/kakxem/wayroom/blob/main/src/protocol.rs) |
| Session startup and request handling | [daemon](https://github.com/kakxem/wayroom/tree/main/src/daemon) |
| Input, windows, XWayland and accessibility | [compositor](https://github.com/kakxem/wayroom/tree/main/src/compositor) |
| Rendering and desktop integration | [render](https://github.com/kakxem/wayroom/tree/main/src/render), [bridge](https://github.com/kakxem/wayroom/tree/main/src/bridge) |
| Video encoding | [record.rs](https://github.com/kakxem/wayroom/blob/main/src/record.rs) |
