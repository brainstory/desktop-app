//! The verified streaming download: resume-aware transfer with stall,
//! deadline and cancellation handling, plus staging-file hygiene.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use super::super::catalog::{ModelSpec, LLM_MODELS, STT_MODELS};
use super::USER_AGENT;

/// How long a resumable `.part` is kept around waiting for its download
/// to be retried before the startup sweep reclaims the disk space.
const PART_MAX_AGE: std::time::Duration = std::time::Duration::from_secs(7 * 24 * 60 * 60);

/// One HTTP client for every model download (the same shape as the
/// shared clients in llm/external.rs and stt.rs): a client per transfer
/// threw away its connection pool, and a resume or a companion file
/// right after a finished download re-handshakes TCP + TLS for nothing.
fn shared_client() -> Result<reqwest::Client, String> {
	static CLIENT: std::sync::OnceLock<reqwest::Client> = std::sync::OnceLock::new();
	if let Some(client) = CLIENT.get() {
		return Ok(client.clone());
	}
	let client = reqwest::Client::builder()
		.connect_timeout(std::time::Duration::from_secs(15))
		// never let a redirect downgrade the token-bearing transfer to
		// plaintext http on a remote host
		.redirect(crate::models::hardened_redirect_policy())
		.build()
		.map_err(|e| format!("failed to build HTTP client: {e}"))?;
	Ok(CLIENT.get_or_init(|| client).clone())
}

/// The suffix of this app's staging files. App-specific on purpose: the
/// hub cache is shared, and a bare `<sha>.part` (or `<sha>.sync.part`)
/// in a repo's `blobs/` is exactly what the hf-hub crate stages its own
/// downloads to - sharing that name meant two writers on one file, and
/// a cleanup that could not tell its junk from another tool's transfer.
const PART_SUFFIX: &str = ".brainstory.part";

/// What builds before [`PART_SUFFIX`] staged to: `<sha>.part`.
const LEGACY_PART_SUFFIX: &str = ".part";

/// A legacy-named `<pinned sha>.part` is adopted (renamed to this
/// app's staging name, so the next download resumes it) only once
/// nothing has written to it for this long: a file still growing is
/// another tool's transfer in flight, not a leftover of an older build.
const LEGACY_PART_IDLE: std::time::Duration = std::time::Duration::from_secs(2 * 60);

/// Startup cleanup of `.part` staging files. Downloads resume from a
/// staging file across restarts, so only files that can never be
/// resumed go:
/// - in the legacy app models dir, every `.part` (downloads no longer
///   stage there; leftovers are interrupted migration copies, which
///   restart from scratch anyway);
/// - in the blobs dir of a catalog repo, one of THIS APP'S staging
///   files (`<sha>.brainstory.part`) that is not for a pinned catalog
///   file, is longer than that file, or has not been touched for
///   [`PART_MAX_AGE`]. A staging file as long as the model is a
///   finished transfer that was never renamed (a pause or a quit at
///   the last byte): the next download verifies and publishes it.
///
/// A `<pinned sha>.part` is what older builds staged to and is carried
/// over (see [`LEGACY_PART_IDLE`]) or, once abandoned for
/// [`PART_MAX_AGE`], reclaimed. Every other `.part` in a catalog repo,
/// and every repo that is not in the catalog, belongs to other
/// HuggingFace tools sharing the cache and is never touched.
pub fn sweep_stale_part_files(models_dir: &Path, cache_dir: &Path) {
	let is_part = |path: &Path| path.extension().map(|e| e == "part").unwrap_or(false);
	let remove = |path: &Path| {
		log::warn!("removing leftover partial download {}", path.display());
		if let Err(e) = std::fs::remove_file(path) {
			log::warn!("could not remove {}: {e}", path.display());
		}
	};
	for entry in std::fs::read_dir(models_dir)
		.into_iter()
		.flatten()
		.flatten()
	{
		if is_part(&entry.path()) {
			remove(&entry.path());
		}
	}

	// main files and the companion files of multi-file models alike
	let owned: Vec<ModelSpec> = LLM_MODELS
		.iter()
		.chain(STT_MODELS.iter())
		.flat_map(ModelSpec::all_file_specs)
		.collect();
	let specs: Vec<&ModelSpec> = owned.iter().collect();
	let mut repos: Vec<&str> = specs.iter().map(|s| s.repo).collect();
	repos.sort_unstable();
	repos.dedup();
	for repo in repos {
		let blobs = cache_dir
			.join(format!("models--{}", repo.replace('/', "--")))
			.join("blobs");
		for entry in std::fs::read_dir(&blobs).into_iter().flatten().flatten() {
			let path = entry.path();
			let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
				continue;
			};
			let pinned = |stem: &str| specs.iter().find(|s| s.repo == repo && s.sha256 == stem);
			let meta = entry.metadata().ok();
			let len = meta.as_ref().map(|m| m.len());
			let age = meta
				.and_then(|m| m.modified().ok())
				.and_then(|t| t.elapsed().ok());
			if let Some(stem) = name.strip_suffix(PART_SUFFIX) {
				let Some(spec) = pinned(stem) else {
					// ours, under a hash no catalog entry pins any more
					remove(&path);
					continue;
				};
				let resumable = len.is_some_and(|len| len <= spec.size_bytes);
				let fresh = age.is_some_and(|age| age < PART_MAX_AGE);
				if resumable && fresh {
					log::info!("keeping partial download of {} for a resume", spec.id);
				} else {
					remove(&path);
				}
			} else if let Some(stem) = name.strip_suffix(LEGACY_PART_SUFFIX) {
				// not a pinned file: never this app's, at any age
				let Some(spec) = pinned(stem) else {
					continue;
				};
				let Some(age) = age else {
					continue;
				};
				let current = part_path(&blobs.join(spec.sha256));
				if age >= PART_MAX_AGE {
					remove(&path);
				} else if age >= LEGACY_PART_IDLE
					&& len.is_some_and(|len| len <= spec.size_bytes)
					&& !current.exists()
				{
					match std::fs::rename(&path, &current) {
						Ok(()) => log::info!(
							"carried the partial download of {} over to its new staging name",
							spec.id
						),
						Err(e) => log::warn!("could not adopt {}: {e}", path.display()),
					}
				}
				// else: written to moments ago - possibly another tool's
				// transfer in flight; leave it alone
			}
		}
	}
}

/// The staging path for a download destination: `<file>.brainstory.part`
/// appended to the full name (with_extension would collapse `x.bin` and
/// `x.gguf` to the same staging file). See [`PART_SUFFIX`] for why the
/// name is app-specific.
pub fn part_path(dest: &Path) -> PathBuf {
	let mut name = dest.as_os_str().to_os_string();
	name.push(PART_SUFFIX);
	PathBuf::from(name)
}

/// Remove a model's staged `.part` download, if one exists: the delete
/// flow calls this so a paused or interrupted transfer leaves nothing
/// behind.
pub fn remove_staged_part(base_file: &Path) -> Result<bool, String> {
	let part = part_path(base_file);
	if part.is_file() {
		std::fs::remove_file(&part).map_err(|e| e.to_string())?;
		return Ok(true);
	}
	Ok(false)
}

/// Parse a `Content-Range: bytes <start>-<end>/<total|*>` header into
/// `(start, end, total)`, with `total` None for `*` (unknown). None
/// when the header is missing or malformed: wrong unit, unparsable
/// numbers, `end < start`, or a declared total that cannot cover `end`.
fn parse_content_range(header: Option<&str>) -> Option<(u64, u64, Option<u64>)> {
	let header = header?.trim();
	let (unit, spec) = header.split_once(' ')?;
	if !unit.trim().eq_ignore_ascii_case("bytes") {
		return None;
	}
	let (range, total) = spec.trim().split_once('/')?;
	let total = match total.trim() {
		"*" => None,
		digits => Some(digits.parse::<u64>().ok()?),
	};
	let (start, end) = range.trim().split_once('-')?;
	let start = start.trim().parse::<u64>().ok()?;
	let end = end.trim().parse::<u64>().ok()?;
	if end < start || total.is_some_and(|t| t <= end) {
		return None;
	}
	Some((start, end, total))
}

/// Why a streaming download stopped, and whether the staged bytes are
/// still a valid prefix worth resuming from.
enum StreamFailure {
	/// Transient (stall, dropped connection, early end of stream): the
	/// `.part` holds a correct prefix and is kept for a Range resume -
	/// even across an app restart.
	Resumable(String),
	/// Cancelled by the user, corrupt, oversized or unwritable: the
	/// staged bytes are worthless (or unwanted) and are removed.
	Discard(String),
}

/// True when a write failed because the volume ran out of space: the
/// staged `.part` is a valid prefix (ENOSPC never corrupts what already
/// landed), so the download stays resumable once space is freed instead
/// of discarding hours of progress. libc's ENOSPC (28 on unix) covers
/// every desktop platform's errno numbering in practice.
fn is_out_of_space(e: &std::io::Error) -> bool {
	#[cfg(unix)]
	const ENOSPC: i32 = libc::ENOSPC;
	#[cfg(windows)]
	const ENOSPC: i32 = 112; // ERROR_DISK_FULL
	e.raw_os_error() == Some(ENOSPC)
}

/// The exact error a user-initiated cancel produces. Callers that want to
/// distinguish "the user cancelled" from a real failure compare against
/// this (the UI shows no error for a cancel).
pub const DOWNLOAD_CANCELLED: &str = "download cancelled";

/// The error a user-paused download produces. Deliberately distinct from
/// a cancel: the staged `.part` survives, so resuming continues where the
/// transfer stopped instead of restarting from zero.
pub const DOWNLOAD_PAUSED: &str = "download paused";

/// For callers (and tests) that only ever cancel: a pause token that is
/// never set.
pub(super) static NEVER_PAUSED: AtomicBool = AtomicBool::new(false);

/// The running total after one more chunk arrives, or None when the
/// counter would wrap (checked arithmetic: a server lying with huge
/// chunked sizes cannot overflow the byte count into a bogus small
/// total that slips past the size checks).
fn checked_next_total(downloaded: u64, chunk_len: u64) -> Option<u64> {
	downloaded.checked_add(chunk_len)
}

/// Deadline configuration for the download transport. Production runs
/// [`Timeouts::PRODUCTION`]; tests inject tiny values so deadline and
/// cancellation paths run in milliseconds instead of 30/60 seconds.
///
/// There is deliberately no overall whole-download deadline: multi-GB
/// models on slow links are the supported slow-transfer policy - as
/// long as bytes keep arriving (each within `stall`), a transfer may
/// legitimately take hours.
#[derive(Clone, Copy)]
struct Timeouts {
	/// Overall bound on awaiting response headers once the request is
	/// sent: a connected server that never answers cannot pin the
	/// download (and its cancel path) forever. Firing is transient -
	/// the staged prefix survives it for a resume.
	header: std::time::Duration,
	/// A body read is stalled when not a single byte arrives for this
	/// long; the stall timer only resets on data, so cancel polling
	/// never extends it.
	stall: std::time::Duration,
	/// How often the cancel flag is polled while awaiting headers or
	/// body chunks, so a cancel lands within a fraction of a second
	/// instead of waiting out `header`/`stall`.
	cancel_poll: std::time::Duration,
}

impl Timeouts {
	const PRODUCTION: Timeouts = Timeouts {
		header: std::time::Duration::from_secs(30),
		stall: std::time::Duration::from_secs(60),
		cancel_poll: std::time::Duration::from_millis(150),
	};
}

/// How often progress is reported while bytes arrive. Time-based: a
/// slow link still moves the percentage, speed and ETA a few times a
/// second instead of once per couple of megabytes (20 s apart at
/// 100 KB/s), and a fast one cannot flood the UI with dozens of events
/// a second.
const PROGRESS_INTERVAL: std::time::Duration = std::time::Duration::from_millis(250);

/// A transport error for the user and the log: reqwest's own text is
/// only a generic phrase ("error sending request") plus the URL, with
/// the actual reason - DNS failure, refused connection, TLS, or this
/// app's own "refused a redirect to a plaintext http:// address" -
/// left in the source chain. Append the innermost cause and drop the
/// URL (it can be a long signed redirect target).
fn describe_transport_error(error: reqwest::Error) -> String {
	let error = error.without_url();
	let mut message = error.to_string();
	let mut cause: Option<String> = None;
	let mut source = std::error::Error::source(&error);
	while let Some(inner) = source {
		cause = Some(inner.to_string());
		source = inner.source();
	}
	if let Some(cause) = cause.filter(|cause| !cause.is_empty() && !message.contains(cause)) {
		message = format!("{message}: {cause}");
	}
	message
}

