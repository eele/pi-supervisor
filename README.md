# Pi Supervisor

Windows host daemon for the **pi** coding-agent sandbox (`pi-ai`). One tray
app replaces the three legacy startup scripts (Pageant bootstrap, TCP agent
bridge, notify server) and adds sandbox lifecycle control.

## What it does

| Area | Detail |
| --- | --- |
| **Pageant SSH Agent** | Launches Pageant with every top-level `~/.ssh/*.ppk`, publishes `SSH_AUTH_SOCK` (user scope) pointing at Pageant's named pipe. |
| **Agent TCP Bridge** | `tcp://0.0.0.0:60022` — token-authenticated bridge that forwards OpenSSH agent frames to Pageant via the documented `WM_COPYDATA` protocol, so sandboxes can sign SSH ops without key files. Token: `~/.ssh/agent-bridge-token`, re-read per connection. |
| **Notify Hub** | `http://0.0.0.0:60000/notify` — drop-in replacement for the legacy node `server.js` (same wire contract); renders Windows toasts (reminder scenario). |
| **Sandbox** | Live `sbx inspect` state, one-click **Recreate** (`rm --force` → latest zot kit → `sbx run -d` → wait ready → push tokens) shown as a live **vertical timeline** with per-layer pull progress, a double-confirmed **Stop**, and **Copy diagnostics** (shortcut <kbd>A</kbd>). Detached runs are permanent — no keep-alive needed. |
| **Sessions** | 3 s poll of `pi-dtach -l` inside the sandbox; Attach opens a real terminal (`wt.exe`, falls back to `cmd /k`). |
| **Tokens** | `agent-bridge-token` + `pi-hub-token` pushed into the sandbox over `sbx exec` **stdin only** (never argv, never logged), installed `0600`. |

Service start/stop intent and window geometry persist in `config.json`
(next to the exe; project root during dev). The kit registry is
configurable too — `zot_repo` is the single source of truth for the
tags/list URL, the `sbx run` image reference, the child `NO_PROXY`
registry entry, and the Recreate dialog copy:

```json
{
  "sandbox_name": "pi-ai",
  "mount_paths": ["C:\\Users\\ele\\Tea"],
  "zot_repo": "zot.byte.art/blackbox/pi-kit",
  "kit_fallback_tag": "",
  "recreate": { "run_timeout_secs": 0, "last": null }
}
```

`mount_paths` takes a string or an array — several entries mean several
bind mounts (first = workspace; extras may carry sbx's `:ro` suffix). The
legacy singular key `"mount_path": "C:\\..."` is still read and migrates
to the plural key on first save.

### Recreate: what the timeline shows

Recreate streams `sbx` output live (400 ms poll), one node per step:

| step | what you see |
| --- | --- |
| `rm` | the child's own words (a missing sandbox is not an error) |
| `resolve latest kit` | the tag picked from `zot_repo` (zot down → `kit_fallback_tag`) |
| `run -d` | **one aggregate bar** for the whole pull — `170.3 MB / 730.0 MB · 42/44 layers` — plus the raw output tail, and a folded per-layer detail list for diagnostics |
| `wait ready` | how long the VM/agent took to report `running` |
| `push tokens` | token push result |

The header timer is the run's **live wall clock** (`recreate.startedAtMs`), not
the sum of the steps that have finished — a still-running six-minute step must
keep counting.

Where the bar's denominator comes from (`Aggregate.source`, shown beside the
bar as `manifest`): streamed `sbx` output never prints a byte total — it paints
its own bar only on a terminal and falls back to one line per **finished**
layer in a pipe — so the totals are read from the **registry manifest**
(`GET /v2/<repo>/manifests/<tag>`, in parallel with the pull, for the image
sbx named — `pi-agent`, not the kit). Those byte counts are what the pull
moves, so they are read, not estimated. Three things about this registry are
load-bearing and captured in `src-tauri/fixtures/zot_*.json`: an index's child
manifest is not reachable as a manifest at all (`/manifests/<digest>` answers
`MANIFEST_UNKNOWN`, and sometimes does not answer), while `/blobs/` serves the
identical bytes — but the blob route parses its reference as a *digest*, so it
needs the `sha256:` prefix: `/blobs/sha256:<hex>` returns 200, `/blobs/<hex>`
returns `DIGEST_INVALID` (400) (`zot::fetch_doc` falls back with the prefix put
back on); a layer digest can be listed twice (`4f4fb700ef54`) while the blob is
fetched once, so the plan dedupes it instead of inflating the denominator; and
`sbx` prints the index's children as units of their own, so they count too.

