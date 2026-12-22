//! The HuggingFace hub cache: repo/blob/snapshot paths, legacy migration,
//! and verified cache removal.

use std::path::{Path, PathBuf};

use super::super::catalog::{ModelSpec, LLM_MODELS, STT_MODELS};
use super::stream::part_path;

pub fn model_url(spec: &ModelSpec, endpoint: &str) -> String {
	format!(
		"{}/{}/resolve/{}/{}",
		endpoint, spec.repo, spec.revision, spec.filename
	)
}

/// Every hub-cache directory a model file could already live in, in
/// huggingface_hub precedence order: `HF_HUB_CACHE`, then the legacy
/// `HUGGINGFACE_HUB_CACHE`, then `HF_HOME/hub`, then
/// `$XDG_CACHE_HOME/huggingface/hub` (the Python client honors XDG; the
/// Rust hf-hub crate does not - probing costs nothing), then the
/// platform-independent default `~/.cache/huggingface/hub` (HF uses
/// ~/.cache even on macOS/Windows, never the platform cache dirs).
/// Discovery is read-only, so extra candidates are harmless.
pub fn hf_hub_cache_candidates() -> Vec<PathBuf> {
	hub_cache_candidates_from(|var| std::env::var(var).ok(), dirs::home_dir())
}

/// A cache location read from an environment variable, or None when it
/// names no usable directory:
/// - blank counts as unset (the XDG spec says so, and joining `hub`
///   onto an empty `HF_HOME` would otherwise yield the relative `hub`);
/// - a leading `~` is the home directory, as huggingface_hub expands it;
/// - a relative path is ignored: it would resolve against whatever
///   directory the app happened to be launched from, so the models
///   would move (or "vanish") between launches.
fn env_cache_path(value: Option<String>, home: Option<&Path>) -> Option<PathBuf> {
	let value = value?;
	let value = value.trim();
	if value.is_empty() {
		return None;
	}
	let path = if value == "~" {
		home?.to_path_buf()
	} else if let Some(rest) = value
		.strip_prefix("~/")
		.or_else(|| value.strip_prefix("~\\"))
	{
		home?.join(rest)
	} else {
		PathBuf::from(value)
	};
	path.is_absolute().then_some(path)
}

/// [`hf_hub_cache_candidates`] over an injected environment and home
/// directory (pure, so the precedence and the rejection rules are
/// testable without touching the process environment).
fn hub_cache_candidates_from(
	env: impl Fn(&str) -> Option<String>,
	home: Option<PathBuf>,
) -> Vec<PathBuf> {
	let mut candidates: Vec<PathBuf> = Vec::new();
	let mut push = |p: Option<PathBuf>| {
		if let Some(p) = p {
			if !candidates.contains(&p) {
				candidates.push(p);
			}
		}
	};
	let home_dir = home.as_deref();
	for var in ["HF_HUB_CACHE", "HUGGINGFACE_HUB_CACHE"] {
		push(env_cache_path(env(var), home_dir));
	}
	// the variable is validated BEFORE the subdirectory is joined on
	push(env_cache_path(env("HF_HOME"), home_dir).map(|p| p.join("hub")));
	push(
		env_cache_path(env("XDG_CACHE_HOME"), home_dir).map(|p| p.join("huggingface").join("hub")),
	);
	push(
		home.as_ref()
			.map(|home| home.join(".cache").join("huggingface").join("hub")),
	);
	candidates
}

/// Locate `spec`'s file inside a HuggingFace hub cache directory
/// (`models--<org>--<repo>/snapshots/<rev>/<filename>`), restricted to
/// entries that can be the pinned file:
///
/// 1. a snapshot link that resolves to `blobs/<pinned sha256>` (the
///    normal layout of our own downloads and of huggingface tooling
///    for the same bytes) wins, whichever snapshot is newest;
/// 2. otherwise the newest snapshot whose regular file (the
///    hardlink/copy layout) has the pinned length.
///
/// A same-named file of another length - a different upstream
/// revision another tool fetched, or a truncated copy - is never
/// returned: it is not the pinned model, and returning it would report
/// a model as present that the app must not load.
pub fn hf_cache_model_path(cache_dir: &Path, spec: &ModelSpec) -> Option<PathBuf> {
	let repo_dir = hf_repo_dir(cache_dir, spec);
	let snapshots = repo_dir.join("snapshots");
	// a hardlinked/copied entry of our blob has the blob's length; a
	// published blob always has the pinned size, so the two agree
	// outside fixtures
	let blob_len = std::fs::metadata(hf_blob_path(cache_dir, spec))
		.ok()
		.map(|m| m.len());
	let mut best: Option<(std::time::SystemTime, PathBuf)> = None;
	for entry in std::fs::read_dir(&snapshots).ok()?.flatten() {
		let candidate = entry.path().join(spec.filename);
		let Ok(meta) = std::fs::metadata(&candidate) else {
			continue;
		};
		if !meta.is_file() {
			continue;
		}
		let links_to_pin = std::fs::read_link(&candidate)
			.ok()
			.is_some_and(|target| target.file_name().is_some_and(|n| n == spec.sha256));
		if links_to_pin {
			return Some(candidate);
		}
		if meta.len() != spec.size_bytes && Some(meta.len()) != blob_len {
			continue;
		}
		let modified = entry
			.metadata()
			.ok()
			.and_then(|m| m.modified().ok())
			.unwrap_or(std::time::SystemTime::UNIX_EPOCH);
		if best.as_ref().is_none_or(|(t, _)| modified > *t) {
			best = Some((modified, candidate));
		}
	}
	best.map(|(_, path)| path)
}

/// The one cache directory Brainstory writes into: the first
/// environment-configured candidate, else the default. Discovery reads
/// every candidate; writes need exactly one target.
pub fn primary_hub_cache() -> PathBuf {
	hf_hub_cache_candidates()
		.into_iter()
		.next()
		.unwrap_or_else(|| {
			dirs::home_dir()
				.unwrap_or_else(|| PathBuf::from("."))
				.join(".cache")
				.join("huggingface")
				.join("hub")
		})
}

fn hf_repo_dir(cache: &Path, spec: &ModelSpec) -> PathBuf {
	cache.join(format!("models--{}", spec.repo.replace('/', "--")))
}

/// The content-addressed blob for this model: `blobs/<pinned sha256>`,
/// the same name huggingface tooling uses for LFS files, so a blob we
/// download or migrate is deduped against theirs automatically.
pub fn hf_blob_path(cache: &Path, spec: &ModelSpec) -> PathBuf {
	hf_repo_dir(cache, spec).join("blobs").join(spec.sha256)
}

/// Link a blob into a snapshot under `snapshots/<sha>/<filename>`,
/// trying a relative symlink (the standard layout) first, then a
/// hardlink (Windows without symlink privileges, a filesystem without
/// symlinks such as exFAT, or a symlink that doesn't resolve), then a
/// copy - on every platform. Idempotent; a dead link, or a regular
/// entry that does not hold the pinned bytes, is replaced. The caller
/// vouches for the blob: it was verified (or just downloaded) before.
pub fn materialize_snapshot(cache: &Path, spec: &ModelSpec) -> Result<(), String> {
	materialize_snapshot_in(cache, spec, spec.sha256)
}

/// [`materialize_snapshot`] into `snapshots/<snapshot>/`: a multi-file
/// model publishes its companion files under the MAIN file's snapshot
/// name, so every file of the model sits in one folder (the layout
/// `hf download` produces for a whole repo revision), which is what
/// folder-based loaders (ONNX Runtime models) need.
pub fn materialize_snapshot_in(
	cache: &Path,
	spec: &ModelSpec,
	snapshot: &str,
) -> Result<(), String> {
	let snapshot_dir = hf_repo_dir(cache, spec).join("snapshots").join(snapshot);
	std::fs::create_dir_all(&snapshot_dir).map_err(|e| e.to_string())?;
	let link = snapshot_dir.join(spec.filename);
	let blob = hf_blob_path(cache, spec);
	if let Ok(meta) = link.symlink_metadata() {
		if snapshot_entry_is_current(&link, &meta, &blob, spec) {
			return Ok(());
		}
		// a link that doesn't resolve (e.g. an older build's Windows link
		// with `/` separators), a copy that was cut short (a full disk
		// or a crash mid-copy), or a hardlink/copy of a corrupt blob
		// that has since been replaced: drop it rather than keep a dead
		// or damaged entry the resolver would hand to a model parser
		std::fs::remove_file(&link).map_err(|e| e.to_string())?;
	}
	if !blob.is_file() {
		return Err(format!("blob missing for {}", spec.id));
	}
	// built from components so Windows gets `..\..\blobs\<sha>`: it
	// creates a symlink whose relative target uses `/` without complaint,
	// but never resolves it
	let rel: PathBuf = ["..", "..", "blobs", spec.sha256].iter().collect();
	publish_snapshot_entry(&blob, &link, |link| symlink_file(&rel, link))
}

/// Whether an existing snapshot entry already publishes the blob: a
/// link that resolves, or a regular file (the hardlink/copy fallback)
/// with the pinned bytes. Its length alone proves nothing: a hardlink
/// or copy of a corrupt blob keeps the old bytes, at the same length,
/// after the blob was replaced. Hashing is affordable because this only
/// runs when a blob is (re)published, never on an ordinary launch.
/// With no blob to replace it from, a regular file is kept as it is.
fn snapshot_entry_is_current(
	link: &Path,
	meta: &std::fs::Metadata,
	blob: &Path,
	spec: &ModelSpec,
) -> bool {
	if meta.file_type().is_symlink() {
		return link.is_file();
	}
	if !meta.is_file() {
		return false;
	}
	match std::fs::metadata(blob) {
		Ok(blob_meta) => {
			blob_meta.len() == meta.len() && snapshot_file_is_pinned(link, meta, spec) == Some(true)
		}
		Err(_) => true,
	}
}

fn symlink_file(target: &Path, link: &Path) -> std::io::Result<()> {
	#[cfg(target_family = "unix")]
	{
		std::os::unix::fs::symlink(target, link)
	}
	#[cfg(target_os = "windows")]
	{
		std::os::windows::fs::symlink_file(target, link)
	}
}

/// Publish `blob` at `link` without copying it: a symlink that
/// resolves, else a hardlink. False when the filesystem allows neither.
fn link_snapshot_entry(
	blob: &Path,
	link: &Path,
	symlink: impl FnOnce(&Path) -> std::io::Result<()>,
) -> bool {
	if symlink(link).is_ok() && link.is_file() {
		return true;
	}
	let _ = std::fs::remove_file(link);
	std::fs::hard_link(blob, link).is_ok()
}

