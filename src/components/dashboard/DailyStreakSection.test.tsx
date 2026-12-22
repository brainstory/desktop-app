import { describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, screen, waitFor } from "@testing-library/react";

import { mockInvoke } from "@src/test/mock-tauri";
import DailyStreakSection from "./DailyStreakSection";

describe("DailyStreakSection", () => {
	it("shows the streak count and the completed link to the idea page", async () => {
		mockInvoke({
			get_daily_status: () => ({
				streak: 3,
				log_id: null,
				intent_idea_id: "done-1",
				survey_id: null,
				is_completed: true
			})
		});
		render(<DailyStreakSection />);
		expect(await screen.findByText("3 days")).toBeInTheDocument();
		const link = screen.getByRole("link", { name: "See today’s idea" });
		expect(link).toHaveAttribute("href", "/idea?id=done-1");
	});

	it("an in-progress intent links back to its chat draft, not the idea page", async () => {
		mockInvoke({
			get_daily_status: () => ({
				streak: 0,
				log_id: null,
				intent_idea_id: "draft-1",
				survey_id: null,
				is_completed: false
			})
		});
		render(<DailyStreakSection />);
		const link = await screen.findByRole("link", { name: "Finish today’s daily intent" });
		expect(link).toHaveAttribute("href", "/chat?dailyIntent=true&id=draft-1");
	});

	it("with no intent, links to a fresh daily intent chat", async () => {
		mockInvoke({
			get_daily_status: () => ({
				streak: 0,
				log_id: null,
				intent_idea_id: null,
				survey_id: null,
				is_completed: false
			})
		});
		render(<DailyStreakSection />);
		const link = await screen.findByRole("link", { name: "Do today’s daily intent" });
		expect(link).toHaveAttribute("href", "/chat?dailyIntent=true");
	});

	it("a failed status request says so instead of faking a zero streak", async () => {
		mockInvoke({
			get_daily_status: () => {
				throw new Error("db gone");
			}
		});
		render(<DailyStreakSection />);
		expect(await screen.findByText("Couldn’t load your streak.")).toBeInTheDocument();
		expect(screen.queryByText("0 days")).not.toBeInTheDocument();
		expect(screen.getByRole("button", { name: "Try again" })).toBeInTheDocument();
	});

	it("an untouched day with a live streak names what keeps it", async () => {
		mockInvoke({
			get_daily_status: () => ({
				streak: 4,
				log_id: null,
				intent_idea_id: null,
				survey_id: null,
				is_completed: false
			})
		});
		render(<DailyStreakSection />);
		expect(
			await screen.findByText(/Do today’s daily intent to keep your 4-day streak/)
		).toBeInTheDocument();
	});

	it("a submitted log counts for today even before the intent starts", async () => {
		mockInvoke({
			get_daily_status: () => ({
				streak: 2,
				log_id: "log-1",
				intent_idea_id: null,
				survey_id: null,
				is_completed: false
			})
		});
		render(<DailyStreakSection />);
		expect(await screen.findByText("Today counts!")).toBeInTheDocument();
		expect(
			screen.getByRole("link", { name: "Think out loud about your day too" })
		).toHaveAttribute("href", "/chat?dailyIntent=true");
	});
});

describe("DailyStreakSection edge cases", () => {
	it("a completed day whose idea was deleted shows no dead link", async () => {
		// delete_idea clears daily.intent_idea_id but leaves is_completed
		mockInvoke({
			get_daily_status: () => ({
				streak: 1,
				log_id: null,
				intent_idea_id: null,
				survey_id: null,
				is_completed: true
			})
		});
		render(<DailyStreakSection />);
		expect(await screen.findByText(/You set today’s intent\./)).toBeInTheDocument();
		expect(screen.queryByRole("link")).not.toBeInTheDocument();
	});

	it("asks again when the user comes back to the window: yesterday's status does not stand in for today", async () => {
		let status = {
			streak: 3,
			log_id: null,
			intent_idea_id: "monday" as string | null,
			survey_id: null,
			is_completed: true
		};
		mockInvoke({ get_daily_status: () => status });
		render(<DailyStreakSection />);
		expect(await screen.findByRole("link", { name: "See today’s idea" })).toBeInTheDocument();

		// the next day: the window is shown again from the tray
		status = { ...status, intent_idea_id: null, is_completed: false };
		fireEvent.focus(window);
		expect(
			await screen.findByRole("link", { name: "Do today’s daily intent" })
		).toBeInTheDocument();
		expect(screen.queryByRole("link", { name: "See today’s idea" })).not.toBeInTheDocument();
	});

	it("a failed background refresh keeps the card that was showing", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		let fail = false;
		mockInvoke({
			get_daily_status: () => {
				if (fail) throw new Error("db busy");
				return {
					streak: 2,
					log_id: null,
					intent_idea_id: "d1",
					survey_id: null,
					is_completed: true
				};
			}
		});
		render(<DailyStreakSection />);
		expect(await screen.findByText("2 days")).toBeInTheDocument();
		fail = true;
		fireEvent.focus(window);
		await waitFor(() => expect(console.error).toHaveBeenCalled());
		expect(screen.getByText("2 days")).toBeInTheDocument();
		expect(screen.queryByText("Couldn’t load your streak.")).not.toBeInTheDocument();
		vi.restoreAllMocks();
	});

	it("coming back to the window during the first load does not hide its failure", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		const rejects: ((err: unknown) => void)[] = [];
		mockInvoke({
			get_daily_status: () => new Promise((_resolve, reject) => rejects.push(reject))
		});
		render(<DailyStreakSection />);
		await waitFor(() => expect(rejects).toHaveLength(1));
		fireEvent.focus(window);
		await act(async () => rejects.forEach((reject) => reject(new Error("db gone"))));
		expect(await screen.findByRole("button", { name: "Try again" })).toBeInTheDocument();

		// the same during a retry
		rejects.length = 0;
		vi.spyOn(Date, "now").mockReturnValue(Date.now() + 60_000);
		fireEvent.click(screen.getByRole("button", { name: "Try again" }));
		await waitFor(() => expect(rejects).toHaveLength(1));
		fireEvent.focus(window);
		await act(async () => rejects.forEach((reject) => reject(new Error("db gone"))));
		expect(await screen.findByRole("button", { name: "Try again" })).toBeInTheDocument();
		vi.restoreAllMocks();
	});
});
