/**
 * Idea persistence for the chat: create-once, debounced sequenced
 * autosave, draft loading, and parent-idea fetching. Extracted from
 * ChatSection so the component handles rendering + generation flow.
 */

import { useCallback, useEffect, useMemo, useRef, useState } from "react";
import type { ChatMessage } from "@src/types";
import {
	ASK_A_DIFFERENT_QUESTION,
	CHAT_SAVE_STATE,
	CHAT_TYPE,
	type ChatSaveState,
	type ChatType
} from "@src/const";
import {
	createIdeaApi,
	getIdeaApi,
	isTranscriptChangedError,
	linkIdeaLogApi,
	updateIdeaApi
} from "@helpers/api/idea";
import { getQueryParam, normalizeApiError } from "@helpers/helpers";
import { describeError } from "@helpers/describeError";
import { QUERY_PARAMS } from "@src/tauri/commands";

/** Load failures that replace the whole chat UI with an error section. */
export type ChatFatalError = "draft-not-found" | "parent-not-found";

export interface IdeaPersistenceOptions {
	chatType: ChatType;
	parentIdParam: string | null;
	dailyLogId?: string | null;
	/** the draft id from the URL, seeding the initial ideaId */
	initialIdeaId?: string;
	/** minimum conversation length before an idea row is created */
	minLength: number;
	/** called for error surfacing in the parent */
	onError: (message: string) => void;
	/** everything this session wrote is stored again (after a create, an
	 * autosave or the final save): a "not saved" message is out of date */
	onSaved?: () => void;
	/** linking today's log to the idea just created failed. Not a save
	 * error: re-saving the transcript does not link the log, so this
	 * needs its own report and retry. */
	onLogLinkFailed?: (ideaId: string, logId: string) => void;
	/** called for fatal load failures (the parent renders the section) */
	onFatalError: (error: ChatFatalError) => void;
	/** fetch and display the parent idea (feedback flow) */
	onParentIdea: (parentId: string) => void;
}

