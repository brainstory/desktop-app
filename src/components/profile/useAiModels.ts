/**
 * Data hook for the AI Models card: the catalog, settings, Apple STT
 * availability, free disk space, the download event listener, and the
 * action callbacks. Download *display* state (progress, failures) lives
 * in the shared $downloads store instead of local state, so it survives
 * navigation and is visible outside this page (the sidebar progress
 * pill, the chat setup notice). Engine status comes from the shared
 * $aiStatus store, so a status event re-renders the card without
 * refetching anything; each action reloads only what it changed.
 */

import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import { useStore } from "@nanostores/react";
import {
	activateModelApi,
	cancelDownloadApi,
	downloadModelApi,
	getAiSettingsApi,
	getAppleSttStatusApi,
	listModelsApi,
	pauseDownloadApi,
	saveAiSettingsApi,
	deleteModelApi,
	type AiSettingsResponse,
	type AppleSttStatus,
	type ModelsResponse
} from "@helpers/api/models";
import { getQueryParam, normalizeApiError, safeReturnTarget } from "@helpers/helpers";
import { useSnackbar } from "@ds/Snackbar";
import { useApiAction } from "@src/hooks/useApiAction";
import { $aiStatus } from "@components/global/aiStatusStore";
import {
	$downloads,
	clearDownloadFailure,
	formatDownloadError,
	seedDownloads,
	onDownloadEvent,
	markDownloadStarting,
	removeActiveDownload
} from "@components/global/downloadStore";
import { QUERY_PARAMS } from "@src/tauri/commands";

/**
 * The only settings fields a secret save can change: the response carries
 * presence + masked hint, never the raw secret, plus whether any stored
 * secret sits in the unencrypted database fallback (the backend
 * recomputes that after every save; the "not encrypted" warning reads
 * it). Merging just these keys refreshes the secret controls without
 * clobbering unrelated unsaved endpoint/model edits in the form.
 */
const SECRET_PRESENCE_KEYS = [
	"hfTokenSet",
	"hfTokenHint",
	"extLlmApiKeySet",
	"extLlmApiKeyHint",
	"extSttApiKeySet",
	"extSttApiKeyHint",
	"secretsPlaintext",
	"secretsUnreadable"
] as const;

/**
 * What activating a model changes in the settings: a language model
 * becomes the local model AND switches the mode to local; a speech model
 * becomes the configured speech model, and an explicit "Use" also makes
 * the local engine transcribe: it turns the external endpoint off and
 * takes over from Apple Speech.
 */
const SELECTION_KEYS = ["llmMode", "llmModel", "sttMode", "sttEngine", "sttModel"] as const;

/** Merge only `keys` of `fresh` into `base`. */
const mergeKeys = (
	base: AiSettingsResponse,
	fresh: AiSettingsResponse,
	keys: readonly (keyof AiSettingsResponse)[]
): AiSettingsResponse => ({
	...base,
	...(Object.fromEntries(keys.map((key) => [key, fresh[key]])) as Partial<AiSettingsResponse>)
});

/** Merge only the secret presence/hint fields of `fresh` into `base`. */
const mergeSecretPresence = (
	base: AiSettingsResponse,
	fresh: AiSettingsResponse
): AiSettingsResponse => mergeKeys(base, fresh, SECRET_PRESENCE_KEYS);

/**
 * Forget a model's parked download state after its files were deleted.
 * Deleting (or discarding a paused download) emits no download event,
 * and the listing only ever adds entries, so the paused marker and a
 * recorded failure would otherwise outlive the files they describe.
 */
function forgetParkedDownload(modelId: string): void {
	const state = $downloads.get();
	if (!(modelId in state.paused) && !(modelId in state.failures)) return;
	const paused = { ...state.paused };
	const failures = { ...state.failures };
	delete paused[modelId];
	delete failures[modelId];
	$downloads.set({ ...state, paused, failures });
}

