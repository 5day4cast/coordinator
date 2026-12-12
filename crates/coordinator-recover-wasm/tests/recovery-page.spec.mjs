#!/usr/bin/env node
// Browser test for the single-file guided recovery page (`5day4cast-recovery.html`).
// Opens the real assembled file from disk (`file://`, Origin `null`) in Chromium under its
// production `<meta>` CSP, serves a Mutinynet/Signet player's real signed recovery events over a
// mocked `wss://5day4cast.com/relay` WebSocket and Esplora responses over `https://mutinynet.com/api`,
// and verifies:
// 1. Auditor invariants: single `fetch`, single `WebSocket`, valid script SHA-256 CSP, version+commit footer.
// 2. Key-file input (`5day4cast-recovery-key-*.txt`) and password-manager fields (`autocomplete="username"`
//    + `autocomplete="current-password"`).
// 3. Default path requires zero settings: finds the Mutinynet player's entries and displays plain-English cards.
// 4. Preview shows inputs, outputs, destination, fee, and raw hex; NOTHING is broadcast before clicking Broadcast.
// 5. Clicking Broadcast sends `POST https://mutinynet.com/api/tx` with `Content-Type: text/plain` and exact signed tx hex.
// 6. Request log lists outbound hosts and purposes.

import assert from 'node:assert/strict';
import {
  createCipheriv,
  createDecipheriv,
  createECDH,
  createHash,
  createHmac,
  randomBytes,
  scryptSync,
  timingSafeEqual,
} from 'node:crypto';
import { readFileSync, writeFileSync, mkdtempSync, rmSync } from 'node:fs';
import { createServer } from 'node:http';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { fileURLToPath, pathToFileURL } from 'node:url';
import { createRequire } from 'node:module';

function hkdfExpandSha256(prk, info, length) {
  const blocks = [];
  let prev = Buffer.alloc(0);
  let counter = 1;
  while (Buffer.concat(blocks).length < length) {
    prev = createHmac('sha256', prk).update(prev).update(info).update(Buffer.from([counter])).digest();
    blocks.push(prev);
    counter += 1;
  }
  return Buffer.concat(blocks).subarray(0, length);
}

function nip44DecryptV2(secretHex, peerXOnlyHex, payloadB64) {
  const raw = Buffer.from(payloadB64, 'base64');
  assert.equal(raw[0], 2, 'expected NIP-44 v2');
  const nonce = raw.subarray(1, 33);
  const ciphertext = raw.subarray(33, raw.length - 32);
  const mac = raw.subarray(raw.length - 32);
  const ecdh = createECDH('secp256k1');
  ecdh.setPrivateKey(Buffer.from(secretHex, 'hex'));
  const sharedX = ecdh.computeSecret(Buffer.concat([Buffer.from([0x02]), Buffer.from(peerXOnlyHex, 'hex')]));
  const convKey = createHmac('sha256', Buffer.from('nip44-v2', 'utf8')).update(sharedX).digest();
  const keys = hkdfExpandSha256(convKey, nonce, 76);
  const chachaKey = keys.subarray(0, 32);
  const chachaNonce = keys.subarray(32, 44);
  const hmacKey = keys.subarray(44, 76);
  const expectedMac = createHmac('sha256', hmacKey).update(nonce).update(ciphertext).digest();
  assert.ok(timingSafeEqual(mac, expectedMac), 'invalid NIP-44 MAC');
  // Node OpenSSL chacha20 IV is 16 bytes: 4-byte little-endian counter (0) || 12-byte nonce.
  const iv = Buffer.concat([Buffer.alloc(4), chachaNonce]);
  const decipher = createDecipheriv('chacha20', chachaKey, iv);
  const padded = Buffer.concat([decipher.update(ciphertext), decipher.final()]);
  const unpaddedLen = padded.readUInt16BE(0);
  return padded.subarray(2, 2 + unpaddedLen).toString('utf8');
}

function nip44PaddedLen(unpaddedLen) {
  if (unpaddedLen <= 32) return 32;
  const nextPow = 1 << (32 - Math.clz32(unpaddedLen - 1));
  const chunk = nextPow <= 256 ? 32 : nextPow / 8;
  return chunk * (Math.floor((unpaddedLen - 1) / chunk) + 1);
}

function nip44EncryptV2(secretHex, peerXOnlyHex, plaintext) {
  const pt = Buffer.from(plaintext, 'utf8');
  const paddedLen = nip44PaddedLen(pt.length);
  const padded = Buffer.alloc(2 + paddedLen);
  padded.writeUInt16BE(pt.length, 0);
  pt.copy(padded, 2);
  const ecdh = createECDH('secp256k1');
  ecdh.setPrivateKey(Buffer.from(secretHex, 'hex'));
  const sharedX = ecdh.computeSecret(Buffer.concat([Buffer.from([0x02]), Buffer.from(peerXOnlyHex, 'hex')]));
  const convKey = createHmac('sha256', Buffer.from('nip44-v2', 'utf8')).update(sharedX).digest();
  const nonce = randomBytes(32);
  const keys = hkdfExpandSha256(convKey, nonce, 76);
  const chachaKey = keys.subarray(0, 32);
  const chachaNonce = keys.subarray(32, 44);
  const hmacKey = keys.subarray(44, 76);
  const iv = Buffer.concat([Buffer.alloc(4), chachaNonce]);
  const cipher = createCipheriv('chacha20', chachaKey, iv);
  const ct = Buffer.concat([cipher.update(padded), cipher.final()]);
  const mac = createHmac('sha256', hmacKey).update(nonce).update(ct).digest();
  return Buffer.concat([Buffer.from([2]), nonce, ct, mac]).toString('base64');
}

const SECP_P = 0xfffffffffffffffffffffffffffffffffffffffffffffffffffffffefffffc2fn;
const SECP_N = 0xfffffffffffffffffffffffffffffffebaaedce6af48a03bbfd25e8cd0364141n;
const SECP_G = [
  0x79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798n,
  0x483ada7726a3c4655da4fbfc0e1108a8fd17b448a68554199c47d08ffb10d4b8n,
];
function mod(a, m) {
  const r = a % m;
  return r >= 0n ? r : r + m;
}
function modPow(base, exp, m) {
  let res = 1n;
  let b = mod(base, m);
  let e = exp;
  while (e > 0n) {
    if (e & 1n) res = (res * b) % m;
    b = (b * b) % m;
    e >>= 1n;
  }
  return res;
}
function pointAdd(p1, p2) {
  if (!p1) return p2;
  if (!p2) return p1;
  const [x1, y1] = p1;
  const [x2, y2] = p2;
  if (x1 === x2 && y1 !== y2) return null;
  const lam =
    x1 === x2
      ? mod(3n * x1 * x1 * modPow(2n * y1, SECP_P - 2n, SECP_P), SECP_P)
      : mod((y2 - y1) * modPow(x2 - x1, SECP_P - 2n, SECP_P), SECP_P);
  const x3 = mod(lam * lam - x1 - x2, SECP_P);
  const y3 = mod(lam * (x1 - x3) - y1, SECP_P);
  return [x3, y3];
}
function pointMul(k, pt = SECP_G) {
  let res = null;
  let addend = pt;
  let n = k;
  while (n > 0n) {
    if (n & 1n) res = pointAdd(res, addend);
    addend = pointAdd(addend, addend);
    n >>= 1n;
  }
  return res;
}
function bigIntToBytes32(n) {
  return Buffer.from(n.toString(16).padStart(64, '0'), 'hex');
}
function taggedHash(tag, ...parts) {
  const th = createHash('sha256').update(tag, 'utf8').digest();
  const h = createHash('sha256').update(th).update(th);
  for (const part of parts) h.update(part);
  return h.digest();
}
function bip340Sign(secretHex, msg32) {
  let d = BigInt(`0x${secretHex}`);
  const P = pointMul(d);
  if (P[1] & 1n) d = SECP_N - d;
  const px = bigIntToBytes32(P[0]);
  const aux = Buffer.alloc(32);
  const t = Buffer.alloc(32);
  const dBytes = bigIntToBytes32(d);
  const auxHash = taggedHash('BIP0340/aux', aux);
  for (let i = 0; i < 32; i += 1) t[i] = dBytes[i] ^ auxHash[i];
  const k0 = BigInt(`0x${taggedHash('BIP0340/nonce', t, px, msg32).toString('hex')}`) % SECP_N;
  const R = pointMul(k0);
  const k = R[1] & 1n ? SECP_N - k0 : k0;
  const rx = bigIntToBytes32(R[0]);
  const e = BigInt(`0x${taggedHash('BIP0340/challenge', rx, px, msg32).toString('hex')}`) % SECP_N;
  const s = mod(k + e * d, SECP_N);
  return Buffer.concat([rx, bigIntToBytes32(s)]).toString('hex');
}
function signNostrEvent(secretHex, { kind, created_at, tags, content }) {
  const pubkey = xOnlyPubkeyFromSecret(secretHex);
  const preimage = JSON.stringify([0, pubkey, created_at, kind, tags, content]);
  const idBuf = createHash('sha256').update(preimage, 'utf8').digest();
  const sig = bip340Sign(secretHex, idBuf);
  return { id: idBuf.toString('hex'), pubkey, created_at, kind, tags, content, sig };
}
function sealPasskeyCopyForTest(secretHex, prfOutputBuf, credentialId) {
  const sk = Buffer.from(secretHex, 'hex');
  const pkHex = xOnlyPubkeyFromSecret(secretHex);
  const npub = bech32Encode('npub', Buffer.from(pkHex, 'hex'));
  const prk = createHmac('sha256', Buffer.from('5day4cast-passkey-seal-v1', 'utf8'))
    .update(prfOutputBuf)
    .digest();
  const key = hkdfExpandSha256(prk, Buffer.from(`v1:${credentialId}:${npub}`, 'utf8'), 32);
  const nonce = randomBytes(24);
  const subkey = hchacha20(key, nonce.subarray(0, 16));
  const chachaNonce = Buffer.concat([Buffer.alloc(4), nonce.subarray(16, 24)]);
  const aad = Buffer.from(`5day4cast-passkey-seal:v1:${credentialId}:${npub}`, 'utf8');
  const cipher = createCipheriv('chacha20-poly1305', subkey, chachaNonce, { authTagLength: 16 });
  cipher.setAAD(aad);
  const ct = Buffer.concat([cipher.update(sk), cipher.final(), cipher.getAuthTag()]);
  return {
    v: 1,
    credential_id: credentialId,
    npub,
    cipher: 'xchacha20poly1305',
    nonce: nonce.toString('base64'),
    ciphertext: ct.toString('base64'),
  };
}

function xOnlyPubkeyFromSecret(secretHex) {
  const ecdh = createECDH('secp256k1');
  ecdh.setPrivateKey(Buffer.from(secretHex, 'hex'));
  return ecdh.getPublicKey('hex', 'compressed').slice(2);
}

function readCompactSize(buf, offset) {
  const first = buf[offset];
  if (first < 0xfd) return [first, offset + 1];
  if (first === 0xfd) return [buf.readUInt16LE(offset + 1), offset + 3];
  if (first === 0xfe) return [buf.readUInt32LE(offset + 1), offset + 5];
  return [Number(buf.readBigUInt64LE(offset + 1)), offset + 9];
}

function writeCompactSize(n) {
  if (n < 0xfd) return Buffer.from([n]);
  if (n <= 0xffff) {
    const b = Buffer.alloc(3);
    b[0] = 0xfd;
    b.writeUInt16LE(n, 1);
    return b;
  }
  const b = Buffer.alloc(5);
  b[0] = 0xfe;
  b.writeUInt32LE(n, 1);
  return b;
}

function sha256Buf(...parts) {
  const h = createHash('sha256');
  for (const part of parts) h.update(part);
  return h.digest();
}

