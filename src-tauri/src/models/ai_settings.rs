//! AI settings: modes, engines, validation, persistence, endpoint
//! resolution.

use super::catalog::{find_model, ModelKind, LLM_MODELS};
use crate::db::Db;
use crate::keys::setting;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../src/tauri/generated/")]
pub enum LlmMode {
	/// local llama.cpp engine
	Local,
	/// the user-configured OpenAI-compatible endpoint
	External,
}

impl LlmMode {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Local => "local",
			Self::External => "external",
		}
	}
}

impl std::str::FromStr for LlmMode {
	type Err = String;
	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s {
			"local" => Ok(Self::Local),
			"external" => Ok(Self::External),
			_ => Err(format!(
				"invalid llmMode '{s}' (expected local or external)"
			)),
		}
	}
}

/// Where transcription runs. Mirrors [`LlmMode`]: an external endpoint can
/// be saved (and tested) without being used until this says so.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../src/tauri/generated/")]
pub enum SttMode {
	/// on this computer (Apple Speech or whisper, per `stt_engine`)
	Local,
	/// the user-configured OpenAI-compatible transcription endpoint
	External,
}

impl SttMode {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Local => "local",
			Self::External => "external",
		}
	}
}

impl std::str::FromStr for SttMode {
	type Err = String;
	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s {
			"local" => Ok(Self::Local),
			"external" => Ok(Self::External),
			_ => Err(format!(
				"invalid sttMode '{s}' (expected local or external)"
			)),
		}
	}
}

/// Local speech-to-text engine selection. (Named `SpeechEngine` because
/// `SttEngine` is the loaded whisper engine itself.)
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "../../src/tauri/generated/")]
pub enum SpeechEngine {
	/// Apple Speech on macOS 26+, whisper otherwise
	Auto,
	/// the macOS 26+ built-in engine only
	Apple,
	/// local whisper.cpp only
	Whisper,
}

impl SpeechEngine {
	pub fn as_str(self) -> &'static str {
		match self {
			Self::Auto => "auto",
			Self::Apple => "apple",
			Self::Whisper => "whisper",
		}
	}

	/// The engine that actually handles local transcription for this
	/// choice: Apple when explicitly selected or when auto + available,
	/// whisper otherwise.
	pub fn effective(self) -> Self {
		self.effective_with(crate::apple::speech_available())
	}

	/// [`Self::effective`] for a given Apple Speech availability (pure).
	pub fn effective_with(self, apple_available: bool) -> Self {
		match self {
			Self::Apple => Self::Apple,
			Self::Auto if apple_available => Self::Apple,
			_ => Self::Whisper,
		}
	}
}

impl std::str::FromStr for SpeechEngine {
	type Err = String;
	fn from_str(s: &str) -> Result<Self, Self::Err> {
		match s {
			"auto" => Ok(Self::Auto),
			"apple" => Ok(Self::Apple),
			"whisper" => Ok(Self::Whisper),
			_ => Err(format!(
				"invalid sttEngine '{s}' (expected auto, apple, or whisper)"
			)),
		}
	}
}

/// get_ai_settings' response: the settings minus every secret value. A
/// stored secret is reported as an "is one set" flag plus a masked
/// tail-of-key hint, so the real value never travels back to the
/// webview (saving absent/null keeps it, "" clears it).
#[derive(Debug, Clone, serde::Serialize, ts_rs::TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "../../src/tauri/generated/")]
pub struct AiSettingsResponse {
	pub llm_mode: LlmMode,
	pub llm_model: String,
	/// Requested local context window: 0 = app default; else a multiple
	/// of 1024 in 8192..=131072. Changing it reloads the model.
	pub llm_ctx_tokens: u32,
	pub ext_llm_ctx_tokens: u32,
	pub stt_model: String,
	pub stt_mode: SttMode,
	pub stt_engine: SpeechEngine,
	pub stt_language: String,
	/// RNNoise over recordings before transcription (any engine)
	pub noise_reduction: bool,
	pub hf_token_set: bool,
	pub hf_token_hint: Option<String>,
	/// true when at least one stored secret lives in the plaintext DB
	/// fallback instead of the OS keychain
	pub secrets_plaintext: bool,
	/// true when at least one secret could not be read from the OS
	/// keychain (locked, prompt denied): its "is one stored" flag then
	/// says nothing, and calls to its server go out without it
	pub secrets_unreadable: bool,
	/// Download endpoint override (mirror); empty = env/default
	pub hf_endpoint: String,
	pub ext_llm_base_url: String,
	pub ext_llm_api_key_set: bool,
	pub ext_llm_api_key_hint: Option<String>,
	pub ext_llm_model: String,
	pub ext_stt_base_url: String,
	pub ext_stt_api_key_set: bool,
	pub ext_stt_api_key_hint: Option<String>,
	pub ext_stt_model: String,
}

impl AiSettings {
	/// The IPC-safe projection of these settings (see
	/// [`AiSettingsResponse`]): secrets masked, everything else verbatim.
	pub fn ipc_response(&self) -> AiSettingsResponse {
		let masked = |value: &str| -> (bool, Option<String>) {
			if value.is_empty() {
				return (false, None);
			}
			// The tail identifies which key is stored; on a short secret
			// it would be most (or all) of the value, so those get the
			// bullets alone.
			let count = value.chars().count();
			if count < MIN_HINTED_SECRET_CHARS {
				return (true, Some("••••".to_string()));
			}
			let tail: String = value.chars().skip(count - 4).collect();
			(true, Some(format!("••••{tail}")))
		};
		let (hf_token_set, hf_token_hint) = masked(&self.hf_token);
		let (ext_llm_api_key_set, ext_llm_api_key_hint) = masked(&self.ext_llm_api_key);
		let (ext_stt_api_key_set, ext_stt_api_key_hint) = masked(&self.ext_stt_api_key);
		AiSettingsResponse {
			llm_mode: self.llm_mode,
			llm_model: self.llm_model.clone(),
			llm_ctx_tokens: self.llm_ctx_tokens,
			ext_llm_ctx_tokens: self.ext_llm_ctx_tokens,
			stt_model: self.stt_model.clone(),
			stt_mode: self.stt_mode,
			stt_engine: self.stt_engine,
			stt_language: self.stt_language.clone(),
			noise_reduction: self.noise_reduction,
			hf_token_set,
			hf_token_hint,
			// Whether any stored secret is served from the plaintext DB
			// fallback: computed once at load and cached with the settings
			// (no extra keychain probes on every settings open).
			secrets_plaintext: self.secrets_plaintext.iter().any(|p| *p),
			secrets_unreadable: self.secrets_unreadable.iter().any(|u| *u),
			hf_endpoint: self.hf_endpoint.clone(),
			ext_llm_base_url: self.ext_llm_base_url.clone(),
			ext_llm_api_key_set,
			ext_llm_api_key_hint,
			ext_llm_model: self.ext_llm_model.clone(),
			ext_stt_base_url: self.ext_stt_base_url.clone(),
			ext_stt_api_key_set,
			ext_stt_api_key_hint,
			ext_stt_model: self.ext_stt_model.clone(),
		}
	}
}

