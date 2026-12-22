//! Idea storage: creation, drafts, updates, notes, deletion, library
//! listing and the feedback tree.

use rusqlite::{params, Connection, OptionalExtension};

use super::sections::doc_lines;
use super::{local_date_for, now_iso, Db, NewIdea};
use crate::reactions::validate_reaction;
use crate::types::{ChatMessage, IdeaItem, IdeaNote, IdeaType};
use jiff::tz::TimeZone as Tz;

/// The refusal of a finishing save whose conversation is out of date
/// (see [`Db::update_idea_checked`]). The chat recognises it by its first
/// words (src/components/chat/useIdeaPersistence.ts): it must not store
/// its old conversation another way.
pub(crate) const TRANSCRIPT_CHANGED: &str = "This conversation changed while its summary was being written, so the summary was not saved. Reopen the session to continue it.";

impl Db {
	/// Split a markdown result into {heading, body} sections for the idea
	/// page's document view (index 0 is the document title, so the feedback
	/// JSON's 1-based heading ordinals line up with array indices).
	pub(super) fn result_to_json(result: &str) -> serde_json::Value {
		serde_json::to_value(
			Self::split_sections(result)
				.into_iter()
				.map(|(heading, body)| serde_json::json!({ "heading": heading, "body": body }))
				.collect::<Vec<_>>(),
		)
		.unwrap_or_else(|_| serde_json::json!([]))
	}

	/// How many sections `result_to_json` splits a document into: the
	/// exclusive upper bound of a section index (the title slot at index
	/// 0 included, so it is one more than the number of headings).
	pub(super) fn section_count(result: &str) -> usize {
		Self::split_sections(result).len()
	}

	/// The (heading, body) sections behind `result_to_json`. Headings
	/// follow `sections::doc_lines`: a `# `/`## ` line inside a code
	/// fence is part of its section's body, not a new section.
	fn split_sections(result: &str) -> Vec<(String, String)> {
		let mut items: Vec<(String, String)> = Vec::new();
		let mut current_heading = String::new();
		let mut current_body = String::new();

		for line in doc_lines(result) {
			if let Some(heading) = line.heading {
				if !current_heading.is_empty() || !current_body.trim().is_empty() {
					items.push((current_heading.clone(), current_body.trim().to_string()));
				}
				current_heading = heading.to_string();
				current_body.clear();
			} else {
				current_body.push_str(line.text);
				current_body.push('\n');
			}
		}
		if !current_heading.is_empty() || !current_body.trim().is_empty() {
			items.push((current_heading, current_body.trim().to_string()));
		}
		// A result that starts directly with a heading would otherwise shift
		// every section by one; keep index 0 as the (empty) title slot.
		if let Some((heading, _)) = items.first() {
			if heading.starts_with('#') {
				items.insert(0, (String::new(), String::new()));
			}
		}
		items
	}

	fn row_to_idea(row: &rusqlite::Row) -> rusqlite::Result<(Option<String>, IdeaItem)> {
		let transcript: String = row.get("transcript")?;
		let structured: Option<String> = row.get("structured_result")?;
		let metadata: String = row.get("idea_metadata")?;
		let result: String = row.get("result")?;
		let result_json = if result.is_empty() {
			None
		} else {
			Some(Self::result_to_json(&result))
		};
		Ok((
			row.get("parent_idea_id")?,
			IdeaItem {
				id: row.get("id")?,
				title: row.get("title")?,
				result: Some(result),
				r#type: Some(row.get::<_, String>("idea_type")?),
				created_at: row.get("created_at")?,
				creator_email: row.get("creator_email")?,
				creator_name: row.get("creator_name")?,
				is_unread: Some(row.get::<_, i64>("is_unread")? != 0),
				transcript: serde_json::from_str::<Vec<ChatMessage>>(&transcript).ok(),
				shared_with_users: None,
				structured_result: structured.and_then(|s| serde_json::from_str(&s).ok()),
				result_json,
				notes: Self::notes_from_metadata(&metadata),
				parent_idea: None,
				feedback: None,
			},
		))
	}

	/// Library-list rows: the transcript only for drafts (the grid previews
	/// a draft's last user message), and no structured or sectioned
	/// result - nothing in the list reads them, and decoding every
	/// transcript and result document made each dashboard load scale with
	/// the whole library's text.
	fn row_to_summary(row: &rusqlite::Row) -> rusqlite::Result<(Option<String>, IdeaItem)> {
		let transcript: Option<String> = row.get("transcript")?;
		Ok((
			row.get("parent_idea_id")?,
			IdeaItem {
				id: row.get("id")?,
				title: row.get("title")?,
				result: Some(row.get("result")?),
				r#type: Some(row.get::<_, String>("idea_type")?),
				created_at: row.get("created_at")?,
				creator_email: row.get("creator_email")?,
				creator_name: row.get("creator_name")?,
				is_unread: Some(row.get::<_, i64>("is_unread")? != 0),
				transcript: transcript
					.and_then(|t| serde_json::from_str::<Vec<ChatMessage>>(&t).ok()),
				shared_with_users: None,
				structured_result: None,
				result_json: None,
				// the list never needs notes: only the idea page reads them
				notes: None,
				parent_idea: None,
				feedback: None,
			},
		))
	}

