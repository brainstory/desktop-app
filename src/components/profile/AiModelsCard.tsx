import { Card } from "./ProfileCards";
import { useAiModels } from "./useAiModels";
import type { ModelListContext } from "./ai-models/ModelRow";
import { localeLabel } from "./ai-models/format";
import { LlmSection } from "./ai-models/LlmSection";
import { SttEngineSection } from "./ai-models/SttEngineSection";
import { ModelDownloadsSection } from "./ai-models/ModelDownloadsSection";

import Button from "@ds/Button";
import { describeError } from "@helpers/describeError";
import ErrorSection from "@components/error/ErrorSection";

export function AiModelsCard() {
	const {
		models,
		settings: maybeSettings,
		savedSettings,
		runtime,
		downloadProgress,
		downloadRates,
		pausedDownloads,
		downloadFailures,
		rowPending,
		appleStt,
		settingsError,
		modelsError,
		refreshModels,
		retrySettings,
		retryKeychain,
		download,
		save,
		saveSecret,
		saveEndpoint,
		setSavedSettings,
		setSettings,
		deleteModel,
		cancelDownload,
		pauseDownload,
		activateModel,
		backHref,
		dismissBack
	} = useAiModels();

	if (!maybeSettings) {
		return (
			<Card title="AI Models">
				{settingsError !== null ? (
					// a failed read shows the error + a retry instead of a
					// card that spins on "Loading..." forever
					<ErrorSection
						title="Couldn't load your AI settings"
						paragraphs={[settingsError]}
						action={
							<Button variant="pink" onClick={retrySettings}>
								Try again
							</Button>
						}
						hideDashboardLink
					/>
				) : (
					<p className="text-sm text-stone-500">Loading...</p>
				)}
			</Card>
		);
	}
	const settings = maybeSettings;

	// the first-launch detour's way back: a download finished and the
	// model is live again
	const backBanner = backHref && (
		<div className="mb-4 border-2 border-green-200 bg-green-50 rounded-lg p-4 text-center">
			<p className="font-semibold text-stone-900 mb-2">
				Model ready &mdash; back to your idea
			</p>
			<div className="flex justify-center gap-2">
				<Button variant="pink" href={backHref}>
					Continue where you left off
				</Button>
				<Button variant="transparent" onClick={dismissBack}>
					Stay in Settings
				</Button>
			</div>
		</div>
	);

	const modelList: ModelListContext = {
		downloadProgress,
		pausedDownloads,
		downloadRates,
		failures: downloadFailures,
		pending: rowPending,
		actions: {
			onDownload: download,
			onCancel: cancelDownload,
			onPause: pauseDownload,
			onDelete: deleteModel,
			onActivate: activateModel
		}
	};

	const llmStatus = runtime.llm;
	const sttStatus = runtime.stt;
	// recommendation straight from the catalog, so copy never drifts
	const smallestLlm = models.llm.reduce<(typeof models)["llm"][number] | null>(
		(smallest, m) => (!smallest || m.sizeBytes < smallest.sizeBytes ? m : smallest),
		null
	);
	// The engine states are placeholders ("missing") until the backend
	// reported in: nothing may be read as missing before that.
	const statusPending = runtime.loaded === false;
	// "What's being used right now" and the setup banners describe what
	// is STORED: `settings` is the live form and changes with every
	// keystroke in the endpoint fields, long before anything is saved.
	const stored = savedSettings ?? settings;
	const needsLlm =
		!statusPending &&
		llmStatus.state === "missing" &&
		stored.llmMode !== "external" &&
		!stored.extLlmBaseUrl;
	// mirrors the backend's effective_stt_engine resolution
	const appleActive =
		settings.sttEngine === "apple" || (settings.sttEngine === "auto" && !!appleStt?.available);
	// mirrors the backend's uses_external_stt: switched on AND a URL saved
	const usingExternalStt = stored.sttMode === "external" && !!stored.extSttBaseUrl;
	const needsStt =
		!statusPending && sttStatus.state === "missing" && !usingExternalStt && !appleActive;

	/** A local model's line: the listing's `active` flag only means
	 * "selected", so whether it actually runs comes from the engine. */
	const localLabel = (list: typeof models.llm, status: typeof llmStatus): string => {
		const active = list.find((m) => m.active);
		if (!active) return "Local model (none selected)";
		if (!active.downloaded) return `Local ${active.label} (not downloaded yet)`;
		if (statusPending) return `Local ${active.label} (checking…)`;
		// a load the user stopped is reported as an error, but nothing is
		// broken (the section's badge says "Not loaded" as well)
		const cancelled = !!status.error && describeError(status.error).kind === "load-cancelled";
		const suffix =
			status.state === "ready"
				? "ready"
				: status.state === "loading"
					? "loading…"
					: status.state === "error" && !cancelled
						? "failed to load"
						: "not loaded";
		return `Local ${active.label} (${suffix})`;
	};

	const usingExternalLlm = stored.llmMode === "external";
	const activeLlmLabel = usingExternalLlm
		? `External endpoint ${stored.extLlmBaseUrl} (${stored.extLlmModel || "default model"})`
		: localLabel(models.llm, llmStatus);
	const activeSttLabel = usingExternalStt
		? `External endpoint ${stored.extSttBaseUrl}`
		: appleActive
			? `Apple Speech on-device (${localeLabel(settings.sttLanguage || "en-US")})`
			: localLabel(models.stt, sttStatus);

	return (
		<Card
			title="AI Models"
			subtitle="Everything runs locally on this machine. You can also offload to an external OpenAI-compatible endpoint."
			columns={3}
		>
			{backBanner}
			<div className="mb-4 bg-stone-100 border border-stone-200 rounded-lg p-4 text-sm">
				<p className="font-semibold mb-1">What&rsquo;s being used right now</p>
				<p>
					<span className="font-medium">Brainstorming:</span> {activeLlmLabel}
				</p>
				<p>
					<span className="font-medium">Speech-to-text:</span> {activeSttLabel}
				</p>
			</div>
			{settings.secretsUnreadable && (
				<div className="mb-4 flex items-center justify-between gap-4 border border-amber-300 bg-amber-50 text-amber-900 rounded-lg p-4 text-sm">
					<div>
						<p className="font-semibold mb-1">Stored keys can&rsquo;t be read</p>
						<p>
							The system keychain is locked or refused access, so a saved key may show
							as not set below and is not being used. Unlock the keychain and try
							again.
						</p>
					</div>
					<Button variant="bordered" onClick={retryKeychain}>
						Try again
					</Button>
				</div>
			)}
			{settings.secretsPlaintext && (
				<div className="mb-4 border border-amber-300 bg-amber-50 text-amber-900 rounded-lg p-4 text-sm">
					<p className="font-semibold mb-1">Stored keys are not encrypted</p>
					<p>
						No system keychain is in use here, so saved API keys live in the local
						database instead. Anything that can read this computer&rsquo;s files can
						read them.
					</p>
				</div>
			)}
			{needsLlm && (
				<div className="mb-4 border border-amber-300 bg-amber-50 text-amber-900 rounded-lg p-4 text-sm">
					<p className="font-semibold mb-1">No language model is set up yet</p>
					<p>
						Brainstorming needs an AI brain: download one of the models below
						(recommended: {smallestLlm ? smallestLlm.label : "the smallest one"}), or
						set up an external LLM endpoint in the language model section.
					</p>
				</div>
			)}
			{needsStt && (
				<div className="mb-4 border border-amber-300 bg-amber-50 text-amber-900 rounded-lg p-4 text-sm">
					<p className="font-semibold mb-1">No speech-to-text model is set up yet</p>
					<p>
						Download a speech model below (or set up an external STT endpoint in the
						speech-to-text section) to talk out loud. Until then you can still use
						Brainstory by typing your responses with the text button in a session.
					</p>
				</div>
			)}

			{modelsError && (
				<div
					role="alert"
					className="mb-4 flex items-center justify-between gap-4 border border-amber-300 bg-amber-50 text-amber-900 rounded-lg p-4 text-sm"
				>
					<span>
						Couldn&rsquo;t load the model list — the sections below may be incomplete.
					</span>
					<Button variant="bordered" onClick={refreshModels}>
						Try again
					</Button>
				</div>
			)}

			<LlmSection
				settings={settings}
				savedSettings={savedSettings}
				setSettings={setSettings}
				setSavedSettings={setSavedSettings}
				status={llmStatus}
				statusPending={statusPending}
				models={models.llm}
				modelList={modelList}
				save={save}
				saveSecret={saveSecret}
				refreshModels={refreshModels}
			/>

			<hr className="my-6 border-stone-200" />

			<SttEngineSection
				settings={settings}
				status={sttStatus}
				statusPending={statusPending}
				models={models.stt}
				modelList={modelList}
				appleStt={appleStt}
				appleActive={appleActive}
				save={save}
				savedSettings={savedSettings}
				setSettings={setSettings}
				setSavedSettings={setSavedSettings}
				saveSecret={saveSecret}
				refreshModels={refreshModels}
			/>

			<hr className="my-6 border-stone-200" />

			<ModelDownloadsSection
				settings={settings}
				saveSecret={saveSecret}
				saveEndpoint={saveEndpoint}
			/>
		</Card>
	);
}

export default AiModelsCard;
