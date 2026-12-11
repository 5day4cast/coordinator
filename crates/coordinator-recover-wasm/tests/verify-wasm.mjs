#!/usr/bin/env node
// Verifies the built `coordinator_recover_wasm.wasm` binary:
// 1. Lists imports via WebAssembly.Module.imports (must be exactly 1: env.random_bytes).
// 2. Checks exports (memory, alloc, free, call).
// 3. Runs the existing recover flow AND the frozen v1 fixture (events + kit) through the real
//    WASM binary using the hand-written `js/recover-wasm.js` glue.

import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { webcrypto } from 'node:crypto';
import { fileURLToPath } from 'node:url';
import path from 'node:path';
import { loadRecoveryWasm } from '../js/recover-wasm.js';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const wasmPath = process.argv[2];
if (!wasmPath) {
  console.error('Usage: verify-wasm.mjs <path-to-coordinator_recover_wasm.wasm>');
  process.exit(2);
}

const wasmBytes = readFileSync(wasmPath);
const mod = new WebAssembly.Module(wasmBytes);

// 1. Exactly one import: env.random_bytes.
const imports = WebAssembly.Module.imports(mod);
assert.deepEqual(
  imports,
  [{ module: 'env', name: 'random_bytes', kind: 'function' }],
  `Expected exactly one import (env.random_bytes), got: ${JSON.stringify(imports)}`
);

// 2. Required exports: memory, alloc, free, call.
const exportMap = new Map(WebAssembly.Module.exports(mod).map((e) => [e.name, e.kind]));
assert.equal(exportMap.get('memory'), 'memory');
assert.equal(exportMap.get('alloc'), 'function');
assert.equal(exportMap.get('free'), 'function');
assert.equal(exportMap.get('call'), 'function');

let rngCalls = 0;
const rng = (buf) => {
  rngCalls += 1;
  return webcrypto.getRandomValues(buf);
};

const tool = await loadRecoveryWasm(wasmBytes, rng);

// 3a. Built-in defaults work before init.
const defaults = tool.call({ op: 'defaults', network: 'signet' });
assert.ok(Array.isArray(defaults.relays) && defaults.relays.length > 0);

// 3b. Empty/negative flow (mirrors coordinator-wasm's walks_the_page_flow_without_records).
assert.throws(() => tool.call({ op: 'player_filter' }), /not initialized/);
const emptyInit = tool.call({ op: 'init', nsec: '01'.repeat(32), network: 'signet' });
assert.equal(emptyInit.network, 'signet');
assert.ok(rngCalls > 0, 'init must exercise env.random_bytes');
assert.ok(!JSON.stringify(emptyInit).includes('01'.repeat(32)));
assert.throws(() => tool.call({ op: 'player_filter' }));
tool.call({
  op: 'set_coordinator',
  pubkey: '79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798',
});
const pf = tool.call({ op: 'player_filter' });
assert.deepEqual(pf.kinds, [30078]);
assert.equal(pf['#b'].length, 1);
assert.equal(tool.call({ op: 'add_events', events: [{ not: 'an event' }] }).added, 0);
assert.throws(() => tool.call({ op: 'load' }), /No wallet backup/);
assert.throws(() => tool.call({ op: 'init', nsec: 'nsec1bad', network: 'signet' }));
assert.throws(() => tool.call({ op: 'init', nsec: '01'.repeat(32), network: 'litecoin' }));
tool.dispose();

// 3c. Full v1 fixture through both relay events and kit.
const fixturesDir = path.resolve(__dirname, '../../coordinator-recover/tests/fixtures/v1');
const bundle = JSON.parse(readFileSync(path.join(fixturesDir, 'events.json'), 'utf8'));
const kitText = readFileSync(path.join(fixturesDir, 'kit.json'), 'utf8');

