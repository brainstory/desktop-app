import { useState } from "react";
import Button from "./Button";
import { useConfirmClick } from "@src/hooks/useTimeout";

/**
 * Password input for a stored secret (token / API key). The backend never
 * sends the real value back to the UI, only whether one is stored plus a
 * masked hint. An empty field means "keep the stored value"; Remove is the
 * only way to clear it, and takes two clicks: the stored value cannot be
 * read back, and the button sits right beside Save. The typed value is
 * cleared only after onSave confirmed saving IT (a removal leaves a typed
 * replacement alone); a rejected save keeps it for a retry, and clicks are
 * ignored while a save is pending.
 */
interface SecretFieldProps {
	placeholder?: string;
	stored?: boolean;
	hint?: string | null;
	saveLabel?: string;
	/** Resolves false (or rejects) when the value was not stored. */
	onSave: (value: string) => Promise<boolean> | void;
	/** Mirrors the typed value (e.g. so a Test button can try it before
	 * it is saved); fires with "" once a confirmed save clears it. */
	onValueChange?: (value: string) => void;
	inputClasses?: string;
	/** id for the input, so a <label htmlFor> can point at it */
	inputId?: string;
}

export default function SecretField({
	placeholder,
	stored = false,
	hint,
	saveLabel = "Save",
	onSave,
	onValueChange,
	inputClasses = "",
	inputId
}: SecretFieldProps) {
	const [value, setValue] = useState("");
	const [pending, setPending] = useState(false);
	const [error, setError] = useState<string | null>(null);
	const removal = useConfirmClick();

	/** Submit and wait for the confirmed outcome; `false` keeps the value. */
	const submit = async (next: string, failedMessage: string): Promise<void> => {
		if (pending) return;
		setPending(true);
		setError(null);
		let outcome: boolean | void;
		try {
			outcome = await onSave(next);
		} catch {
			outcome = false;
		}
		setPending(false);
		if (outcome === false) {
			// keep the typed secret so the user can simply retry
			setError(failedMessage);
		} else if (next !== "") {
			// confirmed: the raw value only ever lived in this input
			// (a removal saved nothing typed: a replacement being
			// entered stays for its own Save)
			setValue("");
			onValueChange?.("");
		}
	};

	return (
		<div className="min-w-0">
			{stored && (
				<p className="text-green-700 mb-2">
					Saved ({hint}). It is stored locally and never displayed.
				</p>
			)}
			{error && (
				<p role="alert" className="text-red-600 mb-2">
					{error}
				</p>
			)}
			<div className="flex flex-wrap gap-2">
				<input
					id={inputId}
					type="password"
					value={value}
					onChange={(e) => {
						setValue(e.target.value);
						setError(null);
						onValueChange?.(e.target.value);
					}}
					className={`border border-stone-300 text-stone-900 text-sm rounded-lg focus:ring-accent-500 focus:border-accent-500 flex-1 min-w-0 p-2 ${inputClasses}`}
					placeholder={stored ? "Leave empty to keep the saved value" : placeholder}
				/>
				<Button
					variant="pink"
					disabled={pending || value === ""}
					onClick={() =>
						void submit(
							value,
							"Did not save - the typed value is kept so you can retry."
						)
					}
				>
					{saveLabel}
				</Button>
				{stored && (
					<Button
						variant="bordered"
						disabled={pending}
						classes={
							removal.isConfirming
								? "ring-red-400 text-red-600 whitespace-nowrap"
								: ""
						}
						onClick={(event) => {
							if (!removal.confirm(event)) return;
							void submit(
								"",
								"Did not remove - the stored value is unchanged, try again."
							);
						}}
					>
						{removal.isConfirming ? (
							<span aria-live="polite">{`Really remove? (${removal.secondsLeft ?? 0}s)`}</span>
						) : (
							"Remove"
						)}
					</Button>
				)}
			</div>
		</div>
	);
}
