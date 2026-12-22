//! A record on disk of the native model loads in progress, so a load
//! that takes the whole process down is known to the next launch.
//!
//! Only the native load itself is recorded (`swap_engine` holds a
//! [`RunningLoad`] around it), not the `loading` status: startup
//! publishes that status for both engines before the legacy migration,
//! long before either engine is created, and a record made from it would
//! blame a model that never started loading.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

use super::ModelKind;

const FILE_NAME: &str = "model-load.marker";

/// One model id per engine slot (None = nothing recorded for it).
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct Marker {
	pub(crate) llm: Option<String>,
	pub(crate) stt: Option<String>,
}

impl Marker {
	pub(crate) fn is_empty(&self) -> bool {
		self.llm.is_none() && self.stt.is_none()
	}

	/// The record on disk: what a run that ended now would leave behind.
	pub(crate) fn read(data_dir: &Path) -> Self {
		std::fs::read_to_string(data_dir.join(FILE_NAME))
			.map(|text| Self::parse(&text))
			.unwrap_or_default()
	}

	fn slot(&mut self, kind: ModelKind) -> &mut Option<String> {
		match kind {
			ModelKind::Llm => &mut self.llm,
			ModelKind::Stt => &mut self.stt,
		}
	}

	fn parse(text: &str) -> Self {
		let mut marker = Self::default();
		for line in text.lines() {
			match line.split_once('=') {
				Some(("llm", id)) if !id.trim().is_empty() => marker.llm = Some(id.trim().into()),
				Some(("stt", id)) if !id.trim().is_empty() => marker.stt = Some(id.trim().into()),
				_ => {}
			}
		}
		marker
	}

	fn render(&self) -> String {
		let mut text = String::new();
		for (slot, id) in [("llm", &self.llm), ("stt", &self.stt)] {
			if let Some(id) = id {
				text.push_str(&format!("{slot}={id}\n"));
			}
		}
		text
	}
}

struct Inner {
	/// loads a previous run died in: an entry stays on disk until its
	/// slot starts a load again (a retry, another model), so the model is
	/// skipped on every launch, not on every other one
	held: Marker,
	/// native loads this run is in the middle of
	running: Marker,
	/// the process is about to end on purpose: a load it cuts off did not
	/// crash, so running loads are no longer recorded
	exiting: bool,
}

pub(crate) struct LoadGuard {
	path: PathBuf,
	inner: Mutex<Inner>,
}

impl LoadGuard {
	/// Start with whatever the previous run left behind (nothing when it
	/// finished or failed its loads normally).
	pub(crate) fn open(data_dir: &Path) -> Self {
		Self {
			path: data_dir.join(FILE_NAME),
			inner: Mutex::new(Inner {
				held: Marker::read(data_dir),
				running: Marker::default(),
				exiting: false,
			}),
		}
	}

	/// Reduce the previous run's interrupted loads to the ones `keep`
	/// returns, and return those.
	pub(crate) fn retain_interrupted(&self, keep: impl FnOnce(&Marker) -> Marker) -> Marker {
		self.update(|inner| {
			inner.held = keep(&inner.held);
			inner.held.clone()
		})
	}

	/// Record that the native load of `model_id` starts now. The record
	/// ends when the returned value is dropped, whatever the outcome: the
	/// process survived the load.
	pub(crate) fn enter(&self, kind: ModelKind, model_id: &str) -> RunningLoad<'_> {
		self.update(|inner| {
			*inner.held.slot(kind) = None;
			*inner.running.slot(kind) = Some(model_id.to_owned());
		});
		RunningLoad { guard: self, kind }
	}

	/// The app is quitting, restarting or handing over to an installer: a
	/// load still running is cut off by that, not by a crash. Interrupted
	/// loads of an earlier run stay recorded.
	pub(crate) fn expect_exit(&self) {
		self.update(|inner| inner.exiting = true);
	}

	/// Change the record and bring the file in line, under one lock.
	fn update<R>(&self, change: impl FnOnce(&mut Inner) -> R) -> R {
		let mut inner = self.inner.lock().unwrap_or_else(|e| e.into_inner());
		let before = inner.on_disk();
		let result = change(&mut inner);
		let after = inner.on_disk();
		if before != after {
			self.persist(&after);
		}
		result
	}

	fn persist(&self, marker: &Marker) {
		let result = if marker.is_empty() {
			match std::fs::remove_file(&self.path) {
				Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e),
				_ => Ok(()),
			}
		} else {
			std::fs::write(&self.path, marker.render())
		};
		if let Err(e) = result {
			log::warn!("failed to update the model-load marker: {e}");
		}
	}
}

impl Inner {
	/// What the file has to say in this state.
	fn on_disk(&self) -> Marker {
		if self.exiting {
			return self.held.clone();
		}
		Marker {
			llm: self.running.llm.clone().or_else(|| self.held.llm.clone()),
			stt: self.running.stt.clone().or_else(|| self.held.stt.clone()),
		}
	}
}

