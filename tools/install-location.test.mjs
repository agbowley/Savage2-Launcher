import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import ts from "typescript";

// Exercise the real first-install decision with the native bridge and modal stubbed.
const source = readFileSync(new URL("../src/dialogs/dialogUtil.ts", import.meta.url), "utf8");
const { outputText } = ts.transpileModule(source, {
    compilerOptions: { module: ts.ModuleKind.CommonJS, target: ts.ScriptTarget.ES2020 }
});
const external = "J:\\Games é\\Savage 2";

function fixture(profile, { saved, exists = false, choice = external, fail = false } = {}) {
    const initial = saved ?? "C:/Local/" + profile;
    const writes = [];
    let prompts = 0;
    const bridge = {
        async invoke(command, args) {
            assert.equal(args.profile, profile);
            switch (command) {
                case "get_profile_location": return initial;
                case "has_profile_location": return !!saved;
                case "exists": return exists;
                case "set_profile_location":
                    if (fail) throw new Error("Drive disconnected");
                    writes.push(args);
                    return;
                default: assert.fail(command);
            }
        },
        async createAndShowDialog(_, props) {
            assert.equal(props.path, initial);
            assert.equal(props.profile, profile);
            prompts++;
            return choice;
        }
    };
    const api = {};
    new Function("exports", "require", outputText)(api, () => bridge);
    return { run: () => api.showInstallFolderDialog(profile), writes, prompts: () => prompts };
}

for (const profile of ["latest", "beta", "legacy"]) {
    test(profile + " saves the actual chosen folder before continuing", async () => {
        const f = fixture(profile);
        assert.equal(await f.run(), external);
        assert.deepEqual(f.writes, [{ profile, path: external }]);
    });
}

test("saved locations and existing default installs skip the dialog", async () => {
    for (const options of [{ saved: external }, { exists: true }]) {
        const f = fixture("beta", options);
        assert.equal(await f.run(), options.saved ?? "C:/Local/beta");
        assert.equal(f.prompts(), 0);
        assert.deepEqual(f.writes, []);
    }
});

test("cancel or dismiss never saves or proceeds", async () => {
    for (const choice of ["cancel", null]) {
        const f = fixture("latest", { choice });
        assert.equal(await f.run(), null);
        assert.deepEqual(f.writes, []);
    }
});

test("a failed selection propagates instead of falling back to C", async () => {
    const f = fixture("latest", { fail: true });
    await assert.rejects(f.run(), /Drive disconnected/);
    assert.deepEqual(f.writes, []);
});
