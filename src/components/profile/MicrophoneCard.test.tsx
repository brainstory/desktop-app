import { afterEach, describe, expect, it, vi } from "vitest";
import { fireEvent, render, screen, waitFor } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";

import { mockInvoke } from "@src/test/mock-tauri";
import { SnackbarProvider } from "@ds/Snackbar";
import { MicrophoneCard, levelVerdict } from "./MicrophoneCard";

const devices = [
	{ name: "MacBook Microphone", isDefault: true },
	{ name: "Headset", isDefault: false }
];

describe("levelVerdict", () => {
	it("classifies silence, quiet, healthy and clipping levels", () => {
		expect(levelVerdict(0.001).ok).toBe(false);
		expect(levelVerdict(0.01).ok).toBe(false);
		expect(levelVerdict(0.3).ok).toBe(true);
		expect(levelVerdict(1.0).ok).toBe(false);
	});
});

describe("MicrophoneCard", () => {
	afterEach(() => {
		vi.mocked(invoke).mockClear();
	});

	it("lists devices, saves the choice, and reports the test level", async () => {
		mockInvoke({
			list_input_devices: () => devices,
			get_input_device: () => ({ name: "Headset" }),
			set_input_device: () => null,
			test_input_device: () => ({ peak: 0.42 })
		});
		render(
			<SnackbarProvider>
				<MicrophoneCard />
			</SnackbarProvider>
		);
		const select = await screen.findByLabelText("Recording device");
		await waitFor(() => expect(select).toHaveValue("Headset"));

		// switching devices persists immediately
		fireEvent.change(select, { target: { value: "" } });
		await waitFor(() => expect(invoke).toHaveBeenCalledWith("set_input_device", { name: "" }));

		// the test recording reports a healthy level
		fireEvent.click(screen.getByRole("button", { name: "Test" }));
		expect(await screen.findByText("Healthy level")).toBeInTheDocument();
	});

	it("warns when the test hears nothing", async () => {
		mockInvoke({
			list_input_devices: () => devices,
			get_input_device: () => ({ name: "" }),
			test_input_device: () => ({ peak: 0.0001 })
		});
		render(
			<SnackbarProvider>
				<MicrophoneCard />
			</SnackbarProvider>
		);
		await screen.findByLabelText("Recording device");
		fireEvent.click(screen.getByRole("button", { name: "Test" }));
		expect(await screen.findByText(/nothing was picked up/i)).toBeInTheDocument();
	});

	it("goes back to the device in use when saving the choice fails, and says why", async () => {
		mockInvoke({
			list_input_devices: () => devices,
			get_input_device: () => ({ name: "Headset" }),
			set_input_device: () => {
				throw new Error("database is locked");
			}
		});
		render(
			<SnackbarProvider>
				<MicrophoneCard />
			</SnackbarProvider>
		);
		const select = await screen.findByLabelText("Recording device");
		await waitFor(() => expect(select).toHaveValue("Headset"));
		fireEvent.change(select, { target: { value: "MacBook Microphone" } });
		expect(
			await screen.findByText("Couldn't save the microphone choice: database is locked")
		).toBeInTheDocument();
		// recordings keep using the headset, and the select says so
		await waitFor(() => expect(select).toHaveValue("Headset"));
	});

	it("drops the previous device's test verdict when the device changes", async () => {
		mockInvoke({
			list_input_devices: () => devices,
			get_input_device: () => ({ name: "" }),
			set_input_device: () => null,
			test_input_device: () => ({ peak: 0.42 })
		});
		render(
			<SnackbarProvider>
				<MicrophoneCard />
			</SnackbarProvider>
		);
		const select = await screen.findByLabelText("Recording device");
		await screen.findByRole("option", { name: "Headset" });
		fireEvent.click(screen.getByRole("button", { name: "Test" }));
		expect(await screen.findByText("Healthy level")).toBeInTheDocument();
		fireEvent.change(select, { target: { value: "Headset" } });
		expect(screen.queryByText("Healthy level")).not.toBeInTheDocument();
		await waitFor(() => expect(select).toHaveValue("Headset"));
	});

	it("ignores a test result that arrives after the device was changed", async () => {
		let finishTest!: (result: { peak: number }) => void;
		mockInvoke({
			list_input_devices: () => devices,
			get_input_device: () => ({ name: "" }),
			set_input_device: () => null,
			test_input_device: () =>
				new Promise((resolve) => {
					finishTest = resolve;
				})
		});
		render(
			<SnackbarProvider>
				<MicrophoneCard />
			</SnackbarProvider>
		);
		const select = await screen.findByLabelText("Recording device");
		await screen.findByRole("option", { name: "Headset" });
		fireEvent.click(screen.getByRole("button", { name: "Test" }));
		fireEvent.change(select, { target: { value: "Headset" } });
		finishTest({ peak: 0.42 });
		// the test is over, but its level was the other device's
		expect(await screen.findByRole("button", { name: "Test" })).toBeEnabled();
		expect(screen.queryByText("Healthy level")).not.toBeInTheDocument();
	});

	it("shows a stored device that is not connected, and lets the default be picked", async () => {
		mockInvoke({
			list_input_devices: () => [devices[0]],
			get_input_device: () => ({ name: "Headset" }),
			set_input_device: () => null
		});
		render(
			<SnackbarProvider>
				<MicrophoneCard />
			</SnackbarProvider>
		);
		const select = await screen.findByLabelText("Recording device");
		// not "System default": the headset is still the stored preference
		await waitFor(() => expect(select).toHaveValue("Headset"));
		expect(screen.getByRole("option", { name: "Headset (not connected)" })).toHaveProperty(
			"selected",
			true
		);
		fireEvent.change(select, { target: { value: "" } });
		await waitFor(() => expect(invoke).toHaveBeenCalledWith("set_input_device", { name: "" }));
		await waitFor(() => expect(select).toHaveValue(""));
		expect(screen.queryByRole("option", { name: /not connected/ })).not.toBeInTheDocument();
	});

	it("passes on the backend's reason when the test recording fails", async () => {
		mockInvoke({
			list_input_devices: () => devices,
			get_input_device: () => ({ name: "" }),
			test_input_device: () => {
				throw new Error("a recording is in progress");
			}
		});
		render(
			<SnackbarProvider>
				<MicrophoneCard />
			</SnackbarProvider>
		);
		await screen.findByLabelText("Recording device");
		fireEvent.click(screen.getByRole("button", { name: "Test" }));
		expect(
			await screen.findByText(
				"Couldn't record from the microphone: a recording is in progress"
			)
		).toBeInTheDocument();
	});
});
