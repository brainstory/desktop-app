//! The app shell around the windows and pages: the tray menu, dock and
//! tray presence, quick capture, and the quit path. Split out of lib.rs
//! so each piece stays small enough for rustfmt to keep formatting it.

use std::sync::Mutex;

use tauri::menu::{CheckMenuItem, Menu, MenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, Wry};

use crate::models::AppState;
use crate::{keys, reminders};

/// Handle to the tray's reminder check item, kept so settings-page changes
/// can sync its checkmark (otherwise it shows the opposite of reality).
static TRAY_REMINDER_ITEM: Mutex<Option<CheckMenuItem<Wry>>> = Mutex::new(None);

pub(crate) fn sync_tray_reminder_check(enabled: bool) {
	let guard = TRAY_REMINDER_ITEM.lock().unwrap_or_else(|e| e.into_inner());
	if let Some(item) = guard.as_ref() {
		if let Err(e) = item.set_checked(enabled) {
			log::warn!("failed to update tray reminder checkmark: {e}");
		}
	}
}

pub(crate) fn setup_tray(app: &tauri::App) -> tauri::Result<()> {
	let reminder_enabled = app
		.state::<AppState>()
		.db
		.get_setting(keys::setting::REMINDER_ENABLED)
		.map(|v| v == "true")
		.unwrap_or(false);

	let new_idea = MenuItem::with_id(app, "new_idea", "New Idea", true, None::<&str>)?;
	let open = MenuItem::with_id(app, "open", "Open Brainstory", true, None::<&str>)?;
	let reminder = CheckMenuItem::with_id(
		app,
		"reminder",
		"Daily reminder",
		true,
		reminder_enabled,
		None::<&str>,
	)?;
	let quit = MenuItem::with_id(app, "quit", "Quit Brainstory", true, None::<&str>)?;
	let menu = Menu::with_items(app, &[&new_idea, &open, &reminder, &quit])?;

	*TRAY_REMINDER_ITEM.lock().unwrap_or_else(|e| e.into_inner()) = Some(reminder);

	let mut tray = TrayIconBuilder::with_id("main-tray")
		.menu(&menu)
		.show_menu_on_left_click(false)
		.tooltip("Brainstory")
		.on_menu_event(|app, event| match event.id().as_ref() {
			"new_idea" => open_new_idea(app),
			"open" => show_main_window(app),
			"reminder" => {
				let app = app.clone();
				// the DB work stays off the main thread (the menu event
				// runs there); the flip itself is one transaction
				tauri::async_runtime::spawn_blocking(move || {
					let state = app.state::<AppState>();
					let enabled = match state
						.db
						.toggle_setting_bool(keys::setting::REMINDER_ENABLED, false)
					{
						Ok(enabled) => enabled,
						Err(e) => {
							log::error!("failed to save reminder setting: {e}");
							// the native item already flipped its own
							// checkmark on the click: put it back on what
							// is actually stored
							let stored = state
								.db
								.get_setting(keys::setting::REMINDER_ENABLED)
								.map(|v| v == "true")
								.unwrap_or(false);
							sync_tray_reminder_check(stored);
							return;
						}
					};
					// enabling after today's time must not fire at once:
					// mark today as handled before waking the scheduler
					if enabled {
						if let Some(today) =
							reminders::initial_last_fired_for_enable(&state.db, None)
						{
							if let Err(e) = state
								.db
								.set_setting(keys::setting::REMINDER_LAST_FIRED, &today)
							{
								log::warn!("failed to record reminder state: {e}");
							}
						}
					}
					// keep the native checkmark and the setting in lockstep
					sync_tray_reminder_check(enabled);
					// the settings page caches get_user_settings: tell it
					// the reminder moved so its toggle follows
					if let Err(e) = app.emit(
						"user-settings-changed",
						serde_json::json!({ "reminderEnabled": enabled }),
					) {
						log::warn!("failed to broadcast the reminder change: {e}");
					}
					// wake the scheduler so the toggle applies immediately
					reminders::notify_settings_changed();
				});
			}
			"quit" => {
				// the page may be alive behind a hidden window with an
				// autosave still pending: let it flush first
				quit_after_page_flush(app);
			}
			_ => {}
		})
		.on_tray_icon_event(|tray, event| {
			if let TrayIconEvent::Click {
				button: MouseButton::Left,
				button_state: MouseButtonState::Up,
				..
			} = event
			{
				show_main_window(tray.app_handle());
			}
		});

	if let Some(icon) = app.default_window_icon() {
		tray = tray.icon(icon.clone());
	}
	tray.build(app)?;
	Ok(())
}

/// Show/hide the dock icon and tray icon per user settings. When the tray is
/// hidden, closing the window quits the app so it can't get stranded running
/// invisibly in the background.
pub(crate) fn apply_presence(app: &AppHandle, dock: bool, tray: bool) {
	{
		let state = app.state::<AppState>();
		state
			.quit_on_close
			.store(!tray, std::sync::atomic::Ordering::Relaxed);
	}

	#[cfg(target_os = "macos")]
	{
		if let Err(e) = app.set_dock_visibility(dock) {
			log::warn!("failed to set dock visibility: {e}");
		}
		if !dock {
			// Resigning the regular activation policy can bounce focus to
			// Finder; take it back so the app stays front and center.
			match objc2::MainThreadMarker::new() {
				Some(mtm) => {
					objc2_app_kit::NSApplication::sharedApplication(mtm).activate();
				}
				None => log::warn!("apply_presence ran off the main thread; not re-activating"),
			}
		}
	}
	#[cfg(not(target_os = "macos"))]
	let _ = dock;

	if let Some(tray_icon) = app.tray_by_id("main-tray") {
		if let Err(e) = tray_icon.set_visible(tray) {
			log::warn!("failed to set tray visibility: {e}");
		}
	}
}

