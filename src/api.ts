import { invoke } from "@tauri-apps/api/core";
import type {
  PsOpFull,
  PsOpsPage,
  PsOpRow,
  Aggregate,
  LayerProgress,
  RecreateLast,
  RecreateState,
  TermChunk,
  TermSnapshot,
  SandboxInfo,
  ServiceId,
  ServiceInfo,
  SessionsSnapshot,
  SessyncStatus,
} from "./types";

/**
 * API layer – talks to the Tauri Rust backend via `invoke`.
 * Falls back to an in-browser mock when running under plain `vite dev`
 * (Playwright E2E drives the mock layer; see tests/e2e).
 */

function isTauri(): boolean {
  return typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;
}

// ── Mock state (browser-only) ───────────────────────────────────────

/** Mock's recreate driver: `tick` advances one timeline frame per poll. */
export interface RecreateMock {
  active: boolean;
  tick: number;
  error: string | null;
  cancelled: boolean;
  /** per-layer shape the mock stream emits: "docker" | "sbx" | "none" */
  layers: string;
  /** set once the caller pinned a shape; until then the stream auto-advances
   * from "none" to "docker" the way a real pull would */
  layersPinned?: boolean;
  /** freeze the frame counter (the wall clock keeps running on purpose) */
  hold?: boolean;
  /** "the registry answered with a manifest" (default true). false puts the
   * bar back in the indeterminate shape: no totals, no percentage. */
  plan?: boolean;
  last: RecreateLast | null;
  /** false = the synthesized layer bars instead of the terminal pane */
  terminal?: boolean;
}

interface MockState {
  services: Record<ServiceId, { name: string; subtitle: string; state: string }>;
  sandbox: SandboxInfo;
  sessions: SessionsSnapshot;
  recreate: RecreateMock;
  autostart: boolean;
  legacyDisabled: string[];
  psops: PsOpFull[]; // newest first
  sessync: SessyncStatus & { _tick: number }; // _tick drives the mock sync animation
}

// Deterministic ps_op_log fixtures for the PS Audit tab (mock mode).
function mkPsOps(): PsOpFull[] {
  const row = (
    id: number,
    ts: string,
    status: string,
    tool: string | null,
    exit: number | null,
    dur: number | null,
    command: string,
    stdout: string,
    stderr: string,
    error: string | null = null,
    stream = false
  ): PsOpFull => ({
    id, ts, status, tool, exit_code: exit, duration_ms: dur, method: tool ? "tools-call" : status === "auth_failed" ? "auth" : "ping",
    stream, stdout_truncated: false, error, command, stdout, stderr,
    request_id: `req-${id.toString(16)}`, client: `172.2${id % 10}.0.${id}:5${id % 1000} pi/1.3.0`,
  });
  return [
    row(101, "2026-10-26T09:41:02Z", "ok", "powershell", 0, 1234,
      "Get-Process | Sort-Object WS -Descending | Select-Object -First 10 Name, WS",
      "chrome chrome\nclaude node\nsvchost svchost", "", null, true),
    row(100, "2026-10-26T09:38:57Z", "timeout", "powershell", null, 120000,
      "iperf3 -s -D --logfile C:\\temp\\iperf.log ; while ($true) { Start-Sleep 5 }",
      "iperf3: Server listening on 5201 port 5201 (TCP) · accepted 0 connections in 120 s",
      "⚠ partial output — command tree killed on timeout (taskkill /T /F)",
      "[HOST_PS_GATEWAY_TIMEOUT] command exceeded its timeout; partial output attached", true),
    row(99, "2026-10-26T09:30:11Z", "auth_failed", null, null, 11,
      "", "", "", "[HOST_PS_GATEWAY_AUTH] invalid token fp sbx-cs", false),
    row(98, "2026-10-26T08:57:44Z", "ok", "powershell", 0, 380, "Get-Date",
      "2026-10-26T08:57:44Z", "", null, false),
    row(97, "2026-10-26T08:12:03Z", "client_disconnected", "powershell", null, 41000,
      "cargo build --release 2>&1 | Tee-Object build.log ; git push origin main",
      "   Compiling pi v0.1.0 (12/48)", "", "client disconnected mid-stream", true),
    row(96, "2026-10-26T08:02:19Z", "exec_failed", "powershell", 1, 210,
      "Remove-Item C:\\Windows\\Temp\\x -Recurse", "", "AccessDenied: C:\\Windows\\Temp\\x",
      null, false),
    row(95, "2026-10-26T07:55:00Z", "disabled", "powershell", null, 0,
      "Invoke-WebRequest http://example.com", "", "", "[HOST_PS_GATEWAY_DISABLED]", false),
    row(94, "2026-10-26T07:54:30Z", "ok", "health", null, 2, "", "", "", null, false),
  ];
}

