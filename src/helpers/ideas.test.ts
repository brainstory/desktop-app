import { describe, expect, it } from "vitest";

import {
	isOwnIdea,
	parseHeadingIndex,
	stripNotesSection,
	cardSummaryPreview,
	draftSummaryOf
} from "./ideas";
import { ASK_A_DIFFERENT_QUESTION } from "@src/const";

describe("cardSummaryPreview", () => {
	it("returns an empty string for missing or non-string input", () => {
		expect(cardSummaryPreview(undefined)).toBe("");
		expect(cardSummaryPreview(42)).toBe("");
		expect(cardSummaryPreview("")).toBe("");
	});

	it("drops the title and strips markdown markers", () => {
		const doc = "# My Idea\n\n## The plan\n\n- **first** step\n- second *step*\n\nsome `code`";
		expect(cardSummaryPreview(doc)).toBe("The plan first step second step some code");
	});

	it("caps the preview with an ellipsis", () => {
		const long = "# T\n\n" + "word ".repeat(100);
		const out = cardSummaryPreview(long);
		expect(out.length).toBeLessThanOrEqual(221); // 220 chars + ellipsis
		expect(out.endsWith("…")).toBe(true);
	});
	// the documents the result prompts produce: "# title" plus "##"
	// sections, with or without blank lines between them
	it.each([
		[
			"# Weekly Cooking Night\n\n## The idea\nOne shared table.\n\n## Why it matters\n- I barely know my neighbors.",
			"The idea One shared table. Why it matters I barely know my neighbors."
		],
		["# Title\n## Section\nBody text here", "Section Body text here"],
		["# T\n\n### Sub\nBody", "Sub Body"],
		["just one line", "just one line"]
	])("cleans %j once, leaving no markers behind", (doc, preview) => {
		expect(cardSummaryPreview(doc)).toBe(preview);
		// a card that cleans the stored preview again must not change it
		expect(cardSummaryPreview(preview)).toBe(preview);
	});

	it("does not add an ellipsis when nothing was cut", () => {
		const exact = "a".repeat(220);
		expect(cardSummaryPreview(exact)).toBe(exact);
	});

	it("never cuts through an emoji", () => {
		// the 220th UTF-16 unit falls inside the surrogate pair
		const out = cardSummaryPreview("a".repeat(219) + "😀" + " tail".repeat(10));
		expect(out).toBe("a".repeat(219) + "😀…");
		expect(out.isWellFormed()).toBe(true);
	});
});

describe("draftSummaryOf", () => {
	const user = (content: string) => ({ role: "user", content });
	const assistant = (content: string) => ({ role: "assistant", content });

	it("is the last thing the user said in an unfinished session", () => {
		expect(draftSummaryOf("", [user("first"), assistant("q?"), user("second")])).toBe("second");
		expect(draftSummaryOf(null, [assistant("q?")])).toBeUndefined();
		expect(draftSummaryOf(undefined, null)).toBeUndefined();
	});

	it("is undefined for a finished idea", () => {
		expect(draftSummaryOf("# Done", [user("first")])).toBeUndefined();
	});

	it("skips blank turns and the ask-a-different-question sentinel", () => {
		const transcript = [
			user("what I really said"),
			assistant("q1?"),
			user(ASK_A_DIFFERENT_QUESTION),
			assistant("q2?"),
			user("   ")
		];
		expect(draftSummaryOf("", transcript)).toBe("what I really said");
		expect(draftSummaryOf("", [user(ASK_A_DIFFERENT_QUESTION)])).toBeUndefined();
	});
});

describe("isOwnIdea", () => {
	it("is own exactly when there is no creatorName", () => {
		expect(isOwnIdea({})).toBe(true);
		expect(isOwnIdea({ creatorName: null })).toBe(true);
		expect(isOwnIdea({ creatorName: "" })).toBe(true);
		expect(isOwnIdea({ creatorName: "Ada" })).toBe(false);
	});
});

