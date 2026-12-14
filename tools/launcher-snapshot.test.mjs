import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";

// The lint runner uses Node 20. Load just the resolver in memory.
const source = readFileSync(new URL("../src/utils/launcherSnapshot.ts", import.meta.url), "utf8");
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ES2020, target: ts.ScriptTarget.ES2020 } });
const { launcherTarget, newerSnapshot } = await import("data:text/javascript;base64," + Buffer.from(outputText).toString("base64"));
const descriptor = (snapshot) => ({ ok: true, status: 200, data: JSON.stringify({ snapshot, version: "2.2.5.23" }) });

for (const channel of ["latest", "beta"]) {
    for (const [platform, installer] of [["wb6/i686", "Savage2CEInstall.exe"], ["lr1/x86_64", "Savage2CE.tar.gz"]]) {
        test(`${platform} ${channel} pins both downloads across a same-version republish`, async () => {
            const origin = `https://fixture.invalid/${platform}`;
            const live = `${origin}/${channel}`;
            let attempt = 0;
            const select = () => launcherTarget(live + "/manifest.json", live + "/" + installer,
                async () => descriptor("456-" + ++attempt));
            const first = await select();
            const second = await select();
            assert.equal(first.version, second.version);
            for (const [target, id] of [[first, "456-1"], [second, "456-2"]]) {
                const root = `${origin}/releases/${channel}/${id}/`;
                assert.equal(target.snapshot, id);
                assert.equal(target.manifestUrl, root + "manifest.json");
                assert.equal(target.downloadUrl, root + installer);
                assert.equal(new URL("files/savage2", target.manifestUrl).href, root + "files/savage2");
            }
            assert.equal(attempt, 2);
        });
    }
}

test("legacy installers and channels without a descriptor use their original URLs", async () => {
    for (const [channel, reader] of [["legacy", undefined], ["latest", async () => ({ ok: false, status: 404 })]]) {
        const manifestUrl = `https://fixture.invalid/wb6/i686/${channel}/manifest.json`;
        const downloadUrl = new URL("original-installer.exe", manifestUrl).href;
        assert.deepEqual(await launcherTarget(manifestUrl, downloadUrl, reader), { manifestUrl, downloadUrl, version: null, snapshot: null });
    }
});

test("discovery errors and malformed snapshot identities fail before queueing", async () => {
    const manifest = "https://fixture.invalid/wb6/i686/latest/manifest.json";
    const installer = new URL("Savage2CEInstall.exe", manifest).href;
    for (const read of [
        async () => { throw new Error("offline"); },
        async () => ({ ok: false, status: 503 }),
        async () => ({ ok: true, status: 200, data: "{}" }),
        async () => descriptor("../beta"),
        async () => ({ ok: true, status: 200, data: '{"snapshot":"1-1","version":"unknown"}' }),
    ]) {
        await assert.rejects(() => launcherTarget(manifest, installer, read));
    }
});

test("same-version beta refresh compares run and attempt numerically", () => {
    assert.equal(newerSnapshot("99-10", "100-1"), true);
    assert.equal(newerSnapshot("100-9", "100-10"), true);
    assert.equal(newerSnapshot("9007199254740992-1", "9007199254740993-1"), true);
    for (const remote of [null, "99-100", "100-9", "100-10", "101-0", "../bad"]) {
        assert.equal(newerSnapshot("100-10", remote), false);
    }
    assert.equal(newerSnapshot(null, "100-10"), false);
});

test("missing beta discovery cannot queue a mutable installer or manifest", async () => {
    const root = "https://fixture.invalid/wb6/i686/beta/";
    for (const reader of [undefined, async () => ({ ok: false, status: 404 })]) {
        await assert.rejects(() => launcherTarget(root + "manifest.json", root + "Savage2CEInstall.exe", reader));
    }
});

test("the live server's HTML 200 fallback preserves only stable channel URLs", async () => {
    for (const platform of ["wb6/i686", "lr1/x86_64"]) {
        for (const channel of ["latest", "beta"]) {
            const root = `https://fixture.invalid/${platform}/${channel}/`;
            const manifestUrl = root + "manifest.json";
            const downloadUrl = root + (platform === "wb6/i686" ? "Savage2CEInstall.exe" : "Savage2CE.tar.gz");
            const read = async () => ({ ok: true, status: 200,
                data: '<html xmlns="http://www.w3.org/1999/xhtml">\n<head><title>Hello!</title></head></html>' });
            const selection = launcherTarget(manifestUrl, downloadUrl, read);
            if (channel === "beta") await assert.rejects(selection);
            else assert.deepEqual(await selection, { manifestUrl, downloadUrl, version: null, snapshot: null });
        }
    }
});
