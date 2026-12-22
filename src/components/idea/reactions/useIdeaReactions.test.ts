import { describe, expect, it, vi } from "vitest";
import { act, renderHook, waitFor } from "@testing-library/react";
import { mockInvoke } from "@src/test/mock-tauri";

import { useIdeaReactions } from "./useIdeaReactions";

describe("useIdeaReactions", () => {
	it("applies only the latest answer when two toggles race", async () => {
		const answers: ((isOn: boolean) => void)[] = [];
		mockInvoke({
			get_reactions: () => ({ sections: [], comments: [] }),
			toggle_section_reaction: () =>
				new Promise<boolean>((resolve) => {
					answers.push(resolve);
				})
		});
		const { result } = renderHook(() => useIdeaReactions("i1", () => {}));
		await waitFor(() => expect(result.current.sectionReactions).toEqual([]));

		act(() => result.current.toggleSectionReaction(2, "👍")); // on
		expect(result.current.sectionReactions).toHaveLength(1);
		act(() => result.current.toggleSectionReaction(2, "👍")); // off again
		expect(result.current.sectionReactions).toHaveLength(0);

		// the second (latest) answer arrives first, the stale one after it
		await act(async () => answers[1]!(false));
		await act(async () => answers[0]!(true));
		expect(result.current.sectionReactions).toEqual([]);
	});

	it("keeps the page usable when loading reactions fails", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		mockInvoke({
			get_reactions: () => {
				throw "no such table";
			}
		});
		const { result } = renderHook(() => useIdeaReactions("i1", () => {}));
		await waitFor(() => expect(console.error).toHaveBeenCalled());
		expect(result.current.sectionReactions).toEqual([]);
		vi.restoreAllMocks();
	});
});

describe("useIdeaReactions re-renders", () => {
	it("keeps the same state when the backend confirms the optimistic value", async () => {
		let answer: ((isOn: boolean) => void) | null = null;
		mockInvoke({
			get_reactions: () => ({ sections: [], comments: [] }),
			toggle_section_reaction: () =>
				new Promise<boolean>((resolve) => {
					answer = resolve;
				}),
			toggle_comment_reaction: () => true
		});
		const { result } = renderHook(() => useIdeaReactions("i1", () => {}));
		await waitFor(() => expect(result.current.sectionReactions).toEqual([]));

		act(() => result.current.toggleSectionReaction(2, "👍"));
		const optimistic = result.current.sectionReactions;
		expect(optimistic).toHaveLength(1);
		await act(async () => answer!(true));
		// same array: nothing downstream (the parsed document) re-renders
		expect(result.current.sectionReactions).toBe(optimistic);

		act(() => result.current.toggleCommentReaction("f1", 0, "👍"));
		const optimisticComments = result.current.commentReactions;
		await act(async () => {});
		expect(result.current.commentReactions).toBe(optimisticComments);
	});
});
