use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

/// The error a user-cancelled transcription resolves with. The UI treats
/// it like a cancelled generation: no error banner, just back to idle.
pub const TRANSCRIPTION_CANCELLED: &str = "transcription cancelled";

/// A loaded local speech-to-text model.
pub struct SttEngine {
	backend: Backend,
	pub model_id: String,
	/// whisper inference is not reentrant across threads on one context
	/// (and a Parakeet model runs one session at a time): a re-record
	/// while a cancelled inference is still winding down would run two
	/// at once, so transcriptions serialize
	transcribe_lock: std::sync::Mutex<()>,
}

enum Backend {
	/// whisper.cpp (ggml)
	Whisper(Arc<whisper_rs::WhisperContext>),
	/// NVIDIA Parakeet TDT over ONNX Runtime (transcribe-rs); `&mut`
	/// inference, so behind its own lock
	Parakeet(Box<std::sync::Mutex<transcribe_rs::onnx::parakeet::ParakeetModel>>),
}

impl SttEngine {
	/// Load a whisper.cpp ggml model file.
	pub fn load(path: &Path, model_id: &str) -> Result<Self, String> {
		let params = whisper_rs::WhisperContextParameters::default();
		let ctx = whisper_rs::WhisperContext::new_with_params(path, params)
			.map_err(|e| format!("failed to load whisper model {path:?}: {e}"))?;
		Ok(Self {
			backend: Backend::Whisper(Arc::new(ctx)),
			model_id: model_id.to_string(),
			transcribe_lock: std::sync::Mutex::new(()),
		})
	}

	/// Load a Parakeet TDT int8 ONNX model from the folder holding its
	/// files (`encoder-model.int8.onnx`, `decoder_joint-model.int8.onnx`,
	/// `nemo128.onnx`, `vocab.txt`).
	pub fn load_parakeet(dir: &Path, model_id: &str) -> Result<Self, String> {
		let model = transcribe_rs::onnx::parakeet::ParakeetModel::load(
			dir,
			&transcribe_rs::onnx::Quantization::Int8,
		)
		.map_err(|e| format!("failed to load Parakeet model from {dir:?}: {e}"))?;
		Ok(Self {
			backend: Backend::Parakeet(Box::new(std::sync::Mutex::new(model))),
			model_id: model_id.to_string(),
			transcribe_lock: std::sync::Mutex::new(()),
		})
	}

	/// Transcribe a recording (16 kHz mono) given the speech `ranges`
	/// voice-activity detection found in it (`None` = VAD unavailable:
	/// treat everything audible as speech). Each backend gets the speech in the
	/// shape it handles best: whisper the speech stretches joined into
	/// one stream (it windows long audio itself), Parakeet chunks of at
	/// most [`crate::vad::MAX_CHUNK_SECS`] cut at pauses, since it
	/// attends over its whole input at once.
	pub fn transcribe_speech(
		&self,
		samples: &[f32],
		ranges: Option<&[std::ops::Range<usize>]>,
		language: &str,
		cancel: &Arc<AtomicBool>,
	) -> Result<String, String> {
		match &self.backend {
			Backend::Whisper(_) => {
				let speech = match ranges {
					Some(ranges) => crate::vad::join_speech(samples, ranges),
					// a long pause can make whisper end its window there
					// and skip what was said after it
					None => crate::vad::join_speech(samples, &crate::vad::audible_ranges(samples)),
				};
				self.transcribe_cancellable(&speech, language, cancel)
			}
			Backend::Parakeet(model) => {
				let whole = 0..samples.len();
				let ranges = ranges.unwrap_or(std::slice::from_ref(&whole));
				let _serial = self
					.transcribe_lock
					.lock()
					.unwrap_or_else(|e| e.into_inner());
				let mut model = model.lock().unwrap_or_else(|e| e.into_inner());
				let mut parts: Vec<String> = Vec::new();
				for chunk in crate::vad::chunk_speech(samples, ranges) {
					// checked between chunks: ONNX Runtime has no abort hook
					if cancel.load(Ordering::Relaxed) {
						return Err(TRANSCRIPTION_CANCELLED.into());
					}
					let result = model
						.transcribe_with(&chunk, &Default::default())
						.map_err(|e| format!("transcription failed: {e}"))?;
					let text = result.text.trim();
					if !text.is_empty() {
						parts.push(text.to_string());
					}
				}
				if cancel.load(Ordering::Relaxed) {
					return Err(TRANSCRIPTION_CANCELLED.into());
				}
				Ok(parts.join(" "))
			}
		}
	}

	/// Transcribe 16 kHz mono PCM samples. Blocking; run off the main
	/// thread. `language` is a BCP-47 locale ("de-DE"); its primary
	/// subtag selects the whisper language. English-only models (the
	/// `*.en` builds) always transcribe as English.
	pub fn transcribe(&self, samples: &[f32], language: &str) -> Result<String, String> {
		self.transcribe_cancellable(
			samples,
			language,
			&std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
		)
	}

	/// [`Self::transcribe`] with a cancel token: checked before the run
	/// (nothing to do) and by whisper itself during inference via the
	/// abort callback, so a cancelled run actually stops decoding
	/// instead of burning CPU beside the replacement recording.
	pub fn transcribe_cancellable(
		&self,
		samples: &[f32],
		language: &str,
		cancel: &std::sync::Arc<std::sync::atomic::AtomicBool>,
	) -> Result<String, String> {
		// a Parakeet engine runs the chunked path (before the lock below,
		// which that path takes itself)
		let Backend::Whisper(ctx) = &self.backend else {
			return self.transcribe_speech(samples, None, language, cancel);
		};
		if cancel.load(Ordering::Relaxed) {
			return Err(TRANSCRIPTION_CANCELLED.into());
		}
		// one inference at a time (see the field docs)
		let _serial = self
			.transcribe_lock
			.lock()
			.unwrap_or_else(|e| e.into_inner());
		let mut state = ctx.create_state().map_err(|e| e.to_string())?;
		let mut params =
			whisper_rs::FullParams::new(whisper_rs::SamplingStrategy::Greedy { best_of: 5 });
		let language = whisper_language(language, self.model_id.ends_with("-en"));
		params.set_language(Some(&language));
		params.set_n_threads(whisper_threads());
		params.set_translate(false);
		params.set_print_progress(false);
		params.set_print_special(false);
		params.set_print_realtime(false);
		params.set_print_timestamps(false);
		// suppress "non-speech tokens": the classic training-data
		// hallucinations ("Thank you for watching!", subtitles credits)
		// that whisper emits on silence and noise
		params.set_suppress_nst(true);
		// whisper polls this between chunks: a cancelled run aborts the
		// decode instead of finishing a multi-minute transcript nobody
		// will read
		params.set_abort_callback_safe({
			let flag = std::sync::Arc::clone(cancel);
			move || flag.load(Ordering::Relaxed)
		});

		let run = state.full(params, samples);
		// Checked BEFORE the run's own result: an abort makes whisper.cpp
		// fail the encode/decode, so a cancelled run comes back as an
		// error - which must read as the cancellation it is, not as a
		// (retryable) transcription failure.
		if cancel.load(Ordering::Relaxed) {
			return Err(TRANSCRIPTION_CANCELLED.into());
		}
		run.map_err(|e| format!("transcription failed: {e}"))?;

		let n_segments = state.full_n_segments();
		let mut segments: Vec<String> = Vec::new();
		for i in 0..n_segments {
			if let Some(segment) = state.get_segment(i) {
				if let Ok(text) = segment.to_str_lossy() {
					if is_speech(&text, segment.no_speech_probability()) {
						segments.push(text.trim().to_string());
					}
				}
			}
		}
		// whisper stutters on marginal audio: the same segment twice in
		// a row collapses
		Ok(dedupe_segments(
			&segments.iter().map(String::as_str).collect::<Vec<_>>(),
		))
	}
}