const MOCK: MockState = {
  services: {
    pageant: {
      name: "Pageant SSH Agent",
      subtitle: "all ~/.ssh/*.ppk loaded (top-level only) · SSH_AUTH_SOCK maintained",
      state: "running",
    },
    bridge: {
      name: "Agent TCP Bridge",
      subtitle: "tcp://0.0.0.0:60022 · token-authenticated · Pageant WM_COPYDATA",
      state: "running",
    },
    notify: {
      name: "Notify Hub",
      subtitle: "http://0.0.0.0:60000/notify · Windows toast (reminder)",
      state: "running",
    },
    hostps: {
      name: "Host PowerShell MCP",
      subtitle:
        "http://0.0.0.0:37022/mcp · Bearer (HKCU HOST_PS_KEY) · audit → ~/.pi-su/ps-audit.db",
      state: "running",
    },
    sessync: {
      name: "Session Hub (pi-hub)",
      subtitle:
        "http://0.0.0.0:60030 · Bearer (~/.pi-hub/token) · upstream → https://pi.byte.art",
      state: "running",
    },
  },
  sandbox: {
    state: "detached",
    kit: "zot.byte.art/blackbox/pi-kit:20261025.150332.857",
    mount_path: "C:\\Users\\ele\\Tea",
    kit_repo: "zot.byte.art/blackbox/pi-kit",
  },
  sessions: {
    has_data: true,
    poll_error: "",
    sessions: [
      { name: "socket_20261025.150210.447", live: true },
      { name: "socket_20261025.143955.208", live: true },
      { name: "socket_20261025.091612.863", live: true },
      { name: "socket_20261024.221503.102", live: false },
    ],
  },
  recreate: {
    active: false,
    tick: 0,
    error: null,
    cancelled: false,
    layers: "none",
    last: null,
    terminal: true,
  },
  autostart: true,
  legacyDisabled: [],
  psops: mkPsOps(),
  sessync: {
    _tick: -1,
    service: "running",
    serviceMsg: "http://0.0.0.0:60030 · upstream https://pi.byte.art",
    mode: "idle",
    chip: "Synced",
    caption: "nookhub → pi.byte.art",
    cancelled: false,
    pct: 100,
    phase: "",
    humanLine: "",
    protoLine:
      "DONE push files=12 fail=0 bytes=8493412 rate=943715/s secs=9 · DONE pull files=3 fail=0",
    filesDone: 0,
    filesTotal: 0,
    bytesDone: 0,
    bytesTotal: 0,
    rateBps: 0,
    elapsedS: 0,
    lastOk: true,
    lastAtMs: Date.now() - 120_000,
    lastSummary:
      "Last sync 2 min ago — ↑ 12 files (8.1 MB) pushed · ↓ 3 files (1.2 MB) pulled",
    lastProtocol:
      "DONE push files=12 fail=0 bytes=8493412 rate=943715/s secs=9 · DONE pull files=3 fail=0",
    errHuman: "",
    errEvidence: "",
    details: [],
    tokenPresent: true,
    trackedFiles: 41,
    trackedBytes: 460000000,
    nodeName: "nookhub",
    hubUrl: "https://pi.byte.art",
  },
};

const RECREATE_STEPS = ["rm", "resolve latest kit", "run -d", "wait ready", "push tokens"];

