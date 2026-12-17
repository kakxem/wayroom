import { spawn, type ChildProcess } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";

const WORKDIR = path.resolve(import.meta.dir, "..");
const BIN = path.join(WORKDIR, "target/release/wayroom");
const NIRI_BIN = process.env.WAYROOM_E2E_NIRI_BIN || "niri";
const SWAY_BIN = process.env.WAYROOM_E2E_SWAY_BIN || "sway";
const SWAYMSG_BIN = process.env.WAYROOM_E2E_SWAYMSG_BIN || "swaymsg";

function sleep(ms: number) {
  return new Promise((r) => setTimeout(r, ms));
}

function assert(cond: unknown, msg: string): asserts cond {
  if (!cond) {
    throw new Error(`ASSERTION FAILED: ${msg}`);
  }
}

async function waitFor<T>(
  label: string,
  fn: () => Promise<T | null | false | undefined>,
  timeoutMs = 8000,
  stepMs = 100
): Promise<T> {
  const deadline = Date.now() + timeoutMs;
  while (Date.now() < deadline) {
    const val = await fn();
    if (val) return val;
    await sleep(stepMs);
  }
  throw new Error(`Timed out after ${timeoutMs}ms waiting for: ${label}`);
}

class McpClient {
  private proc: ChildProcess;
  private nextId = 1;
  private pending = new Map<number, { resolve: (v: any) => void; reject: (e: Error) => void }>();

  constructor(env: Record<string, string>) {
    this.proc = spawn(BIN, ["mcp"], {
      env: { ...process.env, ...env },
      stdio: ["pipe", "pipe", "pipe"],
    });
    const rl = readline.createInterface({ input: this.proc.stdout! });
    rl.on("line", (line) => {
      if (!line.trim()) return;
      const msg = JSON.parse(line);
      if (msg.id != null && this.pending.has(msg.id)) {
        const entry = this.pending.get(msg.id)!;
        this.pending.delete(msg.id);
        if (msg.error) {
          entry.reject(new Error(`MCP error ${msg.error.code}: ${msg.error.message}`));
        } else {
          entry.resolve(msg.result);
        }
      }
    });
    this.proc.stderr?.on("data", (d) => {
      const s = d.toString().trim();
      if (s) console.error(`[mcp stderr] ${s}`);
    });
  }

  request(method: string, params: unknown = {}): Promise<any> {
    const id = this.nextId++;
    const payload = JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n";
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.proc.stdin!.write(payload);
    });
  }

  notify(method: string, params: unknown = {}) {
    const payload = JSON.stringify({ jsonrpc: "2.0", method, params }) + "\n";
    this.proc.stdin!.write(payload);
  }

  async callTool(name: string, args: unknown = {}): Promise<{ text: any; image?: { data: string; mimeType: string } }> {
    const res = await this.request("tools/call", { name, arguments: args });
    if (res.isError) {
      throw new Error(`Tool ${name} returned error: ${res.content?.[0]?.text}`);
    }
    const textItem = res.content?.find((c: any) => c.type === "text");
    const imgItem = res.content?.find((c: any) => c.type === "image");
    return {
      text: textItem ? JSON.parse(textItem.text) : null,
      image: imgItem,
    };
  }

  close() {
    try {
      this.proc.stdin?.end();
      this.proc.kill("SIGTERM");
    } catch {}
  }
}

function assertValidPng(filePath: string) {
  assert(fs.existsSync(filePath), `PNG file missing: ${filePath}`);
  const buf = fs.readFileSync(filePath);
  assert(buf.length > 100, `PNG file too small (${buf.length} bytes): ${filePath}`);
  assert(
    buf[0] === 0x89 && buf[1] === 0x50 && buf[2] === 0x4e && buf[3] === 0x47,
    `Invalid PNG magic bytes in ${filePath}`
  );
  return buf.length;
}