/// Whisper rates each segment's chance of being no speech at all. On
/// silence and room noise (base.en) it says 0.86-0.95 while still
/// emitting text ("you", "Sizzling."); real speech, even very quiet,
/// rates below 0.1.
const NO_SPEECH_DROP: f32 = 0.6;

/// Whether a whisper segment is the user's words rather than what
/// whisper makes of silence or noise.
fn is_speech(segment: &str, no_speech_probability: f32) -> bool {
	no_speech_probability <= NO_SPEECH_DROP
		&& !is_non_speech_annotation(segment)
		&& !is_hallucination(segment, no_speech_probability)
}

/// Whether a stretch of audio averages at least -55 dBFS RMS (0.00178
/// full-scale): below that there is nothing in it to transcribe.
pub(crate) fn is_audible(window: &[f32]) -> bool {
	const NEG_55_DBFS: f64 = 0.0017783;
	let energy: f64 = window.iter().map(|s| f64::from(*s) * f64::from(*s)).sum();
	!window.is_empty() && energy / window.len() as f64 >= NEG_55_DBFS * NEG_55_DBFS
}

/// No quarter second of the recording reaches -55 dBFS RMS (0.00178
/// full-scale): digital silence, a muted mic or a bumped cable. Whisper
/// would only hallucinate over it, so the transcription short-circuits
/// to "" (the UI already says "no speech was heard").
///
/// The level is judged per window, on the loudest one, never as one
/// average over the whole recording: pauses dilute an average (a quiet
/// sentence in two minutes of waiting reads 15 dB lower than it was
/// spoken), and this gate runs before voice-activity detection, which
/// exists precisely so that quiet speech is not dropped. Pure, for tests.
pub(crate) fn is_silent(samples: &[f32]) -> bool {
	/// 250 ms at 16 kHz: about a syllable, so one loud sample (a click)
	/// spread over it still has to be a real sound to count
	const WINDOW: usize = 4_000;
	// half-overlapping windows; a recording shorter than one window is
	// judged as a whole (its last, shorter window too)
	let mut start = 0;
	while start < samples.len() {
		if is_audible(&samples[start..samples.len().min(start + WINDOW)]) {
			return false;
		}
		if start + WINDOW >= samples.len() {
			break;
		}
		start += WINDOW / 2;
	}
	true
}

/// Phrases whisper's training data leaks on silence and noise, whose
/// no-speech probability is high (but below the hard drop): nobody
/// says these to their brainstorming app, while whisper repeats them
/// over quiet room tone.
const HALLUCINATION_PHRASES: &[&str] = &[
	"thank you.",
	"thanks for watching.",
	"subtitles by the amara.org community",
	"you",
];

/// Whether a segment is one of the known hallucinations; only applies
/// when whisper itself is unsure the audio was speech.
fn is_hallucination(segment: &str, no_speech_probability: f32) -> bool {
	no_speech_probability > 0.3 && {
		let normalized = segment.trim().to_lowercase();
		HALLUCINATION_PHRASES
			.iter()
			.any(|phrase| normalized == *phrase)
	}
}

/// Collapse whisper's stutter: on marginal audio it emits the same
/// segment text twice in a row. Only case-insensitive immediate
/// repeats collapse - a repeat after other text in between is real
/// speech and stays. Pure, for tests.
pub(crate) fn dedupe_segments(segments: &[&str]) -> String {
	let mut kept: Vec<&str> = Vec::new();
	for segment in segments {
		let trimmed = segment.trim();
		if trimmed.is_empty() {
			continue;
		}
		let is_repeat = kept
			.last()
			.is_some_and(|last| last.eq_ignore_ascii_case(trimmed));
		if !is_repeat {
			kept.push(trimmed);
		}
	}
	kept.join(" ")
}

/// Whisper writes what it hears in silence or noise as a bracketed
/// annotation segment ("[BLANK_AUDIO]", "[MUSIC]", "(wind blowing)").
/// Those are not the user's words and must not reach the conversation.
fn is_non_speech_annotation(segment: &str) -> bool {
	let text = segment.trim();
	let bracketed = |open: char, close: char| {
		text.len() > 2
			&& text.starts_with(open)
			&& text.ends_with(close)
			&& !text[1..text.len() - 1].contains([open, close])
	};
	bracketed('[', ']') || bracketed('(', ')')
}

/// Whisper's CPU thread count: one per physical core. Hyperthreads don't
/// help its memory-bound compute, but halving the logical count (the old
/// heuristic) also halved it on CPUs without SMT, such as Apple Silicon.
fn whisper_threads() -> i32 {
	num_cpus::get_physical().clamp(1, i32::MAX as usize) as i32
}

/// The whisper language for a BCP-47 locale ("de-DE" -> "de",
/// "zh_Hans" -> "zh"). English-only models (the `*.en` builds) always get
/// "en". Primary subtags whisper spells differently are mapped
/// ("nb" -> "no", ...); anything whisper does not know becomes "auto"
/// (detect from the audio) instead of reaching whisper.cpp, which fails
/// the whole transcription on an unknown language.
fn whisper_language(locale: &str, english_only: bool) -> String {
	if english_only {
		return "en".into();
	}
	let primary = locale
		.split(['-', '_'])
		.find(|s| !s.is_empty())
		.unwrap_or("")
		.to_ascii_lowercase();
	let code = match primary.as_str() {
		"nb" => "no",  // Norwegian Bokmal: whisper only has "no" (and "nn")
		"fil" => "tl", // Filipino: whisper calls it Tagalog
		"iw" => "he",  // deprecated ISO 639 codes some platforms still emit
		"in" => "id",
		"ji" => "yi",
		// Javanese: whisper's table only has the deprecated "jw"
		"jv" => "jw",
		other => other,
	};
	// A primary language subtag is 2-3 letters; the length check also
	// keeps full names ("german"), which whisper_lang_id accepts too, out.
	let known = (2..=3).contains(&code.len())
		&& code.bytes().all(|b| b.is_ascii_lowercase())
		&& whisper_rs::get_lang_id(code).is_some();
	if known {
		code.to_string()
	} else {
		"auto".into()
	}
}

/// Hard cap on audio duration at every decode/convert boundary: decoded
/// audio may not exceed this many seconds at its source rate, and
/// resampled 16 kHz output may not exceed `MAX_AUDIO_SECS * 16_000`
/// samples. Mirrors the device-side capture cap (`voice.rs`
/// `MAX_CAPTURE_SECS`); a test pins the two together.
pub(crate) const MAX_AUDIO_SECS: usize = 300;

