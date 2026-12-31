import { test, expect } from "@playwright/test";

/**
 * Browser-layer suite: drives the app against the api.ts mock layer
 * (window.__mock). Window-agnostic — no Tauri APIs involved.
 */

test.beforeEach(async ({ page }) => {
  // Fresh navigation re-evaluates the app module → mock state resets.
  await page.goto("/");
});

test("renders title bar, four tabs, startup row and statusbar", async ({ page }) => {
  await expect(page.locator('[data-testid="title-bar"]')).toBeVisible();
  await expect(page.locator('[data-testid="title-bar"]')).toContainText("Pi Supervisor");
  await expect(page.locator('[data-testid="tab-sessions"]')).toBeVisible();
  await expect(page.locator('[data-testid="tab-services"]')).toBeVisible();
  await expect(page.locator('[data-testid="tab-sandbox"]')).toBeVisible();
  await expect(page.locator('[data-testid="tab-psops"]')).toBeVisible();
  await expect(page.locator('[data-testid="startup-row"]')).toBeVisible();
  await expect(page.locator('[data-testid="startup-toggle"]')).toBeVisible();
  await expect(page.locator('[data-testid="status"]')).toBeVisible();

  // Statusbar composition converges after the first polls. The statusbar also
  // carries a `sync ok (…)` segment once sessync.last is seeded, so this only
  // asserts the stable prefix rather than the whole line.
  await expect(page.locator('[data-testid="status"]')).toContainText(
    "All services healthy · pi-ai detached · 3 live sessions",
    { timeout: 8000 }
  );
});

test("default Sessions tab shows mock rows: 3 live chips, dead row with disabled Attach", async ({
  page,
}) => {
  const list = page.locator('[data-testid="sessions-list"]');
  await expect(list).toBeVisible({ timeout: 8000 });
  await expect(page.locator('[data-testid="session-row"]')).toHaveCount(4);
  await expect(page.locator(".chip-live")).toHaveCount(3);
  await expect(page.locator(".session-dead")).toHaveText("dead (stale socket)");

  const deadAttach = page.locator(
    '[data-testid="attach-socket_20261024.221503.102"]'
  );
  await expect(deadAttach).toBeDisabled();
  const liveAttach = page.locator(
    '[data-testid="attach-socket_20261025.150210.447"]'
  );
  await expect(liveAttach).toBeEnabled();
});

test("Services tab: four rows with Stop buttons; Stop on notify flips it to Start", async ({
  page,
}) => {
  await page.click('[data-testid="tab-services"]');
  const list = page.locator('[data-testid="service-list"]');
  await expect(list).toBeVisible();
  await expect(page.locator('[data-testid="service-row-pageant"]')).toContainText(
    "Pageant SSH Agent"
  );
  await expect(page.locator('[data-testid="service-row-bridge"]')).toContainText(
    "Agent TCP Bridge"
  );
  const notify = page.locator('[data-testid="service-row-notify"]');
  await expect(notify).toContainText("Notify Hub");
  await expect(notify.locator("button")).toHaveText("Stop");

  await notify.locator("button").click();
  await expect(notify.locator("button")).toHaveText("Start", { timeout: 8000 });

  // Statusbar reflects the stopped service. Five services are mocked since the
  // Session Hub row joined the list (pageant/bridge/notify/hostps/sessync).
  await expect(page.locator('[data-testid="status"]')).toContainText(
    "4 of 5 services running",
    { timeout: 8000 }
  );
});

test("Services tab: hostps row present with the :37022 · audit-DB subtitle", async ({
  page,
}) => {
  await page.click('[data-testid="tab-services"]');
  const hostps = page.locator('[data-testid="service-row-hostps"]');
  await expect(hostps).toContainText("Host PowerShell MCP");
  await expect(hostps).toContainText("37022");
  await expect(hostps).toContainText("~/.pi-su/ps-audit.db");
  await expect(hostps.locator("button")).toHaveText("Stop");
});

test("Sandbox tab: pi-ai with detached chip", async ({ page }) => {
  await page.click('[data-testid="tab-sandbox"]');
  await expect(page.locator(".sandbox-name")).toHaveText("pi-ai", {
    timeout: 8000,
  });
  await expect(page.locator('[data-testid="sandbox-chip"]')).toHaveText(
    "detached"
  );
  await expect(page.locator(".sandbox-line", { hasText: "Mount path" })).toBeVisible();
});