/// How hashing the staged bytes from disk ended.
#[derive(Debug, PartialEq, Eq)]
enum StagedHash {
	/// every staged byte went through the hasher
	Complete,
	/// the cancel token was set between two blocks
	Cancelled,
	/// the pause token was set between two blocks
	Paused,
}

/// Feed the staged file through `hasher`, checking the cancel and pause
/// tokens between 1 MiB buffered reads - one read of a local staging
/// file completes in far under a second, so a cancel lands promptly
/// without racing the read future itself (dropping an in-flight
/// tokio::fs read can discard the bytes it read while the file offset
/// still advances, corrupting the hash). `on_block` runs after each
/// block is hashed (the test seam for "a cancel stops the hashing").
async fn hash_staged_file(
	path: &Path,
	hasher: &mut sha2::Sha256,
	cancel: &AtomicBool,
	pause: &AtomicBool,
	mut on_block: impl FnMut(),
) -> Result<StagedHash, String> {
	use sha2::Digest;
	use tokio::io::AsyncReadExt;
	let mut file = tokio::fs::File::open(path)
		.await
		.map_err(|e| e.to_string())?;
	let mut buf = vec![0u8; 1024 * 1024];
	loop {
		if cancel.load(Ordering::Relaxed) {
			return Ok(StagedHash::Cancelled);
		}
		if pause.load(Ordering::Relaxed) {
			return Ok(StagedHash::Paused);
		}
		let n = file.read(&mut buf).await.map_err(|e| e.to_string())?;
		if n == 0 {
			return Ok(StagedHash::Complete);
		}
		hasher.update(&buf[..n]);
		on_block();
	}
}

/// Whether the file a download URL names is itself plain text, so a
/// `text/plain` answer is the file and not an error page.
fn url_names_a_text_file(url: &str) -> bool {
	let path = url.split(['?', '#']).next().unwrap_or(url);
	path.to_ascii_lowercase().ends_with(".txt")
}

fn hex_digest(hasher: sha2::Sha256) -> String {
	use sha2::Digest;
	hasher
		.finalize()
		.iter()
		.map(|b| format!("{b:02x}"))
		.collect()
}

/// Move a fully staged, verified file to its final name - after its
/// bytes are flushed to disk: a rename can become durable before the
/// data it names, and a power loss in that window would leave a short
/// or zero-filled blob under the pinned, content-addressed name that
/// nothing re-verifies afterwards.
async fn publish_staged(
	file: tokio::fs::File,
	tmp: &Path,
	dest: &Path,
) -> Result<(), std::io::Error> {
	file.sync_all().await?;
	drop(file);
	tokio::fs::rename(tmp, dest).await
}

/// Stream a model file to disk, reporting progress through `on_progress`
/// (percentage 0-100). Verifies the download completed fully and matches
/// the pinned sha256 before moving it into place. A transient failure
/// keeps the `.part` file so the next attempt resumes it; cancellation
/// and integrity/size failures remove it. Every wait - headers, body
/// chunks - is bounded and cancellation-aware (see [`Timeouts`]); any
/// byte that would outgrow `expected_size` is rejected before it is
/// written. This entry never pauses; use
/// [`download_model_file_with_pause`] when the transfer should be
/// resumable on request.
pub async fn download_model_file(
	url: &str,
	dest: &Path,
	expected_size: u64,
	expected_sha256: &str,
	hf_token: &str,
	cancel: &AtomicBool,
	on_progress: &mut (impl FnMut(f64) + Send),
) -> Result<(), String> {
	download_model_file_with_pause(
		url,
		dest,
		expected_size,
		expected_sha256,
		hf_token,
		cancel,
		&NEVER_PAUSED,
		on_progress,
	)
	.await
}

/// [`download_model_file`] with a pause token: setting `pause` stops the
/// transfer keeping its staged prefix (the same policy as a transient
/// failure), so a later call resumes from it. Returns [`DOWNLOAD_PAUSED`]
/// as the error in that case.
#[allow(clippy::too_many_arguments)]
pub async fn download_model_file_with_pause(
	url: &str,
	dest: &Path,
	expected_size: u64,
	expected_sha256: &str,
	hf_token: &str,
	cancel: &AtomicBool,
	pause: &AtomicBool,
	on_progress: &mut (impl FnMut(f64) + Send),
) -> Result<(), String> {
	download_with_timeouts(
		url,
		dest,
		expected_size,
		expected_sha256,
		hf_token,
		cancel,
		pause,
		on_progress,
		Timeouts::PRODUCTION,
	)
	.await
}

