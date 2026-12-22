// node --test scripts/ (plain node, like the other build-script tests)
//
// Runs scripts/check-macos-app.sh against stub `otool` and `plutil`
// binaries (the real ones exist only on macOS).
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const script = resolve(dirname(fileURLToPath(import.meta.url)), "check-macos-app.sh");
const SWIFT = "@rpath/libswift_Concurrency.dylib";
const RPATH =
	"Load command 40\n          cmd LC_RPATH\n      cmdsize 32\n         path /usr/lib/swift (offset 12)";

function run(
	t,
	{ load = SWIFT, rpath = RPATH, minos = "12.0", declared = "12.0", app, args = [] }
) {
	const root = mkdtempSync(join(tmpdir(), "check-macos-app-test-"));
	t.after(() => rmSync(root, { recursive: true, force: true }));
	const bin = join(root, "bin");
	const macos = join(root, "Some App.app/Contents/MacOS");
	mkdirSync(bin);
	mkdirSync(macos, { recursive: true });
	const stub = (path, body) =>
		writeFileSync(path, `#!/usr/bin/env bash\n${body}\n`, { mode: 0o755 });
	stub(join(macos, "brainstory"), app ?? "exec /bin/sleep 60");
	stub(
		join(bin, "plutil"),
		`case "$2" in CFBundleExecutable) echo brainstory;; LSMinimumSystemVersion) echo ${declared};; esac`
	);
	stub(
		join(bin, "otool"),
		`if [ "$1" = -L ]; then
printf '%s:\\n\\t%s (compatibility version 0.0.0)\\n' "$2" "${load}"
else
cat <<'OUT'
Load command 9
      cmd LC_BUILD_VERSION
    minos ${minos}
      sdk 26.0
${rpath}
OUT
fi`
	);
	// the script waits in one-second steps; the test need not
	stub(join(bin, "sleep"), "exec /bin/sleep 0.1");
	return spawnSync("bash", [script, join(root, "Some App.app"), ...args], {
		encoding: "utf8",
		env: { ...process.env, PATH: `${bin}:${process.env.PATH}` }
	});
}

test("an @rpath load with an LC_RPATH passes", (t) => {
	const { status, stderr, stdout } = run(t, {});
	assert.equal(status, 0, stderr);
	assert.match(stdout, /LC_RPATH: \/usr\/lib\/swift/);
});

test("the 0.11.1 defect - an @rpath load and no LC_RPATH - fails", (t) => {
	const { status, stderr } = run(t, { rpath: "" });
	assert.equal(status, 1);
	assert.match(stderr, /no LC_RPATH/);
});

test("absolute loads need no LC_RPATH", (t) => {
	const { status, stderr } = run(t, {
		load: "/usr/lib/swift/libswift_Concurrency.dylib",
		rpath: ""
	});
	assert.equal(status, 0, stderr);
});

test("the binary must target the macOS version Info.plist advertises", (t) => {
	const { status, stderr } = run(t, { minos: "11.0" });
	assert.equal(status, 1);
	assert.match(stderr, /needs macOS 11\.0 but Info\.plist says 12\.0/);
});

test("--launch fails when the app dies on start and passes when it stays up", (t) => {
	const dead = run(t, { app: "exit 134", args: ["--launch"] });
	assert.equal(dead.status, 1);
	assert.match(dead.stderr, /exited with status 134/);
	const alive = run(t, { args: ["--launch"] });
	assert.equal(alive.status, 0, alive.stderr);
	assert.match(alive.stdout, /stays up/);
});
