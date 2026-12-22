// Usage: node scripts/third-party-notices.mjs [<output file>]
//
// Writes dist/third-party-notices.txt: the copyright and licence texts of
// everything the shipped app contains. MIT, BSD, Apache-2.0 and the like
// require them to accompany every copy, and most of this code is compiled
// into the binary, where its LICENSE files are gone. dist/ is embedded in
// the binary too, and Settings > Diagnostics > Third-party licenses shows
// the file.
//
// Runs after the frontend build in tauri.conf.json's beforeBuildCommand, so
// it always describes the dependencies of that very build. Three sources:
// - Rust crates: the normal (not build- or dev-only) dependency graph of
//   src-tauri for all platforms. Licence files are searched in the whole
//   crate, which is where the C/C++ code some of them bundle keeps its own
//   (llama.cpp, whisper.cpp, ring's third_party, ...).
// - npm packages: the production dependencies.
// - src-tauri/licenses/: components whose package carries no licence file
//   (ONNX Runtime, a prebuilt library; Silero VAD, an embedded model; Rive's
//   engine; nlohmann/json inside llama.cpp).
import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { basename, dirname, join, relative, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const root = dirname(dirname(fileURLToPath(import.meta.url)));

/** First line of the file; the app checks for it before showing the text. */
export const TITLE = "Third-party notices";

const LICENCE_FILE = /^(?:un)?(?:licen[cs]e|copying|copyright|notice)(?:[-_.].*)?$/i;
/** source files that merely have such a name (license.rs, notice.h, ...) */
const SOURCE_FILE = /\.(?:rs|c|cc|cpp|h|hpp|py|js|mjs|cjs|ts|toml|json|html)$/i;
const SKIPPED_DIR = /^(?:node_modules|target|tests?|examples|benches|\.git)$/;

/** Every licence file below `dir`, sorted, as absolute paths. */
export function licenceFiles(dir) {
	const found = [];
	for (const entry of readdirSync(dir, { withFileTypes: true })) {
		const path = join(dir, entry.name);
		if (entry.isDirectory()) {
			if (SKIPPED_DIR.test(entry.name)) continue;
			// a LICENSES/ folder holds texts under any name
			if (/^licen[cs]es$/i.test(entry.name)) {
				for (const file of readdirSync(path, { withFileTypes: true })) {
					if (file.isFile()) found.push(join(path, file.name));
				}
			} else found.push(...licenceFiles(path));
		} else if (
			entry.isFile() &&
			LICENCE_FILE.test(entry.name) &&
			!SOURCE_FILE.test(entry.name)
		) {
			found.push(path);
		}
	}
	return found.sort();
}

/** Packages linked into the program, from `cargo metadata` output. */
export function shippedCrates(metadata) {
	const nodes = new Map(metadata.resolve.nodes.map((node) => [node.id, node]));
	const packages = new Map(metadata.packages.map((pkg) => [pkg.id, pkg]));
	const seen = new Set([metadata.resolve.root]);
	for (const id of seen) {
		for (const dep of nodes.get(id).deps) {
			// kind null is a normal dependency; build and dev ones do not ship
			if (dep.dep_kinds.some(({ kind }) => kind === null)) seen.add(dep.pkg);
		}
	}
	seen.delete(metadata.resolve.root);
	return [...seen].map((id) => {
		const pkg = packages.get(id);
		return {
			name: `${pkg.name} ${pkg.version}`,
			licence: pkg.license,
			url: pkg.repository ?? `https://crates.io/crates/${pkg.name}`,
			dir: dirname(pkg.manifest_path)
		};
	});
}

/** Production packages, from `pnpm licenses list --prod --json` output. */
export function shippedNpmPackages(listing) {
	return Object.values(listing)
		.flat()
		.flatMap((pkg) =>
			pkg.paths.map((dir, i) => ({
				name: `${pkg.name} ${pkg.versions[i] ?? pkg.versions[0]}`,
				licence: pkg.license,
				url: pkg.homepage ?? `https://www.npmjs.com/package/${pkg.name}`,
				dir
			}))
		);
}

/** The notices text for `components` ({name, licence, url, texts}). */
export function renderNotices(components) {
	const byText = new Map();
	const withoutText = [];
	for (const component of components) {
		if (component.texts.length === 0) withoutText.push(component);
		for (const { label, text } of component.texts) {
			const body = text
				.replace(/^\uFEFF/, "")
				.replace(/\r\n?/g, "\n")
				.trim();
			if (!body) continue;
			if (!byText.has(body)) byText.set(body, new Set());
			byText.get(body).add(label ? `${component.name} (${label})` : component.name);
		}
	}
	const byName = (a, b) => (a < b ? -1 : a > b ? 1 : 0);
	const line = "=".repeat(78);
	const sections = [...byText]
		.map(([body, names]) => ({ body, names: [...names].sort(byName) }))
		.sort((a, b) => byName(a.names[0], b.names[0]))
		.map(({ body, names }) => `${line}\n${names.join("\n")}\n${line}\n\n${body}\n`);
	const listed = withoutText
		.map(({ name, licence, url }) => `${name} - ${licence ?? "see the project"} - ${url}`)
		.sort(byName);
	return [
		`${TITLE}\n\nBrainstory is built from the software below (some of it only on some platforms). Each text applies to the components named above it.\n`,
		...sections,
		...(listed.length
			? [
					`${line}\nComponents whose packages state a license but include no text of it\n${line}\n\n${listed.join("\n")}\n`
				]
			: [])
	].join("\n");
}

function withTexts(component) {
	const texts = licenceFiles(component.dir).map((path) => {
		const folder = dirname(relative(component.dir, path));
		return { label: folder === "." ? "" : folder, text: readFileSync(path, "utf8") };
	});
	return { ...component, texts };
}

function run(command, args) {
	return JSON.parse(
		execFileSync(command, args, {
			cwd: root,
			encoding: "utf8",
			maxBuffer: 256 * 1024 * 1024,
			stdio: ["ignore", "pipe", "inherit"],
			// pnpm is a .cmd shim on Windows, which only a shell starts
			shell: process.platform === "win32"
		})
	);
}

/** Every component of the app, with its licence texts. */
export function collectComponents() {
	const crates = shippedCrates(
		run("cargo", [
			"metadata",
			"--format-version",
			"1",
			"--locked",
			"--manifest-path",
			"src-tauri/Cargo.toml"
		])
	);
	const npm = shippedNpmPackages(run("pnpm", ["licenses", "list", "--prod", "--json"]));
	const staticDir = join(root, "src-tauri", "licenses");
	const bundled = readdirSync(staticDir).map((file) => ({
		name: basename(file, ".txt").replace(/-LICENSE$/, ""),
		texts: [{ label: "", text: readFileSync(join(staticDir, file), "utf8") }]
	}));
	return [...bundled, ...[...crates, ...npm].map(withTexts)];
}

if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
	const output = resolve(process.argv[2] ?? join(root, "dist", "third-party-notices.txt"));
	if (!existsSync(dirname(output))) {
		console.error(`${dirname(output)} does not exist - run pnpm build first`);
		process.exit(1);
	}
	const components = collectComponents();
	writeFileSync(output, renderNotices(components));
	console.log(`${output}: notices for ${components.length} components`);
}
