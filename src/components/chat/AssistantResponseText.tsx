import { lazy, Suspense } from "react";
import { useAppContext } from "@src/components/chat/reusable/AppWrapper";
import Button from "@ds/Button";
import Tooltip from "@ds/Tooltip";
import { cn } from "@helpers/cn";
import { useMediaQuery } from "@src/hooks/useMediaQuery";

// lazy: the Rive runtime is a sizeable WASM bundle, and the pencil only
// renders on wide viewports - it must not ride in the chat bundle for
// everyone else
const RivePencil = lazy(() => import("@components/global/RivePencil"));

interface AssistantResponseTextProps {
	content?: string | null;
	enableSkip?: boolean;
	handleSkipQuestion?: () => void;
	didFailToSend?: boolean;
	styleSetting?: string | boolean | null;
}

export function AssistantResponseText({
	content,
	enableSkip,
	handleSkipQuestion,
	didFailToSend,
	styleSetting
}: AssistantResponseTextProps) {
	const { sludgeman } = useAppContext();
	// only mount the pencil (and so load the Rive WASM) where it is shown
	const showPencil = useMediaQuery("(min-width: 1024px)");

	const assistantTextStyle = cn(
		"tracking-tight text-black whitespace-pre-wrap",
		styleSetting === "feedback"
			? "font-medium text-base md:text-lg leading-tight md:leading-snug mr-1 md:my-0"
			: "font-semibold text-xl md:text-2xl max-w-2xl"
	);

	const renderText = () => {
		if (didFailToSend) {
			return (
				<div>
					<p className={assistantTextStyle}>
						Sorry, your message was flagged as inappropriate. You can continue your
						Brainstory by rewording what you said:
					</p>
					<p dir="auto" className="tracking-tight mt-4 md:text-lg md:leading-snug italic">
						{content}
					</p>
				</div>
			);
		} else {
			return (
				<p dir="auto" className={assistantTextStyle}>
					{content}
				</p>
			);
		}
	};

	return (
		<div className="flex flex-col gap-2 lg:gap-4 md:flex-row justify-center items-center">
			{showPencil && (
				<div className="sludge-sludge-maaaan">
					<Suspense fallback={null}>
						{sludgeman == "idle" ? (
							<RivePencil type="wave" small={styleSetting === "feedback"} />
						) : (
							<RivePencil type="jump" small={styleSetting === "feedback"} />
						)}
					</Suspense>
				</div>
			)}
			{renderText()}
			<Tooltip text="Another question">
				<Button
					variant="transparent"
					icon="refresh"
					title="Ask a different question"
					classes={cn(!enableSkip && "cursor-not-allowed")}
					onClick={handleSkipQuestion}
					disabled={!enableSkip}
				/>
			</Tooltip>
		</div>
	);
}
