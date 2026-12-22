import { afterEach, describe, expect, it, vi } from "vitest";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";

import {
	allowUnexpectedInvokes,
	assertNoUnexpectedInvokes,
	captureListen,
	failOnUnexpectedInvokes,
	mockInvoke,
	mockedListen,
	unexpectedInvokes
} from "./mock-tauri";

afterEach(() => {
	mockedListen.mockReset();
	mockedListen.mockImplementation(async () => () => {});
});

describe("mockInvoke", () => {
	it("routes by command name and passes the args through", async () => {
		mockInvoke({ get_idea: (args) => ({ got: args }) });
		await expect(invoke("get_idea", { ideaId: "i1" })).resolves.toEqual({
			got: { ideaId: "i1" }
		});
		expect(unexpectedInvokes()).toEqual([]);
	});

	it("turns a throwing handler into a rejection", async () => {
		mockInvoke({
			get_idea: () => {
				throw new Error("no such idea");
			}
		});
		await expect(invoke("get_idea")).rejects.toThrow("no such idea");
		expect(unexpectedInvokes()).toEqual([]);
	});

	it("rejects and records a command without a handler, even when the caller swallows it", async () => {
		mockInvoke({ get_idea: () => ({}) });
		await invoke("delete_idea").catch(() => {});
		await expect(invoke("get_user")).rejects.toThrow('unexpected invoke("get_user") in test');
		expect(unexpectedInvokes()).toEqual(["delete_idea", "get_user"]);
	});

	it("starts every test with an empty record", () => {
		expect(unexpectedInvokes()).toEqual([]);
	});
});

describe("assertNoUnexpectedInvokes", () => {
	it("passes when every command was routed", async () => {
		mockInvoke({ get_idea: () => ({}) });
		await invoke("get_idea");
		expect(() => assertNoUnexpectedInvokes()).not.toThrow();
	});

	it("names each unrouted command once, even though the caller caught the rejection", async () => {
		mockInvoke({});
		await invoke("save_user_settings").catch(() => {});
		await invoke("save_user_settings").catch(() => {});
		await invoke("get_user").catch(() => {});
		expect(() => assertNoUnexpectedInvokes()).toThrow(
			/does not route: save_user_settings, get_user\./
		);
		// reported once
		expect(() => assertNoUnexpectedInvokes()).not.toThrow();
	});

	it("is silenced for one test by allowUnexpectedInvokes", async () => {
		mockInvoke({});
		allowUnexpectedInvokes();
		await invoke("get_user").catch(() => {});
		expect(() => assertNoUnexpectedInvokes()).not.toThrow();
		expect(unexpectedInvokes()).toEqual(["get_user"]);
	});

	it("the opt-out does not leak into the next test", async () => {
		mockInvoke({});
		await invoke("get_user").catch(() => {});
		expect(() => assertNoUnexpectedInvokes()).toThrow();
	});
});

describe("failOnUnexpectedInvokes", () => {
	failOnUnexpectedInvokes();

	it("lets a fully routed test pass", async () => {
		mockInvoke({ get_idea: () => ({}) });
		await expect(invoke("get_idea")).resolves.toEqual({});
	});

	it("lets an opted-out test pass", async () => {
		mockInvoke({});
		allowUnexpectedInvokes();
		await invoke("get_user").catch(() => {});
	});
});

describe("captureListen", () => {
	it("delivers an event only to the handlers registered for that event", async () => {
		const { emit, events, handlers } = captureListen();
		const onDownload = vi.fn();
		const onStatus = vi.fn();
		await listen("model-download", onDownload);
		await listen("llm-status", onStatus);
		expect(events).toEqual(["model-download", "llm-status"]);
		expect(handlers).toHaveLength(2);

		emit("model-download", { id: "m1" });
		expect(onDownload).toHaveBeenCalledWith({
			event: "model-download",
			id: 0,
			payload: { id: "m1" }
		});
		expect(onStatus).not.toHaveBeenCalled();
	});

	it("delivers nothing for an event nobody listens to", async () => {
		const { emit } = captureListen();
		const handler = vi.fn();
		await listen("llm-status", handler);
		emit("model-download", {});
		expect(handler).not.toHaveBeenCalled();
	});
});
