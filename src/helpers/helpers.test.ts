import { afterEach, describe, expect, it, vi } from "vitest";
import {
	callApiWithRetry,
	formatISO8601ToHumanReadable,
	initialOf,
	isModerationError,
	normalizeApiError,
	parseBackendUtc,
	safeHref,
	truncateGraphemes
} from "./helpers";
import { isTransientTranscriptionError } from "@components/recording-ui/transcription";

describe("normalizeApiError", () => {
	it("passes strings through", () => {
		expect(normalizeApiError("boom")).toBe("boom");
	});

	it("extracts Error messages", () => {
		expect(normalizeApiError(new Error("bad"))).toBe("bad");
	});

	it("stringifies anything else", () => {
		expect(normalizeApiError(42)).toBe("42");
		expect(normalizeApiError(undefined)).toBe("undefined");
	});
});

describe("isModerationError", () => {
	it("matches the backend moderation error", () => {
		expect(isModerationError("moderation: the AI provider flagged this message")).toBe(true);
	});

	it("matches errors that start with the marker", () => {
		expect(
			isModerationError("moderation: the AI provider flagged this message (extra detail)")
		).toBe(true);
	});

	it("matches Error objects carrying the marker", () => {
		expect(
			isModerationError(new Error("moderation: the AI provider flagged this message"))
		).toBe(true);
	});

	it("does not match errors that merely quote the marker", () => {
		expect(
			isModerationError(
				'request failed: "moderation: the AI provider flagged this message" echoed back'
			)
		).toBe(false);
	});

	it("does not match unrelated errors", () => {
		expect(isModerationError("model not downloaded")).toBe(false);
	});
});

describe("parseBackendUtc", () => {
	it("treats naive timestamps as UTC", () => {
		const parsed = parseBackendUtc("2026-09-15T10:30:00");
		expect(parsed?.toISOString()).toBe("2026-09-15T10:30:00.000Z");
	});

	it("keeps strings that already carry a zone", () => {
		expect(parseBackendUtc("2026-09-15T10:30:00+02:00")?.toISOString()).toBe(
			"2026-09-15T08:30:00.000Z"
		);
		expect(parseBackendUtc("2026-09-15T10:30:00Z")?.toISOString()).toBe(
			"2026-09-15T10:30:00.000Z"
		);
	});

	it("returns null for empty or unparseable input", () => {
		expect(parseBackendUtc("")).toBeNull();
		expect(parseBackendUtc(null)).toBeNull();
		expect(parseBackendUtc(undefined)).toBeNull();
		expect(parseBackendUtc("   ")).toBeNull();
		expect(parseBackendUtc("yesterday")).toBeNull();
	});
});

describe("formatISO8601ToHumanReadable", () => {
	it("renders a placeholder instead of Invalid Date for null-ish input", () => {
		expect(formatISO8601ToHumanReadable("")).toBe("—");
		expect(formatISO8601ToHumanReadable("garbage")).toBe("—");
	});

	it("formats naive UTC timestamps in the local zone", () => {
		// compare against the same conversion done by the platform, so the
		// assertion holds in any runner timezone
		const expected = new Date("2026-09-15T10:30:00Z").toLocaleDateString("en-US", {
			year: "numeric",
			month: "short",
			day: "numeric",
			hour: "numeric",
			minute: "2-digit"
		});
		expect(formatISO8601ToHumanReadable("2026-09-15T10:30:00")).toBe(expected);
	});

	it("formats in the stored user timezone when one is given", () => {
		// 10:30 UTC is 19:30 in Tokyo - a different calendar day+hour
		// than any western runner zone renders
		const expected = new Date("2026-09-15T10:30:00Z").toLocaleDateString("en-US", {
			year: "numeric",
			month: "short",
			day: "numeric",
			hour: "numeric",
			minute: "2-digit",
			timeZone: "Asia/Tokyo"
		});
		expect(formatISO8601ToHumanReadable("2026-09-15T10:30:00", undefined, "Asia/Tokyo")).toBe(
			expected
		);
		// 19:30 in Tokyo, not the runner's local hour
		expect(expected).toContain("7:30 PM");
	});

	it("follows a change of the computer's timezone while running", () => {
		const day = () => formatISO8601ToHumanReadable("2026-09-15T23:30:00", { day: "numeric" });
		try {
			vi.stubEnv("TZ", "UTC");
			expect(day()).toBe("15");
			vi.stubEnv("TZ", "Asia/Tokyo");
			expect(day()).toBe("16");
		} finally {
			vi.unstubAllEnvs();
		}
	});

	it("keeps the local-zone default when no timezone is given", () => {
		const local = new Date("2026-09-15T10:30:00Z").toLocaleDateString("en-US", {
			hour: "numeric"
		});
		expect(formatISO8601ToHumanReadable("2026-09-15T10:30:00", { hour: "numeric" })).toBe(
			local
		);
	});
});

