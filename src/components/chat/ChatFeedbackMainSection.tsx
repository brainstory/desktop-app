import { memo, type ReactNode } from "react";
import type { ChatMessage } from "@src/types";
import type { ParentIdea } from "@components/chat/types";
import { CONVERSATION_STATE, type ConversationState } from "@src/const";
import ConversationTranscript from "@components/chat/ConversationTranscript";
import ParentIdeaText from "@components/global/ParentIdeaText";
import Button from "@ds/Button";
import EndChatButton from "./reusable/EndChatButton";
import EarlyFinishButton from "./reusable/EarlyFinishButton";

// The session re-renders this section on every streamed token of the
// coach's reply; unmemoised, the whole idea document was parsed as
// Markdown again each time. Its only prop is the document string.
const MemoParentIdeaText = memo(ParentIdeaText);

interface ChatFeedbackMainSectionProps {
	showTranscript: boolean;
	setShowTranscript: (show: boolean) => void;
	parentIdea?: ParentIdea;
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

export default function ChatFeedbackMainSection({
	showTranscript,
	setShowTranscript,
	parentIdea,
	currConversation,
	conversationState,
	handleGetResult,
	handleEarlyFinish,
	isWrappingUp,
	finishDisabled = false,
	minConversationLenForEnd,
	canFinish = true,
	children
}: ChatFeedbackMainSectionProps) {
	const stickyStyle = "sticky bottom-0 bg-white border-t";
	return (
		<div className="relative grid grid-cols-5 grid-flow-row lg:h-[calc(100vh-158px)] lg:overflow-hidden">
			<div className="relative col-span-5 lg:col-span-3 lg:overflow-y-auto">
				{parentIdea && <MemoParentIdeaText content={parentIdea.summary} />}
			</div>
			<div
				className={`${stickyStyle} p-5 col-span-5 lg:col-span-2 lg:border-l 2xl:border-r border-stone-200 lg:overflow-y-auto lg:overflow-x-hidden lg:border-t-0`}
			>
				<div className={`flex justify-center flex-col gap-2`}>{children}</div>
				<div className="flex flex-col items-center">
					{!canFinish ? null : currConversation.length >= minConversationLenForEnd ? (
						<EndChatButton
							conversationState={conversationState}
							handleGetResult={handleGetResult}
							disabled={finishDisabled}
							classes="flex flex-col items-center"
						/>
					) : currConversation.length > 1 ? (
						<EarlyFinishButton
							conversationState={conversationState}
							handleEarlyFinish={handleEarlyFinish}
							isWrappingUp={isWrappingUp}
							disabled={finishDisabled}
							classes="flex flex-col items-center"
						/>
					) : null}
					{currConversation.length > 1 && (
						<Button
							variant="transparent"
							classes="border border-stone-200 mt-6 hidden sm:block"
							onClick={() => {
								setShowTranscript(!showTranscript);
							}}
						>
							{showTranscript ? "Hide Transcript" : "Show Transcript"}
						</Button>
					)}
					{showTranscript && (
						<div className="mt-4">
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
			</div>
		</div>
	);
}
