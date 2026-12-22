// node --test scripts/ (plain node, like the other build-script tests)
//
// Text-level guards over .github/workflows/*.yml for mistakes that keep a
// workflow green while its check does nothing. Each one shipped once.
import { test } from "node:test";
import assert from "node:assert/strict";
import { readdirSync, readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const workflowDir = resolve(dirname(fileURLToPath(import.meta.url)), "../.github/workflows");
const workflows = readdirSync(workflowDir)
	.filter((name) => name.endsWith(".yml"))
	.map((name) => ({ name, text: readFileSync(join(workflowDir, name), "utf8") }));

/** command lines only: comments may quote the patterns they warn about */
const commandLines = (text) =>
	text
		.split("\n")
		.map((line, index) => ({ line, number: index + 1 }))
		.filter(({ line }) => !line.trim().startsWith("#"));

test("the workflow files are found", () => {
	assert.deepEqual(workflows.map((w) => w.name).sort(), ["ci.yml", "nightly.yml", "release.yml"]);
});

test("pnpm audit never runs with --ignore, which records the ID and exits 0", () => {
	const audits = [];
	for (const { name, text } of workflows) {
		for (const { line, number } of commandLines(text)) {
			if (!/\bpnpm audit\b/.test(line) || /^\s*- name:/.test(line)) continue;
			audits.push(`${name}:${number}`);
			assert.doesNotMatch(
				line,
				/--ignore\b/,
				`${name}:${number}: 'pnpm audit --ignore <id>' writes the ID to pnpm-workspace.yaml and exits 0 regardless of other advisories; list ignored IDs in auditConfig.ignoreGhsas instead`
			);
			assert.match(line, /--audit-level=high\b/, `${name}:${number} gates on high and above`);
		}
	}
	// the root workspace and the separate e2e workspace
	assert.equal(audits.length, 2, `expected two pnpm audit gates, found ${audits.join(", ")}`);
	const ignored = readFileSync(join(workflowDir, "../../pnpm-workspace.yaml"), "utf8");
	assert.match(ignored, /ignoreGhsas:/, "the ignore list lives in pnpm-workspace.yaml");
});

test("apt-get timeouts run as root, where they can actually kill apt-get", () => {
	let aptCalls = 0;
	for (const { name, text } of workflows) {
		for (const { line, number } of commandLines(text)) {
			if (!/\bapt-get\b/.test(line) || /^\s*echo\b/.test(line)) continue;
			aptCalls += 1;
			// an unprivileged `timeout` gets EPERM signalling sudo's root child
			assert.doesNotMatch(
				line,
				/\btimeout\b[^|;&]*\bsudo\b/,
				`${name}:${number}: put timeout inside sudo (sudo timeout ...)`
			);
			assert.doesNotMatch(
				line,
				/\bsudo apt-get\b/,
				`${name}:${number}: apt-get must run under 'sudo timeout'`
			);
		}
	}
	assert.ok(aptCalls > 0, "the guard saw the apt-get calls");
	for (const { name, text } of workflows) {
		if (!/\bapt-get\b/.test(text)) continue;
		assert.match(text, /sudo timeout -k \d+ \d+ /, `${name} bounds apt-get with sudo timeout`);
	}
});

test("generated-file checks see untracked files and the committed icon sprite", () => {
	const ci = workflows.find((w) => w.name === "ci.yml").text;
	assert.match(
		ci,
		/git status --porcelain --untracked-files=all -- \.\.\/src\/tauri\/generated/,
		"a newly exported ts-rs type is an untracked file, invisible to git diff"
	);
	const build = ci.indexOf("run: pnpm build");
	const sprite = ci.indexOf("git diff --exit-code -- public/icons.svg");
	assert.ok(
		build >= 0 && sprite > build,
		"the committed sprite is diffed after Build rewrote it"
	);
});

test("CI runs both native engines for engine changes and release tags, and cannot skip", () => {
	const ci = workflows.find((w) => w.name === "ci.yml").text;
	const nightly = workflows.find((w) => w.name === "nightly.yml").text;
	const release = workflows.find((w) => w.name === "release.yml").text;
	assert.match(ci, /scripts\/engines-changed\.sh "\$BASE" >> "\$GITHUB_OUTPUT"/);
	assert.match(release, /uses: \.\/\.github\/workflows\/ci\.yml/, "a tag goes through ci.yml");
	const pins = readFileSync(join(workflowDir, "../../scripts/fetch-engine-models.sh"), "utf8")
		.split("\n")
		.filter((line) => /^[0-9a-f]{64} /.test(line))
		.map((line) => line.slice(0, 12));
	assert.equal(pins.length, 2);
	for (const [name, text] of Object.entries({ ci, nightly })) {
		// a suite without its variables passes by skipping, unless told not to
		const step = text.slice(text.indexOf("- name: Engine smoke test"));
		assert.match(
			step.slice(0, step.indexOf("engine_smoke")),
			/MODEL_GATED_REQUIRE: "1"/,
			`${name}.yml must fail, not skip, without the models`
		);
		// a stale key would keep serving the old files
		assert.ok(
			text.includes(`key: engine-models-tiny-${pins.join("-")}`),
			`${name}.yml caches the models under their pins`
		);
	}
});

test("a failed nightly e2e run uploads the data dir the e2e config keeps", () => {
	const nightly = workflows.find((w) => w.name === "nightly.yml").text;
	const wdio = readFileSync(join(workflowDir, "../../e2e/wdio.conf.mjs"), "utf8");
	const prefix = wdio.match(/mkdtempSync\(join\(tmpdir\(\), "([^"]+)"\)\)/)?.[1];
	assert.ok(prefix, "the e2e config creates its data dir under the system temp dir");
	const start = nightly.indexOf("- name: Upload e2e evidence");
	assert.ok(start > nightly.indexOf("- name: Run e2e smoke test"));
	const step = nightly.slice(start, nightly.indexOf("- name:", start + 1));
	assert.match(step, /failure\(\)/);
	for (const path of [`/tmp/${prefix}*`, "e2e/screenshots/*.png", "astro-dev.log"]) {
		assert.ok(step.includes(`            ${path}\n`), `${path} is uploaded`);
	}
});
