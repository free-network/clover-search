// The search SDK in a real sandboxed Freenet page (the clover-search UI on your
// node), searching the live index through that node. With SDK_DIST set, a
// fresh build is served under the UI's contract path in place of the deployed
// /search.js (requests intercepted), so it is tested before deploying.
import fs from 'node:fs';
import path from 'node:path';
import { test, expect } from '@playwright/test';

const UI_URL = process.env.UI_URL;
const DIST = process.env.SDK_DIST;
const ui = new URL(UI_URL ?? 'http://invalid/');
const SDK_PATH = DIST ? `${ui.pathname}__sdk_test__/` : ui.pathname;
const TYPES = { '.js': 'text/javascript', '.wasm': 'application/wasm', '.html': 'text/html; charset=utf-8' };

test.skip(!UI_URL, 'run through scripts/sdk-e2e.sh');

test.beforeEach(async ({ context }) => {
  if (!DIST) return;
  await context.route(`**${ui.pathname}__sdk_test__/**`, async (route) => {
    // the node serves the shell for a top-level page; its sandboxed iframe gets our files
    if (route.request().isNavigationRequest() && !route.request().frame().parentFrame()) return route.continue();
    const rel = new URL(route.request().url()).pathname.slice(SDK_PATH.length);
    const file = path.join(DIST, rel);
    let body = fs.readFileSync(file);
    if (file.endsWith('.html')) {
      // what the node injects into every sandboxed page it serves (its WebSocket
      // shim, link interceptor and title sync: three inline scripts before any
      // other), taken from a page it served
      const served = await (await route.fetch({ url: `${UI_URL}?__sandbox=1` })).text();
      const shims = served.match(/(?:<script>[\s\S]*?<\/script>){3}/)?.[0];
      if (!shims) throw new Error('the node served no shims to copy');
      body = body.toString().replace('<head>', `<head>${shims}`);
    }
    route.fulfill({
      status: 200,
      body,
      headers: { 'content-type': TYPES[path.extname(file)] ?? 'application/octet-stream', 'access-control-allow-origin': '*' },
    });
  });
});

// The UI page runs in the node shell's sandboxed iframe: that is the context an
// embedding site's page has.
const frame = async (page) => {
  await page.goto(UI_URL);
  const f = page.frameLocator('iframe').first();
  await f.locator('body').waitFor();
  return f;
};

test('search() finds docs and resolves their links through the node', async ({ page }) => {
  const f = await frame(page);
  const result = await f.locator('body').evaluate(async (_, src) => {
    const sdk = await import(src);
    return sdk.search('freenet');
  }, `${SDK_PATH}search.js`);
  expect(result.total).toBeGreaterThan(0);
  expect(result.hits.length).toBeGreaterThan(0);
  for (const hit of result.hits) {
    expect(typeof hit.title).toBe('string');
    expect(Array.isArray(hit.snippet)).toBe(true);
    if (hit.link.startsWith('freenet:')) expect(hit.href).toMatch(/^\/v1\/contract\/web\//);
  }
  expect(result.hits.some((h) => h.snippet.some((r) => r.match))).toBe(true);
});

test('complete() suggests words', async ({ page }) => {
  const f = await frame(page);
  const words = await f.locator('body').evaluate(async (_, src) => (await import(src)).complete('freen'), `${SDK_PATH}search.js`);
  expect(words.length).toBeGreaterThan(0);
  expect(words.every((w) => w.startsWith('freen'))).toBe(true);
});

test('<clover-search> renders results with highlighted snippets', async ({ page }) => {
  const f = await frame(page);
  await f.locator('body').evaluate(async (body, src) => {
    await import(src);
    const el = document.createElement('clover-search');
    el.id = 'sdk-under-test';
    el.setAttribute('query', 'river chat');
    el.setAttribute('limit', '5');
    body.prepend(el);
  }, `${SDK_PATH}search.js`);
  const results = f.locator('#sdk-under-test li');
  await expect(results.first()).toBeVisible();
  expect(await results.count()).toBeLessThanOrEqual(5);
  await expect(f.locator('#sdk-under-test a.title').first()).toHaveAttribute('href', /^\/v1\/contract\/web\/|^https:/);
  await expect(f.locator('#sdk-under-test mark').first()).toBeVisible();
  await expect(f.locator('#sdk-under-test .status')).toContainText('results');
});

test('types keeps only results of those types', async ({ page }) => {
  const f = await element(page, 'freenet', 'freebird river');
  const kinds = await f.locator('#sdk-under-test').evaluate((el) => new Promise((resolve) => {
    el.addEventListener('clover-search-results', (e) => resolve(e.detail), { once: true });
    el.run('freenet');
  }));
  expect(kinds.query).toBe('freenet type:freebird type:river');
  expect(kinds.hits.length).toBeGreaterThan(0);
  for (const hit of kinds.hits) {
    expect(hit.kind).not.toBe('page'); // no website pages
    // where the post lives, not the app site its link opens
    expect(hit.contractKind).toMatch(/^(freebird|river)-/);
    expect(hit.link).not.toContain(hit.contract);
  }
});

/** A <clover-search> with results for `query` (only `types`, if given), in the UI's sandboxed page. */
async function element(page, query, types) {
  const f = await frame(page);
  await f.locator('body').evaluate(async (body, [src, q, types]) => {
    await import(src);
    const el = document.createElement('clover-search');
    el.id = 'sdk-under-test';
    if (types) el.setAttribute('types', types);
    el.setAttribute('query', q);
    body.prepend(el);
  }, [`${SDK_PATH}search.js`, query, types]);
  await expect(f.locator('#sdk-under-test a.title').first()).toBeVisible();
  return f;
}

test('onSearchSelect takes over a click on a result', async ({ page }) => {
  const f = await element(page, 'freenet');
  await f.locator('#sdk-under-test').evaluate((el) => {
    el.onSearchSelect = (hit, event) => { window.__picked = { title: hit.title, link: hit.link, type: event.type }; };
  });
  const pages = page.context().pages().length;
  await f.locator('#sdk-under-test a.title').first().click();
  const picked = await f.locator('body').evaluate(() => window.__picked);
  expect(picked.type).toBe('click');
  expect(picked.title.length).toBeGreaterThan(0);
  expect(picked.link.length).toBeGreaterThan(0);
  await page.waitForTimeout(500);
  expect(page.context().pages().length).toBe(pages); // the link did not open
});

test('a cancelled clover-search-select keeps the link from opening', async ({ page }) => {
  const f = await element(page, 'freenet');
  await f.locator('#sdk-under-test').evaluate((el) => {
    el.addEventListener('clover-search-select', (e) => { window.__selected = e.detail.hit.title; e.preventDefault(); });
  });
  const pages = page.context().pages().length;
  await f.locator('#sdk-under-test a.title').first().click();
  expect(await f.locator('body').evaluate(() => window.__selected)).toBeTruthy();
  await page.waitForTimeout(500);
  expect(page.context().pages().length).toBe(pages);
});

test('sdk.html documents the SDK with a working demo', async ({ page }) => {
  await page.goto(new URL(`${SDK_PATH}sdk.html`, UI_URL).href);
  const f = page.frameLocator('iframe').first();
  await expect(f.getByRole('heading', { level: 1 })).toHaveText('Embed clover-search on your Freenet site');
  await expect(f.locator('pre').first()).toContainText(`${SDK_PATH}search.js`);
  await expect(f.locator('#demo a.title').first()).toBeVisible();
  await expect(f.getByText('onSearchSelect').first()).toBeVisible();
});
