import { afterEach, describe, expect, it, vi } from "vitest";
import { render, screen, act, fireEvent } from "@testing-library/react";
import { useState } from "react";

import { Snackbar, SnackbarProvider, useSnackbar } from "./Snackbar";

/** Re-renders itself once, 2s in (past the midway point of the countdown). */
function RerenderingHost({ onClose }: { onClose: () => void }) {
	const [tick, setTick] = useState(0);
	setTimeout(() => setTick((current) => current + 1), 2000);
	void tick;
	return <Snackbar isSuccess={false} message="first" onClose={onClose} />;
}

// a failing assertion must not leak fake timers into the next test
afterEach(() => {
	vi.useRealTimers();
});

describe("Snackbar", () => {
	it("a re-render with a NEW onClose identity does not restart the countdown", () => {
		vi.useFakeTimers();
		const calls: string[] = [];
		const { rerender } = render(
			<Snackbar isSuccess={true} message="Saved" onClose={() => calls.push("first")} />
		);
		act(() => {
			vi.advanceTimersByTime(3000);
		});
		// parents pass inline arrows: every render is a new function
		rerender(
			<Snackbar isSuccess={true} message="Saved" onClose={() => calls.push("second")} />
		);
		act(() => {
			vi.advanceTimersByTime(2000); // 5s since mount, 2s since the re-render
		});
		// fired on the original schedule, through the latest handler
		expect(calls).toEqual(["second"]);
	});

	it("auto-dismisses after five seconds", () => {
		vi.useFakeTimers();
		const onClose = vi.fn();
		render(<Snackbar isSuccess={true} message="Saved" onClose={onClose} />);
		expect(onClose).not.toHaveBeenCalled();
		act(() => {
			vi.advanceTimersByTime(4999);
		});
		expect(onClose).not.toHaveBeenCalled();
		act(() => {
			vi.advanceTimersByTime(1);
		});
		expect(onClose).toHaveBeenCalledTimes(1);
		vi.useRealTimers();
	});

	it("a parent re-render does not restart the countdown", () => {
		vi.useFakeTimers();
		const onClose = vi.fn();
		render(<RerenderingHost onClose={onClose} />);
		act(() => {
			vi.advanceTimersByTime(2000); // parent re-render happens here
		});
		act(() => {
			vi.advanceTimersByTime(3000); // 5s total from the original mount
		});
		expect(onClose).toHaveBeenCalledTimes(1);
		vi.useRealTimers();
	});

	it("can be dismissed with the close button", async () => {
		const { user } = { user: (await import("@testing-library/user-event")).default.setup() };
		const onClose = vi.fn();
		render(<Snackbar isSuccess={true} message="hi" onClose={onClose} />);
		await user.click(screen.getByRole("button", { name: "Dismiss message" }));
		expect(onClose).toHaveBeenCalledTimes(1);
	});
});

describe("useSnackbar", () => {
	function Harness() {
		const { openSnackbar } = useSnackbar();
		return (
			<>
				<button onClick={() => openSnackbar(true, "Saved it")}>ok</button>
				<button onClick={() => openSnackbar(false, "Broke it")}>fail</button>
			</>
		);
	}

	it("shows success and error messages independently until dismissed", async () => {
		const user = (await import("@testing-library/user-event")).default.setup();
		render(
			<SnackbarProvider>
				<Harness />
			</SnackbarProvider>
		);
		expect(screen.queryByRole("status")).not.toBeInTheDocument();

		await user.click(screen.getByRole("button", { name: "ok" }));
		await user.click(screen.getByRole("button", { name: "fail" }));
		expect(screen.getByText("Saved it")).toBeInTheDocument();
		expect(screen.getByText("Broke it")).toBeInTheDocument();

		await user.click(screen.getAllByRole("button", { name: "Dismiss message" })[0]!);
		expect(screen.queryByText("Saved it")).not.toBeInTheDocument();
		expect(screen.getByText("Broke it")).toBeInTheDocument();
	});

	it("the same message opened again gets a full countdown of its own", () => {
		vi.useFakeTimers();
		try {
			render(
				<SnackbarProvider>
					<Harness />
				</SnackbarProvider>
			);
			fireEvent.click(screen.getByRole("button", { name: "ok" }));
			act(() => {
				vi.advanceTimersByTime(4800);
			});
			// saved again just before the first message would vanish
			fireEvent.click(screen.getByRole("button", { name: "ok" }));
			act(() => {
				vi.advanceTimersByTime(1000);
			});
			expect(screen.getByText("Saved it")).toBeInTheDocument();
			act(() => {
				vi.advanceTimersByTime(4000);
			});
			expect(screen.queryByText("Saved it")).not.toBeInTheDocument();
		} finally {
			vi.useRealTimers();
		}
	});

	it("stacks a success and an error in one column instead of on top of each other", () => {
		render(
			<SnackbarProvider>
				<Harness />
			</SnackbarProvider>
		);
		fireEvent.click(screen.getByRole("button", { name: "ok" }));
		fireEvent.click(screen.getByRole("button", { name: "fail" }));
		const success = screen.getByRole("status");
		const error = screen.getByRole("alert");
		// one shared positioned container; neither is fixed by itself
		expect(success.parentElement).toBe(error.parentElement);
		expect(success.parentElement).toHaveClass("fixed", "flex-col");
		expect(success).not.toHaveClass("fixed");
		expect(error).not.toHaveClass("fixed");
	});
});
