import type { CreatorInfo } from "@src/types";
import { ASK_A_DIFFERENT_QUESTION, CHAT_TYPE } from "@src/const";
import { truncateGraphemes } from "./helpers";
import { QUERY_PARAMS } from "@src/tauri/commands";

/** The chat link for a continuation session: a new one on `parentId`,
 * or a draft resumed by `draftId`. A draft link without its parent is
 * resolved by the chat page from the stored draft. */
export function continuationChatUrl({
	parentId,
	draftId
}: {
	parentId?: string | null;
	draftId?: string;
}): string {
	const params = new URLSearchParams({ [QUERY_PARAMS.mode]: CHAT_TYPE.CONTINUATION });
	if (parentId) params.set(QUERY_PARAMS.parentId, parentId);
	if (draftId) params.set(QUERY_PARAMS.id, draftId);
	return `/chat?${params.toString()}`;
}

/** Whether an idea (or idea list item) is a continuation session. */
export function isContinuation(idea: { type?: string | null }): boolean {
	return idea.type === CHAT_TYPE.CONTINUATION;
}

/**
 * An "own" idea is one without creator attribution: imported ideas and
 * feedback carry the sender's creatorName, local ones never do. The one
 * definition shared by the dashboard and the idea page.
 */
export function isOwnIdea(idea: Pick<CreatorInfo, "creatorName">): boolean {
	return !idea.creatorName;
}

const NOTES_HEADING = "## Notes";

/** The notes section exactly as the backend renders it for `notes`. */
function renderedNotes(notes: { text: string }[]): string {
	return `${NOTES_HEADING}\n\n${notes.map((note) => note.text).join("\n\n")}`;
}

/**
 * Markdown with its trailing "## Notes" section removed. The idea page
 * shows notes as an editable list instead of a rendered section. The
 * section is found by the exact text rendered from `notes`, so a note
 * that itself contains a "## Notes" line cannot move the cut into the
 * middle of the notes (mirrors the backend's strip). For a section not
 * written from `notes`, the last such heading wins, because notes are
 * only ever built at the end of the document.
 */
export function stripNotesSection(markdown: string, notes: { text: string }[] = []): string {
	if (notes.length > 0) {
		const trimmed = markdown.trimEnd();
		const block = renderedNotes(notes).trimEnd();
		if (trimmed.endsWith(block)) {
			const base = trimmed.slice(0, trimmed.length - block.length);
			if (base === "" || base.endsWith("\n")) return base.trimEnd();
		}
	}
	const lines = markdown.split("\n");
	let cut = -1;
	for (let i = 0; i < lines.length; i++) {
		if (lines[i]!.trim() === NOTES_HEADING) {
			cut = i;
		}
	}
	if (cut === -1) {
		return markdown.trim();
	}
	return lines.slice(0, cut).join("\n").trimEnd();
}

/**
 * Index of the result section where the notes section starts, or -1:
 * `stripNotesSection`'s rule for the sectioned document. A heading line
 * inside a note splits the notes over several sections, so the start is
 * the "## Notes" section from which everything to the end is the text
 * rendered from `notes`; otherwise the last one. Whitespace is ignored
 * in the comparison: the backend trims section bodies.
 */
export function notesSectionIndex(
	sections: { heading?: string | null; body?: string | null }[],
	notes: { text: string }[]
): number {
	const compact = (text: string): string => text.replace(/\s+/g, "");
	const block = compact(renderedNotes(notes));
	const starts = sections.flatMap((section, i) =>
		(section.heading ?? "").trim() === NOTES_HEADING ? [i] : []
	);
	const exact = starts.find(
		(start) =>
			compact(
				sections
					.slice(start)
					.map((section) => `${section.heading ?? ""}${section.body ?? ""}`)
					.join("")
			) === block
	);
	return exact ?? starts.at(-1) ?? -1;
}

/**
 * Section index (into the idea's result sections: [title slot, "# Title",
 * "## ...", ...]) of a feedback comment's `oid_heading_text`,
 * "<number>##<heading text>". Placed by heading text first - it names the
 * section unambiguously - and otherwise by the number, which counts only
 * the `##` sections (first `##` = 1), as the feedback prompt defines it and
 * as the model numbers them. Using the number as a raw array index put
 * every comment one section too early (on the title). Returns null when
 * neither identifies a section.
 */