/// How many of the bytes a download of `spec` needs are already on the
/// cache volume, for the free-space check: the staged `.part` prefix,
/// or the whole file when its blob landed earlier and only the snapshot
/// entry is missing. A finished blob counts only where the entry can be
/// linked to it - where publishing means a second full copy, that copy
/// still needs its room.
pub fn download_bytes_on_disk(cache: &Path, spec: &ModelSpec) -> u64 {
	download_bytes_on_disk_with(cache, spec, |blob| {
		// Probed in the blobs dir itself. The name is a staging name of
		// no pinned file, so the startup sweep removes a leftover.
		let mut probe = blob.as_os_str().to_os_string();
		probe.push(".probe");
		let probe = part_path(Path::new(&probe));
		let _ = std::fs::remove_file(&probe);
		let linked = link_snapshot_entry(blob, &probe, |link| {
			symlink_file(Path::new(spec.sha256), link)
		});
		let _ = std::fs::remove_file(&probe);
		linked
	})
}

fn download_bytes_on_disk_with(
	cache: &Path,
	spec: &ModelSpec,
	can_link: impl FnOnce(&Path) -> bool,
) -> u64 {
	let blob = hf_blob_path(cache, spec);
	let finished = std::fs::symlink_metadata(&blob)
		.is_ok_and(|meta| meta.is_file() && meta.len() == spec.size_bytes);
	if finished && can_link(&blob) {
		return spec.size_bytes;
	}
	std::fs::metadata(part_path(&blob))
		.map(|meta| meta.len())
		.unwrap_or(0)
}

/// Publish `blob` at `link`: the symlink when it can be created AND
/// resolves, else a hardlink, else a copy. The copy is staged under a
/// temporary name and renamed into place, so a copy that fails part
/// way (the volume fills up) never leaves a truncated file under the
/// name the resolver reads.
fn publish_snapshot_entry(
	blob: &Path,
	link: &Path,
	symlink: impl FnOnce(&Path) -> std::io::Result<()>,
) -> Result<(), String> {
	if link_snapshot_entry(blob, link, symlink) {
		return Ok(());
	}
	let staged = part_path(link);
	let copied = std::fs::copy(blob, &staged)
		.and_then(|_| sync_file(&staged))
		.and_then(|_| std::fs::rename(&staged, link));
	if let Err(e) = copied {
		let _ = std::fs::remove_file(&staged);
		return Err(e.to_string());
	}
	Ok(())
}

/// Flush a file this process just wrote to disk. Opened for writing
/// where possible (flushing a read-only handle is refused on Windows);
/// a copy that inherited a read-only mode is flushed through a read
/// handle, which unix accepts.
fn sync_file(path: &Path) -> std::io::Result<()> {
	std::fs::OpenOptions::new()
		.write(true)
		.open(path)
		.or_else(|_| std::fs::File::open(path))?
		.sync_all()
}

/// Flush a directory's entries (a rename or a new link in it) to disk
/// where the platform lets a directory be opened for that. Best
/// effort: a failure is logged, never fatal.
fn sync_dir(dir: &Path) {
	#[cfg(target_family = "unix")]
	if let Err(e) = std::fs::File::open(dir).and_then(|d| d.sync_all()) {
		log::warn!("could not sync {}: {e}", dir.display());
	}
	#[cfg(not(target_family = "unix"))]
	let _ = dir;
}

/// Streaming sha256 of a file, lowercase hex.
fn sha256_of_file(path: &Path) -> Option<String> {
	use sha2::{Digest, Sha256};
	let mut file = std::fs::File::open(path).ok()?;
	let mut hasher = Sha256::new();
	let mut buf = vec![0u8; 1024 * 1024];
	use std::io::Read;
	loop {
		let n = file.read(&mut buf).ok()?;
		if n == 0 {
			break;
		}
		hasher.update(&buf[..n]);
	}
	Some(
		hasher
			.finalize()
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect(),
	)
}

/// One-time migration: move legacy app-dir model files into the hub
/// cache so one copy serves Brainstory and every other HF tool. The
/// source is hash-verified first - a corrupt or foreign file must never
/// be copied into a content-addressed store under a sha it doesn't
/// have. An existing blob counts as "already cached" only once its
/// bytes verify against the pin, and the app copy is dropped only
/// after a verified blob is published under a snapshot the resolver
/// can read, so every failure leaves a usable copy behind.
pub fn migrate_legacy_models(models_dir: &Path, cache: &Path) {
	for spec in LLM_MODELS.iter().chain(STT_MODELS.iter()) {
		migrate_one(models_dir, cache, spec);
	}
}

/// Migrate a single spec's app-dir file into the cache (separate so
/// tests can drive it with fixture specs instead of the catalog pins).
///
/// Ordering contract (verify-then-delete): the app-dir copy is the
/// last known-good source, so it is deleted only after the destination
/// is independently usable - a blob whose streamed sha256 matches the
/// pin AND a snapshot entry that resolves (the resolver in state.rs
/// reads `snapshots/<rev>/<filename>`, never a bare blob). Same-volume
/// and cross-volume moves share the stage/verify/publish ordering: a
/// same-volume rename would move the only good copy to a staging name
/// nothing resolves, while a hardlink (same volume) or a copy (across
/// volumes) leaves the app copy discoverable until the published blob
/// plus snapshot replace it. The staged bytes are flushed to disk
/// before they are published, so a power loss cannot leave a short
/// blob behind a deleted original. Every failure
/// path keeps either the untouched original or a verified copy, and
/// the whole migration is idempotent, so a retry after an
/// interruption is always safe.
fn migrate_one(models_dir: &Path, cache: &Path, spec: &ModelSpec) {
	migrate_one_with(models_dir, cache, spec, &MigrationIo::REAL)
}

/// The two filesystem operations of a migration that tests need to
/// steer: staging by hardlink (unavailable across volumes) and the
/// free-space reading that decides whether a full copy may start.
struct MigrationIo {
	hard_link: fn(&Path, &Path) -> std::io::Result<()>,
	available_space: fn(&Path) -> std::io::Result<u64>,
}

impl MigrationIo {
	const REAL: MigrationIo = MigrationIo {
		hard_link: |source, link| std::fs::hard_link(source, link),
		available_space: |dir| fs4::available_space(dir),
	};
}

/// Scratch room a migration copy leaves free beyond the model itself,
/// so filling the volume to the last byte never starves the app's own
/// writes (its database lives on the same disk in the default layout).
const MIGRATION_SPACE_MARGIN: u64 = 64 * 1024 * 1024;

fn migrate_one_with(models_dir: &Path, cache: &Path, spec: &ModelSpec, io: &MigrationIo) {
	let app_file = models_dir.join(spec.filename);
	let blob = hf_blob_path(cache, spec);

	// Fast path: nothing to migrate and the cache is already in its
	// final state. This runs on EVERY launch for EVERY catalog model,
	// so it must stay cheap: re-verifying the multi-GB blobs below on
	// every startup cost tens of seconds before the engines could
	// load, leaving the UI reporting "no model set up" for most of a
	// minute. The hash-verified paths only run when there is actual
	// migration or healing work to decide.
	if !app_file.is_file() && hf_cache_model_path(cache, spec).is_some() {
		return;
	}

	// An existing hash-named blob is trusted only after its BYTES
	// verify (size short-circuit + streamed sha256) against the pin:
	// the name alone proves nothing, and a corrupt blob must never get
	// the good app copy deleted. A blob that cannot be read is
	// uncertainty, not validity - keep everything, retry next launch.
	let blob_meta = std::fs::metadata(&blob);
	if let Err(e) = &blob_meta {
		if e.kind() != std::io::ErrorKind::NotFound {
			log::warn!(
				"cannot inspect the cache blob of {}: {e}; leaving the app copy in place",
				spec.id
			);
			return;
		}
	}
	let blob_exists = blob_meta.is_ok();
	let mut blob_verified = false;
	if let Ok(meta) = &blob_meta {
		if meta.is_file() {
			match snapshot_file_is_pinned(&blob, meta, spec) {
				Some(true) => blob_verified = true,
				// present but not the pinned bytes: the publish below
				// repairs the sha-named slot with the real content
				Some(false) => {}
				None => {
					log::warn!(
						"cannot verify the cache blob of {}: leaving the app copy in place",
						spec.id
					);
					return;
				}
			}
		}
	}

	if !app_file.is_file() {
		// Nothing to migrate. Still make an already-verified blob
		// discoverable: the pre-fix ordering renamed the app copy into
		// the blob before publishing the snapshot, so an interrupted
		// run could leave an undiscoverable blob and no app copy.
		if blob_verified {
			if let Err(e) = materialize_snapshot(cache, spec) {
				log::warn!("could not create the cache snapshot for {}: {e}", spec.id);
			}
		} else if blob_exists {
			log::warn!(
				"the cached copy of {} does not match the pinned content; re-download the model to repair it",
				spec.id
			);
		}
		return;
	}

	if !blob_verified {
		// The app copy is the migration source: it must BE the pinned
		// content before anything is published under the pinned name.
		let app_meta = match std::fs::metadata(&app_file) {
			Ok(meta) => meta,
			Err(e) => {
				log::warn!(
					"cannot inspect the app copy of {}: {e}; leaving it in place",
					spec.id
				);
				return;
			}
		};
		let Some(blobs_dir) = blob.parent() else {
			return;
		};
		if let Err(e) = std::fs::create_dir_all(blobs_dir) {
			log::warn!("could not create the cache blobs dir: {e}");
			return;
		}
		// Stage under the temp name first, verify, then publish: a
		// partial or bad copy never lands under the final name, and the
		// app copy stays put until the blob is published.
		//
		// On the same volume the staging entry is a hardlink to the app
		// copy: no second multi-GB copy, no extra disk space, and the
		// bytes verified below ARE the staged bytes. Only when linking
		// is impossible (another volume, a filesystem without
		// hardlinks) is the file really copied - and only after
		// checking that it fits, BEFORE the multi-GB hash: a copy that
		// can only end in a full disk would otherwise be re-hashed,
		// re-attempted and deleted again on every launch, holding back
		// the engine load each time and starving the app's other writes
		// while the volume is full.
		let tmp = part_path(&blob);
		let _ = std::fs::remove_file(&tmp);
		// (a symlinked app copy is copied: a hardlink would link the
		// symlink itself and dangle once the app entry is removed)
		let app_is_regular = std::fs::symlink_metadata(&app_file)
			.map(|meta| meta.file_type().is_file())
			.unwrap_or(false);
		let linked = app_is_regular && (io.hard_link)(&app_file, &tmp).is_ok();
		if !linked {
			let needed = app_meta.len().saturating_add(MIGRATION_SPACE_MARGIN);
			match (io.available_space)(blobs_dir) {
				Ok(available) if available < needed => {
					log::warn!(
						"leaving {} in the app models dir: the hub cache volume has {available} bytes free and the copy needs {needed}",
						spec.id
					);
					return;
				}
				Ok(_) => {}
				// an unreadable free-space figure is no reason to refuse:
				// the copy itself reports a full disk
				Err(e) => log::warn!("could not read the free space of the hub cache volume: {e}"),
			}
		}
		match snapshot_file_is_pinned(&app_file, &app_meta, spec) {
			Some(true) => {}
			Some(false) => {
				log::warn!(
					"leaving {} in the app models dir: its content does not match the pinned hash",
					spec.id
				);
				let _ = std::fs::remove_file(&tmp);
				return;
			}
			None => {
				log::warn!(
					"leaving {} in the app models dir: its content could not be verified",
					spec.id
				);
				let _ = std::fs::remove_file(&tmp);
				return;
			}
		}
		if !linked {
			if let Err(e) = std::fs::copy(&app_file, &tmp) {
				log::warn!("could not copy {} into the cache: {e}", spec.id);
				let _ = std::fs::remove_file(&tmp);
				return;
			}
			// verify the staged bytes before publishing them: a faulty
			// disk must not put unverified content under the pinned name
			let staged = std::fs::metadata(&tmp)
				.ok()
				.and_then(|meta| snapshot_file_is_pinned(&tmp, &meta, spec));
			if staged != Some(true) {
				log::warn!(
					"the staged copy of {} did not verify ({staged:?}); keeping the app copy",
					spec.id
				);
				let _ = std::fs::remove_file(&tmp);
				return;
			}
			// The read-back above can be answered from the page cache:
			// make the copied bytes durable BEFORE they are published
			// and the app copy is dropped, or a power loss in between
			// could leave a short blob under the pinned name and no
			// original. (A hardlinked staging entry is the app copy's
			// own, long since written data.)
			if let Err(e) = sync_file(&tmp) {
				log::warn!(
					"could not flush the staged copy of {} to disk: {e}; keeping the app copy",
					spec.id
				);
				let _ = std::fs::remove_file(&tmp);
				return;
			}
		}
		// atomic publish. A unix rename replaces an existing entry;
		// where it cannot (Windows over an existing file, or a non-file
		// squatting on the name and refusing removal), the failure
		// keeps the app copy - and the removal only ever targets a
		// blob this run already proved unpinned, never verified data.
		if let Err(e) = std::fs::rename(&tmp, &blob).or_else(|first| {
			std::fs::remove_file(&blob)
				.and_then(|_| std::fs::rename(&tmp, &blob))
				.map_err(|_| first)
		}) {
			log::warn!("could not migrate {} into the cache: {e}", spec.id);
			let _ = std::fs::remove_file(&tmp);
			return;
		}
		sync_dir(blobs_dir);
	}

	// The blob is verified; publish the snapshot BEFORE dropping the
	// app copy - a bare blob is not discoverable, so the snapshot is
	// what completes the migration.
	if let Err(e) = materialize_snapshot(cache, spec) {
		log::warn!(
			"could not create the cache snapshot for {}: {e}; keeping the app copy",
			spec.id
		);
		return;
	}
	if hf_cache_model_path(cache, spec).is_none() {
		log::warn!(
			"the cache snapshot of {} did not resolve; keeping the app copy",
			spec.id
		);
		return;
	}
	// the snapshot entry must be as durable as the blob before the
	// original goes
	sync_dir(&hf_repo_dir(cache, spec).join("snapshots").join(spec.sha256));
	// A verified, discoverable destination exists: the app copy is now
	// redundant. A failed removal is harmless - the next launch
	// retries it through the verified-blob path above.
	if let Err(e) = std::fs::remove_file(&app_file) {
		log::warn!(
			"migrated {} but could not remove the redundant app copy: {e}",
			spec.id
		);
		return;
	}
	log::info!("migrated {} into the hub cache", spec.id);
}

