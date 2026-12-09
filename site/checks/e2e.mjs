// SPDX-License-Identifier: AGPL-3.0-or-later
// Browser checks: worker round trip, match/permalink, contribute upload with HAR, page screenshots.

import { copyFile, cp, link, mkdir, readFile, stat, writeFile } from 'node:fs/promises';
import { execFileSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { zstdDecompressSync } from 'node:zlib';

const REPO_ROOT = fileURLToPath(new URL('../..', import.meta.url));

const USAGE = `usage: node site/checks/e2e.mjs [options]

  --browser chromium|firefox|webkit
                               engine to drive (default chromium); Firefox and
                               WebKit use Playwright's context credentials, so a
                               WebKit run on a machine without a GPU also needs
                               __EGL_VENDOR_LIBRARY_FILENAMES for Mesa's
                               libEGL_mesa, EGL_PLATFORM=surfaceless and
                               MESA_LOADER_DRIVER_OVERRIDE=swrast
  --flow all|match|contribute|required-fields|dr-priority|all-bw|durable-resume|batch-rejection|backpressure|large-intake|stream-prep|pages|flatness|propose|developers|compare|account|lazy
  --origin URL                 stub server origin (default http://localhost:8099)
  --out DIR                    artifact directory (default /tmp/looklab-e2e)
  --state DIR                  stub server state, must match --state (default /tmp/looklab-stub-state)
  --raw FILE --jpeg FILE       the contribution files
  --extra FILE                 one more file in the drop (repeatable)
  --body ID --firmware V --sim KEY
  --controls "key=step,..."    control steps, comma separated
  --bw-all 1                   drop only the eight monochrome X-S10 renders
  --fail-draft-blobs 1         make IndexedDB Blob writes throw, to check the
                               draft-unavailable note and that the flow continues
  --expire-send 1              expire the paused send in the owned stub DB
                               before the durable-resume flow continues
  --workers N                  worker count for the contribute run
  --verifier FILE              native looklab binary for contribution HAR checks
  --verify-module FILE         served prep module for HAR checks
  --count N                    files for the flatness run (default 100)
  --expected FILE              canonical permalink to compare against
  --permalink BASE64URL        pinned match result for the pages flow
  --wanted FILE                bounties.json payload for the pages flow

needs the fixed-generation launcher and Playwright from nix:

  site/scripts/dev.sh --once

after it serves a generation, keep it running and use another terminal:

  nix develop -c env CARGO_TARGET_DIR="$PWD/target-ui" CARGO_PROFILE_DEV_DEBUG=0 \\
    cargo build --locked --manifest-path target-ui/source/Cargo.toml -p looklab-cli
  nix develop -c env \\
    PLAYWRIGHT_MODULE=$(nix eval --raw nixpkgs#playwright-driver)/index.mjs \\
    PLAYWRIGHT_BROWSERS_PATH=$(nix eval --raw nixpkgs#playwright-driver.browsers) \\
    node site/checks/e2e.mjs --browser chromium --flow all --origin http://localhost:8081 \\
      --out /tmp/looklab-e2e --state target-ui/stub-state`;

const options = {
  browser: 'chromium',
  flow: 'all',
  origin: 'http://localhost:8099',
  out: '/tmp/looklab-e2e',
  state: '/tmp/looklab-stub-state',
  raw: 'fixtures/cache/fujifilm-x-s10.raf',
  jpeg: 'fixtures/generated/fujifilm-x-s10.jpg',
  extra: [],
  body: 'fujifilm/x-s10',
  firmware: '1.00',
  sim: 'provia',
  controls: '',
  workers: 1,
  verifier: 'target-ui/debug/looklab',
  'verify-module': 'target-ui/dist/generated/wasm/looklab_prep_module.wasm',
  count: 100,
  expected: 'target-ui/dist/data/looks/synthetic-match/1.0.0/match.permalink',
  permalink: '',
  wanted: '',
  'fail-draft-blobs': false,
  'expire-send': false,
  'bw-all': false,
};

for (let index = 2; index < process.argv.length; index += 1) {
  const argument = process.argv[index];
  if (argument === '--help' || argument === '-h') {
    console.log(USAGE);
    process.exit(0);
  }
  const key = argument.replace(/^--/, '');
  if (!(key in options)) {
    throw new Error(`unknown option ${argument}\n\n${USAGE}`);
  }
  index += 1;
  const value = process.argv[index];
  options[key] = ['workers', 'count'].includes(key)
    ? Number(value)
    : ['fail-draft-blobs', 'expire-send', 'bw-all'].includes(key)
      ? value === '1' || value === 'true'
      : key === 'extra'
        ? [...options.extra, value]
        : value;
}

const playwrightModule = process.env.PLAYWRIGHT_MODULE;
const playwright = playwrightModule
  ? await import(pathToFileURL(playwrightModule).href)
  : await import('playwright-core');
const { chromium, firefox, webkit } = playwright.default ?? playwright;
const ENGINES = { chromium, firefox, webkit };
const engine = ENGINES[options.browser];
if (!engine) {
  throw new Error(`unknown browser ${options.browser}\n\n${USAGE}`);
}

const VIEWPORTS = {
  desktop: { width: 1280, height: 960 },
  mobile: { width: 375, height: 812 },
};

await mkdir(options.out, { recursive: true });

function check(condition, message) {
  if (!condition) {
    throw new Error(message);
  }
  console.log(`ok ${message}`);
}

const BW_MAKERNOTE_VARIANTS = [
  ['acros', 0x0500],
  ['acros-r', 0x0501],
  ['acros-ye', 0x0502],
  ['acros-g', 0x0503],
  ['monochrome', 0x0300],
  ['monochrome-r', 0x0301],
  ['monochrome-ye', 0x0302],
  ['monochrome-g', 0x0303],
];

/// Copies of the fixture JPEG with changed Fujifilm makernote settings.
async function renderWithTag(name, tag, value) {
  return renderWithTags(name, [[tag, value]]);
}

async function renderWithTags(name, tags, renamed = new Map()) {
  const path = `${options.out}/${name}.jpg`;
  const bytes = await readFile(options.jpeg);
  const remaining = new Map(tags);
  let index = 2;
  let tiffStart = -1;
  while (index + 4 <= bytes.length) {
    if (bytes[index] !== 0xff) break;
    const marker = bytes[index + 1];
    if (marker === 0xda || marker === 0xd9) break;
    const length = bytes.readUInt16BE(index + 2);
    if (marker === 0xe1 && bytes.toString('latin1', index + 4, index + 10) === 'Exif\0\0') {
      tiffStart = index + 10;
      break;
    }
    index += 2 + length;
  }
  if (tiffStart < 0) throw new Error('the fixture JPEG has no EXIF segment');
  const patched = Buffer.from(bytes);
  const little = patched.toString('latin1', tiffStart, tiffStart + 2) === 'II';
  const u16 = (at) => (little ? patched.readUInt16LE(at) : patched.readUInt16BE(at));
  const u32 = (at) => (little ? patched.readUInt32LE(at) : patched.readUInt32BE(at));
  const ifd0 = tiffStart + u32(tiffStart + 4);
  const count0 = u16(ifd0);
  let exifIfd = null;
  for (let entry = 0; entry < count0; entry += 1) {
    const at = ifd0 + 2 + entry * 12;
    if (u16(at) === 0x8769) exifIfd = tiffStart + u32(at + 8);
  }
  const ifd = exifIfd ?? ifd0;
  const count = u16(ifd);
  for (let entry = 0; entry < count; entry += 1) {
    const at = ifd + 2 + entry * 12;
    if (u16(at) !== 0x927c || u16(at + 2) !== 7) continue;
    const note = tiffStart + u32(at + 8);
    if (patched.toString('latin1', note, note + 8) !== 'FUJIFILM') {
      throw new Error('the MakerNote is not Fujifilm');
    }
    const startOf = patched.readUInt32LE(note + 8);
    const entries = patched.readUInt16LE(note + startOf);
    for (let field = 0; field < entries; field += 1) {
      const fieldAt = note + startOf + 2 + field * 12;
      const tag = patched.readUInt16LE(fieldAt);
      if (!remaining.has(tag)) continue;
      const value = remaining.get(tag);
      // Fujifilm MakerNote fields are little-endian independently of EXIF TIFF.
      patched.writeUInt16LE(value, fieldAt + 8);
      if (renamed.has(tag)) patched.writeUInt16LE(renamed.get(tag), fieldAt);
      remaining.delete(tag);
    }
    if (remaining.size) {
      throw new Error(`the Fujifilm makernote has no tags ${[...remaining.keys()].map(tag => tag.toString(16)).join(', ')}`);
    }
    await writeFile(path, patched);
    return path;
  }
  throw new Error('the EXIF has no MakerNote');
}

async function fillControl(field, value = '0') {
  const select = field.locator('select');
  if (await select.count()) {
    const choices = await select.locator('option').evaluateAll((options) =>
      options.filter((option) => option.value !== '').map((option) => option.value),
    );
    if (choices.length) await select.selectOption(choices[0]);
    return;
  }
  const checkbox = field.locator('input[type=checkbox]');
  if (await checkbox.count()) {
    await checkbox.check();
    return;
  }
  const input = field.locator('input');
  await input.fill(value);
  await input.blur();
}

/// A copy of the fixture JPEG whose EXIF `Software` tag names an editor.
async function renderWithSoftware(name, software) {
  const path = `${options.out}/${name}.jpg`;
  const bytes = await readFile(options.jpeg);
  let index = 2;
  let tiffStart = -1;
  while (index + 4 <= bytes.length) {
    if (bytes[index] !== 0xff) break;
    const marker = bytes[index + 1];
    if (marker === 0xda || marker === 0xd9) break;
    const length = bytes.readUInt16BE(index + 2);
    if (marker === 0xe1 && bytes.toString('latin1', index + 4, index + 10) === 'Exif\0\0') {
      tiffStart = index + 10;
      break;
    }
    index += 2 + length;
  }
  if (tiffStart < 0) throw new Error('the fixture JPEG has no EXIF segment');
  const patched = Buffer.from(bytes);
  const little = patched.toString('latin1', tiffStart, tiffStart + 2) === 'II';
  const u16 = (at) => (little ? patched.readUInt16LE(at) : patched.readUInt16BE(at));
  const u32 = (at) => (little ? patched.readUInt32LE(at) : patched.readUInt32BE(at));
  const ifd0 = tiffStart + u32(tiffStart + 4);
  const count = u16(ifd0);
  for (let entry = 0; entry < count; entry += 1) {
    const at = ifd0 + 2 + entry * 12;
    if (u16(at) !== 0x0131) continue;
    const length = u32(at + 4);
    const text = Buffer.from(`${software}\0`, 'latin1');
    if (text.length > length) throw new Error('the fixture Software tag is too short');
    const offset = tiffStart + u32(at + 8);
    patched.fill(0, offset, offset + length);
    text.copy(patched, offset);
    await writeFile(path, patched);
    return path;
  }
  throw new Error('the fixture JPEG has no Software tag');
}

// Hold the second metadata read; observe real pending intake without racing
// a fast machine's completed scan.
async function checkPendingIntake(page, count, label, select, capturePath) {
  await page.evaluate(() => {
    const original = Blob.prototype.arrayBuffer;
    let reads = 0;
    let unblock;
    const gate = new Promise(resolve => { unblock = resolve; });
    window.releaseIntakeRead = () => {
      Blob.prototype.arrayBuffer = original;
      unblock();
      delete window.releaseIntakeRead;
    };
    Blob.prototype.arrayBuffer = async function (...args) {
      if (this instanceof File && ++reads === 2) await gate;
      return original.apply(this, args);
    };
  });
  try {
    await select();
    await page.getByRole('status').filter({ hasText: `Reading photo metadata… 1 of ${count} files` }).waitFor({ timeout: 30_000 });
    check(await page.locator('.stepper .step-item').first().getAttribute('aria-current') === 'step', `${label}: Add photos remains current during metadata reading`);
    check(await page.getByRole('button', { name: 'Choose files', exact: true }).isDisabled(), `${label}: another selection is blocked during intake`);
    if (capturePath) await page.screenshot({ path: capturePath, fullPage: true });
  } finally {
    await page.evaluate(() => window.releaseIntakeRead());
  }
}

async function addVirtualAuthenticator(page) {
  if (options.browser !== 'chromium') {
    await page.context().credentials.install();
    return null;
  }
  const session = await page.context().newCDPSession(page);
  await session.send('WebAuthn.enable');
  await session.send('Emulation.setFocusEmulationEnabled', { enabled: true });
  const { authenticatorId } = await session.send('WebAuthn.addVirtualAuthenticator', {
    options: {
      protocol: 'ctap2',
      ctap2Version: 'ctap2_1',
      transport: 'internal',
      hasResidentKey: true,
      hasUserVerification: true,
      isUserVerified: true,
      automaticPresenceSimulation: true,
    },
  });
  await session.send('WebAuthn.setAutomaticPresenceSimulation', {
    authenticatorId,
    enabled: true,
  });
  return { cdp: session, authenticatorId };
}

async function open(viewport, harPath) {
  const browser = await engine.launch();
  const context = await browser.newContext({
    viewport,
    acceptDownloads: true,
    ...(harPath
      ? {
          recordHar: {
            path: harPath,
            content: 'embed',
            urlFilter: /\/api\/(nonce|passkey\/[^/?]+|session(?:\/[^/?]+)?|send-status\/[^/?]+\/[^/?]+|upload|manual-confirmations|withdraw|mod\/[^/?]+)/,
          },
        }
      : {}),
  });
  const page = await context.newPage();
  await page.addInitScript(() => {
    window.__looklabWebauthnGets = 0;
    const proto = CredentialsContainer.prototype;
    const get = proto.get;
    proto.get = function (...args) {
      window.__looklabWebauthnGets = (window.__looklabWebauthnGets ?? 0) + 1;
      return get.apply(this, args);
    };
  });
  if (options['fail-draft-blobs']) {
    await page.addInitScript(() => {
      const put = IDBObjectStore.prototype.put;
      IDBObjectStore.prototype.put = function (value, key) {
        if (value instanceof Blob) {
          throw new Error('draft blob write refused');
        }
        return put.call(this, value, key);
      };
    });
  }
  await page.bringToFront();
  // The dev loop reloads when its build stamp changes; an empty stamp keeps a concurrent UI edit from replacing the document.
  await page.route('**/dev-build-stamp.txt', route => route.fulfill({ status: 200, contentType: 'text/plain', body: '' }));
  const bodies = new Map();
  page.on('request', (request) => {
    if (!/\/api\//.test(request.url())) {
      return;
    }
    const data = request.postDataBuffer();
    if (data) {
      const key = `${request.method()} ${request.url()}`;
      const list = bodies.get(key) ?? [];
      list.push(data.toString('base64'));
      bodies.set(key, list);
    }
  });
  const problems = [];
  page.on('pageerror', (error) => problems.push(String(error)));
  page.on('console', (message) => {
    if (message.type() !== 'error') {
      return;
    }
    // A revoked or expired session restores as 404, which the page treats as
    // signed out; the browser still logs the failed resource.
    const resource = message.location().url;
    if (message.text().startsWith('Failed to load resource') && /\/api\/session(\?|$)/.test(resource)) {
      return;
    }
    problems.push(`${message.text()} (${message.location().url})`);
  });
  const authenticator = await addVirtualAuthenticator(page);
  return { browser, context, page, problems, bodies, authenticator };
}

async function close(session) {
  await session.context.close();
  await session.browser.close();
}

async function match(size) {
  const session = await open(VIEWPORTS[size]);
  const { page, problems } = session;
  try {
    if (options.browser === 'chromium') {
      const cdp = await session.context.newCDPSession(page);
      await cdp.send('Network.setCacheDisabled', { cacheDisabled: true });
      await session.context.grantPermissions(['clipboard-read', 'clipboard-write']);
    }
    await page.goto(`${options.origin}/match?camera=fujifilm/x-t5&look=sunlit-negative`);
    const recipe = page.getByRole('article').filter({ has: page.getByRole('heading', { name: 'Take this recipe shooting' }) });
    await recipe.or(page.getByRole('alert')).first().waitFor({ timeout: 120_000 });
    if (await page.getByRole('alert').count()) {
      throw new Error(`Recipe failed: ${await page.getByRole('alert').allTextContents()}`);
    }
    await recipe.waitFor({ timeout: 120_000 });
    await page.getByRole('heading', { name: 'Sunlit Negative on your Fujifilm X-T5', exact: true }).waitFor();
    await page.getByRole('slider', { name: 'Comparison divider' }).waitFor({ timeout: 120_000 });
    const prefill = new URL(page.url());
    check(prefill.searchParams.get('camera') === 'fujifilm/x-t5' && prefill.searchParams.get('look') === 'sunlit-negative', `${size}: camera and look stay prefilled from the URL`);
    check(await page.getByRole('heading', { name: 'Which look?', exact: true }).count() === 0, `${size}: a prefilled URL lands on the result`);
    check(await page.getByText('Left: target look', { exact: true }).count() === 1, `${size}: the result splits target from realization`);
    check(await page.getByText('Right: your camera at these settings', { exact: true }).count() === 1, `${size}: the realization side is labelled`);
    const closeness = recipe.locator('.closeness-label');
    check(await closeness.count() === 1, `${size}: the result carries a closeness label`);
    check(!(await recipe.locator('.closeness-details').isVisible()), `${size}: closeness numbers wait to be asked for`);
    await closeness.click();
    check(await recipe.locator('.closeness-details').isVisible(), `${size}: closeness numbers appear on demand`);
    const scoreDetails = await recipe.locator('.closeness-details').innerText();
    check(scoreDetails.includes('Overall match uncertainty has not been measured.'), `${size}: a match never presents the setting-adjustment component as an overall interval`);
    check(!scoreDetails.includes('90% band'), `${size}: the match score has no invented endpoints`);
    const settings = await recipe.locator('dl').innerText();
    const share = page.getByRole('link', { name: 'Share link', exact: true });
    const href = await share.getAttribute('href');
    const permalink = Buffer.from(href.split('/').pop(), 'base64url').toString('utf8');
    if (options.browser === 'chromium') {
      await page.getByRole('button', { name: 'Copy as text', exact: true }).focus();
      await page.keyboard.press('Enter');
      await page.getByRole('status').filter({ hasText: 'Settings copied' }).waitFor();
      const copied = await page.evaluate(() => navigator.clipboard.readText());
      check(copied.includes('Film simulation:'), `${size}: copied settings are readable`);
      check(copied.includes('Overall match uncertainty has not been measured.'), `${size}: copied scores preserve missing overall uncertainty`);
      check(copied.includes('Independently assessed:'), `${size}: copied scores separate independent assessment`);
      const exposure = copied.split('\n').find(line => line.startsWith('Exposure compensation:'));
      check(/^Exposure compensation: [+-](?:\d+|\d+\/3) EV$/.test(exposure ?? ''), `${size}: exposure compensation uses exact thirds: ${exposure}`);
    }
    for (const colorScheme of ['dark', 'light']) {
      await page.emulateMedia({ colorScheme });
      check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `${size}: match fits viewport`);
      await page.screenshot({ path: `${options.out}/match-${size}-${colorScheme}.png`, fullPage: true });
    }
    await share.click();
    await recipe.or(page.getByRole('alert')).first().waitFor({ timeout: 120_000 });
    if (await page.getByRole('alert').count()) {
      throw new Error(`Pinned recipe failed: ${await page.getByRole('alert').allTextContents()}`);
    }
    await recipe.waitFor({ timeout: 600_000 });
    await page.getByRole('slider', { name: 'Comparison divider' }).waitFor({ timeout: 120_000 });
    check(await recipe.locator('dl').innerText() === settings, `${size}: permalink reloads the same settings`);
    check(await page.getByRole('link', { name: 'Share link', exact: true }).getAttribute('href') === href, `${size}: pinned result has the same permalink`);
    await page.getByText('Check with your shots', { exact: true }).click();
    await page.locator('.match-verification input[type=file]').setInputFiles({ name: 'invalid.jpg', mimeType: 'image/jpeg', buffer: Buffer.from('not a JPEG') });
    await page.getByRole('alert').filter({ hasText: 'Choose JPEGs' }).waitFor();
    const jpeg = await readFile(options.jpeg);
    await page.locator('.match-verification .drop-zone').evaluate((zone, encoded) => {
      const transfer = new DataTransfer();
      transfer.items.add(new File([Uint8Array.from(atob(encoded), character => character.charCodeAt(0))], 'shot.jpg', { type: 'image/jpeg' }));
      zone.dispatchEvent(new DragEvent('drop', { dataTransfer: transfer, bubbles: true, cancelable: true }));
    }, jpeg.toString('base64'));
    await page.getByRole('alert').filter({ hasText: 'Add the original RAW files' }).waitFor({ timeout: 120_000 });
    await page.screenshot({ path: `${options.out}/match-verification-${size}.png`, fullPage: true });
    await page.goto(`${options.origin}/match`);
    const cameras = page.getByRole('combobox', { name: 'Your camera', exact: true });
    await cameras.waitFor();
    await cameras.focus();
    await page.keyboard.press('Home');
    await page.keyboard.press('ArrowDown');
    await page.keyboard.press('Enter');
    const firstNext = page.getByRole('button', { name: 'Next', exact: true });
    const cameraPicker = await cameras.boundingBox();
    check((await firstNext.boundingBox()).y > cameraPicker.y + cameraPicker.height, `${size}: wizard navigation follows camera controls`);
    for (let attempt = 0; attempt < 300; attempt += 1) {
      if (await firstNext.isEnabled()) break;
      await page.waitForTimeout(100);
    }
    check(await firstNext.isEnabled(), `${size}: wizard enables Next once the camera settings load`);
    await page.getByRole('button', { name: 'Next', exact: true }).focus();
    await page.keyboard.press('Enter');
    await page.getByRole('heading', { name: 'Which look?', exact: true }).waitFor();
    await page.getByRole('button', { name: 'Next', exact: true }).focus();
    await page.keyboard.press('Enter');
    await page.getByRole('heading', { name: 'How will you apply it?', exact: true }).waitFor();
    await page.screenshot({ path: `${options.out}/match-wizard-${size}.png`, fullPage: true });
    await page.getByRole('button', { name: 'Get my settings', exact: true }).focus();
    await page.keyboard.press('Enter');
    check(!(await page.getByRole('button', { name: 'Back', exact: true }).isEnabled()), `${size}: choices stay locked while computing a match`);
    await recipe.waitFor({ timeout: 600_000 });
    check(problems.length === 0, `${options.browser} ${size}: no page errors during match: ${problems.join('; ')}`);
    await page.getByRole('button', { name: 'Change choices', exact: true }).click();
    await page.getByRole('button', { name: 'Back', exact: true }).click();
    await page.getByRole('button', { name: 'Back', exact: true }).click();
    let cameraRequestReady;
    const cameraRequest = new Promise(resolve => { cameraRequestReady = resolve; });
    await page.route('**/data/bodies/fujifilm/x-m1.json', route => cameraRequestReady(route));
    const changeCamera = async model => {
      await cameras.fill(model);
      await page.keyboard.press('ArrowDown');
      await page.keyboard.press('Enter');
    };
    await changeCamera('X-M1');
    const pendingCamera = await cameraRequest;
    check(!(await page.getByRole('button', { name: 'Next', exact: true }).isEnabled()), `${size}: camera changes wait for the new settings`);
    await pendingCamera.fulfill({ status: 503, body: 'Unavailable for this browser check' });
    await page.getByRole('alert').filter({ hasText: 'Your camera settings could not load.' }).waitFor();
    check(!(await page.getByRole('button', { name: 'Next', exact: true }).isEnabled()), `${size}: camera load failure cannot submit old settings`);
    await page.screenshot({ path: `${options.out}/match-camera-error-${size}.png`, fullPage: true });
    await page.unroute('**/data/bodies/fujifilm/x-m1.json');
    await page.route(/\/scenes\/photo-.*-thumb\.png$/, route => route.fulfill({ status: 503, body: 'Unavailable for this browser check' }));
    await page.goto(`${options.origin}/match`);
    await cameras.waitFor();
    await changeCamera('X-T5');
    await page.getByRole('button', { name: 'Next', exact: true }).click();
    await page.getByRole('status').filter({ hasText: 'Look thumbnails could not load.' }).waitFor();
    await page.getByRole('button', { name: 'Choose a look', exact: true }).click();
    await page.getByRole('dialog', { name: 'Choose a look', exact: true }).getByRole('button', { name: /Cold Steel/ }).click();
    await page.getByText('Cold Steel', { exact: true }).filter({ visible: true }).waitFor();
    check(await page.getByRole('button', { name: 'Choose a look', exact: true }).getAttribute('aria-expanded') === 'false', `${size}: looks stay selectable without thumbnails`);
    await page.screenshot({ path: `${options.out}/match-thumbnail-error-${size}.png`, fullPage: true });
    return permalink;
  } catch (error) {
    console.error(`Match page at failure: ${await page.locator('body').innerText()}`);
    console.error(`Match browser diagnostics: ${problems.join('; ')}`);
    await page.screenshot({ path: `${options.out}/match-failed-${size}.png`, fullPage: true });
    throw error;
  } finally {
    await close(session);
  }
}

