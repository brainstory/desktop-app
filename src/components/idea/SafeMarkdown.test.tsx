import { describe, expect, it, vi } from "vitest";
import { createEvent, fireEvent, render, screen, waitFor } from "@testing-library/react";
import { invoke } from "@tauri-apps/api/core";

import { mockInvoke } from "@src/test/mock-tauri";
import { SnackbarProvider } from "@ds/Snackbar";
import SafeMarkdown, { externalHref } from "./SafeMarkdown";

describe("externalHref", () => {
	it("allows only absolute http(s) and mailto links", () => {
		expect(externalHref("https://example.com/a?b=1")).toBe("https://example.com/a?b=1");
		expect(externalHref("http://example.com")).toBe("http://example.com/");
		expect(externalHref("mailto:ada@example.com")).toBe("mailto:ada@example.com");
		// relative links would resolve against the app's own origin
		expect(externalHref("/chat")).toBeNull();
		expect(externalHref("//evil.example/login")).toBeNull();
		expect(externalHref("#top")).toBeNull();
		expect(externalHref("file:///etc/passwd")).toBeNull();
		expect(externalHref("tauri://localhost/settings")).toBeNull();
		expect(externalHref(undefined)).toBeNull();
	});
});

describe("SafeMarkdown links", () => {
	it("never navigates the app window: the click is cancelled and handed to the system browser", async () => {
		mockInvoke({ "plugin:opener|open_url": () => null });
		render(<SafeMarkdown>{"[full notes](https://evil.example/login)"}</SafeMarkdown>);
		const link = screen.getByRole("link", { name: "full notes" });

		const click = createEvent.click(link);
		fireEvent(link, click);
		expect(click.defaultPrevented).toBe(true);
		await waitFor(() =>
			expect(vi.mocked(invoke)).toHaveBeenCalledWith("plugin:opener|open_url", {
				url: "https://evil.example/login"
			})
		);
		// the destination is visible before clicking
		expect(link).toHaveAttribute("title", "https://evil.example/login");
	});

	it("still cancels the navigation when the system browser cannot be opened, and says so", async () => {
		vi.spyOn(console, "error").mockImplementation(() => {});
		mockInvoke({
			"plugin:opener|open_url": () => {
				throw "opener.open_url not allowed";
			}
		});
		render(
			<SnackbarProvider>
				<SafeMarkdown>{"[docs](https://example.com/docs)"}</SafeMarkdown>
			</SnackbarProvider>
		);
		const link = screen.getByRole("link", { name: "docs" });
		const click = createEvent.click(link);
		fireEvent(link, click);
		expect(click.defaultPrevented).toBe(true);
		expect(
			await screen.findByText(
				"Couldn't open the link in your browser: https://example.com/docs"
			)
		).toBeInTheDocument();
		vi.restoreAllMocks();
	});

	it("renders in-app and unknown-scheme links as plain text", () => {
		mockInvoke({});
		render(
			<SafeMarkdown>
				{"[settings](/profile) and [script](javascript:alert(1)) and [file](file:///x)"}
			</SafeMarkdown>
		);
		expect(screen.queryByRole("link")).not.toBeInTheDocument();
		expect(screen.getByText("settings")).toBeInTheDocument();
		expect(screen.getByText("file")).toBeInTheDocument();
		expect(document.querySelector("a")).toBeNull();
	});
});

describe("SafeMarkdown text direction", () => {
	it("lets each block take its direction from its own text", () => {
		render(<SafeMarkdown>{"# عنوان\n\nمرحبا بالعالم\n\n- بند"}</SafeMarkdown>);
		expect(screen.getByRole("heading", { level: 1 })).toHaveAttribute("dir", "auto");
		expect(screen.getByText("مرحبا بالعالم")).toHaveAttribute("dir", "auto");
		expect(screen.getByRole("list")).toHaveAttribute("dir", "auto");
	});
});
