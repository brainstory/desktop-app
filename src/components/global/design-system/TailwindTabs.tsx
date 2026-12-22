import {
	useId,
	useState,
	createContext,
	useContext,
	Children,
	isValidElement,
	type ReactNode,
	type ComponentProps
} from "react";
import { QUERY_PARAMS } from "@src/tauri/commands";

/*

Usage (or look at TailwindComposedTabs):

<TailwindTabs>
	<TailwindTabList>
		{data.map(tab => (
			<TailwindTab>{tab.label}</TailwindTab>
		))}
	</TailwindTabList>
	<TailwindTabPanels>
		{data.map(tab => (
			<TailwindTabPanel>{tab.content}</TailwindTabPanel>
		))}
	</TailwindTabPanels>
</TailwindTabs>

*/

interface TabsContextValue {
	activeIndex: number;
	setActiveIndex: (index: number) => void;
	tabCount: number;
	/** unique per tab set: two sets on one page must not share ids */
	idPrefix: string;
}

const TabsContext = createContext<TabsContextValue | undefined>(undefined);

interface TailwindTabsProps {
	children: ReactNode;
	activeTab?: number;
	/** Values for the ?tab= URL param, one per tab; keeps deep links alive on click/back. */
	tabParams?: string[];
}

function TailwindTabs({ children, activeTab = 0, tabParams }: TailwindTabsProps) {
	const idPrefix = useId();
	// Clamp to the real tab count: an activeTab from a ?tab= deep link
	// that this tab set doesn't have (e.g. "feedback" on a feedback idea,
	// which has no feedback tab) must land on a real panel, not render
	// nothing.
	const tabCount = countTabs(children);
	const clamp = (index: number) => Math.max(0, Math.min(index, tabCount - 1));
	const [activeTabIndex, setActiveTabIndex] = useState(() => clamp(activeTab));

	const setActiveIndex = (index: number) => {
		const next = clamp(index);
		setActiveTabIndex(next);
		const param = tabParams?.[next];
		if (param) {
			const url = new URL(window.location.href);
			url.searchParams.set(QUERY_PARAMS.tab, param);
			// keep the entry's state: the client router stores its index
			// and scroll position there and ignores popstate for entries
			// without it (Back would change the URL but not the page)
			history.replaceState(history.state, "", url);
		}
	};

	return (
		<TabsContext.Provider
			value={{
				activeIndex: activeTabIndex,
				setActiveIndex,
				tabCount,
				idPrefix
			}}
		>
			<div className="h-full">{children}</div>
		</TabsContext.Provider>
	);
}

/** The number of tabs: the children of the TailwindTabList inside this
 * tab set. TailwindTabs' own children are the list and the panels, so
 * counting those capped every tab set at two tabs. */
function countTabs(children: ReactNode): number {
	let count = 0;
	Children.forEach(children, (child) => {
		if (isValidElement<{ children?: ReactNode }>(child) && child.type === TailwindTabList) {
			count = Children.count(child.props.children);
		}
	});
	return Math.max(count, 1);
}

const TabContext = createContext<number>(0);

function TailwindTabList({ children }: { children: ReactNode }) {
	const wrappedChildren = Children.map(children, (child, index) => (
		<TabContext.Provider value={index}>{child}</TabContext.Provider>
	));
	return (
		<div role="tablist" className="flex flex-wrap justify-center mb-6 gap-1">
			{wrappedChildren}
		</div>
	);
}

