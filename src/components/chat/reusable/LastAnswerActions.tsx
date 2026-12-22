import { useEffect, useRef, useState } from "react";
import Button from "@ds/Button";
import { CONFIRM_RESET_MS, useConfirmClick } from "@src/hooks/useTimeout";

interface LastAnswerActionsProps {
	/** the user's most recent answer */
	lastAnswer: string;
	/** replace the answer and ask the coach again from the corrected text */
	onEdit: (newText: string) => void;
	/** undo the answer (and the reply based on it) */
	onRemove: () => void;
	/** given when the coach never answered this message (the request
	 * failed or was cancelled): send it again as it is */
	onResend?: () => void;
}

/**
 * "That's not what I said" recovery for the most recent answer (voice
 * transcription included): shows what was captured, with Edit and
 * Remove. Editing re-asks the coach from the corrected text; removing
 * falls back to the previous question. The draft autosave follows both.
 */
export default function LastAnswerActions({
	lastAnswer,
	onEdit,
	onRemove,
	onResend
}: LastAnswerActionsProps) {
	const [isEditing, setIsEditing] = useState(false);
	const [draft, setDraft] = useState(lastAnswer);
	const { isConfirming, secondsLeft, confirm } = useConfirmClick();

	// Keyboard inside the edit box: Escape discards, Cmd/Ctrl+Enter
	// saves (the buttons remain the discoverable path). Handled on the
	// box itself, not on window: the handler then runs before any
	// window-level shortcut and marks the event handled, so the chat's
	// own Cmd/Ctrl+Enter (finish the session) cannot fire on the same
	// keypress.
	const editBoxRef = useRef<HTMLTextAreaElement>(null);
	// the keys are handled on the box, so focus must land in it when
	// editing starts (the Edit button that had focus is gone by then)
	useEffect(() => {
		if (isEditing) editBoxRef.current?.focus();
	}, [isEditing]);
	const onEditKeyDown = (event: React.KeyboardEvent): void => {
		if (event.key === "Escape") {
			event.preventDefault();
			setIsEditing(false);
		} else if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
			event.preventDefault();
			saveEdit();
		}
	};

	const startEditing = (): void => {
		setDraft(lastAnswer);
		setIsEditing(true);
	};
	const saveEdit = (): void => {
		const trimmed = draft.trim();
		setIsEditing(false);
		if (!trimmed || trimmed === lastAnswer) {
			return;
		}
		onEdit(trimmed);
	};

	return (
		<div className="mx-auto w-full max-w-2xl text-sm text-stone-500 mb-2">
			{isEditing ? (
				<div className="flex flex-col gap-2">
					<textarea
						aria-label="Edit your last answer"
						dir="auto"
						rows={3}
						value={draft}
						onChange={(e) => setDraft(e.target.value)}
						ref={editBoxRef}
						onKeyDown={onEditKeyDown}
						className="w-full text-sm px-4 py-2 border border-stone-200 rounded-md focus:outline-none focus:border-accent-500 resize-none bg-white text-stone-900"
					/>
					<div className="flex gap-2 justify-end">
						<Button variant="transparent" onClick={() => setIsEditing(false)}>
							Cancel
						</Button>
						<Button variant="pink" disabled={draft.trim() === ""} onClick={saveEdit}>
							Save &amp; ask again
						</Button>
					</div>
				</div>
			) : (
				<div className="flex items-start gap-3">
					<p className="flex-1 min-w-0 line-clamp-2">
						<span className="font-medium text-stone-600">
							{onResend
								? "Your last answer (not answered yet):"
								: "Your last answer:"}
						</span>{" "}
						<bdi className="italic">&ldquo;{lastAnswer}&rdquo;</bdi>
					</p>
					{onResend && (
						<button
							className="underline hover:no-underline whitespace-nowrap font-semibold"
							onClick={onResend}
						>
							Send again
						</button>
					)}
					<button
						className="underline hover:no-underline whitespace-nowrap"
						onClick={startEditing}
					>
						Edit
					</button>
					<button
						className={`underline hover:no-underline whitespace-nowrap ${isConfirming ? "text-red-600 font-semibold" : ""}`}
						onClick={() => {
							if (confirm()) onRemove();
						}}
					>
						{isConfirming ? `Remove? (${secondsLeft ?? 0}s)` : "Remove"}
					</button>
				</div>
			)}
			{/* always mounted (a live region inserted together with its
			 * text is not reliably announced) and constant while armed:
			 * one announcement per arming, not one per countdown tick */}
			<span role="status" className="sr-only">
				{isConfirming
					? `Click again to remove the answer, resets in ${CONFIRM_RESET_MS / 1000} seconds`
					: ""}
			</span>
		</div>
	);
}
