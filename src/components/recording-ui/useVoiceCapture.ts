import { useCallback, useEffect, useRef, useState } from "react";
import { invokeCommand } from "@src/tauri/invoke";
import { listenEvent } from "@src/tauri/events";

/**
 * Rust-side voice capture lifecycle: start cpal, stop + transcribe in
 * one round trip, the max-duration auto-stop timer, and the unmount
 * cleanup that must never leak the microphone. All the mic logic that
 * used to live inline in RecordButton, extracted so the component tree
 * only renders.
 *
 * Phases: starting (`micStarting`) -> recording (`isRecording`) ->
 * transcribing (reported through `onTranscribing`, ended by exactly one
 * of `onTranscript` / `onTranscriptionError`, or by nothing at all once
 * the attempt was abandoned). `isRecording` is true only while the
 * microphone is really capturing: it is set after the start resolved
 * and cleared the moment a stop is issued, so the timer, the stop
 * button and the time-limit countdown never outlive the capture.
 */

// Exact Rust-side error string from src-tauri/src/voice.rs
// stop_capture: there was no capture to stop (already stopped, or
// abandoned natively on a page swap). A typed IPC error enum was
// considered and deferred - the string is the contract and is pinned by
// Rust tests in voice.rs.
export const NOT_RECORDING = "not recording";

function errorText(error: unknown): string {
	if (typeof error === "string") return error;
	const message = (error as { message?: unknown } | null)?.message;
	return typeof message === "string" ? message : String(error);
}

/** The stop found no capture: there is nothing to transcribe or retry. */
export function wasNotRecording(error: unknown): boolean {
	return errorText(error) === NOT_RECORDING;
}

