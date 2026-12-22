import { afterEach, beforeEach, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { listen, type EventCallback } from "@tauri-apps/api/event";

/** Commands invoked during the current test that its mockInvoke had no
 * handler for. */
let unexpected: string[] = [];
let unexpectedAllowed = false;

/**
 * Route Tauri IPC by command name for one test:
 *
 *   mockInvoke({ get_idea: () => ({ id: "i1" }) });
 *
 * A command without a handler rejects with a descriptive error and is
 * recorded (see `unexpectedInvokes`). The rejection alone does NOT fail
 * a test: most components catch and log it. A test file that wants the
 * guarantee calls `failOnUnexpectedInvokes()` once at its top level.
 * Call mockInvoke in beforeEach/beforeAll or the test itself; routing
 * resets before every test.
 */
export function mockInvoke(handlers: Record<string, (args: unknown) => unknown>): void {
	const mocked = vi.mocked(invoke);
	mocked.mockImplementation((command: string, args?: unknown) => {
		const handler = handlers[command];
		if (!handler) {
			unexpected.push(command);
			return Promise.reject(new Error(`unexpected invoke("${command}") in test`));
		}
		try {
			return Promise.resolve(handler(args));
		} catch (e) {
			return Promise.reject(e);
		}
	});
}

/** The commands the current test invoked without a mockInvoke handler,
 * in call order. */
export function unexpectedInvokes(): readonly string[] {
	return unexpected;
}

/** Throw when the current test invoked a command its mockInvoke does
 * not route (and did not opt out). The check behind
 * `failOnUnexpectedInvokes`; a single test can also call it directly. */
export function assertNoUnexpectedInvokes(): void {
	if (unexpectedAllowed || unexpected.length === 0) return;
	const commands = [...new Set(unexpected)].join(", ");
	// report once, not again from an outer hook
	unexpected = [];
	throw new Error(
		`the test invoked commands its mockInvoke does not route: ${commands}. ` +
			"Add handlers for them, or call allowUnexpectedInvokes() if the rejection is the point."
	);
}

/**
 * Make every test in the calling file (or describe block) fail when it
 * invoked a command its mockInvoke does not route, even if the code
 * under test caught the rejection. Call it at the top level of a test
 * file or inside a describe. A single test that deliberately leaves a
 * command unrouted opts out with `allowUnexpectedInvokes()`.
 */
export function failOnUnexpectedInvokes(): void {
	afterEach(assertNoUnexpectedInvokes);
}

/** Opt the current test out of `failOnUnexpectedInvokes`. Resets
 * before the next test. */
export function allowUnexpectedInvokes(): void {
	unexpectedAllowed = true;
}

/** The mocked `listen` (setup.ts mocks the module away); configure it
 * with vi.mocked semantics in tests that need it. */
export const mockedListen = vi.mocked(listen);

/** Capture the handlers registered through `listen` during a test and
 * emit fake backend events to them. Handlers are kept per event name:
 * `emit` reaches only the listeners of that event, so a subscription to
 * the wrong event shows up as a test that receives nothing. */
export function captureListen(): {
	/** every captured handler, in registration order */
	handlers: EventCallback<unknown>[];
	/** the event name each handler in `handlers` was registered for */
	events: string[];
	emit: (event: string, payload: unknown) => void;
} {
	const handlers: EventCallback<unknown>[] = [];
	const events: string[] = [];
	vi.mocked(listen).mockImplementation(async (event, handler) => {
		handlers.push(handler);
		events.push(event);
		return () => {};
	});
	return {
		handlers,
		events,
		emit: (event, payload) => {
			handlers.forEach((handler, index) => {
				if (events[index] === event) {
					handler({ event, id: 0, payload });
				}
			});
		}
	};
}

beforeEach(() => {
	vi.mocked(invoke).mockReset();
	unexpected = [];
	unexpectedAllowed = false;
});