/** Deterministic knobs for Playwright. */
declare global {
  interface Window {
    __mock?: {
      setSandbox(state: SandboxInfo): void;
      setSessions(s: SessionsSnapshot): void;
      setServiceState(id: ServiceId, state: string): void;
      setPsOps(rows: PsOpFull[]): void;
      setSessync(st: Partial<SessyncStatus>): void;
      /** Place the recreate mock at an arbitrary point of its timeline. */
      setRecreate(st: Partial<RecreateMock>): void;
      reset(): void;
    };
  }
}
if (typeof window !== "undefined" && !isTauri()) {
  window.__mock = {
    setSandbox: (s) => (MOCK.sandbox = s),
    setSessions: (s) => (MOCK.sessions = s),
    setServiceState: (id, state) => {
      MOCK.services[id].state = state;
    },
    setPsOps: (rows) => {
      MOCK.psops = [...rows].sort((a, b) => b.id - a.id);
    },
    setSessync: (st) => {
      Object.assign(MOCK.sessync, st);
      if (st.mode !== undefined && st.mode !== "pull" && st.mode !== "push")
        MOCK.sessync._tick = -1;
    },
    setRecreate: (st) => {
      Object.assign(MOCK.recreate, st);
      // pinning a shape stops the stream from drifting to another grammar
      if (st.layers !== undefined) MOCK.recreate.layersPinned = true;
    },
    reset: () => void location.reload(),
  };
}

function delay(ms: number): Promise<void> {
  return new Promise((r) => setTimeout(r, ms));
}

// ── Commands (mirror the Tauri IPC interface) ───────────────────────

export async function getServices(): Promise<ServiceInfo[]> {
  if (isTauri()) return invoke<ServiceInfo[]>("get_services");
  return (Object.entries(MOCK.services) as [ServiceId, (typeof MOCK.services)[ServiceId]][]).map(
    ([id, s]) => ({ id, name: s.name, subtitle: s.subtitle, state: s.state as ServiceInfo["state"] })
  );
}

export async function startService(id: ServiceId): Promise<void> {
  if (isTauri()) return invoke("start_service", { id });
  await delay(150);
  MOCK.services[id].state = "running";
}

export async function stopService(id: ServiceId): Promise<void> {
  if (isTauri()) return invoke("stop_service", { id });
  await delay(150);
  MOCK.services[id].state = "stopped";
}

export async function getSandbox(): Promise<SandboxInfo> {
  if (isTauri()) return invoke<SandboxInfo>("get_sandbox");
  return { ...MOCK.sandbox };
}

export async function recreateSandbox(): Promise<void> {
  if (isTauri()) return invoke("recreate_sandbox");
  if (MOCK.recreate.active) throw new Error("recreate already running");
  // A new run means a new terminal buffer (the real ring bumps its epoch).
  MOCK_TERM.epoch += 1;
  MOCK_TERM.chunks = [];
  MOCK.recreate = {
    active: true,
    tick: 0,
    error: null,
    cancelled: false,
    layers: "none",
    last: MOCK.recreate.last,
  };
}

export async function cancelRecreate(): Promise<void> {
  if (isTauri()) return invoke("cancel_recreate");
  if (!MOCK.recreate.active) throw new Error("no recreate is running");
  MOCK.recreate.cancelled = true;
  MOCK.recreate.active = false;
}

/** Mock fixture layers: 4 layers, totals known, advancing with `tick`. */
/** Frozen origin of the mock clock: every mock frame is derived from it. */
const MOCK_T0 = Date.now();

const MOCK_LAYER_IDS = ["a1b2c3d4e5f6", "7f0e91aa22b3", "c0ffee123456", "deadbeef0001"];
const MOCK_LAYER_TOTALS = [45_600_000, 88_400_000, 12_897_280, 3_200_000];

function mockLayers(tick: number): LayerProgress[] {
  return MOCK_LAYER_IDS.map((id, i) => {
    const total = MOCK_LAYER_TOTALS[i];
    // each layer takes 3 ticks to come in, staggered by its index
    const p = Math.max(0, Math.min(1, (tick - 8 - i * 3) / 3));
    const done = Math.round(total * p);
    const phase =
      p <= 0 ? "waiting" : p < 0.55 ? "downloading" : p < 0.85 ? "extracting" : "done";
    return {
      id,
      phase,
      done,
      total,
      pct: p <= 0 ? 0 : Math.min(100, Math.round(p * 100)),
      rateBps: phase === "downloading" ? 12_400_000 : 0,
      etaS: phase === "downloading" ? Math.max(1, Math.round((total - done) / 12_400_000)) : 0,
      known: true,
    };
  });
}