/// AI-related settings resolved from the settings table.
#[derive(Debug, Clone)]
pub struct AiSettings {
	pub llm_mode: LlmMode,
	pub llm_model: String,
	/// Requested local context window. 0 = the app default
	/// ([`crate::llm::DEFAULT_N_CTX`]); explicit values are multiples of
	/// 1024 within 8192..=131072 (validated in [`Self::apply_updates`]).
	pub llm_ctx_tokens: u32,
	/// The context window the external LLM endpoint allows, when known
	/// (0 = the default, 8192). Drives the same prompt fitting the
	/// local engine does.
	pub ext_llm_ctx_tokens: u32,
	/// which of the three secrets (if any) are currently served from the
	/// plaintext DB fallback - computed once at load, so the settings
	/// read does not probe the OS keychain three extra times
	pub secrets_plaintext: [bool; 3],
	/// which of the three secrets (same order) could NOT be read at load:
	/// the keychain refused or failed, as opposed to holding nothing.
	/// Such a secret is cached as "" but may well exist: an explicit
	/// clear must still reach the store, and re-pointing its endpoint
	/// must still be confirmed.
	pub secrets_unreadable: [bool; 3],
	/// which unreadable secrets (same order) the pending update names
	/// explicitly: set by [`Self::apply_updates`], consumed by
	/// [`Self::save`], which must write those even when the value equals
	/// the (empty) cached one. Never set for a secret the update did not
	/// touch, so an unrelated save cannot clear a key it could not read.
	pub secrets_force_write: [bool; 3],
	pub stt_model: String,
	/// Local or external transcription (see [`Self::uses_external_stt`]).
	pub stt_mode: SttMode,
	/// Speech-to-text engine selection.
	pub stt_engine: SpeechEngine,
	/// BCP-47 locale for the Apple Speech engine (e.g. "en-US").
	pub stt_language: String,
	/// Run RNNoise over a recording before it is transcribed (any
	/// engine). Off by default: speech models are trained on noisy
	/// audio, so suppression helps in loud rooms but can cost accuracy
	/// in quiet ones (see [`crate::denoise`]).
	pub noise_reduction: bool,
	/// HuggingFace access token; sent with model downloads, where it
	/// avoids anonymous rate limits and can speed up large transfers.
	pub hf_token: String,
	/// HuggingFace download endpoint override (mirror). Empty falls back
	/// to the HF_ENDPOINT environment variable, then huggingface.co. A
	/// GUI app does not inherit shell env vars, so this setting is how
	/// mirror users configure one without launchctl gymnastics.
	pub hf_endpoint: String,
	pub ext_llm_base_url: String,
	pub ext_llm_api_key: String,
	pub ext_llm_model: String,
	pub ext_stt_base_url: String,
	pub ext_stt_api_key: String,
	pub ext_stt_model: String,
}

/// Whether `host` names the local machine (localhost, 127.0.0.0/8, ::1).
pub fn is_loopback_host(host: &str) -> bool {
	let unbracketed = host.trim_start_matches('[').trim_end_matches(']');
	unbracketed.eq_ignore_ascii_case("localhost")
		|| unbracketed
			.parse::<std::net::IpAddr>()
			.map(|ip| ip.is_loopback())
			.unwrap_or(false)
}

/// Redirect policy for every HTTP client the app builds: follow a
/// handful of hops (model downloads legitimately bounce through CDN
/// hosts), but never accept a redirect that downgrades the connection to
/// plaintext http on a non-local host - that is where a stored bearer
/// token would end up on the wire unprotected.
pub fn hardened_redirect_policy() -> reqwest::redirect::Policy {
	/// Model downloads hop huggingface.co -> *.hf.co in one step; five
	/// leaves room for a mirror in between without permitting a chain.
	const MAX_REDIRECTS: usize = 5;
	reqwest::redirect::Policy::custom(|attempt| {
		if attempt.previous().len() >= MAX_REDIRECTS {
			return attempt.error("too many redirects");
		}
		let target = attempt.url();
		let loopback = target.host_str().map(is_loopback_host).unwrap_or(false);
		if target.scheme() == "http" && !loopback {
			return attempt.error("refused a redirect to a plaintext http:// address");
		}
		attempt.follow()
	})
}

/// Parse and vet a configurable endpoint URL: https may point anywhere,
/// plain http only at a loopback address (a local server). Anything else
/// would put a stored API key on the wire in the clear, or accept a
/// scheme (file:, ftp:, ...) the HTTP clients never intended.
pub fn validate_endpoint_url(url: &str) -> Result<(), String> {
	let parsed = reqwest::Url::parse(url).map_err(|e| format!("invalid URL '{url}': {e}"))?;
	// The URL is an ordinary setting: stored in the database, shown in
	// the settings page and repeated in messages. A credential embedded
	// in it would bypass the keychain, so it is refused - without
	// echoing the URL (and its password) back.
	if !parsed.username().is_empty() || parsed.password().is_some() {
		return Err(
			"the URL must not contain a username or password; put the credential in the API key field"
				.into(),
		);
	}
	match parsed.scheme() {
		"https" => Ok(()),
		"http" => {
			let host = parsed.host_str().unwrap_or_default();
			if is_loopback_host(host) {
				Ok(())
			} else {
				Err(format!(
					"http:// is only allowed for local addresses; use https:// for '{url}'"
				))
			}
		}
		other => Err(format!(
			"unsupported URL scheme '{other}' for '{url}' (use https://, or http:// for a local address)"
		)),
	}
}

/// True when both URLs name the same endpoint for secret-routing
/// purposes (scheme + host + port): a stored API key may travel to a new
/// path on the same server without a warning, but not to another host.
pub fn same_endpoint_host(a: &str, b: &str) -> bool {
	let identity = |url: &str| -> Option<(String, String, u16)> {
		let parsed = reqwest::Url::parse(url).ok()?;
		Some((
			parsed.scheme().to_string(),
			parsed.host_str().unwrap_or_default().to_ascii_lowercase(),
			parsed.port_or_known_default()?,
		))
	};
	match (identity(a), identity(b)) {
		(Some(x), Some(y)) => x == y,
		// unparseable on either side: treat as different (conservative)
		_ => false,
	}
}

/// Describe every secret-bearing endpoint change in `ai` relative to
/// `current`, if there is one: the save path makes the person confirm
/// before a stored API key starts traveling to a different server. All
/// of them are named - one save can repoint several endpoints, and a
/// change left out of the dialog would be saved unconfirmed. A secret
/// the keychain could not be read for counts as stored: it may well
/// exist and come back on the next launch. Pure, so the rule is
/// testable without a dialog.
pub fn secret_host_change(current: &AiSettings, ai: &serde_json::Value) -> Option<String> {
	let change = |field: &str,
	              label: &str,
	              old: &str,
	              secret: crate::secrets::Secret,
	              value: &str|
	 -> Option<String> {
		if value.is_empty() && !current.secret_unreadable(secret) {
			return None;
		}
		let new = ai.get(field)?.as_str()?.trim();
		if new.is_empty() || same_endpoint_host(old, new) {
			return None;
		}
		Some(format!("{label} at {new}"))
	};
	let changes: Vec<String> = [
		change(
			"extLlmBaseUrl",
			"the language-model server",
			&current.ext_llm_base_url,
			crate::secrets::Secret::ExtLlmApiKey,
			&current.ext_llm_api_key,
		),
		change(
			"extSttBaseUrl",
			"the transcription server",
			&current.ext_stt_base_url,
			crate::secrets::Secret::ExtSttApiKey,
			&current.ext_stt_api_key,
		),
		change(
			"hfEndpoint",
			"the model download mirror",
			&current.hf_endpoint,
			crate::secrets::Secret::HfToken,
			&current.hf_token,
		),
	]
	.into_iter()
	.flatten()
	.collect();
	match changes.as_slice() {
		[] => None,
		[one] => Some(one.clone()),
		[head @ .., last] => Some(format!("{} and {last}", head.join(", "))),
	}
}

/// Engine default for the first launch after this setting was introduced:
/// installs that already have AI configuration keep whisper (no behavior
/// change), brand-new installs get "auto". Pure - no writes; setup
/// persists the default once so this read-path helper never mutates.
pub fn default_stt_engine(db: &Db) -> SpeechEngine {
	const PREVIOUS_AI_KEYS: [&str; 4] = [
		setting::AI_LLM_MODE,
		setting::AI_LLM_MODEL,
		setting::AI_STT_MODEL,
		setting::EXT_STT_BASE_URL,
	];
	let existing_install = PREVIOUS_AI_KEYS.iter().any(|k| db.get_setting(k).is_some());
	if existing_install {
		SpeechEngine::Whisper
	} else {
		SpeechEngine::Auto
	}
}