test("Recreate: button opens confirm dialog; confirming runs the step ticker", async ({
  page,
}) => {
  await page.click('[data-testid="tab-sandbox"]');
  const recreateBtn = page.locator('[data-testid="btn-recreate"]');
  await expect(recreateBtn).toBeVisible({ timeout: 8000 });

  await recreateBtn.click();
  const overlay = page.locator('[data-testid="confirm-overlay"]');
  await expect(overlay).toBeVisible();
  await expect(overlay).toContainText("Recreate Sandbox");
  await expect(overlay).toContainText(
    "zot.byte.art/blackbox/pi-kit (newest stamp)"
  );

  await page.locator('[data-testid="btn-confirm-yes"]').click();

  // Button row is replaced by the ticker; steps reach ✔ (mock advances one
  // step per 800 ms poll).
  const ticker = page.locator('[data-testid="step-ticker"]');
  await expect(ticker).toBeVisible({ timeout: 5000 });
  await expect(ticker).toContainText("rm");
  await expect(ticker).toContainText("✔", { timeout: 15000 });

  // After completion the action buttons come back.
  await expect(recreateBtn).toBeVisible({ timeout: 15000 });
});

test("Startup toggle flips its state", async ({ page }) => {
  const toggle = page.locator('[data-testid="startup-toggle"]');
  await expect(toggle).toHaveAttribute("aria-checked", "true"); // mock default ON
  await toggle.click();
  await expect(toggle).toHaveAttribute("aria-checked", "false", {
    timeout: 5000,
  });
  await toggle.click();
  await expect(toggle).toHaveAttribute("aria-checked", "true", {
    timeout: 5000,
  });
});

test("sandbox not-created: chip reads 'not created', sessions panel gates on it", async ({
  page,
}) => {
  await page.evaluate(() => {
    (window as any).__mock.setSandbox({
      state: "not-created",
      kit: "",
      mount_path: "",
    });
  });

  await page.click('[data-testid="tab-sandbox"]');
  await expect(page.locator('[data-testid="sandbox-chip"]')).toHaveText(
    "not created",
    { timeout: 8000 }
  );
  await expect(
    page.locator(".sandbox-line", { hasText: "residency" })
  ).toHaveCount(0);

  await page.click('[data-testid="tab-sessions"]');
  await expect(
    page.locator('[data-testid="sessions-empty"]', { hasText: "Sandbox not created" })
  ).toBeVisible({ timeout: 3000 });
});

test("PS Audit tab: newest-first list, status chips, count readout", async ({ page }) => {
  await page.click('[data-testid="tab-psops"]');
  const list = page.locator('[data-testid="psop-list"]');
  await expect(list).toBeVisible({ timeout: 8000 });
  await expect(page.locator('[data-testid^="psop-row-"]')).toHaveCount(8);
  // fixture newest ts = id 101 → first row (ts DESC, id DESC)
  await expect(page.locator('[data-testid="psop-row-101"] .psop-chip')).toHaveText("ok");
  await expect(page.locator('[data-testid="psop-row-100"] .psop-chip')).toHaveText("timeout");
  await expect(page.locator('[data-testid="psop-row-99"] .psop-chip')).toHaveText("auth_failed");
  await expect(page.locator('[data-testid="psop-row-97"] .psop-chip')).toHaveText("client_disc.");
  // empty-command rows fall back to the error text in the preview column
  await expect(page.locator('[data-testid="psop-row-99"] .psop-prev-text')).toContainText(
    "invalid token fp"
  );
  await expect(page.locator('[data-testid="psop-count"]')).toContainText(
    "50 / page · total 8 · newest first (ts DESC)"
  );
});

test("PS Audit search filters command/stdout/stderr; statusbar echoes the filter", async ({
  page,
}) => {
  await page.click('[data-testid="tab-psops"]');
  await expect(page.locator('[data-testid="psop-row-101"]')).toBeVisible({ timeout: 8000 });
  // "chrome" only lives in row 101's stdout → matched via output
  await page.fill('[data-testid="psop-search"]', "chrome");
  await expect(page.locator('[data-testid^="psop-row-"]')).toHaveCount(1, { timeout: 5000 });
  await expect(page.locator('[data-testid="status"]')).toContainText(
    'PS Audit: 1 records · showing 1–1 · filter "chrome"',
    { timeout: 5000 }
  );
  await page.fill('[data-testid="psop-search"]', "zzz-nothing");
  await expect(page.locator('[data-testid="psop-empty"]')).toBeVisible({ timeout: 5000 });
});