/// How long a quit waits for the page's final autosave to land.
const PAGE_FLUSH_GRACE: std::time::Duration = std::time::Duration::from_secs(1);

/// Set by the first quit request, so a second one (a double click on
/// Quit, close then Quit) does not start a second countdown.
static QUIT_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Quit from the main thread while the page is still alive (the window
/// close with the tray hidden, the tray's Quit item): ask the page to
/// flush its pending autosave, then exit a moment later.
///
/// The wait must not happen on the calling thread. The page's save
/// comes back as an IPC request, and the webview delivers those on the
/// main thread: sleeping there (as this path used to) meant the request
/// could not even be received before the process exited. It also has to
/// run before `shutdown_and_exit` raises the shutdown flag, which
/// refuses every new write - so the old order (flag first, then ask for
/// the flush) turned the very save it was waiting for into an error.
/// Here the window hides at once, the main thread goes back to its
/// event loop so the save can arrive and be written, and a helper
/// thread finishes the exit after the grace period.
pub(crate) fn quit_after_page_flush(app: &AppHandle) {
	if QUIT_STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
		return;
	}
	let Some(window) = app.get_webview_window("main") else {
		// no page left to flush
		shutdown_and_exit(app);
	};
	// this path ends in _exit without a RunEvent::Exit, which is the
	// only place the window-state plugin writes its file: save the
	// geometry here, while the window is still shown where the user
	// left it
	save_window_state(app);
	// the quit should look immediate even though the process lingers
	window.hide().ok();
	if let Err(e) = window.eval("window.dispatchEvent(new Event('pagehide'));") {
		log::warn!("failed to ask the page for its final save: {e}");
	}
	let app = app.clone();
	std::thread::spawn(move || {
		std::thread::sleep(PAGE_FLUSH_GRACE);
		shutdown_and_exit(&app);
	});
}

/// True once a quit is under way (see [`quit_after_page_flush`]).
pub(crate) fn quit_started() -> bool {
	QUIT_STARTED.load(std::sync::atomic::Ordering::SeqCst)
}

/// Write the window's size and position to the window-state plugin's
/// file. Visibility is left out: the quit paths hide the window (or
/// find it hidden in the tray), and "hidden" is not a state to restore.
fn save_window_state(app: &AppHandle) {
	use tauri_plugin_window_state::{AppHandleExt, StateFlags};
	if let Err(e) = app.save_window_state(StateFlags::all() - StateFlags::VISIBLE) {
		log::warn!("failed to save the window state: {e}");
	}
}

