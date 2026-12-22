import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import { mockInvoke } from "@src/test/mock-tauri";
import { invoke } from "@tauri-apps/api/core";
import { SnackbarProvider } from "@ds/Snackbar";
import IdeaTitleBar from "./IdeaTitleBar";
import type { IdeaDetail } from "@src/types";

const idea: IdeaDetail = {
	id: "i1",
	title: "Original title",
	isOwnIdea: true
} as IdeaDetail;

function renderBar(overrides: Partial<IdeaDetail> = {}) {
	return render(
		<SnackbarProvider>
			<IdeaTitleBar idea={{ ...idea, ...overrides }} isOwnIdea={true} />
		</SnackbarProvider>
	);
}

async function startEditing(user: ReturnType<typeof userEvent.setup>) {
	await user.click(screen.getByRole("button", { name: "Rename idea" }));
	return screen.getByLabelText("Idea title");
}

describe("IdeaTitleBar rename", () => {
	it("commits a valid title through update_idea", async () => {
		const user = userEvent.setup();
		mockInvoke({ update_idea: () => ({ id: "i1" }) });
		renderBar();
		const input = await startEditing(user);
		await user.clear(input);
		await user.type(input, "Better title{Enter}");
		expect(screen.getByText("Better title")).toBeInTheDocument();
		await waitFor(() =>
			expect(
				vi
					.mocked(invoke)
					.mock.calls.some(
						([cmd, args]) =>
							cmd === "update_idea" &&
							(args as { title?: string }).title === "Better title"
					)
			).toBe(true)
		);
	});

	it("rejects an empty title with an error snackbar", async () => {
		const user = userEvent.setup();
		mockInvoke({ update_idea: () => ({ id: "i1" }) });
		renderBar();
		const input = await startEditing(user);
		await user.clear(input);
		await user.type(input, "   {Enter}");
		expect(await screen.findByText("Error: Title field is empty")).toBeInTheDocument();
		// the original title is untouched
		expect(screen.getByText("Original title")).toBeInTheDocument();
	});

	it("reverts the displayed title when the save fails", async () => {
		const user = userEvent.setup();
		mockInvoke({
			update_idea: () => {
				throw new Error("db locked");
			}
		});
		renderBar();
		const input = await startEditing(user);
		await user.clear(input);
		await user.type(input, "Doomed title{Enter}");
		expect(await screen.findByText("Error: Could not save the new title")).toBeInTheDocument();
		// optimistic update rolled back
		await waitFor(() => expect(screen.getByText("Original title")).toBeInTheDocument());
		expect(screen.queryByText("Doomed title")).not.toBeInTheDocument();
	});

	it("Escape discards the draft without saving", async () => {
		const user = userEvent.setup();
		mockInvoke({ update_idea: () => ({ id: "i1" }) });
		renderBar();
		const input = await startEditing(user);
		await user.clear(input);
		await user.type(input, "Discarded{Escape}");
		expect(screen.getByText("Original title")).toBeInTheDocument();
		expect(
			vi
				.mocked((await import("@tauri-apps/api/core")).invoke)
				.mock.calls.every(
					([cmd, args]) => !(cmd === "update_idea" && (args as { title?: string }).title)
				)
		).toBe(true);
	});
});

// Removing a focused input can fire `blur` (WebKit/Chromium webviews do)
// while React is committing the keydown's state change, i.e. with the
// previous render's onBlur closure. Simulate that by firing blur inside
// the same act() scope as the keydown, before the re-render lands.
function keyThenRemovalBlur(input: HTMLElement, key: string) {
	act(() => {
		fireEvent.keyDown(input, { key });
		fireEvent.blur(input);
	});
}

function updateIdeaTitles(): (string | undefined)[] {
	return vi
		.mocked(invoke)
		.mock.calls.filter(([cmd]) => cmd === "update_idea")
		.map(([, args]) => (args as { title?: string }).title);
}