test("PS Audit row click expands COMMAND / STDOUT / STDERR full text", async ({ page }) => {
  await page.click('[data-testid="tab-psops"]');
  await expect(page.locator('[data-testid="psop-row-100"]')).toBeVisible({ timeout: 8000 });
  await page.click('[data-testid="psop-row-100"]');
  const detail = page.locator('[data-testid="psop-detail"]');
  await expect(detail).toBeVisible({ timeout: 5000 });
  await expect(detail).toContainText("COMMAND");
  await expect(detail.locator(".psop-pre").first()).toContainText(
    "while ($true) { Start-Sleep 5 }"
  );
  await expect(detail).toContainText("STDOUT");
  await expect(detail).toContainText("iperf3: Server listening on 5201");
  await expect(detail).toContainText("STDERR");
  await expect(detail).toContainText("taskkill /T /F");
  await expect(detail).toContainText("req-64"); // request_id meta line
  // second click collapses again
  await page.click('[data-testid="psop-row-100"]');
  await expect(detail).toHaveCount(0);
});

test("PS Audit preview shows an orange … only when the line is width-clipped", async ({
  page,
}) => {
  await page.evaluate(() => {
    const long =
      "Get-Process | Sort-Object WS -Descending | Select-Object -First 10 " +
      "Name, WS, Id, Company, StartTime, Path, Handles, Threads -Property ".repeat(6);
    (window as any).__mock.setPsOps([
      {
        id: 1, ts: "2026-10-26T09:00:00Z", status: "ok", tool: "powershell",
        exit_code: 0, duration_ms: 5, method: "tools-call", stream: false,
        stdout_truncated: false, error: null, command: long, stdout: "x",
        stderr: "", request_id: "r1", client: "c1",
      },
      {
        id: 2, ts: "2026-10-26T09:10:00Z", status: "ok", tool: "powershell",
        exit_code: 0, duration_ms: 5, method: "tools-call", stream: false,
        stdout_truncated: false, error: null, command: "Get-Date", stdout: "",
        stderr: "", request_id: "r2", client: "c1",
      },
    ]);
  });
  await page.click('[data-testid="tab-psops"]');
  const longRow = page.locator('[data-testid="psop-row-1"]');
  await expect(longRow).toBeVisible({ timeout: 8000 });
  await expect(longRow.locator(".psop-prev-text")).toHaveClass(/clipped/);
  const ell = longRow.locator(".psop-ellipsis");
  await expect(ell).toBeVisible();
  await expect(ell).toHaveCSS("color", "rgb(255, 149, 0)");
  // short command stays unclipped → no marker
  const shortRow = page.locator('[data-testid="psop-row-2"]');
  await expect(shortRow.locator(".psop-prev-text")).not.toHaveClass(/clipped/);
  await expect(shortRow.locator(".psop-ellipsis")).not.toBeVisible();
});

test("PS Audit pagination: 120 fixtures → 3 pages with working Prev/Next + statusbar window", async ({
  page,
}) => {
  await page.evaluate(() => {
    const rows = Array.from({ length: 120 }, (_, i) => ({
      id: 120 - i,
      ts: `2026-10-26T0${(i % 9) + 1}:00:00Z`,
      status: i % 2 ? "ok" : "exec_failed",
      tool: "powershell",
      exit_code: 0,
      duration_ms: 5,
      method: "tools-call",
      stream: false,
      stdout_truncated: false,
      error: null,
      command: `cmd-${120 - i}`,
      stdout: "",
      stderr: "",
      request_id: `r${i}`,
      client: "c",
    }));
    (window as any).__mock.setPsOps(rows);
  });
  await page.click('[data-testid="tab-psops"]');
  await expect(page.locator('[data-testid="psop-count"]')).toContainText("total 120", {
    timeout: 8000,
  });
  await expect(page.locator('[data-testid^="psop-row-"]')).toHaveCount(50);
  await expect(page.locator('[data-testid="psop-row-120"]')).toBeVisible();
  await expect(page.locator('[data-testid="psop-row-71"]')).toBeVisible();
  await expect(page.locator('[data-testid="psop-row-70"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="psop-prev"]')).toBeDisabled();

  await page.click('[data-testid="psop-page-2"]');
  await expect(page.locator('[data-testid="psop-row-70"]')).toBeVisible();
  await expect(page.locator('[data-testid="status"]')).toContainText("showing 51–100", {
    timeout: 5000,
  });

  await page.click('[data-testid="psop-next"]');
  await expect(page.locator('[data-testid="psop-row-20"]')).toBeVisible();
  await expect(page.locator('[data-testid="psop-next"]')).toBeDisabled();
  await page.click('[data-testid="psop-prev"]');
  await expect(page.locator('[data-testid="psop-row-70"]')).toBeVisible();
});

