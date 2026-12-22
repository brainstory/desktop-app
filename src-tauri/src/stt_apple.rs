//! On-device transcription through Apple's Speech framework (SpeechAnalyzer,
//! macOS 26+). Sits next to the whisper engine; chosen per the `ai_stt_engine`
//! setting with automatic fallback to whisper in `auto` mode.

use std::path::{Path, PathBuf};

/// The analyzer takes a file URL, so the recording is parked in the
/// temp dir for the length of one analysis as
/// `brainstory-stt-p<pid>-<uuid>.wav`.
const TEMP_AUDIO_PREFIX: &str = "brainstory-stt-";
const TEMP_AUDIO_SUFFIX: &str = ".wav";

/// A recording parked on disk for the analyzer; the file is removed
/// when this is dropped - on the normal return, on an error return and
/// when the analysis panics alike.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
struct TempAudio {
	path: PathBuf,
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
impl TempAudio {
	/// Write `wav` to a new file in `dir`, readable by this user only.
	fn write(dir: &Path, wav: &[u8]) -> Result<Self, String> {
		use std::io::Write;
		let path = dir.join(format!(
			"{TEMP_AUDIO_PREFIX}p{}-{}{TEMP_AUDIO_SUFFIX}",
			std::process::id(),
			uuid::Uuid::new_v4()
		));
		let mut options = std::fs::OpenOptions::new();
		options.write(true).create_new(true);
		#[cfg(unix)]
		std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
		let mut file = options
			.open(&path)
			.map_err(|e| format!("failed to write temp audio: {e}"))?;
		// from here on the guard owns the file: a failed write removes it
		let audio = Self { path };
		file.write_all(wav)
			.and_then(|()| file.flush())
			.map_err(|e| format!("failed to write temp audio: {e}"))?;
		Ok(audio)
	}
}

impl Drop for TempAudio {
	fn drop(&mut self) {
		let _ = std::fs::remove_file(&self.path);
	}
}

/// Delete recordings an earlier run left in the temp dir. The drop
/// guard cannot cover every exit: quitting ends the process with
/// `_exit` while an analysis may still be running, and a crash skips
/// destructors too - the complete recording would then sit on disk
/// until the OS clears its temp directory. Called at startup, whatever
/// engine is selected.
///
/// Nightly and dev builds are separate apps that share the temp
/// directory and may be analysing right now, so a recording whose
/// process is still running is left alone (see `is_stale`).
pub fn remove_stale_temp_audio() {
	let removed = remove_stale_temp_audio_in(&std::env::temp_dir(), process_is_running);
	if removed > 0 {
		log::info!("removed {removed} leftover speech recording(s) from the temp directory");
	}
}

/// No analysis takes this long: a file this old is a leftover even when
/// its pid is running (the number was reused) or is not in the name.
const TEMP_AUDIO_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// Is a process with this pid running, under whatever user?
#[cfg(unix)]
fn process_is_running(pid: u32) -> bool {
	// 0 and negative numbers address process groups, not a process
	let Some(pid) = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0) else {
		return false;
	};
	// SAFETY: signal 0 only checks that the process exists; nothing is
	// delivered and no memory is involved.
	let found = unsafe { libc::kill(pid, 0) } == 0;
	// it exists but belongs to someone else
	found || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// No recordings are parked here on this platform; assume the process
/// runs, which leaves only the age to go by.
#[cfg(not(unix))]
fn process_is_running(_pid: u32) -> bool {
	true
}

/// Was the recording `name` left behind by a process that is gone? Names
/// without a pid come from builds before it was added: unknown owner.
fn is_stale(
	name: &str,
	age: Option<std::time::Duration>,
	is_running: impl Fn(u32) -> bool,
) -> bool {
	let pid = name
		.strip_prefix(TEMP_AUDIO_PREFIX)
		.and_then(|rest| rest.strip_prefix('p'))
		.and_then(|rest| rest.split_once('-'))
		.and_then(|(pid, _)| pid.parse::<u32>().ok());
	pid.is_some_and(|pid| !is_running(pid)) || age.is_some_and(|age| age > TEMP_AUDIO_MAX_AGE)
}

fn remove_stale_temp_audio_in(dir: &Path, is_running: impl Fn(u32) -> bool) -> usize {
	let Ok(entries) = std::fs::read_dir(dir) else {
		return 0;
	};
	let mut removed = 0;
	for entry in entries.flatten() {
		let name = entry.file_name();
		let Some(name) = name.to_str() else {
			continue;
		};
		let ours = name.starts_with(TEMP_AUDIO_PREFIX) && name.ends_with(TEMP_AUDIO_SUFFIX);
		if !ours {
			continue;
		}
		// only plain files: never follow a link someone planted under
		// the name
		if !entry.file_type().is_ok_and(|kind| kind.is_file()) {
			continue;
		}
		let age = entry
			.metadata()
			.and_then(|meta| meta.modified())
			.ok()
			.and_then(|modified| modified.elapsed().ok());
		if !is_stale(name, age, &is_running) {
			continue;
		}
		if std::fs::remove_file(entry.path()).is_ok() {
			removed += 1;
		}
	}
	removed
}

#[cfg(test)]
mod temp_audio_tests {
	#[cfg(unix)]
	use super::process_is_running;
	use super::{remove_stale_temp_audio_in, TempAudio, TEMP_AUDIO_MAX_AGE};