export function useVoiceCapture(options: {
	isRecording: boolean;
	setIsRecording: (recording: boolean) => void;
	/** the microphone stopped (by hand or at the time limit) or a retry
	 * began: a transcription is now running */
	onTranscribing: () => void;
	/** the running transcription finished with this text */
	onTranscript: (transcript: string) => void;
	/** the running transcription failed (including a backend cancel) */
	onTranscriptionError: (error: unknown) => void;
	/** the microphone could not be started */
	onStartError: (error: unknown) => void;
	onTimeLimit: () => void;
	/** the microphone died mid-recording (unplugged); what it recorded
	 * until then is being transcribed */
	onMicrophoneLost: () => void;
	/** the capture actually started (for announcements) */
	onRecordingStarted?: () => void;
	maxDurationMs?: number;
}) {
	const {
		isRecording,
		setIsRecording,
		onTranscribing,
		onTranscript,
		onTranscriptionError,
		onStartError,
		onTimeLimit,
		onMicrophoneLost,
		onRecordingStarted,
		maxDurationMs = 240_000
	} = options;

	const [status, setStatus] = useState("idle");
	const [micStarting, setMicStarting] = useState(false);
	const [micPermissionDenied, setMicPermissionDenied] = useState(false);
	/** why the last start failed; kept here (not in the dismissible
	 * banner) so the inline explanation survives closing the banner */
	const [startError, setStartError] = useState<unknown>(null);

	// Refs so the unmount cleanup always sees the live values.
	const timerRef = useRef<number | null>(null);
	const activeRecordingRef = useRef(false);
	const startingRef = useRef(false);
	// the device died before the start call had even resolved here
	const lostWhileStartingRef = useRef(false);
	const mountedRef = useRef(true);
	// set by page teardown, so a start that resolves afterwards
	// releases the mic instead of arming the timer on a page that is
	// already going away
	const tornDownRef = useRef(false);
	// the transcription whose outcome is still wanted: bumped by every
	// new attempt and by abandonTranscription, so a result or error that
	// settles for an older (cancelled) attempt is dropped
	const attemptRef = useRef(0);
	// keep the latest callbacks reachable from the timer/unmount closures
	const callbacksRef = useRef({
		setIsRecording,
		onTranscribing,
		onTranscript,
		onTranscriptionError,
		onStartError,
		onTimeLimit,
		onMicrophoneLost,
		onRecordingStarted
	});
	useEffect(() => {
		callbacksRef.current = {
			setIsRecording,
			onTranscribing,
			onTranscript,
			onTranscriptionError,
			onStartError,
			onTimeLimit,
			onMicrophoneLost,
			onRecordingStarted
		};
	});

	// Shared teardown for pagehide and React unmount. Idempotent: the
	// active flag flips before the stop is fired, so pagehide + unmount
	// (either order, or twice) never double-stop. The stop's WAV bytes
	// are discarded - a dying page must not kick off a transcription.
	// Native abandonment in voice.rs (wired to page load / window
	// destroy / app exit) is the backstop for when this JS never runs at
	// all.
	const teardownRecording = useCallback(() => {
		tornDownRef.current = true;
		if (timerRef.current !== null) {
			clearTimeout(timerRef.current);
			timerRef.current = null;
		}
		if (activeRecordingRef.current) {
			activeRecordingRef.current = false;
			invokeCommand("stopVoiceCapture").catch(() => {});
		}
	}, []);

	/** The page teardown took the microphone away while this recorder is
	 * still on screen: leave the recording state and say so. */
	const reportTornDown = useCallback((): void => {
		callbacksRef.current.setIsRecording(false);
		setStatus("idle");
		callbacksRef.current.onTranscriptionError(NOT_RECORDING);
	}, []);

	// If the component goes away mid-recording (user ends the chat),
	// stop the timer and release the Rust-side microphone.
	useEffect(() => {
		mountedRef.current = true;
		return () => {
			mountedRef.current = false;
			teardownRecording();
		};
	}, [teardownRecording]);

	// A page swap can discard this component without ever running React
	// unmount cleanup (client-router view transitions keep the document
	// alive while replacing islands; hard navigations replace it
	// outright); pagehide is the browser's own "this page is going away"
	// signal, so it gets the same best-effort teardown (see
	// teardownRecording for the native backstop).
	//
	// The signal can also be sent to a page that then stays (the updater
	// lets the page save before an install, and the install can fail), so
	// a recording ended here is reported like any other that stopped
	// underneath the person, instead of leaving a running clock over a
	// dead microphone.
	useEffect(() => {
		const onPageHide = () => {
			const wasRecording = activeRecordingRef.current;
			teardownRecording();
			if (wasRecording) reportTornDown();
		};
		window.addEventListener("pagehide", onPageHide);
		return () => window.removeEventListener("pagehide", onPageHide);
	}, [teardownRecording, reportTornDown]);

	/** Run one transcription attempt and report its outcome - unless the
	 * recorder is gone or the attempt was abandoned meanwhile (a
	 * transcript nobody is waiting for must not reach the chat). */
	const runTranscription = useCallback(
		async (transcribe: () => Promise<{ transcript: string }>): Promise<void> => {
			const attempt = ++attemptRef.current;
			const wanted = () => mountedRef.current && attemptRef.current === attempt;
			callbacksRef.current.onTranscribing();
			try {
				const result = await transcribe();
				if (wanted()) callbacksRef.current.onTranscript(result.transcript);
			} catch (error) {
				if (wanted()) callbacksRef.current.onTranscriptionError(error);
			}
		},
		[]
	);

	/** Stop the microphone and transcribe in ONE round trip (the WAV
	 * bytes never cross to the webview and back). The single stop path:
	 * the button, the keyboard shortcut and the time limit all end here,
	 * so they cannot drift apart. The recording state ends the moment
	 * the stop is issued - the call itself resolves only when the
	 * transcription is done, and the mic is not live for any of that. A
	 * rejection is a TRANSCRIPTION failure (including a cancel): the
	 * backend releases the device before anything can fail. */
	const stopAndTranscribe = useCallback(async (): Promise<void> => {
		if (timerRef.current !== null) {
			clearTimeout(timerRef.current);
			timerRef.current = null;
		}
		callbacksRef.current.setIsRecording(false);
		setStatus("idle");
		// already stopped (a second press before the first one rendered):
		// nothing to send to the backend
		if (!activeRecordingRef.current) return;
		activeRecordingRef.current = false;
		await runTranscription(() => invokeCommand("stopAndTranscribe"));
	}, [runTranscription]);

	/** The device is gone: no more audio will arrive, so end the
	 * recording now instead of letting the person talk into it. */
	const endLostRecording = useCallback((): void => {
		callbacksRef.current.onMicrophoneLost();
		void stopAndTranscribe();
	}, [stopAndTranscribe]);

	useEffect(() => {
		let disposed = false;
		let unlisten: (() => void) | undefined;
		listenEvent("voiceCaptureFailed", (reason) => {
			if (disposed) return;
			if (activeRecordingRef.current) {
				console.error("the microphone was lost while recording:", reason);
				endLostRecording();
			} else if (startingRef.current) {
				lostWhileStartingRef.current = true;
			}
		})
			.then((stop) => {
				if (disposed) stop();
				else unlisten = stop;
			})
			.catch((err) => console.error("failed to listen for a lost microphone", err));
		return () => {
			disposed = true;
			unlisten?.();
		};
	}, [endLostRecording]);

	const toggleRecording = useCallback(async (): Promise<void> => {
		if (isRecording) {
			await stopAndTranscribe();
			return;
		}
		// one start at a time: a second press while the device opens
		// must not open it twice
		if (startingRef.current) return;
		startingRef.current = true;
		lostWhileStartingRef.current = false;
		setStatus("starting mic...");
		setMicStarting(true);
		// a fresh recording clears any earlier teardown state
		tornDownRef.current = false;
		try {
			await invokeCommand("startVoiceCapture");
			if (!mountedRef.current || tornDownRef.current) {
				// unmounted or the page began going away while the
				// start was in flight: cleanup already ran and saw
				// no active recording, so release the mic now
				// instead of arming the 4-minute timer
				invokeCommand("stopVoiceCapture").catch(() => {});
				if (mountedRef.current) reportTornDown();
				return;
			}
			activeRecordingRef.current = true;
			timerRef.current = window.setTimeout(() => {
				timerRef.current = null;
				callbacksRef.current.onTimeLimit();
				void stopAndTranscribe();
			}, maxDurationMs);
			// only now: the first start in a session can take a moment
			// (CoreAudio device init), and a "recording" readout and
			// running clock before the device captures would invite
			// words that are never recorded (the spinner covers the
			// wait)
			callbacksRef.current.setIsRecording(true);
			setStartError(null);
			setStatus("recording");
			callbacksRef.current.onRecordingStarted?.();
			if (lostWhileStartingRef.current) endLostRecording();
		} catch (error) {
			console.error("Error accessing microphone:", error);
			setStatus("idle");
			setMicPermissionDenied(true);
			setStartError(error);
			callbacksRef.current.onStartError(error);
		} finally {
			startingRef.current = false;
			setMicStarting(false);
		}
	}, [isRecording, stopAndTranscribe, endLostRecording, reportTornDown, maxDurationMs]);

	const retryAfterPermissionError = useCallback(() => {
		setMicPermissionDenied(false);
		void toggleRecording();
	}, [toggleRecording]);

	/** Transcribe the recording the backend kept after a failed
	 * transcription (commands/ai.rs RETAINED_CAPTURE) once more, instead
	 * of having the person say it all again. */
	const retryTranscription = useCallback(
		(): Promise<void> => runTranscription(() => invokeCommand("retryLastTranscription")),
		[runTranscription]
	);

	/** Stop caring about the running transcription (the user cancelled
	 * it): whatever it settles with later is ignored. */
	const abandonTranscription = useCallback(() => {
		attemptRef.current += 1;
	}, []);

	/** Drop the recording kept for a retry (best effort: a new recording
	 * supersedes it anyway). */
	const discardRetainedRecording = useCallback(() => {
		invokeCommand("discardLastTranscription").catch(() => {});
	}, []);

	return {
		status,
		micStarting,
		micPermissionDenied,
		startError,
		toggleRecording,
		retryAfterPermissionError,
		retryTranscription,
		abandonTranscription,
		discardRetainedRecording,
		secondsRemaining: maxDurationMs / 1000
	};
}
