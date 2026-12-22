//! The idle unload of the local LLM. Closing the window keeps the app in
//! the tray for the daily reminder, and the engine - several gigabytes of
//! weights and KV cache - used to stay resident there for as long as the
//! app ran.
//!
//! An unloaded engine keeps its `ready` status: the model is still the
//! one that answers, it only takes a moment longer. "Ready with nothing
//! resident" is what tells the next generation to load it again
//! ([`AppState::wake_idle_llm`]). That loads the engine that was taken
//! out, not whatever the settings ask for: after a failed switch the
//! engine that answers is the one it rolled back to, and the settings
//! still name the model or the context window that does not load.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::loading::llm_engine_unchanged;
use super::{lock, AppState, EngineSlot, EngineSlotClaim, EngineState, EngineStatus, LlmSlot};
use crate::models::loader::{reconcile_slot_to_current, SLOT_WAIT};
use crate::models::{find_model, ModelKind, ModelSpec};

/// Unload after this long without use while the window is in the tray...
const UNLOAD_AFTER_HIDDEN: Duration = Duration::from_secs(5 * 60);
/// ...and while it is open, where someone may be thinking between two
/// messages and would notice the reload.
const UNLOAD_AFTER_VISIBLE: Duration = Duration::from_secs(30 * 60);

/// What an idle unload took out of the slot: enough to load that very
/// engine again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IdleLlm {
	pub(super) model_id: String,
	pub(super) built_ctx: u32,
	pub(super) trained_ctx: Option<u32>,
}

/// The idle time after which the LLM is unloaded.
pub(crate) fn unload_after(window_visible: bool) -> Duration {
	if window_visible {
		UNLOAD_AFTER_VISIBLE
	} else {
		UNLOAD_AFTER_HIDDEN
	}
}

impl AppState {
	/// The local LLM was just loaded or used: restart its idle clock.
	pub(crate) fn touch_llm(&self) {
		*lock(&self.llm_last_used) = Instant::now();
	}

	/// Unload the local LLM when it has not been used for `after` and
	/// nothing is using it. Returns whether it was unloaded.
	pub(crate) fn unload_idle_llm(&self, after: Duration) -> bool {
		self.vacate_when_idle(&LlmSlot(self), &self.llm_status, after, |engine| IdleLlm {
			model_id: engine.model_id.clone(),
			built_ctx: engine.built_ctx(),
			trained_ctx: engine.trained_ctx(),
		})
	}

	/// [`Self::unload_idle_llm`] over any slot, for tests.
	pub(super) fn vacate_when_idle<E>(
		&self,
		slot: &dyn EngineSlot<E>,
		status: &std::sync::Mutex<EngineStatus>,
		after: Duration,
		describe: impl Fn(&E) -> IdleLlm,
	) -> bool {
		let in_use = || {
			self.active_generations.load(Ordering::SeqCst) > 0
				|| lock(&self.llm_last_used).elapsed() < after
		};
		if in_use() || slot.installed().is_none() {
			return false;
		}
		// a load or a delete in progress decides about the slot itself
		let Some(_claim) = EngineSlotClaim::try_acquire(&self.llm_loading) else {
			return false;
		};
		// Again under the claim. A generation that starts from here on
		// either still holds the engine (which then lives until it is
		// done) or finds the slot empty and loads it again.
		if in_use() || lock(status).state != EngineState::Ready {
			return false;
		}
		if let Some(engine) = slot.installed() {
			*lock(&self.idle_llm) = Some(describe(&engine));
		}
		slot.vacate();
		true
	}

	/// The unloaded engine, when `model_id` is it and a load is about to
	/// build it unchanged. Taken: if that load fails there is no working
	/// engine left to return to. Any other load leaves it in place as
	/// what `swap_engine` falls back to.
	pub(super) fn take_idle_llm(&self, model_id: &str, requested_ctx: u32) -> Option<IdleLlm> {
		lock(&self.idle_llm).take_if(|idle| {
			llm_engine_unchanged(
				&idle.model_id,
				idle.built_ctx,
				idle.trained_ctx,
				model_id,
				requested_ctx,
			)
		})
	}

	/// Load the LLM an idle unload took out. Blocking. Does nothing when
	/// the slot is no longer in that state, e.g. because another
	/// generation already woke it.
	pub(crate) fn wake_idle_llm(&self, events: &dyn crate::StatusEvents) {
		let generation = self.ai_settings_generation.load(Ordering::SeqCst);
		self.wake_idle_llm_with(events, &|spec, window| {
			self.load_llm_once(events, spec, generation, Some(window))
				.is_some_and(|outcome| outcome.result.is_ok())
		});
	}

	/// [`Self::wake_idle_llm`] with the engine load injected: `load` gets
	/// the model and the context window, and returns whether it is
	/// resident now.
	pub(super) fn wake_idle_llm_with(
		&self,
		events: &dyn crate::StatusEvents,
		load: &dyn Fn(&ModelSpec, u32) -> bool,
	) {
		let Some(claim) = EngineSlotClaim::acquire(&self.llm_loading, SLOT_WAIT) else {
			return;
		};
		let status = lock(&self.llm_status).clone();
		if status.state != EngineState::Ready || LlmSlot(self).installed().is_some() {
			return;
		}
		let idle = lock(&self.idle_llm)
			.clone()
			.filter(|idle| status.model_id.as_deref() == Some(idle.model_id.as_str()));
		claim.release();
		let known = idle.and_then(|idle| {
			let spec = find_model(&idle.model_id, ModelKind::Llm)?;
			// a file deleted meanwhile: the settings decide what is next
			self.is_model_downloaded(spec)
				.then_some((spec, idle.built_ctx))
		});
		match known {
			Some((spec, window)) => {
				if load(spec, window) {
					// the notice on the status (a switch that failed) is
					// about this engine and still true
					let mut now = lock(&self.llm_status);
					if *now == EngineStatus::ready(Some(spec.id)) {
						now.error = status.error;
					}
				}
				self.emit_llm_status_events(events);
			}
			None => reconcile_slot_to_current(self, events, ModelKind::Llm),
		}
		self.settle_abandoned_load(events, ModelKind::Llm, self.slot_abandoned(ModelKind::Llm));
	}
}
