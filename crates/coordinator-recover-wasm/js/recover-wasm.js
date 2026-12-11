// Minimal glue for `coordinator_recover_wasm.wasm` (no wasm-bindgen).
// Imports one function: `env.random_bytes(ptr, len) -> i32`.
// Exports linear `memory`, `alloc`, `free`, and `call`.

const encoder = new TextEncoder();
const decoder = new TextDecoder();

/**
 * Instantiate `coordinator_recover_wasm.wasm` from bytes (Uint8Array / ArrayBuffer).
 * Returns `{ call(request), dispose() }`.
 */
export async function loadRecoveryWasm(wasmBytes, getRandomValues = (buf) => crypto.getRandomValues(buf)) {
  let memory = null;
  const imports = {
    env: {
      random_bytes(ptr, len) {
        if (len === 0) return 0;
        const view = new Uint8Array(memory.buffer, ptr, len);
        // crypto.getRandomValues caps each call at 65536 bytes.
        for (let offset = 0; offset < len; offset += 65536) {
          getRandomValues(view.subarray(offset, Math.min(offset + 65536, len)));
        }
        return 0;
      },
    },
  };

  const { instance } = await WebAssembly.instantiate(wasmBytes, imports);
  const { alloc, free, call: rawCall } = instance.exports;
  memory = instance.exports.memory;

  function call(request) {
    const reqBytes = encoder.encode(JSON.stringify(request));
    const reqPtr = alloc(reqBytes.length);
    if (reqBytes.length > 0 && reqPtr === 0) {
      throw new Error('WASM allocation failed');
    }
    let packed;
    try {
      new Uint8Array(memory.buffer, reqPtr, reqBytes.length).set(reqBytes);
      packed = rawCall(reqPtr, reqBytes.length);
    } finally {
      // Wipe request bytes (may contain nsec) before freeing.
      new Uint8Array(memory.buffer, reqPtr, reqBytes.length).fill(0);
      reqBytes.fill(0);
      free(reqPtr, reqBytes.length);
    }
    const outPtr = Number(packed >> 32n);
    const outLen = Number(packed & 0xffffffffn);
    let text;
    try {
      text = decoder.decode(new Uint8Array(memory.buffer, outPtr, outLen));
    } finally {
      free(outPtr, outLen);
    }
    const response = JSON.parse(text);
    if ('err' in response) {
      throw new Error(response.err);
    }
    return response.ok;
  }

  return {
    call,
    dispose() {
      call({ op: 'reset' });
    },
  };
}
