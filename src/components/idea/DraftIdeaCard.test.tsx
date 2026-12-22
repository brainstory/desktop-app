import { afterEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { mockInvoke } from "@src/test/mock-tauri";
import { SnackbarProvider } from "@ds/Snackbar";
import DraftIdeaCard from "./DraftIdeaCard";

afterEach(() => {
	vi.useRealTimers();
});

/** mockInvoke plus the user record the dates on the page are read with */
function mockPage(handlers: Record<string, (args: unknown) => unknown>) {
	mockInvoke({
		get_user: () => ({ created_at: "2026-01-01T00:00:00", timezone: "UTC" }),
		...handlers
	});
}

function deleteButton(): HTMLElement {
	return screen.getByRole("button", { name: /delete draft/i });
}

describe("DraftIdeaCard delete", () => {
	it("announces the armed state once, outside the labelled button", () => {
		vi.useFakeTimers();
		mockPage({});
		render(
			<SnackbarProvider>
				<DraftIdeaCard id="d1" draftSummary="half a thought" />
			</SnackbarProvider>
		);
		const status = screen.getByRole("status");
		expect(status).toBeEmptyDOMElement();

		fireEvent.click(deleteButton());
		expect(deleteButton()).toHaveAccessibleName("Confirm delete draft");
		expect(deleteButton()).toHaveTextContent("Really delete? (5s)");
		expect(status).toHaveTextContent("Click again to delete, resets in 5 seconds");
		// the live region is not inside the button (whose aria-label would
		// override it) and does not change on every countdown tick
		expect(deleteButton()).not.toContainElement(status);
		act(() => {
			vi.advanceTimersByTime(1000);
		});
		expect(deleteButton()).toHaveTextContent("Really delete? (4s)");
		expect(status).toHaveTextContent("Click again to delete, resets in 5 seconds");

		act(() => {
			vi.advanceTimersByTime(4000);
		});
		expect(deleteButton()).toHaveAccessibleName("Delete draft");
		expect(status).toBeEmptyDOMElement();
	});

	it("deletes on the second click and tells the parent", async () => {
		const onDeleted = vi.fn();
		mockPage({ delete_idea: () => null });
		render(
			<SnackbarProvider>
				<DraftIdeaCard id="d1" onDeleted={onDeleted} />
			</SnackbarProvider>
		);
		fireEvent.click(deleteButton());
		fireEvent.click(deleteButton());
		await waitFor(() => expect(onDeleted).toHaveBeenCalledWith("d1"));
	});

	it("surfaces a failed delete instead of only logging it", async () => {
		const onDeleted = vi.fn();
		vi.spyOn(console, "error").mockImplementation(() => {});
		mockPage({
			delete_idea: () => {
				throw new Error("db locked");
			}
		});
		render(
			<SnackbarProvider>
				<DraftIdeaCard id="d1" onDeleted={onDeleted} />
			</SnackbarProvider>
		);
		fireEvent.click(deleteButton());
		fireEvent.click(deleteButton());
		expect(await screen.findByText("Error: Could not delete this draft")).toBeInTheDocument();
		expect(onDeleted).not.toHaveBeenCalled();
	});
});

describe("DraftIdeaCard resume link", () => {
	it("resumes an original idea draft by its id", () => {
		mockPage({});
		render(
			<SnackbarProvider>
				<DraftIdeaCard id="d1" draftSummary="half a thought" />
			</SnackbarProvider>
		);
		const link = screen.getByRole("link", { name: /half a thought/ });
		expect(link).toHaveAttribute("href", "/chat?id=d1");
		expect(link).toHaveTextContent("Draft");
		expect(link).not.toHaveTextContent(/feedback/i);
	});

	it("resumes a feedback draft as a feedback chat on its idea", () => {
		mockPage({});
		render(
			<DraftIdeaCard
				id="fd1"
				parentId="p1"
				parentTitle="Party plan"
				draftSummary="more cake"
			/>
		);
		const link = screen.getByRole("link", { name: /Feedback on: Party plan/ });
		expect(link).toHaveAttribute("href", "/chat?parentId=p1&id=fd1");
		expect(link).toHaveTextContent("Feedback draft");
	});

	it("leaves out 'Feedback on' where the idea is already on screen", () => {
		mockPage({});
		render(
			<SnackbarProvider>
				<DraftIdeaCard id="fd1" parentId="p1" draftSummary="more cake" />
			</SnackbarProvider>
		);
		const link = screen.getByRole("link", { name: /Feedback draft/ });
		expect(link).toHaveAttribute("href", "/chat?parentId=p1&id=fd1");
		expect(link).not.toHaveTextContent("Feedback on:");
	});
});

describe("DraftIdeaCard contrast", () => {
	it("draft summary text is stone-500 on white (4.8:1), not stone-400 (2.5:1)", () => {
		mockPage({});
		render(
			<SnackbarProvider>
				<DraftIdeaCard id="d1" draftSummary="half a thought" />
			</SnackbarProvider>
		);
		const summary = screen.getByText("half a thought");
		expect(summary).toHaveClass("text-stone-500");
		expect(summary).not.toHaveClass("text-stone-400");
	});
});