	#[test]
	fn the_recording_is_removed_when_the_analysis_returns_fails_or_panics() {
		let dir = tempfile::tempdir().expect("tempdir");
		let audio = TempAudio::write(dir.path(), b"RIFF....").expect("write");
		let path = audio.path.clone();
		assert_eq!(std::fs::read(&path).expect("read"), b"RIFF....");
		#[cfg(unix)]
		{
			use std::os::unix::fs::PermissionsExt;
			let mode = std::fs::metadata(&path).expect("stat").permissions().mode();
			assert_eq!(mode & 0o077, 0, "readable by others: {mode:o}");
		}
		drop(audio);
		assert!(!path.exists(), "left behind after a normal return");

		let audio = TempAudio::write(dir.path(), b"RIFF....").expect("write");
		let path = audio.path.clone();
		let analysis = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
			let _parked = audio;
			panic!("the analyzer bridge panicked");
		}));
		assert!(analysis.is_err());
		assert!(!path.exists(), "left behind after a panic");
	}

	#[test]
	fn leftovers_of_earlier_runs_are_removed_and_nothing_else() {
		let dir = tempfile::tempdir().expect("tempdir");
		let running = |pid: u32| pid == 4242 || pid == 77;
		let touch = |name: &str| {
			let path = dir.path().join(name);
			std::fs::write(&path, b"audio").expect("write");
			path
		};
		let touch_old = |name: &str| {
			let path = touch(name);
			let old = std::time::SystemTime::now()
				- TEMP_AUDIO_MAX_AGE
				- std::time::Duration::from_secs(60);
			std::fs::File::options()
				.write(true)
				.open(&path)
				.and_then(|file| file.set_modified(old))
				.expect("set mtime");
			path
		};
		// a run that was killed mid-analysis, one from a build that did
		// not put the pid in the name, and one whose pid was reused
		let killed = touch("brainstory-stt-p17-0b0e5a52-3c1f-4d53-9a63-2f1f0e1f7c11.wav");
		let legacy = touch_old("brainstory-stt-0b0e5a52-3c1f-4d53-9a63-2f1f0e1f7c11.wav");
		let reused = touch_old("brainstory-stt-p77-1b0e5a52-3c1f-4d53-9a63-2f1f0e1f7c11.wav");
		// analyses in progress: this process's own, one of another build
		// running beside it, and one of an older such build
		let in_use = touch("brainstory-stt-p4242-0b0e5a52-3c1f-4d53-9a63-2f1f0e1f7c11.wav");
		let beside = touch("brainstory-stt-p77-0b0e5a52-3c1f-4d53-9a63-2f1f0e1f7c11.wav");
		let legacy_beside = touch("brainstory-stt-2b0e5a52-3c1f-4d53-9a63-2f1f0e1f7c11.wav");
		// a pid that merely starts with a running one is another process
		let other = touch("brainstory-stt-p42421-0b0e5a52-3c1f-4d53-9a63-2f1f0e1f7c11.wav");
		// other people's files
		let unrelated = touch("brainstory-notes.wav");
		let other_kind = touch("brainstory-stt-p17-notes.txt");
		let folder = dir.path().join("brainstory-stt-p17-folder.wav");
		std::fs::create_dir(&folder).expect("mkdir");

		assert_eq!(remove_stale_temp_audio_in(dir.path(), running), 4);
		assert!(!killed.exists() && !legacy.exists() && !other.exists() && !reused.exists());
		assert!(
			beside.exists() && legacy_beside.exists(),
			"took another running build's recording"
		);
		assert!(in_use.exists() && unrelated.exists() && other_kind.exists() && folder.exists());
		// nothing left to do, and a missing directory is not an error
		assert_eq!(remove_stale_temp_audio_in(dir.path(), running), 0);
		assert_eq!(
			remove_stale_temp_audio_in(&dir.path().join("missing"), running),
			0
		);
	}

	#[cfg(unix)]
	#[test]
	fn a_running_process_is_told_from_one_that_ended() {
		assert!(process_is_running(std::process::id()));
		let mut child = std::process::Command::new("true").spawn().expect("spawn");
		let pid = child.id();
		child.wait().expect("wait");
		assert!(!process_is_running(pid));
		// not single processes at all
		assert!(!process_is_running(0));
		assert!(!process_is_running(u32::MAX));
	}
}