Honesty rule: a percentage needs a real total, and `bytesTotal` is published
only when it can be trusted — including *covering the stream*: a manifest that
named fewer units than `sbx` has printed is not a denominator, so nothing is
published rather than a "54/2 layers" fraction or a bar filled from an observed
sum. With no manifest (docker.io is unreachable from
this network) and some layer printing no size, the bar is striped,
indeterminate, and says `total size unknown` — no number anywhere. Layers that
finish with an id the manifest does not list are counted and **named**
(`2 not in manifest`), never folded into the arithmetic.

The log pane follows the tail as frames arrive; scroll up and it stops yanking
you back, scroll back down and it follows again.

- **No wall-clock timeout.** A cold pull of a big kit legitimately takes tens
  of minutes; a timer that turns that into a failed recreate is worse than no
  timer. The only interrupt is **Stop** (it needs a second click within 5 s,
  and kills only the `sbx` child the flow started, by its own pid). Set
  `recreate.run_timeout_secs` > 0 in `config.json` if you want an automated
  cap back.
- **Copy diagnostics** (button, or press <kbd>A</kbd>) puts a sanitized plain-text
  report on the clipboard: kit ref, `sbx` version, workspace path, per-step
  outcome/duration/log tail — no hostname, and any token/`Bearer`/long-hex
  run is redacted. If the clipboard write itself fails, the text opens in a
  selectable read-only panel instead of being lost.
- **The last outcome is persisted** in `config.json` (`recreate.last`: ok /
  error / cancelled, the step it stopped at, kit `from → to`, duration), so the
  card can still answer "when did you last rebuild this, and did it work"
  after a restart.

The autostart switch is **not** stored there — it is read live from
`HKCU\Software\Microsoft\Windows\CurrentVersion\Run` (`PiSupervisor` value).

Closing the window hides to the tray; **Exit** is only in the tray menu.

## Legacy cleanup

The Startup row disables the old scripts (rename to `*.disabled`):
`pageant-bootstrap.cmd`, `server.vbs` in the user Startup folder. Do not run
both stacks at once — the bridge/hub ports (60022/60000) are single-instance
by bind.

## Building & running

Use the **release** exe — a debug exe (and a release built without the
`custom-protocol` feature) loads `devUrl` and shows "localhost refused to
connect" unless `npm run dev` is running:

```bash
npm run tauri:build                          # recommended (adds the feature)
# or manually:
npm run build && cd src-tauri && cargo build --release --features custom-protocol
# → src-tauri/target/release/pi-supervisor.exe (frontend embedded)
```

## Development

```bash
npm install
npm run dev            # vite + tauri dev window
npx svelte-check       # type/contract gate
npm run test:e2e       # Playwright mock E2E (UI contract)
npm run test:e2e:real  # real-UI E2E: boots the release exe, drives its
                       # WebView2 over CDP against live host state
cd src-tauri && cargo test   # parser/protocol unit tests
```

Networking on this LAN: cargo needs
`HTTP(S)_PROXY=http://192.168.66.7:8118`, and `zot.byte.art` must stay in
`NO_PROXY` (the app injects that for `sbx`/`reg`/`taskkill` children; zot
itself is HTTPS-only and fetched directly).

Fresh machines ship `sbx` with `kit.allowedSources=["docker.io/"]`, so the
zot kit is rejected by **client-side policy** on the first Recreate. The
recreate flow self-heals this: on the allowlist error it merges the kit's
publisher prefix (e.g. `zot.byte.art/blackbox/`) into
`sbx settings kit.allowedSources` and retries once.

## Layout

- `src/` — Svelte 5 UI (Aqua theme, tabbed panels, mock harness on `window.__mock`)
- `src-tauri/src/` — `supervisor` (lifecycle+watchdog), `services/{pageant,bridge,notify}`,
  `sandbox` (probe/recreate), `sessions`, `tokens`, `zot`, `config`, `util`
- `pi-supervisor-plan.md` + `plan-assets/` — design plan & mockups
