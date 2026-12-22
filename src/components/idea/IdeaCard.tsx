import { memo } from "react";
import { useStore } from "@nanostores/react";
import { formatISO8601ToHumanReadable } from "@helpers/helpers";
import { cardSummaryPreview, finishedFeedback } from "@helpers/ideas";
import { $userState } from "@components/global/userStore";
import type { IdeaListItem } from "@src/types";
import Icon from "@ds/Icon";

interface IdeaCardProps {
	id: string;
	summaryPreview?: string;
	title?: string | null;
	createdAt?: string | null;
	creatorName?: string | null;
	creatorEmail?: string | null;
	isUnread?: boolean | null;
	shared?: boolean;
	feedback?: IdeaListItem[] | null | undefined;
	isFeedback?: boolean;
	index?: number;
}

// memo: the grid re-renders on every import refresh and draft delete,
// and a card whose props did not change has nothing to redo
export default memo(function IdeaCard({
	id,
	summaryPreview,
	title,
	createdAt,
	creatorName,
	isUnread = false,
	shared = false,
	feedback,
	isFeedback = false
}: IdeaCardProps) {
	const preview = cardSummaryPreview(summaryPreview);
	// an unfinished feedback draft is not feedback yet: it is resumed from
	// its own draft card, never counted or stacked here
	const feedbackList = finishedFeedback(feedback);
	// dates render in the stored user timezone (OS zone until one is set)
	const { timezone } = useStore($userState);
	const humanReadableDate = formatISO8601ToHumanReadable(
		createdAt ?? "",
		undefined,
		timezone ?? undefined
	);
	// Feedback cards don't show shared / feedback sections. Cards without
	// feedback don't need the extra room the feedback stack effect reserves.
	const cardHeight = isFeedback
		? `min-h-[240px]`
		: feedbackList.length > 0
			? `min-h-[310px]`
			: `min-h-[240px]`;

	return (
		// One title link stretched over the card (its ::after covers the
		// card body) plus sibling actions raised above it: no interactive
		// element is ever nested inside another.
		<article
			className={`relative w-80 sm:w-[275px] ${cardHeight} group cursor-pointer bg-white rounded-lg border border-stone-200 shadow hover:shadow-lg hover:-translate-y-1 transition-transform`}
		>
			{isUnread && (
				<span className="pointer-events-none absolute top-3 right-3 z-10 bg-accent-700 text-white text-[10px] font-bold uppercase tracking-wide px-2 py-0.5 rounded-full shadow">
					New
				</span>
			)}
			<FeedbackStack feedback={feedbackList} />
			{/* one card box: the article above carries the border, shadow and
			 * min-height, and stretches with the grid row - nested bordered
			 * wrappers used to stop short of the bottom on shorter cards.
			 * Opaque white + z-10 keeps this body painted above the absolutely
			 * positioned stack sheets behind it, which peek out at the edges */}
			<div className={`relative z-10 rounded-lg bg-white ${cardHeight} p-6`}>
				<div>
					{isFeedback && (
						<span className="inline-block py-1 mb-3 text-pink-600 font-semibold tracking-wide uppercase">
							Feedback
						</span>
					)}

					<h3
						dir="auto"
						className="h-[64px] text-xl font-semibold tracking-tight text-stone-900 break-words line-clamp-2 mb-3"
					>
						<PinkIcon shared={shared} />
						<a
							href={`/idea?id=${id}`}
							className="after:absolute after:inset-0 after:rounded-lg"
						>
							{title}
						</a>
					</h3>

					<p className="mb-3 text-xs text-stone-500">{humanReadableDate}</p>

					{preview && (
						<p
							dir="auto"
							className="mb-3 text-sm text-stone-600 break-words line-clamp-2"
						>
							{preview}
						</p>
					)}

					<div className="group mb-4 flex items-center">
						<div className="flex items-center justify-center h-8 w-8 rounded-full ring-2 ring-white mr-2 bg-pink-100 text-pink-600 text-sm font-semibold">
							{(creatorName || "You").trim().charAt(0).toUpperCase()}
						</div>
						<div className="w-full truncate">
							<p className="text-xs font-medium text-stone-800">Created by</p>
							<p className="text-xs font-medium text-stone-800 truncate">
								{creatorName || "You"}
							</p>
						</div>
					</div>
				</div>
				{!isFeedback && feedbackList.length > 0 && (
					<div className="flex justify-end mt-4">
						<a
							href={`/idea?id=${id}&tab=feedback`}
							className="relative z-10 hover:underline font-bold w-[130px] text-center text-accent-700 uppercase p-1 text-xs rounded-full"
						>
							{feedbackList.length}{" "}
							{feedbackList.length > 1 ? "feedback items" : "feedback item"}
						</a>
					</div>
				)}
			</div>
		</article>
	);
});

interface FeedbackStackProps {
	feedback?: IdeaListItem[] | null | undefined;
}

function FeedbackStack({ feedback = [] }: FeedbackStackProps) {
	return (
		<>
			{feedback &&
				feedback.length > 0 &&
				feedback.map((_feedbackItem: IdeaListItem, index: number) => {
					if (index > 2) {
						return null;
					}

					const sharedCardPart =
						"absolute left-1 w-full bg-stone-50 border border-stone-300 rounded-lg h-[310px] transition-all group-hover:rotate-0";

					const classNameBasedOnIndex: Record<number, string> = {
						0: `${
							(feedback ?? []).length > 1
								? "group-hover:translate-x-2 group-hover:bg-stone-200"
								: "group-hover:translate-x-1 group-hover:bg-stone-50"
						} -rotate-2 group-hover:top-2 ${sharedCardPart}`,
						1: `group-hover:translate-x-1 rotate-6 group-hover:top-1.5 group-hover:bg-stone-100 ${sharedCardPart}`,
						2: `rotate-2 group-hover:top-1 group-hover:bg-stone-50 ${sharedCardPart} group-hover:shadow`
					};

					return (
						// decorative layer (the explicit feedback link is the
						// action); never focusable or clickable on its own
						<div
							key={`${index}-feedback-card`}
							aria-hidden="true"
							className={`pointer-events-none ${classNameBasedOnIndex[index]}`}
						>
							<div className="rounded-lg"></div>
						</div>
					);
				})}
		</>
	);
}

function PinkIcon({ shared }: { shared?: boolean }) {
	const icon = shared ? "mail-outline" : "flash";

	// Inline (not floated): the title is a line-clamp box, which ignores
	// floats and would push the icon onto its own line above the title.
	return (
		<span className="inline-flex items-center justify-center align-middle mr-2 w-6 h-6 shrink-0 bg-pink-100 text-pink-600 rounded-full ring-4 ring-white">
			<Icon name={icon} className="w-4" />
		</span>
	);
}
