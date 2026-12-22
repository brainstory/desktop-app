import { useEffect, useRef, useState } from "react";
import { invokeCommand } from "@src/tauri/invoke";
import { normalizeApiError } from "@helpers/helpers";

import Button from "@ds/Button";
import { useSnackbar } from "@ds/Snackbar";
import { Card } from "./ProfileCards";

interface InputDevice {
	name: string;
	isDefault: boolean;
}

/** Peak-level verdict for the 2-second test recording. */
export function levelVerdict(peak: number): { label: string; ok: boolean } {
	if (peak < 0.005) return { label: "Silence - nothing was picked up", ok: false };
	if (peak < 0.02) return { label: "Very quiet - check the mic boom or gain", ok: false };
	if (peak > 0.99) return { label: "Clipping - lower the input gain", ok: false };
	return { label: "Healthy level", ok: true };
}

/**
 * Microphone selection: the system default or a named device, with a
 * two-second test recording that reports the peak level so the wrong
 * device is visible before talking into it.
 */
export function MicrophoneCard() {
	const { openSnackbar } = useSnackbar();
	const [devices, setDevices] = useState<InputDevice[] | null>(null);
	const [selected, setSelected] = useState<string>("");
	const [isTesting, setIsTesting] = useState(false);
	const [testPeak, setTestPeak] = useState<number | null>(null);
	// Overlapping picks: the select stays optimistic while a save is in
	// flight, then settles on the newest choice the backend accepted (the
	// same guard as AppPresenceCard), so a failed save never leaves the
	// select naming a device that is not the one in use.
	const seqRef = useRef(0);
	const pendingRef = useRef(0);
	const confirmedRef = useRef({ seq: 0, name: "" });

	useEffect(() => {
		let isCurrent = true;
		Promise.all([invokeCommand("listInputDevices"), invokeCommand("getInputDevice")])
			.then(([list, stored]) => {
				if (!isCurrent) return;
				setDevices(list);
				// a choice already made (and confirmed) while this read was
				// in flight is newer than its answer
				if (confirmedRef.current.seq === 0) {
					confirmedRef.current = { seq: 0, name: stored.name };
					if (pendingRef.current === 0) setSelected(stored.name);
				}
			})
			.catch((err) => {
				console.error("could not list microphones", err);
				if (isCurrent) setDevices([]);
			});
		return () => {
			isCurrent = false;
		};
	}, []);

	const save = (name: string): void => {
		const seq = ++seqRef.current;
		pendingRef.current += 1;
		setSelected(name);
		// a level measured on the previous device says nothing about this one
		setTestPeak(null);
		invokeCommand("setInputDevice", { name })
			.then(() => {
				if (seq > confirmedRef.current.seq) confirmedRef.current = { seq, name };
			})
			.catch((err) => {
				console.error("could not save the microphone choice", err);
				openSnackbar(
					false,
					`Couldn't save the microphone choice: ${normalizeApiError(err)}`
				);
			})
			.finally(() => {
				pendingRef.current -= 1;
				if (pendingRef.current === 0) setSelected(confirmedRef.current.name);
			});
	};

	const runTest = (): void => {
		const seq = seqRef.current;
		setIsTesting(true);
		setTestPeak(null);
		invokeCommand("testInputDevice")
			.then((result) => {
				// another device was picked meanwhile: this level is not its
				if (seqRef.current === seq) setTestPeak(result.peak);
			})
			.catch((err) => {
				console.error("microphone test failed", err);
				// the backend names the reason (no microphone found, a
				// recording is in progress): pass it on
				openSnackbar(
					false,
					`Couldn't record from the microphone: ${normalizeApiError(err)}`
				);
			})
			.finally(() => setIsTesting(false));
	};

	const storedMissing =
		devices !== null && selected !== "" && !devices.some((d) => d.name === selected);

	return (
		<Card columns={3} title="Microphone">
			<div className="flex flex-col gap-3">
				<label htmlFor="mic-select" className="text-sm font-medium text-stone-900">
					Recording device
				</label>
				<select
					id="mic-select"
					value={selected}
					onChange={(e) => save(e.target.value)}
					className="border border-stone-300 text-stone-900 text-sm rounded-lg focus:ring-accent-500 focus:border-accent-500 block w-full p-2 bg-white"
				>
					<option value="">System default</option>
					{/* the stored device is unplugged: without its own option
					    the select would show "System default" while the
					    preference stays stored (and could not be changed to
					    the default, which already looked selected) */}
					{storedMissing && <option value={selected}>{selected} (not connected)</option>}
					{(devices ?? []).map((device) => (
						<option key={device.name} value={device.name}>
							{device.name}
							{device.isDefault ? " (default)" : ""}
						</option>
					))}
				</select>
				<div className="flex items-center gap-3">
					<Button variant="bordered" onClick={runTest} disabled={isTesting}>
						{isTesting ? "Recording 2s..." : "Test"}
					</Button>
					{testPeak !== null && (
						<span
							role="status"
							className={
								levelVerdict(testPeak).ok
									? "text-sm text-green-700"
									: "text-sm text-amber-700"
							}
						>
							{levelVerdict(testPeak).label}
						</span>
					)}
				</div>
				<p className="text-xs text-stone-500">
					The test records two seconds and reports the loudest moment. The choice applies
					to the next recording.
				</p>
			</div>
		</Card>
	);
}

export default MicrophoneCard;