#[allow(clippy::too_many_arguments)]
async fn download_with_timeouts(
	url: &str,
	dest: &Path,
	expected_size: u64,
	expected_sha256: &str,
	hf_token: &str,
	cancel: &AtomicBool,
	pause: &AtomicBool,
	on_progress: &mut (impl FnMut(f64) + Send),
	timeouts: Timeouts,
) -> Result<(), String> {
	use sha2::{Digest, Sha256};

	let tmp = part_path(dest);

	let client = shared_client()?;

	// The destination already holds the pinned bytes - an earlier run
	// downloaded and verified this blob but failed afterwards (its
	// snapshot entry could not be published): nothing to transfer.
	// Without this, every retry downloaded all of it again only to
	// fail at the same later step.
	if expected_size > 0 && !expected_sha256.is_empty() {
		let already = std::fs::symlink_metadata(dest)
			.is_ok_and(|meta| meta.is_file() && meta.len() == expected_size);
		if already {
			let mut dest_hasher = Sha256::new();
			match hash_staged_file(dest, &mut dest_hasher, cancel, pause, || {}).await {
				Ok(StagedHash::Cancelled) => {
					let _ = tokio::fs::remove_file(&tmp).await;
					return Err(DOWNLOAD_CANCELLED.into());
				}
				Ok(StagedHash::Paused) => return Err(DOWNLOAD_PAUSED.into()),
				Ok(StagedHash::Complete)
					if hex_digest(dest_hasher).eq_ignore_ascii_case(expected_sha256) =>
				{
					let _ = tokio::fs::remove_file(&tmp).await;
					on_progress(100.0);
					return Ok(());
				}
				// not the pinned bytes (or unreadable): download it; the
				// final rename replaces whatever sits there
				Ok(StagedHash::Complete) | Err(_) => {}
			}
		}
	}

	// Resume support: a leftover .part from a quit mid-download can be
	// continued with a Range request instead of restarting multi-GB from
	// zero. The existing bytes are hashed while streaming them from disk,
	// so the final sha256 check still covers the whole file.
	let mut hasher = (!expected_sha256.is_empty()).then(Sha256::new);
	let mut downloaded: u64 = 0;
	let mut resume_from: u64 = 0;
	if let Ok(meta) = std::fs::metadata(&tmp) {
		resume_from = meta.len();
		// A staging file exactly as long as the model is a transfer
		// that finished but was never renamed: a pause or a dropped
		// connection after the last byte, or a quit before the rename.
		// Verify it and publish it instead of downloading every byte
		// again; only a file that fails its hash is junk.
		if expected_size > 0 && resume_from == expected_size {
			let mut staged_hasher = Sha256::new();
			let verified = if expected_sha256.is_empty() {
				true
			} else {
				match hash_staged_file(&tmp, &mut staged_hasher, cancel, pause, || {}).await? {
					StagedHash::Cancelled => {
						let _ = tokio::fs::remove_file(&tmp).await;
						return Err(DOWNLOAD_CANCELLED.into());
					}
					StagedHash::Paused => return Err(DOWNLOAD_PAUSED.into()),
					StagedHash::Complete => {
						hex_digest(staged_hasher).eq_ignore_ascii_case(expected_sha256)
					}
				}
			};
			if verified {
				// opened for writing: flushing a read-only handle is
				// refused on Windows
				let file = tokio::fs::OpenOptions::new()
					.write(true)
					.open(&tmp)
					.await
					.map_err(|e| e.to_string())?;
				publish_staged(file, &tmp, dest)
					.await
					.map_err(|e| e.to_string())?;
				log::info!(
					"published the already complete staged download of {}",
					dest.display()
				);
				on_progress(100.0);
				return Ok(());
			}
			log::warn!(
				"the complete staged download of {} failed its integrity check; starting over",
				dest.display()
			);
		}
		// Only resume when the prefix can still matter: a .part larger
		// than the expected file (or a full-length one that just failed
		// its hash) is junk.
		if expected_size > 0 && resume_from >= expected_size {
			tokio::fs::remove_file(&tmp)
				.await
				.map_err(|e| e.to_string())?;
			resume_from = 0;
		}
	} else if tmp.exists() {
		// exists but unreadable metadata: start over
		tokio::fs::remove_file(&tmp)
			.await
			.map_err(|e| e.to_string())?;
	}

	let mut request = client.get(url).header("User-Agent", USER_AGENT);
	if resume_from > 0 {
		request = request.header("Range", format!("bytes={resume_from}-"));
	}
	if !hf_token.is_empty() {
		request = request.bearer_auth(hf_token);
	}
	// Bounded, cancellation-aware header wait: a connected server that
	// withholds its response cannot pin the download forever. The send
	// future is raced with a short cancel tick; the overall deadline
	// is re-checked on every tick. A deadline firing is a transient
	// failure (the staged prefix survives it, like a dropped
	// connection), while an explicit cancel discards it like every
	// other cancel.
	let header_deadline = tokio::time::Instant::now() + timeouts.header;
	let send = request.send();
	tokio::pin!(send);
	let response = loop {
		if cancel.load(Ordering::Relaxed) {
			let _ = tokio::fs::remove_file(&tmp).await;
			return Err(DOWNLOAD_CANCELLED.into());
		}
		if pause.load(Ordering::Relaxed) {
			// paused while waiting for the server: nothing was written
			// here, and any staged prefix stays for the resume
			return Err(DOWNLOAD_PAUSED.into());
		}
		let now = tokio::time::Instant::now();
		if now >= header_deadline {
			return Err(format!(
				"download timed out waiting for the server's response ({}s) - please retry",
				timeouts.header.as_secs()
			));
		}
		let wait = timeouts.cancel_poll.min(header_deadline - now);
		match tokio::time::timeout(wait, send.as_mut()).await {
			Ok(Ok(response)) => break response,
			Ok(Err(e)) => {
				return Err(format!(
					"download request failed: {}",
					describe_transport_error(e)
				))
			}
			Err(_) => continue, // tick elapsed: re-check cancel and deadline
		}
	};
	if response.status() == reqwest::StatusCode::UNAUTHORIZED
		|| response.status() == reqwest::StatusCode::FORBIDDEN
	{
		return Err(format!(
			"download not authorized ({}) - check the HuggingFace access token in AI Models settings",
			response.status()
		));
	}
	if !response.status().is_success() {
		return Err(format!("download failed with status {}", response.status()));
	}

	// A server that ignores Range answers 200 with the full body; the
	// stale .part cannot be stitched onto it, so restart from zero.
	let resumed = response.status() == reqwest::StatusCode::PARTIAL_CONTENT;
	if resume_from > 0 && !resumed {
		// ...but only for a 200 that can BE the model. A maintenance
		// page, a proxy's block page or a mirror's HTML error served
		// with status 200 is as transient as a 5xx, and must not cost
		// the staged gigabytes: check what the headers say before the
		// prefix is touched, and fail keeping it.
		let length = response.content_length();
		if let Some(length) = length {
			if expected_size > 0 && length != expected_size {
				return Err(format!(
					"download size mismatch (server says {length} bytes, expected {expected_size}) - please retry"
				));
			}
		}
		let content_type = response
			.headers()
			.get(reqwest::header::CONTENT_TYPE)
			.and_then(|value| value.to_str().ok())
			.unwrap_or("")
			.trim()
			.to_ascii_lowercase();
		// The type only decides where the length does not: a body of
		// exactly the pinned size is taken for the model whatever a
		// mirror labels it. And one catalog file IS text (a companion
		// vocab.txt), so for it only an HTML page counts as foreign -
		// refusing its text/plain would fail every retry the same way.
		let size_confirmed = expected_size > 0 && length == Some(expected_size);
		let wants_text = url_names_a_text_file(url);
		let foreign = content_type.starts_with("text/html")
			|| (content_type.starts_with("text/") && !wants_text);
		if !size_confirmed && foreign {
			return Err(format!(
				"the server answered with a web page ({content_type}) instead of the model file - check the connection or the download mirror and retry"
			));
		}
		tokio::fs::remove_file(&tmp)
			.await
			.map_err(|e| e.to_string())?;
		resume_from = 0;
		hasher = (!expected_sha256.is_empty()).then(Sha256::new);
	}

	// Validate a 206 before a single byte is appended: the Content-Range
	// start has to equal the resume offset (or the stitched file would
	// be corrupt) and a declared total has to agree with the catalog.
	// A 206 nobody asked for (no Range was sent) is a malformed
	// response. These are bounded failures: the body is never streamed
	// and the staged bytes are discarded like any other integrity
	// failure, never appended to.
	let mut range_total: Option<u64> = None;
	if resumed {
		let header = response
			.headers()
			.get(reqwest::header::CONTENT_RANGE)
			.and_then(|value| value.to_str().ok());
		let rejection = match parse_content_range(header) {
			_ if resume_from == 0 => Some(
				"unexpected 206 Partial Content without a range request - please retry".into(),
			),
			Some((start, _, _)) if start != resume_from => Some(format!(
				"resume position mismatch (server sent bytes from {start}, expected the staged {resume_from}-byte prefix) - please retry"
			)),
			Some((_, _, total)) => {
				range_total = total;
				None
			}
			None => Some(
				"malformed Content-Range header on a 206 response - please retry".into(),
			),
		};
		if let Some(err) = rejection {
			let _ = tokio::fs::remove_file(&tmp).await;
			return Err(err);
		}
	}

	// Hash the resumed prefix from disk so the integrity check still
	// covers the complete file, and pre-seed the byte counter (see
	// [`hash_staged_file`] for how cancellation is honoured).
	if resumed {
		// Say where the transfer stands BEFORE the hashing and the
		// first new bytes: re-hashing a multi-GB prefix takes a while,
		// and without this the UI shows an indeterminate "downloading"
		// for a download that is in fact most of the way there.
		let whole = range_total.unwrap_or(expected_size);
		let resume_pct =
			(whole > 0).then(|| (resume_from as f64 / whole as f64 * 100.0).min(100.0));
		if let Some(pct) = resume_pct {
			on_progress(pct);
		}
		if let Some(h) = hasher.as_mut() {
			match hash_staged_file(&tmp, h, cancel, pause, || {}).await? {
				StagedHash::Cancelled => {
					let _ = tokio::fs::remove_file(&tmp).await;
					return Err(DOWNLOAD_CANCELLED.into());
				}
				StagedHash::Paused => return Err(DOWNLOAD_PAUSED.into()),
				StagedHash::Complete => {}
			}
			// ...and again now that bytes start to flow: the caller
			// measures speed between reports, and the hashing time
			// must not count as transfer time.
			if let Some(pct) = resume_pct {
				on_progress(pct);
			}
		}
		downloaded = resume_from;
		log::info!("resuming download at {resume_from} of {expected_size} bytes");
	} else if resume_from == 0 && tmp.exists() {
		// fresh download: the staging file must be empty/new
		tokio::fs::remove_file(&tmp)
			.await
			.map_err(|e| e.to_string())?;
	}

	// The whole-file size this response actually pins down: a 206
	// declares it in its Content-Range total (or as resume offset plus
	// the partial Content-Length), a 200 in its Content-Length. A
	// chunked body may declare none - the total is then genuinely
	// unknown and only the catalog size bounds the finished file; it
	// must not be invented (treating it as the prefix length is what
	// broke chunked resumes).
	let advertised: Option<u64> = if resumed {
		range_total.or_else(|| response.content_length().map(|len| resume_from + len))
	} else {
		response.content_length()
	};
	// Fail fast when the advertised length already contradicts the spec:
	// streaming multi-GB only to reject it at the end wastes the transfer.
	if let Some(known) = advertised {
		if known > 0 && expected_size > 0 && known != expected_size {
			if resumed {
				// the staged prefix belongs to whatever the server is
				// serving, not to the pinned file: not resumable
				let _ = tokio::fs::remove_file(&tmp).await;
			}
			return Err(format!(
				"download size mismatch (server says {known} bytes, expected {expected_size}) - please retry"
			));
		}
	}
	let total = advertised.unwrap_or(0);
	use futures_util::StreamExt;
	let mut stream = response.bytes_stream();
	let mut file = if resumed {
		tokio::fs::OpenOptions::new()
			.append(true)
			.open(&tmp)
			.await
			.map_err(|e| e.to_string())?
	} else {
		tokio::fs::File::create(&tmp)
			.await
			.map_err(|e| e.to_string())?
	};
	use tokio::io::AsyncWriteExt;

	// A transient failure keeps the staged prefix for a Range resume;
	// everything else removes it, so a retry never stitches onto junk.
	let outcome = async {
		use StreamFailure::{Discard, Resumable};
		// `downloaded` comes from the outer scope: it is pre-seeded with
		// the resumed prefix so totals and progress include it.
		// None until the first chunk: that one always reports, so a
		// transfer of unknown length shows its indeterminate state at
		// once.
		let mut last_report: Option<tokio::time::Instant> = None;
		// A read is stalled when no byte arrives for the stall timeout.
		// The timer only resets on data, so the short cancel ticks never
		// extend it; cancellation is raced with the same tick so a
		// cancel lands in well under a second instead of waiting out
		// the stall (StreamExt::next is cancel-safe - no chunk is lost
		// when the tick wins the race).
		let stall = tokio::time::sleep(timeouts.stall);
		tokio::pin!(stall);
		loop {
			if cancel.load(Ordering::Relaxed) {
				return Err(Discard(DOWNLOAD_CANCELLED.into()));
			}
			// A pause that lands after the last byte was staged is not
			// honoured: only the end of the stream is outstanding, and
			// stopping here would report "paused at 100%" for a
			// transfer that has nothing left to resume.
			let all_staged = expected_size > 0 && downloaded == expected_size;
			if pause.load(Ordering::Relaxed) && !all_staged {
				// a pause keeps the staged prefix, exactly like a
				// transient failure: the next attempt resumes from it
				return Err(Resumable(DOWNLOAD_PAUSED.into()));
			}
			let chunk = tokio::select! {
				_ = &mut stall => {
					return Err(Resumable(format!(
						"download stalled (no data for {}s) - please retry",
						timeouts.stall.as_secs()
					)))
				}
				_ = tokio::time::sleep(timeouts.cancel_poll) => continue,
				chunk = stream.next() => chunk,
			};
			stall.as_mut()
				.reset(tokio::time::Instant::now() + timeouts.stall);
			let chunk = match chunk {
				Some(Ok(c)) => c,
				Some(Err(e)) => {
					return Err(Resumable(format!(
						"download interrupted: {}",
						describe_transport_error(e)
					)))
				}
				None => break,
			};
			// The catalog size caps the staging file before each write:
			// the running total advances with checked arithmetic (a
			// lying chunked stream cannot overflow it), and any byte
			// that would take the file past `expected_size` fails and
			// discards like an integrity failure - an endless response
			// can never grow the staging file past the pinned size.
			// expected_size == 0 (no catalog bound) is only reachable
			// from local/test callers - the production call site always
			// passes a catalog spec.size_bytes > 0 - so that mode stays
			// uncapped rather than inventing a limit no shipped model
			// needs.
			let next = match checked_next_total(downloaded, chunk.len() as u64) {
				Some(next) => next,
				None => {
					return Err(Discard(
						"download byte counter overflowed - please retry".into(),
					))
				}
			};
			if expected_size > 0 && next > expected_size {
				return Err(Discard(format!(
					"download exceeded the expected size (stream passed {expected_size} bytes) - the extra data was not saved, please retry"
				)));
			}
			if let Some(hasher) = hasher.as_mut() {
				hasher.update(&chunk);
			}
			file.write_all(&chunk).await.map_err(|e| {
				if is_out_of_space(&e) {
					// the prefix on disk is fine: keep it, tell the user
					// how much to free, and let Resume continue
					Resumable(
						"not enough disk space - free some room and press Resume".into(),
					)
				} else {
					Discard(e.to_string())
				}
			})?;
			downloaded = next;
			let now = tokio::time::Instant::now();
			let due = last_report.is_none_or(|at| now.duration_since(at) >= PROGRESS_INTERVAL);
			if due || downloaded == total {
				last_report = Some(now);
				let pct = if total > 0 {
					(downloaded as f64 / total as f64) * 100.0
				} else {
					// Content-length unknown (chunked transfer): report the
					// indeterminate sentinel; the UI shows a busy bar.
					-1.0
				};
				on_progress(pct);
			}
		}
		file.flush().await.map_err(|e| {
			if is_out_of_space(&e) {
				Resumable("not enough disk space - free some room and press Resume".into())
			} else {
				Discard(e.to_string())
			}
		})?;
		// The stream can end "cleanly" mid-body; only a full-length file is
		// a valid model, anything else fails to load with cryptic errors.
		// A short file is a resumable prefix; a long one is junk.
		let short_or_junk = |message: String, limit: u64| {
			if downloaded < limit {
				Resumable(message)
			} else {
				Discard(message)
			}
		};
		if total > 0 && downloaded != total {
			return Err(short_or_junk(
				format!("download incomplete (got {downloaded} of {total} bytes) - please retry"),
				total,
			));
		}
		if expected_size > 0 && downloaded != expected_size {
			return Err(short_or_junk(
				format!(
					"download size mismatch (got {downloaded} bytes, expected {expected_size}) - please retry"
				),
				expected_size,
			));
		}
		if let Some(hasher) = hasher.take() {
			let actual = hex_digest(hasher);
			if !actual.eq_ignore_ascii_case(expected_sha256) {
				return Err(Discard(format!(
					"download failed its integrity check (sha256 {actual}) - the file was corrupted in transit or changed upstream; please retry"
				)));
			}
		}
		Ok(())
	}
	.await;

	match outcome {
		Ok(()) => {
			// A failure here keeps the verified staging file: the next
			// attempt finds it complete, re-verifies and publishes it.
			publish_staged(file, &tmp, dest)
				.await
				.map_err(|e| e.to_string())?;
			Ok(())
		}
		Err(StreamFailure::Resumable(e)) => {
			// tokio finishes file writes in the background: flush so the
			// kept prefix is really on disk before anyone resumes from it
			if let Err(flush_err) = file.flush().await {
				log::warn!("could not flush the partial download: {flush_err}");
			}
			drop(file);
			log::info!(
				"keeping {} bytes of {} for a resume: {e}",
				downloaded_on_disk(&tmp),
				dest.display()
			);
			Err(e)
		}
		Err(StreamFailure::Discard(e)) => {
			drop(file);
			let _ = tokio::fs::remove_file(&tmp).await;
			Err(e)
		}
	}
}

fn downloaded_on_disk(path: &Path) -> u64 {
	std::fs::metadata(path).map(|m| m.len()).unwrap_or(0)
}

#[cfg(test)]
mod download_tests {
	use super::download_model_file;
	use sha2::{Digest, Sha256};
	use std::io::{Read, Write};
	use std::sync::atomic::AtomicBool;
	use std::sync::Arc;

	/// Loopback HTTP server that hands the request head to a callback so
	/// tests can inspect headers, then serves a canned response.
	fn serve_inspecting(respond: impl FnOnce(&str) -> Vec<u8> + Send + 'static) -> String {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
		let addr = listener.local_addr().expect("addr");
		std::thread::spawn(move || {
			if let Ok((mut sock, _)) = listener.accept() {
				// read just the request head (until \r\n\r\n); never read
				// to EOF - pooled clients keep the connection open
				let mut request = String::new();
				loop {
					let mut byte = [0u8; 1];
					if sock.read(&mut byte).unwrap_or(0) == 0 {
						break;
					}
					request.push(byte[0] as char);
					if request.ends_with("\r\n\r\n") {
						break;
					}
				}
				let response = respond(&request);
				let _ = sock.write_all(&response);
				let _ = sock.flush();
				std::thread::sleep(std::time::Duration::from_millis(300));
			}
		});
		format!("http://{addr}/model.bin")
	}

	fn sha256_hex(bytes: &[u8]) -> String {
		Sha256::digest(bytes)
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect()
	}

