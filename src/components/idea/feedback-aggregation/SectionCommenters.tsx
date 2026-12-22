import type { FeedbackComment } from "@src/types";
import Avatar from "@ds/Avatar";
import Tooltip from "@ds/Tooltip";
import { cn } from "@helpers/cn";
import { initialOf } from "@helpers/helpers";

/**
 * The people who commented on one document section, as avatar buttons.
 * Clicking one focuses that comment in the sidebar; past six, a "+N more"
 * button focuses the seventh.
 */
interface SectionCommentersProps {
	comments?: FeedbackComment[];
	onCommentClick: (comment: FeedbackComment) => void;
	isFocused?: boolean;
}

function commenterName(comment: FeedbackComment): string {
	return comment.creatorName ?? comment.creatorEmail ?? "someone";
}

function avatarLetter(comment: FeedbackComment): string {
	return initialOf(comment.creatorName ?? comment.creatorEmail);
}

export default function SectionCommenters({
	comments = [],
	onCommentClick,
	isFocused
}: SectionCommentersProps) {
	// the seventh commenter, when the avatars above are capped at six
	const overflowComment = comments.length > 6 ? comments[6] : undefined;
	return (
		<div
			className={cn(
				"flex flex-wrap p-1 rounded-lg w-fit",
				isFocused && "outline outline-accent-500 outline-2 ease-in-out duration-300"
			)}
		>
			{comments &&
				comments.slice(0, 6).map((comment: FeedbackComment, index: number) => {
					const name = commenterName(comment);
					return (
						<Tooltip key={index} text={name}>
							<button
								type="button"
								aria-label={`Show feedback from ${name}`}
								className="m-1 p-1 rounded-md border border-accent-400 bg-accent-50 hover:bg-accent-200"
								onClick={() => onCommentClick(comment)}
							>
								<Avatar
									id={comment.creatorEmail ?? undefined}
									charToShow={avatarLetter(comment)}
									size={"6"}
								/>
							</button>
						</Tooltip>
					);
				})}
			{overflowComment && (
				<button
					type="button"
					aria-label={`Show more commenters (${comments.length - 6} more)`}
					className="flex items-center"
					onClick={() => onCommentClick(overflowComment)}
				>
					<span className="text-gray-600 w-max">+{comments.length - 6} more</span>
				</button>
			)}
		</div>
	);
}