export function parseHeadingIndex(
	oidHeadingText: string | null | undefined,
	sections: { heading?: string | null }[]
): number | null {
	const raw = oidHeadingText ?? "";
	const hashes = raw.indexOf("##");
	const numberPart = (hashes === -1 ? raw : raw.slice(0, hashes)).trim();
	const textPart = hashes === -1 ? "" : normalizeHeading(raw.slice(hashes));

	// indexes of the "## " sections, in order
	const subsections = sections.flatMap((s, i) =>
		(s.heading ?? "").trimStart().startsWith("## ") ? [i] : []
	);

	if (textPart) {
		const matches = sections.flatMap((s, i) =>
			normalizeHeading(s.heading ?? "") === textPart ? [i] : []
		);
		// a title sharing its text with a section: prefer the section
		const sub = matches.filter((i) => subsections.includes(i));
		if (sub.length > 1 && /^\d+$/.test(numberPart)) {
			// several sections share the heading: the number says which
			const numbered = subsections[Number(numberPart) - 1];
			if (numbered !== undefined && sub.includes(numbered)) return numbered;
		}
		if (sub.length > 0) return sub[0]!;
		if (matches.length > 0) return matches[0]!;
	}

	if (!/^\d+$/.test(numberPart)) return null;
	const ordinal = Number(numberPart);
	if (ordinal < 1 || ordinal > subsections.length) return null;
	return subsections[ordinal - 1]!;
}

function normalizeHeading(heading: string): string {
	return heading
		.replace(/^\s*#+\s*/, "")
		.trim()
		.toLowerCase();
}

/** How many characters of body text a card preview keeps. */
const CARD_PREVIEW_MAX = 220;

/**
 * Body text for a card (library grid, branches, feedback): the result
 * document without its `#` title line or markdown markers, on one line.
 * This is the one place a preview is cleaned - the mappers store its
 * output as `summaryPreview` and cards render that as is (it works on
 * the document's lines, so it must see the raw document, not text that
 * was already flattened). Capped so the 300-character SQL preview window
 * always suffices (the card clamps to two lines regardless).
 * Total (never crashes on missing/empty results) and pure.
 */
export function cardSummaryPreview(str: unknown): string {
	if (typeof str !== "string" || str === "") return "";
	const lines = str
		.split("\n")
		.map((line) => line.trim())
		.filter((line) => line !== "" && line !== "---");
	// the leading `#` title is shown on the card already; section
	// headings keep their text, only the markers go
	const bodyStart = lines[0]?.startsWith("#") ? 1 : 0;
	const text = lines
		.slice(bodyStart)
		.map((line) =>
			line
				.replace(/^#{1,6}\s*/, "")
				.replace(/^[-*+]\s+/, "")
				.replace(/^>\s*/, "")
				.replace(/\*\*(.+?)\*\*/g, "$1")
				.replace(/\*(.+?)\*/g, "$1")
				.replace(/`([^`]*)`/g, "$1")
		)
		.join(" ")
		.replace(/\s+/g, " ")
		.trim();
	// cut by user-perceived characters, never through an emoji
	const cut = truncateGraphemes(text, CARD_PREVIEW_MAX);
	return cut.length < text.length ? `${cut.trimEnd()}…` : text;
}

/**
 * Preview line for an unfinished (draft) session: the last thing the user
 * actually said (blank turns and the skip-question sentinel do not count). `undefined` for a finished idea (non-empty result) or a draft
 * with nothing said yet.
 */
export function draftSummaryOf(
	result: string | null | undefined,
	transcript: { role: string; content: string }[] | null | undefined
): string | undefined {
	if (result) return undefined;
	// the "ask a different question" sentinel is recorded as a user turn
	// but is not something the user said
	return transcript
		?.filter(
			(message) =>
				message.role === "user" &&
				message.content.trim() !== "" &&
				message.content !== ASK_A_DIFFERENT_QUESTION
		)
		.pop()?.content;
}

/** The finished feedback (it has a result): what feedback counts and
 * stacks show. Unfinished drafts are listed on their own, as drafts. */
export function finishedFeedback<T extends { isDraft?: boolean | null }>(
	feedback: T[] | null | undefined
): T[] {
	return (feedback ?? []).filter((item) => !item.isDraft);
}
