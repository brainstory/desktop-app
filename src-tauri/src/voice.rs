//! Microphone capture via cpal. The WKWebView getUserMedia path delivers
//! silent audio in some TCC/permission states, so recording happens in the
//! Rust process (which holds the app's macOS microphone permission).

use std::sync::{
	atomic::{AtomicBool, AtomicU64, Ordering},
	mpsc, Arc, Condvar, Mutex, MutexGuard,
};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

/// Idle / stale stop sentinel. The frontend hook matches this exact
/// string to classify a stop as already-released (idempotent, not a
/// user-facing failure); a typed IPC error enum was considered and
/// deferred, so the string is the contract (pinned by tests below).
const NOT_RECORDING: &str = "not recording";
/// Empty-buffer sentinel returned after the stream was already dropped
/// (the device is already released when this surfaces).
const NO_AUDIO_CAPTURED: &str = "no audio captured";
/// A start whose page went away (navigation, window closed) before the
/// microphone was open: nothing is recording and nobody is left to stop
/// it, so the device is released again.
const CAPTURE_ABANDONED: &str = "recording was abandoned before the microphone opened";
/// A microphone test asked for while something else is recording.
const MIC_IN_USE: &str = "a recording is in progress";
/// A microphone test whose capture was taken over or abandoned.
const MIC_TEST_INTERRUPTED: &str = "the microphone test was interrupted";

/// The device produced nothing but digital zeros. macOS hands exactly
/// that to an app without microphone permission (the stream opens and
/// runs), and a hardware-muted microphone looks the same; whisper would
/// only report "no speech", which sends the user looking in the wrong
/// place. Starts with [`NO_AUDIO_CAPTURED`] so the frontend's existing
/// no-audio handling (permanent, not retryable) applies.
#[cfg(target_os = "macos")]
const MIC_ONLY_SILENCE: &str = "no audio captured: the microphone delivered only silence - check that it is not muted and that Brainstory is allowed under System Settings > Privacy & Security > Microphone";
#[cfg(target_os = "windows")]
const MIC_ONLY_SILENCE: &str = "no audio captured: the microphone delivered only silence - check that it is not muted and that desktop apps are allowed under Settings > Privacy & security > Microphone";
#[cfg(not(any(target_os = "macos", target_os = "windows")))]
const MIC_ONLY_SILENCE: &str = "no audio captured: the microphone delivered only silence - check that it is not muted and that the right input device is selected";

/// Shortest all-zero capture reported as [`MIC_ONLY_SILENCE`]: a device
/// may deliver a few zero buffers while it spins up, so a stop within
/// that moment stays an ordinary (empty) recording.
const ONLY_SILENCE_MIN_MS: usize = 500;

/// A channel takes part in the mono fold when its energy so far is
/// within 20 dB of the loudest channel's (1 % of its power).
const ACTIVE_CHANNEL_POWER_RATIO: f64 = 0.01;

/// Folds interleaved device frames to mono inside the audio callback.
///
/// Averaging every channel (the old behaviour, at stop time) attenuates
/// a microphone on one input of an N-input interface by 20*log10(N) dB -
/// 18 dB on an 8-input one, enough to push quiet speech under the
/// silence gate. Only the channels that carry signal are averaged
/// instead: the per-channel energy accumulated since the capture began
/// decides, so the choice settles once someone speaks and unused inputs
/// (silent, or a noise floor far below the voice) drop out. Folding
/// here also keeps the buffer at one sample per frame whatever the
/// channel count.
struct MonoFolder {
	channels: usize,
	/// sum of squares per channel since the capture began
	energy: Vec<f64>,
	/// scratch, sized once: which channels the current callback averages
	active: Vec<bool>,
}

impl MonoFolder {
	fn new(channels: usize) -> Self {
		let channels = channels.max(1);
		Self {
			channels,
			energy: vec![0.0; channels],
			active: vec![true; channels],
		}
	}

	/// Append at most `room` mono frames of `interleaved` to `out`. A
	/// trailing partial frame (cpal delivers whole frames) is dropped.
	/// No allocation: this runs in the audio callback.
	fn fold_into(
		&mut self,
		interleaved: impl Iterator<Item = f32> + Clone,
		room: usize,
		out: &mut Vec<f32>,
	) {
		if self.channels == 1 {
			out.extend(interleaved.take(room));
			return;
		}
		for (i, sample) in interleaved.clone().enumerate() {
			self.energy[i % self.channels] += f64::from(sample) * f64::from(sample);
		}
		let loudest = self.energy.iter().copied().fold(0.0f64, f64::max);
		let floor = loudest * ACTIVE_CHANNEL_POWER_RATIO;
		let mut active_count = 0usize;
		for (active, energy) in self.active.iter_mut().zip(&self.energy) {
			// all-silent so far (loudest == 0): every channel counts
			*active = *energy >= floor;
			active_count += usize::from(*active);
		}
		let scale = 1.0 / active_count.max(1) as f32;
		let mut sum = 0.0f32;
		let mut written = 0usize;
		for (i, sample) in interleaved.enumerate() {
			if written == room {
				break;
			}
			let channel = i % self.channels;
			if self.active[channel] {
				sum += sample;
			}
			if channel + 1 == self.channels {
				out.push(sum * scale);
				sum = 0.0;
				written += 1;
			}
		}
	}
}

struct SinkState {
	/// mono, at the device's sample rate
	samples: Vec<f32>,
	folder: MonoFolder,
}

/// What the audio callbacks share with the capture: the mono buffer and
/// the request to let go of the device.
struct CaptureSink {
	state: Mutex<SinkState>,
	/// frames the buffer may hold ([`MAX_CAPTURE_SECS`] at the device rate)
	max_frames: usize,
	/// set (before the watchdog is signalled) once the device should be
	/// released: the buffer is full, or the stream failed for good
	release: AtomicBool,
}

impl CaptureSink {
	fn new(sample_rate: u32, channels: u16) -> Self {
		Self {
			state: Mutex::new(SinkState {
				samples: Vec::new(),
				folder: MonoFolder::new(channels as usize),
			}),
			max_frames: sample_rate as usize * MAX_CAPTURE_SECS,
			release: AtomicBool::new(false),
		}
	}

	/// Fold one callback's interleaved samples into the buffer, never
	/// past the length cap (a callback that straddles the cap is cut at
	/// it: the conversion at stop rejects anything longer). Returns true
	/// once the buffer is full. Runs in the audio callback: lock
	/// briefly, no heavy work.
	fn push(&self, interleaved: impl Iterator<Item = f32> + Clone) -> bool {
		let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
		let SinkState { samples, folder } = &mut *state;
		let room = self.max_frames.saturating_sub(samples.len());
		if room > 0 {
			folder.fold_into(interleaved, room, samples);
		}
		samples.len() >= self.max_frames
	}

