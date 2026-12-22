//! Sampling profiles shared by the engines, with a runtime override
//! file (`<app data>/prompts/sampling.json`) for experimenting without
//! a binary release.

use super::Sampling;

/// The override in effect, loaded once at startup: the profile defaults
/// patched by the JSON file, or the defaults when the file is absent,
/// unreadable, oversized or out of range.
static OVERRIDES: std::sync::OnceLock<[Sampling; 2]> = std::sync::OnceLock::new();

/// Largest override file accepted (the shipped defaults serialize to a
/// few hundred bytes).
const MAX_OVERRIDE_BYTES: u64 = 64 * 1024;

/// Record the overrides from `<app data>/prompts/sampling.json` for the
/// process (later calls are ignored). Invalid or out-of-range values
/// fall back to the defaults field by field, each with a warning in the
/// log - someone tuning the file must be able to tell an override that
/// took effect from one that was dropped.
pub fn init_overrides(app_data_dir: &std::path::Path) {
	let path = app_data_dir.join("prompts").join("sampling.json");
	let loaded = match std::fs::metadata(&path) {
		Ok(meta) if meta.len() <= MAX_OVERRIDE_BYTES => match std::fs::read_to_string(&path) {
			Ok(text) => match serde_json::from_str::<serde_json::Value>(&text) {
				Ok(body) => Some(body),
				Err(e) => {
					log::warn!(
						"sampling override {} is not valid JSON ({e}); using the built-in profiles",
						path.display()
					);
					None
				}
			},
			Err(e) => {
				log::warn!("sampling override unreadable ({e}); using the built-in profiles");
				None
			}
		},
		Ok(_) => {
			log::warn!("sampling override is oversized; using the built-in profiles");
			None
		}
		Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
		Err(e) => {
			log::warn!("sampling override unreadable ({e}); using the built-in profiles");
			None
		}
	};
	let profiles = match &loaded {
		Some(body) => {
			let patched = patch_profiles(body);
			for warning in &patched.warnings {
				log::warn!("sampling override {}: {warning}", path.display());
			}
			if patched.applied > 0 {
				log::info!(
					"sampling overrides applied from {} ({} value(s))",
					path.display(),
					patched.applied
				);
			} else {
				log::warn!(
					"sampling override {} changed nothing; the built-in profiles are in use",
					path.display()
				);
			}
			patched.profiles
		}
		None => [Sampling::for_request(false), Sampling::for_request(true)],
	};
	let _ = OVERRIDES.set(profiles);
}

/// The outcome of applying a parsed `sampling.json`.
struct Patched {
	/// index 0 = reply, 1 = summary
	profiles: [Sampling; 2],
	/// How many values were taken from the file.
	applied: usize,
	/// One line per ignored key or value.
	warnings: Vec<String>,
}

/// The fields a profile accepts, with their valid ranges.
const FIELDS: [&str; 6] = [
	"temperature",
	"top_k",
	"top_p",
	"min_p",
	"repeat_penalty",
	"repeat_last_n",
];

/// Patch the default profiles with `body` (`{"reply": {...}, "summary":
/// {...}}`), field by field. Pure: every ignored key or value is
/// reported as a warning instead of being dropped silently.
fn patch_profiles(body: &serde_json::Value) -> Patched {
	let mut patched = Patched {
		profiles: [Sampling::for_request(false), Sampling::for_request(true)],
		applied: 0,
		warnings: Vec::new(),
	};
	let Some(sections) = body.as_object() else {
		patched
			.warnings
			.push("the file must hold a JSON object with \"reply\" and/or \"summary\"".into());
		return patched;
	};
	for (section, value) in sections {
		let index = match section.as_str() {
			"reply" => 0,
			"summary" => 1,
			_ => {
				patched.warnings.push(format!(
					"unknown section \"{section}\" ignored (expected \"reply\" or \"summary\")"
				));
				continue;
			}
		};
		let Some(fields) = value.as_object() else {
			patched
				.warnings
				.push(format!("\"{section}\" must be a JSON object; ignored"));
			continue;
		};
		for (name, value) in fields {
			let profile = &mut patched.profiles[index];
			let float = |target: &mut f32, min: f32, max: f32| match value.as_f64() {
				Some(v) if (f64::from(min)..=f64::from(max)).contains(&v) => {
					*target = v as f32;
					Ok(())
				}
				_ => Err(format!("a number from {min} to {max}")),
			};
			let int = |target: &mut i32, min: i32, max: i32| match value.as_i64() {
				Some(v) if (i64::from(min)..=i64::from(max)).contains(&v) => {
					*target = v as i32;
					Ok(())
				}
				_ => Err(format!("a whole number from {min} to {max}")),
			};
			let outcome = match name.as_str() {
				"temperature" => float(&mut profile.temperature, 0.0, 2.0),
				"top_k" => int(&mut profile.top_k, 1, 256),
				"top_p" => float(&mut profile.top_p, 0.05, 1.0),
				"min_p" => float(&mut profile.min_p, 0.0, 0.5),
				"repeat_penalty" => float(&mut profile.repeat_penalty, 0.5, 2.0),
				"repeat_last_n" => int(&mut profile.repeat_last_n, 0, 2048),
				_ => {
					patched.warnings.push(format!(
						"unknown field \"{section}.{name}\" ignored (known: {})",
						FIELDS.join(", ")
					));
					continue;
				}
			};
			match outcome {
				Ok(()) => patched.applied += 1,
				Err(expected) => patched.warnings.push(format!(
					"\"{section}.{name}\" = {value} ignored (expected {expected})"
				)),
			}
		}
	}
	patched
}

