// Independent Playwright observer for the pure-canvas P07 fixture. It does not use
// HRt, the browser adapter, the tee or any model; it only opens the local file.
import { chromium } from 'playwright-core';
import fs from 'node:fs';
import path from 'node:path';
import crypto from 'node:crypto';
import { pathToFileURL, fileURLToPath } from 'node:url';

const outDir = path.resolve(process.argv[2] || '.');
fs.mkdirSync(outDir, { recursive: true });
const here = path.dirname(fileURLToPath(import.meta.url));
const pageUrl = pathToFileURL(path.join(here, 'wave2-pixel-only.html')).href;
const browser = await chromium.launch({ channel: 'chrome', headless: true });
const context = await browser.newContext({ viewport: { width: 1280, height: 720 }, deviceScaleFactor: 1 });
const page = await context.newPage();
const errors = [];
const consoleLogs = [];
page.on('pageerror', (error) => errors.push(String(error)));
page.on('console', (message) => consoleLogs.push(message.type() + ': ' + message.text()));
const observations = { started_ms: Date.now(), node: process.version, fixture: 'wave2-pixel-only.html', screenshots: {}, states: [] };
const sha = (text) => crypto.createHash('sha256').update(text).digest('hex');
async function snapshot(label) {
  const file = path.join(outDir, label + '.png');
  await page.screenshot({ path: file, type: 'png' });
  const state = await page.evaluate(() => {
    const canvas = document.getElementById('target');
    const center = Array.from(canvas.getContext('2d').getImageData(160, 90, 1, 1).data);
    const fixture = window.__wave2PixelOnly;
    return {
      title: document.title, url: location.href, phase: fixture.phase, clicks: fixture.clicks,
      paintOps: fixture.paintOps, fixtureDomMutations: fixture.domMutations,
      fixtureTitleAtStart: fixture.titleAtStart,
      observerDomMutations: window.__pixelObserver ? window.__pixelObserver.records.length : null,
      independentDomMutationSample: window.__pixelObserver ? window.__pixelObserver.sample || [] : null,
      bodyText: document.body.innerText, bodyInnerHtmlSha256: null,
      centerRgba: center, canvasCss: [canvas.clientWidth, canvas.clientHeight], canvasBuffer: [canvas.width, canvas.height],
    };
  });
  state.bodyInnerHtmlSha256 = sha(await page.evaluate(() => document.body.innerHTML));
  observations.screenshots[label] = path.basename(file);
  observations.states.push({ label, wall_ms: Date.now(), ...state });
  return state;
}
try {
  await page.goto(pageUrl, { waitUntil: 'load' });
  await page.evaluate(() => {
    window.__pixelObserver = { titleAtStart: document.title, records: [] };
    new MutationObserver((records) => {
      for (const record of records) {
        window.__pixelObserver.records.push({ type: record.type, attributeName: record.attributeName || null });
      }
    }).observe(document, { subtree: true, childList: true, attributes: true, characterData: true });
  });
  await page.waitForTimeout(300);
  const blue = await snapshot('blue-initial');
  await page.waitForFunction(() => window.__wave2PixelOnly && window.__wave2PixelOnly.phase === 'auto-red', null, { timeout: 12000 });
  await page.waitForTimeout(250);
  const red = await snapshot('red-auto');
  await page.mouse.click(160, 92);
  await page.waitForTimeout(350);
  const green = await snapshot('green-after-click');
  observations.console = consoleLogs;
  observations.errors = errors;
  const sameTitle = blue.title === red.title && red.title === green.title && blue.title === green.title;
  const sameText = blue.bodyText === red.bodyText && red.bodyText === green.bodyText;
  const sameHtml = blue.bodyInnerHtmlSha256 === red.bodyInnerHtmlSha256 && red.bodyInnerHtmlSha256 === green.bodyInnerHtmlSha256;
  const noMutations = blue.fixtureDomMutations === 0 && red.fixtureDomMutations === 0 && green.fixtureDomMutations === 0 && blue.observerDomMutations === 0 && red.observerDomMutations === 0 && green.observerDomMutations === 0;
  const changedPixels = blue.centerRgba[0] < 80 && red.centerRgba[0] > 180 && red.centerRgba[1] < 90 && green.centerRgba[1] > 130 && green.centerRgba[0] < 80;
  const clickApplied = green.phase === 'clicked-green' && green.clicks === 1 && green.fixtureDomMutations === 0;
  observations.summary = { sameTitle, sameText, sameHtml, noMutations, changedPixels, clickApplied, errors_count: errors.length, ended_ms: Date.now() };
  observations.ok = errors.length === 0 && sameTitle && sameText && sameHtml && noMutations && changedPixels && clickApplied;
  fs.writeFileSync(path.join(outDir, 'observations.json'), JSON.stringify(observations, null, 2));
  console.log(JSON.stringify({ ok: observations.ok, summary: observations.summary, states: observations.states.map((s) => ({ label: s.label, title: s.title, phase: s.phase, clicks: s.clicks, fixtureDomMutations: s.fixtureDomMutations, observerDomMutations: s.observerDomMutations, centerRgba: s.centerRgba })), console: consoleLogs }));
} finally {
  await context.close();
  await browser.close();
}
if (!observations.ok) process.exit(1);