test("20 session rows make the list scrollable (overlay scrollbar-able)", async ({
  page,
}) => {
  await page.evaluate(() => {
    const sessions = Array.from({ length: 20 }, (_, i) => ({
      name: `socket_202610${String(20 + (i % 6)).padStart(2, "0")}.${String(
        100000 + i * 12345
      )}.0${i % 10}`,
      live: i < 3,
    }));
    (window as any).__mock.setSessions({
      has_data: true,
      poll_error: "",
      sessions,
    });
  });

  const list = page.locator('[data-testid="sessions-list"]');
  await expect(list).toBeVisible({ timeout: 8000 });
  await expect
    .poll(
      async () =>
        list.evaluate(
          (el) => (el as HTMLElement).scrollHeight > (el as HTMLElement).clientHeight
        ),
      { timeout: 10000 }
    )
    .toBe(true);
});

// ── Recreate timeline: layers, Stop, diagnostics ───────────────────
// The mock advances one timeline frame per 400 ms poll; tests jump it
// forward with __mock.setRecreate instead of waiting in real time.

async function startRecreate(page: import("@playwright/test").Page) {
  await page.click('[data-testid="tab-sandbox"]');
  const btn = page.locator('[data-testid="btn-recreate"]');
  await expect(btn).toBeVisible({ timeout: 8000 });
  await btn.click();
  await page.locator('[data-testid="btn-confirm-yes"]').click();
  await expect(page.locator('[data-testid="step-ticker"]')).toBeVisible({
    timeout: 5000,
  });
}

test("timeline draws per-layer rows with real percentages", async ({ page }) => {
  await startRecreate(page);
  await page.evaluate(() =>
    (window as any).__mock.setRecreate({
      active: true,
      tick: 14,
      layers: "docker",
      // bars mode: this step is the terminal pane when recreate.terminal is on
      terminal: false,
    })
  );
  const layers = page.locator('[data-testid="step-layers-2"]');
  await expect(layers).toBeVisible({ timeout: 5000 });
  await expect(page.locator('[data-testid^="layer-row-2-"]')).toHaveCount(4);
  // known totals → the bar carries a real percentage, never -1
  const pct = await page
    .locator('[data-testid="layer-bar-2-0"]')
    .getAttribute("data-pct");
  expect(Number(pct)).toBeGreaterThanOrEqual(0);
  await expect(page.locator('[data-testid="layers-unknown-2"]')).toHaveCount(0);
});

test("unknown totals fall back to an indeterminate bar, not a fake percent", async ({
  page,
}) => {
  await startRecreate(page);
  await page.evaluate(() =>
    (window as any).__mock.setRecreate({
      active: true,
      tick: 14,
      layers: "none",
      // bars mode: this step is the terminal pane when recreate.terminal is on
      terminal: false,
    })
  );
  // No layer table at all when the stream never declared layer rows.
  await expect(page.locator('[data-testid="step-layers-2"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="step-log-2"]')).toBeVisible({
    timeout: 5000,
  });
});