	/// Library-list rows: a bounded result preview (the grid shows a
	/// snippet, never the whole writeup - a large library otherwise
	/// ships every result through JSON on each dashboard load), the
	/// transcript only for drafts (the grid previews a draft's last user
	/// message), and no structured or sectioned result - nothing in the
	/// list reads them.
	const IDEA_SUMMARY_COLS: &'static str = "id, title, idea_type, substr(result, 1, 300) AS result, CASE WHEN result = '' THEN transcript END AS transcript, parent_idea_id, is_unread, creator_name, creator_email, created_at";

	const IDEA_COLS: &'static str =
		"id, title, idea_type, result, structured_result, transcript, idea_metadata, parent_idea_id, log_id, is_unread, creator_name, creator_email, share_id, created_at";

	fn insert_idea_tx(
		conn: &Connection,
		idea: NewIdea<'_>,
		zone: Option<Tz>,
	) -> Result<(), String> {
		let transcript_json =
			serde_json::to_string(idea.transcript).unwrap_or_else(|_| "[]".into());
		let structured_json = idea.structured_result.map(|v| v.to_string());
		let now = now_iso();
		let created_at = idea.created_at.unwrap_or(&now);
		// Imported rows keep their original timestamp but never count as
		// the importer's own activity: an empty local_date excludes them
		// from the streak and has_activity_today queries.
		let local_date = if idea.imported {
			String::new()
		} else {
			local_date_for(created_at, zone)
		};
		conn.execute(
			"INSERT INTO ideas (id, title, idea_type, result, structured_result, transcript, idea_metadata, parent_idea_id, log_id, is_unread, creator_name, creator_email, share_id, created_at, local_date)
			 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
			params![
				idea.id,
				idea.title,
				idea.idea_type.as_str(),
				idea.result,
				structured_json,
				transcript_json,
				idea.metadata.to_string(),
				idea.parent_idea_id,
				idea.log_id,
				idea.unread as i64,
				idea.creator_name,
				idea.creator_email,
				idea.share_id,
				created_at,
				local_date,
			],
		)
		.map_err(|e| format!("failed to save idea: {e}"))?;
		if !idea.parent_section_reactions.is_empty() {
			let parent_id = idea
				.parent_idea_id
				.ok_or("section reactions need a parent idea to attach to")?;
			for reaction in idea.parent_section_reactions {
				validate_reaction(&reaction.emoji)?;
				if reaction.section_index < 0 {
					return Err(format!("invalid section index {}", reaction.section_index));
				}
				// OR IGNORE: a repeated entry is the same reaction
				conn.execute(
					"INSERT OR IGNORE INTO section_reactions (idea_id, section_index, emoji, source_idea_id, created_at)
					 VALUES (?1, ?2, ?3, ?4, ?5)",
					params![
						parent_id,
						reaction.section_index,
						reaction.emoji,
						idea.id,
						now
					],
				)
				.map_err(|e| format!("failed to save reactions: {e}"))?;
			}
		}
		Ok(())
	}

	/// Insert an idea. A `parent_idea_id` is verified inside the same
	/// transaction, so a concurrent delete can't slip an orphan through.
	/// `NewIdea::imported()` builds the share-file variant, whose row
	/// never counts toward the importer's own activity (its local_date
	/// stays empty, excluding it from streak/has_activity queries)
	/// because the activity happened on the author's machine.
	pub fn insert_idea(&self, idea: NewIdea<'_>) -> Result<(), String> {
		self.with_tx(|conn| {
			if idea.idea_type == IdeaType::Continuation && idea.parent_idea_id.is_none() {
				return Err("continuation requires a parent idea".into());
			}
			if let Some(parent_id) = idea.parent_idea_id {
				let exists: i64 = conn
					.query_row(
						"SELECT EXISTS(SELECT 1 FROM ideas WHERE id = ?1)",
						params![parent_id],
						|row| row.get(0),
					)
					.map_err(|e| format!("failed to verify parent idea: {e}"))?;
				if exists == 0 {
					return Err(format!("parent idea {parent_id} not found"));
				}
			}
			Self::insert_idea_tx(conn, idea, self.active_zone())
		})
	}

	/// Insert an idea that is today's daily intent (single transaction:
	/// idea + daily row stay consistent).
	pub fn create_daily_intent_idea(
		&self,
		id: &str,
		title: &str,
		result: &str,
		transcript: &[ChatMessage],
		metadata: &serde_json::Value,
	) -> Result<(), String> {
		self.create_daily_intent_idea_for_log(id, title, result, transcript, metadata, None)
	}

	/// `create_daily_intent_idea` that also records the daily log the
	/// intent was started from (`ideas.log_id`). The log normally exists
	/// first, so this is where the link is written; `link_idea_log` only
	/// covers a log submitted after the idea.
	pub fn create_daily_intent_idea_for_log(
		&self,
		id: &str,
		title: &str,
		result: &str,
		transcript: &[ChatMessage],
		metadata: &serde_json::Value,
		log_id: Option<&str>,
	) -> Result<(), String> {
		let today = self.today_local().to_string();
		let mark_completed = !result.is_empty();
		let zone = self.active_zone();
		self.with_tx(|conn| {
			Self::insert_idea_tx(
				conn,
				NewIdea {
					id,
					title,
					idea_type: IdeaType::DailyIntent,
					result,
					transcript,
					metadata,
					log_id,
					..Default::default()
				},
				zone,
			)?;
			conn.execute(
				// A new intent for the day replaces the old one as a fresh
				// draft: is_completed must reset, or a later empty draft
				// still shows the day as finished.
				"INSERT INTO daily (date, intent_idea_id, is_completed, created_at) VALUES (?1, ?2, 0, ?3)
				 ON CONFLICT(date) DO UPDATE SET intent_idea_id = ?2, is_completed = 0",
				params![today, id, now_iso()],
			)
			.map_err(|e| format!("failed to save daily intent: {e}"))?;
			if mark_completed {
				conn.execute(
					"UPDATE daily SET is_completed = 1 WHERE date = ?1 AND intent_idea_id = ?2",
					params![today, id],
				)
				.map_err(|e| format!("failed to complete daily intent: {e}"))?;
			}
			Ok(())
		})
	}

