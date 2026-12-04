// Drive the web control surface in a real Chrome, over CDP.
//
// Not a substitute for the headless engine tests, which cover the screens far more
// thoroughly than anything here does. This covers the one thing they cannot: the
// browser half of `packages/nsh-app/src/backend.rs` — whether the wasm build that
// `nsh package --target web` produces actually talks to `packages/server` (the wire
// format, the session cookie, the guard, the error decoding) and renders what the
// server answers rather than an empty interface.
//
// Chrome's DevTools protocol rather than Playwright or Puppeteer because it needs
// no install: Node's own global `WebSocket` speaks it. `--no-proxy-server` is not
// cosmetic — this app's own system proxy is a loopback listener, and a machine
// configured to use it would otherwise have Chrome send the page request there.
//
// Run it through `scripts/e2e-web.sh`, which builds the site, starts a server on a
// scratch profile directory, waits for the listener and tears it all down.
import { spawn } from "node:child_process";
import { cp, readFile, rename, writeFile } from "node:fs/promises";
import { join } from "node:path";

const chrome_path =
    process.env.CHROME || "/Applications/Google Chrome.app/Contents/MacOS/Google Chrome";
const port = Number(process.env.CDP_PORT || 9333);
const url = process.env.E2E_URL;
const upgrade_dir = process.env.E2E_UPGRADE_DIR;
const deploy_dir = process.env.E2E_DEPLOY_DIR;
if (!url) {
    console.error("E2E_URL is required; run scripts/e2e-web.sh");
    process.exit(2);
}
if (process.env.EXPECTED_WEB_VERSION && !upgrade_dir) {
    throw new Error("update verification requires --upgrade-site with a real newer Web build");
}
const expected_web_version = upgrade_dir
    ? (await readFile(join(upgrade_dir, "kitty-pro-version.txt"), "utf8")).trim()
    : null;
if (process.env.EXPECTED_WEB_VERSION
    && process.env.EXPECTED_WEB_VERSION !== expected_web_version) {
    throw new Error("EXPECTED_WEB_VERSION does not match the new site's version marker");
}
// Boot time for an 11 MB wasm module on a cold engine, plus the reads the boot
// effect makes before the overview can answer anything. Generous on purpose: a
// page read half-built fails these checks for a reason that looks like a bug.
const wait_ms = Number(process.env.E2E_WAIT || 20000);
// Joined rather than concatenated: `TMPDIR` ends in a separator and `/tmp` does
// not, and `"/tmp" + "kitty-…"` is a path no one meant.
const scratch = (name) =>
    (process.env.TMPDIR || "/tmp").replace(/\/?$/, "/") + name;

const chrome = spawn(
    chrome_path,
    [
        `--remote-debugging-port=${port}`,
        "--headless=new",
        "--no-first-run",
        "--no-default-browser-check",
        "--no-proxy-server",
        `--user-data-dir=${scratch(`kitty-e2e-chrome-${port}`)}`,
    ],
    { stdio: "ignore" },
);
const wait = (ms) => new Promise((resolve) => setTimeout(resolve, ms));
const bail = (code, message) => {
    chrome.kill();
    console.error(message);
    process.exit(code);
};

let targets = [];
for (let attempt = 0; attempt < 60; attempt += 1) {
    try {
        targets = await (await fetch(`http://127.0.0.1:${port}/json/list`)).json();
        if (targets.length) break;
    } catch {
        // Still starting.
    }
    await wait(300);
}
if (!targets.length) bail(1, "FAIL: Chrome's DevTools port never answered");