	fn take_samples(&self) -> Vec<f32> {
		std::mem::take(&mut self.state.lock().unwrap_or_else(|e| e.into_inner()).samples)
	}
}

/// A running cpal stream, held only to be dropped: that stops the device,
/// which can take a moment - so never drop one under the slot lock.
type DeviceStream = Box<dyn Send>;

struct Capture {
	/// which start produced this capture (see [`Slot::Starting`])
	id: u64,
	/// `None` once the watchdog released the device (length cap reached,
	/// or the stream failed for good); the audio recorded until then
	/// stays for the stop
	stream: Option<DeviceStream>,
	/// the page generation (see PAGE_GENERATION) that started this
	/// capture: only that generation may stop it and receive the WAV
	generation: u64,
	/// what the capture is for (see [`Purpose`])
	purpose: Purpose,
	sample_rate: u32,
	sink: Arc<CaptureSink>,
	/// dropping the capture disconnects the channel, which ends the
	/// watchdog thread
	_watchdog: mpsc::Sender<()>,
}

/// Who a capture belongs to. The settings page's two-second microphone
/// test shares the one slot with real recordings, but never their audio:
/// a recording started meanwhile takes the slot over instead of joining
/// the test's capture (which would end under it), and neither kind of
/// stop takes the other's.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
	Recording,
	MicTest,
}

/// The one capture slot.
enum Slot {
	Idle,
	/// A start is opening the device WITHOUT holding the slot lock (the
	/// open can take seconds - CoreAudio init, a Bluetooth headset
	/// switching profile): page abandonment, the window's event handlers
	/// and app exit only ever take the lock briefly. `id` tells the
	/// start, once the device is open, whether the slot is still its own.
	Starting {
		id: u64,
		purpose: Purpose,
	},
	Active(Capture),
}

impl Slot {
	fn purpose(&self) -> Option<Purpose> {
		match self {
			Slot::Idle => None,
			Slot::Starting { purpose, .. } => Some(*purpose),
			Slot::Active(capture) => Some(capture.purpose),
		}
	}
}

static CAPTURE: Mutex<Slot> = Mutex::new(Slot::Idle);
/// Signalled whenever a start in progress settles (see `stop_capture`).
static CAPTURE_CHANGED: Condvar = Condvar::new();
static NEXT_START_ID: AtomicU64 = AtomicU64::new(0);

fn lock_slot() -> MutexGuard<'static, Slot> {
	CAPTURE.lock().unwrap_or_else(|e| e.into_inner())
}

/// Generation of the main webview's current page. Every page
/// abandonment bumps it; a capture remembers the generation it started
/// under, so cleanup belonging to a dead page can neither transcribe
/// abandoned audio nor stop a newer page's capture.
static PAGE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// The current page generation. A command that starts a capture reads
/// this synchronously, while the page that issued it is certainly still
/// the current one, and hands it to [`start_capture_for`].
pub fn current_page_generation() -> u64 {
	PAGE_GENERATION.load(Ordering::SeqCst)
}

/// What a stop request means for the active capture. Pure decision
/// over generations (no audio hardware) so the ownership rules are
/// unit-testable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopDecision {
	/// the caller still owns the capture: stop it and convert to WAV
	Proceed,
	/// idle, or a capture belonging to another generation: report the
	/// existing "not recording" error; a newer capture stays untouched
	NotRecording,
}

/// May a stop issued by `caller_generation` take the capture started
/// by `capture_generation` (None = idle)? The live stop path always
/// passes the CURRENT page generation as the caller (per-stop IPC
/// tokens were considered and deferred); the unit tests also pass
/// stale generations to prove a dead page's late stop cannot take a
/// capture started by a newer page.
fn resolve_stop(capture_generation: Option<u64>, caller_generation: u64) -> StopDecision {
	match capture_generation {
		Some(g) if g == caller_generation => StopDecision::Proceed,
		_ => StopDecision::NotRecording,
	}
}

/// Hard cap on capture length (a little above the UI's 4-minute recording
/// limit) so an abandoned recording can't grow the buffer unboundedly.
/// At the cap the device itself is released too (see `spawn_watchdog`).
const MAX_CAPTURE_SECS: usize = 300;

/// True while a recording is in progress: callers that must not
/// destroy it (the quick-capture shortcut navigating the page away)
/// check this before acting.
///
/// Never waits for the capture lock: the quick-capture shortcut and the
/// tray's "New Idea" call this on the main (UI) thread. A start that is
/// still opening the microphone counts as a recording, and so does a
/// momentarily held lock (a start or stop is changing the slot).
pub fn is_capturing() -> bool {
	match CAPTURE.try_lock() {
		Ok(guard) => !matches!(*guard, Slot::Idle),
		Err(std::sync::TryLockError::Poisoned(e)) => !matches!(*e.into_inner(), Slot::Idle),
		Err(std::sync::TryLockError::WouldBlock) => true,
	}
}

/// The input device to record from: the stored preference by name, the
/// system default when none is stored, and the default again (with a
/// warning) when the preferred device is gone - an unplugged headset
/// must not make recording impossible.
fn pick_input_device(host: &cpal::Host) -> Result<cpal::Device, String> {
	let default = host
		.default_input_device()
		.ok_or_else(|| "no microphone found".to_string())?;
	// read without a db handle: callers pass nothing today and the
	// preference is read at capture start by the command layer
	let Some(preferred) = preferred_device_name() else {
		return Ok(default);
	};
	match host.input_devices() {
		Ok(devices) => {
			for device in devices {
				if device.to_string() == preferred {
					return Ok(device);
				}
			}
			log::warn!("microphone '{preferred}' not found; using the default");
			Ok(default)
		}
		Err(_) => Ok(default),
	}
}

/// The preferred microphone name (None = system default). Seeded at
/// startup from the settings row and re-written whenever the user
/// changes the preference, so it can change at runtime. A static: cpal
/// device enumeration on every capture start would race a settings
/// change anyway.
static PREFERRED_DEVICE: Mutex<Option<String>> = Mutex::new(None);

/// Record the preferred microphone for subsequent captures. An empty
/// name clears the preference (system default).
pub fn set_preferred_device(name: &str) {
	let mut guard = PREFERRED_DEVICE.lock().unwrap_or_else(|e| e.into_inner());
	if name.is_empty() {
		*guard = None;
	} else {
		*guard = Some(name.to_string());
	}
}

/// The preferred microphone name, if one is set. Shared by
/// `pick_input_device` and the tests so the stored value is observable
/// without audio hardware.
pub fn preferred_device_name() -> Option<String> {
	PREFERRED_DEVICE
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.clone()
}

