import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";
import { cleanStores } from "nanostores";

import { mockInvoke } from "@src/test/mock-tauri";
import { $aiStatus } from "@components/global/aiStatusStore";
import ChatApp from "./ChatApp";

// Rive needs a canvas + WASM runtime that jsdom doesn't have
vi.mock("@components/global/RivePencil", () => ({ default: () => null }));

const parent = {
	id: "party",
	title: "Idea for a Surprise Birthday Party",
	result: "# Idea for a Surprise Birthday Party\n\n## Plan\nkeep it secret",
	type: "original",
	created_at: "2026-09-01T10:00:00"
};

const draftTranscript = [
	{ role: "assistant", content: "What do you think of the idea?" },
	{ role: "user", content: "invite the neighbours" },
	{ role: "assistant", content: "Who else should come?" }
];

/** an unfinished feedback chat as get_idea returns it */
const feedbackDraft = {
	id: "fb-draft",
	title: "",
	result: "",
	type: "feedback",
	created_at: "2026-09-03T10:00:00",
	transcript: draftTranscript,
	parent_idea: parent
};

function calls(command: string) {
	return vi.mocked(invoke).mock.calls.filter(([c]) => c === command);
}

describe("ChatApp resuming a feedback draft", () => {
	beforeEach(() => {
		// the recorder's persisted input mode must not leak between tests
		localStorage.clear();
	});
	afterEach(() => {
		window.history.replaceState(null, "", "/");
		cleanup();
		cleanStores($aiStatus);
	});

	it("loads the draft into a feedback chat and keeps saving to the same draft", async () => {
		window.history.replaceState(null, "", "/chat?parentId=party&id=fb-draft");
		mockInvoke({
			get_runtime_status: () => ({ llm: { state: "ready" }, stt: { state: "ready" } }),
			get_idea: (args) => {
				const { ideaId } = args as { ideaId: string };
				if (ideaId === "fb-draft") return feedbackDraft;
				if (ideaId === "party") return parent;
				throw new Error(`idea ${ideaId} not found`);
			},
			generate_streaming_response: () => ({ response: "And the cake?" }),
			update_idea: (args) => ({ id: (args as { id: string }).id })
		});
		render(<ChatApp />);

		// the feedback layout, showing the restored conversation
		expect(await screen.findByText("Let's take this idea even further!")).toBeInTheDocument();
		expect(await screen.findByText("Who else should come?")).toBeInTheDocument();

		const user = userEvent.setup();
		await user.click(screen.getByText("Type instead"));
		await user.type(screen.getByLabelText("Type your response"), "my aunt{Enter}");
		expect(await screen.findByText("And the cake?")).toBeInTheDocument();

		// the coach got the whole resumed conversation as a feedback chat
		// on the parent idea
		const generateArgs = calls("generate_streaming_response")[0]![1] as {
			chatType: string;
			reactTo: string;
			messages: { content: string }[];
		};
		expect(generateArgs.chatType).toBe("feedback");
		expect(generateArgs.reactTo).toBe(parent.result);
		expect(generateArgs.messages.map((m) => m.content)).toEqual([
			...draftTranscript.map((m) => m.content),
			"my aunt"
		]);

		// later saves update the same draft row; no new idea is created
		await waitFor(() => expect(calls("update_idea").length).toBeGreaterThan(0));
		for (const [, args] of calls("update_idea")) {
			expect(args).toMatchObject({ id: "fb-draft" });
		}
		const lastSave = calls("update_idea").at(-1)![1] as {
			transcript: { content: string }[];
		};
		expect(lastSave.transcript.map((m) => m.content)).toEqual([
			...draftTranscript.map((m) => m.content),
			"my aunt",
			"And the cake?"
		]);
		expect(calls("create_idea")).toHaveLength(0);
		expect(new URLSearchParams(window.location.search).get("id")).toBe("fb-draft");
	});
});

