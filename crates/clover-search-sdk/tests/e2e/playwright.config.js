// Run through scripts/sdk-e2e.sh (sets UI_URL, SDK_DIST or none, CHROME).
import { defineConfig } from '@playwright/test';

export default defineConfig({
  testDir: '.',
  timeout: 5 * 60 * 1000,
  expect: { timeout: 180 * 1000 },
  workers: 1,
  reporter: 'list',
  use: {
    headless: true,
    launchOptions: { executablePath: process.env.CHROME, args: ['--no-sandbox', '--disable-gpu'] },
    trace: 'retain-on-failure',
  },
});
