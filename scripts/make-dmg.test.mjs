// node --test scripts/ (plain node, like the other build-script tests)
//
// Runs a copy of scripts/make-dmg.sh in a throwaway tree against stub
// `codesign` and `hdiutil` binaries (the real ones exist only on macOS),
// to observe what the script signs and what it packages.
import { test } from "node:test";
import assert from "node:assert/strict";
import {
	copyFileSync,
	existsSync,
	mkdirSync,
	mkdtempSync,
	readFileSync,
	rmSync,
	writeFileSync
} from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const script = resolve(dirname(fileURLToPath(import.meta.url)), "make-dmg.sh");

function run(t, { sealed, name = "Brainstory", args = [] }) {
	const root = mkdtempSync(join(tmpdir(), "make-dmg-test-"));
	t.after(() => rmSync(root, { recursive: true, force: true }));
	mkdirSync(join(root, "scripts"));
	copyFileSync(script, join(root, "scripts/make-dmg.sh"));
	mkdirSync(join(root, "src-tauri"));
	writeFileSync(join(root, "src-tauri/tauri.conf.json"), JSON.stringify({ version: "9.8.7" }));
	const app = join(root, "src-tauri/target/release/bundle/macos", `${name}.app`);
	mkdirSync(join(app, "Contents/MacOS"), { recursive: true });
	writeFileSync(join(app, "Contents/MacOS/brainstory"), "binary");
	if (sealed) {
		mkdirSync(join(app, "Contents/_CodeSignature"));
		writeFileSync(join(app, "Contents/_CodeSignature/CodeResources"), "seal");
	}

	const bin = join(root, "bin");
	mkdirSync(bin);
	const log = join(root, "calls.log");
	// codesign --sign seals the bundle it is given, like the real one
	writeFileSync(
		join(bin, "codesign"),
		`#!/usr/bin/env bash
echo "codesign $*" >> "$CALL_LOG"
for last; do :; done
case " $* " in *" --sign "*) mkdir -p "$last/Contents/_CodeSignature"; echo adhoc > "$last/Contents/_CodeSignature/CodeResources";; esac
`,
		{ mode: 0o755 }
	);
	// hdiutil records whether the staged app it packages is sealed
	writeFileSync(
		join(bin, "hdiutil"),
		`#!/usr/bin/env bash
src=""; out=""
while [ $# -gt 0 ]; do
  case "$1" in -srcfolder) src="$2"; shift;; esac
  out="$1"; shift
done
if [ -f "$src"/*.app/Contents/_CodeSignature/CodeResources ]; then
  echo "hdiutil sealed=$(cat "$src"/*.app/Contents/_CodeSignature/CodeResources)" >> "$CALL_LOG"
else
  echo "hdiutil sealed=no" >> "$CALL_LOG"
fi
[ -L "$src/Applications" ] && echo "hdiutil applications-link" >> "$CALL_LOG"
echo dmg > "$out"
`,
		{ mode: 0o755 }
	);
	const result = spawnSync("bash", [join(root, "scripts/make-dmg.sh"), ...args], {
		encoding: "utf8",
		env: { ...process.env, CALL_LOG: log, PATH: `${bin}:${process.env.PATH}` }
	});
	return {
		result,
		app,
		calls: existsSync(log) ? readFileSync(log, "utf8").split("\n").filter(Boolean) : [],
		dmgDir: join(root, "src-tauri/target/release/bundle/dmg"),
		dmg: join(root, "src-tauri/target/release/bundle/dmg/Brainstory_9.8.7_aarch64.dmg")
	};
}

test("an unsigned bundle is ad-hoc sealed in the DMG, and left as built on disk", (t) => {
	const { result, app, calls, dmg } = run(t, { sealed: false });
	assert.equal(result.status, 0, result.stderr);
	const signs = calls.filter((c) => c.startsWith("codesign --force --deep --sign - "));
	assert.equal(signs.length, 1, `one ad-hoc signing call, got: ${calls.join(" | ")}`);
	assert.ok(signs[0].endsWith("/Brainstory.app"));
	assert.ok(
		!signs[0].includes("/src-tauri/target/"),
		"the staged copy is signed, not the bundle the updater archive was made from"
	);
	assert.ok(
		calls.some((c) => c.startsWith("codesign --verify --deep --strict ")),
		"the seal is verified before packaging"
	);
	assert.ok(calls.indexOf("hdiutil sealed=adhoc") > calls.indexOf(signs[0]));
	assert.ok(calls.includes("hdiutil applications-link"));
	assert.equal(existsSync(join(app, "Contents/_CodeSignature")), false);
	assert.ok(existsSync(dmg), "the DMG is named after the committed version");
});

test("a bundle that already carries a signature is packaged untouched", (t) => {
	const { result, calls } = run(t, { sealed: true });
	assert.equal(result.status, 0, result.stderr);
	assert.deepEqual(
		calls.filter((c) => c.startsWith("codesign")),
		[],
		"a real (Developer ID) signature must never be replaced by an ad-hoc one"
	);
	assert.ok(calls.includes("hdiutil sealed=seal"));
});

test("a product name packages that app, in a DMG named after it", (t) => {
	const { result, dmgDir } = run(t, {
		sealed: false,
		name: "Brainstory Nightly",
		args: ["Brainstory Nightly"]
	});
	assert.equal(result.status, 0, result.stderr);
	assert.ok(existsSync(join(dmgDir, "Brainstory-Nightly_9.8.7_aarch64.dmg")));
});
