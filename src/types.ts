/** Service identifiers known to the supervisor. */
export type ServiceId = "pageant" | "bridge" | "notify" | "hostps" | "sessync";

export type ServiceState = "running" | "starting" | "stopped" | "failed";

export interface ServiceInfo {
  id: ServiceId;
  name: string;
  /** Secondary line: ports / pipes / last-crash info. */
  subtitle: string;
  state: ServiceState;
}

export type SandboxState = "detached" | "stopped" | "not-created";

export interface SandboxInfo {
  /** `detached` == sbx reports running for the (detached) sandbox. */
  state: SandboxState;
  /** e.g. `zot.byte.art/blackbox/pi-kit:20261025.150332.857` ("" when unknown). */
  kit: string;
  /** Host mount path shown as "Mount path" (e.g. `C:\\Users\\ele\\Tea`). */
  mount_path: string;
  /** Configured kit repo without tag (config.json `zot_repo`). */
  kit_repo: string;
}

export type StepStatus =
  | "pending"
  | "active"
  | "done"
  | "error"
  | "skipped";

/** One layer row of a runtime pull (only present when the stream has them). */
export interface LayerProgress {
  id: string;
  phase: string;
  done: number;
  /** 0 = the runtime never declared a total for this layer. */
  total: number;
  /** 0-100, and always 0 while total is 0 — never a made-up number. */
  pct: number;
  rateBps: number;
  etaS: number;
  /** this row's own totals are real. sbx prints a size for only some layers,
   * so a completed row can be genuinely finished and still have no size. */
  known: boolean;
}

/** The ONE bar: bytes + layers across the whole pull. Totals come from
 * wherever they are actually knowable — the registry manifest first, the
 * stream second — so `bytesTotal === 0` / `pct === -1` means "nobody told
 * us", and the UI must then draw the stripe and print no number. */
export interface Aggregate {
  bytesDone: number;
  bytesTotal: number;
  layersDone: number;
  layersTotal: number;
  /** 0-100, or -1 = total unknown (indeterminate bar). */
  pct: number;
  rateBps: number;
  /** seconds, 0 = not computable yet */
  etaS: number;
  /** where bytesTotal came from */
  source: "manifest" | "stream" | "none" | string;
  /** finished layers the manifest could not price (named, never hidden) */
  unresolved: number;
}

export interface RecreateStep {
  label: string;
  status: StepStatus;
  ms: number;
  /** epoch ms when the step went active (0 = not started). The live duration
   * of the RUNNING step is `now - startedAtMs`: `ms` only exists once the
   * step finished, which is why summing `ms` froze the header mid-pull. */
  startedAtMs: number;
  /** the aggregate pull bar, once anything has been observed */
  progress?: Aggregate | null;
  /** one-line summary (resolved tag, "pull 3/9 · 412 MB/780 MB · 12 MB/s") */
  detail: string;
  /** raw output tail, newest last */
  log: string[];
  layers: LayerProgress[];
  /** true only when every layer declares a total → percentages are real */
  layersKnown: boolean;
}

/** Outcome of the most recent recreate (snake_case: it comes from config.json). */
export interface RecreateLast {
  at_ms: number;
  status: "ok" | "error" | "cancelled" | string;
  step: string;
  error: string;
  from_kit: string;
  to_kit: string;
  ms: number;
  /** "docker" when per-layer rows were seen, "none" for a section-only stream */
  layers: string;
}

export interface RecreateState {
  /**
   * `run -d` renders as a real terminal (ConPTY + xterm.js) instead of the
   * synthesized layer bars. Mirrors `recreate.terminal` in config.json.
   */
  terminal: boolean;
  active: boolean;
  /** epoch ms when this run started (0 = idle) — drives the ticking header */
  startedAtMs: number;
  steps: RecreateStep[];
  error: string | null;
  /** the user pressed Stop (distinct from a failure) */
  cancelled: boolean;
  /** persisted result of the last recreate — survives a restart */
  last: RecreateLast | null;
}

/** One delivered slice of the `run -d` pseudoconsole stream. */
export interface TermChunk {
  /** monotonic within one recreate run; the pane's read cursor */
  seq: number;
  text: string;
}

/** Answer of `get_recreate_terminal`. */
export interface TermSnapshot {
  /** bumped when a new recreate starts: the pane clears itself on change */
  epoch: number;
  /** highest seq currently buffered */
  seq: number;
  /** bytes evicted from the front of the ring buffer */
  droppedBytes: number;
  /** the grid the pseudoconsole currently has */
  cols: number;
  rows: number;
  chunks: TermChunk[];
  /** the stream is still being written */
  open: boolean;
}

export interface SessionRow {
  /** Full socket name, e.g. `socket_20261025.150210.447`. */
  name: string;
  live: boolean;
}

export interface SessionsSnapshot {
  /** False until the first 3 s poll has completed. */
  has_data: boolean;
  /** Latest parse error ("" = ok). Polling keeps running regardless. */
  poll_error: string;
  /** Newest first. */
  sessions: SessionRow[];
}

export type TabId = "sessions" | "services" | "sandbox" | "psops";

/** One ps_op_log row (list view — no big fields; expand fetches detail). */
export interface PsOpRow {
  id: number;
  /** UTC ISO8601, e.g. 2026-10-26T09:41:02Z */
  ts: string;
  /** ok | tool_error | exec_failed | timeout | auth_failed | log_failed | client_disconnected | disabled | started */
  status: string;
  exit_code: number | null;
  duration_ms: number | null;
  tool: string | null;
  stream: boolean;
  stdout_truncated: boolean;
  error: string | null;
  /** first line of the command, ≤200 chars */
  preview: string;
}

/** Expanded row: three full-text sections + meta. */
export interface PsOpFull {
  id: number;
  ts: string;
  status: string;
  exit_code: number | null;
  duration_ms: number | null;
  tool: string | null;
  method: string;
  stream: boolean;
  stdout_truncated: boolean;
  error: string | null;
  command: string;
  stdout: string;
  stderr: string;
  request_id: string | null;
  client: string | null;
}

export interface PsOpsPage {
  total: number;
  rows: PsOpRow[];
}

/* ─── Session Sync (pi-hub) card ────────────────────────────── */
/** Display-ready snapshot from `get_sessync_status` (camelCase serde). */
export interface SessyncStatus {
  /** "running" | "stopped" | "failed" — service-level state. */
  service: string;
  serviceMsg: string;
  /** off | no-token | idle | pull | push | failed */
  mode: string;
  /** Header chip: "Synced" | "Syncing" | "Sync failed" | … */
  chip: string;
  /** Header right caption, e.g. "nookhub → pi.byte.art". */
  caption: string;
  cancelled: boolean;
  pct: number;
  /** In-flight leg label, e.g. "pull 12 of 29". */
  phase: string;
  /** "1.9 MB / 4.1 MB · 512 KB/s · 12 of 29 files · elapsed 4 s" */
  humanLine: string;
  /** Live wire line (PROGRESS … / DONE …), mono strip. */
  protoLine: string;
  filesDone: number;
  filesTotal: number;
  bytesDone: number;
  bytesTotal: number;
  rateBps: number;
  elapsedS: number;
  lastOk: boolean;
  lastAtMs: number;
  lastSummary: string;
  lastProtocol: string;
  errHuman: string;
  errEvidence: string;
  details: string[];
  tokenPresent: boolean;
  trackedFiles: number;
  trackedBytes: number;
  nodeName: string;
  hubUrl: string;
}
