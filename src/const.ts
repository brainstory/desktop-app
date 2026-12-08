import type { IconName } from "@ds/Icon";

export interface Topic {
	topic: string;
	prompt: string;
	iconName: IconName;
}

export const TOPICS: Topic[] = [
	{
		topic: "Find motivation to start something",
		prompt: "Tell me about what you've been meaning to start.",
		iconName: "rocket-outline"
	},
	{
		topic: "Outline a project or meeting",
		prompt: "What's the main goal or purpose of it?",
		iconName: "document-text-outline"
	},
	{
		topic: "Get more out of your day",
		prompt: "How has your day gone so far? What are you hoping to do with the rest of your day?",
		iconName: "sunny-outline"
	},
	{
		topic: "Develop a new habit or change an old one",
		prompt: "Do you have a new habit you're trying to form, or one you're trying to break?",
		iconName: "construct-outline"
	},
	{
		topic: "Talk about something new or interesting you learned",
		prompt: "Share what you learned. How did the learning go?",
		iconName: "library-outline"
	},
	{
		topic: "Think through something that's been on your mind",
		prompt: "Of course, I'm here to help. What's on your mind?",
		iconName: "bulb-outline"
	}
];

/** The chat session's state machine (useChatSession). The values are
 * also what the UI compares against, so keep them stable. */
export const CONVERSATION_STATE = {
	Start: "starting new",
	Idle: "waiting for next user action (record, send, finish)",
	TranscribingUser: "transcribing...",
	ReadyToSendUserTranscript: "ready to send user message",
	WaitingForCoach: "sending message...",
	FinishWithResult: "finalizing..."
} as const;
export type ConversationState = (typeof CONVERSATION_STATE)[keyof typeof CONVERSATION_STATE];

/** May the session be finished (summary requested) from this state?
 * Only while nothing is in flight: a transcription, a coach reply or a
 * summary already running would race the new summary. Shared by the
 * finish buttons and their keyboard shortcut so the two cannot drift. */
export function canFinishFrom(state: ConversationState): boolean {
	return (
		state === CONVERSATION_STATE.Start ||
		state === CONVERSATION_STATE.Idle ||
		state === CONVERSATION_STATE.ReadyToSendUserTranscript
	);
}

/** Autosave indicator states (the values are the labels shown). */
export const CHAT_SAVE_STATE = {
	WAITING: "Waiting",
	SAVING: "Saving...",
	SUCCESS: "Saved",
	FAILED: "Autosave failed"
} as const;
export type ChatSaveState = (typeof CHAT_SAVE_STATE)[keyof typeof CHAT_SAVE_STATE];

export const CHAT_TYPE = {
	ORIGINAL: "original",
	FEEDBACK: "feedback",
	CONTINUATION: "continuation",
	DAILY_INTENT: "daily_intent"
} as const;
export type ChatType = (typeof CHAT_TYPE)[keyof typeof CHAT_TYPE];

/** Minimum conversation length before an idea row is created, per chat
 * type (DEFAULT covers every type without its own entry). */
export const MIN_CONVERSATION_LENGTH_BEFORE_SAVE: Partial<Record<ChatType, number>> & {
	DEFAULT: number;
} = {
	DEFAULT: 4, // 4 messages = [assistant, user, assistant, user]
	daily_intent: 2 // 2 messages = [assistant, user]
};

/**
 * The fixed set of reactions people can put on an idea's sections and on
 * feedback comments, in display order. Must match the backend's set
 * (src-tauri); `name` is the accessible label.
 */
export const REACTIONS = [
	{ emoji: "👍", name: "agree" },
	{ emoji: "👎", name: "disagree" },
	{ emoji: "❓", name: "question" },
	{ emoji: "💡", name: "suggestion" },
	{ emoji: "😕", name: "confused" },
	// U+26A0 + U+FE0F (emoji presentation), exactly as the backend stores it
	{ emoji: "⚠️", name: "error" },
	{ emoji: "📚", name: "info" },
	{ emoji: "🚀", name: "action" }
] as const;

/** Sentinel user message recorded when the user asks for a different
 * question. Transcripts must not display it as a real answer. */
export const ASK_A_DIFFERENT_QUESTION = "Ask me a different question!";
