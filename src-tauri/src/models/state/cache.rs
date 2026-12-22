//! The read-through AI settings cache: warm reads, one mutation
//! boundary, and the generation counter writers race against.

use std::sync::atomic::Ordering;

use super::{lock, AppState};
use crate::models::ai_settings::SaveStage;
use crate::models::{AiSettings, LlmMode, SpeechEngine};

impl AppState {
	/// True once shutdown began: commands that write must refuse to
	/// start (the exit path waits out in-flight work instead).
	pub fn refuse_if_shutting_down(&self) -> Result<(), String> {
		if self.shutting_down.load(std::sync::atomic::Ordering::SeqCst) {
			Err("app is shutting down".into())
		} else {
			Ok(())
		}
	}

	/// The AI settings, from the read-through cache when warm. All writes
	/// go through [`Self::mutate_ai_settings`], which publishes under
	/// this same mutex, so the cache can never go stale and a cold read
	/// (load and publish inside the lock) can never overwrite a newer
	/// published value.
	///
	/// The cold read holds the lock across a DB + keychain load. That is
	/// deliberate: loading outside the lock would let a reader observe a
	/// half-committed save (e.g. a new URL with an old secret) in the
	/// window before the saver publishes. The cold path itself is rare -
	/// startup, or after a failed save dropped the cache - and every
	/// normal read hits the warm cache.
	pub fn ai_settings(&self) -> AiSettings {
		let mut cache = lock(&self.ai_settings_cache);
		if let Some(cached) = cache.as_ref() {
			return cached.clone();
		}
		let loaded = AiSettings::load(&self.db);
		*cache = Some(loaded.clone());
		loaded
	}

	/// [`Self::ai_settings`], reading the keychain again when a secret
	/// could not be read before (it was locked, or its prompt was
	/// dismissed): without this the key stayed unusable until a restart.
	/// Only on request - each attempt may raise the system's prompt.
	pub fn ai_settings_retrying_keychain(&self) -> AiSettings {
		let mut cache = lock(&self.ai_settings_cache);
		if cache
			.as_ref()
			.is_some_and(|cached| cached.secrets_unreadable.contains(&true))
		{
			*cache = None;
		}
		cache
			.get_or_insert_with(|| AiSettings::load(&self.db))
			.clone()
	}

	/// The one mutation boundary for AI settings: load the latest state
	/// (cache, or database when cold - inside the lock), apply `patch`
	/// to a working copy, persist it, and publish it to the cache, all
	/// under the settings mutex. `patch` returning Err aborts with the
	/// cache and database unchanged.
	///
	/// Persistence is staged (settings row, then each changed secret),
	/// and SQLite cannot transact the OS keychain, so a failed persist
	/// may still have committed part of the update. On any save
	/// failure the cache is therefore re-published from
	/// [`AiSettings::reload`] - the state the stores actually hold -
	/// and the returned Err names the failing stage/secret (never a
	/// secret value). A retry goes through here again and builds on
	/// that reloaded state, so fields committed by the failed attempt
	/// are preserved, never reverted. If the reload itself fails the
	/// cache is dropped (degraded mode: the next read loads cold) and
	/// the Err says the settings state is unavailable - never success
	/// after an incomplete write, never a claimed rollback of
	/// keychain mutations.
	///
	/// Returns the committed snapshot and the new generation (bumped
	/// on every publish of a commit). A save that failed at a secret
	/// AFTER its settings row committed is such a commit too: use
	/// [`Self::mutate_ai_settings_reporting`] to receive that snapshot
	/// with the error and reconcile the runtime to it. No engine work
	/// may run while the lock is held - start loaders after this
	/// returns. The critical section may lock the db connection
	/// (settings mutex → db mutex, never the reverse).
	pub fn mutate_ai_settings(
		&self,
		patch: impl FnOnce(&mut AiSettings) -> Result<(), String>,
	) -> Result<(AiSettings, u64), String> {
		self.mutate_ai_settings_reporting(patch)
			.map_err(|failure| failure.message)
	}