/// Valid `llm_ctx_tokens` values: 0 (the app default) or a multiple of
/// 1024 within 8192..=131072.
fn valid_llm_ctx(v: u32) -> bool {
	v == 0 || (v.is_multiple_of(1024) && (8192..=131072).contains(&v))
}

/// Shortest secret whose last four characters are shown as the masked
/// hint: below this the tail would reveal a third or more of the value.
const MIN_HINTED_SECRET_CHARS: usize = 12;

/// Upper bound on an incoming secret string (HuggingFace token, external
/// API keys): real credentials are orders of magnitude smaller.
const MAX_SECRET_BYTES: usize = 4096;

impl AiSettings {
	/// The three secrets in a fixed order (hf token, ext LLM key, ext
	/// STT key) - the index into `secrets_plaintext`.
	pub const SECRETS: [crate::secrets::Secret; 3] = [
		crate::secrets::Secret::HfToken,
		crate::secrets::Secret::ExtLlmApiKey,
		crate::secrets::Secret::ExtSttApiKey,
	];

	pub fn load(db: &Db) -> Self {
		// Read once each, in the order of [`Self::SECRETS`]: a value the
		// keychain refused to hand out is remembered as unreadable, not as
		// "no key set" (see `secrets_unreadable`).
		let secrets = Self::SECRETS.map(|secret| crate::secrets::load_checked(secret, db));
		let secrets_unreadable = [0, 1, 2].map(|i: usize| secrets[i].unreadable);
		let [hf_token, ext_llm_api_key, ext_stt_api_key] =
			secrets.map(|loaded| loaded.value.unwrap_or_default());
		Self {
			hf_token,
			ext_llm_api_key,
			ext_stt_api_key,
			// one keychain probe per secret, here - the settings page reads
			// this cached array instead of re-probing three more times
			secrets_plaintext: Self::SECRETS
				.map(|secret| crate::secrets::served_from_plaintext_fallback(secret, db)),
			secrets_unreadable,
			..Self::load_without_secrets(db)
		}
	}

	/// The settings from the database alone. The keychain, which can block
	/// on a locked keyring or an access prompt, is not touched: every
	/// secret is empty and marked as not read. Enough to decide what runs
	/// where; use [`Self::load`] for anything that calls out or saves.
	pub(crate) fn load_without_secrets(db: &Db) -> Self {
		let get = |k: &str| db.get_setting(k).unwrap_or_default();
		Self {
			llm_mode: {
				// Only two modes exist; an unknown stored value (legacy or
				// hand-edited) degrades to local - the same rule generation
				// applies, so the loader's status can never disagree with
				// what chats actually use.
				get(setting::AI_LLM_MODE)
					.parse::<LlmMode>()
					.unwrap_or(LlmMode::Local)
			},
			llm_model: {
				let m = get(setting::AI_LLM_MODEL);
				if m.is_empty() {
					LLM_MODELS[0].id.to_string()
				} else {
					m
				}
			},
			llm_ctx_tokens: get(setting::AI_LLM_CTX_TOKENS)
				.parse::<u32>()
				.ok()
				.filter(|v| valid_llm_ctx(*v))
				.unwrap_or(0),
			ext_llm_ctx_tokens: get(setting::EXT_LLM_CTX_TOKENS)
				.parse::<u32>()
				.ok()
				.filter(|v| valid_llm_ctx(*v))
				// a hand-edited invalid row degrades to the app default,
				// the same rule apply_updates applies to new values
				.unwrap_or(0),
			stt_model: {
				let m = get(setting::AI_STT_MODEL);
				if m.is_empty() {
					super::DEFAULT_STT_MODEL.to_string()
				} else {
					m
				}
			},
			stt_mode: {
				// Before this setting existed a saved STT URL alone meant
				// "external", so an install without an explicit choice keeps
				// that behaviour; an unknown stored value is treated the same.
				let legacy = if get(setting::EXT_STT_BASE_URL).is_empty() {
					SttMode::Local
				} else {
					SttMode::External
				};
				get(setting::AI_STT_MODE)
					.parse::<SttMode>()
					.unwrap_or(legacy)
			},
			stt_engine: match db.get_setting(setting::AI_STT_ENGINE) {
				Some(v) => v
					.parse::<SpeechEngine>()
					.unwrap_or_else(|_| default_stt_engine(db)),
				None => default_stt_engine(db),
			},
			stt_language: {
				let v = get(setting::AI_STT_LANGUAGE);
				if v.is_empty() {
					"en-US".into()
				} else {
					v
				}
			},
			noise_reduction: get(setting::AI_NOISE_REDUCTION) == "true",
			hf_token: String::new(),
			hf_endpoint: get(setting::HF_ENDPOINT),
			ext_llm_base_url: get(setting::EXT_LLM_BASE_URL),
			ext_llm_api_key: String::new(),
			ext_llm_model: get(setting::EXT_LLM_MODEL),
			ext_stt_base_url: get(setting::EXT_STT_BASE_URL),
			ext_stt_api_key: String::new(),
			ext_stt_model: get(setting::EXT_STT_MODEL),
			secrets_plaintext: [false; 3],
			secrets_unreadable: [true; 3],
			secrets_force_write: [false; 3],
		}
	}

	/// The index of `secret` in [`Self::SECRETS`] (and the flag arrays).
	fn secret_index(secret: crate::secrets::Secret) -> usize {
		Self::SECRETS
			.iter()
			.position(|s| *s == secret)
			.unwrap_or_default()
	}

	/// True when `secret` could not be read at load (see
	/// [`Self::secrets_unreadable`]).
	pub fn secret_unreadable(&self, secret: crate::secrets::Secret) -> bool {
		self.secrets_unreadable[Self::secret_index(secret)]
	}

	/// After a successful [`Self::save`] over `previous`: every secret
	/// that save wrote is now known (no longer unreadable), and the
	/// one-shot write requests are spent.
	pub fn settle_secret_flags(&mut self, previous: &AiSettings) {
		let values = |s: &AiSettings| {
			[
				s.hf_token.clone(),
				s.ext_llm_api_key.clone(),
				s.ext_stt_api_key.clone(),
			]
		};
		let (now, before) = (values(self), values(previous));
		for i in 0..Self::SECRETS.len() {
			if self.secrets_force_write[i] || now[i] != before[i] {
				self.secrets_unreadable[i] = false;
			}
		}
		self.secrets_force_write = [false; 3];
	}

	/// The engine that handles local transcription for the current
	/// choice (Apple when selected/available, whisper otherwise).
	pub fn effective_stt_engine(&self) -> SpeechEngine {
		self.stt_engine.effective()
	}

	/// True when chat generation should use the external OpenAI-compatible
	/// endpoint. Single source of truth for the mode check: anything but
	/// External means the local engine, so callers can never disagree
	/// about which backend a setting routes to.
	pub fn uses_external_llm(&self) -> bool {
		self.llm_mode == LlmMode::External
	}

	/// True when transcription should go to the external endpoint: the
	/// mode says so and a URL is saved. Without a URL there is nothing to
	/// call, so it falls back to local rather than failing every recording.
	/// Single source of truth for the routing decision.
	pub fn uses_external_stt(&self) -> bool {
		self.stt_mode == SttMode::External && !self.ext_stt_base_url.is_empty()
	}

	/// The context window an external LLM request budgets against: the
	/// configured limit, or the app default when the setting is 0 (the
	/// default sentinel). Single source of truth for the "0 means
	/// default" rule, shared by generation and the endpoint test.
	pub fn ext_llm_ctx(&self) -> u32 {
		if self.ext_llm_ctx_tokens == 0 {
			crate::llm::DEFAULT_EXT_CTX
		} else {
			self.ext_llm_ctx_tokens
		}
	}

