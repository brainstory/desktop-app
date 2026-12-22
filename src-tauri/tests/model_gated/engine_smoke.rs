//! Verifies that whisper.cpp and llama.cpp can run in the same process
//! despite each vendoring its own ggml copy (duplicate symbol link warnings).
//! Point the env vars at any whisper ggml + llama gguf.

use brainstory_lib::llm::LocalLlm;
use brainstory_lib::stt::{SttEngine, TRANSCRIPTION_CANCELLED};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

#[test]
fn whisper_and_llama_coexist() {
	let (Some(whisper_path), Some(llama_path)) = (
		crate::gated_path("WHISPER_MODEL_PATH", "a whisper ggml model"),
		crate::gated_path("LLM_MODEL_PATH", "a tiny llama gguf"),
	) else {
		return;
	};
	let _one_model_at_a_time = crate::model_lock();

	// --- whisper: transcribe one second of silence ---
	let engine = SttEngine::load(&whisper_path, "test").expect("failed to load whisper model");
	let samples = vec![0.0f32; 16000];
	let transcript = engine
		.transcribe(&samples, "en-US")
		.expect("whisper transcription failed");
	println!("whisper transcript of silence: {transcript:?}");
	// whisper annotates silence ("[BLANK_AUDIO]"); none of it is speech
	assert_eq!(transcript, "", "silence must transcribe to nothing");

	// --- llama.cpp: generate a few tokens ---
	let backend = crate::llama_backend();
	let llm = LocalLlm::load(backend, &llama_path, "test", 0).expect("failed to load llama model");
	// A few pieces prove generation runs; stop there instead of a full
	// reply (up to 1024 tokens). On the CI macOS VM's paravirtual GPU most
	// of this tiny model's ops fall back to the CPU (63 graph splits vs 2
	// on real Apple Silicon), about a second per token, so a full reply
	// ran into the 900 s generation ceiling.
	const ENOUGH_PIECES: usize = 8;
	let cancel = Arc::new(AtomicBool::new(false));
	let mut chunks = Vec::new();
	let result = llm.generate(
		"",
		&[brainstory_lib::types::ChatMessage {
			role: "user".into(),
			content: "Once upon a time".into(),
		}],
		None,
		&cancel,
		None,
		|piece| {
			chunks.push(piece);
			if chunks.len() >= ENOUGH_PIECES {
				cancel.store(true, std::sync::atomic::Ordering::Relaxed);
			}
		},
	);
	match result {
		Ok((_, prompt_tokens, _)) => println!("prompt tokenized to {prompt_tokens} tokens"),
		// our own stop after ENOUGH_PIECES
		Err(e) if e == "generation cancelled" && chunks.len() >= ENOUGH_PIECES => {}
		Err(e) => panic!("llama generation failed: {e:?}"),
	}
	// sanity: generation produced something and did not crash
	println!("generated: {:?}", chunks.concat());
	assert!(!chunks.is_empty());
}

/// A whisper run cancelled while it is decoding reports the
/// cancellation. The abort callback makes whisper.cpp fail the run, so
/// without care the cancel surfaces as "transcription failed: ..." -
/// which the UI treats as a transient error worth retrying.
#[test]
fn whisper_cancelled_mid_run_reports_the_cancellation() {
	let Some(whisper_path) = crate::gated_path("WHISPER_MODEL_PATH", "a whisper ggml model") else {
		return;
	};
	let _one_model_at_a_time = crate::model_lock();
	let engine = SttEngine::load(&whisper_path, "test").expect("failed to load whisper model");

	// Five minutes of a wandering tone: ten 30 s windows to encode and
	// decode, far more work than the delay below on any machine, so the
	// flag flips while whisper is running (the entry check has long
	// passed) and the run ends through the abort callback.
	let samples: Vec<f32> = (0..300 * 16_000)
		.map(|i| {
			let t = i as f32 / 16_000.0;
			(t * (900.0 + 300.0 * (t * 0.7).sin())).sin() * 0.2
		})
		.collect();
	let cancel = Arc::new(AtomicBool::new(false));
	let flipper = Arc::clone(&cancel);
	let canceller = std::thread::spawn(move || {
		std::thread::sleep(std::time::Duration::from_millis(300));
		flipper.store(true, std::sync::atomic::Ordering::Relaxed);
	});
	let started = std::time::Instant::now();
	let outcome = engine.transcribe_cancellable(&samples, "en-US", &cancel);
	canceller.join().expect("canceller thread");
	println!(
		"cancelled whisper run returned after {:?}",
		started.elapsed()
	);
	assert_eq!(outcome, Err(TRANSCRIPTION_CANCELLED.to_string()));
}
