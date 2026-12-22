import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import { mockInvoke } from "@src/test/mock-tauri";
import NoteModal from "./NoteModal";

/** a save that stays pending until the test settles it */
function pendingSave() {
	let settle: { resolve: (v: unknown) => void; reject: (e: unknown) => void } | null = null;
	mockInvoke({
		add_idea_note: () =>
			new Promise((resolve, reject) => {
				settle = { resolve, reject };
			})
	});
	return {
		resolve: () => act(async () => settle!.resolve({ id: "i1" })),
		reject: (err: unknown) => act(async () => settle!.reject(err))
	};
}

async function startSaving(onClose: () => void, onSaved: () => void) {
	const user = userEvent.setup();
	const view = render(<NoteModal ideaId="i1" onClose={onClose} onSaved={onSaved} />);
	await user.type(screen.getByLabelText("Note"), "Remember the budget");
	await user.click(screen.getByRole("button", { name: "Save note" }));
	expect(screen.getByRole("button", { name: "Saving" })).toBeDisabled();
	return { user, view };
}

describe("NoteModal while a save is pending", () => {
	it("ignores Escape, the backdrop and the X, then reports the save", async () => {
		const save = pendingSave();
		const onClose = vi.fn();
		const onSaved = vi.fn();
		const { user } = await startSaving(onClose, onSaved);
		const dialog = screen.getByRole("dialog", { name: "Add a note" });

		// Escape: the browser synthesizes a cancelable `cancel`
		const cancel = new Event("cancel", { cancelable: true });
		fireEvent(dialog, cancel);
		expect(cancel.defaultPrevented).toBe(true);
		await user.click(screen.getByRole("button", { name: "Close modal" }));
		fireEvent.click(dialog.querySelector("[aria-hidden='true']")!);
		expect(onClose).not.toHaveBeenCalled();
		expect(dialog).toHaveAttribute("open");

		await save.resolve();
		expect(onSaved).toHaveBeenCalledTimes(1);
		await waitFor(() => expect(onClose).toHaveBeenCalledTimes(1));
	});

	it("keeps the typed text and shows the error when the save fails after a dismiss attempt", async () => {
		const save = pendingSave();
		const onClose = vi.fn();
		const onSaved = vi.fn();
		await startSaving(onClose, onSaved);
		fireEvent(
			screen.getByRole("dialog", { name: "Add a note" }),
			new Event("cancel", { cancelable: true })
		);

		await save.reject("database is locked");
		expect(await screen.findByRole("alert")).toHaveTextContent("database is locked");
		expect(screen.getByLabelText("Note")).toHaveValue("Remember the budget");
		expect(onSaved).not.toHaveBeenCalled();
		expect(onClose).not.toHaveBeenCalled();
	});

	it("still tells the page about a stored note when the modal was unmounted meanwhile", async () => {
		const save = pendingSave();
		const onClose = vi.fn();
		const onSaved = vi.fn();
		const { view } = await startSaving(onClose, onSaved);
		view.unmount();
		await save.resolve();
		expect(onSaved).toHaveBeenCalledTimes(1);
	});

	it("closes normally on Escape when nothing is being saved", () => {
		mockInvoke({});
		const onClose = vi.fn();
		render(<NoteModal ideaId="i1" onClose={onClose} onSaved={() => {}} />);
		const cancel = new Event("cancel", { cancelable: true });
		fireEvent(screen.getByRole("dialog", { name: "Add a note" }), cancel);
		expect(cancel.defaultPrevented).toBe(false);
		expect(onClose).toHaveBeenCalledTimes(1);
	});
});