test("Stop needs a second click, then the card records a cancelled run", async ({
  page,
}) => {
  await startRecreate(page);
  const stop = page.locator('[data-testid="recreate-stop"]');
  await expect(stop).toBeVisible({ timeout: 5000 });
  await stop.click();
  // armed state: one confirm button, the plain Stop is gone
  await expect(page.locator('[data-testid="recreate-stop-confirm"]')).toBeVisible();
  await expect(stop).toHaveCount(0);
  await page.locator('[data-testid="recreate-stop-confirm"]').click();

  await expect(page.locator('[data-testid="step-ticker"]')).toContainText(
    "recreate stopped",
    { timeout: 5000 }
  );
  await expect(page.locator('[data-testid="last-recreate"]')).toContainText(
    "cancelled",
    { timeout: 5000 }
  );
});

test("Copy diagnostics reaches the statusbar, and A is the same action", async ({
  page,
}) => {
  await startRecreate(page);
  await page.locator('[data-testid="recreate-copy"]').click();
  await expect(page.locator('[data-testid="status"]')).toContainText(
    "Diagnostics copied",
    { timeout: 5000 }
  );
  await page.keyboard.press("a");
  await expect(page.locator('[data-testid="status"]')).toContainText(
    "Diagnostics copied"
  );
});

test("clipboard failure falls back to a selectable text panel", async ({ page }) => {
  await startRecreate(page);
  await page.evaluate(() => ((window as any).__pisuMockClipboardFail = true));
  await page.locator('[data-testid="recreate-copy"]').click();
  const overlay = page.locator('[data-testid="diag-overlay"]');
  await expect(overlay).toBeVisible({ timeout: 5000 });
  // A <textarea>'s live text lives in its `value`, not its textContent, so the
  // assertions read the value (toContainText would always see "").
  const box = page.locator('[data-testid="diag-text"]');
  await expect(box).toHaveValue(/pi-supervisor recreate diagnostics/);
  // the fallback text carries the kit + the workspace, never a token
  await expect(box).toHaveValue(/pi-kit:/);
  await expect(box).toHaveValue(/workspace/);
  const text = await box.inputValue();
  // sanitised: no 32-hex runs, no bearer header, no key material (the step
  // label "push tokens" is a step NAME, not a secret, so words are fine).
  expect(text).not.toMatch(/[0-9a-f]{32}/i);
  expect(text).not.toMatch(/bearer\s/i);
  expect(text).not.toMatch(/HOST_PS_KEY/);
  await page.locator('[data-testid="diag-close"]').click();
  await expect(overlay).toHaveCount(0);
});

test("a finished run leaves a 'last recreate' row on the card", async ({ page }) => {
  await startRecreate(page);
  await page.evaluate(() =>
    (window as any).__mock.setRecreate({ active: true, tick: 40, layers: "docker" })
  );
  await expect(page.locator('[data-testid="btn-recreate"]')).toBeVisible({
    timeout: 10000,
  });
  await expect(page.locator('[data-testid="last-recreate"]')).toContainText(
    "last recreate: ok",
    { timeout: 5000 }
  );
});

// ─── the three things a live pull exposed on a real host ───────────────────
// The header used to print the sum of FINISHED steps, so during a six-minute
// `run -d` it sat at "529 ms so far"; the log pane never scrolled; and sbx's
// real per-layer lines were not recognized, so no row appeared at all.

test("the header clock keeps ticking while a step is still running", async ({
  page,
}) => {
  await startRecreate(page);
  await page.evaluate(() =>
    (window as any).__mock.setRecreate({
      active: true,
      tick: 3,
      layers: "none",
      hold: true,
    })
  );
  const elapsed = page.locator('[data-testid="recreate-elapsed"]');
  await expect(elapsed).toBeVisible({ timeout: 5000 });
  const first = await elapsed.innerText();
  // the running node shows its own live duration, not a silent 0
  await expect(page.locator('[data-testid="step-ms-2"]')).toContainText(/…$/);
  await page.waitForTimeout(1400);
  const second = await elapsed.innerText();
  expect(second).not.toBe(first);
});

test("the log pane follows the newest frame as they arrive", async ({ page }) => {
  await startRecreate(page);
  await page.evaluate(() =>
    (window as any).__mock.setRecreate({
      active: true,
      tick: 12,
      layers: "sbx",
      hold: true,
      // bars mode: the log pane this test follows only exists without a terminal
      terminal: false,
    })
  );
  const log = page.locator('[data-testid="step-log-2"]');
  await expect(log).toBeVisible({ timeout: 5000 });
  const gap = () =>
    log.evaluate((n) => n.scrollHeight - n.clientHeight - n.scrollTop);
  // overflow the pane, then expect the pane to be sitting at the bottom
  await page.evaluate(() =>
    (window as any).__mock.setRecreate({
      active: true,
      tick: 40,
      layers: "sbx",
      hold: true,
      // bars mode: this step is the terminal pane when recreate.terminal is on
      terminal: false,
    })
  );
  await expect
    .poll(gap, { timeout: 5000, message: "log pane must stay pinned to the tail" })
    .toBeLessThan(6);
  await expect(log).toContainText("b6a7c8d9e0f1 downloaded");
});

