import { useCallback, useState, useEffect } from "react";
import { listenEvent } from "@src/tauri/events";
import { useStore } from "@nanostores/react";
import { $userState } from "@components/global/userStore";

import { getUserSettingsApi, saveUserSettingsApi } from "@helpers/api/settings";
import type { LogSettingsQuestion, NotificationSetting } from "@helpers/api/settings";
import { getQueryParam, normalizeApiError } from "@helpers/helpers";
import { QUERY_PARAMS } from "@src/tauri/commands";

import { PhotoNameCard, GeneralCard, detectedTimezone } from "./ProfileCards";
import { AboutCard } from "./AboutCard";
import { MicrophoneCard } from "./MicrophoneCard";
import { DailyLogSettingsCard } from "./DailyLogSettingsCard";
import { NotificationsCard } from "./NotificationsCard";
import AiModelsCard from "./AiModelsCard";
import AppPresenceCard from "./AppPresenceCard";
import QuickCaptureCard from "./QuickCaptureCard";
import { UpdatesCard, UpdatesDisabledWarning, useUpdatesEnabled } from "./UpdatesCard";

import LoadingAnimation from "@components/global/LoadingAnimation";
import ErrorSection from "@components/error/ErrorSection";
import ErrorBoundary from "@components/global/ErrorBoundary";
import Button from "@ds/Button";
import { SUCCESS_COPY, SnackbarProvider, useSnackbar } from "@ds/Snackbar";
import { TailwindComposedTabs } from "@ds/TailwindTabs";

/** settings-tab query values -> tab index (see TailwindComposedTabs) */
const TAB_MAP: Partial<Record<string, number>> = {
	general: 0,
	dailyLog: 1,
	aiModels: 2
};

export default function Profile() {
	return (
		<SnackbarProvider>
			<ErrorBoundary title="The settings page hit a snag">
				<ProfileInner />
			</ErrorBoundary>
		</SnackbarProvider>
	);
}