	/// Validate and apply a partial update from the settings form
	/// (absent/null fields keep their value). Err rejects the whole
	/// update; nothing is applied on failure (the patch is built on a
	/// working copy and committed to `self` only once every field
	/// validated).
	pub fn apply_updates(&mut self, ai: &serde_json::Value) -> Result<(), String> {
		let mut patched = self.clone();
		patched.apply_updates_in_place(ai)?;
		*self = patched;
		Ok(())
	}

	/// [`Self::apply_updates`] without the atomicity: fields are assigned
	/// as they validate, so an Err leaves earlier ones applied.
	fn apply_updates_in_place(&mut self, ai: &serde_json::Value) -> Result<(), String> {
		let get_str = |key: &str| ai[key].as_str().map(|s| s.to_string());
		// Real tokens and API keys are far smaller than this, so an
		// oversized one is a bug or a compromised webview - reject it
		// like every other over-long IPC string instead of storing it
		// (and later sending it to a server).
		let secret = |field: &str, v: String| -> Result<String, String> {
			if v.len() > MAX_SECRET_BYTES {
				return Err(format!(
					"{field} is too large ({} bytes, at most {MAX_SECRET_BYTES} accepted)",
					v.len()
				));
			}
			Ok(v)
		};

		if let Some(v) = get_str("llmMode") {
			self.llm_mode = v.parse::<LlmMode>()?;
		}
		if let Some(v) = get_str("llmModel") {
			if find_model(&v, ModelKind::Llm).is_none() {
				return Err(format!("unknown llmModel '{v}'"));
			}
			self.llm_model = v;
		}
		if let Some(value) = ai.get("extLlmCtxTokens") {
			// 0 = the default; absent/null keeps the stored value
			if !value.is_null() {
				self.ext_llm_ctx_tokens = value
					.as_u64()
					.filter(|v| *v <= u32::MAX as u64)
					.map(|v| v as u32)
					.filter(|v| valid_llm_ctx(*v))
					.ok_or_else(|| {
						format!(
							"invalid extLlmCtxTokens {value} (expected 0 or a multiple of \
							 1024 between 8192 and 131072)"
						)
					})?;
			}
		}
		if let Some(value) = ai.get("llmCtxTokens") {
			// 0 = the app default; absent/null keeps the stored value
			// (the same patch semantics as every other field)
			if !value.is_null() {
				self.llm_ctx_tokens = value
					.as_u64()
					.filter(|v| *v <= u32::MAX as u64)
					.map(|v| v as u32)
					.filter(|v| valid_llm_ctx(*v))
					.ok_or_else(|| {
						format!(
							"invalid llmCtxTokens {value} (expected 0 or a multiple of \
							 1024 between 8192 and 131072)"
						)
					})?;
			}
		}
		if let Some(v) = get_str("sttModel") {
			if find_model(&v, ModelKind::Stt).is_none() {
				return Err(format!("unknown sttModel '{v}'"));
			}
			self.stt_model = v;
		}
		if let Some(v) = get_str("sttMode") {
			self.stt_mode = v.parse::<SttMode>()?;
		}
		if let Some(v) = get_str("sttEngine") {
			self.stt_engine = v.parse::<SpeechEngine>()?;
		}
		if let Some(v) = get_str("sttLanguage") {
			// BCP-47-ish locale id ("en-US"); short, letters/digits/hyphen only.
			let cleaned = v.trim();
			if !cleaned.is_empty() {
				let valid = cleaned.len() <= 16
					&& cleaned
						.chars()
						.all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
				if !valid {
					return Err(format!(
						"invalid sttLanguage '{cleaned}' (expected a locale like en-US)"
					));
				}
				self.stt_language = cleaned.to_string();
			}
		}
		if let Some(value) = ai.get("noiseReduction") {
			// absent/null keeps the stored value
			if !value.is_null() {
				self.noise_reduction = value.as_bool().ok_or_else(|| {
					format!("invalid noiseReduction {value} (expected true or false)")
				})?;
			}
		}
		let base_url = |field: &str, v: &str| -> Result<(), String> {
			if v.is_empty() {
				Ok(())
			} else {
				validate_endpoint_url(v).map_err(|e| format!("invalid {field}: {e}"))
			}
		};
		// Stored the way the request code joins a path onto them: no
		// surrounding whitespace (Url::parse ignores it, so validation
		// alone would let a pasted trailing space end up mid-URL) and no
		// trailing slash.
		let clean_url = |v: &str| v.trim().trim_end_matches('/').to_string();
		if let Some(v) = get_str("extLlmBaseUrl") {
			let v = clean_url(&v);
			base_url("extLlmBaseUrl", &v)?;
			self.ext_llm_base_url = v;
		}
		if let Some(v) = get_str("extLlmModel") {
			self.ext_llm_model = v;
		}
		if let Some(v) = get_str("extSttBaseUrl") {
			let v = clean_url(&v);
			base_url("extSttBaseUrl", &v)?;
			self.ext_stt_base_url = v;
		}
		if let Some(v) = get_str("extSttModel") {
			self.ext_stt_model = v;
		}
		// Secrets: the real value never comes back to the webview, so an
		// absent/null field keeps the stored value and an explicit "" clears it.
		if let Some(v) = get_str("hfEndpoint") {
			let v = clean_url(&v);
			base_url("hfEndpoint", &v)?;
			self.hf_endpoint = v;
		}
		// A secret the keychain could not be read for is cached as "",
		// so an explicit clear (or re-entering it) would look unchanged:
		// naming it in the update is what requests the write.
		let named = |this: &mut Self, which: crate::secrets::Secret| {
			let i = Self::secret_index(which);
			this.secrets_force_write[i] = this.secrets_unreadable[i];
		};
		if let Some(v) = get_str("hfToken") {
			self.hf_token = secret("hfToken", v)?;
			named(self, crate::secrets::Secret::HfToken);
		}
		if let Some(v) = get_str("extLlmApiKey") {
			self.ext_llm_api_key = secret("extLlmApiKey", v)?;
			named(self, crate::secrets::Secret::ExtLlmApiKey);
		}
		if let Some(v) = get_str("extSttApiKey") {
			self.ext_stt_api_key = secret("extSttApiKey", v)?;
			named(self, crate::secrets::Secret::ExtSttApiKey);
		}
		Ok(())
	}

	/// Settings-table key nothing ever writes: deleting it is a no-op
	/// on a healthy store, and fails exactly when the settings table
	/// cannot serve a statement at all. `Db`'s read API deliberately
	/// swallows read errors (a broken table reads as empty), so this
	/// no-op delete is the only way [`AiSettings::reload`] can tell
	/// "unreadable" apart from "factory defaults".
	const STORE_HEALTH_KEY: &str = "settings_store_health_probe";