/// Set when the exit under way is a restart request (the updater's
/// "Restart to update"): the exit path then starts the app again
/// instead of only terminating.
static RESTART_REQUESTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Remember that the exit that is about to happen is a restart (an
/// ExitRequested carrying [`tauri::RESTART_EXIT_CODE`]).
pub(crate) fn note_restart_requested() {
	RESTART_REQUESTED.store(true, std::sync::atomic::Ordering::SeqCst);
}

/// Guarded writes currently running: counted from before their shutdown
/// check until they return, so the exit path can wait for the ones that
/// are between two statements or in a stage that holds no database lock
/// (the keychain half of a settings save), which `Db::quiesce` cannot
/// see.
static WRITES_IN_FLIGHT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// One running guarded write; dropping it ends the count.
pub(crate) struct WriteInFlight(());

/// Count a guarded write as in flight. Take this BEFORE checking the
/// shutdown flag: a write that then sees the flag clear is already
/// visible to the exit path, which raises the flag first and only then
/// waits for the count to drain.
pub(crate) fn begin_write() -> WriteInFlight {
	WRITES_IN_FLIGHT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
	WriteInFlight(())
}

/// How many guarded writes are running right now.
#[cfg(test)]
pub(crate) fn writes_in_flight() -> usize {
	WRITES_IN_FLIGHT.load(std::sync::atomic::Ordering::SeqCst)
}

impl Drop for WriteInFlight {
	fn drop(&mut self) {
		WRITES_IN_FLIGHT.fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
	}
}

/// Wait until `counter` drains to zero, at most `bound`. True when it
/// drained.
fn wait_for_zero(counter: &std::sync::atomic::AtomicUsize, bound: std::time::Duration) -> bool {
	let deadline = std::time::Instant::now() + bound;
	loop {
		if counter.load(std::sync::atomic::Ordering::SeqCst) == 0 {
			return true;
		}
		if std::time::Instant::now() >= deadline {
			return false;
		}
		std::thread::sleep(std::time::Duration::from_millis(10));
	}
}

/// How long the exit waits for running guarded writes and for the
/// database to go quiet.
const SHUTDOWN_WRITE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Terminate without running C++ static destructors. whisper.cpp and
/// llama.cpp each vendor a ggml copy; their atexit teardown aborts
/// (SIGABRT, the macOS "crashed" dialog). SQLite is WAL-durable, so
/// skipping finalization is safe. The log is flushed first: _exit skips
/// the Rust runtime teardown that would otherwise drain the buffer, and
/// the tail of the log file is usually the interesting part.
///
/// When the exit is a restart request, the app is started again right
/// before terminating: Tauri's own restart runs only after the run
/// callback returns, which this function never lets it do (and it ends
/// in a normal `exit`, the very teardown this avoids).
pub(crate) fn shutdown_and_exit(app: &AppHandle) -> ! {
	// absent only when startup failed before the state existed (the
	// fatal-error dialog is up): nothing to quiesce then
	if let Some(state) = app.try_state::<AppState>() {
		// new writes refuse to start from here on; in-flight ones are
		// waited out below instead of being cut off mid-transaction. (The
		// page's last autosave is asked for BEFORE this point, by
		// quit_after_page_flush: once the flag is set that save would be
		// refused.)
		state
			.shutting_down
			.store(true, std::sync::atomic::Ordering::SeqCst);
		// a model load this exit cuts off is not a crash of that model
		state.load_guard.expect_exit();
		// whole guarded writes first (they may be between statements, or
		// in a stage outside the database lock), then the connection
		// itself, leaving a fully checkpointed file
		if !wait_for_zero(&WRITES_IN_FLIGHT, SHUTDOWN_WRITE_WAIT) {
			log::warn!("exiting while a write is still running");
		}
		state.db.quiesce(SHUTDOWN_WRITE_WAIT);
	}
	if RESTART_REQUESTED.load(std::sync::atomic::Ordering::SeqCst) {
		// what Tauri does between the run callback and its own restart
		// (drops the tray icon, among others)
		app.cleanup_before_exit();
		relaunch(&app.env());
	}
	log::logger().flush();
	// _exit stays: the vendored ggml static destructors abort if the
	// process unwinds normally
	unsafe { libc::_exit(0) }
}

/// Start the app again, as `tauri::process::restart` does, but without
/// its trailing `exit` (the caller ends the process with `_exit`).
fn relaunch(env: &tauri::Env) {
	use std::process::Command;
	let path = match tauri::process::current_binary(env) {
		Ok(path) => path,
		Err(e) => {
			log::error!("failed to restart the app: cannot resolve its binary: {e}");
			return;
		}
	};
	// A bundled macOS app relaunches through LaunchServices: after an
	// update the executable inside the bundle may have a new name, and
	// launchd must own the new process (see tauri's restart_macos_app).
	#[cfg(target_os = "macos")]
	if let Some(bundle) = macos_bundle_root(&path) {
		match Command::new("/usr/bin/open")
			.arg("-n")
			.arg("-g")
			.arg(&bundle)
			.arg("--args")
			.args(env.args_os.iter().skip(1))
			.stdin(std::process::Stdio::null())
			.output()
		{
			Ok(output) if output.status.success() => return,
			Ok(output) => log::error!(
				"failed to restart the app with LaunchServices ({}): {}",
				output.status,
				String::from_utf8_lossy(&output.stderr).trim()
			),
			Err(e) => log::error!("failed to restart the app with LaunchServices: {e}"),
		}
	}
	if let Err(e) = Command::new(path).args(env.args_os.iter().skip(1)).spawn() {
		log::error!("failed to restart the app: {e}");
	}
}

/// The `.app` bundle an executable lives in
/// (`<bundle>/Contents/MacOS/<binary>`), None for an unbundled binary.
#[cfg(any(target_os = "macos", test))]
fn macos_bundle_root(binary: &std::path::Path) -> Option<std::path::PathBuf> {
	let macos_dir = binary.parent()?;
	let contents_dir = macos_dir.parent()?;
	(macos_dir.file_name()? == "MacOS" && contents_dir.file_name()? == "Contents")
		.then(|| contents_dir.parent().map(std::path::Path::to_path_buf))
		.flatten()
}

/// Called by the page right before it hands control to the updater's
/// installer. On Windows the updater plugin ends the process itself
/// (`std::process::exit`) as soon as the installer starts: no
/// RunEvent::Exit, so none of the shutdown path runs. This does the
/// part of it that is safe while the app keeps running should the
/// install fail: the window geometry is saved, running writes are
/// waited out, the database is checkpointed and the log is flushed.
/// The shutdown flag stays clear on purpose - a failed install must
/// leave a working app.
#[tauri::command]
pub(crate) async fn prepare_for_update(app: AppHandle) -> Result<(), String> {
	tauri::async_runtime::spawn_blocking(move || {
		// On the main thread, as in quit_after_page_flush: the plugin
		// holds its state lock while it asks the main thread for the
		// window's geometry, and its move/resize handlers take that lock
		// on the main thread - from here, a window being dragged right
		// now would deadlock the app.
		let saved = run_and_wait(
			|job| app.run_on_main_thread(job),
			{
				let app = app.clone();
				move || save_window_state(&app)
			},
			SHUTDOWN_WRITE_WAIT,
		);
		if !saved {
			log::warn!("installing the update without a saved window state");
		}
		wait_for_zero(&WRITES_IN_FLIGHT, SHUTDOWN_WRITE_WAIT);
		if let Some(state) = app.try_state::<AppState>() {
			// The installer ends the process, possibly in the middle of a
			// model load. (Should the install fail, loads of this run
			// just go unrecorded.)
			state.load_guard.expect_exit();
			state.db.quiesce(SHUTDOWN_WRITE_WAIT);
		}
		log::info!("prepared for the update install");
		log::logger().flush();
	})
	.await
	.map_err(|e| format!("update preparation task failed: {e}"))
}

/// Hand `job` to `dispatch` (which runs it on some other thread) and
/// wait for it to finish, at most `bound`. True when it did.
fn run_and_wait<E>(
	dispatch: impl FnOnce(Box<dyn FnOnce() + Send>) -> Result<(), E>,
	job: impl FnOnce() + Send + 'static,
	bound: std::time::Duration,
) -> bool {
	let (done, finished) = std::sync::mpsc::channel();
	let dispatched = dispatch(Box::new(move || {
		job();
		// the waiter may have given up already
		done.send(()).ok();
	}));
	dispatched.is_ok() && finished.recv_timeout(bound).is_ok()
}

pub(crate) fn show_main_window(app: &AppHandle) {
	if let Some(window) = app.get_webview_window("main") {
		window.show().ok();
		window.unminimize().ok();
		window.set_focus().ok();
	}
}

/// Where quick capture lands: a brand-new idea session.
pub(crate) const QUICK_CAPTURE_SHORTCUT: &str = "CmdOrCtrl+Shift+Space";

/// What keeps quick capture from opening a new chat.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "lowercase")]
#[ts(export, export_to = "../../src/tauri/generated/")]
pub enum QuickCaptureBlocker {
	/// the microphone is recording (or a microphone test runs)
	Recording,
	/// an AI response or a summary is being written
	Generating,
}

/// The `quick-capture-blocked` event.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[ts(export, export_to = "../../src/tauri/generated/")]
pub struct QuickCaptureBlocked {
	pub reason: QuickCaptureBlocker,
}

/// What a new chat would destroy right now, if anything. The recording
/// is named first: it is the one the user has to stop by hand.
fn quick_capture_blocker(capturing: bool, generating: bool) -> Option<QuickCaptureBlocker> {
	if capturing {
		Some(QuickCaptureBlocker::Recording)
	} else if generating {
		Some(QuickCaptureBlocker::Generating)
	} else {
		None
	}
}

/// Open the window on a fresh idea page. Wired to the tray's "New Idea"
/// item and the global quick capture shortcut.
pub(crate) fn open_new_idea(app: &AppHandle) {
	show_main_window(app);
	// An in-progress recording or generation must not be destroyed by
	// the page load (a dead IPC channel cancels the generation): bring
	// the window up and let the page explain instead of navigating.
	let generating = app
		.state::<AppState>()
		.pending_generations
		.load(std::sync::atomic::Ordering::SeqCst)
		> 0;
	if let Some(reason) = quick_capture_blocker(crate::voice::is_capturing(), generating) {
		if let Err(e) = app.emit("quick-capture-blocked", QuickCaptureBlocked { reason }) {
			log::warn!("failed to announce the blocked quick capture: {e}");
		}
		return;
	}
	let Some(window) = app.get_webview_window("main") else {
		return;
	};
	// Already on a fresh chat? The navigation would only remount the
	// page (dropping, say, an unsent typed draft) for nothing.
	let on_fresh_chat = window.url().is_ok_and(|url| is_fresh_chat(&url));
	if on_fresh_chat {
		return;
	}
	// A full navigation, like every other page change in the app (Astro
	// pages are separate documents); an in-progress draft is flushed to
	// the database by the page's own pagehide hook.
	if let Err(e) = window.eval("window.location.href = '/chat';") {
		log::warn!("failed to open the new idea page: {e}");
	}
}

/// Is this page a brand-new idea session? Only the bare chat page is:
/// every query parameter selects some other session (`id` an existing
/// idea, `parentId` feedback on one, `mode` a continuation,
/// `dailyIntent`, `topic`), and quick capture must not drop a new
/// thought into one of those.
fn is_fresh_chat(url: &tauri::Url) -> bool {
	url.path().trim_end_matches('/') == "/chat" && url.query().is_none_or(str::is_empty)
}

/// The quick capture shortcut is on unless the setting says otherwise;
/// the setting exists so a conflicting global hotkey can be released for
/// another app (and retried later).
pub(crate) fn quick_capture_enabled(db: &crate::db::Db) -> bool {
	db.get_setting(crate::keys::setting::QUICK_CAPTURE_ENABLED)
		.map(|v| v == "true")
		.unwrap_or(true)
}

/// Register the global quick capture shortcut. Failure is not fatal: the
/// combination may be owned by another app, and the tray's "New Idea"
/// item keeps working, so only a warning is logged. A Linux session that
/// cannot deliver global shortcuts (Wayland) is checked for first: the
/// registration reports success there, and nothing would explain why the
/// shortcut is dead.
pub(crate) fn register_quick_capture_shortcut(app: &AppHandle) {
	use tauri_plugin_global_shortcut::GlobalShortcutExt;
	if let Some(reason) = crate::commands::settings::quick_capture_unsupported() {
		log::warn!("not registering the quick capture shortcut {QUICK_CAPTURE_SHORTCUT}: {reason}");
		return;
	}
	if let Err(e) = app.global_shortcut().register(QUICK_CAPTURE_SHORTCUT) {
		log::warn!("could not register the quick capture shortcut {QUICK_CAPTURE_SHORTCUT}: {e}");
	}
}

/// What happens to a navigation of the app's webview.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Navigation {
	/// one of the app's own pages
	Allow,
	/// a web or mail link: hand it to the system, the webview stays put
	OpenExternally,
	/// anything else (file:, javascript:, data:, ...)
	Block,
}

