import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import test from "node:test";
import ts from "typescript";

// The lint runner uses Node 20. Load just the resolver in memory.
const source = readFileSync(new URL("../src/utils/launcherSnapshot.ts", import.meta.url), "utf8");
const { outputText } = ts.transpileModule(source, { compilerOptions: { module: ts.ModuleKind.ES2020, target: ts.ScriptTarget.ES2020 } });
const { launcherTarget } = await import("data:text/javascript;base64," + Buffer.from(outputText).toString("base64"));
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
                assert.equal(target.manifestUrl, root + "manifest.json");
                assert.equal(target.downloadUrl, root + installer);
                assert.equal(new URL("files/savage2", target.manifestUrl).href, root + "files/savage2");
            }
            assert.equal(attempt, 2);
        });
    }
}

test("legacy installers and channels without a descriptor use their original URLs", async () => {
    for (const [channel, reader] of [["legacy", undefined], ["beta", async () => ({ ok: false, status: 404 })]]) {
        const manifestUrl = `https://fixture.invalid/wb6/i686/${channel}/manifest.json`;
        const downloadUrl = new URL("original-installer.exe", manifestUrl).href;
        assert.deepEqual(await launcherTarget(manifestUrl, downloadUrl, reader), { manifestUrl, downloadUrl, version: null });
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
