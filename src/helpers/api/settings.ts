import { invokeCommand, type CommandArgs } from "@src/tauri/invoke";
import type { UserSettings } from "@src/tauri/generated/UserSettings";

/** The daily-reminder row in the settings form: the mapped shape the
 * cards consume (the backend's NotificationSettingsItem is snake_case
 * with value_type). */
export interface NotificationSetting {
	title: string;
	description?: string | null;
	value?: string | null;
	valueType: string;
	enabled: boolean;
}

/** A daily-log question row in the settings form. */
export interface LogSettingsQuestion {
	id: number;
	label: string;
	questionText: string;
	enabled: boolean;
}

export interface UserSettingsResponse {
	user: {
		name?: string | null;
		timezone?: string | null;
	};
	dailyLog: LogSettingsQuestion[];
	notifications: NotificationSetting[];
	presence: {
		dock: boolean;
		tray: boolean;
	};
	updates: {
		enabled: boolean;
	};
	/** the global quick capture shortcut is enabled */
	quickCapture: boolean;
}

/** Get user settings */
export async function getUserSettingsApi(): Promise<UserSettingsResponse> {
	const response: UserSettings = await invokeCommand("getUserSettings");

	const user = {
		name: response.user?.name,
		timezone: "timezone" in response.user ? response.user.timezone : ""
	};

	const dailyLogQuestions = response.log.map((field) => ({
		id: field.id,
		label: field.label,
		questionText: field.text,
		enabled: field.enabled
	}));

	const notifications = response.notifications.map((field) => ({
		title: field.title,
		description: field?.description,
		value: field.value,
		valueType: field.value_type,
		enabled: field.enabled
	}));

	return {
		user: user,
		dailyLog: dailyLogQuestions,
		notifications: notifications,
		presence: {
			dock: response.presence?.dock ?? true,
			tray: response.presence?.tray ?? true
		},
		updates: {
			enabled: response.updates?.enabled ?? true
		},
		quickCapture: response.quickCapture ?? true
	};
}

/** Toggle dock / menu-bar (tray) icon visibility */
export function setAppPresenceApi(dock: boolean, tray: boolean): Promise<void> {
	return invokeCommand("setAppPresence", { dock, tray });
}

/** Enable/release the global quick capture shortcut. */
export function setQuickCaptureEnabledApi(enabled: boolean): Promise<void> {
	return invokeCommand("setQuickCaptureEnabled", { enabled });
}

/** Whether automatic update checks are on (default true). */
export function getUpdatesEnabledApi(): Promise<boolean> {
	return invokeCommand("getUpdatesEnabled");
}

/** Sent on `window` after the update setting was saved: the update
 * banner stays mounted across pages and has to follow it. */
export const UPDATES_ENABLED_CHANGED = "brainstory:updates-enabled-changed";

/** Opt in to / out of automatic update checks. */
export async function setUpdatesEnabledApi(enabled: boolean): Promise<void> {
	await invokeCommand("setUpdatesEnabled", { enabled });
	window.dispatchEvent(new Event(UPDATES_ENABLED_CHANGED));
}

/** Fire a test notification (the Notifications card button). Rejects
 * when the OS refuses - denied notification permission is the common
 * case - so the caller can tell the user why nothing appeared. */
export function sendTestNotificationApi(): Promise<void> {
	return invokeCommand("sendTestNotification");
}

/** Save user settings */
export interface SaveUserSettingsOptions {
	name?: string | null;
	timezone?: string | null;
	enabledLogQids?: number[] | null;
	notifications?: object[] | null;
}

/** Persist user settings. Only the provided fields are sent. */
export async function saveUserSettingsApi({
	name,
	timezone,
	enabledLogQids,
	notifications
}: SaveUserSettingsOptions = {}): Promise<{ id: string }> {
	// keys are the camelCase form of the Rust parameter names: Tauri
	// drops an unknown key silently (an Option argument just reads None)
	const body: CommandArgs<"saveUserSettings"> = {};
	if (name) {
		body.user = { name };
	}
	if (timezone) {
		body.user = { ...body.user, timezone };
	}
	if (enabledLogQids) {
		body.enabledLogQuestionIds = enabledLogQids;
	}
	if (notifications) {
		body.notifications = notifications;
	}
	const response = await invokeCommand("saveUserSettings", body);
	return response;
}