/// Whether some snapshot entry still links to `blobs/<sha>`, from a
/// scan that actually completed. An unreadable directory or entry is
/// returned as `Err` - uncertainty, never absence: the caller must
/// retain the blob rather than prune it on a failed scan. A broken
/// symlink references nothing. Neither does a non-symlink entry (the
/// hardlink or copy fallback, e.g. on Windows without the symlink
/// privilege): it holds its bytes itself - a hardlink keeps the data
/// alive after the `blobs/<sha>` name goes, a copy never shared it -
/// so pruning the blob cannot break it. Counting such entries as
/// references kept every blob of a repo with several models (or of a
/// multi-file model) forever, because some unrelated regular file was
/// always present.
fn blob_referenced(snapshots_dir: &Path, sha: &str) -> Result<bool, String> {
	let revs = std::fs::read_dir(snapshots_dir)
		.map_err(|e| format!("cannot scan {}: {e}", snapshots_dir.display()))?;
	for rev in revs {
		let rev = rev.map_err(|e| format!("cannot scan {}: {e}", snapshots_dir.display()))?;
		let rev_dir = rev.path();
		if !rev_dir.is_dir() {
			continue;
		}
		let entries = std::fs::read_dir(&rev_dir)
			.map_err(|e| format!("cannot scan {}: {e}", rev_dir.display()))?;
		for entry in entries {
			let entry = entry.map_err(|e| format!("cannot scan {}: {e}", rev_dir.display()))?;
			let file_type = entry
				.file_type()
				.map_err(|e| format!("cannot inspect {}: {e}", entry.path().display()))?;
			let path = entry.path();
			if file_type.is_symlink() {
				// a link that does not resolve references nothing
				if !path.is_file() {
					continue;
				}
				match std::fs::read_link(&path) {
					Ok(target) => {
						if target.file_name().map(|n| n == sha).unwrap_or(false) {
							return Ok(true);
						}
					}
					Err(_) => return Ok(true), // unreadable link: conservatively in use
				}
			}
			// not a symlink: a hardlink or copied fallback entry depends
			// on no blob name (see above)
		}
	}
	Ok(false)
}

/// Whether a regular file (a snapshot entry's hardlink/copy fallback,
/// e.g. on Windows, a hash-named blob, or an app-dir model copy)
/// holds the pinned content: the catalog size short-circuits before
/// any hashing, then the streamed sha256 must match the pin. `None` =
/// could not verify (a read error): the caller must retain the file.
fn snapshot_file_is_pinned(
	target: &Path,
	meta: &std::fs::Metadata,
	spec: &ModelSpec,
) -> Option<bool> {
	if spec.size_bytes > 0 && meta.len() != spec.size_bytes {
		return Some(false);
	}
	sha256_of_file(target).map(|hash| hash.eq_ignore_ascii_case(spec.sha256))
}

/// Snapshot regular files of `spec` verified against the pin BEFORE the
/// engine-slot claim, keyed by path: `Some(true)` = pinned (removable),
/// `Some(false)` = same name, foreign content, `None` = could not verify
/// (must be retained). Symlinks are not hashed and not listed - the
/// delete-time check for them is a cheap readlink.
pub type VerifiedSnapshotFiles = std::collections::HashMap<std::path::PathBuf, Option<bool>>;

/// Pre-verify (hash) the snapshot files a later [`remove_cached_model`]
/// would need to check, so multi-GB hashing never runs while the delete
/// flow holds the engine-slot claim. A file that appears after this scan
/// is still hashed by [`remove_cached_model`] itself.
pub fn verified_snapshot_files(caches: &[PathBuf], spec: &ModelSpec) -> VerifiedSnapshotFiles {
	let mut verified = std::collections::HashMap::new();
	for cache in caches {
		let snapshots = hf_repo_dir(cache, spec).join("snapshots");
		let Ok(revs) = std::fs::read_dir(&snapshots) else {
			continue;
		};
		for rev in revs.flatten() {
			let target = rev.path().join(spec.filename);
			let Ok(meta) = target.symlink_metadata() else {
				continue;
			};
			if meta.file_type().is_symlink() || !meta.file_type().is_file() {
				continue;
			}
			let pinned = snapshot_file_is_pinned(&target, &meta, spec);
			verified.insert(target, pinned);
		}
	}
	verified
}

/// Remove this model's cache entry from its own catalog repo, kept
/// for the pinned content only - never a same-named file that holds
/// something else. A snapshot link goes when its target is
/// `blobs/<pinned sha>`; a regular file only after its size matches
/// the catalog and its streamed sha256 matches the pin; anything
/// unidentifiable (read errors, unresolvable links) is retained and
/// logged, so a delete cannot break another tool's revision (worst
/// case, a tool whose snapshot was intentionally kept re-downloads a
/// blob we removed as unreferenced). `verified` carries the hashes of
/// files already checked before the caller took its exclusive claim.
pub fn remove_cached_model(
	cache: &Path,
	spec: &ModelSpec,
	verified: &VerifiedSnapshotFiles,
) -> Result<bool, String> {
	let repo_dir = hf_repo_dir(cache, spec);
	let snapshots = repo_dir.join("snapshots");
	if !snapshots.is_dir() {
		return Ok(false);
	}
	let mut removed = false;
	let revs = match std::fs::read_dir(&snapshots) {
		Ok(revs) => revs,
		Err(e) => {
			log::warn!(
				"could not list {}: {e}; no snapshot entry was removed",
				snapshots.display()
			);
			return Ok(false);
		}
	};
	for rev in revs {
		let rev = match rev {
			Ok(rev) => rev,
			Err(e) => {
				log::warn!("could not read a snapshot revision entry: {e}");
				continue;
			}
		};
		let target = rev.path().join(spec.filename);
		let meta = match target.symlink_metadata() {
			Ok(meta) => meta,
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
			Err(e) => {
				log::warn!("skipping {}: cannot inspect it: {e}", target.display());
				continue;
			}
		};
		let file_type = meta.file_type();
		if file_type.is_symlink() {
			let targets_pin = std::fs::read_link(&target)
				.ok()
				.and_then(|t| t.file_name().map(|n| n == spec.sha256));
			match targets_pin {
				Some(true) => {
					std::fs::remove_file(&target).map_err(|e| e.to_string())?;
					removed = true;
				}
				Some(false) => {} // a different revision's link to other content
				None => log::warn!("skipping {}: cannot resolve the link", target.display()),
			}
		} else if file_type.is_file() {
			// The pre-claim scan already hashed what it saw; only an
			// entry that appeared afterwards pays the hash here (the rare
			// path the pre-scan exists to avoid).
			let pinned = verified
				.get(&target)
				.copied()
				.flatten()
				.or_else(|| snapshot_file_is_pinned(&target, &meta, spec));
			match pinned {
				Some(true) => {
					std::fs::remove_file(&target).map_err(|e| e.to_string())?;
					removed = true;
				}
				Some(false) => {} // same name, different content: not ours
				None => log::warn!("skipping {}: cannot verify its content", target.display()),
			}
		} else {
			log::warn!(
				"skipping {}: not a file the app published",
				target.display()
			);
		}
	}
	let blob = hf_blob_path(cache, spec);
	if blob.is_file() {
		match blob_referenced(&snapshots, spec.sha256) {
			Ok(false) => {
				std::fs::remove_file(&blob).map_err(|e| e.to_string())?;
				removed = true;
			}
			// a completed scan found a live reference, or the scan
			// itself failed: either way the blob stays
			Ok(true) => {}
			Err(e) => log::warn!(
				"retaining the blob of {}: the reference scan did not complete: {e}",
				spec.id
			),
		}
	}
	Ok(removed)
}

