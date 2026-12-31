// Run against the production frontend with a mocked native transport.
import assert from "node:assert/strict";
import { readFile } from "node:fs/promises";
import test from "node:test";
import { chromium } from "playwright-core";

test("open launcher discovers stable, beta and launcher updates automatically, once per release", async () => {
    const browser = await chromium.launch();
    try {
        const page = await browser.newPage({ locale: "en-GB" });
        page.setDefaultTimeout(6000);
        const errors = [];
        page.on("pageerror", e => errors.push(e.message));
        await page.route("**/*", async route => {
            const url = new URL(route.request().url());
            if (url.origin !== "http://localhost:17863") return route.abort();
            if (!url.pathname.startsWith("/assets/") && url.pathname.includes(".")) return route.abort();
            const asset = url.pathname.startsWith("/assets/") ? url.pathname.slice(1) : "index.html";
            const contentType = { html:"text/html", js:"application/javascript", css:"text/css", png:"image/png", webp:"image/webp" }[asset.split(".").pop()];
            await route.fulfill({ body: await readFile(new URL("../dist/" + asset, import.meta.url)), contentType });
        });
        await page.addInitScript(() => {
            window.__TAURI_METADATA__ = { __currentWindow: {label:"main"}, __windows:[{label:"main"}] };
            const f = window.fixture = {
                stableInstalled:"2.2.6.1", stable:"2.2.6.1", betaInstalled:"2.2.6.20", beta:"2.2.6.20",
                snapshot:"100-1", receipt:"100-1", launcher:null, stableReads:0,betaReads:0,launcherReads:0,
                fail:false, visible:true, minimized:false, nativeNotices:[], patches:0, launcherInstalls:0, headers:null,
                ...(JSON.parse(sessionStorage.getItem("fixture-versions") ?? "{}")),
            };
            const timers = new Map(), set = window.setInterval.bind(window), clear = window.clearInterval.bind(window);
            window.setInterval = (cb, duration, ...args) => {
                if (duration !== 60000 && duration !== 900000) return set(cb,duration,...args);
                timers.set(cb,duration); return cb;
            };
            window.clearInterval = id => { if (!timers.delete(id)) clear(id); };
            f.poll = () => { for (const [cb, duration] of timers) if (duration === 60000) cb(); };
            const events = new Map();
            let eventId = 0;
            f.event = (name, payload) => {
                for (const [id, e] of events) if (e.event === name) window["_"+e.handler]({event:name,id,payload});
            };
            const ipc = async q => {
                switch(q.cmd) {
                case "get_installed_version": case "detect_installed_version":
                    return q.profile === "beta" ? f.betaInstalled : q.profile === "latest" ? f.stableInstalled : "2.1.1.1";
                case "get_beta_snapshot": return f.receipt;
                case "fetch_remote_version":
                    if (q.versionUrl.includes("/latest/")) {
                        f.stableReads++;
                        if (f.fail) throw Error("HTTP 503");
                        return f.stable;
                    }
                    return "2.1.1.1";
                case "check_launcher_update":
                    f.launcherReads++;
                    if (f.fail) throw Error("HTTP 503");
                    return f.launcher;
                case "install_launcher_update": f.launcherInstalls++; return null;
                case "show_notification": f.nativeNotices.push(q.body); return null;
                case "exists": case "has_profile_location": return true;
                case "get_install_path": case "get_download_location": case "get_profile_location": return "/fixture";
                case "patch_update":
                    f.patches++;
                    if (!q.manifestUrl.includes("/101-2/manifest.json")) throw Error("Unexpected patch snapshot");
                    await new Promise(resolve => { f.finishPatch = resolve; });
                    f.betaInstalled=f.beta; f.receipt=f.snapshot;
                    return { repaired:["fixture"], skipped:[] };
                case "tauri": {
                    const m=q.message;
                    if (m.cmd === "osType") return "Windows_NT";
                    if (m.cmd === "getAppVersion") return "1.2.15";
                    if (m.cmd === "manage" && m.data?.cmd?.type === "isVisible") return f.visible;
                    if (m.cmd === "manage" && m.data?.cmd?.type === "isMinimized") return f.minimized;
                    if (m.cmd === "listen") { events.set(++eventId,m); return eventId; }
                    if (m.cmd === "unlisten") { events.delete(m.eventId); return null; }
                    if (m.cmd === "createClient") return 1;
                    if (m.cmd === "httpRequest") {
                        const url=m.options.url;
                        if (url.includes("/beta/release.json")) {
                            f.betaReads++;
                            f.headers=m.options.headers;
                            return {url,status:f.fail?503:200,headers:{},rawHeaders:{},
                                data:JSON.stringify({version:f.beta,snapshot:f.snapshot})};
                        }
                        return {url,status:200,headers:{},rawHeaders:{},data:JSON.stringify({items:[],totalCount:0})};
                    }
                    return null;
                }
                default: return null;
                }
            };
            window.__TAURI_IPC__ = q => { ipc(q).then(v => window["_"+q.callback](v), e => window["_"+q.error](String(e))); };
        });
        const notice = channel => page.locator('[data-update-channel="'+channel+'"]');
        const badge = channel => page.locator('a[href="/S2/'+channel+'"] [data-status]').first();
        const read = key => page.evaluate(k => window.fixture[k],key);
        const poll = async () => {
            const expected=(await read("stableReads"))+1;
            await page.evaluate(() => window.fixture.poll());
            await page.waitForFunction(n=>window.fixture.stableReads>=n,expected);
        };
        const settled=async()=>page.evaluate(()=>new Promise(r=>requestAnimationFrame(()=>requestAnimationFrame(r))));
        await page.goto("http://localhost:17863/s2/stable");
        await page.waitForFunction(()=>window.fixture.stableReads && window.fixture.betaReads && window.fixture.launcherReads);
        await badge("stable").waitFor();
        await page.getByText("Loading...", {exact:true}).waitFor({state:"hidden"});
        assert.equal(await notice("stable").count(),0);
        await page.evaluate(()=>Object.assign(window.fixture,{stable:"2.2.6.2",beta:"2.2.7.0",snapshot:"101-1",launcher:"1.2.16"}));
        await poll();
        for(const channel of ["stable","nightly","launcher"]) await notice(channel).waitFor();
        assert.match(await notice("stable").innerText(),/2\.2\.6\.2/);
        assert.match(await notice("nightly").innerText(),/2\.2\.7\.0/);
        assert.match(await notice("launcher").innerText(),/1\.2\.16/);
        await page.locator('div[class*="credits_update"]').waitFor();
        assert.equal(await badge("stable").getAttribute("data-status"),"update-available");
        assert.equal(await badge("nightly").getAttribute("data-status"),"update-available");
        assert.equal(new URL(page.url()).pathname,"/s2/stable");
        assert.equal(await read("launcherInstalls"),0);
        assert.equal(await read("patches"),0);
        assert.equal((await read("nativeNotices")).length,0,"open launcher uses visible in-app notices");
        if (process.env.S2_UPDATE_NOTICE_SCREENSHOT) {
            await page.screenshot({path:process.env.S2_UPDATE_NOTICE_SCREENSHOT});
        }
        assert.ok(Object.entries(await read("headers")).some(([k,v])=>k.toLowerCase()==="cache-control" && v==="no-cache"));
        for(const channel of ["stable","nightly","launcher"]) {
            await notice(channel).getByRole("button",{name:"Close"}).click();
        }
        await poll(); await settled();
        assert.equal(await page.locator("[data-update-channel]").count(),0,"no repeated notice");
        await page.evaluate(()=>{ window.fixture.fail=true; });
        await poll(); await settled();
        assert.equal(await badge("stable").getAttribute("data-status"),"update-available");
        assert.equal(await badge("nightly").getAttribute("data-status"),"update-available");
        await page.locator('div[class*="credits_update"]').waitFor();
        // Focus and visibility events are coalesced and refresh without a timer tick.
        await page.evaluate(()=>Object.assign(window.fixture,{fail:false,snapshot:"101-2"}));
        await page.waitForTimeout(1100);
        const before=await read("stableReads");
        await page.evaluate(()=>{
            window.fixture.event("tauri://focus",null);
            window.dispatchEvent(new Event("focus"));
            document.dispatchEvent(new Event("visibilitychange"));
            window.dispatchEvent(new Event("online"));
        });
        await notice("nightly").waitFor();
        assert.equal(await read("stableReads"),before+1);
        await notice("nightly").getByRole("button",{name:"Close"}).click();
        // Persist dedupe across a restart even while the update remains available.
        await page.evaluate(()=>{
            const {stable,beta,snapshot,launcher}=window.fixture;
            sessionStorage.setItem("fixture-versions", JSON.stringify({stable,beta,snapshot,launcher}));
        });
        await page.reload();
        await page.locator('div[class*="credits_update"]').waitFor();
        await page.waitForFunction(()=>document.querySelectorAll('[data-status="update-available"]').length===2);
        assert.equal(await page.locator("[data-update-channel]").count(),0);
        // A real update uses its pinned snapshot. Polling does not restart it,
        // change the selected channel or silently install launcher updates.
        await page.locator('a[href="/S2/nightly"]').click();
        await page.getByRole("button",{name:/^Update(?:\s+Update)?$/i}).first().click();
        await page.waitForFunction(()=>!!window.fixture.finishPatch);
        const betaReads=await read("betaReads");
        await poll(); await settled();
        assert.equal(await read("betaReads"),betaReads);
        assert.equal(await read("patches"),1);
        assert.equal(new URL(page.url()).pathname.toLowerCase(),"/s2/nightly");
        await page.evaluate(()=>window.fixture.finishPatch());
        await page.getByRole("button",{name:/^Play(?:\s+Play)?$/i}).first().waitFor();
        assert.equal(await read("patches"),1);
        // A minimized launcher uses native OS notifications for new releases.
        await page.evaluate(()=>Object.assign(window.fixture,{visible:false,stable:"2.2.6.3",launcher:"1.2.17"}));
        await poll();
        await page.waitForFunction(()=>window.fixture.nativeNotices.length===2);
        const nativeNotices=await read("nativeNotices");
        assert.ok(nativeNotices.some(body=>body.includes("2.2.6.3")));
        assert.ok(nativeNotices.some(body=>body.includes("1.2.17")));
        await poll(); await settled();
        assert.equal((await read("nativeNotices")).length,2);
        // A minimized desktop window may still report isVisible=true.
        await page.evaluate(()=>Object.assign(window.fixture,{visible:true,minimized:true,stable:"2.2.6.4"}));
        await poll();
        await page.waitForFunction(()=>window.fixture.nativeNotices.length===3);
        assert.ok((await read("nativeNotices"))[2].includes("2.2.6.4"));
        // The existing tray toggle suppresses both native and visible notices;
        // it does not prevent availability badges from updating.
        await page.evaluate(()=>{
            window.fixture.event("notifications-toggled",false);
            Object.assign(window.fixture,{visible:true,minimized:false,stable:"2.2.6.5",launcher:"1.2.18"});
        });
        await poll(); await settled();
        assert.equal(await page.locator("[data-update-channel]").count(),0);
        assert.equal((await read("nativeNotices")).length,3);
        assert.equal(await badge("stable").getAttribute("data-status"),"update-available");
        await page.evaluate(()=>window.fixture.event("notifications-toggled",true));
        await poll();
        await notice("stable").waitFor();
        await notice("launcher").waitFor();
        assert.match(await notice("stable").innerText(),/2\.2\.6\.5/);
        assert.match(await notice("launcher").innerText(),/1\.2\.18/);
        assert.equal((await read("nativeNotices")).length,3);
        assert.deepEqual(errors,[]);
    } finally { await browser.close(); }
});
