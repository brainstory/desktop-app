import LoadingAnimation from "@components/global/LoadingAnimation";
import Button from "@ds/Button";
import { CancelGenerationButton } from "@components/chat/reusable/ChatStateNotification";
import Icon from "@ds/Icon";
import { useSnackbar } from "@ds/Snackbar";

/** the "Open your idea" link: focus moves here once the summary is saved */
export const SUMMARY_CTA_ID = "summary-cta";

const headingStyle = "mb-4 lg:mb-5 font-bold text-stone-900 text-center text-xl lg:text-2xl";

interface StickyLoadingSectionProps {
	isFinishedGenerating: boolean;
	ideaId: string | undefined;
	/** saving the generated summary failed */
	saveError?: string | null;
	onRetrySave?: () => void;
	/** the model could only read the last part of the conversation */
	droppedTurns?: number;
	/** messages cut short to fit the context window */
	shortenedTurns?: number;
	/** the model stopped before finishing the summary */
	isIncomplete?: boolean;
	/** the finished text, for copying */
	result?: string;
	/** the stream stopped partway: offer retry / keep-draft */
	generationStopped?: boolean;
	/** why it stopped (the described error, with its advice) */
	stopReason?: string | null;
	onRetryGeneration?: () => void;
	onKeepDraft?: () => void;
	/** the latest generation status line ("Building comment cards...") */
	statusText?: string | null;
	/** a feedback result finished without its structured comment cards */
	cardsMissing?: boolean;
	/** the idea document was shortened to fit the context window */
	ideaCapped?: boolean;
}

/** One-line amber notice: the conversation was longer than the model's
 * context, so the oldest turns were left out of the summary. */
function TruncationNotice({ droppedTurns }: { droppedTurns: number }) {
	return (
		<p className="mb-4 text-sm text-amber-700 bg-amber-50 border border-amber-200 rounded-md px-3 py-2 text-center">
			The model could only read the last part of this conversation ({droppedTurns} earlier
			turns were left out). Shorter sessions, or a larger context window under Settings &gt;
			AI Models, avoid this.
		</p>
	);
}

/** One-line amber notice: single long messages were cut short to fit. */
function ShortenedNotice({ shortenedTurns }: { shortenedTurns: number }) {
	return (
		<p className="mb-4 text-sm text-amber-700 bg-amber-50 border border-amber-200 rounded-md px-3 py-2 text-center">
			The model could only read the beginning of{" "}
			{shortenedTurns === 1 ? "one long message" : `${shortenedTurns} long messages`} in this
			conversation. A larger context window under Settings &gt; AI Models avoids this.
		</p>
	);
}

/** One-line amber notice: the summary was cut off. */
function IncompleteNotice() {
	return (
		<p className="mb-4 text-sm text-amber-700 bg-amber-50 border border-amber-200 rounded-md px-3 py-2 text-center">
			The model stopped before it finished writing, so the end of this summary may be missing.
			You can complete it yourself on the idea page.
		</p>
	);
}

/** One-line amber notice: the idea document was shortened to fit. */
function IdeaCappedNotice() {
	return (
		<p className="mb-4 text-sm text-amber-700 bg-amber-50 border border-amber-200 rounded-md px-3 py-2 text-center">
			The idea document was shortened to fit the model&rsquo;s context window; the model only
			read the first sections. A larger context window under Settings &gt; AI Models avoids
			this.
		</p>
	);
}

export default function StickyLoadingSection({
	isFinishedGenerating,
	ideaId,
	saveError = null,
	onRetrySave,
	droppedTurns = 0,
	shortenedTurns = 0,
	isIncomplete = false,
	result = "",
	generationStopped = false,
	stopReason = null,
	onRetryGeneration,
	onKeepDraft,
	statusText = null,
	cardsMissing = false,
	ideaCapped = false
}: StickyLoadingSectionProps) {
	const truncated = droppedTurns > 0;
	const { openSnackbar } = useSnackbar();
	const copyResult = (): void => {
		// navigator.clipboard is undefined outside a secure context
		const write: Promise<void> =
			navigator.clipboard?.writeText(result) ??
			Promise.reject(new Error("clipboard unavailable"));
		write.then(
			() => openSnackbar(true, "Copied to the clipboard."),
			(err: unknown) => {
				console.error("copy failed", err);
				openSnackbar(
					false,
					"Couldn't copy the summary. Select the text and copy it instead."
				);
			}
		);
	};
	return (
		<div className="sticky bottom-0 bg-white border-t px-7 py-9">
			{saveError !== null ? (
				<div role="alert" className="text-center">
					<h2 className={headingStyle}>Couldn&rsquo;t save your summary</h2>
					<p className="text-stone-700 mb-4">
						{saveError} Your summary is still here &mdash; try saving it again.
					</p>
					<div className="flex justify-center">
						<Button variant="bordered" onClick={onRetrySave}>
							Try saving again
						</Button>
					</div>
				</div>
			) : generationStopped ? (
				<div role="alert" className="text-center">
					<h2 className={headingStyle}>Generation stopped early</h2>
					{stopReason && <p className="text-stone-700 mb-2">{stopReason}</p>}
					<p className="text-stone-700 mb-4">
						The model stopped partway through writing your summary. Try again, or keep
						what was written as your summary.
					</p>
					<div className="flex justify-center gap-2">
						<Button variant="bordered" onClick={onRetryGeneration}>
							Try again
						</Button>
						<Button variant="pink" onClick={onKeepDraft}>
							Keep this draft
						</Button>
					</div>
				</div>
			) : isFinishedGenerating ? (
				<>
					<h2 className={headingStyle} role="status">
						<Icon
							name="checkmark-circle"
							className="w-6 h-6 mr-2 align-middle text-green-600"
							label="Saved"
						/>
						Finished! Saved your summary
					</h2>
					{truncated && <TruncationNotice droppedTurns={droppedTurns} />}
					{shortenedTurns > 0 && <ShortenedNotice shortenedTurns={shortenedTurns} />}
					{isIncomplete && <IncompleteNotice />}
					{ideaCapped && <IdeaCappedNotice />}
					{cardsMissing && (
						<p className="mb-3 text-sm text-amber-800 bg-amber-50 border border-amber-200 rounded-md px-3 py-2 text-center">
							Couldn&rsquo;t build comment cards; your written feedback is saved.
						</p>
					)}
					<div className="flex justify-end gap-2">
						<Button variant="bordered" onClick={copyResult}>
							Copy as Markdown
						</Button>
						<Button id={SUMMARY_CTA_ID} variant="bordered" href={`/idea?id=${ideaId}`}>
							Open your idea &rarr;
						</Button>
					</div>
				</>
			) : (
				<>
					<h2 className={headingStyle}>Hang tight! Writing your thoughts down...</h2>
					{truncated && <TruncationNotice droppedTurns={droppedTurns} />}
					{shortenedTurns > 0 && <ShortenedNotice shortenedTurns={shortenedTurns} />}
					{isIncomplete && <IncompleteNotice />}
					{ideaCapped && <IdeaCappedNotice />}
					<LoadingAnimation
						text={statusText ?? "Saving your summary — keep the app open."}
					/>
					<div className="flex justify-center mt-2">
						<CancelGenerationButton />
					</div>
				</>
			)}
		</div>
	);
}