const page = targets.find((target) => target.type === "page");
const socket = new WebSocket(page.webSocketDebuggerUrl);
let sequence = 0;
const pending = new Map();
const consoleLines = [];
let release_check_version = null;
socket.addEventListener("message", (event) => {
    const message = JSON.parse(event.data);
    if (message.id && pending.has(message.id)) {
        pending.get(message.id)(message);
        pending.delete(message.id);
    }
    if (message.method === "Runtime.consoleAPICalled") {
        consoleLines.push(
            message.params.args.map((arg) => arg.value ?? arg.description ?? "").join(" "),
        );
    }
    if (message.method === "Runtime.exceptionThrown") {
        consoleLines.push(
            `EXCEPTION: ${message.params.exceptionDetails?.exception?.description || ""}`,
        );
    }
    if (message.method === "Fetch.requestPaused") {
        const now = Math.floor(Date.now() / 1000);
        void send("Fetch.fulfillRequest", {
            requestId: message.params.requestId,
            responseCode: 200,
            responseHeaders: [{ name: "content-type", value: "application/json" }],
            body: Buffer.from(JSON.stringify({
                state: "up_to_date", current_version: release_check_version,
                latest: null, last_check_at: now, snoozed: false, target: "Web Control",
                error: null, can_install: false, mechanism: null, server_time: now,
            })).toString("base64"),
        });
    }
});
const send = (method, params = {}) =>
    new Promise((resolve) => {
        sequence += 1;
        pending.set(sequence, resolve);
        socket.send(JSON.stringify({ id: sequence, method, params }));
    });
await new Promise((resolve) => socket.addEventListener("open", resolve));

await send("Runtime.enable");
await send("Page.enable");
await send("Emulation.setDeviceMetricsOverride", {
    width: 1280, height: 2800, deviceScaleFactor: 1, mobile: false,
});
await send("Page.navigate", { url });
await wait(wait_ms);

const evaluate = async (expression, awaitPromise = false) => {
    const answer = await send("Runtime.evaluate", { expression, returnByValue: true, awaitPromise });
    if (answer.result?.exceptionDetails) {
        return `EVAL_ERROR: ${answer.result.exceptionDetails.text}`;
    }
    return answer.result?.result?.value;
};

const press = async (label) => {
    const bounds = await evaluate(`(() => {
        const leaf = [...document.querySelectorAll("*")].find(
            (node) => node.getAttribute("aria-label") === ${JSON.stringify(label)}
                || (node.children.length === 0
                    && (node.textContent || "").trim() === ${JSON.stringify(label)}),
        );
        const button = leaf?.closest("[role=button], button");
        if (!button) return null;
        button.scrollIntoView({ block: "center" });
        const rect = button.getBoundingClientRect();
        return { x: rect.x + rect.width / 2, y: rect.y + rect.height / 2 };
    })()`);
    if (!bounds || typeof bounds !== "object") return false;
    await send("Input.dispatchMouseEvent", { type: "mouseMoved", ...bounds });
    await send("Input.dispatchMouseEvent", {
        type: "mousePressed", button: "left", clickCount: 1, ...bounds,
    });
    await send("Input.dispatchMouseEvent", {
        type: "mouseReleased", button: "left", clickCount: 1, ...bounds,
    });
    return true;
};

const until = async (expression) => {
    for (let attempt = 0; attempt < Math.ceil(wait_ms / 100); attempt += 1) {
        if (await evaluate(expression) === true) return true;
        await wait(100);
    }
    return false;
};

const page_version = () => evaluate(`(() => {
    const line = (document.body?.innerText || "").match(/当前页面 v([^\\s]+) · 已部署/);
    return line?.[1] ?? null;
})()`);

const wasm_asset = () => evaluate(
    `JSON.parse(document.getElementById("nsh-app").textContent).wasm`,
);

// Three things, in the order a user meets them: does the page show what the server
// said, can it be interacted with, can it write. `.` in the regex below deliberately
// does not cross a line, so it captures one row of the rendered text.
const rendered = await evaluate(`JSON.stringify({
    title: document.title,
    core: /EMBEDDED.{0,24}/.exec(document.body?.innerText || "")?.[0] ?? null,
    systemProxy: (document.body?.innerText || "").includes("系统代理"),
    ready: (document.body?.innerText || "").includes("内核已就绪"),
    length: (document.body?.innerText || "").length,
})`);

