use serde_json::json;
use tauri::Manager;
use tauri_plugin_dialog::DialogExt;

use crate::commands::data::{cap_title, MAX_TITLE_CHARS};
use crate::commands::{run_blocking, run_blocking_write};
use crate::reactions::{is_valid_reaction, SharedSectionReaction};
use crate::types::{IdeaItem, IdeaType, ASK_A_DIFFERENT_QUESTION};
use crate::AppState;

// Trust model: share files are plain JSON the user received however they
// liked (email, AirDrop, ...). Nothing cryptographically ties a file to an
// author - a crafted file can claim any author name or share id (which can
// get a later import of the real file refused as a different idea with the
// same id, or - claiming the same author too - replace an imported copy
// nothing depends on yet). That is an accepted property of this
// peer-to-peer, trust-based flow; the surfaces below still bound the file
// and EVERY field taken from it (title, result, author, ids, feedback
// items, reactions), so a hostile file can only confuse, not exhaust, the
// app.

/// Largest share file we will read into memory.
const MAX_SHARE_FILE_BYTES: u64 = 10 * 1024 * 1024;
/// Largest structured feedback document we will store.
const MAX_STRUCTURED_BYTES: usize = 1024 * 1024;
/// Longest result document a share file may carry (checked on export
/// too, so a file this app writes is one it will read). Titles are
/// bounded by `data::MAX_TITLE_CHARS`: longer means the file is hostile,
/// not chatty.
const MAX_RESULT_BYTES: usize = 1024 * 1024;
/// Longest author name kept from a share file; a longer one is cut. The
/// name is stored on the row and shown on every library card.
const MAX_AUTHOR_CHARS: usize = 100;
/// Longest share id accepted (ours are UUIDs).
const MAX_SHARE_ID_CHARS: usize = 200;
/// Most comments a structured feedback document may carry; the rest are
/// dropped (each one becomes a card beside the idea).
const MAX_FEEDBACK_ITEMS: usize = 500;
/// Longest single feedback comment kept from a share file.
const MAX_FEEDBACK_TEXT_BYTES: usize = 16 * 1024;
/// Most target-section headings read from a feedback file.
const MAX_TARGET_SECTIONS: usize = 2000;
/// Most section reactions a feedback file may carry: every one of the 8
/// emojis on ~60 sections. More means a hostile file, not a keen reader.
const MAX_IMPORTED_REACTIONS: usize = 500;

pub const SHARE_FORMAT: &str = "brainstory-share";
pub const SHARE_VERSION: i64 = 1;

/// The versioned content of a share file, independent of how it travels.
/// `build_export_payload` turns this into JSON; `parse_share_payload`
/// validates untrusted bytes back into it. Both are pure so the
/// export -> import contract can be unit-tested end to end.
#[derive(Debug, Clone, PartialEq, ts_rs::TS)]
// ts-only (the wire is built by build_export_payload): describes the
// per-kind payload fields that travel under the envelope's "idea" /
// "feedback" key, tagged the way the file's top-level "kind" names them
#[ts(
	export,
	export_to = "../../src/tauri/generated/",
	tag = "kind",
	rename_all = "snake_case"
)]
pub enum SharePayload {
	#[ts(rename_all = "snake_case")]
	Idea {
		share_id: String,
		title: String,
		result: String,
		idea_type: IdeaType,
		created_at: Option<String>,
	},
	#[ts(rename_all = "snake_case")]
	Feedback {
		target_share_id: String,
		target_title: String,
		title: String,
		result: String,
		#[ts(type = "unknown", optional)]
		structured_result: Option<serde_json::Value>,
		created_at: Option<String>,
		/// the feedback author's own reactions on the target idea's
		/// sections (optional in the file; older files have none)
		reactions: Vec<SharedSectionReaction>,
		/// the heading of every section of the target idea as the
		/// feedback author saw it, in section-index order (index 0 is the
		/// title slot). The reactions are bare indexes into this list;
		/// the import uses it to put each one on the section it was
		/// given to even when the idea was edited since. None in older
		/// files. (Internal to the file format: not part of the
		/// generated TypeScript type.)
		#[ts(skip)]
		target_sections: Option<Vec<String>>,
	},
}

impl SharePayload {
	pub fn kind_label(&self) -> &'static str {
		match self {
			SharePayload::Idea { .. } => "idea",
			SharePayload::Feedback { .. } => "feedback",
		}
	}
}

/// The share's author plus its payload.
#[derive(Debug, Clone, PartialEq, ts_rs::TS)]
#[ts(export, export_to = "../../src/tauri/generated/")]
pub struct ParsedShare {
	pub author: String,
	pub payload: SharePayload,
}

/// Serialize a share payload into the portable JSON envelope.
pub fn build_export_payload(author: &str, payload: &SharePayload) -> serde_json::Value {
	let mut root = json!({
		"format": SHARE_FORMAT,
		"version": SHARE_VERSION,
		"exported_at": jiff::Timestamp::now().to_string(),
		"author": author,
	});
	match payload {
		SharePayload::Idea {
			share_id,
			title,
			result,
			idea_type,
			created_at,
		} => {
			root["kind"] = json!("idea");
			root["idea"] = json!({
				"share_id": share_id,
				"title": title,
				"result": result,
				"type": idea_type,
				"created_at": created_at,
			});
		}
		SharePayload::Feedback {
			target_share_id,
			target_title,
			title,
			result,
			structured_result,
			created_at,
			reactions,
			target_sections,
		} => {
			root["kind"] = json!("feedback");
			root["feedback"] = json!({
				"target_share_id": target_share_id,
				"target_title": target_title,
				"title": title,
				"result": result,
				"structured_result": structured_result,
				"created_at": created_at,
				"reactions": reactions,
			});
			if let Some(sections) = target_sections {
				root["feedback"]["target_sections"] = json!(sections);
			}
		}
	}
	root
}

/// Prefer the original creation date; malformed strings fall back to now.
fn parse_created_at(value: Option<&str>) -> Option<String> {
	let value = value?;
	jiff::civil::DateTime::strptime("%Y-%m-%dT%H:%M:%S", value)
		.ok()
		.map(|_| value.to_string())
}

/// Validate untrusted share-file bytes into a typed payload. Missing or
/// wrongly-typed optional fields fall back to defaults; structural
/// problems (bad JSON, wrong format, unknown version/kind) are errors.
pub fn parse_share_payload(raw: &str) -> Result<ParsedShare, String> {
	// editors on Windows like to prepend a byte-order mark when a file is
	// re-saved; JSON does not allow one
	let raw = raw.strip_prefix('\u{feff}').unwrap_or(raw);
	let root: serde_json::Value =
		serde_json::from_str(raw).map_err(|e| format!("not a valid share file: {e}"))?;
	if root["format"].as_str() != Some(SHARE_FORMAT) {
		return Err("not a brainstory share file".into());
	}
	match root["version"].as_i64() {
		Some(v) if v == SHARE_VERSION => {}
		Some(v) if v > SHARE_VERSION => {
			return Err(format!(
				"share file version {v} is newer than this app supports - update Brainstory and try again"
			))
		}
		Some(v) => {
			return Err(format!(
				"share file version {v} is older than this app supports - please re-export"
			))
		}
		None => return Err("share file is missing its version".into()),
	}
	let author = cap_author(
		root["author"]
			.as_str()
			.filter(|s| !s.is_empty())
			.unwrap_or("Anonymous"),
	);
	let kind = root["kind"]
		.as_str()
		.ok_or_else(|| "share file is missing its kind".to_string())?;

	let payload = match kind {
		"idea" => {
			let idea = &root["idea"];
			let title = idea["title"].as_str().unwrap_or("Imported idea");
			let result = idea["result"].as_str().unwrap_or("");
			let idea_type = idea["type"].as_str().unwrap_or(IdeaType::Original.as_str());
			validate_imported_fields(title, result)?;
			if idea_type != IdeaType::Original.as_str() {
				// A share file can claim any type string; only original
				// ideas exist in exports, so anything else is a crafted
				// file trying to smuggle e.g. "daily_intent" into the
				// library.
				return Err(format!(
					"share files can only contain original ideas, not '{idea_type}'"
				));
			}
			SharePayload::Idea {
				share_id: imported_share_id(&idea["share_id"])?,
				title: title.to_string(),
				result: result.to_string(),
				idea_type: IdeaType::Original,
				created_at: parse_created_at(idea["created_at"].as_str()),
			}
		}
		"feedback" => {
			let feedback = &root["feedback"];
			let title = feedback["title"].as_str().unwrap_or("");
			let result = feedback["result"].as_str().unwrap_or("");
			validate_imported_fields(title, result)?;
			let target_title = feedback["target_title"].as_str().unwrap_or("");
			// only ever compared with local titles, which are bounded too
			validate_imported_fields(target_title, "")?;
			SharePayload::Feedback {
				target_share_id: imported_share_id(&feedback["target_share_id"])?,
				target_title: target_title.to_string(),
				title: title.to_string(),
				result: result.to_string(),
				// only feedback-contract documents are stored; a malformed
				// one degrades to none, keeping the readable feedback
				structured_result: sanitize_structured_feedback(&feedback["structured_result"]),
				created_at: parse_created_at(feedback["created_at"].as_str()),
				reactions: parse_reactions(&feedback["reactions"])?,
				target_sections: parse_target_sections(&feedback["target_sections"]),
			}
		}
		other => return Err(format!("unknown share kind: {other}")),
	};
	Ok(ParsedShare { author, payload })
}

/// Validate an imported structured feedback document against the
/// feedback contract (an object with a `feedback_items` array of
/// members; the model-generated twin is `extract_feedback_json` in
/// commands/ai.rs). A document whose container is unusable - not an
/// object, no `feedback_items` key, or a non-array value - is degraded
/// to none, exactly like unparseable model output, so the readable
/// feedback idea still imports. Unusable members are skipped instead so
/// the valid ones beside them survive; survivors keep their original
/// order (comment reactions are keyed by index into the stored array, so
/// a skipped member must never renumber them).
///
/// The file is untrusted, so only what the contract names is kept: the
/// `feedback_items` key of the document, the three known keys of each
/// member, at most [`MAX_FEEDBACK_ITEMS`] members (the first ones), and
/// no comment longer than [`MAX_FEEDBACK_TEXT_BYTES`]. Anything else in
/// the document is dropped rather than stored.
fn sanitize_structured_feedback(value: &serde_json::Value) -> Option<serde_json::Value> {
	const ITEM_KEYS: [&str; 3] = ["oid_heading_text", "matched_spans", "feedback_text"];
	let items = value.as_object()?.get("feedback_items")?.as_array()?;
	let usable = items.iter().filter(|item| {
		is_usable_feedback_item(item)
			&& item["feedback_text"]
				.as_str()
				.is_some_and(|text| text.len() <= MAX_FEEDBACK_TEXT_BYTES)
	});
	if usable.clone().count() > MAX_FEEDBACK_ITEMS {
		log::warn!(
			"a share file carries more than {MAX_FEEDBACK_ITEMS} feedback comments; keeping the first {MAX_FEEDBACK_ITEMS}"
		);
	}
	let kept: Vec<serde_json::Value> = usable
		.take(MAX_FEEDBACK_ITEMS)
		.map(|item| {
			let mut member = serde_json::Map::new();
			for key in ITEM_KEYS {
				if let Some(value) = item.get(key) {
					member.insert(key.into(), value.clone());
				}
			}
			serde_json::Value::Object(member)
		})
		.collect();
	Some(json!({ "feedback_items": kept }))
}