async function contribute(size) {
  const allBw = options['bw-all'];
  const harPath = `${options.out}/session-${size}.har`;
  const session = await open(VIEWPORTS[size], harPath);
  const { page, problems } = session;
  if (session.authenticator) {
    await session.authenticator.cdp.send('Network.enable');
    await session.authenticator.cdp.send('Network.setCacheDisabled', { cacheDisabled: true });
  }
  const summary = { monochrome_authorized: true };
  const capture = async (name, fullPage = true) => {
    for (const colorScheme of ['light', 'dark']) {
      await page.emulateMedia({ colorScheme });
      await page.screenshot({ path: `${options.out}/${name}-${size}-${colorScheme}.png`, fullPage });
      check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth && [...document.querySelectorAll('dialog[open]')].every(dialog => dialog.scrollWidth <= dialog.clientWidth)), `${size} ${colorScheme}: ${name} fits viewport`);
    }
    await page.emulateMedia({ colorScheme: 'light' });
  };
  try {
    await page.goto(`${options.origin}/contribute`);
    await page.getByRole('heading', { name: 'Help build looks', exact: true }).waitFor();
    await capture('contribute-landing');
    const catalog = await (await page.request.get(`${options.origin}/data/index.json`)).json();
    const wantedLook = catalog.looks.find(look => look.visibility !== 'test_fixture');
    const wantedCamera = catalog.bodies.find(camera => camera.kind === 'camera');
    check(Boolean(wantedCamera), `${size}: wanted-shot fixture uses a published camera`);
    const wantedBounties = wantedLook ? [0.01, 0.1, 0.5, 0.9].map((reduction, index) => ({
      look: wantedLook.slug,
      look_version: 1,
      body: wantedCamera.id,
      region: `h${index}/e3`,
      expected_variance_reduction: reduction,
      reason: { kind: 'unverified_region', sigma: 0.2 },
      status: 'open',
    })) : [];
    await page.route('**/bounties.json', route => route.fulfill({ json: { bounties: wantedBounties } }));
    const guideNames = [
      'Share photos you already have',
      'Take a few wanted shots',
      'Re-render a few RAWs in camera',
      'Photograph a pattern on your phone',
      'Photograph a gradient',
      'Photograph a color chart',
    ];
    for (const [index, name] of guideNames.entries()) {
      const card = page.getByRole('button', { name, exact: true });
      await card.focus();
      await page.keyboard.press('Enter');
      const dialog = page.getByRole('dialog', { name, exact: true });
      await dialog.waitFor();
      check(await dialog.getByRole('list').first().getByRole('listitem').count() >= 3, `${size}: ${name} has numbered guidance`);
      if (index === 1) {
        if (wantedLook) {
          await dialog.getByRole('article').nth(2).waitFor();
          check(await dialog.getByRole('article').count() === 3, `${size}: wanted guide shows the top three requests`);
          check(await dialog.getByRole('article').first().textContent().then(text => text.includes(wantedLook.name) && text.includes(`${wantedCamera.make} ${wantedCamera.model}`)), `${size}: wanted guide shows published look and camera names`);
        } else {
          await dialog.getByRole('heading', { name: 'No wanted shots right now', exact: true }).waitFor();
          check(await dialog.getByRole('article').count() === 0, `${size}: a catalog without looks has no wanted-shot requests`);
        }
      }
      if (index === 3) {
        const { createHash } = await import('node:crypto');
        const fixtureSeed = createHash('sha256').update('looklab-fixture-pattern-v1').digest('hex');
        const link = dialog.getByRole('link', { name: 'Open the measurement pattern on your phone', exact: true });
        const address = await dialog.getByRole('textbox', { name: 'Pattern URL', exact: true }).inputValue();
        const expected = new URL(`pattern/${fixtureSeed}`, `${options.origin}/`).href;
        check(address === expected, `${size}: phone link uses the public fixture and deployment prefix`);
        check(await link.evaluate(anchor => anchor.href) === address, `${size}: phone link and selectable URL agree`);
        await writeFile(`${options.out}/pattern-${size}.url`, `${address}\n`);
        await dialog.getByRole('img', { name: 'Scan to open the measurement pattern', exact: true }).screenshot({ path: `${options.out}/pattern-qr-${size}.png` });
        const [pattern] = await Promise.all([page.waitForEvent('popup'), link.click()]);
        try {
          if (options.browser === 'chromium') {
            const cdp = await page.context().newCDPSession(pattern);
            await cdp.send('Network.setCacheDisabled', { cacheDisabled: true });
          }
          await pattern.reload();
          const canvas = pattern.getByRole('button', { name: 'Measurement pattern. Tap or press Enter for fullscreen.', exact: true });
          await canvas.waitFor();
          check(pattern.url() === address, `${size}: phone link opens its pattern in a new tab`);
          const rendered = () => pattern.locator('canvas').evaluate(canvas => canvas.width === innerWidth && canvas.height === innerHeight && canvas.getContext('2d').getImageData(0, 0, canvas.width, canvas.height).data.some((channel, index) => index % 4 !== 3 && channel !== 0));
          check(await rendered(), `${size}: phone pattern fills the viewport with rendered pixels`);
          check(!await pattern.locator('.site-header').isVisible() && !await pattern.locator('footer').isVisible(), `${size}: phone pattern has no site chrome`);
          for (const colorScheme of ['light', 'dark']) {
            await pattern.emulateMedia({ colorScheme });
            await pattern.screenshot({ path: `${options.out}/phone-pattern-${size}-${colorScheme}.png` });
          }
          if (await pattern.evaluate(() => document.fullscreenEnabled)) {
            await canvas.focus();
            await pattern.keyboard.press('Enter');
            await pattern.waitForFunction(() => document.fullscreenElement !== null);
            check(true, `${size}: pattern supports keyboard fullscreen`);
            await pattern.evaluate(() => document.exitFullscreen());
          }
          const other = new URL(address);
          other.pathname = other.pathname.replace(/[a-f0-9]{64}$/, 'ab'.repeat(32));
          await pattern.goto(other.href);
          await canvas.waitFor();
          check(await rendered(), `${size}: pattern route renders another 64-hex seed`);
        } finally {
          await pattern.close();
        }
      }
      await capture(`contribute-help-${index}`, false);
      await page.keyboard.press('Escape');
      await dialog.waitFor({ state: 'hidden' });
      check(await card.evaluate(button => button === document.activeElement), `${size}: ${name} returns keyboard focus`);
    }
    await page.getByRole('button', { name: guideNames[0], exact: true }).click();
    const [chooser] = await Promise.all([
      page.waitForEvent('filechooser'),
      page.getByRole('dialog', { name: guideNames[0], exact: true }).getByRole('button', { name: 'Choose photos', exact: true }).click(),
    ]);
    const bwRenders = allBw
      ? await Promise.all(BW_MAKERNOTE_VARIANTS.map(([name, value]) =>
          renderWithTag(`render-${name}`, 0x1003, value)))
      : [];
    const toneVariant = allBw ? null : await renderWithTag('render-provia-highlight', 0x1041, 0x0010);
    const acros = allBw ? null : await renderWithTag('render-acros', 0x1003, 0x0500);
    const acrosYellow = allBw ? null : await renderWithTag('render-acros-ye', 0x1003, 0x0502);
    const sepia = allBw ? null : await renderWithTag('render-sepia', 0x1003, 0x0310);
    const editorExport = allBw
      ? null
      : await renderWithSoftware('render-lightroom', 'Adobe Lightroom 13.2');
    const dropped = allBw
      ? [options.raw, ...bwRenders]
      : [
          options.raw,
          options.jpeg,
          toneVariant,
          acros,
          acrosYellow,
          sepia,
          editorExport,
          ...options.extra,
        ];
    summary.files = allBw
      ? [options.raw, ...bwRenders]
      : [
          options.raw,
          options.jpeg,
          toneVariant,
          acros,
          acrosYellow,
          sepia,
        ];
    await checkPendingIntake(page, dropped.length, size, () => chooser.setFiles(dropped));
    await page.getByRole('heading', { name: /^\d+ pairs? found$/ }).waitFor({ timeout: 120_000 });
    await capture('contribute-1-drop');
    const dropSummary = (await page.locator('.drop-summary').textContent()).trim();
    check(
      /^\d+ files? on this device, [\d.]+ (KB|MB|GB)\. Nothing uploaded yet\.$/.test(dropSummary),
      `${size}: the drop summary gives the file count, size and that nothing is uploaded (${JSON.stringify(dropSummary)})`,
    );
    const stepItems = page.locator('.stepper .step-item');
    check(await stepItems.count() === 6, `${size}: the stepper lists six steps`);
    check(await stepItems.first().getAttribute('data-state') === 'complete', `${size}: the drop step is marked complete`);
    check(await stepItems.nth(1).getAttribute('aria-current') === 'step', `${size}: the current step carries aria-current="step"`);
    check(await stepItems.nth(2).getAttribute('data-state') === 'upcoming', `${size}: later steps are marked upcoming`);
    const firstSummary = (await stepItems.first().locator('.step-summary').textContent()).trim();
    const pairCount = Number((await page.getByRole('heading', { name: /^\d+ pairs? found$/ }).textContent()).trim().split(' ')[0]);
    check(firstSummary.includes(`${pairCount} ${pairCount === 1 ? 'pair' : 'pairs'}`), `${size}: a completed step keeps its summary (${JSON.stringify(firstSummary)})`);
    const describedBy = await stepItems.first().locator('.step-link').getAttribute('aria-describedby');
    check(Boolean(describedBy) && await page.locator(`#${describedBy}`).count() === 1, `${size}: a completed step is described by its summary`);
    check(await stepItems.nth(2).locator('.step-summary').count() === 0, `${size}: an upcoming step has no summary`);
    if (options['fail-draft-blobs']) {
      await page.getByText("This browser couldn't keep all of your local draft").waitFor({ timeout: 30_000 });
    }
    const draftUnavailable = await page.getByText("This browser couldn't keep all of your local draft").count() > 0;
    if (options['fail-draft-blobs']) {
      check(draftUnavailable, `${size}: a failed draft save is reported without blocking`);
    }
    summary.draft_unavailable = draftUnavailable;

    if (!allBw) {
      const colourBatches = page.locator('.batch-choice').filter({
        has: page.locator('.batch-choice-title', { hasText: /^Batch \d+: \d+ photos?, Provia$/ }),
      });
      check(await colourBatches.count() === 2, `${size}: matching camera, firmware and sim with different settings form separate groups`);
      const highlightValues = [];
      for (const batch of await colourBatches.all()) {
        await batch.click();
        highlightValues.push(await page.getByRole('spinbutton', { name: /^highlight tone$/i }).inputValue());
      }
      // The input shows the menu value; the recorded step -2 is -1.0 at step 0.5.
      check(highlightValues.includes('0') && highlightValues.includes('-1'), `${size}: each group retains its own recorded highlight setting`);
    }
    await page.locator('.batch-choice').filter({
      has: page.locator('.batch-choice-title', { hasText: new RegExp(`^Batch \\d+: \\d+ photos?, ${allBw ? 'Acros' : 'Provia'}$`) }),
    }).first().click();
    await page.getByRole('textbox', { name: 'Camera', exact: true }).fill(options.body);
    await page.getByRole('textbox', { name: 'Firmware', exact: true }).fill(options.firmware);
    if (!allBw) {
      await page.getByRole('textbox', { name: 'Film simulation', exact: true }).fill(options.sim);
      await page.getByRole('checkbox', { name: 'Settings contribution' }).check();
      await page.getByLabel('Look these settings are trying to match', { exact: true }).fill('cold-steel');
      await page.getByLabel('Look these settings are trying to match', { exact: true }).fill('sunlit-negative');
      await page.getByRole('checkbox', { name: 'Settings contribution' }).uncheck();
    }
    await page.click('summary:has-text("Technical settings editor")');
    if (options.controls) {
      await page.getByLabel('Settings (key=step, one per line)', { exact: true }).fill(options.controls.split(',').join('\n'));
    }
    await page.click('summary:has-text("Processing options")');
    await page.selectOption('#workers', String(options.workers));
    const consent = page.locator('.monochrome-consent');
    await consent.waitFor();
    const consentBox = consent.getByRole('checkbox', {
      name: 'Contribute all B&W renders in this selection for monochrome model development',
    });
    check(!(await consentBox.isChecked()), `${size}: drop-level B&W consent starts unchecked`);
    const promise = await consent.innerText();
    check(
      promise.includes('180 days') && promise.includes('withdraw') && promise.includes('No published Look is promised'),
      `${size}: B&W consent states purpose, retention, withdrawal and no Look promise`,
    );
    const bwLabels = allBw
      ? ['Acros', 'Acros R', 'Acros Ye', 'Acros G', 'Monochrome', 'Monochrome R', 'Monochrome Ye', 'Monochrome G']
      : ['Acros', 'Acros Ye', 'Sepia'];
    const declarations = new Set();
    for (const label of bwLabels) {
      const batch = page.locator('.batch-choice').filter({
        has: page.locator('.batch-choice-title', {
          hasText: new RegExp(`^Batch \\d+: \\d+ photos?, ${label}$`),
        }),
      });
      await batch.waitFor();
      await batch.click();
      check(
        (await page.locator('.batch-editor').innerText()).includes('Normalized family:'),
        `${size}: ${label} shows the normalized family beside the native sim`,
      );
      if (!allBw && label === 'Acros Ye') {
        check(
          (await page.locator('.batch-editor').innerText()).includes('Normalized monochrome filter: Yellow'),
          `${size}: Acros Ye keeps its normalized filter`,
        );
      }
      const unmappedFields = page.locator('.unmapped-controls .menu-setting');
      for (let index = 0; index < await unmappedFields.count(); index += 1) {
        const field = unmappedFields.nth(index);
        const key = await field.locator('[data-key]').getAttribute('data-key');
        await fillControl(field);
        declarations.add(key);
      }
    }
    const progress = page.getByRole('navigation', { name: 'Progress' });
    if (!allBw) {
      await page.getByRole('button', { name: 'Process locally', exact: true }).click();
      await page.getByRole('heading', { name: /Review what/ }).waitFor({ timeout: 900_000 });
      const withoutConsent = await page.locator('.payload-summary').textContent();
      check(withoutConsent.includes('2 colour renders') && !withoutConsent.includes('B&W'), `${size}: preparation leaves out B&W without consent`);
      check(await page.locator('.step:not([hidden]) .excluded .excluded-files li').count() === 4, `${size}: the review lists the three B&W renders and the editor export left out`);
      const editorDetails = page.locator('.step:not([hidden]) .excluded-files', {
        has: page.locator('summary', { hasText: 'Exported from Adobe Lightroom.' }),
      });
      check(await editorDetails.count() === 1, `${size}: an editor export is left out with its app named`);
      check(await editorDetails.locator('li', { hasText: 'render-lightroom.jpg' }).count() === 1, `${size}: the editor export is named in the excluded list`);
      const customLook = editorDetails.locator('a', { hasText: 'Add it as a custom look' });
      check(
        (await customLook.getAttribute('href')).endsWith('/community/propose?kind=lut_look'),
        `${size}: the editor exclusion links to the custom-look proposal`,
      );
      await editorDetails.locator('summary').click();
      await capture('contribute-editor-excluded');
      await page.getByRole('button', { name: 'Continue to send', exact: true }).click();
      await progress.getByRole('button', { name: 'Check groups', exact: true }).click();
    }
    await consent.waitFor();
    check(!(await consentBox.isChecked()), `${size}: B&W consent stays unchecked until an explicit click`);
    await consentBox.check();
    check(await consentBox.isChecked(), `${size}: one click selects every B&W render in the drop`);
    await consentBox.uncheck();
    if (!allBw) {
      const editorAfterToggle = page.locator('.step:not([hidden]) details.excluded-files', {
        has: page.locator('summary', { hasText: 'Exported from Adobe Lightroom.' }),
      });
      await editorAfterToggle.first().waitFor({ timeout: 10_000 });
      check(
        await editorAfterToggle.count() === 1,
        `${size}: the editor export reason stays listed after clearing B&W consent`,
      );
    }
    await consentBox.check();
    await capture('contribute-consent-changed');
    check(await progress.getByRole('button', { name: 'Review', exact: true }).isDisabled(), `${size}: changed B&W selection requires fresh preparation before review`);
    check(await progress.getByRole('button', { name: 'Send', exact: true }).isDisabled(), `${size}: changed B&W selection cannot reuse the previous send step`);
    if (!draftUnavailable) {
      await page.getByRole('link', { name: 'looklab', exact: true }).click();
      await page.waitForURL((url) => url.pathname === '/');
      await page.goto(`${options.origin}/contribute`);
      await page.getByRole('heading', { name: /^\d+ pairs? found$/ }).waitFor({ timeout: 30_000 });
      check(await progress.getByRole('button', { name: 'Review', exact: true }).isDisabled(), `${size}: a restored changed selection still needs preparation`);
      await consent.waitFor();
      check(await consentBox.isChecked(), `${size}: B&W consent survives draft restoration`);
    }

    summary.declarations = [...declarations];
    await capture('contribute-2-confirm');

    const prepModule = '**/generated/wasm/looklab_prep_module.wasm';
    const slowPrep = async (route) => {
      await new Promise((resolve) => setTimeout(resolve, 3000));
      await route.continue();
    };
    await page.route(prepModule, slowPrep);
    const started = Date.now();
    await page.click('button:has-text("Process locally")');
    await page.getByText(/Processing photo \d+ of \d+/).waitFor({ timeout: 60_000 });
    await capture('contribute-processing');
    await page.waitForSelector('h2:has-text("Review what")', { timeout: 900_000 });
    await page.unroute(prepModule, slowPrep);
    summary.prep_millis = Date.now() - started;
    await capture('contribute-3-inspector');
    check((await page.locator('.payload-summary').textContent()).includes('No pixels, no location'), `${size}: upload summary explains privacy`);
    if (allBw) {
      check(await page.locator('details.excluded-files').count() === 0, `${size}: every selected render was prepared`);
    } else {
      check(await page.locator('.step:not([hidden]) details.excluded-files').count() === 1, `${size}: only the editor export remains in Files left out`);
      const editorDetails = page.locator('.step:not([hidden]) details.excluded-files', {
        has: page.locator('summary', { hasText: 'Exported from Adobe Lightroom.' }),
      });
      check(await editorDetails.count() === 1, `${size}: the editor export keeps its reason after preparation`);
      check(
        (await editorDetails.locator('a', { hasText: 'Add it as a custom look' }).count()) === 1,
        `${size}: the editor export keeps its custom-look link after preparation`,
      );
    }
    const withConsent = await page.locator('.payload-summary').textContent();
    if (allBw) {
      check(withConsent.includes('8 B&W renders') && !withConsent.includes('colour renders'), `${size}: the inspector counts eight B&W renders and no colour renders`);
    } else {
      check(withConsent.includes('2 colour renders and 3 B&W renders'), `${size}: the inspector counts colour and B&W renders separately`);
    }
    await page.locator('summary:has-text("See exactly")').focus();
    await page.keyboard.press('Enter');
    await capture('contribute-inspector-expanded');

    summary.timing = await page.evaluate(() => {
      const table = [...document.querySelectorAll('table.data-table')].find(
        (candidate) => candidate.querySelector('thead th')?.textContent === 'RAW',
      );
      return table
        ? [...table.querySelectorAll('tbody tr')].map((row) =>
            [...row.children].map((cell) => cell.textContent.trim()),
          )
        : [];
    });

    const [payloadDownload] = await Promise.all([
      page.waitForEvent('download'),
      page.click('button:has-text("Download payload")'),
    ]);
    await payloadDownload.saveAs(`${options.out}/payload-${size}.json`);
    const payload = JSON.parse(await readFile(`${options.out}/payload-${size}.json`, 'utf8'));
    const metadataKeys = payload.images.flatMap((image) => Object.keys(image.metadata ?? {}));
    check(!metadataKeys.some((key) => /seed|authorization|source|makernote_blob/i.test(key)), `${size}: the inspector adds no consent, seed or source data`);
    check(
      payload.images.every((image) => Object.keys(image).sort().join(',') === 'blob_bytes,metadata,removed,rerender_group'),
      `${size}: the inspector payload keeps its existing shape`,
    );
    if (!draftUnavailable) {
      const beforeResume = await page.locator('.payload-summary').textContent();
      await page.reload();
      await page.waitForSelector('h2:has-text("Review what")');
      check(await page.locator('.payload-summary').textContent() === beforeResume, `${size}: local draft resumes prepared samples`);
      if (!allBw) {
        await progress.getByRole('button', { name: 'Check groups', exact: true }).click();
        await page.locator('.batch-choice').filter({
          has: page.locator('.batch-choice-title', { hasText: /^Batch \d+: \d+ photos?, Provia$/ }),
        }).first().click();
        check(await page.getByLabel('Look these settings are trying to match', { exact: true }).inputValue() === 'sunlit-negative', `${size}: latest settings survive draft resume`);
        await progress.getByRole('button', { name: 'Review', exact: true }).click();
      }
    }

    await page.bringToFront();
    await page.click('button:has-text("Continue to send")');
    await capture('contribute-send');
    const [seedDownload] = await Promise.all([
      page.waitForEvent('download'),
      page.click('button:has-text("Export seed file")'),
    ]);
    summary.seeds = `${options.out}/seeds-${size}.json`;
    await seedDownload.saveAs(summary.seeds);
    await page.getByRole('button', { name: 'Sign in', exact: true }).first().click();
    const signInRequest = page.waitForRequest(
      (request) => request.method() === 'POST' && new URL(request.url()).pathname === '/api/session',
      { timeout: 60_000 },
    );
    await page.getByRole('button', { name: 'Create a profile', exact: true }).click();
    await page
      .getByRole('dialog', { name: 'Sign in to looklab' })
      .waitFor({ state: 'hidden', timeout: 60_000 });
    const signInBody = (await signInRequest).postDataJSON();
    await page.locator('.account-menu summary').waitFor({ timeout: 60_000 });
    const signInGets = await page.evaluate(() => window.__looklabWebauthnGets);
    check(signInGets === 1, `${size}: sign-in uses exactly one WebAuthn get (${signInGets})`);
    const signInCredential = session.authenticator
      ? (await session.authenticator.cdp.send('WebAuthn.getCredentials', {
          authenticatorId: session.authenticator.authenticatorId,
        })).credentials[0]
      : null;
    const signCountAfterSignIn = signInCredential?.signCount ?? null;
    if (session.authenticator) {
      check(signCountAfterSignIn !== null, `${size}: the virtual authenticator reports a sign counter`);
    }
    const credentialId = signInCredential
      ? Buffer.from(signInCredential.credentialId, 'base64').toString('base64url')
      : signInBody.credential_id ?? null;
    if (signInCredential) {
      check(credentialId === signInBody.credential_id, `${size}: the sign-in credential id matches the virtual authenticator`);
    }
    const uploads = [];
    const onUpload = (response) => {
      if (response.request().method() === 'POST' && new URL(response.url()).pathname === '/api/upload') {
        uploads.push(response);
      }
    };
    page.on('response', onUpload);
    await page.click('button:has-text("Send contribution")');
    await page.getByRole('heading', { name: 'Thanks, your samples are in', exact: true }).waitFor({ timeout: 300_000 });
    page.off('response', onUpload);
    const expectedBatches = allBw ? 8 : 5;
    check(uploads.length === expectedBatches, `${size}: all ${expectedBatches} batches were uploaded`);
    const uploadBodies = await Promise.all(uploads.map(async (response) => {
      check(response.status() === 201, `${size}: every batch was accepted`);
      return response.json();
    }));
    const contributionId = uploadBodies[0].contribution_id;
    check(Boolean(contributionId), `${size}: every batch returns a contribution id`);
    const gets = await page.evaluate(() => window.__looklabWebauthnGets);
    check(gets === 1, `${size}: the send adds no WebAuthn get after sign-in (${gets})`);
    await capture('contribute-4-upload');
    const done = page.locator('.contribution-done');
    const doneText = await done.textContent();
    check(!/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/i.test(doneText), `${size}: the Done view shows no contribution ids`);
    check(await done.getByRole('link', { name: 'Your contributions', exact: true }).isVisible(), `${size}: the Done view links to Your contributions`);
    check(await page.locator('.stepper-actions').count() === 0, `${size}: Back and Next are gone after the send`);
    check(await stepItems.nth(5).getAttribute('aria-current') === 'step', `${size}: Done is the current step`);
    check(await page.locator('.stepper .step-item[data-state=complete]').count() === 5, `${size}: five steps are marked complete`);
    check(await page.getByRole('navigation', { name: 'Progress' }).getByRole('button', { name: 'Send', exact: true }).isDisabled(), `${size}: completed batch cannot reopen Send`);
    check(problems.length === 0, `${options.browser} ${size}: no page errors during contribute`);

    const feed = page.waitForResponse(
      (response) =>
        response.request().method() === 'GET' &&
        new URL(response.url()).pathname === '/api/session/status',
      { timeout: 60_000 },
    );
    await page.getByRole('main').getByRole('link', { name: 'Your contributions', exact: true }).click();
    await page.waitForURL((url) => url.pathname.endsWith('/me'), { timeout: 60_000 });
    await page.getByRole('heading', { name: 'Your contributions', exact: true }).waitFor({ timeout: 60_000 });
    const feedResponse = await feed;
    check(feedResponse.ok(), `${size}: contribution feed loads`);
    const feedBody = await feedResponse.json();
    check(typeof feedBody.credential === 'string' && feedBody.credential.length > 0, `${size}: contribution feed names the signed-in credential`);
    check(Array.isArray(feedBody.activities), `${size}: contribution feed returns activities`);
    check(feedBody.activities.length === 1 && feedBody.activities[0].source === 'send', `${size}: one send reads as one submission`);
    const contributions = feedBody.activities.flatMap((activity) => activity.contributions);
    const persisted = uploadBodies.map((body) =>
      contributions.find((contribution) => contribution.id === body.contribution_id),
    );
    check(persisted.every(Boolean), `${size}: contribution feed lists every batch`);
    check(
      persisted.every((contribution) => Array.isArray(contribution.images) && contribution.images.length === 1),
      `${size}: each batch contributes its one render`,
    );
    const monochromeContributions = persisted.filter(
      (contribution) => contribution.render_class === 'monochrome',
    );
    const expectedMonochrome = allBw ? 8 : 3;
    check(monochromeContributions.length === expectedMonochrome, `${size}: the feed names ${expectedMonochrome} monochrome batches`);
    check(
      monochromeContributions.every((contribution) => typeof contribution.deferred_until === 'number'),
      `${size}: every monochrome batch carries its deferred deadline`,
    );
    if (size === 'desktop') {
      // The second send is a camera confirmation: its own nonce and send manifest,
      // signed by the session key, with no WebAuthn get.
      await page.goto(`${options.origin}/cameras/${options.body}`);
      await page.getByRole('heading', { name: 'Confirm these settings on your camera', exact: true }).waitFor({ timeout: 60_000 });
      const slug = options.body.replaceAll('/', '-');
      await page.fill(`#firmware-${slug}`, options.firmware);
      const answer = page.locator(`select[id^="confirm-${slug}-"]`).first();
      await answer.waitFor({ timeout: 60_000 });
      await answer.selectOption({ index: 1 });
      const confirmationRequest = page.waitForRequest(
        (request) => request.method() === 'POST' && new URL(request.url()).pathname === '/api/manual-confirmations',
        { timeout: 60_000 },
      );
      const confirmationResponse = page.waitForResponse(
        (response) => response.request().method() === 'POST' && new URL(response.url()).pathname === '/api/manual-confirmations',
        { timeout: 60_000 },
      );
      await page.getByRole('button', { name: 'Confirm checked settings', exact: true }).click();
      const confirmation = (await confirmationRequest).postDataJSON();
      check(
        typeof confirmation.nonce === 'string' &&
          typeof confirmation.send_manifest === 'string' &&
          typeof confirmation.session_signature === 'string',
        `${size}: the camera confirmation send carries its own nonce, send manifest and session signature`,
      );
      const confirmed = await confirmationResponse;
      check(confirmed.ok(), `${size}: the camera confirmation send is accepted`);
      await page.getByText(/check\(s\) recorded/).waitFor({ timeout: 60_000 });
      check(await page.evaluate(() => window.__looklabWebauthnGets) === 0, `${size}: the second send asks for no passkey prompt`);
      await capture('contribute-5-camera-confirmation');

      // Grant the role on the credential this flow already read, reload so the
      // client sees it, then record a camera-control decision on the page the
      // second send already opened. No proposal needs to be queued for this.
      check(Boolean(credentialId), `${size}: the sign-in credential id is available for the moderator grant`);
      const grant = await page.request.post(`${options.origin}/api/__stub/moderator/${credentialId}`);
      check(grant.ok(), `${size}: the stub grants moderator to the contributor profile`);
      await page.reload();
      await page.locator('.account-menu summary').waitFor({ timeout: 60_000 });
      const editor = page.locator('.manual-moderation-editor').first();
      await editor.waitFor({ timeout: 120_000 });
      const decisionRequest = page.waitForRequest(
        (request) => request.method() === 'POST' && /\/moderate$/.test(new URL(request.url()).pathname),
        { timeout: 60_000 },
      );
      await editor.locator('select[id^="moderation-decision-"]').selectOption('confirm');
      await editor.locator('select[id^="moderation-kind-"]').selectOption('physical');
      await editor
        .locator('textarea[id^="moderation-description-"]')
        .fill('The documented control is confirmed by the session-key browser check.');
      await editor.locator('.manual-moderation-actions button').click();
      const decision = (await decisionRequest).postDataJSON();
      check(
        typeof decision.nonce === 'string' && typeof decision.session_signature === 'string',
        `${size}: the moderation decision carries a nonce and a session signature`,
      );
      await page.getByText(/Moderator confirmation recorded/).waitFor({ timeout: 60_000 });
      check(await page.evaluate(() => window.__looklabWebauthnGets) === 0, `${size}: the moderation decision asks for no passkey prompt`);
      if (signCountAfterSignIn !== null) {
        const finalCredential = (await session.authenticator.cdp.send('WebAuthn.getCredentials', {
          authenticatorId: session.authenticator.authenticatorId,
        })).credentials[0];
        check(
          finalCredential?.signCount === signCountAfterSignIn,
          `${size}: sign-in is the only passkey use across both sends and the decision (${signCountAfterSignIn} -> ${finalCredential?.signCount})`,
        );
      }
      await page.goto(`${options.origin}/me`);
      await page.getByRole('heading', { name: 'Your contributions', exact: true }).waitFor({ timeout: 60_000 });
    }
    const activity = page.locator('.contribution-activity');
    await activity.waitFor({ timeout: 60_000 });
    check(await activity.count() === 1, `${size}: history shows one submission card`);
    const primary = await activity.innerText();
    check(!/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/i.test(primary), `${size}: primary history hides internal ids`);
    check(await activity.getByRole('button', { name: 'Withdraw these photos', exact: true }).count() === 1, `${size}: submission has one withdrawal action`);
    await page.screenshot({ path: `${options.out}/contributions-${size}.png`, fullPage: true });
    await activity.getByText('Technical details', { exact: true }).click();
    for (const contribution of persisted) {
      await activity.getByRole('rowheader', { name: contribution.id, exact: true }).waitFor();
    }
    await page.screenshot({ path: `${options.out}/contributions-technical-${size}.png`, fullPage: true });
    await activity.getByText('Technical details', { exact: true }).click();
    const getsBeforeWithdrawal = await page.evaluate(() => window.__looklabWebauthnGets);
    const withdrawalResponse = page.waitForResponse(
      (response) => response.request().method() === 'POST' && new URL(response.url()).pathname === '/api/withdraw',
      { timeout: 60_000 },
    );
    await activity.getByRole('button', { name: 'Withdraw these photos', exact: true }).click();
    const withdrawn = await withdrawalResponse;
    check(withdrawn.ok() && (await withdrawn.json()).status === 'withdrawn', `${size}: submission withdrawal succeeds`);
    check(
      (await page.evaluate(() => window.__looklabWebauthnGets)) - getsBeforeWithdrawal === 0,
      `${size}: withdrawing all photos asks for no passkey confirmation`,
    );
    if (signCountAfterSignIn !== null) {
      const withdrawalCredential = (await session.authenticator.cdp.send('WebAuthn.getCredentials', {
        authenticatorId: session.authenticator.authenticatorId,
      })).credentials[0];
      check(
        withdrawalCredential?.signCount === signCountAfterSignIn,
        `${size}: sign-in is the only passkey use through withdrawal (${signCountAfterSignIn} -> ${withdrawalCredential?.signCount})`,
      );
    }
    const reloadedFeed = page.waitForResponse(
      (response) => response.request().method() === 'GET' && response.url() === feedResponse.url(),
      { timeout: 60_000 },
    );
    await page.reload();
    const afterWithdrawal = await (await reloadedFeed).json();
    const withdrawnById = new Map(afterWithdrawal.activities.flatMap((entry) => entry.contributions).map((entry) => [entry.id, entry]));
    check(
      uploadBodies.every((entry) => withdrawnById.get(entry.contribution_id)?.status === 'withdrawn'),
      `${size}: withdrawal persists for every submitted photo`,
    );
    await page.locator('.contribution-activity').waitFor({ timeout: 60_000 });
    check(await page.getByRole('button', { name: 'Withdraw these photos', exact: true }).count() === 0, `${size}: withdrawn submission has no active withdrawal action`);
    await page.screenshot({ path: `${options.out}/contributions-withdrawn-${size}.png`, fullPage: true });
    check(problems.length === 0, `${options.browser} ${size}: no page errors through the second send, decision and withdrawal`);
    summary.contribution_id = contributionId;
    return summary;
  } catch (error) {
    const state = await page
      .evaluate(() => ({
        notice: document.querySelector('.notice')?.textContent ?? null,
        error: document.querySelector('.error')?.textContent ?? null,
        focused: document.hasFocus(),
      }))
      .catch(() => ({}));
    await page.screenshot({ path: `${options.out}/contribute-failed-${size}.png`, fullPage: true }).catch(() => {});
    console.error(`${options.browser} ${size}: ${JSON.stringify(state)} ${problems.join(' | ')}`);
    throw error;
  } finally {
    await close(session);
    await patchHar(harPath, session.bodies);
  }
}

