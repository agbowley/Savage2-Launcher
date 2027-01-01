// Run after npm run front:build and npx playwright-core install chromium.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { chromium } from "playwright-core";

test("Beta: old install -> Update -> Play without navigation, polling and cross-channel races", async () => {
    const browser = await chromium.launch();
    try {
        const page = await browser.newPage({ locale: "en-GB" });
        const pageErrors = [];
        page.on("pageerror", e => pageErrors.push(e.message));
        await page.route("**/*", async route => {
            const url = new URL(route.request().url());
            if (url.origin !== "http://localhost:17863") return route.abort();
            if (!url.pathname.startsWith("/assets/") && url.pathname.includes(".")) return route.abort();
            const asset = url.pathname.startsWith("/assets/") ? url.pathname.slice(1) : "index.html";
            const file = new URL("../dist/" + asset, import.meta.url);
            const types = { html:"text/html", js:"application/javascript", css:"text/css", png:"image/png", webp:"image/webp" };
            await route.fulfill({ body: await readFile(file), contentType: types[asset.split(".").pop()] });
        });
        await page.addInitScript(() => {
            window.__TAURI_METADATA__ = { __currentWindow:{label:"main"}, __windows:[{label:"main"}] };
            const f = window.fixture = {
                installed:"2.2.6.20", receipt:"100-1", remote:"2.2.6.21", snapshot:"101-1",
                reads:0, patches:0, polls:new Set(), hold:false, offline:false, labels:[],
            };
            const set = window.setInterval.bind(window), clear = window.clearInterval.bind(window);
            window.setInterval = (cb, duration, ...args) => {
                if (duration !== 900000 && duration !== 60000) return set(cb,duration,...args);
                f.polls.add(cb); return cb;
            };
            window.clearInterval = id => { if (!f.polls.delete(id)) clear(id); };
            f.poll = () => { for (const cb of [...f.polls]) cb(); };
            const ipc = async q => {
                switch(q.cmd) {
                case "requires_recovery":
                    if (q.profile === "beta" && f.recoveryReadFails) throw Error("Recovery marker temporarily unreadable");
                    return q.profile === "beta" && !!f.dirty;
                case "set_tray_play_enabled":
                    if (q.profile === "beta") f.trayPlay=q.enabled;
                    return null;
                case "verify_files": return q.profile==="beta" && !!f.needsRepair;
                case "launch": f.launches=(f.launches??0)+1; return null;
                case "get_installed_version": case "detect_installed_version": {
                    if (q.profile === "beta" && f.dirty) return null;
                    const version = q.profile === "beta" ? f.installed : "1.0.0.0";
                    // Model reads from disk returning after faster existence checks.
                    if (f.patches && q.profile === "beta") await new Promise(r => setTimeout(r,40));
                    return version;
                }
                case "get_beta_snapshot": return f.receipt;
                case "fetch_remote_version": return "1.0.0.0";
                case "exists":
                    if (q.profile === "beta" && f.missing) throw Error("Drive disconnected");
                    return q.profile !== "beta" || !f.fresh;
                case "has_profile_location": return !f.fresh;
                case "download_and_install":
                    f.installedAt = f.folder;
                    f.fresh = false;
                    // The signed setup may follow a newer channel after its
                    // installer was selected. Native reports the verified result.
                    f.installed = f.remote = "2.2.7.0";
                    f.receipt = f.snapshot = "102-1";
                    return { version: f.installed, snapshot: f.receipt };
                case "save_installed_version":
                    if (q.profile === "beta") f.savedVersion = q.version;
                    return null;
                case "resolve_install_folder": return q.path + "/Savage 2 CE - Beta";
                case "set_profile_location": f.folder = q.path; return null;
                case "get_install_path": case "get_download_location": case "get_profile_location": return f.folder ?? "/fixture";
                case "patch_update":
                    if (q.profile !== "beta" || !q.manifestUrl.endsWith((f.dirty || f.needsRepair ? "/102-1/" : "/101-1/") + "manifest.json")) throw Error("unexpected patch");
                    if (typeof q.taskId !== "string" || !q.taskId) throw Error("native cancellation requires task identity");
                    f.patches++;
                    if(f.needsRepair) f.dirty=true;
                    const success=await new Promise(resolve => { f.finish=(success=true) => resolve(success); });
                    if(!success) throw "CANCELLED";
                    f.installed = f.remote; f.receipt = f.snapshot; f.dirty = false; f.needsRepair=false;
                    return { repaired:["fixture"], skipped:[] };
                case "tauri": {
                    const m = q.message;
                    if (m.cmd === "openDialog") return "J:/Games";
                    if (m.cmd === "osType") return "Windows_NT";
                    if (m.cmd === "httpRequest") {
                        const url = m.options.url;
                        let data = {items:[], totalCount:0}, status = 200;
                        if (url.includes("/beta/release.json")) {
                            f.reads++;
                            data = {version:f.remote, snapshot:f.snapshot};
                            if (f.hold) {
                                f.hold = false;
                                await new Promise(resolve => { f.releaseOld = resolve; });
                            } else if (f.offline) status = 503;
                        }
                        return {url, status, headers:{}, rawHeaders:{}, data:JSON.stringify(data)};
                    }
                    if (m.cmd === "createClient" || m.cmd === "listen") return 1;
                    return null;
                }
                default: return null;
                }
            };
            window.__TAURI_IPC__ = q => { ipc(q).then(v => window["_"+q.callback](v), e => window["_"+q.error](String(e))); };
            new MutationObserver(() => {
                if (location.pathname.toLowerCase() !== "/s2/nightly") return;
                const name = [...document.querySelectorAll("#content button")].map(b => b.firstElementChild?.textContent.trim())
                    .find(n => /^(Play|Update)$/i.test(n));
                const label = name?.split(" ")[0];
                if (label && label !== f.labels.at(-1)) f.labels.push(label);
            }).observe(document, {subtree:true, childList:true, characterData:true});
        });
        await page.goto("http://localhost:17863/s2/nightly");
        const beta = prefix => page.getByRole("button",{name:new RegExp("^"+prefix+"(?:\\s+"+prefix+")?$","i")}).first();
        const read = key => page.evaluate(k => window.fixture[k],key);
        const tick = async () => {
            const prev = await read("reads");
            await page.evaluate(() => window.fixture.poll());
            await page.waitForFunction(n => window.fixture.reads > n, prev);
        };
        await beta("Update").waitFor({timeout:5000}).catch(async e => { console.error(await page.locator("body").innerText(), await page.evaluate(()=>window.fixture.reads)); throw e; });
        assert.equal(await read("reads"),1,"one observer for both Beta views");
        // Leave a stale pre-install response pending until AFTER update completion.
        await page.evaluate(() => { window.fixture.hold = true; window.fixture.poll(); });
        await page.waitForFunction(() => !!window.fixture.releaseOld);
        await beta("Update").click();
        await page.waitForFunction(() => !!window.fixture.finish);
        await page.evaluate(() => window.fixture.finish());
        await beta("Play").waitFor();
        assert.equal(new URL(page.url()).pathname, "/s2/nightly");
        assert.equal(await read("patches"),1);
        await page.evaluate(async () => {
            window.fixture.releaseOld();
            await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
        });
        assert.deepEqual(await read("labels"),["Update","Play"],"pre-update result was discarded");
        await tick();
        await beta("Play").waitFor();
        assert.deepEqual(await read("labels"),["Update","Play"]);

        // A failed read can't clear an existing decision. The next poll can retry.
        await page.evaluate(() => { window.fixture.snapshot="101-2"; window.fixture.offline=true; });
        await tick();
        await beta("Play").waitFor();
        await page.evaluate(() => { window.fixture.offline=false; });
        await tick();
        await beta("Update").waitFor();

        // Change tabs while an older same-version publication check is outstanding.
        await page.evaluate(() => { window.fixture.releaseOld = null; window.fixture.hold=true; window.fixture.poll(); });
        await page.waitForFunction(() => typeof window.fixture.releaseOld === "function" && !window.fixture.hold);
        await page.getByText("Legacy",{exact:true}).first().click();
        await page.locator('a[href="/S2/legacy"]').first().click();
        await beta("Play").waitFor();
        await page.evaluate(() => { window.fixture.snapshot = window.fixture.receipt; });
        await tick();
        await page.evaluate(() => window.fixture.releaseOld());
        const beforeSwitch = await read("reads");
        await page.locator('a[href="/S2/nightly"]').first().click();
        await beta("Play").waitFor();
        assert.equal(await read("reads"),beforeSwitch,"route views don't issue competing status reads");
        assert.deepEqual(await read("labels"),["Update","Play","Update","Play"]);
        // A failed drive read must leave a usable path back to another folder.
        await page.evaluate(() => { window.fixture.missing = true; window.fixture.poll(); });
        const retry = page.getByRole("button", {name:/check for updates/i}).first();
        await retry.waitFor({timeout:5000});
        await page.evaluate(() => { window.fixture.missing = false; });
        await retry.click();
        await beta("Play").waitFor({timeout:5000});
        await beta("Play").locator("..").locator("button[aria-haspopup=menu]").click();
        await page.getByRole("menuitem",{name:/change install location/i}).click();
        await page.waitForFunction(() => window.fixture.folder === "J:/Games/Savage 2 CE - Beta", null, {timeout:5000});
        await beta("Play").waitFor({timeout:5000});
        // Exercise the actual first-install dialog and queue after switching drives.
        await page.evaluate(() => {
            Object.assign(window.fixture, { fresh: true, folder: "C:/Games/Beta", receipt: null });
            window.fixture.poll();
        });
        const install = page.getByRole("button", {name:/^Install$/i}).first();
        await install.click({timeout:5000});
        const modal = page.getByRole("dialog");
        await modal.getByRole("button", {name:"C:/Games/Beta"}).click({timeout:5000});
        await modal.getByRole("button", {name:"J:/Games/Savage 2 CE - Beta"}).waitFor({timeout:5000});
        await modal.getByRole("button", {name:/^Okay(?:\s+Okay)?$/i}).click({timeout:5000});
        await beta("Play").waitFor({timeout:5000});
        assert.equal(await read("installedAt"), "J:/Games/Savage 2 CE - Beta");
        assert.equal(await read("savedVersion"), "2.2.7.0", "remember actual signed installed version, not the original selection");
        assert.equal(await read("receipt"), "102-1");

        // Model a durable marker left by a terminated GUI, where the new
        // executable already matches the latest version but other files do not.
        await page.evaluate(() => { window.fixture.dirty=true; window.fixture.offline=true; });
        await tick();
        await beta("Update").waitFor({timeout:5000});
        assert.equal(await beta("Play").count(),0,"offline interrupted install must not become Play");
        await page.evaluate(() => { window.fixture.offline=false; window.fixture.finish=null; });
        await tick();
        await beta("Update").click();
        await page.waitForFunction(() => !!window.fixture.finish);
        await page.evaluate(() => window.fixture.finish());
        await beta("Play").waitFor({timeout:5000});
        assert.equal(await read("dirty"),false);
        await page.waitForFunction(()=>window.fixture.trayPlay===true);
        // A repair started from Play can be cancelled after the native dirty
        // marker exists. Even when that local marker read fails, never enable
        // Play/tray Play until a later successful repair.
        await page.evaluate(() => { window.fixture.needsRepair=true; window.fixture.finish=null; });
        await beta("Play").locator("..").locator("button[aria-haspopup=menu]").click();
        await page.getByRole("menuitem",{name:/verify installation/i}).click();
        await page.waitForFunction(()=>!!window.fixture.finish);
        await page.evaluate(() => { window.fixture.recoveryReadFails=true; window.fixture.finish(false); });
        await beta("Update").waitFor({timeout:5000});
        await page.waitForFunction(()=>window.fixture.trayPlay===false);
        assert.equal(await beta("Play").count(),0);
        assert.equal(await read("launches")??0,0);
        await page.evaluate(() => { window.fixture.recoveryReadFails=false; window.fixture.finish=null; });
        await beta("Update").click();
        await page.waitForFunction(()=>!!window.fixture.finish);
        await page.evaluate(()=>window.fixture.finish());
        await beta("Play").waitFor({timeout:5000});
        await page.waitForFunction(()=>window.fixture.trayPlay===true);
        assert.deepEqual(pageErrors,[]);
    } finally { await browser.close(); }
});