describe("callApiWithRetry", () => {
	afterEach(() => {
		vi.useRealTimers();
	});

	it("retries once after 500 ms and resolves on the second attempt", async () => {
		vi.useFakeTimers();
		let calls = 0;
		const promise = callApiWithRetry(async () => {
			calls++;
			if (calls === 1) throw new Error("transient");
			return "ok";
		});
		await vi.advanceTimersByTimeAsync(500);
		await expect(promise).resolves.toBe("ok");
		expect(calls).toBe(2);
	});

	it("does not retry moderation errors", async () => {
		vi.useFakeTimers();
		let calls = 0;
		const promise = callApiWithRetry(async () => {
			calls++;
			throw new Error("moderation: the AI provider flagged this message");
		});
		promise.catch(() => {});
		await vi.advanceTimersByTimeAsync(5000);
		await expect(promise).rejects.toThrow("moderation:");
		expect(calls).toBe(1);
	});

	it("rejects with the last error after exhausting retries", async () => {
		vi.useFakeTimers();
		let calls = 0;
		const promise = callApiWithRetry(async () => {
			calls++;
			throw new Error("still broken");
		});
		promise.catch(() => {});
		await vi.advanceTimersByTimeAsync(5000);
		await expect(promise).rejects.toThrow("still broken");
		expect(calls).toBe(2);
	});

	it("does not retry when the predicate says the error is permanent", async () => {
		vi.useFakeTimers();
		let calls = 0;
		// the real transcription predicate RecordButton uses, not a copy
		const promise = callApiWithRetry(
			async () => {
				calls++;
				throw new Error("Speech model not downloaded yet.");
			},
			1,
			isTransientTranscriptionError
		);
		promise.catch(() => {});
		await vi.advanceTimersByTimeAsync(5000);
		await expect(promise).rejects.toThrow("not downloaded yet");
		expect(calls).toBe(1);
	});

	it("an abort during the retry delay cancels the retry", async () => {
		vi.useFakeTimers();
		const controller = new AbortController();
		let calls = 0;
		const promise = callApiWithRetry(
			async () => {
				calls++;
				throw new Error("transient");
			},
			1,
			() => true,
			controller.signal
		);
		promise.catch(() => {});
		await vi.advanceTimersByTimeAsync(100);
		controller.abort();
		await vi.advanceTimersByTimeAsync(5000);
		await expect(promise).rejects.toMatchObject({ name: "AbortError" });
		expect(calls).toBe(1);
		expect(vi.getTimerCount()).toBe(0);
	});

	it("does not start at all once the signal is aborted", async () => {
		const controller = new AbortController();
		controller.abort();
		const apiCall = vi.fn(async () => "ok");
		await expect(
			callApiWithRetry(apiCall, 1, () => true, controller.signal)
		).rejects.toMatchObject({ name: "AbortError" });
		expect(apiCall).not.toHaveBeenCalled();
	});

	it("still retries with a signal that is never aborted", async () => {
		vi.useFakeTimers();
		const controller = new AbortController();
		let calls = 0;
		const promise = callApiWithRetry(
			async () => {
				calls++;
				if (calls === 1) throw new Error("transient");
				return "ok";
			},
			1,
			() => true,
			controller.signal
		);
		await vi.advanceTimersByTimeAsync(500);
		await expect(promise).resolves.toBe("ok");
		expect(calls).toBe(2);
	});
});

describe("safeHref", () => {
	it("keeps same-app paths and absolute http(s) URLs", () => {
		expect(safeHref("/dashboard")).toBe("/dashboard");
		expect(safeHref("/idea?id=x&tab=feedback")).toBe("/idea?id=x&tab=feedback");
		expect(safeHref("/profile?tab=aiModels&return=%2Fchat%3Fid%3Da")).toBe(
			"/profile?tab=aiModels&return=%2Fchat%3Fid%3Da"
		);
		expect(safeHref("https://brainstory.app")).toBe("https://brainstory.app");
		expect(safeHref("http://localhost:1420")).toBe("http://localhost:1420");
	});

	it("refuses everything that could steer navigation elsewhere", () => {
		expect(safeHref("//evil.com")).toBeNull(); // protocol-relative
		expect(safeHref("/\\evil.com")).toBeNull(); // scheme-relative backslash
		expect(safeHref("javascript:alert(1)")).toBeNull();
		expect(safeHref("data:text/html,x")).toBeNull();
		expect(safeHref("dashboard")).toBeNull(); // bare relative
		expect(safeHref("")).toBeNull();
		expect(safeHref("vbscript:x")).toBeNull();
	});
});

describe("truncateGraphemes", () => {
	it("returns short text unchanged", () => {
		expect(truncateGraphemes("abc", 3)).toBe("abc");
		expect(truncateGraphemes("", 5)).toBe("");
	});

	it("counts user-perceived characters, not UTF-16 units", () => {
		expect(truncateGraphemes("abcdef", 3)).toBe("abc");
		// substring(0, 3) would end in a lone surrogate
		expect(truncateGraphemes("ab😀cd", 3)).toBe("ab😀");
		expect(truncateGraphemes("ab😀cd", 3).isWellFormed()).toBe(true);
		// a family emoji (joined code points) and a flag stay whole
		expect(truncateGraphemes("👨‍👩‍👧🇩🇪x", 2)).toBe("👨‍👩‍👧🇩🇪");
	});
});

describe("initialOf", () => {
	it("is the upper-cased first character of the trimmed name", () => {
		expect(initialOf("  ada lovelace")).toBe("A");
		expect(initialOf("élodie")).toBe("É");
	});

	it("keeps a leading emoji whole", () => {
		// charAt(0) is half of the surrogate pair
		expect(initialOf("😀 Ada")).toBe("😀");
		expect(initialOf("🇩🇪 Team")).toBe("🇩🇪");
	});

	it("falls back for a missing or blank name", () => {
		expect(initialOf(null)).toBe("?");
		expect(initialOf("   ")).toBe("?");
		expect(initialOf(undefined, "You")).toBe("Y");
	});
});