// A real send with one lost successful response and one request that never
// reaches the server. Reconciliation must settle both without resampling or
// duplicating the first accepted batch, including across a page reload.
async function durableResume() {
  const harPath = `${options.out}/session-resume.har`;
  const session = await open(VIEWPORTS.desktop, harPath);
  const seeds = `${options.out}/seeds-resume.json`;
  const { page } = session;
  const pageErrors = [];
  page.on('pageerror', error => pageErrors.push(String(error)));
  let attempts = 0;
  const accepted = [];
  let resumeAllowed = false;
  let firstCommitted = false;
  let recoveryChecked = false;
  let originalStatusUrl;
  let terminalChecked = false;
  let releaseRecovery;
  let contender;
  const recoveryGate = new Promise(resolve => { releaseRecovery = resolve; });
  let markRecovery;
  const recoveryArrived = new Promise(resolve => { markRecovery = resolve; });
  try {
    await page.goto(`${options.origin}/contribute`);
    await page.getByRole('heading', { name: 'Help build looks', exact: true }).waitFor();
    const variant = await renderWithTag('resume-provia-highlight', 0x1041, 0x0010);
    await page.locator('.drop-zone button:not(:disabled)').filter({ hasText: 'Choose files' }).waitFor();
    await page.setInputFiles('.drop-zone input[type=file]:not([webkitdirectory])', [options.raw, options.jpeg, variant]);
    await page.getByRole('heading', { name: /^\d+ pairs? found$/ }).waitFor({ timeout: 120_000 });
    check(await page.locator('.batch-choice').count() === 2, 'durable-resume: two render settings form two batches of the same RAW');
    if (options['fail-draft-blobs']) {
      await page.getByText("This browser couldn't keep all of your local draft").waitFor();
    }
    const process = page.getByRole('button', { name: 'Process locally', exact: true });
    check(await process.isEnabled(), 'durable-resume: both batches are ready for preparation');
    await process.click();
    await page.getByRole('heading', { name: /Review what/ }).waitFor({ timeout: 900_000 });
    const approvedSummary = await page.locator('.payload-summary').textContent();
    check(approvedSummary.includes('2 colour renders'), 'durable-resume: both renders are approved together');
    await page.getByRole('button', { name: 'Continue to send', exact: true }).click();
    const [seedDownload] = await Promise.all([
      page.waitForEvent('download'),
      page.getByRole('button', { name: /Export seed file/ }).click(),
    ]);
    await seedDownload.saveAs(seeds);
    const optional = page.locator('details').filter({ has: page.locator('summary', { hasText: 'Confirm your camera settings (optional)' }) });
    await optional.locator('summary').waitFor({ timeout: 60_000 });
    await optional.locator('summary').click();
    const optionalControls = optional.locator('input:enabled:visible, select:enabled:visible, textarea:enabled:visible');
    check(await optionalControls.count() > 0, 'durable-resume: optional camera settings are editable before approval');
    await page.getByRole('button', { name: 'Sign in', exact: true }).first().click();
    await page.getByRole('button', { name: 'Create a profile', exact: true }).click();
    await page.getByRole('dialog', { name: 'Sign in to looklab' }).waitFor({ state: 'hidden', timeout: 60_000 });
    await page.locator('.account-menu summary').waitFor({ timeout: 60_000 });

    await page.route('**/api/send-status/**', async route => {
      if (firstCommitted && !recoveryChecked) {
        recoveryChecked = true;
        originalStatusUrl = route.request().url();
        markRecovery();
        await recoveryGate;
      }
      if (resumeAllowed && options['expire-send'] && route.request().url() === originalStatusUrl && !terminalChecked) {
        const response = await route.fetch();
        check(response.ok(), 'durable-resume: the real server can read the expired send');
        const status = await response.json();
        const receipts = status.batches.filter(batch => batch.receipt).map(batch => batch.receipt.contribution_id);
        check(status.state === 'terminal' && receipts.length === 1 && receipts[0] === accepted[0].contribution_id,
          'durable-resume: authoritative terminal status settles exactly the first receipt');
        terminalChecked = true;
        await route.fulfill({ response });
        return;
      }
      await route.continue();
    });
    await page.route('**/api/upload', async route => {
      attempts += 1;
      if (attempts === 1 || resumeAllowed) {
        const response = await route.fetch();
        check(response.status() === 201, 'durable-resume: the local server committed a batch');
        accepted.push(await response.json());
        if (attempts === 1) {
          firstCommitted = true;
          await route.abort();
        } else {
          await route.fulfill({ response });
        }
      } else {
        await route.abort();
      }
    });
    await page.getByRole('button', { name: 'Send contribution', exact: true }).click();
    // Wait for the lost response's reconciliation, not the initial receipt read.
    let deadline;
    try {
      await Promise.race([
        recoveryArrived,
        new Promise((_, reject) => {
          deadline = setTimeout(() => reject(new Error('durable-resume: lost response did not trigger a receipt check')), 120_000);
        }),
      ]);
    } finally {
      clearTimeout(deadline);
    }
    await page.getByText('Checking what was received…', { exact: true }).waitFor();
    check(await page.getByRole('button', { name: 'Pause after current batch', exact: true }).isVisible(), 'durable-resume: reconciliation shows a pause action');
    check(await optionalControls.count() === 0, 'durable-resume: approved optional camera settings cannot change during send');

    contender = await session.context.newPage();
    await contender.route('**/dev-build-stamp.txt', route => route.fulfill({ status: 200, contentType: 'text/plain', body: '' }));
    await contender.goto(`${options.origin}/contribute`);
    await contender.getByRole('status').filter({ hasText: 'A contribution is open in another tab. Close that tab and reload here.' }).waitFor({ timeout: 30_000 });
    check(await contender.getByRole('button', { name: 'Choose files', exact: true }).isDisabled(), 'durable-resume: a second same-origin tab cannot replace the active draft');
    await contender.close();
    contender = null;
    await page.bringToFront();
    releaseRecovery();
    const resume = page.getByRole('button', { name: 'Resume sending', exact: true });
    await resume.waitFor({ timeout: 120_000 });
    // The label is also visible while actively driving, but is disabled then.
    await page.getByRole('button', { name: 'Discard unsent remainder', exact: true }).waitFor({ timeout: 120_000 });
    check(attempts === 2 && accepted.length === 1, 'durable-resume: only the first of two attempted batches reached the server');
    await page.getByText('1 of 2 photos received; 0 rejected; 1 pending', { exact: true }).waitFor();
    check(await optionalControls.count() === 0, 'durable-resume: optional settings remain frozen while paused');
    await page.getByRole('button', { name: 'Review approved samples', exact: true }).click();
    check(await page.locator('.payload-summary').textContent() === approvedSummary, 'durable-resume: paused review has the same approved samples');
    await page.getByRole('button', { name: 'Continue to send', exact: true }).click();
    await page.reload();
    await resume.waitFor({ timeout: 120_000 });
    await page.getByText('1 of 2 photos received; 0 rejected; 1 pending', { exact: true }).waitFor({ timeout: 120_000 });
    check(attempts === 2, 'durable-resume: reloading preserves the receipt and does not send until instructed');
    if (options['expire-send']) {
      // Only this test profile's original send is touched. The server and
      // client must make the actual terminal/replacement decisions.
      execFileSync('python3', ['-c', `
import sqlite3, sys
with sqlite3.connect(sys.argv[1], timeout=10) as db:
    nonce, = db.execute("SELECT send_nonce FROM contributions WHERE id = ?", (sys.argv[2],)).fetchone()
    assert db.execute("UPDATE send_manifests SET expires_at = 0 WHERE nonce = ?", (nonce,)).rowcount == 1
    assert db.execute("UPDATE nonces SET expires_at = 0 WHERE nonce = ?", (nonce,)).rowcount == 1
`, `${options.state}/looklab.sqlite3`, accepted[0].contribution_id]);
    }
    resumeAllowed = true;
    await resume.click();
    await page.getByRole('heading', { name: 'Thanks, your samples are in', exact: true }).waitFor({ timeout: 300_000 });
    check(attempts === 3 && accepted.length === 2, 'durable-resume: only the outstanding batch is uploaded after resume');
    const ids = accepted.map(receipt => receipt.contribution_id);
    const rows = JSON.parse(execFileSync('python3', ['-c', `
import json, sqlite3, sys
db = sqlite3.connect('file:' + sys.argv[1] + '?mode=ro', uri=True)
db.row_factory = sqlite3.Row
rows = db.execute("""
  SELECT c.id, c.send_nonce, hex(b.batch_manifest_hash) AS digest,
         i.rerender_group, hex(i.samples_hash) AS samples_hash, i.n_samples
  FROM contributions c
  LEFT JOIN send_manifest_batches b ON b.contribution_id = c.id
  LEFT JOIN contribution_images i ON i.contribution_id = c.id
  WHERE c.credential_id = (SELECT credential_id FROM contributions WHERE id = ?)
""", (sys.argv[2],)).fetchall()
print(json.dumps([dict(row) for row in rows]))
`, `${options.state}/looklab.sqlite3`, ids[0]], { encoding: 'utf8' }));
    check(rows.length === 2 && new Set(rows.map(row => row.id)).size === 2 && ids.every(id => rows.some(row => row.id === id)), 'durable-resume: the database contains exactly the two server receipt IDs');
    check(rows.every(row => row.digest) && new Set(rows.map(row => row.digest)).size === 2, 'durable-resume: the two distinct batch digests are committed once each');
    if (options['expire-send']) {
      check(terminalChecked, 'durable-resume: the client checked terminal status before sending under a new nonce');
      check(rows.every(row => row.send_nonce) && new Set(rows.map(row => row.send_nonce)).size === 2, 'durable-resume: the unsent batch uses a fresh nonce only after terminal status');
    } else {
      check(rows.every(row => row.send_nonce) && new Set(rows.map(row => row.send_nonce)).size === 1, 'durable-resume: an unexpired send resumes under its original nonce');
    }
    check(rows[0].rerender_group && rows.every(row => row.rerender_group === rows[0].rerender_group), 'durable-resume: both batches retain the shared re-render group');
    const inputColumns = await Promise.all(rows.map(async row => {
      const blob = await readFile(`${options.state}/blobs/${row.samples_hash.toLowerCase()}`);
      check(blob.toString('ascii', 0, 6) === 'LLSAMP' && blob.readUInt16LE(6) === 1, 'durable-resume: receipt references a v1 sample blob');
      const raw = zstdDecompressSync(blob.subarray(12 + blob.readUInt32LE(8)));
      check(raw.length === row.n_samples * 29, 'durable-resume: stored sample columns agree with the receipt sample count');
      return raw.subarray(0, row.n_samples * 12);
    }));
    check(inputColumns[0].equals(inputColumns[1]), 'durable-resume: exact shared input RGB samples and order survive receipt resume');
    check(pageErrors.length === 0, `durable-resume: no uncaught browser error (${pageErrors.join('; ')})`);
    return { contributions: ids, attempts, expired: options['expire-send'], rows, files: [options.raw, options.jpeg, variant], seeds, monochrome_authorized: false };
  } finally {
    releaseRecovery();
    await contender?.close();
    await close(session);
    await patchHar(harPath, session.bodies);
  }
}

