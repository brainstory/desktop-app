import { describe, expect, it } from "vitest";

import { shortenHomePath } from "./share";

describe("shortenHomePath", () => {
	it("shortens a leading home directory to ~", () => {
		expect(shortenHomePath("/Users/ada/Downloads/brainstory-idea.md")).toBe(
			"~/Downloads/brainstory-idea.md"
		);
		expect(shortenHomePath("C:\\Users\\ada\\Documents\\note.md")).toBe("~\\Documents\\note.md");
	});

	it("shortens a Linux home and a home on another drive", () => {
		expect(shortenHomePath("/home/ada/idea.json")).toBe("~/idea.json");
		expect(shortenHomePath("D:\\Users\\ada\\note.md")).toBe("~\\note.md");
		expect(shortenHomePath("/Users/ada")).toBe("~");
	});

	it("does not call a shared folder or a sibling of the users directory home", () => {
		for (const path of [
			"/Users/Shared/brainstory-idea.json",
			"C:\\Users\\Public\\Documents\\note.md",
			"/UsersBackup/x.json",
			"C:\\UsersOld\\ada\\x.json",
			"/Users/",
			"/home"
		]) {
			expect(shortenHomePath(path)).toBe(path);
		}
	});

	it("leaves paths outside the home directory alone", () => {
		expect(shortenHomePath("/tmp/export.md")).toBe("/tmp/export.md");
		expect(shortenHomePath("/Volumes/USB/brainstory.md")).toBe("/Volumes/USB/brainstory.md");
	});
});