describe("IdeaTitleBar edit session finishes exactly once", () => {
	it("Escape followed by a removal blur does not commit the draft", async () => {
		const user = userEvent.setup();
		mockInvoke({ update_idea: () => ({ id: "i1" }) });
		renderBar();
		const input = await startEditing(user);
		await user.clear(input);
		await user.type(input, "Discarded");
		keyThenRemovalBlur(input, "Escape");
		expect(screen.getByText("Original title")).toBeInTheDocument();
		await Promise.resolve();
		expect(updateIdeaTitles()).toEqual([]);
	});

	it("Enter followed by a removal blur renames once", async () => {
		const user = userEvent.setup();
		mockInvoke({ update_idea: () => ({ id: "i1" }) });
		renderBar();
		const input = await startEditing(user);
		await user.clear(input);
		await user.type(input, "Renamed");
		keyThenRemovalBlur(input, "Enter");
		expect(screen.getByText("Renamed")).toBeInTheDocument();
		await waitFor(() => expect(updateIdeaTitles()).toEqual(["Renamed"]));
	});

	it("the finish button saves once even though clicking it blurs the input", async () => {
		const user = userEvent.setup();
		mockInvoke({ update_idea: () => ({ id: "i1" }) });
		renderBar();
		const input = await startEditing(user);
		await user.clear(input);
		await user.type(input, "Clicked");
		await user.click(screen.getByRole("button", { name: "Finish editing" }));
		await waitFor(() => expect(updateIdeaTitles()).toEqual(["Clicked"]));
	});

	it("a new edit session after a finished one still saves", async () => {
		const user = userEvent.setup();
		mockInvoke({ update_idea: () => ({ id: "i1" }) });
		renderBar();
		let input = await startEditing(user);
		await user.type(input, "{Escape}");
		input = await startEditing(user);
		await user.clear(input);
		await user.type(input, "Second try{Enter}");
		await waitFor(() => expect(updateIdeaTitles()).toEqual(["Second try"]));
	});
});

describe("IdeaTitleBar delete", () => {
	it("shows a countdown and announces the armed state once", () => {
		vi.useFakeTimers();
		try {
			mockInvoke({});
			renderBar();
			const status = screen.getByRole("status");
			expect(status).toBeEmptyDOMElement();

			fireEvent.click(screen.getByRole("button", { name: "Delete" }));
			const armed = screen.getByRole("button", { name: /Delete idea\?/ });
			expect(armed).toHaveTextContent("Delete idea? (5s)");
			expect(status).toHaveTextContent("Click again to delete, resets in 5 seconds");
			expect(armed).not.toContainElement(status);

			act(() => {
				vi.advanceTimersByTime(2000);
			});
			expect(armed).toHaveTextContent("Delete idea? (3s)");
			expect(status).toHaveTextContent("Click again to delete, resets in 5 seconds");

			act(() => {
				vi.advanceTimersByTime(3000);
			});
			expect(screen.getByRole("button", { name: "Delete" })).toBeInTheDocument();
			expect(status).toBeEmptyDOMElement();
		} finally {
			vi.useRealTimers();
		}
	});

	it("deletes on the second click", async () => {
		mockInvoke({ delete_idea: () => null });
		const assign = vi.fn();
		vi.stubGlobal("location", {
			...window.location,
			set href(v: string) {
				assign(v);
			}
		});
		try {
			renderBar();
			fireEvent.click(screen.getByRole("button", { name: "Delete" }));
			fireEvent.click(screen.getByRole("button", { name: /Delete idea\?/ }));
			await waitFor(() => expect(assign).toHaveBeenCalledWith("/dashboard"));
		} finally {
			vi.unstubAllGlobals();
		}
	});
});

