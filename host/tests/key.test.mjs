// Security key end to end: rb-host (headless Chrome) enrolled with a key, and the web client
// in Chromium with a virtual FIDO2 key (PRF) that touches it to connect. Needs an HP2P Worker
// with security keys on http://localhost:8787 (`npm run dev` in hp2p/worker), the client built
// (scripts/build-client.sh), `cargo build -p rb-host`, and Playwright with Chromium.
import { createRequire } from "node:module";
import { execFileSync, spawn } from "node:child_process";
import { rmSync, mkdirSync } from "node:fs";
const require = createRequire(import.meta.url);
const { chromium } = require("playwright");
const WORKER = "http://localhost:8787", SITE = "http://localhost:9000";
const ROOT = new URL("../..", import.meta.url).pathname;
const BIN = `${ROOT}target/debug/rb-host`;
const HOME = "/tmp/rbhome";
rmSync(HOME, { recursive: true, force: true }); mkdirSync(HOME);
const env = { ...process.env, HOME, RB_NO_SANDBOX: "1", RUST_LOG: "rb_host=info" };
for (const k of ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"]) delete env[k];
const web = spawn("python3", ["-m", "http.server", "9000", "--bind", "127.0.0.1", "-d", `${ROOT}client/web`], { stdio: "ignore" });

const browser = await chromium.launch();
const page = await browser.newPage();
const errors = [];
page.on("pageerror", (e) => errors.push(String(e)));
const cdp = await page.context().newCDPSession(page);
await cdp.send("WebAuthn.enable");
await cdp.send("WebAuthn.addVirtualAuthenticator", { options: { protocol: "ctap2", ctap2Version: "ctap2_1", transport: "usb", hasResidentKey: true, hasUserVerification: true, isUserVerified: true, hasPrf: true, automaticPresenceSimulation: true } });
await page.goto(`${SITE}/?worker=${WORKER}`);
// Set the key up (as the hp2p page's Set up a key does) and read its secret for rb-host.
const prf = await page.evaluate(async () => {
  const te = new TextEncoder();
  await navigator.credentials.create({ publicKey: { challenge: new Uint8Array(32), rp: { id: "localhost", name: "hp2p" }, user: { id: te.encode("hp2p-identity"), name: "hp2p", displayName: "hp2p" },
    pubKeyCredParams: [{ type: "public-key", alg: -7 }], authenticatorSelection: { residentKey: "required", userVerification: "required" }, extensions: { prf: {} } } });
  const c = await navigator.credentials.get({ publicKey: { challenge: new Uint8Array(32), rpId: "localhost", userVerification: "required", allowCredentials: [], extensions: { prf: { eval: { first: te.encode("hp2p identity v1") } } } } });
  return [...new Uint8Array(c.getClientExtensionResults().prf.results.first)].map((b) => b.toString(16).padStart(2, "0")).join("");
});
console.log(execFileSync(BIN, ["key", "enroll", "--name", "desk"], { env: { ...env, HP2P_INSECURE_TEST_PRF: prf }, encoding: "utf8" }).trim());
const host = spawn(BIN, ["run", "--display", "headless", "--worker", WORKER, "--site", SITE, "--listen", "127.0.0.1:8099", "--no-pair", "--no-video"], { env });
let hostLog = "";
host.stderr.on("data", (d) => (hostLog += d));
for (let i = 0; i < 60 && !hostLog.includes("enrolled with a security key"); i++) await new Promise((r) => setTimeout(r, 1000));
await new Promise((r) => setTimeout(r, 2000));
try {
  await page.click("#key-go");
  await page.waitForFunction(() => document.querySelector("[data-link]")?.getAttribute("data-link") === "open" || !document.getElementById("key-note").classList.contains("hide") && /Security key|No host|offline/.test(document.getElementById("key-note").textContent), null, { timeout: 60000 });
  const link = await page.evaluate(() => document.querySelector("[data-link]")?.getAttribute("data-link"));
  console.log("client link:", link, "| note:", await page.textContent("#key-note"));
  console.log("status:", await page.textContent("#status"));
  await new Promise((r) => setTimeout(r, 3000));
  console.log("saved pairing in localStorage:", await page.evaluate(() => !!localStorage.getItem("rb.pair")));
  console.log("host log:\n" + hostLog.split("\n").filter((l) => /key|visit|device connected/.test(l)).slice(-6).join("\n"));
  console.log("page errors:", errors.length ? errors : "none");
  if (link !== "open") throw new Error("not connected");
  console.log("PASS");
} finally {
  host.kill("SIGTERM"); web.kill(); await browser.close();
}