	/// [`Self::mutate_ai_settings`] with the partial outcome spelled
	/// out: when the settings row committed but a later secret write
	/// failed, the Err carries the snapshot the stores now hold and its
	/// generation, so the caller can start the model loader for the
	/// routing that IS live before reporting the failure.
	pub fn mutate_ai_settings_reporting(
		&self,
		patch: impl FnOnce(&mut AiSettings) -> Result<(), String>,
	) -> Result<(AiSettings, u64), MutateFailure> {
		let mut cache = lock(&self.ai_settings_cache);
		let latest = match cache.as_ref() {
			Some(cached) => cached.clone(),
			None => {
				let loaded = AiSettings::load(&self.db);
				*cache = Some(loaded.clone());
				loaded
			}
		};
		let mut working = latest.clone();
		// the cache mirrors what is stored, so secrets compare against
		// it (not a fresh keychain read) - untouched secrets are skipped
		// on save
		patch(&mut working).map_err(|message| MutateFailure {
			message,
			committed: None,
		})?;
		match working.save(&self.db, &latest) {
			Ok(()) => {
				working.settle_secret_flags(&latest);
				// a secret may have moved between the keychain and the
				// fallback row: recompute the cached flags (three probes,
				// only on save) so the settings page reads fresh values
				working.secrets_plaintext = AiSettings::SECRETS
					.map(|secret| crate::secrets::served_from_plaintext_fallback(secret, &self.db));
				let generation = self.publish_commit(&latest, &working);
				*cache = Some(working.clone());
				Ok((working, generation))
			}
			Err(failure) => {
				// The failed save may have committed (the row
				// transaction runs before the secret writes), so the
				// pre-save snapshot is obsolete: publish the
				// authoritative reload so the cache can never serve
				// values the stores no longer hold.
				match AiSettings::reload(&self.db) {
					Ok(authoritative) => {
						// A secret-stage failure means the row IS
						// committed: that is a new commit like any
						// other, so it gets a generation (retiring
						// loads decided on the old routing) and is
						// handed back for the caller to reconcile to.
						let committed =
							matches!(failure.stage, SaveStage::Secret { .. }).then(|| {
								let generation = self.publish_commit(&latest, &authoritative);
								Box::new((authoritative.clone(), generation))
							});
						*cache = Some(authoritative);
						Err(MutateFailure {
							message: failure.to_string(),
							committed,
						})
					}
					Err(degraded) => {
						// The store cannot even be read back: drop the
						// cache so the next read loads cold, and say
						// so instead of republishing unverified values.
						*cache = None;
						Err(MutateFailure {
							message: format!(
								"settings state unavailable after a failed save: {degraded} (failed save: {failure})"
							),
							committed: None,
						})
					}
				}
			}
		}
	}

	/// Bump the settings generation for a commit that moved the stores
	/// from `before` to `after`, and stamp it on each engine kind whose
	/// routing the commit changed. Called under the settings mutex.
	fn publish_commit(&self, before: &AiSettings, after: &AiSettings) -> u64 {
		let generation = self.ai_settings_generation.fetch_add(1, Ordering::SeqCst) + 1;
		if llm_routing(before) != llm_routing(after) {
			self.llm_settings_generation
				.store(generation, Ordering::SeqCst);
		}
		if stt_routing(before) != stt_routing(after) {
			self.stt_settings_generation
				.store(generation, Ordering::SeqCst);
		}
		generation
	}
}

/// Why [`AppState::mutate_ai_settings_reporting`] failed, and what (if
/// anything) the failed save committed anyway.
#[derive(Debug, Clone)]
pub struct MutateFailure {
	/// the user-facing error (names the stage/secret, never a value)
	pub message: String,
	/// the snapshot the stores hold and its generation (boxed: the
	/// settings are large for an error value), when the
	/// settings row committed before a secret write failed
	pub committed: Option<Box<(AiSettings, u64)>>,
}

/// Everything the LLM slot is loaded from: a commit that leaves this
/// unchanged cannot make an LLM load obsolete.
fn llm_routing(settings: &AiSettings) -> (LlmMode, &str, u32) {
	(
		settings.llm_mode,
		settings.llm_model.as_str(),
		settings.llm_ctx_tokens,
	)
}

/// Everything the speech-to-text slot and its published status are
/// decided from (see `plan_model_load`).
fn stt_routing(settings: &AiSettings) -> (bool, SpeechEngine, &str) {
	(
		settings.uses_external_stt(),
		settings.stt_engine,
		settings.stt_model.as_str(),
	)
}
