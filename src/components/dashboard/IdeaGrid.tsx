import IdeaCard from "@components/idea/IdeaCard";
import IdeaPlaceholder from "@components/idea/IdeaPlaceholder";
import DraftIdeaCard from "@components/idea/DraftIdeaCard";

import { useEffect, useMemo, useRef, useState } from "react";
import type { IdeaListItem } from "@src/types";
import { finishedFeedback, isContinuation } from "@helpers/ideas";

interface IdeaGridProps {
	userIdeas?: IdeaListItem[] | null;
	/** A draft card deleted its draft: the owner of the list removes it
	 * (so everything derived from the list - the empty state included -
	 * follows). */
	onDraftDeleted?: (id: string) => void;
}

/** Cards rendered at first and added per step: a library of a thousand
 * ideas must not mount (and format the dates of) a thousand cards
 * before the dashboard becomes usable. */
const PAGE_SIZE = 60;

/** One card in the grid: a top-level idea, or an unfinished feedback
 * draft together with the idea it gives feedback on. */
interface GridEntry {
	idea: IdeaListItem;
	parent?: IdeaListItem;
}

/**
 * The library lists feedback nested under its idea, never at the top
 * level, so an unfinished feedback chat would have no card to be resumed
 * from: lift each feedback draft out next to the other drafts. Newest
 * first, like the library itself (a stable sort, so ties keep its order).
 */
function gridEntries(ideas: IdeaListItem[]): GridEntry[] {
	const entries: GridEntry[] = ideas.map((idea) => ({ idea }));
	for (const parent of ideas) {
		for (const feedback of parent.feedback ?? []) {
			if (feedback.isDraft) entries.push({ idea: feedback, parent });
		}
	}
	const createdAt = (entry: GridEntry) => entry.idea.createdAt ?? "";
	return entries.sort((a, b) =>
		createdAt(a) < createdAt(b) ? 1 : createdAt(a) > createdAt(b) ? -1 : 0
	);
}

export default function IdeaGrid({ userIdeas = [], onDraftDeleted }: IdeaGridProps) {
	const entries = useMemo(() => gridEntries(userIdeas ?? []), [userIdeas]);
	const [shownCount, setShownCount] = useState(PAGE_SIZE);
	const visible = entries.slice(0, shownCount);
	const hasMore = entries.length > shownCount;

	// The "show more" button doubles as the scroll sentinel: reaching it
	// loads the next page, and it stays a real button for keyboard users
	// and for engines without IntersectionObserver.
	const moreRef = useRef<HTMLButtonElement | null>(null);
	useEffect(() => {
		const sentinel = moreRef.current;
		if (!hasMore || !sentinel || typeof IntersectionObserver === "undefined") return;
		const observer = new IntersectionObserver(
			(observed) => {
				if (observed.some((entry) => entry.isIntersecting)) {
					setShownCount((count) => count + PAGE_SIZE);
				}
			},
			{ rootMargin: "600px" }
		);
		observer.observe(sentinel);
		return () => observer.disconnect();
		// shownCount: re-observe after each page, so a sentinel that is
		// still in view keeps loading
	}, [hasMore, shownCount]);

	if (userIdeas === null) {
		return (
			<div className="grid grid-cols-2 md:grid-cols-4 gap-4">
				{Array.from({ length: 4 }, (_, i) => (
					<IdeaPlaceholder key={`placeholder-grid-${i}`} />
				))}
			</div>
		);
	} else {
		return (
			<>
				<div className="flex flex-wrap items-stretch justify-center sm:justify-start gap-5 mx-auto">
					{visible.map(({ idea, parent }: GridEntry, index: number) => {
						if (idea.isDraft) {
							return (
								<DraftIdeaCard
									key={`draft-${idea.id}`}
									id={idea.id}
									isContinuation={isContinuation(idea)}
									createdAt={idea.createdAt}
									draftSummary={idea.draftSummary}
									parentId={parent?.id}
									parentTitle={parent?.title}
									onDeleted={onDraftDeleted}
								/>
							);
						} else {
							return (
								<IdeaCard
									key={idea.id}
									id={idea.id}
									title={idea.title?.trim() || "Untitled idea"}
									summaryPreview={idea.summaryPreview}
									createdAt={idea.createdAt}
									creatorName={idea.creatorName}
									// imported feedback arrives unread and is
									// nested under its idea: the card is the only
									// place the library can show it
									isUnread={
										Boolean(idea.isUnread) ||
										finishedFeedback(idea.feedback).some((f) => f.isUnread)
									}
									feedback={idea.feedback ?? undefined}
									index={index}
								/>
							);
						}
					})}
				</div>
				{hasMore && (
					<div className="flex justify-center mt-6">
						<button
							ref={moreRef}
							type="button"
							className="text-sm underline text-stone-600 hover:no-underline"
							onClick={() => setShownCount((count) => count + PAGE_SIZE)}
						>
							Show more ideas ({entries.length - shownCount} more)
						</button>
					</div>
				)}
			</>
		);
	}
}