	/// Update an idea's fields in one transaction. Saving a nonempty
	/// result is the finish gesture: when this idea is today's daily
	/// intent, the day is completed inside the same transaction, so the
	/// idea and the day's completion state commit or roll back together.
	pub fn update_idea(
		&self,
		id: &str,
		title: Option<&str>,
		result: Option<&str>,
		transcript: Option<&[ChatMessage]>,
		structured_result: Option<&serde_json::Value>,
	) -> Result<(), String> {
		self.update_idea_checked(id, title, result, transcript, structured_result, None)
	}

	/// [`Self::update_idea`], but only while the stored transcript is
	/// still `expected_transcript` (None = do not check): a summary that
	/// took minutes to write must not put the conversation it was made
	/// from over one that went on meanwhile. A stored transcript that
	/// already is the one being written passes too - that is a retry of a
	/// save that did land.
	pub fn update_idea_checked(
		&self,
		id: &str,
		title: Option<&str>,
		result: Option<&str>,
		transcript: Option<&[ChatMessage]>,
		structured_result: Option<&serde_json::Value>,
		expected_transcript: Option<&[ChatMessage]>,
	) -> Result<(), String> {
		self.with_tx(|conn| {
			// Existence enforced inside the transaction: the check and the
			// update can no longer be split by a concurrent delete.
			let exists: i64 = conn
				.query_row(
					"SELECT EXISTS(SELECT 1 FROM ideas WHERE id = ?1)",
					params![id],
					|row| row.get(0),
				)
				.map_err(|e| format!("failed to read idea {id}: {e}"))?;
			if exists == 0 {
				return Err(format!("idea {id} not found"));
			}
			if let Some(expected) = expected_transcript {
				let stored: String = conn
					.query_row(
						"SELECT transcript FROM ideas WHERE id = ?1",
						params![id],
						|row| row.get(0),
					)
					.map_err(|e| format!("failed to read the transcript of idea {id}: {e}"))?;
				let stored: Vec<ChatMessage> = serde_json::from_str(&stored).unwrap_or_default();
				if stored != expected && Some(stored.as_slice()) != transcript {
					return Err(TRANSCRIPT_CHANGED.into());
				}
			}
			if let Some(t) = title {
				conn.execute("UPDATE ideas SET title = ?1 WHERE id = ?2", params![t, id])
					.map_err(|e| format!("failed to save title: {e}"))?;
			}
			if let Some(r) = result {
				conn.execute("UPDATE ideas SET result = ?1 WHERE id = ?2", params![r, id])
					.map_err(|e| format!("failed to save result: {e}"))?;
			}
			if let Some(t) = transcript {
				let json = serde_json::to_string(t).unwrap_or_else(|_| "[]".into());
				conn.execute(
					"UPDATE ideas SET transcript = ?1 WHERE id = ?2",
					params![json, id],
				)
				.map_err(|e| format!("failed to save transcript: {e}"))?;
			}
			if let Some(s) = structured_result {
				conn.execute(
					"UPDATE ideas SET structured_result = ?1 WHERE id = ?2",
					params![s.to_string(), id],
				)
				.map_err(|e| format!("failed to save feedback document: {e}"))?;
			}
			// Same predicate the command always applied: only a nonempty
			// result marks the day complete. An idea with no (or another
			// day's) daily association matches zero rows and is a no-op.
			if let Some(r) = result {
				if !r.is_empty() {
					let today = self.today_local();
					Self::complete_daily_tx(conn, id, today)?;
				}
			}
			Ok(())
		})
	}

	/// Replace an idea's result outright (a manual edit). The structured
	/// feedback document no longer matches edited prose, so it is
	/// cleared. Title and transcript stay.
	pub fn set_idea_result(&self, id: &str, result: &str) -> Result<(), String> {
		self.set_idea_result_checked(id, result, None)
	}

	pub fn set_idea_result_checked(
		&self,
		id: &str,
		result: &str,
		expected: Option<&str>,
	) -> Result<(), String> {
		self.with_tx(|conn| {
			let (current, metadata): (String, String) = conn
				.query_row(
					"SELECT result, idea_metadata FROM ideas WHERE id = ?1",
					params![id],
					|row| Ok((row.get(0)?, row.get(1)?)),
				)
				.optional()
				.map_err(|e| format!("failed to read idea {id}: {e}"))?
				.ok_or_else(|| format!("idea {id} not found"))?;
			if expected.is_some_and(|previous| previous != current) {
				return Err("This document changed. Reopen the idea before editing.".into());
			}
			if Self::has_layout_dependents(conn, id, &metadata)? {
				return Err(
					"Editing is unavailable while this idea has feedback, reactions, or notes."
						.into(),
				);
			}
			conn.execute(
				"UPDATE ideas SET result = ?1, structured_result = NULL WHERE id = ?2",
				params![result, id],
			)
			.map_err(|e| format!("failed to save the summary: {e}"))?;
			Ok(())
		})
	}

