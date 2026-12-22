import { afterEach, describe, expect, it, vi } from "vitest";
import { act, render, screen, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { cleanStores } from "nanostores";

import { mockInvoke } from "@src/test/mock-tauri";
import DownloadProgressPill from "./DownloadProgressPill";
import { $downloads, markDownloadStarting, type DownloadsState } from "./downloadStore";

const IDLE: DownloadsState = { active: {}, paused: {}, failures: {} };

/** Render the pill with the backend reporting no downloads of its own. */
async function renderPill(state: Partial<DownloadsState> = {}) {
	mockInvoke({ list_models: () => ({ llm: [], stt: [] }) });
	const view = render(<DownloadProgressPill />);
	// let the mount-time rehydration settle before setting the state
	await act(async () => {});
	act(() => $downloads.set({ ...IDLE, ...state }));
	return view;
}

afterEach(() => {
	$downloads.set(IDLE);
	cleanStores($downloads);
});

describe("DownloadProgressPill", () => {
	it("renders nothing when there is nothing to say", async () => {
		const { container } = await renderPill();
		expect(container).toBeEmptyDOMElement();
	});

	it("shows a paused download the backend still holds after a full page load", async () => {
		mockInvoke({
			list_models: () => ({
				llm: [
					{
						id: "big",
						label: "Big model",
						downloading: false,
						paused: true,
						progress: 37
					}
				],
				stt: []
			})
		});
		render(<DownloadProgressPill />);
		expect(await screen.findByText("Big model")).toBeInTheDocument();
		expect(screen.getByText("Paused · 37%")).toBeInTheDocument();
		expect(screen.getByRole("link")).toHaveAttribute("href", "/profile?tab=aiModels");
	});

	it("counts a download being resumed once", async () => {
		await renderPill({ paused: { m1: { pct: 40, label: "Model 1" } } });
		expect(screen.getByText("Paused · 40%")).toBeInTheDocument();
		act(() => markDownloadStarting("m1", "Model 1"));
		expect(screen.getByText("Model 1")).toBeInTheDocument();
		expect(screen.getByText("downloading…")).toBeInTheDocument();
		expect(screen.queryByText(/2 models/)).not.toBeInTheDocument();
	});

	it("does not call paused downloads 'downloading'", async () => {
		await renderPill({
			paused: { m1: { pct: 40, label: "Model 1" }, m2: { pct: 10, label: "Model 2" } }
		});
		expect(screen.getByText("2 downloads paused")).toBeInTheDocument();
		expect(screen.queryByText(/downloading/)).not.toBeInTheDocument();

		act(() =>
			$downloads.set({
				active: { m3: { pct: 5, label: "Model 3" } },
				paused: { m1: { pct: 40, label: "Model 1" }, m2: { pct: 10, label: "Model 2" } },
				failures: {}
			})
		);
		expect(screen.getByText("1 model downloading")).toBeInTheDocument();
		expect(screen.getByText("2 paused")).toBeInTheDocument();
	});

	it("offers no dismiss next to another model's progress", async () => {
		await renderPill({
			active: { a: { pct: 40, label: "Model A" } },
			failures: { b: { label: "Model B", message: "boom", kind: "download" } }
		});
		expect(screen.getByText("Model A")).toBeInTheDocument();
		// a × beside A's progress bar would read as "cancel A"
		expect(
			screen.queryByRole("button", { name: "Dismiss download failure" })
		).not.toBeInTheDocument();
		expect($downloads.get().failures).toHaveProperty("b");
	});

	it("dismisses the failure it shows, from a button outside the link", async () => {
		await renderPill({
			failures: { b: { label: "Model B", message: "boom", kind: "download" } }
		});
		expect(screen.getByText("Download failed — review")).toBeInTheDocument();
		const dismiss = screen.getByRole("button", { name: "Dismiss download failure" });
		expect(within(screen.getByRole("link")).queryByRole("button")).not.toBeInTheDocument();
		await userEvent.click(dismiss);
		expect($downloads.get().failures).toEqual({});
	});

	it("does not call a model that failed to load a failed download", async () => {
		await renderPill({
			failures: {
				b: {
					label: "Model B",
					message: "Downloaded, but turning it on failed: not enough memory",
					kind: "load"
				}
			}
		});
		expect(screen.getByText("Downloaded, but not turned on — review")).toBeInTheDocument();
		expect(screen.queryByText(/Download failed/)).not.toBeInTheDocument();
	});

	it("survives a backend that cannot list the models", async () => {
		const warn = vi.spyOn(console, "warn").mockImplementation(() => {});
		mockInvoke({
			list_models: () => {
				throw "backend busy";
			}
		});
		const { container } = render(<DownloadProgressPill />);
		await act(async () => {});
		expect(container).toBeEmptyDOMElement();
		warn.mockRestore();
	});
});