#[cfg(target_os = "macos")]
pub use macos::*;

#[cfg(target_os = "macos")]
mod macos {
	use speech::prelude::*;

	pub struct AppleSpeechStatus {
		pub available: bool,
		/// Speech-recognition TCC permission granted to this app.
		pub authorized: bool,
		/// Locales SpeechTranscriber can handle (30+ on macOS 26).
		pub supported_locales: Vec<String>,
		/// Subset of supported locales whose assets are installed.
		pub installed_locales: Vec<String>,
	}

	pub fn status() -> AppleSpeechStatus {
		if !crate::apple::os_at_least_26() {
			return AppleSpeechStatus {
				available: false,
				authorized: false,
				supported_locales: Vec::new(),
				installed_locales: Vec::new(),
			};
		}
		let available = SpeechTranscriber::is_available();
		let authorized = SpeechRecognizer::authorization_status().is_authorized();
		let (supported_locales, installed_locales) = if available {
			match (
				SpeechTranscriber::supported_locales(),
				SpeechTranscriber::installed_locales(),
			) {
				(Ok(s), Ok(i)) => (s, i),
				(Err(e), _) | (_, Err(e)) => {
					log::warn!("failed to enumerate speech locales: {e}");
					(Vec::new(), Vec::new())
				}
			}
		} else {
			(Vec::new(), Vec::new())
		};
		AppleSpeechStatus {
			available,
			authorized,
			supported_locales,
			installed_locales,
		}
	}

	fn map_error(e: SpeechError) -> String {
		match e {
			SpeechError::NotAuthorized(_) => "speech recognition permission was denied - allow it in System Settings > Privacy & Security > Speech Recognition".into(),
			SpeechError::RecognizerUnavailable(_) => "Apple Speech transcription is unavailable on this system (requires macOS 26)".into(),
			other => format!("Apple Speech transcription failed: {other}"),
		}
	}

