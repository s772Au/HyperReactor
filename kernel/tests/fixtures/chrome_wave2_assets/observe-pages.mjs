// Independent Playwright observer of the synthetic fixture pages. It does not
// use HRt, the browser adapter or any model; it only opens local file pages.
import { chromium } from 'playwright-core';
import fs from 'node:fs';
import path from 'node:path';
import { pathToFileURL } from 'node:url';
const outDir = path.resolve(process.argv[2] || '.');
fs.mkdirSync(outDir, { recursive: true });
const here = path.dirname(new URL(import.meta.url).pathname.replace(/^\/([A-Za-z]:)/, '$1'));
const url = (name) => pathToFileURL(path.join(here, name)).href;
const observations = { started_ms: Date.now(), node: process.version, pages: [] };
const browser = await chromium.launch({ channel: 'chrome', headless: true });
const errors = []; const consoleLogs = [];
async function open(name) {
  const context = await browser.newContext({ viewport: { width: 1280, height: 720 }, deviceScaleFactor: 1 });
  const page = await context.newPage();
  page.on('pageerror', (e) => errors.push(name + ': ' + String(e)));
  page.on('console', (m) => consoleLogs.push(name + ' console ' + m.type() + ': ' + m.text()));
  return { context, page };
}
async function snap(page, name) {
  const file = path.join(outDir, name);
  await page.screenshot({ path: file, type: 'png' });
  const state = await page.evaluate(() => ({ url: location.href, title: document.title, state: window.__wave2 ?? null, bodyBg: getComputedStyle(document.body).backgroundColor, targetBg: document.getElementById('target') ? getComputedStyle(document.getElementById('target')).backgroundColor : null, roiBg: document.getElementById('roi') ? getComputedStyle(document.getElementById('roi')).backgroundColor : null, status: document.getElementById('status')?.innerText ?? document.getElementById('state')?.innerText ?? null }));
  return { file: path.basename(file), wall_ms: Date.now(), ...state };
}
try {
  { const { context, page } = await open('change'); await page.goto(url('wave2-change.html')); await page.waitForTimeout(800); const static0 = await snap(page, 'change-static.png'); await page.waitForTimeout(4300); const autoRed = await snap(page, 'change-auto-red.png'); await page.click('#target'); await page.waitForTimeout(250); const clicked = await snap(page, 'change-clicked-green.png'); observations.pages.push({ fixture: 'change', static: static0, autoRed, clicked }); await context.close(); }
  { const { context, page } = await open('vision'); await page.goto(url('wave2-vision-a.html')); await page.waitForTimeout(300); const a = await snap(page, 'vision-A.png'); await page.click('#next'); await page.waitForLoadState('load'); await page.waitForTimeout(300); const b = await snap(page, 'vision-B.png'); observations.pages.push({ fixture: 'vision', a, b }); await context.close(); }
  { const { context, page } = await open('estop'); await page.goto(url('wave2-estop.html')); await page.waitForTimeout(300); const released0 = await snap(page, 'estop-released-initial.png'); await page.keyboard.down('a'); await page.waitForTimeout(250); const held = await snap(page, 'estop-held.png'); await page.keyboard.up('a'); await page.waitForTimeout(250); const released1 = await snap(page, 'estop-released.png'); observations.pages.push({ fixture: 'estop', released0, held, released1 }); await context.close(); }
  { const { context, page } = await open('counters'); await page.goto(url('wave2-counters.html')); await page.waitForTimeout(300); const initial = await snap(page, 'counters-initial.png'); await page.click('#btn1'); await page.waitForTimeout(200); const one = await snap(page, 'counters-one.png'); await page.click('#btn2'); await page.waitForTimeout(200); const two = await snap(page, 'counters-two.png'); observations.pages.push({ fixture: 'counters', initial, one, two }); await context.close(); }
  observations.finished_ms = Date.now(); observations.ok = errors.length === 0; observations.errors = errors; observations.console = consoleLogs;
  fs.writeFileSync(path.join(outDir, 'observations.json'), JSON.stringify(observations, null, 2));
  console.log(JSON.stringify({ ok: observations.ok, errors: observations.errors, pages: observations.pages.map(p => ({ fixture: p.fixture, snapshots: Object.keys(p).filter(k => k !== 'fixture').map(k => ({ label: k, title: p[k].title, state: p[k].state, status: p[k].status, targetBg: p[k].targetBg, roiBg: p[k].roiBg })) })) }, null, 2));
  process.exitCode = observations.ok ? 0 : 1;
} catch (error) { observations.ok = false; observations.errors.push(String(error)); fs.writeFileSync(path.join(outDir, 'observations.json'), JSON.stringify(observations, null, 2)); console.error(error); process.exitCode = 1; } finally { await browser.close(); }