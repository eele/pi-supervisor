<script lang="ts">
  import { onMount, onDestroy } from "svelte";
  import { Terminal } from "@xterm/xterm";
  import { FitAddon } from "@xterm/addon-fit";
  import "@xterm/xterm/css/xterm.css";
  import type { TermSnapshot } from "../types";

  /**
   * The `sbx run -d` step as what it actually is: a terminal.
   *
   * The backend runs that one command on a Windows pseudoconsole, because sbx
   * paints a different output when stdout is a console (braille spinner,
   * in-place progress, coloured section headers) than when it is a pipe — see
   * `src-tauri/src/pty.rs`. This pane is the display half of that pair: it
   * writes the raw stream into xterm.js, which is the only thing that renders
   * `\r` repaints and the colour/erase sequences correctly. Anything less
   * (a `<pre>` of stripped text) is the old log pane wearing a different hat.
   *
   * Input is deliberately absent (`disableStdin`): the command is
   * non-interactive (`run --help`: "--detached skips the prompt"), so a
   * keystroke would have nothing to talk to.
   *
   * `data-testid="recreate-terminal"` is the assertion hook for the E2E specs.
   */
  interface Props {
    /** poll: chunks with seq > `since`, plus the totals below */
    fetchTerm: (since: number) => Promise<TermSnapshot>;
    /** report the character grid xterm actually laid out */
    resizeTerm?: (cols: number, rows: number) => Promise<void>;
    /** a recreate is running; polling also keeps going until the stream closed */
    active: boolean;
  }

  let { fetchTerm, resizeTerm, active }: Props = $props();

  let host = $state<HTMLDivElement>();
  let dropped = $state(0);
  /** shown while a run failed, so the frames stay associated with the failure */
  let dimmed = $state(false);

  let term: Terminal | undefined;
  let fit: FitAddon | undefined;
  let observer: ResizeObserver | undefined;
  let timer: number | undefined;
  let cursor = 0;
  let epoch = -1;
  let stopped = false;
  let inFlight = false;
  let lastGrid = { cols: 0, rows: 0 };

  const POLL_MS = 300;

  function grid(): { cols: number; rows: number } {
    return { cols: term?.cols ?? 0, rows: term?.rows ?? 0 };
  }

  /** sbx wraps to the console width, so the pseudoconsole must match the pane. */
  function reportSize() {
    const g = grid();
    if (!g.cols || !g.rows) return;
    if (g.cols === lastGrid.cols && g.rows === lastGrid.rows) return;
    lastGrid = g;
    resizeTerm?.(g.cols, g.rows).catch(() => {
      /* a resize after the run ended is expected and harmless */
    });
  }

  async function poll() {
    if (inFlight || stopped) return;
    inFlight = true;
    try {
      let snap = await fetchTerm(cursor);
      if (snap.epoch !== epoch) {
        // New recreate run: the ring restarted, so our cursor is meaningless.
        epoch = snap.epoch;
        cursor = 0;
        term?.reset();
        dropped = 0;
        snap = await fetchTerm(0);
      }
      if (snap.droppedBytes !== dropped) dropped = snap.droppedBytes;
      dimmed = snap.open ? false : dimmed;
      for (const chunk of snap.chunks) term?.write(chunk.text);
      cursor = Math.max(cursor, snap.seq);
      if (!snap.open && snap.chunks.length === 0) {
        // Stream finished and we have read every byte of it: stop polling, but
        // keep the buffer on screen — a failed run's output is the reason this
        // pane exists.
        stopped = true;
      }
    } catch {
      /* a dropped poll just retries on the next tick */
    } finally {
      inFlight = false;
    }
  }

  onMount(() => {
    term = new Terminal({
      disableStdin: true,
      // A cold pull repaints a bar for minutes; the point of the pane is being
      // able to scroll back through what happened before it.
      scrollback: 4000,
      convertEol: false,
      cursorBlink: false,
      fontSize: 12,
      fontFamily:
        "ui-monospace, 'Cascadia Mono', 'JetBrains Mono', Consolas, 'Courier New', monospace",
      theme: {
        // Aqua-ish light chrome, matching the rest of the card rather than
        // xterm's default dark, which would read as a foreign window.
        background: "#ffffff",
        foreground: "#1d1d1f",
        cursor: "#0a84ff",
        selectionBackground: "#b3d7ff",
        black: "#1d1d1f",
        red: "#c93400",
        green: "#1a7f37",
        yellow: "#9a6700",
        blue: "#0a84ff",
        magenta: "#8250df",
        cyan: "#1b7f8a",
        white: "#6e6e73",
        brightBlack: "#8a8a8e",
      },
    });
    fit = new FitAddon();
    term.loadAddon(fit);
    if (host) term.open(host);
    fit.fit();
    reportSize();
    poll();

    timer = window.setInterval(poll, POLL_MS);
    if (host && typeof ResizeObserver !== "undefined") {
      let raf = 0;
      observer = new ResizeObserver(() => {
        cancelAnimationFrame(raf);
        raf = requestAnimationFrame(() => {
          try {
            fit?.fit();
            reportSize();
          } catch {
            /* the pane may be mid-unmount */
          }
        });
      });
      observer.observe(host);
    }
  });

  onDestroy(() => {
    stopped = true;
    if (timer) clearInterval(timer);
    observer?.disconnect();
    term?.dispose();
    term = undefined;
  });

  // A run that has finished but is still on screen keeps its content; only stop
  // asking the backend once the stream is closed *and* fully read (see `stopped`).
  $effect(() => {
    if (active) stopped = false;
  });
</script>

<div class="term-wrap" data-testid="recreate-terminal" class:dimmed>
  <div class="term-host" bind:this={host}></div>
  {#if dropped > 0}
    <div class="term-dropped" data-testid="recreate-terminal-dropped">
      {Math.round(dropped / 1024)} KB of earlier output scrolled out of the buffer
    </div>
  {/if}
</div>

<style>
  .term-wrap {
    position: relative;
    border: 1px solid var(--line, #e5e5ea);
    border-radius: 6px;
    background: #fff;
    padding: 4px 2px 4px 6px;
    height: 320px;
    overflow: hidden;
  }
  .term-host {
    height: 100%;
    width: 100%;
  }
  .term-wrap.dimmed .term-host {
    opacity: 0.85;
  }
  .term-dropped {
    position: absolute;
    right: 6px;
    bottom: 4px;
    font-size: 11px;
    color: var(--muted, #8a8a8e);
    background: rgba(255, 255, 255, 0.85);
    padding: 0 4px;
    border-radius: 4px;
  }
  /* xterm paints its own viewport; the scrollbar is the pane's own business. */
  .term-host :global(.xterm-viewport::-webkit-scrollbar) {
    width: 8px;
  }
  .term-host :global(.xterm-viewport::-webkit-scrollbar-thumb) {
    background: #c7c7cc;
    border-radius: 4px;
  }
</style>