const clicked = await evaluate(`(() => {
    const leaf = [...document.querySelectorAll("*")].find(
        (node) => node.children.length === 0
            && (node.textContent || "").trim() === "测试连通",
    );
    if (!leaf) return "NO_BUTTON";
    (leaf.closest("[role=button], button, [class*=button]") || leaf).click();
    return "CLICKED";
})()`);

// A write made from inside the page, which is the only way to prove the session
// cookie rides along and that the server's reply parses back into the client's own
// types rather than into a `serde_json::Value` nothing looks at.
const written = await evaluate(`(async () => {
    const profile = await (await fetch("/api/profile")).json();
    const versionResponse = await fetch("/api/web/version");
    const webVersion = await versionResponse.json();
    profile.subscriptions = [{
        id: 7, name: "E2E 订阅", source: "https://sub.example/link/abc",
        nodes: [], proxy_server_nameservers: [], rejected_count: 0,
    }];
    const saved = await fetch("/api/profile", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ profile }),
    });
    const back = await (await fetch("/api/profile")).json();
    return JSON.stringify({
        saveStatus: saved.status,
        webVersionStatus: versionResponse.status,
        webVersion: webVersion.version,
        webVersionCache: versionResponse.headers.get("cache-control"),
        names: (back.subscriptions || []).map((s) => s.name),
    });
})()`, true);

let web_update = null;
if (expected_web_version) {
    const settings_pressed = await press("设置");
    await until(`(document.body?.innerText || "").includes("当前页面 v")`);
    const previous_version = await page_version();
    const previous_wasm = await wasm_asset();
    const initially_current = await evaluate(
        `!(document.body?.innerText || "").includes("刷新到新版")`,
    );
    if (!previous_version || previous_version === expected_web_version || !initially_current) {
        bail(1, "FAIL: the old site must run its own older version before deployment");
    }
    release_check_version = previous_version;
    await send("Fetch.enable", {
        patterns: [{ urlPattern: "*/api/update/check", requestStage: "Request" }],
    });
    const stage = `${deploy_dir}-next`;
    await cp(upgrade_dir, stage, { recursive: true });
    await rename(deploy_dir, `${deploy_dir}-previous`);
    await rename(stage, deploy_dir);
    await until(`![...document.querySelectorAll("[role=button], button")].some(
        (node) => (node.textContent || "").trim() === "正在检查",
    )`);
    const check_pressed = await press("检查更新");
    await until(`(document.body?.innerText || "").includes("刷新到新版")`);
    web_update = await evaluate(`JSON.stringify({
        announced: (document.body?.innerText || "").includes(
            ${JSON.stringify(`网页新版 v${expected_web_version} 已部署，刷新即可更新`)},
        ),
        navigationMark: [...document.querySelectorAll("[aria-label]")].some(
            (node) => node.getAttribute("aria-label") === "设置（有新版本可更新）",
        ),
    })`);
    if (typeof web_update === "string") {
        const update = JSON.parse(web_update);
        update.settingsPressed = settings_pressed;
        update.checkPressed = check_pressed;
        update.previousVersion = previous_version;
        update.previousWasm = previous_wasm;
        update.refreshOffered = await evaluate(
            `(document.body?.innerText || "").includes("刷新到新版")`,
        );
        if (process.env.E2E_SCREENSHOT) {
            const screenshot = await send("Page.captureScreenshot", { format: "png" });
            await writeFile(
                process.env.E2E_SCREENSHOT,
                Buffer.from(screenshot.result.data, "base64"),
            );
        }
        const previous_origin = await evaluate("performance.timeOrigin");
        update.refreshPressed = await press("刷新到新版");
        if (update.refreshPressed) await wait(wait_ms);
        update.reloaded = await evaluate(`performance.timeOrigin > ${previous_origin}`);
        await press("设置");
        await until(`(document.body?.innerText || "").includes("当前页面 v")`);
        update.currentVersion = await page_version();
        update.currentWasm = await wasm_asset();
        update.promptCleared = await evaluate(`
            !(document.body?.innerText || "").includes("刷新到新版")
            && ![...document.querySelectorAll("[aria-label]")].some(
                (node) => node.getAttribute("aria-label") === "设置（有新版本可更新）",
            )
        `);
        update.profilePreserved = await evaluate(`(async () => {
            const profile = await (await fetch("/api/profile")).json();
            return profile.subscriptions?.some((subscription) => subscription.name === "E2E 订阅");
        })()`, true);
        web_update = JSON.stringify(update);
    }
}