/// Decide a navigation. The webview has no address bar or back button,
/// so it only ever shows the app itself: the bundled pages
/// (`tauri://localhost`, or `http(s)://tauri.localhost` on Windows) and,
/// in dev, the dev server. Links in rendered Markdown - LLM output,
/// notes, imported share files - point anywhere.
fn classify_navigation(url: &tauri::Url, dev_url: Option<&tauri::Url>) -> Navigation {
	let app_page = match url.scheme() {
		"tauri" => url.host_str() == Some("localhost"),
		"http" | "https" => {
			url.host_str() == Some("tauri.localhost")
				|| dev_url.is_some_and(|dev| dev.origin() == url.origin())
		}
		"about" => url.as_str() == "about:blank",
		_ => false,
	};
	if app_page {
		Navigation::Allow
	} else if matches!(url.scheme(), "http" | "https" | "mailto") {
		Navigation::OpenExternally
	} else {
		Navigation::Block
	}
}

/// Keeps the webview on the app's own pages: external links open in the
/// system browser (or mail client) instead of replacing the app.
pub(crate) fn navigation_guard() -> tauri::plugin::TauriPlugin<Wry> {
	tauri::plugin::Builder::new("navigation-guard")
		.on_navigation(|webview, url| {
			let dev_url = if tauri::is_dev() {
				webview.config().build.dev_url.as_ref()
			} else {
				None
			};
			match classify_navigation(url, dev_url) {
				Navigation::Allow => true,
				Navigation::OpenExternally => {
					use tauri_plugin_opener::OpenerExt;
					if let Err(e) = webview.opener().open_url(url.as_str(), None::<&str>) {
						log::warn!("failed to open {url} externally: {e}");
					}
					false
				}
				Navigation::Block => {
					log::warn!("blocked a navigation to {url}");
					false
				}
			}
		})
		.build()
}

