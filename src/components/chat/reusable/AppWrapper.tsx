import { createContext, useContext, useState, type ReactNode } from "react";
import ErrorBoundary from "@components/global/ErrorBoundary";
import { SnackbarProvider } from "@ds/Snackbar";

export type SludgemanState = "idle" | "jump" | "wave";

interface AppContextValue {
	sludgeman: SludgemanState;
	setSludgeman: (state: SludgemanState) => void;
}

export const AppContext = createContext<AppContextValue>({
	sludgeman: "idle",
	setSludgeman: () => {}
});

export function AppWrapper({ children }: { children: ReactNode }) {
	const [sludgeman, setSludgeman] = useState<SludgemanState>("idle");
	// the AI status feed ($aiStatus) starts itself when a consumer
	// subscribes; nothing to initialise here

	const sharedState: AppContextValue = {
		sludgeman,
		setSludgeman
	};

	return (
		<SnackbarProvider>
			<AppContext.Provider value={sharedState}>
				<ErrorBoundary title="This session hit a snag">{children}</ErrorBoundary>
			</AppContext.Provider>
		</SnackbarProvider>
	);
}

export function useAppContext(): AppContextValue {
	return useContext(AppContext);
}
