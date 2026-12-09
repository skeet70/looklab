// SPDX-License-Identifier: AGPL-3.0-or-later
// Tests the draft store against actual browser IndexedDB and Web Locks, without a Rust build.
// Use the same PLAYWRIGHT_MODULE and PLAYWRIGHT_BROWSERS_PATH as client-errors.mjs.
import { readFile } from 'node:fs/promises';
import { createServer } from 'node:http';
import { pathToFileURL } from 'node:url';
import assert from 'node:assert/strict';

const source = await readFile(new URL('../../crates/looklab-web/src/files.rs', import.meta.url), 'utf8');
const script = source.match(/#\[wasm_bindgen\(inline_js = r#"\n([\s\S]*?)\n"#\)\]/)?.[1];
assert.ok(script, 'draft store module is available');
const server = createServer((request, response) => {
  if (request.url === '/store.js') {
    response.writeHead(200, { 'Content-Type': 'text/javascript' });
    response.end(script);
  } else {
    response.writeHead(200, { 'Content-Type': 'text/html' });
    response.end('<!doctype html><title>Draft storage check</title>');
  }
});
const playwright = process.env.PLAYWRIGHT_MODULE
  ? await import(pathToFileURL(process.env.PLAYWRIGHT_MODULE).href)
  : await import('playwright-core');
const { chromium } = playwright.default ?? playwright;
await new Promise(resolve => server.listen(0, '127.0.0.1', resolve));
let browser;
try {
  browser = await chromium.launch();
  const context = await browser.newContext();
  const origin = `http://127.0.0.1:${server.address().port}`;
  async function open() {
    const page = await context.newPage();
    await page.goto(origin);
    await page.evaluate(async () => {
      const { ContributionDraftStore } = await import('/store.js');
      window.draftStore = new ContributionDraftStore();
    });
    return page;
  }
  const first = await open();
  const second = await open();
  assert.equal(await first.evaluate(() => draftStore.claim()), true);
  assert.equal(await second.evaluate(() => draftStore.claim()), false);
  assert.equal(await second.evaluate(() => draftStore.clear().then(() => true, () => false)), false);
  await first.evaluate(async () => {
    const store = draftStore;
    await store.replaceFiles([[0, new Blob(['original'])]]);
    store.schedule('original draft', false);
    if (await store.settings() !== 'original draft') throw new Error('draft not saved');
    const rejected = operation => operation.then(() => false, () => true);
    await store.beginPrepared();
    if (!await rejected(store.putPreparedGroup(1, new Uint8Array([9])))) throw new Error('out-of-order prepared chunk accepted');
    await store.putPreparedGroup(0, new Uint8Array([1, 2]));
    if (!await rejected(store.finishPrepared(2, 'incomplete samples', 'wrong draft'))) throw new Error('incomplete prepared header accepted');
    if (!await rejected(store.startJournal('frozen draft', 'first journal'))) {
      throw new Error('journal without prepared samples was accepted');
    }
    if (await store.settings() !== 'original draft') throw new Error('failed start changed draft');
    if (await (await store.file(0)).text() !== 'original') throw new Error('failed start removed files');
    if (await store.samples() !== undefined) throw new Error('incomplete prepared chunks became a ready header');
    if ((await store.preparedGroup(0))[0] !== 1) throw new Error('failed start removed incomplete chunk');
    await store.beginPrepared();
    if (await store.preparedGroup(0) !== undefined) throw new Error('new preparation kept previous incomplete chunks');
    await store.putPreparedGroup(0, new Uint8Array([3, 4]));
    await store.finishPrepared(1, 'obsolete samples', 'prepared draft');
    if (await store.settings() !== 'prepared draft' || await store.samples() !== 'obsolete samples') {
      throw new Error('preparation header and settings were not both committed');
    }
    await store.beginPrepared();
    await store.putPreparedGroup(0, new Uint8Array([10]));
    await store.putPreparedGroup(1, new Uint8Array([20]));
    const header = JSON.stringify({ group_count: 2 });
    await store.finishPrepared(2, header, 'before retry');
    const replacement = JSON.stringify({ group_count: 2, retry: true });
    if (!await rejected(store.replacePrepared(2, [1, () => {}], replacement, 'failed retry'))) {
      throw new Error('uncloneable retry group accepted');
    }
    if (await store.samples() !== header || await store.settings() !== 'before retry' ||
        (await store.preparedGroup(0))[0] !== 10 || (await store.preparedGroup(1))[0] !== 20) {
      throw new Error('failed capture retry modified the prepared snapshot');
    }
    await store.replacePrepared(2, [1, new Uint8Array([30])], replacement, 'after retry');
    if (await store.samples() !== replacement || await store.settings() !== 'after retry' ||
        (await store.preparedGroup(0))[0] !== 20 || (await store.preparedGroup(1))[0] !== 30) {
      throw new Error('capture retry did not preserve moved group and replace capture atomically');
    }
    store.schedule('original draft', false);
    await store.settings();
    if (await store.samples() !== undefined || await store.preparedGroup(0) !== undefined) {
      throw new Error('invalidated settings kept the prepared header or chunks');
    }
    // If writing the replacement fails after clear was queued, the whole transaction must abort.
    if (!await rejected(store.replaceFiles([[0, () => {}]]))) throw new Error('uncloneable file accepted');
    if (await store.settings() !== 'original draft') throw new Error('failed replacement erased draft');
    await store.beginPrepared();
    await store.putPreparedGroup(0, new Uint8Array([5, 6]));
    const prepared = store.finishPrepared(1, 'original samples', 'prepared draft');
    store.schedule('pending edit', true);
    await store.startJournal('frozen draft', 'first journal');
    await prepared;
    if (await store.settings() !== 'frozen draft') throw new Error('frozen draft not persisted');
    if (await store.samples() !== 'original samples') throw new Error('prepared samples not retained');
    if (await store.journal() !== 'first journal') throw new Error('journal not persisted');
    if (!await rejected(store.startJournal('wrong draft', 'wrong journal'))) throw new Error('duplicate journal accepted');
    if (!await rejected(store.replaceFiles([]))) throw new Error('journal did not guard file replacement');
    if (!await rejected(store.beginPrepared())) throw new Error('journal did not guard preparation reset');
    if (!await rejected(store.putPreparedGroup(0, new Uint8Array([9])))) throw new Error('journal did not guard prepared chunks');
    if (!await rejected(store.finishPrepared(1, 'wrong samples', 'wrong draft'))) throw new Error('journal did not guard prepared header');
    if (!await rejected(store.replacePrepared(1, [new Uint8Array([9])], 'wrong samples', 'wrong draft'))) throw new Error('journal did not guard capture retry');
    store.schedule('wrong draft', false);
    store.flush();
    if (await store.settings() !== 'frozen draft') throw new Error('stale settings replaced frozen draft');
    if (await store.samples() !== 'original samples') throw new Error('stale settings removed samples');
    if ((await store.preparedGroup(0))[0] !== 5) throw new Error('stale mutations replaced prepared chunks');
    const originalClear = IDBObjectStore.prototype.clear;
    IDBObjectStore.prototype.clear = function () {
      const request = originalClear.call(this);
      this.transaction.abort();
      return request;
    };
    try {
      if (!await rejected(store.clear())) throw new Error('aborted clear succeeded');
    } finally {
      IDBObjectStore.prototype.clear = originalClear;
    }
    if (await store.settings() !== 'frozen draft' || await store.journal() !== 'first journal') {
      throw new Error('failed clear removed draft or journal');
    }
    const update = store.saveJournal('updated journal');
    const releasing = store.release();
    if (!await rejected(store.saveJournal('late journal'))) throw new Error('released store accepted writes');
    await update;
    await releasing;
  });
  const resumed = await open();
  assert.equal(await resumed.evaluate(() => draftStore.claim()), true);
  assert.deepEqual(await resumed.evaluate(async () => ({
    draft: await draftStore.settings(),
    journal: await draftStore.journal(),
    samples: await draftStore.samples(),
    chunk: Array.from(await draftStore.preparedGroup(0)),
    file: await (await draftStore.file(0)).text(),
  })), {
    draft: 'frozen draft', journal: 'updated journal', samples: 'original samples', chunk: [5, 6], file: 'original',
  });
  await resumed.evaluate(async () => {
    await draftStore.clear();
    if (await draftStore.journal() !== undefined) throw new Error('explicit clear left journal');
    if (await draftStore.settings() !== undefined) throw new Error('explicit clear left draft');
    if (await draftStore.samples() !== undefined || await draftStore.preparedGroup(0) !== undefined) {
      throw new Error('explicit clear left prepared header or chunk');
    }
    if (await draftStore.saveJournal('late receipt').then(() => true, () => false)) {
      throw new Error('journal update recreated cleared draft');
    }
    await draftStore.release();
  });
  await second.evaluate(() => draftStore.release());
  console.log('Draft store lease and journal checks passed.');
} finally {
  if (browser) await browser.close();
  await new Promise(resolve => server.close(resolve));
}
