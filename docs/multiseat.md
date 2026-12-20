# Multiple cursors in one session

A Wayland **seat** is a pointer and keyboard with their own focus. Wayroom starts with seat 0. Extra seats can work in separate windows or enter the same window. All clients see the native seats. Wayroom does not assign windows to seats, switch devices on an application's behalf or lock a window while someone types.

When a seat first sends input to a window already used by other seats, the CLI and MCP action result includes a `warnings` array listing their IDs. The input still goes through. If a later action in the batch fails, the error text includes the warning. The warning repeats only after leaving and returning. A seat counts as present until it sends input to another window or is removed, even if idle. Capturing or observing a window does not trigger a warning.

Disconnecting a leased MCP client releases its held keys and buttons. Pending drags and delayed clicks also check the request socket, including for manual CLI seats. A reused seat rejects activation tokens from the previous user.

**Upgrading a running session.** If MCP reports `unknown variant AcquireSeat`, the session still runs a single-seat daemon. Use `wayroom --session team --seat 0 mcp` to keep working with its original cursor. Save your work and restart the session with the new binary before using automatic reservations or additional seats.

## Share a project between agents

Start one `wayroom --session team mcp` stdio server per independent agent. Without an explicit seat, each connection reserves a pointer and keyboard on the first spawn, input batch or `wayroom_seat` acquisition. The daemon tries unused preallocated seats first, including seat 0, then creates a seat. Reading status or capturing a window does not consume one.