describe("continuation draft routing", () => {
	beforeEach(() => localStorage.clear());
	afterEach(() => {
		window.history.replaceState(null, "", "/");
		cleanup();
		cleanStores($aiStatus);
	});
	it("starts an explicitly selected continuation on its parent", async () => {
		window.history.replaceState(null, "", "/chat?mode=continuation&parentId=party");
		mockInvoke({
			get_runtime_status: () => ({ llm: { state: "ready" }, stt: { state: "ready" } }),
			get_idea: () => parent,
			generate_streaming_response: () => ({ response: "What next?" }),
			create_idea: () => ({ id: "new-continuation" }),
			update_idea: () => ({ id: "new-continuation" })
		});
		render(<ChatApp />);
		expect(
			await screen.findByText("What would you like to explore further about your idea?")
		).toBeInTheDocument();
		const user = userEvent.setup();
		const typeInstead = screen.queryByText("Type instead");
		if (typeInstead) await user.click(typeInstead);
		await user.type(screen.getByLabelText("Type your response"), "Explore the plan{Enter}");
		expect(await screen.findByText("What next?")).toBeInTheDocument();
		expect(calls("generate_streaming_response").at(-1)?.[1]).toMatchObject({
			chatType: "continuation",
			reactTo: parent.result
		});
	});
	it("restores the parent of a continuation draft opened from the library card", async () => {
		window.history.replaceState(null, "", "/chat?mode=continuation&id=continued");
		mockInvoke({
			get_runtime_status: () => ({ llm: { state: "ready" }, stt: { state: "ready" } }),
			get_idea: (args) =>
				(args as { ideaId: string }).ideaId === "continued"
					? { ...feedbackDraft, id: "continued", type: "continuation" }
					: parent,
			generate_streaming_response: () => ({ response: "What next?" }),
			update_idea: () => ({ id: "continued" })
		});
		render(<ChatApp />);
		expect(await screen.findByText("Who else should come?")).toBeInTheDocument();
		const user = userEvent.setup();
		const typeInstead = screen.queryByText("Type instead");
		if (typeInstead) await user.click(typeInstead);
		await user.type(screen.getByLabelText("Type your response"), "More ideas{Enter}");
		await screen.findByText("What next?");
		expect(calls("generate_streaming_response").at(-1)?.[1]).toMatchObject({
			chatType: "continuation",
			reactTo: parent.result
		});
	});
});

describe("draft link lookups", () => {
	beforeEach(() => localStorage.clear());
	afterEach(() => {
		window.history.replaceState(null, "", "/");
		cleanup();
		cleanStores($aiStatus);
	});
	it("reports a continuation draft that can't be loaded instead of a missing parent", async () => {
		window.history.replaceState(null, "", "/chat?mode=continuation&id=gone");
		mockInvoke({
			get_runtime_status: () => ({ llm: { state: "ready" }, stt: { state: "ready" } }),
			get_idea: () => {
				throw new Error("idea gone not found");
			}
		});
		render(<ChatApp />);
		expect(await screen.findByText("Draft idea not found")).toBeInTheDocument();
		expect(screen.queryByText(/has no parent idea/)).not.toBeInTheDocument();
	});
	it("fetches a plain draft only once", async () => {
		window.history.replaceState(null, "", "/chat?parentId=party&id=fb-draft");
		mockInvoke({
			get_runtime_status: () => ({ llm: { state: "ready" }, stt: { state: "ready" } }),
			get_idea: (args) =>
				(args as { ideaId: string }).ideaId === "fb-draft" ? feedbackDraft : parent
		});
		render(<ChatApp />);
		expect(await screen.findByText("Who else should come?")).toBeInTheDocument();
		const draftFetches = calls("get_idea").filter(
			([, args]) => (args as { ideaId: string }).ideaId === "fb-draft"
		);
		expect(draftFetches).toHaveLength(1);
	});
});

describe("a draft opened by its id alone", () => {
	beforeEach(() => localStorage.clear());
	afterEach(() => {
		window.history.replaceState(null, "", "/");
		cleanup();
		cleanStores($aiStatus);
	});

	it("resumes a daily-intent draft as a daily intent, not as an ordinary story", async () => {
		// the library grid links every non-feedback draft as /chat?id=
		window.history.replaceState(null, "", "/chat?id=intent-draft");
		mockInvoke({
			get_runtime_status: () => ({ llm: { state: "ready" }, stt: { state: "ready" } }),
			get_idea: () => ({
				id: "intent-draft",
				type: "daily_intent",
				transcript: [
					{ role: "assistant", content: "Walk me through your day." },
					{ role: "user", content: "so far so good" },
					{ role: "assistant", content: "What is next?" }
				]
			}),
			generate_streaming_response: () => ({ response: "And after that?" }),
			update_idea: () => ({ id: "intent-draft" })
		});
		render(<ChatApp />);
		expect(await screen.findByText("What is next?")).toBeInTheDocument();
		const user = userEvent.setup();
		await user.click(screen.getByText("Type instead"));
		await user.type(screen.getByLabelText("Type your response"), "a walk{Enter}");
		await screen.findByText("And after that?");
		expect(calls("generate_streaming_response").at(-1)?.[1]).toMatchObject({
			chatType: "daily_intent"
		});
	});
});