/**
 * The registry manifest the backend asks for (`zot::image_plan`): layer
 * digest prefix + compressed size, from a real 44-layer / ~730 MB kit pull.
 * The mock prices rows through it exactly like `PullLog::set_plan`, so a
 * completion line that carries no size still gets the size the manifest
 * declared. `plan: false` in a test means "the registry did not answer" and
 * takes the UI back to the indeterminate shape.
 */
const MOCK_PLAN: Array<[string, number]> = [
  ["5a847a007013", 1_417_319],
  ["acae77c6e1da", 1_946],
  ["2aa292c89d82", 101],
  ["8f0e85e7e561", 6_860_000],
  ["4f4fb700ef54", 6_963],
  ["eff95a18b27d", 1_946],
  ["41634c202057", 6_963],
  ["4bef6720c412", 302_113_000],
  ["fbbf36056b16", 5_400_000],
  ["775896cc4382", 7_700_000],
  ["9c1d2e3f4a5b", 210_000_000],
  ["b6a7c8d9e0f1", 188_743_680],
];
/** layers the manifest declares but the stream has not printed yet */
const MOCK_PLAN_PENDING = 32;
const MOCK_PLAN_PENDING_BYTES = 6_400_000;
const MOCK_PLAN_TOTAL =
  MOCK_PLAN.reduce((a, [, s]) => a + s, 0) + MOCK_PLAN_PENDING_BYTES;
const MOCK_PLAN_LAYERS = MOCK_PLAN.length + MOCK_PLAN_PENDING;

/**
 * Mirror of `pulllog::sbx_layer_line` for MOCK_SBX_LAYER_LINES below: a size
 * on the line means the row came with one; without a size the manifest's own
 * number is used, and only when THAT is missing too does the row stay
 * unpriced. Never invent a number here.
 */
function mockSbxLayers(tick: number, plan: boolean): LayerProgress[] {
  const rows: Array<[string, string, number]> = [
    ["acae77c6e1da", "done", 0],
    ["2aa292c89d82", "done", 0],
    ["8f0e85e7e561", "done", 0],
    ["4f4fb700ef54", "cached", 0],
    ["eff95a18b27d", "done", 1_946],
    ["41634c202057", "done", 6_963],
    ["4bef6720c412", "done", 0],
    ["fbbf36056b16", "done", 0],
    ["775896cc4382", "done", 0],
    ["5a847a007013", "done", 0],
    ["9c1d2e3f4a5b", "done", 0],
    ["b6a7c8d9e0f1", "done", 0],
  ];
  const seen = Math.max(0, Math.min(rows.length, tick - 6));
  return rows.slice(0, seen).map(([id, phase, size]) => {
    let total = size;
    if (total === 0 && plan) total = MOCK_PLAN.find(([d, s]) => d === id)?.[1] ?? 0;
    const complete = phase === "done" || phase === "cached";
    const done = total > 0 && complete ? total : size;
    return {
      id,
      phase,
      done,
      total,
      pct: total > 0 ? Math.min(100, Math.round((done / total) * 100)) : 0,
      rateBps: 0,
      etaS: 0,
      known: total > 0,
    };
  });
}

/** Mirror of `PullLog::aggregate`. Totals come from the manifest when there
 * is one, from the stream otherwise, and from nowhere if neither answered —
 * which is `pct: -1`, not a guess. */
function mockAggregate(
  layers: LayerProgress[],
  plan: boolean
): Aggregate | null {
  if (layers.length === 0) return null;
  const complete = (l: LayerProgress) => l.phase === "done" || l.phase === "cached";
  const layersDone = layers.filter(complete).length;
  const unresolved = layers.filter((l) => l.total === 0).length;
  const streamBytes = layers.reduce((a, l) => a + l.total, 0);
  // Mirror of PullLog::known / PullLog::aggregate: publish a total only when
  // it can be trusted (a manifest, or every row priced), otherwise 0 / -1.
  const known =
    plan || (layers.length > 0 && layers.every((l) => l.total > 0) && streamBytes > 0);
  const source: Aggregate["source"] = !known ? "none" : plan ? "manifest" : "stream";
  const bytesTotal = known ? (plan ? MOCK_PLAN_TOTAL : streamBytes) : 0;
  let bytesDone = layers.reduce((a, l) => a + l.done, 0);
  if (bytesTotal > 0 && bytesDone > bytesTotal) bytesDone = bytesTotal;
  // No rate in the mock: the frame is static, so any throughput number would
  // be invented. The UI hides the rate/eta segments at 0.
  return {
    bytesDone,
    bytesTotal,
    layersDone,
    layersTotal: bytesTotal > 0 && plan ? MOCK_PLAN_LAYERS : 0,
    pct: bytesTotal > 0 ? Math.min(99, Math.round((bytesDone * 100) / bytesTotal)) : -1,
    rateBps: 0,
    etaS: 0,
    source,
    unresolved,
  };
}