function ProfileInner() {
	const userState = useStore($userState);
	const { createdAt } = userState;

	const [activeTab] = useState<number>(() => {
		const tab = getQueryParam(QUERY_PARAMS.tab);
		return tab ? (TAB_MAP[tab] ?? 0) : 0;
	});
	const [userName, setUserName] = useState<string>("");
	const [userTimezone, setUserTimezone] = useState("");
	const [notifications, setNotifications] = useState<NotificationSetting[]>([]);
	const [dailyLogSettings, setDailyLogSettings] = useState<LogSettingsQuestion[]>([]);
	const [presence, setPresence] = useState({ dock: true, tray: true });
	const [quickCapture, setQuickCapture] = useState(true);
	const { openSnackbar } = useSnackbar();
	const updates = useUpdatesEnabled(openSnackbar);
	const [isLoading, setIsLoading] = useState(true);
	const [errorFound, setErrorFound] = useState(false);

	const loadUpdates = updates.load;
	// stable (setters and the useCallback'd loadUpdates), so the mount
	// effect below runs once
	const loadSettings = useCallback(() => {
		getUserSettingsApi()
			.then((res) => {
				setUserName(res.user.name ?? "");
				// empty = not stored yet; the select shows "Detect automatically"
				setUserTimezone(res.user.timezone ?? "");
				setDailyLogSettings(res.dailyLog);
				setNotifications(res.notifications);
				setPresence(res.presence);
				setQuickCapture(res.quickCapture);
				loadUpdates(res.updates.enabled);
			})
			.catch((e) => {
				// without this the spinner never ends
				console.error("error getting user settings", e);
				setErrorFound(true);
			})
			.finally(() => setIsLoading(false));
	}, [loadUpdates]);

	/** retry path: re-arm the loading state (a click handler may set state
	 * synchronously; the mount effect may not) */
	const retryLoadSettings = () => {
		setIsLoading(true);
		setErrorFound(false);
		loadSettings();
	};

	useEffect(() => {
		loadSettings();
	}, [loadSettings]);

	// The tray's reminder checkbox writes the setting directly; this
	// page caches get_user_settings, so the backend announces the change
	// and the cached list follows (unsaved edits in the card survive:
	// it only adopts fresh data when not dirty).
	useEffect(() => {
		let unlisten: (() => void) | undefined;
		// the page can unmount before the registration resolves: release
		// the listener right then instead of leaking it (as downloadStore)
		let disposed = false;
		void listenEvent("userSettingsChanged", ({ reminderEnabled }) => {
			setNotifications((prev) =>
				prev.map((entry, index) =>
					index === 0 ? { ...entry, enabled: reminderEnabled } : entry
				)
			);
		}).then((fn) => {
			if (disposed) {
				fn();
			} else {
				unlisten = fn;
			}
		});
		return () => {
			disposed = true;
			unlisten?.();
		};
	}, []);

	const handleUserSettingsSave = (newName: string, newTimezone: string): Promise<boolean> =>
		saveUserSettingsApi({ name: newName, timezone: newTimezone })
			.then(() => {
				// update only the fields this card owns: a full reload would
				// hand the other cards fresh data and wipe their unsaved
				// edits (notifications, daily log questions)
				setUserName(newName);
				setUserTimezone(newTimezone);
				openSnackbar(true, SUCCESS_COPY.SAVE);
				return true;
			})
			.catch((e) => {
				openSnackbar(false, normalizeApiError(e));
				return false;
			});

	const handleNotificationsSave = (notificationFields: NotificationSetting[]): Promise<boolean> =>
		saveUserSettingsApi({ notifications: notificationFields })
			.then(() => {
				// the cards unmount with their tab and re-seed from this
				// cache on return: it has to follow every confirmed save,
				// or a remounted card shows (and re-saves) pre-save values
				setNotifications(notificationFields);
				openSnackbar(true, SUCCESS_COPY.SAVE);
				return true;
			})
			.catch((e) => {
				openSnackbar(false, normalizeApiError(e));
				return false;
			});

	const handleLogSettingsSave = (enabledLogQids: number[]): Promise<boolean> => {
		// copy before sorting (the prop is the child's state) and sort
		// numerically - lexicographic sort puts 10 before 2
		const sortedEnabledLogQids = [...enabledLogQids].sort((a, b) => a - b);
		return saveUserSettingsApi({ enabledLogQids: sortedEnabledLogQids })
			.then(() => {
				// keep the cache current for the card's remount (see above)
				setDailyLogSettings((prev) =>
					prev.map((question) => ({
						...question,
						enabled: sortedEnabledLogQids.includes(question.id)
					}))
				);
				openSnackbar(true, SUCCESS_COPY.SAVE);
				return true;
			})
			.catch((e) => {
				openSnackbar(false, normalizeApiError(e));
				return false;
			});
	};

	const tabData = [
		{
			label: "General",
			content: (
				<div className="grid grid-cols-3 gap-4 divide-y divide-stone-200">
					<PhotoNameCard userName={userName} createdAt={createdAt} />
					<GeneralCard
						userName={userName}
						timezone={userTimezone}
						saveSettings={handleUserSettingsSave}
					/>
					<NotificationsCard
						notificationsData={notifications}
						// the reminder hour is wall-clock time in this zone
						// (the OS zone when none is stored); passed
						// explicitly, so no key-remount is needed to refresh it
						timeZone={userTimezone || detectedTimezone()}
						saveSettings={handleNotificationsSave}
					/>
					<MicrophoneCard />
					<AppPresenceCard presence={presence} onSaved={setPresence} />
					<QuickCaptureCard enabled={quickCapture} onSaved={setQuickCapture} />
					<UpdatesCard enabled={updates.enabled} onToggle={updates.save} />
					<AboutCard />
				</div>
			)
		},
		{
			label: "Daily Log Settings",
			content: (
				<DailyLogSettingsCard
					logFieldsData={dailyLogSettings}
					saveSettings={handleLogSettingsSave}
				/>
			)
		},
		{
			label: "AI Models",
			content: <AiModelsCard />
		}
	];

	return (
		<div className="flex flex-col items-center">
			{isLoading ? (
				<LoadingAnimation text="Loading your settings..." />
			) : errorFound ? (
				<ErrorSection
					title="Couldn't load your settings"
					paragraphs={["Something went wrong while loading your settings."]}
					action={
						<Button variant="pink" onClick={retryLoadSettings}>
							Try again
						</Button>
					}
					hideDashboardLink
				/>
			) : (
				<>
					{/* above the tabs so it shows on every settings tab */}
					<UpdatesDisabledWarning
						enabled={updates.enabled}
						onTurnOn={() => updates.save(true)}
					/>
					<TailwindComposedTabs
						data={tabData}
						activeTab={activeTab}
						tabParams={["general", "dailyLog", "aiModels"]}
					/>
				</>
			)}
		</div>
	);
}