describe("ChatApp daily intent log handling", () => {
	beforeEach(() => {
		localStorage.clear();
	});
	afterEach(() => {
		window.history.replaceState(null, "", "/");
		cleanup();
		cleanStores($aiStatus);
	});

	function mockDaily(handlers: Record<string, (args: unknown) => unknown> = {}) {
		mockInvoke({
			get_runtime_status: () => ({ llm: { state: "ready" }, stt: { state: "ready" } }),
			get_log_questions: () => ({
				log: [{ id: 1, text: "How did today feel?", label: "mood" }]
			}),
			submit_log: () => ({ id: "log-1" }),
			create_idea: () => ({ id: "idea-1" }),
			update_idea: (args) => ({ id: (args as { id: string }).id }),
			generate_streaming_response: () => ({ response: "and then?" }),
			...handlers
		});
	}

	it("blocks the mic and the create while today's status is unknown", async () => {
		let resolveStatus!: (v: unknown) => void;
		mockDaily({
			get_daily_status: () => new Promise((res) => (resolveStatus = res))
		});
		window.history.replaceState(null, "", "/chat?dailyIntent=true");
		render(<ChatApp />);

		// the input waits for the daily status, and no idea is created.
		// A wait that is over in a moment does not switch the recorder
		// to typing: the mic stays, with the reason under it
		expect(await screen.findByText("Loading today's status…")).toBeInTheDocument();
		expect(screen.queryByLabelText("Type your response")).not.toBeInTheDocument();
		await userEvent.click(screen.getByText("Type instead"));
		// typing stays possible; sending waits
		expect(screen.getByRole("button", { name: "Send message" })).toHaveAttribute(
			"aria-disabled",
			"true"
		);

		await act(async () => {
			resolveStatus({ log_id: "log-9", streak: 1 });
			await Promise.resolve();
		});
		// the status arrived: the lock note is gone, a typed message can
		// be sent, and the modal stays closed
		await waitFor(() =>
			expect(screen.queryByText("Loading today's status…")).not.toBeInTheDocument()
		);
		await userEvent.type(screen.getByLabelText("Type your response"), "planned day");
		expect(screen.getByRole("button", { name: "Send message" })).not.toHaveAttribute(
			"aria-disabled",
			"true"
		);
		expect(screen.queryByText(/daily log isn.t filled in/)).not.toBeInTheDocument();
	});

	it("offers filling in today's log after the modal was dismissed", async () => {
		mockDaily({
			get_daily_status: () => ({ log_id: null, streak: 0 })
		});
		window.history.replaceState(null, "", "/chat?dailyIntent=true");
		render(<ChatApp />);

		// no log today: the modal opens; Escape dismisses it (dispatch
		// the cancel event the browser synthesizes for a top-layer
		// dialog; jsdom does not do that translation)
		expect(await screen.findByRole("dialog", { name: "Daily Intent Log" })).toBeInTheDocument();
		await act(async () => {
			screen
				.getByRole("dialog", { name: "Daily Intent Log" })
				.dispatchEvent(new Event("cancel", { cancelable: true }));
		});

		// the persistent strip replaces the silently-unlinked session
		const strip = await screen.findByText(/daily log isn.t filled in yet/i);
		expect(strip.closest("[role='status']")).toBeInTheDocument();
		expect(calls("create_idea")).toHaveLength(0);

		// "Fill it in" reopens the modal
		await userEvent.click(screen.getByRole("button", { name: "Fill it in" }));
		expect(await screen.findByRole("dialog", { name: "Daily Intent Log" })).toBeInTheDocument();
	});

	it("links the session's idea when the log is submitted after it exists", async () => {
		mockDaily({
			link_idea_log: () => null,
			get_daily_status: () => ({ log_id: null, streak: 0 }),
			get_idea: () => ({
				id: "idea-1",
				transcript: [
					{ role: "assistant", content: "Walk me through your day." },
					{ role: "user", content: "so far so good" }
				]
			})
		});
		window.history.replaceState(null, "", "/chat?dailyIntent=true&id=idea-1");
		render(<ChatApp />);

		// no log today: the modal opens first, dismiss it to reach the
		// strip (cancel = the browser's Escape for a top-layer dialog)
		expect(await screen.findByRole("dialog", { name: "Daily Intent Log" })).toBeInTheDocument();
		await act(async () => {
			screen
				.getByRole("dialog", { name: "Daily Intent Log" })
				.dispatchEvent(new Event("cancel", { cancelable: true }));
		});
		expect(await screen.findByText(/daily log isn.t filled in yet/i)).toBeInTheDocument();
		// fill the log in from the strip
		await userEvent.click(screen.getByRole("button", { name: "Fill it in" }));
		const submit = await screen.findByRole("button", { name: "Submit" });
		await userEvent.click(submit);

		await waitFor(() => expect(calls("link_idea_log")).toHaveLength(1));
		expect(calls("link_idea_log")[0]![1]).toMatchObject({
			ideaId: "idea-1",
			logId: "log-1"
		});
	});

	it("does not claim the session won't count without the log", async () => {
		mockDaily({ get_daily_status: () => ({ log_id: null, streak: 0 }) });
		window.history.replaceState(null, "", "/chat?dailyIntent=true");
		render(<ChatApp />);
		await act(async () => {
			(await screen.findByRole("dialog", { name: "Daily Intent Log" })).dispatchEvent(
				new Event("cancel", { cancelable: true })
			);
		});
		// the day counts as soon as the session's idea exists
		const strip = await screen.findByText(/daily log isn.t filled in yet/i);
		expect(strip).not.toHaveTextContent(/streak/i);
	});

	it("says so, with a retry, when the submitted log can't be linked", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		let failLink = true;
		mockDaily({
			get_daily_status: () => ({ log_id: null, streak: 0 }),
			get_idea: () => ({
				id: "idea-1",
				transcript: [
					{ role: "assistant", content: "Walk me through your day." },
					{ role: "user", content: "so far so good" },
					{ role: "assistant", content: "What is next?" }
				]
			}),
			link_idea_log: () => {
				if (failLink) throw "database is locked";
				return null;
			}
		});
		window.history.replaceState(null, "", "/chat?dailyIntent=true&id=idea-1");
		render(<ChatApp />);
		await userEvent.click(await screen.findByRole("button", { name: "Submit" }));

		const alert = await screen.findByText(/couldn.t be linked to this session/);
		expect(alert.closest("[role='alert']")).toBeInTheDocument();
		failLink = false;
		await userEvent.click(screen.getByRole("button", { name: "Try again" }));
		await waitFor(() => expect(calls("link_idea_log")).toHaveLength(2));
		await waitFor(() =>
			expect(screen.queryByText(/couldn.t be linked to this session/)).not.toBeInTheDocument()
		);
		vi.mocked(console.error).mockRestore();
	});

	it("keeps the running chat when a late status retry reports its own idea", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		let statusReads = 0;
		mockDaily({
			get_daily_status: () => {
				statusReads += 1;
				if (statusReads === 1) throw "database is locked";
				// by now the session's own idea is today's intent
				return { log_id: "log-9", streak: 1, intent_idea_id: "idea-1" };
			},
			get_idea: () => {
				throw new Error("the running chat must not be reloaded");
			}
		});
		window.history.replaceState(null, "", "/chat?dailyIntent=true");
		render(<ChatApp />);
		expect(
			await screen.findByText(/Couldn.t load today.s daily intent status/)
		).toBeInTheDocument();

		// the user keeps talking: the idea is created by this session
		const user = userEvent.setup();
		await user.click(screen.getByText("Type instead"));
		const box = screen.getByLabelText("Type your response");
		await user.type(box, "a calm day{Enter}");
		expect(await screen.findByText("and then?")).toBeInTheDocument();
		await waitFor(() =>
			expect(new URLSearchParams(window.location.search).get("id")).toBe("idea-1")
		);
		await user.type(box, "half a thought");

		await user.click(screen.getByRole("button", { name: "Try again" }));
		await waitFor(() => expect(statusReads).toBe(2));
		await waitFor(() =>
			expect(
				screen.queryByText(/Couldn.t load today.s daily intent status/)
			).not.toBeInTheDocument()
		);
		// same chat instance: the reply, the composer text, no reload
		expect(screen.getByText("and then?")).toBeInTheDocument();
		expect(screen.getByLabelText("Type your response")).toHaveValue("half a thought");
		expect(calls("get_idea")).toHaveLength(0);
		expect(screen.queryByText("Draft idea not found")).not.toBeInTheDocument();
		vi.mocked(console.error).mockRestore();
	});

	it("does not swap the chat under a first answer that is being recorded", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		let statusReads = 0;
		mockDaily({
			get_daily_status: () => {
				statusReads += 1;
				if (statusReads === 1) throw "database is locked";
				return { log_id: "log-9", streak: 1, intent_idea_id: "other-draft" };
			},
			start_voice_capture: () => null,
			stop_and_transcribe: () => ({ transcript: "a spoken answer" }),
			get_idea: () => ({ id: "other-draft", transcript: [] })
		});
		window.history.replaceState(null, "", "/chat?dailyIntent=true");
		render(<ChatApp />);
		await screen.findByText(/Couldn.t load today.s daily intent status/);
		const user = userEvent.setup();
		await user.click(await screen.findByRole("button", { name: "Start recording" }));
		const stop = await screen.findByRole("button", { name: "Stop recording" });

		await user.click(screen.getByRole("button", { name: "Try again" }));
		await waitFor(() => expect(statusReads).toBe(2));
		await act(async () => {
			await Promise.resolve();
		});
		expect(calls("get_idea")).toHaveLength(0);
		expect(stop).toBeInTheDocument();
		await user.click(stop);
		expect(await screen.findByText("and then?")).toBeInTheDocument();
		vi.mocked(console.error).mockRestore();
	});

	it("offers a working retry when linking after an in-flight create fails", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		let finishCreate!: (v: unknown) => void;
		let failLink = true;
		mockDaily({
			get_daily_status: () => ({ log_id: null, streak: 0 }),
			create_idea: () => new Promise((res) => (finishCreate = res)),
			link_idea_log: () => {
				if (failLink) throw "database is locked";
				return null;
			}
		});
		window.history.replaceState(null, "", "/chat?dailyIntent=true");
		render(<ChatApp />);
		const modal = await screen.findByRole("dialog", { name: "Daily Intent Log" });
		await act(async () => {
			modal.dispatchEvent(new Event("cancel", { cancelable: true }));
		});
		const user = userEvent.setup();
		await user.click(screen.getByText("Type instead"));
		await user.type(screen.getByLabelText("Type your response"), "a calm day{Enter}");
		await waitFor(() => expect(calls("create_idea")).toHaveLength(1));
		await user.click(screen.getByRole("button", { name: "Fill it in" }));
		await user.click(await screen.findByRole("button", { name: "Submit" }));
		await waitFor(() =>
			expect(screen.queryByRole("dialog", { name: "Daily Intent Log" })).toBeNull()
		);
		expect(calls("link_idea_log")).toHaveLength(0);

		await act(async () => finishCreate({ id: "idea-1" }));
		// the transcript is saved, and that does not hide the failed link
		expect(await screen.findByText("Saved")).toBeInTheDocument();
		expect(screen.getByText(/couldn.t be linked to this session/)).toBeInTheDocument();
		failLink = false;
		await user.click(screen.getByRole("button", { name: "Try again" }));
		await waitFor(() => expect(calls("link_idea_log")).toHaveLength(2));
		expect(calls("link_idea_log")[1]![1]).toMatchObject({ ideaId: "idea-1", logId: "log-1" });
		await waitFor(() =>
			expect(screen.queryByText(/couldn.t be linked/)).not.toBeInTheDocument()
		);
		vi.mocked(console.error).mockRestore();
	});
});
