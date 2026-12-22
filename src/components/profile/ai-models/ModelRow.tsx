import { memo } from "react";
import Button from "@ds/Button";
import { useConfirmClick } from "@src/hooks/useTimeout";
import type { ModelStatus } from "@helpers/api/models";
import type { DownloadFailure } from "@components/global/downloadStore";
import { formatEta, formatRate, formatSize } from "./format";

/** Headroom required on top of the model file before we warn about space */

/**
 * Display percentage for a download: null while the backend could not
 * determine the total size (it reports a negative pct then).
 */
const downloadPercent = (pct: number): number | null =>
	pct < 0 ? null : Math.min(100, Math.floor(pct));

/** Per-model actions; stable identities keep the memoised rows still. */
export interface ModelRowActions {
	onDownload: (modelId: string) => void;
	onCancel: (modelId: string) => void;
	onPause: (modelId: string) => void;
	onDelete: (modelId: string) => void;
	onActivate: (modelId: string) => void;
}

interface ModelRowProps extends ModelRowActions {
	model: ModelStatus;
	/** download percentage while downloading (negative = size unknown) */
	progress: number | undefined;
	/** stop point of a paused download (negative = size unknown) */
	pausedPct?: number;
	/** speed/ETA of the running download, when known */
	rate?: { bytesPerSec: number; etaSecs: number | null };
	/** the last download failure for this model, if any */
	error?: string;
	/** a long-running action for this row (delete/activate can wait out a
	 * model load): its buttons say what is happening */
	pending?: "delete" | "activate";
	/** this model is the configured one, but another engine does the work
	 * right now (Apple Speech, an external endpoint): the badge to show
	 * instead of "Active", e.g. "Fallback" */
	standby?: string;
}

/** The store words every failure as a download failure; see ModelRow. */
const DOWNLOAD_FAILED_PREFIX = "Download failed: ";

/**
 * One catalog model: status, actions and download progress. Memoised so a
 * progress event only re-renders the downloading row.
 */