/// The sampling profile for one generation (index 0 = reply, 1 = summary).
pub fn effective(summarize: bool) -> Sampling {
	OVERRIDES
		.get()
		.map(|profiles| profiles[usize::from(summarize)])
		.unwrap_or_else(|| Sampling::for_request(summarize))
}

#[cfg(test)]
mod tests {
	use super::{effective, init_overrides, patch_profiles, Sampling};

	#[test]
	fn every_ignored_key_or_value_is_reported() {
		let patched = patch_profiles(&serde_json::json!({
			"reply": {"temperature": 0.9, "top_k": 900, "topk": 5, "top_p": "high"},
			"summary": {"repeat_last_n": 128, "min_p": 0.9},
			"chat": {"temperature": 0.1},
			"extra": 3,
		}));
		assert_eq!(patched.applied, 2, "temperature and repeat_last_n");
		assert!((patched.profiles[0].temperature - 0.9).abs() < 1e-6);
		assert_eq!(patched.profiles[1].repeat_last_n, 128);
		// everything else keeps its default...
		assert_eq!(
			patched.profiles[0].top_k,
			Sampling::for_request(false).top_k
		);
		assert_eq!(
			patched.profiles[0].top_p,
			Sampling::for_request(false).top_p
		);
		assert_eq!(patched.profiles[1].min_p, Sampling::for_request(true).min_p);
		// ...and says so: one warning per dropped key or value
		let warnings = patched.warnings.join("\n");
		for needle in [
			"reply.top_k",
			"reply.topk",
			"reply.top_p",
			"summary.min_p",
			"\"chat\"",
			"\"extra\"",
		] {
			assert!(
				warnings.contains(needle),
				"no warning for {needle}: {warnings}"
			);
		}
		assert_eq!(patched.warnings.len(), 6, "{warnings}");
	}

	#[test]
	fn a_file_that_is_not_an_object_or_changes_nothing_applies_nothing() {
		for body in [
			serde_json::json!([1, 2]),
			serde_json::json!({}),
			serde_json::json!({"reply": 3}),
			serde_json::json!({"summary": {"top_k": 0}}),
		] {
			let patched = patch_profiles(&body);
			assert_eq!(patched.applied, 0, "{body}");
			assert_eq!(patched.profiles[0], Sampling::for_request(false), "{body}");
			assert_eq!(patched.profiles[1], Sampling::for_request(true), "{body}");
		}
		assert!(!patch_profiles(&serde_json::json!([1, 2]))
			.warnings
			.is_empty());
	}

	#[test]
	fn defaults_differ_between_replies_and_summaries() {
		let reply = Sampling::for_request(false);
		let summary = Sampling::for_request(true);
		assert!(reply.temperature > summary.temperature);
		assert!(reply.top_k > summary.top_k);
		assert!(reply.repeat_penalty > summary.repeat_penalty);
		assert!(summary.repeat_last_n > reply.repeat_last_n);
	}

	#[test]
	fn override_files_patch_within_range_and_ignore_garbage() {
		let dir = tempfile::tempdir().expect("tempdir");
		std::fs::create_dir_all(dir.path().join("prompts")).expect("prompts dir");
		std::fs::write(
			dir.path().join("prompts/sampling.json"),
			r#"{"reply": {"temperature": 0.9}, "summary": {"top_k": 900, "temperature": -1}}"#,
		)
		.expect("write override");
		// OnceLock: this test must run before any other that initializes
		// overrides; the test binary is single-threaded per test but the
		// static is shared, so only ONE test may initialize it. That is
		// this one.
		init_overrides(dir.path());
		let reply = effective(false);
		assert!((reply.temperature - 0.9).abs() < 1e-6, "patched: {reply:?}");
		let summary = effective(true);
		assert_eq!(
			summary.top_k,
			Sampling::for_request(true).top_k,
			"out of range ignored"
		);
		assert_eq!(
			summary.temperature,
			Sampling::for_request(true).temperature,
			"negative ignored"
		);
	}
}