/** The grammar a real 2026-12-20 sbx pull printed (fixtures/sbx_run_pull_ok.txt). */
const MOCK_SBX_LAYER_LINES = [
  "info 5a847a007013 downloaded",
  "  acae77c6e1da downloaded",
  "  2aa292c89d82 downloaded",
  "  8f0e85e7e561 downloaded",
  "  4f4fb700ef54 already present",
  "  eff95a18b27d downloaded  1.9 kB",
  "  41634c202057 downloaded  6.8 kB",
  "  4bef6720c412 downloaded",
  "  fbbf36056b16 downloaded",
  "  775896cc4382 downloaded",
  "  9c1d2e3f4a5b downloaded",
  "  b6a7c8d9e0f1 downloaded",
];

const MOCK_RUN_LOG = [
  "── RESOLVE SETUP",
  "   resolving configuration…",
  "     kit        zot.byte.art/blackbox/pi-kit:20261220.145304.319",
  "   ✓ configuration resolved",
  "── PREPARE IMAGE",
  "   → pull zot.byte.art/blackbox/pi-agent:20261220.145304.319",
  "a1b2c3d4e5f6: Pulling fs layer",
  "7f0e91aa22b3: Downloading  12.3MB/45.6MB",
  "c0ffee123456: Extracting   34MB/88.4MB",
  "Status: Downloaded newer image",
  ...MOCK_SBX_LAYER_LINES,
];

/**
 * Scripted stand-in for the `run -d` pseudoconsole, in the grammar the real
 * capture has (`src-tauri/fixtures/sbx-run-d-pty.raw`): CRLF section headers,
 * `\r` spinner repaints on one line, ANSI colours, and the sandbox id last.
 * The mock exists so the terminal pane is testable without a host sandbox.
 */
const MOCK_TERM_SCRIPT: string[] = [
  "\u001b[90m── RESOLVE SETUP\u001b[0m\r\n",
  "   resolving configuration…\r\n",
  "     kit        zot.byte.art/blackbox/pi-kit:20261220.145304.319\r\n",
  "   \u001b[32m✓\u001b[0m configuration resolved\r\n",
  "\u001b[90m── PREPARE IMAGE\u001b[0m\r\n",
  "   → pull zot.byte.art/blackbox/pi-agent:20261220.145304.319\r\n",
  "   ⠙ pulling image…\r",
  "   ⠹ pulling image…\r",
  "   ⠸ pulling image…\r",
  "   ⠼ pulling image…\r",
  "   \u001b[32m✓\u001b[0m image ready\r\n",
  "\u001b[90m── CREATE SANDBOX\u001b[0m\r\n",
  "   \u001b[32m✓\u001b[0m Created sandbox pi-ai\r\n",
  "Starting pi-agent agent in sandbox 'pi-ai'...\r\n",
  "0d4e5f6a-1b2c-4d3e-9f8a-7b6c5d4e3f2a\r\n",
];

const MOCK_TERM = {
  epoch: 0,
  chunks: [] as TermChunk[],
  cols: 120,
  rows: 30,
};

/** Reveal frames in step with the recreate mock's own tick. */
function mockTerminal(since: number): TermSnapshot {
  const m = MOCK.recreate;
  if (!m.active && !m.last && MOCK_TERM.chunks.length === 0) {
    return {
      epoch: MOCK_TERM.epoch,
      seq: 0,
      droppedBytes: 0,
      cols: MOCK_TERM.cols,
      rows: MOCK_TERM.rows,
      chunks: [],
      open: false,
    };
  }
  const revealed = m.active
    ? Math.max(0, Math.min(MOCK_TERM_SCRIPT.length, m.tick - 2))
    : MOCK_TERM_SCRIPT.length;
  while (MOCK_TERM.chunks.length < revealed) {
    MOCK_TERM.chunks.push({
      seq: MOCK_TERM.chunks.length + 1,
      text: MOCK_TERM_SCRIPT[MOCK_TERM.chunks.length],
    });
  }
  const chunks = MOCK_TERM.chunks.filter((c) => c.seq > since);
  return {
    epoch: MOCK_TERM.epoch,
    seq: MOCK_TERM.chunks.length,
    droppedBytes: 0,
    cols: MOCK_TERM.cols,
    rows: MOCK_TERM.rows,
    chunks,
    // open while the run is going; closed (buffer still readable) after
    open: m.active,
  };
}

