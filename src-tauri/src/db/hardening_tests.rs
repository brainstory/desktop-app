//! Regression tests for the storage fixes that came out of the codebase
//! review: section indexes, notes, the daily status, regeneration,
//! slimmer reads, secure deletion, shutdown and the old migrations.

use super::migrations::BASELINE_SCHEMA;
use super::*;
use crate::keys::setting::USER_TIMEZONE;
use serde_json::json;

fn temp_db() -> (Db, std::path::PathBuf, tempfile::TempDir) {
	let dir = tempfile::tempdir().expect("tempdir");
	let path = dir.path().join("h.db");
	(Db::open(&path).expect("open"), path, dir)
}

fn idea_with(db: &Db, id: &str, result: &str) {
	db.insert_idea(NewIdea {
		id,
		title: id,
		result,
		metadata: &json!({}),
		..Default::default()
	})
	.expect("insert");
}

fn result_of(db: &Db, id: &str) -> String {
	db.get_idea(id).unwrap().unwrap().result.unwrap()
}

/// Whether `needle` occurs anywhere in the database file or its WAL.
fn on_disk(path: &std::path::Path, needle: &str) -> bool {
	let mut wal = path.as_os_str().to_owned();
	wal.push("-wal");
	[path.to_path_buf(), wal.into()].iter().any(|file| {
		std::fs::read(file)
			.map(|bytes| bytes.windows(needle.len()).any(|w| w == needle.as_bytes()))
			.unwrap_or(false)
	})
}

// ---- section indexes ----

#[test]
fn the_last_section_takes_a_reaction_and_the_next_index_does_not() {
	let (db, _path, _dir) = temp_db();
	// (document, number of sections the idea page shows for it)
	for (n, (doc, sections)) in [
		// heading first: empty title slot + three headings
		("# T\n\n## A\na\n\n## B\nb", 4),
		// a single title heading: slot + the heading
		("# Only a title\n\ntext", 2),
		// text before the first heading is section 0
		("intro\n\n## A\na\n\n## B\nb", 3),
		// no headings: the body is the one section
		("just text", 1),
	]
	.into_iter()
	.enumerate()
	{
		let id = format!("i{n}");
		idea_with(&db, &id, doc);
		assert_eq!(
			Db::result_to_json(doc).as_array().unwrap().len(),
			sections,
			"{doc:?}"
		);
		let last = sections as i64 - 1;
		assert!(
			db.toggle_section_reaction(&id, last, "👍").unwrap(),
			"the last section ({last}) of {doc:?} takes a reaction"
		);
		let err = db
			.toggle_section_reaction(&id, last + 1, "👍")
			.expect_err("one past the last section");
		assert!(err.contains("invalid section index"), "{err}");
	}
	// an empty document has no section at all
	idea_with(&db, "empty", "");
	assert!(db.toggle_section_reaction("empty", 0, "👍").is_err());
}

#[test]
fn headings_inside_code_blocks_do_not_split_sections() {
	let doc = "# T\n\n## Setup\n\n```bash\n# install deps\nnpm i\n```\n\nthen run\n\n## Next\nx";
	let parsed = Db::result_to_json(doc);
	let sections = parsed.as_array().unwrap();
	assert_eq!(sections.len(), 4, "{parsed}");
	assert_eq!(sections[2]["heading"], "## Setup");
	assert_eq!(
		sections[2]["body"], "```bash\n# install deps\nnpm i\n```\n\nthen run",
		"the fenced block stays whole inside its section"
	);
	assert_eq!(sections[3]["heading"], "## Next");

	// the reaction bound follows the same split
	let (db, _path, _dir) = temp_db();
	idea_with(&db, "i", doc);
	assert!(db.toggle_section_reaction("i", 3, "👍").unwrap());
	assert!(db.toggle_section_reaction("i", 4, "👍").is_err());
}

// ---- notes ----