test("sbx completion rows show their size but never an invented percentage", async ({
  page,
}) => {
  await startRecreate(page);
  await page.evaluate(() =>
    // tick 14: eight rows in (two of them carrying a size) and the run has
    // not reached the mock's "finished" frame yet. `plan: false` is the
    // docker.io shape: the registry never answered, so nobody knows the
    // totals and the bar must stay a stripe with no number on it.
    (window as any).__mock.setRecreate({
      active: true,
      tick: 14,
      layers: "sbx",
      plan: false,
      hold: true,
      // bars mode: this step is the terminal pane when recreate.terminal is on
      terminal: false,
    })
  );
  const rows = page.locator('[data-testid="step-layers-2"]');
  await expect(rows).toBeVisible({ timeout: 5000 });
  await expect(page.locator('[data-testid^="layer-row-2-"]')).toHaveCount(8);
  // the two rows that carried a size say so…
  await expect(page.locator('[data-testid="layer-meta-2-4"]')).toContainText(/KB/);
  // …the ones that did not stay silent about numbers
  const plain = page.locator('[data-testid="layer-meta-2-0"]');
  await expect(plain).toContainText("downloaded");
  await expect(plain).not.toContainText("/");
  await expect(plain).not.toContainText("%");
  // a cached layer is its own word, not a zero-byte download
  await expect(page.locator('[data-testid="layer-meta-2-3"]')).toContainText(
    "already present"
  );
  await expect(page.locator('[data-testid="layers-unknown-2"]')).toBeVisible();
  await expect(page.locator('[data-testid="agg-unknown-2"]')).toBeVisible();
  await expect(page.locator('[data-testid="agg-bar-2"]')).toHaveAttribute("data-pct", "-1");
  // and the one bar the user reads prints no fraction either
  await expect(page.locator('[data-testid="agg-meta-2"]')).not.toContainText(" / ");
  await expect(page.locator('[data-testid="step-detail-2"]')).toContainText(
    "total size unknown"
  );
});

test("the aggregate bar shows size and layer count from the registry manifest", async ({
  page,
}) => {
  await startRecreate(page);
  await page.evaluate(() =>
    (window as any).__mock.setRecreate({
      active: true,
      tick: 14,
      layers: "sbx",
      plan: true,
      hold: true,
      // bars mode: this step is the terminal pane when recreate.terminal is on
      terminal: false,
    })
  );
  const meta = page.locator('[data-testid="agg-meta-2"]');
  await expect(meta).toBeVisible({ timeout: 5000 });
  // `170.3 MB / 730.0 MB · 42/44 layers`, the shape sbx paints on a terminal
  await expect(meta).toContainText(/MB \/ .*MB/);
  await expect(meta).toContainText("8/44 layers");
  const pct = Number(await page.locator('[data-testid="agg-bar-2"]').getAttribute("data-pct"));
  expect(pct).toBeGreaterThan(0);
  expect(pct).toBeLessThan(100);
  // where the total came from is on screen, not hidden in a tooltip
  await expect(page.locator('[data-testid="agg-src-2"]')).toHaveText("manifest");
  await expect(page.locator('[data-testid="agg-unknown-2"]')).toHaveCount(0);
  // the manifest prices the rows that printed no size of their own
  await expect(page.locator('[data-testid="layer-meta-2-0"]')).toContainText(/\d.* \/ .*/);
  // the detail list is folded away: one bar is what you read (the <details>
  // itself is on screen — its ROWS are what the fold hides)
  await expect(page.locator('[data-testid="step-layers-2"]')).toBeVisible();
  await expect(page.locator('[data-testid="layer-row-2-0"]')).not.toBeVisible();
  await page.locator('[data-testid="step-layers-2"]').click();
  await expect(page.locator('[data-testid="layer-row-2-0"]')).toBeVisible();
});

