import { QUERY_PARAMS, type QueryParam } from "@src/tauri/commands";

/** A query param of the current page (names come from QUERY_PARAMS). */
export function getQueryParam(name: QueryParam): string | null {
	const urlParams = new URLSearchParams(window.location.search);
	return urlParams.get(name);
}

/**
 * Parse the backend's naive-UTC timestamps ("2026-09-15T10:30:00") as
 * UTC (a "Z" is appended unless the string already carries a zone).
 * Null for anything empty or unparseable - callers render a placeholder
 * instead of "Invalid Date".
 */
export function parseBackendUtc(iso8601Date?: string | null): Date | null {
	if (!iso8601Date) return null;
	const trimmed = iso8601Date.trim();
	if (!trimmed) return null;
	const hasZone = /(?:Z|[+-]\d{2}:?\d{2})$/i.test(trimmed);
	const date = new Date(hasZone ? trimmed : `${trimmed}Z`);
	return Number.isNaN(date.getTime()) ? null : date;
}

/** one formatter per stored zone and option set: building an
 * Intl.DateTimeFormat costs far more than using it, and a library page
 * formats a date per card. Only for a named zone: a formatter keeps the
 * zone it was built with, so one for the computer's own zone would go
 * stale when that changes while the app is running. */
const dateFormats = new Map<string, Intl.DateTimeFormat>();

function dateFormatFor(
	options: Intl.DateTimeFormatOptions & { timeZone: string }
): Intl.DateTimeFormat {
	// always a date, as toLocaleDateString has it: options that name no
	// part of one (only a time) get the numeric date in front
	const { weekday, year, month, day, dateStyle } = options;
	if (!(weekday || year || month || day || dateStyle)) {
		options = { year: "numeric", month: "numeric", day: "numeric", ...options };
	}
	const key = JSON.stringify(options);
	let format = dateFormats.get(key);
	if (!format) {
		format = new Intl.DateTimeFormat("en-US", options);
		dateFormats.set(key, format);
	}
	return format;
}

export function formatISO8601ToHumanReadable(
	iso8601Date: string,
	options: Intl.DateTimeFormatOptions = {
		year: "numeric",
		month: "short",
		day: "numeric",
		hour: "numeric",
		minute: "2-digit"
	},
	/** IANA zone name (the stored user timezone). Omitted = the
	 * runtime's local zone, the behavior before the setting existed. */
	timeZone?: string
): string {
	const date = parseBackendUtc(iso8601Date);
	if (!date) {
		// empty/garbage input (e.g. a null createdAt fallback) must render
		// a placeholder, not "Invalid Date"
		return "—";
	}
	return timeZone
		? dateFormatFor({ ...options, timeZone }).format(date)
		: date.toLocaleDateString("en-US", options);
}

/**
 * Tauri commands reject with a plain string; everything else (fetch, JS
 * errors) rejects with an Error-like object. Normalize to a string so
 * callers can always inspect the message.
 */
export function normalizeApiError(error: unknown): string {
	if (typeof error === "string") return error;
	if (error instanceof Error) return error.message;
	return String(error);
}

/**
 * The backend's moderation error kind (src-tauri llm.rs
 * MODERATION_ERROR): external providers' content-filter rejections
 * start with this prefix. This is the only place the frontend knows it;
 * the IPC contract test checks it against the Rust constant.
 */
export const MODERATION_ERROR_PREFIX = "moderation:";

/**
 * Whether an error is the moderation rejection that asks the user to
 * reword their message. Matched by prefix, not substring, so an error
 * that merely *quotes* the marker (e.g. in a wrapped message) can't
 * trigger the resend flow.
 */
export function isModerationError(message: unknown): boolean {
	return normalizeApiError(message).startsWith(MODERATION_ERROR_PREFIX);
}

/** AbortSignal.reason is typed `any`: it is whatever abort() was given
 * (a DOMException "AbortError" by default). */
function abortReason(signal: AbortSignal | undefined): unknown {
	return signal?.reason;
}

