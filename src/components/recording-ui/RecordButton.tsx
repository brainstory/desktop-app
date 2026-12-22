import { useState, useEffect, useRef, useContext } from "react";
import { AppContext } from "@src/components/chat/reusable/AppWrapper";
import { CONVERSATION_STATE, type ConversationState } from "@src/const";
import { cancelTranscriptionApi } from "@helpers/api/ai";
import { describeError } from "@helpers/describeError";
import { getInputMode, setInputMode } from "@helpers/storage";
import ChangeInputTypeButton from "./ChangeInputTypeButton";
import { useVoiceCapture, wasNotRecording } from "./useVoiceCapture";
import { isTranscriptionCancelled, isTransientTranscriptionError } from "./transcription";
import { MicButton, MicPermissionDenied } from "./MicButton";
import { micToggleLocked, type MicGate } from "./micGate";
import { RecordingWarnings, TextComposer, useRecordingWarnings } from "./RecordingWarnings";
import type { CoachResponseOutcome } from "@components/chat/useChatSession";

const TRANSCRIBING = "Transcribing…";

/** Controls that take Space (or Escape) themselves: the mic shortcut
 * must not steal the key from them. Cancelling a button's Space keydown
 * also cancels its click. */
const INTERACTIVE_TARGET = [
	"button",
	"a[href]",
	"summary",
	"audio",
	"video",
	"dialog",
	"[role=dialog]",
	"[role=button]",
	"[role=link]",
	"[role=switch]",
	"[role=checkbox]",
	"[role=radio]",
	"[role=tab]",
	"[role=menuitem]",
	"[role=option]",
	"[role=slider]"
].join(",");

interface RecordButtonProps {
	isRecording: boolean;
	isDisabledOverride?: boolean;
	/** the language model is still loading: recording and sending would
	 * only fail, typing is fine */
	modelLoading?: boolean;
	/** non-undefined: the mic is unusable (e.g. no speech model), reason shown */
	micBlockedReason?: string;
	/** the block is a passing one (something is still loading): it must
	 * not switch the recorder to typing */
	micBlockedTransient?: boolean;
	/** non-undefined: typed sends would only fail, reason shown */
	sendBlockedReason?: string;
	conversationState: ConversationState;
	setIsRecording: (recording: boolean) => void;
	setIsTranscribing: (transcribing: boolean) => void;
	onTranscript: (transcript: string) => void;
	getCoachResponse: () => Promise<CoachResponseOutcome>;
	time: number;
	resetTimer: () => void;
	isCompressed?: boolean | string | null;
}