/// A structured feedback member is usable when it is an object whose
/// `feedback_text` is a non-empty string (the visible comment) and whose
/// `oid_heading_text`, when present, is a string: a non-string heading
/// can never be placed on a section and crashes the frontend heading
/// parser at display time. An absent or null heading is fine
/// (aggregation logs and skips those comments), matching the model
/// pipeline's historical tolerance.
pub(crate) fn is_usable_feedback_item(item: &serde_json::Value) -> bool {
	let Some(obj) = item.as_object() else {
		return false;
	};
	let text = obj.get("feedback_text").and_then(|t| t.as_str());
	match text.map(str::trim) {
		Some(t) if !t.is_empty() => {}
		_ => return false,
	}
	match obj.get("oid_heading_text") {
		None | Some(serde_json::Value::Null) => true,
		Some(heading) => heading.is_string(),
	}
}

/// The optional section reactions of a feedback file. Like the other
/// optional fields, a missing or wrongly-typed `reactions` falls back to
/// none, and an entry that is not a whitelisted emoji on a non-negative
/// integer section index is skipped rather than failing the whole file
/// (so a newer build's extra emojis cost only those reactions, never the
/// feedback itself). An oversized list is a hostile file and refused,
/// like an oversized title.
fn parse_reactions(value: &serde_json::Value) -> Result<Vec<SharedSectionReaction>, String> {
	let Some(entries) = value.as_array() else {
		return Ok(Vec::new());
	};
	if entries.len() > MAX_IMPORTED_REACTIONS {
		return Err(format!(
			"share file carries too many reactions (limit {MAX_IMPORTED_REACTIONS})"
		));
	}
	let mut reactions: Vec<SharedSectionReaction> = Vec::new();
	for entry in entries {
		let section_index = entry["section_index"].as_i64().filter(|i| *i >= 0);
		let emoji = entry["emoji"].as_str().filter(|e| is_valid_reaction(e));
		let (Some(section_index), Some(emoji)) = (section_index, emoji) else {
			log::warn!("skipping an invalid reaction in a share file");
			continue;
		};
		let reaction = SharedSectionReaction {
			section_index,
			emoji: emoji.to_string(),
		};
		if !reactions.contains(&reaction) {
			reactions.push(reaction);
		}
	}
	Ok(reactions)
}

/// The optional `target_sections` of a feedback file: a list of heading
/// strings. Anything else (missing, wrongly typed, a non-string member,
/// an absurd length) reads as "not given", like the other optional
/// fields, and the reactions then fall back to the plain index check.
fn parse_target_sections(value: &serde_json::Value) -> Option<Vec<String>> {
	let entries = value.as_array()?;
	if entries.len() > MAX_TARGET_SECTIONS {
		return None;
	}
	entries
		.iter()
		.map(|entry| entry.as_str().map(str::to_string))
		.collect()
}

/// An author name cut to what a library card can show.
fn cap_author(author: &str) -> String {
	author.chars().take(MAX_AUTHOR_CHARS).collect()
}

/// A share id from an untrusted file: a missing or wrongly-typed one
/// reads as none, an oversized one is a hostile file.
fn imported_share_id(value: &serde_json::Value) -> Result<String, String> {
	let id = value.as_str().unwrap_or("");
	if id.chars().count() > MAX_SHARE_ID_CHARS {
		return Err(format!(
			"share file id is too long (limit {MAX_SHARE_ID_CHARS} characters)"
		));
	}
	Ok(id.to_string())
}

/// The heading of each section of an idea's document, in the order (and
/// with the title slot at index 0) that section reactions index.
fn section_headings(idea: &IdeaItem) -> Vec<String> {
	idea.result_json
		.as_ref()
		.and_then(|sections| sections.as_array())
		.map(|sections| {
			sections
				.iter()
				.map(|section| section["heading"].as_str().unwrap_or("").trim().to_string())
				.collect()
		})
		.unwrap_or_default()
}

/// Put imported reactions on the sections of the LOCAL document. A
/// reaction is an index into the document its author saw, which may not
/// be the document as it is now (the idea can be edited between sharing
/// it and importing the feedback).
///
/// With the author's section headings (`theirs`): a reaction stays where
/// it is when the local section at its index still has the heading it
/// was given to; otherwise it moves to the one local section with that
/// heading; otherwise (the section is gone, or the heading is no longer
/// unique) it is dropped. Without them (older files) only the range can
/// be checked. A reaction never lands on a section that does not exist
/// or that its author did not react to.
fn place_reactions(
	reactions: Vec<SharedSectionReaction>,
	theirs: Option<&[String]>,
	local: &[String],
) -> Vec<SharedSectionReaction> {
	let mut placed: Vec<SharedSectionReaction> = Vec::new();
	for reaction in reactions {
		let Ok(index) = usize::try_from(reaction.section_index) else {
			continue;
		};
		let target = match theirs {
			None => (index < local.len()).then_some(index),
			Some(theirs) => theirs.get(index).and_then(|heading| {
				let heading = heading.trim();
				if local.get(index).map(String::as_str) == Some(heading) {
					return Some(index);
				}
				let mut matches = local
					.iter()
					.enumerate()
					.filter(|(_, candidate)| !heading.is_empty() && *candidate == heading);
				match (matches.next(), matches.next()) {
					(Some((moved, _)), None) => Some(moved),
					_ => None,
				}
			}),
		};
		let Some(target) = target else {
			log::warn!("skipping a reaction on a section this idea no longer has");
			continue;
		};
		let reaction = SharedSectionReaction {
			section_index: target as i64,
			emoji: reaction.emoji,
		};
		if !placed.contains(&reaction) {
			placed.push(reaction);
		}
	}
	placed
}

/// Titles and results from untrusted files are bounded independently of
/// the file-size limit so they cannot flood the library UI.
fn validate_imported_fields(title: &str, result: &str) -> Result<(), String> {
	if title.chars().count() > MAX_TITLE_CHARS {
		return Err(format!(
			"share file title is too long (limit {MAX_TITLE_CHARS} characters)"
		));
	}
	if result.len() > MAX_RESULT_BYTES {
		return Err(format!(
			"share file result is too large (limit {} bytes)",
			MAX_RESULT_BYTES
		));
	}
	Ok(())
}

/// The author and payload an export of `idea_id` carries. Split out of
/// the command so the export -> import round trip can be tested without
/// a native save dialog.
fn export_share(db: &crate::db::Db, idea_id: &str) -> Result<(String, SharePayload), String> {
	let idea = db
		.get_idea(idea_id)?
		.ok_or_else(|| format!("idea {idea_id} not found"))?;

	let is_feedback = idea.r#type.as_deref() == Some(IdeaType::Feedback.as_str());
	let own_name = db
		.get_setting(crate::keys::setting::USER_NAME)
		.filter(|s| !s.is_empty());
	// The import refuses an oversized title or result and cuts a long
	// author, so the export applies the same bounds: a file that saves
	// here must open there. A title is cut (it is derived text); a
	// document too large to share is an error the sender can act on.
	let author = cap_author(
		&idea
			.creator_name
			.clone()
			.or(own_name)
			.unwrap_or_else(|| "Anonymous".into()),
	);
	let result = idea.result.clone().unwrap_or_default();
	if result.len() > MAX_RESULT_BYTES {
		return Err(format!(
			"this document is too large to share ({} KB; a share file carries at most {} KB)",
			result.len() / 1024,
			MAX_RESULT_BYTES / 1024
		));
	}
	let title = cap_title(&idea.title);

	let payload = if is_feedback {
		let (target_share_id, target_title, reactions, target_sections) = match &idea.parent_idea {
			Some(parent) => (
				db.get_share_id(&parent.id)?
					.unwrap_or_else(|| parent.id.clone()),
				cap_title(&parent.title),
				// my own reactions on the idea this feedback is about
				// (never ones other people's imported feedback carried)
				db.my_section_reactions(&parent.id)?,
				// ...and the sections they index, as they are here
				db.get_idea(&parent.id)?
					.map(|parent| section_headings(&parent)),
			),
			None => (String::new(), String::new(), Vec::new(), None),
		};
		SharePayload::Feedback {
			target_share_id,
			target_title,
			title,
			result,
			structured_result: idea.structured_result.clone(),
			created_at: Some(idea.created_at.clone()),
			reactions,
			target_sections,
		}
	} else {
		let share_id = db
			.get_share_id(&idea.id)?
			.unwrap_or_else(|| idea.id.clone());
		SharePayload::Idea {
			share_id,
			title,
			result,
			// Every non-feedback idea travels as "original": a daily
			// intent is the author's own day plan, meaningless as the
			// reader's, and the import whitelist only accepts originals.
			idea_type: IdeaType::Original,
			created_at: Some(idea.created_at.clone()),
		}
	};
	Ok((author, payload))
}

