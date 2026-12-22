import { describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import { SnackbarProvider } from "@ds/Snackbar";
import StickyLoadingSection from "./StickyLoadingSection";

// the cancel button and the loading animation are exercised elsewhere;
// here only the truncation notice matters
vi.mock("@components/global/LoadingAnimation", () => ({ default: () => null }));
vi.mock("@components/chat/reusable/ChatStateNotification", () => ({
	CancelGenerationButton: () => null
}));

describe("StickyLoadingSection", () => {
	it("says nothing about truncation when the whole conversation fit", () => {
		render(<StickyLoadingSection isFinishedGenerating={false} ideaId="i1" droppedTurns={0} />);
		expect(screen.queryByText(/only read the last part/)).not.toBeInTheDocument();
	});

	it("offers retry and keep-draft when the generation stopped early", async () => {
		const onRetryGeneration = vi.fn();
		const onKeepDraft = vi.fn();
		render(
			<StickyLoadingSection
				isFinishedGenerating={false}
				ideaId="i1"
				generationStopped
				onRetryGeneration={onRetryGeneration}
				onKeepDraft={onKeepDraft}
			/>
		);
		expect(screen.getByRole("alert")).toHaveTextContent("Generation stopped early");
		await userEvent.click(screen.getByRole("button", { name: "Try again" }));
		expect(onRetryGeneration).toHaveBeenCalledTimes(1);
		await userEvent.click(screen.getByRole("button", { name: "Keep this draft" }));
		expect(onKeepDraft).toHaveBeenCalledTimes(1);
	});

	it("warns with the dropped turn count while generating and when finished", () => {
		const { rerender } = render(
			<StickyLoadingSection isFinishedGenerating={false} ideaId="i1" droppedTurns={14} />
		);
		expect(screen.getByText(/only read the last part/)).toBeInTheDocument();
		expect(screen.getByText(/14 earlier turns were left out/)).toBeInTheDocument();

		rerender(<StickyLoadingSection isFinishedGenerating ideaId="i1" droppedTurns={14} />);
		expect(screen.getByText(/14 earlier turns were left out/)).toBeInTheDocument();
		expect(screen.getByRole("link", { name: "Open your idea →" })).toBeInTheDocument();
	});

	it("says when long messages were cut short and when the summary was cut off", () => {
		const { rerender } = render(<StickyLoadingSection isFinishedGenerating ideaId="i1" />);
		expect(screen.queryByText(/could only read the beginning/)).not.toBeInTheDocument();
		expect(screen.queryByText(/stopped before it finished/)).not.toBeInTheDocument();

		rerender(
			<StickyLoadingSection
				isFinishedGenerating
				ideaId="i1"
				shortenedTurns={1}
				isIncomplete
			/>
		);
		expect(screen.getByText(/beginning of one long message/)).toBeInTheDocument();
		expect(screen.getByText(/stopped before it finished/)).toBeInTheDocument();
		// nothing was left out, so the other notice stays away
		expect(screen.queryByText(/only read the last part/)).not.toBeInTheDocument();
	});

	it("explains why the generation stopped", () => {
		render(
			<StickyLoadingSection
				isFinishedGenerating={false}
				ideaId="i1"
				generationStopped
				stopReason="The model ran out of memory. Use a smaller model or context window."
			/>
		);
		expect(screen.getByRole("alert")).toHaveTextContent("Use a smaller model");
	});

	describe("Copy as Markdown", () => {
		function renderFinished() {
			render(
				<SnackbarProvider>
					<StickyLoadingSection isFinishedGenerating ideaId="i1" result="# Summary" />
				</SnackbarProvider>
			);
		}
		function stubClipboard(writeText: (text: string) => Promise<void>) {
			// after userEvent.setup(), which installs its own clipboard stub
			Object.defineProperty(navigator, "clipboard", {
				configurable: true,
				value: { writeText }
			});
		}

		it("confirms the copy", async () => {
			const user = userEvent.setup();
			const writeText = vi.fn(async () => {});
			stubClipboard(writeText);
			renderFinished();
			await user.click(screen.getByRole("button", { name: "Copy as Markdown" }));
			expect(writeText).toHaveBeenCalledWith("# Summary");
			expect(await screen.findByText("Copied to the clipboard.")).toBeInTheDocument();
		});

		it("says so when the clipboard refuses, instead of looking copied", async () => {
			const logged = vi.spyOn(console, "error").mockImplementation(() => {});
			const user = userEvent.setup();
			stubClipboard(() => Promise.reject(new Error("NotAllowedError")));
			renderFinished();
			await user.click(screen.getByRole("button", { name: "Copy as Markdown" }));
			expect(await screen.findByRole("alert")).toHaveTextContent(/Couldn.t copy/);
			expect(screen.queryByText("Copied to the clipboard.")).not.toBeInTheDocument();
			logged.mockRestore();
		});
	});
});
