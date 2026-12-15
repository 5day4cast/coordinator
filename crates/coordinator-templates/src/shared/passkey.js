// Browser WebAuthn PRF passkey sign-up and login helpers (FCAST-26).
//
// Passkeys store the player's 32-byte x-only Nostr public key in `user.id` and derive a
// 32-byte PRF output that seals/unseals `nsec` inside `coordinator-wasm`. No server-side
// WebAuthn verification is needed: authenticated requests remain NIP-98 signed with `nsec`.

function isPasskeySupported() {
  return Boolean(
    typeof window !== "undefined" &&
      typeof window.PublicKeyCredential !== "undefined" &&
      navigator.credentials &&
      typeof navigator.credentials.create === "function" &&
      typeof navigator.credentials.get === "function",
  );
}

function passkeyBytesToHex(bytes) {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

function passkeyHexToBytes(hex) {
  const clean = String(hex || "").trim();
  if (!/^[0-9a-fA-F]{64}$/.test(clean)) {
    throw new Error("Invalid 32-byte public key hex.");
  }
  const out = new Uint8Array(32);
  for (let i = 0; i < 32; i += 1) {
    out[i] = parseInt(clean.slice(i * 2, i * 2 + 2), 16);
  }
  return out;
}

function passkeyBytesToBase64Url(bytes) {
  let binary = "";
  for (let i = 0; i < bytes.length; i += 1) {
    binary += String.fromCharCode(bytes[i]);
  }
  return btoa(binary).replace(/\+/g, "-").replace(/\//g, "_").replace(/=+$/, "");
}

function passkeyRandomChallenge() {
  const buf = new Uint8Array(32);
  crypto.getRandomValues(buf);
  return buf;
}

function passkeyRpId() {
  return window.location.hostname || "localhost";
}

async function createPasskeyWithPrf({ pubkeyHex, displayName }) {
  if (!isPasskeySupported()) {
    throw new Error(
      "This browser does not support passkeys. Sign up with a username and password instead.",
    );
  }
  await initWasm();
  const salt = new Uint8Array(session.wasm.passkeyPrfSalt());
  const userId = passkeyHexToBytes(pubkeyHex);
  const label = String(displayName || pubkeyHex.slice(0, 12)).trim();

  const credential = await navigator.credentials.create({
    publicKey: {
      rp: {
        name: "5day4cast",
        id: passkeyRpId(),
      },
      user: {
        id: userId,
        name: label,
        displayName: label,
      },
      challenge: passkeyRandomChallenge(),
      pubKeyCredParams: [
        { type: "public-key", alg: -7 },
        { type: "public-key", alg: -257 },
      ],
      authenticatorSelection: {
        residentKey: "required",
        requireResidentKey: true,
        userVerification: "required",
      },
      attestation: "none",
      extensions: {
        prf: {
          eval: { first: salt },
        },
      },
    },
  });

  if (!credential || !credential.rawId) {
    throw new Error("Passkey creation was cancelled.");
  }

  const prfExt = credential.getClientExtensionResults?.()?.prf;
  if (!prfExt || prfExt.enabled !== true) {
    throw new Error(
      "This passkey provider does not support the WebAuthn PRF extension. Pick your device passkey (iCloud Keychain, Google Password Manager, or Windows Hello) or sign up with a username and password instead.",
    );
  }

  const credentialId = passkeyBytesToBase64Url(new Uint8Array(credential.rawId));
  let prfFirst = prfExt.results?.first;

  // Some authenticators return `prf.enabled: true` on create() without `results.first`;
  // fall back to a get() evaluation for the same credential.
  if (!prfFirst || prfFirst.byteLength !== 32) {
    const assertion = await navigator.credentials.get({
      publicKey: {
        rpId: passkeyRpId(),
        challenge: passkeyRandomChallenge(),
        allowCredentials: [{ type: "public-key", id: credential.rawId }],
        userVerification: "required",
        extensions: {
          prf: {
            eval: { first: salt },
          },
        },
      },
    });
    prfFirst = assertion?.getClientExtensionResults?.()?.prf?.results?.first;
  }

  if (!prfFirst || prfFirst.byteLength !== 32) {
    throw new Error(
      "Your passkey did not return a 32-byte PRF secret. Please use a device passkey or sign up with a username and password.",
    );
  }

  return {
    credentialId,
    prfOutput: new Uint8Array(prfFirst),
  };
}

async function getPasskeyWithPrf() {
  if (!isPasskeySupported()) {
    throw new Error("This browser does not support passkeys.");
  }
  await initWasm();
  const salt = new Uint8Array(session.wasm.passkeyPrfSalt());

  const assertion = await navigator.credentials.get({
    publicKey: {
      rpId: passkeyRpId(),
      challenge: passkeyRandomChallenge(),
      userVerification: "required",
      extensions: {
        prf: {
          eval: { first: salt },
        },
      },
    },
  });

  if (!assertion || !assertion.response) {
    throw new Error("Passkey sign-in was cancelled.");
  }

  const userHandle = assertion.response.userHandle;
  if (!userHandle || userHandle.byteLength !== 32) {
    throw new Error("This passkey does not hold a 5day4cast account public key.");
  }

  const prfFirst = assertion.getClientExtensionResults?.()?.prf?.results?.first;
  if (!prfFirst || prfFirst.byteLength !== 32) {
    throw new Error(
      "Your passkey did not return a PRF secret. Log in with your saved recovery key or try your device passkey.",
    );
  }

  return {
    pubkeyHex: passkeyBytesToHex(new Uint8Array(userHandle)),
    credentialId: passkeyBytesToBase64Url(new Uint8Array(assertion.rawId)),
    prfOutput: new Uint8Array(prfFirst),
  };
}
