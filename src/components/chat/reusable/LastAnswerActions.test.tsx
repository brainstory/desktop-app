import { afterEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import LastAnswerActions from "./LastAnswerActions";

describe("LastAnswerActions", () => {
	afterEach(() => vi.useRealTimers());

	it("announces an armed Remove once, not once per countdown second", () => {
		vi.useFakeTimers();
		const onRemove = vi.fn();
		render(<LastAnswerActions lastAnswer="an answer" onEdit={() => {}} onRemove={onRemove} />);
		// the live region exists before it has anything to say
		const status = screen.getByRole("status");
		expect(status).toBeEmptyDOMElement();

		fireEvent.click(screen.getByText("Remove"));
		const announced = status.textContent;
		expect(announced).toBe("Click again to remove the answer, resets in 5 seconds");
		// the visible countdown ticks; the announcement does not change
		act(() => {
			vi.advanceTimersByTime(2000);
		});
		expect(screen.getByText("Remove? (3s)")).toBeInTheDocument();
		expect(status.textContent).toBe(announced);

		act(() => {
			vi.advanceTimersByTime(3000);
		});
		expect(status).toBeEmptyDOMElement();
		expect(onRemove).not.toHaveBeenCalled();
	});

	it("offers to send an unanswered message again", async () => {
		const onResend = vi.fn();
		const { rerender } = render(
			<LastAnswerActions lastAnswer="an answer" onEdit={() => {}} onRemove={() => {}} />
		);
		expect(screen.queryByRole("button", { name: "Send again" })).not.toBeInTheDocument();
		rerender(
			<LastAnswerActions
				lastAnswer="an answer"
				onEdit={() => {}}
				onRemove={() => {}}
				onResend={onResend}
			/>
		);
		expect(screen.getByText(/not answered yet/)).toBeInTheDocument();
		await userEvent.click(screen.getByRole("button", { name: "Send again" }));
		expect(onResend).toHaveBeenCalledTimes(1);
	});
});

describe("LastAnswerActions keyboard", () => {
	it("Escape discards the edit, Cmd+Enter saves it", async () => {
		const onEdit = vi.fn();
		render(<LastAnswerActions lastAnswer="orginal" onEdit={onEdit} onRemove={() => {}} />);
		const user = userEvent.setup();
		await user.click(screen.getByText("Edit"));

		const box = screen.getByLabelText("Edit your last answer");
		await user.clear(box);
		await user.type(box, "corrected");

		// Cmd+Enter saves the corrected answer
		await user.keyboard("{Meta>}{Enter}{/Meta}");
		expect(onEdit).toHaveBeenCalledWith("corrected");
		expect(screen.queryByLabelText("Edit your last answer")).not.toBeInTheDocument();

		// Escape discards without saving
		await user.click(screen.getByText("Edit"));
		await user.type(screen.getByLabelText("Edit your last answer"), " more");
		await user.keyboard("{Escape}");
		expect(onEdit).toHaveBeenCalledTimes(1);
		expect(screen.queryByLabelText("Edit your last answer")).not.toBeInTheDocument();
	});
});
