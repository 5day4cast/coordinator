// Stretches a log-in password or Drive backup passphrase (scrypt) off the page's thread.
//
// The page sends { module, glue, username, password } (or { module, glue, op: "drive_stretch",
// passphrase, salt, logN, r, p }): the WASM module it has already compiled, and the URL of its
// JS glue. This worker answers with { stretched } (32 bytes, transferred, so no copy stays here)
// or { error }, then closes. The Nostr key and vault key never come here: the page seals or
// unseals keys inside its own WASM instance.
self.onmessage = async (event) => {
  const { module, glue, op, username, password, passphrase, salt, logN, r, p } = event.data;
  try {
    const wasm = await import(glue);
    await wasm.default({ module_or_path: module });
    const stretched =
      op === "drive_stretch"
        ? wasm.stretchDrivePassphrase(passphrase, salt, logN, r, p)
        : wasm.stretchLoginPassword(username, password);
    self.postMessage({ stretched }, [stretched.buffer]);
  } catch (error) {
    self.postMessage({ error: String(error?.message || error) });
  } finally {
    self.close();
  }
};
