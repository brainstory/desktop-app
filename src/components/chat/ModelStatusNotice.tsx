import { useStore } from "@nanostores/react";
import type { LlmAvailability } from "@components/global/aiStatusStore";
import { $downloads } from "@components/global/downloadStore";

import { aiSettingsHref, safeHref } from "@helpers/helpers";
import { invokeCommand } from "@src/tauri/invoke";
import { describeError } from "@helpers/describeError";
import { activateModelApi } from "@helpers/api/models";

/** One-line chat notice for a language model that can't answer (yet). */
export function ModelStatusNotice({
	availability,
	error,
	modelId,
	progress
}: {
	availability: LlmAvailability;
	/** the backend's load error, for the "error" state */
	error?: string;
	/** the model the status is about: what "load it" loads */
	modelId?: string;
	/** the load progress 0..1, while loading */
	progress?: number;
}) {
	// live download progress: "no model" is not the whole story while a
	// model is on its way in
	const downloads = Object.values(useStore($downloads).active);
	const boxStyle = "mx-4 mt-2 text-sm rounded-lg px-4 py-2";
	// built from window.location: same guard as Button's href
	const settingsHref = safeHref(aiSettingsHref()) ?? "/profile?tab=aiModels";
	if (availability === "loading") {
		const pct =
			typeof progress === "number" && progress >= 0
				? ` ${Math.min(100, Math.floor(progress * 100))}%`
				: "";
		return (
			<p role="status" className={`${boxStyle} text-stone-500 bg-stone-100`}>
				Loading the AI model{pct}&hellip; you can type already, sending unlocks when it is
				ready.{" "}
				<button
					type="button"
					className="underline"
					onClick={() => {
						invokeCommand("cancelModelLoad").catch((err) =>
							console.error("failed to cancel the model load", err)
						);
					}}
				>
					Cancel
				</button>
			</p>
		);
	}
	if (availability === "missing") {
		if (downloads.length > 0) {
			const first = downloads[0]!;
			const what = downloads.length === 1 ? first.label : `${downloads.length} models`;
			const pct = first.pct < 0 ? null : Math.min(100, Math.floor(first.pct));
			return (
				<p role="status" className={`${boxStyle} text-stone-600 bg-stone-100`}>
					Downloading {what}
					{pct === null ? "…" : ` · ${pct}%`} — chatting unlocks as soon as it&rsquo;s
					ready.{" "}
					<a className="underline font-semibold" href={settingsHref}>
						AI Models
					</a>
				</p>
			);
		}
		return (
			<p role="status" className={`${boxStyle} text-amber-900 bg-amber-50`}>
				No AI model is downloaded yet.{" "}
				<a className="underline font-semibold" href={settingsHref}>
					Download a model in Settings
				</a>{" "}
				to start chatting.
			</p>
		);
	}
	if (availability === "error") {
		const described = error ? describeError(error) : null;
		const friendly =
			described && described.kind !== "unknown"
				? `${described.message} ${described.action ?? ""}`.trim()
				: null;
		const load = (label: string) =>
			modelId !== undefined && (
				<button
					type="button"
					className="underline font-semibold"
					onClick={() => {
						// how it goes arrives as status events, which
						// replace this notice
						activateModelApi(modelId).catch((err) =>
							console.error("failed to load the model", err)
						);
					}}
				>
					{label}
				</button>
			);
		if (described?.kind === "load-cancelled") {
			return (
				<p role="status" className={`${boxStyle} text-stone-600 bg-stone-100`}>
					{described.message} {load("Load it now")}{" "}
					<a className="underline" href={settingsHref}>
						AI Models
					</a>
				</p>
			);
		}
		return (
			<p role="status" className={`${boxStyle} text-amber-900 bg-amber-50`}>
				The AI model failed to load{friendly ? `: ${friendly}` : error ? `: ${error}` : "."}{" "}
				{load("Try again")}{" "}
				<a className="underline font-semibold" href={settingsHref}>
					Check Settings &gt; AI Models
				</a>
			</p>
		);
	}
	// unknown (not reported yet) or ready: nothing to say
	return null;
}
