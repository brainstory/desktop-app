import { useState, useEffect, useRef } from "react";

import { getUserDailyStatusApi } from "@helpers/api/user";
import { getIdeaApi, linkIdeaLogApi } from "@helpers/api/idea";
import { getQueryParam } from "@helpers/helpers";
import { describeError } from "@helpers/describeError";
import { QUERY_PARAMS } from "@src/tauri/commands";
import { CHAT_TYPE, type ChatType } from "@src/const";

import { ChatSection } from "./ChatSection";
import { AppWrapper } from "@components/chat/reusable/AppWrapper";
import DailyIntentModal from "@components/form/DailyIntentModal";
import ErrorSection from "@components/error/ErrorSection";

/** Resolve the chat mode from the URL once, inside the component (module
 * scope would read window.location at import time and make the module
 * untestable). */
function chatTypeFromParams(): ChatType {
	const parentId = getQueryParam(QUERY_PARAMS.parentId);
	if (getQueryParam(QUERY_PARAMS.dailyIntent) === "true") {
		return CHAT_TYPE.DAILY_INTENT;
	}
	if (getQueryParam(QUERY_PARAMS.mode) === CHAT_TYPE.CONTINUATION) {
		return CHAT_TYPE.CONTINUATION;
	}
	if (parentId) {
		return CHAT_TYPE.FEEDBACK;
	}
	return CHAT_TYPE.ORIGINAL;
}