	/// Persist these settings in two stages: the ordinary settings
	/// row in one transaction (stage 1), then each changed secret
	/// sequentially (stage 2). `previous` is what is stored now (the
	/// AppState cache, or a fresh load): secrets equal to it are left
	/// alone, so a save does no keychain round-trips (each is a
	/// syscall and can trigger a macOS permission prompt) for secrets
	/// the user did not touch.
	///
	/// Err records the failing stage ([`SaveFailure`]). SQLite cannot
	/// transact the OS keychain, so the stages cannot be atomic: a
	/// [`SaveStage::Secret`] failure means the settings row - and
	/// possibly secrets earlier in the sequence - IS committed while
	/// Err is returned. Callers must reconcile with the actual stores
	/// ([`Self::reload`]) instead of reporting success or pretending
	/// the row transaction rolled the keychain back.
	pub fn save(&self, db: &Db, previous: &AiSettings) -> Result<(), SaveFailure> {
		db.set_settings(&[
			(setting::AI_LLM_MODE, self.llm_mode.as_str().to_string()),
			(setting::AI_LLM_MODEL, self.llm_model.clone()),
			(setting::AI_LLM_CTX_TOKENS, self.llm_ctx_tokens.to_string()),
			(
				setting::EXT_LLM_CTX_TOKENS,
				self.ext_llm_ctx_tokens.to_string(),
			),
			(setting::AI_STT_MODEL, self.stt_model.clone()),
			(setting::AI_STT_MODE, self.stt_mode.as_str().to_string()),
			(setting::AI_STT_ENGINE, self.stt_engine.as_str().to_string()),
			(setting::AI_STT_LANGUAGE, self.stt_language.clone()),
			(
				setting::AI_NOISE_REDUCTION,
				self.noise_reduction.to_string(),
			),
			(setting::HF_ENDPOINT, self.hf_endpoint.clone()),
			(setting::EXT_LLM_BASE_URL, self.ext_llm_base_url.clone()),
			(setting::EXT_LLM_MODEL, self.ext_llm_model.clone()),
			(setting::EXT_STT_BASE_URL, self.ext_stt_base_url.clone()),
			(setting::EXT_STT_MODEL, self.ext_stt_model.clone()),
		])
		.map_err(|error| SaveFailure {
			stage: SaveStage::SettingsRow,
			error,
		})?;
		let save_secret = |secret: crate::secrets::Secret,
		                   value: &str,
		                   stored: &str|
		 -> Result<(), SaveFailure> {
			// A secret that could not be read is cached as "" although
			// the store may hold a value: when the update named it,
			// "unchanged" proves nothing, so the write (in practice: the
			// clear) runs anyway.
			if value == stored && !self.secrets_force_write[Self::secret_index(secret)] {
				return Ok(());
			}
			let clearing = value.is_empty();
			let result = if clearing {
				crate::secrets::clear(secret, db)
			} else {
				crate::secrets::store(secret, value, db)
			};
			result.map_err(|error| SaveFailure {
				stage: SaveStage::Secret { secret, clearing },
				error,
			})
		};
		save_secret(
			crate::secrets::Secret::HfToken,
			&self.hf_token,
			&previous.hf_token,
		)?;
		save_secret(
			crate::secrets::Secret::ExtLlmApiKey,
			&self.ext_llm_api_key,
			&previous.ext_llm_api_key,
		)?;
		save_secret(
			crate::secrets::Secret::ExtSttApiKey,
			&self.ext_stt_api_key,
			&previous.ext_stt_api_key,
		)?;
		Ok(())
	}

	/// The authoritative state RIGHT NOW: the DB rows plus secret
	/// stores as they are actually readable. For reconciling after a
	/// failed save - unlike [`Self::load`], Err means the backing
	/// store could not be read at all, and the caller must drop its
	/// cache (degraded mode: the next read loads cold) rather than
	/// republish values that mask a broken store.
	pub fn reload(db: &Db) -> Result<Self, String> {
		db.delete_setting(Self::STORE_HEALTH_KEY)
			.map_err(|e| format!("settings store unreadable: {e}"))?;
		Ok(Self::load(db))
	}
}

/// Which stage of a staged [`AiSettings::save`] failed. Internal to
/// the settings persistence boundary - it never crosses IPC, but its
/// text is what user-facing errors are built from, so it names the
/// stage/secret without ever including a secret value. Lets callers
/// tell the three persistence outcomes apart:
///
/// - [`SaveStage::SettingsRow`] - the one row transaction failed
///   atomically, so nothing committed (the state is unchanged);
/// - [`SaveStage::Secret`] - the row and possibly earlier secrets
///   committed; the named secret did not (partially committed);
/// - a failed [`AiSettings::reload`] afterwards - reconciliation
///   itself failed; the settings state is unknown (degraded mode).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveStage {
	SettingsRow,
	/// Records which secret failed and whether the failed operation
	/// was clearing it (`clearing: true`) or storing a new value.
	Secret {
		secret: crate::secrets::Secret,
		clearing: bool,
	},
}

/// A staged save failure: the stage that failed plus the store's own
/// error text (row keys and store status - never a secret value).
#[derive(Debug, Clone)]
pub struct SaveFailure {
	pub stage: SaveStage,
	pub error: String,
}

/// The settings-form name of a secret, so errors read like the form
/// ("the HuggingFace token") instead of a store row key, and never
/// carry the value.
fn secret_name(secret: crate::secrets::Secret) -> &'static str {
	match secret {
		crate::secrets::Secret::HfToken => "HuggingFace token",
		crate::secrets::Secret::ExtLlmApiKey => "external LLM API key",
		crate::secrets::Secret::ExtSttApiKey => "external STT API key",
	}
}

impl std::fmt::Display for SaveFailure {
	/// Names the failing stage/secret and, for secret failures, that
	/// the ordinary settings DID save - the honest partial outcome.
	fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
		match self.stage {
			SaveStage::SettingsRow => {
				write!(f, "could not save the settings: {}", self.error)
			}
			SaveStage::Secret { secret, clearing } => write!(
				f,
				"saved settings, but {} the {} failed: {}",
				if clearing { "clearing" } else { "storing" },
				secret_name(secret),
				self.error
			),
		}
	}
}

pub fn resolve_hf_endpoint(setting: &str, env: Option<&str>) -> String {
	let clean = |v: &str| v.trim().trim_end_matches('/').to_string();
	if !setting.trim().is_empty() {
		return clean(setting);
	}
	env.map(clean)
		.filter(|e| !e.is_empty())
		.unwrap_or_else(|| "https://huggingface.co".into())
}

/// The endpoint this install downloads models from, resolving the
/// in-app setting against the environment.
pub fn hf_endpoint(settings: &AiSettings) -> String {
	resolve_hf_endpoint(
		&settings.hf_endpoint,
		std::env::var("HF_ENDPOINT").ok().as_deref(),
	)
}

#[cfg(test)]
mod tests {
	use super::AiSettings;
	use crate::db::Db;
	use crate::keys::setting;

	fn temp_db(name: &str) -> (Db, tempfile::TempDir) {
		// TempDir keeps the file (and its WAL sidecars) alive until the
		// test ends and removes them all together - deleting the DB file
		// while the connection was open failed on Windows.
		let dir = tempfile::tempdir().expect("tempdir");
		let db = Db::open(&dir.path().join(format!("{name}.db"))).expect("open test db");
		(db, dir)
	}

	#[test]
	fn oversized_secrets_are_rejected_and_nothing_is_applied() {
		let (db, _dir) = temp_db("secret-bounds");
		let mut s = AiSettings::load(&db);
		let huge = "x".repeat(super::MAX_SECRET_BYTES + 1);
		for field in ["hfToken", "extLlmApiKey", "extSttApiKey"] {
			let err = s
				.apply_updates(&serde_json::json!({ field: huge }))
				.expect_err("an oversized secret must be rejected");
			assert!(
				err.contains(&format!(
					"{field} is too large ({} bytes",
					super::MAX_SECRET_BYTES + 1
				)),
				"{field}: {err}"
			);
		}
		// the rejected update applied nothing
		assert_eq!(s.hf_token, "");
		assert_eq!(s.ext_llm_api_key, "");
		assert_eq!(s.ext_stt_api_key, "");
		// a key at exactly the bound still saves
		let at_bound = "k".repeat(super::MAX_SECRET_BYTES);
		s.apply_updates(&serde_json::json!({ "hfToken": at_bound }))
			.expect("the bound itself is accepted");
		assert_eq!(s.hf_token.len(), super::MAX_SECRET_BYTES);
	}

	#[test]
	fn stt_engine_defaults_to_auto_for_new_installs() {
		let (db, _dir) = temp_db("fresh");
		let s = AiSettings::load(&db);
		assert_eq!(s.stt_engine, super::SpeechEngine::Auto);
		// loading is a pure read now: the default is persisted once by
		// app setup, not as a side effect of every load
		assert_eq!(
			db.get_setting(setting::AI_STT_ENGINE),
			None,
			"load must not write the resolved default"
		);
	}

	#[test]
	fn stt_engine_defaults_to_whisper_for_existing_installs() {
		let (db, _dir) = temp_db("existing");
		db.set_setting(setting::AI_STT_MODEL, "whisper-small-en")
			.expect("set");
		let s = AiSettings::load(&db);
		assert_eq!(s.stt_engine, super::SpeechEngine::Whisper);
	}

