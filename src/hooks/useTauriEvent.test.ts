import { afterEach, describe, expect, it, vi } from "vitest";
import { act, renderHook } from "@testing-library/react";
import { captureListen, mockedListen } from "@src/test/mock-tauri";
import { useTauriEvent } from "./useTauriEvent";

describe("useTauriEvent", () => {
	afterEach(() => {
		mockedListen.mockReset();
		mockedListen.mockImplementation(async () => () => {});
	});

	it("calls the latest handler and registers only once", () => {
		const { emit, events } = captureListen();
		const first = vi.fn();
		const second = vi.fn();
		const { rerender } = renderHook(
			({ handler }) => useTauriEvent("userSettingsChanged", handler),
			{ initialProps: { handler: first } }
		);
		rerender({ handler: second });
		expect(events).toEqual(["user-settings-changed"]);
		emit("user-settings-changed", { reminderEnabled: true });
		expect(first).not.toHaveBeenCalled();
		expect(second).toHaveBeenCalledExactlyOnceWith({ reminderEnabled: true });
	});

	it("removes a listener whose registration resolves after the unmount", async () => {
		const unlisten = vi.fn();
		let registered!: (fn: () => void) => void;
		mockedListen.mockImplementation(
			() => new Promise<() => void>((resolve) => (registered = resolve))
		);
		const { unmount } = renderHook(() => useTauriEvent("quickCaptureBlocked", () => {}));
		// gone before the listen call came back: nothing to unlisten yet
		unmount();
		expect(unlisten).not.toHaveBeenCalled();
		await act(async () => registered(unlisten));
		expect(unlisten).toHaveBeenCalledTimes(1);
	});

	it("unlistens on unmount and survives a failed registration", async () => {
		const unlisten = vi.fn();
		mockedListen.mockImplementation(async () => unlisten);
		const first = renderHook(() => useTauriEvent("quickCaptureBlocked", () => {}));
		await act(async () => {});
		first.unmount();
		expect(unlisten).toHaveBeenCalledTimes(1);

		const logged = vi.spyOn(console, "error").mockImplementation(() => {});
		mockedListen.mockImplementation(() => Promise.reject(new Error("no event bridge")));
		renderHook(() => useTauriEvent("quickCaptureBlocked", () => {}));
		await vi.waitFor(() => expect(logged).toHaveBeenCalled());
		logged.mockRestore();
	});
});
