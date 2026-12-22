// Usage: node scripts/check-windows-runtime.mjs <app.exe> <setup.exe>
//
// Fails when the app imports a Visual C++ / OpenMP runtime DLL that the
// installer does not carry. Those DLLs are not part of Windows: they are
// there only when some other program installed the VC++ Redistributable,
// so on a clean PC the loader refuses to start the app ("MSVCP140.dll was
// not found") and there is not even a log. CI runners have Visual Studio,
// so running the app there cannot notice.
//
// The installer listing comes from 7-Zip (`7z`, on every GitHub Windows
// runner), which reads NSIS archives.
import { readFileSync } from "node:fs";
import { execFileSync } from "node:child_process";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

/** Runtime DLLs that come from a redistributable, never from Windows. */
const REDISTRIBUTABLE =
	/^(?:msvcp\d|msvcr\d|vcruntime\d|vccorlib\d|concrt\d|vcomp\d|vcamp\d|mfc\d|atl\d|libomp|libiomp|libgomp|libstdc\+\+|libgcc|libwinpthread|ucrtbased)[^/\\]*\.dll$/i;

/** DLL names in the import and delay-import tables of a PE file. */
export function importedDlls(pe) {
	const bad = (why) => new Error(`not a readable PE file: ${why}`);
	if (pe.length < 0x40 || pe.toString("latin1", 0, 2) !== "MZ") throw bad("no MZ header");
	const header = pe.readUInt32LE(0x3c);
	if (pe.toString("latin1", header, header + 4) !== "PE\0\0") throw bad("no PE signature");
	const sectionCount = pe.readUInt16LE(header + 6);
	const optional = header + 24;
	const magic = pe.readUInt16LE(optional);
	if (magic !== 0x20b && magic !== 0x10b) throw bad(`optional header magic ${magic}`);
	const directories = optional + (magic === 0x20b ? 112 : 96);
	const directoryCount = pe.readUInt32LE(directories - 4);
	const sectionTable = optional + pe.readUInt16LE(header + 20);

	const offsetOf = (rva) => {
		for (let i = 0; i < sectionCount; i++) {
			const section = sectionTable + i * 40;
			const start = pe.readUInt32LE(section + 12);
			const rawSize = pe.readUInt32LE(section + 16);
			if (rva >= start && rva < start + rawSize) {
				return rva - start + pe.readUInt32LE(section + 20);
			}
		}
		throw bad(`address 0x${rva.toString(16)} is in no section`);
	};
	/** both tables are arrays of descriptors that end with an all-zero name */
	const namesIn = (directory, descriptorSize, nameField) => {
		if (directory >= directoryCount) return [];
		const rva = pe.readUInt32LE(directories + directory * 8);
		if (rva === 0) return [];
		const names = [];
		for (let at = offsetOf(rva); ; at += descriptorSize) {
			const nameRva = pe.readUInt32LE(at + nameField);
			if (nameRva === 0) return names;
			const name = offsetOf(nameRva);
			names.push(pe.toString("latin1", name, pe.indexOf(0, name)));
		}
	};
	return [...namesIn(1, 20, 12), ...namesIn(13, 32, 4)];
}

/** Imported runtime DLLs that are not among the installer's file names. */
export function missingRuntimeDlls(imports, installerFiles) {
	const shipped = new Set(installerFiles.map((f) => f.split(/[/\\]/).pop().toLowerCase()));
	return imports.filter((dll) => REDISTRIBUTABLE.test(dll) && !shipped.has(dll.toLowerCase()));
}

/** File paths in an archive, from `7z l -slt` ("Path = ..." per entry). */
export function parseListing(text) {
	return [...text.matchAll(/^Path = (.+?)\r?$/gm)].map((m) => m[1]);
}

if (process.argv[1] && pathToFileURL(resolve(process.argv[1])).href === import.meta.url) {
	const [app, installer] = process.argv.slice(2);
	if (!app || !installer) {
		console.error("usage: node scripts/check-windows-runtime.mjs <app.exe> <setup.exe>");
		process.exit(2);
	}
	const imports = importedDlls(readFileSync(app));
	if (imports.length === 0) {
		console.error(
			`::error::${app} imports no DLL at all - the check cannot be reading it right`
		);
		process.exit(1);
	}
	const files = parseListing(
		execFileSync("7z", ["l", "-slt", installer], {
			encoding: "utf8",
			maxBuffer: 64 * 1024 * 1024
		})
	);
	const missing = missingRuntimeDlls(imports, files);
	console.log(`${app} imports: ${imports.join(", ")}`);
	if (missing.length) {
		console.error(
			`::error::the installer does not ship ${missing.join(", ")}, which the app cannot start without on a PC that lacks the VC++ Redistributable`
		);
		process.exit(1);
	}
	console.log("every redistributable runtime DLL it needs is in the installer");
}
