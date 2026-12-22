//! Refuse to start, with an explanation, on a processor the app's native
//! code cannot run on.
//!
//! On x86-64 two of the linked engines are compiled for AVX2-class
//! processors without a runtime fallback: ggml (llama.cpp, whisper.cpp),
//! whose CMake files default to that in a native build, whatever rustc's
//! own baseline, and the prebuilt ONNX Runtime. The latter even uses such
//! instructions in its static constructors, so on an older or low-end CPU
//! the process died with an illegal instruction before `main` - no window,
//! no log, no message. A check in ordinary Rust code comes too late:
//! main.rs registers [`verify_at_startup`] to run before any constructor.
//!
//! That is also why the check covers the whole app rather than only the
//! local models: there is no way past those constructors to a point where
//! an external endpoint could be used instead.

#![cfg(all(
	target_arch = "x86_64",
	any(target_os = "linux", target_os = "windows")
))]

/// The x86-64-v3 set both engines are built for, and whether this
/// processor (and the OS, for the AVX state) supports each. Detection is
/// plain cpuid and atomics, so it works before the runtime is set up.
fn features() -> [(&'static str, bool); 9] {
	[
		("SSE4.2", is_x86_feature_detected!("sse4.2")),
		("AVX", is_x86_feature_detected!("avx")),
		("AVX2", is_x86_feature_detected!("avx2")),
		("BMI1", is_x86_feature_detected!("bmi1")),
		("BMI2", is_x86_feature_detected!("bmi2")),
		("F16C", is_x86_feature_detected!("f16c")),
		("FMA", is_x86_feature_detected!("fma")),
		("LZCNT", is_x86_feature_detected!("lzcnt")),
		("MOVBE", is_x86_feature_detected!("movbe")),
	]
}

/// What to tell the person, or None when every feature is there.
fn unsupported_message(features: &[(&str, bool)]) -> Option<String> {
	let missing: Vec<&str> = features
		.iter()
		.filter(|(_, present)| !present)
		.map(|(name, _)| *name)
		.collect();
	if missing.is_empty() {
		return None;
	}
	Some(format!(
		"Brainstory cannot run on this computer: its processor lacks {}.\n\n\
		 The built-in AI engines need an x86-64 processor with AVX2 \
		 (Intel Core from 2013, AMD from 2015, or newer).",
		missing.join(", ")
	))
}

/// Startup hook for the app binary: returns when the processor is good
/// enough, else explains and ends the process. Runs before static
/// constructors and `main` (see main.rs), so it must stay on the platform
/// C API: no logger, no std I/O, no threads.
///
/// On Linux it takes the environment block it is started with: this early,
/// libc has not set `environ` yet, and a dialog needs DISPLAY and PATH.
pub fn verify_at_startup(#[cfg(target_os = "linux")] envp: *const *const libc::c_char) {
	#[cfg(target_os = "linux")]
	unsafe {
		if platform::environ.is_null() {
			platform::environ = envp;
		}
	}
	if let Some(message) = unsupported_message(&features()) {
		platform::explain_and_exit(message);
	}
}

#[cfg(target_os = "linux")]
mod platform {
	use std::ffi::CString;

	extern "C" {
		pub static mut environ: *const *const libc::c_char;
	}

	/// The reason goes to stderr and, for a start from the desktop where
	/// nobody sees that, into whichever dialog helper is installed.
	pub fn explain_and_exit(message: String) -> ! {
		let text = CString::new(message).unwrap_or_default();
		let dialogs: [&[&std::ffi::CStr]; 2] = [
			&[c"zenity", c"--error", c"--no-markup", c"--text", &text],
			&[c"kdialog", c"--error", &text],
		];
		unsafe {
			libc::write(2, text.as_ptr().cast(), text.as_bytes().len());
			libc::write(2, c"\n".as_ptr().cast(), 1);
			// the first one that works
			let _shown = dialogs.iter().any(|argv| run(argv));
			libc::_exit(1)
		}
	}

	/// Run a helper to its end; false when it could not show anything.
	unsafe fn run(argv: &[&std::ffi::CStr]) -> bool {
		let mut pointers: Vec<*const libc::c_char> = argv.iter().map(|arg| arg.as_ptr()).collect();
		pointers.push(std::ptr::null());
		let child = libc::fork();
		if child == 0 {
			libc::execvp(pointers[0], pointers.as_ptr());
			libc::_exit(127);
		}
		let mut status = 0;
		child > 0 && libc::waitpid(child, &mut status, 0) == child && status == 0
	}
}

#[cfg(target_os = "windows")]
mod platform {
	#[link(name = "user32")]
	extern "system" {
		fn MessageBoxW(
			window: *mut std::ffi::c_void,
			text: *const u16,
			caption: *const u16,
			kind: u32,
		) -> i32;
	}
	#[link(name = "kernel32")]
	extern "system" {
		fn ExitProcess(code: u32) -> !;
	}
	const MB_ICONERROR: u32 = 0x10;

	pub fn explain_and_exit(message: String) -> ! {
		let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
		let (text, caption) = (wide(&message), wide("Brainstory"));
		unsafe {
			MessageBoxW(
				std::ptr::null_mut(),
				text.as_ptr(),
				caption.as_ptr(),
				MB_ICONERROR,
			);
			ExitProcess(1)
		}
	}
}

#[cfg(test)]
mod tests {
	use super::unsupported_message;

	#[test]
	fn a_processor_with_every_feature_is_let_through() {
		assert_eq!(unsupported_message(&[("AVX2", true), ("FMA", true)]), None);
	}

	#[test]
	fn the_message_names_what_is_missing_and_what_is_needed() {
		let message = unsupported_message(&[("AVX", true), ("AVX2", false), ("FMA", false)])
			.expect("two features are missing");
		assert!(message.contains("lacks AVX2, FMA."), "{message}");
		assert!(message.contains("Intel Core from 2013"), "{message}");
	}
}
