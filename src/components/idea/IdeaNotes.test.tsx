import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";

import { mockInvoke } from "@src/test/mock-tauri";
import IdeaNotes from "./IdeaNotes";
import type { IdeaNote } from "@src/types";

/** mockInvoke plus the user record the dates on the page are read with */
function mockPage(handlers: Record<string, (args: unknown) => unknown>) {
	mockInvoke({
		get_user: () => ({ created_at: "2026-01-01T00:00:00", timezone: "UTC" }),
		...handlers
	});
}

const notes: IdeaNote[] = [
	{ id: "n1", text: "First thought", createdAt: "2026-01-02T10:00:00" },
	{ id: "n2", text: "Second thought", createdAt: "2026-01-03T10:00:00" }
];

describe("IdeaNotes", () => {
	it("renders nothing without notes", () => {
		const { container } = render(<IdeaNotes ideaId="i1" notes={[]} onChanged={() => {}} />);
		expect(container).toBeEmptyDOMElement();
	});

	it("lists the notes", () => {
		mockPage({});
		render(<IdeaNotes ideaId="i1" notes={notes} onChanged={() => {}} />);
		expect(screen.getByText("First thought")).toBeInTheDocument();
		expect(screen.getByText("Second thought")).toBeInTheDocument();
	});

	it("edits one note through update_idea_note", async () => {
		const user = userEvent.setup();
		mockPage({ update_idea_note: () => ({ id: "i1", noteId: "n2" }) });
		const onChanged = vi.fn();
		render(<IdeaNotes ideaId="i1" notes={notes} onChanged={onChanged} />);

		await user.click(screen.getAllByRole("button", { name: "Edit" })[1]!);
		const textarea = screen.getByLabelText("Note");
		expect(textarea).toHaveValue("Second thought");
		await user.clear(textarea);
		await user.type(textarea, "Second thought fixed");
		await user.click(screen.getByRole("button", { name: "Save changes" }));

		await waitFor(() => {
			const call = vi.mocked(invoke).mock.calls.find(([cmd]) => cmd === "update_idea_note");
			expect(call?.[1]).toEqual({
				ideaId: "i1",
				noteId: "n2",
				note: "Second thought fixed"
			});
		});
		expect(onChanged).toHaveBeenCalled();
	});

	it("removes a note on the second click", async () => {
		const user = userEvent.setup();
		mockPage({ delete_idea_note: () => ({ id: "i1", noteId: "n1" }) });
		const onChanged = vi.fn();
		render(<IdeaNotes ideaId="i1" notes={notes} onChanged={onChanged} />);

		await user.click(screen.getAllByRole("button", { name: "Remove" })[0]!);
		await user.click(screen.getByRole("button", { name: /Remove\?/ }));

		await waitFor(() =>
			expect(vi.mocked(invoke)).toHaveBeenCalledWith("delete_idea_note", {
				ideaId: "i1",
				noteId: "n1"
			})
		);
		expect(onChanged).toHaveBeenCalled();
	});

	it("keeps the note visible and reports a failed remove", async () => {
		const user = userEvent.setup();
		mockPage({
			delete_idea_note: () => {
				throw new Error("db locked");
			}
		});
		const onChanged = vi.fn();
		render(<IdeaNotes ideaId="i1" notes={notes} onChanged={onChanged} />);

		await user.click(screen.getAllByRole("button", { name: "Remove" })[0]!);
		await user.click(screen.getByRole("button", { name: /Remove\?/ }));

		expect(await screen.findByRole("alert")).toHaveTextContent("db locked");
		expect(screen.getByText("First thought")).toBeInTheDocument();
		expect(onChanged).not.toHaveBeenCalled();
	});
});

describe("IdeaNotes callbacks and announcements", () => {
	it("calls onChanged without the delete command's result", async () => {
		// the page's refresh callback takes its own first argument (a
		// failure message): the {id, noteId} result must not land there
		const user = userEvent.setup();
		mockPage({ delete_idea_note: () => ({ id: "i1", noteId: "n1" }) });
		const onChanged = vi.fn();
		render(<IdeaNotes ideaId="i1" notes={notes} onChanged={onChanged} />);
		await user.click(screen.getAllByRole("button", { name: "Remove" })[0]!);
		await user.click(screen.getByRole("button", { name: /Remove\?/ }));
		await waitFor(() => expect(onChanged).toHaveBeenCalledTimes(1));
		expect(onChanged.mock.calls[0]).toEqual([]);
	});

	it("announces the armed remove once, not on every countdown tick", () => {
		vi.useFakeTimers();
		try {
			mockPage({});
			render(<IdeaNotes ideaId="i1" notes={[notes[0]!]} onChanged={() => {}} />);
			// mounted before arming, so the text change is what is announced
			const status = screen.getByRole("status");
			expect(status).toBeEmptyDOMElement();

			fireEvent.click(screen.getByRole("button", { name: "Remove" }));
			const announced = "Click again to remove the note, resets in 5 seconds";
			expect(status).toHaveTextContent(announced);
			act(() => {
				vi.advanceTimersByTime(2000);
			});
			expect(screen.getByRole("button", { name: /Remove\?/ })).toHaveTextContent("(3s)");
			expect(status).toHaveTextContent(announced);
			act(() => {
				vi.advanceTimersByTime(3000);
			});
			expect(status).toBeEmptyDOMElement();
		} finally {
			vi.useRealTimers();
		}
	});
});
