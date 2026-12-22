use super::super::catalog::{find_model, ModelKind, LLM_MODELS};
use super::{rollback_candidate, LLM_ROLLBACK_ON_SAME, STT_ROLLBACK_ON_SAME};

/// Two distinct whisper specs, looked up by id: the catalog order
/// changed once (Parakeet moved to the front) and these positional
/// indexes silently selected different models than their names claimed.
fn whisper_pair() -> (
	&'static crate::models::ModelSpec,
	&'static crate::models::ModelSpec,
) {
	let first = find_model("whisper-small-en", ModelKind::Stt).expect("catalog");
	let second = find_model("whisper-base-en", ModelKind::Stt).expect("catalog");
	(first, second)
}

#[test]
fn both_engine_kinds_restore_the_previous_engine() {
	let (small, tiny) = whisper_pair();
	// a failed reload of the active whisper model gets a retry
	// (339b19e): its engine was already dropped
	let retry = rollback_candidate(Some(small.clone()), small, STT_ROLLBACK_ON_SAME);
	assert_eq!(retry.map(|s| s.id), Some(small.id));
	// switching whisper models rolls back to the previous one
	let back = rollback_candidate(Some(tiny.clone()), small, STT_ROLLBACK_ON_SAME);
	assert_eq!(back.map(|s| s.id), Some(tiny.id));

	// llama: a same-model load is always a context-window change, and
	// the rollback rebuilds the engine at its previous window - so the
	// working model comes back after a failed or cancelled change
	let gemma = &LLM_MODELS[0];
	let other = &LLM_MODELS[1];
	let same = rollback_candidate(Some(gemma.clone()), gemma, LLM_ROLLBACK_ON_SAME);
	assert_eq!(same.map(|s| s.id), Some(gemma.id));
	// a failed switch restores the previous model
	let back = rollback_candidate(Some(other.clone()), gemma, LLM_ROLLBACK_ON_SAME);
	assert_eq!(back.map(|s| s.id), Some(other.id));
	// an engine kind that does not retry an identical load gets nothing
	assert!(rollback_candidate(Some(gemma.clone()), gemma, false).is_none());

	// nothing was loaded before: nothing to restore
	assert!(rollback_candidate(None, small, STT_ROLLBACK_ON_SAME).is_none());
}
