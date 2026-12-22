import { describe, expect, it, vi } from "vitest";
import { render, screen, waitFor } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { invoke } from "@tauri-apps/api/core";

import { mockInvoke } from "@src/test/mock-tauri";
import { ModelStatusNotice } from "./ModelStatusNotice";

describe("ModelStatusNotice", () => {
	it("a cancelled load reads as cancelled, not failed, and can be started again", async () => {
		const user = userEvent.setup();
		mockInvoke({ activate_model: () => null });
		render(
			<ModelStatusNotice availability="error" error="model load cancelled" modelId="m1" />
		);
		expect(screen.getByRole("status")).toHaveTextContent("Loading the AI model was cancelled.");
		expect(screen.queryByText(/failed/)).not.toBeInTheDocument();
		await user.click(screen.getByRole("button", { name: "Load it now" }));
		await waitFor(() =>
			expect(vi.mocked(invoke)).toHaveBeenCalledWith("activate_model", { modelId: "m1" })
		);
	});

	it("a failed load says why and offers another try", () => {
		render(<ModelStatusNotice availability="error" error="bad gguf header" modelId="m1" />);
		expect(screen.getByRole("status")).toHaveTextContent(
			"The AI model failed to load: bad gguf header"
		);
		expect(screen.getByRole("button", { name: "Try again" })).toBeInTheDocument();
	});
});