// A definitive validation rejection must not strand independent, already
// approved batches. Use actual preparation, session and receipts; inject one
// rejected upload response before it reaches the test server.
async function batchRejection(withThrottle = false) {
  const session = await open(VIEWPORTS.desktop, `${options.out}/session-rejected.har`);
  const { page } = session;
  const pageErrors = [];
  page.on('pageerror', error => pageErrors.push(String(error)));
  let rejectedPrefix;
  let throttledBody;
  let throttledAt;
  let statusReads = 0;
  let attempts = 0;
  const partialAttempts = withThrottle ? 4 : 3;
  const receipts = [];
  const prefix = body => {
    check(body.subarray(0, 6).toString('ascii') === 'LLUPLD', 'batch-rejection: canonical envelope');
    const lengthOffset = 44 + body.readUInt32LE(40);
    return body.subarray(0, lengthOffset + 4 + body.readUInt32LE(lengthOffset));
  };
  const batchBytes = body => {
    const lengthOffset = 44 + body.readUInt32LE(40);
    return body.subarray(lengthOffset + 4, lengthOffset + 4 + body.readUInt32LE(lengthOffset));
  };
  try {
    if (withThrottle) {
      await page.addInitScript(() => {
        const NativeWorker = window.Worker;
        window.__sendWork = [];
        window.Worker = class extends NativeWorker {
          constructor(url, options) {
            super(url, options);
            this.prepWorker = String(url).includes('/workers/prep-worker.js');
          }
          postMessage(message, transfer) {
            if (this.prepWorker && message.type === 'call' && (message.fn === 4 || message.fn === 5)) {
              window.__sendWork.push(message.fn);
            }
            return super.postMessage(message, transfer);
          }
        };
      });
      page.on('response', response => {
        if (new URL(response.url()).pathname.startsWith('/api/send-status/')) ++statusReads;
      });
    }
    await page.goto(`${options.origin}/contribute`);
    await page.getByRole('heading', { name: 'Help build looks', exact: true }).waitFor();
    const variants = [
      await renderWithTag('rejection-highlight-1', 0x1041, 0x0010),
      await renderWithTag('rejection-highlight-2', 0x1041, 0x0020),
    ];
    await page.locator('.drop-zone button:not(:disabled)').filter({ hasText: 'Choose files' }).waitFor();
    await page.setInputFiles('.drop-zone input[type=file]:not([webkitdirectory])', [options.raw, options.jpeg, ...variants]);
    await page.getByRole('heading', { name: /^\d+ pairs? found$/ }).waitFor({ timeout: 120_000 });
    check(await page.locator('.batch-choice').count() === 3, 'batch-rejection: three independent settings batches of the same RAW');
    await page.getByRole('button', { name: 'Process locally', exact: true }).click();
    await page.getByRole('heading', { name: /Review what/ }).waitFor({ timeout: 900_000 });
    check((await page.locator('.payload-summary').textContent()).includes('3 colour renders'), 'batch-rejection: all three renders prepared and approved');
    await page.getByRole('button', { name: 'Continue to send', exact: true }).click();
    await page.getByRole('button', { name: 'Sign in', exact: true }).first().click();
    await page.getByRole('button', { name: 'Create a profile', exact: true }).click();
    await page.getByRole('dialog', { name: 'Sign in to looklab' }).waitFor({ state: 'hidden', timeout: 60_000 });
    await page.locator('.account-menu summary').waitFor({ timeout: 60_000 });
    await page.route('**/api/upload', async route => {
      attempts += 1;
      const body = route.request().postDataBuffer();
      if (withThrottle && attempts === 1) {
        throttledBody = Buffer.from(body);
        throttledAt = Date.now();
        await route.fulfill({
          status: 429,
          headers: { 'Retry-After': '1', 'Content-Type': 'application/json' },
          body: JSON.stringify({ error: 'RATE_LIMITED', reason: 'UPLOAD_CREDENTIAL_LIMIT' }),
        });
        return;
      }
      if (withThrottle && attempts === 2) {
        check(body.equals(throttledBody), 'backpressure: transient retry reuses exact signed envelope and PoW bytes');
        check(Date.now() - throttledAt >= 900, 'backpressure: honours Retry-After instead of immediately resending');
        throttledBody = undefined;
      }
      if (attempts === (withThrottle ? 3 : 2)) {
        rejectedPrefix = Buffer.from(prefix(body));
        await route.fulfill({
          status: withThrottle ? 409 : 400,
          contentType: 'application/json',
          body: JSON.stringify(withThrottle
            ? { error: 'BATCH_ATTEMPTS_EXHAUSTED' }
            : { error: 'SCHEMA_INVALID', reason: 'SPATIAL_NOT_TOLERATED' }),
        });
        return;
      }
      if (attempts === partialAttempts + 1) {
        if (withThrottle) {
          check(!prefix(body).equals(rejectedPrefix) && batchBytes(body).equals(batchBytes(rejectedPrefix)),
            'backpressure: explicit retry after terminal status uses a new nonce and the same approved batch');
        } else {
          check(prefix(body).equals(rejectedPrefix), 'batch-rejection: retry uses the originally approved batch, send manifest and nonce');
        }
      }
      const response = await route.fetch();
      check(response.status() === 201, 'batch-rejection: real server receipt');
      receipts.push((await response.json()).contribution_id);
      await route.fulfill({ response });
    });
    if (withThrottle) await page.evaluate(() => { window.__sendWork.length = 0; });
    await page.getByRole('button', { name: 'Send contribution', exact: true }).click();
    const partial = page.getByText('2 of 3 photos received; 1 rejected; 0 pending', { exact: true });
    await partial.waitFor({ timeout: 300_000 });
    const retry = page.getByRole('button', { name: 'Retry rejected batches', exact: true });
    await retry.waitFor();
    check(attempts === partialAttempts && receipts.length === 2, 'batch-rejection: valid batch after rejection received without intervention');
    await page.getByText(withThrottle ? /BATCH_ATTEMPTS_EXHAUSTED/ : /SPATIAL_NOT_TOLERATED/).first().waitFor();
    if (withThrottle) {
      const work = await page.evaluate(() => window.__sendWork);
      check(work.filter(fn => fn === 4).length === 3 && work.filter(fn => fn === 5).length === 3,
        `backpressure: one proof and envelope build per distinct batch, not per HTTP attempt (observed ${work.join(',')})`);
    }
    await page.screenshot({ path: `${options.out}/batch-rejection-partial.png`, fullPage: true });
    await page.reload();
    await partial.waitFor({ timeout: 120_000 });
    await retry.waitFor();
    check(attempts === partialAttempts, 'batch-rejection: reload retains receipts and rejection without uploading');
    if (withThrottle) {
      const before = statusReads;
      await retry.click();
      await page.getByText(/No new send will be started automatically for them/).first().waitFor();
      await retry.waitFor();
      check(attempts === partialAttempts && statusReads > before, 'backpressure: an open exhausted attempt is reconciled but not retried');
      // The owned test server alone expires the original send. A manual retry
      // must not overlap its still-open manifest for the exhausted item.
      execFileSync('python3', ['-c', `
import sqlite3, sys
with sqlite3.connect(sys.argv[1], timeout=10) as db:
    nonce, = db.execute("SELECT send_nonce FROM contributions WHERE id = ?", (sys.argv[2],)).fetchone()
    assert db.execute("UPDATE send_manifests SET expires_at = 0 WHERE nonce = ?", (nonce,)).rowcount == 1
    assert db.execute("UPDATE nonces SET expires_at = 0 WHERE nonce = ?", (nonce,)).rowcount == 1
`, `${options.state}/looklab.sqlite3`, receipts[0]]);
      await retry.waitFor();
    }
    await retry.click();
    await page.getByRole('heading', { name: 'Thanks, your samples are in', exact: true }).waitFor({ timeout: 300_000 });
    check(attempts === partialAttempts + 1 && receipts.length === 3 && new Set(receipts).size === 3, 'batch-rejection: only the rejected batch retried and all three distinct receipts received');
    check(pageErrors.length === 0, `batch-rejection: no uncaught browser error (${pageErrors.join('; ')})`);
    return { attempts, received: receipts.length, rejected: 1, reload_preserved: true, ...(withThrottle ? { throttle_reused: true, exhausted_waited: true } : {}) };
  } finally {
    await close(session);
  }
}

// More than one server send's batch limit without expensive local preparation:
// the small real JPEG fixture supplies 65 distinct valid menu-setting tuples and
// one additional unresolved render, all paired to the same original RAW.
async function largeIntake() {
  const session = await open(VIEWPORTS.desktop);
  const { page } = session;
  try {
    const variants = [];
    for (const highlight of [0, 8, 16, 24, 32]) {
      for (const shadow of [0, 8, 16, 24, 32]) {
        for (const color of [0, 0x80, 0x100]) {
          if (variants.length === 65) break;
          variants.push(await renderWithTags(`large-intake-${variants.length}`, [
            [0x1041, highlight], [0x1040, shadow], [0x1003, color],
          ]));
        }
      }
    }
    const unresolved = await renderWithTags('large-intake-unresolved', [[0x1003, 0x180], [0x1403, 0x9999]]);
    await page.goto(`${options.origin}/contribute`);
    await page.getByRole('heading', { name: 'Help build looks', exact: true }).waitFor();
    await page.locator('.drop-zone button:not(:disabled)').filter({ hasText: 'Choose files' }).waitFor();
    const dropped = [options.raw, ...variants, unresolved];
    await checkPendingIntake(page, dropped.length, 'large-intake', () =>
      page.setInputFiles('.drop-zone input[type=file]:not([webkitdirectory])', dropped), `${options.out}/metadata-progress.png`);
    await page.getByRole('heading', { name: /^\d+ pairs? found$/ }).waitFor({ timeout: 120_000 });
    check(await page.locator('.batch-choice').count() === 66, 'large-intake: distinct settings make 65 complete batches and one unresolved batch');
    const paired = page.locator('.paired-files');
    const pairedSummary = paired.locator('summary');
    check(!(await paired.evaluate(details => details.open)), 'large-intake: large paired-file inventory starts collapsed');
    check(await pairedSummary.isVisible() && (await pairedSummary.textContent()).trim() === '1 paired RAW · 66 JPEGs',
      'large-intake: collapsed inventory still shows RAW and JPEG counts');
    await pairedSummary.click();
    check((await paired.locator('.pairing-card .help-meta').textContent()).trim() === 'Built-in looks: Provia',
      'large-intake: expanded inventory lists the distinct Provia look once');
    await pairedSummary.click();
    const process = page.getByRole('button', { name: 'Process locally', exact: true });
    const processBox = await process.boundingBox();
    const listBox = await page.locator('.batch-list').boundingBox();
    check(processBox.y + processBox.height <= listBox.y, 'large-intake: Process is rendered above the batch list');
    check(await process.isDisabled(), 'large-intake: unresolved settings initially block preparation');
    await page.getByRole('button', { name: 'Leave out 1 unresolved batch (1 render)', exact: true }).click();
    await page.getByText('This selection contains 65 batches. They will be sent automatically in smaller requests after one review.', { exact: true }).waitFor();
    check(await process.isEnabled(), 'large-intake: more than 64 complete batches are not a preparation gate');
    await process.scrollIntoViewIfNeeded();
    await page.screenshot({ path: `${options.out}/leave-out-ready.png` });
    await page.getByRole('button', { name: 'Restore all left-out batches', exact: true }).click();
    check(await process.isDisabled(), 'large-intake: restoring the unresolved batch restores its setting gate');
    await page.getByRole('button', { name: 'Leave out 1 unresolved batch (1 render)', exact: true }).click();
    check(await process.isEnabled(), 'large-intake: leaving the unresolved render out again enables preparation');
    return { batches: 66, ready: 65 };
  } finally {
    await close(session);
  }
}

// The first reference and the last capture's second JPEG are typed alignment
// rejections. The middle capture instead traps on its second sampling reply:
// its already sampled JPEG must not survive, nor poison the next capture.
async function streamPrep() {
  const session = await open(VIEWPORTS.desktop);
  const { page, problems } = session;
  try {
    await page.addInitScript(() => {
      const NativeWorker = window.Worker;
      const calls = [];
      window.__streamPrepCalls = calls;
      let workerId = 0;
      let capture = 0;
      let retryReference = false;
      window.Worker = class extends NativeWorker {
        constructor(url, options) {
          super(url, options);
          this.streamPrep = String(url).includes('/workers/prep-worker.js');
          this.workerId = ++workerId;
          this.samples = 0;
        }
        postMessage(message, transfer) {
          if (this.streamPrep && message.type === 'call' && message.fn >= 8 && message.fn <= 11) {
            if (message.fn === 8) {
              if (!retryReference) capture += 1;
              this.samples = 0;
            }
            const entry = {
              fn: message.fn,
              worker: this.workerId,
              length: message.bytes.byteLength,
              transferred: transfer?.includes(message.bytes.buffer) ?? false,
              capture,
              sampleIndex: message.fn === 11 ? message.bytes[0] : null,
              members: message.fn === 8 ? message.bytes.at(-1) : null,
            };
            calls.push(entry);
            if (!window.__streamPrepFaultsDisabled && ((message.fn === 8 && capture === 1 && !retryReference) ||
                (message.fn === 9 && capture === 3))) {
              retryReference = message.fn === 8;
              // postcard Ok(Response::AlignmentRejected { message }).
              const reason = new TextEncoder().encode('injected independent alignment rejection');
              const bytes = Uint8Array.of(0, 9, reason.length, ...reason);
              queueMicrotask(() => this.dispatchEvent(new MessageEvent('message', {
                data: { type: 'result', bytes, memory: 0 },
              })));
              return;
            }
            retryReference = false;
            // The real module sees only the accepted subset of capture 3:
            // the scripted observe reply below stands in for an attempted,
            // rejected member. The trace still checks the UI sent both.
            if (!window.__streamPrepFaultsDisabled && message.fn === 8 && capture === 3) {
              message.bytes[message.bytes.length - 1] = 1;
            }
            if (!window.__streamPrepFaultsDisabled && message.fn === 11 && ++this.samples === 2 && capture === 2) {
              // Behave like a worker reporting a poisoned WASM instance.
              queueMicrotask(() => this.dispatchEvent(new MessageEvent('message', {
                data: { type: 'error', message: 'injected decoder trap', trap: true },
              })));
              return;
            }
          }
          return super.postMessage(message, transfer);
        }
      };
    });
    // The same-stem JPEGs with different extensions pair unambiguously even
    // though these copied fixture RAWs have identical capture timestamps.
    const rawExtension = options.raw.split('.').at(-1);
    const variant = await renderWithTag('stream-highlight', 0x1041, 0x0010);
    const dropped = [];
    const fixtureDir = `${options.out}/stream-prep-${randomUUID()}`;
    await mkdir(fixtureDir);
    for (let capture = 1; capture <= 4; capture += 1) {
      const stem = `${fixtureDir}/stream-capture-${capture}`;
      const raw = `${stem}.${rawExtension}`;
      const first = `${stem}.jpg`;
      await linkOrCopy(options.raw, raw);
      await linkOrCopy(options.jpeg, first);
      dropped.push(raw, first);
      {
        const other = `${stem}.jpeg`;
        await linkOrCopy(variant, other);
        dropped.push(other);
      }
    }
    await page.goto(`${options.origin}/contribute`);
    await page.getByRole('heading', { name: 'Help build looks', exact: true }).waitFor();
    await page.locator('.drop-zone button:not(:disabled)').filter({ hasText: 'Choose files' }).waitFor();
    await page.setInputFiles('.drop-zone input[type=file]:not([webkitdirectory])', dropped);
    await page.getByRole('heading', { name: '4 pairs found', exact: true }).waitFor({ timeout: 120_000 });
    await page.getByText('Processing options', { exact: true }).click();
    await page.locator('#workers').selectOption('1');
    await page.evaluate(() => {
      const progress = [];
      window.__streamPrepProgress = progress;
      const record = () => {
        for (const status of document.querySelectorAll('main [role="status"]')) {
          const text = status.textContent.trim();
          if (text && progress.at(-1) !== text) progress.push(text);
        }
      };
      new MutationObserver(record).observe(document.querySelector('main'), {
        subtree: true, childList: true, characterData: true,
      });
      record();
    });
    await page.getByRole('button', { name: 'Process locally', exact: true }).click();
    await page.getByRole('heading', { name: /Review what/ }).waitFor({ timeout: 900_000 });
    const summary = await page.locator('.payload-summary').textContent();
    const progress = await page.evaluate(() => window.__streamPrepProgress);
    check(progress.some(text => /sampling .*accepted JPEG 2/.test(text)), 'stream-prep: visible within-group progress');
    check(progress.some(text => /1 accepted, 1 omitted/.test(text) || /1 accepted JPEGs \(1 omitted\)/.test(text)), 'stream-prep: counts alignment omissions in progress');
    check(summary.includes('4 colour renders'), `stream-prep: accepted siblings and the unaffected fourth capture only (${summary})`);
    const excluded = page.getByRole('region', { name: 'Excluded files' });
    const rejected = excluded.locator('summary').filter({ hasText: /injected independent alignment rejection/ });
    await rejected.waitFor();
    await rejected.click();
    const omitted = (await excluded.innerText()).match(/stream-capture-[13]\.jpe?g/g) ?? [];
    check(new Set(omitted).size === 2, 'stream-prep: individually identifies both rejected JPEGs');
    const failedCapture = excluded.locator('summary').filter({ hasText: /All JPEGs paired with this RAW were left out/ });
    await failedCapture.waitFor();
    await failedCapture.click();
    await excluded.getByText('stream-capture-2.raf', { exact: true }).waitFor();
    const trace = await page.evaluate(() => window.__streamPrepCalls);
    check(trace.map(entry => entry.fn).join(',') === '8,8,10,11,8,9,10,11,11,8,9,10,11,8,9,10,11,11',
      `stream-prep: recovery and ordered two-pass stages (${trace.map(entry => entry.fn)})`);
    check(trace.filter(entry => entry.fn === 11).map(entry => entry.sampleIndex).join(',') === '0,0,1,0,0,1',
      'stream-prep: sample indices compact after either kind of alignment rejection');
    check(trace.filter(entry => entry.fn === 8).map(entry => entry.members).join(',') === '2,1,2,2,2',
      'stream-prep: rejected reference reduces the next begin member count');
    check(trace[0].worker === trace[1].worker, 'stream-prep: typed rejected reference is retried on the same worker');
    check(trace.every(entry => entry.transferred), 'stream-prep: each request transfers its backing buffer');
    check(trace[9].worker !== trace[8].worker, 'stream-prep: poisoned worker is not reused');
    const jpegLimit = Math.max((await stat(options.jpeg)).size, (await stat(variant)).size);
    check(trace.filter(entry => entry.fn === 9 || entry.fn === 11).every(entry => entry.length <= jpegLimit + 128),
      'stream-prep: observe and sample calls contain only one JPEG');
    const rawLimit = (await stat(options.raw)).size;
    check(trace.filter(entry => entry.fn === 8).every(entry => entry.length <= rawLimit + jpegLimit + 4096),
      'stream-prep: begin contains one RAW and one JPEG');
    await page.getByRole('button', { name: 'Continue to send', exact: true }).waitFor();
    await page.waitForFunction(() => ![...document.querySelectorAll('button')].find(button => button.textContent === 'Continue to send')?.disabled);
    await page.reload();
    await page.getByRole('heading', { name: /Review what/ }).waitFor({ timeout: 120_000 });
    check((await page.locator('.payload-summary').textContent()).includes('4 colour renders'), 'stream-prep: completed captures survive draft restore');
    await page.getByRole('button', { name: 'Continue to send', exact: true }).click();
    const [seedDownload] = await Promise.all([
      page.waitForEvent('download'),
      page.click('button:has-text("Export seed file")'),
    ]);
    const seedFile = JSON.parse(await readFile(await seedDownload.path(), 'utf8'));
    check(seedFile.entries.length === 3 && seedFile.entries.every(entry =>
      entry.accepted_jpegs.length === (entry.key.includes('stream-capture-4') ? 2 : 1) &&
      entry.accepted_jpegs.every(name => !omitted.includes(name))
    ), 'stream-prep: restored seed sidecar preserves exact accepted membership and excludes rejected JPEGs');
    // Disable the test worker's injected faults, then retry through the actual UI.
    await page.getByRole('button', { name: 'Back', exact: true }).click();
    await page.getByRole('heading', { name: /Review what/ }).waitFor();
    await page.evaluate(() => { window.__streamPrepFaultsDisabled = true; });
    await page.getByRole('button', { name: 'Retry affected captures', exact: true }).click();
    await page.locator('.payload-summary').filter({ hasText: '8 colour renders' }).waitFor({ timeout: 900_000 });
    const retryTrace = await page.evaluate(() => window.__streamPrepCalls);
    check(retryTrace.filter(entry => entry.fn === 8).length === 3, 'stream-prep retry: only the three affected RAWs are decoded again');
    await page.getByRole('button', { name: 'Continue to send', exact: true }).click();
    const [retriedSeedDownload] = await Promise.all([
      page.waitForEvent('download'),
      page.click('button:has-text("Export seed file")'),
    ]);
    const retriedSeedFile = JSON.parse(await readFile(await retriedSeedDownload.path(), 'utf8'));
    check(retriedSeedFile.entries.length === 4 && retriedSeedFile.entries.every(entry =>
      entry.accepted_jpegs.length === 2
    ), 'stream-prep retry: all four groups retain two members after successful retry');
    for (const before of seedFile.entries) {
      const after = retriedSeedFile.entries.find(entry => entry.key === before.key);
      check(after && (before.key.includes('stream-capture-4') ? after.seed === before.seed : after.seed !== before.seed),
        'stream-prep retry: unaffected seed preserved and retried captures use fresh seeds');
    }
    check(problems.length === 0, `stream-prep: no page errors (${problems.join('; ')})`);
    return { calls: trace.length, prepared_renders: 4, retried_renders: 8 };
  } finally {
    await close(session);
  }
}