/** Terminal frames of the `run -d` step after the pane's cursor `since`. */
export async function getRecreateTerminal(since: number): Promise<TermSnapshot> {
  if (isTauri()) return invoke<TermSnapshot>("get_recreate_terminal", { since });
  return mockTerminal(since);
}

/** Report the grid xterm laid out so the pseudoconsole wraps to it. */
export async function resizeRecreateTerminal(
  cols: number,
  rows: number,
): Promise<void> {
  if (isTauri()) return invoke("resize_recreate_terminal", { cols, rows });
  MOCK_TERM.cols = cols;
  MOCK_TERM.rows = rows;
}

export async function getRecreateState(): Promise<RecreateState> {
  if (isTauri()) return invoke<RecreateState>("get_recreate_state");
  const m = MOCK.recreate;
  if (m.active) {
    // `hold` keeps the frame frozen so a test can watch wall-clock-driven
    // behaviour (the ticking header) without the run marching on underneath.
    if (!m.hold) m.tick += 1;
    // an unpinned mock follows the real stream's arc: sections first, then
    // per-layer rows; whatever a test pinned stays pinned.
    if (m.tick >= 8 && !m.layersPinned) m.layers = "docker";
    if (m.tick >= RECREATE_STEPS.length + 12) {
      m.active = false;
      m.last = {
        at_ms: Date.now(),
        status: "ok",
        step: "",
        error: "",
        from_kit: "zot.byte.art/blackbox/pi-kit:20261213.193449.220",
        to_kit: "zot.byte.art/blackbox/pi-kit:20261220.145304.319",
        ms: 421_000,
        layers: m.layers,
      };
    }
  } else if (m.cancelled && m.last?.status !== "cancelled") {
    m.last = {
      at_ms: Date.now(),
      status: "cancelled",
      step: "run -d",
      error: "",
      from_kit: "zot.byte.art/blackbox/pi-kit:20261213.193449.220",
      to_kit: "zot.byte.art/blackbox/pi-kit:20261220.145304.319",
      ms: 180_000,
      layers: m.layers,
    };
  }
  const t = m.tick;
  const planOn = m.plan !== false;
  const steps = RECREATE_STEPS.map((label, i) => {
    const runIdx = 2;
    const status = m.cancelled && i >= runIdx
      ? (i === runIdx ? ("skipped" as const) : ("pending" as const))
      : t > i + 1 ? ("done" as const) : t === i + 1 ? ("active" as const) : ("pending" as const);
    const isRun = i === runIdx;
    const done = isRun && (status === "done" || m.tick >= RECREATE_STEPS.length + 12);
    const layers = !isRun
      ? []
      : m.layers === "sbx"
        ? mockSbxLayers(t, planOn)
        : m.layers === "docker"
          ? mockLayers(t)
          : [];
    // docker rows carry their own totals (the stream declared them), so the
    // mock reports them as source "stream" the way PullLog does.
    const progress = isRun ? mockAggregate(layers, m.layers === "docker" ? false : planOn) : null;
    return {
      label,
      status,
      ms: status === "done" || status === "skipped" ? (isRun ? 380_000 : 1_200 + i * 400) : 0,
      // the running step's clock: MOCK_T0 + i steps, so the header and the
      // node both tick while nothing has finished yet
      startedAtMs: status === "pending" ? 0 : MOCK_T0 + i * 250,
      progress,
      detail: isRun && progress
        ? progress.bytesTotal > 0
          ? `pull ${progress.layersDone}/${progress.layersTotal || layers.length} layers`
          : `${progress.layersDone} layer${progress.layersDone === 1 ? "" : "s"} downloaded · total size unknown`
        : i === 1 && status === "done"
          ? "zot.byte.art/blackbox/pi-kit:20261220.145304.319"
          : status === "skipped" ? "stopped by user" : "",
      log: isRun && t > 6 ? MOCK_RUN_LOG.slice(0, Math.min(MOCK_RUN_LOG.length, t - 5)) : [],
      layers,
      // mirror of PullLog::known — percentages are trustworthy only when
      // EVERY row declares a total; one sizeless layer makes the whole
      // aggregate unknown (the Rust side is tested on exactly this).
      layersKnown: layers.length > 0 && (planOn || layers.every((l) => l.known)),
      // keep the mock's own view of `done` for the finished-run case
      ...(done ? {} : {}),
    };
  });
  return {
    terminal: m.terminal !== false,
    active: m.active,
    startedAtMs: m.tick > 0 ? MOCK_T0 : 0,
    steps,
    error: m.error,
    cancelled: m.cancelled,
    last: m.last,
  };
}

