import { useMemo, useState, type ChangeEvent } from "react";
import { useStore } from "@nanostores/react";

import Button from "@ds/Button";
import { formatISO8601ToHumanReadable } from "@helpers/helpers";
import { useDirtySave } from "@src/hooks/useDirtySave";
import { $userState } from "@components/global/userStore";

interface CardProps {
	children?: React.ReactNode;
	title?: string;
	subtitle?: string;
	columns?: 1 | 2 | 3;
	classes?: string;
}

export function Card({ children, title, subtitle, columns = 1, classes = "" }: CardProps) {
	let colspan = "lg:col-span-1";
	if (columns === 2) {
		colspan = "lg:col-span-2";
	} else if (columns === 3) {
		colspan = "lg:col-span-3";
	}

	return (
		<div
			className={`w-full bg-white p-4 sm:p-8 sm:border border-stone-200 sm:rounded-lg sm:shadow ${colspan} col-span-full ${classes}`}
		>
			{title && (
				<div className="mb-6">
					<h2 className="font-semibold text-xl mb-1">{title}</h2>
					{subtitle && <h2 className="italic text-sm">{subtitle}</h2>}
				</div>
			)}
			{children}
		</div>
	);
}

interface PhotoNameCardProps {
	userName?: string | null;
	createdAt?: string | null;
}

export function PhotoNameCard({ userName, createdAt }: PhotoNameCardProps) {
	// the join date renders in the stored user timezone (OS zone until
	// one is set)
	const { timezone } = useStore($userState);
	return (
		<Card columns={1}>
			<div className="bg-stone-200 flex items-center justify-center rounded-md text-4xl text-pink-600 relative w-32 h-32">
				{userName ? userName.trim().charAt(0).toUpperCase() : "?"}
			</div>
			<p className="text-2xl font-semibold mt-4 mb-1 truncate">{userName}</p>
			<p className="text-stone-600 mb-1 truncate">Local account</p>
			<p className="text-xs text-stone-600 mt-4 mb-1 truncate">
				Joined on{" "}
				{formatISO8601ToHumanReadable(
					createdAt ?? "",
					{
						month: "short",
						day: "numeric",
						year: "numeric"
					},
					timezone ?? undefined
				)}
			</p>
		</Card>
	);
}

/** The zone the OS/webview reports for this machine. */
export function detectedTimezone(): string {
	return Intl.DateTimeFormat().resolvedOptions().timeZone;
}

let runtimeTimezones: string[] | null = null;

/**
 * The zones the timezone select offers. `Intl.supportedValuesOf` lists
 * canonical IANA zones only - Chromium (and Node) omit "UTC", "Etc/GMT"
 * and legacy aliases like "US/Pacific" - so a stored value such as "UTC"
 * would match no option and show as "Detect automatically". Always offer
 * "UTC" and the stored value.
 */
export function timezoneOptions(stored?: string | null): string[] {
	runtimeTimezones ??= Intl.supportedValuesOf("timeZone");
	if (runtimeTimezones.includes("UTC") && (!stored || runtimeTimezones.includes(stored))) {
		return runtimeTimezones;
	}
	const zones = new Set(runtimeTimezones);
	zones.add("UTC");
	if (stored) zones.add(stored);
	return [...zones].sort();
}

/** Longest name the form accepts. */
const MAX_NAME_LENGTH = 70;

/**
 * Why `name` cannot be saved, or undefined when it can. One check for
 * typing and for Save, so the two never disagree. A name that was never
 * stored may stay empty (the save then carries the timezone alone); once
 * one exists it cannot be blanked, and whitespace is not a name.
 */
function nameError(name: string, storedName: string): string | undefined {
	if (name.length > MAX_NAME_LENGTH) {
		return `Name cannot be over ${MAX_NAME_LENGTH} characters`;
	}
	if (name.trim().length === 0 && !(name === "" && storedName === "")) {
		return "Name cannot be empty";
	}
	return undefined;
}