/// Export an idea (or a feedback document) as a portable JSON file. The user
/// sends the file to the other person however they like; importing it on
/// another machine attributes the content to the author stored in the file.
/// The chat transcript is deliberately NOT included — only the distilled
/// result is shared, so the raw conversation stays on the author's machine.
#[tauri::command]
pub async fn export_idea(
	app: tauri::AppHandle,
	idea_id: String,
) -> Result<serde_json::Value, String> {
	// reading the idea (and its reactions/settings) is a blocking DB walk
	let (author, payload) = {
		let app = app.clone();
		let idea_id = idea_id.clone();
		run_blocking("export idea", move || {
			let state = app.state::<AppState>();
			export_share(&state.db, &idea_id)
		})
		.await?
	};
	let envelope = build_export_payload(&author, &payload);
	let file_tag = match &payload {
		SharePayload::Idea { idea_type, .. } => idea_type.as_str(),
		SharePayload::Feedback { .. } => "feedback",
	};
	let default_name = format!(
		"brainstory-{}-{}.json",
		file_tag,
		jiff::ZonedDateTime::now().strftime("%Y%m%d-%H%M")
	);

	let (sender, receiver) = tokio::sync::oneshot::channel();
	let dialog = app
		.dialog()
		.file()
		.set_file_name(&default_name)
		.add_filter("Brainstory share", &["json"]);
	dialog.save_file(move |path| {
		let _ = sender.send(path);
	});
	let path = receiver.await.map_err(|e| e.to_string())?;
	let Some(path) = path else {
		// user cancelled the dialog
		return Ok(json!({ "cancelled": true }));
	};
	let path = path.into_path().map_err(|e| e.to_string())?;
	let path_display = path.to_string_lossy().to_string();

	let written = serde_json::to_string_pretty(&envelope).unwrap_or_default();
	run_blocking("write share file", move || {
		std::fs::write(&path, written).map_err(|e| e.to_string())
	})
	.await?;

	Ok(json!({
		"cancelled": false,
		"path": path_display,
		"kind": payload.kind_label(),
	}))
}

/// Bold every paragraph of a transcript question on its own: markdown
/// emphasis cannot span a blank line, and a coach reply is often a
/// reflection, a blank line and then the question.
fn bold_paragraphs(text: &str) -> String {
	let mut paragraphs: Vec<String> = Vec::new();
	let mut current: Vec<&str> = Vec::new();
	for line in text.lines().chain(std::iter::once("")) {
		if line.trim().is_empty() {
			if !current.is_empty() {
				paragraphs.push(format!("**{}**", current.join("\n").trim()));
				current.clear();
			}
		} else {
			current.push(line);
		}
	}
	paragraphs.join("\n\n")
}

/// Whether a result document opens with its own level-1 heading (the
/// generated documents do: the idea's title is derived from it).
fn starts_with_title_heading(result: &str) -> bool {
	result
		.lines()
		.find(|line| !line.trim().is_empty())
		.is_some_and(|line| line.starts_with("# "))
}

/// Build the Markdown document for an idea export: the result document
/// under a `# title` heading - its own when it opens with one, the
/// idea's title otherwise, never both - and (optionally) the transcript
/// as question/answer pairs, the same pairing the idea page renders.
/// Pure, for tests.
pub(crate) fn build_markdown_document(
	title: &str,
	result: &str,
	transcript: Option<&[crate::types::ChatMessage]>,
) -> String {
	let mut doc = if starts_with_title_heading(result) {
		result.trim_start().to_string()
	} else {
		format!("# {title}\n\n{result}")
	};
	if let Some(messages) = transcript {
		if !messages.is_empty() {
			doc.push_str("\n\n## Transcript\n\n");
			let mut question: Option<&str> = None;
			let mut answers: Vec<&str> = Vec::new();
			let flush = |question: &mut Option<&str>, answers: &mut Vec<&str>, doc: &mut String| {
				if let Some(q) = question.take() {
					doc.push_str(&format!("{}\n\n", bold_paragraphs(q)));
					if answers.is_empty() {
						doc.push_str(concat!(r"_\[no answer\]_", "\n\n"));
					} else {
						for answer in answers.drain(..) {
							doc.push_str(&format!("{answer}\n\n"));
						}
					}
				}
			};
			for message in messages {
				if message.role == "assistant" {
					flush(&mut question, &mut answers, &mut doc);
					question = Some(message.content.as_str());
				} else if message.content != ASK_A_DIFFERENT_QUESTION {
					answers.push(message.content.as_str());
				}
			}
			flush(&mut question, &mut answers, &mut doc);
		}
	}
	doc.trim_end().to_string()
}

/// A filesystem-safe file name slug for the export's default name.
/// Letters and digits of every script are kept (a Japanese or Cyrillic
/// title must not collapse to the same name every time); everything
/// else - separators, punctuation, the characters file systems refuse -
/// becomes a single `-`.
fn markdown_slug(title: &str) -> String {
	let mut slug = String::new();
	for c in title.to_lowercase().chars() {
		if c.is_alphanumeric() {
			slug.push(c);
		} else if !slug.is_empty() && !slug.ends_with('-') {
			slug.push('-');
		}
	}
	// the cut can land right after a separator
	let slug: String = slug.chars().take(48).collect();
	let slug = slug.trim_matches('-');
	if slug.is_empty() {
		"idea".into()
	} else {
		slug.to_string()
	}
}

/// Export an idea as a Markdown file through the save dialog: the
/// document (and, with `include_transcript`, the conversation that
/// produced it). Returns the path so the UI can say where it went.
#[tauri::command]
pub async fn export_markdown(
	app: tauri::AppHandle,
	idea_id: String,
	include_transcript: Option<bool>,
) -> Result<serde_json::Value, String> {
	let idea = {
		let app = app.clone();
		let idea_id = idea_id.clone();
		run_blocking("load idea for markdown", move || {
			let state = app.state::<AppState>();
			state
				.db
				.get_idea(&idea_id)?
				.ok_or_else(|| format!("idea {idea_id} not found"))
		})
		.await?
	};
	let title = if idea.title.trim().is_empty() {
		"Untitled idea"
	} else {
		idea.title.trim()
	};
	let document = build_markdown_document(
		title,
		idea.result.as_deref().unwrap_or(""),
		if include_transcript.unwrap_or(false) {
			idea.transcript.as_deref()
		} else {
			None
		},
	);
	let default_name = format!("brainstory-{}.md", markdown_slug(title));

	let (sender, receiver) = tokio::sync::oneshot::channel();
	let dialog = app
		.dialog()
		.file()
		.set_file_name(&default_name)
		.add_filter("Markdown", &["md"]);
	dialog.save_file(move |path| {
		let _ = sender.send(path);
	});
	let path = receiver.await.map_err(|e| e.to_string())?;
	let Some(path) = path else {
		return Ok(json!({ "cancelled": true }));
	};
	let path = path.into_path().map_err(|e| e.to_string())?;
	let path_display = path.to_string_lossy().to_string();

	let document = document.clone();
	run_blocking("write markdown file", move || {
		std::fs::write(&path, document).map_err(|e| e.to_string())
	})
	.await?;

	Ok(json!({
		"cancelled": false,
		"path": path_display,
		"kind": "markdown",
	}))
}

/// Import a previously exported brainstory share file. Importing an idea adds
/// it to the library attributed to its author; importing feedback attaches it
/// to the matching local idea, attributed to the feedback author and marked
/// unread.
#[tauri::command]
pub async fn import_share(app: tauri::AppHandle) -> Result<serde_json::Value, String> {
	let (sender, receiver) = tokio::sync::oneshot::channel();
	app.dialog()
		.file()
		.add_filter("Brainstory share", &["json"])
		.pick_file(move |path| {
			let _ = sender.send(path);
		});
	let path = receiver.await.map_err(|e| e.to_string())?;
	let Some(path) = path else {
		return Ok(json!({ "cancelled": true }));
	};
	let path = path.into_path().map_err(|e| e.to_string())?;

	// reading + parsing the (untrusted) file is blocking work
	let parsed = {
		let path = path.clone();
		run_blocking("read share file", move || {
			// Bound the read: a corrupt or hostile multi-GB "share file"
			// must not spike memory (the dialog filter is only a hint;
			// nothing enforces it).
			let file_len = std::fs::metadata(&path)
				.map_err(|e| format!("could not read file: {e}"))?
				.len();
			if file_len > MAX_SHARE_FILE_BYTES {
				return Err(format!(
					"share file is too large ({} MB, limit {} MB)",
					file_len / (1024 * 1024),
					MAX_SHARE_FILE_BYTES / (1024 * 1024)
				));
			}
			let raw =
				std::fs::read_to_string(&path).map_err(|e| format!("could not read file: {e}"))?;
			parse_share_payload(&raw)
		})
		.await?
	};
	// the import itself is one blocking DB transaction (write-guarded)
	run_blocking_write(app, "import share", move |state| {
		import_parsed(&state.db, parsed)
	})
	.await
}

