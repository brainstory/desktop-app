/**
 * Chat session state machine: conversation state transitions, moderation
 * resend flow, and the generation calls (coach turn + final result).
 * Extracted from ChatSection.
 */

import { useCallback, useEffect, useMemo, useReducer, useRef } from "react";
import type { ChatMessage } from "@src/types";
import type { ChatErrorSource, ParentIdea } from "@components/chat/types";
import {
	CONVERSATION_STATE,
	CHAT_TYPE,
	ASK_A_DIFFERENT_QUESTION,
	type ChatType,
	type ConversationState
} from "@src/const";
import {
	handleStreamResult,
	addConversationMessage,
	removeLastConversationMessage,
	isGenerationCancelled,
	type GenerationResult,
	type StreamChunk
} from "@helpers/chat";
import {
	cancelGenerationApi,
	generateResponseStreamApi,
	type GenerateOptions
} from "@helpers/api/ai";
import { callApiWithRetry, normalizeApiError, isModerationError } from "@helpers/helpers";
import { describeError } from "@helpers/describeError";
import { markGettingStartedDone } from "@helpers/storage";
import { useUnmountSignal } from "@src/hooks/useUnmountSignal";

/** What became of a sent user message:
 * - sent: the coach answered
 * - flagged: moderation removed it from the conversation
 * - failed / cancelled: it stays in the conversation, unanswered */
export type CoachResponseOutcome = "sent" | "flagged" | "failed" | "cancelled";

export interface ChatSessionOptions {
	chatType: ChatType;
	parentIdea?: ParentIdea;
	ideaId?: string;
	fromGuideParam?: string | null;
	/** report an error; `source` defaults to "ai" */
	onError: (message: string, source?: ChatErrorSource) => void;
	/** a new AI request (coach turn or summary) is starting: an error
	 * shown for an earlier one is out of date */
	onAiRequestStarted?: () => void;
	conversationEndCallbacks: () => void;
	/** persist the final result (ordered after in-flight autosaves) */
	saveResult: (
		ideaId: string,
		conversation: ChatMessage[],
		result: string,
		structuredResult: unknown
	) => Promise<void>;
	setResult: (result: string) => void;
}

/** The feedback-flow generation options for a parent idea (none for a
 * regular chat). */
function reactionOptions(
	parentIdea: ParentIdea | undefined
): Pick<GenerateOptions, "reactTo" | "reactToAuthor" | "reactToIsCurrentUser"> {
	if (!parentIdea) return {};
	return {
		reactTo: parentIdea.summary ?? null,
		reactToAuthor: parentIdea.creatorName ?? null,
		reactToIsCurrentUser: parentIdea.creatorName == null
	};
}

/** Index of the last user message, or -1. */
function lastUserIndex(conversation: ChatMessage[]): number {
	for (let i = conversation.length - 1; i >= 0; i--) {
		if (conversation[i]!.role === "user") return i;
	}
	return -1;
}

/** Chats that react to another idea cannot ask the model anything
 * before that idea is loaded: a continuation needs its document, and a
 * feedback prompt without one is built around an empty idea. */
function isMissingParent(chatType: ChatType, parentIdea: ParentIdea | undefined): boolean {
	if (chatType === CHAT_TYPE.CONTINUATION) return !parentIdea?.summary;
	if (chatType === CHAT_TYPE.FEEDBACK) return !parentIdea;
	return false;
}

function describedMessage(err: unknown): string {
	const described = describeError(err);
	return described.kind === "unknown"
		? described.message
		: `${described.message} ${described.action ?? ""}`.trim();
}