/// Enumerate input devices with their names, marking the system default.
pub fn list_input_devices() -> Vec<(String, bool)> {
	let host = cpal::default_host();
	let default_name = host
		.default_input_device()
		.map(|d| d.to_string())
		.unwrap_or_default();
	host.input_devices()
		.map(|devices| {
			devices
				.map(|device| {
					let name = device.to_string();
					let is_default = name == default_name;
					(name, is_default)
				})
				.collect()
		})
		.unwrap_or_default()
}

type FailureListener = Box<dyn Fn(&str) + Send + Sync>;

/// Told (with a user-readable reason) when the microphone stream dies
/// while a capture is running. See [`set_capture_failure_listener`].
static FAILURE_LISTENER: Mutex<Option<FailureListener>> = Mutex::new(None);

/// Register the callback that hears about a capture whose device went
/// away mid-recording (headset unplugged, Bluetooth dropped, audio
/// service restarted). After that no more audio arrives, but the capture
/// stays stoppable and keeps what was recorded - so whoever shows the
/// "recording" state should end it right away instead of letting the
/// user talk into a dead microphone. Called from an audio thread: keep
/// it short (emit an event).
pub fn set_capture_failure_listener(listener: impl Fn(&str) + Send + Sync + 'static) {
	*FAILURE_LISTENER.lock().unwrap_or_else(|e| e.into_inner()) = Some(Box::new(listener));
}

fn report_capture_failure(reason: &str) {
	log::warn!("microphone capture ended early: {reason}");
	if let Some(listener) = FAILURE_LISTENER
		.lock()
		.unwrap_or_else(|e| e.into_inner())
		.as_ref()
	{
		listener(reason);
	}
}

/// Whether a stream error means no more audio will arrive. Glitches
/// (an overrun), a reroute the backend followed by itself and a refused
/// realtime priority leave the stream running; unclassified backend
/// errors are logged only, since ending a recording that still works
/// would lose more than waiting for the UI's own limit.
fn is_fatal_stream_error(kind: cpal::ErrorKind) -> bool {
	matches!(
		kind,
		cpal::ErrorKind::DeviceNotAvailable
			| cpal::ErrorKind::StreamInvalidated
			| cpal::ErrorKind::HostUnavailable
			| cpal::ErrorKind::PermissionDenied
	)
}

/// The rate to open a supported range at: whisper's own 16 kHz when the
/// device offers it, else the common 48 / 44.1 kHz, else the highest
/// rate of the range that the resampler accepts (it converts anything
/// from 1 to 192 kHz). None when the whole range lies outside that.
fn pick_sample_rate(min: u32, max: u32) -> Option<u32> {
	const RESAMPLER_MIN: u32 = 1_000;
	const RESAMPLER_MAX: u32 = 192_000;
	[16_000, 48_000, 44_100]
		.into_iter()
		.find(|rate| (min..=max).contains(rate))
		.or_else(|| {
			let rate = max.min(RESAMPLER_MAX);
			(rate >= min.max(RESAMPLER_MIN)).then_some(rate)
		})
}

/// Every configuration worth trying, in order: the device default, then
/// one per supported range (at [`pick_sample_rate`]'s rate).
fn candidate_configs(device: &cpal::Device) -> (Vec<cpal::SupportedStreamConfig>, Option<String>) {
	let mut error = None;
	let mut candidates: Vec<cpal::SupportedStreamConfig> = Vec::new();
	match device.default_input_config() {
		Ok(default) => candidates.push(default),
		Err(e) => error = Some(format!("failed to read microphone config: {e}")),
	}
	if let Ok(ranges) = device.supported_input_configs() {
		for range in ranges {
			let Some(rate) = pick_sample_rate(range.min_sample_rate(), range.max_sample_rate())
			else {
				continue;
			};
			if let Some(config) = range.try_with_sample_rate(rate) {
				if !candidates.contains(&config) {
					candidates.push(config);
				}
			}
		}
	}
	(candidates, error)
}

/// Build an input stream for sample type `T`, converting to the f32 the
/// speech models take (cpal's own sample conversion).
fn build_stream<T>(
	device: &cpal::Device,
	config: cpal::StreamConfig,
	sink: Arc<CaptureSink>,
	release: mpsc::Sender<()>,
	on_error: impl FnMut(cpal::Error) + Send + 'static,
) -> Result<cpal::Stream, cpal::Error>
where
	T: cpal::SizedSample,
	f32: cpal::FromSample<T>,
{
	device.build_input_stream(
		config,
		move |data: &[T], _: &cpal::InputCallbackInfo| {
			let full = sink.push(
				data.iter()
					.map(|&sample| <f32 as cpal::FromSample<T>>::from_sample_(sample)),
			);
			// Full: stop the device too, not just the appending. A stream
			// left running by a bug or a crashed UI must not keep the
			// microphone (and its OS indicator) on forever.
			if full && !sink.release.swap(true, Ordering::SeqCst) {
				let _ = release.send(());
			}
		},
		on_error,
		None,
	)
}

struct OpenedStream {
	stream: DeviceStream,
	sample_rate: u32,
	sink: Arc<CaptureSink>,
	release_tx: mpsc::Sender<()>,
	release_rx: mpsc::Receiver<()>,
}

/// Open and start the preferred input device. Slow (device probing);
/// runs without the slot lock.
fn open_input_stream() -> Result<OpenedStream, String> {
	let host = cpal::default_host();
	let device = pick_input_device(&host)?;

	// Try the default config first; some devices reject it with obscure
	// coreaudio errors, so fall back through every supported range.
	let (candidates, mut build_error) = candidate_configs(&device);

	for candidate in candidates {
		let sample_format = candidate.sample_format();
		let config = candidate.config();
		let sink = Arc::new(CaptureSink::new(config.sample_rate, config.channels));
		let (release_tx, release_rx) = mpsc::channel::<()>();
		let on_error = {
			let sink = Arc::clone(&sink);
			let release = release_tx.clone();
			move |err: cpal::Error| {
				if !is_fatal_stream_error(err.kind()) {
					log::warn!("microphone stream error: {err}");
					return;
				}
				// once: the device is released and the listener told
				if !sink.release.swap(true, Ordering::SeqCst) {
					report_capture_failure(&format!("the microphone stopped responding ({err})"));
					let _ = release.send(());
				}
			}
		};
		macro_rules! build {
			($sample:ty) => {
				build_stream::<$sample>(
					&device,
					config,
					Arc::clone(&sink),
					release_tx.clone(),
					on_error,
				)
			};
		}
		// F32 is the native whisper input; integer devices are common on
		// other platforms (and 24/32-bit ones on USB interfaces), and
		// converting is trivial - so accept them instead of reporting
		// "microphone unsupported".
		let stream = match sample_format {
			cpal::SampleFormat::F32 => build!(f32),
			cpal::SampleFormat::F64 => build!(f64),
			cpal::SampleFormat::I8 => build!(i8),
			cpal::SampleFormat::I16 => build!(i16),
			cpal::SampleFormat::I24 => build!(cpal::I24),
			cpal::SampleFormat::I32 => build!(i32),
			cpal::SampleFormat::I64 => build!(i64),
			cpal::SampleFormat::U8 => build!(u8),
			cpal::SampleFormat::U16 => build!(u16),
			cpal::SampleFormat::U24 => build!(cpal::U24),
			cpal::SampleFormat::U32 => build!(u32),
			cpal::SampleFormat::U64 => build!(u64),
			other => {
				// DSD bitstreams and whatever cpal adds later
				build_error.get_or_insert_with(|| {
					format!("microphone unsupported: sample format {other} cannot be recorded")
				});
				continue;
			}
		};
		match stream {
			Ok(stream) => {
				if let Err(e) = stream.play() {
					build_error = Some(format!("failed to start microphone: {e}"));
					continue;
				}
				return Ok(OpenedStream {
					stream: Box::new(stream),
					sample_rate: config.sample_rate,
					sink,
					release_tx,
					release_rx,
				});
			}
			Err(e) => {
				build_error = Some(format!("failed to open microphone: {e}"));
			}
		}
	}
	Err(build_error.unwrap_or_else(|| "microphone unsupported".into()))
}