describe("stripNotesSection", () => {
	it("removes the trailing notes section and nothing else", () => {
		expect(stripNotesSection("# T\n\nbody\n\n## Notes\n\nnote one\n\nnote two")).toBe(
			"# T\n\nbody"
		);
	});

	it("leaves markdown without notes untouched", () => {
		expect(stripNotesSection("# T\n\nbody")).toBe("# T\n\nbody");
	});

	it("handles a document that is only notes", () => {
		expect(stripNotesSection("## Notes\n\nonly a note")).toBe("");
	});

	it("uses the last notes heading, mirroring the backend's rebuild", () => {
		// the document has a section of its own called Notes; only the
		// rebuilt notes section (always last) goes
		expect(stripNotesSection("a\n\n## Notes\nmine\n\n## More\nb\n\n## Notes\nold")).toBe(
			"a\n\n## Notes\nmine\n\n## More\nb"
		);
	});

	it("is not misled by a note that contains a notes heading itself", () => {
		const markdown = "# T\n\nbody\n\n## Notes\n\na\n## Notes\nb\n\nc";
		expect(stripNotesSection(markdown, [{ text: "a\n## Notes\nb" }, { text: "c" }])).toBe(
			"# T\n\nbody"
		);
		// a section not written from these notes: the last heading
		expect(stripNotesSection(markdown, [{ text: "other" }])).toBe(
			"# T\n\nbody\n\n## Notes\n\na"
		);
	});
});

describe("parseHeadingIndex", () => {
	// result sections as the backend returns them: [title slot, "# Title", "## A", "## B"]
	const sections = [
		{ heading: "" },
		{ heading: "# Title" },
		{ heading: "## A" },
		{ heading: "## B" }
	];

	it("numbers only the ## sections, as the feedback prompt and the model do", () => {
		// "1##" is the FIRST ## section, not the # title: using the number as
		// a raw array index put every comment one section too early
		expect(parseHeadingIndex("1## x", sections)).toBe(2);
		expect(parseHeadingIndex("2## y", sections)).toBe(3);
	});

	it("places a comment by its heading text when it names a section", () => {
		expect(parseHeadingIndex("1## B", sections)).toBe(3);
		expect(parseHeadingIndex(" 2 ##A", sections)).toBe(2);
		expect(parseHeadingIndex("1## title", sections)).toBe(1);
		expect(parseHeadingIndex("## B", sections)).toBe(3);
	});

	it("prefers the ## section when the title and a section share their text", () => {
		const twin = [{ heading: "" }, { heading: "# Focus" }, { heading: "## Focus" }];
		expect(parseHeadingIndex("1## Focus", twin)).toBe(2);
	});

	it("uses the number to pick among sections with the same heading", () => {
		const repeated = [
			{ heading: "" },
			{ heading: "# Title" },
			{ heading: "## Examples" },
			{ heading: "## Risks" },
			{ heading: "## Examples" }
		];
		expect(parseHeadingIndex("3##Examples", repeated)).toBe(4);
		expect(parseHeadingIndex("1##Examples", repeated)).toBe(2);
		// a number pointing elsewhere does not beat the text
		expect(parseHeadingIndex("2##Examples", repeated)).toBe(2);
		expect(parseHeadingIndex("9##Examples", repeated)).toBe(2);
		expect(parseHeadingIndex("##Examples", repeated)).toBe(2);
	});

	it.each([
		["empty", ""],
		["null", null],
		["undefined", undefined],
		["no ordinal and unknown text", "## Nowhere"],
		["zero", "0## x"],
		["negative", "-1## x"],
		["fraction", "1.5## x"],
		["not a number", "abc## x"],
		["past the last ## section", "3## x"]
	])("rejects %s", (_label, text) => {
		expect(parseHeadingIndex(text, sections)).toBeNull();
	});
});