function TailwindTab({
	children,
	isDisabled,
	tooltipText = "",
	...rest
}: {
	children?: ReactNode;
	isDisabled?: boolean;
	tooltipText?: string;
} & Omit<ComponentProps<"button">, "children">) {
	const index = useContext(TabContext);
	const ctx = useContext(TabsContext);
	const activeTabIndex = ctx?.activeIndex ?? 0;
	const setActiveIndex = ctx?.setActiveIndex ?? (() => {});
	const tabCount = ctx?.tabCount ?? 1;
	const idPrefix = ctx?.idPrefix ?? "tw";
	const isActive = index === activeTabIndex;
	const tooltipId = `${idPrefix}-tab-${index}-tooltip`;
	const hasTooltip = tooltipText !== "";

	const moveFocus = (targetIndex: number, direction: 1 | -1) => {
		// roving tabindex: focus (and select) the enabled tab at or after
		// `targetIndex`. Disabled tabs are skipped (focusing them is a
		// no-op that strands arrow navigation), looping at most one full
		// lap; arrows pass their neighbour, Home/End the list edge.
		for (let step = 0; step < tabCount; step++) {
			const candidate = (targetIndex + direction * step + tabCount * 2) % tabCount;
			const sibling = document.getElementById(`${idPrefix}-tab-${candidate}`);
			if (sibling && !sibling.hasAttribute("disabled")) {
				sibling.focus();
				sibling.click();
				return;
			}
		}
	};

	const handleKeyDown = (event: React.KeyboardEvent<HTMLButtonElement>): void => {
		switch (event.key) {
			case "ArrowRight":
				event.preventDefault();
				moveFocus((index + 1) % tabCount, 1);
				break;
			case "ArrowLeft":
				event.preventDefault();
				moveFocus((index - 1 + tabCount) % tabCount, -1);
				break;
			case "Home":
				event.preventDefault();
				moveFocus(0, 1);
				break;
			case "End":
				event.preventDefault();
				moveFocus(tabCount - 1, -1);
				break;
		}
	};

	return (
		<div className="group inline-block relative">
			<button
				id={`${idPrefix}-tab-${index}`}
				type="button"
				role="tab"
				aria-selected={isActive}
				aria-controls={`${idPrefix}-tabpanel-${index}`}
				tabIndex={isActive ? 0 : -1}
				aria-describedby={hasTooltip ? tooltipId : undefined}
				disabled={isDisabled}
				className={`cursor-pointer text-sm font-medium bg-white p-3 border-b-4 focus-visible:ring-4 focus-visible:outline-none focus-visible:ring-pink-300 ${
					isDisabled
						? "border-stone-200 opacity-50 cursor-not-allowed"
						: isActive
							? `active border-pink-300`
							: "border-stone-200 hover:text-pink-600 hover:border-accent-600"
				}`}
				onClick={isDisabled ? undefined : () => setActiveIndex(index)}
				onKeyDown={handleKeyDown}
				{...rest}
			>
				{children}
			</button>
			{hasTooltip && !isDisabled && (
				<div
					id={tooltipId}
					role="tooltip"
					className="w-full text-center pointer-events-none absolute top-full left-1/2 transform -translate-x-1/2 p-2 bg-stone-800 text-white text-sm rounded opacity-0 group-hover:opacity-100 group-focus-within:opacity-100 transition-opacity duration-300"
				>
					{tooltipText}
				</div>
			)}
			{/* a disabled tab's explanation must never hide behind a hover
			    tooltip: keyboard users cannot hover */}
			{hasTooltip && isDisabled && (
				<div
					id={tooltipId}
					className="w-full text-center pointer-events-none absolute top-full left-1/2 transform -translate-x-1/2 p-1 text-stone-500 text-xs whitespace-nowrap"
				>
					{tooltipText}
				</div>
			)}
		</div>
	);
}

function TailwindTabPanels({ children }: { children: ReactNode }) {
	const activeIndex = useContext(TabsContext)?.activeIndex ?? 0;
	return Children.toArray(children)[activeIndex];
}

function TailwindTabPanel({ children }: { children: ReactNode }) {
	return children;
}

/** Panel wrapper that derives its id/aria wiring from the shared tab
 * context, so a second tab set on the page can never collide. */
function TailwindTabPanelShell({ index, children }: { index: number; children: ReactNode }) {
	const idPrefix = useContext(TabsContext)?.idPrefix ?? "tw";
	return (
		<div
			id={`${idPrefix}-tabpanel-${index}`}
			role="tabpanel"
			aria-labelledby={`${idPrefix}-tab-${index}`}
			className="outline-none"
		>
			{children}
		</div>
	);
}

interface ComposedTab {
	label: string;
	content: ReactNode;
	tooltipText?: string;
	disabled?: boolean;
}

function TailwindComposedTabs({
	data,
	activeTab = 0,
	tabParams
}: {
	data: ComposedTab[];
	activeTab?: number;
	tabParams?: string[];
}) {
	return (
		<TailwindTabs activeTab={activeTab} tabParams={tabParams}>
			<TailwindTabList>
				{data.map((tab, i) => (
					<TailwindTab
						isDisabled={tab.disabled}
						tooltipText={tab.tooltipText ? tab.tooltipText : ""}
						key={`tw-tab-${i}`}
					>
						{tab.label}
					</TailwindTab>
				))}
			</TailwindTabList>
			<TailwindTabPanels>
				{data.map((tab, i) => (
					<TailwindTabPanel key={`tw-tabp-${i}`}>
						{/* only the active panel is in the DOM; ids come from
						    the shared context so two tab sets cannot collide */}
						<TailwindTabPanelShell index={i}>{tab.content}</TailwindTabPanelShell>
					</TailwindTabPanel>
				))}
			</TailwindTabPanels>
		</TailwindTabs>
	);
}

export {
	TailwindTabs,
	TailwindTabList,
	TailwindTab,
	TailwindTabPanels,
	TailwindTabPanel,
	TailwindComposedTabs
};