/// The id of the application menu's Quit item (macOS).
pub(crate) const APP_MENU_QUIT_ID: &str = "app_quit";

/// The macOS application menu: Tauri's default, with its Quit item
/// replaced. The predefined one calls `NSApp terminate:`, which goes
/// straight to applicationWillTerminate and cannot wait for the page;
/// the replacement (same title, same Cmd+Q) runs
/// [`quit_after_page_flush`] like the tray's Quit does.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
pub(crate) fn app_menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
	let menu = Menu::default(app)?;
	// the application submenu comes first and ends with Quit
	let items = menu.items()?;
	let Some(app_menu) = items.first().and_then(|item| item.as_submenu()) else {
		return Ok(menu);
	};
	let app_items = app_menu.items()?;
	let Some(default_quit) = app_items
		.last()
		.and_then(|item| item.as_predefined_menuitem())
	else {
		return Ok(menu);
	};
	app_menu.remove(default_quit)?;
	let quit = MenuItem::with_id(
		app,
		APP_MENU_QUIT_ID,
		"Quit Brainstory",
		true,
		Some("CmdOrCtrl+Q"),
	)?;
	app_menu.append(&quit)?;
	Ok(menu)
}

/// Whether the desktop shows tray icons at all. Only Linux can lack a
/// host for them (stock GNOME without an AppIndicator extension):
/// creating the icon succeeds anyway, so the app would hide to a tray
/// that is not there.
const TRAY_HOST_UNKNOWN: u8 = 0;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
const TRAY_HOST_PRESENT: u8 = 1;
const TRAY_HOST_ABSENT: u8 = 2;
static TRAY_HOST: std::sync::atomic::AtomicU8 = std::sync::atomic::AtomicU8::new(TRAY_HOST_UNKNOWN);

/// True when the desktop is known to have nowhere to show the tray
/// icon: closing the window must then quit instead of hiding, or the
/// app is left running with no way to reach or quit it. Unknown (no
/// answer from the session bus) counts as present.
pub(crate) fn tray_host_missing() -> bool {
	TRAY_HOST.load(std::sync::atomic::Ordering::Relaxed) == TRAY_HOST_ABSENT
}

/// [`tray_host_missing`], asked at the moment the window closes. A
/// "missing" answer is checked again first (it decides between hiding
/// and quitting, and a panel may have started since); otherwise the
/// remembered answer stands and the caller refreshes it in the
/// background.
pub(crate) fn tray_host_missing_now() -> bool {
	if tray_host_missing() {
		refresh_tray_host();
	}
	tray_host_missing()
}

/// Find out whether anything can show the tray icon (a StatusNotifier
/// host on the session bus, or a classic X11 tray) and remember the
/// answer for [`tray_host_missing`]. Spawns a short-lived helper process: call it off the main thread. A no-op outside Linux.
pub(crate) fn refresh_tray_host() {
	#[cfg(target_os = "linux")]
	{
		let hosted = tray_can_show(query_tray_host(), xembed_tray_present);
		let answer = match hosted {
			Some(true) => TRAY_HOST_PRESENT,
			Some(false) => TRAY_HOST_ABSENT,
			None => TRAY_HOST_UNKNOWN,
		};
		let previous = TRAY_HOST.swap(answer, std::sync::atomic::Ordering::Relaxed);
		if previous != answer && answer == TRAY_HOST_ABSENT {
			log::warn!(
				"no tray host on this desktop: closing the window will quit instead of hiding"
			);
		}
	}
}