/** Everything the session tracks besides the conversation itself. */
export interface ChatSessionState {
	conversationState: ConversationState;
	/** the microphone is capturing an answer that is not in the
	 * conversation yet: finishing, skipping or revising now would leave
	 * it out (and unmounting the recorder discards the audio) */
	isRecording: boolean;
	/** a restored draft ends on the user's turn, but the idea this chat
	 * reacts to is still loading: the reply is asked for once it arrives */
	replyOwed: boolean;
	/** moderation removed the last message; the user must reword it */
	isUserResendRequired: boolean;
	inappropriateUserTranscript: string | null;
	/** the coach's reply as it streams in (null once it lands in the
	 * conversation); not persisted until complete */
	streamingReply: string | null;
	/** the final summary is saved */
	readyToSave: boolean;
	/** the summary stream finished: the result text is final */
	resultComplete: boolean;
	/** the latest status line from the generation ("Building comment
	 * cards..."), shown while the result is still saving */
	resultStatus: string | null;
	/** a feedback result finished without its structured comment cards */
	resultCardsMissing: boolean;
	/** the model could only read part of the conversation (the oldest
	 * turns were dropped to fit its context window) */
	resultTruncated: boolean;
	/** the summary stream failed partway: the partial text is kept for a
	 * retry or a "keep this draft" decision */
	resultStoppedEarly: boolean;
	/** why the summary stopped early (the described error) */
	resultStopReason: string | null;
	/** how many turns resultTruncated dropped */
	resultDroppedTurns: number;
	/** how many messages were cut short to fit */
	resultShortenedTurns: number;
	/** the model stopped before finishing the summary: its end may be
	 * missing (the text is saved all the same) */
	resultIncomplete: boolean;
	/** the feedback idea document was shortened for the context window */
	resultIdeaCapped: boolean;
	/** saving the finished summary failed (the summary is kept so the
	 * save can be retried) */
	resultSaveError: string | null;
}

/** The events that move the session between CONVERSATION_STATE values. */
export type ChatSessionEvent =
	| { type: "recordingStarted" }
	| { type: "transcriptionStarted" }
	| { type: "transcriptionFailed" }
	| { type: "userMessageReady" }
	| {
			type: "draftRestored";
			lastRole: ChatMessage["role"] | undefined;
			/** the idea this chat reacts to is not loaded yet: a reply the
			 * draft still owes waits for `parentReady` */
			holdReply?: boolean;
	  }
	| { type: "parentReady" }
	| { type: "coachRequested" }
	| { type: "coachStreaming"; text: string }
	| { type: "coachAnswered" }
	| { type: "coachFlagged"; transcript: string }
	| { type: "coachFailed" }
	| { type: "userTurnRemoved" }
	| { type: "resultRequested" }
	| { type: "resultStreamed" }
	| { type: "resultTruncated"; droppedTurns: number; shortenedTurns: number }
	| { type: "resultIncomplete" }
	| { type: "resultIdeaCapped" }
	| { type: "resultStatus"; text: string }
	| { type: "resultCardsMissing" }
	| { type: "partialResultKept" }
	| { type: "resultSaved" }
	| { type: "resultSaveFailed"; message?: string }
	| { type: "resultSaveRetried" }
	| { type: "resultFailed"; message?: string }
	| { type: "resultCancelled" };

export const initialChatSessionState: ChatSessionState = {
	conversationState: CONVERSATION_STATE.Start,
	isRecording: false,
	replyOwed: false,
	isUserResendRequired: false,
	inappropriateUserTranscript: null,
	streamingReply: null,
	readyToSave: false,
	resultComplete: false,
	resultTruncated: false,
	resultDroppedTurns: 0,
	resultShortenedTurns: 0,
	resultIncomplete: false,
	resultIdeaCapped: false,
	resultStatus: null,
	resultCardsMissing: false,
	resultStoppedEarly: false,
	resultStopReason: null,
	resultSaveError: null
};

