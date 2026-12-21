#!/usr/bin/env node
// Retakes every docs screenshot of the admin and the operator console.
// Usage: node scripts/docs-screenshots.mjs [--out DIR] [--only name,name] [--no-build]
// Boots the `docs_screens` example (SQLite, seeded), signs in, writes PNGs to DIR.
import { spawn, execFileSync } from 'node:child_process';
import { randomBytes } from 'node:crypto';
import { createRequire } from 'node:module';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const root = path.resolve(path.dirname(fileURLToPath(import.meta.url)), '..');
const args = process.argv.slice(2);
const opt = (k, d) => (args.includes(k) ? args[args.indexOf(k) + 1] : d);
const out = path.resolve(opt('--out', path.join(root, 'target/docs-screens')));
const only = opt('--only', '') ? opt('--only', '').split(',') : null;
const W = 1680; // the docs images are 1680 px wide
const USER = 'admin', PASS = randomBytes(12).toString('hex');
const ADMIN = 'http://127.0.0.1:18081', CONSOLE = 'http://127.0.0.1:18082';

// Playwright lives in a cache dir, not in the repo.
const cache = path.join(os.homedir(), '.cache/rustango-docs-screens');
fs.mkdirSync(cache, { recursive: true });
if (!fs.existsSync(path.join(cache, 'node_modules/playwright'))) {
  execFileSync('npm', ['install', '--prefix', cache, 'playwright'], { stdio: 'inherit' });
}
execFileSync('npx', ['--prefix', cache, 'playwright', 'install', 'chromium'], { stdio: 'inherit', cwd: cache });
const { chromium } = createRequire(path.join(cache, 'x.js'))('playwright');

const cargo = ['cargo', 'build', '-j', '2', '--example', 'docs_screens', '--features', 'sqlite,tenancy'];
const env = { ...process.env, PATH: `${os.homedir()}/.cargo/bin:${process.env.PATH}` };
if (!args.includes('--no-build')) {
  execFileSync(cargo[0], cargo.slice(1), { cwd: root, stdio: 'inherit', env });
}
const targetDir = process.env.CARGO_TARGET_DIR || path.join(root, 'target');
const bin = path.join(targetDir, 'debug/examples/docs_screens');

const work = fs.mkdtempSync(path.join(os.tmpdir(), 'docs-screens-'));
const children = [];
function boot(mode, bind) {
  const dir = path.join(work, mode);
  const child = spawn(bin, [mode], { env: { ...env, DOCS_SCREENS_DIR: dir, DOCS_SCREENS_PASSWORD: PASS, RUSTANGO_BIND: bind }, stdio: 'inherit' });
  children.push(child);
  return child;
}
async function ready(url) {
  for (let i = 0; i < 120; i++) {
    try { await fetch(url); return; } catch { await new Promise((r) => setTimeout(r, 500)); }
  }
  throw new Error(`${url} did not come up`);
}
function stopAll() {
  for (const c of children) if (!c.killed) c.kill('SIGTERM');
  fs.rmSync(work, { recursive: true, force: true });
}
process.on('SIGINT', () => { stopAll(); process.exit(1); });

fs.mkdirSync(out, { recursive: true });
const want = (n) => !only || only.includes(n);

async function shot(page, name, { full = true, height } = {}) {
  if (!want(name)) return;
  await page.waitForLoadState('networkidle');
  const file = path.join(out, `${name}.png`);
  // The viewport is sized to the wanted image, so a viewport shot keeps sticky bars in place.
  await page.screenshot({ path: file, fullPage: !height && full });
  console.log('wrote', file);
}

async function login(page, url) {
  await page.goto(url);
  await page.fill('input[name=username]', USER);
  await page.fill('input[name=password]', PASS);
  await Promise.all([page.waitForLoadState('load'), page.click('button[type=submit], input[type=submit]')]);
}

// Scrolls whatever scrolls (page or an inner pane) so `selector` sits just below the sticky top bar.
async function scrollUnderTopBar(page, selector) {
  await page.evaluate((sel) => {
    const el = [...document.querySelectorAll(sel)].find((e) => /\bPost\b/.test(e.querySelector('h3 code')?.textContent ?? '')) ?? document.querySelector(sel);
    const delta = el.getBoundingClientRect().top - 70;
    let n = el.parentElement;
    while (n && n.scrollHeight <= n.clientHeight) n = n.parentElement;
    (n && n !== document.documentElement ? n : window).scrollBy(0, delta);
  }, selector);
  await page.waitForTimeout(300);
}

