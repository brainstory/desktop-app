import type { ChatMessage } from "@src/types";
import { groupTranscript } from "@helpers/chat";

export default function IdeaTranscript({ transcript }: { transcript?: ChatMessage[] | null }) {
	const pairs = groupTranscript(transcript ?? []);

	if (pairs.length === 0) {
		return (
			<p className="mx-10 my-8 text-sm text-stone-500">
				This idea has no transcript - it may have been imported (exports share the summary
				only).
			</p>
		);
	}

	return (
		<div className="mx-10 divide-y-2 divide-stone-200">
			{pairs.map((pair, index) => (
				<div
					className="grid grid-cols-1 gap-4 py-6 lg:grid-cols-3 lg:py-12 first:pt-2"
					key={`transcript-${index}`}
				>
					<div className="flex flex-col flex-shrink-0 min-w-0 mb-6 lg:pr-12 md:mb-0">
						<span
							dir="auto"
							className="text-lg font-semibold leading-6 text-black tracking-tight break-words"
						>
							{pair.question}
						</span>
					</div>
					<div className="lg:col-span-2 min-w-0">
						{/* pre-wrap: a typed answer keeps its line breaks and lists */}
						<p
							dir="auto"
							className="text-stone-500 text-sm whitespace-pre-wrap break-words"
						>
							{pair.answer ?? ""}
						</p>
					</div>
				</div>
			))}
		</div>
	);
}
