//! The idle unload of the local LLM. Closing the window keeps the app in
//! the tray for the daily reminder, and the engine - several gigabytes of
//! weights and KV cache - used to stay resident there for as long as the
//! app ran.
//!
//! An unloaded engine keeps its `ready` status: the model is still the
//! one that answers, it only takes a moment longer. "Ready with nothing
//! resident" is what tells the next generation to load it again
//! ([`AppState::wake_idle_llm`]).

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use super::{lock, AppState, EngineSlot, EngineSlotClaim, EngineState, EngineStatus, LlmSlot};
use crate::models::loader::{reconcile_slot_to_current, SLOT_WAIT};
use crate::models::ModelKind;

/// Unload after this long without use while the window is in the tray...
const UNLOAD_AFTER_HIDDEN: Duration = Duration::from_secs(5 * 60);
/// ...and while it is open, where someone may be thinking between two
/// messages and would notice the reload.
const UNLOAD_AFTER_VISIBLE: Duration = Duration::from_secs(30 * 60);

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
		self.vacate_when_idle(&LlmSlot(self), &self.llm_status, after)
	}

	/// [`Self::unload_idle_llm`] over any slot, for tests.
	pub(super) fn vacate_when_idle<E>(
		&self,
		slot: &dyn EngineSlot<E>,
		status: &std::sync::Mutex<EngineStatus>,
		after: Duration,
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
		slot.vacate();
		true
	}

	/// Load the LLM an idle unload took out. Blocking. Does nothing when
	/// the slot is no longer in that state, e.g. because another
	/// generation already woke it.
	pub(crate) fn wake_idle_llm(&self, events: &dyn crate::StatusEvents) {
		let Some(claim) = EngineSlotClaim::acquire(&self.llm_loading, SLOT_WAIT) else {
			return;
		};
		let unloaded = lock(&self.llm_status).state == EngineState::Ready
			&& LlmSlot(self).installed().is_none();
		claim.release();
		if unloaded {
			reconcile_slot_to_current(self, events, ModelKind::Llm);
			self.settle_abandoned_load(events, ModelKind::Llm, self.slot_abandoned(ModelKind::Llm));
		}
	}
}
