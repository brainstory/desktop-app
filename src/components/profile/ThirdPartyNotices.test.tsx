import { afterEach, describe, expect, it, vi } from "vitest";
import { render, screen } from "@testing-library/react";

import ThirdPartyNotices from "./ThirdPartyNotices";
import { TITLE } from "../../../scripts/third-party-notices.mjs";

const serve = (body: string, status = 200) =>
	vi.stubGlobal(
		"fetch",
		vi.fn(async () => new Response(body, { status }))
	);

describe("ThirdPartyNotices", () => {
	afterEach(() => {
		vi.unstubAllGlobals();
	});

	it("shows the text the build script generated", async () => {
		serve(`${TITLE}\n\nllama.cpp\nCopyright (c) The ggml authors`);
		render(<ThirdPartyNotices />);
		expect(await screen.findByText(/Copyright \(c\) The ggml authors/)).toBeInTheDocument();
		expect(fetch).toHaveBeenCalledWith("/third-party-notices.txt");
	});

	it("does not show the index page a packaged app serves for a missing file", async () => {
		serve("<!doctype html><title>Brainstory</title>");
		render(<ThirdPartyNotices />);
		expect(await screen.findByText(/does not include the license texts/)).toBeInTheDocument();
	});

	it("says so when the file is missing or unreadable", async () => {
		serve("", 404);
		render(<ThirdPartyNotices />);
		expect(await screen.findByText(/does not include the license texts/)).toBeInTheDocument();
	});
});