/// What the session bus says about StatusNotifier tray icons.
#[cfg(any(target_os = "linux", test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrayHostReply {
	/// a panel shows them
	Host,
	/// the watcher service runs, but no panel is attached to it
	NoHost,
	/// there is no watcher service at all
	NoWatcher,
}

/// Can the tray icon be shown? Without a watcher service the
/// appindicator library falls back to a classic GtkStatusIcon, which
/// i3bar, tint2, trayer, polybar and older panels do show: the icon is
/// only gone when there is no such tray either. With a watcher the
/// library registers there and never falls back. None = unknown.
#[cfg(any(target_os = "linux", test))]
fn tray_can_show(
	reply: Option<TrayHostReply>,
	xembed_tray: impl FnOnce() -> Option<bool>,
) -> Option<bool> {
	match reply? {
		TrayHostReply::Host => Some(true),
		TrayHostReply::NoHost => Some(false),
		TrayHostReply::NoWatcher => xembed_tray(),
	}
}

/// Whether a classic (XEmbed) system tray runs on this X11 display.
/// Always false when the app's own windows are on Wayland, where a
/// GtkStatusIcon cannot appear. None when the display does not answer.
#[cfg(target_os = "linux")]
fn xembed_tray_present() -> Option<bool> {
	let var = |name| std::env::var(name).ok();
	if gdk_uses_wayland(
		var("GDK_BACKEND").as_deref(),
		var("WAYLAND_DISPLAY").as_deref(),
	) {
		return Some(false);
	}
	let (connection, screen) = x11rb::connect(None).ok()?;
	// the tray manager of screen N owns this selection (the freedesktop
	// System Tray Protocol); GTK looks on the default screen
	x11_selection_owned(&connection, &format!("_NET_SYSTEM_TRAY_S{screen}"))
}

/// True when some client owns the X11 selection `name`.
#[cfg(target_os = "linux")]
fn x11_selection_owned(
	connection: &impl x11rb::connection::Connection,
	name: &str,
) -> Option<bool> {
	use x11rb::protocol::xproto::ConnectionExt;
	let atom = connection
		.intern_atom(false, name.as_bytes())
		.ok()?
		.reply()
		.ok()?
		.atom;
	let owner = connection
		.get_selection_owner(atom)
		.ok()?
		.reply()
		.ok()?
		.owner;
	Some(owner != x11rb::NONE)
}

/// The display GDK picks: Wayland whenever there is one, unless
/// GDK_BACKEND (an ordered list) asks for something else first.
#[cfg(any(target_os = "linux", test))]
fn gdk_uses_wayland(gdk_backend: Option<&str>, wayland_display: Option<&str>) -> bool {
	let preferred = gdk_backend
		.and_then(|list| list.split(',').next())
		.map(str::trim)
		.filter(|name| !name.is_empty() && *name != "*");
	match preferred {
		Some(name) => name == "wayland",
		None => wayland_display.is_some_and(|display| !display.is_empty()),
	}
}

/// The StatusNotifierWatcher's `IsStatusNotifierHostRegistered`
/// property, read with whichever D-Bus command line tool exists (gdbus
/// ships with GLib, busctl with systemd). None when neither can be run.
#[cfg(target_os = "linux")]
fn query_tray_host() -> Option<TrayHostReply> {
	use std::process::{Command, Stdio};
	const WATCHER: &str = "org.kde.StatusNotifierWatcher";
	const PATH: &str = "/StatusNotifierWatcher";
	const PROPERTY: &str = "IsStatusNotifierHostRegistered";
	let attempts: [(&str, &[&str]); 2] = [
		(
			"gdbus",
			&[
				"call",
				"--session",
				"--timeout",
				"2",
				"--dest",
				WATCHER,
				"--object-path",
				PATH,
				"--method",
				"org.freedesktop.DBus.Properties.Get",
				WATCHER,
				PROPERTY,
			],
		),
		(
			"busctl",
			&[
				"--user",
				"--timeout=2",
				"get-property",
				WATCHER,
				PATH,
				WATCHER,
				PROPERTY,
			],
		),
	];
	for (tool, args) in attempts {
		let Ok(output) = Command::new(tool).args(args).stdin(Stdio::null()).output() else {
			// tool not installed: try the next one
			continue;
		};
		let answer = parse_tray_host_reply(
			output.status.success(),
			&String::from_utf8_lossy(&output.stdout),
			&String::from_utf8_lossy(&output.stderr),
		);
		if answer.is_some() {
			return answer;
		}
	}
	None
}

/// Read a gdbus/busctl reply to the host-registered query. A reply of
/// true/false says whether a panel is attached; an error can say that
/// the watcher itself does not exist. Any other failure (no session bus,
/// a timeout) is no answer.
#[cfg(any(target_os = "linux", test))]
fn parse_tray_host_reply(success: bool, stdout: &str, stderr: &str) -> Option<TrayHostReply> {
	if success {
		// gdbus: "(<true>,)"; busctl: "b true"
		return if stdout.contains("true") {
			Some(TrayHostReply::Host)
		} else if stdout.contains("false") {
			Some(TrayHostReply::NoHost)
		} else {
			None
		};
	}
	const NO_WATCHER: [&str; 4] = [
		"ServiceUnknown",
		"NameHasNoOwner",
		"was not provided by any .service files",
		"UnknownObject",
	];
	NO_WATCHER
		.iter()
		.any(|marker| stderr.contains(marker))
		.then_some(TrayHostReply::NoWatcher)
}