// Add a BIP-340 Tapscript signature (SIGHASH_DEFAULT) for `secretHex` to input 0 of a 1-input PSBT.
function signSingleInputTapscriptPsbt(psbtB64, secretHex) {
  const raw = Buffer.from(psbtB64, 'base64');
  assert.equal(raw.subarray(0, 5).toString('hex'), '70736274ff', 'expected PSBT magic');
  let off = 5;
  let unsignedTx = null;
  while (raw[off] !== 0x00) {
    const [kLen, kStart] = readCompactSize(raw, off);
    const key = raw.subarray(kStart, kStart + kLen);
    const [vLen, vStart] = readCompactSize(raw, kStart + kLen);
    const val = raw.subarray(vStart, vStart + vLen);
    if (key.length === 1 && key[0] === 0x00) unsignedTx = val;
    off = vStart + vLen;
  }
  off += 1; // end of global map
  assert.ok(unsignedTx, 'PSBT missing unsigned tx');

  let witnessUtxo = null;
  let tapLeafScript = null;
  let tapLeafVersion = 0xc0;
  while (raw[off] !== 0x00) {
    const [kLen, kStart] = readCompactSize(raw, off);
    const key = raw.subarray(kStart, kStart + kLen);
    const [vLen, vStart] = readCompactSize(raw, kStart + kLen);
    const val = raw.subarray(vStart, vStart + vLen);
    if (key.length === 1 && key[0] === 0x01) witnessUtxo = val;
    if (key.length > 1 && key[0] === 0x15) {
      tapLeafScript = val.subarray(0, val.length - 1);
      tapLeafVersion = val[val.length - 1];
    }
    off = vStart + vLen;
  }
  const inputEnd = off;
  assert.ok(witnessUtxo && tapLeafScript, 'PSBT input 0 missing witness_utxo or tap_leaf_script');

  // Parse 1-input legacy unsigned tx: version(4) | vin_cnt(1) | prevout(36) | scriptSig | seq(4) | vout_cnt | outputs | locktime(4)
  const version = unsignedTx.subarray(0, 4);
  const [vinCnt, vinOff] = readCompactSize(unsignedTx, 4);
  assert.equal(vinCnt, 1, 'expected 1-input tx');
  const prevout = unsignedTx.subarray(vinOff, vinOff + 36);
  const [sigLen, sigStart] = readCompactSize(unsignedTx, vinOff + 36);
  const seqOff = sigStart + sigLen;
  const sequence = unsignedTx.subarray(seqOff, seqOff + 4);
  const [, voutStart] = readCompactSize(unsignedTx, seqOff + 4);
  const locktime = unsignedTx.subarray(unsignedTx.length - 4);
  const outputsBytes = unsignedTx.subarray(voutStart, unsignedTx.length - 4);

  const amount = witnessUtxo.subarray(0, 8);
  const spkWithLen = witnessUtxo.subarray(8);
  const leafHash = taggedHash(
    'TapLeaf',
    Buffer.from([tapLeafVersion]),
    writeCompactSize(tapLeafScript.length),
    tapLeafScript,
  );
  const sigMsg = Buffer.concat([
    Buffer.from([0x00, 0x00]), // epoch=0, hash_type=SIGHASH_DEFAULT
    version,
    locktime,
    sha256Buf(prevout),
    sha256Buf(amount),
    sha256Buf(spkWithLen),
    sha256Buf(sequence),
    sha256Buf(outputsBytes),
    Buffer.from([0x02]), // spend_type = ext_flag (1) << 1
    Buffer.alloc(4), // input_index = 0
    leafHash,
    Buffer.from([0x00]), // key_version = 0
    Buffer.from([0xff, 0xff, 0xff, 0xff]), // codesep_pos = 0xffffffff
  ]);
  const sighash = taggedHash('TapSighash', sigMsg);
  const sigBytes = Buffer.from(bip340Sign(secretHex, sighash), 'hex');
  const xOnly = Buffer.from(xOnlyPubkeyFromSecret(secretHex), 'hex');
  const sigKey = Buffer.concat([Buffer.from([0x14]), xOnly, leafHash]);
  const entry = Buffer.concat([writeCompactSize(sigKey.length), sigKey, writeCompactSize(sigBytes.length), sigBytes]);
  return Buffer.concat([raw.subarray(0, inputEnd), entry, raw.subarray(inputEnd)]).toString('base64');
}

const BASE58_ALPHABET = '123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz';
function base58CheckEncode(payload) {
  const checksum = createHash('sha256').update(createHash('sha256').update(payload).digest()).digest().subarray(0, 4);
  const full = Buffer.concat([payload, checksum]);
  let num = BigInt(`0x${full.toString('hex')}`);
  let out = '';
  while (num > 0n) {
    out = BASE58_ALPHABET[Number(num % 58n)] + out;
    num /= 58n;
  }
  for (const byte of full) {
    if (byte === 0) out = `1${out}`;
    else break;
  }
  return out;
}

function sha256d(buf) {
  return createHash('sha256').update(createHash('sha256').update(buf).digest()).digest();
}

function txidFromRawTx(txBuf) {
  return Buffer.from(sha256d(txBuf)).reverse().toString('hex');
}

function writeVarInt(n) {
  if (n < 0xfd) return Buffer.from([n]);
  if (n <= 0xffff) {
    const b = Buffer.alloc(3);
    b[0] = 0xfd;
    b.writeUInt16LE(n, 1);
    return b;
  }
  const b = Buffer.alloc(5);
  b[0] = 0xfe;
  b.writeUInt32LE(n, 1);
  return b;
}

function serializeLegacyTx(version, inputs, outputs, locktime = 0) {
  const parts = [];
  const v = Buffer.alloc(4);
  v.writeInt32LE(version, 0);
  parts.push(v, writeVarInt(inputs.length));
  for (const inp of inputs) {
    const prevHash = Buffer.from(inp.txid, 'hex').reverse();
    const vout = Buffer.alloc(4);
    vout.writeUInt32LE(inp.vout, 0);
    const script = inp.scriptSig || Buffer.alloc(0);
    const seq = Buffer.alloc(4);
    seq.writeUInt32LE(inp.sequence ?? 0xfffffffd, 0);
    parts.push(prevHash, vout, writeVarInt(script.length), script, seq);
  }
  parts.push(writeVarInt(outputs.length));
  for (const out of outputs) {
    const val = Buffer.alloc(8);
    val.writeBigUInt64LE(BigInt(out.value), 0);
    parts.push(val, writeVarInt(out.scriptPubKey.length), out.scriptPubKey);
  }
  const lt = Buffer.alloc(4);
  lt.writeUInt32LE(locktime, 0);
  parts.push(lt);
  return Buffer.concat(parts);
}

function makeSignetFeeCoin(secretHex = '77'.repeat(32), valueSat = 100000) {
  const sk = Buffer.from(secretHex, 'hex');
  // Testnet/signet compressed WIF: version 0xef || 32-byte key || 0x01.
  const wif = base58CheckEncode(Buffer.concat([Buffer.from([0xef]), sk, Buffer.from([0x01])]));
  const ecdh = createECDH('secp256k1');
  ecdh.setPrivateKey(sk);
  const compPub = ecdh.getPublicKey(null, 'compressed');
  const hash160 = createHash('ripemd160').update(createHash('sha256').update(compPub).digest()).digest();
  const scriptPubKey = Buffer.concat([Buffer.from([0x00, 0x14]), hash160]);
  const rawTx = serializeLegacyTx(
    2,
    [{ txid: '12'.repeat(32), vout: 0, sequence: 0xffffffff }],
    [{ value: valueSat, scriptPubKey }],
    0,
  );
  const txid = txidFromRawTx(rawTx);
  return { wif, txid, vout: 0, outpoint: `${txid}:0`, hex: rawTx.toString('hex') };
}

function buildPsbtWithTapKeySig(unsignedTxBuf, sig64 = Buffer.alloc(64, 0x42)) {
  const kv = (keyBuf, valBuf) =>
    Buffer.concat([writeVarInt(keyBuf.length), keyBuf, writeVarInt(valBuf.length), valBuf]);
  // PSBT magic "psbt\xff"
  // Global: key 0x00 = unsigned tx, separator 0x00
  // Input 0: key 0x13 (PSBT_IN_TAP_KEY_SIG) = 64-byte Schnorr sig, separator 0x00
  // Outputs: one 0x00 separator per output (2 outputs in our virtual tx)
  return Buffer.concat([
    Buffer.from([0x70, 0x73, 0x62, 0x74, 0xff]),
    kv(Buffer.from([0x00]), unsignedTxBuf),
    Buffer.from([0x00]),
    kv(Buffer.from([0x13]), sig64),
    Buffer.from([0x00]),
    Buffer.from([0x00]),
    Buffer.from([0x00]),
  ]).toString('base64');
}

const BECH32_CHARSET = 'qpzry9x8gf2tvdw0s3jn54khce6mua7l';
function bech32Polymod(values) {
  let chk = 1;
  const gen = [0x3b6a57b2, 0x26508e6d, 0x1ea119fa, 0x3d4233dd, 0x2a1462b3];
  for (const v of values) {
    const top = chk >> 25;
    chk = ((chk & 0x1ffffff) << 5) ^ v;
    for (let i = 0; i < 5; i += 1) {
      if ((top >> i) & 1) chk ^= gen[i];
    }
  }
  return chk;
}
function bech32Encode(hrp, bytes) {
  const data = [];
  let acc = 0;
  let bits = 0;
  for (const b of bytes) {
    acc = (acc << 8) | b;
    bits += 8;
    while (bits >= 5) {
      bits -= 5;
      data.push((acc >> bits) & 31);
    }
  }
  if (bits > 0) data.push((acc << (5 - bits)) & 31);
  const hrpExp = [...hrp].map((c) => c.charCodeAt(0) >> 5).concat([0], [...hrp].map((c) => c.charCodeAt(0) & 31));
  const polymod = bech32Polymod(hrpExp.concat(data, [0, 0, 0, 0, 0, 0])) ^ 1;
  const checksum = Array.from({ length: 6 }, (_, i) => (polymod >> (5 * (5 - i))) & 31);
  return `${hrp}1${data.concat(checksum).map((d) => BECH32_CHARSET[d]).join('')}`;
}

function rotl32(v, c) {
  return ((v << c) | (v >>> (32 - c))) >>> 0;
}
function quarterRound(s, a, b, c, d) {
  s[a] = (s[a] + s[b]) >>> 0; s[d] = rotl32(s[d] ^ s[a], 16);
  s[c] = (s[c] + s[d]) >>> 0; s[b] = rotl32(s[b] ^ s[c], 12);
  s[a] = (s[a] + s[b]) >>> 0; s[d] = rotl32(s[d] ^ s[a], 8);
  s[c] = (s[c] + s[d]) >>> 0; s[b] = rotl32(s[b] ^ s[c], 7);
}
function hchacha20(key, nonce16) {
  const s = new Uint32Array(16);
  s[0] = 0x61707865; s[1] = 0x3320646e; s[2] = 0x79622d32; s[3] = 0x6b206574;
  for (let i = 0; i < 8; i += 1) s[4 + i] = key.readUInt32LE(i * 4);
  for (let i = 0; i < 4; i += 1) s[12 + i] = nonce16.readUInt32LE(i * 4);
  for (let i = 0; i < 10; i += 1) {
    quarterRound(s, 0, 4, 8, 12); quarterRound(s, 1, 5, 9, 13);
    quarterRound(s, 2, 6, 10, 14); quarterRound(s, 3, 7, 11, 15);
    quarterRound(s, 0, 5, 10, 15); quarterRound(s, 1, 6, 11, 12);
    quarterRound(s, 2, 7, 8, 13); quarterRound(s, 3, 4, 9, 14);
  }
  const out = Buffer.alloc(32);
  for (let i = 0; i < 4; i += 1) out.writeUInt32LE(s[i], i * 4);
  for (let i = 0; i < 4; i += 1) out.writeUInt32LE(s[12 + i], (4 + i) * 4);
  return out;
}

