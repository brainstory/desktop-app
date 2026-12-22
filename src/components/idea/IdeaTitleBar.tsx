import type { IdeaDetail } from "@src/types";
import { useState, useRef, useEffect } from "react";
import { updateIdeaTitleApi, deleteIdeaApi } from "@helpers/api/idea";
import { continuationChatUrl, isContinuation } from "@helpers/ideas";
import { normalizeApiError } from "@helpers/helpers";
import { exportIdeaApi, shortenHomePath } from "@helpers/api/share";
import { CONFIRM_DELETE_ANNOUNCEMENT, useConfirmClick, useTimeout } from "@src/hooks/useTimeout";
import Button from "@ds/Button";
import { useSnackbar } from "@ds/Snackbar";
import NoteModal from "./NoteModal";
import Icon from "@ds/Icon";

interface IdeaTitleBarProps {
	idea: IdeaDetail;
	isOwnIdea: boolean;
	parentId?: string | null;
	/** refresh the document after a note was appended */
	onNoteAdded?: () => void;
	/** the saved title after a successful rename */
	onTitleSaved?: (savedTitle: string) => void;
	/** finished feedback items hanging off this idea: the delete
	 * confirmation names what it cascades to */
	feedbackCount?: number;
	/** unfinished feedback chats on this idea, which a delete removes too */
	feedbackDraftCount?: number;
	/** the idea's feedback could not be loaded: the delete confirmation
	 * cannot count it, so it warns that any feedback goes as well */
	feedbackUnknown?: boolean;
	/** the document editor is open: a note added now would make its save
	 * impossible (the backend refuses edits on ideas with notes) */
	isEditingDocument?: boolean;
}

/** "Delete idea and 2 feedback items and 1 feedback draft?": everything
 * the delete cascades to, by name. */
function deleteConfirmLabel(finished: number, drafts: number, unknown: boolean): string {
	if (unknown) return "Delete idea and any feedback?";
	const parts: string[] = [];
	if (finished > 0) parts.push(`${finished} feedback item${finished === 1 ? "" : "s"}`);
	if (drafts > 0) parts.push(`${drafts} feedback draft${drafts === 1 ? "" : "s"}`);
	return parts.length > 0 ? `Delete idea and ${parts.join(" and ")}?` : "Delete idea?";
}