socket.close();
chrome.kill();

if (typeof rendered !== "string") bail(1, `FAIL: the page never rendered (${rendered})`);
const report = JSON.parse(rendered);
console.log(`RENDERED: ${rendered}`);
console.log(`CLICK:    ${clicked}`);
console.log(`WRITE:    ${written}`);
if (web_update) console.log(`WEB UPDATE: ${web_update}`);
const errors = consoleLines.filter((line) => /error|EXCEPTION|refus|denied/i.test(line));
console.log(`CONSOLE:  ${consoleLines.length} line(s), ${errors.length} error(s)`);
for (const line of errors.slice(0, 5)) console.log(`  ${line}`);

const failures = [];
if (!report.core) failures.push("the core's version is not on screen: no data reached the page");
if (!report.ready) failures.push("the core's status is not on screen");
if (!report.systemProxy) failures.push("the system-proxy row is not on screen");
if (clicked !== "CLICKED") failures.push(`the 测试连通 button could not be pressed (${clicked})`);
if (typeof written !== "string") {
    failures.push(`the write could not be made (${written})`);
} else {
    const wrote = JSON.parse(written);
    if (wrote.saveStatus !== 200) failures.push(`saving a profile answered ${wrote.saveStatus}`);
    if (wrote.webVersionStatus !== 200) {
        failures.push(`reading the deployed web version answered ${wrote.webVersionStatus}`);
    }
    if (!wrote.webVersion) failures.push("the server did not report a deployed web version");
    if (wrote.webVersionCache !== "no-store") {
        failures.push(`the web version response can be cached (${wrote.webVersionCache})`);
    }
    if (!wrote.names?.includes("E2E 订阅")) {
        failures.push(`the saved subscription did not come back (${JSON.stringify(wrote.names)})`);
    }
}
if (expected_web_version) {
    if (typeof web_update !== "string") {
        failures.push(`the web update announcement could not be read (${web_update})`);
    } else {
        const update = JSON.parse(web_update);
        if (!update.announced) failures.push("the deployed update was not announced on startup");
        if (!update.navigationMark) failures.push("the deployed update was not marked in navigation");
        if (!update.settingsPressed) failures.push("the settings navigation could not be pressed");
        if (!update.checkPressed) failures.push("the update check could not be pressed");
        if (!update.refreshOffered) failures.push("the deployed update has no refresh action");
        if (!update.refreshPressed || !update.reloaded) {
            failures.push("the refresh action did not reload the browser document");
        }
        if (!update.profilePreserved) failures.push("the refresh did not preserve the server profile");
        if (update.currentVersion !== expected_web_version
            || update.currentVersion === update.previousVersion
            || update.currentWasm === update.previousWasm) {
            failures.push("the reloaded page did not run the newly deployed WebAssembly build");
        }
        if (!update.promptCleared) failures.push("the old update prompt survived the upgrade");
    }
}
if (errors.length) failures.push(`${errors.length} console error(s)`);

if (failures.length) {
    for (const failure of failures) console.error(`FAIL: ${failure}`);
    process.exit(1);
}
console.log("\nOK: a browser drove the server end to end.");
