import { useSnackbar } from "@ds/Snackbar";
import { useTauriEvent } from "@src/hooks/useTauriEvent";
import type { QuickCaptureBlocker } from "@src/tauri/generated/QuickCaptureBlocker";

export const QUICK_CAPTURE_BLOCKED_MESSAGES: Record<QuickCaptureBlocker, string> = {
	recording: "Finish or stop the current recording before starting a new idea.",
	generating: "Wait for the current AI response, or stop it, before starting a new idea."
};

/**
 * The quick-capture shortcut (or the tray's "New Idea") brought the
 * window up but refused to open a new chat, because that would destroy
 * the running recording or generation: say so. Lives in the navigation,
 * which is on every page. Needs a SnackbarProvider above it.
 */
export default function QuickCaptureBlockedNotice() {
	const { openSnackbar } = useSnackbar();
	useTauriEvent("quickCaptureBlocked", ({ reason }) =>
		openSnackbar(false, QUICK_CAPTURE_BLOCKED_MESSAGES[reason])
	);
	return null;
}