	/// Whether other data is tied to the idea's current section layout:
	/// feedback given on it, section reactions, or notes (whose rendered
	/// section lives in the document). Replacing the document under them
	/// would leave their indexes pointing at other sections.
	fn has_layout_dependents(conn: &Connection, id: &str, metadata: &str) -> Result<bool, String> {
		let has_dependencies: bool = conn
			.query_row(
				"SELECT EXISTS(SELECT 1 FROM ideas WHERE parent_idea_id = ?1 AND idea_type != 'continuation') OR EXISTS(SELECT 1 FROM section_reactions WHERE idea_id = ?1)",
				params![id],
				|row| row.get(0),
			)
			.map_err(|e| format!("failed to check idea dependencies: {e}"))?;
		Ok(has_dependencies || Self::notes_from_metadata(metadata).is_some())
	}

	/// Store a regenerated document, all in one transaction: only when
	/// the stored one is still the text the regeneration started from
	/// (`expected`; None = it had none) and nothing is tied to its
	/// section layout (the rule a manual edit follows, which a plain
	/// `update_idea` does not check). The replaced text is kept as
	/// `idea_metadata.previous_result`, and the structured companion is
	/// always overwritten - cleared when the new document has none,
	/// because the stored one described the replaced text. A nonempty
	/// document is the finish gesture, exactly as in `update_idea`.
	pub fn store_regenerated_result(
		&self,
		id: &str,
		expected: Option<&str>,
		new_result: &str,
		structured_result: Option<&serde_json::Value>,
	) -> Result<(), String> {
		self.with_tx(|conn| {
			let (current, metadata): (String, String) = conn
				.query_row(
					"SELECT result, idea_metadata FROM ideas WHERE id = ?1",
					params![id],
					|row| Ok((row.get(0)?, row.get(1)?)),
				)
				.optional()
				.map_err(|e| format!("failed to read idea {id}: {e}"))?
				.ok_or_else(|| format!("idea {id} not found"))?;
			if Some(current.as_str()).filter(|r| !r.is_empty()) != expected {
				return Err(
					"This document changed while it was being regenerated. Nothing was replaced."
						.into(),
				);
			}
			if Self::has_layout_dependents(conn, id, &metadata)? {
				return Err(
					"Regenerating is unavailable while this idea has feedback, reactions, or notes."
						.into(),
				);
			}
			let metadata = if current.is_empty() {
				metadata
			} else {
				let mut value = serde_json::from_str::<serde_json::Value>(&metadata)
					.ok()
					.filter(serde_json::Value::is_object)
					.unwrap_or_else(|| serde_json::json!({}));
				value["previous_result"] = serde_json::json!(current);
				value.to_string()
			};
			conn.execute(
				"UPDATE ideas SET result = ?1, structured_result = ?2, idea_metadata = ?3 WHERE id = ?4",
				params![
					new_result,
					structured_result.map(|value| value.to_string()),
					metadata,
					id
				],
			)
			.map_err(|e| format!("failed to save result: {e}"))?;
			if !new_result.is_empty() {
				Self::complete_daily_tx(conn, id, self.today_local())?;
			}
			Ok(())
		})
	}

	/// Keep the current result as `idea_metadata.previous_result` (one
	/// level of undo for a regeneration).
	pub fn stash_previous_result(&self, id: &str) -> Result<(), String> {
		self.with_tx(|conn| {
			let (result, metadata): (Option<String>, String) = conn
				.query_row(
					"SELECT result, idea_metadata FROM ideas WHERE id = ?1",
					params![id],
					|row| Ok((row.get(0)?, row.get(1)?)),
				)
				.map_err(|e| format!("failed to read idea {id}: {e}"))?;
			let Some(result) = result.filter(|r| !r.is_empty()) else {
				return Ok(());
			};
			let mut value = serde_json::from_str::<serde_json::Value>(&metadata)
				.ok()
				.filter(serde_json::Value::is_object)
				.unwrap_or_else(|| serde_json::json!({}));
			value["previous_result"] = serde_json::json!(result);
			conn.execute(
				"UPDATE ideas SET idea_metadata = ?1 WHERE id = ?2",
				params![value.to_string(), id],
			)
			.map_err(|e| format!("failed to record the previous summary: {e}"))?;
			Ok(())
		})
	}

	/// The `parent_idea_id` column, when set.
	pub fn idea_parent_id(&self, id: &str) -> Result<Option<String>, String> {
		let conn = self.lock();
		conn.query_row(
			"SELECT parent_idea_id FROM ideas WHERE id = ?1",
			params![id],
			|row| row.get(0),
		)
		.map_err(|e| format!("failed to read idea {id}: {e}"))
	}

