import { describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";

import ChatFeedbackMainSection from "./ChatFeedbackMainSection";

// counts renders of the document pane (the real one parses Markdown)
const documentRenders = vi.hoisted(() => ({ count: 0 }));
vi.mock("@components/global/ParentIdeaText", () => ({
	default: ({ content }: { content?: string | null }) => {
		documentRenders.count += 1;
		return <article>{content}</article>;
	}
}));

describe("ChatFeedbackMainSection", () => {
	it("does not re-render the idea document while the reply streams", () => {
		const parentIdea = { id: "p1", summary: "# A long document" };
		const section = (streamed: string) => (
			<ChatFeedbackMainSection
				showTranscript={false}
				setShowTranscript={() => {}}
				parentIdea={parentIdea}
				currConversation={[{ role: "assistant", content: "q1" }]}
				conversationState="sending message..."
				handleGetResult={() => {}}
				handleEarlyFinish={() => {}}
				isWrappingUp={false}
				minConversationLenForEnd={4}
			>
				<p>{streamed}</p>
			</ChatFeedbackMainSection>
		);
		const { rerender } = render(section("The"));
		expect(screen.getByRole("article")).toHaveTextContent("# A long document");
		// one re-render of the section per streamed token
		for (const streamed of ["The plan", "The plan is", "The plan is good"]) {
			rerender(section(streamed));
		}
		expect(screen.getByText("The plan is good")).toBeInTheDocument();
		expect(documentRenders.count).toBe(1);

		// a changed document does render
		rerender(
			<ChatFeedbackMainSection
				showTranscript={false}
				setShowTranscript={() => {}}
				parentIdea={{ id: "p1", summary: "# Edited" }}
				currConversation={[{ role: "assistant", content: "q1" }]}
				conversationState="sending message..."
				handleGetResult={() => {}}
				handleEarlyFinish={() => {}}
				isWrappingUp={false}
				minConversationLenForEnd={4}
			/>
		);
		expect(documentRenders.count).toBe(2);
	});
});