export function useIdeaPersistence(
	conversation: ChatMessage[],
	result: string,
	options: IdeaPersistenceOptions
) {
	const {
		chatType,
		parentIdParam,
		dailyLogId,
		minLength,
		initialIdeaId,
		onError,
		onSaved,
		onLogLinkFailed,
		onFatalError,
		onParentIdea
	} = options;

	const [ideaId, setIdeaId] = useState<string | undefined>(initialIdeaId);
	const [saveState, setSaveState] = useState<ChatSaveState>(CHAT_SAVE_STATE.WAITING);
	const [createAttempt, setCreateAttempt] = useState(0);

	// refs so the effects see live values without re-running
	const creatingIdeaRef = useRef(false);
	const createPromiseRef = useRef<Promise<void> | null>(null);
	const conversationLengthRef = useRef(conversation.length);
	const fetchedParentRef = useRef<string | null>(null);
	/** the idea this session created: the draft loader must not re-fetch
	 * it (there is nothing to restore, and a failed read would replace
	 * the live chat with "Draft idea not found") */
	const createdIdeaIdRef = useRef<string | null>(null);
	const onErrorRef = useRef(onError);
	const onSavedRef = useRef(onSaved);
	const onLogLinkFailedRef = useRef(onLogLinkFailed);
	/** the log id as of the latest render: a create already in flight was
	 * sent with the value it started with */
	const dailyLogIdRef = useRef(dailyLogId);
	useEffect(() => {
		onErrorRef.current = onError;
		onSavedRef.current = onSaved;
		onLogLinkFailedRef.current = onLogLinkFailed;
		dailyLogIdRef.current = dailyLogId;
	});

	/** false once this instance is torn down: a create completion
	 * landing after teardown still hands the newest transcript to the
	 * save queue (that data must not be lost) but is otherwise obsolete
	 * and must not touch the history/URL a new session now owns */
	const aliveRef = useRef(true);
	useEffect(() => {
		aliveRef.current = true;
		return () => {
			aliveRef.current = false;
		};
	}, []);

	// Autosave plumbing. Every write goes through one promise chain, so at
	// most one updateIdeaApi is in flight and writes land in order; the
	// pending slot coalesces bursts so the latest conversation wins.
	const pendingSaveRef = useRef<{ ideaId: string; conversation: ChatMessage[] } | null>(null);
	const saveQueueRef = useRef<Promise<unknown>>(Promise.resolve());
	const drainQueuedRef = useRef(false);
	const debounceRef = useRef<number | null>(null);
	/** saves started but not finished (queued steps count once started) */
	const savesInFlightRef = useRef(0);
	/** the conversation already in the database (created, loaded or saved):
	 * autosaving it again would be a redundant write */
	const persistedRef = useRef<ChatMessage[] | null>(null);
	/** newest transcript this session has seen, tracked independently of
	 * the assigned idea id: the create completion may fire after the hook
	 * unmounted, when no effect will ever run again */
	const latestConversationRef = useRef(conversation);
	/** the final result (summary) is being saved or its save failed: it
	 * exists only in memory until that write lands */
	const resultUnsavedRef = useRef(false);

	const markPersisted = useCallback((saved: ChatMessage[]) => {
		persistedRef.current = saved;
	}, []);

	const flushAutosave = useCallback(() => {
		if (debounceRef.current !== null) {
			window.clearTimeout(debounceRef.current);
			debounceRef.current = null;
		}
		// a queued (not yet started) step reads the pending slot when it
		// runs, so it already covers this flush
		if (!pendingSaveRef.current || drainQueuedRef.current) return;
		drainQueuedRef.current = true;
		saveQueueRef.current = saveQueueRef.current.then(async () => {
			drainQueuedRef.current = false;
			const job = pendingSaveRef.current;
			pendingSaveRef.current = null;
			if (!job) return;
			// the same snapshot reached the database while this job waited
			// in the pending slot (e.g. the create-completion handoff):
			// writing it again would be redundant
			if (job.conversation === persistedRef.current) {
				// ...and that write returned while this job was already
				// queued, so it left the label to this step ("a newer save
				// is queued"): settle it here, or it reads "Saving..."
				// until the next message
				if (!pendingSaveRef.current) {
					setSaveState(CHAT_SAVE_STATE.SUCCESS);
					onSavedRef.current?.();
				}
				return;
			}
			savesInFlightRef.current += 1;
			setSaveState(CHAT_SAVE_STATE.SAVING);
			try {
				await updateIdeaApi(job.ideaId, job.conversation);
				persistedRef.current = job.conversation;
				// a newer save is queued: leave the label to it
				if (pendingSaveRef.current) return;
				setSaveState(CHAT_SAVE_STATE.SUCCESS);
				onSavedRef.current?.();
			} catch (e) {
				// keep the failed job recoverable (a newer queued save
				// supersedes it; ??= leaves that untouched)
				pendingSaveRef.current ??= job;
				if (pendingSaveRef.current !== job) return;
				setSaveState(CHAT_SAVE_STATE.FAILED);
				onErrorRef.current(
					describeError(e).message || `Autosave failed: ${normalizeApiError(e)}`
				);
			} finally {
				savesInFlightRef.current -= 1;
			}
		});
	}, []);

	/** Save the final result, ordered after any autosave already in flight
	 * (a late autosave would otherwise land after it). Rejects on failure.
	 * Until it lands the result counts as unsaved (hasUnsavedChanges /
	 * whenIdle): after a failure the only copy is in memory. */
	const saveResult = useCallback(
		(
			id: string,
			finalConversation: ChatMessage[],
			resultText: string,
			structuredResult: unknown
		): Promise<void> => {
			if (debounceRef.current !== null) {
				window.clearTimeout(debounceRef.current);
				debounceRef.current = null;
			}
			// the final write carries the full conversation
			pendingSaveRef.current = null;
			resultUnsavedRef.current = true;
			const write = saveQueueRef.current.then(async () => {
				await updateIdeaApi(id, finalConversation, {
					result: resultText,
					structuredResult,
					// what this session last stored (or loaded): if the
					// draft went on elsewhere while the summary was
					// written, this older conversation must not replace it
					...(persistedRef.current && { expectedTranscript: persistedRef.current })
				});
				persistedRef.current = finalConversation;
				resultUnsavedRef.current = false;
				setSaveState(CHAT_SAVE_STATE.SUCCESS);
				onSavedRef.current?.();
			});
			saveQueueRef.current = write.catch((e: unknown) => {
				// the database holds a newer conversation: a plain
				// autosave of this one would replace it after all
				if (isTranscriptChangedError(e)) return;
				// the transcript rode along with the failed write: put it
				// back in the retry slot (unless a newer save is queued),
				// so a flush or a retry still stores it without the result
				if (finalConversation !== persistedRef.current) {
					pendingSaveRef.current ??= { ideaId: id, conversation: finalConversation };
				}
			});
			return write;
		},
		[]
	);

	useEffect(() => {
		conversationLengthRef.current = conversation.length;
	}, [conversation.length]);
	useEffect(() => {
		latestConversationRef.current = conversation;
	}, [conversation]);

	// A daily-intent idea must carry its log link, so its creation waits
	// until today's status is known: undefined means the read is still in
	// flight (null means "no log today", which is allowed to proceed).
	const dailyLogPending = chatType === CHAT_TYPE.DAILY_INTENT && dailyLogId === undefined;
	const hasMeaningfulAnswer = conversation.some((message) => {
		const content = message.content.trim();
		return message.role === "user" && content !== "" && content !== ASK_A_DIFFERENT_QUESTION;
	});
	const readyToCreateIdea = !ideaId && !dailyLogPending && hasMeaningfulAnswer;

	// create-once effect: the guard prevents a second create while one is
	// in flight (StrictMode double-invoke, conversation updates). The
	// conversation is a dependency so a failed create retries on the next
	// message instead of never saving the session.
	useEffect(() => {
		if (readyToCreateIdea && !creatingIdeaRef.current) {
			creatingIdeaRef.current = true;
			const createdWith = conversation;
			setSaveState(CHAT_SAVE_STATE.SAVING);
			// ?topic (guide entry): validated like chat.ts's own read of the
			// same param - digits only
			const topicParam = getQueryParam(QUERY_PARAMS.topic);
			const topicIndex =
				topicParam !== null && /^\d+$/.test(topicParam) ? Number(topicParam) : null;
			const createdWithLogId = dailyLogId;
			const create = createIdeaApi(
				result,
				createdWith,
				chatType,
				parentIdParam,
				dailyLogId,
				{},
				topicIndex
			)
				.then((createdIdeaId) => {
					creatingIdeaRef.current = false;
					createdIdeaIdRef.current = createdIdeaId;
					// the create stored createdWith; anything that arrived
					// while it was in flight must reach the database now,
					// through the serialized queue. This handoff must not
					// depend on a later render, which never comes if the
					// hook unmounted before the create resolved.
					const newest = latestConversationRef.current;
					if (newest !== createdWith) {
						pendingSaveRef.current = {
							ideaId: createdIdeaId,
							conversation: newest
						};
						flushAutosave();
					} else {
						// the create already stored this conversation
						persistedRef.current = createdWith;
					}
					// today's log was submitted while the create was in
					// flight: the row was written without its link
					const logIdNow = dailyLogIdRef.current;
					if (typeof logIdNow === "string" && logIdNow !== createdWithLogId) {
						linkIdeaLogApi(createdIdeaId, logIdNow).catch((err) => {
							console.error("failed to link the daily log to this session", err);
							onLogLinkFailedRef.current?.(createdIdeaId, logIdNow);
						});
					}
					// obsolete after teardown: the document may belong to a
					// new session, so no history/URL updates from here on
					if (!aliveRef.current) return;
					if (newest === createdWith) {
						setSaveState(CHAT_SAVE_STATE.SUCCESS);
						onSavedRef.current?.();
					}
					setIdeaId(createdIdeaId);
					const url = new URL(window.location.href);
					const params = new URLSearchParams(url.search);
					params.set(QUERY_PARAMS.id, createdIdeaId);
					// replace, not push: a pushed entry makes Back land on /chat
					// with no id - a brand-new session, not the list the user
					// came from. The entry's state is kept: the client
					// router stores its index and scroll position there
					// and ignores Back/Forward to an entry without one.
					history.replaceState(history.state, "", "?" + params.toString());
				})
				.catch((err) => {
					creatingIdeaRef.current = false;
					// the ref keeps the callback out of the deps: this effect
					// must not re-run (and re-create) on every parent render
					if (aliveRef.current) setSaveState(CHAT_SAVE_STATE.FAILED);
					onErrorRef.current(
						`Could not save this session: ${describeError(err).message || normalizeApiError(err)}`
					);
					// readyToCreateIdea stays true; the next conversation
					// update re-runs this effect and retries creation
				});
			createPromiseRef.current = create;
		}
		// `result` is intentionally not a dependency: it cannot become
		// non-empty before the idea exists (the summary is only generated
		// after creation), and re-running on it would create twice
		// eslint-disable-next-line react-hooks/exhaustive-deps
	}, [readyToCreateIdea, dailyLogId, conversation, createAttempt]);

	// Autosave: debounced; the write itself is serialized by flushAutosave
	useEffect(() => {
		if (!ideaId) {
			return;
		}
		if (conversation === persistedRef.current) {
			return;
		}
		// Below the creation minimum with nothing persisted in this session
		// yet: a draft that has not loaded (its stored transcript must not
		// be overwritten by the greeting-only view). Once anything is
		// persisted in this session - a loaded draft, a created idea, an
		// undone answer - shorter conversations persist normally.
		if (conversation.length < minLength && persistedRef.current === null) {
			return;
		}
		pendingSaveRef.current = { ideaId, conversation };
		if (debounceRef.current !== null) {
			window.clearTimeout(debounceRef.current);
		}
		// An exchange that settled on an assistant reply is complete:
		// save it at once instead of behind the debounce, so navigating
		// away right after reading the answer cannot drop it.
		if (conversation[conversation.length - 1]?.role === "assistant") {
			flushAutosave();
		} else {
			debounceRef.current = window.setTimeout(flushAutosave, 400);
		}
	}, [conversation, ideaId, minLength, flushAutosave]);

	// Never drop the last change: flush the pending save when the chat
	// unmounts or the page goes away. Same-app navigations are held and
	// flushed by the router interceptor (see ChatSection); pagehide
	// still covers window close, reload and any navigation the router
	// does not route through that interceptor.
	useEffect(() => {
		window.addEventListener("pagehide", flushAutosave);
		return () => {
			window.removeEventListener("pagehide", flushAutosave);
			flushAutosave();
		};
	}, [flushAutosave]);

	/** True while a save is queued, debounced or in flight - or the
	 * final result is not stored (saving, or its save failed): navigating
	 * away now would drop it (the pagehide flush is fire-and-forget). */
	const hasUnsavedChanges = useCallback(
		() =>
			creatingIdeaRef.current ||
			(!ideaId && hasMeaningfulAnswer) ||
			pendingSaveRef.current !== null ||
			debounceRef.current !== null ||
			savesInFlightRef.current > 0 ||
			resultUnsavedRef.current,
		[ideaId, hasMeaningfulAnswer]
	);

	/** Re-send the transcript after a failed autosave. The latest
	 * conversation wins: whatever failed, the retry persists the newest
	 * state rather than the stale failed snapshot. */
	const retryAutosave = useCallback(() => {
		if (!ideaId) {
			setCreateAttempt((attempt) => attempt + 1);
			return;
		}
		pendingSaveRef.current = {
			ideaId,
			conversation: latestConversationRef.current
		};
		flushAutosave();
	}, [ideaId, flushAutosave]);

	/** Flush anything queued and resolve once every save has landed. */
	const whenIdle = useCallback(async (): Promise<void> => {
		await createPromiseRef.current;
		flushAutosave();
		await saveQueueRef.current;
		if (
			(!ideaId && hasMeaningfulAnswer && !createdIdeaIdRef.current) ||
			pendingSaveRef.current ||
			resultUnsavedRef.current
		) {
			throw new Error("Changes have not been saved");
		}
	}, [flushAutosave, ideaId, hasMeaningfulAnswer]);

	/** Ask for the idea to be created now (the wrap-up path). The create
	 * itself only runs once there is a meaningful answer; repeated calls
	 * retry a failed create. */
	const requestCreate = useCallback(() => {
		setCreateAttempt((attempt) => attempt + 1);
	}, []);

	// one identity while the contents are unchanged: the parent's
	// effects and callbacks depend on this object, and a fresh literal
	// per render would re-register their listeners on every streamed
	// token (setters, refs and the module-level api functions are stable
	// and left out of the key)
	return useMemo(
		() => ({
			ideaId,
			setIdeaId,
			saveState,
			setSaveState,
			readyToCreateIdea,
			/** a user answer other than "Ask me a different question" exists:
			 * nothing is saved (and no session can be finished) without one */
			hasMeaningfulAnswer,
			requestCreate,
			retryAutosave,
			hasUnsavedChanges,
			whenIdle,
			conversationLengthRef,
			markPersisted,
			saveResult,
			getIdeaApi,
			updateIdeaApi,
			onFatalError,
			onParentIdea,
			fetchedParentRef,
			createdIdeaIdRef
		}),
		[
			ideaId,
			saveState,
			readyToCreateIdea,
			hasMeaningfulAnswer,
			requestCreate,
			retryAutosave,
			hasUnsavedChanges,
			whenIdle,
			markPersisted,
			saveResult,
			onFatalError,
			onParentIdea
		]
	);
}

