import { cn } from "@helpers/cn";
import { describeError } from "@helpers/describeError";
import type { EngineStatus } from "@helpers/api/models";

const STATUS_LABELS = {
	ready: "Ready",
	loading: "Loading...",
	missing: "Not downloaded",
	error: "Error",
	external: "Using external endpoint"
};

/** Section heading with the engine's status badge and its error, if any. */
export function EngineStatusHeader({
	title,
	status,
	pending = false,
	headingId
}: {
	title: string;
	status: EngineStatus;
	/** the backend has not reported the engine states yet: `status` is a
	 * placeholder and must not be shown as "Not downloaded" */
	pending?: boolean;
	/** id for the heading, so the section can be labelled by it */
	headingId?: string;
}) {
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
							: status.state === "ready"
								? "bg-green-100 text-green-700"
								: status.state === "error"
									? "bg-red-100 text-red-700"
									: "bg-stone-100 text-stone-600"
					)}
				>
					{pending ? "Checking…" : (STATUS_LABELS[status.state] ?? status.state)}
				</span>
			</div>
			{!pending && status.error && (
				<p className="text-sm text-red-600">
					{(() => {
						const described = describeError(status.error);
						return described.action
							? `${described.message} ${described.action}`
							: described.message;
					})()}
					<details className="mt-1">
						<summary className="text-xs cursor-pointer text-stone-500">Details</summary>
						<pre className="text-xs whitespace-pre-wrap text-stone-500">
							{status.error}
						</pre>
					</details>
				</p>
			)}
		</>
	);
}
