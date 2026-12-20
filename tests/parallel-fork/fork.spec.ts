import { test, expect, chromium, type Browser, type Page } from "@playwright/test";

/**
 * PARALLEL-FORK E2E — runs WHILE the live pi-supervisor keeps serving the
 * host. Nothing here launches or stops the live instance; it attaches to the
 * fork's own WebView2 (CDP) and its own gateway port.
 *
 * Everything is env-parameterised so the same file works from two places:
 *   host-driven  : FORK_CDP=http://127.0.0.1:9224 FORK_GATEWAY=http://127.0.0.1:37099/mcp
 *   sandbox-driven (fork launched with -PublicCdp, use the IP literal —
 *   Chrome's DevTools endpoint rejects a non-IP Host header):
 *                  FORK_CDP=http://169.254.1.1:9224 FORK_GATEWAY=http://host.docker.internal:37099/mcp
 *
 * SAFETY: only hostps Stop/Start and the GATED buttons are clicked. The gate
 * itself is asserted, so an accidental click on Push Tokens / Attach /
 * Recreate / Pageant cannot touch the live host — and this spec proves it.
 */

const CDP = process.env.FORK_CDP ?? "http://127.0.0.1:9224";
const GATEWAY = process.env.FORK_GATEWAY ?? "http://127.0.0.1:37099/mcp";
const LIVE_GATEWAY = process.env.LIVE_GATEWAY ?? "http://127.0.0.1:37022/mcp";
// Set when the spec runs on the host; the sandbox already has it in env.
const KEY_ENV = process.env.HOST_PS_KEY ?? "";
const MARK = `fork-e2e-${Date.now()}`;

let browser: Browser;
let page: Page;
let key = KEY_ENV;

async function mcp(token: string | null, body: unknown) {
  return fetch(GATEWAY, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Accept: "application/json",
      ...(token ? { Authorization: `Bearer ${token}` } : {}),
    },
    body: JSON.stringify(body),
  });
}

async function call(script: string, id: number) {
  const r = await mcp(key, {
    jsonrpc: "2.0",
    id,
    method: "tools/call",
    params: { name: "powershell", arguments: { script } },
  });
  expect(r.status).toBe(200);
  const j: any = await r.json();
  return { j, payload: JSON.parse(j.result.content[0].text) };
}

async function hostPsKey(): Promise<string> {
  if (key) return key;
  const { execFile } = await import("node:child_process");
  return new Promise((res, rej) =>
    execFile(
      "powershell",
      ["-NoProfile", "-Command", "[Environment]::GetEnvironmentVariable('HOST_PS_KEY','User')"],
      (e, out) => (e ? rej(e) : res(out.trim()))
    )
  );
}

/**
 * WebView2's DevTools endpoint answers `/json/version/` (with the trailing
 * slash Playwright appends) with HTTP 500, so `connectOverCDP(httpUrl)` dies
 * with "Unexpected status 500 … try connecting via ws://". Discover the
 * browser ws URL ourselves and hand that to Playwright instead.
 */
async function resolveCdpEndpoint(): Promise<string> {
  if (CDP.startsWith("ws")) return CDP;
  const url = CDP.replace(/\/+$/, "") + "/json/version";
  const r = await fetch(url, { headers: { Accept: "application/json" } });
  if (!r.ok) throw new Error(`CDP discovery ${url} -> HTTP ${r.status}`);
  const j: any = await r.json();
  const ws = j?.webSocketDebuggerUrl;
  if (!ws) throw new Error(`no webSocketDebuggerUrl in ${JSON.stringify(j)}`);
  // Discovery ran from Node (any Host header); Playwright re-requests it, so
  // pass the ws:// target and skip the HTTP step entirely.
  return ws;
}

const status = () => page.locator('[data-testid="status"]');

test.beforeAll(async () => {
  key = await hostPsKey();
  expect(key).toHaveLength(32);

  browser = await chromium.connectOverCDP(await resolveCdpEndpoint(), { timeout: 30_000 });
  const ctx = browser.contexts()[0];
  const deadline = Date.now() + 20_000;
  while (Date.now() < deadline) {
    const p = ctx.pages().find(
      (p) => p.url().includes("tauri.localhost") && !p.url().includes("tray-menu")
    );
    if (p) {
      page = p;
      break;
    }
    await new Promise((r) => setTimeout(r, 400));
  }
  expect(page, "fork webview page over CDP").toBeTruthy();

  // Idempotence: a previous aborted run can leave the fork gateway in
  // stopped (DISABLED) mode. Put it back to running before asserting, so the
  // suite is re-runnable without restarting the app.
  await page.locator('[data-testid="tab-services"]').click();
  const btn = page.locator('[data-testid="btn-toggle-hostps"]');
  if ((await btn.textContent())?.trim() === "Start") {
    await btn.click();
  }
  await expect(btn).toHaveText("Stop", { timeout: 15_000 });
});

test.afterAll(async () => {
  // Close only OUR CDP session — the fork process is killed by PID in
  // stop-fork.ps1; browser.close() must never take the app down.
  await browser?.close().catch(() => {});
});

