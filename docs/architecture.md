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

1. **Choose a session.** The CLI and MCP server send requests to the daemon over a local Unix socket. A named session has its own daemon, display, input devices and clipboard. Clients in one session share window IDs. The CLI defaults to seat 0 and each MCP connection can reserve its own seat. [Additional seats](multiseat.md) provide independent pointers and keyboard focus when applications support them.
2. **Launch an app.** The daemon points the new process at its Wayland socket. X11 clients connect through XWayland, which starts on demand. Apps in a session share a private D-Bus session by default.
3. **Find a target.** A capture renders a window and its menus into an image. Observe queries the app’s AT-SPI2 accessibility tree over D-Bus. It can find a control by name or wait for text without analyzing pixels. If a custom widget exposes no useful information, the agent can still use the image.
4. **Send input.** For a right-click, Wayroom locates the surface under the requested window coordinates and delivers pointer events through its virtual seat. Nautilus opens its own menu. The agent can capture the result and click Copy, then paste into another window in the same session.

## What happens when you attach a window?

The app stays connected to Wayroom. The bridge creates a window on your desktop and presents the app’s content there. It forwards input and resize events back to Wayroom. This is how you can take over a running app without restarting it.

When supported, Wayroom renders into a DMA-BUF that the desktop compositor can import directly. Otherwise it presents pixels through Wayland shared memory. Detaching removes the desktop window and leaves the app running. On a headless machine the bridge can stay unused for the entire session.

## How capture and recording work

Apps send their window contents to the Wayroom compositor as Wayland surfaces. The window can stay detached, and other windows on your desktop never cover the captured image. Screenshots and recordings share the same rendering paths.

### How Wayroom captures a window

A request identifies a window by ID. The compositor includes its subsurfaces and visible popups, so a menu can extend the image beyond the main window. Wayroom chooses a rendering path for the whole scene each time it samples the window.

```mermaid
flowchart TD
    Window[Window and popups] --> Direct{Direct SHM read?}
    Direct -->|Yes| Read[Read client pixels]
    Direct -->|No| Software{Pixman compatible?}
    Software -->|Yes| Pixman[Compose in software]
    Software -->|No| GLES[Use GLES]
    Read --> Pixels[RGBA pixels and geometry]
    Pixman --> Pixels
    GLES --> Pixels
```

- **Direct read.** A single compatible, untransformed shared memory (SHM) buffer already contains the window image. Wayroom can read its pixels without creating a graphics context.
- **Pixman.** Smithay can combine compatible SHM surfaces, including menus and transformed content, on the CPU. This path also works without a GL context.
- **OpenGL ES (GLES).** Wayroom uses GLES for other scenes, including fractional viewport crops. Pixman rounds those crops outwards, which can pull neighboring pixels into the image. GLES can read a compatible native-size texture directly. Otherwise it renders the scene into a texture at the requested size before reading the pixels back.

For a screenshot, the daemon writes a PNG. The CLI captures at native resolution. MCP limits the longest side to 1280 pixels by default and accepts a different `max_dim`. It keeps the image dimensions, logical size and origin so a click on the screenshot maps back to the right place in the window, even when a menu extends past its top or left edge.

### How Wayroom records video

The recorder runs in the CLI or MCP server. It follows the focused window unless you select a window ID. It polls the daemon on its own video clock, so increasing the recording frame rate does not ask the app to redraw more often.

```mermaid
flowchart TD
    subgraph Daemon
        Sample[Capture and compare pixels]
        Events[Input and cursor state]
    end
    subgraph Recorder
        Live[Live: draw overlays]
        Store[Deferred: store changes]
        Store -->|After stop| Replay[Rebuild frames and draw overlays]
        Live --> Video[Convert to timestamped I420 frames]
        Replay --> Video
    end
    Sample -->|Pixel updates| Live
    Sample -->|Pixel updates| Store
    Events -->|Live indicators| Live
    Events -->|Timed events| Store
    Video -->|Matroska pipe| FFmpeg[FFmpeg encodes the MP4]
```

**When does Wayroom need new pixels?** The recorder checks window state before requesting an image. If only the agent’s cursor moves over a static window, the recorder can reuse the app image and redraw the old and new cursor positions. When the app updates the window or a popup moves, the recorder requests fresh pixels. Large windows can be scaled to fit the video canvas before transfer, leaving room for the caption.