for (const useKit of [false, true]) {
  const init = tool.call({
    op: 'init',
    nsec: bundle.player_secret_hex,
    network: bundle.network,
  });
  assert.equal(init.network, 'signet');
  assert.ok(!JSON.stringify(init).includes(bundle.player_secret_hex));

  if (useKit) {
    const kitRes = tool.call({ op: 'add_kit', kit: kitText });
    assert.ok(kitRes.relays.length > 0);
  } else {
    tool.call({ op: 'set_coordinator', pubkey: bundle.coordinator_pubkey });
    const added = tool.call({ op: 'add_events', events: bundle.events });
    assert.equal(added.added, bundle.events.length);
  }

  const loaded = tool.call({ op: 'load' });
  assert.equal(loaded.entries, 1 + bundle.won_entries.length);
  assert.deepEqual(loaded.warnings, []);

  tool.call({
    op: 'set_escrow_state',
    entry_id: bundle.escrowed_entry_id,
    state: { kind: 'live', expires_at: bundle.refund_locktime + 86400 },
  });

  const chainAnswers = [];
  for (const won of bundle.won_entries) {
    const [txid] = won.funding_outpoint.split(':');
    chainAnswers.push({ tx: { txid, status: { confirmed_height: 900 } } });
    chainAnswers.push({
      outspend: {
        outpoint: won.funding_outpoint,
        outspend: { spent_by: null, confirmed_height: null },
      },
    });
  }
  tool.call({ op: 'add_chain', answers: chainAnswers });
  tool.call({ op: 'set_tip', height: 1000, median_time_past: 1899990000 });

  const inspected = tool.call({ op: 'inspect', now: bundle.refund_locktime + 1 });
  assert.deepEqual(inspected.warnings, []);
  assert.deepEqual(inspected.missing, []);
  assert.equal(inspected.reports.length, 1 + bundle.won_entries.length);
  assert.ok(!JSON.stringify(inspected).includes(bundle.player_secret_hex));
  assert.ok(!JSON.stringify(inspected).includes('44'.repeat(32)));

  // Drive all 3 claim steps (outcome -> split -> win) on every won entry (whole, gzip, parts).
  // Valid Signet P2WPKH address (OP_0 <20 zero bytes>).
  const destAddress = 'tb1qqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqqq0l98cr';
  for (const won of bundle.won_entries) {
    const c1 = tool.call({
      op: 'claim',
      entry_id: won.entry_id,
      address: '',
      fee_rate_sat_vb: 2.0,
    });
    assert.deepEqual(c1.missing, []);
    assert.equal(c1.plan.steps.length, 1);
    assert.equal(c1.plan.steps[0].label, 'outcome');
    const outcomeTxid = c1.plan.steps[0].txid;

    tool.call({
      op: 'add_chain',
      answers: [
        {
          outspend: {
            outpoint: won.funding_outpoint,
            outspend: { spent_by: outcomeTxid, confirmed_height: 1001 },
          },
        },
        {
          outspend: {
            outpoint: `${outcomeTxid}:0`,
            outspend: { spent_by: null, confirmed_height: null },
          },
        },
      ],
    });
    tool.call({ op: 'set_tip', height: 1073, median_time_past: 0 });
    const c2 = tool.call({
      op: 'claim',
      entry_id: won.entry_id,
      address: '',
      fee_rate_sat_vb: 2.0,
    });
    assert.equal(c2.plan.steps.length, 1);
    assert.equal(c2.plan.steps[0].label, 'split');
    const splitTxid = c2.plan.steps[0].txid;

    tool.call({
      op: 'add_chain',
      answers: [
        {
          outspend: {
            outpoint: `${outcomeTxid}:0`,
            outspend: { spent_by: splitTxid, confirmed_height: 1074 },
          },
        },
        {
          outspend: {
            outpoint: `${splitTxid}:0`,
            outspend: { spent_by: null, confirmed_height: null },
          },
        },
        {
          outspend: {
            outpoint: `${splitTxid}:1`,
            outspend: { spent_by: null, confirmed_height: null },
          },
        },
      ],
    });
    tool.call({ op: 'set_tip', height: 1146, median_time_past: 0 });
    const c3 = tool.call({
      op: 'claim',
      entry_id: won.entry_id,
      address: destAddress,
      fee_rate_sat_vb: 2.0,
    });
    assert.equal(c3.plan.steps.length, 1);
    assert.equal(c3.plan.steps[0].label, 'win');
    assert.ok(c3.plan.steps[0].hex.length > 0);
    assert.ok(!c3.plan.steps[0].hex.includes(bundle.player_secret_hex));
    assert.ok(!c3.plan.steps[0].hex.includes('44'.repeat(32)));
  }

  tool.dispose();
}

console.log(
  `OK: ${path.basename(wasmPath)} (${wasmBytes.length} bytes), 1 import (env.random_bytes), v1 events+kit verified`
);