#[test]
fn a_note_containing_a_notes_heading_is_not_duplicated_by_later_changes() {
	let (db, _path, _dir) = temp_db();
	idea_with(&db, "n", "# Title\n\nbody");
	db.add_idea_note("n", "a\n## Notes\nb").unwrap();
	assert_eq!(
		result_of(&db, "n"),
		"# Title\n\nbody\n\n## Notes\n\na\n## Notes\nb"
	);

	db.add_idea_note("n", "c").unwrap();
	assert_eq!(
		result_of(&db, "n"),
		"# Title\n\nbody\n\n## Notes\n\na\n## Notes\nb\n\nc",
		"the section is rebuilt once, not appended again"
	);

	// editing and deleting keep finding the real section start
	let notes = db.get_idea("n").unwrap().unwrap().notes.unwrap();
	db.update_idea_note("n", &notes[1].id, "## Other heading\nd")
		.unwrap();
	assert_eq!(
		result_of(&db, "n"),
		"# Title\n\nbody\n\n## Notes\n\na\n## Notes\nb\n\n## Other heading\nd"
	);
	db.delete_idea_note("n", &notes[0].id).unwrap();
	db.delete_idea_note("n", &notes[1].id).unwrap();
	assert_eq!(
		result_of(&db, "n"),
		"# Title\n\nbody",
		"nothing of the notes is left behind"
	);
}

#[test]
fn a_notes_section_in_the_middle_of_the_writeup_is_not_adopted() {
	let (db, _path, _dir) = temp_db();
	let writeup = "# T\n\n## Notes\n\nkey point\n\n## Next steps\n\n- call Bob";
	idea_with(&db, "n", writeup);
	db.add_idea_note("n", "x").unwrap();
	let idea = db.get_idea("n").unwrap().unwrap();
	let notes = idea.notes.expect("the new note");
	assert_eq!(notes.len(), 1, "the writeup's own text is not a note");
	assert_eq!(notes[0].text, "x");
	assert_eq!(
		idea.result.as_deref(),
		Some(format!("{writeup}\n\n## Notes\n\nx").as_str())
	);
	// removing it again restores the writeup exactly
	db.delete_idea_note("n", &notes[0].id).unwrap();
	assert_eq!(result_of(&db, "n"), writeup);
}

// ---- daily status ----

#[test]
fn deleting_todays_finished_intent_reopens_the_day_but_keeps_the_streak() {
	let (db, _path, _dir) = temp_db();
	db.create_daily_intent_idea("intent", "T", "## Plan\nship", &[], &json!({}))
		.unwrap();
	let status = db.get_daily_status().unwrap();
	assert!(status.is_completed);
	assert_eq!(status.intent_idea_id.as_deref(), Some("intent"));
	assert_eq!(status.streak, 1);

	assert!(db.delete_idea("intent").unwrap());
	let status = db.get_daily_status().unwrap();
	assert_eq!(status.intent_idea_id, None);
	assert!(
		!status.is_completed,
		"a completed day with no intent to show must read as open"
	);
	assert_eq!(status.streak, 1, "the day still counts toward the streak");

	// a new intent can be started and finished the same day
	db.create_daily_intent_idea("again", "T", "", &[], &json!({}))
		.unwrap();
	assert!(!db.get_daily_status().unwrap().is_completed);
	db.update_idea("again", None, Some("## Plan"), None, None)
		.unwrap();
	let status = db.get_daily_status().unwrap();
	assert!(status.is_completed);
	assert_eq!(status.intent_idea_id.as_deref(), Some("again"));
}

#[test]
fn a_broken_log_table_is_a_streak_error_not_a_lost_streak() {
	let (db, _path, _dir) = temp_db();
	db.insert_log(
		"log-1",
		&[crate::types::LogAnswerItem { id: 1, value: true }],
	)
	.unwrap();
	assert_eq!(db.get_daily_status().unwrap().streak, 1);
	// only the streak walk reads log_entries: the daily row still loads
	db.lock().execute_batch("DROP TABLE log_entries;").unwrap();
	let err = db
		.get_daily_status()
		.expect_err("an unreadable log table must not read as streak 0");
	assert!(err.contains("streak lookup"), "{err}");
}