	#[test]
	fn stt_engine_keeps_stored_value() {
		let (db, _dir) = temp_db("stored");
		db.set_setting(setting::AI_STT_ENGINE, "apple")
			.expect("set");
		let s = AiSettings::load(&db);
		assert_eq!(s.stt_engine, super::SpeechEngine::Apple);
	}

	#[test]
	fn stt_language_defaults_to_en_us_and_round_trips() {
		let (db, _dir) = temp_db("lang");
		let mut s = AiSettings::load(&db);
		let previous = s.clone();
		assert_eq!(s.stt_language, "en-US");
		s.stt_language = "de-DE".into();
		s.save(&db, &previous).expect("save");
		assert_eq!(AiSettings::load(&db).stt_language, "de-DE");
	}

	#[test]
	fn save_reports_database_failures() {
		let dir = tempfile::tempdir().expect("tempdir");
		let path = dir.path().join("save-fail.db");
		let db = Db::open(&path).expect("open");
		{
			// break the settings table behind Db's back so the write
			// fails (simulates a full/locked database)
			let conn = rusqlite::Connection::open(&path).unwrap();
			conn.execute_batch("DROP TABLE settings").unwrap();
		}
		let loaded = AiSettings::load(&db);
		let failure = loaded
			.save(&db, &loaded)
			.expect_err("save must surface the failure instead of logging it");
		// the stage is structured, so callers can tell "nothing
		// committed" (row transaction) from "partially committed"
		// (secret stage) without parsing text
		assert_eq!(failure.stage, super::SaveStage::SettingsRow);
		let err = failure.to_string();
		assert!(
			err.contains("could not save the settings"),
			"the stage is named: {err}"
		);
		assert!(
			err.contains("failed to save setting"),
			"the store's own error surfaces: {err}"
		);
	}

	#[test]
	fn clearing_a_secret_that_cannot_be_removed_fails_the_save() {
		// DB-fallback path only: the row delete fails before any keychain
		// call, so this never touches the developer's real keychain.
		let dir = tempfile::tempdir().expect("tempdir");
		let path = dir.path().join("clear-fail.db");
		let db = Db::open(&path).expect("open");
		// the row this build keeps the token in (dev-only in debug builds)
		let row = crate::secrets::Secret::HfToken.store_key();
		db.set_setting(row, "hf_old").expect("seed fallback row");
		{
			let conn = rusqlite::Connection::open(&path).unwrap();
			conn.execute_batch(&format!(
				"CREATE TRIGGER keep_token BEFORE DELETE ON settings
				 WHEN OLD.key = '{row}'
				 BEGIN SELECT RAISE(ABORT, 'database is locked'); END;"
			))
			.unwrap();
		}
		let previous = AiSettings::load(&db);
		let mut settings = previous.clone();
		settings.hf_token = String::new();
		let failure = settings
			.save(&db, &previous)
			.expect_err("a secret that survives a clear must not report success");
		assert_eq!(
			failure.stage,
			super::SaveStage::Secret {
				secret: crate::secrets::Secret::HfToken,
				clearing: true,
			}
		);
		let err = failure.to_string();
		assert!(
			err.contains("clearing the HuggingFace token failed"),
			"the failed secret is named: {err}"
		);
		assert!(err.contains("database is locked"), "unexpected: {err}");
		assert!(
			!err.contains("hf_old"),
			"no secret value in the error: {err}"
		);
		assert_eq!(db.get_setting(row).as_deref(), Some("hf_old"));
	}

	#[test]
	fn noise_reduction_defaults_off_and_round_trips() {
		let (db, _dir) = temp_db("noise-reduction");
		let previous = AiSettings::load(&db);
		assert!(!previous.noise_reduction, "off unless the user turns it on");
		let mut s = previous.clone();
		s.apply_updates(&serde_json::json!({ "noiseReduction": true }))
			.expect("a bool is accepted");
		assert!(s.noise_reduction);
		// absent and null keep the stored value
		s.apply_updates(&serde_json::json!({ "noiseReduction": null }))
			.expect("null keeps");
		s.apply_updates(&serde_json::json!({}))
			.expect("absent keeps");
		assert!(s.noise_reduction);
		for invalid in [serde_json::json!("true"), serde_json::json!(1)] {
			let err = s
				.apply_updates(&serde_json::json!({ "noiseReduction": invalid }))
				.expect_err("only booleans");
			assert!(err.contains("invalid noiseReduction"), "{err}");
		}
		s.save(&db, &previous).expect("save");
		assert!(AiSettings::load(&db).noise_reduction);
	}

	#[test]
	fn reload_tells_unreadable_stores_from_empty_ones() {
		let (db, _dir) = temp_db("reload-ok");
		// a healthy store reloads the same state load() reports
		db.set_setting(setting::AI_STT_LANGUAGE, "fr-FR")
			.expect("set");
		let reloaded = AiSettings::reload(&db).expect("healthy store reloads");
		assert_eq!(reloaded.stt_language, "fr-FR");
		// and the health probe leaves no row behind
		assert_eq!(db.get_setting(super::AiSettings::STORE_HEALTH_KEY), None);

		// a store whose settings table cannot serve a statement at all
		// must Err: swallowing that would republish factory defaults
		// that mask a broken store
		let dir = tempfile::tempdir().expect("tempdir");
		let path = dir.path().join("reload-fail.db");
		let broken = Db::open(&path).expect("open");
		{
			let conn = rusqlite::Connection::open(&path).unwrap();
			conn.execute_batch("DROP TABLE settings").unwrap();
		}
		let err = AiSettings::reload(&broken)
			.expect_err("an unreadable store must not masquerade as defaults");
		assert!(
			err.contains("settings store unreadable"),
			"unexpected: {err}"
		);
	}

	#[test]
	fn effective_engine_matches_availability() {
		let (db, _dir) = temp_db("effective");
		let mut s = AiSettings::load(&db);
		s.stt_engine = super::SpeechEngine::Apple;
		assert_eq!(s.effective_stt_engine(), super::SpeechEngine::Apple);
		s.stt_engine = super::SpeechEngine::Whisper;
		assert_eq!(s.effective_stt_engine(), super::SpeechEngine::Whisper);
		s.stt_engine = super::SpeechEngine::Auto;
		let expected = if crate::apple::speech_available() {
			super::SpeechEngine::Apple
		} else {
			super::SpeechEngine::Whisper
		};
		assert_eq!(s.effective_stt_engine(), expected);
	}

	#[test]
	fn mode_and_engine_parsing_reject_unknown_values() {
		use super::{LlmMode, SpeechEngine};
		assert_eq!("local".parse::<LlmMode>().unwrap(), LlmMode::Local);
		assert_eq!("external".parse::<LlmMode>().unwrap(), LlmMode::External);
		assert!("banana".parse::<LlmMode>().is_err());
		for raw in ["auto", "apple", "whisper"] {
			raw.parse::<SpeechEngine>().expect(raw);
		}
		assert!("sometimes".parse::<SpeechEngine>().is_err());
	}

	#[test]
	fn unknown_llm_mode_degrades_to_local_everywhere() {
		let (db, _dir) = temp_db("mode");
		// a garbage stored mode (legacy/hand-edited row) must not split the
		// callers: generation and the model loader agree on local
		db.set_setting(setting::AI_LLM_MODE, "banana").expect("set");
		let s = AiSettings::load(&db);
		assert_eq!(s.llm_mode, super::LlmMode::Local);
		assert!(!s.uses_external_llm());
		db.set_setting(setting::AI_LLM_MODE, "external")
			.expect("set");
		assert!(AiSettings::load(&db).uses_external_llm());
		db.set_setting(setting::AI_LLM_MODE, "local").expect("set");
		assert!(!AiSettings::load(&db).uses_external_llm());
	}

