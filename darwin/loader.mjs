// Electron waits for main-module evaluation before emitting ready. At login
// macOS can launch Wispr before unlocking the encrypted Nix Store volume.
// Keep the event loop responsive while waiting, then install the CommonJS
// hooks before Wispr imports Electron or creates any windows.
import { existsSync } from "node:fs";
import { createRequire } from "node:module";
import { setTimeout as delay } from "node:timers/promises";

const require = createRequire(import.meta.url);
const shim = "/nix/var/nix/profiles/mac-wispr-flow/libexec/wispr-shim.js";
for (let remaining = 240; remaining > 0 && !existsSync(shim); remaining--) {
  await delay(250);
}

globalThis.wisprShimLoader = true;
try {
  require(shim);
} catch (error) {
  // A removed profile must not prevent access to the stock app forever.
  console.error("wispr-shim: not loaded:", error);
}
require("../" + require("../package.json").wisprOriginalMain);
