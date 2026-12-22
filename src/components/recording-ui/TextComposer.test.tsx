import { describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { useState } from "react";

import { TextComposer } from "./RecordingWarnings";

function Composer({ onSend }: { onSend: () => void }) {
	const [value, setValue] = useState("");
	return <TextComposer value={value} onChange={setValue} onSend={onSend} />;
}

describe("TextComposer", () => {
	it("follows the direction of what is typed", () => {
		render(<Composer onSend={() => {}} />);
		expect(screen.getByLabelText("Type your response")).toHaveAttribute("dir", "auto");
	});

	it("sends on Enter", async () => {
		const onSend = vi.fn();
		render(<Composer onSend={onSend} />);
		const user = userEvent.setup();
		await user.type(screen.getByLabelText("Type your response"), "hello{Enter}");
		expect(onSend).toHaveBeenCalledTimes(1);
	});

	it("inserts a newline on Shift+Enter instead of sending", async () => {
		const onSend = vi.fn();
		render(<Composer onSend={onSend} />);
		const user = userEvent.setup();
		const box = screen.getByLabelText("Type your response");
		await user.type(box, "line one{Shift>}{Enter}{/Shift}line two");
		expect(box).toHaveValue("line one\nline two");
		expect(onSend).not.toHaveBeenCalled();
	});

	it("does not send whitespace-only text", async () => {
		const onSend = vi.fn();
		render(<Composer onSend={onSend} />);
		const user = userEvent.setup();
		await user.type(screen.getByLabelText("Type your response"), "   {Enter}");
		expect(onSend).not.toHaveBeenCalled();
		expect(screen.getByRole("button", { name: "Send message" })).toHaveAttribute(
			"aria-disabled",
			"true"
		);
	});

	it("does not send on the Enter that commits an input-method candidate", async () => {
		const onSend = vi.fn();
		render(<Composer onSend={onSend} />);
		const user = userEvent.setup();
		const box = screen.getByLabelText("Type your response");
		await user.type(box, "にほんご");
		// Chromium/Firefox flag the committing keydown as composing
		fireEvent.keyDown(box, { key: "Enter", isComposing: true });
		// WebKit reports isComposing false there, but keyCode 229
		fireEvent.keyDown(box, { key: "Enter", keyCode: 229 });
		expect(onSend).not.toHaveBeenCalled();
		// a plain Enter afterwards still sends
		fireEvent.keyDown(box, { key: "Enter", keyCode: 13 });
		expect(onSend).toHaveBeenCalledTimes(1);
	});
});