#[test]
fn a_daily_intent_created_from_a_log_records_the_link() {
	let (db, _path, _dir) = temp_db();
	db.insert_log(
		"log-1",
		&[crate::types::LogAnswerItem { id: 1, value: true }],
	)
	.unwrap();
	db.create_daily_intent_idea_for_log("i", "T", "", &[], &json!({}), Some("log-1"))
		.unwrap();
	let log_id: Option<String> = db
		.lock()
		.query_row("SELECT log_id FROM ideas WHERE id = 'i'", [], |r| r.get(0))
		.unwrap();
	assert_eq!(log_id.as_deref(), Some("log-1"));
	// still today's intent, exactly as without a log
	assert_eq!(
		db.get_daily_status().unwrap().intent_idea_id.as_deref(),
		Some("i")
	);
}

// ---- regeneration ----

#[test]
fn a_regenerated_result_is_stored_with_its_undo_copy_and_structured_companion() {
	let (db, _path, _dir) = temp_db();
	idea_with(&db, "i", "# Old");
	db.update_idea("i", None, None, None, Some(&json!({ "old": true })))
		.unwrap();

	// the document changed since the regeneration started: nothing moves
	let err = db
		.store_regenerated_result("i", Some("# Stale"), "# New", None)
		.expect_err("stale expectation");
	assert!(
		err.contains("changed while it was being regenerated"),
		"{err}"
	);
	assert_eq!(result_of(&db, "i"), "# Old");

	db.store_regenerated_result("i", Some("# Old"), "# New", None)
		.unwrap();
	let idea = db.get_idea("i").unwrap().unwrap();
	assert_eq!(idea.result.as_deref(), Some("# New"));
	assert!(
		idea.structured_result.is_none(),
		"the structured document described the replaced text"
	);
	let metadata: String = db
		.lock()
		.query_row("SELECT idea_metadata FROM ideas WHERE id = 'i'", [], |r| {
			r.get(0)
		})
		.unwrap();
	let metadata: serde_json::Value = serde_json::from_str(&metadata).unwrap();
	assert_eq!(metadata["previous_result"], "# Old");

	// a new structured companion replaces the stored one
	db.store_regenerated_result("i", Some("# New"), "# Newer", Some(&json!({ "v": 2 })))
		.unwrap();
	let idea = db.get_idea("i").unwrap().unwrap();
	assert_eq!(idea.structured_result, Some(json!({ "v": 2 })));

	// a first document (none stored) has nothing to keep for undo
	idea_with(&db, "draft", "");
	db.store_regenerated_result("draft", None, "# First", None)
		.unwrap();
	assert_eq!(result_of(&db, "draft"), "# First");

	let err = db
		.store_regenerated_result("ghost", None, "# X", None)
		.expect_err("missing idea");
	assert!(err.contains("not found"), "{err}");
}