/**
 * Run `apiCall`, retrying a failed attempt after 500 ms.
 *
 * `signal` cancels a pending retry (e.g. when the caller unmounts): the
 * timer is cleared and the promise rejects with `signal.reason`. An
 * attempt already in flight is not interrupted, but a failure that
 * arrives after the abort is not retried.
 */
export async function callApiWithRetry<T>(
	apiCall: () => Promise<T>,
	retriesLeft = 1,
	/** Decide whether an error is worth retrying; defaults to always
	 * (except moderation errors, which never retry). */
	shouldRetry: (error: unknown) => boolean = () => true,
	signal?: AbortSignal
): Promise<T> {
	return new Promise<T>((resolve, reject) => {
		if (signal?.aborted) {
			reject(abortReason(signal));
			return;
		}
		apiCall()
			.then((message) => {
				resolve(message);
			})
			.catch((error: unknown) => {
				if (
					isModerationError(error) ||
					!shouldRetry(error) ||
					retriesLeft < 1 ||
					signal?.aborted
				) {
					reject(error);
					return;
				}
				const onAbort = () => {
					clearTimeout(timer);
					reject(abortReason(signal));
				};
				const timer = setTimeout(() => {
					signal?.removeEventListener("abort", onAbort);
					callApiWithRetry(apiCall, retriesLeft - 1, shouldRetry, signal).then(
						resolve,
						reject
					);
				}, 500);
				signal?.addEventListener("abort", onAbort, { once: true });
			});
	});
}

/** The AI settings link, carrying the current page as the return target
 * so the detour can end where it started. */
export function aiSettingsHref(): string {
	const target = `${window.location.pathname}${window.location.search}`;
	return `/profile?tab=aiModels&${QUERY_PARAMS.return}=${encodeURIComponent(target)}`;
}

/** A return target is trusted only when it is a same-app path: it must
 * start with "/" and carry no protocol-relative "//". */
export function safeReturnTarget(raw: string | null): string | null {
	if (!raw || !raw.startsWith("/") || raw.startsWith("//")) return null;
	return raw;
}

/** A navigation href is trusted only when it is a same-app path or an
 * absolute http(s) URL. Everything else - "javascript:", "data:",
 * protocol-relative "//host" (or "/\host", which browsers normalize
 * the same way), bare "dashboard" - is refused, so a DOM- or
 * network-derived value can never steer navigation (this is the
 * sink-side guard the code scanner asks of unvalidated redirects). */
export function safeHref(href: string): string | null {
	if (/^\/(?![/\\])/.test(href) || /^https?:\/\//i.test(href)) return href;
	return null;
}

/** Iterate user-perceived characters (grapheme clusters), so an emoji,
 * a flag or a letter with a combining accent is never split. Falls back
 * to code points where Intl.Segmenter is missing - still never half a
 * surrogate pair. */
function* graphemesOf(text: string): Generator<string> {
	if (typeof Intl !== "undefined" && typeof Intl.Segmenter === "function") {
		for (const { segment } of new Intl.Segmenter(undefined, {
			granularity: "grapheme"
		}).segment(text)) {
			yield segment;
		}
		return;
	}
	yield* text;
}

/** The first `max` user-perceived characters of `text`. Unlike
 * slice/substring (which count UTF-16 units) this cannot cut an emoji in
 * half and leave a replacement character behind. */
export function truncateGraphemes(text: string, max: number): string {
	// every grapheme is at least one UTF-16 unit
	if (text.length <= max) return text;
	let out = "";
	let count = 0;
	for (const grapheme of graphemesOf(text)) {
		if (count >= max) break;
		out += grapheme;
		count++;
	}
	return out;
}

/** The avatar initial for a display name: its first user-perceived
 * character, upper-cased (`charAt(0)` shows half an emoji as a broken
 * box). `fallback` stands in for a missing or blank name. */
export function initialOf(name: string | null | undefined, fallback = "?"): string {
	const trimmed = (name ?? "").trim() || fallback;
	for (const grapheme of graphemesOf(trimmed)) {
		return grapheme.toUpperCase();
	}
	return "";
}
