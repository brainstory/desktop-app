import { afterEach, describe, expect, it, vi } from "vitest";
import { act, render, screen } from "@testing-library/react";
import { mockedListen } from "@src/test/mock-tauri";
import type { EventCallback } from "@tauri-apps/api/event";

import { AppWrapper, QUICK_CAPTURE_BLOCKED_MESSAGE } from "./AppWrapper";

describe("AppWrapper", () => {
	afterEach(() => {
		mockedListen.mockReset();
		mockedListen.mockImplementation(async () => () => {});
	});

	it("explains a blocked quick capture instead of navigating silently", async () => {
		const handlers: EventCallback<unknown>[] = [];
		mockedListen.mockImplementation(async (_event, handler) => {
			handlers.push(handler);
			return () => {};
		});
		render(
			<AppWrapper>
				<p>page content</p>
			</AppWrapper>
		);
		expect(screen.getByText("page content")).toBeInTheDocument();

		await act(async () => {
			await vi.waitFor(() => expect(mockedListen).toHaveBeenCalled());
		});
		// the backend refused the shortcut: a recording or a generation
		// is in progress (the event does not say which)
		act(() => {
			for (const handler of handlers) {
				handler({ event: "quick-capture-blocked", id: 0, payload: null });
			}
		});
		expect(await screen.findByText(QUICK_CAPTURE_BLOCKED_MESSAGE)).toBeInTheDocument();
		expect(QUICK_CAPTURE_BLOCKED_MESSAGE).toMatch(/recording or AI response/);
	});

	it("removes a listener whose registration resolves after the unmount", async () => {
		const unlisten = vi.fn();
		let registered!: (fn: () => void) => void;
		mockedListen.mockImplementation(
			() => new Promise<() => void>((resolve) => (registered = resolve))
		);
		const { unmount } = render(
			<AppWrapper>
				<p>page content</p>
			</AppWrapper>
		);
		await vi.waitFor(() => expect(mockedListen).toHaveBeenCalled());
		// gone before the listen call came back: nothing to unlisten yet
		unmount();
		expect(unlisten).not.toHaveBeenCalled();
		await act(async () => {
			registered(unlisten);
		});
		expect(unlisten).toHaveBeenCalledTimes(1);
	});

	it("unlistens on unmount and survives a failed registration", async () => {
		const unlisten = vi.fn();
		mockedListen.mockImplementation(async () => unlisten);
		const first = render(
			<AppWrapper>
				<p>page content</p>
			</AppWrapper>
		);
		await act(async () => {
			await vi.waitFor(() => expect(mockedListen).toHaveBeenCalled());
		});
		first.unmount();
		expect(unlisten).toHaveBeenCalledTimes(1);

		const logged = vi.spyOn(console, "error").mockImplementation(() => {});
		mockedListen.mockImplementation(() => Promise.reject(new Error("no event bridge")));
		render(
			<AppWrapper>
				<p>still renders</p>
			</AppWrapper>
		);
		expect(screen.getByText("still renders")).toBeInTheDocument();
		await vi.waitFor(() => expect(logged).toHaveBeenCalled());
		logged.mockRestore();
	});
});