	/// A download destination in its own temp dir (removed on drop).
	fn dest(tag: &str) -> (std::path::PathBuf, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("tempdir");
		(dir.path().join(format!("{tag}.bin")), dir)
	}

	#[tokio::test]
	async fn download_sends_bearer_token_when_configured() {
		let body = vec![1u8; 100];
		let digest = sha256_hex(&body);
		let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
		let seen_writer = seen.clone();
		let url = serve_inspecting(move |request| {
			*seen_writer.lock().unwrap() = request.to_string();
			format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
				.into_bytes()
				.into_iter()
				.chain(body.clone())
				.collect()
		});
		let (dest, _dir) = dest("auth");
		let cancel = Arc::new(AtomicBool::new(false));
		download_model_file(
			&url,
			&dest,
			100,
			&digest,
			"hf_token_123",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect("download ok");
		let request = seen.lock().unwrap().clone();
		assert!(
			request
				.to_lowercase()
				.contains("authorization: bearer hf_token_123"),
			"bearer token sent: {request}"
		);
	}

	#[tokio::test]
	async fn download_omits_bearer_header_when_empty() {
		let body = vec![2u8; 50];
		let digest = sha256_hex(&body);
		let seen = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
		let seen_writer = seen.clone();
		let url = serve_inspecting(move |request| {
			*seen_writer.lock().unwrap() = request.to_string();
			format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
				.into_bytes()
				.into_iter()
				.chain(body.clone())
				.collect()
		});
		let (dest, _dir) = dest("anon");
		let cancel = Arc::new(AtomicBool::new(false));
		download_model_file(&url, &dest, 50, &digest, "", &cancel, &mut |_| {})
			.await
			.expect("download ok");
		let request = seen.lock().unwrap().clone();
		assert!(
			!request.to_lowercase().contains("authorization:"),
			"no auth header for anonymous download: {request}"
		);
	}

	#[tokio::test]
	async fn download_reports_indeterminate_progress_without_content_length() {
		// the digest is computed before the body moves into the server
		// closure
		let body = vec![3u8; 3_000_000];
		let digest = sha256_hex(&body);
		// chunked transfer, no Content-Length
		let url = serve_inspecting(move |_| {
			let mut out = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
			for chunk in body.chunks(1_000_000) {
				out.extend_from_slice(format!("{:x}\r\n", chunk.len()).as_bytes());
				out.extend_from_slice(chunk);
				out.extend_from_slice(b"\r\n");
			}
			out.extend_from_slice(b"0\r\n\r\n");
			out
		});
		let (dest, _dir) = dest("indeterminate");
		let cancel = Arc::new(AtomicBool::new(false));
		let mut progress = Vec::new();
		download_model_file(&url, &dest, 3_000_000, &digest, "", &cancel, &mut |p| {
			progress.push(p)
		})
		.await
		.expect("download ok");
		assert!(
			progress.iter().any(|p| *p < 0.0),
			"indeterminate sentinel reported when the total is unknown: {progress:?}"
		);
	}

	#[tokio::test]
	async fn download_fails_fast_when_content_length_differs_from_spec() {
		let body = vec![4u8; 500];
		let url = serve_inspecting(move |_| {
			// server promises 500 bytes but the spec says 1000: the
			// mismatch must be caught from the headers, not after the body
			format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len())
				.into_bytes()
				.into_iter()
				.chain(body.clone())
				.collect()
		});
		let (dest, _dir) = dest("failfast");
		let cancel = Arc::new(AtomicBool::new(false));
		let err = download_model_file(
			&url,
			&dest,
			1000,
			&sha256_hex(&[4u8; 500]),
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("must fail");
		assert!(
			err.contains("server says 500 bytes, expected 1000"),
			"unexpected error: {err}"
		);
		assert!(!dest.exists(), "no file on early rejection");
	}
}
#[cfg(test)]
mod resume_tests {
	use super::{download_model_file, part_path};
	use sha2::{Digest, Sha256};
	use std::io::{Read, Write};
	use std::sync::atomic::AtomicBool;
	use std::sync::Arc;

	fn sha256_hex(bytes: &[u8]) -> String {
		Sha256::digest(bytes)
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect()
	}

	/// Serve the body honoring a Range request (like HuggingFace does).
	fn serve_ranged(
		body: Vec<u8>,
		saw_range: std::sync::Arc<std::sync::Mutex<Option<String>>>,
	) -> String {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
		let addr = listener.local_addr().expect("addr");
		std::thread::spawn(move || {
			if let Ok((mut sock, _)) = listener.accept() {
				let mut request = String::new();
				loop {
					let mut byte = [0u8; 1];
					if sock.read(&mut byte).unwrap_or(0) == 0 {
						break;
					}
					request.push(byte[0] as char);
					if request.ends_with("\r\n\r\n") {
						break;
					}
				}
				let range = request
					.lines()
					.find(|l| l.to_lowercase().starts_with("range:"))
					.map(|l| l.split(':').nth(1).unwrap_or("").trim().to_string());
				*saw_range.lock().unwrap() = range.clone();
				let mut content_range = String::new();
				let (status, slice): (&str, &[u8]) = match range
					.as_deref()
					.and_then(|r| r.strip_prefix("bytes=").and_then(|r| r.split('-').next()))
					.and_then(|start| start.parse::<usize>().ok())
				{
					Some(start) if start < body.len() => {
						// a real 206 advertises the slice it is serving
						content_range = format!(
							"Content-Range: bytes {}-{}/{}\r\n",
							start,
							body.len() - 1,
							body.len()
						);
						("206 Partial Content", &body[start..])
					}
					Some(_) => ("416 Range Not Satisfiable", &[]),
					None => ("200 OK", &body),
				};
				let head = format!(
					"HTTP/1.1 {status}\r\nContent-Length: {}\r\nAccept-Ranges: bytes\r\n{content_range}\r\n",
					slice.len()
				);
				let _ = sock.write_all(head.as_bytes());
				let _ = sock.write_all(slice);
				let _ = sock.flush();
				std::thread::sleep(std::time::Duration::from_millis(300));
			}
		});
		format!("http://{addr}/model.bin")
	}

	#[tokio::test]
	async fn resumes_a_partial_file_with_a_range_request() {
		let body = vec![7u8; 3000];
		let digest = sha256_hex(&body);
		let saw_range = std::sync::Arc::new(std::sync::Mutex::new(None));
		let url = serve_ranged(body.clone(), saw_range.clone());
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		let tmp = part_path(&dest);

		// a stalled download left the first 1000 bytes staged
		std::fs::write(&tmp, &body[..1000]).expect("stage prefix");

		let cancel = Arc::new(AtomicBool::new(false));
		download_model_file(
			&url,
			&dest,
			body.len() as u64,
			&digest,
			"",
			&cancel,
			&mut |p| {
				assert!(p >= 0.0, "progress stays valid on resume");
			},
		)
		.await
		.expect("resumed download");

		assert_eq!(
			saw_range.lock().unwrap().as_deref(),
			Some("bytes=1000-"),
			"Range header sent for the staged prefix"
		);
		assert_eq!(
			std::fs::read(&dest).unwrap(),
			body,
			"file assembled correctly"
		);
	}

	/// Promise `body.len()` bytes but hang up after `sent` of them, the way
	/// a dropped connection or a quit mid-transfer looks to the client.
	fn serve_cut_off(body: Vec<u8>, sent: usize) -> String {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
		let addr = listener.local_addr().expect("addr");
		std::thread::spawn(move || {
			if let Ok((mut sock, _)) = listener.accept() {
				// read the whole request head: closing with unread bytes
				// would send a RST, which can discard data in flight
				let mut request = Vec::new();
				let mut byte = [0u8; 1];
				while !request.ends_with(b"\r\n\r\n") {
					if sock.read(&mut byte).unwrap_or(0) == 0 {
						break;
					}
					request.push(byte[0]);
				}
				let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", body.len());
				let _ = sock.write_all(head.as_bytes());
				let _ = sock.write_all(&body[..sent]);
				let _ = sock.flush();
				// a clean FIN mid-body: the client sees the stream end early
				let _ = sock.shutdown(std::net::Shutdown::Write);
				std::thread::sleep(std::time::Duration::from_millis(300));
			}
		});
		format!("http://{addr}/model.bin")
	}