export function chatSessionReducer(
	state: ChatSessionState,
	event: ChatSessionEvent
): ChatSessionState {
	switch (event.type) {
		case "recordingStarted":
			return { ...state, isRecording: true };
		case "transcriptionStarted":
			// a summary is being written: no new turn may start under it
			if (state.conversationState === CONVERSATION_STATE.FinishWithResult) {
				return { ...state, isRecording: false };
			}
			return {
				...state,
				isRecording: false,
				conversationState: CONVERSATION_STATE.TranscribingUser
			};
		case "transcriptionFailed":
			// "The transcription is over", which the recorder also reports
			// right after a SUCCESSFUL transcript was handed over
			// (userMessageReady): that message still has to be sent, and
			// a reply or summary already running must not be released to
			// idle underneath itself. Only a transcription that produced
			// nothing returns the session to idle.
			if (
				state.conversationState === CONVERSATION_STATE.ReadyToSendUserTranscript ||
				state.conversationState === CONVERSATION_STATE.WaitingForCoach ||
				state.conversationState === CONVERSATION_STATE.FinishWithResult
			) {
				return { ...state, isRecording: false };
			}
			return {
				...state,
				isRecording: false,
				conversationState: CONVERSATION_STATE.Idle,
				streamingReply: null
			};
		case "coachFailed":
			return { ...state, conversationState: CONVERSATION_STATE.Idle, streamingReply: null };
		case "userMessageReady":
			// a summary is being written: a coach turn started now would
			// cancel it (one generation at a time in the backend)
			if (state.conversationState === CONVERSATION_STATE.FinishWithResult) {
				return { ...state, isRecording: false };
			}
			return {
				...state,
				isRecording: false,
				conversationState: CONVERSATION_STATE.ReadyToSendUserTranscript
			};
		case "draftRestored": {
			// a draft that ends on the user's turn still owes them an answer
			const owesReply = event.lastRole === "user";
			if (owesReply && event.holdReply) {
				return { ...state, conversationState: CONVERSATION_STATE.Idle, replyOwed: true };
			}
			return {
				...state,
				replyOwed: false,
				conversationState: owesReply
					? CONVERSATION_STATE.ReadyToSendUserTranscript
					: CONVERSATION_STATE.Idle
			};
		}
		case "parentReady":
			// the held reply (see draftRestored) can be asked for now -
			// unless the user already moved the conversation on
			if (!state.replyOwed) return state;
			if (state.conversationState !== CONVERSATION_STATE.Idle) {
				return { ...state, replyOwed: false };
			}
			return {
				...state,
				replyOwed: false,
				conversationState: CONVERSATION_STATE.ReadyToSendUserTranscript
			};
		case "coachRequested":
			// a new message is on its way: the "your message was flagged"
			// notice belongs to the previous one
			return {
				...state,
				conversationState: CONVERSATION_STATE.WaitingForCoach,
				replyOwed: false,
				isUserResendRequired: false,
				inappropriateUserTranscript: null,
				streamingReply: null
			};
		case "coachStreaming":
			return { ...state, streamingReply: event.text };
		case "coachAnswered":
			return {
				...state,
				conversationState: CONVERSATION_STATE.Idle,
				isUserResendRequired: false,
				inappropriateUserTranscript: null,
				streamingReply: null
			};
		case "coachFlagged":
			return {
				...state,
				conversationState: CONVERSATION_STATE.Idle,
				isUserResendRequired: true,
				inappropriateUserTranscript: event.transcript,
				streamingReply: null
			};
		case "userTurnRemoved":
			// the undone answer is gone (with the coach's reply to it):
			// nothing is pending, the previous question is on screen again
			return {
				...state,
				conversationState: CONVERSATION_STATE.Idle,
				isUserResendRequired: false,
				inappropriateUserTranscript: null
			};
		case "resultRequested":
			return {
				...state,
				conversationState: CONVERSATION_STATE.FinishWithResult,
				resultComplete: false,
				resultTruncated: false,
				resultDroppedTurns: 0,
				resultShortenedTurns: 0,
				resultIncomplete: false,
				resultIdeaCapped: false,
				resultStoppedEarly: false,
				resultStopReason: null,
				resultStatus: null,
				resultCardsMissing: false,
				resultSaveError: null
			};
		case "resultStreamed":
			return { ...state, resultComplete: true };
		case "resultStatus":
			return { ...state, resultStatus: event.text };
		case "resultCardsMissing":
			return { ...state, resultCardsMissing: true };
		case "resultTruncated":
			return {
				...state,
				resultTruncated: true,
				resultDroppedTurns: event.droppedTurns,
				resultShortenedTurns: event.shortenedTurns
			};
		case "resultIncomplete":
			return { ...state, resultIncomplete: true };
		case "resultIdeaCapped":
			return { ...state, resultIdeaCapped: true };
		case "partialResultKept":
			// the partial text is the final result now, on its way to the
			// database: the retry/keep decision has been made
			return {
				...state,
				resultComplete: true,
				resultStoppedEarly: false,
				resultStopReason: null
			};
		case "resultSaved":
			return {
				...state,
				readyToSave: true,
				resultSaveError: null,
				resultStoppedEarly: false,
				resultStopReason: null
			};
		case "resultSaveFailed":
			return {
				...state,
				conversationState: CONVERSATION_STATE.Idle,
				resultSaveError: event.message ?? "Could not save your summary."
			};
		case "resultSaveRetried":
			return { ...state, resultSaveError: null };
		case "resultFailed":
			return {
				...state,
				conversationState: CONVERSATION_STATE.Idle,
				resultComplete: false,
				resultStoppedEarly: true,
				resultStopReason: event.message ?? null
			};
		case "resultCancelled":
			// the user cancelled before anything worth keeping existed:
			// back to the chat, nothing stopped "early"
			return {
				...state,
				conversationState: CONVERSATION_STATE.Idle,
				resultComplete: false,
				resultStoppedEarly: false,
				resultStopReason: null
			};
	}
}