export const ModelRow = memo(function ModelRow({
	model,
	progress,
	pausedPct,
	rate,
	error,
	pending,
	standby,
	onDownload,
	onCancel,
	onPause,
	onDelete,
	onActivate
}: ModelRowProps) {
	const isDownloading = progress !== undefined;
	// the store's paused marker is immediate; the model listing's flag
	// covers a page that loaded mid-pause. A transfer always wins.
	const isPaused = !isDownloading && (pausedPct !== undefined || model.paused === true);
	const shownPct = isPaused ? (pausedPct ?? model.progress) : progress;
	const pct = shownPct === undefined ? null : downloadPercent(shownPct);
	const isPending = pending !== undefined;
	// A failure recorded for a model whose file is on disk cannot be a
	// download failure: the transfer finished and turning the model on
	// failed. Say that, instead of "Download failed" beside Use/Delete.
	const shownError =
		error && model.downloaded
			? `Downloaded, but turning it on failed: ${
					error.startsWith(DOWNLOAD_FAILED_PREFIX)
						? error.slice(DOWNLOAD_FAILED_PREFIX.length)
						: error
				}`
			: error;
	// the configured model while another engine is in charge: it is not
	// "Active", and "Use" would do nothing visible (it is already the one)
	const isStandby = standby !== undefined && model.downloaded;
	const rateLine =
		isPaused || isDownloading
			? isPaused
				? "Paused — Resume continues where it stopped."
				: rate
					? `${formatRate(rate.bytesPerSec)}${rate.etaSecs !== null ? ` · about ${formatEta(rate.etaSecs)} left` : ""}`
					: ""
			: "";
	return (
		<div className="flex flex-col gap-2 border border-stone-200 rounded-lg p-4">
			<div className="flex justify-between items-baseline gap-4">
				<div>
					<p className="font-semibold text-stone-900">
						{model.label}
						{isStandby ? (
							<span className="ml-2 text-xs font-medium text-stone-600 uppercase">
								{standby}
							</span>
						) : (
							model.active && (
								<span className="ml-2 text-xs font-medium text-pink-600 uppercase">
									Active
								</span>
							)
						)}
					</p>
					<p className="text-sm text-stone-500">{model.description}</p>
					{model.memoryWarning && (
						<p className="text-sm text-amber-700 mt-1">{model.memoryWarning}.</p>
					)}
					{shownError && (
						<p role="alert" className="text-sm text-red-600 mt-1">
							{shownError}
						</p>
					)}
				</div>
				<div className="flex gap-2 items-center shrink-0">
					{model.downloaded && !model.active && !isStandby && (
						<StartModelButton
							variant="bordered"
							disabled={isPending}
							label={pending === "activate" ? "Activating…" : "Use"}
							confirmLabel={model.memoryWarning ? "Use anyway?" : undefined}
							onStart={() => onActivate(model.id)}
						/>
					)}
					{model.downloaded && !isDownloading && (
						<DeleteModelButton
							isActive={model.active}
							disabled={isPending}
							busy={pending === "delete"}
							onConfirm={() => onDelete(model.id)}
						/>
					)}
					{!model.downloaded && !isDownloading && !isPaused && (
						<StartModelButton
							variant="pink"
							label={error ? "Retry" : `Download (${formatSize(model.sizeBytes)})`}
							confirmLabel={model.memoryWarning ? "Download anyway?" : undefined}
							onStart={() => onDownload(model.id)}
						/>
					)}
					{isDownloading && (
						<>
							<Button variant="bordered" onClick={() => onPause(model.id)}>
								Pause
							</Button>
							<CancelDownloadButton onConfirm={() => onCancel(model.id)} />
						</>
					)}
					{isPaused && (
						<>
							<Button variant="pink" onClick={() => onDownload(model.id)}>
								Resume
							</Button>
							<DiscardDownloadButton
								disabled={isPending}
								busy={pending === "delete"}
								onConfirm={() => onDelete(model.id)}
							/>
						</>
					)}
				</div>
			</div>
			{(isDownloading || isPaused) && (
				<div className="flex flex-col gap-1">
					<div className="flex items-center gap-3">
						<div
							role="progressbar"
							aria-label={`${model.label} download progress`}
							aria-valuemin={0}
							aria-valuemax={100}
							aria-valuenow={pct ?? undefined}
							className="w-full bg-stone-200 rounded-full h-2.5 overflow-hidden"
						>
							{pct === null ? (
								// backend couldn't determine the total size
								<div className="bg-pink-500 h-2.5 w-1/3 rounded-full animate-pulse"></div>
							) : (
								<div
									className="bg-pink-500 h-2.5 rounded-full transition-all"
									style={{ width: `${pct}%` }}
								></div>
							)}
						</div>
						<span className="text-xs text-stone-500 tabular-nums shrink-0 w-10 text-right">
							{pct === null ? "…" : `${pct}%`}
						</span>
					</div>
					{rateLine !== "" && <p className="text-xs text-stone-500">{rateLine}</p>}
				</div>
			)}
		</div>
	);
});

/** What every model list needs besides the models themselves. */
export interface ModelListContext {
	downloadProgress: Record<string, number>;
	/** stop points of paused downloads (see the $downloads store) */
	pausedDownloads: Record<string, number>;
	/** speed/ETA of running downloads, when the backend computed them */
	downloadRates: Record<string, { bytesPerSec: number; etaSecs: number | null }>;
	/** last download failures by model id (see the $downloads store) */
	failures: Record<string, DownloadFailure>;
	/** long-running per-row action, if any (a lookup into the shared
	 * api-action hook's keyed pending flags) */
	pending: (modelId: string) => "delete" | "activate" | undefined;
	actions: ModelRowActions;
}

/** The configured model of a section whose work another engine does. */
export interface StandbyModel {
	modelId: string;
	/** badge shown instead of "Active" */
	label: string;
}

/** A section's catalog models as rows. */
export function ModelList({
	models,
	downloadProgress,
	pausedDownloads,
	downloadRates,
	failures,
	pending,
	actions,
	standby
}: ModelListContext & { models: ModelStatus[]; standby?: StandbyModel }) {
	// `pending` is a lookup (the api-action hook's keyed flags): resolve
	// each row's own action before handing it to the memoised row
	return models.map((model) => (
		<ModelRow
			key={model.id}
			model={model}
			progress={downloadProgress[model.id]}
			pausedPct={pausedDownloads[model.id]}
			rate={downloadRates[model.id]}
			error={failures[model.id]?.message}
			pending={pending(model.id)}
			standby={standby?.modelId === model.id ? standby.label : undefined}
			{...actions}
		/>
	));
}

