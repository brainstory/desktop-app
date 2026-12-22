import { useCallback, useState, useRef, useEffect } from "react";
import { useStore } from "@nanostores/react";
import { $aiStatus, llmAvailability, sttAvailability } from "@components/global/aiStatusStore";
import {
	CONVERSATION_STATE,
	MIN_CONVERSATION_LENGTH_BEFORE_SAVE,
	CHAT_TYPE,
	canFinishFrom,
	type ChatType
} from "@src/const";
import { findMostRecentAssistantContent, getFirstPrompt } from "@helpers/chat";
import type { ChatMessage } from "@src/types";
import type { ChatErrorSource, ParentIdea } from "@components/chat/types";
import { getIdeaApi } from "@helpers/api/idea";
import { getQueryParam } from "@helpers/helpers";
import { QUERY_PARAMS } from "@src/tauri/commands";

import ChatRecorder, { MAX_CONVERSATION_LENGTH } from "@components/chat/reusable/ChatRecorder";
import FinishedResultSection from "@components/chat/reusable/FinishedResultSection";
import ChatIdeaMainSection from "@components/chat/ChatIdeaMainSection";
import ChatFeedbackMainSection from "@components/chat/ChatFeedbackMainSection";
import ErrorSection from "@components/error/ErrorSection";
import { ChatErrorBanner } from "@components/chat/ChatErrorBanner";
import { ModelStatusNotice } from "@components/chat/ModelStatusNotice";
import { useChatSession, type ChatSessionEvent } from "@components/chat/useChatSession";
import {
	useDraftLoader,
	useIdeaPersistence,
	type ChatFatalError
} from "@components/chat/useIdeaPersistence";

import { AssistantResponseText } from "@components/chat/AssistantResponseText";
import LastAnswerActions from "@components/chat/reusable/LastAnswerActions";
import ChatTopBar from "./reusable/ChatTopBar";

/** Astro's client-router before-preparation event (the subset used
 * here; the full shape lives in astro:transitions/client). `loader`
 * fetches the next page and may be replaced to do something first.
 * Cancelling the event does NOT hold the navigation: the router then
 * falls back to a full page load of the destination. */
interface BeforePreparationEvent extends Event {
	loader: () => Promise<void>;
}

/** The same-app link a click would follow, or null. Mirrors the client
 * router's own test (plain left click on a same-origin link that stays
 * in this window), minus the same-page links that go nowhere. */
function navigationLinkOf(event: MouseEvent): HTMLAnchorElement | null {
	if (event.defaultPrevented || event.button !== 0) return null;
	if (event.metaKey || event.ctrlKey || event.altKey || event.shiftKey) return null;
	const target = event.composedPath()[0] ?? event.target;
	const link = target instanceof Element ? target.closest("a") : null;
	if (!link?.href || link.hasAttribute("download")) return null;
	if (link.target && link.target !== "_self") return null;
	const to = new URL(link.href, window.location.href);
	if (to.origin !== window.location.origin) return null;
	if (to.pathname === window.location.pathname && to.search === window.location.search) {
		return null;
	}
	return link;
}

const LEAVE_UNSAVED_MESSAGE =
	"Your latest changes are not saved yet. Retry saving, or click the link again to leave without them.";
const LEAVE_GENERATING_MESSAGE =
	"Your summary is still being written. Wait for it to finish, or click the link again to leave without it.";
const LEAVE_PARTIAL_MESSAGE =
	"Your partly written summary is not saved. Keep it as a draft, or click the link again to leave without it.";

/** Why a link click was held back: saves that can't land, a summary
 * still being written, or one that stopped partway and awaits the
 * retry/keep decision. */
type HoldReason = "unsaved" | "generating" | "partial";