test("fork build is identifiable: private hostps port in the UI", async () => {
  await page.locator('[data-testid="tab-services"]').click();
  const row = page.locator('[data-testid="service-row-hostps"]');
  await expect(row).toBeVisible();
  // The port lives in the fork's own config.json → proof we drive the new
  // binary, not the live one (which would report 37022).
  await expect(row.locator(".service-subtitle")).toContainText(":37099");
  await expect(row.locator("button")).toHaveText("Stop");
  // pageant/bridge/notify are off by fork intent; pageant would otherwise
  // touch the SHARED agent.
  await expect(page.locator('[data-testid="service-row-pageant"] .state-dot')).toHaveClass(/stopped/);
});

test("fork gates: Push Tokens and Pageant refuse instead of touching the live host", async () => {
  await page.locator('[data-testid="tab-sandbox"]').click();
  await page.locator('[data-testid="btn-push-tokens"]').click();
  await expect(status()).toContainText("[fork] gated", { timeout: 10_000 });

  await page.locator('[data-testid="tab-services"]').click();
  await page.locator('[data-testid="btn-toggle-pageant"]').click();
  await expect(status()).toContainText("pageant is host-global", { timeout: 10_000 });
});

test("fork gates: Recreate (and therefore Stop) cannot reach the live sandbox", async () => {
  await page.locator('[data-testid="tab-sandbox"]').click();
  const btn = page.locator('[data-testid="btn-recreate"]');
  await expect(btn).toBeVisible({ timeout: 10_000 });
  await btn.click();
  await page.locator('[data-testid="btn-confirm-yes"]').click();
  // `cancel_recreate` is gated for the same reason as `recreate_sandbox`: in
  // a fork no recreate may exist, so a Stop must never reach a real `sbx`
  // child either.
  await expect(status()).toContainText("[fork] gated", { timeout: 10_000 });
  await expect(page.locator('[data-testid="step-ticker"]')).toHaveCount(0);
});

test("auth on the fork port: no token 401, wrong token 401, real token 200", async () => {
  const init = {
    jsonrpc: "2.0",
    id: 1,
    method: "initialize",
    params: {
      protocolVersion: "2025-03-26",
      capabilities: {},
      clientInfo: { name: "pi", version: "1.3.0" },
    },
  };
  expect((await mcp(null, init)).status).toBe(401);
  expect((await mcp("0".repeat(32), init)).status).toBe(401);
  const ok = await mcp(key, init);
  expect(ok.status).toBe(200);
  const j: any = await ok.json();
  expect(j.result.serverInfo.name).toBe("host-ps-gateway");
});

test("business logic: tools/call executes on the host and is audited", async () => {
  const { j, payload } = await call(`Write-Output '${MARK}'`, 2);
  expect(j.result.isError).toBeFalsy();
  expect(payload.exit_code).toBe(0);
  expect(payload.stdout.trim()).toBe(MARK);

  // The audit row must be readable through the FORK's own db (PI_SU_HOME) —
  // the PS Audit tab reads the in-process handle, so this is the check.
  await page.locator('[data-testid="tab-psops"]').click();
  await page.locator('[data-testid="psop-search"]').fill(MARK);
  await expect(page.locator('[data-testid^="psop-row-"]').first()).toContainText(MARK, {
    timeout: 15_000,
  });
});

test("Stop → DISABLED contract on the fork port; live port unaffected", async () => {
  await page.locator('[data-testid="tab-services"]').click();
  const row = page.locator('[data-testid="service-row-hostps"]');
  await row.locator("button").click(); // Stop (fork only)
  await expect(row.locator("button")).toHaveText("Start", { timeout: 10_000 });

  // Class-B answer: 200 + DISABLED text, never a connection error.
  const r = await mcp(key, {
    jsonrpc: "2.0",
    id: 3,
    method: "tools/call",
    params: { name: "powershell", arguments: { script: `Write-Output '${MARK}-after-stop'` } },
  });
  expect(r.status).toBe(200);
  const j: any = await r.json();
  expect(j.result.content[0].text).toContain("[HOST_PS_GATEWAY_DISABLED]");

  // And the LIVE instance still answers normally on 37022.
  const live = await fetch(LIVE_GATEWAY, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Accept: "application/json",
      Authorization: `Bearer ${key}`,
    },
    body: JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "tools/call",
      params: { name: "health", arguments: {} },
    }),
  });
  expect(live.status).toBe(200);
  const liveJson: any = await live.json();
  // health returns its fields straight on `result` (no content wrapper).
  expect(liveJson.result.db_ok).toBe(true);
  expect(liveJson.result.disabled).toBe(false);

  // Restore: Start brings the fork gateway back to running mode.
  await row.locator("button").click();
  await expect(row.locator("button")).toHaveText("Stop", { timeout: 10_000 });
  const back = await call(`Write-Output '${MARK}-after-start'`, 4);
  expect(back.payload.stdout.trim()).toBe(`${MARK}-after-start`);
});

test("UI keeps reading live host state through the fork (sandbox probe)", async () => {
  await page.locator('[data-testid="tab-sandbox"]').click();
  // The probe runs `sbx inspect pi-su-fork-void` → not created. Harmless and
  // the expected steady state for the fork's sandbox_name.
  await expect(page.locator('[data-testid="sandbox-chip"]')).toBeVisible({ timeout: 15_000 });
});
