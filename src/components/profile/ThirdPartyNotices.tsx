import { useEffect, useState } from "react";

const NOTICES_URL = "/third-party-notices.txt";
/** First line of the generated file. Checked because the packaged app
 * answers an unknown path with its index page instead of a 404. */
const NOTICES_TITLE = "Third-party notices";

type Notices = { state: "loading" } | { state: "missing" } | { state: "ready"; text: string };

/** The licence texts of everything the app is built from, generated into
 * packaged builds by scripts/third-party-notices.mjs. */
export default function ThirdPartyNotices() {
	const [notices, setNotices] = useState<Notices>({ state: "loading" });

	useEffect(() => {
		let isCurrent = true;
		const load = async (): Promise<Notices> => {
			const response = await fetch(NOTICES_URL);
			const text = response.ok ? await response.text() : "";
			return text.startsWith(NOTICES_TITLE) ? { state: "ready", text } : { state: "missing" };
		};
		void load()
			.catch((err): Notices => {
				console.error("could not load the third-party notices", err);
				return { state: "missing" };
			})
			.then((loaded) => {
				if (isCurrent) setNotices(loaded);
			});
		return () => {
			isCurrent = false;
		};
	}, []);

	if (notices.state === "loading") {
		return <p className="text-sm text-stone-700 text-center">Loading…</p>;
	}
	if (notices.state === "missing") {
		return (
			<p className="text-sm text-stone-700 text-center">
				This build does not include the license texts. They are generated for packaged
				builds.
			</p>
		);
	}
	return (
		<pre className="max-w-5xl mx-auto text-xs text-stone-700 whitespace-pre-wrap break-words">
			{notices.text}
		</pre>
	);
}
