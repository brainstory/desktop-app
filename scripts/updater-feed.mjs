// Generates the updater feed (latest.json) for a release from the flat,
// already-signed artifact directory.
//
// Interface: node scripts/updater-feed.mjs <artifact-dir> <version> <base-url>
// (from the release job: `node scripts/updater-feed.mjs artifacts
// "$VERSION" "$BASE"`), writing <artifact-dir>/latest.json.
//
// The updater looks its platform up as `{os}-{arch}-{installer}` first and
// only then as `{os}-{arch}`, and installs what it downloads according to
// how the running app was packaged. A Linux .deb or .rpm install therefore
// needs its own entry: offered only the bare `linux-x86_64` AppImage, it
// downloads it and then fails ("not a valid deb package") on every release.
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { pathToFileURL } from "node:url";

export const FEED_NAME = "latest.json";

// feed key -> the artifact (by file name suffix) that platform installs.
// `linux-x86_64` stays the AppImage: it is what AppImage installs match,
// and what clients older than the -deb/-rpm keys fall back to.
export const FEED_PLATFORMS = [
	["darwin-aarch64", ".app.tar.gz"],
	["windows-x86_64", "setup.exe"],
	["linux-x86_64", ".AppImage"],
	["linux-x86_64-deb", ".deb"],
	["linux-x86_64-rpm", ".rpm"]
];

/**
 * Build the feed object for the artifacts in dir. Throws naming every
 * platform whose artifact or signature is missing or ambiguous.
 */
export function buildFeed(dir, { version, baseUrl, pubDate }) {
	const names = readdirSync(dir);
	const problems = [];
	const platforms = {};
	for (const [key, suffix] of FEED_PLATFORMS) {
		const matches = names.filter((name) => name.endsWith(suffix));
		if (matches.length !== 1) {
			problems.push(
				`${key}: expected exactly one '*${suffix}' artifact, found ${matches.length}` +
					(matches.length ? ` (${matches.join(", ")})` : "")
			);
			continue;
		}
		const sigPath = join(dir, `${matches[0]}.sig`);
		if (!existsSync(sigPath)) {
			problems.push(`${key}: ${matches[0]} has no .sig (was it signed?)`);
			continue;
		}
		const signature = readFileSync(sigPath, "utf8").trim();
		if (signature === "") {
			problems.push(`${key}: ${matches[0]}.sig is empty`);
			continue;
		}
		platforms[key] = {
			signature,
			url: `${baseUrl.replace(/\/+$/, "")}/${encodeURIComponent(matches[0])}`
		};
	}
	if (problems.length) {
		throw new Error(`updater-feed: cannot build ${FEED_NAME}:\n  ${problems.join("\n  ")}`);
	}
	return { version, pub_date: pubDate, platforms };
}

// importable (for tests) without generating anything
if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
	const [dir, version, baseUrl] = process.argv.slice(2);
	if (!dir || !version || !baseUrl) {
		console.error("usage: node scripts/updater-feed.mjs <artifact-dir> <version> <base-url>");
		process.exitCode = 2;
	} else {
		try {
			const pubDate = new Date().toISOString().replace(/\.\d{3}Z$/, "Z");
			const text = `${JSON.stringify(buildFeed(dir, { version, baseUrl, pubDate }), null, 2)}\n`;
			writeFileSync(join(dir, FEED_NAME), text);
			process.stdout.write(text);
		} catch (err) {
			console.error(err.message);
			process.exitCode = 1;
		}
	}
}