/// Waits for a capture's release request (buffer full, or the stream
/// failed for good) and then drops its cpal stream - an audio callback
/// cannot drop the stream it runs on. The recorded audio stays in the
/// slot for the stop. Ends without doing anything when the capture is
/// stopped or abandoned first (the channel disconnects).
fn spawn_watchdog(id: u64, release: mpsc::Receiver<()>) {
	let spawned = std::thread::Builder::new()
		.name("voice-capture-release".into())
		.spawn(move || {
			if release.recv().is_err() {
				return;
			}
			let stream = match &mut *lock_slot() {
				Slot::Active(capture) if capture.id == id => capture.stream.take(),
				_ => None,
			};
			// dropped outside the lock: stopping a device can take a moment
			drop(stream);
		});
	if let Err(e) = spawned {
		log::warn!("could not start the microphone release thread: {e}");
	}
}

/// Returns the slot to idle if a start ends (error, panic) without
/// installing its capture, and wakes a stop waiting on it either way.
struct StartGuard {
	id: u64,
}

impl Drop for StartGuard {
	fn drop(&mut self) {
		let mut slot = lock_slot();
		if matches!(*slot, Slot::Starting { id, .. } if id == self.id) {
			*slot = Slot::Idle;
		}
		drop(slot);
		CAPTURE_CHANGED.notify_all();
	}
}

/// macOS microphone (TCC) authorization for this app, checked before
/// the device is opened: without it CoreAudio still opens the stream
/// and delivers zeros, so the recording "works" and transcribes to
/// nothing. A denied or restricted status is an error the frontend's
/// permission screen is shown for. Not-determined is left alone - the
/// first stream start raises the system prompt, as it always has.
#[cfg(target_os = "macos")]
fn check_microphone_permission() -> Result<(), String> {
	use objc2::runtime::AnyObject;
	use objc2::{class, msg_send};

	#[link(name = "AVFoundation", kind = "framework")]
	extern "C" {
		/// `AVMediaType` (an `NSString *`) for audio
		static AVMediaTypeAudio: *const AnyObject;
	}
	// AVAuthorizationStatus: 0 not determined, 1 restricted, 2 denied,
	// 3 authorized
	const RESTRICTED: isize = 1;
	const DENIED: isize = 2;

	// SAFETY: +[AVCaptureDevice authorizationStatusForMediaType:] takes an
	// AVMediaType and returns an NSInteger enum; the constant is a valid
	// NSString for the life of the process.
	let status: isize = unsafe {
		msg_send![
			class!(AVCaptureDevice),
			authorizationStatusForMediaType: AVMediaTypeAudio
		]
	};
	match status {
		DENIED => Err("microphone permission was denied - allow Brainstory in System Settings > Privacy & Security > Microphone".into()),
		RESTRICTED => Err("microphone permission is restricted on this Mac (parental controls or a device policy) - Brainstory cannot record".into()),
		_ => Ok(()),
	}
}

#[cfg(not(target_os = "macos"))]
fn check_microphone_permission() -> Result<(), String> {
	Ok(())
}

/// Begin capturing from the preferred input device for the current
/// page. See [`start_capture_for`].
pub fn start_capture() -> Result<(), String> {
	start_capture_for(current_page_generation())
}

/// Begin capturing from the preferred input device on behalf of the page
/// `generation` (see [`current_page_generation`]).
///
/// Already recording, or another start still opening the device, is a
/// success: a double-press of the record button is harmless. Errors when
/// macOS microphone permission was denied, when no device can be
/// opened, and when the page went away - before this ran (the command
/// sat queued past a page load) or while the device was opening - in
/// which case nothing is left recording.
///
/// A microphone test in progress is no recording: it is cut short and
/// this start gets a capture of its own.
pub fn start_capture_for(generation: u64) -> Result<(), String> {
	start_as(Purpose::Recording, generation).map(|_| ())
}

/// The two-second microphone test's capture. Unlike a recording's start
/// it refuses when the microphone is already in use. The returned id is
/// what [`stop_mic_test`] takes: whatever else records by then is not
/// the test's to stop.
pub fn start_mic_test(generation: u64) -> Result<u64, String> {
	match start_as(Purpose::MicTest, generation) {
		Ok(Some(id)) => Ok(id),
		Ok(None) => Err(MIC_IN_USE.into()),
		Err(e) if e == CAPTURE_ABANDONED => Err(MIC_TEST_INTERRUPTED.into()),
		Err(e) => Err(e),
	}
}

/// Stop the microphone test's own capture `id`. Errors when it is gone:
/// a recording took the microphone over, or the page went away.
pub fn stop_mic_test(id: u64) -> Result<Vec<u8>, String> {
	let mut slot = lock_slot();
	if !matches!(&*slot, Slot::Active(capture) if capture.id == id) {
		return Err(MIC_TEST_INTERRUPTED.into());
	}
	let taken = std::mem::replace(&mut *slot, Slot::Idle);
	drop(slot);
	let Slot::Active(capture) = taken else {
		unreachable!("matched as active under the same lock");
	};
	finish_capture(capture)
}

