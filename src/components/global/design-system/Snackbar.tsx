import {
	createContext,
	useCallback,
	useContext,
	useEffect,
	useRef,
	useState,
	type ReactNode
} from "react";

export const SUCCESS_COPY = {
	DEFAULT: "Success!",
	SAVE: "Changes Saved!"
};

export const ERROR_COPY = {
	DEFAULT: "Something went wrong. Please try again.",
	SAVE: "Error saving changes. Please try again."
};

const AUTO_DISMISS_MS = 5000;

interface SnackbarProps {
	isSuccess: boolean;
	message: string;
	/** Called when the snackbar is dismissed (button or auto-dismiss). */
	onClose: () => void;
	/** optional inline action, e.g. an "Open" link to what just happened */
	action?: { label: string; href: string };
	/** rendered inside a host that positions it (the provider's stack):
	 * no fixed positioning of its own */
	stacked?: boolean;
}

/** where a snackbar sits on screen; the provider's stack uses it once
 * for all of its snackbars so they never cover each other */
const POSITION = "z-50 fixed top-4 left-1/2 -translate-x-1/2";

export function Snackbar({ isSuccess, message, onClose, action, stacked = false }: SnackbarProps) {
	// Parents pass inline onClose arrows (new identity every render);
	// read it through a ref so the auto-dismiss timer is keyed on the
	// message only - a parent re-render must not restart the countdown.
	const onCloseRef = useRef(onClose);
	useEffect(() => {
		onCloseRef.current = onClose;
	}, [onClose]);

	useEffect(() => {
		const timer = setTimeout(() => onCloseRef.current(), AUTO_DISMISS_MS);
		return () => clearTimeout(timer);
	}, [message]);

	const style = `${isSuccess ? "bg-green-700" : "bg-red-600"} ${
		stacked ? "relative" : POSITION
	} mt-0 p-4 pr-12 rounded-md shadow-lg text-center max-w-[90vw]`;

	return (
		<div
			role={isSuccess ? "status" : "alert"}
			aria-live={isSuccess ? "polite" : "assertive"}
			className={style}
		>
			<p className="text-white inline">
				{message}{" "}
				{action && (
					<a href={action.href} className="underline font-semibold whitespace-nowrap">
						{action.label}
					</a>
				)}
			</p>
			<button
				className="absolute top-1/2 right-2 -translate-y-1/2 text-white/70 hover:text-white text-lg font-bold px-2"
				aria-label="Dismiss message"
				onClick={onClose}
			>
				×
			</button>
		</div>
	);
}

/** What the island-wide snackbar host exposes: `openSnackbar` shows a
 * message; the single host (mounted by SnackbarProvider) renders it.
 * A success and an error can be open at once, stacked, each dismissing
 * itself. Opening the same text again is a new message: its countdown
 * starts over.
 *
 *   const { openSnackbar } = useSnackbar();
 *   openSnackbar(false, "Could not save");
 */
interface SnackbarContextValue {
	openSnackbar: (
		isSuccess: boolean,
		message: string,
		action?: { label: string; href: string }
	) => void;
}

const SnackbarContext = createContext<SnackbarContextValue>({
	openSnackbar: () => {}
});

interface OpenMessage {
	id: number;
	message: string;
	action?: { label: string; href: string };
}

/**
 * One snackbar host per island root. Without it, every card rendered
 * its own fixed-position snackbar and two of them stacked on top of
 * each other; with it, one queue per page.
 */
export function SnackbarProvider({ children }: { children: ReactNode }) {
	const [success, setSuccess] = useState<OpenMessage | null>(null);
	const [error, setError] = useState<OpenMessage | null>(null);
	// every open gets its own id, used as the snackbar's key: the same
	// text opened again is a fresh snackbar with a fresh countdown, not
	// the old one about to vanish
	const nextIdRef = useRef(0);

	const openSnackbar = useCallback(
		(isSuccess: boolean, message: string, action?: { label: string; href: string }): void => {
			const id = ++nextIdRef.current;
			if (isSuccess) {
				setSuccess({ id, message, action });
			} else {
				setError({ id, message });
			}
		},
		[]
	);

	return (
		<SnackbarContext.Provider value={{ openSnackbar }}>
			{children}
			{/* one positioned column for both: side by side in the same
			    fixed spot, the later one covered the earlier */}
			{(success !== null || error !== null) && (
				<div className={`${POSITION} flex flex-col items-center gap-2`}>
					{success !== null && (
						<Snackbar
							key={success.id}
							stacked
							isSuccess={true}
							message={success.message}
							action={success.action}
							onClose={() => setSuccess(null)}
						/>
					)}
					{error !== null && (
						<Snackbar
							key={error.id}
							stacked
							isSuccess={false}
							message={error.message}
							onClose={() => setError(null)}
						/>
					)}
				</div>
			)}
		</SnackbarContext.Provider>
	);
}

export function useSnackbar(): SnackbarContextValue {
	return useContext(SnackbarContext);
}

export default {
	Snackbar,
	SUCCESS_COPY,
	ERROR_COPY
};