test("a finished run folds the timeline away, and the fold is the user's to undo", async ({
  page,
}) => {
  await startRecreate(page);
  const first = page.locator('[data-testid="ticker-step-0"]');
  await expect(first).toBeVisible({ timeout: 5000 }); // running: unfolded
  // let the mock run reach its finished frame
  await page.evaluate(() => (window as any).__mock.setRecreate({ active: true, tick: 90 }));
  await expect(page.locator('[data-testid="step-ticker"]')).toContainText(
    "recreate finished",
    { timeout: 10000 }
  );
  // folded: the nodes take no room, the head line + a one-line summary stay
  await expect(first).toBeHidden();
  await expect(page.locator('[data-testid="recreate-fold-hint"]')).toContainText("step");
  await expect(page.locator('[data-testid="btn-recreate"]')).toBeInViewport();
  // expand again — the detail is diagnostics, not decoration
  await page.locator('[data-testid="recreate-toggle"]').click();
  await expect(first).toBeVisible();
  await expect(page.locator('[data-testid="ticker-step-4"]')).toBeVisible();
});

test("the sandbox tab scrolls: a short window cannot cut the timeline off", async ({ page }) => {
  await page.setViewportSize({ width: 900, height: 380 });
  await startRecreate(page);
  await page.evaluate(() =>
    // tick 12 stays under the mock's finish threshold (steps + 12): a run that
    // had already finished would fold, and a folded timeline cannot scroll.
    (window as any).__mock.setRecreate({
      active: true,
      tick: 12,
      layers: "sbx",
      hold: true,
      // bars mode: the scroll target of this test is the layer table
      terminal: false,
    })
  );
  await expect(page.locator('[data-testid="ticker-step-2"]')).toBeVisible({ timeout: 5000 });
  const panel = page.locator('.tab-panel[aria-label="Sandbox"]');
  // the panel owns the overflow instead of the card growing into clipped space
  await expect
    .poll(() => panel.evaluate((n) => n.scrollHeight - n.clientHeight), { timeout: 5000 })
    .toBeGreaterThan(0);
  // what "reachable" means: a short window can scroll the panel until any
  // given part of the timeline is on screen (this failed before: the card grew
  // past the panel and `.tab-content { overflow:hidden }` swallowed it)
  await page.locator('[data-testid="step-layers-2"]').scrollIntoViewIfNeeded();
  await expect(page.locator('[data-testid="step-layers-2"]')).toBeInViewport();
  // and when the run finishes the fold shortens the page — the controls below
  // the timeline are a scroll away, which is all a 380 px window can promise
  await panel.evaluate((n) => {
    n.scrollTop = 0;
  });
  await page.evaluate(() => (window as any).__mock.setRecreate({ active: true, tick: 90 }));
  await expect(page.locator('[data-testid="btn-recreate"]')).toBeVisible({ timeout: 10000 });
  await page.locator('[data-testid="btn-recreate"]').scrollIntoViewIfNeeded();
  await expect(page.locator('[data-testid="btn-recreate"]')).toBeInViewport();
});

test("focusing a control inside a tab cannot slide the track out of the card", async ({ page }) => {
  await page.setViewportSize({ width: 1100, height: 600 });
  await page.goto("/");
  await page.click('[data-testid="tab-sandbox"]');
  // focus moves *inside* a 400 %-wide row: an `overflow:hidden` card would
  // scroll it to the focused control and paint the neighbour tab over the
  // active one, which is what "the timeline covers the rest of the page" was.
  const btn = page.locator('[data-testid="btn-recreate"]');
  await expect(btn).toBeVisible({ timeout: 8000 });
  await btn.click();
  await page.locator('[data-testid="btn-confirm-yes"]').click();
  await expect(page.locator('[data-testid="step-ticker"]')).toBeVisible({ timeout: 5000 });
  const shift = await page.evaluate(() => {
    const c = document.querySelector(".tab-content")!.getBoundingClientRect();
    const p = document.querySelector('.tab-panel[aria-label="Sandbox"]')!.getBoundingClientRect();
    return Math.round(Math.abs(p.x - c.x));
  });
  expect(shift).toBeLessThan(2);
});