function RecordButton({
	isRecording,
	isDisabledOverride,
	modelLoading = false,
	micBlockedReason,
	micBlockedTransient = false,
	sendBlockedReason,
	conversationState,
	setIsRecording,
	setIsTranscribing,
	onTranscript,
	getCoachResponse,
	time,
	resetTimer,
	isCompressed
}: RecordButtonProps) {
	const readyToSend = conversationState === CONVERSATION_STATE.ReadyToSendUserTranscript;
	// the stored preference, read once; a choice made in this session
	// wins over it and over the blocked-mic default below
	const [storedTextMode] = useState(() => getInputMode() === "text");
	const [chosenMode, setChosenMode] = useState<"text" | "voice" | null>(null);
	const [userTextInput, setUserTextInput] = useState("");
	/** the text last sent from the composer, which keeps it until the
	 * coach has answered */
	const sentTextRef = useRef<string | null>(null);
	const context = useContext(AppContext);
	const { warningType, setWarningType, errorMessage, setErrorMessage, dismiss } =
		useRecordingWarnings();
	/** the failed transcription's recording is still held by the backend
	 * and worth another attempt */
	const [canRetryTranscription, setCanRetryTranscription] = useState(false);
	/** text of the visually hidden live region (screen readers only; the
	 * visible recording timer is aria-live="off" so it doesn't chatter) */
	const [announcement, setAnnouncement] = useState("");
	/** local mirror of the parent's transcribing flag: this component needs
	 * it to offer the cancel affordance while a transcription runs */
	const [isTranscribingLocal, setIsTranscribingLocal] = useState(false);
	const updateTranscribing = (value: boolean): void => {
		setIsTranscribingLocal(value);
		setIsTranscribing(value);
	};

	// one-shot guard so the coach response fires once per ReadyToSend
	const respondedRef = useRef(false);

	const showError = (message: string): void => {
		setErrorMessage(message);
		setWarningType("error");
	};

	/** an error banner belongs to the attempt that produced it: a new
	 * attempt (recording, retry, typed message) starts without it */
	const clearWarnings = (): void => {
		dismiss();
		setCanRetryTranscription(false);
	};

	const reportError = (error: unknown): void => {
		console.error("recording/transcription failed", error);
		const described = describeError(error);
		showError(
			described.action ? `${described.message} ${described.action}` : described.message
		);
	};

	const handleStartError = (error: unknown): void => {
		// nothing is being transcribed, and the session must not go on
		// believing a recording is running
		updateTranscribing(false);
		setCanRetryTranscription(false);
		reportError(error);
	};

	const handleTranscriptionError = (error: unknown): void => {
		updateTranscribing(false);
		// the error itself is announced by the role="alert" banner; only
		// retract a stale "Transcribing…"
		setAnnouncement((current) => (current === TRANSCRIBING ? "" : current));
		setCanRetryTranscription(false);
		// a cancel: the UI is already back at idle, and a banner for a
		// button the person pressed would be noise
		if (isTranscriptionCancelled(error)) return;
		if (wasNotRecording(error)) {
			// the capture was already gone (the page was left and came
			// back, or the device was released underneath us): the raw
			// "not recording" explains nothing
			console.error("the recording had already stopped", error);
			showError("The recording had already stopped, so nothing was captured. Try again.");
			return;
		}
		// The backend keeps the audio of a failed transcription: offer
		// to run it again when another attempt can succeed (the endpoint
		// hiccupped, the model was still loading) instead of making the
		// person say it all once more.
		setCanRetryTranscription(isTransientTranscriptionError(error));
		reportError(error);
	};

	const handleTranscript = (transcript: string): void => {
		setAnnouncement("");
		setCanRetryTranscription(false);
		// silence or noise: there is nothing to send, and an empty
		// user message would only confuse the coach
		if (!transcript.trim()) {
			updateTranscribing(false);
			showError("No speech was heard. Try again, or type your message.");
			return;
		}
		// an earlier attempt's error is settled by this success (the
		// time-limit and lost-microphone notices stay: they explain this
		// very message)
		if (warningType === "error") dismiss();
		// The message first, then "transcription over": the parent tells
		// a spoken message from a typed one by the transcription still
		// being open when the message arrives.
		onTranscript(transcript);
		updateTranscribing(false);
	};

	const handleTranscribing = (): void => {
		updateTranscribing(true);
		setAnnouncement(TRANSCRIBING);
	};

	const voice = useVoiceCapture({
		isRecording,
		setIsRecording,
		// the stop call itself transcribes (one round trip), so the
		// transcribing state starts the moment the mic stops - by hand
		// or at the time limit - and the cancel affordance covers the
		// whole combined call
		onTranscribing: handleTranscribing,
		onTranscript: handleTranscript,
		onTranscriptionError: handleTranscriptionError,
		onStartError: handleStartError,
		onTimeLimit: () => setWarningType("timer"),
		onMicrophoneLost: () => setWarningType("microphone-lost"),
		onRecordingStarted: () => setAnnouncement("Recording started")
	});

	/** Stop waiting for a transcription. The backend cancels an external
	 * request at once and discards a local inference's result when it
	 * finishes; whatever the in-flight call settles with (the cancel
	 * error, or a transcript that won the race) is ignored. */
	const handleCancelTranscription = (): void => {
		voice.abandonTranscription();
		cancelTranscriptionApi().catch((err) =>
			console.error("failed to cancel the transcription", err)
		);
		updateTranscribing(false);
		setAnnouncement("");
	};

	const micGate: MicGate = {
		isRecording,
		micStarting: voice.micStarting,
		isDisabledOverride,
		modelLoading,
		micBlockedReason,
		conversationState
	};
	const micLocked = micToggleLocked(micGate);

	const handleMicToggle = (): void => {
		if (micLocked) return;
		// a new recording starts clean: the last attempt's error would
		// otherwise sit there as if this one had failed too
		if (!isRecording) clearWarnings();
		void voice.toggleRecording();
	};

	const handleMicRetry = (): void => {
		if (micLocked) return;
		clearWarnings();
		voice.retryAfterPermissionError();
	};

	// The retried transcript is sent like a new recording, so it waits
	// for everything a new recording waits for: a reply or summary that
	// is running would overwrite the message or never answer it.
	const retryLocked = micLocked || isRecording || readyToSend;

	const handleRetryTranscription = (): void => {
		if (retryLocked) return;
		clearWarnings();
		void voice.retryTranscription();
	};

	const handleDismissWarning = (): void => {
		// dismissing the error is declining the retry: the kept audio
		// leaves the backend's memory
		if (canRetryTranscription) voice.discardRetainedRecording();
		clearWarnings();
	};

	// Text is the default when the mic cannot be used at all - decided
	// while rendering, not once at mount: the lasting reasons (no speech
	// model) arrive after the first render, and the passing ones (a
	// draft still loading) are gone moments later. Never while the mic
	// is live: switching would unmount the only stop button.
	const micUnusable =
		Boolean(micBlockedReason) && !micBlockedTransient && !isRecording && !voice.micStarting;
	const isTextInput = chosenMode !== null ? chosenMode === "text" : storedTextMode || micUnusable;
	/** The composer is in use: from here on typing is this session's
	 * mode (not the stored preference). When the block clears, the
	 * microphone must not replace the field under the person's hands -
	 * the text would vanish and the next Space would start recording. */
	const keepComposer = (): void => setChosenMode("text");

	// Keyboard: Space toggles the mic with the same guards as the click
	// (and only when no field has focus - typing a space must stay
	// typing); Escape cancels a transcription. The mic button itself
	// stays focusable, so this is a shortcut, not the only path.
	// The handler reads live values through a ref updated each render
	// (the callbacksRef pattern from useVoiceCapture), so the listener
	// registers once instead of re-registering on every streamed token.
	const keydownStateRef = useRef({
		isTranscribing: isTranscribingLocal,
		isTextInput,
		micLocked,
		micPermissionDenied: voice.micPermissionDenied,
		handleCancelTranscription,
		handleMicToggle
	});
	// refs are written from an effect (never during render), after every
	// commit - before the next user keypress can arrive in practice
	useEffect(() => {
		keydownStateRef.current = {
			isTranscribing: isTranscribingLocal,
			isTextInput,
			micLocked,
			micPermissionDenied: voice.micPermissionDenied,
			handleCancelTranscription,
			handleMicToggle
		};
	});
	useEffect(() => {
		const onKeyDown = (event: KeyboardEvent): void => {
			// something else already acted on this key (a dialog closing
			// on Escape, a widget handling Space)
			if (event.defaultPrevented) return;
			const state = keydownStateRef.current;
			const target = event.target instanceof Element ? event.target : null;
			const tag = target?.tagName.toLowerCase();
			const inField =
				tag === "input" ||
				tag === "textarea" ||
				tag === "select" ||
				(target instanceof HTMLElement && target.isContentEditable);
			if (event.key === "Escape") {
				if (state.isTranscribing && !inField) {
					event.preventDefault();
					state.handleCancelTranscription();
				}
				return;
			}
			if (event.key !== " " || inField) return;
			// a held key auto-repeats: without this the repeat stops the
			// recording the first keydown started. Chords (Ctrl+Space,
			// Cmd+Space, Alt+Space) belong to the OS or other shortcuts.
			if (event.repeat || event.ctrlKey || event.metaKey || event.altKey) return;
			// a focused button, link or other control takes Space itself
			// (the mic button included: its own click toggles)
			if (target?.closest(INTERACTIVE_TARGET)) return;
			// not in typing mode: the mic button is not rendered there,
			// so a capture started from the keyboard would run with
			// nothing on screen showing it or able to stop it
			const micUsable = !state.isTextInput && !state.micPermissionDenied && !state.micLocked;
			if (micUsable) {
				event.preventDefault();
				state.handleMicToggle();
			}
		};
		window.addEventListener("keydown", onKeyDown);
		return () => window.removeEventListener("keydown", onKeyDown);
	}, []);

	useEffect(() => {
		if (readyToSend && !respondedRef.current) {
			respondedRef.current = true;
			resetTimer();
			getCoachResponse()
				.then((outcome) => {
					// the coach answered - clear the composer for the next
					// message. Otherwise (flagged, failed, cancelled) the
					// text stays so the user can edit and resend it. Text
					// that was never sent (typed since, while a failed
					// message was sent again) is not this answer's to clear.
					if (outcome === "sent") {
						setUserTextInput((current) =>
							current.trim() === sentTextRef.current ? "" : current
						);
					}
				})
				.catch((err) => console.error("coach response failed", err));
		}
		if (!readyToSend) {
			respondedRef.current = false;
		}
	}, [readyToSend, getCoachResponse, resetTimer]);

	function handleTextSend() {
		const trimmed = userTextInput.trim();
		// never overlap generations: one message at a time
		if (!trimmed || isDisabledOverride || modelLoading || sendBlockedReason) return;
		// a sent message leaves the last recording's error behind (and
		// with it the audio kept for a retry)
		handleDismissWarning();
		sentTextRef.current = trimmed;
		onTranscript(trimmed);
	}

	// why the last start failed, in its own words: independent of the
	// banner, whose dismissal must not turn "no microphone found" into
	// advice about permissions
	const startErrorMessage = (() => {
		if (voice.startError === null) return null;
		const described = describeError(voice.startError);
		return described.action ? `${described.message} ${described.action}` : described.message;
	})();

	return (
		<>
			<p className="sr-only" role="status" aria-live="polite">
				{announcement}
			</p>
			{isTextInput ? (
				<TextComposer
					value={userTextInput}
					onChange={(next) => {
						keepComposer();
						setUserTextInput(next);
					}}
					onFocus={keepComposer}
					onSend={handleTextSend}
					disabled={Boolean(isDisabledOverride)}
					sendLockedReason={
						sendBlockedReason ?? (modelLoading ? "Loading model…" : undefined)
					}
				/>
			) : voice.micPermissionDenied ? (
				<MicPermissionDenied
					errorMessage={startErrorMessage}
					onRetry={handleMicRetry}
					isDisabled={micLocked}
					isCompressed={isCompressed}
				/>
			) : (
				<MicButton
					isRecording={isRecording}
					isDisabled={micLocked}
					micStarting={voice.micStarting}
					elapsedSeconds={time}
					status={
						micBlockedReason && !isRecording
							? micBlockedReason
							: modelLoading && !isRecording
								? "Loading model…"
								: voice.status
					}
					onToggle={handleMicToggle}
					onAnimationTrigger={context.setSludgeman}
					isCompressed={isCompressed}
				/>
			)}
			{isTranscribingLocal && (
				<div className="text-center mt-1">
					<button
						type="button"
						className="text-xs text-stone-500 underline hover:no-underline"
						onClick={handleCancelTranscription}
					>
						Cancel transcription
					</button>
				</div>
			)}
			<RecordingWarnings
				warningType={warningType}
				errorMessage={errorMessage}
				onDismiss={handleDismissWarning}
				onRetry={canRetryTranscription ? handleRetryTranscription : undefined}
				retryLocked={retryLocked}
				secondsRemaining={voice.secondsRemaining - time}
				isRecording={isRecording}
			/>
			{/* not offered mid-recording: switching to typing unmounts the
			    mic button while the capture keeps running, leaving no way
			    to stop it until the time limit */}
			{!isRecording && !voice.micStarting && (
				<ChangeInputTypeButton
					isTextInput={isTextInput}
					onToggle={() => {
						const next = isTextInput ? "voice" : "text";
						setChosenMode(next);
						setInputMode(next);
					}}
				/>
			)}
		</>
	);
}

export default RecordButton;