export default function ChatApp() {
	const isDailyIntent = getQueryParam(QUERY_PARAMS.dailyIntent) === "true";
	const urlChatType = chatTypeFromParams();
	const urlParentId = getQueryParam(QUERY_PARAMS.parentId);
	const initialDraftId = getQueryParam(QUERY_PARAMS.id);
	// A draft link that names only the draft (the library card links a
	// continuation without its parent, and every other non-feedback draft
	// - daily-intent ones included - as a bare /chat?id=) needs the
	// stored type and parent before the chat mounts: the type picks the
	// coach's prompt, the minimum length and the kind of summary. Links
	// that carry ?dailyIntent or ?parentId already say what they are.
	const needsDraftLookup = Boolean(initialDraftId && !isDailyIntent && !urlParentId);
	const [draftMode, setDraftMode] = useState<{ type: ChatType; parentId: string | null } | null>(
		null
	);
	const [draftLookupError, setDraftLookupError] = useState<string | null>(null);
	const [draftModeLoaded, setDraftModeLoaded] = useState(!needsDraftLookup);
	useEffect(() => {
		if (!needsDraftLookup || !initialDraftId) return;
		let current = true;
		getIdeaApi(initialDraftId)
			.then((idea) => {
				if (!current) return;
				const type =
					Object.values(CHAT_TYPE).find((value) => value === idea.type) ??
					CHAT_TYPE.ORIGINAL;
				setDraftMode({ type, parentId: idea.parentIdea?.id ?? null });
			})
			.catch((err) => {
				console.error("could not load draft", initialDraftId, err);
				if (current) setDraftLookupError(describeError(err).message);
			})
			.finally(() => {
				if (current) setDraftModeLoaded(true);
			});
		return () => {
			current = false;
		};
	}, [needsDraftLookup, initialDraftId]);
	const chatType = draftMode?.type ?? urlChatType;
	const parentId = draftMode ? draftMode.parentId : urlParentId;
	const isFromGuide = getQueryParam(QUERY_PARAMS.topic);
	const [logId, setLogId] = useState<string | null | undefined>(undefined);
	const [draftId, setDraftId] = useState(() => getQueryParam(QUERY_PARAMS.id));
	const [isLogModalOpen, setIsLogModalOpen] = useState(false);
	/** the daily-status read failed: warn + offer a retry instead of
	 * silently leaving the session unlinked from today's log */
	const [dailyStatusError, setDailyStatusError] = useState(false);
	const [statusAttempt, setStatusAttempt] = useState(0);
	/** the mounted chat holds an answer or an idea of its own */
	const sessionStartedRef = useRef(false);
	/** linking a submitted log to the session's idea failed */
	const [logLinkError, setLogLinkError] = useState<{ ideaId: string; logId: string } | null>(
		null
	);

	useEffect(() => {
		if (isDailyIntent) {
			let isCurrent = true;
			getUserDailyStatusApi()
				.then((resp) => {
					if (!isCurrent) return;
					setDailyStatusError(false);
					if (!resp.logId) {
						setIsLogModalOpen(true);
					}
					setLogId(resp.logId);
					// Today's intent draft is adopted only by a chat that has
					// nothing of its own yet. After a failed first read the
					// user may already be talking (and that session's idea IS
					// today's intent once created): a late "Try again" must
					// only pick up the log id, not remount the chat under a
					// recording or a reply in flight.
					if (
						resp.intentIdeaId &&
						resp.intentIdeaId !== getQueryParam(QUERY_PARAMS.id) &&
						!sessionStartedRef.current
					) {
						// intent idea draft is found
						const url = new URL(window.location.href);
						const params = new URLSearchParams(url.search);
						params.set(QUERY_PARAMS.id, resp.intentIdeaId);
						// replace, not push: Back must leave the chat, not open a
						// fresh session at /chat with no id. The entry's state is
						// kept: the client router ignores Back/Forward to an
						// entry without one.
						history.replaceState(history.state, "", "?" + params.toString());
						setDraftId(resp.intentIdeaId);
					}
				})
				.catch((err) => {
					console.error("error getting daily status", err);
					if (!isCurrent) return;
					setDailyStatusError(true);
					// the session must not stay un-creatable forever: treat the
					// status as "no log today" (the strip below offers a retry)
					setLogId(null);
				});
			return () => {
				isCurrent = false;
			};
		}
	}, [isDailyIntent, statusAttempt]);

	const linkLog = (ideaId: string, submittedLogId: string): void => {
		setLogLinkError(null);
		linkIdeaLogApi(ideaId, submittedLogId).catch((err) => {
			console.error("failed to link the daily log to this session", err);
			setLogLinkError({ ideaId, logId: submittedLogId });
		});
	};

	/** A log submitted after the session's idea exists must link back to
	 * it (the idea was created while no log was known). Without an idea
	 * yet, the create carries the log id - and a create already in
	 * flight links it when it lands (useIdeaPersistence). */
	const handleLogSubmit = (submittedLogId: string | null) => {
		setLogId(submittedLogId);
		if (typeof submittedLogId === "string") {
			const ideaId = getQueryParam(QUERY_PARAMS.id);
			if (ideaId) linkLog(ideaId, submittedLogId);
		}
	};

	const showLogPrompt = isDailyIntent && logId === null && !isLogModalOpen;

	return (
		<AppWrapper>
			{dailyStatusError && (
				<div
					role="alert"
					className="flex items-center justify-between gap-4 border border-amber-300 bg-amber-50 text-amber-900 rounded-lg p-4 m-4 text-sm"
				>
					<span>
						Couldn&rsquo;t load today&rsquo;s daily intent status — a new log may not be
						linked to this session. You can keep talking, or try again.
					</span>
					<button
						className="underline font-semibold whitespace-nowrap"
						onClick={() => {
							setDailyStatusError(false);
							setStatusAttempt((attempt) => attempt + 1);
						}}
					>
						Try again
					</button>
				</div>
			)}
			{showLogPrompt && (
				<div
					role="status"
					className="flex items-center justify-center gap-3 border border-amber-300 bg-amber-50 text-amber-900 rounded-lg p-3 m-4 text-sm"
				>
					<span>Today&rsquo;s daily log isn&rsquo;t filled in yet.</span>
					<button
						className="underline font-semibold whitespace-nowrap"
						onClick={() => setIsLogModalOpen(true)}
					>
						Fill it in
					</button>
				</div>
			)}
			{logLinkError && (
				<div
					role="alert"
					className="flex items-center justify-between gap-4 border border-amber-300 bg-amber-50 text-amber-900 rounded-lg p-4 m-4 text-sm"
				>
					<span>
						Your daily log is saved, but it couldn&rsquo;t be linked to this session.
					</span>
					<button
						className="underline font-semibold whitespace-nowrap"
						onClick={() => linkLog(logLinkError.ideaId, logLinkError.logId)}
					>
						Try again
					</button>
				</div>
			)}
			{isLogModalOpen && (
				<DailyIntentModal
					setLogId={handleLogSubmit}
					onClose={() => setIsLogModalOpen(false)}
				/>
			)}
			{/* key field so that rerender happens if daily intent draft idea found */}
			{draftLookupError !== null ? (
				<ErrorSection
					title="Draft idea not found"
					paragraphs={[
						"This draft could not be opened. It may have been deleted.",
						draftLookupError
					]}
					showRestartHint
				/>
			) : draftModeLoaded && chatType === CHAT_TYPE.CONTINUATION && !parentId ? (
				<p role="alert" className="p-6">
					This continuation has no parent idea and cannot be opened.
				</p>
			) : (
				draftModeLoaded && (
					<ChatSection
						key={draftId}
						dailyStatusLoading={isDailyIntent && logId === undefined}
						dailyLogId={logId}
						draftId={draftId ?? undefined}
						chatType={chatType}
						parentIdParam={parentId}
						fromGuideParam={isFromGuide}
						onSessionStarted={() => {
							sessionStartedRef.current = true;
						}}
						onLogLinkFailed={(ideaId, unlinkedLogId) =>
							setLogLinkError({ ideaId, logId: unlinkedLogId })
						}
						conversationEndCallbacks={() => {
							// end-of-session survey intentionally not part of the desktop app
						}}
					/>
				)
			)}
		</AppWrapper>
	);
}