export function useChatSession(
	currConversation: ChatMessage[],
	setCurrConversation: (next: ChatMessage[]) => void,
	options: ChatSessionOptions
) {
	const {
		chatType,
		parentIdea,
		ideaId,
		fromGuideParam,
		onError,
		onAiRequestStarted,
		conversationEndCallbacks,
		saveResult,
		setResult
	} = options;

	const [state, dispatch] = useReducer(chatSessionReducer, initialChatSessionState);
	// leaving the chat cancels a pending coach retry
	const unmountSignal = useUnmountSignal();

	/** generations (coach turns and summaries) this session started that
	 * have not settled yet */
	const generationsInFlightRef = useRef(0);
	// Leaving the chat stops its generation. The client router keeps the
	// document (and so the IPC channel) alive across a page swap, so the
	// backend would otherwise keep generating for nobody: a coach reply
	// that is thrown away, or a summary whose late save overwrites the
	// transcript of a draft that was reopened in the meantime - while
	// the running generation blocks quick capture.
	useEffect(
		() => () => {
			if (generationsInFlightRef.current > 0) {
				cancelGenerationApi().catch((e) => console.error("cancel failed", e));
			}
		},
		[]
	);

	/** Generate the assistant's next response for `conversation`. NOT for
	 * the final outline result. Resolves with what happened to the user's
	 * message, so the composer only clears once the message was actually
	 * answered. The conversation is a parameter (not read from the
	 * closure) so a freshly edited answer can be responded to in the same
	 * tick that set it. */
	// stable per conversation: ChatRecorder/RecordButton keep it in memo
	// and effect dependencies
	const respondTo = useCallback(
		async (conversation: ChatMessage[]): Promise<CoachResponseOutcome> => {
			if (isMissingParent(chatType, parentIdea)) {
				onError("The parent document is not available yet. Try again after it loads.");
				dispatch({ type: "coachFailed" });
				return "failed";
			}
			onAiRequestStarted?.();
			dispatch({ type: "coachRequested" });
			// Streamed: the reply renders piece by piece (a partial reply is
			// session state only - the conversation, and with it the
			// autosave, sees just the finished text).
			const apiCall = async (): Promise<string> => {
				const { channel, invokePromise } = generateResponseStreamApi({
					messages: conversation,
					chatType,
					...reactionOptions(parentIdea)
				});
				let streamed = "";
				channel.onmessage = (raw: unknown) => {
					const event = raw as StreamChunk;
					if (event.type === "chunk" && typeof event.content === "string") {
						streamed += event.content;
					} else if (event.type === "cumulative" && typeof event.content === "string") {
						streamed = event.content;
					} else {
						return;
					}
					dispatch({ type: "coachStreaming", text: streamed });
				};
				const result = await invokePromise;
				return result.response ?? "";
			};
			const signal = unmountSignal();
			generationsInFlightRef.current += 1;
			try {
				// a cancel must stay cancelled: retrying would start a fresh
				// generation with a new cancel token 500 ms later
				const message = await callApiWithRetry(
					apiCall,
					1,
					(err) => !isGenerationCancelled(err),
					signal
				);
				const isUser = false;
				addConversationMessage(message, isUser, conversation, setCurrConversation);
				dispatch({ type: "coachAnswered" });
				return "sent";
			} catch (err) {
				if (signal.aborted) {
					// the chat is gone: nobody to show an error to
					return "cancelled";
				}
				if (isGenerationCancelled(err)) {
					// user-initiated: the message stays and the chat returns
					// to idle, no error banner
					dispatch({ type: "coachFailed" });
					return "cancelled";
				}
				if (isModerationError(err)) {
					const removedMessage = removeLastConversationMessage(
						conversation,
						setCurrConversation
					);
					dispatch({ type: "coachFlagged", transcript: removedMessage });
					return "flagged";
				}
				onError(describedMessage(err));
				dispatch({ type: "coachFailed" });
				return "failed";
			} finally {
				generationsInFlightRef.current -= 1;
			}
		},
		[setCurrConversation, parentIdea, chatType, onError, onAiRequestStarted, unmountSignal]
	);

	const handleGetResponse = useCallback(
		() => respondTo(currConversation),
		[respondTo, currConversation]
	);

	/** nothing is generating, transcribing or being recorded */
	const isIdle = state.conversationState === CONVERSATION_STATE.Idle && !state.isRecording;
	/** ...and no flagged message is waiting to be reworded */
	const isSettled = isIdle && !state.isUserResendRequired;

	/** The conversation ends on a user message the coach never answered
	 * (the request failed or was cancelled): it can be sent again. */
	const hasUnansweredUserTurn =
		isSettled && !state.replyOwed && currConversation.at(-1)?.role === "user";

	/** True when the user's last answer can still be corrected: the
	 * exchange is settled (coach replied or failed to, nothing
	 * generating) and the last user message is a real answer (not "ask a
	 * different question"). */
	const canReviseLastAnswer = (() => {
		if (!isSettled) return false;
		const idx = lastUserIndex(currConversation);
		return (
			idx >= 0 &&
			// answered (the reply follows it) or still unanswered (last)
			idx >= currConversation.length - 2 &&
			currConversation[idx]!.content !== ASK_A_DIFFERENT_QUESTION
		);
	})();

	/** Ask the coach again for the unanswered last message. Goes through
	 * the recorder's send path like every other message, which clears the
	 * composer (it still holds the failed text) once it is answered. */
	const retryCoachResponse = useCallback((): void => {
		if (!hasUnansweredUserTurn) return;
		dispatch({ type: "userMessageReady" });
	}, [hasUnansweredUserTurn]);

	/** Replace the last answer and ask the coach again from there. A
	 * mis-transcribed answer poisons the conversation, so it must be
	 * fixable (and the reply based on it retired, not kept). Sent like
	 * retryCoachResponse. */
	const editLastUserMessage = useCallback(
		(newText: string): void => {
			if (!isSettled) return;
			const idx = lastUserIndex(currConversation);
			if (idx < 0) return;
			setCurrConversation([
				...currConversation.slice(0, idx),
				{ role: "user", content: newText }
			]);
			dispatch({ type: "userMessageReady" });
		},
		[isSettled, currConversation, setCurrConversation]
	);

	/** Undo the last answer and the coach's reply to it: the previous
	 * question is on screen again, ready to be answered (this time
	 * differently). */
	const removeLastUserTurn = useCallback((): void => {
		if (!isSettled) return;
		const idx = lastUserIndex(currConversation);
		if (idx < 0) return;
		setCurrConversation(currConversation.slice(0, idx));
		dispatch({ type: "userTurnRemoved" });
	}, [isSettled, currConversation, setCurrConversation]);

	/** the generated summary whose save failed, kept for a retry */
	const unsavedResultRef = useRef<{
		ideaId: string;
		conversation: ChatMessage[];
		result: string;
		structuredResult: unknown;
	} | null>(null);
	/** the partial summary of a generation that stopped early, kept while
	 * a retry runs: cancelling (or failing) that retry before it wrote
	 * anything must bring the draft back, not lose it */
	const stoppedPartialRef = useRef<{ text: string; reason: string | null } | null>(null);

	const persistResult = useCallback(
		async (job: NonNullable<typeof unsavedResultRef.current>) => {
			unsavedResultRef.current = job;
			try {
				await saveResult(job.ideaId, job.conversation, job.result, job.structuredResult);
			} catch (e) {
				// the finished-result view replaces the chat (and its error
				// banner), so the failure is shown there, with a retry
				dispatch({ type: "resultSaveFailed", message: normalizeApiError(e) });
				return;
			}
			unsavedResultRef.current = null;
			stoppedPartialRef.current = null;
			dispatch({ type: "resultSaved" });
			if (fromGuideParam) {
				markGettingStartedDone();
			}
		},
		[saveResult, fromGuideParam]
	);

	/** Keep the partial summary as the session's result (the
	 * stopped-early panel's "Keep this draft"). */
	const keepPartialResult = useCallback(
		(text: string) => {
			if (!ideaId || !text.trim()) return;
			dispatch({ type: "partialResultKept" });
			void persistResult({
				ideaId,
				conversation: currConversation,
				result: text,
				structuredResult: null
			});
		},
		[ideaId, currConversation, persistResult]
	);

	/** Retry saving a generated summary after a failed save. */
	const retrySaveResult = useCallback(() => {
		const job = unsavedResultRef.current;
		if (!job) return;
		dispatch({ type: "resultSaveRetried" });
		void persistResult(job);
	}, [persistResult]);

	/** Generate idea summary result */
	const handleGetResult = useCallback(() => {
		if (isMissingParent(chatType, parentIdea)) {
			onError("The parent document is not available yet. Try again after it loads.");
			return;
		}
		if (!ideaId) {
			onError("Still saving this session - try again in a moment.", "save");
			return;
		}
		conversationEndCallbacks();
		onAiRequestStarted?.();
		dispatch({ type: "resultRequested" });
		const signal = unmountSignal();
		generationsInFlightRef.current += 1;
		let settled = false;
		const settle = (): void => {
			if (settled) return;
			settled = true;
			generationsInFlightRef.current -= 1;
		};
		/** what this generation has written so far */
		let streamed = "";
		const previousPartial = stoppedPartialRef.current;
		const resultFinishedCallbacks = async (
			result: string,
			structuredResult: unknown,
			generation: GenerationResult | null
		): Promise<void> => {
			settle();
			// The chat was left while the summary was being written (the
			// unmount cancelled it; a cancel during the comment-card pass
			// still resolves). Saving now would overwrite whatever the
			// reopened draft holds by then with this older transcript.
			if (signal.aborted) return;
			// normally already dispatched by the cumulative event; repeated
			// for any stream that ends without one
			dispatch({ type: "resultStreamed" });
			if (generation?.truncated) {
				dispatch({
					type: "resultTruncated",
					droppedTurns: generation.dropped_turns ?? 0,
					shortenedTurns: generation.shortened_turns ?? 0
				});
			}
			if (generation?.incomplete) {
				dispatch({ type: "resultIncomplete" });
			}
			if (generation?.idea_truncated) {
				dispatch({ type: "resultIdeaCapped" });
			}
			if (
				chatType === CHAT_TYPE.FEEDBACK &&
				parentIdea &&
				(structuredResult === null || structuredResult === undefined)
			) {
				// the prose saved fine; only the comment cards failed
				dispatch({ type: "resultCardsMissing" });
			}
			await persistResult({
				ideaId,
				conversation: currConversation,
				result,
				structuredResult
			});
		};
		// handleStreamResult never rejects: failures go to the onError
		// callback below
		void handleStreamResult(
			() =>
				generateResponseStreamApi({
					messages: currConversation,
					summarize: true,
					chatType,
					...reactionOptions(parentIdea)
				}),
			(text) => {
				streamed = text;
				setResult(text);
			},
			resultFinishedCallbacks,
			(err) => {
				settle();
				// the chat is gone: nobody to show anything to
				if (signal.aborted) return;
				if (isGenerationCancelled(err)) {
					if (previousPartial) {
						// a cancelled RETRY: back to the draft the earlier
						// attempt left, with its retry/keep decision
						setResult(previousPartial.text);
						dispatch({
							type: "resultFailed",
							message: previousPartial.reason ?? undefined
						});
					} else {
						// the user asked to leave: drop the partial and
						// return to the chat
						setResult("");
						dispatch({ type: "resultCancelled" });
					}
					return;
				}
				// a failure keeps the partial text: minutes of streamed
				// output are a usable draft, and the stopped-early panel
				// offers the retry/keep decision (a retry or a save
				// clears it). The reason goes to that panel too: the
				// result view replaces the chat and its error banner.
				const message = describedMessage(err);
				onError(message);
				if (streamed) {
					stoppedPartialRef.current = { text: streamed, reason: message };
				} else if (previousPartial) {
					// the retry failed before writing anything: the earlier
					// draft is still the best there is
					setResult(previousPartial.text);
				}
				dispatch({ type: "resultFailed", message });
			},
			{
				// the prose pass finished: render the markdown at once,
				// while any follow-up pass (comment cards) is still running
				onTextComplete: () => dispatch({ type: "resultStreamed" }),
				onStatus: (text) => dispatch({ type: "resultStatus", text })
			}
		);
	}, [
		chatType,
		parentIdea,
		ideaId,
		onError,
		onAiRequestStarted,
		conversationEndCallbacks,
		currConversation,
		setResult,
		persistResult,
		unmountSignal
	]);

	const askADifferentQuestion = useCallback((): void => {
		// (a flagged message does not stand in the way: asking for another
		// question is how to move on from it)
		if (!isIdle) return;
		// an earlier request for a different question went unanswered
		// (the coach call failed): ask again instead of stacking a second
		// copy of the sentinel into the transcript
		const last = currConversation.at(-1);
		const alreadyAsked = last?.role === "user" && last.content === ASK_A_DIFFERENT_QUESTION;
		if (!alreadyAsked) {
			const isUser = true;
			addConversationMessage(
				ASK_A_DIFFERENT_QUESTION,
				isUser,
				currConversation,
				setCurrConversation
			);
		}
		dispatch({ type: "userMessageReady" });
	}, [isIdle, currConversation, setCurrConversation]);

	// one identity while the contents are unchanged (see the matching
	// memo in useIdeaPersistence): the state fields still re-key the
	// object per streamed token, but the callbacks above keep their own
	// identities, so parents can depend on those without re-registering
	// listeners
	return useMemo(
		() => ({
			...state,
			dispatch,
			handleGetResponse,
			handleGetResult,
			keepPartialResult,
			retrySaveResult,
			askADifferentQuestion,
			canReviseLastAnswer,
			hasUnansweredUserTurn,
			retryCoachResponse,
			editLastUserMessage,
			removeLastUserTurn
		}),
		[
			state,
			handleGetResponse,
			handleGetResult,
			keepPartialResult,
			retrySaveResult,
			askADifferentQuestion,
			canReviseLastAnswer,
			hasUnansweredUserTurn,
			retryCoachResponse,
			editLastUserMessage,
			removeLastUserTurn
		]
	);
}
