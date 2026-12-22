import type { ReactNode } from "react";
import type { ChatMessage } from "@src/types";
import { CONVERSATION_STATE, type ConversationState } from "@src/const";
import ConversationTranscript from "@components/chat/ConversationTranscript";
import EndChatButton from "./reusable/EndChatButton";
import EarlyFinishButton from "./reusable/EarlyFinishButton";

interface ChatIdeaMainSectionProps {
	showTranscript: boolean;
	setShowTranscript: (show: boolean) => void;
	currConversation: ChatMessage[];
	conversationState: ConversationState;
	handleGetResult: () => void;
	/** wrap up before the usual minimum (creates the idea on the way) */
	handleEarlyFinish: () => void;
	/** the early wrap-up is creating/saving the session */
	isWrappingUp: boolean;
	/** the finish buttons are shown but locked (an answer is being
	 * recorded) */
	finishDisabled?: boolean;
	minConversationLenForEnd: number;
	/** false hides both finish buttons (no answer worth saving yet) */
	canFinish?: boolean;
	children?: ReactNode;
}

export default function ChatIdeaMainSection({
	showTranscript,
	currConversation,
	conversationState,
	handleGetResult,
	handleEarlyFinish,
	isWrappingUp,
	finishDisabled = false,
	minConversationLenForEnd,
	canFinish = true,
	children
}: ChatIdeaMainSectionProps) {
	return (
		<div className={`relative grid grid-cols-5 ${showTranscript ? "gap-3" : ""} grid-flow-row`}>
			{!showTranscript && <div className="col-span-1" />}
			<div
				// the e2e smoke test asserts the sent message lands here
				data-testid="transcript"
				className={`relative col-span-5 ${
					showTranscript ? "lg:col-span-3" : "lg:col-span-5"
				}`}
			>
				<div className={`flex justify-center flex-col m-6 md:max-w-[50vw] md:mx-auto`}>
					{children}
				</div>
				{!canFinish ? null : currConversation.length >= minConversationLenForEnd ? (
					<EndChatButton
						conversationState={conversationState}
						handleGetResult={handleGetResult}
						disabled={finishDisabled}
						classes="m-6 mt-0 flex flex-col items-center sm:items-end sm:text-sm"
					/>
				) : currConversation.length > 1 ? (
					<EarlyFinishButton
						conversationState={conversationState}
						handleEarlyFinish={handleEarlyFinish}
						isWrappingUp={isWrappingUp}
						disabled={finishDisabled}
						classes="m-6 mt-0 flex flex-col items-center sm:items-end sm:text-sm"
					/>
				) : null}
			</div>
			{showTranscript && (
				<div className="p-5 col-span-5 lg:col-span-2 lg:border-l 2xl:border-r border-stone-200">
					<ConversationTranscript
						qna={currConversation}
						isTranscriptionRunning={
							conversationState === CONVERSATION_STATE.TranscribingUser
						}
						isLoadingCoachResponse={
							conversationState === CONVERSATION_STATE.WaitingForCoach
						}
					/>
				</div>
			)}
		</div>
	);
}