/// Claim the slot for `purpose` and open the device. `Ok(None)` when a
/// capture is already running (or starting) that this start does not
/// replace, else the new capture's id.
fn start_as(purpose: Purpose, generation: u64) -> Result<Option<u64>, String> {
	let (id, replaced) = {
		let mut slot = lock_slot();
		// Checked under the slot lock, where abandon_capture bumps it: a
		// start issued by a page that is gone must not open a microphone
		// its page can never stop.
		if PAGE_GENERATION.load(Ordering::SeqCst) != generation {
			return Err(CAPTURE_ABANDONED.into());
		}
		match slot.purpose() {
			None => {}
			Some(Purpose::MicTest) if purpose == Purpose::Recording => {}
			Some(_) => return Ok(None),
		}
		let id = NEXT_START_ID.fetch_add(1, Ordering::Relaxed);
		(
			id,
			std::mem::replace(&mut *slot, Slot::Starting { id, purpose }),
		)
	};
	let _settle = StartGuard { id };
	// a replaced microphone test: its device is stopped outside the lock,
	// and before the same one is opened again
	drop(replaced);

	check_microphone_permission()?;
	let opened = open_input_stream()?;
	install_capture(id, purpose, generation, opened).map(Some)
}

/// Put the opened device into the slot start `id` claimed, and return
/// the id. Errors, releasing the device, when the slot is no longer its
/// own.
fn install_capture(
	id: u64,
	purpose: Purpose,
	generation: u64,
	opened: OpenedStream,
) -> Result<u64, String> {
	let mut slot = lock_slot();
	if !matches!(*slot, Slot::Starting { id: current, .. } if current == id) {
		// abandoned while the device was opening (abandon_capture emptied
		// the slot and bumped the generation), or a microphone test that a
		// recording replaced: release the device again, outside the lock
		drop(slot);
		drop(opened);
		return Err(CAPTURE_ABANDONED.into());
	}
	let OpenedStream {
		stream,
		sample_rate,
		sink,
		release_tx,
		release_rx,
	} = opened;
	// A release requested while the slot was still Starting waits in the
	// channel: the watchdog takes the stream as soon as the lock is free,
	// and stops the device outside it.
	spawn_watchdog(id, release_rx);
	*slot = Slot::Active(Capture {
		id,
		stream: Some(stream),
		generation,
		purpose,
		sample_rate,
		sink,
		_watchdog: release_tx,
	});
	Ok(id)
}

/// The page that owns the microphone is going away (new page load,
/// window destroyed, app exit): stop any active capture and DISCARD
/// the audio - no WAV conversion, it must never be transcribed - and
/// bump the page generation so a late stop from the dead page reads
/// "not recording" instead of stealing a newer capture. A start still
/// opening the device finds its slot gone and releases the device.
/// Idempotent: no error when idle (every ordinary page load lands here).
///
/// Called from event-loop handlers: the lock is only ever held briefly
/// (never across a device open), and the device is stopped after it is
/// released.
pub fn abandon_capture() {
	let abandoned = {
		let mut slot = lock_slot();
		PAGE_GENERATION.fetch_add(1, Ordering::SeqCst);
		std::mem::replace(&mut *slot, Slot::Idle)
	};
	CAPTURE_CHANGED.notify_all();
	// dropping the cpal stream stops the device; the samples are dropped
	drop(abandoned);
}

/// Stop capturing and return the recording as a 16 kHz mono WAV file.
/// Dropping the cpal stream stops the device. Only a capture belonging
/// to the CURRENT page generation may be stopped: audio from an
/// abandoned page is never converted, and a capture started by a newer
/// page is never touched by a stop that was issued under an older one.
/// A stop that arrives while the start is still opening the device
/// waits for it (blocking: call from a blocking task).
pub fn stop_capture() -> Result<Vec<u8>, String> {
	// Read the caller's generation BEFORE taking the CAPTURE lock: a
	// stop racing a page abandonment then carries the generation it
	// was issued under, so it cannot take a capture the new page
	// started in the meantime.
	let caller_generation = PAGE_GENERATION.load(Ordering::SeqCst);
	let mut slot = lock_slot();
	while matches!(
		*slot,
		Slot::Starting {
			purpose: Purpose::Recording,
			..
		}
	) {
		slot = CAPTURE_CHANGED
			.wait(slot)
			.unwrap_or_else(|e| e.into_inner());
	}
	let capture_generation = match &*slot {
		Slot::Active(capture) if capture.purpose == Purpose::Recording => Some(capture.generation),
		// idle, or a microphone test, which is not this caller's to take
		_ => None,
	};
	if resolve_stop(capture_generation, caller_generation) == StopDecision::NotRecording {
		let stale = if matches!(capture_generation, Some(g) if g < caller_generation) {
			// Unreachable while abandon_capture empties the slot under
			// this same lock before the generation can move past a
			// capture - but if a stale capture ever survives anyway,
			// discard it here too: its audio must never be transcribed.
			// A capture from a NEWER generation is never touched.
			Some(std::mem::replace(&mut *slot, Slot::Idle))
		} else {
			None
		};
		drop(slot);
		drop(stale);
		return Err(NOT_RECORDING.to_string());
	}
	let Slot::Active(capture) = std::mem::replace(&mut *slot, Slot::Idle) else {
		unreachable!("resolve_stop only proceeds with an active capture");
	};
	drop(slot);
	finish_capture(capture)
}

/// Release the device of a capture taken out of the slot and convert
/// what it recorded.
fn finish_capture(mut capture: Capture) -> Result<Vec<u8>, String> {
	// stops the device (outside the lock); the callbacks are done after it
	drop(capture.stream.take());

	// take (not clone): the capture is gone after this call anyway, and
	// the buffer can hold ~minutes of audio
	let samples = capture.sink.take_samples();
	capture_to_wav(samples, capture.sample_rate)
}

/// Turn the mono capture buffer into a 16 kHz mono WAV: resample, encode.
fn capture_to_wav(mut mono: Vec<f32>, sample_rate: u32) -> Result<Vec<u8>, String> {
	if mono.is_empty() {
		return Err(NO_AUDIO_CAPTURED.to_string());
	}
	// validates the rate before it is used as a divisor or a budget
	crate::stt::checked_resample_len(0, sample_rate)?;
	// Defense in depth: the device-side buffer is already capped at
	// MAX_CAPTURE_SECS. The capture has been taken out of the slot by
	// now, so a buffer that is over the conversion's budget anyway is
	// cut to it - refusing it would throw the whole recording away -
	// and the resampler below still validates that budget (rate range
	// + duration bound, checked arithmetic) before it allocates.
	let max_frames = sample_rate as usize * MAX_CAPTURE_SECS;
	if mono.len() > max_frames {
		log::warn!(
			"capture of {} frames exceeds the {MAX_CAPTURE_SECS} s limit; keeping the first {max_frames}",
			mono.len()
		);
		mono.truncate(max_frames);
	}
	let only_silence_min = sample_rate as usize * ONLY_SILENCE_MIN_MS / 1000;
	if mono.len() >= only_silence_min && mono.iter().all(|sample| *sample == 0.0) {
		return Err(MIC_ONLY_SILENCE.to_string());
	}
	let mono = crate::stt::resample_to_16k(mono, sample_rate)?;
	encode_wav_16k(&mono)
}