#[cfg(test)]
mod hf_cache_tests {
	#[cfg(target_family = "unix")]
	use super::hf_cache_model_path;
	use super::{model_url, LLM_MODELS, STT_MODELS};

	#[test]
	fn parakeet_download_urls_pin_the_encoder_and_companions() {
		let endpoint = "https://hf.example";
		let model = STT_MODELS
			.iter()
			.find(|spec| spec.id == "parakeet-tdt-0.6b-v3")
			.expect("Parakeet catalog entry");
		let prefix = concat!(
			"https://hf.example/istupakov/parakeet-tdt-0.6b-v3-onnx/resolve/",
			"676e7dfc730a954fba4463b3c03611ab513fa273/"
		);
		let urls: Vec<_> = model
			.all_file_specs()
			.iter()
			.map(|file| model_url(file, endpoint))
			.collect();
		assert_eq!(
			urls,
			[
				"encoder-model.int8.onnx",
				"decoder_joint-model.int8.onnx",
				"nemo128.onnx",
				"vocab.txt",
			]
			.map(|name| format!("{prefix}{name}"))
		);
	}

	#[test]
	fn every_download_url_names_the_pinned_commit() {
		// size and sha256 are pinned, so the URL must name the commit
		// that holds those bytes: `resolve/main/` breaks every shipped
		// build the day upstream re-uploads the file
		let endpoint = "https://hf.example";
		for spec in LLM_MODELS.iter().chain(STT_MODELS.iter()) {
			for file in spec.all_file_specs() {
				assert!(
					file.revision.len() == 40
						&& file.revision.chars().all(|c| c.is_ascii_hexdigit()),
					"{} ({}) is not pinned to a commit: {}",
					spec.id,
					file.filename,
					file.revision
				);
				assert_eq!(
					model_url(&file, endpoint),
					format!(
						"{endpoint}/{}/resolve/{}/{}",
						file.repo, file.revision, file.filename
					)
				);
			}
		}
	}

	/// A catalog-shaped fixture whose pinned sha and size match `content`.
	#[cfg(target_family = "unix")]
	fn spec_for(content: &[u8]) -> super::ModelSpec {
		use sha2::{Digest, Sha256};
		let mut spec = LLM_MODELS[0].clone();
		let hex: String = Sha256::digest(content)
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect();
		spec.sha256 = Box::leak(hex.into_boxed_str());
		spec.size_bytes = content.len() as u64;
		spec
	}

	/// Set a snapshot revision directory's mtime (what "newest" reads).
	#[cfg(target_family = "unix")]
	fn set_dir_age(dir: &std::path::Path, age: std::time::Duration) {
		std::fs::File::open(dir)
			.expect("open dir")
			.set_modified(std::time::SystemTime::now() - age)
			.expect("set dir mtime");
	}

	#[cfg(target_family = "unix")]
	#[test]
	fn hf_cache_layout_resolves_and_picks_the_newest_snapshot() {
		let dir = tempfile::tempdir().expect("tempdir");
		let content = b"pinned model bytes";
		let spec = spec_for(content);
		let repo_dir = dir
			.path()
			.join(format!("models--{}", spec.repo.replace('/', "--")))
			.join("snapshots");

		// two snapshot revisions BOTH carry a regular file of the pinned
		// length (the hardlink/copy layout): the newer revision wins,
		// whichever order the directory lists them in
		let rev_a = repo_dir.join("aaaa");
		let rev_b = repo_dir.join("bbbb");
		for rev in [&rev_a, &rev_b] {
			std::fs::create_dir_all(rev).unwrap();
			std::fs::write(rev.join(spec.filename), content).unwrap();
		}
		let hour = std::time::Duration::from_secs(3600);
		set_dir_age(&rev_a, hour * 2);
		set_dir_age(&rev_b, hour);
		assert_eq!(
			hf_cache_model_path(dir.path(), &spec),
			Some(rev_b.join(spec.filename)),
			"the newer snapshot wins"
		);
		// swap the ages: the answer follows the mtime, not the name
		set_dir_age(&rev_a, hour);
		set_dir_age(&rev_b, hour * 2);
		assert_eq!(
			hf_cache_model_path(dir.path(), &spec),
			Some(rev_a.join(spec.filename)),
			"the newer snapshot wins regardless of listing order"
		);

		// a snapshot without the file is skipped
		std::fs::remove_file(rev_a.join(spec.filename)).unwrap();
		assert_eq!(
			hf_cache_model_path(dir.path(), &spec),
			Some(rev_b.join(spec.filename))
		);
		// no snapshot with the file -> None
		std::fs::remove_file(rev_b.join(spec.filename)).unwrap();
		assert_eq!(hf_cache_model_path(dir.path(), &spec), None);
	}

	#[cfg(target_family = "unix")]
	#[test]
	fn the_pinned_snapshot_wins_over_a_newer_foreign_revision() {
		// `hf download` of a newer upstream revision for another tool
		// leaves a newer snapshot with the same filename: it is not
		// the pinned model and must never shadow (or stand in for) it
		let dir = tempfile::tempdir().expect("tempdir");
		let content = b"pinned model bytes";
		let spec = spec_for(content);
		let blob = super::hf_blob_path(dir.path(), &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, content).unwrap();
		super::materialize_snapshot(dir.path(), &spec).expect("publish");
		let snapshots = blob.parent().unwrap().parent().unwrap().join("snapshots");
		let pinned = snapshots.join(spec.sha256);
		let foreign = snapshots.join("0123456789abcdef0123456789abcdef01234567");
		std::fs::create_dir_all(&foreign).unwrap();
		std::fs::write(
			foreign.join(spec.filename),
			b"a newer upstream revision, other bytes",
		)
		.unwrap();
		set_dir_age(&pinned, std::time::Duration::from_secs(7200));

		assert_eq!(
			hf_cache_model_path(dir.path(), &spec),
			Some(pinned.join(spec.filename)),
			"the link to blobs/<pinned sha> wins over a newer snapshot"
		);

		// with the pinned entry gone, the foreign revision does not
		// count as the model: nothing resolves, so the app offers a
		// download instead of loading unpinned bytes
		std::fs::remove_file(pinned.join(spec.filename)).unwrap();
		assert_eq!(hf_cache_model_path(dir.path(), &spec), None);
	}

	#[test]
	fn cache_candidates_ignore_blank_and_relative_values_and_expand_the_home() {
		use super::hub_cache_candidates_from;
		use std::path::PathBuf;
		let home = std::env::temp_dir().join("home-fixture");
		let default = home.join(".cache").join("huggingface").join("hub");
		let candidates = |vars: &[(&str, &str)]| {
			let vars: Vec<(String, String)> = vars
				.iter()
				.map(|(k, v)| (k.to_string(), v.to_string()))
				.collect();
			hub_cache_candidates_from(
				move |name| {
					vars.iter()
						.find(|(key, _)| key == name)
						.map(|(_, value)| value.clone())
				},
				Some(home.clone()),
			)
		};

		// An empty HF_HOME / XDG_CACHE_HOME is "unset" (the XDG spec
		// says so): joining `hub` onto it gave the RELATIVE path `hub`,
		// which then beat the default and put multi-GB models under
		// whatever directory the app was launched from.
		assert_eq!(
			candidates(&[
				("HF_HUB_CACHE", ""),
				("HUGGINGFACE_HUB_CACHE", "   "),
				("HF_HOME", ""),
				("XDG_CACHE_HOME", " "),
			]),
			vec![default.clone()]
		);
		// relative values are ignored for the same reason
		assert_eq!(
			candidates(&[("HF_HOME", "hf"), ("XDG_CACHE_HOME", "cache/dir")]),
			vec![default.clone()]
		);
		// a leading `~` is the home directory, as huggingface_hub reads it
		assert_eq!(
			candidates(&[("HF_HOME", "~/hf"), ("HF_HUB_CACHE", "~")]),
			vec![home.clone(), home.join("hf").join("hub"), default.clone()]
		);
		// precedence, trimming and de-duplication of absolute values
		let abs = |name: &str| -> PathBuf { std::env::temp_dir().join(name) };
		let as_str = |path: &PathBuf| path.to_string_lossy().into_owned();
		assert_eq!(
			candidates(&[
				("XDG_CACHE_HOME", &as_str(&abs("xdg"))),
				("HF_HOME", &as_str(&abs("hfhome"))),
				("HUGGINGFACE_HUB_CACHE", &as_str(&abs("hubcache"))),
				("HF_HUB_CACHE", &format!("  {}  ", as_str(&abs("hubcache")))),
			]),
			vec![
				abs("hubcache"),
				abs("hfhome").join("hub"),
				abs("xdg").join("huggingface").join("hub"),
				default,
			]
		);
		// no home directory and nothing configured: no candidate at all
		assert!(hub_cache_candidates_from(|_| None, None).is_empty());
	}

	#[test]
	fn endpoint_resolution_setting_env_default_precedence() {
		use crate::models::ai_settings::resolve_hf_endpoint;
		let default = "https://huggingface.co";
		// setting wins over everything, trimmed
		assert_eq!(
			resolve_hf_endpoint(" https://hf-mirror.com/ ", Some("https://other.example")),
			"https://hf-mirror.com"
		);
		// empty setting falls to the env var
		assert_eq!(
			resolve_hf_endpoint("", Some("https://hf-mirror.com/")),
			"https://hf-mirror.com"
		);
		// blank-only setting counts as empty
		assert_eq!(
			resolve_hf_endpoint("   ", Some("https://hf-mirror.com")),
			"https://hf-mirror.com"
		);
		// neither set: the default
		assert_eq!(resolve_hf_endpoint("", None), default);
	}
}
#[cfg(test)]
mod cache_storage_tests {
	use super::super::stream::part_path;
	use super::LLM_MODELS;
	use super::{
		hf_blob_path, hf_cache_model_path, materialize_snapshot, migrate_one, remove_cached_model,
	};
	// the pre-scan tests are unix-only (symlinks); the import must be too,
	// or Windows sees an unused import
	#[cfg(target_family = "unix")]
	use super::verified_snapshot_files;
	use sha2::{Digest, Sha256};

	fn sha256_hex(bytes: &[u8]) -> String {
		Sha256::digest(bytes)
			.iter()
			.map(|b| format!("{b:02x}"))
			.collect()
	}

	/// A spec-shaped fixture whose pinned sha AND size match `content`,
	/// so migration/removal identify it like a real catalog model.
	fn spec_for(content: &[u8]) -> super::ModelSpec {
		let mut spec = LLM_MODELS[0].clone();
		spec.sha256 = Box::leak(sha256_hex(content).into_boxed_str());
		spec.size_bytes = content.len() as u64;
		spec
	}

	/// [`spec_for`]; kept as a separate name where the pinned size is
	/// the point of the test (content identification).
	fn pinned_spec(content: &[u8]) -> super::ModelSpec {
		spec_for(content)
	}