/**
 * Download or activate a model. One the computer likely has too little
 * memory for (`confirmLabel` given) asks first, with the shared two-click
 * confirm: the row's warning says why.
 */
function StartModelButton({
	variant,
	label,
	confirmLabel,
	disabled = false,
	onStart
}: {
	variant: "pink" | "bordered";
	label: string;
	confirmLabel: string | undefined;
	disabled?: boolean;
	onStart: () => void;
}) {
	const { isConfirming, secondsLeft, confirm } = useConfirmClick();
	return (
		<Button
			variant={variant}
			disabled={disabled}
			onClick={() => {
				if (confirmLabel === undefined || confirm()) onStart();
			}}
			classes={isConfirming ? "whitespace-nowrap" : ""}
		>
			{isConfirming && confirmLabel !== undefined ? (
				<span aria-live="polite">{`${confirmLabel} (${secondsLeft ?? 0}s)`}</span>
			) : (
				label
			)}
		</Button>
	);
}

/**
 * Two-click delete with a visible countdown (the shared confirm pattern,
 * as on draft cards). The active model gets a stronger warning.
 */
function DeleteModelButton({
	isActive,
	disabled,
	busy,
	onConfirm
}: {
	isActive: boolean;
	disabled: boolean;
	/** the delete is running (it can wait out a model load) */
	busy: boolean;
	onConfirm: () => void;
}) {
	const { isConfirming, secondsLeft, confirm } = useConfirmClick();
	return (
		<Button
			variant="bordered"
			disabled={disabled}
			onClick={() => {
				if (confirm()) onConfirm();
			}}
			classes={isConfirming ? "ring-red-400 text-red-600 whitespace-nowrap" : ""}
		>
			{busy ? (
				<span aria-live="polite">Deleting…</span>
			) : isConfirming ? (
				<span aria-live="polite">
					{`${isActive ? "Really delete the ACTIVE model?" : "Really delete?"} (${secondsLeft ?? 0}s)`}
				</span>
			) : (
				"Delete"
			)}
		</Button>
	);
}

/**
 * Cancel a running download behind the same two-click confirm as a
 * discard: the backend drops the staged `.part`, so a slip onto the
 * button next to Pause would throw the whole transfer away.
 */
function CancelDownloadButton({ onConfirm }: { onConfirm: () => void }) {
	const { isConfirming, secondsLeft, confirm } = useConfirmClick();
	return (
		<Button
			variant="bordered"
			onClick={() => {
				if (confirm()) onConfirm();
			}}
			classes={isConfirming ? "ring-red-400 text-red-600 whitespace-nowrap" : ""}
		>
			{isConfirming ? (
				<span aria-live="polite">{`Really cancel? Progress is lost (${secondsLeft ?? 0}s)`}</span>
			) : (
				"Cancel"
			)}
		</Button>
	);
}

/**
 * Discard a paused download (its staged `.part` is removed) behind the
 * same two-click confirm as a delete: pausing is easy to reverse with
 * Resume, discarding is not.
 */
function DiscardDownloadButton({
	disabled,
	busy,
	onConfirm
}: {
	disabled: boolean;
	busy: boolean;
	onConfirm: () => void;
}) {
	const { isConfirming, secondsLeft, confirm } = useConfirmClick();
	return (
		<Button
			variant="bordered"
			disabled={disabled}
			onClick={() => {
				if (confirm()) onConfirm();
			}}
			classes={isConfirming ? "ring-red-400 text-red-600 whitespace-nowrap" : ""}
		>
			{busy ? (
				<span aria-live="polite">Discarding…</span>
			) : isConfirming ? (
				<span aria-live="polite">{`Really discard? (${secondsLeft ?? 0}s)`}</span>
			) : (
				"Discard"
			)}
		</Button>
	);
}
