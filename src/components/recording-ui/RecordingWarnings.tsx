/** Text input mode + warning banners, extracted from RecordButton. */

import { useState } from "react";
import Icon from "@ds/Icon";

export function TextComposer({
	value,
	onChange,
	onFocus,
	onSend,
	disabled = false,
	sendLockedReason
}: {
	value: string;
	onChange: (next: string) => void;
	onFocus?: () => void;
	onSend: () => void;
	/** locked while a message is being transcribed or answered */
	disabled?: boolean;
	/** typing stays allowed, sending waits (e.g. "Loading model…") */
	sendLockedReason?: string;
}) {
	const canSend = !disabled && !sendLockedReason && value.trim() !== "";
	const send = (): void => {
		if (canSend) onSend();
	};
	const handleKeyDown = (event: React.KeyboardEvent): void => {
		// Enter sends; Shift+Enter inserts a newline (the field is a
		// multi-line textarea, so users expect both)
		if (event.key === "Enter" && !event.shiftKey) {
			// the Enter that commits an input-method candidate (Japanese,
			// Chinese, Korean) is not a send. keyCode 229 covers WebKit,
			// which reports isComposing false on the committing keydown.
			if (event.nativeEvent.isComposing || event.keyCode === 229) return;
			// Cmd/Ctrl+Enter on an empty field is not a send: leave it
			// unhandled for the chat's finish shortcut. With text in the
			// field the chord sends it (and marks the event handled, so
			// the same keypress cannot also finish the session).
			if ((event.metaKey || event.ctrlKey) && value.trim() === "") return;
			event.preventDefault();
			send();
		}
	};
	return (
		<div className="flex justify-center items-end w-full">
			<div className="flex flex-col w-full max-w-[500px]">
				{/* readOnly/aria-disabled instead of disabled while locked:
				    focus is in here right after Enter, and disabling would
				    drop it to <body> */}
				<textarea
					className="w-full text-sm px-4 py-2 border border-stone-200 rounded-md focus:outline-none focus:border-accent-500 resize-none md:resize-y read-only:bg-stone-50 read-only:text-stone-500"
					placeholder="Type something..."
					aria-label="Type your response"
					dir="auto"
					// the e2e smoke test types here
					data-testid="composer"
					readOnly={disabled}
					aria-disabled={disabled}
					rows={5}
					value={value}
					onChange={(e) => onChange(e.target.value)}
					onFocus={onFocus}
					onKeyDown={handleKeyDown}
				></textarea>
				<p className="w-full max-w-[500px] text-xs text-stone-500 text-left mt-1">
					{sendLockedReason ?? <>Enter to send &middot; Shift+Enter for a new line</>}
				</p>
			</div>
			<button
				/* items-end on the row aligns the button with the bottom of
				 * the text column, which includes the help line under the
				 * textarea (mt-1 + one text-xs line = 20px) - lift the
				 * button by exactly that so it lines up with the input
				 * box itself */
				className="flex items-center justify-center shrink-0 h-[36px] w-[36px] ml-2 mb-5 rounded-full bg-accent-600 text-white hover:bg-accent-700 focus:outline-none focus:ring focus:border-accent-400 aria-disabled:opacity-40 aria-disabled:cursor-not-allowed"
				aria-label="Send message"
				aria-disabled={!canSend}
				onClick={send}
				data-testid="send-button"
			>
				<Icon name="send" className="w-5 h-5" ariaHidden />
			</button>
		</div>
	);
}

const warningBoxStyle =
	"flex justify-center fixed z-50 left-0 right-0 w-3/4 mx-auto bg-red-700 text-white py-4 px-4 rounded-lg shadow-lg flex items-center top-8";

export function RecordingWarnings({
	warningType,
	errorMessage,
	onDismiss,
	onRetry,
	retryLocked = false,
	secondsRemaining,
	isRecording
}: {
	warningType: string | null;
	errorMessage: string | null;
	onDismiss: () => void;
	/** given when the failed transcription's recording is still held and
	 * can be transcribed again */
	onRetry?: () => void;
	/** the retry has to wait (the coach is replying, a model is loading) */
	retryLocked?: boolean;
	secondsRemaining: number;
	isRecording: boolean;
}) {
	return (
		<>
			{warningType && (
				<div role="alert" className={warningBoxStyle}>
					<p className="text-sm font-semibold flex-1">
						{warningType === "error"
							? (errorMessage ??
								"An error occurred while transcribing. Please try again.")
							: warningType === "microphone-lost"
								? "The microphone was disconnected. What it recorded until then is being transcribed now — check the microphone before you record again."
								: "You hit the 4-minute limit for one recording. It's being transcribed now — keep going in your next message."}
					</p>
					{warningType === "error" && onRetry && (
						<button
							type="button"
							className="text-sm font-semibold underline hover:no-underline px-2 shrink-0 aria-disabled:opacity-40 aria-disabled:cursor-not-allowed"
							aria-disabled={retryLocked}
							onClick={() => {
								if (!retryLocked) onRetry();
							}}
						>
							Try again
						</button>
					)}
					<button
						className="text-white/80 hover:text-white text-lg font-bold px-2 shrink-0"
						aria-label="dismiss message"
						onClick={onDismiss}
					>
						×
					</button>
				</div>
			)}
			{/* show the almost-up warning in the last 30 seconds of the max recording time */}
			{isRecording && secondsRemaining <= 30 && secondsRemaining > 0 && (
				<div className="flex justify-center fixed z-50 top-8 left-0 right-0 w-3/4 mx-auto bg-amber-400 text-black py-4 px-4 rounded-lg shadow-lg flex items-center">
					<p className="text-sm font-semibold">
						{`Max recording limit of 4 minutes almost reached. You have ${secondsRemaining} seconds remaining`}
					</p>
				</div>
			)}
		</>
	);
}

/** local state bundle for the warning banner */
export function useRecordingWarnings() {
	const [warningType, setWarningType] = useState<string | null>(null);
	const [errorMessage, setErrorMessage] = useState<string | null>(null);
	const dismiss = () => {
		setWarningType(null);
		setErrorMessage(null);
	};
	return { warningType, setWarningType, errorMessage, setErrorMessage, dismiss };
}