async function drPriority() {
  if (!['localhost', '127.0.0.1', '[::1]'].includes(new URL(options.origin).hostname)) {
    throw new Error('the DR-P send check must use a local stub server');
  }
  const session = await open(VIEWPORTS.desktop);
  const { page, problems } = session;
  try {
    // Replace the ordinary mode and value fields without changing the TIFF
    // structure or image bytes. The X-S10 fixture has both SHORT fields.
    const priority = await renderWithTags('priority-retain', [[0x1402, 1], [0x1403, 2]],
      new Map([[0x1402, 0x1443], [0x1403, 0x1444]]));
    const missing = await renderWithTags('ordinary-missing-range', [[0x1402, 0x9999], [0x1403, 0x9999]]);
    await page.goto(`${options.origin}/contribute`);
    await page.getByRole('heading', { name: 'Help build looks', exact: true }).waitFor();
    await page.locator('.drop-zone button:not(:disabled)').filter({ hasText: 'Choose files' }).waitFor();
    await page.setInputFiles('.drop-zone input[type=file]:not([webkitdirectory])', [options.raw, priority, missing]);
    await page.getByRole('heading', { name: /^\d+ pairs? found$/ }).waitFor({ timeout: 120_000 });
    const choices = page.locator('.batch-choice');
    check(await choices.count() === 2, 'DR-P and ordinary missing range form separate batches for the same RAW');
    const process = page.getByRole('button', { name: 'Process locally', exact: true });
    await page.locator('.required-fields').waitFor({ timeout: 30_000 });
    check(await process.isDisabled(), 'ordinary missing range still gates preparation');
    const editor = page.locator('.batch-editor');
    let retained = false;
    for (const choice of await choices.all()) {
      await choice.click();
      if ((await editor.innerText()).includes('DR-P recorded')) {
        retained = true;
        check((await editor.innerText()).includes('auto-named strength 0x1444 = Some(2)'), 'DR-P shows exact unresolved strength evidence');
        for (const key of ['dynamic_range', 'highlight_tone', 'shadow_tone']) {
          check(await editor.locator(`[data-key="${key}"]`).count() === 0, `DR-P omits disabled ${key}`);
        }
      } else {
        const range = editor.locator('.unmapped-controls select[data-key="dynamic_range"]');
        await range.selectOption({ label: 'DR100' });
      }
      const fields = editor.locator('.unmapped-controls .menu-setting');
      for (let index = 0; index < await fields.count(); index += 1) {
        const field = fields.nth(index);
        if (await field.locator('[data-key]').getAttribute('data-key') !== 'dynamic_range') await fillControl(field);
      }
    }
    check(retained, 'DR-P evidence is visible');
    check(await process.isEnabled(), 'both groups are ready once ordinary settings are declared');
    await process.click();
    await page.getByRole('heading', { name: /Review what/ }).waitFor({ timeout: 900_000 });
    const summary = await page.locator('.payload-summary').textContent();
    check(summary.includes('1 colour render') && summary.includes('1 DR-P render'), 'review separates retained DR-P from usable colour');
    await page.getByText(/These samples and evidence are retained for up to 180 days/).waitFor();
    check(await page.locator('.batch-serial li').count() === 1, 'only ordinary batch offers serial linking');
    // Review appears before the draft write finishes; wait for a user-visible
    // preparation gate rather than racing its IndexedDB transaction.
    await page.waitForFunction(() => [...document.querySelectorAll('button')].some(
      button => button.textContent.trim() === 'Continue to send' && !button.disabled));
    await page.reload();
    await page.getByRole('heading', { name: /Review what/ }).waitFor({ timeout: 120_000 });
    check(await page.locator('.payload-summary').textContent() === summary, 'prepared draft restores exact mixed-mode review');
    await page.getByRole('button', { name: 'Continue to send', exact: true }).click();
    await page.getByText(/By sending, you agree to retention of DR-P samples/).waitFor();
    await page.getByRole('button', { name: 'Sign in', exact: true }).first().click();
    await page.getByRole('button', { name: 'Create a profile', exact: true }).click();
    await page.getByRole('dialog', { name: 'Sign in to looklab' }).waitFor({ state: 'hidden', timeout: 60_000 });
    await page.locator('.account-menu summary').waitFor({ timeout: 60_000 });
    const versions = [];
    page.on('request', request => {
      if (request.method() === 'POST' && new URL(request.url()).pathname === '/api/upload') {
        versions.push(request.postDataBuffer().readUInt16LE(6));
      }
    });
    // Simulate the actual old nonce shape without changing the server itself.
    const nonceRoute = '**/api/nonce';
    const hideCapability = async route => {
      const response = await route.fetch();
      const body = await response.json();
      delete body.upload_versions;
      await route.fulfill({ response, json: body });
    };
    await page.route(nonceRoute, hideCapability);
    await page.getByRole('button', { name: 'Send contribution', exact: true }).click();
    await page.getByText(/server doesn't yet accept every selected upload format/).waitFor({ timeout: 60_000 });
    check(versions.length === 0, 'legacy nonce capability blocks all selected batches before uploading any ordinary render');
    await page.unroute(nonceRoute, hideCapability);
    await page.getByRole('button', { name: /^(Resume sending|Send contribution)$/ }).click();
    await page.getByRole('heading', { name: 'Thanks, your samples are in', exact: true }).waitFor({ timeout: 300_000 });
    check(JSON.stringify(versions.sort()) === '[5,6]', 'mixed send uploads one ordinary V5 and one pending V6 envelope');
    await page.getByRole('main').getByRole('link', { name: 'Your contributions', exact: true }).click();
    await page.getByText(/DR-P renders retained until/).waitFor({ timeout: 60_000 });
    check((await page.locator('.contribution-activity').innerText()).includes('not yet used in fitting or matching'), 'status shows retained pending mode and real expiry');
    check(problems.length === 0, `DR-P flow has no page errors (${problems.join('; ')})`);
    return { summary };
  } finally {
    await close(session);
  }
}

async function requiredFields() {
  const session = await open(VIEWPORTS.desktop);
  const { page, problems } = session;
  const xm1 = options.body === 'fujifilm/x-m1';
  try {
    await page.goto(`${options.origin}/contribute`);
    await page.getByRole('heading', { name: 'Help build looks', exact: true }).waitFor();
    // An unreadable dynamic range makes the control a required declaration.
    let jpeg;
    try {
      jpeg = await renderWithTag('render-missing-dynamic-range', 0x1403, 0x9999);
    } catch (error) {
      console.log(`ok required-fields: the JPEG has no dynamic range tag, so it is already unreadable (${error.message})`);
      jpeg = options.jpeg;
    }
    await page.setInputFiles('.drop-zone input[type=file]:not([webkitdirectory])', [options.raw, jpeg]);
    await page.getByRole('heading', { name: /^\d+ pairs? found$/ }).waitFor({ timeout: 120_000 });
    const gate = page.locator('.required-fields');
    await gate.waitFor({ timeout: 120_000 });
    await page.locator('.unmapped-controls select[data-key="dynamic_range"]').waitFor({ timeout: 30_000 });
    const gateText = await gate.innerText();
    check(/dynamic range/i.test(gateText), `required-fields: the gate names dynamic range (${JSON.stringify(gateText)})`);
    check(gateText.includes('DR100, DR200, DR400'), 'required-fields: the gate names the dynamic range choices');
    const process = page.getByRole('button', { name: 'Process locally', exact: true });
    check(await process.isDisabled(), 'required-fields: Process is disabled while dynamic range is missing');
    const progress = page.getByRole('navigation', { name: 'Progress' });
    for (const name of ['Process', 'Review', 'Send']) {
      check(
        await progress.getByRole('button', { name, exact: true }).isDisabled(),
        `required-fields: the ${name} step stays unreachable`,
      );
    }
    const dynamicRange = page.locator('.unmapped-controls select[data-key="dynamic_range"]');
    check(await dynamicRange.count() === 1, 'required-fields: dynamic range is a dropdown');
    const dynamicChoices = await dynamicRange.locator('option').evaluateAll((options) =>
      options.filter((option) => option.value !== '').map((option) => option.textContent.trim()),
    );
    check(
      JSON.stringify(dynamicChoices) === JSON.stringify(['DR100', 'DR200', 'DR400']),
      `required-fields: dynamic range offers DR100, DR200 and DR400 (${JSON.stringify(dynamicChoices)})`,
    );
    const whiteBalance = page.locator('.unmapped-controls select[data-key="white_balance"]');
    if (xm1) {
      check(await whiteBalance.count() === 1, 'required-fields: X-M1 white balance is an unmapped dropdown');
    }
    if (await whiteBalance.count()) {
      const whiteChoices = await whiteBalance.locator('option').evaluateAll((options) =>
        options.filter((option) => option.value !== '').map((option) => option.textContent.trim()),
      );
      check(whiteChoices.includes('Auto'), `required-fields: white balance offers Auto (${JSON.stringify(whiteChoices)})`);
    }
    const shiftRed = page.locator('.unmapped-controls input[data-key="wb_shift_r"]');
    if (xm1) {
      check(await shiftRed.count() === 1, 'required-fields: X-M1 WB shift R is an unmapped number input');
    }
    if (await shiftRed.count()) {
      check(await shiftRed.inputValue() === '', 'required-fields: WB shift R starts empty');
      check(await shiftRed.getAttribute('placeholder') === '0', 'required-fields: WB shift R shows 0 as a placeholder');
      check(await shiftRed.getAttribute('min') === '-9' && await shiftRed.getAttribute('max') === '9', 'required-fields: WB shift R is bounded -9..9');
    }
    const shiftBlue = page.locator('.unmapped-controls input[data-key="wb_shift_b"]');
    if (xm1) {
      check(await shiftBlue.count() === 1, 'required-fields: X-M1 WB shift B is an unmapped number input');
    }
    if (await shiftBlue.count()) {
      check(await shiftBlue.inputValue() === '', 'required-fields: WB shift B starts empty');
      check(await shiftBlue.getAttribute('placeholder') === '0', 'required-fields: WB shift B shows 0 as a placeholder');
      check(await shiftBlue.getAttribute('min') === '-9' && await shiftBlue.getAttribute('max') === '9', 'required-fields: WB shift B is bounded -9..9');
    }
    await dynamicRange.evaluate((select) => { select.size = select.options.length; });
    if (await whiteBalance.count()) {
      await whiteBalance.evaluate((select) => { select.size = select.options.length; });
    }
    await page.screenshot({ path: `${options.out}/required-fields-choices.png`, fullPage: true });
    await dynamicRange.evaluate((select) => { select.size = 0; });
    if (await whiteBalance.count()) {
      await whiteBalance.evaluate((select) => { select.size = 0; });
    }
    await page.screenshot({ path: `${options.out}/required-fields-blocked.png`, fullPage: true });
    const field = gate.locator('[data-key="dynamic_range"]');
    const controlsId = await field.getAttribute('aria-controls');
    await field.click();
    await page.waitForFunction(() => document.activeElement?.id?.startsWith('unmapped-'));
    const focused = await page.evaluate(() => document.activeElement.id);
    check(focused === controlsId, `required-fields: the missing field is focused (${focused} vs ${controlsId})`);
    if (await whiteBalance.count()) await whiteBalance.selectOption({ label: 'Auto' });
    await dynamicRange.selectOption({ label: 'DR200' });
    if (await shiftRed.count()) {
      await shiftRed.fill('0');
      await shiftRed.blur();
    }
    if (await shiftBlue.count()) {
      await shiftBlue.fill('0');
      await shiftBlue.blur();
    }
    const unmappedFields = page.locator('.unmapped-controls .menu-setting');
    for (let index = 0; index < await unmappedFields.count(); index += 1) {
      const control = unmappedFields.nth(index);
      const key = await control.locator('[data-key]').getAttribute('data-key');
      if (['white_balance', 'dynamic_range', 'wb_shift_r', 'wb_shift_b'].includes(key)) continue;
      await fillControl(control);
    }
    await gate.waitFor({ state: 'detached', timeout: 30_000 });
    check(!(await process.isDisabled()), 'required-fields: filling the value enables Process');
    if (await shiftRed.count()) {
      await shiftRed.fill('');
      await shiftRed.blur();
      await gate.waitFor({ timeout: 30_000 });
      check((await gate.innerText()).includes('WB shift R'), 'required-fields: clearing WB shift R removes its step');
      await shiftRed.fill('0');
      await shiftRed.blur();
      await gate.waitFor({ state: 'detached', timeout: 30_000 });
    }
    await page.locator('summary:has-text("Setting sources")').click();
    if (xm1) {
      const exposure = page.locator('.batch-editor input[data-key="exposure_compensation"]');
      check(await exposure.count() === 1, 'required-fields: X-M1 exposure compensation is a number input');
      const savedExposure = await exposure.inputValue();
      await exposure.fill('');
      await exposure.blur();
      await page.waitForFunction(
        (expected) => document.querySelector('input[data-key="exposure_compensation"]')?.value === expected,
        savedExposure,
        { timeout: 30_000 },
      );
      check(await exposure.inputValue() === savedExposure, 'required-fields: clearing a read setting restores its value');
      check(await gate.count() === 0, 'required-fields: clearing a read setting does not open the gate');
      await exposure.fill('');
      await exposure.pressSequentially('-0.333333');
      await exposure.blur();
      await page.waitForFunction(
        () => document.querySelector('input[data-key="exposure_compensation"]')?.value === '-0.333333',
        null,
        { timeout: 30_000 },
      );
      check(await exposure.inputValue() === '-0.333333', 'required-fields: typing a negative third stop keeps its sign');
      await gate.waitFor({ state: 'detached', timeout: 30_000 });
    }
    const sources = await page.locator('.setting-sources').innerText();
    if (await whiteBalance.count()) {
      check(sources.includes('white_balance = 0'), `required-fields: choosing Auto writes white_balance=0 (${JSON.stringify(sources)})`);
    }
    check(sources.includes('dynamic_range = 1'), `required-fields: choosing DR200 writes dynamic_range=1 (${JSON.stringify(sources)})`);
    if (await shiftRed.count()) {
      check(sources.includes('wb_shift_r = 0'), 'required-fields: WB shift R writes wb_shift_r=0');
    }
    if (await shiftBlue.count()) {
      check(sources.includes('wb_shift_b = 0'), 'required-fields: WB shift B writes wb_shift_b=0');
    }
    if (xm1) {
      check(sources.includes('exposure_compensation = -1'), `required-fields: negative third stop writes its step (${JSON.stringify(sources)})`);
    }
    await page.screenshot({ path: `${options.out}/required-fields-ready.png`, fullPage: true });
    await process.click();
    await page.getByRole('heading', { name: /Review what/ }).waitFor({ timeout: 900_000 });
    await page.screenshot({ path: `${options.out}/required-fields-processed.png`, fullPage: true });
    await progress.getByRole('button', { name: 'Check groups', exact: true }).click();
    await page.locator('summary:has-text("Technical settings editor")').click();
    const textarea = page.getByLabel('Settings (key=step, one per line)', { exact: true });
    const controlsText = await textarea.inputValue();
    check(controlsText.includes('dynamic_range=1'), 'required-fields: the technical editor holds the declared value');
    await textarea.fill(controlsText.replace('dynamic_range=1', 'dynamic_range=200'));
    await gate.waitFor({ timeout: 30_000 });
    check((await gate.innerText()).includes('Dynamic range'), 'required-fields: an invalid technical value is named');
    await page.waitForTimeout(1000);
    await page.reload();
    await page.getByRole('heading', { name: /Check the groups/ }).waitFor({ timeout: 120_000 });
    await gate.waitFor({ timeout: 120_000 });
    await page.waitForFunction(
      () => document.querySelectorAll('.stepper .step-item')[1]?.getAttribute('aria-current') === 'step',
      null,
      { timeout: 30_000 },
    );
    check(await process.isDisabled(), 'required-fields: a restored invalid draft disables Process');
    check(
      await page.locator('button:has-text("Continue to send")').isDisabled(),
      'required-fields: a restored invalid draft gates Continue to send',
    );
    for (const name of ['Review', 'Send']) {
      check(
        await progress.getByRole('button', { name, exact: true }).isDisabled(),
        `required-fields: a restored invalid draft keeps ${name} unreachable`,
      );
    }
    await page.screenshot({ path: `${options.out}/required-fields-restored-invalid.png`, fullPage: true });
    const camera = page.getByRole('textbox', { name: 'Camera', exact: true });
    await camera.fill('fujifilm/x-t5');
    await camera.blur();
    await page.locator('.notice').filter({ hasText: /Camera settings loaded|Camera found, but these files do not give its settings/ }).first().waitFor({ timeout: 120_000 });
    await page.waitForTimeout(1000);
    await page.reload();
    await page.getByRole('heading', { name: /Check the groups/ }).waitFor({ timeout: 120_000 });
    await page.getByRole('textbox', { name: 'Camera', exact: true }).waitFor({ timeout: 30_000 });
    check(
      await page.getByRole('textbox', { name: 'Camera', exact: true }).inputValue() === 'fujifilm/x-t5',
      'required-fields: a hand-chosen camera survives restoration',
    );
    const restoredGate = page.locator('.required-fields');
    if (await restoredGate.count()) {
      check(
        !(await restoredGate.innerText()).includes('settings did not load'),
        'required-fields: a restored hand-chosen camera loads its schema',
      );
    }
    await page.screenshot({ path: `${options.out}/required-fields-restored-camera.png`, fullPage: true });
    check(problems.length === 0, `required-fields: no page errors (${problems.join('; ')})`);
    return { gate: gateText, field: focused, choices: dynamicChoices };
  } catch (error) {
    await page.screenshot({ path: `${options.out}/required-fields-failed.png`, fullPage: true }).catch(() => {});
    console.error(`required-fields page state: ${await page.locator('body').innerText()}`);
    throw error;
  } finally {
    await close(session);
  }
}

async function verifyContributionPayload(size, summary) {
  const log = `${options.out}/verify-payload-${size}.txt`;
  const state = `${options.out}/verify-state-${size}-${randomUUID()}.json`;
  const snapshot = `${options.out}/verification-data-${size}`;
  const response = await fetch(`${options.origin}/data/bodies/${options.body}.json`);
  if (!response.ok) throw new Error(`Cannot load verification camera: HTTP ${response.status}`);
  const { id, make, model, exif_aliases, kind, capabilities, status, mapping_status, schema } = await response.json();
  const entity = { id, make, model, exif_aliases, kind, capabilities, status, mapping_status };
  const filename = id.replace('/', '-');
  await mkdir(`${snapshot}/bodies`, { recursive: true });
  await writeFile(`${snapshot}/bodies/${filename}.body.yaml`, JSON.stringify(entity));
  await writeFile(`${snapshot}/bodies/${filename}.yaml`, schema);
  await cp(`${options.state}/community`, `${snapshot}/community`, { recursive: true });
  // The HAR now carries a camera confirmation and a moderator decision, so the
  // verifier needs the documented manual catalog to resolve the camera.
  await cp(`${REPO_ROOT}/data/manuals`, `${snapshot}/manuals`, { recursive: true });
  const args = [
    'verify-payload',
    '--seeds', summary.seeds,
    '--har', `${options.out}/session-${size}.har`,
    '--module', options['verify-module'],
    '--origin', options.origin,
    '--rp-id', new URL(options.origin).hostname,
    '--data', snapshot,
    '--kind', 'library',
    '--intent', 'native',
    ...(summary.monochrome_authorized ? ['--monochrome-authorization', 'model-development-180-days'] : []),
    ...(summary.declarations ?? []).flatMap((key) => ['--declare-setting', `${key}=0`]),
    '--pow-memory-kib', '8',
    '--pow-iterations', '1',
    '--pow-difficulty', '0',
    '--state', state,
    ...(summary.files ?? [options.raw, options.jpeg]),
  ];
  try {
    const output = execFileSync(options.verifier, args, { cwd: REPO_ROOT, encoding: 'utf8' });
    await writeFile(log, output);
    summary.verification = { log, state, snapshot };
    check(true, `${size}: restored upload passes verify-payload`);
  } catch (error) {
    const output = [error.stdout, error.stderr, error.message].filter(Boolean).map(String).join('\n');
    await writeFile(log, output);
    throw new Error(`${size}: restored upload failed verify-payload; see ${log}`, { cause: error });
  }
}

async function patchHar(path, bodies) {
  const har = JSON.parse(await readFile(path, 'utf8'));
  let patched = 0;
  for (const entry of har.log.entries) {
    const list = bodies.get(`${entry.request.method} ${entry.request.url}`);
    const body = list?.shift();
    if (!body) {
      continue;
    }
    entry.request.postData = {
      mimeType: entry.request.postData?.mimeType ?? 'application/octet-stream',
      text: body,
      encoding: 'base64',
    };
    patched += 1;
  }
  await writeFile(path, JSON.stringify(har));
  console.log(`ok ${path}: ${patched} request bodies recorded`);
}

async function pages() {
  const seed = '32f39504de81195703a8418531a00420bec6efbd0edb4361ddc995f3e4640ee4';
  for (const [size, viewport] of Object.entries(VIEWPORTS)) {
    const session = await open(viewport);
    const { page } = session;
    if (session.authenticator) await session.authenticator.cdp.send('Network.setCacheDisabled', { cacheDisabled: true });
    try {
      const catalog = await (await page.request.get(`${options.origin}/data/index.json`)).json();
      const cameras = catalog.bodies.filter(body => body.kind === 'camera');
      const publishedLooks = catalog.looks.filter(look => (look.visibility === undefined || look.visibility === 'public') && look.versions.length > 0);
      const firstLook = publishedLooks[0];
      check(Boolean(firstLook), `${size}: the catalog publishes a look`);
      const firstLookPattern = new RegExp(`^Simulated: ${firstLook.name.replace(/[.*+?^${}()|[\]\\]/g, '\\$&')}`);
      const menuNames = {
        provia: 'PROVIA / Standard', velvia: 'Velvia / Vivid', astia: 'ASTIA / Soft',
        classic_chrome: 'Classic Chrome', classic_negative: 'Classic Negative',
        pro_neg_hi: 'PRO Neg. Hi', pro_neg_std: 'PRO Neg. Std', eterna: 'ETERNA / Cinema',
        eterna_bleach_bypass: 'ETERNA Bleach Bypass', acros: 'ACROS',
        acros_ye: 'ACROS + Ye Filter', acros_r: 'ACROS + R Filter', acros_g: 'ACROS + G Filter',
        monochrome: 'Monochrome', monochrome_ye: 'Monochrome + Ye Filter',
        monochrome_r: 'Monochrome + R Filter', monochrome_g: 'Monochrome + G Filter', sepia: 'Sepia',
      };
      const capabilityWords = {
        native_prediction: 'camera response',
        controls_matching: 'settings and controls',
        cross_body_admission: 'cross-camera agreement',
      };
      const productionWanted = options.wanted ? JSON.parse(await readFile(options.wanted, 'utf8')) : null;
      const bodyPages = new Map();
      const sampleRequests = [];
      const sampledLooks = new Set();
      for (const camera of cameras) {
        const bodyPage = await (await page.request.get(`${options.origin}/data/bodies/${camera.id}.json`)).json();
        bodyPages.set(camera.id, bodyPage);
        const card = bodyPage.native_looks.find(look => look.sim_key !== look.look) ?? bodyPage.native_looks[0];
        sampledLooks.add(card.look);
        sampleRequests.push({
          origin: 'pre_candidate',
          subject: {
            kind: 'body_realization',
            realization: { body: camera.id, epoch: card.epoch, native_sim: card.sim_key },
          },
          capability: 'native_prediction',
          kind: 'missing_independent_captures',
          detail: `Add independent RAW captures with their in-camera JPEGs for ${camera.make} ${camera.model}.`,
          observed_groups: 1,
        });
      }
      const familyLook = [...sampledLooks][0] ?? publishedLooks[0].slug;
      sampleRequests.push({
        origin: 'pre_candidate',
        subject: { kind: 'shared_family', family: familyLook },
        capability: 'native_prediction',
        kind: 'missing_independent_captures',
        detail: 'Family-wide independent captures are needed.',
        observed_groups: 2,
      });
      const wanted = productionWanted ?? { bounties: [], evidence_requests: sampleRequests };
      await page.route('**/bounties.json', route => route.fulfill({ json: wanted }));
      await page.goto(`${options.origin}/help/passkeys`);
      await page.waitForSelector('h1');
      await page.screenshot({ path: `${options.out}/passkeys-${size}.png`, fullPage: true });

      await page.goto(`${options.origin}/pattern/${seed}`);
      await page.waitForSelector('canvas');
      await page.waitForTimeout(1000);
      await page.screenshot({ path: `${options.out}/pattern-${size}.png` });

      for (const route of ['/', '/looks', '/compare', '/match', '/cameras', '/contribute', '/contribute/wanted', '/me', '/developers', '/developers/pipelines', '/community', '/community/propose', '/community/log', '/review', '/about/how-it-works', '/about/privacy']) {
        await page.goto(`${options.origin}${route}`);
        if (route === '/review') await page.getByText('This area is for community moderators.', { exact: true }).waitFor();
        else await page.waitForSelector('h1');
        check(await page.locator('header.site-header').isVisible(), `${size}: ${route} has the shared shell`);
        check(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), `${size}: ${route} fits the viewport`);
      }
      await page.goto(`${options.origin}/contribute/wanted`);
      await page.getByRole('heading', { name: 'Where things stand', exact: true }).waitFor();
      await page.locator('#where-things-stand .stand-card').first().waitFor({ timeout: 120_000 });
      await page.locator('.wanted-grid .wanted-card').first().waitFor({ timeout: 120_000 });
      const lookOf = request => {
        if (request.subject.kind === 'shared_family') return request.subject.family;
        const realization = request.subject.realization;
        const pageBody = bodyPages.get(realization.body);
        return pageBody?.native_looks.find(card => card.epoch === realization.epoch && card.sim_key === realization.native_sim)?.look;
      };
      const labelFor = request => {
        const look = lookOf(request);
        if (request.subject.kind === 'shared_family') {
          const slug = request.subject.family;
          return catalog.looks.find(candidate => candidate.slug === slug)?.name
            ?? menuNames[slug] ?? menuNames[slug.replaceAll('-', '_')] ?? slug.replaceAll('-', ' ');
        }
        const sim = request.subject.realization.native_sim;
        return catalog.looks.find(candidate => candidate.slug === look)?.name
          ?? menuNames[sim] ?? sim.replaceAll('_', ' ');
      };
      const cameraName = id => {
        const camera = cameras.find(camera => camera.id === id);
        return camera ? `${camera.make} ${camera.model}` : id;
      };
      const observedLine = groups => groups === 1 ? '1 independent group observed so far.' : `${groups} independent groups observed so far.`;
      const needKeyOf = request => {
        const origin = request.origin === 'report' ? `report:${request.report}` : request.origin;
        return `${lookOf(request)}\u0000${request.capability}\u0000${request.kind}\u0000${origin}`;
      };
      const familyNeedsByKey = new Map();
      const bodyNeedsByKey = new Map();
      for (const request of wanted.evidence_requests) {
        const look = lookOf(request);
        check(Boolean(look), `${size}: every wanted request resolves its look`);
        if (request.subject.kind !== 'shared_family') continue;
        const key = needKeyOf(request);
        const entry = familyNeedsByKey.get(key) ?? {
          look,
          label: labelFor(request),
          capability: capabilityWords[request.capability] ?? request.capability,
          anyCamera: true,
          cameras: new Set(),
          detail: request.detail,
          observed: request.observed_groups,
        };
        familyNeedsByKey.set(key, entry);
      }
      for (const request of wanted.evidence_requests) {
        if (request.subject.kind !== 'body_realization') continue;
        const key = needKeyOf(request);
        const body = request.subject.realization.body;
        const family = familyNeedsByKey.get(key);
        if (family) {
          family.cameras.add(body);
          continue;
        }
        const bodyKey = `${key}\u0000${body}`;
        const entry = bodyNeedsByKey.get(bodyKey) ?? {
          look: lookOf(request),
          label: labelFor(request),
          capability: capabilityWords[request.capability] ?? request.capability,
          anyCamera: false,
          cameras: new Set([body]),
          detail: request.detail,
          observed: request.observed_groups,
        };
        bodyNeedsByKey.set(bodyKey, entry);
      }
      const needs = [...bodyNeedsByKey.values(), ...familyNeedsByKey.values()];
      const familyNeeds = [...familyNeedsByKey.values()];
      const needsFor = camera => [...bodyNeedsByKey.values()].filter(need => need.cameras.has(camera.id));
      const standText = await page.locator('#where-things-stand').textContent();
      for (const camera of cameras) {
        const name = `${camera.make} ${camera.model}`;
        const card = page.getByRole('article').filter({ has: page.getByRole('heading', { name, exact: true }) });
        check(await card.count() === 1, `${size}: where things stand lists ${name}`);
        const text = await card.textContent();
        for (const need of needsFor(camera)) {
          check(text.includes(`${need.label}: `), `${size}: where things stand labels the request with the look name for ${name}`);
          check(text.includes(need.detail), `${size}: where things stand names the open request for ${name}`);
          if (need.observed !== undefined) check(text.includes(observedLine(need.observed)), `${size}: where things stand shows observed groups for ${name}`);
        }
      }
      const family = page.locator('#where-things-stand .stand-family');
      check(await family.count() === (familyNeeds.length > 0 ? 1 : 0), `${size}: family needs are grouped once`);
      if (familyNeeds.length > 0) {
        check(await family.locator('li').count() === familyNeeds.length, `${size}: where things stand shows one entry per look and need`);
        const familyText = await family.textContent();
        for (const need of familyNeeds) {
          check(familyText.includes(need.label), `${size}: family block names ${need.label}`);
          check(familyText.includes(need.detail), `${size}: family block names the request for ${need.label}`);
          for (const id of need.cameras) check(familyText.includes(cameraName(id)), `${size}: family block names ${cameraName(id)}`);
        }
      }
      for (const request of wanted.evidence_requests) {
        if (request.subject.kind !== 'body_realization') continue;
        const key = needKeyOf(request);
        const body = request.subject.realization.body;
        const family = familyNeedsByKey.get(key);
        const need = family ?? bodyNeedsByKey.get(`${key}\u0000${body}`);
        const occurrences = standText.split(request.detail).length - 1;
        const expected = family ? 0 : (request.detail === need.detail ? 1 : 0);
        check(occurrences === expected, `${size}: where things stand shows a body request once, or not at all when merged`);
        if (!productionWanted) {
          const rawKey = request.subject.realization.native_sim;
          if (!need.label.includes(rawKey)) check(!standText.includes(rawKey), `${size}: where things stand hides the raw setting key`);
        }
      }
      const cards = page.locator('.wanted-grid .wanted-card');
      const openBounties = wanted.bounties.filter(bounty => bounty.status === 'open').length;
      check(await cards.count() === needs.length + openBounties, `${size}: wanted shots show one card per look and need`);
      for (const need of needs) {
        const matches = [];
        for (let index = 0; index < await cards.count(); index += 1) {
          const card = cards.nth(index);
          const heading = await card.locator('h2').textContent();
          if (!heading.includes(`Help measure ${need.capability} for ${need.label}`)) continue;
          const text = await card.textContent();
          if (!text.includes(need.detail)) continue;
          if (![...need.cameras].every(id => text.includes(cameraName(id)))) continue;
          if (need.anyCamera && !text.includes('any camera with this look')) continue;
          matches.push(card);
        }
        const scope = need.cameras.size > 0 ? ` on ${[...need.cameras].map(cameraName).join(', ')}` : ' for any camera';
        check(matches.length === 1, `${size}: one wanted card for ${need.label}${scope}`);
      }
      await page.screenshot({ path: `${options.out}/wanted-${size}.png`, fullPage: true });
      await page.screenshot({ path: `${options.out}/where-things-stand-${size}.png`, fullPage: true });
      await page.unroute('**/bounties.json');
      await page.route('**/bounties.json', route => route.fulfill({ json: { bounties: [], evidence_requests: [] } }));
      await page.goto(`${options.origin}/contribute/wanted`);
      await page.getByText('No open requests right now. You can still share photos you already have.', { exact: true }).waitFor();
      check(await page.getByRole('heading', { name: 'Where things stand', exact: true }).isVisible(), `${size}: where things stand renders with no open requests`);
      await page.unroute('**/bounties.json');
      await page.goto(`${options.origin}/looks`);
      await page.getByRole('button', { name: firstLookPattern }).click();
      await page.locator('main canvas').first().waitFor({ state: 'visible', timeout: 120_000 });
      check(await page.getByRole('slider', { name: 'Comparison divider' }).count() === 0, `${size}: a look opens as a single preview`);
      const overview = page.getByRole('tab', { name: 'Overview', exact: true });
      await overview.focus();
      await page.keyboard.press('ArrowRight');
      check(await page.getByRole('tab', { name: 'Measurements', exact: true }).getAttribute('aria-selected') === 'true', `${size}: arrow key opens measurements`);
      await page.keyboard.press('End');
      check(await page.getByRole('tab', { name: 'History', exact: true }).getAttribute('aria-selected') === 'true', `${size}: End opens history`);
      await page.keyboard.press('Home');
      check(await overview.getAttribute('aria-selected') === 'true', `${size}: Home returns to overview`);
      check(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), `${size}: look viewer fits the viewport`);
      await page.screenshot({ path: `${options.out}/look-viewer-${size}.png`, fullPage: true });
      const publishedVersion = await page.getByLabel('Published version').locator('option').first().getAttribute('value');
      await page.goto(`${options.origin}/looks/${firstLook.slug}?version=99.0.0`);
      await page.locator('main [role=alert]:visible').first().waitFor();
      check(await page.locator('main canvas:visible').evaluateAll(canvases => canvases.every(canvas => canvas.getContext('2d').getImageData(0, 0, 1, 1).data[3] === 0)), `${size}: an unavailable pinned version never shows the latest preview`);
      check(await page.getByRole('heading', { name: 'Get this look on your camera', exact: true }).count() === 0, `${size}: an unknown pinned version offers no match section`);
      check(await page.getByRole('link', { name: 'Find my settings', exact: true }).count() === 0, `${size}: an unknown pinned version offers no match link`);
      check(await page.getByRole('button', { name: 'Download the firmware card (.LLK)', exact: true }).count() === 0, `${size}: an unknown pinned version offers no card download`);
      await page.getByRole('tab', { name: 'Measurements', exact: true }).click();
      await page.locator('[role=tabpanel] [role=alert]:visible').first().waitFor();
      await page.getByRole('tab', { name: 'History', exact: true }).click();
      await page.getByLabel('Published version').selectOption(publishedVersion);
      await page.waitForURL(url => url.searchParams.get('version') === publishedVersion);
      check(new URL(page.url()).searchParams.get('version') === publishedVersion, `${size}: History version selection updates the shareable URL`);
      const selectedSummary = firstLook.selected;
      const selectedVersion = selectedSummary
        ? firstLook.versions.find(entry => entry.version === selectedSummary.version)
        : firstLook.versions.find(entry => entry.version === publishedVersion);
      if (selectedVersion && selectedVersion.version !== publishedVersion) {
        await page.getByLabel('Published version').selectOption(selectedVersion.version);
        await page.waitForURL(url => url.searchParams.get('version') === selectedVersion.version);
      }
      const displayVersion = selectedVersion?.version ?? publishedVersion;
      const manifest = await (await page.request.get(`${options.origin}/data/looks/${firstLook.slug}/${displayVersion}/manifest.json`)).json();
      const artifactTable = page.locator('table.data-table').filter({ hasText: `Artifacts in version ${displayVersion}` });
      await artifactTable.waitFor();
      const artifactStatuses = await artifactTable.locator('tbody tr').evaluateAll(rows => rows.map(row => ({
        name: row.querySelector('th')?.textContent?.trim(),
        status: row.querySelector('td:last-child')?.textContent?.trim(),
      })));
      for (const artifact of manifest.artifacts) {
        const row = artifactStatuses.find(entry => entry.name === artifact.name);
        check(Boolean(row), `${size}: the artifact table lists ${artifact.name}`);
        if (!row) continue;
        if (artifact.name === 'card.llk' || artifact.name === 'release.json') {
          check(row.status === 'not downloaded for this view', `${size}: browsing does not claim ${artifact.name} was verified`);
        }
        if (artifact.name === 'look.looklab' || artifact.name === 'preview.lut33') {
          check(row.status === 'matches version manifest', `${size}: browsing verifies ${artifact.name}`);
        }
      }
      await page.getByRole('tab', { name: 'Overview', exact: true }).click();
      await page.locator('main canvas:visible').first().waitFor();
      const currentVersion = selectedSummary
        && selectedSummary.applicability?.state === 'current'
        && selectedVersion
        && selectedVersion.applicability?.state === 'current'
        && (selectedVersion.eligibility_status === undefined || selectedVersion.eligibility_status === 'eligible');
      const reportCurrent = Boolean(firstLook.head?.report)
        && (catalog.reports ?? []).some(entry => entry.report === firstLook.head.report && entry.applicability?.state === 'current');
      const targetProof = firstLook.kind === 'native_family'
        ? Boolean(firstLook.head
            && firstLook.head.version === selectedSummary?.version
            && firstLook.head.applicability?.state === 'current'
            && (reportCurrent || (firstLook.head.source_limited && !firstLook.head.report)))
        : Boolean(selectedSummary?.eligibility
            && (catalog.eligibility ?? []).some(entry => entry.id === selectedSummary.eligibility && entry.status === 'eligible'));
      const newOutputs = Boolean(selectedSummary && selectedVersion && currentVersion && targetProof && selectedVersion.matchable);
      const cardOutputs = newOutputs && Boolean(selectedVersion?.card_eligible);
      const qualified = newOutputs
        && !selectedVersion?.approximated
        && selectedVersion.support !== 'early_estimate'
        && (firstLook.kind === 'native_family' ? reportCurrent : true);
      const expectedScope = newOutputs ? (qualified ? 'Measured for these settings' : 'Experimental') : 'Not checked';
      check(await page.getByText(expectedScope, { exact: true }).count() >= 1, `${size}: ${displayVersion} is labelled ${expectedScope}`);
      if (newOutputs) {
        check(await page.getByRole('link', { name: 'Find my settings', exact: true }).count() === 1, `${size}: an eligible version offers matching`);
      } else {
        check(await page.getByRole('link', { name: 'Find my settings', exact: true }).count() === 0, `${size}: an unassessed version offers no matching`);
      }
      if (cardOutputs) {
        check(await page.getByRole('button', { name: 'Download the firmware card (.LLK)', exact: true }).count() === 1, `${size}: an eligible target offers its card`);
        const cardStem = firstLook.slug.replace(/[^a-z0-9]/gi, '').toUpperCase().slice(0, 8) || 'LOOK';
        const expectedCardName = `${cardStem}.LLK`;
        check(await page.getByText(`File name: ${expectedCardName}`, { exact: true }).count() === 1, `${size}: the card shows its 8.3 file name`);
        if (selectedVersion.support === 'early_estimate') {
          check(await page.getByText(/This card is experimental/).count() >= 1, `${size}: an early-estimate card stays labelled experimental`);
        }
        const cardPath = `**/data/looks/${firstLook.slug}/${displayVersion}/card.llk`;
        await page.route(cardPath, route => route.fulfill({ status: 503, body: 'Unavailable for this browser check' }));
        await page.getByRole('button', { name: 'Download the firmware card (.LLK)', exact: true }).click();
        await page.locator('main [role=alert]').filter({ hasText: /card\.llk|HTTP 503/i }).waitFor();
        await page.unroute(cardPath);
        const [download] = await Promise.all([
          page.waitForEvent('download'),
          page.getByRole('button', { name: 'Download the firmware card (.LLK)', exact: true }).click(),
        ]);
        check(download.suggestedFilename() === expectedCardName, `${size}: the card download uses ${expectedCardName}`);
      } else {
        check(await page.getByRole('button', { name: 'Download the firmware card (.LLK)', exact: true }).count() === 0, `${size}: an unassessed version offers no card`);
      }
      const historicalVersion = firstLook.versions.find(entry => entry.version !== selectedSummary?.version);
      if (historicalVersion) {
        await page.goto(`${options.origin}/looks/${firstLook.slug}?version=${historicalVersion.version}`);
        await page.locator('main canvas:visible').first().waitFor();
        check(await page.getByText('Not checked', { exact: true }).count() >= 1, `${size}: a historical version is labelled not checked`);
        check(await page.getByRole('link', { name: 'Find my settings', exact: true }).count() === 0, `${size}: a historical version offers no matching`);
        check(await page.getByRole('button', { name: 'Download the firmware card (.LLK)', exact: true }).count() === 0, `${size}: a historical version offers no card`);
      }
      const publicLooks = catalog.looks.filter(look => look.visibility === undefined || look.visibility === 'public');
      const builtInPublished = cameras.some(camera => camera.looks.some(slug => publishedLooks.some(look => look.slug === slug)));
      for (const theme of ['dark', 'light']) {
        await page.emulateMedia({ colorScheme: theme });
        for (const [name, route] of [['home', '/'], ['looks', '/looks'], ['look', `/looks/${firstLook.slug}`], ['cameras', '/cameras'], ['camera', '/cameras/fujifilm/x-t5']]) {
          await page.goto(`${options.origin}${route}`);
          await page.waitForSelector('h1');
          const imageExpected = !((name === 'cameras' || name === 'camera') && !builtInPublished);
          if (imageExpected) {
            await page.locator('main canvas').first().waitFor({ state: 'visible', timeout: 120_000 });
            for (let top = 0; top < await page.evaluate(() => document.documentElement.scrollHeight); top += viewport.height) {
              await page.evaluate(top => window.scrollTo(0, top), top);
              await page.waitForFunction(() => Array.from(document.querySelectorAll('main canvas')).filter(canvas => {
                const box = canvas.getBoundingClientRect();
                return box.width > 0 && box.height > 0 && box.bottom > 0 && box.top < innerHeight;
              }).every(canvas => canvas.getContext('2d').getImageData(0, 0, 1, 1).data[3] === 255), null, { timeout: 120_000 });
            }
          }
          check(await page.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth), `${size}: ${theme} ${name} fits the viewport after photos load`);
          if (name === 'home' || name === 'looks') {
            check(await page.getByRole('button', { name: /Synthetic Match Case/ }).count() === 0, `${size}: ${name} excludes test fixture looks`);
          }
          if (imageExpected) {
            const glance = await page.evaluate(() => {
              const visible = element => {
                const box = element.getBoundingClientRect();
                return box.width > 0 && box.height > 0;
              };
              const top = selector => {
                const element = Array.from(document.querySelectorAll(selector)).find(visible);
                return element ? element.getBoundingClientRect().top + window.scrollY : null;
              };
              return { image: top('main canvas'), plot: top('main .plot'), table: top('main table') };
            });
            check(glance.image !== null, `${size}: ${theme} ${name} shows an image at the glance level`);
            check(glance.plot === null || glance.plot > glance.image, `${size}: ${theme} ${name} keeps plots below the glance image`);
            check(glance.table === null || glance.table > glance.image, `${size}: ${theme} ${name} keeps tables below the glance image`);
          }
          if (name === 'look' || name === 'camera') {
            await page.getByRole('heading', { name: 'Recipes others use', exact: true }).waitFor({ state: 'visible', timeout: 120_000 });
            check(await page.getByRole('heading', { name: 'Recipes others use', exact: true }).isVisible(), `${size}: ${theme} ${name} shows the recipe leaderboard`);
          }
          if (name === 'home') {
            check(await page.getByRole('group', { name: 'Comparison view', exact: true }).count() === 0, `${size}: ${theme} home hides view-mode controls`);
            check(await page.getByRole('group', { name: 'Image surround', exact: true }).count() === 0, `${size}: ${theme} home hides surround controls`);
            check(await page.getByRole('slider', { name: 'Comparison divider', exact: true }).count() === 1, `${size}: ${theme} home retains the split divider`);
            const index = await (await page.request.get(`${options.origin}/data/index.json`)).json();
            const baseline = index.reference_preview ? 'Neutral' : publicLooks[0].name;
            const initialLook = index.reference_preview ? publicLooks[0] : (publicLooks[1] ?? publicLooks[0]);
            const hero = page.getByRole('figure').filter({ has: page.getByRole('slider', { name: 'Comparison divider', exact: true }) });
            check(await hero.getByRole('img', { name: `Simulated: ${baseline}`, exact: true }).count() > 0, `${size}: ${theme} hero uses its published baseline or the older-index fallback`);
            check(await page.getByRole('button', { name: initialLook.name, exact: true }).getAttribute('aria-pressed') === 'true', `${size}: ${theme} hero starts with the expected right-hand look`);
            const chip = publicLooks.at(-1);
            await page.getByRole('button', { name: chip.name, exact: true }).click();
            await hero.getByRole('img', { name: `Simulated: ${chip.name}`, exact: true }).first().waitFor();
            check(await hero.getByRole('img', { name: `Simulated: ${baseline}`, exact: true }).count() > 0, `${size}: ${theme} switching chips retains the left baseline`);
            await page.getByRole('button', { name: initialLook.name, exact: true }).click();
            await hero.getByRole('img', { name: `Simulated: ${initialLook.name}`, exact: true }).first().waitFor();
          } else if (name === 'look') {
            check(await page.getByRole('group', { name: 'Image surround', exact: true }).count() === 1, `${size}: ${theme} look retains viewer controls`);
          }
          await page.screenshot({ path: `${options.out}/${name}-${theme}-${size}.png`, fullPage: true });
        }
      }
      for (const route of ['/bodies', '/mod', '/log', '/propose', '/passkeys', '/bounties', '/recipes', '/verify']) {
        await page.goto(`${options.origin}${route}`);
        await page.getByRole('heading', { name: 'Not found', exact: true }).waitFor();
      }
      await page.goto(`${options.origin}/`);
      const signIn = page.getByRole('button', { name: 'Sign in', exact: true });
      if (await signIn.count()) {
        await signIn.focus();
        await page.keyboard.press('Enter');
        await page.getByRole('dialog', { name: 'Sign in to looklab' }).waitFor();
        for (let step = 0; step < 8; step += 1) {
          check(await page.evaluate(() => Boolean(document.activeElement.closest('dialog'))), `${size}: Tab keeps focus in the sign-in dialog`);
          await page.keyboard.press('Tab');
        }
        await page.keyboard.press('Escape');
        check(!(await page.getByRole('dialog').isVisible()), `${size}: Escape closes sign-in`);
        check(await signIn.evaluate(element => document.activeElement === element), `${size}: sign-in restores focus`);
      }
      await page.screenshot({ path: `${options.out}/home-${size}.png`, fullPage: true });
      if (options.permalink) {
        await page.goto(`${options.origin}/match/r/${options.permalink}`);
        await page.waitForSelector('h1');
        await page.screenshot({ path: `${options.out}/match-result-${size}.png`, fullPage: true });
        const pinned = Buffer.from(options.permalink, 'base64url').toString('utf8');
        const lookField = pinned.split('|').find(field => field.startsWith('look='));
        check(Boolean(lookField), `${size}: the pinned result names its target look and version`);
        const [targetSlug, targetVersion] = decodeURIComponent(lookField?.slice('look='.length) ?? '').split('@');
        const targetLook = catalog.looks.find(look => look.slug === targetSlug);
        const targetEntry = targetLook?.versions.find(entry => entry.version === targetVersion);
        const targetSelected = targetLook?.selected?.version === targetVersion;
        const targetCurrent = Boolean(targetSelected
          && targetLook?.selected?.applicability?.state === 'current'
          && targetEntry?.applicability?.state === 'current'
          && (targetEntry?.eligibility_status === undefined || targetEntry.eligibility_status === 'eligible'));
        const targetReportCurrent = Boolean(targetLook?.head?.report)
          && (catalog.reports ?? []).some(entry => entry.report === targetLook.head.report && entry.applicability?.state === 'current');
        const targetProof = targetLook?.kind === 'native_family'
          ? Boolean(targetLook.head
              && targetLook.head.target?.family === targetLook.slug
              && targetLook.head.version === targetVersion
              && targetLook.head.applicability?.state === 'current'
              && (targetReportCurrent || (targetLook.head.source_limited && !targetLook.head.report)))
          : Boolean(targetLook?.selected?.eligibility
              && (catalog.eligibility ?? []).some(entry => entry.id === targetLook.selected.eligibility && entry.status === 'eligible'));
        const targetCard = Boolean(targetCurrent && targetProof && targetEntry?.matchable && targetEntry?.card_eligible);
        let cardRequests = 0;
        const cardPath = `**/data/looks/${targetSlug}/${targetVersion}/card.llk`;
        if (!targetCard) {
          await page.route(cardPath, route => {
            cardRequests += 1;
            return route.fulfill({ status: 503, body: 'Unavailable for this browser check' });
          });
        }
        await page.goto(`${options.origin}/match/r/${options.permalink}?apply=card&replay=1`);
        const cardSection = page.getByRole('heading', { name: 'Card file', exact: true });
        const replayFailed = page.locator('main [role=alert]').filter({ hasText: 'This recipe could not be replayed.' });
        await cardSection.or(replayFailed).first().waitFor({ timeout: 600_000 });
        if (await cardSection.count()) {
          const downloadCard = page.getByRole('button', { name: /^Download .*\.LLK$/ });
          check(await downloadCard.count() === 1, `${size}: the pinned result offers its card file`);
          if (targetCard) {
            const [download] = await Promise.all([
              page.waitForEvent('download'),
              downloadCard.click(),
            ]);
            check(download.suggestedFilename().endsWith('.LLK'), `${size}: a pinned current target downloads its card`);
          } else {
            await downloadCard.click();
            await page.locator('main [role=alert]').filter({ hasText: /older version|not been checked|no firmware card|cannot be used|no longer valid|not listed in the site index|card\.llk|HTTP \d{3}/i }).first().waitFor({ timeout: 60_000 });
            check(cardRequests === 0, `${size}: a pinned historical or ineligible target is refused before its card is requested`);
          }
        } else {
          check(await replayFailed.count() === 1, `${size}: the pinned result either offers its card or explains why it cannot replay`);
        }
        await page.unroute(cardPath);
        await page.screenshot({ path: `${options.out}/match-result-card-${size}.png`, fullPage: true });
      }

      console.log(`ok ${options.browser} ${size}: pages captured`);
    } finally {
      await close(session);
    }
  }
}

