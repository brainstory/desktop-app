//! Single source of truth for every settings-table key used across the
//! backend. A typo in one of these strings silently forks a setting, so
//! they are named constants instead of literals scattered through modules.
//!
//! Every constant is declared through [`setting_keys!`], which also
//! collects the module's keys into its `ALL` list: the uniqueness test
//! reads those lists, so a key added later is covered without anyone
//! remembering to extend a hand-written copy.

/// Declare settings keys as `pub const NAME: &str = "value";` and gather
/// them into `pub const ALL: &[&str]` for the module they are declared in.
macro_rules! setting_keys {
	($($(#[$meta:meta])* $name:ident = $value:literal;)+) => {
		$($(#[$meta])* pub const $name: &str = $value;)+
		/// every key declared in this module (nested modules keep their own)
		#[allow(dead_code)]
		pub const ALL: &[&str] = &[$($name),+];
	};
}

pub mod setting {
	setting_keys! {
		/// account creation timestamp (naive UTC, no trailing Z)
		CREATED_AT = "created_at";
		USER_NAME = "user_name";
		USER_TIMEZONE = "user_timezone";

		REMINDER_ENABLED = "reminder_enabled";
		REMINDER_TIME = "reminder_time";
		REMINDER_LAST_FIRED = "reminder_last_fired";

		ENABLED_LOG_QUESTION_IDS = "enabled_log_question_ids";

		SHOW_IN_DOCK = "show_in_dock";
		SHOW_IN_TRAY = "show_in_tray";

		/// preferred microphone device name (empty = system default)
		INPUT_DEVICE = "input_device";

		/// the global quick capture shortcut ("false" = released for other
		/// apps; unset = on)
		QUICK_CAPTURE_ENABLED = "quick_capture_enabled";

		/// automatic update checks ("false" = opted out; unset = on)
		UPDATES_ENABLED = "updates_enabled";

		AI_LLM_MODE = "ai_llm_mode";
		AI_LLM_MODEL = "ai_llm_model";
		/// requested local LLM context window ("0" = app default; explicit
		/// values are multiples of 1024 in 8192..=131072)
		AI_LLM_CTX_TOKENS = "ai_llm_ctx_tokens";
		AI_STT_MODEL = "ai_stt_model";
		AI_STT_ENGINE = "ai_stt_engine";
		AI_STT_MODE = "ai_stt_mode";
		AI_STT_LANGUAGE = "ai_stt_language";
		/// RNNoise on recordings before transcription ("true"; unset = off)
		AI_NOISE_REDUCTION = "ai_noise_reduction";
		/// HuggingFace download endpoint override (mirror); empty = env/default
		HF_ENDPOINT = "hf_endpoint";
		EXT_LLM_BASE_URL = "ext_llm_base_url";
		EXT_LLM_CTX_TOKENS = "ext_llm_ctx_tokens";
		EXT_LLM_MODEL = "ext_llm_model";
		EXT_STT_BASE_URL = "ext_stt_base_url";
		EXT_STT_MODEL = "ext_stt_model";
	}

	/// legacy/plaintext fallback rows for the keychain-stored secrets
	pub mod secret {
		setting_keys! {
			HF_TOKEN = "hf_token";
			EXT_LLM_API_KEY = "ext_llm_api_key";
			EXT_STT_API_KEY = "ext_stt_api_key";
		}
	}

	/// markers for a secret that was stored or cleared while the
	/// keychain service could not be reached ("store" / "clear"): the
	/// settings row is newer than whatever the keychain still holds, and
	/// the next start that reaches the keychain brings it in line
	pub mod secret_pending {
		setting_keys! {
			HF_TOKEN = "hf_token_pending";
			EXT_LLM_API_KEY = "ext_llm_api_key_pending";
			EXT_STT_API_KEY = "ext_stt_api_key_pending";
		}
	}

	/// where debug builds keep the secrets instead of the keychain
	pub mod dev_secret {
		setting_keys! {
			HF_TOKEN = "dev_hf_token";
			EXT_LLM_API_KEY = "dev_ext_llm_api_key";
			EXT_STT_API_KEY = "dev_ext_stt_api_key";
		}
	}
}

#[cfg(test)]
mod tests {
	use super::setting;

	/// Every declared key, straight from the lists the macro generates.
	fn all_keys() -> Vec<&'static str> {
		[
			setting::ALL,
			setting::secret::ALL,
			setting::secret_pending::ALL,
			setting::dev_secret::ALL,
		]
		.concat()
	}

	#[test]
	fn all_keys_are_distinct() {
		let mut sorted = all_keys();
		sorted.sort_unstable();
		let before = sorted.len();
		sorted.dedup();
		assert_eq!(sorted.len(), before, "settings keys must be unique");
	}

	#[test]
	fn the_generated_lists_cover_every_declared_key() {
		// the guard is only as good as the lists: keys that were once
		// missing from a hand-written copy are in the generated ones
		let keys = all_keys();
		for key in [
			setting::INPUT_DEVICE,
			setting::QUICK_CAPTURE_ENABLED,
			setting::EXT_LLM_CTX_TOKENS,
			setting::secret::HF_TOKEN,
			setting::secret_pending::EXT_STT_API_KEY,
			setting::dev_secret::EXT_LLM_API_KEY,
		] {
			assert!(keys.contains(&key), "{key} is missing from the key lists");
		}
		// this file declares one `NAME = "value";` line per key
		let declared = include_str!("keys.rs")
			.lines()
			.map(str::trim)
			.filter(|line| {
				line.split_once(" = \"").is_some_and(|(name, rest)| {
					!name.is_empty()
						&& name.chars().all(|c| c.is_ascii_uppercase() || c == '_')
						&& rest.ends_with("\";")
				})
			})
			.count();
		assert_eq!(
			keys.len(),
			declared,
			"a key was declared outside setting_keys!"
		);
	}
}
