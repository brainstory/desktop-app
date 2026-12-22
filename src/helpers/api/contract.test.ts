import { existsSync, readFileSync, readdirSync, statSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { dirname, resolve } from "node:path";
import ts from "typescript";
import { describe, expect, it } from "vitest";
import { isTranscriptChangedError } from "./idea";
import { describeError } from "@helpers/describeError";
import { isModerationError, MODERATION_ERROR_PREFIX } from "@helpers/helpers";

/**
 * Contract test: every Tauri command invoked from the frontend must be
 * registered in the Rust invoke_handler, under the argument names the
 * Rust fn declares. A rename on either side otherwise only fails at
 * runtime - or, for an optional argument, never fails at all.
 */

// file is src/helpers/api/contract.test.ts
const here = dirname(fileURLToPath(import.meta.url));
const srcRoot = resolve(here, "../.."); // src
const repoRoot = resolve(here, "../../..");

function walk(dir: string, files: string[] = []): string[] {
	for (const name of readdirSync(dir)) {
		const full = resolve(dir, name);
		if (statSync(full).isDirectory()) {
			walk(full, files);
		} else if (/\.(ts|tsx)$/.test(name)) {
			files.push(full);
		}
	}
	return files;
}

// the contract module resolves COMMANDS.camel -> snake_case names
const COMMANDS_TS = readFileSync(resolve(srcRoot, "tauri/commands.ts"), "utf8");
const cmdMap = new Map<string, string>();
for (const m of COMMANDS_TS.matchAll(/(\w+):\s*"([a-z_]+)"/g)) {
	cmdMap.set(m[1]!, m[2]!);
}

// matches invoke("cmd"), invoke(COMMANDS.camel) and invokeCommand("camel")
const INVOKE_RE =
	/invoke(?:<[^>]*>)?\(\s*(?:"([a-z_]+)"|COMMANDS\.(\w+))|invokeCommand(?:<[^>]*>)?\(\s*"(\w+)"/g;

interface RustParam {
	name: string;
	required: boolean;
}

function names(params: RustParam[]): string {
	return params.length === 0 ? "no arguments" : params.map((p) => p.name).join(", ");
}

function walkRs(dir: string, files: string[] = []): string[] {
	for (const name of readdirSync(dir)) {
		const full = resolve(dir, name);
		if (statSync(full).isDirectory()) {
			walkRs(full, files);
		} else if (name.endsWith(".rs")) {
			files.push(full);
		}
	}
	return files;
}

/** Split on commas that are not nested inside <>, () or []. */
function splitTopLevel(list: string): string[] {
	const parts: string[] = [];
	let depth = 0;
	let current = "";
	for (let i = 0; i < list.length; i++) {
		const ch = list[i]!;
		if (ch === "<" || ch === "(" || ch === "[") depth++;
		// `->` inside a type is not a closing bracket
		if ((ch === ">" && list[i - 1] !== "-") || ch === ")" || ch === "]") depth--;
		if (ch === "," && depth === 0) {
			parts.push(current);
			current = "";
		} else {
			current += ch;
		}
	}
	parts.push(current);
	return parts.map((part) => part.trim()).filter((part) => part !== "");
}

/** Values Tauri injects itself: they are not read from the args object. */
const INJECTED_RE = /^(?:tauri::)?(?:ipc::)?(?:AppHandle|State|Window|WebviewWindow|Request)\b/;

/**
 * command name -> the arguments each `#[tauri::command]` fn reads from
 * the invoke payload, under the camelCase keys Tauri looks them up by
 * (no command uses `rename_all`; one that did would be flagged here).
 */
function rustCommandParams(): Map<string, RustParam[]> {
	const commands = new Map<string, RustParam[]>();
	for (const file of walkRs(resolve(repoRoot, "src-tauri/src"))) {
		const source = readFileSync(file, "utf8");
		const fnRe =
			/#\[tauri::command(\([^)]*\))?\]\s*(?:#\[[^\]]*\]\s*)*pub(?:\([^)]*\))?\s+(?:async\s+)?fn\s+(\w+)\s*\(/g;
		for (const match of source.matchAll(fnRe)) {
			expect(
				match[1] ?? "",
				`${match[2]} uses rename_all: teach this test its key casing`
			).not.toContain("rename_all");
			// the parameter list runs to the matching close paren
			let depth = 1;
			let end = match.index + match[0].length;
			while (depth > 0 && end < source.length) {
				if (source[end] === "(") depth++;
				if (source[end] === ")") depth--;
				end++;
			}
			const list = source.slice(match.index + match[0].length, end - 1);
			const params: RustParam[] = [];
			for (const param of splitTopLevel(list)) {
				const colon = param.indexOf(":");
				const name = param
					.slice(0, colon)
					.replace(/^mut\s+/, "")
					.trim();
				const type = param.slice(colon + 1).trim();
				if (INJECTED_RE.test(type)) continue;
				params.push({
					name: name.replace(/_([a-z0-9])/g, (_, c: string) => c.toUpperCase()),
					required: !type.startsWith("Option<")
				});
			}
			commands.set(match[2]!, params);
		}
	}
	return commands;
}

/**
 * COMMANDS key -> the argument keys its CommandSignatures entry can
 * send ("raw" for a non-object body), read from the type declarations.
 */
function frontendArgKeys(): Map<string, string[] | "raw"> {
	const file = ts.createSourceFile("commands.ts", COMMANDS_TS, ts.ScriptTarget.Latest, true);
	const aliases = new Map<string, ts.TypeNode>();
	let signatures: ts.InterfaceDeclaration | undefined;
	for (const statement of file.statements) {
		if (ts.isTypeAliasDeclaration(statement)) {
			aliases.set(statement.name.text, statement.type);
		} else if (
			ts.isInterfaceDeclaration(statement) &&
			statement.name.text === "CommandSignatures"
		) {
			signatures = statement;
		}
	}
	if (!signatures) throw new Error("commands.ts no longer declares CommandSignatures");

	function keysOf(node: ts.TypeNode): string[] | "raw" {
		if (node.kind === ts.SyntaxKind.UndefinedKeyword) return [];
		if (ts.isParenthesizedTypeNode(node)) return keysOf(node.type);
		if (ts.isTypeLiteralNode(node)) {
			return node.members.map((member) => {
				if (!ts.isPropertySignature(member) || !ts.isIdentifier(member.name)) {
					throw new Error(`unsupported args member: ${member.getText(file)}`);
				}
				return member.name.text;
			});
		}
		if (ts.isIntersectionTypeNode(node) || ts.isUnionTypeNode(node)) {
			const parts = node.types.map(keysOf);
			if (parts.includes("raw")) return "raw";
			return [...new Set(parts.flat())];
		}
		if (ts.isTypeReferenceNode(node) && ts.isIdentifier(node.typeName)) {
			const alias = aliases.get(node.typeName.text);
			// not declared in commands.ts (Uint8Array): not an args object
			return alias ? keysOf(alias) : "raw";
		}
		throw new Error(`unsupported args type: ${node.getText(file)}`);
	}

	const result = new Map<string, string[] | "raw">();
	for (const member of signatures.members) {
		if (!ts.isPropertySignature(member) || !ts.isIdentifier(member.name)) continue;
		if (!member.type || !ts.isTypeLiteralNode(member.type)) continue;
		const args = member.type.members.find(
			(m): m is ts.PropertySignature =>
				ts.isPropertySignature(m) && ts.isIdentifier(m.name) && m.name.text === "args"
		);
		if (!args?.type) throw new Error(`${member.name.text} declares no args`);
		result.set(member.name.text, keysOf(args.type));
	}
	return result;
}

describe("frontend <-> rust IPC contract", () => {
	it("every invoked command is registered in generate_handler!", () => {
		const files = [
			...walk(resolve(srcRoot, "helpers/api")),
			...walk(resolve(srcRoot, "components"))
		].filter((f) => !f.endsWith("contract.test.ts"));

		const used = new Set<string>();
		for (const file of files) {
			const source = readFileSync(file, "utf8");
			for (const match of source.matchAll(INVOKE_RE)) {
				const resolved = match[1] ?? cmdMap.get(match[2] ?? match[3] ?? "");
				if (resolved) {
					used.add(resolved);
				}
			}
		}
		expect(used.size).toBeGreaterThan(10);

		const lib = readFileSync(resolve(repoRoot, "src-tauri/src/lib.rs"), "utf8");
		const block = lib.match(/generate_handler!\[([^\]]*)\]/)?.[1] ?? "";
		const registered = new Set(
			[...block.matchAll(/([a-z_]+)\s*,/g)].map((m) => m[1]!.split("::").pop()!)
		);
		expect(registered.size).toBeGreaterThan(10);

		const missing = [...used].filter((command) => !registered.has(command));
		expect(
			missing,
			`frontend invokes commands the Rust side never registered: ${missing.join(", ")}`
		).toEqual([]);
	});

	it("every argument key in CommandSignatures is a parameter of the Rust command", () => {
		const rust = rustCommandParams();
		const frontend = frontendArgKeys();
		expect(rust.size).toBeGreaterThan(10);
		expect(frontend.size).toBeGreaterThan(10);

		const problems: string[] = [];
		for (const [key, keys] of frontend) {
			const command = cmdMap.get(key);
			const params = command ? rust.get(command) : undefined;
			if (!command || !params) {
				problems.push(`${key}: no #[tauri::command] fn found for it`);
				continue;
			}
			if (keys === "raw") {
				// a raw-bytes body: the command must read the request itself
				if (params.length > 0) {
					problems.push(`${key}: sends raw bytes but Rust expects ${names(params)}`);
				}
				continue;
			}
			// Tauri reads an unknown key as "argument not sent": an Option
			// parameter silently becomes None
			for (const sent of keys) {
				if (!params.some((param) => param.name === sent)) {
					problems.push(
						`${key}: sends "${sent}" but ${command} only takes ${names(params)}`
					);
				}
			}
			for (const param of params) {
				if (param.required && !keys.includes(param.name)) {
					problems.push(`${key}: never sends required "${param.name}"`);
				}
			}
		}
		expect(problems, problems.join("\n")).toEqual([]);
	});

	it("every generated type commands.ts imports exists on disk", () => {
		const generatedDir = resolve(srcRoot, "tauri/generated");
		const imports = [...COMMANDS_TS.matchAll(/from "@src\/tauri\/generated\/(\w+)"/g)].map(
			(m) => m[1]!
		);
		expect(imports.length).toBeGreaterThan(5);
		const missing = imports.filter((name) => !existsSync(resolve(generatedDir, `${name}.ts`)));
		expect(missing, "generated type files missing: " + missing.join(", ")).toEqual([]);
	});

	it("every Rust emit name is a known EVENTS value, and vice versa", () => {
		const rust = walkRs(resolve(repoRoot, "src-tauri/src"))
			.map((file) => readFileSync(file, "utf8"))
			.join("\n");
		// .emit("name" / .emit_to(target, "name" - the call and its
		// first argument may span lines, and the payload after the name
		// can be anything, so only anchor on the leading string literal
		const emitted = new Set(
			[...rust.matchAll(/\.emit(?:_to)?\(\s*(?:[^(]*?,\s*)?"([a-z-]+)"/gs)].map((m) => m[1]!)
		);
		expect(emitted.size).toBeGreaterThan(3);

		const COMMANDS_TS_TEXT = readFileSync(resolve(srcRoot, "tauri/commands.ts"), "utf8");
		const eventsBlock =
			COMMANDS_TS_TEXT.match(/export const EVENTS = \{([\s\S]*?)\} as const;/)?.[1] ?? "";
		const known = new Set([...eventsBlock.matchAll(/"([a-z-]+)"/g)].map((m) => m[1]!));
		expect(known.size).toBeGreaterThan(3);

		const unregistered = [...emitted].filter((name) => !known.has(name));
		expect(
			unregistered,
			`Rust emits events the frontend does not know: ${unregistered.join(", ")}`
		).toEqual([]);

		const neverEmitted = [...known].filter((name) => !emitted.has(name));
		expect(
			neverEmitted,
			`EVENTS names the backend never emits: ${neverEmitted.join(", ")}`
		).toEqual([]);
	});

	it("the Rust moderation error is recognised by isModerationError", () => {
		const llm = readFileSync(resolve(repoRoot, "src-tauri/src/llm/external.rs"), "utf8");
		const rustMessage = llm.match(/pub const MODERATION_ERROR: &str = "([^"]*)";/)?.[1];
		expect(rustMessage, "llm.rs no longer defines MODERATION_ERROR").toBeDefined();
		expect(rustMessage!.startsWith(MODERATION_ERROR_PREFIX)).toBe(true);
		expect(isModerationError(rustMessage)).toBe(true);
	});

	it("every provider overflow phrase Rust retries on is described as an overflow", () => {
		const llm = readFileSync(resolve(repoRoot, "src-tauri/src/llm/external.rs"), "utf8");
		const list = llm.match(/fn is_context_overflow\([^{]*\{[^[]*\[([^\]]*)\]/)?.[1] ?? "";
		const phrases = [...list.matchAll(/"([^"]+)"/g)].map((m) => m[1]);
		expect(phrases, "is_context_overflow no longer lists its phrases").toContain(
			"prompt is too long"
		);
		const missed = phrases.filter(
			(phrase) =>
				describeError(`external endpoint error (400): ${phrase}`).kind !==
				"context-too-large"
		);
		expect(missed).toEqual([]);
	});

	it("the Rust refusal of an outdated finishing save is recognised", () => {
		const ideas = readFileSync(resolve(repoRoot, "src-tauri/src/db/ideas.rs"), "utf8");
		const rustMessage = ideas.match(/const TRANSCRIPT_CHANGED: &str\s*=\s*"([^"]*)";/)?.[1];
		expect(rustMessage, "db/ideas.rs no longer defines TRANSCRIPT_CHANGED").toBeDefined();
		expect(isTranscriptChangedError(rustMessage)).toBe(true);
	});
});