describe("IdeaTitleBar actions", () => {
	it("offers continuation only for owned completed ideas", () => {
		renderBar({ summary: "# My idea" });
		expect(screen.getByRole("link", { name: "Continue thinking" })).toBeInTheDocument();
	});

	it("keeps the export note out of the button row so the buttons share one height", () => {
		renderBar();
		const row = screen.getByRole("group");
		for (const name of ["Add Note", "Share with another Brainstory user", "Delete"]) {
			// each action is a direct child of the row: wrapping one in a
			// column with the note made the stretched row double height
			expect(screen.getByRole("button", { name }).parentElement).toBe(row);
		}
		expect(row).not.toContainElement(screen.getByText(/Exports the summary only/));
	});

	it("offers Give Feedback on someone else's idea instead of Add Note", () => {
		render(
			<SnackbarProvider>
				<IdeaTitleBar idea={{ ...idea, creatorName: "Ada" }} isOwnIdea={false} />
			</SnackbarProvider>
		);
		expect(screen.getByRole("link", { name: "Give Feedback" })).toBeInTheDocument();
		expect(screen.queryByRole("button", { name: "Add Note" })).not.toBeInTheDocument();
	});

	it("adds a note through add_idea_note", async () => {
		const user = userEvent.setup();
		mockInvoke({ add_idea_note: () => ({ id: "i1" }) });
		renderBar();
		await user.click(screen.getByRole("button", { name: "Add Note" }));
		expect(screen.getByRole("dialog", { name: "Add a note" })).toBeInTheDocument();
		const textarea = screen.getByLabelText("Note");
		await user.type(textarea, "Follow up with the design team");
		await user.click(screen.getByRole("button", { name: "Save note" }));
		await waitFor(() => {
			const call = vi.mocked(invoke).mock.calls.find(([cmd]) => cmd === "add_idea_note");
			expect(call?.[1]).toEqual({
				ideaId: "i1",
				note: "Follow up with the design team"
			});
		});
	});
});

describe("IdeaTitleBar overlapping renames", () => {
	/** update_idea calls that stay pending until the test settles them */
	function pendingRenames() {
		const calls: { title: string; resolve: () => void; reject: (e: unknown) => void }[] = [];
		mockInvoke({
			update_idea: (args) =>
				new Promise((resolve, reject) => {
					calls.push({
						title: (args as { title: string }).title,
						resolve: () => resolve({ id: "i1" }),
						reject
					});
				})
		});
		return calls;
	}

	async function rename(user: ReturnType<typeof userEvent.setup>, title: string) {
		const input = await startEditing(user);
		await user.clear(input);
		await user.type(input, `${title}{Enter}`);
	}

	it("an older rename failing late does not undo the newer one", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		const user = userEvent.setup();
		const calls = pendingRenames();
		const onTitleSaved = vi.fn();
		render(
			<SnackbarProvider>
				<IdeaTitleBar idea={idea} isOwnIdea={true} onTitleSaved={onTitleSaved} />
			</SnackbarProvider>
		);
		await rename(user, "B");
		await rename(user, "C");
		expect(calls.map((c) => c.title)).toEqual(["B", "C"]);

		await act(async () => calls[1]!.resolve());
		await act(async () => calls[0]!.reject(new Error("db locked")));
		expect(await screen.findByText("Error: Could not save the new title")).toBeInTheDocument();
		// the database holds C, and so does the page
		expect(screen.getByRole("heading", { level: 1 })).toHaveTextContent("C");
		expect(onTitleSaved.mock.calls).toEqual([["C"]]);
		vi.restoreAllMocks();
	});

	it("the newer rename failing falls back to the title the backend last confirmed", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		const user = userEvent.setup();
		const calls = pendingRenames();
		const onTitleSaved = vi.fn();
		render(
			<SnackbarProvider>
				<IdeaTitleBar idea={idea} isOwnIdea={true} onTitleSaved={onTitleSaved} />
			</SnackbarProvider>
		);
		await rename(user, "B");
		await rename(user, "C");

		await act(async () => calls[0]!.resolve());
		await act(async () => calls[1]!.reject(new Error("db locked")));
		// B was saved, C was not: neither the original title nor C
		await waitFor(() =>
			expect(screen.getByRole("heading", { level: 1 })).toHaveTextContent("B")
		);
		expect(onTitleSaved.mock.calls).toEqual([["B"]]);
		vi.restoreAllMocks();
	});

	it("an older success arriving after a newer one does not overwrite it", async () => {
		const user = userEvent.setup();
		const calls = pendingRenames();
		const onTitleSaved = vi.fn();
		render(
			<SnackbarProvider>
				<IdeaTitleBar idea={idea} isOwnIdea={true} onTitleSaved={onTitleSaved} />
			</SnackbarProvider>
		);
		await rename(user, "B");
		await rename(user, "C");
		await act(async () => calls[1]!.resolve());
		await act(async () => calls[0]!.resolve());
		expect(onTitleSaved.mock.calls).toEqual([["C"]]);
		expect(screen.getByRole("heading", { level: 1 })).toHaveTextContent("C");
	});

	it("the newer rename failing first still ends on the older one once it is saved", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		const user = userEvent.setup();
		const calls = pendingRenames();
		const onTitleSaved = vi.fn();
		render(
			<SnackbarProvider>
				<IdeaTitleBar idea={idea} isOwnIdea={true} onTitleSaved={onTitleSaved} />
			</SnackbarProvider>
		);
		await rename(user, "B");
		await rename(user, "C");
		await act(async () => calls[1]!.reject(new Error("db locked")));
		await act(async () => calls[0]!.resolve());
		expect(onTitleSaved.mock.calls).toEqual([["B"]]);
		expect(screen.getByRole("heading", { level: 1 })).toHaveTextContent(/^B$/);
		vi.restoreAllMocks();
	});

	it("overlapping renames that all fail end on the original title", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		const user = userEvent.setup();
		const calls = pendingRenames();
		renderBar();
		await rename(user, "B");
		await rename(user, "C");
		await act(async () => calls[1]!.reject(new Error("db locked")));
		await act(async () => calls[0]!.reject(new Error("db locked")));
		expect(screen.getByRole("heading", { level: 1 })).toHaveTextContent("Original title");
		vi.restoreAllMocks();
	});
});

