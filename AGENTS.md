# AGENTS.md — working rules for AI agents on this repo

This file is the operating contract for automated agents (Pi, CI bots, helper
scripts) touching pi-supervisor. The product runs **on the host, next to the
agent's own sandbox**, so a careless test run can take down the very channel
the agent is talking through. Read the *Hard rules* section before touching
anything that starts a process, opens a port, or mutates host-global state.

## What this deployment looks like

- The **live instance** is the installed build at
  `%USERPROFILE%\Applications\pi-supervisor\pi-supervisor.exe`, autostarted via
  `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, started by
  `scripts\start-supervisor.ps1`.
- It serves the sandbox and this agent:
  | endpoint | default | what it is |
  | --- | --- | --- |
  | host PowerShell MCP gateway | `37022` (`PI_PS_PORT`) | the `host-powershell` MCP this repo's tests use |
  | agent bridge | `60022` (`PI_BRIDGE_PORT`) | Pi ↔ Claude Code / Codex bridge |
  | notify | `60000` (`PI_NOTIFY_PORT`) | `POST /notify` desktop toasts |
  | session hub | `60030` (`sessync.port` in `config.json`) | local pi-hub v3 store the sandbox pushes session jsonl to; per-blob ceiling = `sessync.max_blob_mb` (default 64) |
  | WebView2 CDP | none by default | only ever opened by a test harness through `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS` |
- The gateway token is `%USERPROFILE%\.pi\agent\host-ps-key` (32 hex,
  `0600`), mirrored into `HKCU\Environment\HOST_PS_KEY`. **Never print it**;
  read it into a variable.
- The sandbox reaches the host as `host.docker.internal`; the host reaches the
  sandbox as `169.254.1.2`.

## Hard rules (violating any of these breaks the agent's own lifeline)

1. **Never stop/start/restart the live supervisor**, its autostart value, or
   its installed copy under `%USERPROFILE%\Applications`. Testing a UI change
   means running the *fork* (below), never patching the installed exe.
2. **Never let a second instance do host-global or destructive work.** In the
   fork build this is enforced in code (`tests/parallel-fork/fork-isolation.patch`
   gates `recreate_sandbox`, `push_tokens`, `attach_session`, `set_autostart`,
   `disable_legacy_startup`, and Pageant start/stop). Keep those gates in the
   patch. In particular `recreate_sandbox` runs `sbx rm --force pi-ai`: it
   deletes the sandbox the agent itself is running in.
3. **Never kill Pageant** (`C:\Program Files\TortoiseGit\bin\pageant.exe`) from
   a test instance or a test script. Killing it wipes every loaded private
   key; only the live supervisor's own toggle is legitimate.
4. **Never kill processes by name.** `Get-Process pi-supervisor | Stop-Process`
   kills the live instance too. Teardown is by recorded PID only
   (`fork.pid`, written by `run-fork.ps1`; `stop-fork.ps1` enforces it and
   refuses when the pidfile is missing).
5. **Never write into the real sandbox** (`/home/agent/.pi/agent/mcp.json`,
   `settings.json`, `host-ps-key`) from a test path, and never exercise
   `push_tokens` / `attach_session` against it.
6. **CDP is a host-wide hole.** WebView2 is Chromium, so
   `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=N` opens a
   DevTools server that can drive *every* webview of that process. WebView2
   binds it to loopback, so it is useless from the sandbox unless the fork was
   started with `-PublicCdp` (`--remote-debugging-address=0.0.0.0`), which
   exposes the UI to the whole LAN. Therefore: `-PublicCdp` is only ever passed
   for the duration of a test run (`run-fork.ps1 -PublicCdp`), and the run ends
   with `stop-fork.ps1`, which closes the port. Never pass it to the installed
   instance, never leave a fork running with it.
7. **The fork is not a product.** Its identifier is `com.pisupervisor.test`,
   productName `Pi Supervisor Test`. Never ship it, never copy its binary into
   `%USERPROFILE%\Applications`, never register it in autostart.
8. **Isolation is not optional.** A test instance must run with its own
   identifier, own `PI_SU_HOME` (audit DB), own `PI_PS_PORT` and, if the
   services are enabled, own `PI_BRIDGE_PORT`/`PI_NOTIFY_PORT`. A test instance
   that shares any of those with the live one is a conflict waiting to happen
   (single-instance mutex → the test build refuses to start; WebView2 UDF →
   "the prior web view instance configuration didn't fulfil my requirements").
9. **Host failures are reported, not retried away.** A failed
   `mcp__host_powershell__*` call, a `[HOST_PS_GATEWAY_*]` prefix, or a result
   marked *partial output* means: stop, show the raw error, retry at most once.
   Never substitute sandbox-local commands and claim they ran on the host.
10. **Verify before declaring success.** Every "it works" claim in a PR here
    should be backed by the checks in *Post-run verification* below, with the
    observed output quoted.

## The parallel E2E harness (`tests/parallel-fork/`)

This is how you test a real change end-to-end (real UI + real host execution)
without touching the live instance. It was proven working on 2026-12-17.

| file | role |
| --- | --- |
| `fork-isolation.patch` | the only source delta a test build needs: `com.pisupervisor.test` identifier/productName, `PI_SU_HOME`, `PI_PS_PORT`, `PI_BRIDGE_PORT`, `PI_NOTIFY_PORT`, command gates, Pageant gate |
| `make-fork.ps1` | clone repo → `C:\Users\ele\Tea\pi-supervisor-test` and apply the patch (idempotent) |
| `build-fork.ps1` | host `cargo build --release --features custom-protocol` (log/exit files) + `npm install`, `vite build`, `playwright install chromium` |
| `run-fork.ps1` | start the fork **by absolute path** with isolated env, optionally `-PublicCdp`; records `fork.pid`, prints the port/PID table |
| `stop-fork.ps1` | kill **only** the recorded PID, confirm the live instance survived |
| `fork.config.json` | copied to `config.json` next to the fork exe by `build-fork.ps1`: gateway on `37099`, Pageant/bridge/notify off, `sandbox_name = pi-su-fork-void` (a name no recreate path can match) |
| `fork.spec.ts` | the E2E suite: runs *from the sandbox*, drives the fork's real UI over CDP and its gateway over HTTP |
| `hub-e2e.ps1` | Session Hub E2E: PUTs against the fork's hub on **host loopback** (default `:60099`) and asserts the body-handling contract below. No CDP needed, so it never opens the `-PublicCdp` hole. |
| `../playwright.fork.config.ts` | runner config (no `webServer`, 300 s timeouts) |

### Why not `tests/e2e-real`?

`tests/e2e-real/*.spec.ts` launch `target/debug/pi-supervisor.exe` themselves
and assume the *default* ports (`GATEWAY = http://127.0.0.1:37022/mcp`, CDP
`9223`). Run against a machine where the live instance is up and they either
lose the mutex race, or worse, drive the live instance's real gateway. Keep them
for CI-style "nothing else is running" runs; use the fork harness whenever the
live supervisor must stay serving.

### Run it

Host side (through the `host-powershell` MCP, all long steps backgrounded with
log + exit-code files — the gateway call itself caps at 600 s / 64 KB per
stream):

```powershell
& tests\parallel-fork\make-fork.ps1
& tests\parallel-fork\build-fork.ps1      # poll build.log / build.exit
& tests\parallel-fork\run-fork.ps1 -PublicCdp
```

Sandbox side (the runner needs its own `node_modules`, because the shared one
under `C:\Users\ele\Tea` only has the `win32-x64` esbuild binary):

```bash
export NODE_USE_ENV_PROXY=0 \
       NO_PROXY=localhost,127.0.0.1,::1,gateway.docker.internal,host.docker.internal,169.254.1.1
export FORK_CDP=http://169.254.1.1:9224 \
       FORK_GATEWAY=http://host.docker.internal:37099/mcp \
       LIVE_GATEWAY=http://host.docker.internal:37022/mcp \
       PLAYWRIGHT_BROWSERS_PATH=$HOME/.cache/ms-playwright
npx playwright test -c playwright.fork.config.ts --reporter=list
```

Teardown on the host: `& tests\parallel-fork\stop-fork.ps1`.

What `fork.spec.ts` covers today — and what each assertion proves:

1. UI shows the *fork's* gateway port (`37099`, not the live `37022`) → the
   instance under test is identifiable from the screen, so a screenshot can
   never be confused with the live one.
2. `Push Tokens` and the Pageant toggle return the gate error instead of
   touching the live host.
3. Auth on the private port: no token → 401, wrong token → 401, real token →
   200.
4. Business logic: `tools/call powershell` really executes on the host and the
   row shows up in the fork's own PS Audit tab (grep the `<div class="cmd">`
   cells — the table's `code`/`pre` nodes are empty on a row that was paged in).
5. `Stop` → the gateway answers `DISABLED` on the fork port while the live port
   still returns `exit_code`; then `Start` restores it.
6. The fork still reads live host state (sandbox chip = `pi-ai`, `sbx list`
   parsed correctly).

### Sandbox-side network facts (learned the hard way)

- `HTTP_PROXY`/`HTTPS_PROXY` are set in the sandbox and Node ≥ 22 honours them
  when `NODE_USE_ENV_PROXY=1` (the image default). Requests to
  `169.254.1.1:9224` then fail with `Request was cancelled` / `Unexpected
  status 500`. Fix: `NODE_USE_ENV_PROXY=0` **and** an explicit `NO_PROXY` list.
  `curl` needs `--noproxy '*'`.
- `host.docker.internal` resolves to `::1` and the sandbox's `::1` is its own
  loopback: **it cannot reach the host.** Use `host.docker.internal` for the
  gateway (the relay handles it) and the IP literal `169.254.1.1` for CDP.
- CDP is only reachable from the sandbox when `run-fork.ps1 -PublicCdp` added
  `--remote-debugging-address=0.0.0.0`; a plain `--remote-debugging-port` binds
  loopback on the host.
- `chromium.connectOverCDP("http://host:port")` requests `/json/version/`**with
  a trailing slash**, and WebView2 answers that with HTTP 500 ("this does not
  look like a DevTools server"). `fork.spec.ts` therefore fetches
  `/json/version` itself and hands Playwright the `webSocketDebuggerUrl`.
- Playwright browsers: the host cache lives in `%LOCALAPPDATA%\ms-playwright`
  (created by `build-fork.ps1`); the sandbox runner uses `~/.cache/ms-playwright`.

### Known measurement trap

Every host PowerShell call is written to the audit DB, *including the probe you
use to check the audit DB*. Greping for a marker with a literal pattern makes
that literal appear in the live DB as the probe's own command text, so a naive
"did fork rows leak into `~/.pi-su`?" check reports a leak that never happened.
Either build the needle at runtime (`('fork-' + 'e2e' + [char]45)`) or use a
one-off marker that was only ever sent to the fork port, and always run a
positive control against the fork DB.

## Environment variables

| var | default | notes |
| --- | --- | --- |
| `PI_SU_HOME` | `%USERPROFILE%\.pi-su` | audit DB + logs location; a fork must set it |
| `PI_PS_PORT` | `37022` | host PowerShell gateway |
| `PI_BRIDGE_PORT` | `60022` | agent bridge |
| `PI_NOTIFY_PORT` | `60000` | notify |
| `FORK_CDP_PORT` | `9224` | `run-fork.ps1 -CdpPort`; the repo's own `tests/e2e-real` suites use `9223` |
| `HOST_PS_KEY` | from `~/.pi/agent/host-ps-key` | gateway token; `HKCU\Environment` mirror lets the autostarted instance find it |
| `FORK_DIR` | `C:\Users\ele\Tea\pi-supervisor-test` | fork checkout used by the scripts |
| `FORK_CDP` / `FORK_GATEWAY` / `LIVE_GATEWAY` | `http://169.254.1.1:9224` / `:37099` / `:37022` | spec inputs |
| `WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS` | unset | only ever set for a fork run, together with `-PublicCdp` |

## Building the release exe (the `custom-protocol` trap)

`cargo build --release` **without `--features custom-protocol`** compiles,
links, exits 0 and launches — with no embedded frontend. The webview then
navigates to `build.devUrl` and the window says *"localhost refused to connect"*,
which looks exactly like a broken app rather than a missing build flag. Hit for
real on 2026-12-31: the broken exe contained **0** `assets/index-*.js` keys, the
installed working exe and a rebuild with the feature each contained their own
two. Build the canonical way (`npm run tauri:build` — the Tauri CLI adds the
feature) or pass it explicitly; `src-tauri/build.rs` now prints a
`cargo:warning` when the release profile is missing it (a warning, never an
error, so `cargo test --release` keeps working). Do not trust the exit code —
check the artifact, which is one command:

```powershell
# 2 = frontend embedded, 0 = this exe will show "localhost refused"
([regex]::Matches([Text.Encoding]::ASCII.GetString(
  [IO.File]::ReadAllBytes("C:\Users\ele\Tea\pi-supervisor\src-tauri\target\release\pi-supervisor.exe")),
  'assets[/\\]index-[A-Za-z0-9_-]{8}\.(js|css)')).Count
```

Use absolute paths in `[IO.File]` calls: .NET resolves relative paths against
the *process* directory, not PowerShell's `Set-Location`, and silently reads
nothing (this produced a false `len=0` during the same debug session).

## Post-run verification (do all of these, quote the output)

1. `Get-CimInstance Win32_Process -Filter "Name='pi-supervisor.exe'"` → the
   live PID is unchanged and the fork PID is gone.
2. `Get-NetTCPConnection -State Listen` → `37022`/`60022`/`60000` still owned by
   the **live** PID, `37099`/`9224` gone.
3. `POST http://host.docker.internal:37022/mcp` `health` → `disabled:false`,
   `db_ok:true`, `sse_ok:true`, and an `uptime_seconds` that proves the live
   instance was never restarted.
4. No audit leak, per the trap above.
5. Nothing was committed from the fork tree; the fork's `target/`, `.pisu/`,
   `build.log`, `build.exit` stay out of git (they are outside the repo by
   design — the fork is a sibling directory, not a worktree).

## Related invariants elsewhere in the repo

- `src-tauri/src/services/hostps.rs` persists the key to
  `HKCU\Environment\HOST_PS_KEY`; the regression test
  `registry_read_matches_user_env` exists because reading HKCU with
  `[Environment]::GetEnvironmentVariable` returns the *process* value and gave a
  false "no key" diagnosis.
- The recreate chain has **no wall-clock timeout by design** (`sbx rm`,
  `sbx run -d`, wait-ready, token push are unbounded and cancellable); the
  Stop button + `util::kill_tree(<that child's pid>)` is the only escape
  hatch. Never reintroduce a "safety" timer or a `taskkill /IM sbx.exe` — the
  live daemon and the agent's own sessions are `sbx` processes too.
  `sbx` is a Go binary: its stdout is unbuffered, so piping it really does
  stream line by line (verified on this host). Two grammars coexist and both
  must be parsed — section lines (`── SECTION` / `→ verb` / `✓ done` /
  `WARN:` / `error:`) **and** per-layer lines. A successful v0.46 pull prints
  one line per layer *when that layer finishes* — `acae77c6e1da downloaded`,
  `4f4fb700ef54 already present`, sometimes with a trailing size
  (`downloaded  1.9 kB`), and the first one may carry the log level
  (`info <id> downloaded`). There is no in-flight byte percentage to recover
  from that, so claiming the CLI prints "no per-layer rows" (an earlier
  version of this file did, from a failed-pull capture only) silently turns
  the timeline back into a frozen wall — see both files in
  `src-tauri/fixtures/`. Because the pipe can never supply a denominator, the
  bar's total comes from the **registry manifest**: `zot::image_plan` asks
  `/v2/<repo>/manifests/<tag>` for the image **sbx named** (`PullLog::image_ref`,
  i.e. `pi-agent`, *not* the `pi-kit` ref — a different repo, wrong bytes),
  in a detached thread while the pull is already streaming, and
  `PullLog::set_plan` prices the rows that printed no size. Three facts about
  this registry are load-bearing and locked down by
  `src-tauri/fixtures/zot_index_pi-agent.json`,
  `zot_child_manifest_pi-agent_amd64.json` and `zot_manifest_pi-kit.json`:
  an index's **child** manifest is unreachable as a manifest (`/manifests/<digest>`
  answers `MANIFEST_UNKNOWN` (404) and intermittently just times out) while
  `/blobs/` serves the identical bytes — and the blob route parses its
  reference as a digest, so it wants the `sha256:` prefix back:
  `blobs/sha256:<hex>` → 200, `blobs/<hex>` → 400 `DIGEST_INVALID` (measured,
  same moment, same digest). `zot::fetch_doc` must keep that fallback with
  `blob_ref`, or the plan comes back as the 2 index children for exactly the
  images that get pulled. A layer digest can appear **twice**
  in one manifest (`4f4fb700ef54`) while the blob is fetched once, so
  `Plan::push` dedupes it rather than inflating the denominator. Never replace
  a real total with a guess: `Aggregate.bytes_total` stays 0 and `pct` -1 when
  the manifest did not answer (docker.io is unreachable on this host) **or when
  it fails to cover the stream** — `unresolved > 0`, or fewer planned units
  than `sbx` has already printed. That guard is what stops the live failure
  where a 2-unit plan against 54 printed units drew "54/2 layers" and a full
  bar at "785.8 MB / 785.8 MB" (an observed sum is a floor, not a total),
  which the UI must draw as the indeterminate stripe. A per-layer row may only show a percentage
  when `LayerProgress::known` is true; layers that finished with an id the
  manifest does not list are counted in `Aggregate::unresolved` and **named**
  in the summary, never absorbed into the arithmetic. The progress aggregate is
  one overwritten slot per step (`RecreateStep::progress`) — appending repaint
  frames to `log` would crowd the tail out of `MAX_STEP_LOG`.
- The timeline's elapsed counter must come from `RecreateState::started_at_ms`
  (and `RecreateStep::started_at_ms` for the node). Summing `ms` is wrong
  because a step only gets `ms` when it finishes: a live `run -d` froze the
  header at `492 + 37 = 529 ms` for six minutes. The log pane keeps itself
  pinned to the newest line (`followLog` in `RecreateTimeline.svelte`) — a log
  that grows off-screen reads exactly like a hung pull.
- A finished run **folds** the timeline (`open` in `RecreateTimeline.svelte`,
  `hidden` on the `<ol>` so the nodes stay in the DOM for diagnostics and test
  ids): the persisted last-recreate result otherwise sits on screen forever.
  A failed run stays open because its log *is* the diagnosis, and the head-line
  toggle is the user's, so expanding sticks. Related: `.tab-panel` owns
  vertical scrolling (`overflow-y:auto`) — `.tab-content` is `overflow:hidden`,
  so a tall card the panel does not scroll is not "clipped", it is
  unreachable (a 380 px window hid the Recreate button completely).
- **The `run -d` step renders through a real pseudoconsole, not parsed text**
  (`config.recreate.terminal`, default `true`; `src-tauri/src/pty.rs` +
  `src/components/TerminalPane.svelte`). The reason is measured, not
  aesthetic: `sbx run -d` under a pipe emits **0 ESC and 0 CR in 2584 bytes** —
  Bubble Tea disables its whole renderer off a TTY, so the spinner, the
  in-place progress bar and the coloured summary are unrecoverable from pipes
  no matter how the reader is written. ConPTY (`windows` crate 0.58
  `CreatePseudoConsole`, no new third-party dependency) is what makes sbx print
  that show; the captured bytes live in
  `src-tauri/fixtures/sbx-run-d-pty.raw` and the test
  `real_conpty_captures_settle_to_the_lines_a_human_saw`. Two traps cost a
  full debug cycle each: `UpdateProcThreadAttribute` must be handed the HPCON
  **value** (`hpc.0 as *const c_void`), not `&hpc` — with the pointer it
  succeeds, the child runs 13 s, exits 0 and writes zero bytes to the UI; and
  the child's **stdin write handle must stay open for the child's whole
  lifetime** (never written, never closed) — closing it hands Bubble Tea an EOF
  at startup and the process self-tears-down in ~1 s with
  `STATUS_CONTROL_C_EXIT` and 113 bytes of enter/leave sequences. Both backends
  feed the same `on_line` callback, so `PullLog`, the manifest-priced
  aggregate and the `run_timeout_secs` watchdog are unchanged; the pty path
  merely also tees raw frames into `state::TermRing` (per-recreate epoch,
  capped at `MAX_TERM_BYTES`), which `get_recreate_terminal(since)` replays
  from byte 0 so re-expanding a folded timeline loses nothing. Raw frames go to
  the ring, **settled** lines go to `RecreateStep::log`: `LineSettler` applies
  CR-overwrite semantics (8 spinner repaints → 1 line) precisely so the
  terminal cannot crowd the tail out of `MAX_STEP_LOG`. The pane is an output
  surface only — `disableStdin`, no data listener, and stdin is never written —
  because a keystroke into a detached setup run has nothing to answer it; the
  e2e assertion "keystrokes cannot reach the command" is the lock. The mock
  exposes the other backend with `__mock.setRecreate({ terminal: false })`, so
  the synthesized-bar tests keep their meaning; default `true` is what ships.
- Sandbox state must always come from `sbx list` / `sbx inspect`, never from
  `docker ps --filter name=pi-` — the sandbox-chip assertion in `fork.spec.ts`
  is there to keep that from regressing.
- The UI's sandbox chip lives in `src/lib/components/StatusBar.svelte` /
  `ServicesPanel.svelte`; `#sandbox-name` is the supervisor's own config name,
  not the real sandbox id.
- **Session Hub body handling has a three-way contract**
  (`src-tauri/src/services/sessync.rs`): over the ceiling → `413 too large
  (max <sessync.max_blob_mb>MB)`; client hung up mid-body → `400 incomplete
  body`; body silent for `sessync.body_idle_secs` → `408 body stalled`. The
  old single `500 {"error":"body truncated"}` is retired on purpose: it is
  what made the 2026-12-18 incident look like a "1 MiB upload limit". Two
  traps behind this: an accepted socket on Windows **inherits the listener's
  nonblocking mode** (`run()` must clear it, or every read that meets an
  empty TCP queue looks like a dead client), and the ceiling is config, not a
  constant - a session jsonl that outgrows it must stop syncing loudly,
  never be silently cut. Prove changes with `hub-e2e.ps1` plus
  `cargo test --release --bin pi-supervisor -- sessync::`.