async function flatness() {
  const directory = `${options.out}/many`;
  await mkdir(directory, { recursive: true });
  const files = [];
  for (let index = 0; index < options.count; index += 1) {
    const stem = `fujifilm-x-s10-${String(index).padStart(3, '0')}`;
    const raw = `${directory}/${stem}.raf`;
    const jpeg = `${directory}/${stem}.jpg`;
    await linkOrCopy(options.raw, raw);
    await linkOrCopy(options.jpeg, jpeg);
    files.push(raw, jpeg);
  }

  const session = await open(VIEWPORTS.desktop);
  const { page, problems } = session;
  try {
    await page.goto(`${options.origin}/contribute`);
    await page.setInputFiles('.drop-zone input[type=file]:not([webkitdirectory])', files);
    await page.getByRole('heading', { name: /^\d+ pairs? found$/ }).waitFor({ timeout: 600_000 });
    await page.fill('#body-id', options.body);
    await page.fill('#firmware', options.firmware);
    await page.fill('#sim', options.sim);
    await page.click('summary:has-text("Technical settings editor")');
    if (options.controls) {
      await page.fill('#controls', options.controls.split(',').join('\n'));
    }
    await page.click('summary:has-text("Processing options")');
    await page.selectOption('#workers', String(options.workers));
    await page.click('text=Process locally', { timeout: 600_000 });
    await page.waitForSelector('h2:has-text("Review what")', { timeout: 3_600_000 });
    await page.click('summary:has-text("See exactly")');
    await page.screenshot({ path: `${options.out}/flatness-${options.count}.png`, fullPage: true });

    const rows = await page.evaluate(() => {
      const table = [...document.querySelectorAll('table.data-table')].find(
        (candidate) => candidate.querySelector('thead th')?.textContent === 'RAW',
      );
      return table
        ? [...table.querySelectorAll('tbody tr')].map((row) =>
            [...row.children].map((cell) => cell.textContent.trim()),
          )
        : [];
    });
    const memory = rows.map((row) => Number.parseFloat(row[3]));
    const peak = Math.max(...memory);
    check(rows.length === options.count, `${options.count} files processed, ${rows.length} rows reported`);
    check(peak < 768, `peak worker memory ${peak} MiB stays under the 75% budget of 768 MiB`);
    check(problems.length === 0, `${options.browser}: no page errors during the ${options.count}-file run`);
    await writeFile(
      `${options.out}/flatness-${options.count}.json`,
      JSON.stringify({ rows, peak, min: Math.min(...memory) }, null, 2),
    );
    console.log(JSON.stringify({ rows, peak, min: Math.min(...memory) }, null, 2));
    return { rows: rows.length, peak, memory };
  } finally {
    await close(session);
  }
}