type HostCompositor = {
  kind: "sway" | "niri";
  proc: ChildProcess;
  waylandDisplay: string;
  ipcSocket: string;
};

function hasCommand(bin: string): boolean {
  const res = Bun.spawnSync(["sh", "-c", `command -v ${JSON.stringify(bin)}`]);
  return res.exitCode === 0;
}

async function runHeadlessSway(tmpDir: string): Promise<HostCompositor> {
  const cfgPath = path.join(tmpDir, "headless-sway.conf");
  const readyFile = path.join(tmpDir, "sway-ready.json");
  const probeCmd = `node -e 'require("fs").writeFileSync(${JSON.stringify(readyFile)}, JSON.stringify({WAYLAND_DISPLAY: process.env.WAYLAND_DISPLAY, SWAYSOCK: process.env.SWAYSOCK}))'`;
  fs.writeFileSync(
    cfgPath,
    `output HEADLESS-1 resolution 1280x720\nexec ${probeCmd}\n`
  );

  const env: Record<string, string | undefined> = {
    ...process.env,
    WLR_BACKENDS: "headless",
    WLR_LIBINPUT_NO_DEVICES: "1",
    WLR_RENDERER_ALLOW_SOFTWARE: "1",
    XDG_CURRENT_DESKTOP: "sway",
  };
  delete env.WAYLAND_DISPLAY;
  delete env.DISPLAY;
  delete env.SWAYSOCK;
  delete env.NIRI_SOCKET;

  const proc = spawn(SWAY_BIN, ["-c", cfgPath], {
    env,
    stdio: ["ignore", "pipe", "pipe"],
  });

  const info = await waitFor(
    "headless Sway ready",
    async () => {
      if (fs.existsSync(readyFile)) {
        const txt = fs.readFileSync(readyFile, "utf8");
        if (txt.trim()) return JSON.parse(txt);
      }
      return null;
    },
    10000,
    100
  );

  return {
    kind: "sway",
    proc,
    waylandDisplay: info.WAYLAND_DISPLAY,
    ipcSocket: info.SWAYSOCK,
  };
}

async function runNestedNiri(tmpDir: string): Promise<HostCompositor> {
  const cfgPath = path.join(tmpDir, "nested-niri.kdl");
  const readyFile = path.join(tmpDir, "niri-ready.json");
  fs.writeFileSync(
    cfgPath,
    `hotkey-overlay { skip-at-startup; }\nprefer-no-csd\n`
  );

  const probeCmd = `node -e 'require("fs").writeFileSync(${JSON.stringify(readyFile)}, JSON.stringify({WAYLAND_DISPLAY: process.env.WAYLAND_DISPLAY, NIRI_SOCKET: process.env.NIRI_SOCKET}))'`;
  const proc = spawn(
    NIRI_BIN,
    ["-c", cfgPath, "--", "sh", "-c", probeCmd],
    {
      env: { ...process.env },
      stdio: ["ignore", "pipe", "pipe"],
    }
  );

  const info = await waitFor("nested stock Niri ready", async () => {
    if (fs.existsSync(readyFile)) {
      const txt = fs.readFileSync(readyFile, "utf8");
      if (txt.trim()) return JSON.parse(txt);
    }
    return null;
  }, 10000, 100);

  return {
    kind: "niri",
    proc,
    waylandDisplay: info.WAYLAND_DISPLAY,
    ipcSocket: info.NIRI_SOCKET,
  };
}

async function startHostCompositor(tmpDir: string): Promise<HostCompositor> {
  const pref = (process.env.WAYROOM_E2E_COMPOSITOR || "auto").toLowerCase();
  if (pref === "sway" || (pref === "auto" && hasCommand(SWAY_BIN) && hasCommand(SWAYMSG_BIN))) {
    return runHeadlessSway(tmpDir);
  }
  return runNestedNiri(tmpDir);
}