#[test]
fn regeneration_is_refused_while_notes_reactions_or_feedback_depend_on_the_document() {
	let (db, _path, _dir) = temp_db();
	let doc = "# T\n\n## A\na";
	let refused = |id: &str, current: &str| {
		let err = db
			.store_regenerated_result(id, Some(current), "# Replaced", None)
			.expect_err("dependents block the replacement");
		assert!(err.contains("Regenerating is unavailable"), "{err}");
		assert_eq!(result_of(&db, id), current, "{id} is untouched");
	};

	idea_with(&db, "noted", doc);
	db.add_idea_note("noted", "keep me").unwrap();
	refused("noted", &result_of(&db, "noted"));

	idea_with(&db, "reacted", doc);
	db.toggle_section_reaction("reacted", 2, "👍").unwrap();
	refused("reacted", doc);

	idea_with(&db, "reviewed", doc);
	db.insert_idea(NewIdea {
		id: "fb",
		idea_type: IdeaType::Feedback,
		result: "feedback",
		metadata: &json!({}),
		parent_idea_id: Some("reviewed"),
		..Default::default()
	})
	.unwrap();
	refused("reviewed", doc);

	// a continuation is an idea of its own and blocks nothing
	idea_with(&db, "continued", doc);
	db.insert_idea(NewIdea {
		id: "cont",
		idea_type: IdeaType::Continuation,
		metadata: &json!({}),
		parent_idea_id: Some("continued"),
		..Default::default()
	})
	.unwrap();
	db.store_regenerated_result("continued", Some(doc), "# Replaced", None)
		.unwrap();
}

#[test]
fn regenerating_todays_intent_completes_the_day() {
	let (db, _path, _dir) = temp_db();
	db.create_daily_intent_idea("i", "T", "", &[], &json!({}))
		.unwrap();
	assert!(!db.get_daily_status().unwrap().is_completed);
	db.store_regenerated_result("i", None, "## Plan", None)
		.unwrap();
	assert!(db.get_daily_status().unwrap().is_completed);
}

// ---- slimmer reads ----

