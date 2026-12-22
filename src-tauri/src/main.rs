// Prevents an additional console window on Windows in release builds.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

/// Checks the processor before any static constructor runs: the ones in the
/// prebuilt ONNX Runtime already crash on a CPU without AVX2 (see
/// `brainstory_lib::cpu`). `.preinit_array` runs before every constructor
/// of the program and its libraries; it exists in executables only, which
/// is why the registration is here and not in the library.
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
#[used]
#[link_section = ".preinit_array"]
static VERIFY_CPU: extern "C" fn(i32, *const *const u8, *const *const u8) = {
	extern "C" fn verify(_argc: i32, _argv: *const *const u8, envp: *const *const u8) {
		brainstory_lib::cpu::verify_at_startup(envp.cast());
	}
	verify
};

/// The same on Windows: the MSVC runtime calls the C initializers
/// (`.CRT$XI*`, nonzero = failed) before the C++ ones (`.CRT$XC*`).
#[cfg(all(target_os = "windows", target_arch = "x86_64"))]
#[used]
#[link_section = ".CRT$XIU"]
static VERIFY_CPU: extern "C" fn() -> i32 = {
	extern "C" fn verify() -> i32 {
		brainstory_lib::cpu::verify_at_startup();
		0
	}
	verify
};

fn main() {
	brainstory_lib::run()
}