function mockDiagnosticsText(st: RecreateState): string {
  const lines = [
    "pi-supervisor recreate diagnostics",
    "=================================",
    "app            : pi-supervisor 0.1.0 (mock)",
    "sbx            : sbx v0.46.0",
    "sandbox name   : pi-ai",
    "kit (current)  : zot.byte.art/blackbox/pi-kit:20261220.145304.319",
    "workspace      : C:\\Users\\ele\\Tea",
    "run timeout    : none (Stop button only)",
    "",
    "timeline",
    "--------",
  ];
  st.steps.forEach((s, i) => {
    lines.push(`${i}. [${s.status}] ${s.label}${s.ms ? ` · ${s.ms} ms` : ""}${s.detail ? ` · ${s.detail}` : ""}`);
    s.log.forEach((l) => lines.push(`   | ${l}`));
  });
  return lines.join("\n");
}

export async function getRecreateDiagnostics(): Promise<string> {
  if (isTauri()) return invoke<string>("get_recreate_diagnostics");
  return mockDiagnosticsText(await getRecreateState());
}

/** Mock clipboard failure switch: set `window.__pisuMockClipboardFail = true`. */
export async function copyRecreateDiagnostics(): Promise<string> {
  if (isTauri()) return invoke<string>("copy_recreate_diagnostics");
  const text = await getRecreateDiagnostics();
  if ((window as unknown as { __pisuMockClipboardFail?: boolean }).__pisuMockClipboardFail) {
    throw new Error("clipboard unavailable: Set-Clipboard failed — text returned instead");
  }
  return text;
}

export async function pushTokens(): Promise<string> {
  if (isTauri()) return invoke<string>("push_tokens");
  await delay(300);
  if (MOCK.sandbox.state === "not-created") throw new Error("sandbox pi-ai is not created");
  return "push-tokens: all tokens installed in pi-ai";
}

export async function getSessions(): Promise<SessionsSnapshot> {
  if (isTauri()) return invoke<SessionsSnapshot>("get_sessions");
  return { ...MOCK.sessions, sessions: [...MOCK.sessions.sessions] };
}

export async function attachSession(name: string): Promise<void> {
  if (isTauri()) return invoke("attach_session", { name });
  await delay(100); // no-op in the mock (no Windows Terminal here)
}

export async function getAutostart(): Promise<boolean> {
  if (isTauri()) return invoke<boolean>("get_autostart");
  return MOCK.autostart;
}

/** True when config.json failed to parse at startup (defaults in use). */
export async function getConfigCorrupt(): Promise<boolean> {
  if (isTauri()) return invoke<boolean>("get_config_corrupt");
  return false;
}

export async function setAutostart(on: boolean): Promise<void> {
  if (isTauri()) return invoke("set_autostart", { on });
  MOCK.autostart = on;
}

export async function disableLegacyStartup(): Promise<string[]> {
  if (isTauri()) return invoke<string[]>("disable_legacy_startup");
  const renamed = ["pageant-bootstrap.cmd", "server.vbs", "pi-obs-wake.vbs"].map(
    (f) => `${f}.disabled`
  );
  MOCK.legacyDisabled = renamed;
  return renamed;
}

// ── PS Audit (ps_op_log) ────────────────────────────────────────────