pub(crate) fn encode_wav_16k(samples: &[f32]) -> Result<Vec<u8>, String> {
	let data_len = (samples.len() * 2) as u32;
	let mut out: Vec<u8> = Vec::with_capacity(44 + samples.len() * 2);
	out.extend_from_slice(b"RIFF");
	out.extend_from_slice(&(36 + data_len).to_le_bytes());
	out.extend_from_slice(b"WAVE");
	out.extend_from_slice(b"fmt ");
	out.extend_from_slice(&16u32.to_le_bytes());
	out.extend_from_slice(&1u16.to_le_bytes()); // PCM
	out.extend_from_slice(&1u16.to_le_bytes()); // mono
	out.extend_from_slice(&16_000u32.to_le_bytes());
	out.extend_from_slice(&32_000u32.to_le_bytes()); // byte rate
	out.extend_from_slice(&2u16.to_le_bytes()); // block align
	out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
	out.extend_from_slice(b"data");
	out.extend_from_slice(&data_len.to_le_bytes());
	for &sample in samples {
		let clamped = sample.clamp(-1.0, 1.0);
		out.extend_from_slice(&((clamped * 32767.0) as i16).to_le_bytes());
	}
	Ok(out)
}

#[cfg(test)]
mod wav_tests {
	use super::{CaptureSink, MonoFolder};

	fn fold(folder: &mut MonoFolder, interleaved: &[f32]) -> Vec<f32> {
		let mut out = Vec::new();
		folder.fold_into(interleaved.iter().copied(), usize::MAX, &mut out);
		out
	}

	#[test]
	fn stereo_with_signal_on_both_channels_is_averaged() {
		// L/R pairs, then a lone left sample: a callback cut mid-frame
		let mono = fold(&mut MonoFolder::new(2), &[0.5, -0.5, 0.2, 0.4, 0.6]);
		assert_eq!(mono.len(), 2, "whole frames only: {mono:?}");
		assert!(mono[0].abs() < 1e-6, "opposite channels cancel");
		assert!((mono[1] - 0.3).abs() < 1e-6, "frames are averaged");
	}

	#[test]
	fn a_microphone_on_one_input_of_many_keeps_its_level() {
		// an 8-input interface, the voice on input 2, a faint noise floor
		// (-80 dBFS) on the others: averaging all eight would cost 18 dB
		let mut folder = MonoFolder::new(8);
		let mut interleaved = Vec::new();
		for frame in 0..480 {
			for channel in 0..8 {
				interleaved.push(if channel == 2 {
					0.2
				} else if frame % 2 == 0 {
					0.0001
				} else {
					-0.0001
				});
			}
		}
		let mono = fold(&mut folder, &interleaved);
		assert_eq!(mono.len(), 480);
		assert!(
			mono.iter().all(|s| (s - 0.2).abs() < 1e-6),
			"the live channel must come through unattenuated: {:?}",
			&mono[..4]
		);
		// and it stays chosen across callbacks, including a quiet one
		let quiet = fold(&mut folder, &[0.0001, 0.0, 0.004, 0.0, 0.0, 0.0, 0.0, 0.0]);
		assert!((quiet[0] - 0.004).abs() < 1e-6, "{quiet:?}");
	}

	#[test]
	fn all_silent_channels_fold_to_silence_and_mono_passes_through() {
		assert_eq!(fold(&mut MonoFolder::new(2), &[0.0; 8]), vec![0.0; 4]);
		assert_eq!(
			fold(&mut MonoFolder::new(1), &[0.1, 0.2, 0.3]),
			vec![0.1, 0.2, 0.3]
		);
	}

	#[test]
	fn a_callback_straddling_the_cap_is_cut_at_it_and_still_converts() {
		// 1 kHz: the cap is 300_000 frames, which 512-frame callbacks do
		// not divide - the last one must be cut, not appended whole
		// (one frame past the cap used to make the whole recording
		// unconvertible at stop)
		let sink = CaptureSink::new(1_000, 1);
		let chunk = [0.25f32; 512];
		let mut callbacks = 0;
		while !sink.push(chunk.iter().copied()) {
			callbacks += 1;
			assert!(callbacks < 1_000, "the cap was never reported");
		}
		// later callbacks keep reporting full and append nothing
		assert!(sink.push(chunk.iter().copied()));
		let samples = sink.take_samples();
		assert_eq!(samples.len(), 300_000, "exactly the cap");
		let wav = super::capture_to_wav(samples, 1_000).expect("a full-length capture converts");
		let mono = crate::stt::wav_to_samples(&wav).expect("decode");
		assert_eq!(mono.len(), 300 * 16_000);
	}

	#[test]
	fn the_cap_counts_frames_not_interleaved_samples() {
		let sink = CaptureSink::new(1_000, 2);
		let chunk = [0.25f32; 1_024];
		while !sink.push(chunk.iter().copied()) {}
		assert_eq!(sink.take_samples().len(), 300_000);
	}

	#[test]
	fn capture_rejects_an_empty_buffer() {
		assert_eq!(
			super::capture_to_wav(Vec::new(), 48_000).unwrap_err(),
			super::NO_AUDIO_CAPTURED
		);
	}

	#[test]
	fn capture_conversion_keeps_the_first_300s_of_an_overlong_buffer() {
		// the device-side buffer is capped at MAX_CAPTURE_SECS; if a bug
		// ever lets it past, the recording (already taken out of the
		// slot) is cut to the budget instead of being thrown away
		let wav = super::capture_to_wav(vec![0.1; 300_001], 1_000).expect("truncated, not refused");
		let mono = crate::stt::wav_to_samples(&wav).expect("decode");
		assert_eq!(mono.len(), 300 * 16_000);
	}

	#[test]
	fn capture_conversion_rejects_a_rate_the_resampler_cannot_take() {
		for rate in [0, 500, 400_000] {
			let err = super::capture_to_wav(vec![0.1; 64], rate).unwrap_err();
			assert!(err.contains("sample rate"), "{rate} Hz: {err}");
		}
	}

	#[test]
	fn a_capture_of_nothing_but_zeros_is_reported_as_a_silent_microphone() {
		// what macOS delivers without microphone permission, and what a
		// hardware-muted microphone delivers
		let err = super::capture_to_wav(vec![0.0; 48_000], 48_000).unwrap_err();
		assert_eq!(err, super::MIC_ONLY_SILENCE);
		assert!(
			err.starts_with(super::NO_AUDIO_CAPTURED),
			"the frontend files it under its no-audio handling"
		);
		// a real (if very quiet) signal is a recording
		let mut quiet = vec![0.0; 48_000];
		quiet[40_000] = 1e-4;
		assert!(super::capture_to_wav(quiet, 48_000).is_ok());
		// a stop within the device's spin-up stays an ordinary recording
		assert!(super::capture_to_wav(vec![0.0; 4_800], 48_000).is_ok());
	}

