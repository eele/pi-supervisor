<script lang="ts">
  import type { RecreateState, LayerProgress } from "../types";

  /**
   * Vertical recreate timeline: one node per backend step, live duration,
   * one summary line, the layer table when the runtime exposes per-layer
   * progress, and the raw output tail in a scrollable pane.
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
  }

  let {
    rec,
    onStop,
    onCopyDiagnostics,
    busyStop = false,
    busyCopy = false,
  }: Props = $props();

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

  const totalMs = $derived(
    rec.steps.reduce((a, s) => a + (s.ms || 0), 0)
  );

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
    if (ms < 1000) return `${ms} ms`;
    const s = ms / 1000;
    if (s < 60) return `${s.toFixed(s < 10 ? 1 : 0)} s`;
    return `${Math.floor(s / 60)} m ${Math.round(s % 60)} s`;
  }
  function phaseWord(l: LayerProgress): string {
    return l.phase === "downloaded" ? "download complete" : l.phase;
  }
</script>

<div class="recreate-timeline" data-testid="step-ticker">
  <div class="tl-head">
    <span class="tl-title">
      {#if rec.active}
        recreating…{#if totalMs > 0} <span class="tl-muted">{fmtMs(totalMs)} so far</span>{/if}
      {:else if rec.cancelled}
        recreate stopped
      {:else if rec.error}
        recreate failed
      {:else}
        recreate finished
      {/if}
    </span>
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

  <ol class="tl-steps" role="list">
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
            {#if s.ms > 0}<span class="tl-muted">{fmtMs(s.ms)}</span>{/if}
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

          {#if s.layers.length > 0}
            <div class="tl-layers" data-testid="step-layers-{i}">
              {#each s.layers as l, li (l.id + li)}
                <div class="tl-layer" data-testid="layer-row-{i}-{li}">
                  <span class="layer-id" title={l.id}>{l.id}</span>
                  <span class="layer-bar {s.layersKnown ? "" : "indet"}">
                    <span
                      class="layer-fill"
                      style="width: {s.layersKnown ? l.pct : 100}%"
                      data-testid="layer-bar-{i}-{li}"
                      data-pct={s.layersKnown ? l.pct : -1}
                    ></span>
                  </span>
                  <span class="layer-meta">
                    {#if s.layersKnown}
                      {fmtBytes(l.done)} / {fmtBytes(l.total)} · {phaseWord(l)}
                      {#if l.rateBps > 0} · {fmtBytes(l.rateBps)}/s{/if}
                      {#if l.etaS > 0} · eta {l.etaS}s{/if}
                    {:else}
                      {phaseWord(l)}
                    {/if}
                  </span>
                </div>
              {/each}
            </div>
            {#if !s.layersKnown}
              <div class="tl-muted tl-nobar" data-testid="layers-unknown-{i}">
                total size unknown — no percentage is shown
              </div>
            {/if}
          {/if}

          {#if s.log.length > 0}
            <!-- Scrollable by design: when the window is too short the pane
                 gets its own scrollbar instead of pushing the card open. -->
            <div
              class="tl-log {s.status === 'active' ? 'live' : ''}"
              data-testid="step-log-{i}"
            >
              {#each s.log as line, k (k)}<div class="log-line">{line}</div>{/each}
            </div>
          {/if}
        </div>
      </li>
    {/each}
  </ol>
</div>
