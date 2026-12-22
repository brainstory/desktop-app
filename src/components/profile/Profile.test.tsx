import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";
import { mockedListen, mockInvoke } from "@src/test/mock-tauri";
import type { EventCallback } from "@tauri-apps/api/event";

import Profile from "./Profile";

// The AI models card has its own tests and IPC; keep it out of the way.
vi.mock("./AiModelsCard", () => ({ default: () => null }));

// Capture the daily-log save callback Profile hands its child.
const dailyLog = vi.hoisted(() => ({
	save: null as ((ids: number[]) => Promise<boolean>) | null
}));
const dailyLogData = vi.hoisted(() => ({
	latest: null as { id: number; enabled: boolean }[] | null
}));
vi.mock("./DailyLogSettingsCard", () => ({
	DailyLogSettingsCard: ({
		logFieldsData,
		saveSettings
	}: {
		logFieldsData: { id: number; enabled: boolean }[];
		saveSettings: (ids: number[]) => Promise<boolean>;
	}) => {
		dailyLog.save = saveSettings;
		dailyLogData.latest = logFieldsData;
		return null;
	}
}));

/** a backend call whose outcome the test settles explicitly */
function deferred<T>() {
	let resolve!: (value: T) => void;
	let reject!: (e: unknown) => void;
	const promise = new Promise<T>((res, rej) => {
		resolve = res;
		reject = rej;
	});
	return { promise, resolve, reject };
}

const userSettings = {
	user: { name: "Ada", timezone: "Europe/Berlin" },
	log: [],
	notifications: [],
	presence: { dock: true, tray: true },
	updates: { enabled: true }
};