	/// Set unix permission bits on `path`.
	#[cfg(target_family = "unix")]
	fn chmod(path: &std::path::Path, mode: u32) {
		use std::os::unix::fs::PermissionsExt;
		let mut perms = std::fs::metadata(path).unwrap().permissions();
		perms.set_mode(mode);
		std::fs::set_permissions(path, perms).unwrap();
	}

	/// Whether permission bits bind this process. They do not for root
	/// (a container, some CI jobs): a mode-000 file stays readable and
	/// a mode-555 directory writable, so a test that injects a failure
	/// through chmod cannot inject anything there and has to skip - it
	/// would otherwise fail on correct code.
	#[cfg(target_family = "unix")]
	fn permissions_are_enforced() -> bool {
		let dir = tempfile::tempdir().expect("tempdir");
		let probe = dir.path().join("probe");
		std::fs::write(&probe, b"x").unwrap();
		chmod(&probe, 0o000);
		let enforced = std::fs::File::open(&probe).is_err();
		chmod(&probe, 0o644);
		if !enforced {
			eprintln!("skipped: permission bits are not enforced for this user (root?)");
		}
		enforced
	}

	#[test]
	fn materialize_publishes_a_blob_and_resolves_through_the_snapshot() {
		let cache = tempfile::tempdir().expect("tempdir");
		let content = b"model bytes";
		let spec = spec_for(content);
		let blob = hf_blob_path(cache.path(), &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, content).unwrap();

		materialize_snapshot(cache.path(), &spec).expect("materialize");
		// idempotent
		materialize_snapshot(cache.path(), &spec).expect("materialize again");

		let found = hf_cache_model_path(cache.path(), &spec).expect("resolved");
		assert_eq!(std::fs::read(&found).unwrap(), content);
	}

	#[test]
	fn materialize_repairs_a_snapshot_link_that_does_not_resolve() {
		let cache = tempfile::tempdir().expect("tempdir");
		let content = b"model bytes";
		let spec = spec_for(content);
		let blob = hf_blob_path(cache.path(), &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, content).unwrap();
		let snapshot = blob
			.parent()
			.unwrap()
			.parent()
			.unwrap()
			.join("snapshots")
			.join(spec.sha256);
		std::fs::create_dir_all(&snapshot).unwrap();
		let link = snapshot.join(spec.filename);
		// a dead link: on Windows the `/`-separated target older builds
		// wrote (it never resolves there), elsewhere a missing blob name
		#[cfg(target_os = "windows")]
		if std::os::windows::fs::symlink_file(format!("../../blobs/{}", spec.sha256), &link)
			.is_err()
		{
			return; // no symlink privilege: no dead link can exist
		}
		#[cfg(target_family = "unix")]
		std::os::unix::fs::symlink("../../blobs/missing", &link).unwrap();
		assert!(!link.is_file(), "precondition: the link is dead");

		materialize_snapshot(cache.path(), &spec).expect("materialize");
		let found = hf_cache_model_path(cache.path(), &spec).expect("resolved");
		assert_eq!(std::fs::read(&found).unwrap(), content);
	}

	#[test]
	fn migration_moves_verified_files_and_dedupes_existing_blobs() {
		let dir = tempfile::tempdir().expect("tempdir");
		let models = dir.path().join("models");
		let cache = dir.path().join("hub");
		std::fs::create_dir_all(&models).unwrap();

		let good = b"good model content";
		let good_spec = spec_for(good);
		let good_app = models.join(good_spec.filename);
		std::fs::write(&good_app, good).unwrap();

		// wrong-content file: must stay in the app dir untouched
		let mut bad_spec = spec_for(b"different bytes");
		// pin bad_spec's sha to something the file does NOT have

		bad_spec.sha256 = "deadbeef";
		bad_spec.filename = "stale-file.gguf";
		let bad_app = models.join(bad_spec.filename);
		std::fs::write(&bad_app, b"stale content").unwrap();

		// pre-existing blob: the app copy is redundant and just removed
		let mut dup_spec = spec_for(b"already cached");
		dup_spec.filename = "dup.gguf";
		let dup_blob = hf_blob_path(&cache, &dup_spec);
		std::fs::create_dir_all(dup_blob.parent().unwrap()).unwrap();
		std::fs::write(&dup_blob, b"already cached").unwrap();
		std::fs::write(models.join(dup_spec.filename), b"already cached").unwrap();

		migrate_one(&models, &cache, &good_spec);
		migrate_one(&models, &cache, &bad_spec);
		migrate_one(&models, &cache, &dup_spec);

		// good: moved into the blob, published, app copy gone
		assert!(!good_app.exists(), "app copy removed after migration");
		assert_eq!(
			std::fs::read(hf_blob_path(&cache, &good_spec)).unwrap(),
			good
		);
		assert!(hf_cache_model_path(&cache, &good_spec).is_some());

		// bad: left alone (content does not match the pin)
		assert!(bad_app.exists(), "unverifiable file stays in the app dir");
		assert!(!hf_blob_path(&cache, &bad_spec).exists());

		// dup: blob already present, app copy dropped, snapshot exists
		assert!(!models.join(dup_spec.filename).exists());
		assert!(hf_cache_model_path(&cache, &dup_spec).is_some());
	}