async function linkOrCopy(from, to) {
  try {
    await link(from, to);
  } catch {
    await copyFile(from, to);
  }
}

function validateSnapshot(directory) {
  const output = execFileSync(
    'cargo',
    ['run', '-q', '-p', 'looklab-cli', '--', 'validate-snapshot', directory],
    { cwd: REPO_ROOT, encoding: 'utf8', env: process.env },
  );
  console.log(output.trim());
  check(output.includes('valid snapshot'), `looklab validate-snapshot accepts ${directory}`);
}

async function propose(size) {
  const fixture = `${options.out}/fixture-${size}.raf`;
  await writeFile(fixture, `looklab fixture donation for ${size}\n`);
  const session = await open(VIEWPORTS[size]);
  const { page, problems } = session;
  try {
    if (session.authenticator) await session.authenticator.cdp.send('Network.setCacheDisabled', { cacheDisabled: true });
    await page.goto(`${options.origin}/review`);
    await page.getByText('This area is for community moderators.', { exact: true }).waitFor();
    check(await page.locator('header').getByRole('link', { name: /Review/ }).count() === 0, `${size}: visitor header has no review entry`);
    check(await page.locator('#mod-queue').count() === 0, `${size}: visitor cannot see the moderator queue`);
    await page.screenshot({ path: `${options.out}/review-visitor-${size}.png`, fullPage: true });
    await page.goto(`${options.origin}/community/propose`);
    await page.waitForSelector('#kind', { timeout: 60_000 });
    await page.getByRole('button', { name: 'Sign in', exact: true }).first().click();
    const profileRequestPromise = page.waitForRequest((request) => new URL(request.url()).pathname === '/api/session', { timeout: 60_000 });
    await page.getByRole('button', { name: 'Create a profile', exact: true }).click();
    const profileRequest = await profileRequestPromise;
    const profileCredential = profileRequest.postDataJSON().credential_id;
    await page.locator('dialog').waitFor({ state: 'hidden', timeout: 60_000 });
    await page.selectOption('#kind', 'body');
    await page.fill('#body-make', 'Fujifilm');
    await page.fill('#body-model', 'X-E5');
    await page.selectOption('#body-mapping', 'fixture_backed');
    await page.setInputFiles('section[aria-labelledby="evidence-heading"] input[type=file]:not([webkitdirectory])', [fixture]);
    await page.waitForSelector('#donate-0', { timeout: 60_000 });
    await page.check('#donate-0');
    await page.screenshot({ path: `${options.out}/propose-${size}.png`, fullPage: true });
    await page.emulateMedia({ colorScheme: 'dark' });
    await page.screenshot({ path: `${options.out}/propose-${size}-dark.png`, fullPage: true });
    await page.emulateMedia({ colorScheme: 'light' });
    check(await page.isChecked('#donate-0'), `${options.browser} ${size}: fixture consent is per file`);

    await page.click('#submit-proposal');
    await page.waitForSelector('#donation-confirm', { timeout: 60_000 });
    await page.screenshot({ path: `${options.out}/propose-confirm-${size}.png`, fullPage: true });
    check(
      (await page.locator('#donation-confirm').textContent()).includes(`fixture-${size}.raf`),
      `${options.browser} ${size}: the donation confirmation names the exact file`,
    );
    await page.click('#confirm-donation');
    await page.waitForSelector('#submitted-link', { timeout: 300_000 });
    const href = await page.locator('#submitted-link').getAttribute('href');
    check(Boolean(href), `${options.browser} ${size}: submission returned a proposal`);
    const id = href.split('/').pop();
    await page.click('#submitted-link');
    await page.waitForSelector('text=Evidence', { timeout: 60_000 });
    await page.screenshot({ path: `${options.out}/proposal-${size}.png`, fullPage: true });

    const grant = await page.request.post(`${options.origin}/api/__stub/moderator/${profileCredential}`);
    check(grant.ok(), `${size}: stub grants moderator to the test profile`);
    await page.reload();
    await page.locator('.account-menu summary').waitFor({ timeout: 60_000 });
    await page.goto(`${options.origin}/review`);
    await page.waitForSelector('#mod-queue', { timeout: 60_000 });
    await page.locator('[aria-label="Proposal queue, use j and k to navigate"]').focus();
    await page.keyboard.press('j');
    await page.waitForSelector('#mod-proposal', { timeout: 60_000 });
    await page.keyboard.press('k');
    await page.waitForSelector('#mod-proposal', { timeout: 60_000 });
    if (await page.locator('.review-back').isVisible()) await page.locator('.review-back').click();
    await page.click(`button[data-proposal="${id}"]`);
    await page.waitForSelector('#mod-proposal', { timeout: 60_000 });
    await page.screenshot({ path: `${options.out}/moderate-${size}.png`, fullPage: true });
    await page.emulateMedia({ colorScheme: 'dark' });
    await page.screenshot({ path: `${options.out}/moderate-${size}-dark.png`, fullPage: true });
    await page.emulateMedia({ colorScheme: 'light' });
    await page.focus('#mod-approve');
    await page.keyboard.press('Enter');
    await page.fill('#mod-reason', 'The payload validates and the donated fixture matches it.');
    check((await page.locator('#mod-log-preview').textContent()).includes(id), `${size}: decision preview identifies the proposal`);
    check((await page.locator('#mod-log-preview').textContent()).includes('approved'), `${size}: decision preview describes the decision`);
    await page.screenshot({ path: `${options.out}/decision-preview-${size}.png`, fullPage: true });
    await page.focus('#mod-confirm-decision');
    await page.keyboard.press('Enter');
    await page.waitForSelector('#mod-decision', { timeout: 300_000 });
    const version = await page.getAttribute('#mod-decision', 'data-snapshot-version');
    check(Boolean(version), `${options.browser} ${size}: approval wrote snapshot v${version}`);
    await page.screenshot({ path: `${options.out}/decision-${size}.png`, fullPage: true });
    await page.goto(`${options.origin}/community/log`);
    await page.locator('.activity-list').filter({ hasText: id }).first().waitFor({ timeout: 60_000 });
    check((await page.locator('main').textContent()).includes('The payload validates and the donated fixture matches it.'), `${size}: the public log contains the decision reason`);
    for (const colorScheme of ['light', 'dark']) {
      await page.emulateMedia({ colorScheme });
      for (const route of ['community', 'community/log']) {
        await page.goto(`${options.origin}/${route}`);
        await page.waitForSelector('.activity-list');
        if (route === 'community') {
          const activity = page.locator('.activity-list');
          check(!/[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}/i.test(await activity.textContent()), `${size}: recent activity does not expose internal ids`);
          check(!/\d{4}-\d{2}-\d{2}T/.test(await activity.textContent()), `${size}: recent activity uses readable local dates`);
          check(await activity.getByRole('link', { name: /A moderator approved a proposal/ }).count() > 0, `${size}: decisions link to their proposals`);
        }
        await page.screenshot({ path: `${options.out}/${route.replaceAll('/', '-')}-${size}-${colorScheme}.png`, fullPage: true });
        check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `${route} ${size} ${colorScheme}: no horizontal overflow`);
      }
    }

    const snapshotDir = `${options.state}/community/v${version}`;
    const exported = await readFile(`${snapshotDir}/fixtures/donated/fixture-${size}.raf`, 'utf8');
    check(
      exported === `looklab fixture donation for ${size}\n`,
      `${options.browser} ${size}: the approved snapshot exports the donated file`,
    );
    const manifest = await readFile(`${snapshotDir}/fixtures/manifest.toml`, 'utf8');
    check(
      !manifest.includes('source ='),
      `${options.browser} ${size}: the published manifest drops the private blob source`,
    );
    await writeFile(`${options.out}/proposal-errors-${size}.json`, JSON.stringify(problems, null, 2));
    check(problems.length === 0, `${options.browser} ${size}: no page errors during the proposal flow`);
    return { id, version };
  } finally {
    await close(session);
  }
}

async function propose_edges(size) {
  const session = await open(VIEWPORTS[size]);
  const { page, problems } = session;
  try {
    await page.goto(`${options.origin}/community/propose?kind=lut_look#from-a-preset`);
    await page.waitForSelector('#from-a-preset[open]', { timeout: 60_000 });
    const presetVisible = await page.evaluate(() => {
      const guide = document.querySelector('#from-a-preset');
      if (!guide) return false;
      const rect = guide.getBoundingClientRect();
      return rect.top < innerHeight && rect.bottom > 0;
    });
    check(presetVisible, `${options.browser} ${size}: the preset deep link opens and scrolls to the guide`);
    await page.goto(`${options.origin}/community/propose?kind=lut_look`);
    await page.waitForSelector('#lut-name', { timeout: 60_000 });
    const lutOrder = await page.evaluate(() => {
      const section = document.querySelector('section[aria-labelledby="lut-heading"]');
      const zone = section?.querySelector('section.drop-zone');
      const fields = [...(section?.querySelectorAll('input, select, textarea') ?? [])].filter((element) => !zone?.contains(element));
      return Boolean(zone && fields.length > 0 && fields.every((element) => zone.compareDocumentPosition(element) & Node.DOCUMENT_POSITION_FOLLOWING));
    });
    check(lutOrder, `${options.browser} ${size}: the custom-look drop zone precedes the name and other fields`);
    check(await page.locator('section[aria-labelledby="evidence-heading"]').count() === 0, `${options.browser} ${size}: a custom look shows no donation section`);
    await page.click('#submit-proposal');
    await page.waitForSelector('section[aria-labelledby="submit"] .error', { timeout: 60_000 });
    check((await page.locator('#payload-yaml').inputValue()).trim() === '', `${options.browser} ${size}: a missing .cube produces a form error, not an empty payload`);
    await page.selectOption('#lut-encoding', 'display');
    await page.waitForSelector('#lut-base-look', { timeout: 60_000 });
    const index = await (await page.request.get(`${options.origin}/data/index.json`)).json();
    const bases = index.looks
      .filter((look) => (look.visibility ?? 'public') === 'public')
      .flatMap((look) => look.versions.filter((version) =>
        ['published', 'rooted'].includes(version.status)
        && (version.applicability?.state ?? 'current') !== 'invalidated'
        && version.support !== 'early_estimate'
        && ((version.matchable ?? true) || version.artifact === 'source-lut.json')
      ).map((version) => `${look.slug}@${version.version}`));
    const neutral = bases.some((base) => base.startsWith('looklab-neutral-srgb-v1@'));
    const expected = bases.length + (neutral ? 0 : 1);
    const offered = await page.locator('#lut-base-look option:not([value=""])').count();
    check(offered === expected, `${options.browser} ${size}: display bases offer ${expected} importer-supported versions`);

    await page.goto(`${options.origin}/community/propose?kind=interface_profile`);
    await page.waitForSelector('section[aria-labelledby="interface-heading"]', { timeout: 60_000 });
    check(await page.locator('section[aria-labelledby="evidence-heading"]').count() === 0, `${options.browser} ${size}: an editing-app profile shows no donation section`);
    await page.setInputFiles('section[aria-labelledby="interface-heading"] input[type=file]', `${REPO_ROOT}/data/interfaces/example-app-lut3d-v1.yaml`);
    await page.waitForSelector('section[aria-labelledby="interface-heading"] p.muted', { timeout: 60_000 });
    const interfaceOrder = await page.evaluate(() => {
      const section = document.querySelector('section[aria-labelledby="interface-heading"]');
      const zone = section?.querySelector('section.drop-zone');
      const identity = [...(section?.querySelectorAll('p.muted') ?? [])].find((element) => element.textContent.includes('example-app/lut3d-v1'));
      const outsideFields = [...(section?.querySelectorAll('input, select, textarea') ?? [])].filter((element) => !zone?.contains(element));
      return Boolean(zone && identity && outsideFields.length === 0 && zone.compareDocumentPosition(identity) & Node.DOCUMENT_POSITION_FOLLOWING);
    });
    check(interfaceOrder, `${options.browser} ${size}: the editing-app profile drop zone precedes the profile identity and other fields`);

    await page.goto(`${options.origin}/community/propose?kind=mapping`);
    await page.waitForSelector('#mapping-camera', { timeout: 60_000 });
    await page.selectOption('#mapping-camera', 'fujifilm/x-s10');
    await page.getByLabel('Correct when an existing simulation became available').check();
    await page.waitForSelector('#mapping-existing', { timeout: 60_000 });
    await page.selectOption('#mapping-existing', { index: 1 });
    const sourceEpoch = await page.locator('#mapping-existing option').nth(1).getAttribute('data-epoch');
    await page.selectOption('#mapping-epoch', sourceEpoch);
    check((await page.locator('#payload-yaml').inputValue()).trim() === '', `${options.browser} ${size}: correcting to the source firmware range produces no payload`);

    await page.goto(`${options.origin}/community/propose?kind=schema_change`);
    await page.waitForSelector('#schema-camera', { timeout: 60_000 });
    check(await page.locator('section[aria-labelledby="evidence-heading"]').count() === 0, `${options.browser} ${size}: a control change shows no donation section`);
    await page.selectOption('#schema-camera', 'fujifilm/x-s10');
    await page.waitForSelector('#schema-epoch', { timeout: 60_000 });
    check((await page.locator('fieldset input[type=checkbox]').count()) > 0, `${options.browser} ${size}: controls are an explicit multi-select`);
    await page.getByLabel(/dynamic_range/).check();
    await page.waitForSelector('#edit-dynamic_range-default', { timeout: 60_000 });
    check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `${options.browser} ${size}: the existing-control editor fits the viewport`);
    await page.fill('#edit-dynamic_range-default', 'dr200');
    await page.getByRole('button', { name: 'Add this change', exact: true }).click();
    check((await page.locator('#payload-yaml').inputValue()).includes('dr200'), `${options.browser} ${size}: an existing-control edit reaches the payload`);
    await page.locator('details.disclosure', { hasText: 'Add a control this camera does not list' }).locator('summary').click();
    await page.fill('#add-key', 'phone_test_control');
    await page.selectOption('#add-type', 'int');
    await page.fill('#add-min', '0');
    await page.fill('#add-max', '1');
    await page.fill('#add-step', '1');
    await page.fill('#add-default', '0');
    await page.click('#add-control');
    check((await page.locator('#payload-yaml').inputValue()).includes('phone_test_control'), `${options.browser} ${size}: the separate add-control draft reaches the payload`);
    check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `${options.browser} ${size}: the add-control form fits the viewport`);
    await page.selectOption('#schema-camera', '');
    await page.waitForSelector('#schema-epoch', { state: 'detached', timeout: 60_000 });
    check((await page.locator('#payload-yaml').inputValue()).trim() === '', `${options.browser} ${size}: clearing the camera clears the control payload`);

    await page.goto(`${options.origin}/community/propose?kind=body`);
    await page.waitForSelector('#body-kind', { timeout: 60_000 });
    check(await page.locator('section[aria-labelledby="evidence-heading"]').count() === 1, `${options.browser} ${size}: a camera body shows the donation section`);
    await page.selectOption('#body-kind', 'software');
    await page.waitForSelector('section[aria-labelledby="evidence-heading"]', { state: 'detached', timeout: 60_000 });
    check(await page.locator('section[aria-labelledby="evidence-heading"]').count() === 0, `${options.browser} ${size}: a software body shows no donation section`);
    await page.screenshot({ path: `${options.out}/propose-edges-${size}.png`, fullPage: true });
    await writeFile(`${options.out}/propose-edges-errors-${size}.json`, JSON.stringify(problems, null, 2));
    check(problems.length === 0, `${options.browser} ${size}: no page errors during proposal edge flows`);
    return { bases: expected };
  } finally {
    await close(session);
  }
}

async function developers() {
  const session = await open(VIEWPORTS.desktop);
  const { page } = session;
  try {
    const cdp = await page.context().newCDPSession(page);
    await cdp.send('Network.setCacheDisabled', { cacheDisabled: true });
    await page.goto(`${options.origin}/developers`);
    await page.waitForSelector('#card-inspector input[type=file]', { state: 'attached', timeout: 120_000 });
    const vectors = `${REPO_ROOT}/data/card/conformance-v1`;
    const index = JSON.parse(await readFile(`${vectors}/index.json`, 'utf8'));
    for (const entry of index.files) {
      await page.locator('#card-inspector input[type=file]').setInputFiles(`${vectors}/${entry.path}`);
      await page.waitForFunction((name) => document.querySelector('#card-inspector .inspection-result p')?.textContent === name, entry.path.split('/').pop());
      const actual = await page.locator('[data-card-outcome]').getAttribute('data-card-outcome');
      check(actual === entry.outcome, `card ${entry.path}: ${entry.outcome}`);
    }
    await page.locator('#render-tag-checker summary').click();
    const tags = JSON.parse(await readFile(`${vectors}/render-tags.json`, 'utf8'));
    for (const vector of tags) {
      await page.locator('#render-tag-text').fill(vector.input);
      await page.getByRole('button', { name: 'Check render tag', exact: true }).click();
      await page.waitForSelector('[data-tag-outcome]:not([data-tag-outcome=checking])');
      const actual = await page.locator('[data-tag-outcome]').getAttribute('data-tag-outcome');
      check(vector.result.error ? actual !== 'valid' : actual === 'valid', `render tag ${vector.input}`);
      if (!vector.result.error) {
        const output = await page.locator('[data-tag-outcome]').textContent();
        for (const value of Object.values(vector.result)) check(output.includes(value), `render tag field ${value}`);
      }
    }
    await page.evaluate(() => {
      const original = File.prototype.arrayBuffer;
      globalThis.restoreFileReads = () => { File.prototype.arrayBuffer = original; };
      File.prototype.arrayBuffer = function () {
        if (!this.name.startsWith('delayed-')) return original.call(this);
        return new Promise((resolve, reject) => {
          globalThis.releaseFileRead = async () => {
            try { resolve(await original.call(this)); } catch (error) { reject(error); }
            await new Promise(done => requestAnimationFrame(() => requestAnimationFrame(done)));
          };
        });
      };
    });
    await page.locator('#card-inspector input[type=file]').setInputFiles({
      name: 'delayed-card.llk', mimeType: 'application/octet-stream',
      buffer: await readFile(`${vectors}/valid/card-33.llk`),
    });
    await page.waitForFunction(() => typeof globalThis.releaseFileRead === 'function');
    await page.locator('#card-inspector input[type=file]').setInputFiles(`${vectors}/malformed/bad-magic.llk`);
    await page.waitForSelector('[data-card-outcome=rejected]');
    await page.evaluate(() => globalThis.releaseFileRead());
    check(await page.locator('[data-card-outcome]').getAttribute('data-card-outcome') === 'rejected', 'Late card read cannot replace the latest selection');
    await page.evaluate(() => { globalThis.releaseFileRead = null; });
    await page.locator('#render-tag-checker input[type=file]').setInputFiles({
      name: 'delayed-photo.jpg', mimeType: 'image/jpeg', buffer: Buffer.from([0xff, 0xd8, 0xff, 0xd9]),
    });
    await page.waitForFunction(() => typeof globalThis.releaseFileRead === 'function');
    await page.locator('#render-tag-text').fill('looklab-card/1 malformed');
    await page.getByRole('button', { name: 'Check render tag', exact: true }).click();
    await page.waitForSelector('[data-tag-outcome=malformed]');
    await page.evaluate(() => globalThis.releaseFileRead());
    check(await page.locator('[data-tag-outcome]').getAttribute('data-tag-outcome') === 'malformed', 'Late JPEG read cannot replace the latest render-tag input');
    await page.evaluate(() => globalThis.restoreFileReads());
    const [download] = await Promise.all([
      page.waitForEvent('download'),
      page.getByRole('link', { name: 'Download conformance vectors', exact: false }).click(),
    ]);
    await page.getByText('Download SHA-256', { exact: true }).click();
    const expectedArchiveHash = (await page.locator('.conformance-sha256').textContent()).trim();
    const { createHash } = await import('node:crypto');
    const archiveBytes = await readFile(await download.path());
    check(createHash('sha256').update(archiveBytes).digest('hex') === expectedArchiveHash, 'Downloaded conformance ZIP matches its published SHA-256');
    for (const [size, viewport] of Object.entries(VIEWPORTS)) {
      await page.setViewportSize(viewport);
      for (const colorScheme of ['dark', 'light']) {
        await page.emulateMedia({ colorScheme });
        for (const route of ['developers', 'developers/pipelines', 'about/how-it-works']) {
          await page.goto(`${options.origin}/${route}`);
          await page.waitForSelector('article.developers-page');
          check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `${route}: no horizontal overflow at ${size}`);
          await page.screenshot({ path: `${options.out}/${route.replaceAll('/', '-')}-${size}-${colorScheme}.png`, fullPage: true });
        }
      }
    }
    const verificationPath = '**/api/cards/verification';
    await page.route(verificationPath, route => route.fulfill({
      json: { verifications: [{ firmware_id: 'test-firmware', firmware_version: '1.2.0', look: 'conformance-tone', look_version: '1.0.0', images: 24, median_de: 1.5, p95_de: 3.2 }] },
    }));
    for (const [size, viewport] of Object.entries(VIEWPORTS)) {
      await page.setViewportSize(viewport);
      await page.goto(`${options.origin}/developers`);
      await page.getByRole('rowheader', { name: 'test-firmware' }).waitFor();
      const listing = page.locator('#firmware-listings');
      check((await listing.textContent()).includes('1.2.0'), `${size}: firmware version appears`);
      check((await listing.textContent()).includes('24'), `${size}: verified photo count appears`);
      check((await listing.textContent()).includes('Nearly identical'), `${size}: measured closeness appears`);
      await listing.getByText('Measurements', { exact: true }).click();
      check((await listing.textContent()).includes('1.50'), `${size}: median measurement appears`);
      check((await listing.textContent()).includes('3.20'), `${size}: p95 measurement appears`);
      check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `${size}: firmware table stays within page width`);
      await page.screenshot({ path: `${options.out}/developers-firmware-${size}.png`, fullPage: true });
    }
    await page.unroute(verificationPath);
    await page.route(verificationPath, route => route.fulfill({ json: { verifications: [] } }));
    await page.goto(`${options.origin}/developers`);
    await page.getByRole('heading', { name: 'No firmware listed yet', exact: true }).waitFor();
    await page.unroute(verificationPath);
    await page.route(verificationPath, route => route.fulfill({ status: 503, body: 'Unavailable' }));
    await page.goto(`${options.origin}/developers`);
    await page.locator('#firmware-listings [role=alert]').waitFor();
    check((await page.locator('#firmware-listings').textContent()).includes('Could not load listed firmware'), 'Unavailable firmware service shows an error, not an empty list');
    await page.unroute(verificationPath);
    return { cards: index.files.length, tags: tags.length };
  } finally {
    await close(session);
  }
}