	#[test]
	fn capture_converts_a_short_48k_recording() {
		let wav = super::capture_to_wav(vec![0.25; 48], 48_000).expect("convert");
		let mono = crate::stt::wav_to_samples(&wav).expect("decode");
		assert_eq!(mono.len(), 16, "48 samples at 48 kHz -> 16 at 16 kHz");
		assert!((mono[0] - 0.25).abs() < 1e-3, "{}", mono[0]);
	}

	#[test]
	fn fallback_rates_cover_devices_without_16k() {
		use super::pick_sample_rate;
		assert_eq!(pick_sample_rate(8_000, 48_000), Some(16_000));
		// the common case the old 16 kHz-only filter dropped
		assert_eq!(pick_sample_rate(44_100, 96_000), Some(48_000));
		assert_eq!(pick_sample_rate(44_100, 44_100), Some(44_100));
		// anything else the resampler takes: the top of the range
		assert_eq!(pick_sample_rate(88_200, 96_000), Some(96_000));
		assert_eq!(pick_sample_rate(8_000, 11_025), Some(11_025));
		assert_eq!(pick_sample_rate(96_000, 384_000), Some(192_000));
		// wholly outside what the resampler converts
		assert_eq!(pick_sample_rate(352_800, 384_000), None);
		assert_eq!(pick_sample_rate(100, 500), None);
	}

	#[test]
	fn only_a_lost_device_ends_a_capture_early() {
		use super::is_fatal_stream_error;
		use cpal::ErrorKind;
		assert!(is_fatal_stream_error(ErrorKind::DeviceNotAvailable));
		assert!(is_fatal_stream_error(ErrorKind::StreamInvalidated));
		// glitches and a reroute the backend handled keep recording
		assert!(!is_fatal_stream_error(ErrorKind::Xrun));
		assert!(!is_fatal_stream_error(ErrorKind::DeviceChanged));
		assert!(!is_fatal_stream_error(ErrorKind::RealtimeDenied));
	}

	#[test]
	fn capture_cap_and_conversion_bound_stay_pinned_together() {
		// the device-side buffer cap and the conversion budget are two
		// spellings of one limit: drift would let one path accept what
		// the other rejects
		assert_eq!(super::MAX_CAPTURE_SECS, crate::stt::MAX_AUDIO_SECS);
	}

	#[test]
	fn encode_wav_16k_roundtrips_through_wav_to_samples() {
		let samples: Vec<f32> = vec![0.0, 0.5, -0.5, 0.99, -1.0];
		let wav = super::encode_wav_16k(&samples).expect("encode");
		let decoded = crate::stt::wav_to_samples(&wav).expect("decode");
		assert_eq!(decoded.len(), samples.len(), "same sample count");
		for (original, roundtripped) in samples.iter().zip(decoded.iter()) {
			assert!(
				(original - roundtripped).abs() < 0.001,
				"{original} vs {roundtripped}"
			);
		}
	}
}

/// The preference behind `pick_input_device`, tested without audio
/// hardware: the value the next capture would consult. Serializes on
/// its own lock because the static is process-global and tests run in
/// parallel threads.
#[cfg(test)]
mod preferred_device_tests {
	use super::{preferred_device_name, set_preferred_device};

	#[test]
	fn a_later_preference_wins_and_empty_clears_it() {
		set_preferred_device("A");
		set_preferred_device("B");
		assert_eq!(
			preferred_device_name().as_deref(),
			Some("B"),
			"the last set_preferred_device wins without a restart"
		);
		set_preferred_device("");
		assert_eq!(preferred_device_name(), None, "empty means system default");
	}
}

/// Page-generation ownership of the microphone: hardware-free tests.
/// The live statics (CAPTURE, PAGE_GENERATION) are process-global and
/// tests run in parallel threads, so the ones touching them serialize
/// on LIVE; the pure resolve_stop tests never touch hardware or
/// statics.
#[cfg(test)]
mod generation_tests {
	use std::sync::atomic::Ordering;

	use super::{
		abandon_capture, resolve_stop, stop_capture, Purpose, Slot, StopDecision, PAGE_GENERATION,
	};

	static LIVE: std::sync::Mutex<()> = std::sync::Mutex::new(());

	fn recording_start(id: u64) -> Slot {
		Slot::Starting {
			id,
			purpose: Purpose::Recording,
		}
	}

	/// A running capture without a device, holding `samples` at 16 kHz.
	fn active(id: u64, purpose: Purpose, samples: &[f32]) -> Slot {
		let sink = super::CaptureSink::new(16_000, 1);
		sink.push(samples.iter().copied());
		Slot::Active(super::Capture {
			id,
			stream: None,
			generation: super::current_page_generation(),
			purpose,
			sample_rate: 16_000,
			sink: std::sync::Arc::new(sink),
			_watchdog: std::sync::mpsc::channel().0,
		})
	}

	#[test]
	fn a_mic_test_never_takes_a_recording_that_replaced_it() {
		let _live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
		let test_id = u64::MAX - 10;
		// the undisturbed test gets its own audio
		*super::lock_slot() = active(test_id, Purpose::MicTest, &[0.5; 1600]);
		assert!(super::stop_mic_test(test_id).is_ok());
		assert!(!super::is_capturing());

		// a recording took the slot over while the test slept
		*super::lock_slot() = active(test_id + 1, Purpose::Recording, &[0.5; 1600]);
		assert_eq!(
			super::stop_mic_test(test_id).unwrap_err(),
			super::MIC_TEST_INTERRUPTED
		);
		assert!(super::is_capturing(), "the recording goes on");
		// and a test cannot start beside it
		assert_eq!(
			super::start_mic_test(super::current_page_generation()).unwrap_err(),
			super::MIC_IN_USE
		);
		assert!(stop_capture().is_ok(), "its owner still gets it");
	}

	#[test]
	fn a_recording_replaces_a_running_mic_test_instead_of_joining_it() {
		let _live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
		let test_id = u64::MAX - 20;
		*super::lock_slot() = active(test_id, Purpose::MicTest, &[0.5; 1600]);
		// a stop with only the test running: there is no recording
		assert_eq!(stop_capture().unwrap_err(), "not recording");
		assert!(super::is_capturing(), "the test goes on");
		// Whether or not this machine has a microphone (the start fails
		// without one), the test's capture is no longer the live one: the
		// old "already recording, fine" answer left it in the slot.
		let _ = super::start_capture_for(super::current_page_generation());
		assert_eq!(
			super::stop_mic_test(test_id).unwrap_err(),
			super::MIC_TEST_INTERRUPTED
		);
		abandon_capture();
	}

