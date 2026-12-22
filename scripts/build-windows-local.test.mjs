// node --test scripts/ (plain node, like the other build-script tests)
//
// Runs scripts/build-windows-local.sh against stub `brew` and `pnpm`
// binaries: the script itself only works on a Mac with cargo-xwin, but
// what it passes to the build, and what it lets the build see, can be
// observed anywhere.
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { spawnSync } from "node:child_process";
import { fileURLToPath } from "node:url";

const script = resolve(dirname(fileURLToPath(import.meta.url)), "build-windows-local.sh");

function run(t, { pnpmExit = 0, cwd, redistDir } = {}) {
	const dir = mkdtempSync(join(tmpdir(), "build-windows-local-test-"));
	t.after(() => rmSync(dir, { recursive: true, force: true }));
	const bin = join(dir, "bin");
	const home = join(dir, "home");
	mkdirSync(bin);
	// a maintainer's machine: the unencrypted release key is on disk
	mkdirSync(join(home, ".tauri"), { recursive: true });
	writeFileSync(join(home, ".tauri", "brainstory.key"), "RELEASE-KEY-MATERIAL");
	writeFileSync(join(bin, "brew"), `#!/usr/bin/env bash\necho "${dir}/brew-prefix"\n`, {
		mode: 0o755
	});
	writeFileSync(
		join(bin, "pnpm"),
		`#!/usr/bin/env bash
echo run >> "$CALLS"
printf '%s\\n' "$@" > "$ARGS"
env > "$ENVDUMP"
exit "$PNPM_EXIT"
`,
		{ mode: 0o755 }
	);
	const files = {
		CALLS: join(dir, "calls"),
		ARGS: join(dir, "args"),
		ENVDUMP: join(dir, "env")
	};
	const env = { ...process.env };
	for (const name of Object.keys(env)) if (name.startsWith("TAURI_SIGNING")) delete env[name];
	delete env.RUSTFLAGS;
	delete env.VCTOOLS_REDIST_DIR;
	if (redistDir) env.VCTOOLS_REDIST_DIR = redistDir;
	const result = spawnSync("bash", [script], {
		cwd: cwd ?? dir,
		encoding: "utf8",
		env: {
			...env,
			...files,
			HOME: home,
			PNPM_EXIT: String(pnpmExit),
			PATH: `${bin}:${process.env.PATH}`
		}
	});
	const read = (path) => {
		try {
			return readFileSync(path, "utf8");
		} catch {
			return "";
		}
	};
	return {
		result,
		calls: read(files.CALLS).split("\n").filter(Boolean).length,
		args: read(files.ARGS).split("\n").filter(Boolean),
		env: read(files.ENVDUMP)
	};
}

test("builds once, unsigned, for the Windows target", (t) => {
	const { result, calls, args } = run(t);
	assert.equal(result.status, 0, result.stderr);
	assert.equal(calls, 1, "one build, not a throwaway pass followed by a second full build");
	assert.deepEqual(args, [
		"tauri",
		"build",
		"--runner",
		"cargo-xwin",
		"--target",
		"x86_64-pc-windows-msvc",
		"--bundles",
		"nsis",
		"--no-sign",
		"--config",
		'{"bundle":{"windows":{"bundleVCRuntime":false}}}'
	]);
});

test("the VC++ runtime is bundled when the maintainer has a copy of it", (t) => {
	const { result, args } = run(t, { redistDir: "/opt/msvc redist" });
	assert.equal(result.status, 0, result.stderr);
	assert.equal(args.at(-1), "--no-sign", "the committed bundleVCRuntime setting applies");
});

test("a failing build fails the script instead of being called expected", (t) => {
	const { result, calls } = run(t, { pnpmExit: 42 });
	assert.equal(result.status, 42, "the build's exit status is the script's");
	assert.equal(calls, 1, "no second build after a failure");
	assert.doesNotMatch(result.stdout + result.stderr, /expected/i);
});

test("the build never sees the release signing key, even when it is on disk", (t) => {
	const { result, env } = run(t);
	assert.equal(result.status, 0, result.stderr);
	assert.ok(env.length > 0, "the stub recorded the build environment");
	assert.doesNotMatch(env, /TAURI_SIGNING/);
	assert.doesNotMatch(env, /RELEASE-KEY-MATERIAL/);
});

test("duplicate symbols are not tolerated: a second ggml must fail the link", (t) => {
	const { result, env } = run(t);
	assert.equal(result.status, 0, result.stderr);
	assert.doesNotMatch(env, /FORCE:MULTIPLE/i);
	for (const config of ["../.cargo/config.toml", "../src-tauri/.cargo/config.toml"]) {
		const flags = readFileSync(resolve(dirname(script), config), "utf8")
			.split("\n")
			.filter((line) => !line.trim().startsWith("#"))
			.join("\n");
		assert.doesNotMatch(flags, /FORCE:MULTIPLE|allow-multiple-definition/i, config);
	}
});