/// Everything after the file dialog: dedupe, attach and store. Split out
/// of the command so the untrusted-file handling can be unit-tested
/// without a native dialog.
fn import_parsed(
	db: &crate::db::Db,
	ParsedShare { author, payload }: ParsedShare,
) -> Result<serde_json::Value, String> {
	match payload {
		SharePayload::Idea {
			share_id,
			title,
			result,
			idea_type,
			created_at,
		} => {
			// Importing the same file twice should be a no-op, not a
			// duplicate library entry.
			let mut new_version = false;
			if !share_id.is_empty() {
				let copies = db.get_ideas_by_share_id(&share_id)?;
				if !copies.is_empty() {
					match import_known_idea(db, &copies, &title, &result, &author)? {
						Some(outcome) => return Ok(outcome),
						None => new_version = true,
					}
				}
			}
			let id = uuid::Uuid::new_v4().to_string();
			let share_id = if share_id.is_empty() {
				id.clone()
			} else {
				share_id
			};
			// imported: keeps the original timestamp but does not count
			// the row as the importer's own activity
			db.insert_idea(crate::db::NewIdea::imported(crate::db::NewIdea {
				id: &id,
				title: &title,
				idea_type,
				result: &result,
				metadata: &json!({ "imported": true }),
				creator_name: Some(&author),
				share_id: Some(&share_id),
				created_at: created_at.as_deref(),
				..Default::default()
			}))?;
			Ok(json!({
				"cancelled": false,
				"kind": "idea",
				"duplicate": false,
				"new_version": new_version,
				"id": id,
				"title": title,
				"author": author
			}))
		}
		SharePayload::Feedback {
			target_share_id,
			target_title,
			title,
			result,
			structured_result,
			created_at,
			reactions,
			target_sections,
		} => {
			let mut candidates = db.get_ideas_by_share_id(&target_share_id)?;
			if candidates.is_empty() && !target_title.is_empty() {
				// Fall back to a title match only when it is unambiguous:
				// titles are derived and truncated, so collisions are
				// plausible and attaching feedback to the wrong idea is
				// worse than a clean refusal.
				candidates.extend(db.find_idea_by_exact_title(&target_title)?);
			}
			if candidates.is_empty() {
				return Err("the original idea for this feedback is not in your library".into());
			}

			// Same feedback file twice = no-op, whichever version of the
			// idea it was attached to. "Same" covers everything the file
			// carries: a re-export with the same text but a changed
			// structured document or added reactions is a new version, not
			// a duplicate to discard.
			for parent in &candidates {
				let known = db.get_idea_children(&parent.id)?.into_iter().find(|child| {
					child.result.as_deref() == Some(result.as_str())
						&& child.creator_name.as_deref() == Some(author.as_str())
						&& child.structured_result == structured_result
				});
				let Some(existing) = known else {
					continue;
				};
				let stored_reactions = db.get_reactions(&parent.id)?.sections;
				let reactions_known = place_reactions(
					reactions.clone(),
					target_sections.as_deref(),
					&section_headings(parent),
				)
				.iter()
				.all(|reaction| {
					stored_reactions.iter().any(|stored| {
						!stored.mine
							&& stored.from.as_deref() == Some(author.as_str())
							&& stored.section_index == reaction.section_index
							&& stored.emoji == reaction.emoji
					})
				});
				if reactions_known {
					return Ok(json!({
						"cancelled": false,
						"kind": "feedback",
						"duplicate": true,
						"id": existing.id,
						"parent_id": parent.id,
						"title": feedback_title(title, parent),
						"author": author,
					}));
				}
			}

			// With several versions of the idea in the library, the
			// feedback belongs to the one whose sections its author saw;
			// when none (or the file does not say) it goes to the newest.
			let seen = target_sections
				.as_deref()
				.and_then(|theirs| {
					candidates
						.iter()
						.position(|idea| section_headings(idea) == theirs)
				})
				.unwrap_or(0);
			let parent = candidates.swap_remove(seen);
			let title = feedback_title(title, &parent);
			// The reactions index the document their author saw: put them
			// on the sections of the document as it is here (the parent
			// may have been edited since it was shared).
			let reactions = place_reactions(
				reactions,
				target_sections.as_deref(),
				&section_headings(&parent),
			);
			if let Some(v) = &structured_result {
				if v.to_string().len() > MAX_STRUCTURED_BYTES {
					return Err("feedback document is too large to import".into());
				}
			}
			let id = uuid::Uuid::new_v4().to_string();
			db.insert_idea(crate::db::NewIdea::imported(crate::db::NewIdea {
				id: &id,
				title: &title,
				idea_type: IdeaType::Feedback,
				result: &result,
				structured_result: structured_result.as_ref(),
				metadata: &json!({ "imported": true }),
				parent_idea_id: Some(&parent.id),
				creator_name: Some(&author),
				created_at: created_at.as_deref(),
				// imported feedback arrives unread so it surfaces in the
				// UI - written in the same insert, so no second statement
				// can fail after the row exists
				unread: true,
				// stored on the parent's sections, attributed to this
				// feedback (deleting it deletes them)
				parent_section_reactions: &reactions,
				..Default::default()
			}))?;
			Ok(json!({
				"cancelled": false,
				"kind": "feedback",
				"id": id,
				"parent_id": parent.id,
				"title": title,
				"author": author,
			}))
		}
	}
}

/// The title a feedback document is stored under: its own, or one
/// derived from the idea it is about.
fn feedback_title(title: String, parent: &IdeaItem) -> String {
	if title.is_empty() {
		format!("Feedback: {}", parent.title)
	} else {
		title
	}
}

