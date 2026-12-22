import { afterEach, beforeEach, describe, expect, it, vi } from "vitest";
import { act, fireEvent, render, renderHook, screen } from "@testing-library/react";

import { useConfirmClick, useTimeout } from "./useTimeout";

beforeEach(() => {
	vi.useFakeTimers();
});

afterEach(() => {
	vi.useRealTimers();
});

describe("useTimeout", () => {
	it("runs the scheduled callback after the delay", () => {
		const fn = vi.fn();
		const { result } = renderHook(() => useTimeout());
		act(() => result.current[0](fn, 1000));
		act(() => {
			vi.advanceTimersByTime(999);
		});
		expect(fn).not.toHaveBeenCalled();
		act(() => {
			vi.advanceTimersByTime(1);
		});
		expect(fn).toHaveBeenCalledTimes(1);
	});

	it("re-scheduling replaces the pending timer", () => {
		const first = vi.fn();
		const second = vi.fn();
		const { result } = renderHook(() => useTimeout());
		act(() => result.current[0](first, 1000));
		act(() => result.current[0](second, 1000));
		act(() => {
			vi.advanceTimersByTime(1000);
		});
		expect(first).not.toHaveBeenCalled();
		expect(second).toHaveBeenCalledTimes(1);
	});

	it("cancel stops the pending timer", () => {
		const fn = vi.fn();
		const { result } = renderHook(() => useTimeout());
		act(() => result.current[0](fn, 1000));
		act(() => result.current[1]());
		act(() => {
			vi.advanceTimersByTime(5000);
		});
		expect(fn).not.toHaveBeenCalled();
	});

	it("clears the timer on unmount", () => {
		const fn = vi.fn();
		const { result, unmount } = renderHook(() => useTimeout());
		act(() => result.current[0](fn, 1000));
		unmount();
		act(() => {
			vi.advanceTimersByTime(5000);
		});
		expect(fn).not.toHaveBeenCalled();
		expect(vi.getTimerCount()).toBe(0);
	});

	it("returns stable identities across renders", () => {
		const { result, rerender } = renderHook(() => useTimeout());
		const [schedule, cancel] = result.current;
		rerender();
		expect(result.current[0]).toBe(schedule);
		expect(result.current[1]).toBe(cancel);
	});
});

describe("useConfirmClick", () => {
	it("arms on the first click and confirms on the second", () => {
		const { result } = renderHook(() => useConfirmClick(5000));
		let confirmed = true;
		act(() => {
			confirmed = result.current.confirm();
		});
		expect(confirmed).toBe(false);
		expect(result.current.isConfirming).toBe(true);

		act(() => {
			confirmed = result.current.confirm();
		});
		expect(confirmed).toBe(true);
		expect(result.current.isConfirming).toBe(false);
		expect(result.current.secondsLeft).toBeNull();
	});

	it("the second half of a person's double-click does not confirm", () => {
		const { result } = renderHook(() => useConfirmClick(5000));
		// a real double-click: two trusted clicks, detail 1 then 2
		act(() => {
			result.current.confirm({ detail: 1, isTrusted: true });
		});
		let confirmed = true;
		act(() => {
			confirmed = result.current.confirm({ detail: 2, isTrusted: true });
		});
		expect(confirmed).toBe(false);
		// still armed, so the prompt can be read and answered
		expect(result.current.isConfirming).toBe(true);

		// a separate, deliberate click confirms
		act(() => {
			confirmed = result.current.confirm({ detail: 1, isTrusted: true });
		});
		expect(confirmed).toBe(true);
		expect(result.current.isConfirming).toBe(false);
	});

	it("a triple-click does not confirm either", () => {
		const { result } = renderHook(() => useConfirmClick(5000));
		let confirmed = true;
		for (const detail of [1, 2, 3]) {
			act(() => {
				confirmed = result.current.confirm({ detail, isTrusted: true });
			});
		}
		expect(confirmed).toBe(false);
		expect(result.current.isConfirming).toBe(true);
	});

	it("keyboard activation (detail 0) confirms on the second press", () => {
		const { result } = renderHook(() => useConfirmClick(5000));
		act(() => {
			result.current.confirm({ detail: 0, isTrusted: true });
		});
		let confirmed = false;
		act(() => {
			confirmed = result.current.confirm({ detail: 0, isTrusted: true });
		});
		expect(confirmed).toBe(true);
	});

	it("reads the click being dispatched when the caller passes none", () => {
		const { result } = renderHook(() => useConfirmClick(5000));
		// scripts cannot dispatch a trusted event, so stand in for the one
		// the browser would expose
		const eventSpy = vi.spyOn(window, "event", "get");
		const personClicks = (detail: number): boolean => {
			eventSpy.mockReturnValue({ detail, isTrusted: true } as unknown as Event);
			let confirmed = false;
			act(() => {
				confirmed = result.current.confirm();
			});
			return confirmed;
		};
		try {
			expect(personClicks(1)).toBe(false);
			// the second half of the double-click: still armed
			expect(personClicks(2)).toBe(false);
			expect(result.current.isConfirming).toBe(true);
			// a separate click confirms
			expect(personClicks(1)).toBe(true);
		} finally {
			eventSpy.mockRestore();
		}
	});

	it("a scripted click is never the second half of a double-click", () => {
		// untrusted, like every test driver's
		function DeleteButton({ onDelete }: { onDelete: () => void }) {
			const { isConfirming, confirm } = useConfirmClick(5000);
			return (
				<button
					onClick={() => {
						if (confirm()) onDelete();
					}}
				>
					{isConfirming ? "Really delete?" : "Delete"}
				</button>
			);
		}
		const onDelete = vi.fn();
		render(<DeleteButton onDelete={onDelete} />);
		const button = screen.getByRole("button");
		fireEvent.click(button, { detail: 1 });
		expect(button).toHaveTextContent("Really delete?");
		fireEvent.click(button, { detail: 2 });
		expect(onDelete).toHaveBeenCalledTimes(1);
	});

	it("counts down once a second and resets after the timeout", () => {
		const { result } = renderHook(() => useConfirmClick(5000));
		act(() => {
			result.current.confirm();
		});
		expect(result.current.secondsLeft).toBe(5);
		act(() => {
			vi.advanceTimersByTime(1000);
		});
		expect(result.current.secondsLeft).toBe(4);
		act(() => {
			vi.advanceTimersByTime(3000);
		});
		expect(result.current.secondsLeft).toBe(1);
		expect(result.current.isConfirming).toBe(true);
		act(() => {
			vi.advanceTimersByTime(1000);
		});
		expect(result.current.isConfirming).toBe(false);
		expect(result.current.secondsLeft).toBeNull();
	});

	it("a click after the reset arms again instead of confirming", () => {
		const { result } = renderHook(() => useConfirmClick(5000));
		act(() => {
			result.current.confirm();
		});
		act(() => {
			vi.advanceTimersByTime(5000);
		});
		let confirmed = true;
		act(() => {
			confirmed = result.current.confirm();
		});
		expect(confirmed).toBe(false);
		expect(result.current.isConfirming).toBe(true);
	});

	it("reset disarms immediately", () => {
		const { result } = renderHook(() => useConfirmClick(5000));
		act(() => {
			result.current.confirm();
		});
		act(() => result.current.reset());
		expect(result.current.isConfirming).toBe(false);
		expect(result.current.secondsLeft).toBeNull();
	});

	it("leaves no timers running after unmount", () => {
		const { result, unmount } = renderHook(() => useConfirmClick(5000));
		act(() => {
			result.current.confirm();
		});
		unmount();
		expect(vi.getTimerCount()).toBe(0);
	});
});