/** Draft + parent idea loading, split from the autosave (different deps). */
export type DraftStatus = "idle" | "loading" | "ready" | "failed";

export function useDraftLoader(
	ideaId: string | undefined,
	parentIdParam: string | null,
	hooks: {
		conversationLengthRef: React.RefObject<number>;
		fetchedParentRef: React.RefObject<string | null>;
		/** the idea created by this session (never re-fetched) */
		createdIdeaIdRef: React.RefObject<string | null>;
		setIdeaId: (id: string | undefined) => void;
		setCurrConversation: (next: ChatMessage[]) => void;
		/** tell the autosave the loaded transcript is already stored */
		markPersisted: (saved: ChatMessage[]) => void;
		/** a saved transcript was adopted; lastRole decides the next step */
		onDraftRestored: (lastRole: ChatMessage["role"] | undefined) => void;
		onParentIdea: (parentId: string) => void;
		onFatalError: (error: ChatFatalError) => void;
	}
): DraftStatus {
	const {
		conversationLengthRef,
		fetchedParentRef,
		createdIdeaIdRef,
		setCurrConversation,
		markPersisted,
		onDraftRestored,
		onParentIdea,
		onFatalError
	} = hooks;

	/** how the load of the CURRENT ideaId ended (state is only ever set
	 * asynchronously, from the fetch callbacks) */
	const [settled, setSettled] = useState<{ id: string; value: "ready" | "failed" } | null>(null);
	/** the conversation length when loading started: anything that grew
	 * past it was added locally and must never be clobbered by the saved
	 * transcript arriving late */
	const mountLengthRef = useRef<number | null>(null);

	useEffect(() => {
		if (mountLengthRef.current === null) {
			mountLengthRef.current = conversationLengthRef.current;
		}
		if (ideaId && ideaId === createdIdeaIdRef.current) {
			// just created from the conversation on screen: nothing to
			// load - settle the derived status without a fetch
			void Promise.resolve().then(() => setSettled({ id: ideaId, value: "ready" }));
			return;
		}
		if (ideaId) {
			getIdeaApi(ideaId)
				.then((res) => {
					if (res.summary) {
						// if result already present, change to idea result page
						window.location.href = `/idea?id=${res.id}`;
						return;
					}
					const savedConversation = [...(res.transcript ?? [])];
					// Only adopt the saved transcript while nothing was
					// added locally since mount (the mic and Send are
					// locked while the draft loads; this guard covers what
					// slips past that, e.g. an in-flight coach answer).
					// >= so an equally long saved transcript is adopted too
					// (marking it persisted avoids writing it straight
					// back); a shorter one only needs its persisted mark.
					if (
						conversationLengthRef.current === mountLengthRef.current &&
						savedConversation.length >= conversationLengthRef.current
					) {
						markPersisted(savedConversation);
						setCurrConversation(savedConversation);
						onDraftRestored(savedConversation.at(-1)?.role);
					} else {
						markPersisted(savedConversation);
					}
					setSettled({ id: ideaId, value: "ready" });

					const parentIdData = res.parentIdea?.id;
					if (parentIdData && fetchedParentRef.current !== parentIdData) {
						fetchedParentRef.current = parentIdData;
						onParentIdea(parentIdData);
					}
				})
				.catch((err) => {
					console.error("idea not found with ID", ideaId, err);
					setSettled({ id: ideaId, value: "failed" });
					onFatalError("draft-not-found");
				});
		} else if (parentIdParam && fetchedParentRef.current !== parentIdParam) {
			fetchedParentRef.current = parentIdParam;
			onParentIdea(parentIdParam);
		}
		// The loader runs only when the target id changes; the callback
		// props are state setters from the parent (stable identities), and
		// re-running on their identity would re-fetch the draft
		// eslint-disable-next-line react-hooks/exhaustive-deps
	}, [ideaId, parentIdParam]);

	// loading is derived (never set synchronously in the effect): a
	// defined id that has not settled yet is being fetched
	const status: DraftStatus =
		ideaId === undefined ? "idle" : settled?.id === ideaId ? settled.value : "loading";
	return status;
}