	/// The migration regressions share one shape: an app-dir source,
	/// a cache the test corrupts/blocks, and assertions that a usable
	/// copy survives every injected failure.
	fn migration_fixture(
		_tag: &str,
	) -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
		let dir = tempfile::tempdir().expect("tempdir");
		let models = dir.path().join("models");
		let cache = dir.path().join("hub");
		std::fs::create_dir_all(&models).expect("models dir");
		(dir, models, cache)
	}

	#[test]
	fn a_corrupt_cached_blob_never_costs_the_good_app_copy() {
		// A hash-named blob whose bytes do not match the pin must
		// be treated as absent and replaced, never trusted by filename
		// - deleting the good app copy on its word would leave the
		// user with a corrupt, load-failing model
		let (_dir, models, cache) = migration_fixture("corrupt");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let app = models.join(spec.filename);
		std::fs::write(&app, good).unwrap();

		// the corrupt blob is fully published: same length as the pin
		// (only the streamed sha256 can tell it apart) plus a live
		// snapshot link - exactly the state the filename-trusting
		// ordering leaves behind
		let blob = hf_blob_path(&cache, &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, b"badd model content").unwrap();
		materialize_snapshot(&cache, &spec).expect("corrupt snapshot setup");

		migrate_one(&models, &cache, &spec);

		assert_eq!(
			std::fs::read(&blob).unwrap(),
			good.to_vec(),
			"the corrupt blob is replaced by the verified app content"
		);
		let found = hf_cache_model_path(&cache, &spec).expect("the snapshot resolves");
		assert_eq!(
			std::fs::read(&found).unwrap(),
			good.to_vec(),
			"the model ends usable"
		);
		assert!(
			!app.exists(),
			"the app copy goes only once the destination holds verified bytes"
		);
		assert!(!part_path(&blob).exists(), "no staging junk is left");
	}

	#[cfg(target_family = "unix")]
	#[test]
	fn an_unverifiable_blob_never_deletes_the_app_copy() {
		if !permissions_are_enforced() {
			return;
		}
		// a blob that cannot be READ is uncertainty, not validity: the
		// app copy is the only provably-good copy and must survive
		use std::os::unix::fs::PermissionsExt;
		let (_dir, models, cache) = migration_fixture("unreadable");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let app = models.join(spec.filename);
		std::fs::write(&app, good).unwrap();

		let blob = hf_blob_path(&cache, &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		// same length as the pin so the size short-circuit cannot answer
		std::fs::write(&blob, b"locked-away-bytes!").unwrap();
		let mut perms = std::fs::metadata(&blob).unwrap().permissions();
		perms.set_mode(0o000);
		std::fs::set_permissions(&blob, perms).unwrap();

		migrate_one(&models, &cache, &spec);

		assert!(
			app.is_file(),
			"the app copy is never dropped on an unverifiable blob"
		);
		assert_eq!(std::fs::read(&app).unwrap(), good.to_vec());
		let mut perms = std::fs::metadata(&blob).unwrap().permissions();
		perms.set_mode(0o644);
		std::fs::set_permissions(&blob, perms).unwrap();
		assert!(
			!part_path(&blob).exists(),
			"no staging junk beside the retained blob"
		);
	}

	#[test]
	fn migration_publishes_the_snapshot_before_dropping_the_app_copy() {
		// A snapshot that cannot be created (here: a regular file
		// squatting on the revision dir) must leave the app copy in
		// place - a bare blob is not discoverable by the resolver
		let (_dir, models, cache) = migration_fixture("blocked");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let app = models.join(spec.filename);
		std::fs::write(&app, good).unwrap();

		let repo = cache.join(format!("models--{}", spec.repo.replace('/', "--")));
		std::fs::create_dir_all(repo.join("snapshots")).unwrap();
		std::fs::write(repo.join("snapshots").join(spec.sha256), b"not a dir").unwrap();

		migrate_one(&models, &cache, &spec);

		// the failure keeps a usable copy: the untouched app file...
		assert_eq!(
			std::fs::read(&app).unwrap(),
			good.to_vec(),
			"the app copy survives a snapshot-publishing failure"
		);
		// ...plus the already-verified blob as retry fodder
		assert_eq!(
			std::fs::read(hf_blob_path(&cache, &spec)).unwrap(),
			good.to_vec()
		);
		assert!(
			hf_cache_model_path(&cache, &spec).is_none(),
			"no snapshot could be published"
		);
		assert!(!part_path(&hf_blob_path(&cache, &spec)).exists());

		// once the blockage is gone, the retry completes cleanly
		std::fs::remove_file(repo.join("snapshots").join(spec.sha256)).unwrap();
		migrate_one(&models, &cache, &spec);
		assert!(!app.exists(), "the retry retires the app copy");
		assert_eq!(
			std::fs::read(hf_cache_model_path(&cache, &spec).expect("resolves")).unwrap(),
			good.to_vec()
		);
	}

	#[test]
	fn migration_heals_a_missing_snapshot_when_the_app_copy_is_already_gone() {
		// the previous ordering renamed the app copy into the blob and
		// only then failed to publish the snapshot, leaving nothing
		// discoverable; the fixed migration repairs that state instead
		// of skipping it (no app file to act on)
		let (_dir, models, cache) = migration_fixture("heal");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let blob = hf_blob_path(&cache, &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, good).unwrap();

		migrate_one(&models, &cache, &spec);

		let found =
			hf_cache_model_path(&cache, &spec).expect("the verified blob becomes discoverable");
		assert_eq!(std::fs::read(&found).unwrap(), good.to_vec());

		// a blob that fails verification gets no snapshot: linking it
		// would advertise corrupt bytes as a usable model
		let mut corrupt = pinned_spec(b"entirely elsewhere");
		corrupt.filename = "corrupt.gguf";
		let corrupt_blob = hf_blob_path(&cache, &corrupt);
		std::fs::create_dir_all(corrupt_blob.parent().unwrap()).unwrap();
		std::fs::write(&corrupt_blob, b"junk bytes").unwrap();
		migrate_one(&models, &cache, &corrupt);
		assert!(
			hf_cache_model_path(&cache, &corrupt).is_none(),
			"corrupt bytes are never published as a model"
		);
	}

	#[test]
	fn an_already_resolving_cache_skips_blob_verification_at_startup() {
		// no app file and a snapshot that already resolves: the cache is
		// in its final state, so startup migration does NOTHING - in
		// particular it must not re-hash the multi-GB blobs of every
		// downloaded model on every launch, which kept the engines from
		// loading for most of a minute. Even a blob whose bytes went bad
		// under the pinned name is left untouched here: with no
		// migration decision to make, verification has nothing to say,
		// and a genuinely bad model is caught at engine-load time.
		let (_dir, models, cache) = migration_fixture("fast-path");
		let spec = pinned_spec(b"original content");
		let blob = hf_blob_path(&cache, &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, b"original content").unwrap();
		materialize_snapshot(&cache, &spec).expect("snapshot");
		// the blob's bytes silently go bad under the pinned name after
		// the snapshot already resolves
		std::fs::write(&blob, b"rotten bytes!!").unwrap();

		migrate_one(&models, &cache, &spec);

		// nothing was rewritten or "repaired", and the model still
		// resolves through the snapshot
		assert_eq!(
			std::fs::read(&blob).unwrap(),
			b"rotten bytes!!".to_vec(),
			"startup must not rewrite cache content it has no migration decision about"
		);
		assert!(hf_cache_model_path(&cache, &spec).is_some());
	}

	#[test]
	fn same_volume_migration_is_complete_and_repeatable() {
		let (_dir, models, cache) = migration_fixture("same");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let app = models.join(spec.filename);
		std::fs::write(&app, good).unwrap();

		migrate_one(&models, &cache, &spec);
		assert!(!app.exists(), "the app copy is retired");
		let blob = hf_blob_path(&cache, &spec);
		assert_eq!(std::fs::read(&blob).unwrap(), good.to_vec());
		let found = hf_cache_model_path(&cache, &spec).expect("the snapshot resolves");
		assert_eq!(std::fs::read(&found).unwrap(), good.to_vec());
		assert!(!part_path(&blob).exists());

		// repeatable: later runs change nothing and fail nothing
		migrate_one(&models, &cache, &spec);
		migrate_one(&models, &cache, &spec);
		assert!(!app.exists());
		assert_eq!(std::fs::read(&blob).unwrap(), good.to_vec());
		assert!(hf_cache_model_path(&cache, &spec).is_some());
	}

	#[test]
	fn cross_volume_migration_copies_verifies_and_publishes() {
		// separate roots stand in for separate volumes; same-volume and
		// cross-volume moves share the temp-copy/verify/publish
		// ordering, so this drives exactly the cross-volume path
		let models_root = tempfile::tempdir().expect("tempdir");
		let cache_root = tempfile::tempdir().expect("tempdir");
		let models = models_root.path().to_path_buf();
		let cache = cache_root.path().join("hub");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let app = models.join(spec.filename);
		std::fs::write(&app, good).unwrap();

		migrate_one(&models, &cache, &spec);
		assert!(!app.exists(), "the app copy is retired");
		assert_eq!(
			std::fs::read(hf_blob_path(&cache, &spec)).unwrap(),
			good.to_vec()
		);
		assert_eq!(
			std::fs::read(hf_cache_model_path(&cache, &spec).expect("resolves")).unwrap(),
			good.to_vec()
		);
	}

	#[test]
	fn an_interrupted_migration_retries_cleanly() {
		// interrupted mid-copy: a partial staging file plus the intact
		// app copy; the retry must converge and leave no junk behind
		let (_dir, models, cache) = migration_fixture("retry-copy");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let app = models.join(spec.filename);
		std::fs::write(&app, good).unwrap();
		let blob = hf_blob_path(&cache, &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(part_path(&blob), &good[..5]).unwrap(); // interrupted staging

		migrate_one(&models, &cache, &spec);
		assert!(!app.exists(), "the retry completes the migration");
		assert_eq!(std::fs::read(&blob).unwrap(), good.to_vec());
		assert!(hf_cache_model_path(&cache, &spec).is_some());
		assert!(
			!part_path(&blob).exists(),
			"no staging junk survives the retry"
		);

		// interrupted between publish and cleanup: the verified blob
		// and the app copy coexist; the retry dedupes them
		let (_dir, models, cache) = migration_fixture("retry-dedup");
		let mut spec2 = pinned_spec(good);
		spec2.filename = "second.gguf";
		let app2 = models.join(spec2.filename);
		std::fs::write(&app2, good).unwrap();
		let blob2 = hf_blob_path(&cache, &spec2);
		std::fs::create_dir_all(blob2.parent().unwrap()).unwrap();
		std::fs::write(&blob2, good).unwrap(); // published, cleanup never ran

		migrate_one(&models, &cache, &spec2);
		assert!(!app2.exists(), "the redundant copy goes on the retry");
		assert_eq!(std::fs::read(&blob2).unwrap(), good.to_vec());
		assert!(hf_cache_model_path(&cache, &spec2).is_some());
	}

	#[cfg(target_family = "unix")]
	#[test]
	fn migration_survives_a_readonly_blobs_dir() {
		if !permissions_are_enforced() {
			return;
		}
		// a copy that cannot even start leaves the original untouched
		use std::os::unix::fs::PermissionsExt;
		let (_dir, models, cache) = migration_fixture("ro");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let app = models.join(spec.filename);
		std::fs::write(&app, good).unwrap();
		let blob = hf_blob_path(&cache, &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		let mut perms = std::fs::metadata(blob.parent().unwrap())
			.unwrap()
			.permissions();
		perms.set_mode(0o555);
		std::fs::set_permissions(blob.parent().unwrap(), perms).unwrap();

		migrate_one(&models, &cache, &spec);

		assert_eq!(
			std::fs::read(&app).unwrap(),
			good.to_vec(),
			"the app copy survives the failed copy"
		);
		assert!(!blob.exists());
		assert!(!part_path(&blob).exists(), "no staging junk on failure");
		let mut perms = std::fs::metadata(blob.parent().unwrap())
			.unwrap()
			.permissions();
		perms.set_mode(0o755);
		std::fs::set_permissions(blob.parent().unwrap(), perms).unwrap();
	}

	#[test]
	fn migration_survives_a_directory_squatting_on_the_blob_name() {
		// publishing over a directory fails: the app copy must survive
		// and the squatting entry must not be damaged
		let (_dir, models, cache) = migration_fixture("dir");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let app = models.join(spec.filename);
		std::fs::write(&app, good).unwrap();
		let blob = hf_blob_path(&cache, &spec);
		std::fs::create_dir_all(&blob).unwrap(); // a directory, not a file
		std::fs::write(blob.join("inner.txt"), b"foreign").unwrap();

		migrate_one(&models, &cache, &spec);

		assert_eq!(
			std::fs::read(&app).unwrap(),
			good.to_vec(),
			"the app copy survives the failed publish"
		);
		assert!(
			blob.join("inner.txt").is_file(),
			"the foreign entry is untouched"
		);
		assert!(!part_path(&blob).exists(), "no staging junk");
	}

	#[test]
	fn a_corrupt_source_is_preserved_untouched_and_reported() {
		// the source must BE the pinned content before anything is
		// published under the pinned name; a file that is not (here:
		// same length, one byte off - only the sha256 catches it)
		// stays exactly as it was (the mismatch is reported through
		// the warn! log, the pre-existing reporting path)
		let (_dir, models, cache) = migration_fixture("source");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let app = models.join(spec.filename);
		let corrupt = b"goad model content";
		std::fs::write(&app, corrupt).unwrap();

		migrate_one(&models, &cache, &spec);

		assert_eq!(
			std::fs::read(&app).unwrap(),
			corrupt.to_vec(),
			"the unverifiable source is untouched"
		);
		assert!(
			!hf_blob_path(&cache, &spec).exists(),
			"nothing is published under the pinned name"
		);
		assert!(hf_cache_model_path(&cache, &spec).is_none());
	}

	#[cfg(target_family = "unix")]
	#[test]
	fn the_pre_scan_classifies_snapshot_files_before_the_claim() {
		let cache = tempfile::tempdir().expect("tempdir");
		let content = b"pinned model bytes";
		let spec = pinned_spec(content);
		let blob = hf_blob_path(cache.path(), &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, content).unwrap();
		// the app's own revision: a link on unix, which the pre-scan skips
		materialize_snapshot(cache.path(), &spec).expect("materialize");
		let snapshots = blob.parent().unwrap().parent().unwrap().join("snapshots");

		// a foreign regular file with the same name and different content
		let foreign = snapshots.join("foreign-rev");
		std::fs::create_dir_all(&foreign).unwrap();
		std::fs::write(foreign.join(spec.filename), b"someone else's").unwrap();
		// a regular file holding the pinned content
		let pinned_rev = snapshots.join("regular-pinned");
		std::fs::create_dir_all(&pinned_rev).unwrap();
		std::fs::write(pinned_rev.join(spec.filename), content).unwrap();

		let verified = verified_snapshot_files(&[cache.path().to_path_buf()], &spec);
		assert_eq!(verified.len(), 2, "symlinks are not hashed: {verified:?}");
		assert_eq!(
			verified.get(&foreign.join(spec.filename)),
			Some(&Some(false)),
			"foreign content is classified, not removed"
		);
		assert_eq!(
			verified.get(&pinned_rev.join(spec.filename)),
			Some(&Some(true)),
			"pinned content is pre-verified"
		);
	}

	#[cfg(target_family = "unix")]
	#[test]
	fn remove_prunes_snapshots_and_only_unreferenced_blobs() {
		let cache = tempfile::tempdir().expect("tempdir");
		let content = b"shared model bytes";
		let spec = spec_for(content);
		let blob = hf_blob_path(cache.path(), &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, content).unwrap();
		materialize_snapshot(cache.path(), &spec).expect("materialize");

		// a second snapshot revision sharing the blob (as another tool
		// would have created it)
		let repo_snapshots = blob.parent().unwrap().parent().unwrap().join("snapshots");
		let other = repo_snapshots.join("realcommit");
		std::fs::create_dir_all(&other).unwrap();
		std::os::unix::fs::symlink(
			std::path::Path::new("../../blobs").join(spec.sha256),
			other.join("different-name.gguf"),
		)
		.unwrap();

		// delete: both snapshot links go, blob kept while referenced
		assert!(remove_cached_model(cache.path(), &spec, &Default::default()).expect("remove"));
		assert!(!hf_cache_model_path(cache.path(), &spec).is_some());
		assert!(
			blob.is_file(),
			"blob survives while another snapshot references it"
		);

		// the other tool's link is the only thing holding the blob now
		assert!(
			!remove_cached_model(cache.path(), &spec, &Default::default()).expect("no-op remove")
		);
		assert!(blob.is_file(), "still referenced: kept");
		// once that link is gone too, the next remove prunes the blob
		std::fs::remove_file(other.join("different-name.gguf")).unwrap();
		assert!(
			remove_cached_model(cache.path(), &spec, &Default::default()).expect("prune remove")
		);
		assert!(!blob.is_file(), "unreferenced blob is pruned");
	}

	#[cfg(target_family = "unix")]
	#[test]
	fn remove_spares_a_different_revision_with_the_same_filename() {
		// Two revisions carry the same filename; only the pinned
		// content is ours, so only the pinned revision's entry may go
		let cache = tempfile::tempdir().expect("tempdir");
		let content = b"pinned model bytes";
		let spec = pinned_spec(content);
		let blob = hf_blob_path(cache.path(), &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, content).unwrap();
		materialize_snapshot(cache.path(), &spec).expect("materialize");

		let snapshots = blob.parent().unwrap().parent().unwrap().join("snapshots");
		// a foreign revision with a same-named REGULAR file (different
		// content, different size)
		let regular_rev = snapshots.join("regular-rev");
		std::fs::create_dir_all(&regular_rev).unwrap();
		std::fs::write(
			regular_rev.join(spec.filename),
			b"a foreign revision of the model",
		)
		.unwrap();
		// a foreign revision with a same-named LINK to a different blob
		let link_rev = snapshots.join("link-rev");
		std::fs::create_dir_all(&link_rev).unwrap();
		std::os::unix::fs::symlink(
			std::path::Path::new("../../blobs").join("deadbeef"),
			link_rev.join(spec.filename),
		)
		.unwrap();
		// an unrelated file in the pinned revision: never a candidate
		std::fs::write(snapshots.join(spec.sha256).join("unrelated.txt"), b"notes").unwrap();

		assert!(remove_cached_model(cache.path(), &spec, &Default::default()).expect("remove"));
		// the pinned revision's link is gone...
		assert!(!snapshots.join(spec.sha256).join(spec.filename).exists());
		// ...and everything that is not the pinned content survives
		assert_eq!(
			std::fs::read(regular_rev.join(spec.filename)).unwrap(),
			b"a foreign revision of the model".to_vec(),
			"a different revision's same-named file must not be removed by filename alone"
		);
		assert!(
			link_rev.join(spec.filename).symlink_metadata().is_ok(),
			"a different revision's same-named link must survive"
		);
		assert!(
			snapshots.join(spec.sha256).join("unrelated.txt").is_file(),
			"unrelated filenames are untouched"
		);
	}

	#[test]
	fn remove_verifies_regular_file_snapshots_by_content() {
		// the hardlink/copy fallback layout (e.g. Windows): revisions
		// hold same-named REGULAR files - only the pinned content goes
		let cache = tempfile::tempdir().expect("tempdir");
		let content = b"pinned model bytes";
		let spec = pinned_spec(content);
		let blob = hf_blob_path(cache.path(), &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, content).unwrap();

		let snapshots = blob.parent().unwrap().parent().unwrap().join("snapshots");
		let pinned_rev = snapshots.join("pinned-rev");
		let forged_rev = snapshots.join("forged-rev");
		let shorter_rev = snapshots.join("shorter-rev");
		for rev in [&pinned_rev, &forged_rev, &shorter_rev] {
			std::fs::create_dir_all(rev).unwrap();
		}
		std::fs::write(pinned_rev.join(spec.filename), content).unwrap();
		// same length as the pin, one byte different: only the
		// streamed sha256 can tell them apart
		std::fs::write(forged_rev.join(spec.filename), b"pinned model bytez").unwrap();
		std::fs::write(shorter_rev.join(spec.filename), b"tiny").unwrap();

		assert!(remove_cached_model(cache.path(), &spec, &Default::default()).expect("remove"));
		assert!(
			!pinned_rev.join(spec.filename).exists(),
			"a regular file whose streamed hash matches the pin is removed"
		);
		assert!(
			forged_rev.join(spec.filename).is_file(),
			"same size but different content: retained"
		);
		assert!(
			shorter_rev.join(spec.filename).is_file(),
			"a size that contradicts the catalog: retained without hashing"
		);

		// repeat deletion: nothing left that identifies as pinned
		assert!(
			!remove_cached_model(cache.path(), &spec, &Default::default()).expect("no-op remove")
		);
	}

	#[cfg(target_family = "unix")]
	#[test]
	fn remove_retains_broken_links_that_do_not_target_the_pin() {
		let cache = tempfile::tempdir().expect("tempdir");
		let content = b"pinned model bytes";
		let spec = pinned_spec(content);
		let blob = hf_blob_path(cache.path(), &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, content).unwrap();
		materialize_snapshot(cache.path(), &spec).expect("materialize");

		let snapshots = blob.parent().unwrap().parent().unwrap().join("snapshots");
		// a revision whose same-named entry is a dead link to a
		// different blob: not the pinned model, so not ours to remove
		let dead = snapshots.join("dead-rev");
		std::fs::create_dir_all(&dead).unwrap();
		std::os::unix::fs::symlink(
			std::path::Path::new("../../blobs").join("0123dead"),
			dead.join(spec.filename),
		)
		.unwrap();
		assert!(
			!dead.join(spec.filename).is_file(),
			"precondition: the link is broken"
		);

		remove_cached_model(cache.path(), &spec, &Default::default()).expect("remove");
		assert!(
			dead.join(spec.filename).symlink_metadata().is_ok(),
			"a broken link to a different blob is not the pinned model"
		);
	}

	#[cfg(target_family = "unix")]
	#[test]
	fn an_unreadable_snapshots_dir_skips_removal_and_retains_the_blob() {
		if !permissions_are_enforced() {
			return;
		}
		use std::os::unix::fs::PermissionsExt;
		let cache = tempfile::tempdir().expect("tempdir");
		let content = b"pinned model bytes";
		let spec = pinned_spec(content);
		let blob = hf_blob_path(cache.path(), &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, content).unwrap();
		materialize_snapshot(cache.path(), &spec).expect("materialize");
		let snapshots = blob.parent().unwrap().parent().unwrap().join("snapshots");

		let mut perms = std::fs::metadata(&snapshots).unwrap().permissions();
		perms.set_mode(0o000);
		std::fs::set_permissions(&snapshots, perms).unwrap();
		let removed = remove_cached_model(cache.path(), &spec, &Default::default());
		let mut perms = std::fs::metadata(&snapshots).unwrap().permissions();
		perms.set_mode(0o755);
		std::fs::set_permissions(&snapshots, perms).unwrap();

		// a scan that cannot run is not "no cache entry": uncertainty
		// skips removal (with a warning) instead of failing or pruning
		assert!(
			!removed.expect("uncertainty is not a hard failure"),
			"nothing is removed when the snapshots dir cannot be listed"
		);
		assert!(
			snapshots
				.join(spec.sha256)
				.join(spec.filename)
				.symlink_metadata()
				.is_ok(),
			"the pinned snapshot entry is retained"
		);
		assert!(blob.is_file(), "the blob is never pruned on a failed scan");
	}

	#[cfg(target_family = "unix")]
	#[test]
	fn an_unreadable_revision_dir_retains_the_blob() {
		if !permissions_are_enforced() {
			return;
		}
		use std::os::unix::fs::PermissionsExt;
		let cache = tempfile::tempdir().expect("tempdir");
		let content = b"pinned model bytes";
		let spec = pinned_spec(content);
		let blob = hf_blob_path(cache.path(), &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, content).unwrap();
		materialize_snapshot(cache.path(), &spec).expect("materialize");
		let snapshots = blob.parent().unwrap().parent().unwrap().join("snapshots");

		// a revision another process made unreadable: whether it
		// references the blob is unknowable
		let locked = snapshots.join("locked-rev");
		std::fs::create_dir_all(&locked).unwrap();
		let mut perms = std::fs::metadata(&locked).unwrap().permissions();
		perms.set_mode(0o000);
		std::fs::set_permissions(&locked, perms).unwrap();

		// our own pinned link is still identified and removed
		assert!(remove_cached_model(cache.path(), &spec, &Default::default()).expect("remove"));

		let mut perms = std::fs::metadata(&locked).unwrap().permissions();
		perms.set_mode(0o755);
		std::fs::set_permissions(&locked, perms).unwrap();

		assert!(
			blob.is_file(),
			"an unreadable revision is uncertainty, not absence: the blob must not be pruned"
		);
	}

	/// Publish `spec`'s blob the way a host without symlinks does: a
	/// REGULAR file (hardlink) under `snapshots/<snapshot>/`.
	fn publish_as_regular_file(
		cache: &std::path::Path,
		spec: &super::ModelSpec,
		snapshot: &str,
		content: &[u8],
	) -> std::path::PathBuf {
		let blob = hf_blob_path(cache, spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, content).unwrap();
		let dir = blob
			.parent()
			.unwrap()
			.parent()
			.unwrap()
			.join("snapshots")
			.join(snapshot);
		std::fs::create_dir_all(&dir).unwrap();
		let entry = dir.join(spec.filename);
		std::fs::hard_link(&blob, &entry).unwrap();
		entry
	}

	#[test]
	fn deleting_one_model_of_a_shared_repo_frees_its_blob_in_the_hardlink_layout() {
		// Windows without the symlink privilege publishes hardlinks.
		// Several catalog models share one repo (six whisper models in
		// ggerganov/whisper.cpp), and a multi-file model keeps all its
		// files in one snapshot folder - so some OTHER regular file is
		// always present. It must not count as a reference to the blob
		// being deleted: the delete reported success while keeping the
		// multi-GB blob, and the next launch re-published the model.
		let cache = tempfile::tempdir().expect("tempdir");
		let kept_content = b"the model that stays";
		let gone_content = b"the model the user deletes";
		let mut kept = pinned_spec(kept_content);
		kept.filename = "ggml-base.bin";
		let mut gone = pinned_spec(gone_content);
		gone.filename = "ggml-large-v3-turbo.bin";
		let kept_entry = publish_as_regular_file(cache.path(), &kept, kept.sha256, kept_content);
		let gone_entry = publish_as_regular_file(cache.path(), &gone, gone.sha256, gone_content);
		// a companion-style neighbour in the deleted model's own folder
		std::fs::write(gone_entry.parent().unwrap().join("vocab.txt"), b"tokens").unwrap();

		assert!(remove_cached_model(cache.path(), &gone, &Default::default()).expect("remove"));

		assert!(!gone_entry.exists(), "the snapshot entry is removed");
		assert!(
			!hf_blob_path(cache.path(), &gone).exists(),
			"the blob is freed: no snapshot LINKS to it"
		);
		assert!(kept_entry.is_file(), "the other model is untouched");
		assert!(hf_blob_path(cache.path(), &kept).is_file());

		// and startup migration has nothing left to re-publish
		let models = cache.path().join("no-app-models");
		std::fs::create_dir_all(&models).unwrap();
		migrate_one(&models, cache.path(), &gone);
		assert!(
			hf_cache_model_path(cache.path(), &gone).is_none(),
			"a deleted model must not come back on the next launch"
		);
	}

	#[test]
	fn a_snapshot_entry_falls_back_to_a_hardlink_and_then_a_copy() {
		use super::publish_snapshot_entry;
		let dir = tempfile::tempdir().expect("tempdir");
		let blob = dir.path().join("blob");
		std::fs::write(&blob, b"model bytes").unwrap();
		let no_symlinks = |_: &std::path::Path| -> std::io::Result<()> {
			Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
		};

		// a filesystem (exFAT) or an account (Windows without Developer
		// Mode) that refuses symlinks: on EVERY platform the entry is
		// still published, instead of failing a finished multi-GB
		// download at its very last step
		let link = dir.path().join("entry.gguf");
		publish_snapshot_entry(&blob, &link, no_symlinks).expect("published without a symlink");
		assert!(
			link.symlink_metadata().unwrap().file_type().is_file(),
			"a regular file stands in for the link"
		);
		assert_eq!(std::fs::read(&link).unwrap(), b"model bytes");

		// a symlink that is created but does not resolve counts as a
		// failed symlink, not as a published entry
		#[cfg(target_family = "unix")]
		{
			let dead = dir.path().join("dead.gguf");
			publish_snapshot_entry(&blob, &dead, |link| {
				std::os::unix::fs::symlink("missing-target", link)
			})
			.expect("published");
			assert_eq!(std::fs::read(&dead).unwrap(), b"model bytes");
		}

		// nothing to link or copy: the failure is reported and no
		// partial entry or staging file is left under the snapshot
		let missing = dir.path().join("no-such-blob");
		let failed = dir.path().join("failed.gguf");
		publish_snapshot_entry(&missing, &failed, no_symlinks).expect_err("no source");
		assert!(failed.symlink_metadata().is_err());
		assert!(part_path(&failed).symlink_metadata().is_err());
	}

	#[test]
	fn materialize_replaces_a_truncated_copy_of_the_blob() {
		// the copy fallback was cut short (a full disk, a crash): the
		// leftover has the right name and the wrong length. Accepting it
		// as "already published" got the app copy deleted by the
		// migration and a re-download reported done for a file that
		// cannot load.
		let cache = tempfile::tempdir().expect("tempdir");
		let content = b"complete model bytes";
		let spec = spec_for(content);
		let blob = hf_blob_path(cache.path(), &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, content).unwrap();
		let snapshot = blob
			.parent()
			.unwrap()
			.parent()
			.unwrap()
			.join("snapshots")
			.join(spec.sha256);
		std::fs::create_dir_all(&snapshot).unwrap();
		let entry = snapshot.join(spec.filename);
		std::fs::write(&entry, &content[..7]).unwrap();

		materialize_snapshot(cache.path(), &spec).expect("materialize");

		assert_eq!(
			std::fs::read(&entry).unwrap(),
			content.to_vec(),
			"the truncated entry is replaced by the whole blob"
		);
		assert_eq!(
			hf_cache_model_path(cache.path(), &spec),
			Some(entry.clone())
		);

		// a full-length regular entry (the intact hardlink/copy layout)
		// is left exactly as it is
		std::fs::remove_file(&entry).unwrap();
		std::fs::write(&entry, content).unwrap();
		materialize_snapshot(cache.path(), &spec).expect("materialize again");
		assert!(entry.symlink_metadata().unwrap().file_type().is_file());
	}

	#[test]
	fn migration_replaces_a_same_length_entry_of_a_corrupt_blob() {
		// the hardlink/copy layout: the entry holds the corrupt bytes
		// itself, so replacing the blob does not repair it. Keeping it
		// for its length got the only good copy deleted.
		let (_dir, models, cache) = migration_fixture("corrupt-hardlink");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let app = models.join(spec.filename);
		std::fs::write(&app, good).unwrap();
		let blob = hf_blob_path(&cache, &spec);
		std::fs::create_dir_all(blob.parent().unwrap()).unwrap();
		std::fs::write(&blob, b"badd model content").unwrap();
		let snapshot = super::hf_repo_dir(&cache, &spec)
			.join("snapshots")
			.join(spec.sha256);
		std::fs::create_dir_all(&snapshot).unwrap();
		std::fs::hard_link(&blob, snapshot.join(spec.filename)).unwrap();

		migrate_one(&models, &cache, &spec);

		let found = hf_cache_model_path(&cache, &spec).expect("the snapshot resolves");
		assert_eq!(std::fs::read(found).unwrap(), good.to_vec());
		assert!(!app.exists(), "the good copy is redundant now");
	}

	#[test]
	fn a_finished_blob_counts_as_downloaded_where_it_can_be_linked() {
		use super::{download_bytes_on_disk, download_bytes_on_disk_with};
		let cache = tempfile::tempdir().expect("tempdir");
		let content = b"complete model bytes";
		let spec = spec_for(content);
		let blob = hf_blob_path(cache.path(), &spec);
		let blobs = blob.parent().unwrap();
		std::fs::create_dir_all(blobs).unwrap();
		assert_eq!(download_bytes_on_disk(cache.path(), &spec), 0);

		// an interrupted transfer: its prefix
		std::fs::write(part_path(&blob), &content[..7]).unwrap();
		assert_eq!(download_bytes_on_disk(cache.path(), &spec), 7);
		std::fs::remove_file(part_path(&blob)).unwrap();

		// a blob of another length is replaced by the download
		std::fs::write(&blob, &content[..9]).unwrap();
		assert_eq!(download_bytes_on_disk(cache.path(), &spec), 0);

		// downloaded and verified, but its snapshot was never
		// published: a retry only links it, and must not be refused for
		// the space of a whole second download
		std::fs::write(&blob, content).unwrap();
		assert_eq!(download_bytes_on_disk(cache.path(), &spec), spec.size_bytes);
		assert_eq!(
			std::fs::read_dir(blobs).unwrap().count(),
			1,
			"the link probe leaves nothing behind"
		);

		// no links on this filesystem: publishing copies the file, and
		// the copy needs its room
		assert_eq!(
			download_bytes_on_disk_with(cache.path(), &spec, |_| false),
			0
		);
	}

	#[test]
	fn a_truncated_snapshot_entry_never_stands_in_for_the_model() {
		// same name, wrong length, and no blob to repair it from: it is
		// not the pinned file, so the migration keeps the app copy
		// until a real destination exists
		let (_dir, models, cache) = migration_fixture("truncated-entry");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let snapshot = cache
			.join(format!("models--{}", spec.repo.replace('/', "--")))
			.join("snapshots")
			.join("some-revision");
		std::fs::create_dir_all(&snapshot).unwrap();
		std::fs::write(snapshot.join(spec.filename), &good[..5]).unwrap();
		assert_eq!(hf_cache_model_path(&cache, &spec), None);

		let app = models.join(spec.filename);
		std::fs::write(&app, good).unwrap();
		migrate_one(&models, &cache, &spec);
		let found = hf_cache_model_path(&cache, &spec).expect("migrated");
		assert_eq!(std::fs::read(found).unwrap(), good.to_vec());
		assert!(!app.exists());
	}

	fn no_hard_links(_: &std::path::Path, _: &std::path::Path) -> std::io::Result<()> {
		Err(std::io::Error::from(std::io::ErrorKind::Unsupported))
	}

	#[test]
	fn a_migration_that_cannot_fit_never_starts_and_keeps_the_app_copy() {
		// another volume (no hardlink) without room for a second copy:
		// the copy is not attempted at all - it could only fill the
		// disk, fail, be cleaned up and repeat on every launch
		let (_dir, models, cache) = migration_fixture("no-room");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let app = models.join(spec.filename);
		std::fs::write(&app, good).unwrap();
		let io = super::MigrationIo {
			hard_link: no_hard_links,
			// one byte short of the model plus the scratch margin
			available_space: |_| Ok(18 + super::MIGRATION_SPACE_MARGIN - 1),
		};
		assert_eq!(good.len(), 18);

		super::migrate_one_with(&models, &cache, &spec, &io);

		assert_eq!(std::fs::read(&app).unwrap(), good.to_vec());
		let blob = hf_blob_path(&cache, &spec);
		assert!(!blob.exists(), "nothing was copied");
		assert!(!part_path(&blob).exists(), "no staging file was started");
		assert!(hf_cache_model_path(&cache, &spec).is_none());

		// with exactly enough room the copy path runs to completion
		let io = super::MigrationIo {
			hard_link: no_hard_links,
			available_space: |_| Ok(18 + super::MIGRATION_SPACE_MARGIN),
		};
		super::migrate_one_with(&models, &cache, &spec, &io);
		assert!(!app.exists(), "the app copy is retired");
		assert_eq!(std::fs::read(&blob).unwrap(), good.to_vec());
		assert!(hf_cache_model_path(&cache, &spec).is_some());
	}

	#[cfg(target_family = "unix")]
	#[test]
	fn a_same_volume_migration_links_instead_of_copying() {
		// the staged entry is a hardlink of the app copy: the blob IS
		// the original file (same inode), so no second multi-GB copy is
		// written and no free space is needed
		use std::os::unix::fs::MetadataExt;
		let (_dir, models, cache) = migration_fixture("link");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let app = models.join(spec.filename);
		std::fs::write(&app, good).unwrap();
		let inode = std::fs::metadata(&app).unwrap().ino();
		let io = super::MigrationIo {
			hard_link: |source, link| std::fs::hard_link(source, link),
			// not a byte free: a copy would be refused
			available_space: |_| Ok(0),
		};

		super::migrate_one_with(&models, &cache, &spec, &io);

		assert!(!app.exists(), "the app copy is retired");
		let blob = hf_blob_path(&cache, &spec);
		assert_eq!(std::fs::metadata(&blob).unwrap().ino(), inode);
		assert_eq!(
			std::fs::read(hf_cache_model_path(&cache, &spec).expect("resolves")).unwrap(),
			good.to_vec()
		);
		assert!(!part_path(&blob).exists());
	}

	#[cfg(target_family = "unix")]
	#[test]
	fn a_symlinked_app_copy_is_copied_not_linked() {
		// hardlinking a symlink would publish the LINK as the blob,
		// which dangles the moment the app entry is removed
		let (dir, models, cache) = migration_fixture("symlinked-app");
		let good = b"good model content";
		let spec = pinned_spec(good);
		let elsewhere = dir.path().join("elsewhere.gguf");
		std::fs::write(&elsewhere, good).unwrap();
		let app = models.join(spec.filename);
		std::os::unix::fs::symlink(&elsewhere, &app).unwrap();

		migrate_one(&models, &cache, &spec);

		let blob = hf_blob_path(&cache, &spec);
		assert!(
			blob.symlink_metadata().unwrap().file_type().is_file(),
			"the blob holds the bytes itself"
		);
		assert_eq!(std::fs::read(&blob).unwrap(), good.to_vec());
		assert!(app.symlink_metadata().is_err(), "the app entry is retired");
	}
}
