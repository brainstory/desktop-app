import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, cleanup, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";

import { cleanStores } from "nanostores";
import { mockInvoke } from "@src/test/mock-tauri";
import { $aiStatus } from "@components/global/aiStatusStore";
import { StrictMode } from "react";
import { ChatSection } from "./ChatSection";

// Rive needs a canvas + WASM runtime that jsdom doesn't have
vi.mock("@components/global/RivePencil", () => ({ default: () => null }));

const readyStatus = { llm: { state: "ready" }, stt: { state: "ready" } };

/** mockInvoke with a ready AI runtime unless the test overrides it */
function mockChat(handlers: Record<string, (args: unknown) => unknown>) {
	mockInvoke({ get_runtime_status: () => readyStatus, ...handlers });
}

function setUrl(search: string) {
	window.history.replaceState(null, "", `/chat${search}`);
}

/** Type + send a message in the text composer (voice is not exercisable here). */
async function sendTyped(text: string) {
	const user = userEvent.setup();
	await user.click(screen.getByText("Type instead"));
	const box = screen.getByLabelText("Type your response");
	await user.type(box, text);
	await user.keyboard("{Enter}");
	return box;
}

describe("ChatSection", () => {
	beforeEach(() => {
		setUrl("");
		// the recorder's persisted input mode must not leak between tests
		localStorage.clear();
	});
	afterEach(() => {
		setUrl("");
		vi.useRealTimers();
		// unmount first: a still-mounted consumer would re-seed the store
		// right after cleanStores resets it
		cleanup();
		cleanStores($aiStatus);
	});

	it("shows the draft-not-found error section when the draft can't be loaded", async () => {
		setUrl("?id=missing");
		mockChat({
			get_idea: () => {
				throw new Error("idea not found");
			}
		});
		render(<ChatSection draftId="missing" conversationEndCallbacks={() => {}} />);
		expect(await screen.findByText("Draft idea not found")).toBeInTheDocument();
		expect(screen.queryByText(/__DRAFT_NOT_FOUND__/)).not.toBeInTheDocument();
	});

	it("shows 'Idea not found' when the idea to give feedback on is gone", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		mockChat({
			get_idea: () => {
				throw new Error("idea not found");
			}
		});
		render(
			<ChatSection
				chatType="feedback"
				parentIdParam="gone"
				conversationEndCallbacks={() => {}}
			/>
		);
		expect(await screen.findByText("Idea not found")).toBeInTheDocument();
		expect(screen.queryByText(/Shared idea/)).not.toBeInTheDocument();
		vi.mocked(console.error).mockRestore();
	});

	it("locks the input while a saved draft is being restored", async () => {
		let finish!: (v: unknown) => void;
		mockChat({
			get_idea: () => new Promise((res) => (finish = res))
		});
		setUrl("?id=draft-1");
		render(<ChatSection draftId="draft-1" conversationEndCallbacks={() => {}} />);

		// while the draft loads the input waits behind a status line; the
		// wait is short, so the recorder does not switch to typing
		const mentions = await screen.findAllByText("Restoring your draft…");
		expect(mentions.some((el) => el.getAttribute("role") === "status")).toBe(true);
		expect(screen.queryByLabelText("Type your response")).not.toBeInTheDocument();
		// typing stays possible; sending waits
		await userEvent.click(screen.getByText("Type instead"));
		expect(screen.getByRole("button", { name: "Send message" })).toHaveAttribute(
			"aria-disabled",
			"true"
		);
		expect(screen.getAllByText("Restoring your draft…").length).toBeGreaterThan(0);

		await act(async () => {
			finish({
				id: "draft-1",
				transcript: [
					{ role: "assistant", content: "q1" },
					{ role: "user", content: "a1" },
					{ role: "assistant", content: "q2" }
				]
			});
			await Promise.resolve();
		});
		// the draft arrived: the restored question shows and input opens
		expect(await screen.findByText("q2")).toBeInTheDocument();
		expect(screen.queryAllByText("Restoring your draft…")).toHaveLength(0);
		await userEvent.type(screen.getByLabelText("Type your response"), "new answer");
		expect(screen.getByRole("button", { name: "Send message" })).not.toHaveAttribute(
			"aria-disabled",
			"true"
		);
	});

	it("does not write a freshly loaded draft straight back to the database", async () => {
		vi.useFakeTimers({ shouldAdvanceTime: true });
		setUrl("?id=draft-1");
		mockChat({
			get_idea: () => ({
				id: "draft-1",
				transcript: [
					{ role: "assistant", content: "q1" },
					{ role: "user", content: "a1" },
					{ role: "assistant", content: "q2" },
					{ role: "user", content: "a2" },
					{ role: "assistant", content: "q3" }
				]
			}),
			update_idea: () => ({ id: "draft-1" })
		});
		render(<ChatSection draftId="draft-1" conversationEndCallbacks={() => {}} />);
		expect(await screen.findByText("q3")).toBeInTheDocument();
		await act(() => vi.advanceTimersByTimeAsync(1000));
		expect(vi.mocked(invoke).mock.calls.filter(([c]) => c === "update_idea")).toHaveLength(0);
	});

	describe("text composer", () => {
		it("clears the composer once the coach answered", async () => {
			mockChat({
				update_idea: () => ({ id: "idea-1" }),
				create_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: () => ({ response: "tell me more" })
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			const box = await sendTyped("my idea");
			expect(await screen.findByText("tell me more")).toBeInTheDocument();
			await waitFor(() => expect(box).toHaveValue(""));
		});

		it("keeps the typed text when the message was flagged by moderation", async () => {
			mockChat({
				update_idea: () => ({ id: "idea-1" }),
				create_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: () => {
					throw "moderation: the AI provider flagged this message";
				}
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			const box = await sendTyped("something flagged");
			expect(await screen.findByText(/flagged as inappropriate/)).toBeInTheDocument();
			expect(box).toHaveValue("something flagged");
		});

		it("locks the composer while the coach is answering (no duplicate sends)", async () => {
			let answer!: (v: unknown) => void;
			mockChat({
				update_idea: () => ({ id: "idea-1" }),
				create_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: () => new Promise((res) => (answer = res))
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			const box = await sendTyped("first");
			const send = screen.getByRole("button", { name: "Send message" });
			expect(send).toHaveAttribute("aria-disabled", "true");
			expect(box).toHaveAttribute("readonly");
			// focus stays in the composer (no disabled element drops it)
			expect(box).toHaveFocus();

			const user = userEvent.setup();
			await user.keyboard("{Enter}");
			await user.click(send);
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "generate_streaming_response")
			).toHaveLength(1);

			await act(async () => {
				answer({ response: "next question" });
				await Promise.resolve();
			});
			expect(await screen.findByText("next question")).toBeInTheDocument();
			expect(box).not.toHaveAttribute("readonly");
		});

		it("keeps the text after an AI failure and resends it without duplicating it", async () => {
			let attempts = 0;
			mockChat({
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: () => {
					attempts++;
					// the first send fails twice (call + its one retry)
					if (attempts <= 2) throw "endpoint down";
					return { response: "got it" };
				}
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			const box = await sendTyped("my idea");
			expect(await screen.findByRole("alert")).toHaveTextContent("endpoint down");
			expect(box).toHaveValue("my idea");

			await userEvent.setup().click(screen.getByRole("button", { name: "Send message" }));
			expect(await screen.findByText("got it")).toBeInTheDocument();
			// the coach answered: "the AI couldn't respond" is out of date
			expect(screen.queryByRole("alert")).not.toBeInTheDocument();
			const lastCall = vi
				.mocked(invoke)
				.mock.calls.filter(([c]) => c === "generate_streaming_response")
				.at(-1)!;
			const sent = (lastCall[1] as { messages: { role: string; content: string }[] })
				.messages;
			expect(sent.filter((m) => m.content === "my idea")).toHaveLength(1);
		});
	});

	describe("model status", () => {
		it("asks to download a model when none is installed (not 'loading' forever)", async () => {
			mockInvoke({
				get_runtime_status: () => ({ llm: { state: "missing" }, stt: { state: "ready" } })
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			const link = await screen.findByRole("link", { name: "Download a model in Settings" });
			// the link carries the current page as the return target
			expect(link).toHaveAttribute("href", "/profile?tab=aiModels&return=%2Fchat");
			expect(screen.queryByText(/Loading the AI model/)).not.toBeInTheDocument();
		});

		it("says nothing before the runtime status is known", () => {
			mockInvoke({ get_runtime_status: () => new Promise(() => {}) });
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			expect(screen.queryByText(/Loading the AI model/)).not.toBeInTheDocument();
			expect(screen.queryByText(/Download a model/)).not.toBeInTheDocument();
		});

		it("shows the loading notice while the model loads", async () => {
			mockInvoke({
				get_runtime_status: () => ({ llm: { state: "loading" }, stt: { state: "ready" } })
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			expect(await screen.findByText(/Loading the AI model/)).toBeInTheDocument();
		});

		it("locks the mic and Send (not typing) while the model loads", async () => {
			mockInvoke({
				get_runtime_status: () => ({ llm: { state: "loading" }, stt: { state: "ready" } })
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			await screen.findByText(/Loading the AI model/);
			const mic = screen.getByRole("button", { name: "Start recording" });
			expect(mic).toHaveAttribute("aria-disabled", "true");
			expect(screen.getByText("Loading model…")).toBeInTheDocument();

			const user = userEvent.setup();
			await user.click(mic);
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "start_voice_capture")
			).toHaveLength(0);

			await user.click(screen.getByText("Type instead"));
			const box = screen.getByLabelText("Type your response");
			await user.type(box, "typed while loading");
			expect(box).toHaveValue("typed while loading");
			const send = screen.getByRole("button", { name: "Send message" });
			expect(send).toHaveAttribute("aria-disabled", "true");
			await user.keyboard("{Enter}");
			await user.click(send);
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "generate_streaming_response")
			).toHaveLength(0);
			expect(box).toHaveValue("typed while loading");
		});

		it("explains a failed model load", async () => {
			mockInvoke({
				get_runtime_status: () => ({
					llm: { state: "error", error: "bad gguf" },
					stt: { state: "ready" }
				})
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			expect(await screen.findByText(/failed to load: bad gguf/)).toBeInTheDocument();
		});
	});

	it("creates the idea exactly once at the minimum length, even under StrictMode", async () => {
		mockChat({
			create_idea: () => ({ id: "idea-1" }),
			update_idea: () => ({ id: "idea-1" }),
			generate_streaming_response: () => ({ response: "and then?" })
		});
		render(
			<StrictMode>
				<ChatSection
					chatType="daily_intent"
					dailyLogId={null}
					conversationEndCallbacks={() => {}}
				/>
			</StrictMode>
		);
		const user = userEvent.setup();
		await user.click(screen.getByText("Type instead"));
		await user.type(screen.getByLabelText("Type your response"), "a calm day{Enter}");
		expect(await screen.findByText("and then?")).toBeInTheDocument();
		await waitFor(() =>
			expect(new URLSearchParams(window.location.search).get("id")).toBe("idea-1")
		);
		expect(vi.mocked(invoke).mock.calls.filter(([c]) => c === "create_idea")).toHaveLength(1);
	});

	it("does not re-fetch (or lose the chat over) the idea it just created", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		mockChat({
			create_idea: () => ({ id: "idea-1" }),
			update_idea: () => ({ id: "idea-1" }),
			// a transient read failure right after create
			get_idea: () => {
				throw new Error("database is locked");
			},
			generate_streaming_response: () => ({ response: "and then?" })
		});
		render(
			<ChatSection
				chatType="daily_intent"
				dailyLogId={null}
				conversationEndCallbacks={() => {}}
			/>
		);
		const user = userEvent.setup();
		await user.click(screen.getByText("Type instead"));
		await user.type(screen.getByLabelText("Type your response"), "a calm day{Enter}");
		await waitFor(() =>
			expect(new URLSearchParams(window.location.search).get("id")).toBe("idea-1")
		);
		expect(await screen.findByText("and then?")).toBeInTheDocument();
		expect(screen.queryByText("Draft idea not found")).not.toBeInTheDocument();
		expect(vi.mocked(invoke).mock.calls.filter(([c]) => c === "get_idea")).toHaveLength(0);
		vi.mocked(console.error).mockRestore();
	});

	it("headlines a failed session save as a save error, not an AI error", async () => {
		mockChat({
			create_idea: () => {
				throw "database is locked";
			},
			generate_streaming_response: () => ({ response: "and then?" })
		});
		render(
			<ChatSection
				chatType="daily_intent"
				dailyLogId={null}
				conversationEndCallbacks={() => {}}
			/>
		);
		const user = userEvent.setup();
		await user.click(screen.getByText("Type instead"));
		await user.type(screen.getByLabelText("Type your response"), "a calm day{Enter}");
		const alert = await screen.findByRole("alert");
		expect(alert).toHaveTextContent("Not saved yet: Could not save this session");
		expect(alert).not.toHaveTextContent(/AI couldn/);
	});

	/**
	 * Astro's client router, reduced to the parts the navigation guard
	 * meets (astro 7 transitions/router.js + @astrojs/runtime events.js):
	 * - its click listener (document, bubble phase) ignores a click that
	 *   was already prevented, otherwise prevents it and navigates;
	 * - doPreparation() dispatches a cancelable before-preparation event
	 *   whose `to` is a fresh URL per navigation and awaits its `loader`;
	 * - a prevented event is NOT a held navigation: transition() then
	 *   assigns location.href (a full page load).
	 */
	function fakeClientRouter() {
		const outcomes: { href: string; how: "swap" | "full-page-load" }[] = [];
		const navigate = async (href: string): Promise<void> => {
			const event = Object.assign(
				new Event("astro:before-preparation", { cancelable: true }),
				{
					to: new URL(href, window.location.href),
					loader: async () => {}
				}
			);
			if (document.dispatchEvent(event)) await event.loader();
			outcomes.push({ href, how: event.defaultPrevented ? "full-page-load" : "swap" });
		};
		const onClick = (event: MouseEvent) => {
			const link = (event.target as Element).closest("a");
			if (!link || event.defaultPrevented) return;
			event.preventDefault();
			void navigate(link.getAttribute("href")!);
		};
		document.addEventListener("click", onClick);
		const link = document.createElement("a");
		link.href = "/dashboard";
		link.textContent = "Dashboard";
		document.body.append(link);
		return {
			link,
			outcomes,
			navigate,
			remove: () => {
				document.removeEventListener("click", onClick);
				link.remove();
			}
		};
	}

	describe("leaving with unsaved work", () => {
		let router: ReturnType<typeof fakeClientRouter>;
		beforeEach(() => {
			router = fakeClientRouter();
		});
		afterEach(() => router.remove());

		/** one answered exchange whose autosave is still in flight */
		async function chatWithSaveInFlight() {
			let landSave!: () => void;
			mockChat({
				create_idea: () => ({ id: "idea-1" }),
				// a slow write: the navigation must wait for it
				update_idea: () => new Promise((res) => (landSave = () => res({ id: "idea-1" }))),
				generate_streaming_response: () => ({ response: "and then?" })
			});
			render(
				<ChatSection
					chatType="daily_intent"
					dailyLogId={null}
					conversationEndCallbacks={() => {}}
				/>
			);
			await sendTyped("a calm day");
			expect(await screen.findByText("and then?")).toBeInTheDocument();
			// the exchange ended on an assistant reply: the save fired
			// without waiting out the debounce
			await waitFor(() =>
				expect(
					vi.mocked(invoke).mock.calls.filter(([c]) => c === "update_idea")
				).toHaveLength(1)
			);
			return () => landSave();
		}

		it("holds a link click until an in-flight save lands, then lets the router run it", async () => {
			const landSave = await chatWithSaveInFlight();

			await userEvent.click(router.link);
			// the click never reached the router while the write is in flight
			expect(router.outcomes).toEqual([]);

			await act(async () => {
				landSave();
				await Promise.resolve();
			});
			// the save landed: the click is replayed and the router swaps
			// the page - a client-side swap, never a full page load
			await waitFor(() =>
				expect(router.outcomes).toEqual([{ href: "/dashboard", how: "swap" }])
			);
			expect(screen.queryByRole("alert")).not.toBeInTheDocument();
		});

		it("never cancels the router's own event, and makes its loader wait for the save", async () => {
			const landSave = await chatWithSaveInFlight();

			// a navigation that is not a link click (Back, navigate())
			const navigation = router.navigate("/dashboard");
			await act(async () => {
				await Promise.resolve();
			});
			// held in the loader, not prevented (prevented = full page load)
			expect(router.outcomes).toEqual([]);

			await act(async () => {
				landSave();
				await navigation;
			});
			expect(router.outcomes).toEqual([{ href: "/dashboard", how: "swap" }]);
		});

		it("stays when the session can't be saved, and lets a second click leave", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			mockChat({
				create_idea: () => {
					throw "database is locked";
				},
				generate_streaming_response: () => ({ response: "and then?" })
			});
			render(
				<ChatSection
					chatType="daily_intent"
					dailyLogId={null}
					conversationEndCallbacks={() => {}}
				/>
			);
			await sendTyped("a calm day");
			expect(await screen.findByText("and then?")).toBeInTheDocument();

			await userEvent.click(router.link);
			// held back, and the user is told why
			expect(
				await screen.findByText(/click the link again to leave without them/)
			).toBeInTheDocument();
			expect(router.outcomes).toEqual([]);

			// the second click on the same link goes through to the router
			await userEvent.click(router.link);
			await waitFor(() =>
				expect(router.outcomes).toEqual([{ href: "/dashboard", how: "swap" }])
			);
			vi.mocked(console.error).mockRestore();
		});

		it("holds the navigation while a generated summary is not saved", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			let failResultSave = true;
			mockChat({
				create_idea: () => ({ id: "idea-1" }),
				update_idea: (args) => {
					if ((args as { result?: string }).result && failResultSave) {
						throw "database is locked";
					}
					return { id: "idea-1" };
				},
				generate_streaming_response: (args) =>
					(args as { summarize?: boolean }).summarize
						? { response: "# Summary", structured_result: null }
						: { response: "and then?" }
			});
			render(
				<ChatSection
					chatType="daily_intent"
					dailyLogId={null}
					conversationEndCallbacks={() => {}}
				/>
			);
			await sendTyped("a calm day");
			await userEvent.click(
				await screen.findByRole("button", { name: "Generate Summary & Save" })
			);
			expect(await screen.findByText("Couldn’t save your summary")).toBeInTheDocument();

			// the summary exists only in memory: the link must not just leave
			await userEvent.click(router.link);
			expect(
				await screen.findByText(/click the link again to leave without them/)
			).toBeInTheDocument();
			expect(router.outcomes).toEqual([]);

			// the banner's retry saves the summary and takes the warning down
			failResultSave = false;
			await userEvent.click(screen.getByRole("button", { name: "Try again" }));
			expect(await screen.findByText("Finished! Saved your summary")).toBeInTheDocument();
			expect(screen.queryByText(/click the link again/)).not.toBeInTheDocument();
			vi.mocked(console.error).mockRestore();
		});

		it("warns before leaving while the summary is still being written", async () => {
			mockChat({
				cancel_generation: () => null,
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: (args) =>
					(args as { summarize?: boolean }).summarize
						? new Promise(() => {})
						: { response: "and then?" }
			});
			render(
				<ChatSection
					chatType="daily_intent"
					dailyLogId={null}
					conversationEndCallbacks={() => {}}
				/>
			);
			await sendTyped("a calm day");
			await userEvent.click(
				await screen.findByRole("button", { name: "Generate Summary & Save" })
			);
			await userEvent.click(router.link);
			expect(await screen.findByText(/summary is still being written/)).toBeInTheDocument();
			expect(router.outcomes).toEqual([]);
			await userEvent.click(router.link);
			await waitFor(() => expect(router.outcomes).toHaveLength(1));
		});

		/** a chat whose summary call is settled by hand; `writes` decides
		 * whether each update_idea fails */
		async function chatWritingSummary(writes = { fail: false }) {
			let resolve!: (v: unknown) => void;
			let reject!: (e: unknown) => void;
			mockChat({
				cancel_generation: () => null,
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => {
					if (writes.fail) throw "database is locked";
					return { id: "idea-1" };
				},
				generate_streaming_response: (args) =>
					(args as { summarize?: boolean }).summarize
						? new Promise((res, rej) => {
								resolve = res;
								reject = rej;
							})
						: { response: "and then?" }
			});
			render(
				<ChatSection
					chatType="daily_intent"
					dailyLogId={null}
					conversationEndCallbacks={() => {}}
				/>
			);
			await sendTyped("a calm day");
			expect(await screen.findByText("Saved")).toBeInTheDocument();
			await userEvent.click(
				await screen.findByRole("button", { name: "Generate Summary & Save" })
			);
			await waitFor(() => expect(generateCalls()).toHaveLength(2));
			const stream = generateCalls()[1]![1] as {
				onEvent: { onmessage: (event: unknown) => void };
			};
			return {
				write: (content: string) =>
					act(() => stream.onEvent.onmessage({ type: "chunk", content })),
				finish: () =>
					act(async () => resolve({ response: "# Summary", structured_result: null })),
				fail: (error: string) => act(async () => reject(error))
			};
		}

		it("lets the first click through once the summary is saved", async () => {
			const summary = await chatWritingSummary();
			await summary.finish();
			const cta = await screen.findByRole("link", { name: /Open your idea/ });
			await userEvent.click(cta);
			await waitFor(() =>
				expect(router.outcomes).toEqual([{ href: "/idea?id=idea-1", how: "swap" }])
			);
			expect(screen.queryByText(/still being written/)).not.toBeInTheDocument();
		});

		it("takes the held-click warning down when the summary is cancelled", async () => {
			const summary = await chatWritingSummary();
			await userEvent.click(router.link);
			expect(await screen.findByText(/summary is still being written/)).toBeInTheDocument();
			await summary.fail("generation cancelled");
			await waitFor(() =>
				expect(screen.queryByText(/still being written/)).not.toBeInTheDocument()
			);
		});

		it("holds the click again when the summary it was held for could not be saved", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			const writes = { fail: false };
			const summary = await chatWritingSummary(writes);
			await userEvent.click(router.link);
			expect(await screen.findByText(/summary is still being written/)).toBeInTheDocument();
			writes.fail = true;
			await summary.finish();
			expect(await screen.findByText("Couldn’t save your summary")).toBeInTheDocument();
			expect(screen.queryByText(/still being written/)).not.toBeInTheDocument();

			// that loss was never warned about
			await userEvent.click(router.link);
			expect(
				await screen.findByText(/click the link again to leave without them/)
			).toBeInTheDocument();
			expect(router.outcomes).toEqual([]);
			vi.mocked(console.error).mockRestore();
		});

		it("warns before leaving a summary that stopped partway", async () => {
			const summary = await chatWritingSummary();
			summary.write("# Half a summary");
			await summary.fail("endpoint did not return an SSE stream");
			expect(await screen.findByText("Generation stopped early")).toBeInTheDocument();

			await userEvent.click(router.link);
			expect(
				await screen.findByText(/partly written summary is not saved/)
			).toBeInTheDocument();
			expect(router.outcomes).toEqual([]);

			// keeping the draft settles it: no warning, and links work
			await userEvent.click(screen.getByRole("button", { name: "Keep this draft" }));
			expect(await screen.findByText("Finished! Saved your summary")).toBeInTheDocument();
			expect(screen.queryByText(/partly written summary/)).not.toBeInTheDocument();
			await userEvent.click(router.link);
			await waitFor(() => expect(router.outcomes).toHaveLength(1));
		});

		it("holds a link again for a later failure, after the first was retried", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			let failSaves = true;
			mockChat({
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => {
					if (failSaves) throw "database is locked";
					return { id: "idea-1" };
				},
				generate_streaming_response: () => ({ response: "and then?" })
			});
			dailyIntentChat();
			const box = await sendTyped("a calm day");
			await screen.findByRole("alert");
			await userEvent.click(router.link);
			expect(await screen.findByText(/click the link again/)).toBeInTheDocument();
			failSaves = false;
			await userEvent.click(screen.getByRole("button", { name: "Try again" }));
			expect(await screen.findByText("Saved")).toBeInTheDocument();
			expect(screen.queryByRole("alert")).not.toBeInTheDocument();

			failSaves = true;
			await userEvent.type(box, "one more thing{Enter}");
			await screen.findByRole("alert");
			await waitFor(() => expect(generateCalls()).toHaveLength(2));
			await userEvent.click(router.link);
			expect(await screen.findByText(/click the link again/)).toBeInTheDocument();
			expect(router.outcomes).toEqual([]);

			// dismissing the warning withdraws "click again" with it
			await userEvent.click(screen.getByRole("button", { name: "Dismiss" }));
			await userEvent.click(router.link);
			expect(await screen.findByText(/click the link again/)).toBeInTheDocument();
			expect(router.outcomes).toEqual([]);
			vi.mocked(console.error).mockRestore();
		});

		it("leaves at once when everything is saved", async () => {
			mockChat({
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: () => ({ response: "and then?" })
			});
			render(
				<ChatSection
					chatType="daily_intent"
					dailyLogId={null}
					conversationEndCallbacks={() => {}}
				/>
			);
			await sendTyped("a calm day");
			expect(await screen.findByText("Saved")).toBeInTheDocument();
			await userEvent.click(router.link);
			await waitFor(() =>
				expect(router.outcomes).toEqual([{ href: "/dashboard", how: "swap" }])
			);
		});
	});

	it("offers no finish while every answer is a skip", async () => {
		mockChat({
			create_idea: () => ({ id: "idea-1" }),
			update_idea: () => ({ id: "idea-1" }),
			generate_streaming_response: () => ({ response: "something else?" })
		});
		render(
			<ChatSection
				chatType="daily_intent"
				dailyLogId={null}
				conversationEndCallbacks={() => {}}
			/>
		);
		await sendTyped("Ask me a different question!");
		expect(await screen.findByText("something else?")).toBeInTheDocument();
		// at the minimum length, but nothing to save: no finish button, and
		// Cmd+Enter doesn't start a wrap-up that could never end
		expect(screen.queryByRole("button", { name: "Generate Summary & Save" })).toBeNull();
		const user = userEvent.setup();
		await user.keyboard("{Meta>}{Enter}{/Meta}");
		expect(screen.queryByText(/Wrapping up/)).toBeNull();
		expect(vi.mocked(invoke).mock.calls.filter(([c]) => c === "create_idea")).toHaveLength(0);

		// a real answer brings the finish back (the composer is already open)
		await user.type(screen.getByLabelText("Type your response"), "a calm day{Enter}");
		expect(
			await screen.findByRole("button", { name: "Generate Summary & Save" })
		).toBeInTheDocument();
	});

	it("retries a failed autosave from the banner", async () => {
		let attempts = 0;
		mockChat({
			create_idea: () => ({ id: "idea-1" }),
			update_idea: () => {
				attempts += 1;
				if (attempts === 1) throw "database is locked";
				return { id: "idea-1" };
			},
			generate_streaming_response: () => ({ response: "and then?" })
		});
		render(
			<ChatSection
				chatType="daily_intent"
				dailyLogId={null}
				conversationEndCallbacks={() => {}}
			/>
		);
		await sendTyped("a calm day");
		expect(await screen.findByText("and then?")).toBeInTheDocument();
		const banner = await screen.findByRole("alert");
		expect(banner).toHaveTextContent("The local database was busy");
		expect(banner).toHaveTextContent("Try again");

		await userEvent.click(screen.getByRole("button", { name: "Try again" }));
		await waitFor(() => expect(attempts).toBe(2));
		// the retry re-sent the whole transcript
		const retry = vi
			.mocked(invoke)
			.mock.calls.filter(([c]) => c === "update_idea")
			.at(-1)![1] as { transcript: { content: string }[] };
		expect(retry.transcript.map((m) => m.content)).toContain("a calm day");
		expect(retry.transcript.map((m) => m.content)).toContain("and then?");
		// saved now: the "Not saved yet" banner must not outlive that
		await waitFor(() => expect(screen.queryByRole("alert")).not.toBeInTheDocument());
		expect(screen.getByText("Saved")).toBeInTheDocument();
	});

	describe("feedback on an idea", () => {
		async function sendFeedback(parent: Record<string, unknown>) {
			mockChat({
				get_idea: () => parent,
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: () => ({ response: "what stands out?" })
			});
			render(
				<ChatSection
					chatType="feedback"
					parentIdParam="parent-1"
					conversationEndCallbacks={() => {}}
				/>
			);
			// the feedback layout replaces the default one once the parent loads
			await screen.findByText("Let's take this idea even further!");
			const user = userEvent.setup();
			// the recorder mounts once the idea being discussed has loaded
			await user.click(await screen.findByText("Type instead"));
			await user.type(screen.getByLabelText("Type your response"), "I like it{Enter}");
			await screen.findByText("what stands out?");
			const call = vi
				.mocked(invoke)
				.mock.calls.find(([c]) => c === "generate_streaming_response")!;
			return call[1] as {
				reactTo: string | null;
				reactToAuthor: string | null;
				reactToIsCurrentUser: boolean;
			};
		}

		it("tells the model an imported idea was written by its author, not the user", async () => {
			const args = await sendFeedback({
				id: "parent-1",
				title: "Ada's idea",
				result: "# Ada's idea",
				creator_name: "Ada"
			});
			expect(args.reactTo).toBe("# Ada's idea");
			expect(args.reactToAuthor).toBe("Ada");
			expect(args.reactToIsCurrentUser).toBe(false);
		});

		it("treats an idea without a creator as the user's own", async () => {
			const args = await sendFeedback({
				id: "parent-1",
				title: "My idea",
				result: "# My idea"
			});
			expect(args.reactToAuthor).toBeNull();
			expect(args.reactToIsCurrentUser).toBe(true);
		});
	});

	it("keeps a partial summary when generation fails, and can save it", async () => {
		let failStream!: (e: unknown) => void;
		mockChat({
			create_idea: () => ({ id: "idea-1" }),
			update_idea: () => ({ id: "idea-1" }),
			generate_streaming_response: (args) =>
				(args as { summarize?: boolean }).summarize
					? new Promise((_res, rej) => {
							failStream = rej;
						})
					: { response: "and then?" }
		});
		render(
			<ChatSection
				chatType="daily_intent"
				dailyLogId={null}
				conversationEndCallbacks={() => {}}
			/>
		);
		await sendTyped("a calm day");
		await userEvent.click(screen.getByRole("button", { name: "Generate Summary & Save" }));
		// the coach turn + the summary generation both fired; the second
		// one's channel carries the partial text
		await waitFor(() =>
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "generate_streaming_response")
			).toHaveLength(2)
		);
		const summaryCall = vi
			.mocked(invoke)
			.mock.calls.filter(([c]) => c === "generate_streaming_response")[1]![1] as {
			onEvent: { onmessage: (event: unknown) => void };
		};
		act(() => {
			summaryCall.onEvent.onmessage({ type: "chunk", content: "# Half a summary" });
		});
		await act(async () => {
			failStream("endpoint did not return an SSE stream");
			await Promise.resolve();
		});

		// the partial stays on screen with the stopped-early panel, which
		// says what went wrong (the chat's error banner is not in this view)
		expect(await screen.findByText("Generation stopped early")).toBeInTheDocument();
		expect(screen.getByRole("alert")).toHaveTextContent(/SSE stream|endpoint/i);
		expect(screen.getByText(/Half a summary/)).toBeInTheDocument();

		await userEvent.click(screen.getByRole("button", { name: "Keep this draft" }));
		const save = vi
			.mocked(invoke)
			.mock.calls.filter(([c]) => c === "update_idea")
			.at(-1)![1] as { result?: string };
		expect(save.result).toBe("# Half a summary");
		expect(await screen.findByText("Finished! Saved your summary")).toBeInTheDocument();
	});

	it("finishes the session with Cmd+Enter once the minimum is met", async () => {
		mockChat({
			create_idea: () => ({ id: "idea-1" }),
			update_idea: () => ({ id: "idea-1" }),
			generate_streaming_response: (args) =>
				(args as { summarize?: boolean }).summarize
					? { response: "# Summary", structured_result: null }
					: { response: "and then?" }
		});
		render(
			<ChatSection
				chatType="daily_intent"
				dailyLogId={null}
				conversationEndCallbacks={() => {}}
			/>
		);
		await sendTyped("a calm day");
		expect(await screen.findByText("and then?")).toBeInTheDocument();

		await userEvent.keyboard("{Meta>}{Enter}{/Meta}");
		expect(await screen.findByText("Finished! Saved your summary")).toBeInTheDocument();
	});

	it("ignores Cmd+Enter while the coach is still answering", async () => {
		let releaseCoach: (value: { response: string }) => void = () => {};
		mockChat({
			create_idea: () => ({ id: "idea-1" }),
			update_idea: () => ({ id: "idea-1" }),
			generate_streaming_response: () =>
				new Promise((resolve) => {
					releaseCoach = resolve;
				})
		});
		render(
			<ChatSection
				chatType="daily_intent"
				dailyLogId={null}
				conversationEndCallbacks={() => {}}
			/>
		);
		await sendTyped("a calm day");
		// the idea exists and the conversation is long enough to finish,
		// but the coach reply is still in flight: the finish button is
		// disabled, and its keyboard twin must be too
		expect(
			await screen.findByRole("button", { name: "Generate Summary & Save" })
		).toBeDisabled();
		await waitFor(() =>
			expect(vi.mocked(invoke).mock.calls.filter(([c]) => c === "create_idea")).toHaveLength(
				1
			)
		);
		await userEvent.keyboard("{Meta>}{Enter}{/Meta}");
		expect(
			vi.mocked(invoke).mock.calls.filter(([c]) => c === "generate_streaming_response")
		).toHaveLength(1);

		await act(async () => {
			releaseCoach({ response: "and then?" });
			await Promise.resolve();
		});
		expect(await screen.findByText("and then?")).toBeInTheDocument();
	});

	it("saves an edited answer with Cmd+Enter without also finishing the session", async () => {
		mockChat({
			create_idea: () => ({ id: "idea-1" }),
			update_idea: () => ({ id: "idea-1" }),
			generate_streaming_response: (args) =>
				(args as { summarize?: boolean }).summarize
					? { response: "# Summary", structured_result: null }
					: { response: "and then?" }
		});
		render(
			<ChatSection
				chatType="daily_intent"
				dailyLogId={null}
				conversationEndCallbacks={() => {}}
			/>
		);
		await sendTyped("a clam day");
		expect(await screen.findByText("and then?")).toBeInTheDocument();

		const user = userEvent.setup();
		await user.click(screen.getByText("Edit"));
		const box = screen.getByLabelText("Edit your last answer");
		await user.clear(box);
		await user.type(box, "a calm day");
		await user.keyboard("{Meta>}{Enter}{/Meta}");

		// the corrected answer went back to the coach...
		await waitFor(() =>
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "generate_streaming_response")
			).toHaveLength(2)
		);
		// ...and the same keypress did not request a summary
		expect(
			vi
				.mocked(invoke)
				.mock.calls.filter(([c]) => c === "generate_streaming_response")
				.some(([, args]) => (args as { summarize?: boolean }).summarize)
		).toBe(false);
		expect(screen.queryByText("Finished! Saved your summary")).not.toBeInTheDocument();
	});

	it("sends typed text with Cmd+Enter instead of finishing the session", async () => {
		mockChat({
			create_idea: () => ({ id: "idea-1" }),
			update_idea: () => ({ id: "idea-1" }),
			generate_streaming_response: (args) =>
				(args as { summarize?: boolean }).summarize
					? { response: "# Summary", structured_result: null }
					: { response: "and then?" }
		});
		render(
			<ChatSection
				chatType="daily_intent"
				dailyLogId={null}
				conversationEndCallbacks={() => {}}
			/>
		);
		const box = await sendTyped("a calm day");
		expect(await screen.findByText("and then?")).toBeInTheDocument();

		const user = userEvent.setup();
		await user.type(box, "with a long walk");
		await user.keyboard("{Meta>}{Enter}{/Meta}");
		await waitFor(() =>
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "generate_streaming_response")
			).toHaveLength(2)
		);
		expect(
			vi
				.mocked(invoke)
				.mock.calls.filter(([c]) => c === "generate_streaming_response")
				.some(([, args]) => (args as { summarize?: boolean }).summarize)
		).toBe(false);
	});

	describe("early wrap-up", () => {
		it("creates the session and generates the summary before the usual minimum", async () => {
			mockChat({
				create_idea: () => ({ id: "idea-early" }),
				update_idea: () => ({ id: "idea-early" }),
				// one command serves the coach turn and the summary: split on
				// the summarize flag
				generate_streaming_response: (args) =>
					(args as { summarize?: boolean }).summarize
						? { response: "# Early Summary", structured_result: null }
						: { response: "tell me more" }
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			// one answered exchange: below the 4-message minimum
			await sendTyped("a quick thought");
			expect(await screen.findByText("tell me more")).toBeInTheDocument();
			expect(vi.mocked(invoke).mock.calls.filter(([c]) => c === "create_idea")).toHaveLength(
				1
			);

			const user = userEvent.setup();
			await user.click(await screen.findByRole("button", { name: /enough — summarize/ }));

			// the create ran first, then the summary was generated and saved
			await waitFor(() =>
				expect(
					vi.mocked(invoke).mock.calls.filter(([c]) => c === "create_idea")
				).toHaveLength(1)
			);
			expect(await screen.findByText("Finished! Saved your summary")).toBeInTheDocument();
			const update = vi
				.mocked(invoke)
				.mock.calls.filter(([c]) => c === "update_idea")
				.at(-1)!;
			expect((update[1] as { result?: string }).result).toBe("# Early Summary");
		});

		it("retries a failed create when the finish button is clicked", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			let allowCreate = false;
			let createCalls = 0;
			mockChat({
				create_idea: () => {
					createCalls += 1;
					// every create fails until the test lets one through
					if (!allowCreate) throw "database is locked";
					return { id: "idea-1" };
				},
				update_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: (args) =>
					(args as { summarize?: boolean }).summarize
						? { response: "# Summary", structured_result: null }
						: { response: "and then?" }
			});
			render(
				<ChatSection
					chatType="daily_intent"
					dailyLogId={null}
					conversationEndCallbacks={() => {}}
				/>
			);
			await sendTyped("a calm day");
			expect(await screen.findByText("and then?")).toBeInTheDocument();
			// the create(s) at the minimum length failed: no idea id yet
			expect(await screen.findByRole("alert")).toHaveTextContent(
				"Could not save this session"
			);
			expect(createCalls).toBeGreaterThan(0);

			// finishing routes through the create: a retry, then the summary
			allowCreate = true;
			const attemptsBeforeFinish = createCalls;
			const user = userEvent.setup();
			await user.click(screen.getByRole("button", { name: "Generate Summary & Save" }));
			await waitFor(() => expect(createCalls).toBe(attemptsBeforeFinish + 1));
			expect(await screen.findByText("Finished! Saved your summary")).toBeInTheDocument();
			// one coach turn plus one summary generation
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "generate_streaming_response")
			).toHaveLength(2);
			vi.mocked(console.error).mockRestore();
		});
	});
	const generateCalls = () =>
		vi.mocked(invoke).mock.calls.filter(([c]) => c === "generate_streaming_response");
	const sentMessages = (call: number) =>
		(generateCalls().at(call)![1] as { messages: { role: string; content: string }[] })
			.messages;
	const dailyIntentChat = () =>
		render(
			<ChatSection
				chatType="daily_intent"
				dailyLogId={null}
				conversationEndCallbacks={() => {}}
			/>
		);

	describe("voice input", () => {
		it("sends a dictated answer to the coach (mic on, mic off, one reply)", async () => {
			mockChat({
				start_voice_capture: () => null,
				stop_and_transcribe: () => ({ transcript: "a spoken answer" }),
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: () => ({ response: "tell me more" })
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			const user = userEvent.setup();
			await user.click(await screen.findByRole("button", { name: "Start recording" }));
			await user.click(await screen.findByRole("button", { name: "Stop recording" }));

			expect(await screen.findByText("tell me more")).toBeInTheDocument();
			expect(generateCalls()).toHaveLength(1);
			expect(sentMessages(0).at(-1)).toEqual({ role: "user", content: "a spoken answer" });
			// announced once for screen readers, as a finished reply
			expect(screen.getByText("The coach replied: tell me more")).toHaveAttribute(
				"role",
				"status"
			);
		});

		it("keeps the session from being finished while an answer is being recorded", async () => {
			mockChat({
				start_voice_capture: () => null,
				stop_and_transcribe: () => ({ transcript: "one more thing" }),
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: () => ({ response: "and then?" })
			});
			dailyIntentChat();
			await sendTyped("a calm day");
			const finish = await screen.findByRole("button", { name: "Generate Summary & Save" });
			expect(finish).toBeEnabled();
			await waitFor(() => expect(screen.getByText("Saved")).toBeInTheDocument());

			const user = userEvent.setup();
			await user.click(screen.getByText("Use the microphone"));
			await user.click(await screen.findByRole("button", { name: "Start recording" }));
			await screen.findByRole("button", { name: "Stop recording" });
			// the answer being spoken is not in the conversation yet
			expect(finish).toBeDisabled();
			expect(screen.getByRole("button", { name: "Ask a different question" })).toBeDisabled();
			expect(screen.queryByText("Edit")).not.toBeInTheDocument();
			// (focus off the mic button: Enter on it is a click)
			act(() => (document.activeElement as HTMLElement).blur());
			await user.keyboard("{Meta>}{Enter}{/Meta}");
			expect(generateCalls()).toHaveLength(1);
			// recording is not "nothing stored yet"
			expect(screen.getByText("Saved")).toBeInTheDocument();

			await user.click(screen.getByRole("button", { name: "Stop recording" }));
			await waitFor(() => expect(generateCalls()).toHaveLength(2));
			expect(sentMessages(-1).at(-1)!.content).toBe("one more thing");
		});
	});

	describe("while the summary is being prepared", () => {
		it("shows progress with a cancel, and starts no coach turn underneath it", async () => {
			mockChat({
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => ({ id: "idea-1" }),
				cancel_generation: () => null,
				generate_streaming_response: (args) =>
					(args as { summarize?: boolean }).summarize
						? new Promise(() => {})
						: { response: "and then?" }
			});
			dailyIntentChat();
			const box = await sendTyped("a calm day");
			const user = userEvent.setup();
			await user.click(
				await screen.findByRole("button", { name: "Generate Summary & Save" })
			);
			// no text yet: the chat view is still up, and says what it is doing
			expect(await screen.findByText("preparing your summary...")).toBeInTheDocument();
			const summaryArgs = generateCalls().at(-1)![1] as {
				onEvent: { onmessage: (event: unknown) => void };
			};
			act(() => summaryArgs.onEvent.onmessage({ type: "status", content: "thinking..." }));
			expect(await screen.findByText("thinking...")).toBeInTheDocument();

			// one more thought typed now must not cancel the summary by
			// starting a coach turn
			expect(screen.getByRole("button", { name: "Send message" })).toHaveAttribute(
				"aria-disabled",
				"true"
			);
			await user.type(box, "one more thought{Enter}");
			expect(generateCalls()).toHaveLength(2);

			await user.click(screen.getByRole("button", { name: "Cancel" }));
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "cancel_generation")
			).toHaveLength(1);
		});

		it("says when the idea document was shortened to fit the model", async () => {
			mockChat({
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: (args) =>
					(args as { summarize?: boolean }).summarize
						? { response: "# Summary", structured_result: null, idea_truncated: true }
						: { response: "and then?" }
			});
			dailyIntentChat();
			await sendTyped("a calm day");
			await userEvent.click(
				await screen.findByRole("button", { name: "Generate Summary & Save" })
			);
			expect(await screen.findByText("Finished! Saved your summary")).toBeInTheDocument();
			expect(screen.getByText(/idea document was shortened/)).toBeInTheDocument();
		});

		it("releases the early wrap-up button when the summary fails after the create", async () => {
			vi.spyOn(console, "error").mockImplementation(() => {});
			let allowCreate = false;
			mockChat({
				create_idea: () => {
					if (!allowCreate) throw "database is locked";
					return { id: "idea-1" };
				},
				update_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: (args) => {
					if ((args as { summarize?: boolean }).summarize) throw "model crashed";
					return { response: "tell me more" };
				}
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			await sendTyped("a quick thought");
			expect(await screen.findByText("tell me more")).toBeInTheDocument();

			allowCreate = true;
			const user = userEvent.setup();
			await user.click(await screen.findByRole("button", { name: /enough — summarize/ }));
			// the create landed, the summary failed before writing anything
			await waitFor(() => expect(generateCalls()).toHaveLength(2));
			const button = await screen.findByRole("button", { name: /enough — summarize/ });
			await waitFor(() => expect(button).toBeEnabled());
			expect(screen.queryByText(/Wrapping up/)).not.toBeInTheDocument();
			vi.mocked(console.error).mockRestore();
		});
	});

	describe("a message the coach did not answer", () => {
		it("offers to send it again from the error banner", async () => {
			let attempts = 0;
			mockChat({
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: () => {
					attempts++;
					// the first send fails twice (call + its one retry)
					if (attempts <= 2) throw "endpoint down";
					return { response: "got it" };
				}
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			const box = await sendTyped("my idea");
			const banner = await screen.findByRole("alert");
			expect(banner).toHaveTextContent("endpoint down");
			expect(box).toHaveValue("my idea");
			// the unanswered message is shown, with its own actions
			expect(screen.getByText(/not answered yet/)).toBeInTheDocument();
			expect(screen.getByRole("button", { name: "Send again" })).toBeInTheDocument();

			await userEvent.click(screen.getByRole("button", { name: "Try again" }));
			expect(await screen.findByText("got it")).toBeInTheDocument();
			expect(sentMessages(-1).filter((m) => m.content === "my idea")).toHaveLength(1);
			expect(screen.queryByRole("alert")).not.toBeInTheDocument();
			// answered: Enter must not send it a second time
			await waitFor(() => expect(box).toHaveValue(""));
		});

		/** the first send fails twice (call + its one retry) */
		function mockFailingOnce() {
			let attempts = 0;
			mockChat({
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: () => {
					attempts++;
					if (attempts <= 2) throw "endpoint down";
					return { response: "got it" };
				}
			});
		}

		it("empties the composer when the message is answered after an edit", async () => {
			mockFailingOnce();
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			const box = await sendTyped("I want to by a boat");
			await screen.findByRole("alert");
			const user = userEvent.setup();
			await user.click(screen.getByRole("button", { name: "Edit" }));
			const edit = screen.getByLabelText("Edit your last answer");
			await user.clear(edit);
			await user.type(edit, "I want to buy a boat");
			await user.click(screen.getByRole("button", { name: /Save & ask again/ }));
			expect(await screen.findByText("got it")).toBeInTheDocument();
			expect(sentMessages(-1).filter((m) => m.role === "user")).toEqual([
				{ role: "user", content: "I want to buy a boat" }
			]);
			await waitFor(() => expect(box).toHaveValue(""));
		});

		it("keeps text typed since when the failed message is sent again", async () => {
			mockFailingOnce();
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			const box = await sendTyped("my idea");
			await screen.findByRole("alert");
			const user = userEvent.setup();
			await user.clear(box);
			await user.type(box, "something else entirely");
			await user.click(screen.getByRole("button", { name: "Send again" }));
			expect(await screen.findByText("got it")).toBeInTheDocument();
			await waitFor(() => expect(box).not.toHaveAttribute("readonly"));
			expect(box).toHaveValue("something else entirely");
		});

		it("replaces it with the corrected text instead of sending both", async () => {
			let attempts = 0;
			mockChat({
				create_idea: () => ({ id: "idea-1" }),
				update_idea: () => ({ id: "idea-1" }),
				generate_streaming_response: () => {
					attempts++;
					if (attempts <= 2) throw "endpoint down";
					return { response: "got it" };
				}
			});
			render(<ChatSection conversationEndCallbacks={() => {}} />);
			const box = await sendTyped("I want to by a boat");
			await screen.findByRole("alert");
			expect(box).toHaveValue("I want to by a boat");

			const user = userEvent.setup();
			await user.clear(box);
			await user.type(box, "I want to buy a boat{Enter}");
			expect(await screen.findByText("got it")).toBeInTheDocument();
			expect(sentMessages(-1).filter((m) => m.role === "user")).toEqual([
				{ role: "user", content: "I want to buy a boat" }
			]);
		});
	});

	it("moves on from a flagged message with a different question", async () => {
		let flag = false;
		mockChat({
			create_idea: () => ({ id: "idea-1" }),
			update_idea: () => ({ id: "idea-1" }),
			generate_streaming_response: () => {
				if (flag) throw "moderation: the AI provider flagged this message";
				return { response: "and then?" };
			}
		});
		dailyIntentChat();
		const box = await sendTyped("a calm day");
		expect(await screen.findByText("and then?")).toBeInTheDocument();
		await waitFor(() => expect(box).toHaveValue(""));
		flag = true;
		await userEvent.type(box, "something flagged{Enter}");
		expect(await screen.findByText(/flagged as inappropriate/)).toBeInTheDocument();
		flag = false;
		const before = generateCalls().length;
		await userEvent.click(screen.getByRole("button", { name: "Ask a different question" }));
		await waitFor(() => expect(generateCalls()).toHaveLength(before + 1));
		await waitFor(() =>
			expect(screen.queryByText(/flagged as inappropriate/)).not.toBeInTheDocument()
		);
	});

	it("does not offer another question while no model could answer it", async () => {
		setUrl("?id=draft-1");
		mockInvoke({
			get_runtime_status: () => ({ llm: { state: "missing" }, stt: { state: "ready" } }),
			get_idea: () => ({
				id: "draft-1",
				transcript: [
					{ role: "assistant", content: "q1" },
					{ role: "user", content: "a1" },
					{ role: "assistant", content: "q2" }
				]
			})
		});
		render(<ChatSection draftId="draft-1" conversationEndCallbacks={() => {}} />);
		expect(await screen.findByText("q2")).toBeInTheDocument();
		await screen.findByRole("link", { name: "Download a model in Settings" });
		expect(screen.getByRole("button", { name: "Ask a different question" })).toBeDisabled();
	});

	describe("a feedback draft that still owes a reply", () => {
		it("asks the coach only once the idea being discussed has loaded", async () => {
			const parent = { id: "party", title: "Party", result: "# Party plan" };
			let deliverParent!: (v: unknown) => void;
			mockChat({
				get_idea: (args) =>
					(args as { ideaId: string }).ideaId === "fb-draft"
						? {
								id: "fb-draft",
								type: "feedback",
								transcript: [
									{ role: "assistant", content: "What do you think?" },
									{ role: "user", content: "invite the neighbours" }
								],
								parent_idea: parent
							}
						: new Promise((res) => (deliverParent = res)),
				update_idea: () => ({ id: "fb-draft" }),
				generate_streaming_response: () => ({ response: "Who else?" })
			});
			setUrl("?parentId=party&id=fb-draft");
			render(
				<ChatSection
					draftId="fb-draft"
					chatType="feedback"
					parentIdParam="party"
					conversationEndCallbacks={() => {}}
				/>
			);
			// the draft is restored; its parent is still on the way
			await waitFor(() => expect(deliverParent).toBeDefined());
			expect(await screen.findByText("Loading the original idea…")).toBeInTheDocument();
			await act(async () => {
				await new Promise((r) => setTimeout(r, 20));
			});
			expect(generateCalls()).toHaveLength(0);

			await act(async () => {
				deliverParent(parent);
				await Promise.resolve();
			});
			expect(await screen.findByText("Who else?")).toBeInTheDocument();
			expect(generateCalls()).toHaveLength(1);
			expect(generateCalls()[0]![1]).toMatchObject({ reactTo: "# Party plan" });
		});
	});
});
