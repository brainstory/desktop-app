import { createElement, memo, type ComponentPropsWithoutRef, type MouseEvent } from "react";
import ReactMarkdown, { type Components, type ExtraProps } from "react-markdown";
import { invoke } from "@tauri-apps/api/core";

import { useSnackbar } from "@ds/Snackbar";

/** Schemes a document link may hand to the system: everything else
 * (relative paths, custom schemes, file:, data:) is rendered as text. */
const EXTERNAL_PROTOCOLS = ["http:", "https:", "mailto:"];

/**
 * The absolute URL a Markdown link may open, or null when it must not be
 * a link at all. Relative links are refused too: they would resolve
 * against the app's own origin and navigate the app window.
 */
export function externalHref(href: string | undefined): string | null {
	if (!href) return null;
	try {
		const url = new URL(href);
		return EXTERNAL_PROTOCOLS.includes(url.protocol) ? url.href : null;
	} catch {
		return null;
	}
}

/**
 * A link inside document text. The text can come from a share file
 * someone else wrote (or from the model), so a click must never navigate
 * the app's only webview: the default action is always cancelled, and
 * the URL is handed to the system browser through the opener plugin.
 */
function ExternalLink({
	href,
	children,
	node: _node,
	...rest
}: ComponentPropsWithoutRef<"a"> & ExtraProps) {
	const { openSnackbar } = useSnackbar();
	const url = externalHref(href);
	if (url === null) {
		return <span>{children}</span>;
	}
	const open = (event: MouseEvent<HTMLAnchorElement>): void => {
		// cancelled first and unconditionally: whatever happens below,
		// the app window stays on the app
		event.preventDefault();
		invoke("plugin:opener|open_url", { url }).catch((err: unknown) => {
			console.error("could not open the link in the system browser", err);
			openSnackbar(false, `Couldn't open the link in your browser: ${url}`);
		});
	};
	return (
		<a
			{...rest}
			href={url}
			title={rest.title ?? url}
			target="_blank"
			rel="noopener noreferrer"
			onClick={open}
			// a middle click would open the URL in a new webview window
			onAuxClick={(event) => event.preventDefault()}
		>
			{children}
		</a>
	);
}

type BlockTag = "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6";
type ContainerTag = "ul" | "ol" | "blockquote";

/**
 * A block that takes its base direction from its own text: documents are
 * written in the user's language, and a right-to-left paragraph must not
 * inherit the page's left-to-right direction.
 */
function autoDirBlock<T extends BlockTag>(tag: T) {
	return function AutoDirBlock({
		node: _node,
		...props
	}: ComponentPropsWithoutRef<T> & ExtraProps) {
		return createElement(tag, { dir: "auto", ...props });
	};
}

/** The first character with a direction of its own: a letter or a
 * direction mark. */
const FIRST_STRONG = /[\p{L}\u200E\u200F\u061C]/u;
/** The right-to-left blocks (Hebrew, Arabic and their neighbours, the
 * presentation forms, the RTL supplementary planes) and marks. */
const RTL_CHARACTER =
	/[\u0590-\u08FF\u200F\uFB1D-\uFDFF\uFE70-\uFEFC\u{10800}-\u{10FFF}\u{1E800}-\u{1EFFF}]/u;

type MarkdownNode = NonNullable<ExtraProps["node"]>["children"][number];

function textOf(node: MarkdownNode): string {
	if (node.type === "text") return node.value;
	return node.type === "element" ? node.children.map(textOf).join("") : "";
}

/** The direction of a text's first strong character, as dir="auto"
 * decides it; undefined (inherit) when it has none. */
function textDirection(text: string): "rtl" | "ltr" | undefined {
	const strong = FIRST_STRONG.exec(text)?.[0];
	if (strong === undefined) return undefined;
	return RTL_CHARACTER.test(strong) ? "rtl" : "ltr";
}

/**
 * A block holding other blocks (its bullets or quote border follow its
 * direction). dir="auto" would not do: it skips descendants with a dir
 * of their own, which every nested paragraph has, so a quote or a loose
 * list would always come out left-to-right.
 */
function textDirContainer<T extends ContainerTag>(tag: T) {
	return function TextDirContainer({ node, ...props }: ComponentPropsWithoutRef<T> & ExtraProps) {
		const dir = textDirection((node?.children ?? []).map(textOf).join(""));
		return createElement(tag, { dir, ...props });
	};
}

// one stable object: a new `components` identity would remount every
// rendered node on each render
const COMPONENTS: Components = {
	a: ExternalLink,
	p: autoDirBlock("p"),
	h1: autoDirBlock("h1"),
	h2: autoDirBlock("h2"),
	h3: autoDirBlock("h3"),
	h4: autoDirBlock("h4"),
	h5: autoDirBlock("h5"),
	h6: autoDirBlock("h6"),
	ul: textDirContainer("ul"),
	ol: textDirContainer("ol"),
	blockquote: textDirContainer("blockquote")
};

/**
 * The one Markdown renderer for idea text (documents, summaries,
 * imported shares). Links open in the system browser instead of
 * navigating the app, blocks follow their text's direction, and the
 * parse is memoised on the source string so a parent re-render (focus
 * highlights, reactions) does not re-parse an unchanged document.
 */
const SafeMarkdown = memo(function SafeMarkdown({ children }: { children?: string | null }) {
	return <ReactMarkdown components={COMPONENTS}>{children}</ReactMarkdown>;
});

export default SafeMarkdown;