	#[tokio::test]
	async fn an_interrupted_download_keeps_its_part_file_and_resumes() {
		let body: Vec<u8> = (0..3000u32).map(|i| (i % 251) as u8).collect();
		let digest = sha256_hex(&body);
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		let tmp = part_path(&dest);
		let cancel = Arc::new(AtomicBool::new(false));

		// the connection drops after 1200 bytes: the attempt fails, but the
		// staged prefix must survive for the next attempt (or launch)
		let url = serve_cut_off(body.clone(), 1200);
		let err = download_model_file(
			&url,
			&dest,
			body.len() as u64,
			&digest,
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("a cut-off transfer must fail");
		assert!(
			err.contains("interrupted") || err.contains("incomplete"),
			"unexpected error: {err}"
		);
		assert!(!dest.exists(), "no final file from a failed transfer");
		assert_eq!(
			std::fs::read(&tmp).expect("the .part file is kept"),
			body[..1200],
			"the kept prefix is exactly what arrived"
		);

		// the retry continues from the kept prefix with a Range request
		let saw_range = std::sync::Arc::new(std::sync::Mutex::new(None));
		let url = serve_ranged(body.clone(), saw_range.clone());
		download_model_file(
			&url,
			&dest,
			body.len() as u64,
			&digest,
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect("resumed download");
		assert_eq!(saw_range.lock().unwrap().as_deref(), Some("bytes=1200-"));
		assert_eq!(std::fs::read(&dest).unwrap(), body);
		assert!(!tmp.exists(), "the staging file is consumed on success");
	}

	#[tokio::test]
	async fn integrity_failures_and_cancellation_discard_the_part_file() {
		let body = vec![5u8; 2000];
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		let cancel = Arc::new(AtomicBool::new(false));
		let saw_range = std::sync::Arc::new(std::sync::Mutex::new(None));
		let url = serve_ranged(body.clone(), saw_range);
		let err = download_model_file(
			&url,
			&dest,
			body.len() as u64,
			"deadbeef",
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("hash mismatch");
		assert!(err.contains("integrity"), "unexpected error: {err}");
		assert!(
			!part_path(&dest).exists(),
			"corrupt bytes are not resumable"
		);

		cancel.store(true, std::sync::atomic::Ordering::Relaxed);
		let saw_range = std::sync::Arc::new(std::sync::Mutex::new(None));
		let url = serve_ranged(body.clone(), saw_range);
		let err = download_model_file(
			&url,
			&dest,
			body.len() as u64,
			&sha256_hex(&body),
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("cancelled");
		assert!(err.contains("cancelled"), "unexpected error: {err}");
		assert!(
			!part_path(&dest).exists(),
			"a user cancel frees the disk space"
		);
	}

	#[tokio::test]
	async fn restarts_when_the_partial_file_is_oversized() {
		let body = vec![9u8; 1500];
		let digest = sha256_hex(&body);
		let saw_range = std::sync::Arc::new(std::sync::Mutex::new(None));
		let url = serve_ranged(body.clone(), saw_range.clone());
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");

		// a .part longer than the whole file is junk from another state:
		// no resume is attempted, the download restarts from zero
		std::fs::write(part_path(&dest), vec![0u8; 2000]).expect("stage oversized junk");
		let cancel = Arc::new(AtomicBool::new(false));
		download_model_file(
			&url,
			&dest,
			body.len() as u64,
			&digest,
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect("clean restart");
		assert_eq!(
			saw_range.lock().unwrap().as_deref(),
			None,
			"no Range request for an oversized .part"
		);
		assert_eq!(std::fs::read(&dest).unwrap(), body);
	}

	#[tokio::test]
	async fn restarts_when_the_server_ignores_range() {
		// a server (or proxy) without Range support answers 200 with the
		// full body: the staged prefix must be dropped, not stitched onto it
		let body: Vec<u8> = (0..1500u32).map(|i| (i % 7) as u8).collect();
		let digest = sha256_hex(&body);
		let saw_range = std::sync::Arc::new(std::sync::Mutex::new(None));
		let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
		let addr = listener.local_addr().expect("addr");
		let served = body.clone();
		let seen = saw_range.clone();
		std::thread::spawn(move || {
			if let Ok((mut sock, _)) = listener.accept() {
				let mut request = String::new();
				let mut byte = [0u8; 1];
				while !request.ends_with("\r\n\r\n") {
					if sock.read(&mut byte).unwrap_or(0) == 0 {
						break;
					}
					request.push(byte[0] as char);
				}
				*seen.lock().unwrap() = request
					.lines()
					.find(|l| l.to_lowercase().starts_with("range:"))
					.map(|l| l.to_string());
				let head = format!(
					"HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
					served.len()
				);
				let _ = sock.write_all(head.as_bytes());
				let _ = sock.write_all(&served);
				let _ = sock.flush();
				std::thread::sleep(std::time::Duration::from_millis(300));
			}
		});
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		std::fs::write(part_path(&dest), b"stale prefix from another transfer")
			.expect("stage prefix");
		let cancel = Arc::new(AtomicBool::new(false));
		download_model_file(
			&format!("http://{addr}/model.bin"),
			&dest,
			body.len() as u64,
			&digest,
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect("restart from the full body");
		assert!(
			saw_range.lock().unwrap().is_some(),
			"a resume was attempted"
		);
		assert_eq!(
			std::fs::read(&dest).unwrap(),
			body,
			"prefix not stitched on"
		);
	}

	/// Serve one canned response verbatim, for hand-built 206 heads
	/// (chunked suffixes, wrong ranges, bogus totals).
	fn serve_raw(response: Vec<u8>) -> String {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
		let addr = listener.local_addr().expect("addr");
		std::thread::spawn(move || {
			if let Ok((mut sock, _)) = listener.accept() {
				let mut request = String::new();
				loop {
					let mut byte = [0u8; 1];
					if sock.read(&mut byte).unwrap_or(0) == 0 {
						break;
					}
					request.push(byte[0] as char);
					if request.ends_with("\r\n\r\n") {
						break;
					}
				}
				let _ = sock.write_all(&response);
				let _ = sock.flush();
				std::thread::sleep(std::time::Duration::from_millis(300));
			}
		});
		format!("http://{addr}/model.bin")
	}

	/// Encode `body` as an HTTP/1.1 chunked transfer: no length is
	/// derivable from the head, the way streamed 206 suffixes arrive.
	fn chunked(body: &[u8]) -> Vec<u8> {
		let mut out = Vec::new();
		for part in body.chunks(1024) {
			out.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
			out.extend_from_slice(part);
			out.extend_from_slice(b"\r\n");
		}
		out.extend_from_slice(b"0\r\n\r\n");
		out
	}

	#[tokio::test]
	async fn resumes_a_chunked_206_with_a_content_range_total() {
		// The suffix arrives chunked (no Content-Length), so the
		// whole-file size is only declared by Content-Range. A valid
		// resume must not be mistaken for a size mismatch.
		let body = b"abcdef".to_vec();
		let digest = sha256_hex(&body);
		let cancel = Arc::new(AtomicBool::new(false));

		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		std::fs::write(part_path(&dest), &body[..3]).expect("stage prefix");
		let mut response = b"HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes 3-5/6\r\n\r\n".to_vec();
		response.extend_from_slice(&chunked(&body[3..]));
		let url = serve_raw(response);
		download_model_file(&url, &dest, 6, &digest, "", &cancel, &mut |_| {})
			.await
			.expect("chunked 206 resume");
		assert_eq!(std::fs::read(&dest).unwrap(), body);
		assert!(!part_path(&dest).exists(), "staging file consumed");

		// the no-hash mode (empty pinned sha) resumes the same way
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		std::fs::write(part_path(&dest), &body[..3]).expect("stage prefix");
		let mut response = b"HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes 3-5/6\r\n\r\n".to_vec();
		response.extend_from_slice(&chunked(&body[3..]));
		let url = serve_raw(response);
		download_model_file(&url, &dest, 6, "", "", &cancel, &mut |_| {})
			.await
			.expect("chunked 206 resume without a pinned hash");
		assert_eq!(std::fs::read(&dest).unwrap(), body);
	}

	#[tokio::test]
	async fn resumes_a_206_that_carries_a_content_length() {
		// the classic shape: 206 with a Content-Length for the suffix
		// and a Content-Range total for the whole file
		let body = b"0123456789".to_vec();
		let digest = sha256_hex(&body);
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		std::fs::write(part_path(&dest), &body[..4]).expect("stage prefix");
		let mut response =
			b"HTTP/1.1 206 Partial Content\r\nContent-Length: 6\r\nContent-Range: bytes 4-9/10\r\n\r\n".to_vec();
		response.extend_from_slice(&body[4..]);
		let url = serve_raw(response);
		let cancel = Arc::new(AtomicBool::new(false));
		download_model_file(&url, &dest, 10, &digest, "", &cancel, &mut |_| {})
			.await
			.expect("content-length 206 resume");
		assert_eq!(std::fs::read(&dest).unwrap(), body);
	}

	#[tokio::test]
	async fn rejects_a_206_that_resumes_at_the_wrong_offset() {
		// the staged prefix is "abc" but the server restarts at 0:
		// stitching would corrupt the file, so nothing may be appended
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		let tmp = part_path(&dest);
		std::fs::write(&tmp, b"abc").expect("stage prefix");
		let mut response = b"HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes 0-5/6\r\n\r\n".to_vec();
		response.extend_from_slice(&chunked(b"abcdef"));
		let url = serve_raw(response);
		let cancel = Arc::new(AtomicBool::new(false));
		let err = download_model_file(
			&url,
			&dest,
			6,
			&sha256_hex(b"abcdef"),
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("a mismatched range must be rejected");
		assert!(
			err.contains("resume position mismatch"),
			"unexpected error: {err}"
		);
		assert!(
			!tmp.exists(),
			"an invalid range is never appended: staged bytes are discarded"
		);
		assert!(!dest.exists());
	}

	#[tokio::test]
	async fn rejects_a_206_whose_declared_total_conflicts_with_the_catalog() {
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		let tmp = part_path(&dest);
		std::fs::write(&tmp, b"abc").expect("stage prefix");
		let mut response = b"HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes 3-5/99\r\n\r\n".to_vec();
		response.extend_from_slice(&chunked(b"def"));
		let url = serve_raw(response);
		let cancel = Arc::new(AtomicBool::new(false));
		let err = download_model_file(
			&url,
			&dest,
			6,
			&sha256_hex(b"abcdef"),
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("a contradictory total must be rejected up front");
		assert!(
			err.contains("server says 99 bytes, expected 6"),
			"unexpected error: {err}"
		);
		assert!(!tmp.exists(), "the unusable staged bytes are discarded");
		assert!(!dest.exists());
	}

	#[tokio::test]
	async fn a_truncated_resumed_suffix_keeps_the_part_file() {
		// promised bytes 3-5/6, the stream ends after "d": a short file
		// is still a valid prefix worth resuming
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		let tmp = part_path(&dest);
		std::fs::write(&tmp, b"abc").expect("stage prefix");
		let mut response = b"HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes 3-5/6\r\n\r\n".to_vec();
		response.extend_from_slice(&chunked(b"d"));
		let url = serve_raw(response);
		let cancel = Arc::new(AtomicBool::new(false));
		let err = download_model_file(
			&url,
			&dest,
			6,
			&sha256_hex(b"abcdef"),
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("a truncated suffix must fail");
		assert!(err.contains("got 4 of 6 bytes"), "unexpected error: {err}");
		assert_eq!(
			std::fs::read(&tmp).expect("part kept"),
			b"abcd",
			"the arrived prefix is kept for the next resume"
		);
		assert!(!dest.exists());
	}

	#[tokio::test]
	async fn a_resumed_download_with_a_corrupt_suffix_fails_its_integrity_check() {
		// sizes line up (3 + 3 = 6) but the suffix bytes are wrong: the
		// hash over prefix + suffix must catch it and discard the part
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		let tmp = part_path(&dest);
		std::fs::write(&tmp, b"abc").expect("stage prefix");
		let mut response = b"HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes 3-5/6\r\n\r\n".to_vec();
		response.extend_from_slice(&chunked(b"XXX"));
		let url = serve_raw(response);
		let cancel = Arc::new(AtomicBool::new(false));
		let err = download_model_file(
			&url,
			&dest,
			6,
			&sha256_hex(b"abcdef"),
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("a corrupt suffix must fail the hash check");
		assert!(err.contains("integrity"), "unexpected error: {err}");
		assert!(!tmp.exists(), "corrupt bytes are not resumable");
		assert!(!dest.exists());
	}

	#[tokio::test]
	async fn rejects_an_unsolicited_206_without_a_staged_prefix() {
		// no Range was sent (nothing to resume), yet the server answers
		// 206: the body is partial and must not be treated as the file
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		let mut response = b"HTTP/1.1 206 Partial Content\r\nContent-Length: 3\r\nContent-Range: bytes 0-2/6\r\n\r\n".to_vec();
		response.extend_from_slice(b"abc");
		let url = serve_raw(response);
		let cancel = Arc::new(AtomicBool::new(false));
		let err = download_model_file(
			&url,
			&dest,
			6,
			&sha256_hex(b"abcdef"),
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("an unsolicited 206 must be rejected");
		assert!(
			err.contains("without a range request"),
			"unexpected error: {err}"
		);
		assert!(!part_path(&dest).exists());
		assert!(!dest.exists());
	}

	#[tokio::test]
	async fn rejects_a_206_with_a_malformed_content_range() {
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		let tmp = part_path(&dest);
		std::fs::write(&tmp, b"abc").expect("stage prefix");
		let mut response = b"HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes 3-5/not-a-number\r\n\r\n".to_vec();
		response.extend_from_slice(&chunked(b"def"));
		let url = serve_raw(response);
		let cancel = Arc::new(AtomicBool::new(false));
		let err = download_model_file(
			&url,
			&dest,
			6,
			&sha256_hex(b"abcdef"),
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("a malformed Content-Range must be rejected");
		assert!(
			err.contains("malformed Content-Range"),
			"unexpected error: {err}"
		);
		assert!(
			!tmp.exists(),
			"nothing is appended when the range cannot be validated"
		);
		assert!(!dest.exists());
	}

	#[tokio::test]
	async fn a_200_that_cannot_be_the_model_keeps_the_staged_prefix() {
		// A maintenance page or a proxy's block page served with status
		// 200 in answer to a Range request: it is not the model, and it
		// must not cost the resumable prefix - the same policy as a
		// dropped connection or a 5xx.
		let body: Vec<u8> = (0..3000u32).map(|i| (i % 13) as u8).collect();
		let digest = sha256_hex(&body);
		let page = b"<html><body>Down for maintenance</body></html>".to_vec();
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		let tmp = part_path(&dest);
		let cancel = Arc::new(AtomicBool::new(false));

		// with a Content-Length that contradicts the catalog size...
		let mut with_length =
			format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", page.len()).into_bytes();
		with_length.extend_from_slice(&page);
		// ...and chunked, where only the Content-Type gives it away
		let mut as_html =
			b"HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nTransfer-Encoding: chunked\r\n\r\n"
				.to_vec();
		as_html.extend_from_slice(&chunked(&page));

		for (response, expected) in [(with_length, "size mismatch"), (as_html, "web page")] {
			std::fs::write(&tmp, &body[..1000]).expect("stage prefix");
			let err = download_model_file(
				&serve_raw(response),
				&dest,
				body.len() as u64,
				&digest,
				"",
				&cancel,
				&mut |_| {},
			)
			.await
			.expect_err("a web page is not the model");
			assert!(err.contains(expected), "unexpected error: {err}");
			assert_eq!(
				std::fs::read(&tmp).expect("the staged prefix is kept"),
				body[..1000],
				"the prefix survives a 200 that cannot be the model"
			);
			assert!(!dest.exists());
		}

		// the kept prefix still resumes once the real server answers
		let saw_range = std::sync::Arc::new(std::sync::Mutex::new(None));
		let url = serve_ranged(body.clone(), saw_range.clone());
		download_model_file(
			&url,
			&dest,
			body.len() as u64,
			&digest,
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect("resumed download");
		assert_eq!(saw_range.lock().unwrap().as_deref(), Some("bytes=1000-"));
		assert_eq!(std::fs::read(&dest).unwrap(), body);
	}

	#[tokio::test]
	async fn a_text_file_served_without_range_support_restarts_and_succeeds() {
		// Parakeet's vocab.txt really is text: a server that ignores
		// Range and labels it text/plain is sending the file, and
		// refusing it would fail every later retry the same way
		let body = b"<unk> 0\nthe 1\nof 2\n".repeat(100);
		let digest = sha256_hex(&body);
		let dir = tempfile::tempdir().expect("tempdir");
		let cancel = Arc::new(AtomicBool::new(false));
		let sized = |content_type: &str| {
			let mut response = format!(
				"HTTP/1.1 200 OK\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n\r\n",
				body.len()
			)
			.into_bytes();
			response.extend_from_slice(&body);
			response
		};
		let mut unsized_text =
			b"HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nTransfer-Encoding: chunked\r\n\r\n"
				.to_vec();
		unsized_text.extend_from_slice(&chunked(&body));

		for (name, response) in [
			("vocab.txt", sized("text/plain; charset=utf-8")),
			("vocab.txt", unsized_text),
			// the pinned length settles it for any file name
			("model.bin", sized("text/plain")),
		] {
			let dest = dir.path().join(name);
			std::fs::write(part_path(&dest), &body[..500]).expect("stage prefix");
			let url = serve_raw(response).replace("model.bin", name);
			assert!(url.ends_with(name), "the fixture URL names the file: {url}");
			download_model_file(
				&url,
				&dest,
				body.len() as u64,
				&digest,
				"",
				&cancel,
				&mut |_| {},
			)
			.await
			.expect("the full body restarts the download");
			assert_eq!(std::fs::read(&dest).unwrap(), body);
			assert!(!part_path(&dest).exists());
		}
	}

	#[tokio::test]
	async fn a_resume_reports_its_position_before_and_after_hashing_the_prefix() {
		let body = vec![7u8; 4000];
		let saw_range = std::sync::Arc::new(std::sync::Mutex::new(None));
		let url = serve_ranged(body.clone(), saw_range);
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		std::fs::write(part_path(&dest), &body[..1000]).expect("stage prefix");
		let mut reports = Vec::new();
		download_model_file(
			&url,
			&dest,
			body.len() as u64,
			&sha256_hex(&body),
			"",
			&AtomicBool::new(false),
			&mut |p| reports.push(p),
		)
		.await
		.expect("resumed download");
		// the second report restarts the speed measurement
		assert_eq!(reports[..2], [25.0, 25.0], "{reports:?}");
	}

	#[tokio::test]
	async fn a_fully_staged_file_is_verified_and_published_without_a_request() {
		// every byte was staged but the rename never happened (a pause
		// or a dropped connection after the last byte, a quit before
		// the rename): the next attempt publishes it instead of
		// throwing it away and downloading everything again
		let body: Vec<u8> = (0..5000u32).map(|i| (i % 17) as u8).collect();
		let digest = sha256_hex(&body);
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		std::fs::write(part_path(&dest), &body).expect("stage the whole file");
		let cancel = Arc::new(AtomicBool::new(false));
		let mut reports = Vec::new();
		// nothing listens on this port: any request would fail the call
		let port = {
			let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
			listener.local_addr().expect("addr").port()
		};
		download_model_file(
			&format!("http://127.0.0.1:{port}/model.bin"),
			&dest,
			body.len() as u64,
			&digest,
			"",
			&cancel,
			&mut |pct| reports.push(pct),
		)
		.await
		.expect("the staged file is published as it is");
		assert_eq!(std::fs::read(&dest).unwrap(), body);
		assert!(!part_path(&dest).exists(), "the staging file was renamed");
		assert_eq!(reports, vec![100.0]);
	}

	#[tokio::test]
	async fn a_fully_staged_file_that_fails_its_hash_restarts_from_zero() {
		let body: Vec<u8> = (0..1500u32).map(|i| (i % 19) as u8).collect();
		let digest = sha256_hex(&body);
		let saw_range = std::sync::Arc::new(std::sync::Mutex::new(None));
		let url = serve_ranged(body.clone(), saw_range.clone());
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		// the right length, the wrong bytes
		std::fs::write(part_path(&dest), vec![0u8; body.len()]).expect("stage junk");
		let cancel = Arc::new(AtomicBool::new(false));
		download_model_file(
			&url,
			&dest,
			body.len() as u64,
			&digest,
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect("clean restart");
		assert_eq!(
			saw_range.lock().unwrap().as_deref(),
			None,
			"junk is not resumed from"
		);
		assert_eq!(std::fs::read(&dest).unwrap(), body);
	}

	#[tokio::test]
	async fn a_destination_that_already_holds_the_pinned_bytes_is_not_downloaded_again() {
		// the blob was downloaded and verified by an earlier run that
		// failed afterwards (its snapshot entry could not be
		// published): a retry must not transfer every byte again
		let body: Vec<u8> = (0..4000u32).map(|i| (i % 23) as u8).collect();
		let digest = sha256_hex(&body);
		let dir = tempfile::tempdir().expect("tempdir");
		let dest = dir.path().join("model.bin");
		std::fs::write(&dest, &body).expect("verified blob");
		let cancel = Arc::new(AtomicBool::new(false));
		// nothing listens on this port: any request would fail the call
		let port = {
			let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
			listener.local_addr().expect("addr").port()
		};
		let mut reports = Vec::new();
		download_model_file(
			&format!("http://127.0.0.1:{port}/model.bin"),
			&dest,
			body.len() as u64,
			&digest,
			"",
			&cancel,
			&mut |pct| reports.push(pct),
		)
		.await
		.expect("nothing to transfer");
		assert_eq!(reports, vec![100.0]);
		assert_eq!(std::fs::read(&dest).unwrap(), body);

		// the right length but the wrong bytes is NOT trusted by name:
		// it is downloaded and replaced
		std::fs::write(&dest, vec![0u8; body.len()]).expect("corrupt blob");
		let saw_range = std::sync::Arc::new(std::sync::Mutex::new(None));
		let url = serve_ranged(body.clone(), saw_range);
		download_model_file(
			&url,
			&dest,
			body.len() as u64,
			&digest,
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect("downloaded over the corrupt blob");
		assert_eq!(std::fs::read(&dest).unwrap(), body);
	}
}

#[cfg(test)]
mod out_of_space_tests {
	use super::is_out_of_space;

	#[test]
	fn only_out_of_space_errors_classify_as_resumable() {
		#[cfg(unix)]
		let enospc = libc::ENOSPC;
		#[cfg(windows)]
		let enospc = 112;
		assert!(
			is_out_of_space(&std::io::Error::from_raw_os_error(enospc)),
			"ENOSPC must keep the staged prefix resumable"
		);
		#[cfg(unix)]
		assert!(!is_out_of_space(&std::io::Error::from_raw_os_error(
			libc::EACCES
		)));
		assert!(!is_out_of_space(&std::io::Error::other("the disk melted")));
		assert!(!is_out_of_space(&std::io::Error::new(
			std::io::ErrorKind::WriteZero,
			"write zero"
		)));
	}
}

#[cfg(test)]
mod dl_flow_tests {
	use super::*;
	use sha2::{Digest, Sha256};
	use std::sync::Arc;

	fn serve(response: Vec<u8>) -> String {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
		let addr = listener.local_addr().expect("addr");
		std::thread::spawn(move || {
			if let Ok((mut sock, _)) = listener.accept() {
				use std::io::{Read, Write};
				let mut buf = [0u8; 4096];
				let _ = sock.read(&mut buf); // drain the request head
				let _ = sock.write_all(&response);
				let _ = sock.flush();
				// keep the socket open briefly so the client can read it all
				std::thread::sleep(std::time::Duration::from_millis(500));
			}
		});
		format!("http://{addr}/model.bin")
	}

	fn http(body: &[u8], extra_headers: &str) -> Vec<u8> {
		let mut response = format!(
			"HTTP/1.1 200 OK\r\nContent-Length: {}\r\n{}\r\n",
			body.len(),
			extra_headers
		)
		.into_bytes();
		response.extend_from_slice(body);
		response
	}

	fn sha256_hex(bytes: &[u8]) -> String {
		Sha256::digest(bytes)
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect::<String>()
	}

	fn temp_dest(name: &str) -> (std::path::PathBuf, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("tempdir");
		(dir.path().join(name), dir)
	}

	#[tokio::test]
	async fn downloads_and_verifies_a_clean_file() {
		let body = vec![7u8; 100_000];
		let url = serve(http(&body, ""));
		let (dest, _dir) = temp_dest("ok");
		let cancel = Arc::new(AtomicBool::new(false));
		let mut progress = Vec::new();
		download_model_file(
			&url,
			&dest,
			body.len() as u64,
			&sha256_hex(&body),
			"",
			&cancel,
			&mut |p| progress.push(p),
		)
		.await
		.expect("clean download");
		assert!(dest.is_file());
		assert_eq!(std::fs::read(&dest).unwrap(), body);
		assert!(!progress.is_empty(), "progress was reported");
		assert_eq!(*progress.last().unwrap(), 100.0);
	}
	#[tokio::test]
	async fn rejects_a_hash_mismatch() {
		let body = vec![7u8; 10_000];
		let url = serve(http(&body, ""));
		let (dest, _dir) = temp_dest("hash");
		let cancel = Arc::new(AtomicBool::new(false));
		let err = download_model_file(
			&url,
			&dest,
			body.len() as u64,
			"deadbeef",
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("hash mismatch must fail");
		assert!(err.contains("integrity"), "unexpected error: {err}");
		assert!(!dest.exists(), "no file left behind on failure");
	}
	#[tokio::test]
	async fn rejects_a_truncated_transfer() {
		// Content-Length promises more than the body delivers
		let body = vec![1u8; 500];
		let url = serve(http(&body, ""));
		let (dest, _dir) = temp_dest("trunc");
		let cancel = Arc::new(AtomicBool::new(false));
		let err = download_model_file(
			&url,
			&dest,
			100_000,
			&sha256_hex(&body),
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("truncated transfer must fail");
		assert!(
			err.contains("incomplete") || err.contains("mismatch"),
			"unexpected error: {err}"
		);
		assert!(!dest.exists());
	}
	#[tokio::test]
	async fn honors_cancellation() {
		let body = vec![3u8; 10_000];
		let url = serve(http(&body, ""));
		let (dest, _dir) = temp_dest("cancel");
		let cancel = Arc::new(AtomicBool::new(false));
		cancel.store(true, std::sync::atomic::Ordering::Relaxed);
		let err = download_model_file(
			&url,
			&dest,
			body.len() as u64,
			&sha256_hex(&body),
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("cancelled download must fail");
		assert!(err.contains("cancelled"), "unexpected error: {err}");
		assert!(!dest.exists());
	}
	#[tokio::test]
	async fn rejects_a_size_mismatch() {
		let body = vec![5u8; 1_000];
		let url = serve(http(&body, ""));
		let (dest, _dir) = temp_dest("size");
		let cancel = Arc::new(AtomicBool::new(false));
		let err = download_model_file(
			&url,
			&dest,
			999_999,
			&sha256_hex(&body),
			"",
			&cancel,
			&mut |_| {},
		)
		.await
		.expect_err("size mismatch must fail");
		assert!(err.contains("size mismatch"), "unexpected error: {err}");
		assert!(!dest.exists());
	}
}
#[cfg(test)]
mod transport_timeout_tests {
	use super::{checked_next_total, download_with_timeouts, part_path, Timeouts};
	use sha2::{Digest, Sha256};
	use std::io::{Read, Write};
	use std::sync::atomic::AtomicBool;
	use std::sync::Arc;
	use std::time::{Duration, Instant};

	/// Tiny deadlines so deadline paths run in milliseconds: a generous
	/// header/stall budget when the test wants the cancel path, a
	/// 300ms header when it wants the deadline itself, and a fast
	/// cancel poll everywhere.
	fn test_timeouts(header_ms: u64, stall: Duration) -> Timeouts {
		Timeouts {
			header: Duration::from_millis(header_ms),
			stall,
			cancel_poll: Duration::from_millis(20),
		}
	}

	#[test]
	fn huge_chunk_sizes_cannot_overflow_the_byte_counter() {
		assert_eq!(checked_next_total(5, 5), Some(10));
		assert_eq!(checked_next_total(u64::MAX - 4, 4), Some(u64::MAX));
		assert_eq!(
			checked_next_total(u64::MAX - 4, 5),
			None,
			"a lying server cannot wrap the running total"
		);
	}

	fn sha256_hex(bytes: &[u8]) -> String {
		Sha256::digest(bytes)
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect()
	}

	/// Accept the connection, optionally write a canned response, then
	/// hold the socket open in silence: no FIN, so the client sees a
	/// connected server that never starts (or stops) talking.
	fn serve_then_hold(response: Vec<u8>) -> String {
		let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
		let addr = listener.local_addr().expect("addr");
		std::thread::spawn(move || {
			if let Ok((mut sock, _)) = listener.accept() {
				let mut request = Vec::new();
				let mut byte = [0u8; 1];
				while !request.ends_with(b"\r\n\r\n") {
					if sock.read(&mut byte).unwrap_or(0) == 0 {
						break;
					}
					request.push(byte[0]);
				}
				if !response.is_empty() {
					let _ = sock.write_all(&response);
					let _ = sock.flush();
				}
				std::thread::sleep(Duration::from_secs(10));
			}
		});
		format!("http://{addr}/model.bin")
	}

	/// Encode `body` as HTTP/1.1 chunked transfer (no derivable length).
	fn chunked(body: &[u8]) -> Vec<u8> {
		let mut out = Vec::new();
		for part in body.chunks(1024) {
			out.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
			out.extend_from_slice(part);
			out.extend_from_slice(b"\r\n");
		}
		out.extend_from_slice(b"0\r\n\r\n");
		out
	}

	fn dest(tag: &str) -> (std::path::PathBuf, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("tempdir");
		(dir.path().join(format!("{tag}.bin")), dir)
	}

	/// Flip the cancel flag from another thread after `delay`, the way
	/// the UI's cancel button lands mid-download.
	fn canceller_after(delay: Duration, cancel: &Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
		let cancel = cancel.clone();
		std::thread::spawn(move || {
			std::thread::sleep(delay);
			cancel.store(true, std::sync::atomic::Ordering::Relaxed);
		})
	}

	#[tokio::test]
	async fn a_silent_server_times_out_waiting_for_headers() {
		// the staged prefix also proves the cleanup policy: a header
		// deadline is transient, so the prefix must survive it
		let url = serve_then_hold(Vec::new());
		let (dest, _dir) = dest("nohdr");
		let tmp = part_path(&dest);
		std::fs::write(&tmp, b"abc").expect("stage prefix");
		let cancel = Arc::new(AtomicBool::new(false));
		let attempt = tokio::time::timeout(
			Duration::from_secs(5),
			download_with_timeouts(
				&url,
				&dest,
				6,
				&sha256_hex(b"abcdef"),
				"",
				&cancel,
				&super::NEVER_PAUSED,
				&mut |_| {},
				test_timeouts(300, Duration::from_secs(5)),
			),
		)
		.await
		.expect("the header wait must be bounded");
		let err = attempt.expect_err("a silent server must fail the download");
		assert!(
			err.contains("timed out waiting"),
			"expected a header-deadline error, got: {err}"
		);
		assert_eq!(
			std::fs::read(&tmp).expect("part kept"),
			b"abc".to_vec(),
			"a header deadline is transient: the prefix stays resumable"
		);
		assert!(!dest.exists(), "dest is never touched on error");
	}

	#[tokio::test]
	async fn cancelling_while_headers_are_pending_returns_promptly() {
		let url = serve_then_hold(Vec::new());
		let (dest, _dir) = dest("cancelhdr");
		let tmp = part_path(&dest);
		std::fs::write(&tmp, b"abc").expect("stage prefix");
		let cancel = Arc::new(AtomicBool::new(false));
		let canceller = canceller_after(Duration::from_millis(100), &cancel);
		let start = Instant::now();
		let err = tokio::time::timeout(
			Duration::from_secs(5),
			download_with_timeouts(
				&url,
				&dest,
				6,
				&sha256_hex(b"abcdef"),
				"",
				&cancel,
				&super::NEVER_PAUSED,
				&mut |_| {},
				test_timeouts(10_000, Duration::from_secs(5)),
			),
		)
		.await
		.expect("cancel must not wait out the header wait")
		.expect_err("cancelled download must fail");
		assert!(err.contains("cancelled"), "unexpected error: {err}");
		assert!(
			start.elapsed() < Duration::from_secs(1),
			"cancel answered in {:?}, not after the header deadline",
			start.elapsed()
		);
		assert!(!tmp.exists(), "a user cancel discards the staged prefix");
		assert!(!dest.exists());
		canceller.join().unwrap();
	}

	/// Flip the pause flag from another thread after `delay`, the way the
	/// UI's pause button lands mid-download.
	fn pauser_after(delay: Duration, pause: &Arc<AtomicBool>) -> std::thread::JoinHandle<()> {
		let pause = pause.clone();
		std::thread::spawn(move || {
			std::thread::sleep(delay);
			pause.store(true, std::sync::atomic::Ordering::Relaxed);
		})
	}

	#[tokio::test]
	async fn pausing_while_headers_are_pending_keeps_the_staged_prefix() {
		let url = serve_then_hold(Vec::new());
		let (dest, _dir) = dest("pausehdr");
		let tmp = part_path(&dest);
		std::fs::write(&tmp, b"abc").expect("stage prefix");
		let cancel = Arc::new(AtomicBool::new(false));
		let pause = Arc::new(AtomicBool::new(false));
		let pauser = pauser_after(Duration::from_millis(100), &pause);
		let err = tokio::time::timeout(
			Duration::from_secs(5),
			download_with_timeouts(
				&url,
				&dest,
				6,
				&sha256_hex(b"abcdef"),
				"",
				&cancel,
				&pause,
				&mut |_| {},
				test_timeouts(10_000, Duration::from_secs(5)),
			),
		)
		.await
		.expect("pause must not wait out the header deadline")
		.expect_err("a paused download must fail with its own message");
		assert_eq!(err, super::DOWNLOAD_PAUSED);
		// unlike a cancel, a pause keeps everything: the resume needs it
		assert_eq!(std::fs::read(&tmp).expect("prefix kept"), b"abc".to_vec());
		assert!(!dest.exists(), "dest is never touched on error");
		pauser.join().unwrap();
	}

	#[tokio::test]
	async fn pausing_during_a_stalled_body_keeps_the_staged_bytes() {
		// headers plus a partial body, then the server goes silent: the
		// pause must land within the short poll bound and keep the prefix
		let url = serve_then_hold(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\nprefix".to_vec());
		let (dest, _dir) = dest("pausebody");
		let cancel = Arc::new(AtomicBool::new(false));
		let pause = Arc::new(AtomicBool::new(false));
		let pauser = pauser_after(Duration::from_millis(150), &pause);
		let start = Instant::now();
		let err = tokio::time::timeout(
			Duration::from_secs(5),
			download_with_timeouts(
				&url,
				&dest,
				100,
				&sha256_hex(&[0u8; 100]),
				"",
				&cancel,
				&pause,
				&mut |_| {},
				test_timeouts(5_000, Duration::from_secs(10)),
			),
		)
		.await
		.expect("pause must not wait out the stall timeout")
		.expect_err("a paused download must fail with its own message");
		assert_eq!(err, super::DOWNLOAD_PAUSED);
		assert!(
			start.elapsed() < Duration::from_secs(1),
			"pause answered in {:?}, not after the stall timeout",
			start.elapsed()
		);
		// the received bytes stay staged, ready for a Range resume
		assert_eq!(
			std::fs::read(part_path(&dest)).expect("partial body kept"),
			b"prefix".to_vec()
		);
		assert!(!dest.exists());
		pauser.join().unwrap();
	}

	#[tokio::test]
	async fn cancelling_during_a_stalled_body_chunk_returns_promptly() {
		// headers arrive, then the server goes silent mid-body: the
		// cancel must land within the short poll bound, not the stall
		let url = serve_then_hold(b"HTTP/1.1 200 OK\r\nContent-Length: 100\r\n\r\n".to_vec());
		let (dest, _dir) = dest("cancelbody");
		let cancel = Arc::new(AtomicBool::new(false));
		let canceller = canceller_after(Duration::from_millis(150), &cancel);
		let start = Instant::now();
		let err = tokio::time::timeout(
			Duration::from_secs(5),
			download_with_timeouts(
				&url,
				&dest,
				100,
				&sha256_hex(&[0u8; 100]),
				"",
				&cancel,
				&super::NEVER_PAUSED,
				&mut |_| {},
				test_timeouts(5_000, Duration::from_secs(10)),
			),
		)
		.await
		.expect("cancel must not wait out the stall timeout")
		.expect_err("cancelled download must fail");
		assert!(err.contains("cancelled"), "unexpected error: {err}");
		assert!(
			start.elapsed() < Duration::from_secs(1),
			"cancel answered in {:?}, not after the stall timeout",
			start.elapsed()
		);
		assert!(
			!part_path(&dest).exists(),
			"a cancel discards the partial body"
		);
		assert!(!dest.exists());
		canceller.join().unwrap();
	}

	#[tokio::test]
	async fn an_oversized_chunked_stream_is_rejected_before_persistence() {
		// chunked with no EOF: the stream must be cut the moment it
		// would outgrow the catalog size, never written past it
		let expected = 2048usize;
		let served = vec![9u8; 3072];
		let mut response = b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n".to_vec();
		// three chunk frames, then the server holds the connection
		for part in served.chunks(1024) {
			response.extend_from_slice(format!("{:x}\r\n", part.len()).as_bytes());
			response.extend_from_slice(part);
			response.extend_from_slice(b"\r\n");
		}
		let url = serve_then_hold(response);
		let (dest, _dir) = dest("oversize");
		let cancel = Arc::new(AtomicBool::new(false));
		let err = tokio::time::timeout(
			Duration::from_secs(5),
			download_with_timeouts(
				&url,
				&dest,
				expected as u64,
				&sha256_hex(&served[..expected]),
				"",
				&cancel,
				&super::NEVER_PAUSED,
				&mut |_| {},
				test_timeouts(5_000, Duration::from_secs(10)),
			),
		)
		.await
		.expect("oversize must be rejected without waiting for EOF")
		.expect_err("an oversized stream must fail");
		assert!(
			err.contains("exceeded the expected size"),
			"unexpected error: {err}"
		);
		assert!(
			!part_path(&dest).exists(),
			"oversize bytes are discarded like an integrity failure"
		);
		assert!(!dest.exists());
	}

	#[tokio::test]
	async fn a_cancel_or_pause_stops_prefix_hashing_at_the_next_block() {
		// The staged prefix of a multi-GB download takes seconds to
		// hash: a cancel (or pause) landing mid-hash must stop it at
		// the next 1 MiB block instead of hashing everything first.
		// Counted in blocks through the hashing hook, so the test needs
		// neither a huge file nor a wall-clock bound.
		use super::{hash_staged_file, StagedHash};
		let (dest, _dir) = dest("cancelhash");
		let tmp = part_path(&dest);
		let staged = vec![7u8; 4 * 1024 * 1024 + 123];
		std::fs::write(&tmp, &staged).expect("stage prefix");

		for stop_with_cancel in [true, false] {
			let cancel = AtomicBool::new(false);
			let pause = AtomicBool::new(false);
			let mut blocks = 0usize;
			let mut hasher = Sha256::new();
			let outcome = hash_staged_file(&tmp, &mut hasher, &cancel, &pause, || {
				blocks += 1;
				let token = if stop_with_cancel { &cancel } else { &pause };
				token.store(true, std::sync::atomic::Ordering::Relaxed);
			})
			.await
			.expect("hashing reads the staged file");
			let expected = if stop_with_cancel {
				StagedHash::Cancelled
			} else {
				StagedHash::Paused
			};
			assert_eq!(outcome, expected);
			assert_eq!(blocks, 1, "hashing stopped right after the block in flight");
		}

		// undisturbed, the same routine hashes every staged byte
		let cancel = AtomicBool::new(false);
		let pause = AtomicBool::new(false);
		let mut blocks = 0usize;
		let mut hasher = Sha256::new();
		let outcome = hash_staged_file(&tmp, &mut hasher, &cancel, &pause, || blocks += 1)
			.await
			.expect("hashing reads the staged file");
		assert_eq!(outcome, StagedHash::Complete);
		assert!(blocks >= 5, "every block was hashed: {blocks}");
		assert_eq!(super::hex_digest(hasher), sha256_hex(&staged));
	}

	#[tokio::test]
	async fn a_cancel_during_prefix_hashing_discards_the_staged_prefix() {
		// the download-level outcome of the above: the cancel token is
		// set while the 206 is being awaited, so the first check that
		// can see it is the hashing loop or the header wait - either
		// way the cancel wins and the staged prefix is removed
		let prefix = vec![1u8; 2 * 1024 * 1024];
		let suffix = b"tail".to_vec();
		let total = (prefix.len() + suffix.len()) as u64;
		let mut response = format!(
			"HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nContent-Range: bytes {}-{}/{}\r\n\r\n",
			prefix.len(),
			total - 1,
			total
		)
		.into_bytes();
		response.extend_from_slice(&chunked(&suffix));
		let url = serve_then_hold(response);
		let (dest, _dir) = dest("cancelresume");
		let tmp = part_path(&dest);
		std::fs::write(&tmp, &prefix).expect("stage prefix");
		let cancel = Arc::new(AtomicBool::new(false));
		let cancel_in_progress = cancel.clone();
		let mut reports = Vec::new();
		let err = tokio::time::timeout(
			Duration::from_secs(30),
			download_with_timeouts(
				&url,
				&dest,
				total,
				&sha256_hex(&suffix),
				"",
				&cancel,
				&super::NEVER_PAUSED,
				// the resume position is reported before the prefix is
				// hashed: cancel from there, i.e. exactly mid-resume
				&mut |pct| {
					reports.push(pct);
					cancel_in_progress.store(true, std::sync::atomic::Ordering::Relaxed);
				},
				test_timeouts(5_000, Duration::from_secs(5)),
			),
		)
		.await
		.expect("prefix hashing is bounded by cancellation")
		.expect_err("cancelled download must fail");
		assert!(err.contains("cancelled"), "unexpected error: {err}");
		assert_eq!(reports.len(), 1, "only the resume position was reported");
		assert!(
			(reports[0] - 100.0 * prefix.len() as f64 / total as f64).abs() < 0.001,
			"the resume position is reported before any hashing: {reports:?}"
		);
		assert!(!tmp.exists(), "a user cancel discards the staged prefix");
		assert!(!dest.exists());
	}

	#[tokio::test]
	async fn progress_is_reported_by_time_not_by_megabytes() {
		// 3 KB trickling in over ~1.5 s: far below the old 2 MB step,
		// which reported such a transfer exactly once (at the end)
		let body = vec![5u8; 3000];
		let digest = sha256_hex(&body);
		let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
		let addr = listener.local_addr().expect("addr");
		let served = body.clone();
		std::thread::spawn(move || {
			if let Ok((mut sock, _)) = listener.accept() {
				let mut request = Vec::new();
				let mut byte = [0u8; 1];
				while !request.ends_with(b"\r\n\r\n") {
					if sock.read(&mut byte).unwrap_or(0) == 0 {
						break;
					}
					request.push(byte[0]);
				}
				let head = format!(
					"HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
					served.len()
				);
				let _ = sock.write_all(head.as_bytes());
				for part in served.chunks(1000) {
					let _ = sock.write_all(part);
					let _ = sock.flush();
					std::thread::sleep(Duration::from_millis(500));
				}
			}
		});
		let (dest, _dir) = dest("slow");
		let cancel = Arc::new(AtomicBool::new(false));
		let mut reports = Vec::new();
		download_with_timeouts(
			&format!("http://{addr}/model.bin"),
			&dest,
			body.len() as u64,
			&digest,
			"",
			&cancel,
			&super::NEVER_PAUSED,
			&mut |pct| reports.push(pct),
			test_timeouts(5_000, Duration::from_secs(5)),
		)
		.await
		.expect("download ok");
		assert_eq!(
			reports.len(),
			3,
			"each 1000-byte part, 500 ms apart, is reported: {reports:?}"
		);
		assert!(reports.windows(2).all(|pair| pair[0] < pair[1]));
		assert_eq!(reports.last().copied(), Some(100.0));
	}

	#[tokio::test]
	async fn a_refused_connection_names_its_cause_and_hides_the_url() {
		// a port nothing listens on: bind, note the port, close it
		let port = {
			let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
			listener.local_addr().expect("addr").port()
		};
		let (dest, _dir) = dest("refused");
		let cancel = Arc::new(AtomicBool::new(false));
		let err = download_with_timeouts(
			&format!("http://127.0.0.1:{port}/secret-path/model.bin"),
			&dest,
			6,
			&sha256_hex(b"abcdef"),
			"",
			&cancel,
			&super::NEVER_PAUSED,
			&mut |_| {},
			test_timeouts(5_000, Duration::from_secs(5)),
		)
		.await
		.expect_err("nothing listens there");
		assert!(
			err.starts_with("download request failed: "),
			"unexpected error: {err}"
		);
		assert!(
			err.to_lowercase().contains("refused"),
			"the innermost cause is part of the message: {err}"
		);
		assert!(
			!err.contains("secret-path") && !err.contains("for url"),
			"the URL is not echoed: {err}"
		);
	}
}
#[test]
fn part_paths_do_not_collide_across_extensions() {
	use std::path::Path;
	let bin = part_path(Path::new("/m/x.bin"));
	let gguf = part_path(Path::new("/m/x.gguf"));
	assert_eq!(bin, Path::new("/m/x.bin.brainstory.part"));
	assert_eq!(gguf, Path::new("/m/x.gguf.brainstory.part"));
	assert_ne!(bin, gguf, "staging names must be distinct");
}

#[cfg(test)]
mod sweep_tests {
	use super::LLM_MODELS;
	use super::{part_path, sweep_stale_part_files, LEGACY_PART_IDLE, PART_MAX_AGE};

	fn touch(path: &std::path::Path, bytes: usize) {
		std::fs::create_dir_all(path.parent().unwrap()).unwrap();
		std::fs::write(path, vec![0u8; bytes]).unwrap();
	}

	fn set_age(path: &std::path::Path, age: std::time::Duration) {
		std::fs::File::options()
			.write(true)
			.open(path)
			.unwrap()
			.set_modified(std::time::SystemTime::now() - age)
			.unwrap();
	}

	#[test]
	fn startup_sweep_keeps_resumable_parts_and_drops_the_rest() {
		let dir = tempfile::tempdir().expect("tempdir");
		let models = dir.path().join("models");
		let cache = dir.path().join("hub");
		let spec = &LLM_MODELS[0];
		let blobs = cache
			.join(format!("models--{}", spec.repo.replace('/', "--")))
			.join("blobs");

		// a quit mid-download: this is what the next launch resumes
		let resumable = part_path(&blobs.join(spec.sha256));
		touch(&resumable, 1000);
		// one of OUR staging files under a hash no catalog entry pins
		// (an old pin)
		let stale_pin = part_path(&blobs.join("deadbeef"));
		touch(&stale_pin, 10);
		// legacy app-dir staging file (interrupted migration copy)
		let legacy = models.join("whatever.gguf.part");
		touch(&legacy, 10);
		// another tool's repo: not ours to clean
		let foreign = cache
			.join("models--someone--else")
			.join("blobs")
			.join("x.part");
		touch(&foreign, 10);
		// finished blobs are never touched
		let blob = blobs.join(spec.sha256);
		touch(&blob, 10);

		sweep_stale_part_files(&models, &cache);

		assert!(
			resumable.exists(),
			"a fresh catalog .part is kept for resume"
		);
		assert!(!stale_pin.exists(), "a .part nothing can resume is removed");
		assert!(!legacy.exists(), "legacy app-dir staging files are removed");
		assert!(
			foreign.exists(),
			"other tools' cache entries are left alone"
		);
		assert!(blob.exists());

		// once it has sat untouched for too long it is reclaimed
		set_age(
			&resumable,
			PART_MAX_AGE + std::time::Duration::from_secs(60),
		);
		sweep_stale_part_files(&models, &cache);
		assert!(!resumable.exists(), "an abandoned .part is reclaimed");
	}

	#[test]
	fn the_sweep_never_touches_another_tools_staging_files_in_a_catalog_repo() {
		// The catalog repos are public ones in the SHARED hub cache: the
		// hf-hub crate stages its own downloads there as `<etag>.part`
		// (sync API) and `<etag>.sync.part` (tokio API). A file this
		// app does not pin - another quantization, ggml-medium.bin - is
		// not its junk, however old.
		let dir = tempfile::tempdir().expect("tempdir");
		let models = dir.path().join("models");
		let cache = dir.path().join("hub");
		let spec = &LLM_MODELS[0];
		let blobs = cache
			.join(format!("models--{}", spec.repo.replace('/', "--")))
			.join("blobs");

		let other_file = blobs.join(format!("{}.part", "ab".repeat(32)));
		touch(&other_file, 10);
		let other_file_old = blobs.join(format!("{}.part", "cd".repeat(32)));
		touch(&other_file_old, 10);
		set_age(
			&other_file_old,
			PART_MAX_AGE + std::time::Duration::from_secs(60),
		);
		// hf-hub's tokio staging name, even for a file this app pins
		let tokio_api = blobs.join(format!("{}.sync.part", spec.sha256));
		touch(&tokio_api, 10);
		// `<pinned sha>.part` written to moments ago: a transfer of the
		// same file by another tool, in flight right now
		let in_flight = blobs.join(format!("{}.part", spec.sha256));
		touch(&in_flight, 1000);

		sweep_stale_part_files(&models, &cache);

		assert!(other_file.exists(), "an unpinned file's .part is not ours");
		assert!(other_file_old.exists(), "...at any age");
		assert!(tokio_api.exists(), "hf-hub's tokio staging file survives");
		assert!(in_flight.exists(), "a .part still being written is left");
		assert!(
			!part_path(&blobs.join(spec.sha256)).exists(),
			"and it is not adopted while it may be in use"
		);
	}

	#[test]
	fn a_staging_file_of_an_older_build_is_carried_over_or_reclaimed() {
		let dir = tempfile::tempdir().expect("tempdir");
		let models = dir.path().join("models");
		let cache = dir.path().join("hub");
		let spec = &LLM_MODELS[0];
		let blobs = cache
			.join(format!("models--{}", spec.repo.replace('/', "--")))
			.join("blobs");
		let legacy = blobs.join(format!("{}.part", spec.sha256));
		let current = part_path(&blobs.join(spec.sha256));

		// idle for a while, well within the resume window: the paused
		// download of a build that staged to `<sha>.part` is resumed
		// under the new name
		touch(&legacy, 1000);
		set_age(
			&legacy,
			LEGACY_PART_IDLE + std::time::Duration::from_secs(60),
		);
		sweep_stale_part_files(&models, &cache);
		assert!(!legacy.exists(), "the legacy name is gone");
		assert_eq!(
			std::fs::metadata(&current).expect("carried over").len(),
			1000,
			"its bytes are what the next download resumes from"
		);

		// abandoned past the resume window: reclaimed, as before
		touch(&legacy, 1000);
		set_age(&legacy, PART_MAX_AGE + std::time::Duration::from_secs(60));
		sweep_stale_part_files(&models, &cache);
		assert!(!legacy.exists(), "an abandoned legacy .part is reclaimed");
		assert!(current.exists(), "the current staging file is untouched");
	}

	#[test]
	fn a_fully_staged_file_survives_the_sweep() {
		// every byte staged but never renamed (a pause or quit at the
		// last byte): the next download verifies and publishes it, so
		// the sweep must not throw the finished transfer away; a longer
		// file is junk
		let dir = tempfile::tempdir().expect("tempdir");
		let models = dir.path().join("models");
		let cache = dir.path().join("hub");
		// the smallest pinned file of the catalog keeps the fixture small
		let owned: Vec<super::ModelSpec> = LLM_MODELS
			.iter()
			.chain(super::STT_MODELS.iter())
			.flat_map(super::ModelSpec::all_file_specs)
			.collect();
		let spec = owned
			.iter()
			.min_by_key(|spec| spec.size_bytes)
			.expect("catalog");
		let blobs = cache
			.join(format!("models--{}", spec.repo.replace('/', "--")))
			.join("blobs");
		let complete = part_path(&blobs.join(spec.sha256));
		std::fs::create_dir_all(&blobs).unwrap();
		let file = std::fs::File::create(&complete).unwrap();
		file.set_len(spec.size_bytes).unwrap();
		drop(file);

		sweep_stale_part_files(&models, &cache);
		assert!(complete.exists(), "a complete staging file is kept");

		let file = std::fs::File::options()
			.write(true)
			.open(&complete)
			.unwrap();
		file.set_len(spec.size_bytes + 1).unwrap();
		drop(file);
		sweep_stale_part_files(&models, &cache);
		assert!(!complete.exists(), "an oversized staging file is junk");
	}
}