/// Widest sample rate accepted from WAV metadata or capture devices:
/// 1 kHz covers telephone audio, 192 kHz covers professional audio.
/// Rates outside the range are malformed metadata, and a floor on the
/// rate bounds how far resampling to 16 kHz can multiply the input.
const MIN_SAMPLE_RATE: u32 = 1_000;
const MAX_SAMPLE_RATE: u32 = 192_000;

/// The resampling target whisper requires.
const TARGET_RATE: u32 = 16_000;

/// Pure, allocation-free validation of a resampling budget: may
/// `input_samples` mono frames recorded at `sample_rate` be converted to
/// 16 kHz? Returns the exact output length (`input * 16_000 / rate`,
/// floored) for the caller to allocate with. The rate range, the
/// `MAX_AUDIO_SECS` duration bound at the source rate and the
/// `MAX_AUDIO_SECS * 16_000` bound on the output are all enforced with
/// checked integer arithmetic, so pathological metadata can neither
/// overflow the budget computation nor drive a huge allocation.
pub(crate) fn checked_resample_len(
	input_samples: usize,
	sample_rate: u32,
) -> Result<usize, String> {
	if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
		return Err(format!(
			"unsupported sample rate {sample_rate} Hz (supported {MIN_SAMPLE_RATE}-{MAX_SAMPLE_RATE} Hz)"
		));
	}
	let too_long = || format!("audio too long: more than {MAX_AUDIO_SECS} s at {sample_rate} Hz");
	let max_input = sample_rate
		.checked_mul(MAX_AUDIO_SECS as u32)
		.ok_or_else(too_long)? as usize;
	if input_samples > max_input {
		return Err(format!(
			"audio too long: {input_samples} samples at {sample_rate} Hz exceeds the {MAX_AUDIO_SECS} s limit ({max_input} samples)"
		));
	}
	let out_len = input_samples
		.checked_mul(TARGET_RATE as usize)
		.and_then(|samples| samples.checked_div(sample_rate as usize))
		.ok_or_else(too_long)?;
	let max_output = MAX_AUDIO_SECS * TARGET_RATE as usize;
	if out_len > max_output {
		return Err(format!(
			"audio too long: resampled output of {out_len} samples exceeds the {MAX_AUDIO_SECS} s limit ({max_output} samples)"
		));
	}
	Ok(out_len)
}

/// Decode a WAV file into 16 kHz mono f32 samples suitable for whisper.
/// Handles mono folding and band-limited resampling. Malformed or
/// unsupported files produce errors, never silent empty transcripts.
/// Audio longer than `MAX_AUDIO_SECS` is rejected before the resample
/// allocation.
pub fn wav_to_samples(bytes: &[u8]) -> Result<Vec<f32>, String> {
	let cursor = std::io::Cursor::new(bytes);
	let mut reader = hound::WavReader::new(cursor).map_err(|e| format!("invalid WAV: {e}"))?;
	let spec = reader.spec();

	let channels = spec.channels as usize;
	let sample_rate = spec.sample_rate;
	if channels == 0 {
		return Err("invalid WAV: zero channels".into());
	}
	if sample_rate == 0 {
		return Err("invalid WAV: zero sample rate".into());
	}
	if !(MIN_SAMPLE_RATE..=MAX_SAMPLE_RATE).contains(&sample_rate) {
		return Err(format!(
			"invalid WAV: sample rate {sample_rate} Hz outside the supported {MIN_SAMPLE_RATE}-{MAX_SAMPLE_RATE} Hz range"
		));
	}
	// Header-level duration bound: the frame count is metadata like the
	// rate, so reject over-long audio before collecting samples. The
	// authoritative check on the actual collected count runs in
	// resample_to_16k before its allocation.
	checked_resample_len(reader.duration() as usize, sample_rate)?;

	// Collect with error propagation - silently dropping undecodable
	// samples desyncs stereo channels and hides unsupported formats.
	let samples: Vec<f32> = match spec.sample_format {
		hound::SampleFormat::Float => reader
			.samples::<f32>()
			.collect::<Result<Vec<_>, _>>()
			.map_err(|e| format!("invalid WAV samples: {e}"))?,
		hound::SampleFormat::Int => match spec.bits_per_sample {
			16 => reader
				.samples::<i16>()
				.collect::<Result<Vec<_>, _>>()
				.map_err(|e| format!("invalid WAV samples: {e}"))?
				.into_iter()
				.map(|s| s as f32 / 32768.0)
				.collect(),
			24 | 32 => reader
				.samples::<i32>()
				.collect::<Result<Vec<_>, _>>()
				.map_err(|e| format!("invalid WAV samples: {e}"))?
				.into_iter()
				.map(|s| {
					let scale = if spec.bits_per_sample == 24 {
						8_388_608.0
					} else {
						2_147_483_648.0
					};
					s as f32 / scale
				})
				.collect(),
			other => return Err(format!("unsupported WAV bit depth ({other}-bit integer)")),
		},
	};
	if samples.is_empty() {
		return Err("WAV contains no samples".into());
	}

	resample_to_16k(fold_to_mono(samples, channels), sample_rate)
}

/// Fold interleaved multi-channel samples to mono by averaging each
/// frame. Each frame is divided by its own length: a truncated file or
/// capture can end mid-frame, and dividing a short frame by the full
/// channel count would produce a spurious volume dip. Shared by WAV
/// decoding and microphone capture.
pub(crate) fn fold_to_mono(samples: Vec<f32>, channels: usize) -> Vec<f32> {
	if channels <= 1 {
		return samples;
	}
	samples
		.chunks(channels)
		.map(|frame| frame.iter().sum::<f32>() / frame.len() as f32)
		.collect()
}

/// Resample mono audio to 16 kHz with a band-limited (windowed-sinc)
/// interpolator. The output length is validated and computed by
/// [`checked_resample_len`] before any allocation, so metadata-controlled
/// rates or durations cannot blow up the buffer.
///
/// A microphone records at 44.1/48 kHz; dropping to 16 kHz by straight
/// linear interpolation (the previous implementation) folds everything
/// between 8 and 24 kHz - fan hiss, keyboard clicks, sibilance - back
/// into the speech band as aliasing. [`resample_sinc`] low-passes at the
/// new Nyquist frequency while it interpolates, so that energy is removed
/// instead of mirrored.
pub(crate) fn resample_to_16k(mono: Vec<f32>, sample_rate: u32) -> Result<Vec<f32>, String> {
	let out_len = checked_resample_len(mono.len(), sample_rate)?;
	if sample_rate == TARGET_RATE || mono.is_empty() {
		return Ok(mono);
	}
	Ok(resample_sinc(&mono, sample_rate, TARGET_RATE, out_len))
}

/// Zero crossings of the sinc kernel on each side of the centre tap.
/// More crossings sharpen the transition band at linear cost; 12 gives
/// a ~70 dB stopband with the Kaiser window below, far more than speech
/// recognition can tell apart.
const SINC_ZERO_CROSSINGS: usize = 12;
/// Kernel table entries per source sample (linear interpolation between
/// entries); fine enough that the table error is below 16-bit noise.
const SINC_TABLE_RES: usize = 256;
/// Kaiser window shape: ~70 dB sidelobe attenuation.
const KAISER_BETA: f64 = 7.0;
/// Pass band as a fraction of the lower Nyquist frequency: the filter
/// rolls off over the top 10 %, so 16 kHz output keeps speech up to
/// ~7.2 kHz and removes everything above 8 kHz.
const SINC_PASSBAND: f64 = 0.9;

