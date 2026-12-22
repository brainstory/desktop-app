import { useEffect, useState } from "react";
import { useStore } from "@nanostores/react";
import { listModelsApi } from "@helpers/api/models";
import { aiSettingsHref } from "@helpers/helpers";
import Button from "@ds/Button";
import { $aiStatus, initAiStatus, llmAvailability } from "@components/global/aiStatusStore";
import { $downloads } from "@components/global/downloadStore";

/** Catalog lookup state: not fetched yet, or whether any local LLM is
 * downloaded plus the smallest model's size in GB (null when unknown). */
type Catalog =
	| { loaded: false }
	| {
			loaded: true;
			hasLocalModel: boolean;
			smallestGb: string | null;
			/** ids of the catalog's language models (not speech models) */
			llmIds: string[];
	  };

/**
 * Shown until the app has an AI brain: either a downloaded local model or a
 * configured external endpoint. First-run users otherwise only discover this
 * when a session fails.
 *
 * Derived from the shared $aiStatus store: the backend reports the LLM
 * engine as "missing" when external mode is off and the selected model is
 * not downloaded. Any other (or not yet known) state hides the card. The
 * model catalog is read only while "missing", for the size hint and to
 * keep the card to first-run users (no LLM downloaded at all).
 */
export default function AiSetupNeeded() {
	const aiStatus = useStore($aiStatus);
	const activeDownloads = useStore($downloads).active;
	// llmAvailability, not the raw state: the store's placeholder (before
	// the backend has answered) also says "missing" and must read as
	// unknown, which hides the card
	const isMissing = llmAvailability(aiStatus) === "missing";
	const [catalog, setCatalog] = useState<Catalog>({ loaded: false });

	// Make sure the store is seeded on pages without the chat AppWrapper
	// (the dashboard). Idempotent: only the first call does anything.
	useEffect(() => {
		void initAiStatus();
	}, []);

	useEffect(() => {
		if (!isMissing) return;
		let isCurrent = true;
		listModelsApi()
			.then((models) => {
				const smallestModel = models.llm.reduce<(typeof models.llm)[number] | null>(
					(min, m) => (min === null || m.sizeBytes < min.sizeBytes ? m : min),
					null
				);
				if (!isCurrent) return;
				setCatalog({
					loaded: true,
					hasLocalModel: models.llm.some((m) => m.downloaded),
					llmIds: models.llm.map((m) => m.id),
					smallestGb: smallestModel
						? (smallestModel.sizeBytes / 1024 ** 3).toFixed(1)
						: null
				});
			})
			.catch(() => {
				if (isCurrent) {
					setCatalog({
						loaded: true,
						hasLocalModel: false,
						smallestGb: null,
						llmIds: []
					});
				}
			});
		return () => {
			isCurrent = false;
		};
	}, [isMissing]);

	if (!isMissing || !catalog.loaded || catalog.hasLocalModel) {
		return null;
	}
	const { smallestGb, llmIds } = catalog;
	// Only a language model download unlocks chatting: the store also
	// holds speech model downloads, which must not turn this card into
	// "chatting unlocks as soon as it's ready".
	const inFlightId = llmIds.find((id) => activeDownloads[id] !== undefined);
	const inFlight = inFlightId === undefined ? undefined : activeDownloads[inFlightId];
	const pct = inFlight && inFlight.pct >= 0 ? Math.min(100, Math.floor(inFlight.pct)) : null;

	return (
		<div className="mb-6 border-2 border-pink-200 bg-pink-50 rounded-lg p-6 text-center">
			<p className="font-semibold text-lg text-stone-900 mb-1">
				{inFlight
					? `Downloading ${inFlight.label}${pct === null ? "…" : ` · ${pct}%`}`
					: "Welcome! One quick step before your first Brainstory"}
			</p>
			<p className="text-sm text-stone-600 mb-4 max-w-xl mx-auto">
				{inFlight ? (
					<>
						A one-time download — it keeps running while you explore, and chatting
						unlocks as soon as it&rsquo;s ready.
					</>
				) : (
					<>
						Everything runs on your machine, so Brainstory needs an AI brain to
						brainstorm with: download a local model
						{smallestGb ? ` (~${smallestGb} GB, once)` : ""}, or point it at an external
						AI server if you have one. You can change this any time.
					</>
				)}
			</p>
			<Button variant="pink" href={aiSettingsHref()}>
				{inFlight ? "View download" : "Set up AI Models"}
			</Button>
		</div>
	);
}