// ---------------------------------------------------------------------------
// the `run -d` pseudoconsole (recreate.terminal = true, the shipping default)
// ---------------------------------------------------------------------------

async function startTerminalRecreate(page: import("@playwright/test").Page) {
  await startRecreate(page);
  await page.evaluate(() =>
    (window as any).__mock.setRecreate({ active: true, tick: 14, layers: "docker" })
  );
}

test("run -d renders a terminal, not synthesized bars", async ({ page }) => {
  await startTerminalRecreate(page);
  const term = page.locator('[data-testid="recreate-terminal"]');
  await expect(term).toBeVisible({ timeout: 8000 });
  // the bars are gone for this step — one representation, not two
  await expect(page.locator('[data-testid="agg-bar-2"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="step-layers-2"]')).toHaveCount(0);
  await expect(page.locator('[data-testid="step-log-2"]')).toHaveCount(0);
  // other steps keep their normal shape
  await expect(page.locator('[data-testid="step-log-1"]')).toHaveCount(0);
});

test("the terminal paints the command's own coloured sections", async ({ page }) => {
  await startTerminalRecreate(page);
  // xterm renders into a canvas-free DOM grid; text content is queryable
  await expect(page.locator('[data-testid="recreate-terminal"]')).toContainText(
    "RESOLVE SETUP",
    { timeout: 8000 }
  );
  await expect(page.locator('[data-testid="recreate-terminal"]')).toContainText(
    "image ready"
  );
  await expect(page.locator('[data-testid="recreate-terminal"]')).toContainText(
    "Created sandbox pi-ai"
  );
  // colours survived the wire: xterm emits its own class/attribute per SGR run
  await expect
    .poll(async () =>
      page.locator('[data-testid="recreate-terminal"] .xterm-underline, [data-testid="recreate-terminal"] .xterm-bold, [data-testid="recreate-terminal"] .xterm-fg-2, [data-testid="recreate-terminal"] [style*="rgb"]').count()
    , { timeout: 8000 })
    .toBeGreaterThan(0);
});

test("a repaint line collapses to the last thing the user would have seen", async ({ page }) => {
  await startTerminalRecreate(page);
  await expect(page.locator('[data-testid="recreate-terminal"]')).toContainText(
    "image ready",
    { timeout: 8000 }
  );
  // The mock script repaints "pulling image…" with four spinner frames. On a
  // terminal each `\r` overwrite lands on the SAME row, so the string appears
  // at most once in the rendered rows — never as four stacked lines.
  const rows = await page
    .locator('[data-testid="recreate-terminal"] .xterm-rows > div')
    .allInnerTexts();
  const painted = rows.filter((t) => t.includes("pulling image"));
  expect(painted.length).toBeLessThanOrEqual(1);
});

test("the terminal is an output surface: keystrokes cannot reach the command", async ({
  page,
}) => {
  await startTerminalRecreate(page);
  const term = page.locator('[data-testid="recreate-terminal"]');
  await expect(term).toContainText("RESOLVE SETUP", { timeout: 8000 });
  await term.click();
  await page.keyboard.type("rm -rf /\n");
  // disableStdin: nothing is echoed and no extra frame is sent
  await expect(term).not.toContainText("rm -rf");
});

test("after the run ends the terminal stays readable for the diagnosis", async ({
  page,
}) => {
  await startTerminalRecreate(page);
  const term = page.locator('[data-testid="recreate-terminal"]');
  await expect(term).toContainText("RESOLVE SETUP", { timeout: 8000 });
  // let the mock reach its finished frame: the timeline folds (by design), so
  // the terminal is off screen — but the buffer it replays must survive.
  await page.evaluate(() =>
    (window as any).__mock.setRecreate({ active: true, tick: 90, layers: "docker" })
  );
  await expect(page.locator('[data-testid="step-ticker"]')).toContainText(
    "recreate finished",
    { timeout: 10000 }
  );
  await expect(term).toBeHidden();
  await page.locator('[data-testid="recreate-toggle"]').click();
  // expanding re-mounts the pane, and it replays the ring from byte 0: the
  // whole run — including the last lines that arrived after the fold — is
  // still there to read.
  await expect(term).toBeVisible();
  await expect(term).toContainText("Created sandbox pi-ai", { timeout: 8000 });
  await expect(term).toContainText("RESOLVE SETUP");
});