**How much data crosses the process boundary?** An app may report that its entire window changed when only a button lit up. The daemon compares strips of pixels against its cached image and updates the changed regions in a private file. The recorder gets their coordinates over the session socket. A window or geometry change, or a missing cache entry, triggers a full refresh. The cache holds up to 32 sources within a shared 32 MiB budget and expires entries after two seconds of inactivity.

**How does a grid update?** The recorder requests changed windows in batches of up to four. Each cached window keeps its own private file across batches and layout changes. The recorder removes that file when the window leaves the grid or its image exceeds its share of the budget. The recorder keeps a clean background and up to 32 MiB of source images per grid. It restores the old pointer and label regions before drawing new ones. Layout transitions repaint the background. Once the scene settles, unchanged samples skip composition, conversion and encoding. The same worker that handles single-window video converts and sends one frame while the recorder samples the next.

**How does a still image keep its duration?** The recorder draws the cursor, action labels and transitions, then converts the result to I420 (planar YUV 4:2:0). FFmpeg receives these frames with timestamps through a Matroska pipe. The timestamps let a frame stay visible until the next change. A final timestamp preserves the last pause when recording stops.

### Live and deferred recording

| | Live (default) | Deferred |
| --- | --- | --- |
| During capture | Draw overlays and encode as changes arrive | Save compressed image changes and track input events |
| Temporary space | One file per cached source plus the current batch | Accumulate changes until export |
| On stop | Finish pending frames and finalize the MP4 | Replay the session and encode the MP4 |
| Best suited to | Long recordings or limited temporary space | Short demos where encoding competes with the app for CPU time |

Deferred recording stores small changes as strips. For a full image, it stores the first row and then the difference between each byte and the one above it. LZ4 compresses both kinds of updates losslessly. During export the recorder reconstructs each image in order, deletes the temporary file and uses the event timestamps to replay input. See [recording options and space requirements](usage.md#recording).

### What uses the GPU?

Rendering, capture and encoding make independent choices. The **app** renders its own content. The **compositor** selects a capture path based on the surfaces it receives. GLES can run on a GPU or a software driver such as Mesa’s llvmpipe. The **encoder** turns video frames into compressed video through FFmpeg.

Between capture and encoding, the recorder uses the CPU for overlays, scaling and conversion to I420. Grid mode also arranges the tiles on the CPU and caches unchanged cells. A hardware encoder accelerates compression. Its presence does not imply GPU composition or zero-copy capture. Check the CLI message `Recording with …` or the MCP start response for the selected encoder. The session's `gpu_backend` describes the compositor.

For example, `--encoder cpu` (MCP `"encoder": "cpu"`) selects software H.264 encoding. Chromium can still render on the GPU, and Wayroom can still use GLES to capture its window. Conversely, a window captured entirely through SHM can use a hardware video encoder.

## What stays separate?

The desktop clipboard stays separate by default, even while a window is attached. Apps still run with your user permissions and can read and write your files. Separate sessions prevent input conflicts, but apps can still share configuration files or reuse the same browser profile. See [session and clipboard settings](usage.md#session-and-clipboard).

## Where to start in the code

| Area | Source |
| --- | --- |
| CLI and MCP requests | [control.rs](https://github.com/kakxem/wayroom/blob/main/src/control.rs), [mcp](https://github.com/kakxem/wayroom/tree/main/src/mcp), [protocol.rs](https://github.com/kakxem/wayroom/blob/main/src/protocol.rs) |
| Session startup and request handling | [daemon](https://github.com/kakxem/wayroom/tree/main/src/daemon) |
| Input, windows, XWayland and accessibility | [compositor](https://github.com/kakxem/wayroom/tree/main/src/compositor) |
| Rendering and desktop integration | [render](https://github.com/kakxem/wayroom/tree/main/src/render), [bridge](https://github.com/kakxem/wayroom/tree/main/src/bridge) |
| Video encoding | [record.rs](https://github.com/kakxem/wayroom/blob/main/src/record.rs), [record](https://github.com/kakxem/wayroom/tree/main/src/record) |
