// Device groups end to end: an hp2p daemon that makes the group, rb-host (headless Chrome)
// and the web client in Chromium with a virtual FIDO2 key (PRF).
//   1. The daemon makes a group (a key file root) and pairs with rb-host: the host joins,
//      signed in, and opens the group's lobby.
//   2. The page pairs with the host by code: it joins the group, waiting to be signed in.
//   3. The daemon adds the page's security key as a root; the page touches it and signs in.
//   4. The page forgets the host, then reaches it through the group with no code.
//   5. The daemon revokes the page: the host drops it.
// Needs an HP2P Worker on http://localhost:8787 (`npm run dev` in hp2p/worker), the client
// built (scripts/build-client.sh), `cargo build -p rb-host`, hp2p's CLI (HP2P_BIN, default
// ../hp2p/target/debug/hp2p) and Playwright with Chromium.
import { createRequire } from "node:module";
import { execFileSync, spawn } from "node:child_process";
import { rmSync, mkdirSync } from "node:fs";
const require = createRequire(import.meta.url);
const { chromium } = require("playwright");
// Live: HP2P_TEST_WORKER and HP2P_TEST_SITE (https), HP2P_TEST_RP the Worker's KEY_RP_ID; an
// HTTPS proxy in the environment is used by every part.
const WORKER = process.env.HP2P_TEST_WORKER ?? "http://localhost:8787", SITE = process.env.HP2P_TEST_SITE ?? "http://localhost:9000";
const LIVE = WORKER.startsWith("https://");
const RP = process.env.HP2P_TEST_RP ?? "localhost";
const PROXY = LIVE ? process.env.HTTPS_PROXY ?? process.env.https_proxy ?? null : null;
const ROOT = new URL("../..", import.meta.url).pathname;
const BIN = `${ROOT}target/debug/rb-host`;
const HP2P = process.env.HP2P_BIN ?? `${ROOT}../hp2p/target/debug/hp2p`;
const HOME = "/tmp/rbgroup";
rmSync(HOME, { recursive: true, force: true }); mkdirSync(HOME);
const env = { ...process.env, HOME, RB_NO_SANDBOX: "1", RUST_LOG: "rb_host=info" };
if (!LIVE) for (const k of ["HTTPS_PROXY", "https_proxy", "HTTP_PROXY", "http_proxy", "ALL_PROXY", "all_proxy"]) delete env[k];
const denv = { ...env, HP2P_HOME: `${HOME}/hp2p`, HP2P_NAME: "laptop", HP2P_NO_REPORTS: "1" };
const hp2p = (args, extra = {}) => execFileSync(HP2P, args, { env: { ...denv, ...extra }, encoding: "utf8" });
const sleep = (ms) => new Promise((r) => setTimeout(r, ms));
const check = (ok, what) => {
  if (!ok) throw new Error(what);
  console.log("ok:", what);
};
const until = async (f, what, s = 60) => {
  for (let i = 0; i < s; i++) {
    if (await f()) return check(true, what);
    await sleep(1000);
  }
  throw new Error(`timed out: ${what}`);
};
try { hp2p(["down"]); } catch {}
hp2p(["up", "--worker", WORKER]);
console.log(hp2p(["group", "create"]).trim());