	#[test]
	fn abandon_bumps_the_generation_and_a_late_stop_is_not_recording() {
		let _live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
		let before = PAGE_GENERATION.load(Ordering::SeqCst);
		// abandoning while idle must not error: every ordinary page
		// load, window destroy and app exit calls this
		abandon_capture();
		abandon_capture();
		assert_eq!(
			PAGE_GENERATION.load(Ordering::SeqCst),
			before + 2,
			"every abandonment starts a new page generation"
		);
		// a stop landing after its page went away reads as the existing
		// already-stopped error, not a new failure mode
		assert_eq!(stop_capture().unwrap_err(), "not recording");
	}

	#[test]
	fn is_capturing_answers_without_waiting_for_a_start_in_progress() {
		let _live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
		assert!(!super::is_capturing(), "idle reads as not capturing");
		// a start or stop holds this lock for a moment while it changes
		// the slot; the main-thread callers must get an answer
		// immediately, not wait it out
		let held = super::lock_slot();
		assert!(super::is_capturing());
		drop(held);
		assert!(!super::is_capturing());
		// a start that is opening the device counts as a recording
		*super::lock_slot() = recording_start(u64::MAX);
		assert!(super::is_capturing());
		*super::lock_slot() = Slot::Idle;
	}

	#[test]
	fn abandoning_never_waits_for_a_device_that_is_still_opening() {
		let _live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
		// a start has claimed the slot and is opening the device (which
		// can take seconds) - without holding the lock
		let id = u64::MAX - 1;
		*super::lock_slot() = recording_start(id);
		let settle = super::StartGuard { id };
		let before = PAGE_GENERATION.load(Ordering::SeqCst);

		// a stop issued meanwhile waits for the start to settle...
		let stop = std::thread::spawn(stop_capture);
		// ...but the page-load / window-destroyed / exit handlers return
		// at once, and the slot is free again
		let (done, abandoned) = std::sync::mpsc::channel();
		std::thread::spawn(move || {
			abandon_capture();
			let _ = done.send(());
		});
		abandoned
			.recv_timeout(std::time::Duration::from_secs(5))
			.expect("abandon_capture blocked on a start in progress");
		assert_eq!(PAGE_GENERATION.load(Ordering::SeqCst), before + 1);
		assert!(matches!(*super::lock_slot(), Slot::Idle));
		// the waiting stop was woken and found nothing to stop
		assert_eq!(
			stop.join().expect("stop thread").unwrap_err(),
			"not recording"
		);
		// the start, done opening, finds the slot is no longer its own
		// (start_capture_for then releases the device); settling leaves
		// the idle slot alone
		drop(settle);
		assert!(matches!(*super::lock_slot(), Slot::Idle));
	}

	#[test]
	fn a_failed_start_frees_the_slot_and_wakes_a_waiting_stop() {
		let _live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
		let id = u64::MAX - 2;
		*super::lock_slot() = recording_start(id);
		let stop = std::thread::spawn(stop_capture);
		std::thread::sleep(std::time::Duration::from_millis(50));
		// the device could not be opened: the start returns its error
		drop(super::StartGuard { id });
		assert_eq!(
			stop.join().expect("stop thread").unwrap_err(),
			"not recording"
		);
		assert!(!super::is_capturing());
	}

	#[test]
	fn a_device_lost_while_it_opened_is_stopped_outside_the_lock() {
		/// Stands in for the cpal stream: reports, when the device is
		/// stopped, whether the slot lock was free. Polls because other
		/// threads may hold it for an instant.
		struct Device(std::sync::mpsc::Sender<bool>);
		impl Drop for Device {
			fn drop(&mut self) {
				let free = (0..100).any(|_| {
					std::thread::sleep(std::time::Duration::from_millis(5));
					super::CAPTURE.try_lock().is_ok()
				});
				let _ = self.0.send(free);
			}
		}

		let _live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
		let id = u64::MAX - 30;
		*super::lock_slot() = recording_start(id);
		let sink = std::sync::Arc::new(super::CaptureSink::new(16_000, 1));
		sink.push([0.5; 1600].into_iter());
		let (release_tx, release_rx) = std::sync::mpsc::channel();
		// the stream's error callback, before the start got to install it
		sink.release.store(true, Ordering::SeqCst);
		release_tx.send(()).expect("request the release");
		let (stopped, was_stopped) = std::sync::mpsc::channel();
		let installed = super::install_capture(
			id,
			Purpose::Recording,
			super::current_page_generation(),
			super::OpenedStream {
				stream: Box::new(Device(stopped)),
				sample_rate: 16_000,
				sink,
				release_tx,
				release_rx,
			},
		);
		assert_eq!(installed, Ok(id));
		assert!(
			was_stopped
				.recv_timeout(std::time::Duration::from_secs(5))
				.expect("the lost device was never released"),
			"the device was stopped while the slot lock was held"
		);
		// what it delivered until then is still there for the stop
		assert!(stop_capture().is_ok());
	}

	#[test]
	fn a_start_queued_past_its_pages_end_opens_nothing() {
		let _live = LIVE.lock().unwrap_or_else(|e| e.into_inner());
		// the command read its page's generation when it was issued...
		let issued_under = super::current_page_generation();
		// ...and only got to run after that page was abandoned
		abandon_capture();
		let err = super::start_capture_for(issued_under).unwrap_err();
		assert_eq!(err, super::CAPTURE_ABANDONED);
		assert!(
			!super::is_capturing(),
			"no microphone may be left open for a page that cannot stop it"
		);
	}

	#[test]
	fn the_generation_that_started_a_capture_may_stop_it() {
		assert_eq!(resolve_stop(Some(3), 3), StopDecision::Proceed);
		// idle: "not recording" for any caller
		assert_eq!(resolve_stop(None, 3), StopDecision::NotRecording);
	}

	#[test]
	fn a_stale_generation_stop_never_takes_a_newer_capture() {
		// page 1 (generation 0) records; the navigation abandons its
		// audio and bumps the generation (tested live above); page 2
		// starts its own capture under generation 1
		let page1 = 0;
		let page2 = page1 + 1;
		let page2_capture = Some(page2);
		// page 1's late stop: "not recording", and the newer capture is
		// untouched - its owner can still stop it normally afterwards
		assert_eq!(
			resolve_stop(page2_capture, page1),
			StopDecision::NotRecording
		);
		assert_eq!(resolve_stop(page2_capture, page2), StopDecision::Proceed);
	}

	#[test]
	fn frontend_matched_error_strings_stay_exact() {
		// the frontend hook classifies stop errors by these exact
		// strings (a typed IPC error enum was considered and deferred):
		// rewording one silently breaks its return-to-idle path
		assert_eq!(super::NOT_RECORDING, "not recording");
		assert_eq!(super::NO_AUDIO_CAPTURED, "no audio captured");
	}
}