function collectSwayWindows(node: any, out: any[]) {
  if (typeof node?.pid === "number" && node.pid > 0) {
    out.push({ id: node.id, title: node.name ?? "", app_id: node.app_id ?? "" });
  }
  for (const key of ["nodes", "floating_nodes"]) {
    if (Array.isArray(node?.[key])) {
      for (const child of node[key]) collectSwayWindows(child, out);
    }
  }
}

function listHostWindows(host: HostCompositor): any[] {
  if (host.kind === "sway") {
    const out = Bun.spawnSync([SWAYMSG_BIN, "-t", "get_tree", "-r"], {
      env: { ...process.env, SWAYSOCK: host.ipcSocket },
    });
    if (out.exitCode !== 0) return [];
    const tree = JSON.parse(out.stdout.toString());
    const wins: any[] = [];
    collectSwayWindows(tree, wins);
    return wins;
  }
  const out = Bun.spawnSync([NIRI_BIN, "msg", "--json", "windows"], {
    env: { ...process.env, NIRI_SOCKET: host.ipcSocket },
  });
  if (out.exitCode !== 0) return [];
  return JSON.parse(out.stdout.toString());
}

async function main() {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "wayroom-e2e-"));
  const wayroomSocket = path.join(tmpDir, "wayroom.sock");
  let hostComp: HostCompositor | null = null;
  let mcp: McpClient | null = null;
  let daemonProc: ChildProcess | undefined;
  let sawDmabufPresentation = false;
  let shutdownError: unknown;

  try {
    console.log(`[1/5] Starting headless/nested host compositor for live attach/detach test...`);
    hostComp = await startHostCompositor(tmpDir);
    console.log(
      `  host compositor (${hostComp.kind}) ready: WAYLAND_DISPLAY=${hostComp.waylandDisplay}, IPC=${hostComp.ipcSocket}`
    );

    const commonEnv: Record<string, string> = {
      WAYROOM_SOCKET: wayroomSocket,
      WAYROOM_HOST_WAYLAND_DISPLAY: hostComp.waylandDisplay,
    };

    // Start explicit daemon child so we have its exact PID to cleanly terminate at end.
    daemonProc = spawn(BIN, ["daemon"], {
      env: { ...process.env, ...commonEnv, RUST_LOG: "info" },
      stdio: ["ignore", "ignore", "pipe"],
    });
    daemonProc.stderr?.on("data", (d) => {
      const s = d.toString().trim();
      if (s.includes("zero-copy GPU DMA-BUF")) sawDmabufPresentation = true;
      if (s && s.includes("ERROR")) console.error(`[daemon] ${s}`);
    });
    await waitFor("wayroom IPC socket", async () => fs.existsSync(wayroomSocket), 6000, 50);

    mcp = new McpClient(commonEnv);
    const init = await mcp.request("initialize", { protocolVersion: "2024-11-05" });
    assert(init.serverInfo?.name === "wayroom", "initialize serverInfo mismatch");
    mcp.notify("notifications/initialized");
    const tools = await mcp.request("tools/list");
    const names = new Set(tools.tools.map((tool: { name: string }) => tool.name));
    for (const name of ["spawn", "capture", "act", "attach", "detach", "close", "resize", "observe", "status", "wait_window"]) {
      assert(names.has(`wayroom_${name}`), `missing wayroom_${name}`);
    }
    console.log(`  MCP initialized (${tools.tools.length} tools).`);

    // ---------------------------------------------------------
    // Test 1: Headless Ghostty
    // ---------------------------------------------------------
    console.log(`[2/5] Test 1: Headless Ghostty + capture(max_dim=640) + click + type...`);
    const marker1 = path.join(tmpDir, "modeb_ok");
    const spawn1 = await mcp.callTool("wayroom_spawn", {
      command: ["ghostty", "-e", "sh"],
      width: 900,
      height: 600,
      wait_ms: 4000,
    });
    assert(spawn1.text.new_windows?.length >= 1, "Ghostty window did not map inside Wayroom");
    const ghosttyWin = spawn1.text.new_windows[0];
    const status1 = (await mcp.callTool("wayroom_status")).text;
    assert(status1.x11_display, "X11 display missing from status");
    console.log(
      `  Ghostty mapped as id=${ghosttyWin.id} (${ghosttyWin.width}x${ghosttyWin.height}), gpu=${status1.gpu_backend}, x11=${status1.x11_display}`
    );

    // Wait a moment for shell prompt to draw first frame
    await sleep(600);
    const cap1Path = path.join(tmpDir, "ghostty.png");
    const cap1 = await mcp.callTool("wayroom_capture", {
      id: ghosttyWin.id,
      path: cap1Path,
      max_dim: 640,
    });
    const png1Size = assertValidPng(cap1Path);
    assert(cap1.text.width <= 640 && cap1.text.height <= 640, "max_dim=640 not respected");
    assert(cap1.image?.data?.length, "MCP image base64 missing");

    const act1 = await mcp.callTool("wayroom_act", {
      id: ghosttyWin.id,
      actions: [
        {
          action: "drag",
          from_x: Math.round(cap1.text.width * 0.4),
          from_y: Math.round(cap1.text.height * 0.5),
          to_x: Math.round(cap1.text.width * 0.5),
          to_y: Math.round(cap1.text.height * 0.5),
          steps: 4,
          step_delay_ms: 8,
          coord_space: "image_px",
        },
        { action: "click", x: Math.round(cap1.text.width / 2), y: Math.round(cap1.text.height / 2), coord_space: "image_px" },
        { action: "wait", ms: 40 },
        { action: "type", text: `touch ${marker1}`, submit: true },
      ],
      max_dim: 640,
    });
    assert(act1.text.executed === 4, `expected 4 executed actions, got ${act1.text.executed}`);
    assert(act1.image?.data?.length, "wayroom_act default auto-capture image missing");
    await waitFor("Ghostty Wayroom marker file", async () => fs.existsSync(marker1), 6000, 100);
    console.log(`  PASS Test 1 (Ghostty capture ${cap1.text.width}x${cap1.text.height}, ${png1Size}B PNG, wayroom_act verified).`);

    // ---------------------------------------------------------
    // Test 2: Wayroom Nautilus GTK4 popup (isolate_dbus: true)
    // ---------------------------------------------------------
    console.log(`[3/5] Test 2: Headless Nautilus GTK4 xdg_popup (isolate_dbus: true)...`);
    const spawn2 = await mcp.callTool("wayroom_spawn", {
      command: ["nautilus", "--new-window", tmpDir],
      isolate_dbus: true,
      width: 960,
      height: 680,
      wait_ms: 6000,
    });
    let nautilusWin = spawn2.text.new_windows?.[0];
    if (!nautilusWin) {
      nautilusWin = (
        await mcp.callTool("wayroom_wait_window", {
          pid: spawn2.text.spawn.pid,
          timeout_ms: 8000,
        })
      ).text.window;
    }
    assert(nautilusWin, "Nautilus window did not appear");
    await sleep(800);

    const observed = await mcp.callTool("wayroom_observe", { id: nautilusWin.id });
    assert(Array.isArray(observed.text.elements), "observe should return an elements array");
    if (observed.text.elements.length) {
      const ref = observed.text.elements[0].ref;
      assert(typeof ref === "string", "expected an AT-SPI reference");
      await mcp.callTool("wayroom_act", {
        id: nautilusWin.id, capture: false, include_elements: false,
        actions: [{ action: "wait_for", ref, timeout_ms: 2000 }],
      });
    }

    const cap2BeforePath = path.join(tmpDir, "nautilus-before.png");
    const cap2 = await mcp.callTool("wayroom_capture", {
      id: nautilusWin.id,
      path: cap2BeforePath,
      max_dim: 640,
    });
    assertValidPng(cap2BeforePath);

    // Right-click inside content area to trigger GTK4 xdg_popup context menu (auto-capture + popup_rects!)
    const rightClickRes = await mcp.callTool("wayroom_act", {
      id: nautilusWin.id,
      actions: [
        {
          action: "click",
          x: Math.round(cap2.text.width * 0.65),
          y: Math.round(cap2.text.height * 0.55),
          button: "Right",
          coord_space: "image_px",
        },
      ],
    });
    assert(rightClickRes.image?.data?.length, "wayroom_act should auto-capture by default");
    assert(Array.isArray(rightClickRes.text.popup_rects), "wayroom_act should report popup_rects");
    assert(rightClickRes.text.elements === undefined, "AT-SPI response data should be opt-in");

    const popupReady = await waitFor(
      "Nautilus GTK4 popup_count > 0",
      async () => {
        const st = (await mcp.callTool("wayroom_status")).text;
        const w = st.windows.find((x: any) => x.id === nautilusWin.id);
        return w && w.popup_count > 0 ? w : null;
      },
      5000,
      100
    );
    const cap2PopupPath = path.join(tmpDir, "nautilus-popup.png");
    await mcp.callTool("wayroom_capture", {
      id: nautilusWin.id,
      path: cap2PopupPath,
      max_dim: 640,
    });
    const popupPngSize = assertValidPng(cap2PopupPath);

    await mcp.callTool("wayroom_act", {
      id: nautilusWin.id,
      actions: [{ action: "key", key: "Escape" }],
    });
    await sleep(250);
    await mcp.callTool("wayroom_close", { id: nautilusWin.id });
    console.log(
      `  PASS Test 2 (Nautilus id=${nautilusWin.id}, popup_count=${popupReady.popup_count}, popup capture ${popupPngSize}B).`
    );

    // ---------------------------------------------------------
    // Test 3: Wayroom XWayland
    // ---------------------------------------------------------
    console.log(`[4/5] Test 3: XWayland app via Smithay (${status1.x11_display})...`);
    const prevIds = ((await mcp.callTool("wayroom_status")).text.windows as any[]).map((w) => w.id);
    const spawn3 = await mcp.callTool("wayroom_spawn", {
      command: ["mpv", "--no-config", "--vo=x11", "--force-window=yes", "--idle=yes", "--geometry=420x300"],
      width: 480,
      height: 360,
      wait_ms: 5000,
    });
    let x11Win = spawn3.text.new_windows?.[0];
    if (!x11Win) {
      x11Win = await waitFor(
        "XWayland mpv window",
        async () => {
          const st = (await mcp.callTool("wayroom_status")).text;
          return st.windows.find((w: any) => !prevIds.includes(w.id) && w.width > 0);
        },
        7000,
        100
      );
    }
    await sleep(400);
    assert(x11Win.pid === spawn3.text.spawn.pid, "X11 PID does not match the MPV process");
    await mcp.callTool("wayroom_resize", { id: x11Win.id, width: 580, height: 360 });
    await waitFor("MPV resize", async () => {
      const { text } = await mcp!.callTool("wayroom_status");
      return text.windows.some((w: any) => w.id === x11Win.id && w.width === 580 && w.height === 360);
    });
    await mcp.callTool("wayroom_attach", { id: x11Win.id });
    await waitFor("X11 attach", async () => listHostWindows(hostComp!).length === 1);
    await mcp.callTool("wayroom_detach", { id: x11Win.id });
    await waitFor("X11 detach", async () => listHostWindows(hostComp!).length === 0);
    const cap3Path = path.join(tmpDir, "x11-mpv.png");
    await mcp.callTool("wayroom_capture", { id: x11Win.id, path: cap3Path, max_dim: 640 });
    const png3Size = assertValidPng(cap3Path);
    await mcp.callTool("wayroom_close", { id: x11Win.id });
    console.log(`  PASS Test 3 (XWayland window id=${x11Win.id} captured cleanly, ${png3Size}B PNG).`);

    // ---------------------------------------------------------
    // Test 4: Live host attach -> resize -> detach
    // ---------------------------------------------------------
    console.log(`[5/5] Test 4: Live host attach -> resize -> detach on ${hostComp.kind}...`);
    await mcp.callTool("wayroom_attach", {
      id: ghosttyWin.id,
      on_host_close: "Detach",
    });

    const hostWin = await waitFor(
      `native xdg_toplevel window in ${hostComp.kind}`,
      async () => {
        const wins = listHostWindows(hostComp!);
        return wins.find((w) => !w.title?.includes("modea"));
      },
      7000,
      100
    );
    const attachedStatus = (await mcp.callTool("wayroom_status")).text;
    assert(
      attachedStatus.windows.find((w: any) => w.id === ghosttyWin.id)?.attached === true,
      "Ghostty window should be attached=true"
    );

    await mcp.callTool("wayroom_resize", { id: ghosttyWin.id, width: 720, height: 480 });
    await sleep(300);
    const capAttachedPath = path.join(tmpDir, "ghostty-attached.png");
    await mcp.callTool("wayroom_capture", {
      id: ghosttyWin.id,
      path: capAttachedPath,
      max_dim: 640,
    });
    assertValidPng(capAttachedPath);

    // Regression: commands without a window must not claim the next unrelated window.
    // Independent launches should use the same private bus by default.
    const busAddress = async (label: string, preset?: string) => {
      const file = path.join(tmpDir, label);
      await mcp.callTool("wayroom_spawn", {
        command: ["sh", "-c", 'printf %s "$DBUS_SESSION_BUS_ADDRESS" > "$1"', "probe", file],
        preset,
        wait_ms: 0,
      });
      return await waitFor(label, async () =>
        fs.existsSync(file) && fs.readFileSync(file, "utf8"), 3000, 50);
    };
    const sharedBus = await busAddress("default-bus");
    assert(sharedBus !== process.env.DBUS_SESSION_BUS_ADDRESS, "inherited the host bus");
    assert(sharedBus === await busAddress("shared-bus", "dbus"), "private bus was not reused");
    assert(sharedBus !== await busAddress("temporary-bus", "ephemeral"), "ephemeral bus was shared");

    // The same executable must behave differently when started from the visible shell.
    const cmd = ["mpv", "--no-config", "--vo=x11", "--force-window=yes", "--idle=yes"];
    await mcp.callTool("wayroom_act", {
      id: ghosttyWin.id,
      actions: [{ action: "type", text: cmd.join(" "), submit: true }],
      capture: false,
    });
    const visible = await waitFor("MPV from attached terminal", async () => {
      const { text } = await mcp!.callTool("wayroom_status");
      return text.windows.find((w: any) => w.app_id === "mpv" && w.attached);
    });
    const bg = (await mcp.callTool("wayroom_spawn", { command: cmd, wait_ms: 5000 })).text;
    const hidden = bg.new_windows.find((w: any) => w.pid === bg.spawn.pid);
    assert(hidden && hidden.pid !== visible.pid, "missing distinct MPV client PIDs");
    await sleep(350);
    const current = (await mcp.callTool("wayroom_status")).text.windows;
    assert(current.some((w: any) => w.id === hidden.id && !w.attached), "agent MPV leaked onto desktop");
    assert(current.some((w: any) => w.id === visible.id && w.attached), "user MPV lost its attachment");
    for (const id of [hidden.id, visible.id]) await mcp.callTool("wayroom_close", { id });
    await waitFor("both MPV windows closed", async () => {
      const { text } = await mcp!.callTool("wayroom_status");
      return !text.windows.some((w: any) => w.app_id === "mpv");
    });
    console.log("  PASS X11 window routing and process identification.");

    // Test 4b: Secondary app launched from inside the compositor while a window is attached
    // (e.g. double-clicking an image in attached Nautilus) must auto-attach to host Niri!
    const childFromAttached = spawn("ghostty", ["-e", "sh"], {
      env: { ...process.env, WAYLAND_DISPLAY: status1.wayland_display },
      stdio: ["ignore", "ignore", "ignore"],
    });
    const autoAttachedWin = await waitFor(
      "secondary window auto-attached to host",
      async () => {
        const st = (await mcp.callTool("wayroom_status")).text;
        return st.windows.find((w: any) => w.id !== ghosttyWin.id && w.attached === true);
      },
      7000,
      100
    );
    await waitFor(
      "host compositor shows 2 attached windows",
      async () => listHostWindows(hostComp!).length >= 2,
      7000,
      100
    );

    // Test 4c: Explicit AI `wayroom_spawn` while another window is attached must stay headless!
    const bgSpawn = await mcp.callTool("wayroom_spawn", {
      command: ["ghostty", "-e", "sh"],
      width: 640,
      height: 480,
      wait_ms: 5000,
    });
    const bgWin = bgSpawn.text.new_windows?.[0];
    assert(bgWin, "background wayroom_spawn window did not appear while attached window active");
    assert(
      bgWin.attached === false,
      `explicit wayroom_spawn should stay headless (attached=false), got attached=${bgWin.attached}`
    );
    await sleep(300);
    assert(
      listHostWindows(hostComp!).length === 2,
      "headless wayroom_spawn should not have opened a 3rd window on host compositor"
    );

    await mcp.callTool("wayroom_close", { id: bgWin.id });
    await mcp.callTool("wayroom_close", { id: autoAttachedWin.id });
    try {
      childFromAttached.kill("SIGTERM");
    } catch {}
    await waitFor(
      "only primary attached window remains in host compositor",
      async () => listHostWindows(hostComp!).length === 1,
      5000,
      100
    );

    await mcp.callTool("wayroom_detach", { id: ghosttyWin.id });
    await waitFor(
      "attached window disappears from host compositor on detach",
      async () => listHostWindows(hostComp!).length === 0,
      5000,
      100
    );

    const markerAfterDetach = path.join(tmpDir, "after_detach_ok");
    await mcp.callTool("wayroom_act", {
      id: ghosttyWin.id,
      actions: [{ action: "type", text: `touch ${markerAfterDetach}`, submit: true }],
    });
    await waitFor(
      "inner Ghostty still alive after detach",
      async () => fs.existsSync(markerAfterDetach),
      6000,
      100
    );
    console.log(
      `  PASS Test 4 (attached host win id=${hostWin.id}, dmabuf_zero_copy=${sawDmabufPresentation}, resized & captured, detached cleanly, app stayed alive).`
    );

  } finally {
    try {
      mcp?.close();
    } catch {}
    // Keep the host and stderr alive until the daemon has finished cleanup.
    const daemon = daemonProc;
    if (daemon) {
      try {
        daemon.kill("SIGTERM");
        await waitFor(
          "daemon shutdown",
          async () => daemon.exitCode !== null || daemon.signalCode !== null,
          5000
        );
        if (daemon.exitCode !== 0) {
          throw new Error(`Daemon exited with ${daemon.signalCode ?? daemon.exitCode}`);
        }
      } catch (err) {
        shutdownError = err;
        daemon.kill("SIGKILL");
      } finally {
        daemon.stderr?.destroy();
      }
    }
    try {
      hostComp?.proc.kill("SIGTERM");
      hostComp?.proc.stdout?.destroy();
      hostComp?.proc.stderr?.destroy();
    } catch {}
    await sleep(300);
    try {
      fs.rmSync(tmpDir, { recursive: true, force: true });
    } catch {}
  }
  if (shutdownError) throw shutdownError;
  console.log("\nALL 4 E2E TESTS PASSED!");
}

main().catch((err) => {
  console.error("E2E FAILURE:", err);
  process.exit(1);
});
