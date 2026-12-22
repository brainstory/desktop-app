// Verifies every updater signature in a release artifact directory against
// the public key the installed apps trust (plugins.updater.pubkey in
// src-tauri/tauri.conf.json).
//
// `tauri signer sign` knows nothing about that public key: a replaced
// TAURI_SIGNING_PRIVATE_KEY secret (or a changed pubkey without the secret)
// still signs happily, the release looks complete, and every installed
// client then rejects the update. The release job runs this right after
// signing so that mismatch fails the job instead.
//
// Interface: node scripts/verify-updater-signatures.mjs <artifact-dir>
//            [<tauri.conf.json>]
// Every `<name>.sig` in the directory must verify over `<name>`; a
// directory without any signature fails too.
//
// The format mirrors rust-minisign's construction, which the tauri CLI
// uses: pure Ed25519 over BLAKE2b-512(file), keynum-prefixed boxes, plus a
// global signature over sig||trustedComment.
import { createHash, createPublicKey, verify as edVerify } from "node:crypto";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const unb64 = (s) => Buffer.from(s.trim(), "base64");

/** the .pub file / updater pubkey is base64 of "comment\n<b64 box>\n" */
export function parsePublicKeyBox(base64Text) {
	const box = unb64(base64Text).toString("utf8");
	const line = box.split("\n").find((l) => l.startsWith("RW"));
	if (!line) throw new Error("public key box has no key line");
	const raw = unb64(line); // sigalg(2) + keynum(8) + pk(32)
	if (raw.length !== 42) throw new Error(`public key box is ${raw.length} bytes, not 42`);
	return {
		alg: raw.subarray(0, 2).toString("latin1"),
		keynum: raw.subarray(2, 10),
		pk: raw.subarray(10)
	};
}

/** the .sig file is base64 of "untrusted comment\n<b64 sig>\ntrusted comment\n<b64 global>" */
export function parseSignatureBox(base64Text) {
	const box = unb64(base64Text).toString("utf8");
	const lines = box.split("\n").filter(Boolean);
	if (lines.length !== 4) throw new Error(`signature box has ${lines.length} lines, not 4`);
	if (!lines[0].startsWith("untrusted comment: ")) {
		throw new Error("signature box does not start with an untrusted comment");
	}
	if (!lines[2].startsWith("trusted comment: ")) {
		throw new Error("signature box has no trusted comment");
	}
	const raw = unb64(lines[1]); // sigalg(2) + keynum(8) + sig(64)
	if (raw.length !== 74) throw new Error(`signature box is ${raw.length} bytes, not 74`);
	return {
		alg: raw.subarray(0, 2).toString("latin1"),
		keynum: raw.subarray(2, 10),
		sig: raw.subarray(10),
		trustedComment: lines[2].replace(/^trusted comment: /, ""),
		globalSig: unb64(lines[3])
	};
}

/**
 * Verify a .sig (base64 text) over fileBytes with a .pub (base64 text).
 * Throws on a malformed box; a well-formed signature that does not verify
 * is reported through the returned flags.
 */
export function verifyUpdaterSignature(sigText, pubText, fileBytes) {
	const pk = parsePublicKeyBox(pubText);
	const sig = parseSignatureBox(sigText);
	if (pk.alg !== "Ed") throw new Error(`unsupported public key algorithm '${pk.alg}'`);
	if (sig.alg !== "ED") {
		throw new Error(`unsupported signature algorithm '${sig.alg}' (want prehashed 'ED')`);
	}
	const keynumOk = pk.keynum.equals(sig.keynum);
	const key = createPublicKey({
		key: { kty: "OKP", crv: "Ed25519", x: pk.pk.toString("base64url") },
		format: "jwk"
	});
	const digest = createHash("blake2b512").update(fileBytes).digest();
	const signatureOk = keynumOk && edVerify(null, digest, key, sig.sig);
	const commentOk =
		keynumOk &&
		edVerify(
			null,
			Buffer.concat([sig.sig, Buffer.from(sig.trustedComment, "utf8")]),
			key,
			sig.globalSig
		);
	return { keynumOk, signatureOk, commentOk, trustedComment: sig.trustedComment };
}

/**
 * Verify every `<name>.sig` in dir over `<name>` with pubText. Returns the
 * verified artifact names; throws naming every artifact that fails, and
 * when the directory holds no signature at all.
 */
export function verifyArtifactDir(dir, pubText) {
	const sigNames = readdirSync(dir)
		.filter((name) => name.endsWith(".sig"))
		.sort();
	if (sigNames.length === 0) throw new Error(`no .sig files in ${dir}`);
	const problems = [];
	const verified = [];
	for (const sigName of sigNames) {
		const name = sigName.slice(0, -".sig".length);
		const path = join(dir, name);
		if (!existsSync(path)) {
			problems.push(`${sigName}: the signed file ${name} is missing`);
			continue;
		}
		try {
			const result = verifyUpdaterSignature(
				readFileSync(join(dir, sigName), "utf8"),
				pubText,
				readFileSync(path)
			);
			if (!result.keynumOk) {
				problems.push(`${name}: signed with a different key than the app's updater pubkey`);
			} else if (!result.signatureOk) {
				problems.push(`${name}: signature does not match the file`);
			} else if (!result.commentOk) {
				problems.push(`${name}: trusted comment signature does not verify`);
			} else {
				verified.push(name);
			}
		} catch (err) {
			problems.push(`${name}: ${err.message}`);
		}
	}
	if (problems.length) {
		throw new Error(
			`updater signatures do not verify against the app's pubkey:\n  ${problems.join("\n  ")}`
		);
	}
	return verified;
}

/** plugins.updater.pubkey of a tauri.conf.json */
export function readUpdaterPubkey(configPath) {
	const pubkey = JSON.parse(readFileSync(configPath, "utf8"))?.plugins?.updater?.pubkey;
	if (typeof pubkey !== "string" || pubkey === "") {
		throw new Error(`${configPath} has no plugins.updater.pubkey`);
	}
	return pubkey;
}

// importable (for tests) without verifying anything
if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
	const [dir, configArg] = process.argv.slice(2);
	if (!dir) {
		console.error(
			"usage: node scripts/verify-updater-signatures.mjs <artifact-dir> [<tauri.conf.json>]"
		);
		process.exitCode = 2;
	} else {
		const configPath =
			configArg ??
			join(dirname(fileURLToPath(import.meta.url)), "../src-tauri/tauri.conf.json");
		try {
			for (const name of verifyArtifactDir(dir, readUpdaterPubkey(configPath))) {
				console.log(`verified ${name}`);
			}
		} catch (err) {
			console.error(err.message);
			process.exitCode = 1;
		}
	}
}