/// Band-limited resampling of mono `input` from `from_rate` to `to_rate`,
/// producing exactly `out_len` samples (the caller validated the budget).
/// Every output sample is the windowed-sinc interpolation of the input at
/// its source-time position; the cutoff sits below the lower of the two
/// Nyquist frequencies, so downsampling cannot alias and upsampling
/// cannot image. Each output is normalised by the sum of the kernel taps
/// that fall inside the input: DC gain is exactly 1 everywhere, and the
/// first and last milliseconds keep their level instead of fading
/// against imagined silence beyond the ends.
pub(crate) fn resample_sinc(
	input: &[f32],
	from_rate: u32,
	to_rate: u32,
	out_len: usize,
) -> Vec<f32> {
	if input.is_empty() || out_len == 0 {
		return vec![0.0; out_len];
	}
	let ratio = f64::from(from_rate) / f64::from(to_rate);
	// cutoff in cycles per SOURCE sample
	let cutoff = 0.5 * SINC_PASSBAND * (1.0 / ratio).min(1.0);
	// kernel half-width in source samples
	let half_width = SINC_ZERO_CROSSINGS as f64 / (2.0 * cutoff);
	let table = sinc_table(cutoff, half_width);
	let reach = half_width.ceil() as isize;
	let last = input.len() as isize - 1;

	let mut out = Vec::with_capacity(out_len);
	for n in 0..out_len {
		let t = n as f64 * ratio;
		let centre = t.floor() as isize;
		let lo = (centre - reach + 1).max(0);
		let hi = (centre + reach).min(last);
		let mut acc = 0.0f64;
		let mut weight = 0.0f64;
		for k in lo..=hi {
			let w = kernel_at(&table, (t - k as f64).abs(), half_width);
			weight += w;
			acc += w * f64::from(input[k as usize]);
		}
		out.push(if weight.abs() > 1e-12 {
			(acc / weight) as f32
		} else {
			0.0
		});
	}
	out
}

/// The Kaiser-windowed sinc kernel sampled at `1 / SINC_TABLE_RES` steps
/// over `[0, half_width]` (it is symmetric).
fn sinc_table(cutoff: f64, half_width: f64) -> Vec<f64> {
	let entries = (half_width * SINC_TABLE_RES as f64).ceil() as usize + 2;
	let i0_beta = bessel_i0(KAISER_BETA);
	(0..entries)
		.map(|i| {
			let u = i as f64 / SINC_TABLE_RES as f64;
			if u >= half_width {
				return 0.0;
			}
			let x = 2.0 * cutoff * u;
			let sinc = if x == 0.0 {
				1.0
			} else {
				(std::f64::consts::PI * x).sin() / (std::f64::consts::PI * x)
			};
			let r = u / half_width;
			let window = bessel_i0(KAISER_BETA * (1.0 - r * r).sqrt()) / i0_beta;
			2.0 * cutoff * sinc * window
		})
		.collect()
}

/// Kernel value at distance `u` (source samples) from the centre,
/// linearly interpolated from the table.
#[inline]
fn kernel_at(table: &[f64], u: f64, half_width: f64) -> f64 {
	if u >= half_width {
		return 0.0;
	}
	let pos = u * SINC_TABLE_RES as f64;
	let i = pos as usize;
	let frac = pos - i as f64;
	let a = table[i];
	let b = table.get(i + 1).copied().unwrap_or(0.0);
	a + (b - a) * frac
}

/// Zeroth-order modified Bessel function of the first kind (power
/// series), for the Kaiser window.
fn bessel_i0(x: f64) -> f64 {
	let half = x / 2.0;
	let mut term = 1.0;
	let mut sum = 1.0;
	for k in 1..50 {
		term *= (half / k as f64) * (half / k as f64);
		sum += term;
		if term < sum * 1e-17 {
			break;
		}
	}
	sum
}

/// One HTTP client for every external transcription call: a fresh client
/// per recording threw away its connection pool (TCP + TLS handshakes)
/// between recordings. reqwest::Client is a cheap Arc handle to the
/// shared pool.
fn shared_client() -> Result<reqwest::Client, String> {
	static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
	if let Some(client) = CLIENT.get() {
		return Ok(client.clone());
	}
	let client = reqwest::Client::builder()
		.connect_timeout(std::time::Duration::from_secs(10))
		.redirect(crate::models::hardened_redirect_policy())
		// upload + transcription of a few minutes of audio can take a while,
		// but not forever
		.timeout(std::time::Duration::from_secs(180))
		.build()
		.map_err(|e| format!("failed to build HTTP client: {e}"))?;
	Ok(CLIENT.get_or_init(|| client).clone())
}

/// Drive `work` to completion unless `cancel` is set first: the flag is
/// polled in short ticks while the future is pending, and once more when
/// it resolves, so work that finishes just after a cancel is still
/// reported as cancelled. Dropping `work` on cancel ends the request.
async fn unless_cancelled<T>(
	work: impl std::future::Future<Output = T>,
	cancel: &AtomicBool,
) -> Result<T, String> {
	tokio::pin!(work);
	loop {
		if cancel.load(Ordering::Relaxed) {
			return Err(TRANSCRIPTION_CANCELLED.into());
		}
		let tick = tokio::time::sleep(std::time::Duration::from_millis(150));
		tokio::select! {
			done = &mut work => {
				if cancel.load(Ordering::Relaxed) {
					return Err(TRANSCRIPTION_CANCELLED.into());
				}
				return Ok(done);
			}
			_ = tick => {}
		}
	}
}

/// How an external transcription whose request never got an answer
/// (connection refused or dropped, timeout) starts its error. It names
/// the speech endpoint because the UI picks its advice by that text
/// (src/helpers/describeError.ts) and `commands::ai` its automatic retry.
pub(crate) const EXTERNAL_REQUEST_FAILED: &str = "external speech endpoint request failed";

