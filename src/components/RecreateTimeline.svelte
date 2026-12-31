<script lang="ts">
  import type { RecreateState, LayerProgress, TermSnapshot } from "../types";
  import TerminalPane from "./TerminalPane.svelte";
  import {
    getRecreateTerminal,
    resizeRecreateTerminal,
  } from "../api";

  /**
   * Vertical recreate timeline: one node per backend step, live duration,
   * one summary line, the layer table when the runtime exposes per-layer
   * progress, and the raw output tail in a scrollable pane that follows the
   * tail unless the user scrolled up to read history.
   *
   * `data-testid="step-ticker"` / `ticker-step-{i}` are kept on purpose:
   * the existing E2E assertions (mock + real-host specs) target them.
   */
  interface Props {
    rec: RecreateState;
    onStop: () => void;
    onCopyDiagnostics: () => void;
    busyStop?: boolean;
    busyCopy?: boolean;
    /** overridable for tests; defaults to the api layer (real or mock) */
    fetchTerm?: (since: number) => Promise<TermSnapshot>;
    resizeTerm?: (cols: number, rows: number) => Promise<void>;
  }

  let {
    rec,
    onStop,
    onCopyDiagnostics,
    busyStop = false,
    busyCopy = false,
    fetchTerm = getRecreateTerminal,
    resizeTerm = resizeRecreateTerminal,
  }: Props = $props();

  /**
   * Index of the `sbx run -d` step (rm, resolve, run, wait, push). It is the
   * only step that gets the terminal: it is the one command whose output is a
   * live show rather than a line per action, and running it on a pseudoconsole
   * is what makes sbx print that show at all.
   */
  const RUN_STEP = 2;

  /**
   * The timeline is the tallest thing in the tab and it stays on screen after
   * the run ends (that is the persisted last-recreate result), so in a short
   * window it pushed everything below it out of sight. Once a run is over it
   * folds into its head line; a failed run stays open because the log *is* the
   * diagnosis. Expanding after that is the user's call and sticks.
   */
  let open = $state(false);
  let adopted = false; // the first pass adopts whatever state we restored
  let wasActive = false;
  $effect(() => {
    const a = rec.active;
    if (!adopted) {
      open = a || !!rec.error;
      adopted = true;
    } else if (a !== wasActive) {
      open = a ? true : !!rec.error; // start: unfold; end: fold unless it failed
    }
    wasActive = a;
  });

  /** Bytes the biggest step moved — the one number worth showing folded. */
  const pulledBytes = $derived(
    rec.steps.reduce((a, s) => Math.max(a, s.progress?.bytesDone ?? 0), 0)
  );

  /** Stop is destructive mid-pull: it needs a second click within 5 s. */
  let armed = $state(false);
  let disarmTimer: ReturnType<typeof setTimeout> | undefined = $state();

  $effect(() => {
    if (!rec.active && armed) disarm();
  });

  function armStop() {
    armed = true;
    clearTimeout(disarmTimer);
    disarmTimer = setTimeout(disarm, 5_000);
  }
  function disarm() {
    armed = false;
    clearTimeout(disarmTimer);
  }
  function clickStop() {
    if (!armed) {
      armStop();
      return;
    }
    disarm();
    onStop();
  }

  /**
   * A 500 ms clock of our own. The backend only publishes `ms` when a step
   * ENDS, so without this the header froze at the sum of the finished steps
   * (492 + 37 = 529 ms) while a six-minute pull was still running.
   */
  let now = $state(Date.now());
  $effect(() => {
    if (!rec.active) return;
    now = Date.now();
    const t = setInterval(() => (now = Date.now()), 500);
    return () => clearInterval(t);
  });

  const totalMs = $derived(rec.steps.reduce((a, s) => a + (s.ms || 0), 0));

  /** Live elapsed of the whole run; falls back to the finished total. */
  const runMs = $derived(
    rec.active && rec.startedAtMs > 0
      ? Math.max(0, now - rec.startedAtMs)
      : totalMs
  );

  /** Live duration shown on a single node. */
  function stepMs(s: RecreateState["steps"][number]): string {
    if (s.ms > 0) return fmtMs(s.ms);
    if (s.status === "active" && s.startedAtMs > 0)
      return fmtMs(Math.max(0, now - s.startedAtMs)) + "…";
    return "";
  }

  function fmtBytes(n: number): string {
    if (!n || n < 0) return "0 B";
    const u = ["B", "KB", "MB", "GB", "TB"];
    let v = n;
    let i = 0;
    while (v >= 1024 && i < u.length - 1) {
      v /= 1024;
      i++;
    }
    return `${i === 0 ? v : v.toFixed(1)} ${u[i]}`;
  }
  function fmtMs(ms: number): string {
    if (!ms) return "";
    if (ms < 1000) return `${Math.round(ms)} ms`;
    const s = ms / 1000;
    if (s < 60) return `${s.toFixed(s < 10 ? 1 : 0)} s`;
    return `${Math.floor(s / 60)} m ${Math.round(s % 60)} s`;
  }
  function isComplete(l: LayerProgress): boolean {
    return l.phase === "done" || l.phase === "cached";
  }
  function phaseWord(l: LayerProgress): string {
    switch (l.phase) {
      case "cached":
        return "already present";
      case "done":
        return "downloaded";
      default:
        return l.phase;
    }
  }
  /** Bar width for the aggregate bar: -1 draws the indeterminate stripe. */
  function aggPct(p: NonNullable<RecreateState["steps"][number]["progress"]>): number {
    if (p.pct >= 0 && p.bytesTotal > 0) return p.pct;
    // A step that finished is finished, priced or not — 100 % is a fact.
    return -1;
  }

  /** Bar width for a row: a real percentage only where the totals are real. */
  function barPct(l: LayerProgress): number {
    if (l.known) return l.pct;
    // A finished layer is finished even when the runtime never printed its
    // size — 100 % here is a fact, not an estimate. Still running with no
    // total → -1, which the CSS turns into the indeterminate stripe.
    return isComplete(l) ? 100 : -1;
  }

  /**
   * Keep the log pane pinned to the newest line. The scroll listener is what
   * makes it polite: once the user drags away from the bottom we stop yanking
   * them back, and following resumes when they scroll back down.
   */
  function followLog(node: HTMLDivElement) {
    let follow = true;
    const gap = () => node.scrollHeight - node.clientHeight - node.scrollTop;
    const onScroll = () => {
      follow = gap() < 24;
    };
    const pin = () => {
      if (follow) node.scrollTop = node.scrollHeight;
    };
    const mo = new MutationObserver(pin);
    node.addEventListener("scroll", onScroll, { passive: true });
    mo.observe(node, { childList: true, subtree: true, characterData: true });
    pin();
    return {
      destroy() {
        mo.disconnect();
        node.removeEventListener("scroll", onScroll);
      },
    };
  }
