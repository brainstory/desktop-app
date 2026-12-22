// node --test scripts/ (plain node, like the other build-script tests)
//
// Runs the hooks of e2e/wdio.conf.mjs the way @wdio/cli does, with stub
// `pgrep` and `tauri-driver` binaries: the real run needs a debug build.
import { test } from "node:test";
import assert from "node:assert/strict";
import { existsSync, mkdirSync, mkdtempSync, readdirSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const root = resolve(dirname(fileURLToPath(import.meta.url)), "..");

// @wdio/cli's runLauncherHook: an exception from a config hook is logged
// and the run goes on
const launcher = `
const { config } = await import(${JSON.stringify(join(root, "e2e/wdio.conf.mjs"))});
try {
	await config.onPrepare();
} catch (e) {
	console.error("Error in hook: " + e.stack);
}
console.log("SPECS RUN with " + process.env.XDG_DATA_HOME);
config.onComplete(Number(process.env.SPEC_EXIT));
`;

function run(t, { running, specExit = 0 }) {
	const dir = mkdtempSync(join(tmpdir(), "e2e-config-test-"));
	t.after(() => rmSync(dir, { recursive: true, force: true }));
	const bin = join(dir, "bin");
	const tmp = join(dir, "tmp");
	mkdirSync(bin);
	mkdirSync(tmp);
	const stub = (name, body) =>
		writeFileSync(join(bin, name), `#!/bin/sh\n${body}\n`, { mode: 0o755 });
	stub("pgrep", running ? "echo 4242" : "exit 1");
	stub("tauri-driver", "exit 0");
	const env = { ...process.env, TMPDIR: tmp, SPEC_EXIT: String(specExit) };
	delete env.E2E_KEEP_DATA;
	delete env.XDG_DATA_HOME;
	const result = spawnSync(process.execPath, ["--input-type=module", "-e", launcher], {
		encoding: "utf8",
		env: { ...env, PATH: `${bin}:${process.env.PATH}` }
	});
	return { ...result, tmp, kept: readdirSync(tmp) };
}

test("a running Brainstory stops the e2e run before any spec", (t) => {
	const { status, stdout, stderr, kept } = run(t, { running: true });
	assert.equal(status, 1);
	assert.match(stderr, /already running \(pid 4242\)/);
	assert.doesNotMatch(stdout, /SPECS RUN/);
	assert.deepEqual(kept, [], "nothing to inspect, so no temp dir stays behind");
});

test("the data dir is redirected, removed on success and kept on failure", (t) => {
	const passed = run(t, { running: false });
	assert.equal(passed.status, 0, passed.stderr);
	assert.ok(passed.stdout.includes(`SPECS RUN with ${passed.tmp}/brainstory-e2e-`));
	assert.deepEqual(passed.kept, []);

	const failed = run(t, { running: false, specExit: 1 });
	assert.equal(failed.kept.length, 1);
	assert.match(failed.kept[0], /^brainstory-e2e-/);
	assert.ok(existsSync(join(failed.tmp, failed.kept[0])));
});