	/// Transcribe a 16 kHz mono WAV buffer on-device. Blocking (authorization
	/// can wait on the user, analysis runs synchronously); call from
	/// `spawn_blocking`.
	pub fn transcribe(wav: &[u8], locale: &str) -> Result<String, String> {
		if !crate::apple::os_at_least_26() {
			return Err("Apple Speech transcription requires macOS 26 or newer".into());
		}

		let auth = SpeechRecognizer::authorization_status();
		if !auth.is_authorized() {
			// NotDetermined triggers the system prompt once; Denied returns
			// promptly and the error tells the user where to flip it back.
			let after = SpeechRecognizer::request_authorization().map_err(map_error)?;
			if !after.is_authorized() {
				return Err("speech recognition permission was denied - allow it in System Settings > Privacy & Security > Speech Recognition".into());
			}
		}

		let locale = if locale.is_empty() { "en-US" } else { locale };
		let resolved = SpeechTranscriber::supported_locale_equivalent_to(locale)
			.map_err(map_error)?
			.unwrap_or_else(|| locale.to_string());

		// The analyzer takes a file URL; park the WAV in the temp dir. The
		// guard removes it however this returns.
		let audio = super::TempAudio::write(&std::env::temp_dir(), wav)?;
		analyze_file(&audio.path, &resolved)
	}

	fn analyze_file(path: &std::path::Path, locale: &str) -> Result<String, String> {
		let transcriber = SpeechTranscriber::new(locale, SpeechTranscriberPreset::Transcription);
		let analyzer = SpeechAnalyzer::new([SpeechModuleDescriptor::from(&transcriber)]);
		let output = analyzer.analyze_in_path(path).map_err(map_error)?;

		// The Transcription preset emits sentence-level final results; join
		// them into one transcript. If nothing looked final, fall back to all
		// results rather than dropping partial output.
		let mut finals = Vec::new();
		let mut any = Vec::new();
		for module in &output.modules {
			if let SpeechAnalyzerModuleResults::SpeechTranscriber(results) = &module.results {
				for result in results {
					any.push(result.transcript().to_string());
					if result.is_final {
						finals.push(result.transcript().to_string());
					}
				}
			}
		}
		let parts = if finals.is_empty() { any } else { finals };
		Ok(join_transcript(parts))
	}

	/// Sentence results already carry leading/trailing spacing; normalize
	/// instead of blindly joining (which would double spaces).
	fn join_transcript(parts: Vec<String>) -> String {
		let mut out = String::new();
		for part in parts {
			let trimmed = part.trim();
			if trimmed.is_empty() {
				continue;
			}
			if !out.is_empty() {
				out.push(' ');
			}
			out.push_str(trimmed);
		}
		out
	}

	#[cfg(test)]
	mod tests {
		use super::join_transcript;

		#[test]
		fn joins_sentence_parts_without_double_spaces() {
			let parts = vec!["Hello there.".to_string(), " This is a test.".to_string()];
			assert_eq!(join_transcript(parts), "Hello there. This is a test.");
		}

		#[test]
		fn skips_empty_parts() {
			let parts = vec!["".to_string(), "  ".to_string(), "Words".to_string()];
			assert_eq!(join_transcript(parts), "Words");
		}

		#[test]
		fn empty_input_is_empty() {
			assert_eq!(join_transcript(Vec::new()), "");
		}
	}
}

#[cfg(not(target_os = "macos"))]
pub use other::*;

#[cfg(not(target_os = "macos"))]
mod other {
	pub struct AppleSpeechStatus {
		pub available: bool,
		pub authorized: bool,
		pub supported_locales: Vec<String>,
		pub installed_locales: Vec<String>,
	}

	pub fn status() -> AppleSpeechStatus {
		AppleSpeechStatus {
			available: false,
			authorized: false,
			supported_locales: Vec::new(),
			installed_locales: Vec::new(),
		}
	}

	pub fn transcribe(_wav: &[u8], _locale: &str) -> Result<String, String> {
		Err("Apple Speech transcription is only available on macOS 26+".into())
	}
}
