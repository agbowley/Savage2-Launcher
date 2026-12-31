// Run after npm run front:build and npx playwright-core install chromium.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { chromium } from "playwright-core";

test("Tauri launcher updater and Beta game queue render truthful, responsive progress", async () => {
    const browser = await chromium.launch();
    try {
        const page = await browser.newPage({ locale: "en-GB" });
        page.setDefaultTimeout(5000);
        const errors = [];
        page.on("pageerror", e => errors.push(e.message));
        await page.route("**/*", async route => {
            const url = new URL(route.request().url());
            if (url.origin !== "http://localhost:17863") return route.abort();
            if (!url.pathname.startsWith("/assets/") && url.pathname.includes(".")) return route.abort();
            const asset = url.pathname.startsWith("/assets/") ? url.pathname.slice(1) : "index.html";
            const contentType = { html: "text/html", js: "application/javascript", css: "text/css", png: "image/png", webp: "image/webp" }[asset.split(".").pop()];
            await route.fulfill({ body: await readFile(new URL("../dist/" + asset, import.meta.url)), contentType });
        });
        await page.addInitScript(() => {
            window.__TAURI_METADATA__ = { __currentWindow: { label:"main" }, __windows: [{ label:"main" }] };
            const f = window.fixture = { checks: 0, updates: 0, relaunches: 0, cancels: 0, installed: "2.2.6.20" };
            const periodic = new Set();
            const set = window.setInterval.bind(window);
            const clear = window.clearInterval.bind(window);
            window.setInterval = (callback, duration, ...args) => {
                if (duration !== 900000 && duration !== 60000) return set(callback,duration,...args);
                periodic.add(callback);
                return callback;
            };
            window.clearInterval = timer => { if (!periodic.delete(timer)) clear(timer); };
            f.poll = () => { for (const callback of periodic) callback(); };
            const events = new Map();
            const event = f.event = (name, payload) => {
                for (const [id, e] of events) if (e.event === name) window["_" + e.handler]({ event:name, id, payload });
            };
            let id = 0;
            const ipc = async q => {
                switch (q.cmd) {
                    case "check_launcher_update": f.checks++; return "1.2.5";
                    case "install_launcher_update": {
                        f.updates++;
                        // Emit before returning, as the signed native operation does.
                        event("tauri://update-status", { status: "PENDING" });
                        event("tauri://update-download-progress", { chunkLength: 1024 });
                        const ok = await new Promise(resolve => { f.finishLauncher = resolve; });
                        if (!ok) throw "Invalid signature (fixture)";
                        return null;
                    }
                    case "get_installed_version": return q.profile === "beta" ? f.installed : "1.2.4";
                    case "get_beta_snapshot": return f.installed === "2.2.6.20" ? "100-1" : "101-1";
                    case "fetch_remote_version": return "1.2.4";
                    case "get_install_path": case "get_download_location": case "get_profile_location": return "/fixture";
                    case "exists": case "has_profile_location": return true;
                    case "cancel_task": {
                        f.cancels++;
                        f.finishGame(false);
                        return null;
                    }
                    case "patch_update": {
                        const ok = await new Promise(resolve => { f.finishGame = resolve; });
                        if (!ok) throw "CANCELLED";
                        f.installed = "2.2.6.21";
                        return { repaired: ["fixture"], skipped: [] };
                    }
                    case "tauri": {
                        const m = q.message;
                        switch (m.cmd) {
                            case "osType": return "Windows_NT";
                            case "getAppVersion": return "1.2.4";
                            case "relaunch": f.relaunches++; return null;
                            case "listen": events.set(++id, m); return id;
                            case "unlisten": events.delete(m.eventId); return null;
                            case "emit":
                                if (String(m.event).startsWith("tauri://update")) {
                                    throw Error("Must not use the one-shot updater event protocol");
                                }
                                return null;
                            case "createClient": return 1;
                            case "httpRequest": {
                                const url = m.options.url;
                                return { url, status:200, headers:{}, rawHeaders:{},
                                    data:JSON.stringify(url.includes("/beta/release.json")
                                        ? { version:"2.2.6.21", snapshot:"101-1" } : { items:[], totalCount:0 })
                                };
                            }
                            default: return null;
                        }
                    }
                    default: return null;
                }
            };
            window.__TAURI_IPC__ = q => { ipc(q).then(v => window["_" + q.callback](v), e => window["_" + q.error](String(e))); };
        });
        const emit = (name, payload) => page.evaluate(([n,p]) => window.fixture.event(n,p), [name,payload]);
        const wait = async (text, timeout = 5000) => {
            try { await page.getByText(text, { exact:true }).first().waitFor({timeout}); }
            catch (error) { throw new Error(`${page.url()}: ${await page.locator("body").innerText()}`, { cause: error }); }
        };
        await page.goto("http://localhost:17863/s2/nightly");
        await page.locator('div[class*="credits_update"]').waitFor();
        // Repeated successful checks must not queue any installers.
        for (let i = 2; i <= 4; i++) {
            await page.evaluate(() => window.fixture.poll());
            await page.waitForFunction(count => window.fixture.checks === count, i);
        }
        assert.equal(await page.evaluate(() => window.fixture.updates),0);
        await page.locator('div[class*="credits_update"]').click();
        await wait("Downloading");
        await wait("· 1 KB");
        assert.equal(await page.getByText("0%",{exact:true}).count(),0);
        const quietSince = Date.now();
        await wait("Downloading · waiting for data",8000);
        assert.ok(Date.now() - quietSince < 8000);
        await emit("tauri://update-download-progress", {chunkLength: 1024, contentLength: 4096});
        await wait("50%");
        await emit("tauri://update-status", {status:"DOWNLOADED"});
        await wait("Verifying");
        assert.equal(await page.evaluate(() => window.fixture.updates),1);
        await page.evaluate(() => window.fixture.finishLauncher(false));
        await wait("Launcher update failed. Select the update to retry.");
        await page.locator('div[class*="credits_update"]').click();
        await wait("· 1 KB");
        assert.equal(await page.evaluate(() => window.fixture.updates),2);
        await emit("tauri://update-status", {status:"DOWNLOADED"});
        await wait("Verifying");
        await page.evaluate(() => window.fixture.finishLauncher(true));
        await page.locator('div[class*="credits_update"]').waitFor();
        assert.equal(await page.evaluate(() => window.fixture.relaunches),0);

        const update = page.getByRole("button", {name:/^Update(?:\s+Update)?$/i}).first();
        await update.click();
        await page.waitForFunction(() => !!window.fixture.finishGame);
        await page.locator('a[href="/queue"]').first().press("Enter");
        await wait("Preparing files");
        const game = (state,current=0,total=0,canCancel) => emit("progress_info",{state,current,total,canCancel});
        await game("downloading_setup",0);
        await wait("Downloading setup");
        await game("downloading_setup",1024);
        await wait("1 KB");
        await page.getByRole("button",{name:/^Cancel$/}).click();
        await page.waitForFunction(() => window.fixture.cancels === 1);
        await page.locator('a[href="/S2/nightly"]').first().press("Enter");
        await page.evaluate(() => { window.fixture.finishGame = null; });
        await update.click();
        await page.waitForFunction(() => !!window.fixture.finishGame);
        await page.locator('a[href="/queue"]').first().press("Enter");
        // An old installed helper reports completed files, even when every
        // byte of an archive is reused and there are no network messages.
        const local = (updateStep,current=0,total=0,extra={}) => emit("progress_info",{
            state:"pending",current,total,canCancel:false,updateStep,...extra
        });
        const meter = page.getByRole("progressbar").first();
        await local("starting");
        await wait("Starting update");
        assert.equal(await meter.getAttribute("aria-valuenow"),null);
        await local("release");
        await wait("Checking release");
        await local("checking",32,952);
        await wait("32 / 952");
        await local("checking",32,952,{readBytes:8*1024*1024});
        await wait("8.00 MB read");
        assert.ok(Math.abs(Number(await meter.getAttribute("aria-valuenow")) - 3200/952) < 0.01);
        await local("staging",10,31);
        await wait("10 / 31");
        assert.ok(Math.abs(Number(await meter.getAttribute("aria-valuenow")) - 1000/31) < 0.01);
        await local("staging",10,31,{stagedBytes:5*1024*1024});
        await wait("+5.00 MB staged");
        await local("staging",10,31,{stagedBytes:5*1024*1024,readBytes:1024*1024});
        await wait("1.00 MB read");
        await wait("+5.00 MB staged");
        await wait(/· 0:0[6-9]/,8000);
        await wait("10 / 31");
        assert.equal(await page.getByText(/ETA |MB\/s/).count(),0);
        await local("staging",11,31);
        await wait("11 / 31");
        const archive = {fileIndex:12, fileCount:31, fileName:"textures-high.s2z"};
        const gib = 1024**3;
        await local("reading",gib/4,gib,archive);
        await wait("Reading archive");
        await wait("25%");
        await local("rebuilding",gib,2*gib,{...archive,downloadedBytes:3*1024*1024});
        await wait("Rebuilding archive");
        await wait("12/31 · textures-high.s2z");
        await wait("1.00 GB / 2.00 GB");
        await wait("3.00 MB downloaded");
        await wait("50%");
        assert.equal(await meter.getAttribute("aria-valuenow"),"50");
        assert.equal(await page.getByRole("button",{name:/^Cancel$/}).count(),0);
        assert.equal(await page.getByText(/ETA |MB\/s/).count(),0);
        if (process.env.S2_ARCHIVE_SCREENSHOT) {
            await page.waitForTimeout(400);
            await page.screenshot({path:process.env.S2_ARCHIVE_SCREENSHOT});
        }
        await page.locator('a[href="/S2/nightly"]').first().press("Enter");
        const localButton = page.getByRole("button",{name:/Rebuilding archive/i}).first();
        await localButton.waitFor();
        assert.equal(await localButton.evaluate(el => el.style.getPropertyValue("--progress")),"50%");
        for (const [width,height] of [[1000,575],[1250,700]]) {
            await page.setViewportSize({width,height});
            assert.match(await localButton.innerText(),/50%/);
            assert.ok(await localButton.evaluate(el => el.scrollWidth <= el.clientWidth && el.scrollHeight <= el.clientHeight));
        }
        await localButton.click();
        await local("saving",0,0,archive);
        await wait("Saving file");
        await wait("12/31 · textures-high.s2z");
        assert.equal(await meter.getAttribute("aria-valuenow"),null);
        await wait(/0:0[1-4]/,4000);
        await local("verifying",gib,2*gib,archive);
        await wait("Verifying file");
        await wait("50%");
        await local("preparing");
        await wait("Checking changes");
        assert.equal(await meter.getAttribute("aria-valuenow"),null);
        await local("applying",3,34);
        await wait("Installing files");
        await wait("3 / 34");
        await local("recovering",1,34);
        await wait("Restoring files");
        await local("cleanup",34,34);
        await wait("Cleaning up");
        await local("finishing");
        await wait("Finishing update");
        assert.equal(await page.getByRole("button",{name:/^Cancel$/}).count(),0);
        // Legacy silent setup may not publish any event after the waiting state.
        await game("setup",0,0,false);
        await wait("Starting setup…");
        assert.equal(await page.getByText("Installing",{exact:true}).count(),0);
        assert.equal(await page.getByRole("button",{name:/^Cancel$/}).count(),0);
        await wait("Check for a Windows approval prompt",8000);
        const setup = (setupStep,current=0,total=0) => emit("progress_info",{state:"setup",current,total,canCancel:false,setupStep});
        await setup("running");
        await wait("Setup is running…");
        await wait("Setup running · progress unavailable",8000);
        await setup("staged",3145728);
        await wait("3.00 MB staged");
        await setup("staged",4194304);
        await wait("4.00 MB staged · waiting",8000);
        assert.equal(await page.getByRole("button",{name:/^Cancel$/}).count(),0);
        await setup("running");
        await wait("Setup is running…");
        const mb = 1024 * 1024;
        const bar = page.getByRole("progressbar").first();
        await setup("staged",0,100*mb);
        await wait("≈0%");
        assert.equal(await bar.getAttribute("aria-valuenow"),"0");
        await page.waitForTimeout(1100);
        await setup("staged",25*mb,100*mb);
        await wait("25.00 MB / 100.00 MB");
        await wait(/≈ .*MB\/s · ETA \d+:\d{2}/);
        assert.equal(await bar.getAttribute("aria-valuenow"),"25");
        await page.locator('a[href="/S2/nightly"]').first().press("Enter");
        const button = page.getByRole("button",{name:/Game files/i}).first();
        await button.waitFor();
        assert.equal(await button.evaluate(el => el.style.getPropertyValue("--progress")),"25%");
        for (const [width,height] of [[1000,575],[1250,700]]) {
            await page.setViewportSize({width,height});
            assert.match(await button.innerText(),/ETA/);
            assert.ok(await button.evaluate(el => el.scrollWidth <= el.clientWidth && el.scrollHeight <= el.clientHeight));
        }
        // A resumed transfer must not count the existing files towards speed.
        await setup("staged",120*mb,5729592489);
        await wait("≈2.1%");
        assert.doesNotMatch(await button.innerText(),/ETA/);
        await page.waitForTimeout(1100);
        await setup("staged",134144328,5729592489);
        await wait("≈2.3%");
        assert.match(await button.innerText(),/MB\/s · ETA/);
        if (process.env.S2_PROGRESS_SCREENSHOT) {
            await page.waitForTimeout(350);
            await button.screenshot({path:process.env.S2_PROGRESS_SCREENSHOT});
        }
        await button.click();
        await wait("Game files · waiting",8000);
        const noEstimate = async () => assert.equal(await page.getByText(/ETA \d/).count(),0);
        await noEstimate();
        await setup("staged",150*mb,5729592489);
        await wait("≈2.7%");
        await noEstimate();
        await page.waitForTimeout(1000);
        await setup("staged",155*mb,5729592489);
        await wait(/MB\/s · ETA/);
        await setup("staged",100*mb,5729592489);
        await wait("≈1.8%");
        await noEstimate();
        // A bridge-aware setup turns Downloading into Installing only on a real phase.
        await game("downloading",3072,4096,false);
        await wait("3 KB / 4 KB");
        assert.equal(await page.getByRole("button",{name:/^Cancel$/}).count(),0);
        await page.waitForTimeout(1000);
        await game("downloading",3584,4096,false);
        await wait("87.5%");
        await wait(/B\/s · ETA/);
        await game("downloading",4096,4096,false);
        await wait("100%");
        await noEstimate();
        await game("installing");
        await wait("Installing");
        await emit("progress_info",{state:"installing",current:0,total:0,canCancel:false,setupStep:"windows"});
        await wait("Finishing Windows setup");
        assert.equal(await page.getByRole("button",{name:/^Cancel$/}).count(),0);
        await page.evaluate(() => window.fixture.finishGame(true));
        await page.getByRole("heading",{name:"Downloads"}).first().waitFor();
        assert.equal(await page.evaluate(() => window.fixture.cancels),1);
        assert.deepEqual(errors,[]);
    } finally { await browser.close(); }
});