If `wayroom seat --help` is unavailable, [build from source](install.md#from-source) and point your MCP clients at the new binary.

| MCP tool | Arguments | Effect |
| --- | --- | --- |
| `wayroom_seat` | `{"action":"acquire","name":"Files"}` | Reserve or reuse this connection's default and return its ID |
| `wayroom_seat` | `{"action":"list"}` | Show active IDs, this connection's current ID and its leases |
| `wayroom_seat` | `{"action":"create","name":"Notes"}` | Reserve one more seat and return its ID |
| `wayroom_act` | `{"seat":1,"id":2,"actions":[{"action":"key","key":"End"}]}` | Use seat 1 for this batch only |
| `wayroom_seat` | `{"action":"name","id":1,"name":"Editor"}` | Rename a seat, omitting the ID for the default |
| `wayroom_seat` | `{"action":"release","id":1}` | Release a lease on this connection, omitting the ID for the default |

If agents share one server, the protocol cannot identify them individually. Reserve a seat per agent and pass its returned ID on every batch. A shared stdio server runs requests sequentially. Use separate servers for concurrent batches. Seat selection coordinates input and does not provide access control.

Switching sessions or closing the connection releases its leases. The daemon checks for closed sockets on seat operations and once per second, including after a crash. Idle live connections retain their seats. Temporary seats lose their devices on release. Preallocated seats stay available. Explicit CLI seats and connections pinned with `--seat` or `WAYROOM_SEAT` remain manually managed and can share IDs. Avoid mixing pinned and automatic seats unless you coordinate their IDs.

## Why does the second cursor move but do nothing?

**A visible cursor confirms that Wayroom received motion. The application may ignore input from that seat.** Even two independent instances can both listen to the first seat. A successful CLI or MCP response alone cannot confirm that an app accepted a click or saved a document.

These are observations from four-seat tests with native Wayland clients. Versions, toolkits and startup order can change the results. Seat numbers start at zero.

| Application | What happened | What to try |
| --- | --- | --- |
| Chromium 158 | Only seat 0 produced clicks and text on the test page, even with separate profiles. | Give each browser its own Wayroom session and profile. |
| Zed 1.30.2 | Only seat 3 saved edits in this run. That seat could edit all four files. | Check which seat works with a disposable file. Use separate sessions for parallel edits. |
| VS Code 1.133.0 | Only seat 0 responded in the initial test. Repeated crashes generated enough temporary core dump data to fill the host disk. | Avoid reproducing this test. VS Code is excluded from the test suite. |
| Nautilus 51.1 and Dolphin 26.08 | Four separate instances created four folders. In one window the four names merged into a single name. | Use separate windows and coordinate dialogs. In Dolphin two clicks 90 ms apart worked more reliably than an immediate double click. |
| LibreOffice Writer 26.8, GTK 3 | Four processes saved independently. A shared document had one insertion point. Concurrent saves across windows of one process sometimes missed edits. | Take turns editing a document. Save sequentially and verify the file on disk. |

In another run, switching seats left the rename dialog closed after F2 and the next keystrokes started a search. Check the selection and confirm the dialog is open before typing.

In an XWayland smoke test, one xterm received sequential lines from seats 0 and 1 after a click in the terminal. Typing immediately without a click delivered neither line, even with a single seat. This only checks delivery to one X11 window. Assume shared focus and coordinate input.

### Check a missing click or keystroke

1. Run `wayroom --session team seat list` and `wayroom --session team status`. Check the seat and window IDs. The window's `seats` array tracks last input positions and age in milliseconds. The legacy `focused` flag tracks seat 0.
2. In a disposable document, try a short, distinct string with each seat. Capture the window after each action. If only one seat works, try that same seat in the other window. If neither works, check window coordinates, modal dialogs and startup prompts.
3. If an app missed a newly created seat, try creating the seat **before** launching the app. MCP waits 60 ms after acquiring an extra seat. A busy client can take longer to bind its devices, and some clients only enumerate devices at startup. If both cursors work but text merges, the app probably shares a selection or caret. Coordinate writes, drag operations and shortcuts.
4. For reliable isolation, use separate sessions with their default seat 0. Single-instance apps may also require distinct temporary profiles. Sessions still share files.

These tests did not establish independent input for XWayland, attached desktop input or popup grabs. Start with detached native Wayland windows.

### Does each seat have its own clipboard?

Wayland tracks clipboard selections per seat. In a two-seat test with `wl-copy` and `wl-paste`, each seat retained its own text when given keyboard focus. Some applications use only the first seat or share clipboard state internally. Two visible cursors therefore do not guarantee independent copy and paste.

If agents need separate clipboards, use separate sessions and keep the [desktop clipboard bridge](usage.md#session-and-clipboard) set to `isolated` (the default).

## Create and use a seat

Use a fresh session name. Create the seats before launching the applications.

```sh
wayroom --session team seat create   # [1] on a fresh session
wayroom --session team seat list     # [0,1]
wayroom --session team seat name 1 "Editor"
wayroom --session team spawn -- nautilus --new-window
wayroom --session team status
# Substitute the actual window ID and logical coordinates.
wayroom --session team --seat 1 click 1 270 120
wayroom --session team capture 1 -o after.png
wayroom --session team seat remove 1
```

Seat 0 is permanent. Active IDs range from 0 to 31. Removing a seat releases its buttons and keys, disables its pointer and keyboard and makes the ID available again. Its Wayland global remains advertised without those capabilities. Finish outstanding actions before reusing an ID.

To preallocate four seats, use `WAYROOM_SEATS=4 wayroom session create team` with an unused name. The daemon reads the count once. Use `--seat N` or `WAYROOM_SEAT=N` for input. For MCP, start one process per seat, for example `wayroom --session team --seat 1 mcp`. Create that seat first. The CLI defaults to seat 0. MCP defaults to automatic allocation. Seat IDs and colors are stable across windows in multiseat mode.

## Demo walkthrough

In the [demo](../assets/demo.mp4), a script controls two seats named Vega and Leo across four windows. The numbers identify the windows.

1. Vega collects files in **Delivery** (1) while Leo writes a quick guide in **LibreOffice Writer** (2).
2. In **Controls** (3), Vega drags a selection box around the mouse and keyboard icons, right-clicks the selection, chooses **Copy** and pastes both files into **Delivery**.
3. In **Artwork** (4), Vega uses `Ctrl+A` and `Ctrl+C` to copy the Wayroom logo, then `Ctrl+V` to paste it into **Delivery**.
4. Vega closes the two source windows. Leo joins Vega in **Delivery**, right-clicks the logo, chooses **Copy** and pastes it into the guide. Wayroom warns the agent about the shared window and lets the click proceed.

## Record multiple windows

The grid is opt-in. Without `--windows`, video follows focus or stays on the specified window. Ordinary `capture ID` PNGs contain app pixels only. For a PNG with labels and pointers, use `record --windows ID -o annotated.png`.

Use fresh output paths. The grid includes detached windows. Check for sensitive content before sharing.

```sh
wayroom --session team record --windows all --duration 10 -o grid.mp4
wayroom --session team record --windows active --active-ms 1200 --duration 10 -o active.mp4
wayroom --session team record --windows 1,3 --cursor 0 --duration 10 -o selected.mp4
wayroom --session team record --windows all --no-cursor -o snapshot.png
```

You can start `all` and `active` before opening an app. An empty grid shows black. An explicit list needs at least one match at startup and the MP4 ends when the last selected window closes.

The grid defaults to 1280×720. Use `--adaptive` or `"adaptive":true` with `windows` to fit the initial grid inside 1920×1080 without stretching the application images. Dimensions are even and remain fixed during recording. Active mode sizes the canvas using all initially open windows so later activity can change the layout. Larger frames may reduce the capture rate. Both CLI and MCP grid PNGs support this option.

The grid centers an incomplete last row. With three or four windows, each pair sits close together at the center of the canvas. The third window starts centered below the first two, slides left when a fourth opens and returns to the center when it closes. Snapshots show the settled layout.

Grid recordings put the window number and title at the upper left. Attached windows, grid snapshots and grid videos share the same cursor renderer. Each cursor carries a color-coded name such as `Seat 0` or `Seat 1`. Its label expands when an action starts and contracts when idle. Names are session-local display labels (up to 32 characters). Use `wayroom --session team seat name 1 ""` to restore the default name. Removing a seat also clears its name.

A seat appears after its first input in a visible window. If it starts with the keyboard, Wayroom parks its cursor near the bottom of the window until the first pointer action. This display position does not move the Wayland pointer or click anything. Reading a window or taking a screenshot alone does not place a cursor.

The latest action appears beside the pointer for up to 1.4 seconds. Typing is labeled without repeating the text. Use `--no-actions` to hide action labels, `--no-cursor` to hide pointers and actions, or `--no-title` to hide the frame and title. `--cursor` filters pointers and names without restricting input or hiding application content. Use `--windows 1` for all cursors on one window. The original positional `record 1` uses the single-window recorder.

Active mode keeps windows with recent injected input visible for 2200 ms by default. It can miss activity between samples. If no windows qualify, the frame is blank. The compositor samples up to four windows per request. A grid can span multiple requests, so its tiles can differ slightly in time. When a seat changes windows, its pointer and label shrink at the old position and grow at the new one. When the visible windows change, the grid animates for 420 ms by default. Windows shrink out or grow in while the others move into place. Use `--no-transitions` or `"no_transitions": true` for direct cuts. Grid recording is live only. The same selection options work with `wayroom_record` in MCP.

### PNGs over MCP

Choose one target for `wayroom_capture`. Both modes return a PNG and metadata.

| Arguments | Result |
| --- | --- |
| `{"id":1,"max_dim":960}` | Application pixels, popups and a coordinate mapping for `image_px` |
| `{"windows":"1"}` | One window with all its visible seat cursors |
| `{"windows":"2,1","adaptive":true,"cursor":0}` | Two windows in that order, showing only seat 0's cursor |
| `{"windows":"active","active_ms":1500}` | Windows with recent input at the time of this snapshot |
| `{"windows":"all","clean":true}` | All windows without Wayroom decorations |

For a grid, `windows` is a string. The response includes the path, dimensions and ordered window IDs. The optional `path` must be a new file. Omit it for an automatically generated path. Grid snapshots also accept `no_title`, `no_actions` and `no_cursor`. Only individual captures accept `max_dim`. A restarted session may reuse window IDs. Check status and capture the target again. Wayroom rejects `image_px` coordinates tied to a previous instance.

**Click using a fresh individual capture.** A grid combines several scales and offsets. It leaves each window's last `image_px` mapping unchanged. An `active` snapshot sees current seat history only. A running video can retain a previous window briefly after the seat has moved on.

### Recording performance

CLI and MCP recordings default to **60 fps on every machine**. Use `--fps` or `"fps"` to set a sampling limit from 1 to 120. The output uses variable frame timing, so idle periods can contain very few frames. Asking for 120 fps cannot create intermediate positions if the agent only moves the pointer every 30 ms.

The recorder keeps a clean grid between samples and updates changed regions, including the previous and current cursor positions. Hardware video encoding can run alongside CPU composition. See [the capture and encoding paths](architecture.md#what-uses-the-gpu).

To reduce recording load, select only the windows you need or set `--fps 30` (`"fps":30` in MCP). Full-window video, transitions and larger canvases can cost more.

For browser video, check the stream's actual frame rate. In a Chromium 158 test, YouTube chose 480p30 automatically. The recording contained 37.4 window updates per second, including changes outside the video. Selecting 720p60 for the same segment produced 60 recorded frames per second. Playback rate and support for additional input seats are independent.

To check timing during motion, inspect the packet timestamps with `ffprobe -v error -select_streams v:0 -show_entries packet=pts_time -of csv=p=0 grid.mp4`. At 60 fps the ideal spacing is about 16.7 ms. At 120 fps it is 8.3 ms.

#### Comparing the single-seat and multiseat builds

We compared the v0.2.0 release build (`ff47d84`) with an earlier multiseat development build compiled in release mode. Each pair below shows the older build first. Values are medians of four runs. CPU counts 100% per core. Memory is the peak sampled sum of proportional set sizes (PSS), which accounts for shared pages. Both metrics cover the Wayroom daemons, recorder and FFmpeg, excluding apps and input clients.

**Four agents without recording.** Each [test window](../tools/seat-lab.c) received 241 pointer motions. The older build needed four sessions for independent input. The new build used four seats in one session.

| Machine | CPU | RAM (MiB) | Resident VRAM (MiB) |
| --- | ---: | ---: | ---: |
| Ryzen 7 5700X, AMD GPU | 4.7% → 3.5% | 86.4 → 28.2 | 100.2 → 25.0 |
| Raspberry Pi 4 | 17.5% → 16.7% | 122.3 → 45.0 | Shared RAM |

Including the four test windows and input clients, CPU on the Pi went from 66.5% to 72.8% with overlapping ranges. The clearest gain was lower memory use.

**One window recorded at 1280×720.** A 640×360 client redrew on continuous pointer motion. Both builds met the requested rate in the middle four seconds of six-second recordings.

| Machine and encoder | Matched fps | CPU | RAM (MiB) | Encoder busy |
| --- | ---: | ---: | ---: | ---: |
| PC, VA-API | 30 | 9.0% → 9.2% | 67.3 → 67.9 | 4.2% → 3.4% |
| PC, VA-API | 60 | 15.6% → 14.1% | 67.7 → 68.1 | 8.2% → 7.1% |
| Pi, V4L2 | 30 | 37.5% → 36.8% | 92.0 → 92.2 | Unavailable |
| Pi, V4L2 | 60 | 63.1% → 61.8% | 91.9 → 92.6 | Unavailable |

Using each build's **default** (30 → 60 fps) raised CPU from 9.0% to 14.1% on the PC and from 37.5% to 64.6% on the Pi. The matched 60 fps pair on the Pi was a separate run. Encoder busy time comes from AMD's per-process DRM counters. V4L2 did not report it.

Actual updates depend on the app. Scrolling through 270 folders in Nautilus at the default settings produced 15.3 → 18.6 recorded frames per second on the PC and 18.0 → 18.6 on the Pi. Both comparisons used `record 1`.

**Four windows in one video.** Only the new build supports `--windows all`. With four test clients moving their pointers every 25 ms, a 1280×720 grid at a 30 fps limit used 13.0% CPU on the PC and 62.8% on the Pi. Raising the limit to 60 yielded 44.1 recorded fps at 16.3% CPU on the PC and 60.0 fps at 115.3% CPU on the Pi. When pointer updates coincide, one frame can represent several changes. These rates depend on update timing and do not measure maximum throughput.

## Verify native input

The test client logs events received by each Wayland device. It draws its own colored dots and displays counters for the first four seats. The scripts use temporary sessions and close them on exit. The idle recording check needs FFmpeg with libx264 and ffprobe.

```sh
nix develop -c cargo build
nix-shell -p pkg-config wayland wayland-scanner wayland-protocols cairo libxkbcommon \
  --run 'tools/build-seat-lab.sh target/seat-lab'
python3 tests/multiseat.py target/debug/wayroom target/seat-lab
python3 tests/seat-count.py target/debug/wayroom target/seat-lab
python3 tests/mcp-seats.py target/debug/wayroom target/seat-lab
```
