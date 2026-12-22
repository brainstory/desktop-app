import { useEffect } from "react";
import { useStore } from "@nanostores/react";
import { $downloads, clearDownloadFailure, rehydrateDownloads } from "./downloadStore";
import Icon, { type IconName } from "@ds/Icon";

/**
 * Sidebar shortcut to whatever download is in flight (or failed), so
 * progress is visible from every page, not only the settings page that
 * may have started it. Renders nothing when there is nothing to say -
 * but keeps the shared download feed live on pages that have no AI
 * models card.
 */
export default function DownloadProgressPill() {
	// the pill is on every page: it is the feed's dependable subscriber
	const { active, paused, failures } = useStore($downloads);
	// once per document (the sidebar persists across client-side
	// navigation): a paused download sends no events, so a freshly
	// loaded page would otherwise never learn about it
	useEffect(() => {
		void rehydrateDownloads();
	}, []);
	const activeIds = new Set(Object.keys(active));
	// a paused download stays visible: Resume must be reachable from
	// every page, not only the settings one. A model being resumed is
	// listed once, as active.
	const pausedOnly = Object.entries(paused).filter(([id]) => !activeIds.has(id));
	const downloads = [...Object.entries(active), ...pausedOnly];
	const pausedIds = new Set(pausedOnly.map(([id]) => id));
	const failed = Object.entries(failures);
	if (downloads.length === 0 && failed.length === 0) return null;

	const plural = (count: number, one: string, many: string): string =>
		`${count} ${count === 1 ? one : many}`;

	let icon: IconName = "cloud-download-outline";
	let title: string;
	let detail = "";
	let isError = false;
	if (downloads.length === 1) {
		const [id, first] = downloads[0]!;
		title = first.label;
		if (pausedIds.has(id)) {
			detail =
				first.pct >= 0 ? `Paused · ${Math.min(100, Math.floor(first.pct))}%` : "Paused";
			icon = "pause-circle-outline";
		} else {
			detail = first.pct < 0 ? "downloading…" : `${Math.min(100, Math.floor(first.pct))}%`;
		}
	} else if (downloads.length > 1) {
		// say what is actually happening: paused transfers are not
		// "downloading"
		if (activeIds.size === 0) {
			title = `${pausedIds.size} downloads paused`;
			icon = "pause-circle-outline";
		} else {
			title = `${plural(activeIds.size, "model", "models")} downloading`;
			if (pausedIds.size > 0) detail = `${pausedIds.size} paused`;
		}
	} else {
		// only failures remain. A model that downloaded but did not load
		// is not a failed download: fetching it again would not help.
		const loadOnly = failed.every(([, failure]) => failure.kind === "load");
		icon = "alert-circle-outline";
		title =
			failed.length === 1
				? failed[0]![1].label
				: loadOnly
					? `${failed.length} models could not be turned on`
					: `${failed.length} downloads failed`;
		detail = loadOnly ? "Downloaded, but not turned on — review" : "Download failed — review";
		isError = true;
	}
	// dismissible only while the failure is what the pill shows: next to
	// another model's progress the × would read as "cancel that download"
	const dismissableFailureId = isError && failed.length === 1 ? failed[0]![0] : null;
	const pct =
		downloads.length === 1 && downloads[0]![1].pct >= 0
			? Math.min(100, Math.floor(downloads[0]![1].pct))
			: null;

	// the dismiss button sits beside the link, not inside it (a button
	// nested in an anchor is invalid interactive content)
	return (
		<div
			className={`mx-5 mt-4 flex items-center rounded-lg border ${
				isError
					? "border-red-200 bg-red-50 text-red-800 hover:bg-red-100"
					: "border-stone-200 bg-white text-stone-700 hover:bg-stone-100"
			}`}
		>
			<a
				href="/profile?tab=aiModels"
				title="Open AI Models"
				className="flex min-w-0 flex-1 items-center gap-2 rounded-lg px-3 py-2"
			>
				<Icon name={icon} className="h-5 w-5 shrink-0" ariaHidden />
				<span className="min-w-0 flex-1 text-left">
					<span className="block truncate text-xs font-medium">{title}</span>
					{detail && <span className="block text-[11px] text-stone-500">{detail}</span>}
					{pct !== null && (
						<span className="mt-1 block h-1 w-full overflow-hidden rounded-full bg-stone-200">
							<span
								className="block h-1 rounded-full bg-pink-500 transition-all"
								style={{ width: `${pct}%` }}
							/>
						</span>
					)}
				</span>
			</a>
			{dismissableFailureId !== null && (
				<button
					type="button"
					aria-label="Dismiss download failure"
					className="mr-2 shrink-0 rounded-full px-1.5 text-lg leading-none text-red-400 hover:text-red-600"
					onClick={() => clearDownloadFailure(dismissableFailureId)}
				>
					×
				</button>
			)}
		</div>
	);
}