describe("IdeaTitleBar export", () => {
	it("reports why an export failed, not only that it did", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		const user = userEvent.setup();
		mockInvoke({
			export_idea: () => {
				throw "Permission denied (os error 13)";
			}
		});
		renderBar();
		await user.click(
			screen.getByRole("button", { name: "Share with another Brainstory user" })
		);
		expect(
			await screen.findByText("Could not export: Permission denied (os error 13)")
		).toBeInTheDocument();
		expect(screen.getByRole("button", { name: "Export failed" })).toBeInTheDocument();
		vi.restoreAllMocks();
	});

	it("shows the export note only where an export is offered", () => {
		mockInvoke({});
		renderBar({ type: "continuation", summary: "# Continued" });
		expect(
			screen.queryByRole("button", { name: "Share with another Brainstory user" })
		).not.toBeInTheDocument();
		expect(screen.queryByText(/Exports the summary only/)).not.toBeInTheDocument();
	});
});

describe("IdeaTitleBar delete confirmation text", () => {
	function armed(props: Partial<React.ComponentProps<typeof IdeaTitleBar>>) {
		mockInvoke({});
		render(
			<SnackbarProvider>
				<IdeaTitleBar idea={idea} isOwnIdea={true} {...props} />
			</SnackbarProvider>
		);
		fireEvent.click(screen.getByRole("button", { name: "Delete" }));
		return screen.getByRole("button", { name: /Delete idea/ });
	}

	it("names finished feedback and drafts", () => {
		expect(armed({ feedbackCount: 2, feedbackDraftCount: 1 })).toHaveTextContent(
			"Delete idea and 2 feedback items and 1 feedback draft? (5s)"
		);
	});

	it("warns about feedback it could not count", () => {
		expect(armed({ feedbackUnknown: true })).toHaveTextContent(
			"Delete idea and any feedback? (5s)"
		);
	});
});