export function useAiModels() {
	const { openSnackbar } = useSnackbar();
	const { run, isPending } = useApiAction();
	// the first-launch detour: where "back to your idea" goes once the
	// downloaded model is ready (null when no valid target was given)
	const backTarget = useMemo(() => safeReturnTarget(getQueryParam(QUERY_PARAMS.return)), []);
	const [downloadLanded, setDownloadLanded] = useState(false);
	const [backDismissed, setBackDismissed] = useState(false);
	const [models, setModels] = useState<ModelsResponse>({ llm: [], stt: [] });
	/** latest catalog for stable callbacks (see download) */
	const modelsRef = useRef(models);
	useEffect(() => {
		modelsRef.current = models;
	}, [models]);
	const [settings, setSettings] = useState<AiSettingsResponse | null>(null);
	/** the settings read failed: the card shows the error + a retry
	 * instead of spinning on "Loading..." forever */
	const [settingsError, setSettingsError] = useState<string | null>(null);
	/** the model catalog read failed (the list would render empty) */
	const [modelsError, setModelsError] = useState(false);
	/** last persisted snapshot of the endpoint fields, for dirty tracking */
	const [savedSettings, setSavedSettings] = useState<AiSettingsResponse | null>(null);
	/** latest confirmed snapshot for the save callbacks (see save) */
	const savedSettingsRef = useRef(savedSettings);
	useEffect(() => {
		savedSettingsRef.current = savedSettings;
	}, [savedSettings]);
	/** per settings key: the immediate saves in flight / the newest one
	 * confirmed */
	const saveSeqRef = useRef(0);
	const pendingSavesRef = useRef<Partial<Record<keyof AiSettingsResponse, number>>>({});
	const confirmedSaveRef = useRef<Partial<Record<keyof AiSettingsResponse, number>>>({});
	/** download events seen so far, and the count at each model's last
	 * one: a listing requested before a model's last event is older than
	 * that event and must not seed the model back (see refreshModels) */
	const eventCountRef = useRef(0);
	const lastEventRef = useRef<Record<string, number>>({});
	const runtime = useStore($aiStatus);
	const {
		active: activeDownloads,
		paused: pausedDownloadEntries,
		failures: downloadFailures
	} = useStore($downloads);
	const [appleStt, setAppleStt] = useState<AppleSttStatus | null>(null);
	/** long-running per-row action, so the buttons can say "Deleting…"
	 * instead of appearing dead while a load is waited out; tracked as
	 * keyed pending flags in the shared api-action hook */
	const pendingAction = useCallback(
		(modelId: string): "delete" | "activate" | undefined =>
			isPending(`${modelId}:delete`)
				? "delete"
				: isPending(`${modelId}:activate`)
					? "activate"
					: undefined,
		[isPending]
	);

	/** Catalog + downloaded/active flags (downloads, deletes, activation, mode). */
	const refreshModels = useCallback(() => {
		const requestedAt = eventCountRef.current;
		// the backend snapshots its progress map and then checks every
		// file before answering: a download that ended (or paused) in
		// between is still reported as running, and no later event would
		// ever remove the re-seeded entry
		const isStale = (modelId: string): boolean =>
			(lastEventRef.current[modelId] ?? 0) > requestedAt;
		listModelsApi()
			.then((data) => {
				setModels(data);
				setModelsError(false);
				// Rehydrate in-flight and paused downloads (e.g. after
				// navigating away and back). The listing is a snapshot; the
				// live event stream is fresher, so it only fills ids the
				// store does not track yet.
				const entries: Record<string, { pct: number; label: string }> = {};
				const pausedEntries: Record<string, { pct: number; label: string }> = {};
				for (const list of [data.llm, data.stt]) {
					for (const model of list) {
						if (isStale(model.id)) continue;
						if (model.downloading) {
							entries[model.id] = {
								pct: model.progress ?? -1,
								label: model.label
							};
						} else if (model.paused) {
							pausedEntries[model.id] = {
								pct: model.progress ?? -1,
								label: model.label
							};
						}
					}
				}
				seedDownloads(entries, pausedEntries);
			})
			.catch((e) => {
				console.error("list models failed", e);
				setModelsError(true);
			});
	}, []);

	/** Read the settings into the form. Also the retry path, so a failed
	 * initial read is recoverable without reloading the page. */
	const loadSettings = useCallback(() => {
		getAiSettingsApi()
			.then((data) => {
				setSettings(data);
				setSavedSettings(data);
				setSettingsError(null);
			})
			.catch((e) => {
				console.error("ai settings failed", e);
				setSettingsError(normalizeApiError(e));
			});
	}, []);

	const retrySettings = useCallback(() => {
		setSettingsError(null);
		loadSettings();
	}, [loadSettings]);

	/** Read the stored keys again after unlocking the keychain; only the
	 * secret controls follow, unsaved edits stay. */
	const retryKeychain = useCallback(() => {
		getAiSettingsApi(true)
			.then((fresh) => {
				setSettings((prev) => (prev ? mergeSecretPresence(prev, fresh) : prev));
				setSavedSettings((prev) => (prev ? mergeSecretPresence(prev, fresh) : prev));
				if (fresh.secretsUnreadable) {
					openSnackbar(false, "The system keychain still can't be read");
				}
			})
			.catch((e) => openSnackbar(false, normalizeApiError(e)));
	}, [openSnackbar]);

	/**
	 * Activation moved the selection in the backend (see SELECTION_KEYS):
	 * re-read just those keys into the form and the saved snapshot, so
	 * the external switch, the "right now" summary and the model hints
	 * follow without discarding unsaved endpoint edits.
	 */
	const syncSelection = useCallback(() => {
		getAiSettingsApi()
			.then((fresh) => {
				setSettings((prev) => (prev ? mergeKeys(prev, fresh, SELECTION_KEYS) : prev));
				setSavedSettings((prev) => (prev ? mergeKeys(prev, fresh, SELECTION_KEYS) : prev));
			})
			.catch((e) => console.error("failed to reload ai settings", e));
	}, []);

	useEffect(() => {
		loadSettings();
		refreshModels();
		// a system capability: it doesn't change while the page is open
		getAppleSttStatusApi()
			.then(setAppleStt)
			.catch((e) => console.error("apple stt status failed", e));

		// The shared feed owns display state (progress, failures,
		// cancels); this page adds its side effects on top. The feed is
		// refcounted and lives exactly as long as something needs it.
		// Side effects ride the store's ONE model-download listener (no
		// second registration next to it): the feed above owns display
		// state, this owns the catalog refreshes and toasts.
		const unsubscribeEvents = onDownloadEvent((event) => {
			if (event.modelId) {
				lastEventRef.current[event.modelId] = ++eventCountRef.current;
			}
			switch (event.kind) {
				case "done":
					setDownloadLanded(true);
					openSnackbar(true, "Model downloaded");
					refreshModels();
					break;
				case "paused":
					// the paused flag and stop point live in the listing; the
					// row's Resume button reads them from there
					refreshModels();
					break;
				case "activated":
					// the selection moved to the finished download: the
					// "Active" badge and the settings that name the
					// selection must follow
					refreshModels();
					syncSelection();
					break;
				case "error":
					openSnackbar(false, formatDownloadError(event.message));
					break;
				case "load-error":
					// the download itself succeeded; activating the model failed
					openSnackbar(
						false,
						`Model downloaded, but turning it on failed: ${event.message}`
					);
					refreshModels();
					break;
				// "progress" and "cancelled" change no catalog data: nothing
				// to refresh, and a cancel is deliberately not toasted.
			}
		});
		return () => {
			unsubscribeEvents();
		};
		// eslint-disable-next-line react-hooks/exhaustive-deps
	}, []);

	// the per-row actions keep stable identities for the memoised ModelRow
	const download = useCallback(
		(modelId: string): void => {
			// a retry supersedes the recorded failure
			clearDownloadFailure(modelId);
			// instant feedback: the seed shows "downloading…" before the
			// first backend progress event lands. The label is read
			// through the ref so the callback keeps a stable identity.
			const label =
				modelsRef.current.llm.concat(modelsRef.current.stt).find((m) => m.id === modelId)
					?.label ?? modelId;
			markDownloadStarting(modelId, label);
			downloadModelApi(modelId).invokePromise.catch((e) => {
				// starting a download that's already running is harmless - the
				// progress bar is already driven by backend events
				if (!String(e).includes("already downloading")) {
					removeActiveDownload(modelId);
					openSnackbar(false, normalizeApiError(e));
				}
				refreshModels();
			});
		},
		[openSnackbar, refreshModels]
	);

	/**
	 * Immediate single-action save (toggles, engine chips, language).
	 * Sends ONLY the changed keys: the backend validates every key it
	 * receives, so spreading the whole form persisted half-typed endpoint
	 * fields and let one stale stored value fail every save.
	 *
	 * Saves can overlap (two quick picks in a select). A key stays
	 * optimistic while any save for it is in flight, then settles on its
	 * last CONFIRMED value - never on an optimistic one that was not
	 * stored - in whatever order the answers came; a late answer to an
	 * older save never overrides a newer confirmed one.
	 */
	const save = (updates: Partial<AiSettingsResponse>): void => {
		if (!settings) return;
		const keys = Object.keys(updates) as (keyof AiSettingsResponse)[];
		const seq = ++saveSeqRef.current;
		for (const key of keys) {
			pendingSavesRef.current[key] = (pendingSavesRef.current[key] ?? 0) + 1;
		}
		const pick = (source: Partial<AiSettingsResponse>, wanted: (keyof AiSettingsResponse)[]) =>
			Object.fromEntries(
				wanted.map((key) => [key, source[key]])
			) as Partial<AiSettingsResponse>;
		setSettings((prev) => (prev ? { ...prev, ...updates } : prev));
		saveAiSettingsApi(updates)
			.then(() => {
				const newest = keys.filter((key) => seq > (confirmedSaveRef.current[key] ?? 0));
				for (const key of newest) confirmedSaveRef.current[key] = seq;
				const confirmed = pick(updates, newest);
				// at once, not with the next render: settling reads it below
				if (savedSettingsRef.current) {
					savedSettingsRef.current = { ...savedSettingsRef.current, ...confirmed };
				}
				setSavedSettings((prev) => (prev ? { ...prev, ...confirmed } : prev));
				// mode/engine changes move the active flags
				refreshModels();
			})
			.catch((e) => openSnackbar(false, normalizeApiError(e)))
			.finally(() => {
				const settled = keys.filter((key) => {
					const left = (pendingSavesRef.current[key] ?? 1) - 1;
					pendingSavesRef.current[key] = left;
					return left === 0;
				});
				const stored = savedSettingsRef.current;
				if (stored && settled.length > 0) {
					const values = pick(stored, settled);
					setSettings((prev) => (prev ? { ...prev, ...values } : prev));
				}
			});
	};

	// Secrets: value "" is the backend's clear signal; anything else sets.
	// The stored value is never round-tripped through the UI: it lives only
	// in the transient input/submission, and the response carries presence
	// + masked hint. Resolves true only once the backend confirmed the
	// save, so the control can clear the typed input on success and keep
	// it for a retry on failure.
	const saveSecret = (key: string, value: string): Promise<boolean> => {
		if (!settings) return Promise.resolve(false);
		// Send ONLY the secret: the Rust command applies present keys, and
		// the spread form would persist whatever is sitting half-typed in
		// the endpoint inputs right now.
		return (
			saveAiSettingsApi({ [key]: value })
				.then(() => {
					openSnackbar(true, value === "" ? "Removed" : "Saved");
					// Confirmed. Re-read the settings and merge ONLY the
					// presence/hint fields into both the saved snapshot and the
					// displayed form, so the controls show the stored state
					// without discarding unsaved endpoint/model edits.
					return getAiSettingsApi()
						.then((fresh) => {
							setSavedSettings((prev) =>
								prev ? mergeSecretPresence(prev, fresh) : fresh
							);
							setSettings((prev) => (prev ? mergeSecretPresence(prev, fresh) : prev));
						})
						.catch((e) => {
							// The secret IS stored; only the confirmation read
							// failed. Don't fake the presence it implies - just
							// surface the refresh failure.
							console.error("failed to reload ai settings", e);
							openSnackbar(
								false,
								`${value === "" ? "Removed" : "Saved"}, but re-reading the settings failed: ${normalizeApiError(e)}`
							);
						});
				})
				// the refresh outcome above never rejects; true = confirmed save
				.then(() => true)
				.catch((e) => {
					openSnackbar(false, normalizeApiError(e));
					return false;
				})
		);
	};

	/** Mirror endpoint row sends ONLY its field (like the secret rows). */
	const saveEndpoint = (value: string): void => {
		if (!settings) return;
		saveAiSettingsApi({ hfEndpoint: value })
			.then(() => {
				openSnackbar(true, value.trim() ? "Mirror saved" : "Mirror cleared");
				// Confirmed. The field's Save is gated on the stored value,
				// so both the form and the saved snapshot must follow it -
				// as the backend stored it when the re-read works, as it
				// was sent otherwise.
				const adopt = (hfEndpoint: string) => {
					setSettings((prev) => (prev ? { ...prev, hfEndpoint } : prev));
					setSavedSettings((prev) => (prev ? { ...prev, hfEndpoint } : prev));
				};
				return getAiSettingsApi()
					.then((fresh) => adopt(fresh.hfEndpoint))
					.catch((e) => {
						console.error("failed to reload ai settings", e);
						adopt(value.trim());
					});
			})
			.catch((e) => openSnackbar(false, normalizeApiError(e)));
	};

	const deleteModel = useCallback(
		(modelId: string): void => {
			void run(
				deleteModelApi(modelId).then(() => {
					// no download event follows a delete: drop the paused
					// marker / recorded failure of the files just removed
					lastEventRef.current[modelId] = ++eventCountRef.current;
					forgetParkedDownload(modelId);
					refreshModels();
				}),
				{ key: `${modelId}:delete` }
			);
		},
		[run, refreshModels]
	);

	const cancelDownload = useCallback(
		(modelId: string): void => {
			void run(cancelDownloadApi(modelId));
		},
		[run]
	);

	const pauseDownload = useCallback(
		(modelId: string): void => {
			void run(pauseDownloadApi(modelId));
		},
		[run]
	);

	const activateModel = useCallback(
		(modelId: string): void => {
			const label =
				modelsRef.current.llm.concat(modelsRef.current.stt).find((m) => m.id === modelId)
					?.label ?? modelId;
			void run(
				activateModelApi(modelId).then(() => {
					// a failure recorded when turning this model on failed
					// earlier is settled by this success
					clearDownloadFailure(modelId);
					refreshModels();
					syncSelection();
				}),
				{ key: `${modelId}:activate`, success: `${label} selected` }
			);
		},
		[run, refreshModels, syncSelection]
	);

	// Row-shaped projection of the store (ModelRow reads plain numbers)
	const downloadProgress: Record<string, number> = {};
	const downloadRates: Record<string, { bytesPerSec: number; etaSecs: number | null }> = {};
	for (const [modelId, entry] of Object.entries(activeDownloads)) {
		downloadProgress[modelId] = entry.pct;
		if (entry.bytesPerSec !== undefined) {
			downloadRates[modelId] = {
				bytesPerSec: entry.bytesPerSec,
				etaSecs: entry.etaSecs ?? null
			};
		}
	}
	const pausedDownloads: Record<string, number> = {};
	for (const [modelId, entry] of Object.entries(pausedDownloadEntries)) {
		pausedDownloads[modelId] = entry.pct;
	}

	return {
		// the ready banner: only after a download finished here AND the
		// runtime reports the LLM ready (activation can still fail)
		backHref:
			downloadLanded && !backDismissed && runtime.llm.state === "ready" ? backTarget : null,
		dismissBack: () => setBackDismissed(true),
		// state
		models,
		settings,
		setSettings,
		savedSettings,
		setSavedSettings,
		runtime,
		downloadProgress,
		downloadRates,
		pausedDownloads,
		downloadFailures,
		rowPending: pendingAction,
		appleStt,
		settingsError,
		modelsError,
		// actions
		refreshModels,
		retrySettings,
		retryKeychain,
		download,
		save,
		saveSecret,
		saveEndpoint,
		deleteModel,
		cancelDownload,
		pauseDownload,
		activateModel
	};
}