function sealDriveBackupForTest(secretHex, passphrase, { logN = 12, r = 1, p = 1 } = {}) {
  const sk = Buffer.from(secretHex, 'hex');
  const pkHex = xOnlyPubkeyFromSecret(secretHex);
  const npub = bech32Encode('npub', Buffer.from(pkHex, 'hex'));
  const salt = randomBytes(32);
  const nonce = randomBytes(24);
  const key = scryptSync(Buffer.from(passphrase, 'utf8'), salt, 32, {
    N: 1 << logN,
    r,
    p,
    maxmem: 256 * 1024 * 1024,
  });
  const subkey = hchacha20(key, nonce.subarray(0, 16));
  const chachaNonce = Buffer.concat([Buffer.alloc(4), nonce.subarray(16, 24)]);
  const aad = Buffer.from(`5day4cast/drive-backup/v1|${npub}|scrypt:${logN}:${r}:${p}`, 'utf8');
  const cipher = createCipheriv('chacha20-poly1305', subkey, chachaNonce, { authTagLength: 16 });
  cipher.setAAD(aad);
  const ct = Buffer.concat([cipher.update(sk), cipher.final(), cipher.getAuthTag()]);
  return JSON.stringify({
    v: 1,
    kdf: 'scrypt',
    log_n: logN,
    r,
    p,
    salt: salt.toString('base64'),
    cipher: 'xchacha20poly1305',
    nonce: nonce.toString('base64'),
    ciphertext: ct.toString('base64'),
    npub,
    note: 'Encrypted 5day4cast recovery key (nsec). Open with your backup passphrase at https://5day4cast.com/recover or with 5day4cast-recovery.html.',
  });
}

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const htmlPath = process.argv[2];
if (!htmlPath) {
  console.error('Usage: recovery-page.spec.mjs <path-to-5day4cast-recovery.html>');
  process.exit(2);
}

// Resolve playwright-core from e2e/node_modules or system NODE_PATH.
const require = createRequire(import.meta.url);
let playwright;
for (const candidate of [
  'playwright-core',
  path.resolve(__dirname, '../../../e2e/node_modules/playwright-core'),
  path.resolve(__dirname, '../../../e2e/node_modules/@playwright/test'),
]) {
  try {
    playwright = require(candidate);
    break;
  } catch (_) {
    // Try next candidate.
  }
}
if (!playwright) {
  throw new Error('Could not locate playwright-core');
}
const { chromium } = playwright;

// 1. Static auditor checks on the assembled HTML file.
const html = readFileSync(htmlPath, 'utf8');
const scriptMatch = html.match(/<script>([\s\S]*)<\/script>/);
assert.ok(scriptMatch, 'single inline <script> must be present');
const inlineScript = scriptMatch[1];

const expectedHash = createHash('sha256').update(inlineScript, 'utf8').digest('base64');
assert.ok(
  html.includes(`'sha256-${expectedHash}' 'wasm-unsafe-eval'`),
  'CSP meta tag must authorize the inline script by exact SHA-256 hash',
);
assert.equal((inlineScript.match(/\bfetch\b/g) || []).length, 1, 'fetch must appear exactly once');
assert.equal(
  (inlineScript.match(/\bWebSocket\b/g) || []).length,
  1,
  'WebSocket must appear exactly once',
);
assert.ok(html.includes('autocomplete="username"'), 'username field for password managers');
assert.ok(html.includes('autocomplete="current-password"'), 'password field for password managers');
assert.ok(/Commit <code>[0-9a-f]{7,40}<\/code>/.test(html), 'footer must show source commit');

// Load the frozen Signet/Mutinynet v1 fixture (real signed Nostr events + MuSig2 DLC contracts).
const fixtureDir = path.resolve(__dirname, '../../coordinator-recover/tests/fixtures/v1');
const bundle = JSON.parse(readFileSync(path.join(fixtureDir, 'events.json'), 'utf8'));
const wholeWon = bundle.won_entries.find((e) => e.label === 'whole');
assert.ok(wholeWon, 'whole won entry fixture');
const [fundingTxid, fundingVoutStr] = wholeWon.funding_outpoint.split(':');

// Create a realistic downloaded key file (`5day4cast-recovery-key-mutiny.txt`).
const scratchDir = mkdtempSync(path.join(tmpdir(), 'fcast11-'));
const keyFilePath = path.join(scratchDir, '5day4cast-recovery-key-mutiny.txt');
writeFileSync(
  keyFilePath,
  `${bundle.player_secret_hex}\nThis is your 5day4cast recovery key.\nUse 5day4cast-recovery.html to recover funds.\n`,
  'utf8',
);

const broadcasts = [];
const packageBroadcasts = [];
const arkSubmits = [];
const arkFinalizes = [];
const feeCoin = makeSignetFeeCoin('77'.repeat(32), 100000);
let escrowConfirmedOnChain = false;
const TEST_ARK_SERVER_SK = '1f'.repeat(32);
const TEST_ARK_SERVER_PK = '02505f234a81fe3af88625ebda259dbaec44c72b181e2f64735f8b8ec8d7cf7377';
const TEST_SIGNET_SWEEP_ADDR = 'tb1pqqqqp399et2xygdj5xreqhjjvcmzhxw4aywxecjdzew6hylgvsesf3hn0c';
const TEST_ARK_DEST =
  'tark1qqellv77udfmr20tun8dvju5vgudpf9vxe8jwhthrkn26fz96pawqfdy8nk05rsmrf8h94j26905e7n6sng8y059z8ykn2j5xcuw4xt846qj6x';