export async function getPsOps(q: string, page: number, pageSize: number): Promise<PsOpsPage> {
  if (isTauri()) return invoke<PsOpsPage>("get_ps_ops", { q, page, pageSize });
  await delay(60);
  const needle = q.trim().toLowerCase();
  const hit = (r: PsOpFull) =>
    !needle ||
    r.command.toLowerCase().includes(needle) ||
    r.stdout.toLowerCase().includes(needle) ||
    r.stderr.toLowerCase().includes(needle);
  const rows = MOCK.psops.filter(hit);
  const start = (Math.max(1, page) - 1) * pageSize;
  return {
    total: rows.length,
    rows: rows.slice(start, start + pageSize).map((r) => ({
      id: r.id,
      ts: r.ts,
      status: r.status,
      exit_code: r.exit_code,
      duration_ms: r.duration_ms,
      tool: r.tool,
      stream: r.stream,
      stdout_truncated: r.stdout_truncated,
      error: r.error,
      preview: r.command.split("\n")[0] ?? "",
    })),
  };
}

export async function getPsOpDetail(id: number): Promise<PsOpFull | null> {
  if (isTauri()) return invoke<PsOpFull | null>("get_ps_op_detail", { id });
  await delay(40);
  return MOCK.psops.find((r) => r.id === id) ?? null;
}

// ── Session Sync (pi-hub) ──────────────────────────────────────

export async function getSessyncStatus(): Promise<SessyncStatus> {
  if (isTauri()) return invoke<SessyncStatus>("get_sessync_status");
  const m = MOCK.sessync;
  // Drive the fake pull→push animation one step per poll (2 s tick).
  if (m._tick >= 0) {
    m._tick += 1;
    const t = m._tick;
    if (t <= 6) {
      const pct = Math.min(99, t * 17);
      Object.assign(m, {
        mode: "pull",
        chip: "Syncing",
        caption: "pull → push",
        phase: `pull ${Math.max(1, Math.round((pct / 100) * 29))} of 29`,
        pct,
        bytesDone: Math.round((pct / 100) * 4301184),
        bytesTotal: 4301184,
        rateBps: 524288,
        elapsedS: t * 2,
        humanLine: `1.9 MB / 4.1 MB · 512 KB/s · ${Math.max(1, Math.round((pct / 100) * 29))} of 29 files · elapsed ${t * 2} s`,
        protoLine: `PROGRESS pull ${Math.max(1, Math.round((pct / 100) * 29))}/29 ${pct} ${m.bytesDone}/4301184 524288 2026-12-17T14-10-58.jsonl`,
      });
    } else if (t <= 10) {
      const pct = Math.min(99, (t - 6) * 25);
      Object.assign(m, {
        mode: "push",
        chip: "Syncing",
        caption: "push",
        phase: `push ${Math.round((pct / 100) * 12)} of 12`,
        pct,
        protoLine: `PROGRESS push ${Math.round((pct / 100) * 12)}/12 ${pct} ${Math.round((pct / 100) * 8493412)}/8493412 943715/s`,
      });
    } else {
      m._tick = -1;
      Object.assign(m, {
        mode: "idle",
        chip: "Synced",
        caption: "nookhub → pi.byte.art",
        phase: "",
        pct: 100,
        protoLine:
          "DONE push files=12 fail=0 bytes=8493412 rate=943715/s secs=9 · DONE pull files=3 fail=0",
        lastOk: true,
        lastAtMs: Date.now(),
        errHuman: "",
        errEvidence: "",
        details: [],
      });
    }
  }
  const { _tick, ...st } = m;
  return st;
}

export async function sessyncNow(): Promise<void> {
  if (isTauri()) return invoke("sessync_now");
  if (MOCK.sessync._tick >= 0) throw new Error("sync already running");
  MOCK.sessync._tick = 0;
}

export async function sessyncCancel(): Promise<void> {
  if (isTauri()) return invoke("sessync_cancel");
  if (MOCK.sessync._tick < 0) return;
  MOCK.sessync._tick = -1;
  Object.assign(MOCK.sessync, {
    mode: "failed",
    chip: "Sync failed",
    caption: "cancelled",
    phase: "",
    cancelled: true,
    lastOk: false,
    lastAtMs: Date.now(),
    errHuman: "sync cancelled — partial pull discarded, push not attempted",
    errEvidence: "cancelled by user · Ctrl+C equivalent · process group killed",
    details: ["sessync cancel → kill process group (bash + curl)", "push-state kept"],
  });
}
