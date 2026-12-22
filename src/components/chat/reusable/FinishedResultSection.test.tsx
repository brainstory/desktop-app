import { describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import FinishedResultSection from "./FinishedResultSection";

describe("FinishedResultSection", () => {
	it("shows a failed save with a retry instead of the 'Hang tight' spinner", async () => {
		const onRetrySave = vi.fn();
		render(
			<FinishedResultSection
				ideaId="idea-1"
				result="# My summary"
				readyForFinish={false}
				isComplete
				saveError="disk full"
				onRetrySave={onRetrySave}
			/>
		);
		expect(screen.queryByText(/Hang tight/)).not.toBeInTheDocument();
		const alert = screen.getByRole("alert");
		expect(alert).toHaveTextContent("Couldn’t save your summary");
		expect(alert).toHaveTextContent("disk full");
		// the generated summary is kept
		expect(screen.getByRole("heading", { name: "My summary" })).toBeInTheDocument();

		await userEvent.setup().click(screen.getByRole("button", { name: "Try saving again" }));
		expect(onRetrySave).toHaveBeenCalledTimes(1);
	});

	it("moves focus to the 'Open your idea' link once the summary is saved", () => {
		const props = { ideaId: "idea-1", result: "# My summary", isComplete: true };
		const { rerender } = render(<FinishedResultSection {...props} readyForFinish={false} />);
		expect(screen.queryByRole("link", { name: /Open your idea/ })).not.toBeInTheDocument();

		rerender(<FinishedResultSection {...props} readyForFinish />);
		const cta = screen.getByRole("link", { name: /Open your idea/ });
		expect(cta).toHaveAttribute("href", "/idea?id=idea-1");
		expect(cta).toHaveFocus();
		// and the outcome is announced, not only shown
		expect(screen.getByRole("status")).toHaveTextContent("Finished! Saved your summary");
	});

	it("shows the saving spinner while the save is pending", () => {
		render(
			<FinishedResultSection
				ideaId="idea-1"
				result="# My summary"
				readyForFinish={false}
				isComplete
			/>
		);
		expect(screen.getByText(/Hang tight/)).toBeInTheDocument();
		expect(screen.queryByRole("alert")).not.toBeInTheDocument();
	});
});
