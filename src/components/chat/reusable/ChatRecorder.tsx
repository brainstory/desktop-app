import { CONVERSATION_STATE, type ConversationState } from "@src/const";
import { addConversationMessage } from "@helpers/chat";
import AudioRecorder from "@components/recording-ui/AudioRecorder";
import type { ChatMessage } from "@src/types";
import type { ChatSessionEvent, CoachResponseOutcome } from "@components/chat/useChatSession";
import type { Dispatch, SetStateAction } from "react";
import { useCallback, useRef } from "react";
import { SummaryPendingNotice } from "@components/chat/reusable/ChatStateNotification";

/** Unbounded conversations degrade model quality: past this many
 * messages nothing more can be added, only the summary requested. */
export const MAX_CONVERSATION_LENGTH = 100;

/**
 * Conversation state changes are session events (useChatSession's
 * reducer); the recorder dispatches the recording/transcription ones and
 * doesn't pass dispatch further down.
 */
interface ChatRecorderProps {
	conversationState: ConversationState;
	dispatch: (event: ChatSessionEvent) => void;
	currConversation: ChatMessage[];
	setCurrConversation: Dispatch<SetStateAction<ChatMessage[]>>;
	handleGetResponse: () => Promise<CoachResponseOutcome>;
	/** the language model is still loading: no recording or sending yet */
	modelLoading?: boolean;
	/** non-undefined: the mic is unusable, with this reason shown */
	micBlockedReason?: string;
	/** the mic block is a passing one (still loading), not a reason to
	 * fall back to typing */
	micBlockedTransient?: boolean;
	/** non-undefined: typed sends are locked, with this reason shown */
	sendBlockedReason?: string;
	isCompressed?: boolean | string | null;
	/** the summary generation's latest status line, shown while it has
	 * not produced any text yet */
	resultStatus?: string | null;
}

export default function ChatRecorder({
	conversationState,
	dispatch,
	currConversation,
	setCurrConversation,
	handleGetResponse,
	modelLoading = false,
	micBlockedReason,
	micBlockedTransient,
	sendBlockedReason,
	isCompressed,
	resultStatus = null
}: ChatRecorderProps) {
	/** if the max content is met, disable further addition to conversation */
	// unbounded conversations degrade model quality; force the result.
	// Derived during render: the conversation only ever grows, so once this
	// is true it stays true.
	const forceFinish = currConversation.length > MAX_CONVERSATION_LENGTH;
	// The summary was requested but has not produced text yet (the
	// result view takes over at the first chunk): a message sent now
	// would start a coach turn, and the backend runs one generation at a
	// time - the summary would be cancelled without a word.
	const finishing = conversationState === CONVERSATION_STATE.FinishWithResult;

	/** the message on its way in was spoken, not typed (a recording or a
	 * transcription happened since the last message) */
	const voiceInputRef = useRef(false);
	/** the last message sent from the text composer */
	const lastTypedRef = useRef<string | null>(null);

	// Stable identities: AudioRecorder/RecordButton keep these in effect
	// dependencies, and inline arrows would re-run the effects on every
	// render of this section.
	// (the save label is not touched here: it belongs to the persistence
	// hook, and nothing would set it back after a recording that ends
	// without a message)
	const handleStartRecording = useCallback(() => {
		voiceInputRef.current = true;
		dispatch({ type: "recordingStarted" });
	}, [dispatch]);

	const handleIsTranscribing = useCallback(
		(isTranscribing: boolean) => {
			if (isTranscribing) {
				voiceInputRef.current = true;
				dispatch({ type: "transcriptionStarted" });
			} else {
				// the transcription is over (the recorder reports this
				// after a transcript was handed over as well as after a
				// failure; the reducer only releases to idle when no
				// message came out of it)
				voiceInputRef.current = false;
				dispatch({ type: "transcriptionFailed" });
			}
		},
		[dispatch]
	);

	const handleTranscript = useCallback(
		(userMessage: string) => {
			const isUser = true;
			// Resending the message that failed or was cancelled (it is
			// still the unanswered last message) only re-asks the coach
			// instead of adding a duplicate.
			const last = currConversation[currConversation.length - 1];
			const unanswered = last?.role === "user" ? last : null;
			const isResend = unanswered?.content === userMessage;
			const typed = !voiceInputRef.current;
			voiceInputRef.current = false;
			// The composer keeps a failed or cancelled message so it can
			// be corrected and sent again: the correction replaces the
			// unanswered original instead of following it as a second
			// answer. Only for text that came from the composer - a new
			// recording after a failed one is a new answer.
			const isCorrection =
				typed &&
				!isResend &&
				unanswered !== null &&
				unanswered.content === lastTypedRef.current;
			if (typed) lastTypedRef.current = userMessage;
			// only after the user message is actually appended does
			// sending become safe (the coach must see it); the SAVING
			// save-state is owned by ChatSection's autosave effect
			if (isCorrection) {
				setCurrConversation([
					...currConversation.slice(0, -1),
					{ role: "user", content: userMessage }
				]);
			} else if (!isResend) {
				addConversationMessage(userMessage, isUser, currConversation, setCurrConversation);
			}
			dispatch({ type: "userMessageReady" });
		},
		[currConversation, setCurrConversation, dispatch]
	);

	const handleCoachResponse = useCallback(() => handleGetResponse(), [handleGetResponse]);

	return (
		<section
			className={`w-full ${
				isCompressed ? "md:py-4 py-2" : "md:p-8 p-4"
			} bg-white flex justify-center items-center flex-col rounded-lg`}
		>
			{forceFinish && (
				<p role="status" className="text-sm text-stone-500 mb-2">
					This conversation reached its length limit - wrap it up with the summary button.
				</p>
			)}
			{finishing && <SummaryPendingNotice statusText={resultStatus} />}
			<AudioRecorder
				isCompressed={isCompressed}
				isDisabled={forceFinish || finishing}
				modelLoading={modelLoading}
				micBlockedReason={micBlockedReason}
				micBlockedTransient={micBlockedTransient}
				sendBlockedReason={sendBlockedReason}
				conversationState={conversationState}
				setIsTranscribing={handleIsTranscribing}
				onTranscript={handleTranscript}
				getCoachResponse={handleCoachResponse}
				startRecordingCallback={handleStartRecording}
			/>
		</section>
	);
}
