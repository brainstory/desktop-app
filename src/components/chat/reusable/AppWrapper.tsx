import { createContext, useContext, useEffect, useState, type ReactNode } from "react";
import { listenEvent } from "@src/tauri/events";
import ErrorBoundary from "@components/global/ErrorBoundary";
import { SnackbarProvider, useSnackbar } from "@ds/Snackbar";

export const QUICK_CAPTURE_BLOCKED_MESSAGE =
	"Finish or stop the current recording or AI response first.";

export type SludgemanState = "idle" | "jump" | "wave";

interface AppContextValue {
	sludgeman: SludgemanState;
	setSludgeman: (state: SludgemanState) => void;
}

export const AppContext = createContext<AppContextValue>({
	sludgeman: "idle",
	setSludgeman: () => {}
});

/** The provider sits above this component's own useSnackbar call, so
 * the island is split: the wrapper mounts the host, the inner consumes
 * it. */
export function AppWrapper({ children }: { children: ReactNode }) {
	return (
		<SnackbarProvider>
			<AppWrapperInner>{children}</AppWrapperInner>
		</SnackbarProvider>
	);
}

function AppWrapperInner({ children }: { children: ReactNode }) {
	const [sludgeman, setSludgeman] = useState<SludgemanState>("idle");
	const { openSnackbar } = useSnackbar();
	// the AI status feed ($aiStatus) starts itself when a consumer
	// subscribes; nothing to initialise here

	// The quick-capture shortcut refused to navigate because a recording
	// or generation is in progress: the window came up, so explain why
	// no new chat opened. (The event carries no reason, so the copy
	// names both.)
	useEffect(() => {
		// the registration is asynchronous: when the cleanup runs first,
		// the listener is removed as soon as it exists (the client router
		// keeps the document, and with it a leaked listener, alive)
		let disposed = false;
		let unlisten: (() => void) | undefined;
		listenEvent("quickCaptureBlocked", () => {
			openSnackbar(false, QUICK_CAPTURE_BLOCKED_MESSAGE);
		})
			.then((fn) => {
				if (disposed) fn();
				else unlisten = fn;
			})
			.catch((err: unknown) =>
				console.error("could not listen for blocked quick capture", err)
			);
		return () => {
			disposed = true;
			unlisten?.();
		};
	}, [openSnackbar]);

	const sharedState: AppContextValue = {
		sludgeman,
		setSludgeman
	};

	return (
		<AppContext.Provider value={sharedState}>
			<ErrorBoundary title="This session hit a snag">{children}</ErrorBoundary>
		</AppContext.Provider>
	);
}

export function useAppContext(): AppContextValue {
	return useContext(AppContext);
}
