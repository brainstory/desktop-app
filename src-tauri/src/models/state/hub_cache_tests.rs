use super::hub_cache_file;
#[cfg(target_family = "unix")]
use crate::models::hf_blob_path;
use crate::models::{CompanionFile, ModelKind, ModelSpec};
use std::path::{Path, PathBuf};

const PINNED: &[u8] = b"the pinned model bytes";

/// A catalog-shaped spec whose pins describe [`PINNED`].
fn spec() -> ModelSpec {
	const NO_COMPANIONS: &[CompanionFile] = &[];
	ModelSpec {
		id: "test-model",
		kind: ModelKind::Llm,
		label: "test",
		description: "test",
		repo: "org/test-model",
		revision: "0000000000000000000000000000000000000000",
		filename: "model.gguf",
		size_bytes: PINNED.len() as u64,
		sha256: "aa11",
		companions: NO_COMPANIONS,
	}
}

fn snapshot_dir(cache: &Path, name: &str) -> PathBuf {
	let dir = cache
		.join("models--org--test-model")
		.join("snapshots")
		.join(name);
	std::fs::create_dir_all(&dir).expect("snapshot dir");
	dir
}

/// Give a snapshot directory a known modification time, so "newest"
/// does not depend on how fast the test ran.
fn set_age(dir: &Path, seconds_ago: u64) {
	let when = std::time::SystemTime::now() - std::time::Duration::from_secs(seconds_ago);
	set_dir_modified(dir, when).expect("set snapshot mtime");
}

#[cfg(target_family = "unix")]
fn set_dir_modified(dir: &Path, when: std::time::SystemTime) -> std::io::Result<()> {
	std::fs::File::open(dir)?.set_modified(when)
}

#[cfg(target_os = "windows")]
fn set_dir_modified(dir: &Path, when: std::time::SystemTime) -> std::io::Result<()> {
	use std::os::windows::fs::OpenOptionsExt;
	// A directory needs FILE_FLAG_BACKUP_SEMANTICS to be opened as a
	// handle; FILE_WRITE_ATTRIBUTES is what set_modified needs.
	const FILE_WRITE_ATTRIBUTES: u32 = 0x0100;
	const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
	std::fs::OpenOptions::new()
		.access_mode(FILE_WRITE_ATTRIBUTES)
		.custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
		.open(dir)?
		.set_modified(when)
}

#[test]
fn a_wrong_sized_file_is_never_resolved() {
	let cache = tempfile::tempdir().expect("tempdir");
	let spec = spec();
	let foreign = snapshot_dir(cache.path(), "foreign-rev");
	std::fs::write(foreign.join(spec.filename), b"truncated").expect("write");
	assert_eq!(
		hub_cache_file(cache.path(), &spec),
		None,
		"a file that cannot be the pinned one is not a downloaded model"
	);
}

#[test]
fn a_newer_foreign_snapshot_does_not_shadow_a_good_older_copy() {
	let cache = tempfile::tempdir().expect("tempdir");
	let spec = spec();
	let ours = snapshot_dir(cache.path(), "ours");
	std::fs::write(ours.join(spec.filename), PINNED).expect("write");
	set_age(&ours, 3600);
	// another tool fetched a different revision later
	let foreign = snapshot_dir(cache.path(), "foreign-rev");
	std::fs::write(foreign.join(spec.filename), b"some other revision").expect("write");
	set_age(&foreign, 1);
	assert_eq!(
		hub_cache_file(cache.path(), &spec),
		Some(ours.join(spec.filename))
	);
}

#[cfg(target_family = "unix")]
#[test]
fn the_snapshot_linked_to_the_pinned_blob_wins_over_a_newer_same_sized_file() {
	let cache = tempfile::tempdir().expect("tempdir");
	let spec = spec();
	// our verified download: blobs/<sha256> linked into a snapshot
	let blob = hf_blob_path(cache.path(), &spec);
	std::fs::create_dir_all(blob.parent().expect("blobs dir")).expect("blobs dir");
	std::fs::write(&blob, PINNED).expect("blob");
	let ours = snapshot_dir(cache.path(), "ours");
	std::os::unix::fs::symlink(&blob, ours.join(spec.filename)).expect("link");
	set_age(&ours, 3600);
	// a newer snapshot holds an unverified file of the same size
	let foreign = snapshot_dir(cache.path(), "foreign-rev");
	std::fs::write(foreign.join(spec.filename), vec![b'x'; PINNED.len()]).expect("write");
	set_age(&foreign, 1);
	assert_eq!(
		hub_cache_file(cache.path(), &spec),
		Some(ours.join(spec.filename)),
		"the content-addressed copy is the one that is loaded"
	);
}

#[test]
fn a_same_sized_copy_is_accepted_when_no_blob_link_exists() {
	// hardlink/copy layouts (Windows without symlink rights) cannot be
	// followed to the blob: the pinned size is what qualifies them, the
	// newest such snapshot first
	let cache = tempfile::tempdir().expect("tempdir");
	let spec = spec();
	let older = snapshot_dir(cache.path(), "older");
	std::fs::write(older.join(spec.filename), PINNED).expect("write");
	set_age(&older, 3600);
	let newer = snapshot_dir(cache.path(), "newer");
	std::fs::write(newer.join(spec.filename), PINNED).expect("write");
	set_age(&newer, 1);
	assert_eq!(
		hub_cache_file(cache.path(), &spec),
		Some(newer.join(spec.filename))
	);
	// and a cache without the repo resolves nothing
	let empty = tempfile::tempdir().expect("tempdir");
	assert_eq!(hub_cache_file(empty.path(), &spec), None);
}
