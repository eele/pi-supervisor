<script lang="ts">
  /**
   * Session Sync card — Sandbox tab, directly below the sandbox card.
   * Layout is a 1:1 translation of the approved mockup
   * (pi-supervisor-session-hub-sync-plan-assets/pi-supervisor-mockup-sync.svg):
   * grey inset box (#f6f6f6 / #c9c9c9, red #ff9a94 border when failed),
   * header = title + chip pill + right caption + blue-gradient primary,
   * full-bleed separators, content per state, 10px muted footer notes.
   * All copy comes pre-formatted from the backend (chip / caption /
   * humanLine / protoLine / lastSummary / errHuman / errEvidence).
   */
  import type { SessyncStatus } from "../types";

  interface Props {
    status: SessyncStatus;
    busyNow?: boolean;
    busyCancel?: boolean;
    onNote: (text: string, isError?: boolean) => void;
    onSyncNow: () => void;
    onCancel: () => void;
  }
  let {
    status,
    busyNow = false,
    busyCancel = false,
    onNote,
    onSyncNow,
    onCancel,
  }: Props = $props();

  const syncing = $derived(status.mode === "pull" || status.mode === "push");
  const failed = $derived(status.chip === "Sync failed");
  const synced = $derived(!syncing && !failed && status.chip === "Synced");
  const serviceDown = $derived(status.service !== "running");

  const hubHost = $derived(status.hubUrl.replace(/^https?:\/\//, "").replace(/\/+$/, ""));

  const legLine = $derived(
    status.mode === "push"
      ? `Pushing to ${hubHost || "pi-hub"} …`
      : `Pulling shared tree from ${hubHost || "pi-hub"} …`
  );

  const idleLine2 = $derived.by(() => {
    const parts: string[] = [];
    if (status.lastAtMs > 0) parts.push(`last ${status.lastOk ? "ok" : "attempt"} ${relTime(status.lastAtMs)}`);
    parts.push(`${status.trackedFiles} session files tracked`);
    if (!syncing && !failed) parts.push("nothing pending");
    return parts.join(" · ");
  });

  let detailsOpen = $state(false);
  $effect(() => {
    // Collapse the technical-details box whenever a new failure arrives.
    if (failed) void status.errEvidence;
    else detailsOpen = false;
  });

  function relTime(ms: number): string {
    const s = Math.max(0, Math.round((Date.now() - ms) / 1000));
    if (s < 10) return "just now";
    if (s < 60) return `${s} s ago`;
    const m = Math.floor(s / 60);
    if (m < 60) return `${m} min ago`;
    const h = Math.floor(m / 60);
    if (h < 24) return `${h} h ago`;
    return `${Math.floor(h / 24)} d ago`;
  }

  function copyLast() {
    const text = [
      status.lastSummary,
      status.lastProtocol,
      failed ? status.errHuman : "",
      failed ? status.errEvidence : "",
      ...status.details,
    ]
      .filter((x) => x)
      .join("\n");
    if (navigator.clipboard?.writeText && text) {
      navigator.clipboard
        .writeText(text)
        .then(() => onNote("Last sync result copied to clipboard."))
        .catch(() => onNote("Clipboard unavailable.", true));
    } else {
      onNote("Nothing to copy yet.", true);
    }
  }

  function openLogs() {
    // Same target as the statusbar context menu (no OS opener plugin yet).
    onNote("Logs: %APPDATA%\\pi-supervisor\\logs");
  }
</script>

<div
  class="sync-card"
  class:sync-failed={failed}
  data-testid="sessync-card"
  data-mode={status.mode}
>
  <div class="sync-head">
    <span class="sync-title">Session Sync</span>
    {#if syncing}<span class="sync-spinner" data-testid="sessync-spinner"></span>{/if}
    <span class="sync-chip" class:ok={synced} class:busy={syncing} class:bad={failed}
      data-testid="sessync-chip">{status.chip}</span>
    <span class="sync-spacer"></span>
    <span class="sync-caption">{status.caption}</span>
    {#if syncing}
      <button class="btn sync-primary is-disabled" disabled data-testid="sessync-primary">
        Syncing…
      </button>
    {:else}
      <button
        class="btn btn-primary sync-primary"
        disabled={busyNow || serviceDown}
        onclick={onSyncNow}
        data-testid="sessync-primary"
      >
        {failed ? "Retry" : "Sync now"}
      </button>
    {/if}
  </div>

  <div class="sync-rule"></div>

  {#if syncing}
    <!-- STATE 2 · in flight: determinate bar + wire line + Cancel -->
    <div class="sync-legrow">
      <span class="sync-leg" data-testid="sessync-leg">{legLine}</span>
      <span class="sync-pct" data-testid="sessync-pct">{status.pct}%</span>
    </div>
    <div class="sync-track" role="progressbar" aria-valuenow={status.pct} aria-valuemin={0} aria-valuemax={100}
      data-testid="sessync-bar">
      <div class="sync-fill" style="width:{Math.max(2, Math.min(100, status.pct))}%"></div>
    </div>
    <div class="sync-wire" data-testid="sessync-wire">{status.protoLine}</div>
    <div class="sync-stats">{status.humanLine}</div>
    <div class="sync-cancelrow">
      <button class="btn" disabled={busyCancel} onclick={onCancel} data-testid="sessync-cancel">
        Cancel
      </button>
      <span class="sync-note-block">
        Esc also cancels · whole process group (bash + curl) is killed, partial
        pull is discarded · auto-sync inside pi is untouched and may run
        concurrently
      </span>
    </div>
    <div class="sync-rule"></div>
    <div class="sync-note">
      Progress line = the script's machine protocol, byte-based percentage
    </div>
  {:else if failed}
    <!-- STATE 3 · red banner + technical detail + Retry (primary above) -->
    <div class="sync-banner" data-testid="sessync-banner">
      <span class="sync-bang">!</span>
      <div class="sync-banner-text">
        <div class="sync-banner-h" data-testid="sessync-errhuman">{status.errHuman}</div>
        <div class="sync-banner-ev">{status.errEvidence || status.lastProtocol}</div>
      </div>
    </div>
    {#if status.details.length > 0}
      <button class="sync-disclosure" onclick={() => (detailsOpen = !detailsOpen)}
        data-testid="sessync-details-toggle" aria-expanded={detailsOpen}>
        {detailsOpen ? "▾" : "▸"} Technical details
      </button>
      {#if detailsOpen}
        <div class="sync-detailbox" data-testid="sessync-detailbox">
          {#each status.details as line (line)}<div>{line}</div>{/each}
        </div>
      {/if}
    {/if}
    <div class="sync-rule red"></div>
    <div class="sync-note">
      {#if status.lastOk && status.lastAtMs > 0}
        Last successful sync {relTime(status.lastAtMs)} ·
      {/if}
      pi auto-retries after its next turn · a failed sync never blocks pi
    </div>
  {:else}
    <!-- STATE 1 · idle: last outcome kept across app restarts -->
    {#if status.lastSummary || synced}
      <div class="sync-okrow">
        <span class="sync-check"></span>
        <div class="sync-oktext">
          <div class="sync-ok1" data-testid="sessync-summary">
            {#if status.lastAtMs > 0}
              Last sync {relTime(status.lastAtMs)} — {status.lastSummary}
            {:else}
              {status.humanLine || "No sync has run yet"}
            {/if}
          </div>
          <div class="sync-ok2">{idleLine2}</div>
        </div>
      </div>
    {:else}
      <div class="sync-idle-msg">{status.humanLine || "Session Hub idle"}</div>
    {/if}
    {#if status.lastProtocol}
      <div class="sync-wirebox" data-testid="sessync-lastproto">{status.lastProtocol}</div>
    {/if}
    <div class="sync-rule"></div>
    <div class="sync-note">
      Auto-sync keeps running inside pi after every turn — this button only
      forces one pull+push cycle now (pi-sessions-sync pull · push, same script
      as pi's /hub-sync).
    </div>
    <div class="sync-links">
      <button class="sync-link" onclick={copyLast}>Copy last result</button>
      <span class="sync-link-sep">·</span>
      <button class="sync-link" onclick={openLogs}>Open logs</button>
    </div>
  {/if}
</div>

<style>
  /* Inset box per mockup: #f6f6f6 / #c9c9c9 rx6; turns #ff9a94 on failure. */
  .sync-card {
    margin-top: 14px;
    background: #f6f6f6;
    border: 1px solid var(--border-light);
    border-radius: var(--radius-card);
    box-shadow: var(--shadow-card);
    padding: 12px 16px 10px;
  }
  .sync-card.sync-failed {
    border-color: #ff9a94;
  }

  .sync-head {
    display: flex;
    align-items: center;
    gap: 10px;
  }
  .sync-title {
    font-size: 12px;
    font-weight: bold;
    color: var(--text-primary);
  }
  .sync-spacer {
    flex: 1;
  }
  .sync-caption {
    font-size: 10px;
    color: var(--muted);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .sync-chip {
    color: #fff;
    font-size: 10px;
    line-height: 1;
    padding: 4px 10px;
    border-radius: 9px;
    white-space: nowrap;
  }
  .sync-chip.ok { background: var(--success); }
  .sync-chip.busy { background: var(--accent); }
  .sync-chip.bad { background: var(--error); }

  .sync-spinner {
    width: 11px;
    height: 11px;
    flex-shrink: 0;
    border-radius: 50%;
    border: 2px solid transparent;
    border-top-color: var(--accent);
    border-right-color: var(--accent);
    animation: sessync-spin 0.9s linear infinite;
  }
  @keyframes sessync-spin {
    to { transform: rotate(360deg); }
  }

  /* Mockup primary: 98×26 rx5 blue gradient, border #1e5fc0. */
  .sync-primary {
    min-width: 98px;
    height: 26px;
    font-size: 11px;
    flex-shrink: 0;
  }
  .sync-primary.is-disabled {
    /* pressed look from the mockup: gray gradient, #a0a0a5 label */
    background: linear-gradient(180deg, #fdfdfd 0%, #d6d6d6 100%);
    border-color: var(--border-light);
    color: #a0a0a5;
    opacity: 1;
  }

  .sync-rule {
    border-bottom: 1px solid #e2e2e2;
    margin: 9px -16px 10px;
  }
  .sync-rule.red {
    border-bottom-color: #f0d3d1;
  }

  /* ── syncing ── */
  .sync-legrow {
    display: flex;
    align-items: baseline;
    justify-content: space-between;
    gap: 12px;
  }
  .sync-leg {
    font-size: 11px;
    color: var(--text-primary);
  }
  .sync-pct {
    font-size: 11px;
    font-weight: bold;
    color: var(--accent-deep);
  }
  .sync-track {
    height: 10px;
    margin-top: 6px;
    background: #e6e6e6;
    border: 1px solid var(--border-light);
    border-radius: 5px;
    overflow: hidden;
  }
  .sync-fill {
    height: 100%;
    border-radius: 5px;
    background: linear-gradient(180deg, var(--accent-hi) 0%, var(--accent-deep) 100%);
    transition: width 0.5s ease;
  }
  .sync-wire,
  .sync-stats {
    font-size: 10px;
    color: var(--text-secondary);
    margin-top: 8px;
  }
  .sync-wire {
    font-family: var(--font-mono);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .sync-stats {
    font-size: 11px;
  }
  .sync-cancelrow {
    display: flex;
    align-items: flex-start;
    gap: 12px;
    margin-top: 10px;
  }
  .sync-cancelrow .btn {
    height: 26px;
    font-size: 11px;
    flex-shrink: 0;
  }
  .sync-note-block {
    font-size: 10px;
    color: var(--muted);
    line-height: 1.5;
  }
  .sync-note {
    font-size: 10px;
    color: var(--muted);
    line-height: 1.5;
  }

  /* ── failed ── */
  .sync-banner {
    display: flex;
    gap: 10px;
    align-items: flex-start;
    background: #fff0ef;
    border: 0.8px solid var(--error);
    border-radius: 5px;
    padding: 7px 10px;
  }
  .sync-bang {
    width: 14px;
    height: 14px;
    flex-shrink: 0;
    margin-top: 1px;
    border-radius: 50%;
    background: var(--error);
    color: #fff;
    font-size: 10px;
    font-weight: bold;
    line-height: 14px;
    text-align: center;
  }
  .sync-banner-text {
    min-width: 0;
  }
  .sync-banner-h {
    font-size: 11px;
    color: var(--text-primary);
  }
  .sync-banner-ev {
    font-size: 10px;
    color: #b8241c;
    font-family: var(--font-mono);
    margin-top: 3px;
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .sync-disclosure {
    background: none;
    border: none;
    padding: 0;
    margin-top: 9px;
    font-size: 10px;
    color: var(--accent);
    cursor: pointer;
    text-align: left;
  }
  .sync-disclosure:hover {
    text-decoration: underline;
  }
  .sync-detailbox {
    margin-top: 5px;
    background: #fff;
    border: 1px solid #dcdcdc;
    border-radius: 4px;
    padding: 6px 10px;
    font-family: var(--font-mono);
    font-size: 9.5px;
    color: var(--text-secondary);
    line-height: 1.5;
    overflow-x: auto;
    white-space: pre-wrap;
    word-break: break-all;
  }

  /* ── idle ── */
  .sync-okrow {
    display: flex;
    gap: 10px;
    align-items: flex-start;
  }
  .sync-check {
    width: 13px;
    height: 13px;
    flex-shrink: 0;
    margin-top: 1px;
    border-radius: 50%;
    background: var(--success);
    position: relative;
  }
  .sync-check::after {
    content: "";
    position: absolute;
    left: 3px;
    top: 4px;
    width: 5px;
    height: 3px;
    border-left: 1.6px solid #fff;
    border-bottom: 1.6px solid #fff;
    transform: rotate(-45deg);
  }
  .sync-oktext {
    min-width: 0;
  }
  .sync-ok1 {
    font-size: 11px;
    color: var(--text-primary);
  }
  .sync-ok2 {
    font-size: 11px;
    color: var(--text-secondary);
    margin-top: 3px;
  }
  .sync-idle-msg {
    font-size: 11px;
    color: var(--text-secondary);
  }
  .sync-wirebox {
    margin-top: 9px;
    background: #fff;
    border: 1px solid #dcdcdc;
    border-radius: 4px;
    padding: 3px 10px;
    font-family: var(--font-mono);
    font-size: 10px;
    color: var(--text-secondary);
    white-space: nowrap;
    overflow: hidden;
    text-overflow: ellipsis;
  }
  .sync-links {
    margin-top: 6px;
  }
  .sync-link {
    background: none;
    border: none;
    padding: 0;
    font-size: 10px;
    color: var(--accent);
    cursor: pointer;
  }
  .sync-link:hover {
    text-decoration: underline;
  }
  .sync-link-sep {
    color: var(--accent);
    margin: 0 4px;
    font-size: 10px;
  }
</style>