/// A native load in progress (see [`LoadGuard::enter`]).
pub(crate) struct RunningLoad<'a> {
	guard: &'a LoadGuard,
	kind: ModelKind,
}

impl Drop for RunningLoad<'_> {
	fn drop(&mut self) {
		self.guard
			.update(|inner| *inner.running.slot(self.kind) = None);
	}
}

#[cfg(test)]
mod tests {
	use super::{LoadGuard, Marker, FILE_NAME};
	use crate::models::ModelKind;

	fn marker(llm: Option<&str>, stt: Option<&str>) -> Marker {
		Marker {
			llm: llm.map(Into::into),
			stt: stt.map(Into::into),
		}
	}

	/// A data dir whose previous run died loading `left`.
	fn crashed_in(left: Marker) -> tempfile::TempDir {
		let dir = tempfile::tempdir().expect("tempdir");
		std::fs::write(dir.path().join(FILE_NAME), left.render()).expect("marker");
		dir
	}

	#[test]
	fn the_marker_survives_a_round_trip_and_ignores_junk() {
		for case in [
			marker(None, None),
			marker(Some("gemma-4-E4B"), None),
			marker(None, Some("whisper-small")),
			marker(Some("a"), Some("b")),
		] {
			assert_eq!(Marker::parse(&case.render()), case);
		}
		assert_eq!(
			Marker::parse("garbage\nllm=\nother=x\nstt= tiny \n"),
			marker(None, Some("tiny"))
		);
	}

	#[test]
	fn a_load_is_on_disk_while_it_runs_and_gone_when_it_ends() {
		let dir = tempfile::tempdir().expect("tempdir");
		let guard = LoadGuard::open(dir.path());
		let stt = guard.enter(ModelKind::Stt, "whisper-small");
		let llm = guard.enter(ModelKind::Llm, "gemma");
		// what the next launch finds if the process dies right here
		assert_eq!(
			Marker::read(dir.path()),
			marker(Some("gemma"), Some("whisper-small"))
		);
		drop(stt);
		assert_eq!(Marker::read(dir.path()), marker(Some("gemma"), None));
		drop(llm);
		assert!(!dir.path().join(FILE_NAME).exists());
	}

	#[test]
	fn an_interrupted_load_stays_recorded_until_that_slot_loads_again() {
		let dir = crashed_in(marker(Some("gemma"), None));
		let guard = LoadGuard::open(dir.path());
		assert_eq!(
			guard.retain_interrupted(Marker::clone),
			marker(Some("gemma"), None)
		);
		// the other slot's ordinary load does not clear it
		drop(guard.enter(ModelKind::Stt, "whisper-small"));
		assert_eq!(Marker::read(dir.path()), marker(Some("gemma"), None));
		// a retry the app survives does
		drop(guard.enter(ModelKind::Llm, "gemma"));
		assert_eq!(Marker::read(dir.path()), marker(None, None));
	}

	#[test]
	fn choosing_another_model_replaces_the_interrupted_record() {
		let dir = crashed_in(marker(Some("gemma"), None));
		let guard = LoadGuard::open(dir.path());
		let other = guard.enter(ModelKind::Llm, "qwen");
		assert_eq!(Marker::read(dir.path()), marker(Some("qwen"), None));
		drop(other);
		assert_eq!(Marker::read(dir.path()), marker(None, None));
	}

	#[test]
	fn an_interrupted_load_that_no_longer_matters_is_forgotten() {
		let dir = crashed_in(marker(Some("gemma"), Some("whisper-small")));
		let guard = LoadGuard::open(dir.path());
		let kept = guard.retain_interrupted(|left| Marker {
			llm: None,
			..left.clone()
		});
		assert_eq!(kept, marker(None, Some("whisper-small")));
		assert_eq!(Marker::read(dir.path()), kept);
	}

	#[test]
	fn a_clean_exit_during_a_load_is_not_a_crash() {
		let dir = tempfile::tempdir().expect("tempdir");
		let guard = LoadGuard::open(dir.path());
		let running = guard.enter(ModelKind::Stt, "whisper-small");
		guard.expect_exit();
		assert_eq!(Marker::read(dir.path()), marker(None, None));
		// the loader thread keeps going until the process ends: the next
		// load it starts must not be recorded either
		drop(running);
		let _next = guard.enter(ModelKind::Llm, "gemma");
		assert_eq!(Marker::read(dir.path()), marker(None, None));
	}

	#[test]
	fn a_clean_exit_keeps_the_record_of_an_earlier_crash() {
		let dir = crashed_in(marker(Some("gemma"), None));
		let guard = LoadGuard::open(dir.path());
		let _running = guard.enter(ModelKind::Stt, "whisper-small");
		guard.expect_exit();
		assert_eq!(Marker::read(dir.path()), marker(Some("gemma"), None));
	}
}
