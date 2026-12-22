import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, render, renderHook, screen, waitFor } from "@testing-library/react";
import { createElement } from "react";
import { invoke } from "@tauri-apps/api/core";

import { mockInvoke } from "@src/test/mock-tauri";
import type { ChatMessage } from "@src/types";
import {
	useDraftLoader,
	useIdeaPersistence,
	type IdeaPersistenceOptions
} from "./useIdeaPersistence";

const q1: ChatMessage = { role: "assistant", content: "q1" };
const a1: ChatMessage = { role: "user", content: "a1" };
const q2: ChatMessage = { role: "assistant", content: "q2" };
const a2: ChatMessage = { role: "user", content: "a2" };
const q3: ChatMessage = { role: "assistant", content: "q3" };

function options(overrides: Partial<IdeaPersistenceOptions> = {}): IdeaPersistenceOptions {
	return {
		chatType: "daily_intent",
		parentIdParam: null,
		dailyLogId: null,
		minLength: 2,
		onError: () => {},
		onFatalError: () => {},
		onParentIdea: () => {},
		...overrides
	};
}

function callsTo(command: string) {
	return vi.mocked(invoke).mock.calls.filter(([c]) => c === command);
}

describe("useIdeaPersistence", () => {
	beforeEach(() => {
		window.history.replaceState(null, "", "/chat");
	});
	afterEach(() => {
		vi.useRealTimers();
	});

	it("retries a failed idea creation on the next conversation change", async () => {
		let creates = 0;
		mockInvoke({
			create_idea: () => {
				creates++;
				if (creates === 1) throw new Error("db locked");
				return { id: "idea-1" };
			},
			update_idea: () => ({ id: "idea-1" })
		});
		const onError = vi.fn();
		const { result, rerender } = renderHook(
			({ conversation }) => useIdeaPersistence(conversation, "", options({ onError })),
			{ initialProps: { conversation: [q1, a1] } }
		);
		await waitFor(() => expect(onError).toHaveBeenCalledTimes(1));
		expect(result.current.ideaId).toBeUndefined();

		rerender({ conversation: [q1, a1, q2] });
		await waitFor(() => expect(result.current.ideaId).toBe("idea-1"));
		expect(creates).toBe(2);
	});

	it("creates on the first answer below the minimum and requestCreate retries a failure", async () => {
		let creates = 0;
		mockInvoke({
			create_idea: () => {
				creates++;
				if (creates === 1) throw new Error("db locked");
				return { id: "idea-1" };
			},
			update_idea: () => ({ id: "idea-1" })
		});
		const onError = vi.fn();
		// One answered exchange is enough even below a minimum of 4.
		const conversation = [q1, a1];
		const { result } = renderHook(() =>
			useIdeaPersistence(
				conversation,
				"",
				options({ minLength: 4, chatType: "original", onError })
			)
		);
		expect(result.current.readyToCreateIdea).toBe(true);
		await waitFor(() => expect(onError).toHaveBeenCalledTimes(1));
		expect(result.current.ideaId).toBeUndefined();

		// asking again retries the failed create
		act(() => result.current.requestCreate());
		await waitFor(() => expect(result.current.ideaId).toBe("idea-1"));
		expect(creates).toBe(2);
	});

	it("ignores empty and sentinel answers and waits for the daily log", async () => {
		mockInvoke({ create_idea: () => ({ id: "idea-1" }) });
		const { rerender, result } = renderHook(
			({ conversation, dailyLogId }) =>
				useIdeaPersistence(conversation, "", options({ dailyLogId })),
			{
				initialProps: {
					conversation: [
						q1,
						{ role: "user", content: "  " },
						{ role: "user", content: "Ask me a different question!" }
					] as ChatMessage[],
					dailyLogId: null as string | null | undefined
				}
			}
		);
		expect(callsTo("create_idea")).toHaveLength(0);
		rerender({ conversation: [q1, a1], dailyLogId: undefined });
		expect(callsTo("create_idea")).toHaveLength(0);
		expect(result.current.hasUnsavedChanges()).toBe(true);
		rerender({ conversation: [q1, a1], dailyLogId: "log-1" });
		await waitFor(() => expect(result.current.ideaId).toBe("idea-1"));
		expect(callsTo("create_idea")[0]![1]).toMatchObject({
			transcript: [q1, a1],
			logId: "log-1"
		});
	});

	it("creates the idea exactly once under StrictMode, even if the conversation moves on", async () => {
		let resolveCreate!: (v: { id: string }) => void;
		mockInvoke({
			create_idea: () => new Promise((res) => (resolveCreate = res)),
			update_idea: () => ({ id: "idea-1" })
		});
		const { result, rerender } = renderHook(
			({ conversation }) => useIdeaPersistence(conversation, "", options()),
			{ initialProps: { conversation: [q1, a1] }, reactStrictMode: true }
		);
		// a conversation change while the create is in flight must not
		// start a second one
		rerender({ conversation: [q1, a1, q2] });
		rerender({ conversation: [q1, a1, q2, a2] });
		await act(async () => {
			resolveCreate({ id: "idea-1" });
			await Promise.resolve();
		});
		await waitFor(() => expect(result.current.ideaId).toBe("idea-1"));
		expect(callsTo("create_idea")).toHaveLength(1);
	});

	it("waits for creation before navigating and rejects if creation fails", async () => {
		let rejectCreate!: (error: Error) => void;
		mockInvoke({
			create_idea: () =>
				new Promise((_resolve, reject) => {
					rejectCreate = reject;
				})
		});
		const conversation = [q1, a1];
		const { result } = renderHook(() => useIdeaPersistence(conversation, "", options()));
		expect(result.current.hasUnsavedChanges()).toBe(true);
		let settled = false;
		const idle = result.current.whenIdle().then(
			() => {
				settled = true;
			},
			() => {
				settled = true;
				throw new Error("not saved");
			}
		);
		await act(async () => {
			await Promise.resolve();
		});
		expect(settled).toBe(false);
		await act(async () => {
			rejectCreate(new Error("db locked"));
			await expect(idle).rejects.toThrow("not saved");
		});
		expect(result.current.hasUnsavedChanges()).toBe(true);
		expect(result.current.saveState).toBe("Autosave failed");
	});

	it("assigns the idea id without pushing a history entry", async () => {
		mockInvoke({
			create_idea: () => ({ id: "idea-1" }),
			update_idea: () => ({ id: "idea-1" })
		});
		const { result } = renderHook(
			({ conversation }) => useIdeaPersistence(conversation, "", options()),
			{ initialProps: { conversation: [q1, a1] as ChatMessage[] } }
		);
		const historyLengthBefore = window.history.length;
		await waitFor(() => expect(result.current.ideaId).toBe("idea-1"));
		expect(new URLSearchParams(window.location.search).get("id")).toBe("idea-1");
		// a pushed entry would make Back land on /chat with no id - a
		// brand-new session instead of the page the user came from
		expect(window.history.length).toBe(historyLengthBefore);
	});

	it("keeps the history entry's state when it writes the idea id into the URL", async () => {
		// the client router keeps its index and scroll position in the
		// entry's state and ignores Back/Forward to an entry without one
		window.history.replaceState({ index: 3, scrollX: 0, scrollY: 40 }, "", "/chat");
		mockInvoke({
			update_idea: () => ({ id: "idea-1" }),
			create_idea: () => ({ id: "idea-1" })
		});
		const { result } = renderHook(() => useIdeaPersistence([q1, a1], "", options()));
		await waitFor(() => expect(result.current.ideaId).toBe("idea-1"));
		expect(new URLSearchParams(window.location.search).get("id")).toBe("idea-1");
		expect(window.history.state).toEqual({ index: 3, scrollX: 0, scrollY: 40 });
	});

	it("links a daily log that was submitted while the create was in flight", async () => {
		let finish!: (value: { id: string }) => void;
		mockInvoke({
			create_idea: () => new Promise((resolve) => (finish = resolve)),
			link_idea_log: () => null
		});
		const conversation = [q1, a1];
		const { rerender } = renderHook(
			({ dailyLogId }: { dailyLogId: string | null }) =>
				useIdeaPersistence(conversation, "", options({ dailyLogId })),
			{ initialProps: { dailyLogId: null as string | null } }
		);
		expect(callsTo("create_idea")).toHaveLength(1);
		// the create went out without a log id; the log arrives now
		rerender({ dailyLogId: "log-1" });
		await act(async () => {
			finish({ id: "idea-1" });
		});
		expect(callsTo("link_idea_log")).toHaveLength(1);
		expect(callsTo("link_idea_log")[0]![1]).toMatchObject({
			ideaId: "idea-1",
			logId: "log-1"
		});
	});

	it("does not link again when the create already carried the log id", async () => {
		mockInvoke({
			update_idea: () => ({ id: "idea-1" }),
			create_idea: () => ({ id: "idea-1" }),
			link_idea_log: () => null
		});
		const { result } = renderHook(() =>
			useIdeaPersistence([q1, a1], "", options({ dailyLogId: "log-1" }))
		);
		await waitFor(() => expect(result.current.ideaId).toBe("idea-1"));
		expect(callsTo("link_idea_log")).toHaveLength(0);
	});

	describe("draft loading", () => {
		it("keeps messages the user added while the draft was loading", async () => {
			let finish!: (v: unknown) => void;
			mockInvoke({
				get_idea: () => new Promise((res) => (finish = res)),
				update_idea: () => ({ id: "draft-1" })
			});
			// a host that owns the conversation like ChatSection does
			const markPersisted = vi.fn();
			const onDraftRestored = vi.fn();
			const conversationRef: { current: ChatMessage[] } = { current: [] };
			const lengthRef: React.RefObject<number> = { current: 0 };
			function Host({ conversation }: { conversation: ChatMessage[] }) {
				conversationRef.current = conversation;
				lengthRef.current = conversation.length;
				const status = useDraftLoader("draft-1", null, {
					conversationLengthRef: lengthRef,
					fetchedParentRef: { current: null },
					createdIdeaIdRef: { current: null },
					setIdeaId: () => {},
					setCurrConversation: (next) => (conversationRef.current = next),
					markPersisted,
					onDraftRestored,
					onParentIdea: () => {},
					onFatalError: () => {}
				});
				return createElement("p", { "data-testid": "status" }, status);
			}
			const initial: ChatMessage[] = [q1];
			const { rerender } = render(createElement(Host, { conversation: initial }));
			expect(await screen.findByText("loading")).toBeInTheDocument();

			// the user's fresh exchange lands while get_idea is in flight
			const withAnswer = [q1, a1, q2];
			rerender(createElement(Host, { conversation: withAnswer }));

			// the saved transcript is longer than the mount snapshot:
			// adopting it would discard the fresh answer
			await act(async () => {
				finish({
					id: "draft-1",
					transcript: [q1, a1, q2, a2, q3]
				});
				await Promise.resolve();
			});
			expect(conversationRef.current).toBe(withAnswer);
			expect(onDraftRestored).not.toHaveBeenCalled();
			expect(markPersisted).toHaveBeenCalledWith([q1, a1, q2, a2, q3]);
			expect(screen.getByTestId("status")).toHaveTextContent("ready");
		});

		it("adopts an equally long saved transcript instead of rewriting it", async () => {
			let finish!: (v: unknown) => void;
			mockInvoke({ get_idea: () => new Promise((res) => (finish = res)) });
			const markPersisted = vi.fn();
			const onDraftRestored = vi.fn();
			const conversationRef: { current: ChatMessage[] } = { current: [q1, a1] };
			const lengthRef: React.RefObject<number> = { current: 2 };
			function Host() {
				const status = useDraftLoader("draft-1", null, {
					conversationLengthRef: lengthRef,
					fetchedParentRef: { current: null },
					createdIdeaIdRef: { current: null },
					setIdeaId: () => {},
					setCurrConversation: (next) => (conversationRef.current = next),
					markPersisted,
					onDraftRestored,
					onParentIdea: () => {},
					onFatalError: () => {}
				});
				return createElement("p", { "data-testid": "status" }, status);
			}
			render(createElement(Host));
			expect(await screen.findByText("loading")).toBeInTheDocument();

			const saved: ChatMessage[] = [q1, a1];
			await act(async () => {
				finish({ id: "draft-1", transcript: saved });
				await Promise.resolve();
			});
			expect(conversationRef.current).toEqual(saved);
			expect(onDraftRestored).toHaveBeenCalledWith("user");
			expect(markPersisted).toHaveBeenCalledWith(saved);
		});
	});

	describe("create completion handoff", () => {
		it("saves the newest transcript when creation resolves after unmount", async () => {
			let finish!: (value: { id: string }) => void;
			mockInvoke({
				create_idea: () => new Promise((resolve) => (finish = resolve)),
				update_idea: () => ({ id: "idea-1" })
			});
			const original = [q1, a1];
			const latest = [q1, a1, q2];
			const { rerender, unmount } = renderHook(
				({ conversation }) => useIdeaPersistence(conversation, "", options()),
				{ initialProps: { conversation: original } }
			);
			rerender({ conversation: latest });
			unmount();
			await act(async () => {
				finish({ id: "idea-1" });
			});
			const updates = callsTo("update_idea");
			expect(updates).toHaveLength(1);
			expect(updates[0]![1]).toMatchObject({ id: "idea-1", transcript: latest });
		});

		it("hands the newest transcript to the save queue without waiting for a render", async () => {
			vi.useFakeTimers();
			let resolveCreate!: (v: { id: string }) => void;
			mockInvoke({
				create_idea: () => new Promise((res) => (resolveCreate = res)),
				update_idea: () => ({ id: "idea-1" })
			});
			const { rerender } = renderHook(
				({ conversation }) => useIdeaPersistence(conversation, "", options()),
				{ initialProps: { conversation: [q1, a1] } }
			);
			rerender({ conversation: [q1, a1, q2] });
			await act(async () => {
				resolveCreate({ id: "idea-1" });
			});
			await act(() => vi.advanceTimersByTimeAsync(0));
			// saved immediately: no timer has run
			const updates = callsTo("update_idea");
			expect(updates).toHaveLength(1);
			expect((updates[0]![1] as { transcript: ChatMessage[] }).transcript).toEqual([
				q1,
				a1,
				q2
			]);
			await act(() => vi.advanceTimersByTimeAsync(500));
			// the autosave effect must not repeat that write
			expect(callsTo("update_idea")).toHaveLength(1);
		});

		it("shows 'Saved' when a queued duplicate finds its snapshot already stored", async () => {
			// What the create handoff runs into: the snapshot is being
			// written when the same snapshot is queued again (there by the
			// autosave effect re-running on the new idea id; here by a
			// retry, which takes the same path deterministically). The
			// first write leaves the label to the queued step, and that
			// step has nothing to write.
			vi.useFakeTimers();
			let landUpdate!: () => void;
			mockInvoke({
				update_idea: () => new Promise((res) => (landUpdate = () => res({ id: "idea-1" })))
			});
			const onSaved = vi.fn();
			const conversation = [q1, a1, q2];
			const { result } = renderHook(() =>
				useIdeaPersistence(
					conversation,
					"",
					options({ initialIdeaId: "idea-1", minLength: 2, onSaved })
				)
			);
			await act(() => vi.advanceTimersByTimeAsync(0));
			expect(callsTo("update_idea")).toHaveLength(1);
			expect(result.current.saveState).toBe("Saving...");

			act(() => result.current.retryAutosave());
			await act(async () => {
				landUpdate();
				await vi.advanceTimersByTimeAsync(0);
			});
			// one write, and the label does not hang on "Saving..."
			expect(callsTo("update_idea")).toHaveLength(1);
			expect(result.current.saveState).toBe("Saved");
			expect(onSaved).toHaveBeenCalled();
		});

		it("retries a rejected create once with the newest conversation and no duplicate writes", async () => {
			let creates = 0;
			mockInvoke({
				create_idea: () => {
					creates++;
					if (creates === 1) throw new Error("db locked");
					return { id: "idea-1" };
				},
				update_idea: () => ({ id: "idea-1" })
			});
			const onError = vi.fn();
			const { result, rerender } = renderHook(
				({ conversation }) => useIdeaPersistence(conversation, "", options({ onError })),
				{ initialProps: { conversation: [q1, a1] } }
			);
			await waitFor(() => expect(onError).toHaveBeenCalledTimes(1));
			expect(result.current.ideaId).toBeUndefined();

			rerender({ conversation: [q1, a1, q2] });
			await waitFor(() => expect(result.current.ideaId).toBe("idea-1"));
			expect(creates).toBe(2);
			// the retried create captured the newest conversation itself
			await act(async () => {});
			expect(callsTo("update_idea")).toHaveLength(0);
		});

		it("coalesces rapid edits while the post-create save is in flight", async () => {
			vi.useFakeTimers();
			let resolveCreate!: (v: { id: string }) => void;
			const pending: (() => void)[] = [];
			let inFlight = 0;
			let maxInFlight = 0;
			mockInvoke({
				create_idea: () => new Promise((res) => (resolveCreate = res)),
				update_idea: () =>
					new Promise((res) => {
						inFlight++;
						maxInFlight = Math.max(maxInFlight, inFlight);
						pending.push(() => {
							inFlight--;
							res({ id: "idea-1" });
						});
					})
			});
			const { rerender } = renderHook(
				({ conversation }) => useIdeaPersistence(conversation, "", options()),
				{ initialProps: { conversation: [q1, a1] } }
			);
			rerender({ conversation: [q1, a1, q2] });
			await act(async () => {
				resolveCreate({ id: "idea-1" });
			});
			await act(() => vi.advanceTimersByTimeAsync(0));
			// the newest transcript went straight into the serialized queue
			expect(pending).toHaveLength(1);

			rerender({ conversation: [q1, a1, q2, a2] });
			await act(() => vi.advanceTimersByTimeAsync(500));
			rerender({ conversation: [q1, a1, q2, a2, q3] });
			await act(() => vi.advanceTimersByTimeAsync(500));
			// one update in flight; the newer edits wait behind it
			expect(pending).toHaveLength(1);

			await act(async () => {
				pending.shift()!();
				await vi.advanceTimersByTimeAsync(500);
			});
			expect(maxInFlight).toBe(1);
			const updates = callsTo("update_idea");
			expect(updates).toHaveLength(2);
			expect((updates[1]![1] as { transcript: ChatMessage[] }).transcript).toEqual([
				q1,
				a1,
				q2,
				a2,
				q3
			]);
		});

		it("orders the summary save after the newest-transcript save handed off by the create", async () => {
			vi.useFakeTimers();
			let resolveCreate!: (v: { id: string }) => void;
			let releaseTranscriptSave!: () => void;
			const order: string[] = [];
			mockInvoke({
				create_idea: () => new Promise((res) => (resolveCreate = res)),
				update_idea: (args) => {
					const { result } = args as { result: string };
					if (!result) {
						return new Promise((res) => {
							releaseTranscriptSave = () => {
								order.push("transcript");
								res({ id: "idea-1" });
							};
						});
					}
					order.push("summary");
					return { id: "idea-1" };
				}
			});
			const { result, rerender } = renderHook(
				({ conversation }) => useIdeaPersistence(conversation, "", options()),
				{ initialProps: { conversation: [q1, a1] } }
			);
			rerender({ conversation: [q1, a1, q2] });
			await act(async () => {
				resolveCreate({ id: "idea-1" });
			});
			await act(() => vi.advanceTimersByTimeAsync(0));
			expect(order).toEqual([]);
			let summaryDone = false;
			void result.current.saveResult("idea-1", [q1, a1, q2], "# summary", null).then(() => {
				summaryDone = true;
			});
			await act(() => vi.advanceTimersByTimeAsync(0));
			// the summary waits for the in-flight transcript save
			expect(summaryDone).toBe(false);
			await act(async () => {
				releaseTranscriptSave();
				await vi.advanceTimersByTimeAsync(0);
			});
			expect(order).toEqual(["transcript", "summary"]);
			expect(summaryDone).toBe(true);
		});

		it("a late create completion after teardown does not touch history or a new session", async () => {
			let finish!: (value: { id: string }) => void;
			mockInvoke({
				create_idea: () => new Promise((resolve) => (finish = resolve)),
				update_idea: (args) => ({ id: (args as { id: string }).id })
			});
			const original = [q1, a1];
			const latest = [q1, a1, q2];
			const first = renderHook(
				({ conversation }) => useIdeaPersistence(conversation, "", options()),
				{ initialProps: { conversation: original } }
			);
			first.rerender({ conversation: latest });
			first.unmount();

			// a fresh session owns the same document now
			const second = renderHook(() =>
				useIdeaPersistence([q1], "", options({ initialIdeaId: "idea-b" }))
			);
			await act(async () => {
				finish({ id: "idea-a" });
			});
			// the dead session's newest transcript still reaches its idea row
			const updates = callsTo("update_idea");
			expect(updates).toHaveLength(1);
			expect(updates[0]![1]).toMatchObject({ id: "idea-a", transcript: latest });
			// but the obsolete callback must not rewrite the live URL
			expect(window.location.search).not.toContain("idea-a");
			expect(second.result.current.ideaId).toBe("idea-b");
		});
	});

	describe("autosave", () => {
		it("saves the person's message at once, not after a delay", async () => {
			// quitting from the Dock or logging out ends the app without
			// asking the page for its pending save
			vi.useFakeTimers();
			mockInvoke({ update_idea: () => ({ id: "idea-1" }) });
			const { rerender } = renderHook(
				({ conversation }) =>
					useIdeaPersistence(conversation, "", options({ initialIdeaId: "idea-1" })),
				{ initialProps: { conversation: [q1, a1, q2] as ChatMessage[] } }
			);
			await act(() => vi.advanceTimersByTimeAsync(0));
			vi.mocked(invoke).mockClear();

			rerender({ conversation: [q1, a1, q2, a2] });
			await act(() => vi.advanceTimersByTimeAsync(0));
			const updates = callsTo("update_idea");
			expect(updates).toHaveLength(1);
			expect(updates[0]![1]).toMatchObject({ transcript: [q1, a1, q2, a2] });
		});

		it("flushes a pending save on unmount instead of dropping it", async () => {
			vi.useFakeTimers();
			mockInvoke({ update_idea: () => ({ id: "idea-1" }) });
			const { rerender, unmount } = renderHook(
				({ conversation }) =>
					useIdeaPersistence(conversation, "", options({ initialIdeaId: "idea-1" })),
				{ initialProps: { conversation: [q1, a1] } }
			);
			await act(() => vi.advanceTimersByTimeAsync(500));
			vi.mocked(invoke).mockClear();

			rerender({ conversation: [q1, a1, q2] });
			// navigate away before the write could start
			unmount();
			await act(() => vi.advanceTimersByTimeAsync(0));
			const updates = callsTo("update_idea");
			expect(updates).toHaveLength(1);
			expect((updates[0]![1] as { transcript: ChatMessage[] }).transcript).toEqual([
				q1,
				a1,
				q2
			]);
		});

		it("flushes a pending save on pagehide", async () => {
			vi.useFakeTimers();
			mockInvoke({ update_idea: () => ({ id: "idea-1" }) });
			const { rerender } = renderHook(
				({ conversation }) =>
					useIdeaPersistence(conversation, "", options({ initialIdeaId: "idea-1" })),
				{ initialProps: { conversation: [q1, a1] } }
			);
			await act(() => vi.advanceTimersByTimeAsync(500));
			vi.mocked(invoke).mockClear();

			rerender({ conversation: [q1, a1, q2] });
			window.dispatchEvent(new Event("pagehide"));
			await act(() => vi.advanceTimersByTimeAsync(0));
			expect(callsTo("update_idea")).toHaveLength(1);
		});

		it("serializes writes: one update in flight, the latest conversation wins", async () => {
			vi.useFakeTimers();
			const pending: (() => void)[] = [];
			let inFlight = 0;
			let maxInFlight = 0;
			mockInvoke({
				update_idea: () =>
					new Promise((res) => {
						inFlight++;
						maxInFlight = Math.max(maxInFlight, inFlight);
						pending.push(() => {
							inFlight--;
							res({ id: "idea-1" });
						});
					})
			});
			const { rerender } = renderHook(
				({ conversation }) =>
					useIdeaPersistence(conversation, "", options({ initialIdeaId: "idea-1" })),
				{ initialProps: { conversation: [q1, a1] } }
			);
			await act(() => vi.advanceTimersByTimeAsync(500));
			expect(pending).toHaveLength(1);

			rerender({ conversation: [q1, a1, q2] });
			await act(() => vi.advanceTimersByTimeAsync(500));
			rerender({ conversation: [q1, a1, q2, a2] });
			await act(() => vi.advanceTimersByTimeAsync(500));
			// the first write is still in flight: nothing else may start
			expect(pending).toHaveLength(1);

			await act(async () => {
				pending.shift()!();
				await vi.advanceTimersByTimeAsync(0);
			});
			expect(maxInFlight).toBe(1);
			const updates = callsTo("update_idea");
			// intermediate state coalesced away; the latest one is written
			expect(updates).toHaveLength(2);
			expect((updates[1]![1] as { transcript: ChatMessage[] }).transcript).toEqual([
				q1,
				a1,
				q2,
				a2
			]);
			await act(async () => {
				pending.shift()!();
				await vi.advanceTimersByTimeAsync(500);
			});
			expect(callsTo("update_idea")).toHaveLength(2);
		});

		it("does not re-write the conversation that createIdea just saved", async () => {
			vi.useFakeTimers();
			mockInvoke({
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => ({ id: "idea-1" })
			});
			const conversation = [q1, a1];
			const { result } = renderHook(() => useIdeaPersistence(conversation, "", options()));
			await act(() => vi.advanceTimersByTimeAsync(0));
			expect(result.current.ideaId).toBe("idea-1");
			await act(() => vi.advanceTimersByTimeAsync(1000));
			expect(callsTo("create_idea")).toHaveLength(1);
			expect(callsTo("update_idea")).toHaveLength(0);
		});

		it("does not write back a conversation marked as already persisted", async () => {
			vi.useFakeTimers();
			mockInvoke({ update_idea: () => ({ id: "idea-1" }) });
			const loaded = [q1, a1, q2, a2];
			const { result, rerender } = renderHook(
				({ conversation }) =>
					useIdeaPersistence(conversation, "", options({ initialIdeaId: "idea-1" })),
				{ initialProps: { conversation: [q1] } }
			);
			act(() => result.current.markPersisted(loaded));
			rerender({ conversation: loaded });
			await act(() => vi.advanceTimersByTimeAsync(1000));
			expect(callsTo("update_idea")).toHaveLength(0);
		});

		it("orders the final result save after an in-flight autosave", async () => {
			vi.useFakeTimers();
			const order: string[] = [];
			let releaseAutosave!: () => void;
			mockInvoke({
				update_idea: (args) => {
					const { result } = args as { result: string };
					if (!result) {
						return new Promise((res) => {
							releaseAutosave = () => {
								order.push("autosave");
								res({ id: "idea-1" });
							};
						});
					}
					order.push("final");
					return { id: "idea-1" };
				}
			});
			const { result } = renderHook(() =>
				useIdeaPersistence([q1, a1], "", options({ initialIdeaId: "idea-1" }))
			);
			await act(() => vi.advanceTimersByTimeAsync(500));
			let finalDone = false;
			void result.current.saveResult("idea-1", [q1, a1], "# summary", null).then(() => {
				finalDone = true;
			});
			await act(() => vi.advanceTimersByTimeAsync(0));
			expect(finalDone).toBe(false);
			await act(async () => {
				releaseAutosave();
				await vi.advanceTimersByTimeAsync(0);
			});
			expect(order).toEqual(["autosave", "final"]);
			expect(finalDone).toBe(true);
		});

		it("counts the summary as unsaved while its save runs and after it failed", async () => {
			let attempt = 0;
			let land!: (outcome: "ok" | "fail") => void;
			mockInvoke({
				update_idea: (args) => {
					// the transcript autosave lands at once; the summary
					// save is held for the test to settle
					if (!(args as { result?: string }).result) return { id: "idea-1" };
					attempt += 1;
					return new Promise((res, rej) => {
						land = (outcome) =>
							outcome === "ok" ? res({ id: "idea-1" }) : rej(new Error("disk full"));
					});
				}
			});
			const conversation = [q1, a1, q2];
			const { result } = renderHook(() =>
				useIdeaPersistence(conversation, "", options({ initialIdeaId: "idea-1" }))
			);
			await act(() => result.current.whenIdle());
			expect(result.current.hasUnsavedChanges()).toBe(false);

			let failed = false;
			result.current.saveResult("idea-1", conversation, "# summary", null).catch(() => {
				failed = true;
			});
			await waitFor(() => expect(attempt).toBe(1));
			// in flight: the only copy is in memory
			expect(result.current.hasUnsavedChanges()).toBe(true);
			await act(async () => {
				land("fail");
			});
			await waitFor(() => expect(failed).toBe(true));
			// failed: still the only copy - leaving now would lose it
			expect(result.current.hasUnsavedChanges()).toBe(true);
			await expect(result.current.whenIdle()).rejects.toThrow();

			// the retry stores it
			const retry = result.current.saveResult("idea-1", conversation, "# summary", null);
			await waitFor(() => expect(attempt).toBe(2));
			await act(async () => {
				land("ok");
				await retry;
			});
			expect(result.current.hasUnsavedChanges()).toBe(false);
			await expect(result.current.whenIdle()).resolves.toBeUndefined();
		});

		it("finishes only the conversation it last stored, and never writes over a newer one", async () => {
			vi.useFakeTimers();
			const writes: Record<string, unknown>[] = [];
			let refuse = false;
			mockInvoke({
				update_idea: (args) => {
					writes.push(args as Record<string, unknown>);
					if (refuse)
						throw "This conversation changed while its summary was being written.";
					return { id: "idea-1" };
				}
			});
			const { result, rerender, unmount } = renderHook(
				({ conversation }) =>
					useIdeaPersistence(conversation, "", options({ initialIdeaId: "idea-1" })),
				{ initialProps: { conversation: [q1, a1, q2] as ChatMessage[] } }
			);
			await act(() => vi.advanceTimersByTimeAsync(0));
			expect(writes).toHaveLength(1);
			expect(writes[0]).not.toHaveProperty("expectedTranscript");

			// one more answer, not autosaved yet, goes along with the summary
			const latest = [q1, a1, q2, a2];
			rerender({ conversation: latest });
			refuse = true;
			await act(async () => {
				await expect(
					result.current.saveResult("idea-1", latest, "# summary", null)
				).rejects.toMatch(/changed/);
			});
			expect(writes[1]).toMatchObject({
				transcript: latest,
				expectedTranscript: [q1, a1, q2]
			});
			// the refused conversation is not stored another way on the way out
			unmount();
			await act(() => vi.advanceTimersByTimeAsync(1000));
			expect(writes).toHaveLength(2);
		});

		it("keeps the transcript recoverable when the summary save that carried it fails", async () => {
			vi.useFakeTimers();
			const writes: { result?: string; transcript: ChatMessage[] }[] = [];
			mockInvoke({
				update_idea: (args) => {
					const write = args as { result?: string; transcript: ChatMessage[] };
					writes.push(write);
					if (write.result) throw "disk full";
					return { id: "idea-1" };
				}
			});
			const conversation = [q1, a1];
			const { result, unmount } = renderHook(() =>
				useIdeaPersistence(conversation, "", options({ initialIdeaId: "idea-1" }))
			);
			// the transcript's own save has not started yet when the
			// summary save takes it along - and fails
			await act(async () => {
				await result.current
					.saveResult("idea-1", conversation, "# summary", null)
					.catch(() => {});
			});
			expect(writes).toHaveLength(1);
			// leaving flushes the transcript on its own
			unmount();
			await act(() => vi.advanceTimersByTimeAsync(0));
			expect(writes).toHaveLength(2);
			expect(writes[1]!.result).toBeFalsy();
			expect(writes[1]!.transcript).toEqual(conversation);
		});
	});
});
