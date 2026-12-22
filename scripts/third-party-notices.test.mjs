// node --test scripts/ (plain node, like the other build-script tests)
import { test } from "node:test";
import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, relative, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import {
	TITLE,
	licenceFiles,
	renderNotices,
	shippedCrates,
	shippedNpmPackages
} from "./third-party-notices.mjs";

const repoRoot = resolve(dirname(fileURLToPath(import.meta.url)), "..");

test("finds bundled C++ code's licences, not tests or source files", (t) => {
	const dir = mkdtempSync(join(tmpdir(), "notices-test-"));
	t.after(() => rmSync(dir, { recursive: true, force: true }));
	for (const file of [
		"LICENSE-MIT",
		"COPYING",
		"src/license.rs",
		"README.md",
		"llama.cpp/LICENSE",
		"llama.cpp/vendor/httplib/LICENSE.txt",
		"LICENSES/BSD-3-Clause.txt",
		"tests/data/LICENSE",
		"target/debug/LICENSE"
	]) {
		mkdirSync(dirname(join(dir, file)), { recursive: true });
		writeFileSync(join(dir, file), file);
	}
	assert.deepEqual(
		licenceFiles(dir)
			.map((path) => relative(dir, path))
			.sort(),
		[
			"COPYING",
			"LICENSE-MIT",
			"LICENSES/BSD-3-Clause.txt",
			"llama.cpp/LICENSE",
			"llama.cpp/vendor/httplib/LICENSE.txt"
		]
	);
});

test("the code the app vendors or embeds brings its licence", () => {
	const text = (path) => readFileSync(join(repoRoot, "src-tauri", path), "utf8");
	for (const vendored of ["transcribe-rs", "whisper-rs", "whisper-rs-sys"]) {
		assert.ok(
			licenceFiles(join(repoRoot, "src-tauri/vendor", vendored)).length > 0,
			`${vendored} has a licence file the notices pick up`
		);
	}
	assert.match(text("licenses/onnxruntime-LICENSE.txt"), /Microsoft Corporation/);
	assert.match(text("licenses/silero-vad-LICENSE.txt"), /Silero Team/);
});

test("only normal dependencies of the app count as shipped", () => {
	const dep = (pkg, kind) => ({ pkg, dep_kinds: [{ kind }] });
	const pkg = (id) => ({
		id,
		name: id,
		version: "1.0.0",
		license: "MIT",
		repository: null,
		manifest_path: `/crates/${id}/Cargo.toml`
	});
	const metadata = {
		packages: ["app", "lib", "transitive", "builder", "tester"].map(pkg),
		resolve: {
			root: "app",
			nodes: [
				{
					id: "app",
					deps: [dep("lib", null), dep("builder", "build"), dep("tester", "dev")]
				},
				{ id: "lib", deps: [dep("transitive", null)] },
				{ id: "transitive", deps: [] },
				{ id: "builder", deps: [] },
				{ id: "tester", deps: [] }
			]
		}
	};
	assert.deepEqual(
		shippedCrates(metadata).map(({ name, dir }) => [name, dir]),
		[
			["lib 1.0.0", "/crates/lib"],
			["transitive 1.0.0", "/crates/transitive"]
		]
	);
});

test("every installed version of an npm package is listed", () => {
	const listing = {
		MIT: [{ name: "react", versions: ["18.0.0", "19.0.0"], paths: ["/a", "/b"] }]
	};
	assert.deepEqual(
		shippedNpmPackages(listing).map(({ name, dir }) => [name, dir]),
		[
			["react 18.0.0", "/a"],
			["react 19.0.0", "/b"]
		]
	);
});

test("one copy of each text names everything it covers; missing texts are listed", () => {
	const component = (name, ...texts) => ({ name, licence: "MIT", url: "https://x", texts });
	const notices = renderNotices([
		component("zeta 1", { label: "", text: "Copyright A\r\nMIT" }),
		component("alpha 1", { label: "vendor/a", text: "Copyright A\nMIT\n" }),
		component("beta 1", { label: "", text: "Copyright B" }),
		component("bare 1")
	]);
	assert.ok(notices.startsWith(`${TITLE}\n`), "the app recognises the file by its first line");
	assert.equal(notices.split("Copyright A").length, 2);
	assert.match(notices, /alpha 1 \(vendor\/a\)\nzeta 1\n=+\n\nCopyright A\nMIT\n/);
	assert.match(notices, /include no text of it\n=+\n\nbare 1 - MIT - https:\/\/x/);
});

test("packaged builds generate the notices after the frontend they go into", () => {
	const config = JSON.parse(readFileSync(join(repoRoot, "src-tauri/tauri.conf.json"), "utf8"));
	assert.equal(
		config.build.beforeBuildCommand,
		"pnpm build && node scripts/third-party-notices.mjs"
	);
});