function wasmRequests(page) {
  return page.evaluate(() => performance.getEntriesByType('resource')
    .filter(entry => new URL(entry.name).pathname.endsWith('.wasm'))
    .map(entry => ({ path: new URL(entry.name).pathname, start: entry.startTime })));
}

const chunkName = path => path.split('/').pop();

async function lazy() {
  const session = await open(VIEWPORTS.desktop);
  const { page } = session;
  try {
    await page.addInitScript(() => {
      performance.setResourceTimingBufferSize(2000);
      const timings = { canvases: [] };
      window.looklabLazyChunks = timings;
      const put = CanvasRenderingContext2D.prototype.putImageData;
      CanvasRenderingContext2D.prototype.putImageData = function (...args) {
        const result = put.apply(this, args);
        const canvas = this.canvas;
        const entry = { width: canvas.width, height: canvas.height, paint: null };
        requestAnimationFrame(() => requestAnimationFrame(() => {
          if (canvas.closest('.viewer') && canvas.getBoundingClientRect().width > 0) {
            entry.paint = performance.now();
            timings.canvases.push(entry);
          }
        }));
        return result;
      };
    });
    await page.goto(`${options.origin}/`, { waitUntil: 'domcontentloaded' });
    await page.waitForFunction(() => window.looklabLazyChunks.canvases.some(entry => entry.paint !== null), null, { timeout: 120_000 });
    const firstPhoto = await page.evaluate(() => Math.min(...window.looklabLazyChunks.canvases.filter(entry => entry.paint !== null).map(entry => entry.paint)));
    const stems = await page.evaluate(async () => {
      const stylesheet = document.querySelector('link[rel="stylesheet"][href]');
      const prefix = new URL(stylesheet.href).pathname.replace(/[^/]*$/, '');
      const response = await fetch(`${prefix}pkg/__wasm_split_manifest.json`, { cache: 'no-store' });
      if (!response.ok) throw new Error(`split manifest request failed with ${response.status}`);
      const manifest = await response.json();
      return [...new Set(Object.values(manifest).flat())];
    });
    check(stems.length > 0, `split manifest lists ${stems.length} chunk files`);
    const chunkFiles = new Set(stems.map(stem => `${stem}.wasm`));
    const chunkRequests = requests => requests.filter(entry => chunkFiles.has(chunkName(entry.path)));
    const painted = chunkRequests(await wasmRequests(page));
    check(painted.every(entry => entry.start >= firstPhoto), 'no route chunk is requested before the first photo paints');
    await page.waitForFunction((expected) => {
      const seen = new Set(performance.getEntriesByType('resource')
        .filter(entry => new URL(entry.name).pathname.endsWith('.wasm'))
        .map(entry => new URL(entry.name).pathname.split('/').pop().replace(/\.wasm$/, '')));
      return expected.every(stem => seen.has(stem));
    }, stems, { timeout: 120_000 });
    await page.waitForTimeout(1000);
    const idle = chunkRequests(await wasmRequests(page));
    for (const stem of stems) {
      const count = idle.filter(entry => chunkName(entry.path) === `${stem}.wasm`).length;
      check(count === 1, `idle prefetch requests ${stem} exactly once`);
    }
    const requestCount = idle.length;
    const navigate = async (route, heading) => {
      await page.evaluate((route) => {
        const stylesheet = document.querySelector('link[rel="stylesheet"][href]');
        const prefix = new URL(stylesheet.href).pathname.replace(/[^/]*$/, '');
        history.pushState({}, '', prefix + route.replace(/^\//, ''));
        dispatchEvent(new PopStateEvent('popstate', { state: history.state }));
      }, route);
      await page.getByRole('heading', { name: heading, exact: true }).waitFor({ timeout: 120_000 });
      await page.waitForTimeout(500);
      check(chunkRequests(await wasmRequests(page)).length === requestCount, `${route} navigation after prefetch requests no route chunk`);
    };
    await navigate('/contribute', 'Help build looks');
    await navigate('/review', 'Review queue');
    await navigate('/developers', 'Make your firmware load looklab looks');
    const direct = [];
    for (const [route, heading] of [['/contribute', 'Help build looks'], ['/review', 'Review queue']]) {
      const visit = await open(VIEWPORTS.desktop);
      const { page: directPage } = visit;
      try {
        await directPage.addInitScript(() => performance.setResourceTimingBufferSize(2000));
        await directPage.goto(`${options.origin}${route}`, { waitUntil: 'domcontentloaded' });
        await directPage.getByRole('heading', { name: heading, exact: true }).waitFor({ timeout: 120_000 });
        const rendered = await directPage.evaluate(() => performance.now());
        const requests = chunkRequests(await wasmRequests(directPage));
        check(requests.some(entry => entry.start < rendered), `${route} direct visit requests its route chunk before the page renders`);
        direct.push({ route, chunks: requests.map(entry => chunkName(entry.path)) });
      } finally {
        await close(visit);
      }
    }
    return { chunks: stems.length, requests: requestCount, direct };
  } finally {
    await close(session);
  }
}

async function compareViews() {
  const session = await open(VIEWPORTS.desktop);
  const { page } = session;
  const timing = [];
  try {
    if (options.browser === 'chromium') {
      const cdp = await page.context().newCDPSession(page);
      await cdp.send('Network.setCacheDisabled', { cacheDisabled: true });
    }
    // The fit-free synthetic match document has a supported comparison domain.
    await page.goto(`${options.origin}/compare?a=synthetic-match&av=1.0.0&b=synthetic-match&bv=1.0.0`);
    const score = page.locator('.compare-summary .closeness-label');
    await score.click({ timeout: 120_000 });
    check((await score.innerText()).includes('Indistinguishable'), 'Compare retains the exact self-comparison label');
    const comparisonDetails = await page.locator('.compare-summary .closeness-details').innerText();
    check(comparisonDetails.includes('Median 0.00; p95 0.00 ΔE (CAM16-UCS).'), 'Compare retains both probe quantiles');
    check(comparisonDetails.includes('No uncertainty interval was calculated for this comparison.'), 'Compare does not invent an uncertainty interval');
    check(!comparisonDetails.includes('90% band'), 'Compare has no fabricated interval endpoints');
    for (const [size, viewport] of Object.entries(VIEWPORTS)) {
      await page.setViewportSize(viewport);
      for (const colorScheme of ['dark', 'light']) {
        await page.emulateMedia({ colorScheme });
        await page.goto(`${options.origin}/compare?a=sunlit-negative&b=cold-steel`);
        const viewer = page.locator('.compare-page > .viewer');
        await viewer.waitFor({ timeout: 120_000 });
        const divider = viewer.getByRole('slider', { name: 'Comparison divider' });
        await divider.focus();
        await page.keyboard.press('Home');
        check(await divider.getAttribute('aria-valuenow') === '0', 'Compare divider Home');
        await page.keyboard.press('ArrowRight');
        check(await divider.getAttribute('aria-valuenow') === '1', 'Compare divider arrow key');
        await page.keyboard.press('End');
        check(await divider.getAttribute('aria-valuenow') === '100', 'Compare divider End');
        await page.keyboard.press('Home');
        const frame = await viewer.locator('.viewer-images').boundingBox();
        await page.mouse.move(frame.x + 1, frame.y + frame.height / 2);
        await page.mouse.down();
        await page.mouse.move(frame.x + frame.width / 2, frame.y + frame.height / 2);
        await page.mouse.up();
        check(Math.abs(Number(await divider.getAttribute('aria-valuenow')) - 50) < 3, 'Compare mouse drag');
        if (options.browser === 'chromium') {
          const cdp = await page.context().newCDPSession(page);
          const handle = await divider.boundingBox();
          const start = { x: handle.x + handle.width / 2, y: handle.y + handle.height / 2 };
          await cdp.send('Input.dispatchTouchEvent', { type: 'touchStart', touchPoints: [start] });
          await cdp.send('Input.dispatchTouchEvent', { type: 'touchMove', touchPoints: [{ x: frame.x + frame.width * .7, y: start.y }] });
          await cdp.send('Input.dispatchTouchEvent', { type: 'touchEnd', touchPoints: [] });
          check(Math.abs(Number(await divider.getAttribute('aria-valuenow')) - 70) < 3, 'Compare touch drag');
        }
        for (const [label, value] of [['Split', 'split'], ['Side by side', 'side-by-side'], ['Toggle', 'toggle'], ['Difference', 'difference']]) {
          await viewer.getByRole('button', { name: label, exact: true }).focus();
          await page.keyboard.press('Enter');
          await page.waitForFunction(view => new URL(location.href).searchParams.get('view') === view, value);
          check(new URL(page.url()).searchParams.get('view') === value, `Compare ${label} URL`);
          if (value === 'toggle') {
            await viewer.getByRole('button', { name: 'Switch look', exact: true }).click();
            check(await viewer.getByRole('img', { name: 'Simulated: Cold Steel', exact: true }).isVisible(), 'Compare toggle click shows second look');
            const hold = viewer.getByRole('button', { name: 'Hold to flip looks' });
            await hold.focus();
            await page.keyboard.down('Space');
            check(await viewer.getByRole('img', { name: 'Simulated: Sunlit Negative', exact: true }).isVisible(), 'Compare toggle hold flips the clicked look');
            await page.keyboard.up('Space');
            check(await viewer.getByRole('img', { name: 'Simulated: Cold Steel', exact: true }).isVisible(), 'Compare toggle release restores the clicked look');
          }
          if (value === 'difference') {
            check(await page.getByLabel('Difference legend').isVisible(), 'Compare difference legend');
            await viewer.locator('.difference-timing').filter({ hasText: 'Difference computed' }).waitFor({ timeout: 120_000 });
            timing.push({ size, colorScheme, text: await viewer.locator('.difference-timing').textContent() });
          }
          await page.getByRole('region', { name: 'Comparison summary', exact: true }).waitFor({ timeout: 120_000 });
          check(await page.locator('.compare-breakdown-row').count() === 5, 'Compare five-row summary');
          if (await page.getByText('Not enough measured data to rate this difference yet.', { exact: false }).count()) {
            check(await page.locator('.compare-summary meter').count() === 0, 'Compare unsupported data has no rating bars');
            check(await page.locator('.compare-summary .closeness').count() === 0, 'Compare unsupported data has no closeness label');
          }
          check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `Compare ${size} fits viewport`);
          await page.screenshot({ path: `${options.out}/compare-${value}-${size}-${colorScheme}.png`, fullPage: true });
          await page.reload();
          await page.locator('.compare-page > .viewer').waitFor({ timeout: 120_000 });
          check(await page.locator('.compare-page > .viewer').getByRole('button', { name: label, exact: true }).getAttribute('aria-pressed') === 'true', `Compare ${label} reload`);
        }
      }
    }
    return timing;
  } catch (error) {
    await page.screenshot({ path: `${options.out}/compare-failure.png`, fullPage: true });
    throw error;
  } finally {
    await close(session);
  }
}

async function account() {
  if (options.browser !== 'chromium') {
    throw new Error('the account flow needs the Chromium CDP authenticator; use --browser chromium');
  }
  const session = await open(VIEWPORTS.desktop);
  const { page, browser: engineBrowser, problems } = session;
  const { cdp, authenticatorId } = session.authenticator;
  const signInDialog = page.getByRole('dialog', { name: 'Sign in to looklab', exact: true });
  const accountMenu = page.getByRole('button', { name: 'River Photographer', exact: true });
  await cdp.send('Network.setCacheDisabled', { cacheDisabled: true });
  let second;
  try {
    await page.goto(`${options.origin}/me`);
    await page.getByRole('button', { name: 'Sign in', exact: true }).first().focus();
    await page.keyboard.press('Enter');
    await signInDialog.waitFor();
    await page.keyboard.press('Escape');
    check(await signInDialog.count() === 0, 'Escape closes sign-in dialog');
    await page.getByRole('button', { name: 'Sign in', exact: true }).first().click();
    for (const [size, viewport] of Object.entries(VIEWPORTS)) {
      await page.setViewportSize(viewport);
      for (const colorScheme of ['light', 'dark']) {
        await page.emulateMedia({ colorScheme });
        await page.getByRole('button', { name: 'Close dialog' }).focus();
        const focusOrder = [
          page.getByRole('button', { name: 'Continue with passkey', exact: true }),
          page.getByLabel('Display name (optional)'),
          page.getByRole('button', { name: 'Create a profile', exact: true }),
          page.getByRole('link', { name: 'How this works', exact: true }),
          page.getByRole('button', { name: 'Close dialog', exact: true }),
        ];
        for (const target of focusOrder) {
          await page.keyboard.press('Tab');
          check(await target.evaluate((element) => element === document.activeElement), 'Sign-in keyboard order follows returning sign-in, new profile, help, then Close');
        }
        check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `Sign-in dialog ${size} ${colorScheme}: no horizontal scroll`);
        await page.screenshot({ path: `${options.out}/account-dialog-${size}-${colorScheme}.png`, fullPage: true });
      }
    }
    await page.getByLabel('Display name (optional)').fill('River Photographer');
    const created = page.waitForResponse((response) => new URL(response.url()).pathname === '/api/session');
    const activation = page.waitForRequest((request) => request.method() === 'POST' && new URL(request.url()).pathname === '/api/session');
    await page.getByRole('button', { name: 'Create a profile', exact: true }).click();
    await created;
    const activationRequest = (await activation).postDataJSON();
    check(Array.isArray(activationRequest.pow) && activationRequest.pow.length === 16, 'New profile activation sends the server-required work proof');
    await signInDialog.waitFor({ state: 'hidden' });
    check(await accountMenu.isVisible(), 'Optional display name reaches account menu');
    await accountMenu.focus();
    await page.keyboard.press('Enter');
    check(await accountMenu.getAttribute('aria-expanded') === 'true', 'Enter opens the account menu');
    await page.getByRole('link', { name: 'Your contributions', exact: true }).focus();
    await page.keyboard.press('Escape');
    check(await accountMenu.getAttribute('aria-expanded') === 'false', 'Escape closes the account menu');
    check(await accountMenu.evaluate((element) => element === document.activeElement), 'Escape returns focus to the account menu button');
    await page.keyboard.press('Space');
    check(await accountMenu.getAttribute('aria-expanded') === 'true', 'Space opens the account menu');
    await page.keyboard.press('Escape');
    await accountMenu.click();
    check(await page.getByRole('link', { name: 'Review', exact: true }).count() === 0, 'Ordinary profile has no Review link');
    await page.getByRole('button', { name: 'Sign out', exact: true }).click();
    await page.getByRole('button', { name: 'Sign in', exact: true }).first().click();
    const resumed = page.waitForResponse((response) => new URL(response.url()).pathname === '/api/session');
    await page.getByRole('button', { name: 'Continue with passkey', exact: true }).click();
    await resumed;
    await signInDialog.waitFor({ state: 'hidden' });
    check(await page.locator('main a[href$="/help/passkeys"]').count() === 0, 'Signed-in /me does not repeat sign-in help');
    const credentials = await cdp.send('WebAuthn.getCredentials', { authenticatorId });
    const credential = credentials.credentials[0];
    check(Boolean(credential), 'Profile stores a discoverable passkey');
    second = await engineBrowser.newContext({ viewport: VIEWPORTS.mobile });
    const other = await second.newPage();
    const otherCdp = await second.newCDPSession(other);
    await otherCdp.send('Network.setCacheDisabled', { cacheDisabled: true });
    await otherCdp.send('WebAuthn.enable');
    await otherCdp.send('Emulation.setFocusEmulationEnabled', { enabled: true });
    const otherAuthenticator = await otherCdp.send('WebAuthn.addVirtualAuthenticator', { options: { protocol: 'ctap2', transport: 'internal', hasResidentKey: true, hasUserVerification: true, isUserVerified: true, automaticPresenceSimulation: true } });
    await otherCdp.send('WebAuthn.addCredential', { authenticatorId: otherAuthenticator.authenticatorId, credential });
    await other.goto(`${options.origin}/me`);
    await other.getByRole('button', { name: 'Sign in', exact: true }).first().click();
    const otherResponse = other.waitForResponse((response) => new URL(response.url()).pathname === '/api/session');
    await other.getByRole('button', { name: 'Continue with passkey', exact: true }).click();
    await otherResponse;
    await other.getByRole('dialog', { name: 'Sign in to looklab', exact: true }).waitFor({ state: 'hidden' });
    await page.reload();
    await accountMenu.waitFor({ timeout: 60_000 });
    check(await accountMenu.isVisible(), 'Second browser leaves first session signed in');
    await other.reload();
    await other.locator('.account-menu summary').waitFor({ timeout: 60_000 });
    check(await other.locator('.account-menu summary').isVisible(), 'Second browser has its own valid session');
    // Virtual authenticators do not share signature counters.
    const updatedCredentials = await otherCdp.send('WebAuthn.getCredentials', { authenticatorId: otherAuthenticator.authenticatorId });
    await cdp.send('WebAuthn.removeCredential', { authenticatorId, credentialId: credential.credentialId });
    await cdp.send('WebAuthn.addCredential', { authenticatorId, credential: updatedCredentials.credentials[0] });
    const credentialId = Buffer.from(credential.credentialId, 'base64').toString('base64url');
    check((await page.request.post(`${options.origin}/api/__stub/moderator/${credentialId}`)).ok(), 'Stub moderator grant succeeds');
    await page.reload();
    await accountMenu.waitFor();
    await accountMenu.click();
    check(await page.getByRole('link', { name: 'Review', exact: true }).isVisible(), 'Reload refreshes newly granted roles without another passkey prompt');
    await accountMenu.click();
    await accountMenu.click();
    await page.getByRole('button', { name: 'Sign out', exact: true }).click();
    await page.getByRole('button', { name: 'Sign in', exact: true }).first().click();
    await page.getByRole('button', { name: 'Continue with passkey', exact: true }).click();
    await signInDialog.waitFor({ state: 'hidden' });
    await accountMenu.click();
    check(await page.getByRole('link', { name: 'Review', exact: true }).isVisible(), 'Moderator sees Review in account menu');
    for (const [size, viewport] of Object.entries(VIEWPORTS)) {
      await page.setViewportSize(viewport);
      for (const colorScheme of ['light', 'dark']) {
        await page.emulateMedia({ colorScheme });
        for (const route of ['me', 'help/passkeys', 'about/privacy']) {
          await page.goto(`${options.origin}/${route}`);
          await page.locator('h1').waitFor();
          check(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), `${route} ${size} ${colorScheme}: no horizontal scroll`);
          await page.screenshot({ path: `${options.out}/account-${route.replaceAll('/', '-')}-${size}-${colorScheme}.png`, fullPage: true });
        }
      }
    }
    await page.goto(`${options.origin}/review`);
    await page
      .locator('#mod-queue')
      .or(page.getByText('Nothing is waiting for moderation.', { exact: true }))
      .first()
      .waitFor({ timeout: 60_000 });
    check(
      (await page.getByText(/Confirm it's you|review session ended/i).count()) === 0,
      'The review queue opens with no re-confirmation prompt',
    );
    await page.setViewportSize(VIEWPORTS.desktop);
    await page.emulateMedia({ colorScheme: 'light' });
    await page.screenshot({ path: `${options.out}/account-review-queue-desktop.png`, fullPage: true });
    await page.setViewportSize(VIEWPORTS.mobile);
    await page.screenshot({ path: `${options.out}/account-review-queue-mobile.png`, fullPage: true });
    await page.setViewportSize(VIEWPORTS.desktop);
    await accountMenu.click();
    await page.getByRole('button', { name: 'Sign out everywhere', exact: true }).click();
    await page.getByRole('button', { name: 'Sign in', exact: true }).first().waitFor();
    check(await page.getByRole('button', { name: 'Sign in', exact: true }).first().isVisible(), 'Sign out everywhere leaves the first browser signed out');
    const restoreUrl = `${options.origin}/api/session`;
    const revokedRestore = other.waitForResponse((response) => response.url() === restoreUrl && response.request().method() === 'GET');
    await other.reload();
    check((await revokedRestore).status() === 404, 'Sign out everywhere revokes the second browser session');
    await other.getByRole('button', { name: 'Sign in', exact: true }).first().waitFor();
    check(await other.getByRole('button', { name: 'Sign in', exact: true }).first().isVisible(), 'A revoked session cannot restore');
    check(problems.length === 0, `Account browser console: ${problems.join('; ')}`);
    return { created: true, signedInAgain: true, secondBrowser: true, revokedEverywhere: true, moderatorMenu: true };
  } finally {
    await second?.close();
    await close(session);
  }
}

const result = { browser: options.browser, out: options.out };
if (options.flow === 'all' || options.flow === 'match') {
  result.permalink = await match('desktop');
  if (process.argv.includes('--expected') && options.expected) {
    const expected = (await readFile(options.expected, 'utf8')).trim();
    result.expected = expected;
    check(
      result.permalink === expected,
      `browser match equals the CLI permalink in ${options.expected}`,
    );
  }
  await match('mobile');
}
if (options.flow === 'all' || options.flow === 'contribute') {
  result.contribute = await contribute('desktop');
  await verifyContributionPayload('desktop', result.contribute);
  result.contribute_mobile = await contribute('mobile');
  await verifyContributionPayload('mobile', result.contribute_mobile);
}
if (options.flow === 'durable-resume') {
  result.durable_resume = await durableResume();
  if (process.argv.includes('--verifier')) {
    await verifyContributionPayload('resume', result.durable_resume);
  }
}
if (options.flow === 'batch-rejection') {
  result.batch_rejection = await batchRejection();
}
if (options.flow === 'backpressure') {
  result.backpressure = await batchRejection(true);
}
if (options.flow === 'large-intake') {
  result.large_intake = await largeIntake();
}
if (options.flow === 'stream-prep') {
  result.stream_prep = await streamPrep();
}
if (options.flow === 'required-fields') {
  result.required_fields = await requiredFields();
}
if (options.flow === 'dr-priority') {
  result.dr_priority = await drPriority();
}
if (options.flow === 'all-bw') {
  options['bw-all'] = true;
  result.contribute = await contribute('desktop');
  await verifyContributionPayload('desktop', result.contribute);
  result.contribute_mobile = await contribute('mobile');
  await verifyContributionPayload('mobile', result.contribute_mobile);
}
if (options.flow === 'all' || options.flow === 'pages') {
  if (!options.permalink && result.permalink) {
    options.permalink = Buffer.from(result.permalink, 'utf8').toString('base64url');
  }
  await pages();
}
if (options.flow === 'all' || options.flow === 'propose') {
  result.proposals = [await propose('desktop'), await propose('mobile')];
  for (const entry of result.proposals) {
    validateSnapshot(`${options.state}/community/v${entry.version}`);
  }
  result.propose_edges = [await propose_edges('desktop'), await propose_edges('mobile')];
}
if (options.flow === 'flatness') {
  result.flatness = await flatness();
}
if (options.flow === 'all' || options.flow === 'developers') {
  result.developers = await developers();
}
if (options.flow === 'all' || options.flow === 'lazy') {
  result.lazy = await lazy();
}
console.log(JSON.stringify(result, null, 2));
if (options.flow === 'compare') {
  console.log(JSON.stringify({ compare: await compareViews() }, null, 2));
}
if (options.flow === 'account') {
  console.log(JSON.stringify({ account: await account() }, null, 2));
}
