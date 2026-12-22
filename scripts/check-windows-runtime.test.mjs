// node --test scripts/ (plain node, like the other build-script tests)
import { test } from "node:test";
import assert from "node:assert/strict";
import { importedDlls, missingRuntimeDlls, parseListing } from "./check-windows-runtime.mjs";

/** A minimal PE32+ image: headers, one section, the two import tables. */
function pe({ imports = [], delayed = [] }) {
	const image = Buffer.alloc(0x800);
	const rva = 0x1000;
	const raw = 0x200;
	image.write("MZ", 0, "latin1");
	image.writeUInt32LE(0x40, 0x3c);
	image.write("PE\0\0", 0x40, "latin1");
	image.writeUInt16LE(1, 0x40 + 6); // one section
	const optionalSize = 112 + 16 * 8;
	image.writeUInt16LE(optionalSize, 0x40 + 20);
	const optional = 0x40 + 24;
	image.writeUInt16LE(0x20b, optional);
	image.writeUInt32LE(16, optional + 108);
	const section = optional + optionalSize;
	image.writeUInt32LE(rva, section + 12);
	image.writeUInt32LE(0x600, section + 16);
	image.writeUInt32LE(raw, section + 20);

	let strings = raw + 0x300;
	const table = (directory, at, size, nameField, names) => {
		if (!names.length) return;
		image.writeUInt32LE(at - raw + rva, optional + 112 + directory * 8);
		names.forEach((name, i) => {
			image.writeUInt32LE(strings - raw + rva, at + i * size + nameField);
			strings += image.write(`${name}\0`, strings, "latin1");
		});
	};
	table(1, raw, 20, 12, imports);
	table(13, raw + 0x180, 32, 4, delayed);
	return image;
}

test("reads the import and delay-import tables", () => {
	const image = pe({ imports: ["KERNEL32.dll", "MSVCP140.dll"], delayed: ["VCOMP140.DLL"] });
	assert.deepEqual(importedDlls(image), ["KERNEL32.dll", "MSVCP140.dll", "VCOMP140.DLL"]);
	assert.deepEqual(importedDlls(pe({ imports: ["user32.dll"] })), ["user32.dll"]);
	assert.throws(() => importedDlls(Buffer.from("not an executable")), /not a readable PE file/);
});

test("the 0.11.1 installer, which shipped no runtime, is rejected", () => {
	const imports = [
		"KERNEL32.dll",
		"api-ms-win-crt-heap-l1-1-0.dll",
		"MSVCP140.dll",
		"MSVCP140_1.dll",
		"VCOMP140.DLL"
	];
	assert.deepEqual(missingRuntimeDlls(imports, ["$PLUGINSDIR/System.dll", "brainstory.exe"]), [
		"MSVCP140.dll",
		"MSVCP140_1.dll",
		"VCOMP140.DLL"
	]);
});

test("a shipped runtime satisfies the import whatever its case and folder", () => {
	const listing = [
		"Path = Brainstory_setup.exe",
		"",
		"Path = brainstory.exe\r",
		"Size = 1",
		"Path = msvcp140.dll\r",
		"Path = $OUTDIR\\msvcp140_1.dll"
	].join("\n");
	const files = parseListing(listing);
	assert.ok(files.includes("brainstory.exe"));
	assert.deepEqual(missingRuntimeDlls(["MSVCP140.dll", "MSVCP140_1.dll"], files), []);
	assert.deepEqual(missingRuntimeDlls(["ntdll.dll", "msvcrt.dll"], files), []);
});