interface GeneralCardProps {
	userName?: string | null;
	timezone?: string;
	/** Resolves true once persisted, false if the save failed. */
	saveSettings: (name: string, timezone: string) => Promise<boolean>;
}

export function GeneralCard({ userName, timezone, saveSettings }: GeneralCardProps) {
	const [editedName, setEditedName] = useState(userName ?? "");
	const [selectedTimezone, setSelectedTimezone] = useState(timezone ?? "");
	const [errorMessage, setErrorMessage] = useState<string | undefined>(undefined);
	const timezones = useMemo(() => timezoneOptions(timezone), [timezone]);
	const { saved, isSaving, isDirty, save } = useDirtySave(
		{ name: userName ?? "", timezone: timezone ?? "" },
		(a, b) => a.name === b.name && a.timezone === b.timezone
	);
	const hasChanged = isDirty({ name: editedName, timezone: selectedTimezone });

	const handleNameChange = (e: ChangeEvent<HTMLInputElement>): void => {
		const input = e.target.value;
		setEditedName(input);
		setErrorMessage(nameError(input, saved.name));
	};

	const handleTimezoneSelect = (e: ChangeEvent<HTMLSelectElement>): void => {
		setSelectedTimezone(e.target.value);
	};

	const handleSaveClick = () => {
		// validate here too: the name field may never have been touched
		// (a timezone-only change), and a Save that silently does nothing
		// looks broken
		const invalid = nameError(editedName, saved.name);
		setErrorMessage(invalid);
		if (invalid !== undefined) return;
		// the first option stores the zone detected right now (the same
		// thing userStore does on first launch): an empty string would be
		// dropped by saveUserSettingsApi and never persist
		void save({ name: editedName, timezone: selectedTimezone }, (submitted) =>
			saveSettings(submitted.name, submitted.timezone || detectedTimezone())
		);
	};

	return (
		<Card columns={2} title="General Information">
			<div className="mb-4">
				<label
					htmlFor="user-name-input"
					className="block mb-2 text-sm font-medium text-stone-900"
				>
					Your name
				</label>
				<input
					id="user-name-input"
					value={editedName}
					type="text"
					className={`border text-stone-900 text-sm rounded-lg focus:ring-accent-500 focus:border-accent-500 block w-full ${
						errorMessage ? "border-pink-600" : "border-stone-300"
					}`}
					onChange={handleNameChange}
				/>
				{errorMessage && <p className="mt-1 text-pink-600 text-sm">{errorMessage}</p>}
			</div>
			<div className="[&_:focus-visible]:ring-0">
				<label
					htmlFor="timezone-select"
					className="block mb-2 text-sm font-medium text-stone-900"
				>
					Your timezone
				</label>
				<select
					id="timezone-select"
					aria-label="Your timezone"
					value={selectedTimezone}
					onChange={handleTimezoneSelect}
					className="w-full border border-stone-300 text-stone-900 text-sm rounded-lg focus:ring-accent-500 focus:border-accent-500 p-2 bg-white"
				>
					{/* saving this stores the zone named here as a fixed
					    choice; it does not keep following the computer */}
					<option value="">
						{`This computer's current timezone (${detectedTimezone().replaceAll("_", " ")})`}
					</option>
					{timezones.map((tz) => (
						<option key={tz} value={tz}>
							{tz.replaceAll("_", " ")}
						</option>
					))}
				</select>
				<p className="mt-1 text-xs text-stone-600">
					Drives when your day starts (daily log, streak) and when reminders fire. It
					stays as saved if this computer later moves to another zone.
				</p>
			</div>
			<Button
				variant="pink"
				disabled={!hasChanged || isSaving}
				onClick={handleSaveClick}
				classes="mt-6 mx-auto"
			>
				Save
			</Button>
		</Card>
	);
}

export default {
	PhotoNameCard,
	GeneralCard
};