#[test]
fn children_and_the_parent_link_carry_only_what_their_views_read() {
	let (db, _path, _dir) = temp_db();
	let talk = vec![ChatMessage {
		role: "user".into(),
		content: "said something".into(),
	}];
	db.insert_idea(NewIdea {
		id: "parent",
		title: "Parent",
		result: "# Parent\n\n## A\nlong document",
		transcript: &talk,
		metadata: &json!({}),
		creator_name: Some("Ada"),
		created_at: Some("2026-01-01T00:00:00"),
		..Default::default()
	})
	.unwrap();
	let structured = json!({ "feedback_items": [{ "comment": "nice" }] });
	db.insert_idea(NewIdea {
		id: "done",
		title: "Done",
		idea_type: IdeaType::Feedback,
		result: "# Feedback\n\nfull text of the feedback",
		structured_result: Some(&structured),
		transcript: &talk,
		metadata: &json!({}),
		parent_idea_id: Some("parent"),
		creator_name: Some("Bob"),
		created_at: Some("2026-01-02T00:00:00"),
		..Default::default()
	})
	.unwrap();
	db.insert_idea(NewIdea {
		id: "draft",
		idea_type: IdeaType::Feedback,
		transcript: &talk,
		metadata: &json!({}),
		parent_idea_id: Some("parent"),
		created_at: Some("2026-01-03T00:00:00"),
		..Default::default()
	})
	.unwrap();

	let children = db.get_idea_children("parent").unwrap();
	assert_eq!(
		children.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
		vec!["draft", "done"],
		"newest first"
	);
	let (draft, done) = (&children[0], &children[1]);
	// a finished child: its whole result (the import's duplicate check
	// compares it) and structured feedback, but no transcript
	assert_eq!(
		done.result.as_deref(),
		Some("# Feedback\n\nfull text of the feedback")
	);
	assert_eq!(done.structured_result.as_ref(), Some(&structured));
	assert_eq!(done.r#type.as_deref(), Some("feedback"));
	assert_eq!(done.creator_name.as_deref(), Some("Bob"));
	assert!(
		done.transcript.is_none(),
		"a finished child's transcript is never shown"
	);
	assert!(
		done.result_json.is_none(),
		"cards never read the sectioned result"
	);
	// an unfinished one keeps the transcript its card previews
	assert_eq!(draft.result.as_deref(), Some(""));
	assert_eq!(draft.transcript.as_ref().map(Vec::len), Some(1));

	// the child's page gets a link to its parent, not the parent's text
	let child = db.get_idea("done").unwrap().unwrap();
	assert!(child.transcript.is_some() && child.result_json.is_some());
	let parent = child.parent_idea.expect("parent link");
	assert_eq!(parent.id, "parent");
	assert_eq!(parent.title, "Parent");
	assert_eq!(parent.created_at, "2026-01-01T00:00:00");
	assert_eq!(parent.creator_name.as_deref(), Some("Ada"));
	assert_eq!(parent.r#type.as_deref(), Some("original"));
	assert_eq!(parent.is_unread, Some(false));
	assert!(parent.result.is_none() && parent.result_json.is_none());
	assert!(parent.transcript.is_none());
}

// ---- secure deletion ----

#[test]
fn a_deleted_setting_is_not_recoverable_from_the_file() {
	const SECRET: &str = "sk-live-0123456789-do-not-leak-me";
	let (db, path, _dir) = temp_db();
	db.set_setting("api_key", SECRET).unwrap();
	assert!(on_disk(&path, SECRET), "the row is stored in plain text");
	db.delete_setting("api_key").unwrap();
	// while the app is still running, and after it closed
	assert!(
		!on_disk(&path, SECRET),
		"the deleted value is still in the file"
	);
	drop(db);
	assert!(!on_disk(&path, SECRET));
}

#[test]
fn a_deleted_idea_is_not_recoverable_from_the_file_after_shutdown() {
	const TEXT: &str = "a very private thought that was deleted on purpose";
	let (db, path, _dir) = temp_db();
	idea_with(&db, "i", TEXT);
	assert!(db.delete_idea("i").unwrap());
	db.quiesce(std::time::Duration::from_secs(2));
	assert!(!on_disk(&path, TEXT));
}

#[test]
fn rows_deleted_by_an_older_build_are_purged_once_on_upgrade() {
	const SECRET: &str = "sk-old-build-9876543210-left-in-a-free-page";
	let dir = tempfile::tempdir().expect("tempdir");
	let path = dir.path().join("old.db");
	drop(Db::open(&path).expect("create"));
	{
		// what a schema-6 build did: a plain delete, no secure_delete
		let conn = Connection::open(&path).unwrap();
		conn.execute(
			"INSERT INTO settings (key, value) VALUES ('api_key', ?1)",
			params![SECRET],
		)
		.unwrap();
		conn.execute("DELETE FROM settings WHERE key = 'api_key'", [])
			.unwrap();
		conn.pragma_update(None, "user_version", 6).unwrap();
	}
	assert!(
		on_disk(&path, SECRET),
		"precondition: a plain delete leaves the value in the file"
	);
	let db = Db::open(&path).expect("upgrade");
	let version: i64 = db
		.lock()
		.query_row("PRAGMA user_version", [], |r| r.get(0))
		.unwrap();
	assert_eq!(version, SCHEMA_VERSION);
	assert!(!on_disk(&path, SECRET), "the upgrade purges old free pages");
}

// ---- shutdown ----

#[test]
fn quiesce_checkpoints_at_once_after_a_panic_poisoned_the_lock() {
	let (db, path, _dir) = temp_db();
	db.set_setting("k", "v").unwrap();
	let panicked = std::thread::scope(|scope| {
		scope
			.spawn(|| {
				let _guard = db.conn.lock().unwrap();
				panic!("a command panicked while holding the connection");
			})
			.join()
	});
	assert!(panicked.is_err());
	assert!(db.conn.is_poisoned());
	// the app keeps working through the recovered lock
	db.set_setting("k", "after the panic").unwrap();

	let started = std::time::Instant::now();
	db.quiesce(std::time::Duration::from_secs(2));
	assert!(
		started.elapsed() < std::time::Duration::from_secs(1),
		"a poisoned lock is not a busy one ({:?})",
		started.elapsed()
	);
	let mut wal = path.into_os_string();
	wal.push("-wal");
	assert_eq!(
		std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0),
		0,
		"the WAL was checkpointed and truncated"
	);
}

// ---- old migrations ----

/// A populated database exactly as a pre-framework (version 0) build
/// left it: baseline tables, timestamps with the legacy trailing Z.
fn write_v0_database(path: &std::path::Path) {
	let conn = Connection::open(path).unwrap();
	conn.execute_batch(BASELINE_SCHEMA).unwrap();
	conn.execute_batch(
		"INSERT INTO ideas (id, created_at) VALUES ('z', '2025-03-04T05:06:07Z');
		 INSERT INTO ideas (id, created_at) VALUES ('frac', '2025-03-04T05:06:07.123Z');
		 INSERT INTO ideas (id, created_at) VALUES ('plain', '2025-03-05T05:06:07');
		 INSERT INTO log_entries (id, answers, created_at) VALUES ('l', '[]', '2025-03-04T23:59:59Z');
		 INSERT INTO surveys (id, answers, created_at) VALUES ('s', '{}', '2025-03-04T00:00:00.5Z');
		 INSERT INTO settings (key, value) VALUES ('created_at', '2025-01-01T00:00:00Z');
		 INSERT INTO settings (key, value) VALUES ('user_name', 'Liz');
		 INSERT INTO settings (key, value) VALUES ('user_timezone', 'UTC');
		 INSERT INTO daily (date, log_id) VALUES ('2025-03-04', 'l');",
	)
	.unwrap();
}

#[test]
fn migrates_a_populated_v0_database_through_every_step() {
	let dir = tempfile::tempdir().expect("tempdir");
	let path = dir.path().join("v0.db");
	write_v0_database(&path);

	let db = Db::open(&path).expect("migrate v0");
	let conn = db.lock();
	let text = |sql: &str| -> String { conn.query_row(sql, [], |r| r.get(0)).unwrap() };
	assert_eq!(
		conn.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
			.unwrap(),
		SCHEMA_VERSION
	);
	// step 1: the trailing Z (and fractional seconds with it) is gone
	// everywhere, values without one are untouched
	for (sql, expected) in [
		(
			"SELECT created_at FROM ideas WHERE id = 'z'",
			"2025-03-04T05:06:07",
		),
		(
			"SELECT created_at FROM ideas WHERE id = 'frac'",
			"2025-03-04T05:06:07",
		),
		(
			"SELECT created_at FROM ideas WHERE id = 'plain'",
			"2025-03-05T05:06:07",
		),
		(
			"SELECT created_at FROM log_entries WHERE id = 'l'",
			"2025-03-04T23:59:59",
		),
		(
			"SELECT created_at FROM surveys WHERE id = 's'",
			"2025-03-04T00:00:00",
		),
		(
			"SELECT value FROM settings WHERE key = 'created_at'",
			"2025-01-01T00:00:00",
		),
		("SELECT value FROM settings WHERE key = 'user_name'", "Liz"),
		// step 2: the new column on the existing daily row
		("SELECT created_at FROM daily WHERE date = '2025-03-04'", ""),
		// step 3: each activity's day, in the stored zone
		("SELECT local_date FROM ideas WHERE id = 'z'", "2025-03-04"),
		(
			"SELECT local_date FROM ideas WHERE id = 'plain'",
			"2025-03-05",
		),
		(
			"SELECT local_date FROM log_entries WHERE id = 'l'",
			"2025-03-04",
		),
		(
			"SELECT local_date FROM surveys WHERE id = 's'",
			"2025-03-04",
		),
	] {
		assert_eq!(text(sql), expected, "{sql}");
	}
	// steps 2, 4, 5 and 6: their indexes and tables exist
	for name in [
		"idx_ideas_parent",
		"idx_ideas_share",
		"idx_daily_intent",
		"idx_ideas_local_date",
		"idx_log_entries_local_date",
		"idx_surveys_local_date",
		"section_reactions",
		"comment_reactions",
		"idx_ideas_created_at",
		"idx_surveys_idea_id",
	] {
		let has: i64 = conn
			.query_row(
				"SELECT COUNT(*) FROM sqlite_master WHERE name = ?1",
				params![name],
				|r| r.get(0),
			)
			.unwrap();
		assert_eq!(has, 1, "{name} exists after the migration");
	}
	drop(conn);
	// the migrated rows are readable through the normal paths
	assert_eq!(db.list_ideas().unwrap().len(), 3);
	assert_eq!(db.get_setting("user_name").as_deref(), Some("Liz"));
}

#[test]
fn a_failed_migration_step_rolls_back_with_its_version_and_can_be_retried() {
	let dir = tempfile::tempdir().expect("tempdir");
	let path = dir.path().join("v2.db");
	{
		// schema version 2, but with a table step 3 needs missing: the
		// step fails after it already altered ideas and log_entries
		let conn = Connection::open(&path).unwrap();
		conn.execute_batch(BASELINE_SCHEMA).unwrap();
		conn.execute_batch(
			"ALTER TABLE daily ADD COLUMN created_at TEXT NOT NULL DEFAULT '';
			 INSERT INTO ideas (id, created_at) VALUES ('old', '2026-01-01T00:00:00');
			 DROP TABLE surveys;",
		)
		.unwrap();
		conn.pragma_update(None, "user_version", 2).unwrap();
	}
	assert!(matches!(Db::open(&path), Err(OpenError::Sqlite(_))));
	{
		let conn = Connection::open(&path).unwrap();
		let version: i64 = conn
			.query_row("PRAGMA user_version", [], |r| r.get(0))
			.unwrap();
		assert_eq!(version, 2, "the failed step did not stamp its version");
		for table in ["ideas", "log_entries"] {
			assert!(
				!Db::table_has_column(&conn, table, "local_date").unwrap(),
				"{table}: the half-applied step was rolled back"
			);
		}
		// repair what made the step fail
		conn.execute_batch(
			"CREATE TABLE surveys (id TEXT PRIMARY KEY, idea_id TEXT, answers TEXT NOT NULL, created_at TEXT NOT NULL);",
		)
		.unwrap();
	}
	let db = Db::open(&path).expect("the retry migrates from where it stopped");
	let conn = db.lock();
	let version: i64 = conn
		.query_row("PRAGMA user_version", [], |r| r.get(0))
		.unwrap();
	assert_eq!(version, SCHEMA_VERSION);
	let local_date: String = conn
		.query_row("SELECT local_date FROM ideas WHERE id = 'old'", [], |r| {
			r.get(0)
		})
		.unwrap();
	assert_eq!(local_date.len(), 10, "{local_date}");
}

#[test]
fn the_local_date_backfill_uses_the_stored_zone_not_the_os_zone() {
	// 11:00 UTC is already the next day at UTC+14, and the same day in
	// (nearly) every zone a test machine runs in
	const ZONE: &str = "Pacific/Kiritimati";
	let dir = tempfile::tempdir().expect("tempdir");

	// the v3 migration's backfill
	let path = dir.path().join("v2.db");
	{
		let conn = Connection::open(&path).unwrap();
		conn.execute_batch(BASELINE_SCHEMA).unwrap();
		conn.execute_batch(
			"ALTER TABLE daily ADD COLUMN created_at TEXT NOT NULL DEFAULT '';
			 INSERT INTO ideas (id, created_at) VALUES ('i', '2026-07-10T11:00:00');
			 INSERT INTO log_entries (id, answers, created_at) VALUES ('l', '[]', '2026-07-10T11:00:00');
			 INSERT INTO surveys (id, answers, created_at) VALUES ('s', '{}', '2026-07-10 11:00:00');",
		)
		.unwrap();
		conn.execute(
			"INSERT INTO settings (key, value) VALUES (?1, ?2)",
			params![USER_TIMEZONE, ZONE],
		)
		.unwrap();
		conn.pragma_update(None, "user_version", 2).unwrap();
	}
	let db = Db::open(&path).expect("migrate");
	for table in ["ideas", "log_entries", "surveys"] {
		let local_date: String = db
			.lock()
			.query_row(&format!("SELECT local_date FROM {table}"), [], |r| r.get(0))
			.unwrap();
		assert_eq!(local_date, "2026-07-11", "{table}");
	}

	// the every-open repair of a row left undated
	db.lock()
		.execute_batch(
			"INSERT INTO log_entries (id, answers, created_at, local_date) VALUES ('late', '[]', '2026-08-01T11:00:00', '');",
		)
		.unwrap();
	drop(db);
	let db = Db::open(&path).expect("reopen");
	let local_date: String = db
		.lock()
		.query_row(
			"SELECT local_date FROM log_entries WHERE id = 'late'",
			[],
			|r| r.get(0),
		)
		.unwrap();
	assert_eq!(local_date, "2026-08-02");
}

// ---- settings ----

#[test]
fn the_zone_mirror_follows_every_committed_timezone_save() {
	let (db, _path, _dir) = temp_db();
	let active = |db: &Db| {
		db.active_zone()
			.and_then(|tz| tz.iana_name().map(ToOwned::to_owned))
	};
	db.set_setting(USER_TIMEZONE, "Asia/Tokyo").unwrap();
	assert_eq!(active(&db).as_deref(), Some("Asia/Tokyo"));
	db.set_settings(&[
		("user_name", "Liz".to_string()),
		(USER_TIMEZONE, "America/New_York".to_string()),
	])
	.unwrap();
	assert_eq!(active(&db).as_deref(), Some("America/New_York"));
	// overlapping saves: whichever commits last is also the active zone
	std::thread::scope(|scope| {
		for zone in ["Asia/Tokyo", "Europe/Paris", "America/New_York", "UTC"] {
			let db = &db;
			scope.spawn(move || {
				for _ in 0..50 {
					db.set_settings(&[(USER_TIMEZONE, zone.to_string())])
						.unwrap();
					db.set_setting(USER_TIMEZONE, zone).unwrap();
				}
			});
		}
	});
	assert_eq!(active(&db), db.get_setting(USER_TIMEZONE));
}

// ---- a finishing save from an outdated conversation ----

#[test]
fn a_late_summary_does_not_replace_a_conversation_that_went_on() {
	fn said(lines: &[&str]) -> Vec<ChatMessage> {
		lines
			.iter()
			.map(|content| ChatMessage {
				role: "user".into(),
				content: (*content).into(),
			})
			.collect()
	}
	let (db, _path, _dir) = temp_db();
	idea_with(&db, "i", "");
	let started_from = said(&["one"]);
	let went_on = said(&["one", "two"]);
	db.update_idea("i", None, None, Some(&went_on), None)
		.unwrap();

	// the summary of the shorter conversation lands late
	let err = db
		.update_idea_checked(
			"i",
			Some("Late title"),
			Some("# Late"),
			Some(&started_from),
			None,
			Some(&started_from),
		)
		.expect_err("the stored conversation is newer");
	assert!(err.starts_with("This conversation changed"), "{err}");
	let idea = db.get_idea("i").unwrap().unwrap();
	assert_eq!(idea.transcript.as_ref(), Some(&went_on));
	assert_eq!(idea.title, "i");
	assert_eq!(result_of(&db, "i"), "", "still a draft");

	// the summary of the stored conversation is saved, with an answer
	// that was not autosaved yet...
	let finished = said(&["one", "two", "three"]);
	let save = || {
		db.update_idea_checked(
			"i",
			None,
			Some("# Done"),
			Some(&finished),
			None,
			Some(&went_on),
		)
	};
	save().expect("the expected conversation is stored");
	assert_eq!(result_of(&db, "i"), "# Done");
	// ...and a retry of a save that did land is not a conflict
	save().expect("already stored");
}