/// OpenAI-compatible audio transcription endpoint
/// (whisper.cpp server, faster-whisper-server, Groq, OpenAI, ...).
/// `cancel` is polled before the request and while it is in flight - the
/// upload, the wait for the response and the read of its body - so a
/// user who cancels a stuck transcription does not wait out the timeout,
/// and a cancelled call never resolves with a transcript.
pub async fn transcribe_external(
	base_url: &str,
	api_key: &str,
	model: &str,
	wav: Vec<u8>,
	cancel: &AtomicBool,
) -> Result<String, String> {
	let base = base_url.trim_end_matches('/');
	// re-vet at use time, not only at save time: older builds and
	// hand-edited settings rows also reach this path
	crate::models::validate_endpoint_url(base)?;
	let url = if base.ends_with("/v1") {
		format!("{}/audio/transcriptions", base)
	} else {
		format!("{}/v1/audio/transcriptions", base)
	};

	let model = if model.is_empty() {
		"whisper-1".to_string()
	} else {
		model.to_string()
	};
	let part = reqwest::multipart::Part::bytes(wav)
		.file_name("audio.wav")
		.mime_str("audio/wav")
		.map_err(|e| e.to_string())?;
	let form = reqwest::multipart::Form::new()
		.text("model", model)
		.text("response_format", "json")
		.part("file", part);

	let client = shared_client()?;
	let mut request = client
		.post(url)
		.header("User-Agent", crate::models::USER_AGENT)
		.multipart(form);
	if !api_key.is_empty() {
		request = request.bearer_auth(api_key);
	}
	if cancel.load(Ordering::Relaxed) {
		return Err(TRANSCRIPTION_CANCELLED.into());
	}

	// The upload can stall (server slow, network flaky); cancel is raced
	// against it in short ticks so the user's click lands promptly.
	let response = unless_cancelled(request.send(), cancel)
		.await?
		.map_err(|e| format!("{EXTERNAL_REQUEST_FAILED}: {e}"))?;
	if !response.status().is_success() {
		return Err(format!("external STT error ({})", response.status()));
	}
	// Transcripts are at most a few MB; a cap keeps a broken endpoint from
	// streaming an unbounded "JSON" body into memory. A server can stall
	// after its headers just as well as before them, so the body read is
	// raced against cancel too.
	let body = unless_cancelled(
		crate::llm::read_body_capped(response, 4 * 1024 * 1024, 60, 120),
		cancel,
	)
	.await?;
	let value: serde_json::Value =
		serde_json::from_str(&body).map_err(|e| format!("invalid STT response: {e}"))?;
	value["text"]
		.as_str()
		.map(|s| s.to_string())
		.ok_or_else(|| "external STT returned no text".into())
}

#[cfg(test)]
mod tests {
	use super::{
		checked_resample_len, dedupe_segments, is_non_speech_annotation, is_silent, is_speech,
		resample_sinc, resample_to_16k, transcribe_external, wav_to_samples, whisper_language,
		TRANSCRIPTION_CANCELLED,
	};

	fn tone(freq: f64, rate: u32, secs: f64) -> Vec<f32> {
		let n = (f64::from(rate) * secs) as usize;
		(0..n)
			.map(|i| {
				(2.0 * std::f64::consts::PI * freq * i as f64 / f64::from(rate)).sin() as f32 * 0.5
			})
			.collect()
	}

	/// RMS over the middle half, away from the (silence-padded) edges.
	fn mid_rms(samples: &[f32]) -> f32 {
		let mid = &samples[samples.len() / 4..samples.len() * 3 / 4];
		(mid.iter().map(|s| s * s).sum::<f32>() / mid.len() as f32).sqrt()
	}

	#[test]
	fn downsampling_removes_energy_above_the_new_nyquist() {
		// 12 kHz at 48 kHz is above 16 kHz's 8 kHz Nyquist: linear
		// interpolation folded it to a loud 4 kHz alias; the band-limited
		// resampler must remove it (> 40 dB down)
		let input = tone(12_000.0, 48_000, 0.5);
		let out = resample_to_16k(input.clone(), 48_000).unwrap();
		assert!(
			mid_rms(&out) < mid_rms(&input) * 0.01,
			"aliased energy survived: {} vs input {}",
			mid_rms(&out),
			mid_rms(&input)
		);
	}

	#[test]
	fn downsampling_keeps_the_speech_band() {
		for (freq, rate) in [(300.0, 48_000), (1_000.0, 44_100), (5_000.0, 48_000)] {
			let input = tone(freq, rate, 0.5);
			let out = resample_to_16k(input.clone(), rate).unwrap();
			let gain = mid_rms(&out) / mid_rms(&input);
			assert!(
				(0.97..=1.03).contains(&gain),
				"{freq} Hz at {rate} Hz: gain {gain}"
			);
		}
	}

	#[test]
	fn sinc_resampling_has_unity_dc_gain_and_upsamples() {
		let flat = vec![0.25f32; 4_800];
		let out = resample_sinc(&flat, 48_000, 16_000, 1_600);
		assert!(out[400..1_200].iter().all(|s| (s - 0.25).abs() < 1e-4));
		// 16 kHz -> 48 kHz (the RNNoise direction) keeps a tone intact
		let input = tone(1_000.0, 16_000, 0.5);
		let up = resample_sinc(&input, 16_000, 48_000, input.len() * 3);
		let gain = mid_rms(&up) / mid_rms(&input);
		assert!((0.97..=1.03).contains(&gain), "gain {gain}");
	}

	#[tokio::test]
	async fn external_transcription_cancel_ends_a_pending_request() {
		// a server that accepts the POST and never answers
		let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
		let addr = listener.local_addr().expect("addr");
		let (release, held) = std::sync::mpsc::channel::<()>();
		std::thread::spawn(move || {
			let (_stream, _) = listener.accept().expect("accept");
			// hold the connection open until the test is done with it
			let _ = held.recv_timeout(std::time::Duration::from_secs(10));
		});

		let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
		let flipper = cancel.clone();
		std::thread::spawn(move || {
			std::thread::sleep(std::time::Duration::from_millis(250));
			flipper.store(true, std::sync::atomic::Ordering::Relaxed);
		});

		let started = std::time::Instant::now();
		let result = transcribe_external(
			&format!("http://127.0.0.1:{}", addr.port()),
			"",
			"whisper-1",
			vec![0u8; 64],
			&cancel,
		)
		.await;
		let err = result.expect_err("a cancelled transcription must not succeed");
		assert!(
			err.contains(TRANSCRIPTION_CANCELLED),
			"unexpected error: {err}"
		);
		assert!(
			started.elapsed() < std::time::Duration::from_secs(5),
			"cancel took {:?}",
			started.elapsed()
		);
		let _ = release.send(());
	}

	/// A one-connection HTTP server that reads the request and answers
	/// with `response`, then keeps the connection open until the returned
	/// sender is used or dropped.
	fn serve_once(response: &'static [u8]) -> (u16, std::sync::mpsc::Sender<()>) {
		use std::io::{Read, Write};
		let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
		let port = listener.local_addr().expect("addr").port();
		let (release, held) = std::sync::mpsc::channel::<()>();
		std::thread::spawn(move || {
			let (mut stream, _) = listener.accept().expect("accept");
			// the request is small: wait for its multipart terminator
			let mut request = Vec::new();
			let mut buf = [0u8; 4096];
			while !request.windows(4).any(|w| w == b"--\r\n") {
				match stream.read(&mut buf) {
					Ok(0) | Err(_) => break,
					Ok(n) => request.extend_from_slice(&buf[..n]),
				}
			}
			let _ = stream.write_all(response);
			let _ = stream.flush();
			let _ = held.recv_timeout(std::time::Duration::from_secs(10));
		});
		(port, release)
	}