	/// Link (or relink) an idea to a daily log: used when today's log was
	/// submitted after the idea already existed (the session created it
	/// before the log existed, or the log modal was dismissed first).
	pub fn link_idea_log(&self, id: &str, log_id: &str) -> Result<(), String> {
		self.with_tx(|conn| {
			let exists: i64 = conn
				.query_row(
					"SELECT EXISTS(SELECT 1 FROM ideas WHERE id = ?1)",
					params![id],
					|row| row.get(0),
				)
				.map_err(|e| format!("failed to read idea {id}: {e}"))?;
			if exists == 0 {
				return Err(format!("idea {id} not found"));
			}
			conn.execute(
				"UPDATE ideas SET log_id = ?1 WHERE id = ?2",
				params![log_id, id],
			)
			.map_err(|e| format!("failed to link idea to log: {e}"))?;
			Ok(())
		})
	}

	pub fn mark_idea_read(&self, id: &str) -> Result<(), String> {
		self.lock()
			.execute("UPDATE ideas SET is_unread = 0 WHERE id = ?1", params![id])
			.map_err(|e| format!("failed to mark idea read: {e}"))?;
		Ok(())
	}

	/// The structured notes stored in `idea_metadata.notes`; None when
	/// there are none (or the metadata is unusable - the write paths
	/// never produce that, so it means a hand-edited row).
	fn notes_from_metadata(metadata: &str) -> Option<Vec<IdeaNote>> {
		let value: serde_json::Value = serde_json::from_str(metadata).ok()?;
		let notes: Vec<IdeaNote> = serde_json::from_value(value.get("notes")?.clone()).ok()?;
		if notes.is_empty() {
			None
		} else {
			Some(notes)
		}
	}

	/// Byte offset where the trailing "## Notes" section starts: set only
	/// when the document's FINAL section is headed "## Notes". Notes are
	/// only ever (re)built at the end of the document, so a "## Notes"
	/// heading with another section after it is the writeup's own text,
	/// never the notes section.
	fn notes_section_start(result: &str) -> Option<usize> {
		let mut cut = None;
		for line in doc_lines(result) {
			if let Some(heading) = line.heading {
				cut = (heading.trim() == Self::NOTES_HEADING).then_some(line.offset);
			}
		}
		cut
	}

	/// The "## Notes" section exactly as `render_notes_section` writes it
	/// for `notes` (None when there are none).
	fn notes_block(notes: &[IdeaNote]) -> Option<String> {
		if notes.is_empty() {
			return None;
		}
		let body = notes
			.iter()
			.map(|note| note.text.as_str())
			.collect::<Vec<_>>()
			.join("\n\n");
		Some(format!("{}\n\n{body}", Self::NOTES_HEADING))
	}

