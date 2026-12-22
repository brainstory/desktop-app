import Button from "@ds/Button";
import { cn } from "@helpers/cn";
import { describeError } from "@helpers/describeError";
import type { EngineStatus, ModelStatus } from "@helpers/api/models";

const STATUS_LABELS = {
	ready: "Ready",
	loading: "Loading...",
	missing: "Not downloaded",
	error: "Error",
	external: "Using external endpoint"
};

/** The header's `onLoad` for a section: activating the model whose load
 * ended, when the status names one of the section's own (the speech
 * status can also be about Apple Speech, which nothing here loads). */
export function loadAgain(
	status: EngineStatus,
	models: ModelStatus[],
	activate: (modelId: string) => void
): (() => void) | undefined {
	const model = models.find((m) => m.id === status.model_id && m.downloaded);
	return model && (() => activate(model.id));
}

/** Section heading with the engine's status badge and its error, if any. */
export function EngineStatusHeader({
	title,
	status,
	pending = false,
	headingId,
	onLoad
}: {
	title: string;
	status: EngineStatus;
	/** the backend has not reported the engine states yet: `status` is a
	 * placeholder and must not be shown as "Not downloaded" */
	pending?: boolean;
	/** id for the heading, so the section can be labelled by it */
	headingId?: string;
	/** loads the model of a failed or cancelled load again */
	onLoad?: () => void;
}) {
	const described = status.error ? describeError(status.error) : null;
	// the user stopped this load: nothing is broken
	const cancelled = status.state === "error" && described?.kind === "load-cancelled";
	return (
		<>
			<div className="flex justify-between items-center">
				<h3 id={headingId} className="font-semibold">
					{title}
				</h3>
				<span
					className={cn(
						"text-xs font-medium uppercase rounded-full px-2 py-1",
						pending
							? "bg-stone-100 text-stone-600"
							: cancelled
								? "bg-stone-100 text-stone-600"
								: status.state === "ready"
									? "bg-green-100 text-green-700"
									: status.state === "error"
										? "bg-red-100 text-red-700"
										: "bg-stone-100 text-stone-600"
					)}
				>
					{pending
						? "Checking…"
						: cancelled
							? "Not loaded"
							: (STATUS_LABELS[status.state] ?? status.state)}
				</span>
			</div>
			{!pending && described && (
				<div className={cn("text-sm", cancelled ? "text-stone-600" : "text-red-600")}>
					{cancelled || !described.action
						? described.message
						: `${described.message} ${described.action}`}
					{!cancelled && (
						<details className="mt-1">
							<summary className="text-xs cursor-pointer text-stone-500">
								Details
							</summary>
							<pre className="text-xs whitespace-pre-wrap text-stone-500">
								{status.error}
							</pre>
						</details>
					)}
				</div>
			)}
			{!pending && status.state === "error" && onLoad && (
				<div>
					<Button variant="bordered" onClick={onLoad}>
						{cancelled ? "Load model" : "Try loading again"}
					</Button>
				</div>
			)}
		</>
	);
}
