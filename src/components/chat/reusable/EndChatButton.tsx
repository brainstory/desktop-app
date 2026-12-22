import { CONVERSATION_STATE, canFinishFrom, type ConversationState } from "@src/const";
import Button from "@ds/Button";

interface EndChatButtonProps {
	conversationState: ConversationState;
	handleGetResult: () => void;
	/** locked for a reason outside the conversation state */
	disabled?: boolean;
	classes?: string;
}

export default function EndChatButton({
	conversationState,
	handleGetResult,
	disabled = false,
	classes = ""
}: EndChatButtonProps) {
	const isFinishing = conversationState === CONVERSATION_STATE.FinishWithResult;
	return (
		<div className={`inline-block ${classes}`}>
			<p className="text-xs sm:text-sm mb-1">Ready to end your session?</p>
			<Button
				variant="black"
				icon={isFinishing ? null : "exit-outline"}
				disabled={!canFinishFrom(conversationState) || disabled}
				onClick={() => handleGetResult()}
			>
				{isFinishing ? "Loading summary..." : "Generate Summary & Save"}
			</Button>
		</div>
	);
}