#[cfg(test)]
mod tests {
	#[cfg(target_os = "linux")]
	use super::x11_selection_owned;
	use super::{
		begin_write, classify_navigation, gdk_uses_wayland, is_fresh_chat, macos_bundle_root,
		parse_tray_host_reply, quick_capture_blocker, run_and_wait, tray_can_show, wait_for_zero,
		Navigation, QuickCaptureBlocked, QuickCaptureBlocker, TrayHostReply,
	};
	use std::path::{Path, PathBuf};
	use std::sync::atomic::{AtomicUsize, Ordering};
	use std::time::Duration;

	fn url(raw: &str) -> tauri::Url {
		tauri::Url::parse(raw).expect("test url")
	}

	#[test]
	fn a_blocked_quick_capture_names_what_is_running() {
		assert_eq!(quick_capture_blocker(false, false), None);
		let payload = |capturing, generating| {
			let reason = quick_capture_blocker(capturing, generating).expect("blocked");
			serde_json::to_value(QuickCaptureBlocked { reason }).expect("json")
		};
		assert_eq!(
			payload(false, true),
			serde_json::json!({ "reason": "generating" })
		);
		for generating in [false, true] {
			assert_eq!(
				payload(true, generating),
				serde_json::json!({ "reason": "recording" })
			);
		}
		assert_eq!(
			quick_capture_blocker(true, true),
			Some(QuickCaptureBlocker::Recording)
		);
	}

	#[test]
	fn only_the_bare_chat_page_counts_as_a_fresh_idea() {
		assert!(is_fresh_chat(&url("tauri://localhost/chat")));
		assert!(is_fresh_chat(&url("tauri://localhost/chat/")));
		assert!(is_fresh_chat(&url("tauri://localhost/chat?")));
		// every other chat session must be navigated away from, or the
		// new thought lands in it
		for other in [
			"tauri://localhost/chat?id=7",
			"tauri://localhost/chat?parentId=7",
			"tauri://localhost/chat?mode=continuation&parentId=7",
			"tauri://localhost/chat?dailyIntent=true",
			"tauri://localhost/chat?topic=3",
			"tauri://localhost/dashboard",
			"tauri://localhost/",
		] {
			assert!(!is_fresh_chat(&url(other)), "{other}");
		}
	}

	#[test]
	fn the_webview_only_navigates_within_the_app() {
		let dev = url("http://localhost:5173");
		for own in [
			"tauri://localhost/chat",
			"tauri://localhost/idea?id=3",
			"http://tauri.localhost/dashboard",
			"https://tauri.localhost/dashboard",
			"about:blank",
		] {
			assert_eq!(
				classify_navigation(&url(own), None),
				Navigation::Allow,
				"{own}"
			);
		}
		// the dev server is an app page only when it is the dev url
		let dev_page = url("http://localhost:5173/chat");
		assert_eq!(
			classify_navigation(&dev_page, Some(&dev)),
			Navigation::Allow
		);
		assert_eq!(
			classify_navigation(&dev_page, None),
			Navigation::OpenExternally
		);
		assert_eq!(
			classify_navigation(&url("http://localhost:9999/"), Some(&dev)),
			Navigation::OpenExternally
		);
		// links from rendered Markdown leave for the system browser
		for external in [
			"https://attacker.example/",
			"http://example.com/a?b=c",
			"mailto:someone@example.com",
			"https://tauri.localhost.attacker.example/",
		] {
			assert_eq!(
				classify_navigation(&url(external), Some(&dev)),
				Navigation::OpenExternally,
				"{external}"
			);
		}
		for refused in [
			"file:///etc/passwd",
			"javascript:alert(1)",
			"data:text/html,<h1>hi</h1>",
			"tauri://evil/chat",
			"about:srcdoc",
		] {
			assert_eq!(
				classify_navigation(&url(refused), Some(&dev)),
				Navigation::Block,
				"{refused}"
			);
		}
	}

	#[test]
	fn the_bundle_root_is_found_only_for_a_bundled_binary() {
		assert_eq!(
			macos_bundle_root(Path::new(
				"/Applications/Brainstory.app/Contents/MacOS/brainstory"
			)),
			Some(PathBuf::from("/Applications/Brainstory.app"))
		);
		for unbundled in [
			"/src/app/src-tauri/target/debug/brainstory",
			"/opt/MacOS/brainstory",
			"/Contents/Other/brainstory",
			"brainstory",
		] {
			assert_eq!(macos_bundle_root(Path::new(unbundled)), None, "{unbundled}");
		}
	}

	#[test]
	fn the_exit_waits_for_a_running_write_but_not_forever() {
		let counter = AtomicUsize::new(0);
		assert!(wait_for_zero(&counter, Duration::ZERO));
		counter.store(1, Ordering::SeqCst);
		assert!(!wait_for_zero(&counter, Duration::from_millis(30)));
		std::thread::scope(|scope| {
			scope.spawn(|| {
				std::thread::sleep(Duration::from_millis(40));
				counter.store(0, Ordering::SeqCst);
			});
			assert!(wait_for_zero(&counter, Duration::from_secs(5)));
		});
	}

	#[test]
	fn a_guarded_write_is_counted_until_it_returns() {
		let guard = begin_write();
		assert!(super::WRITES_IN_FLIGHT.load(Ordering::SeqCst) > 0);
		drop(guard);
	}

