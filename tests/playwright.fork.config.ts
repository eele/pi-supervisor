import { defineConfig } from "@playwright/test";

// Parallel-fork suite: attaches to an ALREADY RUNNING fork (start it with
// tests/parallel-fork/run-fork.ps1). Kept out of playwright.config.ts (mock
// suite) and playwright.real.config.ts (live-app suites that assume they own
// ports 37022 / 9223).
export default defineConfig({
  testDir: "./parallel-fork",
  fullyParallel: false,
  workers: 1,
  retries: 0,
  timeout: 90_000,
  reporter: [["list"], ["json", { outputFile: "parallel-fork/report.json" }]],
});
