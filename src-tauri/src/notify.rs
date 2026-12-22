//! System notifications: the one send path for the settings test button
//! and the daily reminder.
//!
//! `tauri-plugin-notification`'s `show()` prepares the payload and then
//! fires the actual delivery on a background task whose result it
//! discards - the call resolves `Ok(())` even when the OS refuses, so a
//! denied or suppressed notification was indistinguishable from a sent
//! one (and its permission APIs are desktop stubs that always say
//! "granted"). These helpers send through the same backend the plugin
//! uses (notify-rust) and return the real result: preparation and
//! transport errors surface to the caller.

use tauri::AppHandle;

/// Which bundle id notifications are attributed to: the app's own in a
/// bundled build; Terminal in dev, because `tauri dev` runs an
/// unbundled binary and the legacy notification API only delivers for a
/// bundled, notification-authorized app - the plugin attributes dev
/// notifications to Terminal for exactly that reason. Pure, so the
/// surprising dev attribution is pinned by a test.
fn attribution_identifier(is_dev: bool, configured: &str) -> &str {
	if is_dev {
		"com.apple.Terminal"
	} else {
		configured
	}
}

/// The Windows toast identity (AppUserModelID) for a notification: the
/// app's own identifier for an installed build, None for a binary run
/// straight out of a cargo target directory. The backend falls back to
/// PowerShell's id when none is set, which is the only identity an
/// unregistered dev binary can deliver under - the same rule
/// `tauri-plugin-notification` applies. Pure, so the rule is pinned by
/// a test on every platform.
#[cfg(any(windows, test))]
fn windows_app_id<'a>(exe_dir: &std::path::Path, configured: &'a str) -> Option<&'a str> {
	let from_cargo_target = exe_dir.ends_with(std::path::Path::new("target").join("debug"))
		|| exe_dir.ends_with(std::path::Path::new("target").join("release"));
	(!from_cargo_target).then_some(configured)
}

/// Show a notification and report the real outcome.
///
/// Blocking: delivery on macOS is awaited (bounded by the backend's
/// ~2 s delivery timeout), so call this from the blocking pool, not the
/// main thread or an async worker.
pub fn show(app: &AppHandle, title: &str, body: &str) -> Result<(), String> {
	// resolved on every platform so the helper stays live outside macOS
	// (the macOS backend is the only one with a dev attribution)
	let identifier = attribution_identifier(tauri::is_dev(), &app.config().identifier);
	#[cfg(target_os = "macos")]
	{
		// Without an application the macOS backend errors with
		// "application not set". It can only be set ONCE per process:
		// every later call returns "already set", so it runs once and
		// its result never decides the send (the plugin's build()
		// discards it for the same reason) - propagating it made every
		// notification after the first fail.
		static APPLICATION_SET: std::sync::Once = std::sync::Once::new();
		APPLICATION_SET.call_once(|| {
			if let Err(e) = notify_rust::set_application(identifier) {
				log::warn!("could not set the notification application ({identifier}): {e}");
			}
		});
	}
	// the same intentionally-unused marker apply_presence uses for its
	// macOS-only dock parameter
	#[cfg(not(target_os = "macos"))]
	let _ = identifier;
	let mut notification = notify_rust::Notification::new();
	notification.summary(title).body(body);
	#[cfg(windows)]
	{
		// without an app id the toast is attributed to Windows
		// PowerShell (and silenced with PowerShell's notifications)
		let exe = tauri::utils::platform::current_exe().map_err(|e| e.to_string())?;
		let exe_dir = exe.parent().unwrap_or(&exe);
		if let Some(app_id) = windows_app_id(exe_dir, &app.config().identifier) {
			notification.app_id(app_id);
		}
	}
	notification.show().map_err(|e| e.to_string()).map(|_| ())
}

#[cfg(test)]
mod tests {
	use super::{attribution_identifier, windows_app_id};

	#[test]
	fn dev_builds_deliver_as_terminal_bundled_builds_as_the_app() {
		// the dev attribution is load-bearing: an unbundled `tauri dev`
		// binary cannot deliver under its own id, so tests and dev
		// sessions only see notifications while Terminal is allowed to
		// notify (System Settings > Notifications)
		assert_eq!(
			attribution_identifier(true, "ai.brainstory.desktop"),
			"com.apple.Terminal"
		);
		assert_eq!(
			attribution_identifier(false, "ai.brainstory.desktop"),
			"ai.brainstory.desktop"
		);
	}

	#[test]
	fn installed_windows_builds_notify_as_the_app_not_powershell() {
		use std::path::Path;
		let id = "ai.brainstory.desktop";
		// an installed build carries its own toast identity
		assert_eq!(
			windows_app_id(Path::new("/Program Files/Brainstory"), id),
			Some(id)
		);
		// a binary run from a cargo target dir has no registered
		// identity: leave it unset so the backend's fallback delivers
		for dir in ["/src/app/src-tauri/target/debug", "/src/app/target/release"] {
			assert_eq!(windows_app_id(Path::new(dir), id), None, "{dir}");
		}
		// only the trailing components count
		assert_eq!(
			windows_app_id(Path::new("/target/debug/Brainstory"), id),
			Some(id)
		);
	}
}