const web = LIVE ? null : spawn("python3", ["-m", "http.server", "9000", "--bind", "127.0.0.1", "-d", `${ROOT}client/web`], { stdio: "ignore" });
const host = spawn(BIN, ["run", "--display", "headless", "--worker", WORKER, "--site", SITE, "--listen", "127.0.0.1:8099", "--no-video"], { env });
let hostLog = "";
host.stderr.on("data", (d) => (hostLog += d));
host.stdout.on("data", (d) => (hostLog += d));
const plain = () => hostLog.replace(/\x1b\[[0-9;]*m/g, "");
const codes = () => [...plain().matchAll(/pairing code (\d+(?:-[a-z]+){4})/g)].map((m) => m[1]);
const browser = await chromium.launch(PROXY ? { proxy: { server: PROXY } } : {});
try {
  await until(() => codes().length > 0, "rb-host shows a pairing code");
  // 1. The daemon pairs with the host: the host joins, signed in by the daemon's key file.
  const first = codes().at(-1);
  hp2p(["pair", first, "--name", "rb"]);
  await until(() => /the group's devices can connect with no code/.test(plain()), "rb-host joined the group, signed in, and opened its lobby");
  check(/a member/.test(execFileSync(BIN, ["group"], { env, encoding: "utf8" })), "`rb-host group` says it's a member");

  // 2. The page pairs with the host by code: it joins, pending.
  await until(() => codes().length > 1 && codes().at(-1) !== first, "rb-host shows a new code");
  const page = await (await browser.newContext(PROXY ? { ignoreHTTPSErrors: true } : {})).newPage();
  const errors = [];
  page.on("pageerror", (e) => errors.push(String(e)));
  const cdp = await page.context().newCDPSession(page);
  await cdp.send("WebAuthn.enable");
  await cdp.send("WebAuthn.addVirtualAuthenticator", { options: { protocol: "ctap2", ctap2Version: "ctap2_1", transport: "usb", hasResidentKey: true, hasUserVerification: true, isUserVerified: true, hasPrf: true, automaticPresenceSimulation: true } });
  await page.goto(LIVE ? SITE : `${SITE}/?worker=${WORKER}`);
  await page.fill("#code", codes().at(-1));
  await page.click("#pair-go");
  const link = () => page.evaluate(() => document.querySelector("[data-link]")?.getAttribute("data-link"));
  await until(async () => (await link()) === "open", "the page paired with the host");
  await until(() => page.evaluate(() => !document.getElementById("group-signin").classList.contains("hide")), "the page joined the group, waiting to be signed in");

  // 3. A security key as a root, and the page signs itself in with it.
  const prf = await page.evaluate(async (rp) => {
    const te = new TextEncoder();
    await navigator.credentials.create({ publicKey: { challenge: new Uint8Array(32), rp: { id: rp, name: "hp2p" }, user: { id: te.encode("hp2p-identity"), name: "hp2p", displayName: "hp2p" },
      pubKeyCredParams: [{ type: "public-key", alg: -7 }], authenticatorSelection: { residentKey: "required", userVerification: "required" }, extensions: { prf: {} } } });
    const c = await navigator.credentials.get({ publicKey: { challenge: new Uint8Array(32), rpId: rp, userVerification: "required", allowCredentials: [], extensions: { prf: { eval: { first: te.encode("hp2p identity v1") } } } } });
    return [...new Uint8Array(c.getClientExtensionResults().prf.results.first)].map((b) => b.toString(16).padStart(2, "0")).join("");
  }, RP);
  console.log(hp2p(["group", "add-key", "--rp", RP, "--label", "virtual key"], { HP2P_INSECURE_TEST_PRF: prf }).trim());
  await sleep(2000);
  await page.reload(); // picks the new root list up from the Worker
  await until(async () => (await link()) === "open", "the page reconnected to the host");
  await page.evaluate(() => document.getElementById("group-signin").click());
  await until(() => page.evaluate(() => !document.getElementById("group-go").classList.contains("hide")), "the page signed itself in with the key");

  // 4. Forget the host, then reach it through the group.
  await page.evaluate(() => document.getElementById("unpair").click());
  await until(async () => (await link()) !== "open", "the page forgot the host");
  await sleep(3000);
  await page.evaluate(() => document.getElementById("group-go").click());
  await until(async () => (await link()) === "open", "the page reached the host through the group, with no code");
  await until(() => /connected through the device group/.test(plain()), "rb-host served it as a group device", 20);

  // 5. Revoke the page from the daemon: the host drops it.
  const members = hp2p(["group"]);
  const key = /remote browser viewer.*?\s([0-9a-f]{10})/.exec(members)?.[1];
  check(key, "the daemon lists the page as a member");
  console.log(hp2p(["group", "revoke", key]).trim());
  await until(() => /dropping a device the group revoked/.test(plain()), "rb-host dropped the revoked page", 90);
  await until(async () => (await link()) !== "open", "the page's link closed");
  console.log("page errors:", errors.length ? errors : "none");
  if (errors.length) throw new Error("page errors");
  console.log("PASS");
} catch (e) {
  console.log("host log:\n" + plain().split("\n").filter((l) => /group|device|pair|visit|warn|WARN/i.test(l)).slice(-30).join("\n"));
  throw e;
} finally {
  host.kill("SIGTERM"); web?.kill(); await browser.close();
  try { hp2p(["down"]); } catch {}
}