/// A share file whose share id is already in the library, as `copies`
/// (newest version first, never empty). The same content as any of them
/// is a duplicate (a no-op). Different content is a revised export of the
/// same idea - the share id is stable across exports - and must not be
/// passed off as "already in your library":
///
/// - the reader's own idea (never imported) stays as it is: their copy
///   is the original;
/// - an imported copy nothing depends on yet is brought up to date in
///   place, so it keeps its id and its place in the library;
/// - an imported copy with feedback, reactions or notes tied to its
///   sections is left alone: `Ok(None)` tells the caller to store the
///   revision as a separate idea next to it, under the same share id (so
///   feedback on either version still finds its way to the author).
fn import_known_idea(
	db: &crate::db::Db,
	copies: &[IdeaItem],
	title: &str,
	result: &str,
	author: &str,
) -> Result<Option<serde_json::Value>, String> {
	let outcome = |copy: &IdeaItem, updated: bool, title: &str| {
		Some(json!({
			"cancelled": false,
			"kind": "idea",
			"duplicate": !updated,
			"updated": updated,
			"id": copy.id,
			"title": title,
			"author": author,
		}))
	};
	let same_result = |copy: &IdeaItem| copy.result.as_deref().unwrap_or("") == result;
	if let Some(known) = copies.iter().find(|copy| {
		// the reader's own idea, or a version they already have
		copy.creator_name.is_none() || (same_result(copy) && copy.title == title)
	}) {
		return Ok(outcome(known, false, &known.title));
	}
	let Some(newest) = copies.first() else {
		return Ok(None);
	};
	let known_author = newest.creator_name.as_deref().unwrap_or_default();
	if known_author != author {
		return Err(format!(
			"This file is from {author}, but the idea it updates (\"{}\") is in your library from {known_author}. Nothing was changed.",
			newest.title
		));
	}
	if !same_result(newest) {
		let has_dependents = newest.notes.is_some()
			|| !db.get_reactions(&newest.id)?.sections.is_empty()
			|| db
				.get_idea_children(&newest.id)?
				.iter()
				.any(|child| child.r#type.as_deref() != Some(IdeaType::Continuation.as_str()));
		if has_dependents {
			return Ok(None);
		}
		// (re-checked inside the transaction; a dependent added in
		// between surfaces as its error)
		db.set_idea_result_checked(&newest.id, result, None)?;
	}
	if newest.title != title {
		db.update_idea(&newest.id, Some(title), None, None, None)?;
	}
	Ok(outcome(newest, true, title))
}

#[cfg(test)]
mod tests {
	use super::{
		build_export_payload, import_parsed, parse_share_payload, ParsedShare, SharePayload,
	};
	use crate::db::Db;
	use crate::reactions::SharedSectionReaction;
	use crate::types::IdeaType;

	fn temp_db(name: &str) -> (Db, tempfile::TempDir) {
		let dir = tempfile::tempdir().expect("tempdir");
		let db = Db::open(&dir.path().join(format!("{name}.db"))).expect("open test db");
		(db, dir)
	}

	fn idea_share(share_id: &str, title: &str) -> ParsedShare {
		ParsedShare {
			author: "Ada".into(),
			payload: SharePayload::Idea {
				share_id: share_id.into(),
				title: title.into(),
				result: "r".into(),
				idea_type: IdeaType::Original,
				created_at: None,
			},
		}
	}

	fn feedback_share(target_share_id: &str, target_title: &str) -> ParsedShare {
		ParsedShare {
			author: "Grace".into(),
			payload: SharePayload::Feedback {
				target_share_id: target_share_id.into(),
				target_title: target_title.into(),
				title: "Feedback".into(),
				result: "notes".into(),
				structured_result: None,
				created_at: None,
				reactions: vec![],
				target_sections: None,
			},
		}
	}

	fn local_idea(db: &Db, id: &str, title: &str, share_id: Option<&str>) {
		db.insert_idea(crate::db::NewIdea {
			id,
			title,
			idea_type: IdeaType::Original,
			result: "r",
			metadata: &serde_json::json!({}),
			share_id,
			..Default::default()
		})
		.expect("seed local idea");
	}

	/// A local idea whose document has sections 0 (title slot), 1 `# T`,
	/// 2 `## One` and 3 `## Two`.
	const SECTIONED: &str = "# T\n\n## One\na\n\n## Two\nb";

	fn sectioned_idea(db: &Db, id: &str, share_id: Option<&str>) {
		db.insert_idea(crate::db::NewIdea {
			id,
			title: "Plan",
			idea_type: IdeaType::Original,
			result: SECTIONED,
			metadata: &serde_json::json!({}),
			share_id,
			..Default::default()
		})
		.expect("seed sectioned idea");
	}

	fn revised_share(share_id: &str, author: &str, title: &str, result: &str) -> ParsedShare {
		ParsedShare {
			author: author.into(),
			payload: SharePayload::Idea {
				share_id: share_id.into(),
				title: title.into(),
				result: result.into(),
				idea_type: IdeaType::Original,
				created_at: None,
			},
		}
	}

	#[test]
	fn a_revised_export_updates_the_imported_copy_instead_of_reading_as_a_duplicate() {
		let (db, _dir) = temp_db("revised");
		let first =
			import_parsed(&db, revised_share("share-1", "Ada", "Plan", "## v1")).expect("first");
		let id = first["id"].as_str().unwrap().to_string();

		// Ada revised the idea and sent the new file: same share id
		let second = import_parsed(&db, revised_share("share-1", "Ada", "Plan B", "## v2"))
			.expect("the revision imports");
		assert_eq!(second["duplicate"], false, "not 'already in your library'");
		assert_eq!(second["updated"], true);
		assert_eq!(second["id"], first["id"], "the copy keeps its identity");
		let stored = db.get_idea(&id).unwrap().expect("stored");
		assert_eq!(stored.result.as_deref(), Some("## v2"));
		assert_eq!(stored.title, "Plan B");
		assert_eq!(db.list_ideas().expect("list").len(), 1, "no second entry");

		// the very same file again is a plain duplicate
		let third = import_parsed(&db, revised_share("share-1", "Ada", "Plan B", "## v2"))
			.expect("duplicate");
		assert_eq!(third["duplicate"], true);
		assert_eq!(third["updated"], false);
	}

	#[test]
	fn a_revised_export_is_added_next_to_a_copy_with_work_tied_to_it() {
		let (db, _dir) = temp_db("revised-dependents");
		let first =
			import_parsed(&db, revised_share("share-1", "Ada", "Plan", SECTIONED)).expect("first");
		assert_eq!(first["new_version"], false);
		let old = first["id"].as_str().unwrap().to_string();
		// the reader reacted to a section and gave feedback on the
		// version they have
		db.toggle_section_reaction(&old, 2, "👍").unwrap();
		db.insert_idea(crate::db::NewIdea {
			id: "my-feedback",
			title: "Thoughts",
			idea_type: IdeaType::Feedback,
			result: "nice",
			metadata: &serde_json::json!({}),
			parent_idea_id: Some(&old),
			..Default::default()
		})
		.expect("feedback");

		let second = import_parsed(&db, revised_share("share-1", "Ada", "Plan", "## v2"))
			.expect("the revision is readable without deleting the old copy");
		assert_eq!(second["duplicate"], false);
		assert_eq!(second["new_version"], true);
		let new = second["id"].as_str().unwrap().to_string();
		assert_ne!(new, old);
		let result = |id: &str| db.get_idea(id).unwrap().unwrap().result;
		assert_eq!(result(&new).as_deref(), Some("## v2"));
		assert_eq!(result(&old).as_deref(), Some(SECTIONED), "untouched");
		assert_eq!(db.get_idea_children(&old).unwrap().len(), 1);
		assert_eq!(db.get_reactions(&old).unwrap().sections.len(), 1);
		// feedback on the new version still names the author's idea
		assert_eq!(db.get_share_id(&new).unwrap().as_deref(), Some("share-1"));

		// either file again is a duplicate of its own version
		for (content, id) in [(SECTIONED, &old), ("## v2", &new)] {
			let again = import_parsed(&db, revised_share("share-1", "Ada", "Plan", content))
				.expect("duplicate");
			assert_eq!(again["duplicate"], true, "{again}");
			assert_eq!(again["id"], id.as_str());
		}

		// the next revision updates the newest version, which nothing
		// depends on, instead of piling up a third
		let third =
			import_parsed(&db, revised_share("share-1", "Ada", "Plan", "## v3")).expect("third");
		assert_eq!(third["updated"], true);
		assert_eq!(third["id"], new.as_str());
		assert_eq!(result(&new).as_deref(), Some("## v3"));
		assert_eq!(result(&old).as_deref(), Some(SECTIONED));
	}

	#[test]
	fn feedback_goes_to_the_version_its_author_saw_and_dedupes_across_versions() {
		let (db, _dir) = temp_db("feedback-versions");
		let import_idea = |result: &str| {
			let done = import_parsed(&db, revised_share("share-1", "Ada", "Plan", result))
				.expect("import idea");
			done["id"].as_str().unwrap().to_string()
		};
		let feedback = |text: &str, sections: Option<&[&str]>| {
			let mut share = feedback_share("share-1", "Plan");
			if let SharePayload::Feedback {
				result,
				target_sections,
				..
			} = &mut share.payload
			{
				*result = text.into();
				*target_sections = sections.map(headings);
			}
			import_parsed(&db, share).expect("import feedback")
		};
		let old = import_idea(SECTIONED);
		let first = feedback("early", None);
		assert_eq!(first["parent_id"], old.as_str());
		let new = import_idea("# T\n\n## Three\nc");
		assert_ne!(new, old);

		// the first file again: known, though it sits on the old version
		let again = feedback("early", None);
		assert_eq!(again["duplicate"], true, "{again}");
		assert_eq!(again["id"], first["id"]);
		assert_eq!(again["parent_id"], old.as_str());

		// written about the old version's sections: attached to it
		let old_sections = super::section_headings(&db.get_idea(&old).unwrap().unwrap());
		let old_sections: Vec<&str> = old_sections.iter().map(String::as_str).collect();
		let late = feedback("late", Some(&old_sections));
		assert_eq!(late["parent_id"], old.as_str());
		// no telling which version: the newest
		assert_eq!(feedback("unknown", None)["parent_id"], new.as_str());
	}

	#[test]
	fn a_file_never_overwrites_the_readers_own_idea_or_another_authors_copy() {
		let (db, _dir) = temp_db("revised-guards");
		// the reader's own idea (Ada importing her own export, edited since)
		local_idea(&db, "own", "Mine", Some("share-own"));
		let own = import_parsed(&db, revised_share("share-own", "Ada", "Mine", "## other"))
			.expect("own idea");
		assert_eq!(own["duplicate"], true);
		assert_eq!(
			db.get_idea("own").unwrap().unwrap().result.as_deref(),
			Some("r")
		);

		// a copy imported from Ada is not replaced by a file from Mallory
		let first =
			import_parsed(&db, revised_share("share-1", "Ada", "Plan", "## v1")).expect("first");
		let err = import_parsed(&db, revised_share("share-1", "Mallory", "Plan", "## evil"))
			.expect_err("another author's file must not replace the copy");
		assert!(
			err.contains("Mallory") && err.contains("Ada"),
			"unexpected: {err}"
		);
		let id = first["id"].as_str().unwrap();
		assert_eq!(
			db.get_idea(id).unwrap().unwrap().result.as_deref(),
			Some("## v1")
		);
	}

	#[test]
	fn a_feedback_re_export_with_new_reactions_is_not_discarded_as_a_duplicate() {
		let (db, _dir) = temp_db("feedback-reexport");
		sectioned_idea(&db, "idea", Some("share-1"));
		let file = |reactions: serde_json::Value| {
			parse_share_payload(&feedback_file(reactions)).expect("parses")
		};
		let first = import_parsed(
			&db,
			file(serde_json::json!([
				{ "section_index": 2, "emoji": "👍" }
			])),
		)
		.expect("first");
		// the same file again: a duplicate that names the stored feedback
		let again = import_parsed(
			&db,
			file(serde_json::json!([
				{ "section_index": 2, "emoji": "👍" }
			])),
		)
		.expect("duplicate");
		assert_eq!(again["duplicate"], true);
		assert_eq!(again["id"], first["id"]);
		assert_eq!(again["parent_id"], "idea");

		// same text, one more reaction: new information, so it imports
		let more = import_parsed(
			&db,
			file(serde_json::json!([
				{ "section_index": 2, "emoji": "👍" },
				{ "section_index": 3, "emoji": "🚀" }
			])),
		)
		.expect("re-export");
		assert_ne!(more["duplicate"], true, "{more}");
		assert!(db
			.get_reactions("idea")
			.unwrap()
			.sections
			.iter()
			.any(|r| r.section_index == 3 && r.emoji == "🚀"));

		// same text, different structured document: also not a duplicate
		let structured = structured_feedback_file(serde_json::json!({
			"feedback_items": [{ "oid_heading_text": "1## One", "feedback_text": "new" }]
		}));
		let changed =
			import_parsed(&db, parse_share_payload(&structured).unwrap()).expect("imports");
		assert_ne!(changed["duplicate"], true, "{changed}");
	}

	fn headings(list: &[&str]) -> Vec<String> {
		list.iter().map(|h| h.to_string()).collect()
	}

	#[test]
	fn reactions_follow_their_section_or_are_dropped() {
		use super::place_reactions;
		let theirs = headings(&["", "# T", "## One", "## Two"]);
		let given = || vec![reaction(2, "👎"), reaction(3, "🚀"), reaction(0, "👍")];

		// unchanged document: everything stays put
		assert_eq!(place_reactions(given(), Some(&theirs), &theirs), given());

		// a section was inserted near the top: reactions move with the
		// heading they were given to, never onto the new section
		let inserted = headings(&["", "# T", "## New", "## One", "## Two"]);
		assert_eq!(
			place_reactions(given(), Some(&theirs), &inserted),
			vec![reaction(3, "👎"), reaction(4, "🚀"), reaction(0, "👍")]
		);

		// the section is gone, or its heading is no longer unique: dropped
		let removed = headings(&["", "# T", "## Two"]);
		assert_eq!(
			place_reactions(given(), Some(&theirs), &removed),
			vec![reaction(2, "🚀"), reaction(0, "👍")]
		);
		let twins = headings(&["", "# T", "## X", "## One", "## One"]);
		assert_eq!(
			place_reactions(vec![reaction(2, "👎")], Some(&theirs), &twins),
			vec![]
		);

		// an index the author's own list does not have is dropped
		assert_eq!(
			place_reactions(vec![reaction(9, "👍")], Some(&theirs), &theirs),
			vec![]
		);

		// older files (no headings): only the range can be checked
		assert_eq!(
			place_reactions(vec![reaction(3, "👍"), reaction(4, "👍")], None, &theirs),
			vec![reaction(3, "👍")]
		);
		// two reactions that end up on the same section are stored once
		let merged = headings(&["", "## One"]);
		let from = headings(&["", "## One", "## One"]);
		assert_eq!(
			place_reactions(
				vec![reaction(1, "👍"), reaction(1, "👍")],
				Some(&from),
				&merged
			),
			vec![reaction(1, "👍")]
		);
	}

	/// Ada shares an idea and then inserts a section near the top; Grace's
	/// feedback was written against the original. Her "disagree" must land
	/// on the section she read, not on the one Ada added since.
	#[test]
	fn feedback_reactions_survive_an_edit_made_after_sharing() {
		let (ada, _a) = temp_db("ada-edit");
		sectioned_idea(&ada, "idea", None);
		let (author, payload) = super::export_share(&ada, "idea").expect("export idea");
		let raw = serde_json::to_string(&build_export_payload(&author, &payload)).unwrap();

		let (grace, _g) = temp_db("grace-edit");
		grace
			.set_setting(crate::keys::setting::USER_NAME, "Grace")
			.unwrap();
		let imported = import_parsed(&grace, parse_share_payload(&raw).unwrap()).unwrap();
		let copy = imported["id"].as_str().unwrap().to_string();
		grace.toggle_section_reaction(&copy, 2, "👎").unwrap(); // on "## One"
		grace.toggle_section_reaction(&copy, 3, "🚀").unwrap(); // on "## Two"
		grace
			.insert_idea(crate::db::NewIdea {
				id: "fb",
				title: "Feedback: Plan",
				idea_type: IdeaType::Feedback,
				result: "hm",
				metadata: &serde_json::json!({}),
				parent_idea_id: Some(&copy),
				..Default::default()
			})
			.unwrap();
		let (author, payload) = super::export_share(&grace, "fb").expect("export feedback");
		let envelope = build_export_payload(&author, &payload);
		assert_eq!(
			envelope["feedback"]["target_sections"],
			serde_json::json!(["", "# T", "## One", "## Two"]),
			"the file says which sections the indexes mean"
		);

		// meanwhile Ada edits: a new section before "One", and "Two" is gone
		ada.set_idea_result("idea", "# T\n\n## Fresh\nnew\n\n## One\na")
			.expect("nothing depends on the layout yet");
		let raw = serde_json::to_string(&envelope).unwrap();
		import_parsed(&ada, parse_share_payload(&raw).unwrap()).expect("import feedback");
		let stored: Vec<(i64, String)> = ada
			.get_reactions("idea")
			.unwrap()
			.sections
			.into_iter()
			.map(|r| (r.section_index, r.emoji))
			.collect();
		assert_eq!(
			stored,
			vec![(3, "👎".to_string())],
			"the disagree followed '## One'; the reaction on the deleted section is gone"
		);
	}

	#[test]
	fn a_byte_order_mark_does_not_break_the_import() {
		let raw = json_string(serde_json::json!({
			"format": "brainstory-share", "version": 1, "kind": "idea", "author": "Ada",
			"idea": { "title": "T", "result": "r" }
		}));
		let parsed = parse_share_payload(&format!("\u{feff}{raw}"))
			.expect("a file re-saved as UTF-8 with BOM is still the same file");
		assert_eq!(parsed.author, "Ada");
	}

	#[test]
	fn every_field_taken_from_the_file_is_bounded() {
		let idea_file = |author: String, share_id: String| {
			json_string(serde_json::json!({
				"format": "brainstory-share", "version": 1, "kind": "idea", "author": author,
				"idea": { "title": "T", "result": "r", "share_id": share_id }
			}))
		};
		// a huge author name is cut to what a card can show
		let parsed =
			parse_share_payload(&idea_file("é".repeat(9_000), "s".into())).expect("parses");
		assert_eq!(parsed.author.chars().count(), super::MAX_AUTHOR_CHARS);
		// an oversized share id is a hostile file
		let cap = super::MAX_SHARE_ID_CHARS;
		parse_share_payload(&idea_file("Ada".into(), "s".repeat(cap))).expect("at the cap");
		let err = parse_share_payload(&idea_file("Ada".into(), "s".repeat(cap + 1)))
			.expect_err("over the cap");
		assert!(err.contains("id is too long"), "unexpected: {err}");

		let feedback = |target_id: String, target_title: String| {
			json_string(serde_json::json!({
				"format": "brainstory-share", "version": 1, "kind": "feedback",
				"feedback": {
					"title": "F", "result": "notes",
					"target_share_id": target_id, "target_title": target_title,
				}
			}))
		};
		assert!(parse_share_payload(&feedback("s".repeat(cap + 1), "T".into())).is_err());
		let err = parse_share_payload(&feedback("s".into(), "t".repeat(201)))
			.expect_err("oversized target title");
		assert!(err.contains("title"), "unexpected: {err}");
		parse_share_payload(&feedback("s".into(), "t".repeat(200))).expect("at the cap");
	}

	#[test]
	fn structured_feedback_keeps_only_the_contract_and_a_bounded_number_of_comments() {
		let cap = super::MAX_FEEDBACK_ITEMS;
		let mut items: Vec<serde_json::Value> = (0..cap + 50)
			.map(|i| serde_json::json!({ "feedback_text": format!("comment {i}") }))
			.collect();
		// an oversized comment is skipped, unknown keys are dropped
		items.insert(
			0,
			serde_json::json!({ "feedback_text": "x".repeat(super::MAX_FEEDBACK_TEXT_BYTES + 1) }),
		);
		items.insert(
			1,
			serde_json::json!({
				"oid_heading_text": "1## A", "matched_spans": ["s"], "feedback_text": "kept",
				"payload": "y".repeat(1000), "nested": { "deep": [1, 2, 3] }
			}),
		);
		let raw = structured_feedback_file(serde_json::json!({
			"feedback_items": items,
			"smuggled": "z".repeat(1000),
		}));
		let doc = parsed_structured(&raw).expect("still a document");
		let keys: Vec<&String> = doc.as_object().unwrap().keys().collect();
		assert_eq!(
			keys,
			vec!["feedback_items"],
			"unknown top-level keys are dropped"
		);
		let kept = doc["feedback_items"].as_array().unwrap();
		assert_eq!(kept.len(), cap, "only the first {cap} usable comments");
		assert_eq!(
			kept[0],
			serde_json::json!({
				"oid_heading_text": "1## A", "matched_spans": ["s"], "feedback_text": "kept"
			}),
			"the contract's keys survive, in the original order"
		);
		assert_eq!(kept[1]["feedback_text"], "comment 0");
	}

	#[test]
	fn an_export_never_writes_a_file_the_import_would_refuse() {
		let (db, _dir) = temp_db("export-bounds");
		db.set_setting(crate::keys::setting::USER_NAME, &"n".repeat(500))
			.unwrap();
		// a title longer than a share file may carry (older rows can
		// hold one): cut on export, and the file imports
		local_idea(&db, "long", &"t".repeat(300), None);
		let (author, payload) = super::export_share(&db, "long").expect("export");
		assert_eq!(author.chars().count(), super::MAX_AUTHOR_CHARS);
		let raw = serde_json::to_string(&build_export_payload(&author, &payload)).unwrap();
		let parsed = parse_share_payload(&raw).expect("our own export must import");
		match parsed.payload {
			SharePayload::Idea { title, .. } => assert_eq!(title.chars().count(), 200),
			_ => panic!("wrong payload kind"),
		}
		// feedback on it names the (cut) target title and stays importable
		db.insert_idea(crate::db::NewIdea {
			id: "fb",
			title: &format!("Feedback: {}", "t".repeat(300)),
			idea_type: IdeaType::Feedback,
			result: "notes",
			metadata: &serde_json::json!({}),
			parent_idea_id: Some("long"),
			..Default::default()
		})
		.unwrap();
		let (author, payload) = super::export_share(&db, "fb").expect("export feedback");
		let raw = serde_json::to_string(&build_export_payload(&author, &payload)).unwrap();
		parse_share_payload(&raw).expect("our own feedback export must import");

		// a document over the share limit is refused with a reason,
		// instead of a file the recipient cannot open
		db.insert_idea(crate::db::NewIdea {
			id: "big",
			title: "Big",
			idea_type: IdeaType::Original,
			result: &"x".repeat(super::MAX_RESULT_BYTES + 1),
			metadata: &serde_json::json!({}),
			..Default::default()
		})
		.unwrap();
		let err = super::export_share(&db, "big").expect_err("too large to share");
		assert!(err.contains("too large to share"), "unexpected: {err}");
	}

	#[test]
	fn import_idea_twice_is_duplicate() {
		let (db, _dir) = temp_db("dup");
		let first = import_parsed(&db, idea_share("share-1", "My Idea")).expect("first import");
		assert_eq!(first["duplicate"], false);
		assert_eq!(first["kind"], "idea");
		let second = import_parsed(&db, idea_share("share-1", "My Idea"))
			.expect("second import is a no-op, not an error");
		assert_eq!(second["duplicate"], true, "second import: {second}");
		assert_eq!(second["id"], first["id"], "points at the existing row");
		assert_eq!(db.list_ideas().expect("list").len(), 1);
	}

	#[test]
	fn import_feedback_attaches_by_share_id_then_unambiguous_title_else_refuses() {
		let (db, _dir) = temp_db("attach");
		// nothing to attach to: clean refusal
		let err = import_parsed(&db, feedback_share("ghost", "No Such"))
			.expect_err("missing target must refuse");
		assert!(err.contains("not in your library"), "unexpected: {err}");

		// share id wins even when the title is wrong
		local_idea(&db, "t1", "Real Title", Some("share-1"));
		let by_id = import_parsed(&db, feedback_share("share-1", "Wrong Title"))
			.expect("attach by share id");
		assert_eq!(by_id["parent_id"], "t1");
		assert_eq!(db.get_idea_children("t1").expect("children").len(), 1);

		// no share id match + exactly one title match: attach by title
		local_idea(&db, "t2", "Unique Title", None);
		let by_title = import_parsed(&db, feedback_share("ghost", "Unique Title"))
			.expect("attach by unambiguous title");
		assert_eq!(by_title["parent_id"], "t2");

		// no share id match + two title matches: refuse rather than guess
		local_idea(&db, "t3", "Twin", None);
		local_idea(&db, "t4", "Twin", None);
		let err = import_parsed(&db, feedback_share("ghost", "Twin"))
			.expect_err("ambiguous title match must refuse");
		assert!(err.contains("not in your library"), "unexpected: {err}");
	}

	#[test]
	fn exported_daily_intent_reimports_as_an_original_idea() {
		let (author_db, _a) = temp_db("author");
		author_db
			.create_daily_intent_idea(
				"intent",
				"My Day",
				"## Plan\nship it",
				&[],
				&serde_json::json!({}),
			)
			.expect("seed daily intent");
		let (author, payload) = super::export_share(&author_db, "intent").expect("export");
		let raw = serde_json::to_string(&build_export_payload(&author, &payload)).unwrap();

		// the strict import whitelist must accept our own export...
		let parsed = parse_share_payload(&raw).expect("own export must import");
		let (reader_db, _b) = temp_db("reader");
		let imported = import_parsed(&reader_db, parsed).expect("import");
		// ...and the copy is an ordinary idea, never the reader's intent
		let id = imported["id"].as_str().expect("id");
		let idea = reader_db.get_idea(id).unwrap().expect("stored");
		assert_eq!(idea.r#type.as_deref(), Some("original"));
		assert_eq!(idea.result.as_deref(), Some("## Plan\nship it"));
		assert_eq!(
			reader_db
				.get_daily_status()
				.expect("daily status")
				.intent_idea_id,
			None
		);
	}

	#[test]
	fn import_rejects_oversized_title_and_bad_type() {
		let long_title = "x".repeat(201);
		let raw = json_string(serde_json::json!({
			"format": "brainstory-share", "version": 1, "kind": "idea",
			"idea": { "title": long_title }
		}));
		let err = parse_share_payload(&raw).expect_err("oversized title");
		assert!(err.contains("title"), "unexpected: {err}");

		let raw = json_string(serde_json::json!({
			"format": "brainstory-share", "version": 1, "kind": "idea",
			"idea": { "title": "T", "type": "daily_intent" }
		}));
		let err = parse_share_payload(&raw).expect_err("non-original idea type");
		assert!(err.contains("original ideas"), "unexpected: {err}");
	}

	#[test]
	fn import_caps_the_result_document_at_one_megabyte() {
		let file = |result: String| {
			json_string(serde_json::json!({
				"format": "brainstory-share", "version": 1, "kind": "idea",
				"idea": { "title": "T", "result": result }
			}))
		};
		let cap = super::MAX_RESULT_BYTES;
		assert_eq!(cap, 1024 * 1024);
		parse_share_payload(&file("x".repeat(cap))).expect("exactly at the cap is fine");
		let err = parse_share_payload(&file("x".repeat(cap + 1))).expect_err("over the cap");
		assert!(err.contains("result is too large"), "unexpected: {err}");
		// feedback documents go through the same bound
		let raw = json_string(serde_json::json!({
			"format": "brainstory-share", "version": 1, "kind": "feedback",
			"feedback": { "title": "F", "result": "x".repeat(cap + 1) }
		}));
		assert!(parse_share_payload(&raw).is_err());
	}

	fn json_string(value: serde_json::Value) -> String {
		serde_json::to_string(&value).unwrap()
	}

	fn roundtrip(payload: SharePayload, author: &str) -> ParsedShare {
		let envelope = build_export_payload(author, &payload);
		let raw = serde_json::to_string_pretty(&envelope).unwrap();
		parse_share_payload(&raw).expect("our own export must parse")
	}

	#[test]
	fn idea_roundtrip_preserves_fields() {
		let parsed = roundtrip(
			SharePayload::Idea {
				share_id: "share-123".into(),
				title: "My Idea".into(),
				result: "## Heading\nBody".into(),
				idea_type: IdeaType::Original,
				created_at: Some("2026-09-15T10:30:00".into()),
			},
			"Ada",
		);
		assert_eq!(parsed.author, "Ada");
		match parsed.payload {
			SharePayload::Idea {
				share_id,
				title,
				result,
				idea_type,
				created_at,
			} => {
				assert_eq!(share_id, "share-123");
				assert_eq!(title, "My Idea");
				assert_eq!(result, "## Heading\nBody");
				assert_eq!(idea_type, IdeaType::Original);
				assert_eq!(created_at.as_deref(), Some("2026-09-15T10:30:00"));
			}
			_ => panic!("wrong payload kind"),
		}
	}

	#[test]
	fn feedback_roundtrip_preserves_fields_including_structured() {
		// a conforming feedback document survives byte-for-byte
		let structured = serde_json::json!({
			"feedback_items": [
				{ "oid_heading_text": "1## H", "matched_spans": ["span"], "feedback_text": "b" }
			]
		});
		let parsed = roundtrip(
			SharePayload::Feedback {
				target_share_id: "target-1".into(),
				target_title: "Target".into(),
				title: "Feedback: Target".into(),
				result: "notes".into(),
				structured_result: Some(structured.clone()),
				created_at: None,
				reactions: vec![
					SharedSectionReaction {
						section_index: 1,
						emoji: "⚠️".into(),
					},
					SharedSectionReaction {
						section_index: 3,
						emoji: "🚀".into(),
					},
				],
				target_sections: Some(vec!["".into(), "## One".into()]),
			},
			"Grace",
		);
		assert_eq!(parsed.author, "Grace");
		match parsed.payload {
			SharePayload::Feedback {
				target_share_id,
				structured_result,
				created_at,
				reactions,
				target_sections,
				..
			} => {
				assert_eq!(
					target_sections,
					Some(vec![String::new(), "## One".to_string()])
				);
				assert_eq!(target_share_id, "target-1");
				assert_eq!(structured_result.as_ref(), Some(&structured));
				assert_eq!(created_at, None);
				let emojis: Vec<(i64, &str)> = reactions
					.iter()
					.map(|r| (r.section_index, r.emoji.as_str()))
					.collect();
				assert_eq!(emojis, vec![(1, "⚠️"), (3, "🚀")]);
			}
			_ => panic!("wrong payload kind"),
		}
	}

	#[test]
	fn rejects_bad_json_and_wrong_format() {
		assert!(parse_share_payload("not json").is_err());
		assert!(
			parse_share_payload(r#"{"format": "other", "version": 1, "kind": "idea"}"#).is_err()
		);
	}

	#[test]
	fn rejects_missing_and_future_versions() {
		assert!(parse_share_payload(r#"{"format": "brainstory-share", "kind": "idea"}"#).is_err());
		let future = r#"{"format": "brainstory-share", "version": 99, "kind": "idea"}"#;
		let err = parse_share_payload(future).expect_err("future version must fail");
		assert!(err.contains("newer"), "unexpected error: {err}");
	}

	#[test]
	fn rejects_unknown_kind() {
		let raw = r#"{"format": "brainstory-share", "version": 1, "kind": "meme"}"#;
		let err = parse_share_payload(raw).expect_err("unknown kind must fail");
		assert!(err.contains("meme"));
	}

	#[test]
	fn missing_optional_fields_fall_back_to_defaults() {
		let raw = r#"{"format": "brainstory-share", "version": 1, "kind": "idea", "idea": {"title": 42}}"#;
		let parsed = parse_share_payload(raw).expect("structurally valid file");
		assert_eq!(parsed.author, "Anonymous");
		match parsed.payload {
			SharePayload::Idea {
				share_id,
				idea_type,
				..
			} => {
				assert_eq!(share_id, "");
				assert_eq!(idea_type, IdeaType::Original);
			}
			_ => panic!("wrong payload kind"),
		}
	}

	#[test]
	fn malformed_created_at_is_dropped_not_fatal() {
		let raw = r#"{"format": "brainstory-share", "version": 1, "kind": "idea",
			"idea": {"created_at": "yesterday"}}"#;
		let parsed = parse_share_payload(raw).expect("parses fine");
		match parsed.payload {
			SharePayload::Idea { created_at, .. } => assert_eq!(created_at, None),
			_ => panic!("wrong payload kind"),
		}
	}

	fn reaction(section_index: i64, emoji: &str) -> SharedSectionReaction {
		SharedSectionReaction {
			section_index,
			emoji: emoji.into(),
		}
	}

	fn feedback_file(reactions: serde_json::Value) -> String {
		json_string(serde_json::json!({
			"format": "brainstory-share", "version": 1, "kind": "feedback", "author": "Grace",
			"feedback": {
				"target_share_id": "share-1", "title": "F", "result": "notes",
				"reactions": reactions,
			}
		}))
	}

	fn parsed_reactions(raw: &str) -> Vec<SharedSectionReaction> {
		match parse_share_payload(raw).expect("parses").payload {
			SharePayload::Feedback { reactions, .. } => reactions,
			_ => panic!("wrong payload kind"),
		}
	}

	/// Ada shares an idea, Grace reacts to its sections and sends feedback
	/// back: Ada sees Grace's reactions on her own idea.
	#[test]
	fn feedback_carries_my_section_reactions_back_to_the_author() {
		let (ada, _a) = temp_db("ada");
		ada.set_setting(crate::keys::setting::USER_NAME, "Ada")
			.unwrap();
		ada.insert_idea(crate::db::NewIdea {
			id: "idea",
			title: "Plan",
			idea_type: IdeaType::Original,
			result: "# T\n\n## One\na\n\n## Two\nb",
			metadata: &serde_json::json!({}),
			..Default::default()
		})
		.unwrap();
		// Ada's own reaction on her idea never travels with an idea export
		ada.toggle_section_reaction("idea", 2, "🚀").unwrap();
		let (author, payload) = super::export_share(&ada, "idea").expect("export idea");
		let envelope = build_export_payload(&author, &payload);
		assert!(envelope["idea"].get("reactions").is_none(), "{envelope}");
		assert!(envelope.get("reactions").is_none(), "{envelope}");

		let (grace, _g) = temp_db("grace");
		grace
			.set_setting(crate::keys::setting::USER_NAME, "Grace")
			.unwrap();
		let raw = serde_json::to_string(&envelope).unwrap();
		let imported = import_parsed(&grace, parse_share_payload(&raw).unwrap()).unwrap();
		let idea_copy = imported["id"].as_str().unwrap().to_string();
		grace.toggle_section_reaction(&idea_copy, 1, "👍").unwrap();
		grace.toggle_section_reaction(&idea_copy, 2, "⚠️").unwrap();
		grace.toggle_section_reaction(&idea_copy, 2, "❓").unwrap();
		grace.toggle_section_reaction(&idea_copy, 2, "❓").unwrap(); // off again
		grace
			.insert_idea(crate::db::NewIdea {
				id: "grace-fb",
				title: "Feedback: Plan",
				idea_type: IdeaType::Feedback,
				result: "looks good",
				metadata: &serde_json::json!({}),
				parent_idea_id: Some(&idea_copy),
				..Default::default()
			})
			.unwrap();
		let (author, payload) = super::export_share(&grace, "grace-fb").expect("export feedback");
		assert_eq!(author, "Grace");
		let envelope = build_export_payload(&author, &payload);
		assert_eq!(
			envelope["feedback"]["reactions"],
			serde_json::json!([
				{ "section_index": 1, "emoji": "👍" },
				{ "section_index": 2, "emoji": "⚠️" },
			]),
			"exactly my current reactions on the parent idea"
		);

		let raw = serde_json::to_string_pretty(&envelope).unwrap();
		let result = import_parsed(&ada, parse_share_payload(&raw).unwrap()).expect("import");
		assert_eq!(result["parent_id"], "idea");
		let feedback_id = result["id"].as_str().unwrap().to_string();
		let theirs = |section_index: i64, emoji: &str| crate::reactions::SectionReaction {
			section_index,
			emoji: emoji.into(),
			mine: false,
			from: Some("Grace".into()),
		};
		let mine = crate::reactions::SectionReaction {
			section_index: 2,
			emoji: "🚀".into(),
			mine: true,
			from: None,
		};
		assert_eq!(
			ada.get_reactions("idea").unwrap().sections,
			vec![theirs(1, "👍"), mine.clone(), theirs(2, "⚠️")]
		);

		// importing the same file again is a duplicate: no second copy
		let again = import_parsed(&ada, parse_share_payload(&raw).unwrap()).unwrap();
		assert_eq!(again["duplicate"], true);
		assert_eq!(ada.get_reactions("idea").unwrap().sections.len(), 3);

		// Ada's feedback export to someone else carries only her own
		// reactions, never the ones Grace's file brought in
		assert_eq!(
			ada.my_section_reactions("idea").unwrap(),
			vec![reaction(2, "🚀")]
		);

		// deleting Grace's feedback takes her reactions with it
		assert!(ada.delete_idea(&feedback_id).unwrap());
		assert_eq!(ada.get_reactions("idea").unwrap().sections, vec![mine]);
	}

	#[test]
	fn feedback_without_reactions_exports_an_empty_list() {
		let (db, _dir) = temp_db("plain");
		local_idea(&db, "idea", "Plan", Some("share-1"));
		db.insert_idea(crate::db::NewIdea {
			id: "fb",
			title: "F",
			idea_type: IdeaType::Feedback,
			result: "notes",
			metadata: &serde_json::json!({}),
			parent_idea_id: Some("idea"),
			..Default::default()
		})
		.unwrap();
		let (author, payload) = super::export_share(&db, "fb").unwrap();
		let envelope = build_export_payload(&author, &payload);
		assert_eq!(envelope["feedback"]["reactions"], serde_json::json!([]));
		assert_eq!(
			envelope["version"], 1,
			"the share format version is unchanged"
		);
	}

	#[test]
	fn older_feedback_files_without_reactions_import_as_before() {
		let raw = json_string(serde_json::json!({
			"format": "brainstory-share", "version": 1, "kind": "feedback", "author": "Grace",
			"feedback": { "target_share_id": "share-1", "title": "F", "result": "notes" }
		}));
		assert!(parsed_reactions(&raw).is_empty());
		let (db, _dir) = temp_db("old");
		local_idea(&db, "idea", "Plan", Some("share-1"));
		let result = import_parsed(&db, parse_share_payload(&raw).unwrap()).expect("imports");
		assert_eq!(result["parent_id"], "idea");
		assert_eq!(db.get_idea_children("idea").unwrap().len(), 1);
		assert!(db.get_reactions("idea").unwrap().sections.is_empty());
		// a null or wrongly-typed field falls back to none, like other
		// optional fields
		for value in [
			serde_json::Value::Null,
			serde_json::json!("👍"),
			serde_json::json!({}),
		] {
			assert!(parsed_reactions(&feedback_file(value)).is_empty());
		}
	}

	#[test]
	fn invalid_reactions_are_skipped_not_fatal() {
		let raw = feedback_file(serde_json::json!([
			{ "section_index": 1, "emoji": "👍" },
			{ "section_index": 1, "emoji": "❤️" },
			{ "section_index": 1, "emoji": "\u{26A0}" },
			{ "section_index": -1, "emoji": "👍" },
			{ "section_index": 1.5, "emoji": "👍" },
			{ "section_index": "2", "emoji": "👍" },
			{ "emoji": "👍" },
			{ "section_index": 2 },
			"👍",
			{ "section_index": 2, "emoji": "📚" },
			{ "section_index": 1, "emoji": "👍" },
		]));
		assert_eq!(
			parsed_reactions(&raw),
			vec![reaction(1, "👍"), reaction(2, "📚")],
			"valid entries kept once, everything else dropped"
		);
		let (db, _dir) = temp_db("invalid");
		sectioned_idea(&db, "idea", Some("share-1"));
		import_parsed(&db, parse_share_payload(&raw).unwrap()).expect("still imports");
		let stored: Vec<(i64, String)> = db
			.get_reactions("idea")
			.unwrap()
			.sections
			.into_iter()
			.map(|r| (r.section_index, r.emoji))
			.collect();
		assert_eq!(stored, vec![(1, "👍".to_string()), (2, "📚".to_string())]);
	}

	#[test]
	fn too_many_reactions_reject_the_file() {
		let cap = super::MAX_IMPORTED_REACTIONS;
		let entries = |n: usize| {
			serde_json::Value::Array(
				(0..n)
					.map(|i| serde_json::json!({ "section_index": i, "emoji": "👍" }))
					.collect(),
			)
		};
		assert_eq!(parsed_reactions(&feedback_file(entries(cap))).len(), cap);
		let err = parse_share_payload(&feedback_file(entries(cap + 1))).expect_err("over the cap");
		assert!(err.contains("too many reactions"), "unexpected: {err}");
	}

	fn structured_feedback_file(structured: serde_json::Value) -> String {
		json_string(serde_json::json!({
			"format": "brainstory-share", "version": 1, "kind": "feedback", "author": "Grace",
			"feedback": {
				"target_share_id": "share-1", "title": "F", "result": "notes",
				"structured_result": structured,
			}
		}))
	}

	fn parsed_structured(raw: &str) -> Option<serde_json::Value> {
		match parse_share_payload(raw).expect("parses").payload {
			SharePayload::Feedback {
				structured_result, ..
			} => structured_result,
			_ => panic!("wrong payload kind"),
		}
	}

	/// A malformed structured document must not take the readable
	/// feedback down with it. An unusable container (non-array
	/// feedback_items, a document without the key, a non-object
	/// document) degrades the document to none - exactly what
	/// extract_feedback_json does with unparseable model output - and
	/// the feedback idea itself still imports with its result intact.
	#[test]
	fn malformed_structured_feedback_container_degrades_to_no_document() {
		for broken in [
			serde_json::json!({ "feedback_items": {} }),
			serde_json::json!({ "feedback_items": "nope" }),
			serde_json::json!({ "sections": [{ "heading": "# H" }] }),
			serde_json::json!([1, 2]),
			serde_json::Value::Null,
		] {
			let raw = structured_feedback_file(broken.clone());
			assert_eq!(
				parsed_structured(&raw),
				None,
				"container {broken} must degrade to no document"
			);
		}
		// the feedback itself still lands in the library, readable
		let (db, _dir) = temp_db("broken-container");
		local_idea(&db, "idea", "Plan", Some("share-1"));
		let raw = structured_feedback_file(serde_json::json!({ "feedback_items": {} }));
		let imported = import_parsed(&db, parse_share_payload(&raw).unwrap()).expect("imports");
		assert_eq!(imported["parent_id"], "idea");
		let children = db.get_idea_children("idea").unwrap();
		assert_eq!(children.len(), 1, "the malformed child is not hidden");
		assert_eq!(children[0].result.as_deref(), Some("notes"));
		assert_eq!(children[0].structured_result, None);
	}

	/// Unusable MEMBERS are skipped, never the whole list, and survivors
	/// are stored in their original order (comment reactions are keyed
	/// by index into the stored array, so a skipped member must not
	/// renumber them). A member needs an object shape, non-empty string
	/// feedback_text, and a string (or absent/null) oid_heading_text - a
	/// non-string heading can never be placed on a section.
	#[test]
	fn unusable_structured_feedback_members_are_skipped_not_the_list() {
		let structured = serde_json::json!({
			"feedback_items": [
				{ "oid_heading_text": "1## A", "matched_spans": [], "feedback_text": "keep" },
				null,
				42,
				"note",
				[],
				{ "oid_heading_text": "2## B", "feedback_text": "" },
				{ "oid_heading_text": "2## B", "feedback_text": "  " },
				{ "oid_heading_text": 3, "feedback_text": "numbered heading" },
				{ "oid_heading_text": { "a": 1 }, "feedback_text": "object heading" },
				{ "feedback_text": "keep without heading" },
				{ "oid_heading_text": null, "feedback_text": "keep with null heading" },
				{ "oid_heading_text": "3## C", "matched_spans": "not an array", "feedback_text": "keep" },
			]
		});
		let expected = serde_json::json!({
			"feedback_items": [
				{ "oid_heading_text": "1## A", "matched_spans": [], "feedback_text": "keep" },
				{ "feedback_text": "keep without heading" },
				{ "oid_heading_text": null, "feedback_text": "keep with null heading" },
				{ "oid_heading_text": "3## C", "matched_spans": "not an array", "feedback_text": "keep" },
			]
		});
		let raw = structured_feedback_file(structured);
		assert_eq!(parsed_structured(&raw), Some(expected));

		// and the filtered document is what lands in the database
		let (db, _dir) = temp_db("filtered-members");
		local_idea(&db, "idea", "Plan", Some("share-1"));
		import_parsed(&db, parse_share_payload(&raw).unwrap()).expect("imports");
		let children = db.get_idea_children("idea").unwrap();
		assert_eq!(children.len(), 1);
		assert_eq!(
			children[0].structured_result.as_ref().unwrap()["feedback_items"]
				.as_array()
				.unwrap()
				.len(),
			4,
			"valid members survive beside invalid ones"
		);
	}
}

#[cfg(test)]
mod markdown_tests {
	use super::{build_markdown_document, markdown_slug};
	use crate::types::ChatMessage;

	fn msg(role: &str, content: &str) -> ChatMessage {
		ChatMessage {
			role: role.into(),
			content: content.into(),
		}
	}

	#[test]
	fn builds_title_result_and_paired_transcript() {
		let transcript = vec![
			msg("assistant", "What is the goal?"),
			msg("user", "ship it"),
			msg("assistant", "Why?"),
			// the meta message is skipped, both questions pair correctly
			msg("user", "Ask me a different question!"),
			msg("user", "because it matters"),
		];
		let doc = build_markdown_document("My Idea", "## Body", Some(&transcript));
		assert!(doc.starts_with("# My Idea\n\n## Body\n\n## Transcript"));
		assert!(doc.contains("**What is the goal?**\n\nship it\n\n"));
		assert!(doc.contains("**Why?**\n\nbecause it matters"));
		assert!(!doc.contains("Ask me a different question!"));
	}

	#[test]
	fn an_unanswered_question_is_marked() {
		let transcript = vec![msg("assistant", "Anything else?")];
		let doc = build_markdown_document("T", "body", Some(&transcript));
		assert!(doc.contains("**Anything else?**\n\n_\\[no answer\\]_"));
	}

	#[test]
	fn no_transcript_leaves_the_document_alone() {
		let doc = build_markdown_document("T", "## Body", None);
		assert_eq!(doc, "# T\n\n## Body");
	}

	#[test]
	fn a_document_with_its_own_title_heading_is_not_given_a_second_one() {
		// generated documents open with the heading the title came from
		let doc = build_markdown_document("Garden Plan", "# Garden Plan\n\nbody", None);
		assert_eq!(doc, "# Garden Plan\n\nbody");
		let doc = build_markdown_document("Renamed", "\n# Garden Plan\n\nbody", None);
		assert_eq!(doc, "# Garden Plan\n\nbody");
		// a level-2 opening is not a title
		let doc = build_markdown_document("T", "## Section\n\nbody", None);
		assert!(doc.starts_with("# T\n\n## Section"));
	}

	#[test]
	fn a_two_paragraph_question_is_bold_in_both_paragraphs() {
		let transcript = vec![
			msg("assistant", "So the goal is shipping.\n\nWhat stops you?\n"),
			msg("user", "time"),
		];
		let doc = build_markdown_document("T", "body", Some(&transcript));
		assert!(
			doc.contains("**So the goal is shipping.**\n\n**What stops you?**\n\ntime"),
			"emphasis cannot span a blank line: {doc}"
		);
	}

	#[test]
	fn slugs_are_filesystem_safe() {
		assert_eq!(markdown_slug("Zebra Plan: 2026!"), "zebra-plan-2026");
		assert_eq!(markdown_slug("   "), "idea");
		assert_eq!(markdown_slug("a/b\\c:d*e?\"f<g>h|i"), "a-b-c-d-e-f-g-h-i");
	}

	#[test]
	fn slugs_keep_letters_of_every_script() {
		assert_eq!(markdown_slug("Über café"), "über-café");
		assert_eq!(markdown_slug("庭の計画"), "庭の計画");
		assert_eq!(markdown_slug("План сада!"), "план-сада");
		assert_ne!(markdown_slug("庭の計画"), markdown_slug("旅行の計画"));
		// the 48-character cut never leaves a trailing separator
		let cut = markdown_slug(&format!("{} tail", "a".repeat(47)));
		assert_eq!(cut, "a".repeat(47));
	}
}
