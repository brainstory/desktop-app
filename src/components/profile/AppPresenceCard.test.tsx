import { describe, expect, it, vi } from "vitest";
import { act, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";

import { invoke } from "@tauri-apps/api/core";
import { mockInvoke } from "@src/test/mock-tauri";
import { SnackbarProvider } from "@ds/Snackbar";
import AppPresenceCard from "./AppPresenceCard";

function deferred() {
	let resolve!: () => void;
	let reject!: (e: unknown) => void;
	const promise = new Promise<void>((res, rej) => {
		resolve = res;
		reject = rej;
	});
	return { promise, resolve, reject };
}

describe("AppPresenceCard", () => {
	it("reverts the switch and reports the error when a save fails", async () => {
		const user = userEvent.setup();
		mockInvoke({
			set_app_presence: () => {
				throw new Error("could not save");
			}
		});
		render(
			<SnackbarProvider>
				<AppPresenceCard presence={{ dock: true, tray: true }} hasDock />
			</SnackbarProvider>
		);
		const dock = screen.getByRole("switch", { name: "Show in Dock" });
		await user.click(dock);
		expect(await screen.findByText("could not save")).toBeInTheDocument();
		await waitFor(() => expect(dock).toHaveAttribute("aria-checked", "true"));
	});

	it("a late failure of an earlier toggle does not undo a later successful one", async () => {
		const user = userEvent.setup();
		const first = deferred();
		const second = deferred();
		const pending = [first, second];
		mockInvoke({ set_app_presence: () => pending.shift()!.promise });
		render(
			<SnackbarProvider>
				<AppPresenceCard presence={{ dock: true, tray: false }} hasDock />
			</SnackbarProvider>
		);
		const dock = screen.getByRole("switch", { name: "Show in Dock" });
		const tray = screen.getByRole("switch", { name: "Show in menu bar" });

		await user.click(tray); // save #1: dock on, tray on
		await user.click(dock); // save #2: dock off, tray on
		await act(async () => second.resolve());
		await act(async () => first.reject(new Error("first failed")));

		expect(await screen.findByText("first failed")).toBeInTheDocument();
		// the backend kept save #2, and so does the UI
		expect(dock).toHaveAttribute("aria-checked", "false");
		expect(tray).toHaveAttribute("aria-checked", "true");
	});

	it("a failed latest toggle falls back to the last saved state, not the original", async () => {
		const user = userEvent.setup();
		const first = deferred();
		const second = deferred();
		const pending = [first, second];
		mockInvoke({ set_app_presence: () => pending.shift()!.promise });
		render(
			<SnackbarProvider>
				<AppPresenceCard presence={{ dock: true, tray: false }} hasDock />
			</SnackbarProvider>
		);
		const dock = screen.getByRole("switch", { name: "Show in Dock" });
		const tray = screen.getByRole("switch", { name: "Show in menu bar" });

		await user.click(tray); // save #1: dock on, tray on (succeeds)
		await user.click(dock); // save #2: dock off, tray on (fails)
		await act(async () => second.reject(new Error("second failed")));
		await act(async () => first.resolve());

		expect(dock).toHaveAttribute("aria-checked", "true");
		expect(tray).toHaveAttribute("aria-checked", "true");
	});

	it("reports each confirmed save to the parent, and nothing for a failed one", async () => {
		const user = userEvent.setup();
		let calls = 0;
		mockInvoke({
			set_app_presence: () => {
				calls += 1;
				if (calls === 2) throw new Error("could not save");
				return null;
			}
		});
		const onSaved = vi.fn();
		render(
			<SnackbarProvider>
				<AppPresenceCard presence={{ dock: true, tray: true }} onSaved={onSaved} hasDock />
			</SnackbarProvider>
		);
		await user.click(screen.getByRole("switch", { name: "Show in menu bar" }));
		await waitFor(() => expect(onSaved).toHaveBeenCalledWith({ dock: true, tray: false }));
		await user.click(screen.getByRole("switch", { name: "Show in menu bar" }));
		expect(await screen.findByText("could not save")).toBeInTheDocument();
		expect(onSaved).toHaveBeenCalledTimes(1);
	});

	it("has no Dock switch where there is no Dock, and never sends it hidden", async () => {
		const user = userEvent.setup();
		vi.mocked(invoke).mockClear();
		mockInvoke({ set_app_presence: () => null });
		// a Dock flag stored as hidden (it has no effect off macOS) must
		// not make the backend refuse "hidden from both" for the tray
		render(
			<SnackbarProvider>
				<AppPresenceCard presence={{ dock: false, tray: true }} hasDock={false} />
			</SnackbarProvider>
		);
		expect(screen.queryByRole("switch", { name: "Show in Dock" })).not.toBeInTheDocument();
		await user.click(screen.getByRole("switch", { name: "Show in menu bar" }));
		await waitFor(() =>
			expect(invoke).toHaveBeenCalledWith("set_app_presence", { dock: true, tray: false })
		);
	});

	it("offers the Dock switch only on macOS by default", () => {
		const agent = vi.spyOn(window.navigator, "userAgent", "get");
		try {
			agent.mockReturnValue("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36");
			const windows = render(
				<SnackbarProvider>
					<AppPresenceCard presence={{ dock: true, tray: true }} />
				</SnackbarProvider>
			);
			expect(screen.queryByRole("switch", { name: "Show in Dock" })).not.toBeInTheDocument();
			windows.unmount();

			agent.mockReturnValue(
				"Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15"
			);
			render(
				<SnackbarProvider>
					<AppPresenceCard presence={{ dock: true, tray: true }} />
				</SnackbarProvider>
			);
			expect(screen.getByRole("switch", { name: "Show in Dock" })).toBeInTheDocument();
		} finally {
			agent.mockRestore();
		}
	});
});