	#[tokio::test]
	async fn external_transcription_reads_the_transcript() {
		let (port, _release) = serve_once(
			b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 17\r\nConnection: close\r\n\r\n{\"text\":\"hello\"}\n",
		);
		let cancel = std::sync::atomic::AtomicBool::new(false);
		let transcript = transcribe_external(
			&format!("http://127.0.0.1:{port}"),
			"",
			"whisper-1",
			vec![0u8; 64],
			&cancel,
		)
		.await
		.expect("transcript");
		assert_eq!(transcript, "hello");
	}

	#[tokio::test]
	async fn an_unreachable_speech_endpoint_is_named_in_the_error() {
		// a port that was just free: nothing listens on it
		let port = std::net::TcpListener::bind("127.0.0.1:0")
			.and_then(|listener| listener.local_addr())
			.expect("free port")
			.port();
		let cancel = std::sync::atomic::AtomicBool::new(false);
		let err = transcribe_external(
			&format!("http://127.0.0.1:{port}"),
			"",
			"",
			vec![0u8; 8],
			&cancel,
		)
		.await
		.expect_err("nothing listens there");
		assert!(
			err.starts_with("external speech endpoint request failed: "),
			"{err}"
		);
	}

	#[tokio::test]
	async fn external_transcription_cancel_ends_a_stalled_response_body() {
		// headers and the start of a body, then nothing: the request
		// phase is over, the body read is what hangs
		let (port, release) = serve_once(
			b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 4096\r\n\r\n{\"text\":\"hel",
		);
		let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
		let flipper = cancel.clone();
		std::thread::spawn(move || {
			std::thread::sleep(std::time::Duration::from_millis(400));
			flipper.store(true, std::sync::atomic::Ordering::Relaxed);
		});

		let started = std::time::Instant::now();
		let err = transcribe_external(
			&format!("http://127.0.0.1:{port}"),
			"",
			"whisper-1",
			vec![0u8; 64],
			&cancel,
		)
		.await
		.expect_err("a cancelled transcription must not succeed");
		assert!(
			err.contains(TRANSCRIPTION_CANCELLED),
			"unexpected error: {err}"
		);
		assert!(
			started.elapsed() < std::time::Duration::from_secs(5),
			"cancel waited on the body read: {:?}",
			started.elapsed()
		);
		let _ = release.send(());
	}

	#[tokio::test]
	async fn work_that_finishes_after_a_cancel_is_still_cancelled() {
		// the body arrived, but the user had already cancelled: no
		// transcript may come back
		let cancel = std::sync::atomic::AtomicBool::new(false);
		let outcome = super::unless_cancelled(
			async {
				cancel.store(true, std::sync::atomic::Ordering::Relaxed);
				"late transcript"
			},
			&cancel,
		)
		.await;
		assert_eq!(outcome, Err(TRANSCRIPTION_CANCELLED.to_string()));
		let cancel = std::sync::atomic::AtomicBool::new(false);
		assert_eq!(super::unless_cancelled(async { 7 }, &cancel).await, Ok(7));
	}

	#[tokio::test]
	async fn external_transcription_stops_before_a_pre_cancelled_request() {
		// nothing listens on this port: the pre-check must fire first
		let cancel = std::sync::atomic::AtomicBool::new(true);
		let err = transcribe_external("http://127.0.0.1:1", "", "", vec![0u8; 8], &cancel)
			.await
			.expect_err("a pre-cancelled transcription must not be sent");
		assert!(
			err.contains(TRANSCRIPTION_CANCELLED),
			"unexpected error: {err}"
		);
	}

	#[test]
	fn the_cancel_token_is_released_with_the_whisper_params() {
		// every whisper run hands its cancel token to the abort callback;
		// the (vendored) bindings used to leak that closure, and with it
		// one token allocation per recording, for the life of the process
		let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
		let mut params =
			whisper_rs::FullParams::new(whisper_rs::SamplingStrategy::Greedy { best_of: 1 });
		params.set_language(Some("en"));
		params.set_abort_callback_safe({
			let flag = std::sync::Arc::clone(&cancel);
			move || flag.load(std::sync::atomic::Ordering::Relaxed)
		});
		assert_eq!(std::sync::Arc::strong_count(&cancel), 2);
		drop(params);
		assert_eq!(
			std::sync::Arc::strong_count(&cancel),
			1,
			"the abort closure outlived its params"
		);
	}

	#[test]
	fn segments_whisper_rates_as_no_speech_are_dropped() {
		// what base.en returned for digital silence, noise, and speech
		assert!(!is_speech(" you", 0.94));
		assert!(!is_speech(" Sizzling.", 0.86));
		assert!(!is_speech(" [BLANK_AUDIO]", 0.0));
		assert!(is_speech(" I'm testing the BrainStory app.", 0.01));
		assert!(is_speech(" Yes.", 0.09));
	}

	#[test]
	fn near_digital_silence_is_detected_by_rms() {
		// full-scale signal is loud
		assert!(!is_silent(&[0.5, -0.5, 0.5]));
		// quiet but real speech (-40 dBFS) passes
		assert!(!is_silent(&[0.01; 1000]));
		// -60 dBFS: effectively silence
		assert!(is_silent(&[0.001; 1000]));
		assert!(is_silent(&[0.0; 1000]));
		assert!(is_silent(&[]));
	}

	#[test]
	fn sparse_quiet_speech_is_not_averaged_into_silence() {
		// a low-gain mic: 4 s of speech at about -42 dBFS RMS inside two
		// minutes of digital silence. Averaged over the whole recording
		// that is about -57 dBFS - under the gate - yet it is speech
		let mut samples = vec![0.0f32; 120 * 16_000];
		for (i, sample) in samples[40 * 16_000..44 * 16_000].iter_mut().enumerate() {
			*sample = (i as f32 * 0.05).sin() * 0.0112;
		}
		let overall = (samples.iter().map(|s| s * s).sum::<f32>() / samples.len() as f32).sqrt();
		assert!(overall < 0.0017783, "fixture must sit under the old gate");
		assert!(
			!is_silent(&samples),
			"quiet speech between pauses was dropped"
		);
		// the same two minutes at a noise floor of -60 dBFS stay silent
		assert!(is_silent(&vec![0.001f32; 120 * 16_000]));
		// one bumped-cable click in silence is not a sound either
		let mut click = vec![0.0f32; 16_000];
		click[8_000] = 0.05;
		assert!(is_silent(&click));
	}

	#[test]
	fn known_hallucinations_are_dropped_only_when_whisper_is_unsure() {
		// the classic leaks, with whisper itself rating them mostly
		// not-speech (0.3-0.6): dropped
		assert!(!is_speech(" Thank you.", 0.4));
		assert!(!is_speech("Thanks for watching.", 0.5));
		assert!(!is_speech(" Subtitles by the Amara.org community", 0.45));
		assert!(!is_speech(" you", 0.35));
		// the same words said FOR REAL (whisper is confident): kept
		assert!(is_speech(" Thank you.", 0.02));
		assert!(is_speech(" You know what I mean?", 0.05));
		// a phrase containing, not equal to, a hallucination: kept
		assert!(is_speech(" Thank you for having me on the podcast", 0.05));
	}

	#[test]
	fn repeated_segments_collapse() {
		assert_eq!(
			dedupe_segments(&[" you know", " you know", " what I mean"]),
			"you know what I mean"
		);
		// case/whitespace-insensitive immediate repeats collapse
		assert_eq!(dedupe_segments(&[" Yes.", "yes.", "  Yes."]), "Yes.");
		// a repeat after other text in between is real and stays
		assert_eq!(
			dedupe_segments(&[" so yes.", " maybe.", "yes."]),
			"so yes. maybe. yes."
		);
		assert_eq!(dedupe_segments(&[]), "");
	}

	#[test]
	fn whisper_non_speech_annotations_are_dropped() {
		for segment in [
			" [BLANK_AUDIO]",
			"[MUSIC]",
			" (wind blowing)",
			"[ Silence ]\n",
		] {
			assert!(is_non_speech_annotation(segment), "{segment:?}");
		}
		for segment in [
			" I'm testing the app",
			" [laughs] that was fun",
			" it costs (about) ten",
			" (a) and (b)",
			"[]",
			"",
		] {
			assert!(!is_non_speech_annotation(segment), "{segment:?}");
		}
	}

	#[test]
	fn whisper_language_uses_the_primary_subtag() {
		let f = |locale| whisper_language(locale, false);
		assert_eq!(f("de-DE"), "de");
		assert_eq!(f("en-US"), "en");
		assert_eq!(f("zh_Hans"), "zh");
		assert_eq!(f("fr"), "fr");
		assert_eq!(f("-FR"), "fr");
		assert_eq!(f("PT-br"), "pt");
	}

	#[test]
	fn whisper_language_maps_aliases_and_auto_detects_the_unknown() {
		let f = |locale| whisper_language(locale, false);
		// BCP-47 codes whisper spells differently
		assert_eq!(f("nb-NO"), "no", "Norwegian Bokmal");
		assert_eq!(f("fil-PH"), "tl", "Filipino");
		assert_eq!(f("iw-IL"), "he", "deprecated Hebrew code");
		assert_eq!(f("in-ID"), "id", "deprecated Indonesian code");
		assert_eq!(f("ji"), "yi", "deprecated Yiddish code");
		// whisper's table spells Javanese with the deprecated code
		assert_eq!(f("jv-ID"), "jw", "Javanese");
		assert_eq!(f("jw-ID"), "jw", "Javanese, deprecated code");
		// every alias target must be a language whisper knows, or the
		// alias silently turns the user's choice into auto-detection
		for (alias, target) in [
			("nb", "no"),
			("fil", "tl"),
			("iw", "he"),
			("in", "id"),
			("ji", "yi"),
			("jv", "jw"),
		] {
			assert!(
				whisper_rs::get_lang_id(target).is_some(),
				"{alias} maps to {target}, which whisper does not know"
			);
			assert_eq!(f(alias), target);
		}
		// codes whisper does not know must not reach it (whisper.cpp
		// rejects an unknown language and the transcription fails):
		// fall back to auto-detection instead
		assert_eq!(f("tlh-QO"), "auto", "Klingon is not in whisper's table");
		assert_eq!(f("xx-YY"), "auto");
		assert_eq!(f(""), "auto");
		assert_eq!(f("german"), "auto", "a full name is not a subtag");
		// English-only models stay pinned to English whatever the locale
		assert_eq!(whisper_language("de-DE", true), "en");
		assert_eq!(whisper_language("xx-YY", true), "en");
	}

	fn wav_bytes(spec: hound::WavSpec, samples: &[i16]) -> Vec<u8> {
		let mut cursor = std::io::Cursor::new(Vec::new());
		{
			let mut writer = hound::WavWriter::new(&mut cursor, spec).expect("writer");
			for &s in samples {
				writer.write_sample(s).expect("write");
			}
		}
		cursor.into_inner()
	}

	fn mono_spec(rate: u32, channels: u16) -> hound::WavSpec {
		hound::WavSpec {
			channels,
			sample_rate: rate,
			bits_per_sample: 16,
			sample_format: hound::SampleFormat::Int,
		}
	}

	#[test]
	fn decodes_mono_16k() {
		let bytes = wav_bytes(mono_spec(16_000, 1), &[0, 16384, -16384, 32767]);
		let samples = wav_to_samples(&bytes).expect("decode");
		assert_eq!(samples.len(), 4);
		assert!((samples[1] - 0.5).abs() < 1e-3);
		assert!((samples[2] + 0.5).abs() < 1e-3);
	}

	#[test]
	fn folds_stereo_to_mono() {
		// L=32767, R=-32767 -> average 0
		let bytes = wav_bytes(mono_spec(16_000, 2), &[32767, -32767, 16384, 16384]);
		let samples = wav_to_samples(&bytes).expect("decode");
		assert_eq!(samples.len(), 2);
		assert!(samples[0].abs() < 1e-4);
		assert!((samples[1] - 0.5).abs() < 1e-3);
	}

	#[test]
	fn resamples_44k1_to_16k() {
		let ones = vec![1000i16; 44_100]; // one second
		let bytes = wav_bytes(mono_spec(44_100, 1), &ones);
		let samples = wav_to_samples(&bytes).expect("decode");
		// one second at 16 kHz
		assert!(
			(15_800..=16_200).contains(&samples.len()),
			"got {} samples",
			samples.len()
		);
	}

	#[test]
	fn rejects_garbage_bytes() {
		assert!(wav_to_samples(b"not a wav file at all").is_err());
		assert!(wav_to_samples(&[]).is_err());
	}

	#[test]
	fn rejects_zero_channels() {
		let bytes = wav_bytes(mono_spec(16_000, 1), &[0, 0]);
		// hand-patch the channel field to 0 in the fmt chunk (byte 22)
		let mut patched = bytes.clone();
		patched[22] = 0;
		assert!(wav_to_samples(&patched).is_err());
	}

	#[test]
	fn rejects_empty_audio() {
		let bytes = wav_bytes(mono_spec(16_000, 1), &[]);
		assert!(wav_to_samples(&bytes).is_err());
	}

	#[test]
	fn resample_passthrough_and_errors() {
		let mono = vec![1.0f32, 2.0, 3.0];
		assert_eq!(resample_to_16k(mono.clone(), 16_000).unwrap(), mono);
		assert!(resample_to_16k(mono.clone(), 0).is_err());
		// upsampling in frequency terms (8k -> 16k) doubles the length
		let up = resample_to_16k(vec![0.0f32, 1.0], 8_000).unwrap();
		assert_eq!(up.len(), 4);
	}

	#[test]
	fn rejects_pathological_wav_sample_rates_before_allocating() {
		// A WAV announcing 1 Hz turns every input sample into 16_000
		// output samples: 64 samples resample to a million. The rate
		// must be rejected before any resample allocation.
		let bytes = wav_bytes(mono_spec(1, 1), &[0i16; 64]);
		match wav_to_samples(&bytes) {
			Err(e) => assert!(e.contains("sample rate"), "{e}"),
			Ok(samples) => panic!(
				"rate-1 WAV accepted: {} output samples from 64 input (output length = input * 16000, unbounded)",
				samples.len()
			),
		}
		// below-minimum but nonzero rate: same rejection
		let bytes = wav_bytes(mono_spec(500, 1), &[0i16; 1_000]);
		match wav_to_samples(&bytes) {
			Err(e) => assert!(e.contains("sample rate"), "{e}"),
			Ok(samples) => panic!(
				"rate-500 WAV accepted: {} output samples from 1_000 input",
				samples.len()
			),
		}
	}

	#[test]
	fn rejects_zero_sample_rate_wav() {
		// patch the fmt chunk consistently (rate AND byte rate, which
		// hound cross-checks) so the zero reaches our validation
		let mut bytes = wav_bytes(mono_spec(16_000, 1), &[0, 0]);
		bytes[24..28].copy_from_slice(&0u32.to_le_bytes());
		bytes[28..32].copy_from_slice(&0u32.to_le_bytes());
		match wav_to_samples(&bytes) {
			Err(e) => assert!(e.contains("zero sample rate"), "{e}"),
			Ok(samples) => panic!("zero-rate WAV accepted: {} samples", samples.len()),
		}
	}

	#[test]
	fn resample_bound_is_exactly_300_seconds() {
		// exactly at the cap passes...
		let at_bound = resample_to_16k(vec![0.0; 300_000], 1_000).expect("300 s at 1 kHz");
		assert_eq!(at_bound.len(), 4_800_000);
		// ...one sample more is rejected before allocating
		match resample_to_16k(vec![0.0; 300_001], 1_000) {
			Err(e) => assert!(e.contains("too long"), "{e}"),
			Ok(out) => panic!(
				"over-bound resample accepted: {} output samples (300_001 * 16000 / 1000, unbounded)",
				out.len()
			),
		}
	}

	#[test]
	fn decodes_common_rates_8k_16k_44k1_48k() {
		for rate in [8_000u32, 16_000, 44_100, 48_000] {
			let bytes = wav_bytes(mono_spec(rate, 1), &vec![0i16; rate as usize]);
			let samples = wav_to_samples(&bytes).unwrap_or_else(|e| panic!("{rate} Hz: {e}"));
			assert!(
				(15_800..=16_200).contains(&samples.len()),
				"{rate} Hz decoded to {} samples",
				samples.len()
			);
		}
	}

	#[test]
	fn folds_stereo_to_mono_at_48k_before_resampling() {
		let mut frames = Vec::new();
		for _ in 0..6 {
			frames.extend_from_slice(&[16384, -16384]); // L/R cancel
		}
		let bytes = wav_bytes(mono_spec(48_000, 2), &frames);
		let samples = wav_to_samples(&bytes).expect("decode");
		assert_eq!(
			samples.len(),
			2,
			"6 frames at 48 kHz -> 2 samples at 16 kHz"
		);
		assert!(samples.iter().all(|s| s.abs() < 1e-3), "{samples:?}");
	}

	#[test]
	fn checked_resample_len_accepts_the_documented_rate_range() {
		// one second at any supported rate resamples to 16_000 samples
		for rate in [1_000u32, 8_000, 16_000, 44_100, 48_000, 192_000] {
			assert_eq!(
				checked_resample_len(rate as usize, rate).unwrap(),
				16_000,
				"{rate} Hz"
			);
		}
	}

	#[test]
	fn checked_resample_len_rejects_zero_and_out_of_range_rates() {
		for rate in [0, 1, 500, 999, 193_000, 1_000_000, u32::MAX] {
			assert!(
				checked_resample_len(1_000, rate).is_err(),
				"{rate} Hz accepted"
			);
		}
	}

	#[test]
	fn checked_resample_len_allows_exactly_300s_and_rejects_one_sample_more() {
		for (rate, at_bound) in [
			(1_000u32, 300_000usize),
			(16_000, 4_800_000),
			(44_100, 13_230_000),
			(48_000, 14_400_000),
			(192_000, 57_600_000),
		] {
			assert_eq!(
				checked_resample_len(at_bound, rate).unwrap(),
				4_800_000,
				"{rate} Hz at bound"
			);
			assert!(
				checked_resample_len(at_bound + 1, rate).is_err(),
				"{rate} Hz one over accepted"
			);
		}
	}

	#[test]
	fn checked_resample_len_floors_the_output_length() {
		assert_eq!(checked_resample_len(1, 48_000).unwrap(), 0);
		assert_eq!(checked_resample_len(3, 48_000).unwrap(), 1);
		assert_eq!(checked_resample_len(22_050, 44_100).unwrap(), 8_000);
		// upsampling in frequency terms (8k -> 16k) doubles
		assert_eq!(checked_resample_len(4_000, 8_000).unwrap(), 8_000);
		// the resampler allocates exactly the computed length
		assert_eq!(
			resample_to_16k(vec![0.0; 22_050], 44_100).unwrap().len(),
			checked_resample_len(22_050, 44_100).unwrap()
		);
	}

	#[test]
	fn checked_resample_len_survives_huge_sample_counts_without_overflow() {
		for (samples, rate) in [
			(usize::MAX, 1_000u32),
			(usize::MAX, 16_000),
			(usize::MAX, 192_000),
			(usize::MAX / 2, 44_100),
			(u32::MAX as usize, 48_000),
		] {
			assert!(
				checked_resample_len(samples, rate).is_err(),
				"{samples} samples at {rate} Hz not rejected"
			);
		}
	}
}

#[cfg(test)]
mod wav_depth_tests {
	use super::wav_to_samples;

	type CursorWavWriter<'a> = hound::WavWriter<&'a mut std::io::Cursor<Vec<u8>>>;

	fn wav_bytes(spec: hound::WavSpec, write_samples: &dyn Fn(&mut CursorWavWriter)) -> Vec<u8> {
		let mut cursor = std::io::Cursor::new(Vec::new());
		{
			let mut writer = hound::WavWriter::new(&mut cursor, spec).expect("writer");
			write_samples(&mut writer);
		}
		cursor.into_inner()
	}

	#[test]
	fn decodes_24_and_32bit_and_float_wavs() {
		// 24-bit int: full-scale positive reads as ~1.0
		let spec = hound::WavSpec {
			channels: 1,
			sample_rate: 16_000,
			bits_per_sample: 24,
			sample_format: hound::SampleFormat::Int,
		};
		let bytes = wav_bytes(spec, &|w| {
			w.write_sample(8_388_607i32).unwrap(); // 2^23 - 1
			w.write_sample(-8_388_608i32).unwrap();
		});
		let samples = wav_to_samples(&bytes).expect("decode 24-bit");
		assert!(
			(samples[0] - 1.0).abs() < 1e-4,
			"24-bit full scale: {}",
			samples[0]
		);
		assert!(
			(samples[1] + 1.0).abs() < 1e-4,
			"24-bit negative full scale: {}",
			samples[1]
		);

		// 32-bit int
		let spec = hound::WavSpec {
			channels: 1,
			sample_rate: 16_000,
			bits_per_sample: 32,
			sample_format: hound::SampleFormat::Int,
		};
		let bytes = wav_bytes(spec, &|w| {
			w.write_sample(1_073_741_823i32).unwrap();
		});
		let samples = wav_to_samples(&bytes).expect("decode 32-bit");
		assert!(
			(samples[0] - 0.5).abs() < 1e-6,
			"32-bit half scale: {}",
			samples[0]
		);

		// 32-bit float
		let spec = hound::WavSpec {
			channels: 1,
			sample_rate: 16_000,
			bits_per_sample: 32,
			sample_format: hound::SampleFormat::Float,
		};
		let bytes = wav_bytes(spec, &|w| {
			w.write_sample(0.25f32).unwrap();
			w.write_sample(-0.75f32).unwrap();
		});
		let samples = wav_to_samples(&bytes).expect("decode float");
		assert_eq!(samples, vec![0.25, -0.75]);
	}
}
