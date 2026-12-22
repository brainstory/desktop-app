// node --test scripts/ (plain node, like the other build-script tests)
//
// Runs scripts/engines-changed.sh in a throwaway repository: CI trusts its
// answer to decide whether whisper.cpp and llama.cpp are really run.
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const script = resolve(dirname(fileURLToPath(import.meta.url)), "engines-changed.sh");

const FILES = {
	"src-tauri/Cargo.toml":
		'[package]\nversion = "1.0.0"\n[dependencies]\nserde = "1"\nllama-cpp-sys-2 = "=0.1.1"\nwhisper-rs = "=0.16.0"\n',
	"src-tauri/Cargo.lock":
		'[[package]]\nname = "llama-cpp-sys-2"\nversion = "0.1.1"\nsource = "registry"\nchecksum = "aa"\n\n[[package]]\nname = "serde"\nversion = "1.0.0"\n',
	"src-tauri/vendor/whisper-rs-sys/build.rs": "fn main() {}\n",
	"src/app.ts": "export {};\n"
};

/** a repository whose base commit holds FILES and whose HEAD adds `changes` */
function run(t, changes, { base, env = {} } = {}) {
	const root = mkdtempSync(join(tmpdir(), "engines-changed-test-"));
	t.after(() => rmSync(root, { recursive: true, force: true }));
	const git = (...args) => {
		const result = spawnSync(
			"git",
			["-c", "user.name=t", "-c", "user.email=t@example.com", ...args],
			{ cwd: root, encoding: "utf8" }
		);
		assert.equal(result.status, 0, result.stderr);
		return result.stdout.trim();
	};
	const commit = (files) => {
		for (const [path, text] of Object.entries(files)) {
			mkdirSync(dirname(join(root, path)), { recursive: true });
			writeFileSync(join(root, path), text);
		}
		git("add", "-A");
		git("-c", "commit.gpgsign=false", "commit", "-q", "-m", "x");
		return git("rev-parse", "HEAD");
	};
	git("init", "-q");
	const start = commit(FILES);
	commit(changes);
	const { status, stdout, stderr } = spawnSync("bash", [script, base ?? start], {
		cwd: root,
		encoding: "utf8",
		env: { ...process.env, GITHUB_REF_TYPE: "branch", GITHUB_EVENT_NAME: "push", ...env }
	});
	assert.equal(status, 0, stderr);
	return stdout.trim();
}

const edited = (path, from, to) => ({ [path]: FILES[path].replace(from, to) });

test("a change to a vendored engine crate runs the engines", (t) => {
	const changes = { "src-tauri/vendor/whisper-rs-sys/build.rs": "fn main() { panic!() }\n" };
	assert.equal(run(t, changes), "run=true");
});

test("an engine pin in either cargo file runs the engines", (t) => {
	assert.equal(run(t, edited("src-tauri/Cargo.toml", "=0.1.1", "=0.1.2")), "run=true");
	assert.equal(run(t, edited("src-tauri/Cargo.lock", "0.1.1", "0.1.2")), "run=true");
});

test("a release bump, another dependency or app code does not", (t) => {
	assert.equal(run(t, edited("src-tauri/Cargo.toml", "1.0.0", "1.0.1")), "run=false");
	assert.equal(run(t, edited("src-tauri/Cargo.lock", '"1.0.0"', '"1.0.9"')), "run=false");
	assert.equal(run(t, { "src/app.ts": "export const a = 1;\n" }), "run=false");
});

test("a release tag always runs them, the weekly schedule never", (t) => {
	const changes = { "src/app.ts": "export const a = 1;\n" };
	assert.equal(run(t, changes, { env: { GITHUB_REF_TYPE: "tag" } }), "run=true");
	assert.equal(
		run(t, changes, { base: "", env: { GITHUB_EVENT_NAME: "schedule" } }),
		"run=false"
	);
});

test("an unknown base commit runs them", (t) => {
	const changes = { "src/app.ts": "export const a = 1;\n" };
	assert.equal(run(t, changes, { base: "0".repeat(40) }), "run=true");
	assert.equal(run(t, changes, { base: "" }), "run=true");
});