interface ChatSectionProps {
	draftId?: string;
	dailyLogId?: string | null;
	/** today's daily-intent status is still being read: recording waits */
	dailyStatusLoading?: boolean;
	/** chat mode (computed by the parent from the URL, so this module has
	 * no import-time window.location reads) */
	chatType?: ChatType;
	/** ?parentId= query value, when giving feedback on an idea */
	parentIdParam?: string | null;
	/** ?topic= query value (guide entry) */
	fromGuideParam?: string | null;
	conversationEndCallbacks: () => void;
	/** the session holds something of its own (an answer or an idea):
	 * the parent must not swap it for another draft from here on */
	onSessionStarted?: () => void;
	/** today's log could not be linked to the idea this session created */
	onLogLinkFailed?: (ideaId: string, logId: string) => void;
}

export function ChatSection({
	draftId,
	dailyLogId,
	dailyStatusLoading = false,
	chatType = CHAT_TYPE.ORIGINAL,
	parentIdParam = null,
	fromGuideParam = null,
	conversationEndCallbacks,
	onSessionStarted,
	onLogLinkFailed
}: ChatSectionProps) {
	const [result, setResult] = useState("");
	const [parentIdea, setParentIdea] = useState<ParentIdea | undefined>();
	const [showTranscript, setShowTranscript] = useState(false);
	/** an early wrap-up asked for the session to be created before
	 * summarizing (see isWrappingUp below) */
	const [wrapUpRequested, setWrapUpRequested] = useState(false);
	/** the early wrap-up waits for the create: one-shot, cleared when the
	 * create fails (a later unrelated create must not finish the session) */
	const finishAfterCreateRef = useRef(false);
	/** fatal load failure: an error section replaces the mic ui */
	const [fatalError, setFatalError] = useState<ChatFatalError | null>(null);
	/** an AI error (other than the moderation resend case) or a save error */
	const [chatError, setChatError] = useState<{
		message: string;
		source: ChatErrorSource;
		/** set when this message reports a held link click: clicking that
		 * link again leaves anyway. Part of the message on purpose: once
		 * it is dismissed, replaced or out of date, the next click is
		 * held (and explained) again. */
		held?: { href: string; reason: HoldReason };
	} | null>(null);
	const onSessionError = useCallback(
		(message: string, source: ChatErrorSource = "ai") => setChatError({ message, source }),
		[]
	);
	const onSaveError = useCallback((message: string) => {
		setChatError({ message, source: "save" });
		// a failed create must release the early wrap-up button instead of
		// leaving it stuck on "Wrapping up…" - and must not arm a summary
		// that fires after some later, unrelated create lands
		finishAfterCreateRef.current = false;
		setWrapUpRequested(false);
	}, []);
	// An error stays up until the thing it reports is retried or has
	// recovered (or it is dismissed): a banner saying "not saved yet"
	// above a "Saved" label, or "the AI couldn't respond" above a fresh
	// reply, tells the user nothing they can trust.
	const clearError = useCallback(
		(source: ChatErrorSource) =>
			setChatError((current) => (current?.source === source ? null : current)),
		[]
	);
	const onAiRequestStarted = useCallback(
		() =>
			setChatError((current) =>
				current?.source === "ai" ||
				// a held click about an earlier summary
				(current?.held && current.held.reason !== "unsaved")
					? null
					: current
			),
		[]
	);
	const onSaved = useCallback(() => clearError("save"), [clearError]);

	const aiStatus = useStore($aiStatus);
	const modelAvailability = llmAvailability(aiStatus);
	const speechAvailability = sttAvailability(aiStatus);
	// "Missing" and "error" block the input that would only fail; "unknown"
	// (no status yet) never blocks. "Loading" keeps its dedicated copy.
	const llmBlocked = modelAvailability === "missing" || modelAvailability === "error";
	const sttBlocked = speechAvailability === "missing" || speechAvailability === "error";

	// computed once: the prompt only matters for the initial message, so
	// the lazy initializer keeps it out of every later render
	const [currConversation, setCurrConversation] = useState<ChatMessage[]>(() => [
		{ role: "assistant", content: getFirstPrompt(chatType) }
	]);
	// per-type minimum (daily-intent sessions need less), typed so the
	// DEFAULT fallback needs no non-null assertion
	const minConversationLenForCreateAndEnd =
		MIN_CONVERSATION_LENGTH_BEFORE_SAVE[chatType] ??
		MIN_CONVERSATION_LENGTH_BEFORE_SAVE.DEFAULT;

	/** the idea this chat reacts to has arrived (read by the draft
	 * loader's callback, which outlives the render it was created in) */
	const parentLoadedRef = useRef(false);
	const dispatchRef = useRef<((event: ChatSessionEvent) => void) | null>(null);

	const fetchParentIdea = (parentId: string): void => {
		getIdeaApi(parentId)
			.then((res) => {
				document.title =
					chatType === CHAT_TYPE.CONTINUATION
						? `Continue thinking about "${res.title}"`
						: `Feedback for "${res.title}"`;
				// creatorName is only set on ideas imported from someone else;
				// without it the model is told the user wrote the idea
				setParentIdea({
					id: res.id,
					title: res.title,
					summary: res.summary,
					creatorName: res.creatorName
				});
				parentLoadedRef.current = true;
				// a restored draft that still owes the user a reply was
				// waiting for this document (same batch as the state above,
				// so the request is built with the idea in it)
				dispatchRef.current?.({ type: "parentReady" });
			})
			.catch((err) => {
				console.error("Parent Idea not found with ID", parentId, err);
				setFatalError("parent-not-found");
			});
	};

	const persistence = useIdeaPersistence(currConversation, result, {
		initialIdeaId: draftId,
		chatType,
		parentIdParam,
		dailyLogId,
		minLength: minConversationLenForCreateAndEnd,
		onError: onSaveError,
		onSaved,
		onLogLinkFailed,
		onFatalError: setFatalError,
		onParentIdea: fetchParentIdea
	});

	const session = useChatSession(currConversation, setCurrConversation, {
		chatType,
		parentIdea,
		ideaId: persistence.ideaId,
		fromGuideParam,
		onError: onSessionError,
		onAiRequestStarted,
		conversationEndCallbacks,
		saveResult: persistence.saveResult,
		setResult
	});
	const { dispatch } = session;
	useEffect(() => {
		dispatchRef.current = dispatch;
	}, [dispatch]);

	// feedback and continuation chats react to another idea: nothing can
	// be asked of the model before it is loaded
	const needsParent = chatType === CHAT_TYPE.CONTINUATION || chatType === CHAT_TYPE.FEEDBACK;

	const draftStatus = useDraftLoader(persistence.ideaId, parentIdParam, {
		conversationLengthRef: persistence.conversationLengthRef,
		fetchedParentRef: persistence.fetchedParentRef,
		createdIdeaIdRef: persistence.createdIdeaIdRef,
		setIdeaId: persistence.setIdeaId,
		setCurrConversation,
		markPersisted: persistence.markPersisted,
		// The draft arrives before its parent idea (the loader only
		// learns the parent's id from the draft). A draft ending on the
		// user's turn would otherwise ask the coach at once - without the
		// document the whole chat is about.
		onDraftRestored: (lastRole) =>
			dispatch({
				type: "draftRestored",
				lastRole,
				holdReply: needsParent && !parentLoadedRef.current
			}),
		onParentIdea: fetchParentIdea,
		onFatalError: setFatalError
	});

	// the specific members the interception/finish paths depend on: a
	// whole-object dependency re-runs them on every streamed token (see
	// the memo comments in the hooks)
	const { ideaId: sessionIdeaId, hasUnsavedChanges, whenIdle, requestCreate } = persistence;
	const { handleGetResult } = session;

	/** an early wrap-up is creating/saving the session before
	 * summarizing. Over as soon as the idea exists: the summary request
	 * takes it from there (conversationState), and a summary that then
	 * fails or is cancelled must not leave the button on "Wrapping up…". */
	const isWrappingUp = wrapUpRequested && !sessionIdeaId;

	// (an answer still being recorded or transcribed counts: remounting
	// the chat under it would discard the audio)
	const sessionStarted =
		Boolean(sessionIdeaId) ||
		currConversation.length > 1 ||
		session.isRecording ||
		(session.conversationState !== CONVERSATION_STATE.Start &&
			session.conversationState !== CONVERSATION_STATE.Idle);
	const onSessionStartedRef = useRef(onSessionStarted);
	useEffect(() => {
		onSessionStartedRef.current = onSessionStarted;
	});
	useEffect(() => {
		if (sessionStarted) onSessionStartedRef.current?.();
	}, [sessionStarted]);

	// Cmd/Ctrl+Enter ends the session once there is something to end
	// with (the same condition that shows a finish button)
	// (only skips so far = nothing to save: the create would never run and
	// a wrap-up would wait on it forever)
	const hasSomethingToFinish = Boolean(persistence.ideaId) || persistence.hasMeaningfulAnswer;
	const canFinish =
		currConversation.length >= minConversationLenForCreateAndEnd &&
		!result &&
		hasSomethingToFinish;

	/** the held click is being replayed now that the saves landed */
	const replayingClickRef = useRef(false);
	/** the summary itself is a reason to hold a click. (The session stays
	 * in FinishWithResult after the summary was saved: readyToSave tells
	 * a finished one from one still being written.) */
	const summaryHold: HoldReason | null =
		session.conversationState === CONVERSATION_STATE.FinishWithResult && !session.readyToSave
			? "generating"
			: session.resultStoppedEarly && result
				? "partial"
				: null;
	const summaryHoldRef = useRef(summaryHold);
	const heldRef = useRef(chatError?.held);
	useEffect(() => {
		summaryHoldRef.current = summaryHold;
		heldRef.current = chatError?.held;
	}, [summaryHold, chatError]);
	// "still being written" must not outlive the writing
	const heldReason = chatError?.held?.reason;
	const visibleError =
		heldReason && heldReason !== "unsaved" && heldReason !== summaryHold ? null : chatError;
	/** retrying a save can't help a summary that is not finished */
	const canRetrySave = heldReason === undefined || heldReason === "unsaved";

	// Leaving through an in-app link unloads this page's state: a pending
	// autosave would be dropped (the pagehide flush is fire-and-forget),
	// an unsaved summary lost, a running summary cancelled. The click is
	// held BEFORE the client router sees it (capture phase; the router
	// skips a prevented click) - cancelling the router's own
	// before-preparation event cannot hold anything, it turns the
	// navigation into a full page load. Once the writes have landed the
	// click is replayed; when they can't, say so and let a second click
	// on the same link leave anyway.
	useEffect(() => {
		const onClick = (event: MouseEvent): void => {
			if (replayingClickRef.current) return;
			const link = navigationLinkOf(event);
			if (!link) return;
			const reason = summaryHoldRef.current ?? (hasUnsavedChanges() ? "unsaved" : null);
			if (!reason) return;
			// only a click that was warned about this very loss leaves
			const held = heldRef.current;
			if (held?.href === link.href && held.reason === reason) {
				setChatError(null);
				return;
			}
			event.preventDefault();
			if (reason !== "unsaved") {
				setChatError({
					message:
						reason === "generating" ? LEAVE_GENERATING_MESSAGE : LEAVE_PARTIAL_MESSAGE,
					source: "save",
					held: { href: link.href, reason }
				});
				return;
			}
			whenIdle().then(
				() => {
					if (!link.isConnected) {
						window.location.assign(link.href);
						return;
					}
					replayingClickRef.current = true;
					try {
						link.click();
					} finally {
						replayingClickRef.current = false;
					}
				},
				() => {
					setChatError({
						message: LEAVE_UNSAVED_MESSAGE,
						source: "save",
						held: { href: link.href, reason: "unsaved" }
					});
				}
			);
		};
		document.addEventListener("click", onClick, true);
		return () => document.removeEventListener("click", onClick, true);
		// the two members the interceptor reads, not the whole object: a
		// broader key would re-register this listener on every streamed
		// token (saveState changes while a reply streams)
	}, [hasUnsavedChanges, whenIdle]);

	// Router navigations that are not link clicks (Back/Forward,
	// navigate(), a "leave anyway" click): give the pending writes the
	// time it takes to fetch the next page. The router's loader is
	// wrapped, never cancelled (see above); a save that cannot land does
	// not block these - the unmount flush is its last attempt.
	useEffect(() => {
		const onBeforePreparation = (event: Event): void => {
			if (!hasUnsavedChanges()) return;
			const routerEvent = event as BeforePreparationEvent;
			const load = routerEvent.loader;
			routerEvent.loader = async () => {
				await whenIdle().catch(() => {});
				await load();
			};
		};
		document.addEventListener("astro:before-preparation", onBeforePreparation);
		return () => document.removeEventListener("astro:before-preparation", onBeforePreparation);
	}, [hasUnsavedChanges, whenIdle]);

	// after the draft loader: its status decides whether input waits
	const restoringDraft = draftStatus === "loading";
	// (was continuation-only: a feedback chat let the user record or send
	// before the idea had loaded, and the coach answered without it)
	const loadingContinuation = needsParent && !parentIdea;
	const micBlockedReason = loadingContinuation
		? "Loading the original idea…"
		: dailyStatusLoading
			? "Loading today's status…"
			: restoringDraft
				? "Restoring your draft…"
				: llmBlocked
					? "Set up AI to begin"
					: sttBlocked
						? "Speech model needed"
						: undefined;
	const sendBlockedReason = loadingContinuation
		? "Loading the original idea…"
		: dailyStatusLoading
			? "Loading today's status…"
			: restoringDraft
				? "Restoring your draft…"
				: llmBlocked
					? "Set up AI to reply"
					: undefined;

	/** Wrap up the session and generate its summary. The summary needs
	 * the idea to exist, so a session without one is created first; the
	 * effect below finishes the job when the create lands (the later
	 * unrelated-create guard lives in the ref, see finishAfterCreateRef).
	 * Both finish buttons route through here, so a failed create retries
	 * instead of dead-ending "Generate Summary" on a session without an
	 * idea id. */
	const finishSession = useCallback(() => {
		// nothing to save or summarize yet: the create waits for a real
		// answer, so wrapping up now would spin forever
		if (!hasSomethingToFinish) return;
		if (sessionIdeaId) {
			handleGetResult();
			return;
		}
		finishAfterCreateRef.current = true;
		setWrapUpRequested(true);
		requestCreate();
	}, [sessionIdeaId, handleGetResult, requestCreate, hasSomethingToFinish]);

	// the keyboard twin of the finish buttons (Cmd/Ctrl+Enter): live
	// only while the buttons themselves are enabled. Without the state
	// guard the shortcut started a summary underneath a streaming coach
	// reply or a running transcription, and a second press started a
	// second summary.
	// Nor while the mic is recording: the answer being spoken is not in
	// the conversation yet, and the summary view unmounts the recorder,
	// which discards the audio.
	const finishBlocked = session.isRecording;
	const finishShortcutLive =
		canFinish && !isWrappingUp && !finishBlocked && canFinishFrom(session.conversationState);
	useEffect(() => {
		if (!finishShortcutLive) return;
		const onKeyDown = (event: KeyboardEvent): void => {
			// a field that owns this chord (the composer sending its
			// text, the edit-answer box saving) already handled it
			if (event.defaultPrevented) return;
			if (event.key === "Enter" && (event.metaKey || event.ctrlKey)) {
				event.preventDefault();
				finishSession();
			}
		};
		window.addEventListener("keydown", onKeyDown);
		return () => window.removeEventListener("keydown", onKeyDown);
	}, [finishShortcutLive, finishSession]);

	useEffect(() => {
		if (!finishAfterCreateRef.current || !persistence.ideaId) return;
		finishAfterCreateRef.current = false;
		handleGetResult();
	}, [persistence.ideaId, handleGetResult]);

	/** the banner's "Try again" for a save error: the summary's own save
	 * when that is what failed, the transcript autosave otherwise */
	const retrySave = (): void => {
		setChatError(null);
		if (session.resultSaveError !== null) {
			session.retrySaveResult();
		} else {
			persistence.retryAutosave();
		}
	};

	if (result) {
		return (
			<>
				{/* only what concerns leaving this view (a held navigation):
				 * generation and save failures have their own panel below */}
				{visibleError?.source === "save" && (
					<ChatErrorBanner
						aiError={visibleError.message}
						source="save"
						onDismiss={() => setChatError(null)}
						onRetry={canRetrySave ? retrySave : undefined}
					/>
				)}
				<FinishedResultSection
					ideaId={persistence.ideaId}
					result={result}
					readyForFinish={session.readyToSave}
					isComplete={session.resultComplete}
					saveError={session.resultSaveError}
					onRetrySave={retrySave}
					droppedTurns={session.resultDroppedTurns}
					shortenedTurns={session.resultShortenedTurns}
					isIncomplete={session.resultIncomplete}
					generationStopped={session.resultStoppedEarly}
					stopReason={session.resultStopReason}
					onRetryGeneration={session.handleGetResult}
					onKeepDraft={() => session.keepPartialResult(result)}
					statusText={session.resultStatus}
					cardsMissing={session.resultCardsMissing}
					ideaCapped={session.resultIdeaCapped}
				/>
			</>
		);
	} else if (fatalError === "draft-not-found") {
		return (
			<ErrorSection
				title="Draft idea not found"
				paragraphs={[
					"This draft no longer exists.",
					"If you did not mean to open a draft, start a new idea instead"
				]}
			/>
		);
	} else if (fatalError === "parent-not-found") {
		return (
			<ErrorSection
				title="Idea not found"
				paragraphs={[
					chatType === CHAT_TYPE.CONTINUATION
						? "The idea you wanted to continue no longer exists in this library."
						: "The idea you were giving feedback on no longer exists in this library."
				]}
			/>
		);
	} else {
		const lastAssistantContent = findMostRecentAssistantContent(currConversation);
		const aiMessageContent = session.isUserResendRequired
			? session.inappropriateUserTranscript
			: (session.streamingReply ?? lastAssistantContent);
		const modelLoading = modelAvailability === "loading";
		// whatever locks Send locks the other ways of asking the coach
		// too: they would only fail (and "ask a different question"
		// leaves its marker in the transcript each time it does)
		const coachUnavailable =
			Boolean(sendBlockedReason) ||
			modelLoading ||
			currConversation.length > MAX_CONVERSATION_LENGTH;
		const enableSkip =
			currConversation.length > 1 &&
			session.conversationState === CONVERSATION_STATE.Idle &&
			!session.isRecording &&
			!coachUnavailable;
		// the answer sits right before the final assistant reply, or - when
		// the coach never answered it - at the very end
		const lastAnswerUnanswered = currConversation.at(-1)?.role === "user";
		const lastUserContent = session.canReviseLastAnswer
			? currConversation[currConversation.length - (lastAnswerUnanswered ? 1 : 2)]!.content
			: null;
		// the coach's request for the last message failed or was cancelled:
		// offer to send it again (a dictated answer or an edited one is in
		// no composer to resend from)
		const retryCoach =
			session.hasUnansweredUserTurn && !coachUnavailable
				? session.retryCoachResponse
				: undefined;
		const isFeedback = chatType === CHAT_TYPE.FEEDBACK;
		const feedbackParent = isFeedback ? parentIdea : undefined;
		const mainSectionChildren = [
			<AssistantResponseText
				key="assistant-response"
				styleSetting={isFeedback && "feedback"}
				content={aiMessageContent}
				enableSkip={enableSkip}
				handleSkipQuestion={session.askADifferentQuestion}
				didFailToSend={session.isUserResendRequired}
			/>,
			lastUserContent !== null ? (
				<LastAnswerActions
					key="last-answer-actions"
					lastAnswer={lastUserContent}
					onEdit={session.editLastUserMessage}
					onRemove={session.removeLastUserTurn}
					onResend={lastAnswerUnanswered ? retryCoach : undefined}
				/>
			) : null,
			// Not mounted before the idea this chat reacts to has loaded:
			// nothing may be recorded or sent without it.
			loadingContinuation ? (
				<p key="chat-recorder" role="status" className="text-sm text-stone-500 text-center">
					Loading the original idea…
				</p>
			) : (
				<ChatRecorder
					key="chat-recorder"
					isCompressed={isFeedback}
					conversationState={session.conversationState}
					dispatch={dispatch}
					currConversation={currConversation}
					setCurrConversation={setCurrConversation}
					handleGetResponse={session.handleGetResponse}
					modelLoading={modelLoading}
					micBlockedReason={micBlockedReason}
					micBlockedTransient={dailyStatusLoading || restoringDraft}
					sendBlockedReason={sendBlockedReason}
					resultStatus={session.resultStatus}
				/>
			)
		];

		return (
			<section>
				{restoringDraft && (
					<p role="status" className="text-sm text-stone-500 text-center pt-4">
						Restoring your draft…
					</p>
				)}
				{visibleError && (
					<ChatErrorBanner
						aiError={visibleError.message}
						source={visibleError.source}
						onDismiss={() => setChatError(null)}
						onRetry={
							visibleError.source === "save"
								? canRetrySave
									? retrySave
									: undefined
								: retryCoach
						}
					/>
				)}
				{/* The coach's reply is a plain paragraph: without this a
				 * screen reader hears "sending message..." and then nothing.
				 * Fed from the conversation, so it speaks once per finished
				 * reply and never per streamed token. */}
				<p role="status" className="sr-only">
					{currConversation.length > 1 &&
					session.conversationState === CONVERSATION_STATE.Idle &&
					currConversation.at(-1)?.role === "assistant"
						? `The coach replied: ${lastAssistantContent ?? ""}`
						: ""}
				</p>
				<ModelStatusNotice
					availability={modelAvailability}
					error={aiStatus.llm.error}
					modelId={aiStatus.llm.model_id}
					progress={aiStatus.llm.progress}
				/>
				<ChatTopBar
					parentIdea={feedbackParent}
					showTranscript={showTranscript}
					setShowTranscript={setShowTranscript}
					leftButtonIcon={
						fromGuideParam && !getQueryParam(QUERY_PARAMS.id)
							? "arrow-back-outline"
							: null
					}
					leftButtonHref="/get-started"
					saveState={persistence.saveState}
				/>
				{isFeedback ? (
					<ChatFeedbackMainSection
						showTranscript={showTranscript}
						setShowTranscript={setShowTranscript}
						parentIdea={feedbackParent}
						currConversation={currConversation}
						conversationState={session.conversationState}
						handleGetResult={finishSession}
						handleEarlyFinish={finishSession}
						isWrappingUp={isWrappingUp}
						finishDisabled={finishBlocked}
						minConversationLenForEnd={minConversationLenForCreateAndEnd}
						canFinish={hasSomethingToFinish}
					>
						{mainSectionChildren}
					</ChatFeedbackMainSection>
				) : (
					<ChatIdeaMainSection
						showTranscript={showTranscript}
						setShowTranscript={setShowTranscript}
						currConversation={currConversation}
						conversationState={session.conversationState}
						handleGetResult={finishSession}
						handleEarlyFinish={finishSession}
						isWrappingUp={isWrappingUp}
						finishDisabled={finishBlocked}
						minConversationLenForEnd={minConversationLenForCreateAndEnd}
						canFinish={hasSomethingToFinish}
					>
						{mainSectionChildren}
					</ChatIdeaMainSection>
				)}
			</section>
		);
	}
}