	/// The writeup without its notes section. The section rendered from
	/// `previous` (the notes stored before this change) is found by its
	/// exact text, so a note that itself contains a "## Notes" line or
	/// another heading cannot move the cut into the middle of the notes.
	/// The heading search is the fallback for documents whose section
	/// was not written from `previous` (the append-only writer's).
	fn without_notes_section<'a>(result: &'a str, previous: &[IdeaNote]) -> &'a str {
		let trimmed = result.trim_end();
		let rendered = Self::notes_block(previous).and_then(|block| {
			trimmed
				.strip_suffix(block.trim_end())
				.filter(|base| base.is_empty() || base.ends_with('\n'))
		});
		match rendered {
			Some(base) => base.trim_end(),
			None => match Self::notes_section_start(result) {
				Some(cut) => result[..cut].trim_end(),
				None => trimmed,
			},
		}
	}

	/// `result` with its "## Notes" section rebuilt from `notes` (the
	/// section is removed when there are none); `previous` is the list
	/// the current section was rendered from. One blank-line-separated
	/// paragraph per note, in stored order - the same shape the previous
	/// append-only writer produced, so existing documents keep reading
	/// identically.
	fn render_notes_section(result: &str, previous: &[IdeaNote], notes: &[IdeaNote]) -> String {
		let base = Self::without_notes_section(result, previous);
		match Self::notes_block(notes) {
			None => base.to_string(),
			Some(block) if base.is_empty() => block,
			Some(block) => format!("{base}\n\n{block}"),
		}
	}

	/// `metadata` with its `notes` key set (removed when empty); every
	/// other key is preserved. Unparseable metadata is replaced by a
	/// fresh object carrying the notes: a hand-edited row must not block
	/// noting.
	fn metadata_with_notes(metadata: &str, notes: &[IdeaNote]) -> String {
		let mut value = serde_json::from_str::<serde_json::Value>(metadata)
			.ok()
			.filter(serde_json::Value::is_object)
			.unwrap_or_else(|| serde_json::json!({}));
		if notes.is_empty() {
			if let Some(object) = value.as_object_mut() {
				object.remove("notes");
			}
		} else {
			value["notes"] = serde_json::to_value(notes).unwrap_or_else(|_| serde_json::json!([]));
		}
		value.to_string()
	}

	/// The notes a mutation starts from: the stored ones, or - on the
	/// first mutation of an idea written by the append-only writer - the
	/// paragraphs of its existing trailing "## Notes" section, adopted
	/// with fresh ids (storing them happens with the mutation itself).
	/// Only the document's final section is adopted: a "## Notes" heading
	/// followed by further sections is part of the writeup, and adopting
	/// from it would turn those sections into editable notes.
	fn notes_for_mutation(result: &str, metadata: &str) -> Vec<IdeaNote> {
		if let Some(notes) = Self::notes_from_metadata(metadata) {
			return notes;
		}
		let Some(cut) = Self::notes_section_start(result) else {
			return Vec::new();
		};
		let section = &result[cut..];
		let body = section.split_once('\n').map(|(_, rest)| rest).unwrap_or("");
		body.split("\n\n")
			.map(str::trim)
			.filter(|paragraph| !paragraph.is_empty())
			.map(|paragraph| IdeaNote {
				id: uuid::Uuid::new_v4().to_string(),
				text: paragraph.to_string(),
				created_at: now_iso(),
			})
			.collect()
	}

	/// Change an idea's notes under one transaction: read result +
	/// metadata, apply `change`, and write back the metadata and the
	/// rebuilt "## Notes" section together, so the two can never disagree.
	/// Notes deliberately do NOT ride `update_idea`: they are not the
	/// finish gesture, so a note on an unfinished daily intent must not
	/// complete the day.
	fn mutate_notes(
		&self,
		id: &str,
		change: impl FnOnce(&mut Vec<IdeaNote>) -> Result<(), String>,
	) -> Result<(), String> {
		self.with_tx(|conn| {
			let (result, metadata): (String, String) = conn
				.query_row(
					"SELECT result, idea_metadata FROM ideas WHERE id = ?1",
					params![id],
					|row| Ok((row.get(0)?, row.get(1)?)),
				)
				.optional()
				.map_err(|e| format!("failed to read idea {id}: {e}"))?
				.ok_or_else(|| format!("idea {id} not found"))?;
			let previous = Self::notes_for_mutation(&result, &metadata);
			let mut notes = previous.clone();
			change(&mut notes)?;
			let updated_result = Self::render_notes_section(&result, &previous, &notes);
			conn.execute(
				"UPDATE ideas SET result = ?1, idea_metadata = ?2 WHERE id = ?3",
				params![
					updated_result,
					Self::metadata_with_notes(&metadata, &notes),
					id
				],
			)
			.map_err(|e| format!("failed to save the note: {e}"))?;
			Ok(())
		})
	}

	const NOTES_HEADING: &'static str = "## Notes";

	/// Add a note. Notes live in the writeup's "## Notes" section (so the
	/// Summary tab and exports include them) and, structured, in the
	/// idea's metadata (so the note list can edit and delete them).
	pub fn add_idea_note(&self, id: &str, note: &str) -> Result<(), String> {
		self.mutate_notes(id, |notes| {
			notes.push(IdeaNote {
				id: uuid::Uuid::new_v4().to_string(),
				text: note.to_string(),
				created_at: now_iso(),
			});
			Ok(())
		})
	}

	/// Replace one note's text. Unknown ids are an error (the note was
	/// deleted elsewhere), so the UI can stop offering the edit.
	pub fn update_idea_note(&self, id: &str, note_id: &str, text: &str) -> Result<(), String> {
		self.mutate_notes(id, |notes| {
			let note = notes
				.iter_mut()
				.find(|note| note.id == note_id)
				.ok_or_else(|| "note not found".to_string())?;
			note.text = text.to_string();
			Ok(())
		})
	}

	/// Delete one note; the "## Notes" section disappears when it was the
	/// last one.
	pub fn delete_idea_note(&self, id: &str, note_id: &str) -> Result<(), String> {
		self.mutate_notes(id, |notes| {
			let before = notes.len();
			notes.retain(|note| note.id != note_id);
			if notes.len() == before {
				return Err("note not found".to_string());
			}
			Ok(())
		})
	}

	/// Delete an idea and its whole feedback subtree in one transaction
	/// (recursive, so a child-of-child can never survive as an orphan).
	/// `surveys.idea_id` and `daily.intent_idea_id` are nullable idea
	/// references with no enforcing foreign key, so both are cleared for
	/// every subtree member - clearing only the requested id would leave
	/// links to a deleted descendant dangling. The subtree (the
	/// requested id plus every descendant) is computed once, before any
	/// row is removed, and every statement below applies to that same
	/// set; reactions need no handling here because their foreign keys
	/// cascade.
	pub fn delete_idea(&self, id: &str) -> Result<bool, String> {
		let mut deleted = false;
		self.with_tx(|conn| {
			let subtree: Vec<String> = {
				let mut stmt = conn
					.prepare(
						"WITH RECURSIVE subtree(id) AS (
							SELECT id FROM ideas WHERE id = ?1
							UNION ALL
							SELECT i.id FROM ideas i JOIN subtree s ON i.parent_idea_id = s.id
						)
						SELECT id FROM subtree",
					)
					.map_err(|e| format!("failed to delete idea: {e}"))?;
				let ids: Vec<String> = stmt
					.query_map(params![id], |row| row.get(0))
					.map_err(|e| format!("failed to delete idea: {e}"))?
					.collect::<Result<_, _>>()
					.map_err(|e| format!("failed to delete idea: {e}"))?;
				ids
			};
			// json_each binds the whole set as one parameter; splicing
			// ids into the SQL text would let an id containing SQL
			// syntax change the statement
			let ids = serde_json::to_string(&subtree)
				.map_err(|e| format!("failed to delete idea: {e}"))?;
			// continuations are separate ideas of their own: deleting the
			// idea they continue must not take them along silently
			let continuation_descendants: i64 = conn
				.query_row(
					"SELECT count(*) FROM ideas
					 WHERE id IN (SELECT value FROM json_each(?1))
					 AND id != ?2 AND idea_type = 'continuation'",
					params![ids, id],
					|row| row.get(0),
				)
				.map_err(|e| format!("failed to check continuations: {e}"))?;
			if continuation_descendants > 0 {
				return Err(
					"Delete this idea's continuation sessions first; they are linked to it.".into(),
				);
			}
			// a missing id deletes nothing (but still cleans up any
			// orphans a pre-foreign-key database left under it)
			deleted = subtree.iter().any(|sid| sid.as_str() == id);
			for sql in [
				"UPDATE daily SET intent_idea_id = NULL
				 WHERE intent_idea_id IN (SELECT value FROM json_each(?1))",
				"UPDATE surveys SET idea_id = NULL
				 WHERE idea_id IN (SELECT value FROM json_each(?1))",
				"DELETE FROM ideas
				 WHERE id IN (SELECT value FROM json_each(?1))",
			] {
				conn.execute(sql, params![ids])
					.map_err(|e| format!("failed to delete idea: {e}"))?;
			}
			Ok(())
		})?;
		Ok(deleted)
	}

	/// Fetch one idea. `Ok(None)` means genuinely not found; a SQL/decode
	/// failure is an Err so the UI can distinguish "deleted" from "broken".
	/// `parent_idea` is a summary (id, title, type, author, date, unread):
	/// read the parent itself for its document.
	pub fn get_idea(&self, id: &str) -> Result<Option<IdeaItem>, String> {
		let conn = self.lock();
		let row = conn
			.query_row(
				&format!("SELECT {} FROM ideas WHERE id = ?1", Self::IDEA_COLS),
				params![id],
				Self::row_to_idea,
			)
			.optional()
			.map_err(|e| format!("failed to read idea {id}: {e}"))?;
		let Some((parent_id, mut idea)) = row else {
			return Ok(None);
		};

		if let Some(parent_id) = parent_id {
			// Only what a child's page shows about its parent (a link with
			// its title and author): loading the parent's whole document
			// and transcript made every open of a feedback or
			// continuation page pay for the parent's text too.
			let parent = conn
				.query_row(
					"SELECT id, title, idea_type, is_unread, creator_name, creator_email, created_at FROM ideas WHERE id = ?1",
					params![parent_id],
					|row| {
						Ok(IdeaItem {
							id: row.get("id")?,
							title: row.get("title")?,
							result: None,
							r#type: Some(row.get::<_, String>("idea_type")?),
							created_at: row.get("created_at")?,
							creator_email: row.get("creator_email")?,
							creator_name: row.get("creator_name")?,
							is_unread: Some(row.get::<_, i64>("is_unread")? != 0),
							transcript: None,
							shared_with_users: None,
							structured_result: None,
							result_json: None,
							notes: None,
							parent_idea: None,
							feedback: None,
						})
					},
				)
				.optional()
				.map_err(|e| format!("failed to read parent idea {parent_id}: {e}"))?;
			if let Some(parent) = parent {
				idea.parent_idea = Some(Box::new(parent));
			}
		}
		Ok(Some(idea))
	}

	/// Every idea a share id stands for, newest version first (used by
	/// the share import). Usually one; a revision imported next to a copy
	/// that already has feedback shares its id (see `import_known_idea`).
	/// An empty list means genuinely absent; a read failure is an Err so
	/// "not found" and "broken" stay distinct.
	pub fn get_ideas_by_share_id(&self, share_id: &str) -> Result<Vec<IdeaItem>, String> {
		let conn = self.lock();
		let mut stmt = conn
			.prepare(&format!(
				"SELECT {} FROM ideas WHERE share_id = ?1 OR id = ?1
				 ORDER BY share_id IS NULL, rowid DESC",
				Self::IDEA_COLS
			))
			.map_err(|e| format!("failed to look up the shared idea: {e}"))?;
		let ideas = stmt
			.query_map(params![share_id], Self::row_to_idea)
			.map_err(|e| format!("failed to look up the shared idea: {e}"))?
			.map(|row| row.map(|(_, idea)| idea))
			.collect::<Result<Vec<_>, _>>()
			.map_err(|e| format!("failed to look up the shared idea: {e}"))?;
		Ok(ideas)
	}

	/// Root ideas whose title matches exactly, for the feedback import's
	/// unambiguous title fallback. `Ok(None)` unless EXACTLY one root
	/// matches: titles are derived and truncated, so a collision must
	/// refuse rather than attach feedback to the wrong idea. A read
	/// failure is an Err.
	pub fn find_idea_by_exact_title(&self, title: &str) -> Result<Option<IdeaItem>, String> {
		let conn = self.lock();
		let mut stmt = conn
			.prepare(&format!(
				"SELECT {} FROM ideas WHERE title = ?1 AND parent_idea_id IS NULL LIMIT 2",
				Self::IDEA_COLS
			))
			.map_err(|e| format!("failed to look up the idea by title: {e}"))?;
		let mut matches: Vec<IdeaItem> = stmt
			.query_map(params![title], Self::row_to_idea)
			.map_err(|e| format!("failed to look up the idea by title: {e}"))?
			.collect::<Result<Vec<_>, _>>()
			.map_err(|e| format!("failed to look up the idea by title: {e}"))?
			.into_iter()
			.map(|(_, idea)| idea)
			.collect();
		if matches.len() == 1 {
			Ok(Some(matches.remove(0)))
		} else {
			Ok(None)
		}
	}

	/// This idea's share id, if it has one. `Ok(None)` means the row (or
	/// the value) is genuinely absent; a read failure is an Err.
	pub fn get_share_id(&self, id: &str) -> Result<Option<String>, String> {
		let conn = self.lock();
		conn.query_row(
			"SELECT share_id FROM ideas WHERE id = ?1",
			params![id],
			|row| row.get::<_, Option<String>>(0),
		)
		.optional()
		.map_err(|e| format!("failed to read the share id: {e}"))
		.map(Option::flatten)
	}

	/// Lightweight existence + title lookup (no transcript parsing), with
	/// whether the idea already has a result (is finished). Used on hot
	/// paths like idea autosave. `Ok(None)` = row missing.
	pub fn get_idea_title(&self, id: &str) -> Result<Option<(String, bool)>, String> {
		let conn = self.lock();
		conn.query_row(
			"SELECT title, result != '' FROM ideas WHERE id = ?1",
			params![id],
			|row| Ok((row.get::<_, String>(0)?, row.get::<_, bool>(1)?)),
		)
		.optional()
		.map_err(|e| format!("failed to read idea {id}: {e}"))
	}

	/// An idea's feedback and continuation children, newest first, as the
	/// cards on its page need them: the result text and the structured
	/// feedback, the transcript only for unfinished drafts (the card
	/// previews a draft's last message), and no sectioned result or
	/// notes - `get_idea` has the full row. The JSON columns are decoded
	/// after the connection is released, so a long list of children does
	/// not hold up other queries while it is parsed.
	pub fn get_idea_children(&self, id: &str) -> Result<Vec<IdeaItem>, String> {
		// (idea, raw transcript, raw structured result)
		type RawChild = (IdeaItem, Option<String>, Option<String>);
		let raw: Vec<RawChild> = {
			let conn = self.lock();
			let mut stmt = conn
				.prepare(
					"SELECT id, title, idea_type, result, structured_result, CASE WHEN result = '' THEN transcript END AS transcript, is_unread, creator_name, creator_email, created_at
					 FROM ideas WHERE parent_idea_id = ?1 ORDER BY created_at DESC, rowid DESC",
				)
				.map_err(|e| format!("failed to list feedback: {e}"))?;
			let rows = stmt
				.query_map(params![id], |row| {
					Ok((
						IdeaItem {
							id: row.get("id")?,
							title: row.get("title")?,
							result: Some(row.get("result")?),
							r#type: Some(row.get::<_, String>("idea_type")?),
							created_at: row.get("created_at")?,
							creator_email: row.get("creator_email")?,
							creator_name: row.get("creator_name")?,
							is_unread: Some(row.get::<_, i64>("is_unread")? != 0),
							transcript: None,
							shared_with_users: None,
							structured_result: None,
							result_json: None,
							notes: None,
							parent_idea: None,
							feedback: None,
						},
						row.get::<_, Option<String>>("transcript")?,
						row.get::<_, Option<String>>("structured_result")?,
					))
				})
				.map_err(|e| format!("failed to list feedback: {e}"))?;
			let mut raw = Vec::new();
			for row in rows {
				match row {
					Ok(child) => raw.push(child),
					Err(e) => log::error!("skipping unreadable feedback row: {e}"),
				}
			}
			raw
		};
		Ok(raw
			.into_iter()
			.map(|(mut idea, transcript, structured)| {
				idea.transcript =
					transcript.and_then(|t| serde_json::from_str::<Vec<ChatMessage>>(&t).ok());
				idea.structured_result = structured.and_then(|s| serde_json::from_str(&s).ok());
				idea
			})
			.collect())
	}

	/// All top-level ideas with their feedback children, newest first, as
	/// summaries (see `row_to_summary`; `get_idea` has the full row).
	/// Single query + one grouping pass (no per-idea child lookups).
	pub fn list_ideas(&self) -> Result<Vec<IdeaItem>, String> {
		let conn = self.lock();
		let mut stmt = conn
			.prepare(&format!(
				"SELECT {} FROM ideas ORDER BY created_at DESC, rowid DESC",
				Self::IDEA_SUMMARY_COLS
			))
			.map_err(|e| format!("failed to list ideas: {e}"))?;
		let mut rows: Vec<(Option<String>, IdeaItem)> = Vec::new();
		{
			let queried = stmt
				.query_map([], Self::row_to_summary)
				.map_err(|e| format!("failed to list ideas: {e}"))?;
			for row in queried {
				match row {
					Ok(item) => rows.push(item),
					// A row that fails to decode must not vanish
					// silently - that reads as "the idea is gone".
					Err(e) => log::error!("skipping unreadable idea row: {e}"),
				}
			}
		}
		drop(stmt);

		let mut children: std::collections::HashMap<String, Vec<IdeaItem>> =
			std::collections::HashMap::new();
		let mut ideas: Vec<IdeaItem> = Vec::new();
		for (parent_id, mut idea) in rows {
			if idea.r#type.as_deref() == Some(IdeaType::Continuation.as_str()) {
				idea.feedback = Some(Vec::new());
				ideas.push(idea);
				continue;
			}
			match parent_id {
				Some(parent_id) => {
					children.entry(parent_id).or_default().push(idea);
				}
				None => {
					idea.feedback = Some(Vec::new());
					ideas.push(idea);
				}
			}
		}
		for idea in &mut ideas {
			if let Some(feedback) = children.remove(&idea.id) {
				idea.feedback = Some(feedback);
			}
		}
		Ok(ideas)
	}
}