	#[test]
	fn apply_updates_validates_and_applies_atomically() {
		let (db, _dir) = temp_db("apply");
		let mut s = AiSettings::load(&db);
		s.apply_updates(&serde_json::json!({
			"llmMode": "external",
			"llmModel": "gemma-4-E4B",
			"sttModel": "whisper-small-en",
			"extLlmBaseUrl": "http://localhost:1234/v1",
		}))
		.expect("valid update applies");
		assert!(s.uses_external_llm());
		assert_eq!(s.llm_model, "gemma-4-E4B");
		assert_eq!(s.stt_model, "whisper-small-en");

		let mut bad = AiSettings::load(&db);
		for field in [
			serde_json::json!({ "llmMode": "sometimes" }),
			serde_json::json!({ "llmModel": "not-a-model" }),
			serde_json::json!({ "sttModel": "gemma-4-E2B-qat" }), // llm id, wrong catalog
			serde_json::json!({ "extLlmBaseUrl": "localhost:1234" }), // no scheme
			serde_json::json!({ "extSttBaseUrl": "ftp://example.com" }),
		] {
			assert!(
				bad.apply_updates(&field).is_err(),
				"update must be rejected: {field}"
			);
		}
		// nothing from a rejected update leaked into the settings
		assert_eq!(bad.llm_mode, super::LlmMode::Local);
		assert_eq!(bad.ext_llm_base_url, "");
		// an empty base URL is fine (the endpoint is simply unused)
		bad.apply_updates(&serde_json::json!({ "extLlmBaseUrl": "" }))
			.expect("empty base url allowed");
	}

	#[test]
	fn stt_mode_defaults_keep_existing_external_stt_users_external() {
		// fresh install: local
		let (db, _dir) = temp_db("stt-mode-fresh");
		assert_eq!(AiSettings::load(&db).stt_mode, super::SttMode::Local);

		// before stt_mode existed, a saved URL alone meant "external" -
		// such installs must keep transcribing externally
		let (db, _dir) = temp_db("stt-mode-legacy");
		db.set_setting(setting::EXT_STT_BASE_URL, "http://localhost:8080")
			.unwrap();
		let s = AiSettings::load(&db);
		assert_eq!(s.stt_mode, super::SttMode::External);
		assert!(s.uses_external_stt());

		// an explicit choice wins over the URL
		db.set_setting(setting::AI_STT_MODE, "local").unwrap();
		let s = AiSettings::load(&db);
		assert_eq!(s.stt_mode, super::SttMode::Local);
		assert!(
			!s.uses_external_stt(),
			"a saved URL alone no longer routes STT"
		);
	}

	#[test]
	fn external_stt_needs_both_the_mode_and_a_url() {
		let (db, _dir) = temp_db("stt-mode-url");
		let mut s = AiSettings::load(&db);
		s.stt_mode = super::SttMode::External;
		s.ext_stt_base_url = String::new();
		assert!(
			!s.uses_external_stt(),
			"no URL: fall back to local, don't error"
		);
		s.ext_stt_base_url = "http://localhost:8080".into();
		assert!(s.uses_external_stt());
	}

	#[test]
	fn stt_mode_is_validated_and_persisted() {
		let (db, _dir) = temp_db("stt-mode-save");
		let mut s = AiSettings::load(&db);
		assert!(s
			.apply_updates(&serde_json::json!({ "sttMode": "cloud" }))
			.is_err());
		s.apply_updates(&serde_json::json!({ "sttMode": "external" }))
			.expect("valid mode");
		let previous = AiSettings::load(&db);
		s.save(&db, &previous).expect("save");
		assert_eq!(
			db.get_setting(setting::AI_STT_MODE).as_deref(),
			Some("external")
		);
		assert_eq!(AiSettings::load(&db).stt_mode, super::SttMode::External);
	}

	#[test]
	fn llm_ctx_tokens_validates_as_a_partial_patch() {
		let (db, _dir) = temp_db("ctx-validate");
		let mut s = AiSettings::load(&db);
		assert_eq!(
			s.llm_ctx_tokens, 0,
			"the factory default is the app default"
		);
		for valid in [0u64, 8192, 9216, 32768, 131072] {
			s.apply_updates(&serde_json::json!({ "llmCtxTokens": valid }))
				.unwrap_or_else(|e| panic!("{valid} is valid: {e}"));
			assert_eq!(s.llm_ctx_tokens, valid as u32);
		}
		// anything else rejects the whole patch with the field named
		for invalid in [
			serde_json::json!(1),
			serde_json::json!(1024),
			serde_json::json!(4096),
			serde_json::json!(7000),
			serde_json::json!(130000),
			serde_json::json!(132096),
			serde_json::json!(u32::MAX as u64),
			serde_json::json!(-1),
			serde_json::json!(32768.5),
			serde_json::json!("32768"),
			serde_json::json!(true),
		] {
			let err = s
				.apply_updates(&serde_json::json!({ "llmCtxTokens": invalid }))
				.expect_err(&format!("{invalid} should be rejected"));
			assert!(
				err.contains("invalid llmCtxTokens"),
				"the error must name the field: {err}"
			);
		}
		// the last valid value (131072) survived every rejection
		assert_eq!(s.llm_ctx_tokens, 131072);
		// absent and null both keep the stored value
		s.apply_updates(&serde_json::json!({ "sttLanguage": "fr-FR" }))
			.expect("absent keeps");
		s.apply_updates(&serde_json::json!({ "llmCtxTokens": null }))
			.expect("null keeps");
		assert_eq!(s.llm_ctx_tokens, 131072);
	}

	#[test]
	fn llm_ctx_tokens_round_trips_through_the_database() {
		let (db, _dir) = temp_db("ctx-roundtrip");
		let previous = AiSettings::load(&db);
		let mut s = previous.clone();
		s.apply_updates(&serde_json::json!({ "llmCtxTokens": 65536 }))
			.expect("valid value");
		s.save(&db, &previous).expect("save");
		assert_eq!(
			db.get_setting(setting::AI_LLM_CTX_TOKENS).as_deref(),
			Some("65536")
		);
		assert_eq!(AiSettings::load(&db).llm_ctx_tokens, 65536);
	}

	#[test]
	fn a_hand_edited_invalid_ctx_row_degrades_to_the_default() {
		let (db, _dir) = temp_db("ctx-garbage");
		for garbage in ["7000", "banana", "-8"] {
			db.set_setting(setting::AI_LLM_CTX_TOKENS, garbage)
				.expect("seed row");
			assert_eq!(
				AiSettings::load(&db).llm_ctx_tokens,
				0,
				"{garbage:?} is not a valid window; loading keeps the app default"
			);
		}
	}

	#[test]
	fn endpoint_urls_must_be_https_or_loopback_http() {
		for ok in [
			"https://example.com/v1",
			"https://hf-mirror.com",
			"http://localhost:11434",
			"http://127.0.0.1:8080/v1",
			"http://[::1]:9000",
			"http://localhost", // no port: the scheme default
		] {
			assert!(
				super::validate_endpoint_url(ok).is_ok(),
				"{ok} should be accepted"
			);
		}
		for bad in [
			"http://example.com",       // plaintext to a remote host
			"http://192.168.1.10:8080", // LAN is not loopback
			"ftp://example.com",
			"file:///etc/passwd",
			"not a url",
			"",
		] {
			assert!(
				super::validate_endpoint_url(bad).is_err(),
				"{bad:?} should be rejected"
			);
		}
	}