const [escrowTxid, escrowVoutStr] = bundle.escrow_outpoint.split(':');
let capturedEscrowScriptHex = null;
let arkDigestVersion = 1;
let forceOneDigestMismatch = true;
let browser;
try {
  browser = await chromium.launch({ headless: true });
  const context = await browser.newContext();
  const page = await context.newPage();
  await page.addInitScript((fixedNowMs) => {
    Date.now = () => fixedNowMs;
  }, (bundle.refund_locktime + 60) * 1000);

  const pageErrors = [];
  page.on('pageerror', (err) => pageErrors.push(String(err)));

  // Mock Nostr relay WebSocket (`wss://5day4cast.com/relay`).
  await page.routeWebSocket(/wss:\/\/.*/, (ws) => {
    ws.onMessage((raw) => {
      let msg;
      try {
        msg = JSON.parse(String(raw));
      } catch (_) {
        return;
      }
      if (!Array.isArray(msg) || msg[0] !== 'REQ') return;
      const subId = msg[1];
      const filters = msg.slice(2);
      for (const ev of bundle.events) {
        const matches = filters.some((f) => {
          if (f.kinds && !f.kinds.includes(ev.kind)) return false;
          if (f.authors && !f.authors.includes(ev.pubkey)) return false;
          if (f['#b']) {
            const bTag = ev.tags.find((t) => t[0] === 'b');
            if (!bTag || !f['#b'].includes(bTag[1])) return false;
          }
          if (f['#c']) {
            const cTag = ev.tags.find((t) => t[0] === 'c');
            if (!cTag || !f['#c'].includes(cTag[1])) return false;
          }
          return true;
        });
        if (matches) {
          ws.send(JSON.stringify(['EVENT', subId, ev]));
        }
      }
      ws.send(JSON.stringify(['EOSE', subId]));
    });
  });

  // Mock Esplora (`https://mutinynet.com/api/...`) and Oracle (`https://4casttruth.win/...`).
  const knownFundingTxids = new Set(bundle.won_entries.map((e) => e.funding_outpoint.split(':')[0]));
  await page.route(/^https:\/\/.*/, async (route) => {
    const req = route.request();
    const url = req.url();
    if (url.startsWith('https://mutinynet.com/api')) {
      const apiPath = url.slice('https://mutinynet.com/api'.length);
      if (req.method() === 'POST' && apiPath === '/tx') {
        const body = req.postData() || '';
        const ct = (req.headers()['content-type'] || '').toLowerCase();
        assert.ok(ct.startsWith('text/plain'), `POST /tx must use text/plain, got ${ct}`);
        broadcasts.push(body);
        return route.fulfill({ status: 200, contentType: 'text/plain', body: 'ok' });
      }
      if (req.method() === 'POST' && apiPath === '/txs/package') {
        const body = req.postData() || '';
        const ct = (req.headers()['content-type'] || '').toLowerCase();
        assert.ok(ct.startsWith('text/plain'), `POST /txs/package must use text/plain, got ${ct}`);
        const parsed = JSON.parse(body);
        assert.ok(Array.isArray(parsed) && parsed.length === 2, 'package must be [parent, child]');
        packageBroadcasts.push(parsed);
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ package_msg: 'success' }),
        });
      }
      if (apiPath === '/blocks/tip/hash') {
        return route.fulfill({ status: 200, contentType: 'text/plain', body: '00'.repeat(32) });
      }
      if (apiPath === `/block/${'00'.repeat(32)}`) {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ height: 1000, mediantime: 1899990000 }),
        });
      }
      if (apiPath === '/block-height/99') {
        return route.fulfill({ status: 200, contentType: 'text/plain', body: '22'.repeat(32) });
      }
      if (apiPath === `/block/${'22'.repeat(32)}`) {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ height: 99, mediantime: 1700000000 }),
        });
      }
      if (apiPath.startsWith('/block-height/')) {
        return route.fulfill({ status: 200, contentType: 'text/plain', body: '11'.repeat(32) });
      }
      if (apiPath === `/block/${'11'.repeat(32)}`) {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ height: 856, mediantime: 1899985680 }),
        });
      }
      const hexMatch = apiPath.match(/^\/tx\/([0-9a-f]{64})\/hex$/);
      if (hexMatch && hexMatch[1] === feeCoin.txid) {
        return route.fulfill({ status: 200, contentType: 'text/plain', body: feeCoin.hex });
      }
      const statusMatch = apiPath.match(/^\/tx\/([0-9a-f]{64})\/status$/);
      if (statusMatch) {
        if (knownFundingTxids.has(statusMatch[1]) || statusMatch[1] === feeCoin.txid) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ confirmed: true, block_height: 900 }),
          });
        }
        if (escrowConfirmedOnChain && statusMatch[1] === escrowTxid) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ confirmed: true, block_height: 100 }),
          });
        }
        return route.fulfill({ status: 404, body: 'not found' });
      }
      const outspendMatch = apiPath.match(/^\/tx\/([0-9a-f]{64})\/outspend\/(\d+)$/);
      if (outspendMatch) {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ spent: false }),
        });
      }
    }
    if (url.startsWith('https://arkd.example')) {
      const apiPath = url.slice('https://arkd.example'.length);
      if (req.method() === 'GET' && apiPath === '/v1/info') {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            signerPubkey: TEST_ARK_SERVER_PK,
            forfeitPubkey: TEST_ARK_SERVER_PK,
            checkpointTapscript: '51',
            dust: '330',
            vtxoMinAmount: '330',
            digest: `digest-v${arkDigestVersion}`,
          }),
        });
      }
      if (req.method() === 'GET' && apiPath.startsWith('/v1/indexer/vtxos')) {
        const scriptsParam = new URL(url).searchParams.get('scripts');
        if (scriptsParam) capturedEscrowScriptHex = scriptsParam;
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            vtxos: [
              {
                outpoint: { txid: escrowTxid, vout: Number(escrowVoutStr) },
                amount: '50000',
                isSpent: false,
                isUnrolled: false,
                isSwept: false,
                expiresAt: String(bundle.refund_locktime + 86400),
              },
            ],
          }),
        });
      }
      if (req.method() === 'POST' && apiPath === '/v1/tx/submit') {
        const digestHeader = req.headers()['x-digest'] || '';
        if (forceOneDigestMismatch) {
          forceOneDigestMismatch = false;
          arkDigestVersion += 1;
          return route.fulfill({
            status: 400,
            contentType: 'application/json',
            body: JSON.stringify({ code: 9, message: 'DIGEST_MISMATCH (49): invalid digest header' }),
          });
        }
        assert.equal(digestHeader, `digest-v${arkDigestVersion}`, 'retry must send refreshed x-digest');
        const body = JSON.parse(req.postData() || '{}');
        assert.ok(body.signedArkTx && Array.isArray(body.checkpointTxs) && body.checkpointTxs.length === 1);
        arkSubmits.push(body);
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            arkTxid: 'aa'.repeat(32),
            finalArkTx: signSingleInputTapscriptPsbt(body.signedArkTx, TEST_ARK_SERVER_SK),
            signedCheckpointTxs: body.checkpointTxs.map((cp) =>
              signSingleInputTapscriptPsbt(cp, TEST_ARK_SERVER_SK),
            ),
          }),
        });
      }
      if (req.method() === 'POST' && apiPath === '/v1/tx/finalize') {
        assert.equal(req.headers()['x-digest'], `digest-v${arkDigestVersion}`);
        const body = JSON.parse(req.postData() || '{}');
        assert.equal(body.arkTxid, 'aa'.repeat(32));
        assert.ok(Array.isArray(body.finalCheckpointTxs) && body.finalCheckpointTxs.length === 1);
        arkFinalizes.push(body);
        return route.fulfill({ status: 200, contentType: 'application/json', body: '{}' });
      }
    }
    return route.fulfill({ status: 404, body: 'not mocked' });
  });

  // Open the single HTML file directly from disk (`file://`, Origin `null`).
  const fileUrl = pathToFileURL(path.resolve(htmlPath)).href;
  await page.goto(fileUrl, { waitUntil: 'load' });
  assert.equal(await page.evaluate(() => window.origin), 'null');

  // On file://, the page must explain that Nostr extensions do not inject into file:// pages.
  const fileExtNotice = await page.textContent('#recover-extension-status');
  assert.match(fileExtNotice, /file:\/\//i);
  assert.match(fileExtNotice, /hosted/i);

  // Step 1: Load recovery key via the downloaded key-file picker (`5day4cast-recovery-key-*.txt`).
  await page.setInputFiles('#recover-key-file', keyFilePath);
  const loadedKey = await page.inputValue('#recover-nsec');
  assert.equal(loadedKey, bundle.player_secret_hex);

  // Set coordinator pubkey only because the test fixture uses a deterministic test coordinator key
  // (leaving network on "auto" so auto-detect switches to signet / Mutinynet automatically).
  await page.locator('details.settings summary').click();
  await page.fill('#recover-coordinator', bundle.coordinator_pubkey);

  // Step 2: Find entries.
  await page.click('#recover-start');
  await page.waitForSelector('.entry-card', { timeout: 15000 });

  // Input field must have been cleared once the key entered WASM.
  assert.equal(await page.inputValue('#recover-nsec'), '');

  const cardCount = await page.locator('.entry-card').count();
  assert.equal(cardCount, 1 + bundle.won_entries.length);
  const statusText = await page.textContent('#recover-status');
  assert.match(statusText, /Found 4 entries on signet/);

  // Step 3: Check plain-English card for the won DLC entry.
  const wonCard = page.locator(`.entry-card[data-entry-id="${wholeWon.entry_id}"]`);
  const headline = await wonCard.locator('.entry-headline').textContent();
  assert.match(headline, /200,000 sats are in the competition contract/);
  assert.match(headline, /broadcast the outcome transaction now/i);

  // Step 4: Preview transaction — nothing broadcast yet!
  await wonCard.locator('button[type="submit"]').click();
  await wonCard.locator('.preview-box').waitFor({ timeout: 10000 });
  assert.equal(broadcasts.length, 0, 'nothing may be broadcast before clicking Broadcast');

  const previewText = await wonCard.locator('.preview-box').textContent();
  assert.ok(previewText.includes(`${fundingTxid}:${fundingVoutStr}`), 'preview must show input');
  assert.ok(previewText.includes('sats'), 'preview must show output value');
  const rawHex = await wonCard.locator('.tx-hex').inputValue();
  assert.ok(/^[0-9a-f]{100,}$/.test(rawHex), 'raw transaction hex must be populated');
  assert.ok(!rawHex.includes(bundle.player_secret_hex), 'secret key must not leak');

  // Verify both Preview action buttons exist.
  await wonCard.locator('button[data-action="copy-tx"]').waitFor();
  const broadcastBtn = wonCard.locator('button[data-action="broadcast"]');
  await broadcastBtn.waitFor();

  // Step 5: Explicit click broadcasts the signed transaction.
  await broadcastBtn.click();
  await page.waitForFunction(
    (id) => {
      const el = document.querySelector(`.entry-card[data-entry-id="${id}"] .broadcast-log`);
      return el && el.textContent.includes('broadcast');
    },
    wholeWon.entry_id,
    { timeout: 10000 },
  );
  assert.equal(broadcasts.length, 1);
  assert.equal(broadcasts[0], rawHex);
  // Fixed-fee contracts (without anchors) must not offer a CPFP fee-bump section.
  assert.equal(await wonCard.locator('.cpfp-bump-details').count(), 0);

  // Step 6: Arkade escrow live refund preview + DIGEST_MISMATCH retry + finalize.
  const escrowCard = page.locator(`.entry-card[data-entry-id="${bundle.escrowed_entry_id}"]`);
  await escrowCard.locator('input[name="ark_destination"]').fill(TEST_ARK_DEST);
  await escrowCard.locator('.ark-refund-form button[type="submit"]').click();
  await escrowCard.locator('.tx-preview').waitFor({ timeout: 10000 });
  assert.equal(arkSubmits.length, 0, 'Arkade refund must not submit before explicit user click');
  assert.equal(arkFinalizes.length, 0);

  await escrowCard.locator('.tx-preview button', { hasText: 'Submit refund to Arkade' }).click();
  await page.waitForFunction(
    (id) => {
      const el = document.querySelector(`.entry-card[data-entry-id="${id}"] .tx-preview .status`);
      return el && el.textContent.includes('Refunded 50,000 sats');
    },
    bundle.escrowed_entry_id,
    { timeout: 10000 },
  );
  assert.equal(arkSubmits.length, 1);
  assert.equal(arkFinalizes.length, 1);

  // Step 6a: On-chain confirmed unrolled escrow -> unilateral refund sweep (no Arkade server).
  escrowConfirmedOnChain = true;
  const unrollSummary = escrowCard.locator('.ark-unroll-details summary');
  if (!(await escrowCard.locator('.ark-unroll-details').evaluate((el) => el.open))) {
    await unrollSummary.click();
  }
  await escrowCard.locator('input[name="unroll_destination"]').fill(TEST_SIGNET_SWEEP_ADDR);
  await escrowCard.locator('input[name="unroll_fee_rate"]').fill('2');
  await escrowCard.locator('button[data-action="preview-unroll"]').click();
  await escrowCard.locator('.unroll-sweep-preview').waitFor({ timeout: 10000 });
  assert.equal(broadcasts.length, 1, 'unilateral sweep must not broadcast before explicit user click');
  const sweepHex = await escrowCard.locator('.unroll-sweep-preview .tx-hex').inputValue();
  assert.ok(/^[0-9a-f]{100,}$/.test(sweepHex), 'sweep tx hex must be populated');
  await escrowCard.locator('button[data-action="broadcast-unroll-sweep"]').click();
  await page.waitForFunction(
    (id) => {
      const el = document.querySelector(`.entry-card[data-entry-id="${id}"] .unroll-sweep-preview .broadcast-log`);
      return el && el.textContent.includes('Broadcast unilateral sweep');
    },
    bundle.escrowed_entry_id,
    { timeout: 10000 },
  );
  assert.equal(broadcasts.length, 2);
  assert.equal(broadcasts[1], sweepHex);

  // Request log must record hosts and purposes.
  const logText = await page.textContent('#recover-request-log');
  assert.ok(logText.includes('5day4cast.com'), 'request log should include relay host');
  assert.ok(logText.includes('mutinynet.com'), 'request log should include Esplora host');
  assert.ok(logText.includes('arkd.example'), 'request log should include Arkade host');
  assert.ok(logText.includes('Broadcast outcome transaction'), 'request log should include purpose');

  // Step 6b: Mirror loaded signed records to two new relays (one accepts all, one refuses with reason).
  const mirroredEvents = [];
  await page.routeWebSocket(/wss:\/\/mirror-(good|picky)\.example\/?/, (ws) => {
    const picky = ws.url().includes('mirror-picky');
    ws.onMessage((raw) => {
      let msg;
      try {
        msg = JSON.parse(String(raw));
      } catch (_) {
        return;
      }
      if (!Array.isArray(msg) || msg[0] !== 'EVENT' || !msg[1]) return;
      const ev = msg[1];
      const dTag = (ev.tags || []).find((t) => t[0] === 'd')?.[1] || '';
      if (picky && dTag.startsWith('competition:')) {
        ws.send(JSON.stringify(['OK', ev.id, false, 'blocked: payload too large']));
      } else {
        if (!picky) mirroredEvents.push(ev);
        ws.send(JSON.stringify(['OK', ev.id, true, '']));
      }
    });
  });

  await page.locator('#recover-mirror-details summary').click();
  await page.fill(
    '#recover-mirror-relays',
    'wss://mirror-good.example\nwss://mirror-picky.example',
  );
  await page.click('#recover-mirror-btn');
  await page.waitForFunction(
    () => {
      const el = document.getElementById('recover-mirror-report');
      return el && el.textContent.includes('mirror-good.example') && el.textContent.includes('blocked: payload too large');
    },
    { timeout: 10000 },
  );
  assert.ok(mirroredEvents.length >= 2, 'mirror-good.example must receive signed recovery events');
  const mirrorReport = await page.textContent('#recover-mirror-report');
  assert.match(mirrorReport, /mirror-good\.example: accepted \d+\/\d+, refused 0/);
  assert.match(mirrorReport, /blocked: payload too large/);

  assert.deepEqual(pageErrors, [], `unexpected page errors: ${pageErrors.join('; ')}`);

  console.log('OK: file:// 5day4cast-recovery.html Mutinynet inspect + preview + broadcast + CPFP bump + Arkade refund + unilateral sweep verified');

  // Step 6d: Off-chain Arkade virtual-tx unroll -> TRUC v3 CPFP package broadcast on file://.
  const unrollPage = await context.newPage();
  const unrollErrors = [];
  const unrollPackages = [];
  unrollPage.on('pageerror', (err) => unrollErrors.push(String(err)));

  const unrollCoordSk = '55'.repeat(32);
  const unrollCoordPk = xOnlyPubkeyFromSecret(unrollCoordSk);
  const unrollPlayerPk = xOnlyPubkeyFromSecret(bundle.player_secret_hex);
  const unrollBlind = createHash('sha256')
    .update(Buffer.from('coordinator-recovery/v1', 'utf8'))
    .update(Buffer.from(unrollCoordPk, 'hex'))
    .update(Buffer.from(unrollPlayerPk, 'hex'))
    .digest('hex');

  const fixtureWalletEv = bundle.events.find((e) =>
    e.tags.some((t) => t[0] === 'd' && t[1].endsWith(':wallet')),
  );
  const fixtureEscrowEv = bundle.events.find((e) =>
    e.tags.some((t) => t[0] === 'd' && t[1].endsWith(`:entry:${bundle.escrowed_entry_id}`)),
  );
  const walletPlainU = nip44DecryptV2(bundle.player_secret_hex, bundle.coordinator_pubkey, fixtureWalletEv.content);
  const escrowObjU = JSON.parse(
    nip44DecryptV2(bundle.player_secret_hex, bundle.coordinator_pubkey, fixtureEscrowEv.content),
  );
  const escrowAmountSat = Number(escrowObjU.escrow.amount_sat);
  assert.ok(Number.isInteger(escrowAmountSat) && escrowAmountSat > 0, `expected positive escrow amount_sat, got ${escrowObjU.escrow.amount_sat}`);

  const commitTxBuf = serializeLegacyTx(
    2,
    [{ txid: '33'.repeat(32), vout: 0, sequence: 0xffffffff }],
    [{ value: escrowAmountSat, scriptPubKey: Buffer.concat([Buffer.from([0x51, 0x20]), Buffer.alloc(32, 0x11)]) }],
    0,
  );
  const commitTxid = txidFromRawTx(commitTxBuf);
  assert.ok(
    capturedEscrowScriptHex && /^[0-9a-f]{68}$/.test(capturedEscrowScriptHex),
    `expected 34-byte P2TR escrow script from /v1/indexer/vtxos, got ${capturedEscrowScriptHex}`,
  );
  const virtualTxBuf = serializeLegacyTx(
    3,
    [{ txid: commitTxid, vout: 0, sequence: 0xfffffffd }],
    [
      { value: escrowAmountSat, scriptPubKey: Buffer.from(capturedEscrowScriptHex, 'hex') },
      { value: 0, scriptPubKey: Buffer.from([0x51, 0x02, 0x4e, 0x73]) },
    ],
    0,
  );
  const virtualTxid = txidFromRawTx(virtualTxBuf);
  const virtualPsbtB64 = buildPsbtWithTapKeySig(virtualTxBuf);
  escrowObjU.coordinator_pubkey = unrollCoordPk;
  escrowObjU.escrow.outpoint = `${virtualTxid}:0`;

  const unrollRelayEvents = [
    signNostrEvent(unrollCoordSk, {
      kind: 30078,
      created_at: 1750000200,
      tags: [['d', `${unrollBlind}:wallet`], ['b', unrollBlind]],
      content: nip44EncryptV2(unrollCoordSk, unrollPlayerPk, walletPlainU),
    }),
    signNostrEvent(unrollCoordSk, {
      kind: 30078,
      created_at: 1750000201,
      tags: [['d', `${unrollBlind}:entry:${escrowObjU.entry_id}`], ['b', unrollBlind]],
      content: nip44EncryptV2(unrollCoordSk, unrollPlayerPk, JSON.stringify(escrowObjU)),
    }),
  ];

  await unrollPage.routeWebSocket(/wss:\/\/.*/, (ws) => {
    ws.onMessage((raw) => {
      let msg;
      try { msg = JSON.parse(String(raw)); } catch (_) { return; }
      if (!Array.isArray(msg) || msg[0] !== 'REQ') return;
      const subId = msg[1];
      const filters = msg.slice(2);
      for (const ev of unrollRelayEvents) {
        const matches = filters.some((f) => {
          if (f.kinds && !f.kinds.includes(ev.kind)) return false;
          if (f.authors && !f.authors.includes(ev.pubkey)) return false;
          if (f['#b']) {
            const bTag = ev.tags.find((t) => t[0] === 'b');
            if (!bTag || !f['#b'].includes(bTag[1])) return false;
          }
          return true;
        });
        if (matches) ws.send(JSON.stringify(['EVENT', subId, ev]));
      }
      ws.send(JSON.stringify(['EOSE', subId]));
    });
  });

  await unrollPage.route(/^https:\/\/.*/, async (route) => {
    const req = route.request();
    const url = req.url();
    if (url.startsWith('https://arkd.example')) {
      const apiPath = url.slice('https://arkd.example'.length);
      if (apiPath.startsWith('/v1/indexer/vtxos')) {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            vtxos: [
              {
                outpoint: { txid: virtualTxid, vout: 0 },
                amount: String(escrowAmountSat),
                isSpent: false,
                isUnrolled: false,
                isSwept: false,
                commitmentTxids: [commitTxid],
                expiresAt: String(bundle.refund_locktime + 86400),
              },
            ],
          }),
        });
      }
      if (apiPath.startsWith(`/v1/indexer/vtxo/${virtualTxid}/0/chain`)) {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({
            chain: [
              { txid: commitTxid, type: 'CHAINED_TX_TYPE_COMMITMENT', spends: [] },
              { txid: virtualTxid, type: 'CHAINED_TX_TYPE_ARK', spends: [commitTxid] },
            ],
          }),
        });
      }
      if (apiPath.startsWith(`/v1/indexer/virtualTx/${virtualTxid}`)) {
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ txs: [virtualPsbtB64] }),
        });
      }
    }
    if (url.startsWith('https://mutinynet.com/api')) {
      const apiPath = url.slice('https://mutinynet.com/api'.length);
      if (req.method() === 'POST' && apiPath === '/txs/package') {
        const ct = (req.headers()['content-type'] || '').toLowerCase();
        assert.ok(ct.startsWith('text/plain'), `POST /txs/package must use text/plain, got ${ct}`);
        const parsed = JSON.parse(req.postData() || '[]');
        unrollPackages.push(parsed);
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ package_msg: 'success' }),
        });
      }
      if (apiPath === '/blocks/tip/hash') return route.fulfill({ status: 200, contentType: 'text/plain', body: '00'.repeat(32) });
      if (apiPath === `/block/${'00'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 1000, mediantime: 1899990000 }) });
      if (apiPath.startsWith('/block-height/')) return route.fulfill({ status: 200, contentType: 'text/plain', body: '11'.repeat(32) });
      if (apiPath === `/block/${'11'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 856, mediantime: 1899985680 }) });
      if (apiPath === `/tx/${commitTxid}/hex`) return route.fulfill({ status: 200, contentType: 'text/plain', body: commitTxBuf.toString('hex') });
      if (apiPath === `/tx/${feeCoin.txid}/hex`) return route.fulfill({ status: 200, contentType: 'text/plain', body: feeCoin.hex });
      if (apiPath === `/tx/${feeCoin.txid}/status`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ confirmed: true, block_height: 900 }) });
      if (apiPath === `/tx/${feeCoin.txid}/outspend/0`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ spent: false }) });
    }
    return route.fulfill({ status: 404, body: 'not mocked' });
  });

  await unrollPage.goto(fileUrl, { waitUntil: 'load' });
  await unrollPage.fill('#recover-nsec', bundle.player_secret_hex);
  await unrollPage.locator('details.settings summary').click();
  await unrollPage.fill('#recover-coordinator', unrollCoordPk);
  await unrollPage.click('#recover-start');
  await unrollPage.waitForSelector('.entry-card', { timeout: 15000 });

  const uCard = unrollPage.locator(`.entry-card[data-entry-id="${escrowObjU.entry_id}"]`);
  if (!(await uCard.locator('.ark-unroll-details').evaluate((el) => el.open))) {
    await uCard.locator('.ark-unroll-details summary').click();
  }
  await uCard.locator('button[data-action="preview-unroll"]').click();
  await uCard.locator('.unroll-tree-preview').waitFor({ timeout: 10000 });
  assert.equal(unrollPackages.length, 0, 'unroll package must not broadcast before explicit user click');

  const unrollPreviewText = await uCard.locator('.unroll-tree-preview').textContent();
  assert.ok(unrollPreviewText.includes(virtualTxid), 'unroll preview must show virtual txid');

  await uCard.locator('.unroll-tree-preview input[name="fee_utxo"]').fill(feeCoin.outpoint);
  await uCard.locator('.unroll-tree-preview input[name="fee_key_wif"]').fill(feeCoin.wif);
  await uCard.locator('.unroll-tree-preview input[name="cpfp_fee_rate"]').fill('5');
  await uCard.locator('.unroll-tree-preview button[data-action="preview-cpfp"]').click();
  await uCard.locator('.unroll-tree-preview .cpfp-preview-box').waitFor({ timeout: 10000 });
  assert.equal(await uCard.locator('.unroll-tree-preview input[name="fee_key_wif"]').inputValue(), '');
  assert.equal(unrollPackages.length, 0);

  await uCard.locator('.unroll-tree-preview button[data-action="broadcast-package"]').click();
  await unrollPage.waitForFunction(
    (id) => {
      const el = document.querySelector(`.entry-card[data-entry-id="${id}"] .unroll-tree-preview .cpfp-preview-box .broadcast-log`);
      return el && el.textContent.includes('Broadcast package (package)');
    },
    escrowObjU.entry_id,
    { timeout: 10000 },
  );
  assert.equal(unrollPackages.length, 1);
  assert.equal(unrollPackages[0].length, 2);
  assert.deepEqual(unrollErrors, [], `unexpected unroll page errors: ${unrollErrors.join('; ')}`);
  await unrollPage.close();
  console.log('OK: file:// Arkade virtual-tx unroll + TRUC v3 CPFP package broadcast verified');

  // Step 6e: Anchored dlctix 0.2 outcome transaction CPFP fee-bump on file:// -> POST /api/txs/package.
  const anchoredBundle = JSON.parse(readFileSync(path.join(fixtureDir, 'anchored-events.json'), 'utf8'));
  const anchoredFundingTxid = anchoredBundle.funding_outpoint.split(':')[0];
  const anchoredPage = await context.newPage();
  const anchoredErrors = [];
  const anchoredPackages = [];
  anchoredPage.on('pageerror', (err) => anchoredErrors.push(String(err)));

  await anchoredPage.routeWebSocket(/wss:\/\/.*/, (ws) => {
    ws.onMessage((raw) => {
      let msg;
      try { msg = JSON.parse(String(raw)); } catch (_) { return; }
      if (!Array.isArray(msg) || msg[0] !== 'REQ') return;
      const subId = msg[1];
      const filters = msg.slice(2);
      for (const ev of anchoredBundle.events) {
        const matches = filters.some((f) => {
          if (f.kinds && !f.kinds.includes(ev.kind)) return false;
          if (f.authors && !f.authors.includes(ev.pubkey)) return false;
          if (f['#b']) {
            const bTag = ev.tags.find((t) => t[0] === 'b');
            if (!bTag || !f['#b'].includes(bTag[1])) return false;
          }
          if (f['#c']) {
            const cTag = ev.tags.find((t) => t[0] === 'c');
            if (!cTag || !f['#c'].includes(cTag[1])) return false;
          }
          return true;
        });
        if (matches) ws.send(JSON.stringify(['EVENT', subId, ev]));
      }
      ws.send(JSON.stringify(['EOSE', subId]));
    });
  });

  await anchoredPage.route(/^https:\/\/.*/, async (route) => {
    const req = route.request();
    const url = req.url();
    if (url.startsWith('https://mutinynet.com/api')) {
      const apiPath = url.slice('https://mutinynet.com/api'.length);
      if (req.method() === 'POST' && apiPath === '/txs/package') {
        const ct = (req.headers()['content-type'] || '').toLowerCase();
        assert.ok(ct.startsWith('text/plain'), `POST /txs/package must use text/plain, got ${ct}`);
        const parsed = JSON.parse(req.postData() || '[]');
        assert.ok(Array.isArray(parsed) && parsed.length === 2);
        anchoredPackages.push(parsed);
        return route.fulfill({
          status: 200,
          contentType: 'application/json',
          body: JSON.stringify({ package_msg: 'success' }),
        });
      }
      if (apiPath === '/blocks/tip/hash') return route.fulfill({ status: 200, contentType: 'text/plain', body: '00'.repeat(32) });
      if (apiPath === `/block/${'00'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 1000, mediantime: 1899990000 }) });
      if (apiPath.startsWith('/block-height/')) return route.fulfill({ status: 200, contentType: 'text/plain', body: '11'.repeat(32) });
      if (apiPath === `/block/${'11'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 856, mediantime: 1899985680 }) });
      if (apiPath === `/tx/${feeCoin.txid}/hex`) return route.fulfill({ status: 200, contentType: 'text/plain', body: feeCoin.hex });
      if (apiPath === `/tx/${anchoredFundingTxid}/status` || apiPath === `/tx/${feeCoin.txid}/status`) {
        return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ confirmed: true, block_height: 900 }) });
      }
      if (/^\/tx\/([0-9a-f]{64})\/outspend\/(\d+)$/.test(apiPath)) {
        return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ spent: false }) });
      }
    }
    return route.fulfill({ status: 404, body: 'not mocked' });
  });

  await anchoredPage.goto(fileUrl, { waitUntil: 'load' });
  await anchoredPage.fill('#recover-nsec', anchoredBundle.player_secret_hex);
  await anchoredPage.locator('details.settings summary').click();
  await anchoredPage.fill('#recover-coordinator', anchoredBundle.coordinator_pubkey);
  await anchoredPage.click('#recover-start');
  await anchoredPage.waitForSelector('.entry-card', { timeout: 15000 });

  const anchoredCard = anchoredPage.locator(`.entry-card[data-entry-id="${anchoredBundle.entry_id}"]`);
  await anchoredCard.locator('.claim-form button[type="submit"]').click();
  await anchoredCard.locator('.preview-box').waitFor({ timeout: 10000 });
  const anchoredOutcomeHex = await anchoredCard.locator('.preview-box > .tx-hex').inputValue();
  assert.ok(/^[0-9a-f]{100,}$/.test(anchoredOutcomeHex));

  await anchoredCard.locator('.cpfp-bump-details summary').click();
  await anchoredCard.locator('input[name="fee_utxo"]').fill(feeCoin.outpoint);
  await anchoredCard.locator('input[name="fee_key_wif"]').fill(feeCoin.wif);
  await anchoredCard.locator('input[name="cpfp_fee_rate"]').fill('50');
  await anchoredCard.locator('button[data-action="preview-cpfp"]').click();
  await anchoredCard.locator('.cpfp-preview-box').waitFor({ timeout: 10000 });
  assert.equal(
    await anchoredCard.locator('input[name="fee_key_wif"]').inputValue(),
    '',
    'WIF fee key input must be wiped immediately after entering WASM',
  );
  assert.equal(anchoredPackages.length, 0, 'nothing may be broadcast before clicking Broadcast package');
  const anchoredChildHex = await anchoredCard.locator('.cpfp-preview-box .tx-hex').inputValue();
  assert.ok(/^[0-9a-f]{100,}$/.test(anchoredChildHex));
  assert.ok(!anchoredChildHex.includes(feeCoin.wif));

  await anchoredCard.locator('button[data-action="broadcast-package"]').click();
  await anchoredPage.waitForFunction(
    (id) => {
      const el = document.querySelector(`.entry-card[data-entry-id="${id}"] .cpfp-preview-box .broadcast-log`);
      return el && el.textContent.includes('Broadcast package (package)');
    },
    anchoredBundle.entry_id,
    { timeout: 10000 },
  );
  assert.equal(anchoredPackages.length, 1);
  assert.equal(anchoredPackages[0][0], anchoredOutcomeHex);
  assert.equal(anchoredPackages[0][1], anchoredChildHex);
  assert.deepEqual(anchoredErrors, [], `unexpected anchored CPFP errors: ${anchoredErrors.join('; ')}`);
  await anchoredPage.close();
  console.log('OK: file:// anchored outcome transaction CPFP fee-bump + package broadcast verified');

  // Step 6c: FCAST-23 NIP-65 relay discovery with nsec alone when records live ONLY on the
  // player's own relay (built-in relays return 0 events; index relay serves kind 10002).
  const nip65Page = await context.newPage();
  const nip65Errors = [];
  const queriedRelayUrls = [];
  nip65Page.on('pageerror', (err) => nip65Errors.push(String(err)));

  const validNip65Event = signNostrEvent(bundle.player_secret_hex, {
    kind: 10002,
    created_at: 1750000500,
    tags: [['r', 'wss://player-own-relay.example']],
    content: '',
  });
  const forgedNip65Event = {
    ...validNip65Event,
    id: 'ff'.repeat(32),
    created_at: 1750000900,
    tags: [['r', 'wss://evil-forged.example']],
    sig: '00'.repeat(64),
  };

  await nip65Page.routeWebSocket(/wss:\/\/.*/, (ws) => {
    const relayUrl = ws.url().replace(/\/+$/, '');
    queriedRelayUrls.push(relayUrl);
    ws.onMessage((raw) => {
      let msg;
      try { msg = JSON.parse(String(raw)); } catch (_) { return; }
      if (!Array.isArray(msg) || msg[0] !== 'REQ') return;
      const subId = msg[1];
      const filters = msg.slice(2);
      if (relayUrl === 'wss://purplepag.es') {
        for (const ev of [forgedNip65Event, validNip65Event]) {
          if (filters.some((f) => f.kinds && f.kinds.includes(10002))) {
            ws.send(JSON.stringify(['EVENT', subId, ev]));
          }
        }
        ws.send(JSON.stringify(['EOSE', subId]));
        return;
      }
      if (relayUrl === 'wss://player-own-relay.example') {
        for (const ev of bundle.events) {
          const matches = filters.some((f) => {
            if (f.kinds && !f.kinds.includes(ev.kind)) return false;
            if (f.authors && !f.authors.includes(ev.pubkey)) return false;
            if (f['#b']) {
              const bTag = ev.tags.find((t) => t[0] === 'b');
              if (!bTag || !f['#b'].includes(bTag[1])) return false;
            }
            if (f['#c']) {
              const cTag = ev.tags.find((t) => t[0] === 'c');
              if (!cTag || !f['#c'].includes(cTag[1])) return false;
            }
            return true;
          });
          if (matches) ws.send(JSON.stringify(['EVENT', subId, ev]));
        }
        ws.send(JSON.stringify(['EOSE', subId]));
        return;
      }
      // Every built-in relay returns ZERO recovery records!
      ws.send(JSON.stringify(['EOSE', subId]));
    });
  });

  await nip65Page.route(/^https:\/\/.*/, async (route) => {
    const url = route.request().url();
    if (url.startsWith('https://mutinynet.com/api')) {
      const apiPath = url.slice('https://mutinynet.com/api'.length);
      if (apiPath === '/blocks/tip/hash') return route.fulfill({ status: 200, contentType: 'text/plain', body: '00'.repeat(32) });
      if (apiPath === `/block/${'00'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 1000, mediantime: 1899990000 }) });
      if (apiPath.startsWith('/block-height/')) return route.fulfill({ status: 200, contentType: 'text/plain', body: '11'.repeat(32) });
      if (apiPath === `/block/${'11'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 856, mediantime: 1899985680 }) });
      const statusMatch = apiPath.match(/^\/tx\/([0-9a-f]{64})\/status$/);
      if (statusMatch && knownFundingTxids.has(statusMatch[1])) {
        return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ confirmed: true, block_height: 900 }) });
      }
      if (/^\/tx\/([0-9a-f]{64})\/outspend\/(\d+)$/.test(apiPath)) {
        return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ spent: false }) });
      }
    }
    return route.fulfill({ status: 404, body: 'not mocked' });
  });

  await nip65Page.goto(fileUrl, { waitUntil: 'load' });
  await nip65Page.fill('#recover-nsec', bundle.player_secret_hex);
  await nip65Page.locator('details.settings summary').click();
  await nip65Page.fill('#recover-coordinator', bundle.coordinator_pubkey);
  // Note: NO recovery file and NO typed relays — only nsec!
  await nip65Page.click('#recover-start');
  await nip65Page.waitForSelector('.entry-card', { timeout: 15000 });
  assert.equal(await nip65Page.locator('.entry-card').count(), 1 + bundle.won_entries.length);

  assert.equal(await nip65Page.locator('#recover-relay-report-section').isVisible(), true);
  const relayReportText = await nip65Page.textContent('#recover-relay-report');
  assert.ok(
    relayReportText.includes('wss://player-own-relay.example (NIP-65):'),
    `relay report must list NIP-65 relay, got: ${relayReportText}`,
  );
  assert.ok(
    relayReportText.includes('wss://5day4cast.com/relay (built-in): 0 events'),
    `relay report must show built-in relay returned 0 events, got: ${relayReportText}`,
  );
  assert.ok(
    !queriedRelayUrls.includes('wss://evil-forged.example'),
    'forged NIP-65 event must be rejected',
  );
  assert.deepEqual(nip65Errors, [], `unexpected NIP-65 page errors: ${nip65Errors.join('; ')}`);
  await nip65Page.close();
  console.log('OK: file:// NIP-65 relay discovery with nsec alone verified');

  // Step 7: Hosted-origin sign-in with a NIP-07 Nostr extension (`window.nostr.nip44.decrypt`)
  // and hosted Google Drive backup fetch (`Load backup from Google Drive`).
  let hostedPort = 0;
  const httpServer = createServer((req, res) => {
    const reqUrl = new URL(req.url || '/', `http://127.0.0.1:${hostedPort || 80}`);
    if (reqUrl.pathname === '/oauth') {
      const redirectUri = reqUrl.searchParams.get('redirect_uri') || '';
      const state = reqUrl.searchParams.get('state') || '';
      res.writeHead(302, {
        Location: `${redirectUri}#access_token=ya29.stub-recover-token&state=${encodeURIComponent(state)}`,
      });
      res.end();
      return;
    }
    res.setHeader('Content-Type', 'text/html; charset=utf-8');
    if (reqUrl.pathname === '/drive-recover') {
      const configuredHtml = html.replace(
        '<body ',
        `<body data-google-drive-client-id="stub-client-id" data-google-drive-oauth-url="http://127.0.0.1:${hostedPort}/oauth" data-google-drive-api-url="https://drive.stub.example" `,
      );
      res.end(configuredHtml);
      return;
    }
    res.end(html);
  });
  await new Promise((resolve) => httpServer.listen(0, '127.0.0.1', resolve));
  hostedPort = httpServer.address().port;
  const hostedUrl = `http://127.0.0.1:${hostedPort}/`;
  try {
    const extPage = await context.newPage();
    const extErrors = [];
    const extBroadcasts = [];
    let nip44DecryptCalls = 0;
    extPage.on('pageerror', (err) => extErrors.push(String(err)));
    await extPage.exposeFunction('__mockNip44Decrypt', (peerPubkey, ct) => {
      nip44DecryptCalls += 1;
      return nip44DecryptV2(bundle.player_secret_hex, peerPubkey, ct);
    });
    const playerPubkeyHex = xOnlyPubkeyFromSecret(bundle.player_secret_hex);
    await extPage.addInitScript((pk) => {
      window.nostr = {
        getPublicKey: async () => pk,
        nip44: {
          decrypt: (peerPubkey, ct) => window.__mockNip44Decrypt(peerPubkey, ct),
        },
      };
    }, playerPubkeyHex);

    await extPage.routeWebSocket(/wss:\/\/.*/, (ws) => {
      ws.onMessage((raw) => {
        let msg;
        try {
          msg = JSON.parse(String(raw));
        } catch (_) {
          return;
        }
        if (!Array.isArray(msg) || msg[0] !== 'REQ') return;
        const subId = msg[1];
        const filters = msg.slice(2);
        for (const ev of bundle.events) {
          const matches = filters.some((f) => {
            if (f.kinds && !f.kinds.includes(ev.kind)) return false;
            if (f.authors && !f.authors.includes(ev.pubkey)) return false;
            if (f['#b']) {
              const bTag = ev.tags.find((t) => t[0] === 'b');
              if (!bTag || !f['#b'].includes(bTag[1])) return false;
            }
            if (f['#c']) {
              const cTag = ev.tags.find((t) => t[0] === 'c');
              if (!cTag || !f['#c'].includes(cTag[1])) return false;
            }
            return true;
          });
          if (matches) ws.send(JSON.stringify(['EVENT', subId, ev]));
        }
        ws.send(JSON.stringify(['EOSE', subId]));
      });
    });

    await extPage.route(/^https:\/\/.*/, async (route) => {
      const req = route.request();
      const url = req.url();
      if (url.startsWith('https://mutinynet.com/api')) {
        const apiPath = url.slice('https://mutinynet.com/api'.length);
        if (req.method() === 'POST' && apiPath === '/tx') {
          extBroadcasts.push(req.postData() || '');
          return route.fulfill({ status: 200, contentType: 'text/plain', body: 'ok' });
        }
        if (apiPath === '/blocks/tip/hash') {
          return route.fulfill({ status: 200, contentType: 'text/plain', body: '00'.repeat(32) });
        }
        if (apiPath === `/block/${'00'.repeat(32)}`) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ height: 1000, mediantime: 1899990000 }),
          });
        }
        if (apiPath.startsWith('/block-height/')) {
          return route.fulfill({ status: 200, contentType: 'text/plain', body: '11'.repeat(32) });
        }
        if (apiPath === `/block/${'11'.repeat(32)}`) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ height: 856, mediantime: 1899990000 - 144 * 30 }),
          });
        }
        const statusMatch = apiPath.match(/^\/tx\/([0-9a-f]{64})\/status$/);
        if (statusMatch && knownFundingTxids.has(statusMatch[1])) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ confirmed: true, block_height: 900 }),
          });
        }
        if (/^\/tx\/([0-9a-f]{64})\/outspend\/(\d+)$/.test(apiPath)) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ spent: false }),
          });
        }
      }
      return route.fulfill({ status: 404, body: 'not mocked' });
    });

    await extPage.goto(hostedUrl, { waitUntil: 'load' });
    await extPage.locator('details.settings summary').click();
    await extPage.fill('#recover-coordinator', bundle.coordinator_pubkey);
    assert.equal(await extPage.inputValue('#recover-nsec'), '');

    await extPage.click('#recover-extension-btn');
    await extPage.waitForSelector('.entry-card', { timeout: 15000 });

    assert.ok(nip44DecryptCalls >= 2, 'extension must decrypt records and wallet_blob via nip44');
    assert.equal(await extPage.locator('.entry-card').count(), 1 + bundle.won_entries.length);

    const extWonCard = extPage.locator(`.entry-card[data-entry-id="${wholeWon.entry_id}"]`);
    await extWonCard.locator('button[type="submit"]').click();
    await extWonCard.locator('.preview-box').waitFor({ timeout: 10000 });
    assert.equal(extBroadcasts.length, 0);
    await extWonCard.locator('button[data-action="broadcast"]').click();
    await extPage.waitForFunction(
      (id) => {
        const el = document.querySelector(`.entry-card[data-entry-id="${id}"] .broadcast-log`);
        return el && el.textContent.includes('broadcast');
      },
      wholeWon.entry_id,
      { timeout: 10000 },
    );
    assert.equal(extBroadcasts.length, 1);
    assert.deepEqual(extErrors, [], `unexpected extension page errors: ${extErrors.join('; ')}`);
    await extPage.close();
    console.log('OK: NIP-07 window.nostr.nip44.decrypt extension recovery verified');

    // 7. Encrypted Google Drive backup recovery (file:// downloaded file + passphrase, and hosted OAuth fetch).
    const drivePassphrase = 'cedar-harbor-compass-849';
    const driveBackupJson1 = sealDriveBackupForTest(bundle.player_secret_hex, drivePassphrase, { logN: 12, r: 1, p: 1 });
    const driveBackupJson2 = sealDriveBackupForTest(bundle.player_secret_hex, drivePassphrase, { logN: 12, r: 1, p: 1 });
    assert.notEqual(driveBackupJson1, driveBackupJson2, 'two backups of one key under one passphrase must differ (random salt)');
    assert.ok(!driveBackupJson1.includes('username'), 'Drive backup file must not contain username');
    assert.ok(!driveBackupJson1.includes(bundle.player_nsec), 'Drive backup file must not contain plaintext nsec');
    const driveBackupPath = path.join(scratchDir, '5day4cast recovery key (encrypted).json');
    writeFileSync(driveBackupPath, driveBackupJson1);

    // 7a. file:// hides Google sign-in button with manual-download guidance, and unseals local JSON backup inside WASM.
    const driveFilePage = await browser.newPage();
    const driveFileErrors = [];
    driveFilePage.on('pageerror', (err) => driveFileErrors.push(String(err)));
    await driveFilePage.routeWebSocket(/wss:\/\/.*/, (ws) => {
      ws.onMessage((raw) => {
        let msg;
        try { msg = JSON.parse(String(raw)); } catch (_) { return; }
        if (!Array.isArray(msg) || msg[0] !== 'REQ') return;
        const subId = msg[1];
        const filters = msg.slice(2);
        for (const ev of bundle.events) {
          const matches = filters.some((f) => {
            if (f.kinds && !f.kinds.includes(ev.kind)) return false;
            if (f.authors && !f.authors.includes(ev.pubkey)) return false;
            if (f['#b']) {
              const bTag = ev.tags.find((t) => t[0] === 'b');
              if (!bTag || !f['#b'].includes(bTag[1])) return false;
            }
            if (f['#c']) {
              const cTag = ev.tags.find((t) => t[0] === 'c');
              if (!cTag || !f['#c'].includes(cTag[1])) return false;
            }
            return true;
          });
          if (matches) ws.send(JSON.stringify(['EVENT', subId, ev]));
        }
        ws.send(JSON.stringify(['EOSE', subId]));
      });
    });
    await driveFilePage.route(/^https:\/\/.*/, async (route) => {
      const url = route.request().url();
      if (url.startsWith('https://mutinynet.com/api')) {
        const apiPath = url.slice('https://mutinynet.com/api'.length);
        if (apiPath === '/blocks/tip/hash') return route.fulfill({ status: 200, contentType: 'text/plain', body: '00'.repeat(32) });
        if (apiPath === `/block/${'00'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 1000, mediantime: 1899990000 }) });
        if (apiPath.startsWith('/block-height/')) return route.fulfill({ status: 200, contentType: 'text/plain', body: '11'.repeat(32) });
        if (apiPath === `/block/${'11'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 856, mediantime: 1899990000 - 144 * 30 }) });
        const statusMatch = apiPath.match(/^\/tx\/([0-9a-f]{64})\/status$/);
        if (statusMatch && knownFundingTxids.has(statusMatch[1])) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ confirmed: true, block_height: 900 }) });
        if (/^\/tx\/([0-9a-f]{64})\/outspend\/(\d+)$/.test(apiPath)) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ spent: false }) });
      }
      return route.fulfill({ status: 404, body: 'not mocked' });
    });

    await driveFilePage.goto(pathToFileURL(htmlPath).href, { waitUntil: 'load' });
    assert.equal(await driveFilePage.locator('#recover-drive-load-btn').isVisible(), false, 'file:// must hide Google Drive OAuth button');
    assert.equal(await driveFilePage.locator('#recover-passkey-btn').isVisible(), false, 'file:// must hide passkey button');
    assert.equal(await driveFilePage.locator('#recover-passkey-unavailable').isVisible(), true, 'file:// must explain why passkeys cannot be used');
    const fileGuidance = await driveFilePage.locator('#recover-drive-load-status').textContent();
    assert.match(fileGuidance, /Download 5day4cast recovery key \(encrypted\)\.json/);

    await driveFilePage.setInputFiles('#recover-drive-file', driveBackupPath);
    await driveFilePage.locator('#recover-drive-passphrase-wrap').waitFor({ state: 'visible' });
    await driveFilePage.locator('details.settings summary').click();
    await driveFilePage.fill('#recover-coordinator', bundle.coordinator_pubkey);

    // Wrong passphrase fails cleanly and clears input.
    await driveFilePage.fill('#recover-drive-passphrase', 'wrong-backup-passphrase-999');
    await driveFilePage.click('#recover-start');
    await driveFilePage.waitForFunction(() => {
      const s = document.getElementById('recover-status')?.textContent || '';
      return s.includes('wrong backup passphrase');
    }, { timeout: 10000 });
    assert.equal(await driveFilePage.inputValue('#recover-drive-passphrase'), '');

    // Right passphrase unseals inside WASM and recovers entries.
    await driveFilePage.fill('#recover-drive-passphrase', drivePassphrase);
    await driveFilePage.click('#recover-start');
    await driveFilePage.waitForSelector('.entry-card', { timeout: 15000 });
    assert.equal(await driveFilePage.inputValue('#recover-drive-passphrase'), '');
    assert.equal(await driveFilePage.locator('.entry-card').count(), 1 + bundle.won_entries.length);
    assert.deepEqual(driveFileErrors, [], `unexpected file:// drive backup page errors: ${driveFileErrors.join('; ')}`);
    await driveFilePage.close();
    console.log('OK: file:// encrypted Google Drive backup + passphrase recovery verified');

    // 7b. Hosted origin fetches 5day4cast recovery key (encrypted).json from Google Drive via
    // hand-written OAuth redirect popup + Drive REST API (zero third-party scripts) and recovers.
    const driveHostedPage = await browser.newPage();
    const driveHostedErrors = [];
    const driveApiCalls = [];
    driveHostedPage.on('pageerror', (err) => driveHostedErrors.push(String(err)));
    await driveHostedPage.routeWebSocket(/wss:\/\/.*/, (ws) => {
      ws.onMessage((raw) => {
        let msg;
        try { msg = JSON.parse(String(raw)); } catch (_) { return; }
        if (!Array.isArray(msg) || msg[0] !== 'REQ') return;
        const subId = msg[1];
        const filters = msg.slice(2);
        for (const ev of bundle.events) {
          const matches = filters.some((f) => {
            if (f.kinds && !f.kinds.includes(ev.kind)) return false;
            if (f.authors && !f.authors.includes(ev.pubkey)) return false;
            if (f['#b']) {
              const bTag = ev.tags.find((t) => t[0] === 'b');
              if (!bTag || !f['#b'].includes(bTag[1])) return false;
            }
            if (f['#c']) {
              const cTag = ev.tags.find((t) => t[0] === 'c');
              if (!cTag || !f['#c'].includes(cTag[1])) return false;
            }
            return true;
          });
          if (matches) ws.send(JSON.stringify(['EVENT', subId, ev]));
        }
        ws.send(JSON.stringify(['EOSE', subId]));
      });
    });
    await driveHostedPage.route(/^https:\/\/.*/, async (route) => {
      const req = route.request();
      const url = req.url();
      if (url.startsWith('https://drive.stub.example/')) {
        driveApiCalls.push({ url, auth: req.headers()['authorization'] || '' });
        if (url.includes('/drive/v3/files?')) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: JSON.stringify({ files: [{ id: 'drive-file-42', name: '5day4cast recovery key (encrypted).json' }] }),
          });
        }
        if (url.includes('/drive/v3/files/drive-file-42?alt=media')) {
          return route.fulfill({
            status: 200,
            contentType: 'application/json',
            body: driveBackupJson2,
          });
        }
      }
      if (url.startsWith('https://mutinynet.com/api')) {
        const apiPath = url.slice('https://mutinynet.com/api'.length);
        if (apiPath === '/blocks/tip/hash') return route.fulfill({ status: 200, contentType: 'text/plain', body: '00'.repeat(32) });
        if (apiPath === `/block/${'00'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 1000, mediantime: 1899990000 }) });
        if (apiPath.startsWith('/block-height/')) return route.fulfill({ status: 200, contentType: 'text/plain', body: '11'.repeat(32) });
        if (apiPath === `/block/${'11'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 856, mediantime: 1899990000 - 144 * 30 }) });
        const statusMatch = apiPath.match(/^\/tx\/([0-9a-f]{64})\/status$/);
        if (statusMatch && knownFundingTxids.has(statusMatch[1])) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ confirmed: true, block_height: 900 }) });
        if (/^\/tx\/([0-9a-f]{64})\/outspend\/(\d+)$/.test(apiPath)) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ spent: false }) });
      }
      return route.fulfill({ status: 404, body: 'not mocked' });
    });

    await driveHostedPage.goto(`http://127.0.0.1:${hostedPort}/drive-recover`, { waitUntil: 'load' });
    assert.equal(await driveHostedPage.locator('#recover-drive-load-btn').isVisible(), true);
    await driveHostedPage.click('#recover-drive-load-btn');
    await driveHostedPage.locator('#recover-drive-passphrase-wrap').waitFor({ state: 'visible', timeout: 10000 });
    assert.equal(driveApiCalls.length, 2);
    assert.equal(driveApiCalls[0].auth, 'Bearer ya29.stub-recover-token');
    assert.equal(driveApiCalls[1].auth, 'Bearer ya29.stub-recover-token');

    await driveHostedPage.locator('details.settings summary').click();
    await driveHostedPage.fill('#recover-coordinator', bundle.coordinator_pubkey);
    await driveHostedPage.fill('#recover-drive-passphrase', drivePassphrase);
    await driveHostedPage.click('#recover-start');
    await driveHostedPage.waitForSelector('.entry-card', { timeout: 15000 });
    assert.equal(await driveHostedPage.locator('.entry-card').count(), 1 + bundle.won_entries.length);
    const hostedLog = await driveHostedPage.textContent('#recover-request-log');
    assert.ok(hostedLog.includes('drive.stub.example'), 'request log should list Drive API host');
    assert.deepEqual(driveHostedErrors, [], `unexpected hosted drive recovery errors: ${driveHostedErrors.join('; ')}`);
    await driveHostedPage.close();
    console.log('OK: hosted Google Drive OAuth + Drive API backup recovery verified');

    // 8. Hosted origin passkey recovery with Chromium CDP virtual authenticator (`hasPrf: true`):
    // recovers a test entry on the recovery page using ONLY the passkey (no nsec, no kit, no server).
    const passkeyPage = await browser.newPage();
    const passkeyErrors = [];
    passkeyPage.on('pageerror', (err) => passkeyErrors.push(String(err)));
    const pkCdp = await passkeyPage.context().newCDPSession(passkeyPage);
    await pkCdp.send('WebAuthn.enable');
    await pkCdp.send('WebAuthn.addVirtualAuthenticator', {
      options: {
        protocol: 'ctap2',
        transport: 'internal',
        hasResidentKey: true,
        hasUserVerification: true,
        isUserVerified: true,
        hasPrf: true,
      },
    });
    // Register WebSocket + HTTPS routes BEFORE `goto()` so Playwright's WebSocket interceptor
    // is active from initial document load across all Playwright versions.
    let pkRelayEvents = [];
    await passkeyPage.routeWebSocket(/wss:\/\/.*/, (ws) => {
      ws.onMessage((raw) => {
        let msg;
        try { msg = JSON.parse(String(raw)); } catch (_) { return; }
        if (!Array.isArray(msg) || msg[0] !== 'REQ') return;
        const subId = msg[1];
        const filters = msg.slice(2);
        for (const ev of pkRelayEvents) {
          const matches = filters.some((f) => {
            if (f.kinds && !f.kinds.includes(ev.kind)) return false;
            if (f.authors && !f.authors.includes(ev.pubkey)) return false;
            if (f['#d']) {
              const dTag = ev.tags.find((t) => t[0] === 'd');
              if (!dTag || !f['#d'].includes(dTag[1])) return false;
            }
            if (f['#b']) {
              const bTag = ev.tags.find((t) => t[0] === 'b');
              if (!bTag || !f['#b'].includes(bTag[1])) return false;
            }
            return true;
          });
          if (matches) ws.send(JSON.stringify(['EVENT', subId, ev]));
        }
        ws.send(JSON.stringify(['EOSE', subId]));
      });
    });
    await passkeyPage.route(/^https:\/\/.*/, async (route) => {
      const url = route.request().url();
      if (url.startsWith('https://mutinynet.com/api')) {
        const apiPath = url.slice('https://mutinynet.com/api'.length);
        if (apiPath === '/blocks/tip/hash') return route.fulfill({ status: 200, contentType: 'text/plain', body: '00'.repeat(32) });
        if (apiPath === `/block/${'00'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 1000, mediantime: 1899990000 }) });
        if (apiPath.startsWith('/block-height/')) return route.fulfill({ status: 200, contentType: 'text/plain', body: '11'.repeat(32) });
        if (apiPath === `/block/${'11'.repeat(32)}`) return route.fulfill({ status: 200, contentType: 'application/json', body: JSON.stringify({ height: 856, mediantime: 1899990000 - 144 * 30 }) });
      }
      return route.fulfill({ status: 404, body: 'not mocked' });
    });

    await passkeyPage.goto(`http://localhost:${hostedPort}/`, { waitUntil: 'load' });
    assert.equal(await passkeyPage.locator('#recover-passkey-btn').isVisible(), true);
    assert.equal(await passkeyPage.locator('#recover-passkey-unavailable').isVisible(), false);

    // Create a passkey holding the fixture player's 32-byte x-only pubkey in `user.id`.
    const pkSaltHex = createHash('sha256').update('5day4cast-passkey-prf-v1', 'utf8').digest('hex');
    const { credentialId: pkCredId, prfHex: pkPrfHex } = await passkeyPage.evaluate(
      async ({ pubkeyHex, saltHex }) => {
        const hexToBytes = (h) => new Uint8Array(h.match(/.{2}/g).map((b) => parseInt(b, 16)));
        const bytesToHex = (b) => Array.from(b, (x) => x.toString(16).padStart(2, '0')).join('');
        const bytesToB64Url = (b) => {
          let bin = '';
          for (let i = 0; i < b.length; i += 1) bin += String.fromCharCode(b[i]);
          return btoa(bin).replace(/\+/g, '-').replace(/\//g, '_').replace(/=+$/, '');
        };
        const cred = await navigator.credentials.create({
          publicKey: {
            rp: { name: '5day4cast', id: window.location.hostname },
            user: { id: hexToBytes(pubkeyHex), name: 'passkey-test', displayName: 'passkey-test' },
            challenge: new Uint8Array(32).fill(5),
            pubKeyCredParams: [{ type: 'public-key', alg: -7 }],
            authenticatorSelection: {
              residentKey: 'required',
              requireResidentKey: true,
              userVerification: 'required',
            },
            extensions: { prf: { eval: { first: hexToBytes(saltHex) } } },
          },
        });
        let prfFirst = cred.getClientExtensionResults?.()?.prf?.results?.first;
        if (!prfFirst || prfFirst.byteLength !== 32) {
          const assertion = await navigator.credentials.get({
            publicKey: {
              rpId: window.location.hostname,
              challenge: new Uint8Array(32).fill(6),
              allowCredentials: [{ type: 'public-key', id: cred.rawId }],
              userVerification: 'required',
              extensions: { prf: { eval: { first: hexToBytes(saltHex) } } },
            },
          });
          prfFirst = assertion.getClientExtensionResults?.()?.prf?.results?.first;
        }
        return {
          credentialId: bytesToB64Url(new Uint8Array(cred.rawId)),
          prfHex: prfFirst ? bytesToHex(new Uint8Array(prfFirst)) : '',
        };
      },
      { pubkeyHex: playerPubkeyHex, saltHex: pkSaltHex },
    );
    assert.equal(pkPrfHex.length, 64, `expected 32-byte PRF output hex, got "${pkPrfHex}"`);

    // Build signed `<blind>:key`, `<blind>:wallet`, and `<blind>:entry:<id>` events under a test
    // coordinator key (decrypting the fixture's wallet & first entry so all crypto matches).
    const testCoordSk = '55'.repeat(32);
    const testCoordPk = xOnlyPubkeyFromSecret(testCoordSk);
    const pkBlind = createHash('sha256')
      .update(Buffer.from('coordinator-recovery/v1', 'utf8'))
      .update(Buffer.from(testCoordPk, 'hex'))
      .update(Buffer.from(playerPubkeyHex, 'hex'))
      .digest('hex');
    const pkCopy = sealPasskeyCopyForTest(
      bundle.player_secret_hex,
      Buffer.from(pkPrfHex, 'hex'),
      pkCredId,
    );
    const keyRecordJson = JSON.stringify({
      v: 1,
      type: 'key',
      network: 'signet',
      user_pubkey: playerPubkeyHex,
      copies: [pkCopy],
    });
    const pkKeyEvent = signNostrEvent(testCoordSk, {
      kind: 30078,
      created_at: 1750000100,
      tags: [['d', `${pkBlind}:key`], ['b', pkBlind]],
      content: keyRecordJson,
    });
    const fixtureWalletEv = bundle.events.find((e) =>
      e.tags.some((t) => t[0] === 'd' && t[1].endsWith(':wallet')),
    );
    const fixtureEntryEv = bundle.events.find((e) =>
      e.tags.some((t) => t[0] === 'd' && t[1].includes(':entry:')),
    );
    const walletPlain = nip44DecryptV2(bundle.player_secret_hex, bundle.coordinator_pubkey, fixtureWalletEv.content);
    const entryPlain = nip44DecryptV2(bundle.player_secret_hex, bundle.coordinator_pubkey, fixtureEntryEv.content);
    const entryObj = JSON.parse(entryPlain);
    entryObj.coordinator_pubkey = testCoordPk;
    const pkWalletEvent = signNostrEvent(testCoordSk, {
      kind: 30078,
      created_at: 1750000101,
      tags: [['d', `${pkBlind}:wallet`], ['b', pkBlind]],
      content: nip44EncryptV2(testCoordSk, playerPubkeyHex, walletPlain),
    });
    const pkEntryEvent = signNostrEvent(testCoordSk, {
      kind: 30078,
      created_at: 1750000102,
      tags: [['d', `${pkBlind}:entry:${entryObj.entry_id}`], ['b', pkBlind]],
      content: nip44EncryptV2(testCoordSk, playerPubkeyHex, JSON.stringify(entryObj)),
    });
    pkRelayEvents = [pkKeyEvent, pkWalletEvent, pkEntryEvent];

    await passkeyPage.locator('details.settings summary').click();
    await passkeyPage.fill('#recover-coordinator', testCoordPk);
    await passkeyPage.click('#recover-passkey-btn');
    try {
      await passkeyPage.waitForSelector('.entry-card', { timeout: 15000 });
    } catch (err) {
      const status = await passkeyPage.textContent('#recover-status').catch(() => '');
      const pkStatus = await passkeyPage.textContent('#recover-passkey-status').catch(() => '');
      throw new Error(
        `passkey recovery did not render .entry-card: status=${JSON.stringify(status)}, passkeyStatus=${JSON.stringify(pkStatus)}, pageErrors=${JSON.stringify(passkeyErrors)}: ${err.message}`,
      );
    }
    assert.equal(await passkeyPage.locator('.entry-card').count(), 1);
    assert.deepEqual(passkeyErrors, [], `unexpected passkey recovery errors: ${passkeyErrors.join('; ')}`);
    await passkeyPage.close();
    console.log('OK: hosted passkey (WebAuthn PRF) recovery verified with virtual authenticator');
  } finally {
    await new Promise((resolve) => httpServer.close(resolve));
  }
} finally {
  if (browser) await browser.close();
  rmSync(scratchDir, { recursive: true, force: true });
}
