import { useState, useEffect, useRef, useSyncExternalStore } from "react";
import type { IconName } from "@ds/Icon";
import UpdaterBanner from "@ds/UpdaterBanner";
import Button from "@ds/Button";
import { useMediaQuery } from "@src/hooks/useMediaQuery";
import { cn } from "@helpers/cn";
import DownloadProgressPill from "@components/global/DownloadProgressPill";
import QuickCaptureBlockedNotice from "@components/global/QuickCaptureBlockedNotice";
import { SnackbarProvider } from "@ds/Snackbar";

const buttons = [
	{ icon: "add" as IconName, text: "New", href: "/chat", id: "new-idea" },
	{ icon: "home" as IconName, text: "Dashboard", href: "/dashboard", id: "dashboard" },
	{ icon: "settings-outline" as IconName, text: "Settings", href: "/profile", id: "profile" }
];

function Navigation() {
	return (
		<>
			<UpdaterBanner />
			<SnackbarProvider>
				<QuickCaptureBlockedNotice />
			</SnackbarProvider>
			<NavigationInner />
		</>
	);
}

/** Everything that changes the path under a sidebar that is persisted
 * across client-side navigation (it does not re-render between pages on
 * its own): the router finishing a page, and history traversal. */
const PATH_CHANGE_EVENTS: [target: "document" | "window", type: string][] = [
	["document", "astro:after-swap"],
	["document", "astro:page-load"],
	["window", "popstate"]
];

function subscribeToPathname(onChange: () => void): () => void {
	for (const [target, type] of PATH_CHANGE_EVENTS) {
		(target === "document" ? document : window).addEventListener(type, onChange);
	}
	return () => {
		for (const [target, type] of PATH_CHANGE_EVENTS) {
			(target === "document" ? document : window).removeEventListener(type, onChange);
		}
	};
}

/** The current path, but only after hydration: the server render (and
 * the first client pass) see null, so aria-current never mismatches. */
function useClientPathname(): string | null {
	return useSyncExternalStore(
		subscribeToPathname,
		() => window.location.pathname,
		() => null
	);
}

function NavigationInner() {
	const [isSidebarOpen, setIsSidebarOpen] = useState(false);
	const navButtons = buttons;
	const openButtonRef = useRef<HTMLButtonElement | null>(null);
	const closeButtonRef = useRef<HTMLButtonElement | null>(null);
	// Below `sm` the sidebar is an off-canvas drawer; at sm+ (always, in
	// the desktop window) it is permanently visible. The server render
	// assumes desktop so the sidebar is usable before hydration.
	const isMobile = useMediaQuery("(max-width: 639px)", false);
	const isHidden = isMobile && !isSidebarOpen;
	const pathname = useClientPathname();

	const handleOpenSidebar = () => {
		setIsSidebarOpen(true);
	};

	const handleCloseSidebar = () => {
		setIsSidebarOpen(false);
	};

	// Mobile drawer behavior: Escape closes, focus starts inside the
	// drawer and returns to the hamburger button on close.
	useEffect(() => {
		if (!isSidebarOpen) return;

		closeButtonRef.current?.focus();

		const openButton = openButtonRef.current;
		const onKeyDown = (event: globalThis.KeyboardEvent): void => {
			if (event.key === "Escape") {
				setIsSidebarOpen(false);
			}
		};
		window.addEventListener("keydown", onKeyDown);
		return () => {
			window.removeEventListener("keydown", onKeyDown);
			openButton?.focus();
		};
	}, [isSidebarOpen]);

	return (
		<div>
			{/* Open Sidebar Button */}
			<Button
				variant="transparent"
				ref={openButtonRef}
				icon="menu"
				onClick={handleOpenSidebar}
				aria-label="Open Sidebar"
				classes="mt-2 ml-3 sm:hidden"
			/>

			{/* Mobile scrim behind the open drawer */}
			{isSidebarOpen && (
				<div
					className="fixed inset-0 z-30 bg-black opacity-40 sm:hidden"
					aria-hidden="true"
					onClick={handleCloseSidebar}
				/>
			)}

			{/* Sidebar */}
			<aside
				className={cn(
					"top-0 left-0 z-40 w-64 h-full transition-transform sm:translate-x-0 fixed p-4 sm:pr-0 bg-stone-50 sm:sticky",
					!isSidebarOpen && "-translate-x-full"
				)}
				aria-label="Sidebar"
				// inert only while actually hidden (closed mobile drawer): the
				// off-screen links must not be focusable or clickable then
				inert={isHidden ? true : undefined}
			>
				<a href="/" className="flex justify-center items-center mt-2 mb-6 sm:mb-8">
					<img src="/logo.svg" className="h-8 mr-3 sm:h-12" alt="Brainstory Logo" />
				</a>
				<Button
					variant="transparent"
					ref={closeButtonRef}
					icon="close"
					onClick={handleCloseSidebar}
					aria-label="Close Sidebar"
					classes="absolute top-2 right-2 sm:hidden"
				/>
				<ul className="space-y-2 font-medium">
					{navButtons.map((button) => {
						if (button.id === "new-idea") {
							return (
								<li key="new-idea-pink" className="mx-5">
									{/* Real anchors: cmd-click / open-in-new-tab / screen
									    readers keep working */}
									<Button
										variant="pink"
										icon={button.icon}
										iconClasses="mr-0.5"
										full
										href={button.href}
										// the e2e smoke test drives the app through
										// this entry point
										data-testid="new-idea-button"
									>
										{button.text}
									</Button>
									<div className="text-center mt-2">
										<a
											className="text-xs font-normal text-stone-500 underline hover:text-slate-700 underline-offset-2 hover:no-underline"
											href="/get-started"
										>
											Guide me
										</a>
									</div>
									<hr className="w-48 h-[1px] mx-auto mt-4 mb-6 bg-stone-200 border-0 rounded" />
								</li>
							);
						}

						const isActive = pathname === button.href;
						return (
							<li key={button.id}>
								<Button
									variant="transparent"
									id={button.id}
									icon={button.icon}
									href={button.href}
									left
									full
									aria-current={isActive ? "page" : undefined}
								>
									{button.text}
								</Button>
							</li>
						);
					})}
				</ul>
				<DownloadProgressPill />
			</aside>
		</div>
	);
}

export default Navigation;