async function adminShots(browser) {
  const ctx = await browser.newContext({ viewport: { width: W, height: 760 } });
  const page = await ctx.newPage();
  await login(page, `${ADMIN}/admin/login`);
  const go = async (p, h) => { await page.setViewportSize({ width: W, height: h }); await page.goto(`${ADMIN}${p}`); };
  await go('/admin/posts', 760);                     await shot(page, 'admin', { height: 760 });
  await go('/admin', 1050);                          await shot(page, 'admin-home', { height: 1050 });
  await go('/admin/posts/1', 841);                   await shot(page, 'admin-detail', { height: 841 });
  await go('/admin/posts/1/edit', 860);              await shot(page, 'admin-fieldsets', { height: 600 });
  await go('/admin/posts?status=published', 680);    await shot(page, 'admin-list-filtered', { height: 680 });
  await go('/admin/__audit', 680);                     await shot(page, 'admin-audit', { height: 680 });
  await go('/admin/__docs', 850);
  await scrollUnderTopBar(page, 'section.docs-app:has(h3 code)');
  await shot(page, 'admin-model-reference', { height: 850 });
  // The cookbook chapter shows the same pages at a narrower width.
  await page.setViewportSize({ width: 1265, height: 1005 });
  await page.goto(`${ADMIN}/admin`);                 await shotCookbook(page, 'ch08-admin-dashboard');
  await page.setViewportSize({ width: 1280, height: 900 });
  await page.goto(`${ADMIN}/admin/posts/6`);         await shotCookbook(page, 'ch08-post-edit');
  await page.setViewportSize({ width: 1265, height: 975 });
  await page.goto(`${ADMIN}/admin/posts`);           await shotCookbook(page, 'ch08-post-list');
  await ctx.close();
}

async function shotCookbook(page, name) {
  if (!want(name)) return;
  await page.waitForLoadState('networkidle');
  const file = path.join(out, `${name}.png`);
  await page.screenshot({ path: file });
  console.log('wrote', file);
}

async function consoleShots(browser) {
  const ctx = await browser.newContext({ viewport: { width: W, height: 620 } });
  const page = await ctx.newPage();
  await login(page, `${CONSOLE}/login`);
  const go = async (p, h) => { await page.setViewportSize({ width: W, height: h }); await page.goto(`${CONSOLE}${p}`); };
  // Real console actions, so the audit log has rows to show.
  await go('/orgs/globex/hosts', 645);
  await page.fill('input[name=hostname]:not([type=hidden])', 'portal.globex.example');
  await Promise.all([page.waitForLoadState('load'), page.click('button:has-text("Add hostname")')]);
  await go('/orgs/initech/hosts', 645);
  await page.fill('input[name=hostname]:not([type=hidden])', 'intranet.initech.example');
  await Promise.all([page.waitForLoadState('load'), page.click('button:has-text("Add hostname")')]);
  // Park the legacy host and serve it again: two audited toggles, same end state.
  for (const label of ['Serve', 'Park']) {
    await go('/orgs/acme/hosts', 720);
    await Promise.all([page.waitForLoadState('load'), page.locator('tr', { hasText: 'legacy.example.com' }).locator(`button:has-text("${label}")`).click()]);
  }
  await go('/orgs', 620);
  await Promise.all([page.waitForLoadState('load'), page.click('button:has-text("Pre-warm pools")')]);
  await go('/orgs/acme/edit', 620);
  await Promise.all([page.waitForLoadState('load'), page.click('form[action$="/orgs/acme/edit"] button[type=submit]')]);
  await go('/orgs', 620);                            await shot(page, 'operator-console', { height: 620 });
  await go('/orgs/acme/hosts', 720);
  await shot(page, 'operator-console-hosts', { height: 720 });
  await go('/operators', 620);                       await shot(page, 'operator-console-operators', { height: 620 });
  await go('/orgs/provision', 620);                       await shot(page, 'operator-console-runs', { height: 620 });
  await go('/audit', 800);                           await shot(page, 'operator-console-audit', { height: 800 });
  await ctx.close();
}

let browser;
try {
  boot('admin', ADMIN.replace('http://', ''));
  boot('console', CONSOLE.replace('http://', ''));
  await Promise.all([ready(`${ADMIN}/admin/login`), ready(`${CONSOLE}/login`)]);
  browser = await chromium.launch();
  await adminShots(browser);
  await consoleShots(browser);
} finally {
  await browser?.close();
  stopAll();
}
