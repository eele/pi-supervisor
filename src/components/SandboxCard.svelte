<script lang="ts">
  import type { RecreateState, SandboxInfo } from "../types";
  import RecreateTimeline from "./RecreateTimeline.svelte";

  interface Props {
    sandbox: SandboxInfo;
    recreate: RecreateState;
    busyRefresh?: boolean;
    busyPush?: boolean;
    /** Session Sync in flight — mockup dims the whole ops row. */
    dimOps?: boolean;
    onRefresh: () => void;
    onPushTokens: () => void;
    onRecreate: () => void;
    onStopRecreate: () => void;
    onCopyDiagnostics: () => void;
    busyStop?: boolean;
    busyCopy?: boolean;
  }
  let {
    sandbox,
    recreate,
    busyRefresh = false,
    busyPush = false,
    dimOps = false,
    onRefresh,
    onPushTokens,
    onRecreate,
    onStopRecreate,
    onCopyDiagnostics,
    busyStop = false,
    busyCopy = false,
  }: Props = $props();

  /** "last rebuild" line — persisted, so it survives a restart. */
  const lastText = $derived.by(() => {
    const l = recreate.last;
    if (!l) return "";
    const when = new Date(l.at_ms).toLocaleString();
    const dur = l.ms >= 60_000 ? `${Math.round(l.ms / 6000)} min` : `${(l.ms / 1000).toFixed(0)} s`;
    const bits = [l.status, when, dur];
    if (l.status !== "ok" && l.step) bits.push(`at ${l.step}`);
    if (l.status === "ok" && l.to_kit) bits.push(`→ ${l.to_kit.split(":").pop() ?? l.to_kit}`);
    return `last recreate: ${bits.join(" · ")}`;
  });

  const chipClass = $derived(
    sandbox.state === "detached"
      ? "chip-state detached"
      : sandbox.state === "stopped"
        ? "chip-state stopped"
        : "chip-state not-created"
  );
  const chipText = $derived(
    sandbox.state === "not-created" ? "not created" : sandbox.state
  );
</script>

<div class="sandbox-card">
  <div class="sandbox-head">
    <span class="sandbox-name">pi-ai</span>
    <span class={chipClass} data-testid="sandbox-chip">{chipText}</span>
  </div>

  <div class="sandbox-line">
    <span class="k">kit</span>
    <span class="v">{sandbox.kit || "—"}</span>
  </div>
  <div class="sandbox-line">
    <span class="k">Mount path</span>
    <span class="v">
      {sandbox.mount_path || "—"}{#if sandbox.mount_path}<span class="v-note">
          (virtiofs rw)
        </span>{/if}
    </span>
  </div>
  {#if sandbox.state !== "not-created"}
    <div class="sandbox-line">
      <span class="k">residency</span>
      <span class="v">sbx run -d · permanent, no auto-stop</span>
    </div>
  {/if}

  {#if recreate.steps.length > 0}
    <RecreateTimeline
      rec={recreate}
      onStop={onStopRecreate}
      onCopyDiagnostics={onCopyDiagnostics}
      busyStop={busyStop}
      busyCopy={busyCopy}
    />
  {/if}

  {#if !recreate.active}
    <div class="sandbox-actions" class:dimmed={dimOps} data-testid="sandbox-actions">
      <button class="btn" disabled={busyRefresh || dimOps} onclick={onRefresh} data-testid="btn-refresh">
        Refresh
      </button>
      <button class="btn" disabled={busyPush || dimOps} onclick={onPushTokens} data-testid="btn-push-tokens">
        Push Tokens
      </button>
      <span class="spacer"></span>
      <button class="btn btn-primary" disabled={dimOps} onclick={onRecreate} data-testid="btn-recreate">
        Recreate
      </button>
    </div>
  {/if}

  {#if recreate.error}
    <div class="sandbox-error" data-testid="sandbox-error">{recreate.error}</div>
  {/if}
  {#if lastText && !recreate.active}
    <div class="sandbox-line last-recreate" data-testid="last-recreate">
      <span class="k">history</span>
      <span class="v">{lastText}</span>
    </div>
  {/if}
</div>

<style>
  .sandbox-card {
    display: flex;
    flex-direction: column;
  }
  .v-note {
    color: var(--muted);
  }
  .last-recreate .v {
    color: var(--muted);
  }
  /* mockup state 2: ops row dimmed while a sync is in flight */
  .sandbox-actions.dimmed {
    opacity: 0.45;
  }
</style>