describe("Profile", () => {
	it("shows an error with a working retry when settings fail to load", async () => {
		const user = userEvent.setup();
		let calls = 0;
		mockInvoke({
			get_user: () => ({ created_at: "2026-01-01T00:00:00", timezone: "UTC" }),
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => {
				calls += 1;
				if (calls === 1) throw new Error("db locked");
				return userSettings;
			}
		});
		render(<Profile />);
		expect(await screen.findByText("Couldn't load your settings")).toBeInTheDocument();

		await user.click(screen.getByRole("button", { name: "Try again" }));
		expect(await screen.findByText("General Information")).toBeInTheDocument();
		expect(screen.queryByText("Couldn't load your settings")).not.toBeInTheDocument();
		expect(calls).toBe(2);
	});

	it("shows the computer's-zone option rather than Etc/GMT when no timezone is stored", async () => {
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => ({ ...userSettings, user: { name: "Ada" } })
		});
		render(<Profile />);
		expect(await screen.findByRole("combobox", { name: "Your timezone" })).toHaveValue("");
	});

	it("labels the reminder hour with the stored timezone", async () => {
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => ({
				...userSettings,
				notifications: [
					{
						title: "Daily intention reminder",
						description: "A daily reminder.",
						value: "09:00",
						value_type: "time",
						enabled: false
					}
				]
			})
		});
		render(<Profile />);
		// the hour the picker edits is wall-clock time in the stored zone
		expect(await screen.findByText("Europe/Berlin time")).toBeInTheDocument();
	});

	it("shows the Updates card with the stored opt-out", async () => {
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => ({ ...userSettings, updates: { enabled: false } })
		});
		render(<Profile />);
		expect(
			await screen.findByRole("switch", { name: "Check for updates automatically" })
		).toHaveAttribute("aria-checked", "false");
		expect(screen.getByText(/Automatic update checks are off/)).toBeInTheDocument();
	});

	it("stacks App Presence and Updates as full-width rows, not side by side", async () => {
		mockInvoke({
			list_input_devices: () => [],
			get_input_device: () => ({ name: "" }),
			get_user_settings: () => userSettings
		});
		render(<Profile />);
		for (const title of ["App Presence", "Updates"]) {
			const card = (await screen.findByRole("heading", { name: title })).closest(
				"div.w-full"
			);
			// a full-width card in the 3-column grid, one per row
			expect(card?.className).toContain("lg:col-span-3");
		}
	});

	it("shows the updates-off warning above the tabs, on every tab", async () => {
		const user = userEvent.setup();
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => ({ ...userSettings, updates: { enabled: false } })
		});
		render(<Profile />);
		const warning = await screen.findByText(/Automatic update checks are off/);
		// rendered before the tab list in document order, not inside a card
		expect(
			warning.compareDocumentPosition(screen.getByRole("tablist")) &
				Node.DOCUMENT_POSITION_FOLLOWING
		).toBeTruthy();
		await user.click(screen.getByRole("tab", { name: "Daily Log Settings" }));
		expect(screen.getByText(/Automatic update checks are off/)).toBeInTheDocument();
	});

	it("saves daily log ids sorted numerically without touching the child's array", async () => {
		const user = userEvent.setup();
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => userSettings,
			save_user_settings: () => ({ id: "settings" })
		});
		render(<Profile />);
		await user.click(await screen.findByRole("tab", { name: "Daily Log Settings" }));
		await waitFor(() => expect(dailyLog.save).not.toBeNull());

		// frozen: an in-place sort of the child's state would throw
		const childState = Object.freeze([10, 2, 1]) as number[];
		await act(async () => {
			await dailyLog.save!(childState);
		});
		await waitFor(() =>
			expect(vi.mocked(invoke)).toHaveBeenCalledWith("save_user_settings", {
				enabledLogQuestionIds: [1, 2, 10]
			})
		);
		expect(childState).toEqual([10, 2, 1]);
	});

	it("keeps the General form editable and retryable when a save fails", async () => {
		const user = userEvent.setup();
		// an earlier test's tab click left ?tab= in the shared jsdom URL
		window.history.replaceState(null, "", "/");
		const failed = deferred<{ id: string }>();
		const ok = deferred<{ id: string }>();
		const saves = [failed, ok];
		let loadCount = 0;
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => {
				loadCount += 1;
				return loadCount === 1
					? userSettings
					: { ...userSettings, user: { name: "Bob", timezone: "Europe/Berlin" } };
			},
			save_user_settings: () => saves.shift()!.promise
		});
		render(<Profile />);
		const nameInput = await screen.findByRole("textbox", { name: "Your name" });
		const saveButton = screen.getByRole("button", { name: /save/i });

		await user.clear(nameInput);
		await user.type(nameInput, "Bob");
		await user.click(saveButton);
		await act(async () => failed.reject(new Error("save failed")));

		// error surfaced, unsaved value kept, Save still retryable
		expect(await screen.findByText("save failed")).toBeInTheDocument();
		expect(nameInput).toHaveValue("Bob");
		expect(saveButton).toBeEnabled();

		await user.click(saveButton); // retry with the SAME values
		await act(async () => ok.resolve({ id: "settings" }));
		expect(await screen.findByText("Changes Saved!")).toBeInTheDocument();
		expect(nameInput).toHaveValue("Bob");
		expect(saveButton).toBeDisabled();
	});

	it("saves the General card without reloading settings or clobbering other cards' edits", async () => {
		const user = userEvent.setup();
		// an earlier test's tab click left ?tab= in the shared jsdom URL
		window.history.replaceState(null, "", "/");
		let loads = 0;
		let saves = 0;
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => {
				loads += 1;
				return {
					...userSettings,
					notifications: [
						{
							title: "Daily intention reminder",
							description: "A nudge to sit down and think",
							enabled: false,
							value: "09:00:00",
							value_type: "time"
						}
					]
				};
			},
			save_user_settings: () => {
				saves += 1;
				return { id: "settings" };
			}
		});
		render(<Profile />);
		const nameInput = await screen.findByRole("textbox", { name: "Your name" });
		// two "Save" buttons live on this tab: General's, then Notifications'
		const saveButtons = await screen.findAllByRole("button", { name: "Save" });
		const generalSave = saveButtons[0]!;
		const notificationsSave = saveButtons[1]!;
		await user.clear(nameInput);
		await user.type(nameInput, "Bob");

		// an unsaved edit in the Notifications card
		const reminderToggle = await screen.findByRole("switch", {
			name: /daily intention reminder/i
		});
		await user.click(reminderToggle);

		await user.click(generalSave);
		expect(await screen.findByText("Changes Saved!")).toBeInTheDocument();
		expect(nameInput).toHaveValue("Bob");

		// no settings reload after the save (it would hand the other
		// cards fresh data and wipe their unsaved edits)...
		expect(loads).toBe(1);
		// ...and the notification edit survived
		expect(reminderToggle).toHaveAttribute("aria-checked", "true");
		expect(notificationsSave).toBeEnabled();
		expect(saves).toBe(1);
	});

	it("follows a reminder toggle made from the tray menu", async () => {
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => ({
				...userSettings,
				notifications: [
					{
						title: "Daily intention reminder",
						description: "A daily reminder.",
						value: "09:00",
						value_type: "time",
						enabled: false
					}
				]
			})
		});
		// capture the backend event handlers Profile subscribes to
		const handlers: Record<string, EventCallback<unknown>[]> = {};
		mockedListen.mockImplementation(async (event, handler) => {
			(handlers[event] ??= []).push(handler);
			return () => {};
		});
		try {
			render(<Profile />);
			const toggle = await screen.findByRole("switch", {
				name: /daily intention reminder/i
			});
			expect(toggle).toHaveAttribute("aria-checked", "false");

			// the tray checkbox flipped the setting behind the cached page
			act(() => {
				for (const handler of handlers["user-settings-changed"] ?? []) {
					handler({
						event: "user-settings-changed",
						id: 0,
						payload: { reminderEnabled: true }
					});
				}
			});
			expect(toggle).toHaveAttribute("aria-checked", "true");
			// no settings reload and no save were triggered by the event
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "get_user_settings")
			).toHaveLength(1);
			expect(
				vi.mocked(invoke).mock.calls.filter(([c]) => c === "save_user_settings")
			).toHaveLength(0);
		} finally {
			mockedListen.mockReset();
			mockedListen.mockImplementation(async () => () => {});
		}
	});

	it("resolves the daily log save with false and reports the error, then true on retry", async () => {
		const user = userEvent.setup();
		// start from the General tab regardless of earlier tab clicks
		window.history.replaceState(null, "", "/");
		let calls = 0;
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => userSettings,
			save_user_settings: () => {
				calls += 1;
				if (calls === 1) throw new Error("log save failed");
				return { id: "settings" };
			}
		});
		render(<Profile />);
		await user.click(await screen.findByRole("tab", { name: "Daily Log Settings" }));
		await waitFor(() => expect(dailyLog.save).not.toBeNull());

		let outcome: boolean | undefined;
		await act(async () => {
			outcome = await dailyLog.save!([2, 1]);
		});
		expect(outcome).toBe(false);
		expect(await screen.findByText("log save failed")).toBeInTheDocument();

		let retry: boolean | undefined;
		await act(async () => {
			retry = await dailyLog.save!([1, 2]);
		});
		expect(retry).toBe(true);
		expect(await screen.findByText("Changes Saved!")).toBeInTheDocument();
	});

	it("shows saved notification values again after leaving the tab and returning", async () => {
		const user = userEvent.setup();
		window.history.replaceState(null, "", "/");
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => ({
				...userSettings,
				notifications: [
					{
						title: "Daily intention reminder",
						description: "A daily reminder.",
						value: "09:00:00",
						value_type: "time",
						enabled: false
					}
				]
			}),
			save_user_settings: () => ({ id: "settings" })
		});
		render(<Profile />);
		await user.click(await screen.findByRole("switch", { name: /daily intention reminder/i }));
		await user.click(screen.getAllByRole("button", { name: "Save" })[1]!);
		expect(await screen.findByText("Changes Saved!")).toBeInTheDocument();

		// the tab's cards unmount and re-seed from Profile's cache
		await user.click(screen.getByRole("tab", { name: "AI Models" }));
		await user.click(screen.getByRole("tab", { name: "General" }));

		const toggle = await screen.findByRole("switch", { name: /daily intention reminder/i });
		expect(toggle).toHaveAttribute("aria-checked", "true");
		// ...as the stored state: nothing to save, and a later save of the
		// hour alone would not write the old "off" back
		expect(screen.getAllByRole("button", { name: "Save" })[1]).toBeDisabled();
		// no reload was needed for that
		expect(
			vi.mocked(invoke).mock.calls.filter(([c]) => c === "get_user_settings")
		).toHaveLength(1);
	});

	it("keeps a saved hour when the tray toggles the reminder afterwards", async () => {
		const user = userEvent.setup();
		window.history.replaceState(null, "", "/");
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => ({
				...userSettings,
				notifications: [
					{
						title: "Daily intention reminder",
						description: "A daily reminder.",
						value: "09:00:00",
						value_type: "time",
						enabled: true
					}
				]
			}),
			save_user_settings: () => ({ id: "settings" })
		});
		const handlers: Record<string, EventCallback<unknown>[]> = {};
		mockedListen.mockImplementation(async (event, handler) => {
			(handlers[event] ??= []).push(handler);
			return () => {};
		});
		const trayToggle = (reminderEnabled: boolean) =>
			act(() => {
				for (const handler of handlers["user-settings-changed"] ?? []) {
					handler({
						event: "user-settings-changed",
						id: 0,
						payload: { reminderEnabled }
					});
				}
			});
		try {
			render(<Profile />);
			const hour = await screen.findByLabelText("Daily intention reminder hour");
			const toggle = screen.getByRole("switch", { name: /daily intention reminder/i });
			const save = screen.getAllByRole("button", { name: "Save" })[1]!;
			fireEvent.change(hour, { target: { value: "17:00" } });
			await user.click(save);
			expect(await screen.findByText("Changes Saved!")).toBeInTheDocument();

			// off and on again from the tray: the card follows both times,
			// never looks edited, and keeps the hour that was saved
			trayToggle(false);
			expect(toggle).toHaveAttribute("aria-checked", "false");
			expect(save).toBeDisabled();
			trayToggle(true);
			expect(toggle).toHaveAttribute("aria-checked", "true");
			expect(save).toBeDisabled();
			expect(hour).toHaveValue("17:00");
		} finally {
			mockedListen.mockReset();
			mockedListen.mockImplementation(async () => () => {});
		}
	});

	it("hands the daily log card its saved selection when the tab is reopened", async () => {
		const user = userEvent.setup();
		window.history.replaceState(null, "", "/");
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => ({
				...userSettings,
				log: [
					{ id: 1, label: "sleep", question_text: "Slept well?", enabled: true },
					{ id: 2, label: "sport", question_text: "Exercised?", enabled: false }
				]
			}),
			save_user_settings: () => ({ id: "settings" })
		});
		render(<Profile />);
		await user.click(await screen.findByRole("tab", { name: "Daily Log Settings" }));
		await waitFor(() => expect(dailyLogData.latest).toHaveLength(2));
		await act(async () => {
			await dailyLog.save!([2]);
		});
		await user.click(screen.getByRole("tab", { name: "General" }));
		dailyLogData.latest = null;
		await user.click(screen.getByRole("tab", { name: "Daily Log Settings" }));
		await waitFor(() =>
			expect(dailyLogData.latest?.map(({ id, enabled }) => ({ id, enabled }))).toEqual([
				{ id: 1, enabled: false },
				{ id: 2, enabled: true }
			])
		);
	});

	it("keeps presence and quick capture saves across a tab switch", async () => {
		const user = userEvent.setup();
		window.history.replaceState(null, "", "/");
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => ({ ...userSettings, quick_capture: true }),
			set_app_presence: () => null,
			set_quick_capture_enabled: () => null
		});
		render(<Profile />);
		await user.click(await screen.findByRole("switch", { name: "Show in menu bar" }));
		await user.click(screen.getByRole("switch", { name: "Global shortcut" }));
		await waitFor(() => expect(screen.getAllByText("Saved").length).toBeGreaterThan(0));
		await waitFor(() =>
			expect(vi.mocked(invoke)).toHaveBeenCalledWith(
				"set_quick_capture_enabled",
				expect.anything()
			)
		);

		await user.click(screen.getByRole("tab", { name: "AI Models" }));
		await user.click(screen.getByRole("tab", { name: "General" }));

		expect(await screen.findByRole("switch", { name: "Show in menu bar" })).toHaveAttribute(
			"aria-checked",
			"false"
		);
		expect(screen.getByRole("switch", { name: "Global shortcut" })).toHaveAttribute(
			"aria-checked",
			"false"
		);
	});

	it("releases the settings listener when the page left before it registered", async () => {
		mockInvoke({
			get_input_device: () => ({ name: "" }),
			list_input_devices: () => [],
			get_user_settings: () => userSettings
		});
		const unlisten = vi.fn();
		let register!: () => void;
		mockedListen.mockImplementation((event) =>
			event === "user-settings-changed"
				? new Promise((resolve) => {
						register = () => resolve(unlisten);
					})
				: Promise.resolve(() => {})
		);
		try {
			const view = render(<Profile />);
			await screen.findByText("General Information");
			view.unmount();
			expect(unlisten).not.toHaveBeenCalled();
			// the registration resolves only now, after cleanup ran
			await act(async () => register());
			expect(unlisten).toHaveBeenCalledTimes(1);
		} finally {
			mockedListen.mockReset();
			mockedListen.mockImplementation(async () => () => {});
		}
	});
});