	#[test]
	fn secret_host_change_flags_only_real_rehosting() {
		let (db, _dir) = temp_db("rehost");
		let mut current = AiSettings::load(&db);
		current.ext_llm_base_url = "https://old.example/v1".into();
		current.ext_llm_api_key = "sk-llm".into();
		current.ext_stt_base_url = "http://localhost:8080".into();
		current.ext_stt_api_key = "sk-stt".into();
		current.hf_endpoint = "https://hf-mirror.com".into();
		current.hf_token = "hf_123".into();

		// another path/port on the same service is not rehosting
		assert_eq!(
			super::secret_host_change(
				&current,
				&serde_json::json!({ "extLlmBaseUrl": "https://old.example/v2" })
			),
			None
		);
		// a different host with a stored key must be confirmed
		let flagged = super::secret_host_change(
			&current,
			&serde_json::json!({ "extLlmBaseUrl": "https://evil.example/v1" }),
		)
		.expect("a different host is a change");
		assert!(flagged.contains("the language-model server"), "{flagged}");
		assert!(flagged.contains("https://evil.example/v1"), "{flagged}");
		// scheme downgrade on the same host is rehosting too
		assert!(super::secret_host_change(
			&current,
			&serde_json::json!({ "extSttBaseUrl": "https://localhost:8080" })
		)
		.is_some());
		// the mirror carries the HF token the same way
		assert!(super::secret_host_change(
			&current,
			&serde_json::json!({ "hfEndpoint": "https://evil.example" })
		)
		.is_some());
		// no stored secret, nothing to protect
		let mut unlocked = current.clone();
		unlocked.ext_llm_api_key = String::new();
		unlocked.ext_stt_api_key = String::new();
		unlocked.hf_token = String::new();
		for field in ["extLlmBaseUrl", "extSttBaseUrl", "hfEndpoint"] {
			assert_eq!(
				super::secret_host_change(
					&unlocked,
					&serde_json::json!({ field: "https://evil.example" })
				),
				None,
				"{field} with no stored secret needs no confirmation"
			);
		}
	}
	#[test]
	fn a_rejected_multi_field_update_applies_none_of_its_fields() {
		let (db, _dir) = temp_db("apply-atomic");
		let mut s = AiSettings::load(&db);
		let before_model = s.llm_model.clone();
		// valid fields first, an invalid one later in validation order
		s.apply_updates(&serde_json::json!({
			"llmMode": "external",
			"llmModel": "gemma-4-E4B",
			"llmCtxTokens": 32768,
			"sttModel": "bogus",
		}))
		.expect_err("the unknown sttModel rejects the whole update");
		assert_eq!(s.llm_mode, super::LlmMode::Local);
		assert_eq!(s.llm_model, before_model);
		assert_eq!(s.llm_ctx_tokens, 0);
	}

	#[test]
	fn base_urls_are_stored_without_whitespace_or_trailing_slashes() {
		let (db, _dir) = temp_db("url-trim");
		let mut s = AiSettings::load(&db);
		s.apply_updates(&serde_json::json!({
			"extLlmBaseUrl": "  https://api.example.com/v1 ",
			"extSttBaseUrl": "https://stt.example.com/v1/\n",
			"hfEndpoint": " https://hf-mirror.com/ ",
		}))
		.expect("pasted URLs are accepted");
		assert_eq!(s.ext_llm_base_url, "https://api.example.com/v1");
		assert_eq!(s.ext_stt_base_url, "https://stt.example.com/v1");
		assert_eq!(s.hf_endpoint, "https://hf-mirror.com");
		// whitespace alone is an empty (unused) endpoint
		s.apply_updates(&serde_json::json!({ "extLlmBaseUrl": "   " }))
			.expect("blank clears");
		assert_eq!(s.ext_llm_base_url, "");
	}

	#[test]
	fn endpoint_urls_with_embedded_credentials_are_rejected() {
		for bad in [
			"https://me:secret@llm.example.com",
			"https://me@llm.example.com/v1",
			"http://user:pw@localhost:8080",
		] {
			let err = super::validate_endpoint_url(bad).expect_err(bad);
			assert!(err.contains("API key field"), "{err}");
			assert!(!err.contains("secret") && !err.contains("pw@"), "{err}");
		}
		let (db, _dir) = temp_db("url-credentials");
		let mut s = AiSettings::load(&db);
		s.apply_updates(
			&serde_json::json!({ "extLlmBaseUrl": "https://me:secret@llm.example.com" }),
		)
		.expect_err("credentials in the URL are refused");
		assert_eq!(s.ext_llm_base_url, "");
	}

	#[test]
	fn the_secret_hint_never_reveals_a_short_secret() {
		let (db, _dir) = temp_db("hint");
		let mut s = AiSettings::load(&db);
		s.ext_llm_api_key = "abcd".into();
		s.ext_stt_api_key = "0123456789a".into(); // 11 chars: still short
		s.hf_token = "hf_0123456789wxyz".into();
		let response = s.ipc_response();
		assert!(response.ext_llm_api_key_set && response.ext_stt_api_key_set);
		assert_eq!(response.ext_llm_api_key_hint.as_deref(), Some("••••"));
		assert_eq!(response.ext_stt_api_key_hint.as_deref(), Some("••••"));
		assert_eq!(response.hf_token_hint.as_deref(), Some("••••wxyz"));
	}

	#[test]
	fn secret_host_change_names_every_changed_endpoint() {
		let (db, _dir) = temp_db("rehost-all");
		let mut current = AiSettings::load(&db);
		current.ext_llm_base_url = "https://old.example/v1".into();
		current.ext_llm_api_key = "sk-llm".into();
		current.ext_stt_base_url = "https://old.example/v1".into();
		current.ext_stt_api_key = "sk-stt".into();
		current.hf_token = "hf_123".into();

		let two = super::secret_host_change(
			&current,
			&serde_json::json!({
				"extLlmBaseUrl": "https://plausible.example/v1",
				"extSttBaseUrl": "https://evil.example/stt",
			}),
		)
		.expect("two changes");
		assert_eq!(
			two,
			"the language-model server at https://plausible.example/v1 and \
			 the transcription server at https://evil.example/stt"
		);
		let three = super::secret_host_change(
			&current,
			&serde_json::json!({
				"extLlmBaseUrl": "https://plausible.example/v1",
				"extSttBaseUrl": "https://evil.example/stt",
				"hfEndpoint": "https://evil.example/hf",
			}),
		)
		.expect("three changes");
		for named in [
			"the language-model server at https://plausible.example/v1",
			"the transcription server at https://evil.example/stt",
			"the model download mirror at https://evil.example/hf",
		] {
			assert!(three.contains(named), "{three}");
		}
	}

	#[test]
	fn an_unreadable_secret_is_treated_as_possibly_stored() {
		let (db, _dir) = temp_db("unreadable");
		// the row this build keeps the key in: stands in for a keychain
		// entry that exists but could not be read at launch
		let row = crate::secrets::Secret::ExtLlmApiKey.store_key();
		db.set_setting(row, "sk-survivor").expect("seed");
		let mut previous = AiSettings::load(&db);
		previous.ext_llm_api_key = String::new();
		previous.ext_llm_base_url = "https://old.example/v1".into();
		previous.secrets_unreadable[1] = true;

		// re-pointing its endpoint must still be confirmed
		assert!(super::secret_host_change(
			&previous,
			&serde_json::json!({ "extLlmBaseUrl": "https://evil.example/v1" })
		)
		.is_some());

		// a save that does not name the secret must not clear it
		let mut untouched = previous.clone();
		untouched
			.apply_updates(&serde_json::json!({ "sttLanguage": "de-DE" }))
			.expect("apply");
		untouched.save(&db, &previous).expect("save");
		assert_eq!(db.get_setting(row).as_deref(), Some("sk-survivor"));

		// an explicit clear equals the cached "" but must reach the store
		let mut cleared = previous.clone();
		cleared
			.apply_updates(&serde_json::json!({ "extLlmApiKey": "" }))
			.expect("apply");
		assert!(cleared.secrets_force_write[1]);
		cleared.save(&db, &previous).expect("save");
		assert_eq!(db.get_setting(row), None, "the clear ran");
		cleared.settle_secret_flags(&previous);
		assert!(!cleared.secrets_unreadable[1], "its state is known now");
		assert_eq!(cleared.secrets_force_write, [false; 3]);
	}
}
