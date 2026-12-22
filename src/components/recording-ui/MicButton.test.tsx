import { describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import { CONVERSATION_STATE } from "@src/const";
import { MicButton, MicPermissionDenied } from "./MicButton";
import { micToggleLocked, type MicGate } from "./micGate";

function renderMic(isDisabled: boolean, onToggle = vi.fn()) {
	render(
		<MicButton
			isRecording={false}
			isDisabled={isDisabled}
			micStarting={false}
			elapsedSeconds={0}
			status="idle"
			onToggle={onToggle}
			onAnimationTrigger={() => {}}
		/>
	);
	return { onToggle, button: screen.getByRole("button", { name: "Start recording" }) };
}

describe("MicButton", () => {
	it("stays focusable but inert while locked", async () => {
		const { onToggle, button } = renderMic(true);
		// a disabled button loses focus (spec focus fixup); aria-disabled keeps it
		expect(button).not.toBeDisabled();
		expect(button).toHaveAttribute("aria-disabled", "true");
		button.focus();
		expect(button).toHaveFocus();
		await userEvent.setup().click(button);
		expect(onToggle).not.toHaveBeenCalled();
	});

	it("toggles when idle", async () => {
		const { onToggle, button } = renderMic(false);
		expect(button).toHaveAttribute("aria-disabled", "false");
		await userEvent.setup().click(button);
		expect(onToggle).toHaveBeenCalledTimes(1);
	});
});

describe("MicPermissionDenied", () => {
	it("does not retry while starting a recording is locked", async () => {
		const onRetry = vi.fn();
		const { rerender } = render(
			<MicPermissionDenied errorMessage={null} onRetry={onRetry} isDisabled />
		);
		const user = userEvent.setup();
		await user.click(screen.getByRole("button", { name: "Try the microphone again" }));
		expect(onRetry).not.toHaveBeenCalled();
		rerender(<MicPermissionDenied errorMessage={null} onRetry={onRetry} />);
		await user.click(screen.getByRole("button", { name: "Try the microphone again" }));
		expect(onRetry).toHaveBeenCalledTimes(1);
	});
});

describe("micToggleLocked", () => {
	const idle: MicGate = {
		isRecording: false,
		micStarting: false,
		modelLoading: false,
		conversationState: CONVERSATION_STATE.Idle
	};

	it("is open when nothing blocks a recording", () => {
		expect(micToggleLocked(idle)).toBe(false);
	});

	it("locks starting a recording for every blocking reason", () => {
		expect(micToggleLocked({ ...idle, isDisabledOverride: true })).toBe(true);
		expect(micToggleLocked({ ...idle, modelLoading: true })).toBe(true);
		expect(micToggleLocked({ ...idle, micBlockedReason: "Speech model needed" })).toBe(true);
		expect(
			micToggleLocked({ ...idle, conversationState: CONVERSATION_STATE.WaitingForCoach })
		).toBe(true);
		expect(
			micToggleLocked({ ...idle, conversationState: CONVERSATION_STATE.TranscribingUser })
		).toBe(true);
	});

	it("never locks stopping a running capture", () => {
		expect(
			micToggleLocked({
				isRecording: true,
				micStarting: false,
				isDisabledOverride: true,
				modelLoading: true,
				micBlockedReason: "Speech model needed",
				conversationState: CONVERSATION_STATE.WaitingForCoach
			})
		).toBe(false);
	});

	it("locks while the device is still opening", () => {
		expect(micToggleLocked({ ...idle, micStarting: true })).toBe(true);
	});
});
