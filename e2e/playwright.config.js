// Browser tests against a real server: `npm test` here seeds a fresh SQLite database
// (the `seed` example), starts the app on it with every background job off, and drives
// it with Chromium. Nothing reaches the trade site or the rate source.
const { defineConfig, devices } = require("@playwright/test");
const os = require("os");
const path = require("path");

// A port derived from this checkout's path, so worktrees running side by side don't
// collide. Override with E2E_APP_PORT.
const slot = [...__dirname].reduce((h, c) => (h * 31 + c.charCodeAt(0)) >>> 0, 7) % 1000;
const APP_PORT = Number(process.env.E2E_APP_PORT || 21000 + slot);
// Set once in the runner process; workers inherit it, so they agree on the path.
process.env.E2E_RUN ||= String(Date.now());
const db = path.join(os.tmpdir(), `poe-trade-tracker-e2e-${process.env.E2E_RUN}.db`);
const dead = "http://127.0.0.1:9";

module.exports = defineConfig({
  testDir: "./tests",
  globalTeardown: "./teardown.js",
  timeout: 60_000,
  expect: { timeout: 10_000 },
  fullyParallel: false,
  workers: 1,
  retries: process.env.CI ? 1 : 0,
  forbidOnly: !!process.env.CI,
  reporter: process.env.CI ? [["github"], ["html", { open: "never" }]] : "list",
  use: {
    baseURL: `http://127.0.0.1:${APP_PORT}`,
    trace: "retain-on-failure",
    screenshot: "only-on-failure",
  },
  projects: [{ name: "chromium", use: { ...devices["Desktop Chrome"] } }],
  webServer: {
    command: `cargo run --quiet --locked --example seed -- "${db}" >/dev/null && cargo run --quiet --locked --bin poe-trade-tracker`,
    cwd: "..",
    url: `http://127.0.0.1:${APP_PORT}/healthz`,
    timeout: 600_000,
    reuseExistingServer: false,
    env: {
      DATABASE_PATH: db,
      HOST: "127.0.0.1",
      PORT: String(APP_PORT),
      POE2SCOUT_URL: dead,
      TRADE_URL: dead,
      SCHEDULER_ENABLED: "false",
      DEMAND_FLUSH_ENABLED: "false",
      NO_RATES_FILL_ENABLED: "false",
      LEAGUE_SYNC_ENABLED: "false",
    },
  },
});