export default function IdeaTitleBar({
	idea,
	isOwnIdea,
	parentId,
	onNoteAdded,
	onTitleSaved,
	feedbackCount = 0,
	feedbackDraftCount = 0,
	feedbackUnknown = false,
	isEditingDocument = false
}: IdeaTitleBarProps) {
	const { openSnackbar } = useSnackbar();
	const [exportState, setExportState] = useState<string | null>(null);
	const [isNoteOpen, setIsNoteOpen] = useState(false);
	const {
		isConfirming: confirmingDelete,
		secondsLeft,
		confirm: confirmDelete
	} = useConfirmClick();

	const [scheduleExportReset] = useTimeout();
	const [isEditing, setIsEditing] = useState(false);
	const [editedTitle, setEditedTitle] = useState(idea.title ?? "");
	// the in-progress value while editing; discarded on Escape
	const [draftTitle, setDraftTitle] = useState(idea.title ?? "");
	const inputRef = useRef<HTMLInputElement | null>(null);
	// Each edit session ends exactly once. Enter/Escape unmount the
	// focused input, and the webview may fire blur during that removal -
	// running onBlur with the previous render's closure, which would
	// commit an Escaped draft or rename twice on Enter.
	const sessionFinishedRef = useRef(true);
	// Renames can overlap (a second one committed while the first is
	// still saving) and settle in any order: once one settles, the shown
	// title is the newest rename still saving, or else the newest title
	// the backend confirmed.
	const renameRequestRef = useRef(0);
	const pendingRenamesRef = useRef(new Map<number, string>());
	const confirmedTitleRef = useRef({ request: 0, title: idea.title ?? "" });
	// export is offered for own ideas and feedback, never continuations
	const canExport = isOwnIdea && !isContinuation(idea);

	let createdByText = "You";
	if (idea.creatorName) {
		createdByText = idea.creatorName;
	}

	const startEditing = (): void => {
		sessionFinishedRef.current = false;
		setDraftTitle(editedTitle);
		setIsEditing(true);
	};

	/** Claims the end of the current edit session; false if already ended. */
	const endSession = (): boolean => {
		if (sessionFinishedRef.current) return false;
		sessionFinishedRef.current = true;
		return true;
	};

	useEffect(() => {
		if (isEditing) {
			inputRef.current?.focus();
			inputRef.current?.select();
		}
	}, [isEditing]);

	/** A rename settled: show what the title now is (see above). */
	const settleRename = (request: number): void => {
		pendingRenamesRef.current.delete(request);
		const confirmed = confirmedTitleRef.current;
		// insertion order is request order: the last one is the newest
		const newest = [...pendingRenamesRef.current].pop();
		setEditedTitle(newest && newest[0] > confirmed.request ? newest[1] : confirmed.title);
	};

	const finishEditing = (): void => {
		if (!endSession()) return;
		const trimmed = draftTitle.trim();
		if (trimmed.length === 0) {
			openSnackbar(false, "Error: Title field is empty");
			setIsEditing(false);
			return;
		}
		if (trimmed === editedTitle) {
			setIsEditing(false);
			return;
		}
		const request = ++renameRequestRef.current;
		pendingRenamesRef.current.set(request, trimmed);
		// optimistic: reverted if the save fails
		setEditedTitle(trimmed);
		setIsEditing(false);
		updateIdeaTitleApi(idea.id, trimmed)
			.then(() => {
				// an older rename's answer arriving after a newer one's
				// must not overwrite it
				if (request > confirmedTitleRef.current.request) {
					confirmedTitleRef.current = { request, title: trimmed };
					onTitleSaved?.(trimmed);
				}
				settleRename(request);
			})
			.catch((err) => {
				console.error("rename failed", err);
				openSnackbar(false, "Error: Could not save the new title");
				settleRename(request);
			});
	};

	const cancelEditing = (): void => {
		// Escape: discard the draft, keep the saved title
		endSession();
		setIsEditing(false);
	};

	const handleKeyDown = (e: React.KeyboardEvent<HTMLInputElement>): void => {
		if (e.key === "Enter") {
			e.preventDefault();
			finishEditing();
		} else if (e.key === "Escape") {
			e.preventDefault();
			cancelEditing();
		}
	};

	const handleExport = () => {
		setExportState("exporting");
		exportIdeaApi(idea.id)
			.then((res) => {
				if (res.cancelled) {
					setExportState(null);
				} else {
					setExportState("done");
					if (res.path) {
						openSnackbar(true, `Saved to ${shortenHomePath(res.path)}`);
					}
					scheduleExportReset(() => setExportState(null), 4000);
				}
			})
			.catch((err) => {
				console.error("export failed", err);
				// the button label alone says nothing about the cause and
				// is not announced: report it like every other action here
				openSnackbar(false, `Could not export: ${normalizeApiError(err)}`);
				setExportState("error");
				scheduleExportReset(() => setExportState(null), 4000);
			});
	};

	const handleDelete = () => {
		if (!confirmDelete()) return;
		deleteIdeaApi(idea.id)
			.then(() => {
				window.location.href = "/dashboard";
			})
			.catch((err) => {
				console.error("delete failed", err);
				openSnackbar(
					false,
					typeof err === "string" && err.includes("continuation")
						? err
						: "Error: Could not delete this idea"
				);
			});
	};

	const renderActionButtons = () => {
		const buttons = [];
		if (!parentId && !isOwnIdea) {
			// giving feedback is for ideas someone shared with you; your
			// own ideas get notes instead (the feedback interview asks a
			// stranger's questions about your own text)
			buttons.push(
				<Button variant="pink" key="give-feedback" href={`/chat?parentId=${idea.id}`}>
					Give Feedback
				</Button>
			);
		}
		if (isOwnIdea && (!parentId || isContinuation(idea)) && idea.summary?.trim()) {
			buttons.push(
				<Button
					variant="pink"
					key="continue-thinking"
					href={continuationChatUrl({ parentId: idea.id })}
				>
					Continue thinking
				</Button>
			);
		}
		// not while the document editor is open: the backend refuses a
		// document save once the idea has notes, so a note added mid-edit
		// would strand the edit
		if (isOwnIdea && !parentId && !isEditingDocument) {
			buttons.push(
				<Button variant="pink" key="add-note" onClick={() => setIsNoteOpen(true)}>
					Add Note
				</Button>
			);
		}
		if (canExport) {
			buttons.push(
				<Button variant="pink" key="export" onClick={handleExport}>
					{exportState === "exporting"
						? "Exporting..."
						: exportState === "done"
							? "Exported!"
							: exportState === "error"
								? "Export failed"
								: parentId
									? "Export Feedback"
									: "Share with another Brainstory user"}
				</Button>
			);
		}
		buttons.push(
			<Button
				variant="bordered"
				key="delete"
				onClick={handleDelete}
				classes={confirmingDelete ? "ring-red-400 text-red-600" : ""}
			>
				{confirmingDelete
					? `${deleteConfirmLabel(feedbackCount, feedbackDraftCount, feedbackUnknown)} (${secondsLeft ?? 0}s)`
					: "Delete"}
			</Button>,
			// Announced once when armed, outside the button and not on
			// every countdown tick
			<span key="delete-status" role="status" className="sr-only">
				{confirmingDelete ? `${CONFIRM_DELETE_ANNOUNCEMENT} This cannot be undone.` : ""}
			</span>
		);
		return buttons;
	};

	return (
		<div className="px-5 pt-5 md:px-7 md:pt-7">
			<div className="flex flex-wrap gap-4 justify-between">
				<div className="flex flex-wrap gap-4 justify-between min-w-0">
					{parentId && (
						<a
							href={`/idea?id=${parentId}`}
							className="flex mt-1 h-min"
							title="Go back to original idea"
						>
							<Icon
								name="arrow-back-outline"
								className="w-5 h-5 pointer-events-none"
							/>
						</a>
					)}
					<div className="flex flex-col min-w-0">
						<div className="flex flex-row text-left text-base text-stone-900 min-w-0">
							{!isEditing && (
								<div className="flex flex-row items-center relative group min-w-0">
									{/* min-w-0 up the flex chain + break-words: a
									    title that is one long unbroken run (a URL)
									    wraps instead of widening the bar */}
									<h1 dir="auto" className="md:mr-2 relative min-w-0 break-words">
										{editedTitle}
									</h1>
									<button
										onClick={startEditing}
										aria-label="Rename idea"
										className="disabled:text-stone-400 hover:bg-stone-200 self-center p-1 leading-none rounded-full"
									>
										<Icon
											name="create-outline"
											className="w-4 h-4 pointer-events-none"
										/>
									</button>
								</div>
							)}
							{isEditing && (
								<div className="flex flex-row">
									<input
										ref={inputRef}
										aria-label="Idea title"
										dir="auto"
										value={draftTitle}
										onChange={(e) => setDraftTitle(e.target.value)}
										onKeyDown={handleKeyDown}
										onBlur={finishEditing}
										className="md:mr-4 w-full max-w-xl text-inherit border-b border-stone-300 bg-transparent outline-none focus:border-pink-400"
									/>

									<button
										onClick={finishEditing}
										className="disabled:text-stone-400 hover:bg-stone-200 p-1 leading-none rounded-full"
										aria-label="Finish editing"
									>
										<Icon
											name="checkmark-outline"
											className="w-4 h-4 pointer-events-none"
										/>
									</button>
								</div>
							)}
						</div>
						<h2 className="text-sm tracking-tight text-stone-500 mt-1">
							Created by {createdByText}
						</h2>
					</div>
				</div>

				<div className="flex flex-col items-end gap-1 self-center">
					{/* items-center: a stretched row made every button as tall as
					    the tallest item, which used to be Export plus its note */}
					<div className="flex items-center gap-3" role="group">
						{renderActionButtons()}
					</div>
					{/* privacy note: previously buried in a title attribute,
					    invisible to keyboard and touch users */}
					{canExport && (
						<p className="text-[10px] leading-tight text-stone-500 max-w-[220px] text-right">
							Exports the summary only — the transcript stays on this device.
						</p>
					)}
				</div>
			</div>
			{isNoteOpen && (
				<NoteModal
					ideaId={idea.id}
					onClose={() => setIsNoteOpen(false)}
					onSaved={() => {
						openSnackbar(true, "Note added");
						onNoteAdded?.();
					}}
				/>
			)}
		</div>
	);
}
