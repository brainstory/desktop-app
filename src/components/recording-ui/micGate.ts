import { CONVERSATION_STATE, type ConversationState } from "@src/const";

/** What decides whether the mic may be toggled, shared by the button,
 * the retry button and the Space shortcut so they cannot disagree. */
export interface MicGate {
	isRecording: boolean;
	micStarting: boolean;
	isDisabledOverride?: boolean;
	modelLoading: boolean;
	micBlockedReason?: string;
	conversationState: ConversationState;
}

/** A running capture can always be stopped: none of the reasons that
 * keep a recording from STARTING may strand a live microphone. */
export function micToggleLocked(gate: MicGate): boolean {
	if (gate.micStarting) return true;
	if (gate.isRecording) return false;
	return (
		Boolean(gate.isDisabledOverride) ||
		gate.modelLoading ||
		Boolean(gate.micBlockedReason) ||
		gate.conversationState === CONVERSATION_STATE.WaitingForCoach ||
		gate.conversationState === CONVERSATION_STATE.TranscribingUser
	);
}