	#[test]
	fn the_tray_host_reply_is_read_from_either_tool() {
		assert_eq!(
			parse_tray_host_reply(true, "(<true>,)\n", ""),
			Some(TrayHostReply::Host)
		);
		assert_eq!(
			parse_tray_host_reply(true, "(<false>,)\n", ""),
			Some(TrayHostReply::NoHost)
		);
		assert_eq!(
			parse_tray_host_reply(true, "b true\n", ""),
			Some(TrayHostReply::Host)
		);
		assert_eq!(
			parse_tray_host_reply(true, "b false\n", ""),
			Some(TrayHostReply::NoHost)
		);
		// no watcher on the bus at all
		assert_eq!(
			parse_tray_host_reply(
				false,
				"",
				"Error: GDBus.Error:org.freedesktop.DBus.Error.ServiceUnknown: The name \
				 org.kde.StatusNotifierWatcher was not provided by any .service files"
			),
			Some(TrayHostReply::NoWatcher)
		);
		assert_eq!(
			parse_tray_host_reply(
				false,
				"",
				"Failed to get property: The name org.kde.StatusNotifierWatcher was not provided by any .service files"
			),
			Some(TrayHostReply::NoWatcher)
		);
		// no session bus, a timeout: not an answer, keep hiding to tray
		assert_eq!(
			parse_tray_host_reply(false, "", "Cannot autolaunch D-Bus without X11 $DISPLAY"),
			None
		);
		assert_eq!(parse_tray_host_reply(true, "", ""), None);
	}

	#[test]
	fn a_classic_tray_shows_the_icon_when_there_is_no_watcher() {
		let not_asked = || -> Option<bool> { panic!("the watcher's answer stands") };
		assert_eq!(
			tray_can_show(Some(TrayHostReply::Host), not_asked),
			Some(true)
		);
		// with a watcher the icon registers there and never falls back
		assert_eq!(
			tray_can_show(Some(TrayHostReply::NoHost), not_asked),
			Some(false)
		);
		assert_eq!(tray_can_show(None, not_asked), None);
		// i3bar, tint2, older panels: hosted without any watcher
		for xembed in [Some(true), Some(false), None] {
			assert_eq!(
				tray_can_show(Some(TrayHostReply::NoWatcher), || xembed),
				xembed
			);
		}
	}

	#[test]
	fn gdk_prefers_wayland_unless_told_otherwise() {
		assert!(gdk_uses_wayland(None, Some("wayland-0")));
		assert!(gdk_uses_wayland(Some("*"), Some("wayland-0")));
		assert!(gdk_uses_wayland(Some("wayland,x11"), Some("wayland-0")));
		assert!(!gdk_uses_wayland(Some("x11"), Some("wayland-0")));
		assert!(!gdk_uses_wayland(None, None));
		assert!(!gdk_uses_wayland(None, Some("")));
	}

	/// Needs an X display (`xvfb-run cargo test`); without one there is
	/// nothing to ask and the test passes vacuously. It uses a selection
	/// name of its own, so a real desktop's tray is left alone.
	#[cfg(target_os = "linux")]
	#[test]
	fn an_x11_selection_reports_whether_it_has_an_owner() {
		use x11rb::connection::Connection;
		use x11rb::protocol::xproto::{ConnectionExt, CreateWindowAux, WindowClass};
		use x11rb::wrapper::ConnectionExt as _;
		let Ok((connection, screen)) = x11rb::connect(None) else {
			return;
		};
		let name = format!("_BRAINSTORY_TEST_TRAY_{}", std::process::id());
		assert_eq!(x11_selection_owned(&connection, &name), Some(false));

		let window = connection.generate_id().expect("window id");
		connection
			.create_window(
				x11rb::COPY_DEPTH_FROM_PARENT,
				window,
				connection.setup().roots[screen].root,
				0,
				0,
				1,
				1,
				0,
				WindowClass::INPUT_ONLY,
				x11rb::COPY_FROM_PARENT,
				&CreateWindowAux::new(),
			)
			.expect("window");
		let atom = connection
			.intern_atom(false, name.as_bytes())
			.expect("request")
			.reply()
			.expect("atom")
			.atom;
		connection
			.set_selection_owner(window, atom, x11rb::CURRENT_TIME)
			.expect("take the selection");
		connection.sync().expect("sync");
		assert_eq!(x11_selection_owned(&connection, &name), Some(true));
	}

	#[test]
	fn a_job_for_another_thread_is_waited_for_but_not_forever() {
		use std::sync::mpsc;
		// the "main thread" takes the job and runs it
		let (queue, jobs) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
		let main = std::thread::spawn(move || {
			let id = std::thread::current().id();
			jobs.recv().expect("job")();
			id
		});
		let (ran_on, seen) = mpsc::channel();
		assert!(run_and_wait(
			|job| queue.send(job),
			move || ran_on
				.send(std::thread::current().id())
				.expect("test alive"),
			Duration::from_secs(5),
		));
		// it finished before run_and_wait returned, on that thread
		assert_eq!(seen.try_recv().expect("ran"), main.join().expect("main"));

		// a main thread that never gets to it, and one that is gone
		let (queue, _never_read) = mpsc::channel::<Box<dyn FnOnce() + Send>>();
		assert!(!run_and_wait(
			|job| queue.send(job),
			|| (),
			Duration::from_millis(20)
		));
		assert!(!run_and_wait(
			|_job| Err("the event loop is gone"),
			|| (),
			Duration::from_secs(5)
		));
	}
}