</script>

<div class="recreate-timeline" data-testid="step-ticker">
  <div class="tl-head">
    <button
      class="tl-toggle"
      onclick={() => (open = !open)}
      aria-expanded={open}
      title={open ? "Collapse the timeline" : "Expand the timeline"}
      data-testid="recreate-toggle"
    >
      <span class="tl-chev" aria-hidden="true">{open ? "▾" : "▸"}</span>
      <span class="tl-title">
        {#if rec.active}
          recreating…<span class="tl-muted" data-testid="recreate-elapsed"
            >{fmtMs(runMs) || "0 ms"} so far</span
          >
        {:else if rec.cancelled}
          recreate stopped
        {:else if rec.error}
          recreate failed
        {:else}
          recreate finished
        {/if}
      </span>
    </button>
    {#if !rec.active && !open}
      <!-- what the fold hides, in the one line that stays -->
      <span class="tl-muted tl-fold-hint" data-testid="recreate-fold-hint">
        {rec.steps.length} step{rec.steps.length === 1 ? "" : "s"} ·
        {fmtMs(totalMs) || "0 ms"}{#if pulledBytes > 0}
          · {fmtBytes(pulledBytes)} pulled{/if}
      </span>
    {/if}
    <span class="spacer"></span>
    <button
      class="btn btn-mini"
      onclick={onCopyDiagnostics}
      disabled={busyCopy}
      title="Copy diagnostics to the clipboard (shortcut: A)"
      data-testid="recreate-copy"
    >
      Copy diagnostics
    </button>
    {#if rec.active}
      {#if armed}
        <button
          class="btn btn-mini btn-danger"
          onclick={clickStop}
          disabled={busyStop}
          data-testid="recreate-stop-confirm"
        >
          Confirm stop
        </button>
        <button class="btn btn-mini" onclick={disarm} data-testid="recreate-stop-cancel">
          Keep going
        </button>
      {:else}
        <button
          class="btn btn-mini"
          onclick={armStop}
          data-testid="recreate-stop"
          title="Interrupt the rebuild (kills the sbx child it started, by its own pid)"
        >
          Stop
        </button>
      {/if}
    {/if}
  </div>

  <ol class="tl-steps" role="list" hidden={!open}>
    {#each rec.steps as s, i (i)}
      <li
        class="tl-node st-{s.status}"
        data-testid="ticker-step-{i}"
        data-status={s.status}
      >
        <span class="tl-rail" aria-hidden="true">
          <span class="tl-dot"></span>
          {#if i < rec.steps.length - 1}<span class="tl-line"></span>{/if}
        </span>
        <div class="tl-body">
          <div class="tl-row">
            <span class="tl-label">{s.label}</span>
            {#if stepMs(s)}
              <span class="tl-muted" data-testid="step-ms-{i}">{stepMs(s)}</span>
            {/if}
            {#if s.status === "active"}
              <span class="tl-badge running" data-testid="step-running-{i}">▸ running</span>
            {:else if s.status === "done"}
              <!-- the ✔ glyph is part of the old ticker contract the E2E
                   specs assert on; the word is for the eye -->
              <span class="tl-badge done" data-testid="step-done-{i}">✔ done</span>
            {:else if s.status === "error"}
              <span class="tl-badge error" data-testid="step-error-{i}">✖ failed</span>
            {:else if s.status === "skipped"}
              <span class="tl-badge skipped" data-testid="step-skipped-{i}">— skipped</span>
            {/if}
          </div>

          {#if s.detail}
            <div class="tl-detail" data-testid="step-detail-{i}">{s.detail}</div>
          {/if}

          {#if rec.terminal && i === RUN_STEP}
            <!-- The command's own rendering replaces the synthesized bars for
                 this step: sbx paints its sections, spinner and summary in
                 colour, and xterm is the only thing here that renders `\r`
                 repaints faithfully. No input is wired (see TerminalPane). -->
            <TerminalPane {fetchTerm} {resizeTerm} active={rec.active} />
          {:else}
          {#if s.progress}
            <!-- THE progress UI: one bar for the whole pull, size and layer
                 count beside it, exactly the shape `sbx` paints on a
                 terminal. The denominator comes from the registry manifest
                 (source="manifest") because streamed sbx output never prints
                 one; with no denominator the bar stays a stripe and prints
                 no number. -->
            {@const p = s.progress}
            {@const w = aggPct(p)}
            <div class="tl-agg" data-testid="step-agg-{i}">
              <span class="agg-bar {w < 0 ? "indet" : ""}">
                <span
                  class="agg-fill"
                  style="width: {w < 0 ? 100 : w}%"
                  data-testid="agg-bar-{i}"
                  data-pct={w}
                ></span>
              </span>
              <span class="agg-meta" data-testid="agg-meta-{i}">
                {#if p.bytesTotal > 0}
                  {fmtBytes(p.bytesDone)} / {fmtBytes(p.bytesTotal)}
                {:else}
                  {p.bytesDone > 0 ? fmtBytes(p.bytesDone) + " so far" : "starting"}
                {/if}
                {#if p.layersTotal > 0 && p.layersTotal >= p.layersDone}
                  · {p.layersDone}/{p.layersTotal} layers
                {:else if p.layersDone > 0}
                  <!-- a denominator smaller than what already printed is not a
                       denominator: the live plan came back as 2 index children
                       against 54 printed units, and "54/2 layers" is not a
                       fact anyone should be shown. -->
                  · {p.layersDone} layer{p.layersDone === 1 ? "" : "s"} so far
                {/if}
                {#if p.bytesTotal > 0 && p.rateBps > 0}
                  · {fmtBytes(p.rateBps)}/s
                {/if}
                {#if p.bytesTotal > 0 && p.etaS > 0} · eta {p.etaS}s{/if}
              </span>
              {#if p.source === "manifest"}
                <span
                  class="tl-muted agg-src"
                  title="byte totals and layer count read from the registry manifest"
                  data-testid="agg-src-{i}"
                  >manifest</span
                >
              {/if}
            </div>
            {#if p.bytesTotal === 0}
              <div class="tl-muted tl-nobar" data-testid="agg-unknown-{i}">
                total size unknown — no percentage is shown
              </div>
            {/if}
            {#if p.unresolved > 0}
              <div class="tl-muted" data-testid="agg-unresolved-{i}">
                {p.unresolved} layer{p.unresolved === 1 ? "" : "s"} finished without a
                manifest entry
              </div>
            {/if}
          {/if}

          {#if s.layers.length > 0}
            <!-- Per-layer rows are diagnostics now, not the progress UI: the
                 aggregate bar above is what you read. Folded so 44 rows never
                 push the log out of a short window. -->
            <details class="tl-fold" data-testid="step-layers-fold-{i}">
              <summary class="tl-muted" data-testid="step-layers-{i}">
                {s.layers.length} layer row{s.layers.length === 1 ? "" : "s"} (detail)
              </summary>
              <div class="tl-layers">
              {#each s.layers as l, li (l.id + li)}
                {@const w = barPct(l)}
                <div class="tl-layer" data-testid="layer-row-{i}-{li}">
                  <span class="layer-id" title={l.id}>{l.id}</span>
                  <span class="layer-bar {w < 0 ? "indet" : ""}">
                    <span
                      class="layer-fill"
                      style="width: {w < 0 ? 100 : w}%"
                      data-testid="layer-bar-{i}-{li}"
                      data-pct={w}
                    ></span>
                  </span>
                  <span class="layer-meta" data-testid="layer-meta-{i}-{li}">
                    {#if l.known}
                      {fmtBytes(l.done)} / {fmtBytes(l.total)} · {phaseWord(l)}
                      {#if l.rateBps > 0} · {fmtBytes(l.rateBps)}/s{/if}
                      {#if l.etaS > 0} · eta {l.etaS}s{/if}
                    {:else}
                      {phaseWord(l)}
                      {#if l.done > 0} · {fmtBytes(l.done)}{/if}
                    {/if}
                  </span>
                </div>
              {/each}
              </div>
            </details>
            {#if !s.layersKnown}
              <div class="tl-muted tl-nobar" data-testid="layers-unknown-{i}">
                total size unknown — no percentage is shown
              </div>
            {/if}
          {/if}
          {/if}

          {#if s.log.length > 0 && !(rec.terminal && i === RUN_STEP)}
            <!-- Scrollable by design: when the window is too short the pane
                 gets its own scrollbar instead of pushing the card open.
                 use:followLog keeps the newest line in view, which is the
                 whole point of streaming the child's stdout. -->
            <div
              class="tl-log {s.status === 'active' ? 'live' : ''}"
              data-testid="step-log-{i}"
              use:followLog
            >
              {#each s.log as line, k (k)}<div class="log-line">{line}</div>{/each}
            </div>
          {/if}
        </div>
      </li>
    {/each}
  </ol>
</div>
