use std::time::Duration;

use jiff::civil::{DateTime, Time};
use jiff::tz::{AmbiguousOffset, TimeZone as Tz};
use jiff::{Timestamp, ToSpan};
use tauri::{AppHandle, Manager};

use crate::keys;
use crate::models::AppState;

/// Wakes the reminder loop early when reminder settings change (so a new
/// time takes effect immediately instead of at the next scheduled wake).
static REMINDER_SETTINGS_CHANGED: std::sync::LazyLock<tokio::sync::Notify> =
	std::sync::LazyLock::new(tokio::sync::Notify::new);

/// Wake the reminder loop because its settings changed. notify_one, not
/// notify_waiters: the latter only wakes a task already waiting, so a
/// change landing while the loop runs tick() was lost and the loop slept
/// until its old deadline (up to 15 minutes). notify_one stores a permit
/// that the next wait consumes immediately; the single loop is the only
/// waiter.
pub fn notify_settings_changed() {
	REMINDER_SETTINGS_CHANGED.notify_one();
}

/// The loop's maximum sleep even when nothing is due: settings can be
/// edited outside the app's control (hand-edited rows), and the clock
/// itself can jump (sleep/wake across days).
const MAX_SLEEP: Duration = Duration::from_secs(15 * 60);

/// Reminder scheduler. Computes the next due instant and sleeps until it
/// (waking early when reminder settings change), instead of polling every
/// 20 s forever. Fires the notification once per day at (or after) the
/// configured time while the app is running (kept alive by the tray icon).
pub fn spawn(app: AppHandle) {
	tauri::async_runtime::spawn(async move {
		loop {
			let sleep_for = tick(&app).await;
			// Wake on a settings change or the computed deadline, whichever
			// comes first - but never sleep unboundedly.
			tokio::select! {
				_ = REMINDER_SETTINGS_CHANGED.notified() => {}
				_ = tokio::time::sleep(sleep_for) => {}
			}
		}
	});
}

/// One scheduler pass. Returns how long to sleep before the next pass.
async fn tick(app: &AppHandle) -> Duration {
	let state = app.state::<AppState>();
	// The reminder clock runs in the SAME zone as the daily boundaries:
	// the stored user timezone when one resolves, the OS zone otherwise
	// (Db::active_zone mirrors the stored row; the reminder's "today"
	// and has_activity_today's "today" can never disagree).
	let zone = state.db.active_zone();
	tick_in_zone(app, zone).await
}

/// The scheduler pass for one active zone (None = OS-local).
async fn tick_in_zone(app: &AppHandle, zone: Option<Tz>) -> Duration {
	// the settings reads and the activity check are blocking DB work:
	// run them on the blocking pool (behind a big write they can hold
	// the 5 s busy_timeout). The AppHandle is cloned into the task and
	// resolves the state there - the app manages AppState, and holding
	// `State<'_, AppState>` across the await would borrow the wrong
	// thing (an earlier `state::<Arc<AppState>>() lookup here panicked
	// on every wake).
	let task_app = app.clone();
	let tick_zone = zone.clone();
	let phase = tauri::async_runtime::spawn_blocking(move || {
		let state = task_app.state::<AppState>();
		// Phase 1 outcome: Disabled | Handled | Fire | Wait
		let enabled = state
			.db
			.get_setting(keys::setting::REMINDER_ENABLED)
			.map(|v| v == "true")
			.unwrap_or(false);
		if !enabled {
			return TickPhase::Disabled;
		}
		let time_str = state
			.db
			.get_setting(keys::setting::REMINDER_TIME)
			.filter(|s| !s.is_empty())
			.unwrap_or_else(|| "09:00".into());
		let (hour, minute) = parse_time(&time_str);
		let now = Timestamp::now();
		let today = wall_clock(tick_zone.clone(), &now).date().to_string();
		let last_fired = state
			.db
			.get_setting(keys::setting::REMINDER_LAST_FIRED)
			.unwrap_or_default();
		if last_fired == today {
			return TickPhase::Wait(hour, minute);
		}
		if !is_due(wall_clock(tick_zone, &now).time(), hour, minute) {
			return TickPhase::Wait(hour, minute);
		}
		// Already brainstormed today? Then the reminder has nothing to
		// do (record it as handled so the loop sleeps until tomorrow).
		match state.db.has_activity_today() {
			Ok(true) => {
				if let Err(e) = state
					.db
					.set_setting(keys::setting::REMINDER_LAST_FIRED, &today)
				{
					log::warn!("failed to record reminder: {e}");
				}
				TickPhase::Wait(hour, minute)
			}
			Ok(false) => TickPhase::Fire(hour, minute, today),
			// a broken store must not look like an inactive day: the
			// reminder would fire on a day the user already worked
			Err(e) => {
				log::warn!("skipping today's reminder: activity check failed: {e}");
				TickPhase::Wait(hour, minute)
			}
		}
	})
	.await;

	let phase = match phase {
		Ok(phase) => phase,
		Err(e) => {
			log::warn!("reminder tick task failed: {e}");
			return MAX_SLEEP;
		}
	};
	let now = Timestamp::now();
	let (hour, minute, fired_today) = match phase {
		TickPhase::Disabled => return MAX_SLEEP,
		TickPhase::Wait(hour, minute) => (hour, minute, None),
		TickPhase::Fire(hour, minute, today) => (hour, minute, Some(today)),
	};
	let Some(today) = fired_today else {
		return until_next_due(zone, now, hour, minute).min(MAX_SLEEP);
	};

	// a refused notification (denied permission is the common one) is
	// logged, not swallowed: an invisible reminder is a support case.
	// Sent through the real-result helper (src/notify.rs); delivery is
	// blocking-bounded, and this tick already runs on the async runtime,
	// so the send moves to the blocking pool.
	let reminder_app = app.clone();
	let shown = tauri::async_runtime::spawn_blocking(move || {
		crate::notify::show(
			&reminder_app,
			"Brainstory",
			"What's on your mind today? Take a few minutes to think out loud.",
		)
	})
	.await
	.map_err(|e| e.to_string())
	.and_then(|sent| sent);
	if let Err(e) = shown {
		// A reminder nobody saw must not count as today's reminder:
		// leave LAST_FIRED unset and try again shortly. Bounded, so a
		// permanently refused notification (denied permission) does not
		// retry all day.
		let retry = {
			let mut attempts = FAILED_SENDS.lock().unwrap_or_else(|e| e.into_inner());
			retry_after_failed_send(&mut attempts, &today)
		};
		if retry {
			log::warn!("reminder notification failed to show, retrying later: {e}");
			return SEND_RETRY_DELAY;
		}
		log::error!("reminder notification failed to show {MAX_SEND_ATTEMPTS} times, giving up for today: {e}");
	}
	// record the firing off the async worker too (same blocking-DB
	// rule). A failed write leaves LAST_FIRED unset, so the next wake
	// re-fires the reminder - loud in the log on purpose: silently
	// skipping the day (or looping invisibly) would be worse.
	let record_app = app.clone();
	let recorded = tauri::async_runtime::spawn_blocking(move || {
		record_app
			.state::<AppState>()
			.db
			.set_setting(keys::setting::REMINDER_LAST_FIRED, &today)
	})
	.await
	.map_err(|e| e.to_string())
	.and_then(|written| written);
	if let Err(e) = recorded {
		log::error!("failed to record the fired reminder: {e}");
	}
	until_next_due(zone, Timestamp::now(), hour, minute).min(MAX_SLEEP)
}

/// How many times one day's reminder is sent before a refusing
/// notification backend is accepted as today's answer.
const MAX_SEND_ATTEMPTS: u32 = 3;

/// How long the loop waits before re-sending a reminder that failed.
const SEND_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);

/// Failed sends so far: (the day they belong to, how many).
static FAILED_SENDS: std::sync::Mutex<(String, u32)> = std::sync::Mutex::new((String::new(), 0));

/// Count one failed send for `today` and decide whether the reminder is
/// tried again (true) or the day is given up on and recorded as handled
/// (false). A new day starts a new count.
fn retry_after_failed_send(attempts: &mut (String, u32), today: &str) -> bool {
	if attempts.0 != today {
		*attempts = (today.to_string(), 0);
	}
	attempts.1 += 1;
	attempts.1 < MAX_SEND_ATTEMPTS
}

/// What the DB phase of a tick decided.
enum TickPhase {
	Disabled,
	/// sleep until the next due time (hour, minute)
	Wait(u32, u32),
	/// fire now, recording (hour, minute, today)
	Fire(u32, u32, String),
}

/// True once today's reminder time (HH:MM in the active zone) has been
/// reached; the minute itself counts as due.
fn is_due(now: Time, hour: u32, minute: u32) -> bool {
	(now.hour() as u32, now.minute() as u32) >= (hour, minute)
}

/// When a reminder is (re-)enabled after today's reminder time already
/// passed, the loop must treat today as handled instead of firing at
/// once: Some(today's date string) marks it done, None leaves the
/// natural schedule alone.
pub(crate) fn decide_initial_last_fired(now: DateTime, hour: u32, minute: u32) -> Option<String> {
	is_due(now.time(), hour, minute).then(|| now.date().to_string())
}

/// The decision for a reminder enabled just now, reading the effective
/// time from `time_override` (a reminder time arriving in the same
/// save) or the stored setting, in the database's active zone.
pub(crate) fn initial_last_fired_for_enable(
	db: &crate::db::Db,
	time_override: Option<&str>,
) -> Option<String> {
	let time_str = time_override
		.map(|s| s.to_string())
		.or_else(|| db.get_setting(keys::setting::REMINDER_TIME))
		.filter(|s| !s.is_empty())
		.unwrap_or_else(|| "09:00".into());
	let (hour, minute) = parse_time(&time_str);
	let now = Timestamp::now();
	decide_initial_last_fired(wall_clock(db.active_zone(), &now), hour, minute)
}

/// Record a reminder switched on outside a settings save (the tray
/// toggle), by the rule a save follows: a time already past today is
/// marked handled so nothing fires at once, and a time still ahead clears
/// a mark left from before, so the reminder does fire today.
pub(crate) fn record_enabled(db: &crate::db::Db) -> Result<(), String> {
	let handled_today = initial_last_fired_for_enable(db, None);
	match crate::commands::settings::reminder_last_fired_after(true, false, false, handled_today) {
		Some(last_fired) => db.set_setting(keys::setting::REMINDER_LAST_FIRED, &last_fired),
		None => Ok(()),
	}
}

/// The wall-clock time an instant reads as in the active zone.
pub(crate) fn wall_clock(zone: Option<Tz>, now: &Timestamp) -> DateTime {
	now.to_zoned_datetime(zone.unwrap_or_else(Tz::system))
		.datetime()
}

/// Resolve one wall-clock time in `zone` to an instant, under the DST
/// policy:
/// - unambiguous -> that instant;
/// - ambiguous (a fold, where the wall time happens twice) -> the
///   EARLIEST instant, so the reminder fires at the first chance; it
///   fires at most once per calendar day anyway (REMINDER_LAST_FIRED
///   records the zone-local date), so it never double-fires;
/// - nonexistent (a gap, where the clock jumps past the wall time) ->
///   the earliest valid instant AFTER the gap, found by stepping
///   forward a minute at a time (real-world gaps are under two hours),
///   so the reminder is never skipped to the next day.
fn resolve_wall_time(zone: &Tz, local: DateTime) -> Option<Timestamp> {
	// Jiff distinguishes gaps from folds. Earlier means the first pass
	// through a fold; a gap instead advances to the first real wall time.
	let existing = |local| {
		let ambiguous = zone.to_ambiguous_timestamp(local);
		match ambiguous.offset() {
			AmbiguousOffset::Gap { .. } => None,
			AmbiguousOffset::Unambiguous { .. } | AmbiguousOffset::Fold { .. } => {
				ambiguous.earlier().ok()
			}
		}
	};
	if let Some(timestamp) = existing(local) {
		return Some(timestamp);
	}
	let mut probe = local;
	for _ in 0..(6 * 60) {
		probe += 1.minute();
		if let Some(timestamp) = existing(probe) {
			return Some(timestamp);
		}
	}
	None
}

fn local_to_utc(zone: Option<Tz>, local: DateTime) -> Option<Timestamp> {
	resolve_wall_time(&zone.unwrap_or_else(Tz::system), local)
}

/// How long until the reminder is due again: the next occurrence of
/// HH:MM in the active zone (tomorrow's if today's already passed).
/// Tomorrow is resolved on tomorrow's calendar date in that zone, so a
/// DST shift between the days cannot bend the wall-clock time. The
/// pure instant computation is split out for tests.
fn until_next_due(zone: Option<Tz>, now: Timestamp, hour: u32, minute: u32) -> Duration {
	let today_wall =
		wall_clock(zone.clone(), &now)
			.date()
			.at(hour.min(23) as i8, minute.min(59) as i8, 0, 0);
	let today_due = local_to_utc(zone.clone(), today_wall);
	// tomorrow's wall-clock time; computed eagerly, resolution is cheap
	let tomorrow_due = local_to_utc(zone, today_wall + 1.day());
	let next = match (today_due, tomorrow_due) {
		(Some(today), _) if today > now => today,
		(_, Some(tomorrow)) => tomorrow,
		// pathological zones where neither resolves: keep the old
		// 24h-later behavior so the loop always has a deadline
		_ => now + 24.hours(),
	};
	Duration::try_from(next.duration_since(now)).unwrap_or(MAX_SLEEP)
}

fn parse_time(time: &str) -> (u32, u32) {
	// Anything invalid falls back to the same default a fresh install
	// uses; the settings form only persists strict HH:MM values.
	crate::commands::settings::parse_hhmm(time).unwrap_or((9, 0))
}

#[cfg(test)]
mod tests {
	use super::{parse_time, until_next_due};
	use crate::commands::settings::parse_hhmm;
	use jiff::civil::{date, Time};
	use jiff::tz::TimeZone as Tz;
	use jiff::Timestamp;
	use std::time::Duration;

	/// A wall time in the runner's OS zone, as a UTC instant (the zone
	/// the previous OS-local behavior ran in).
	fn os_local_wall(y: i32, m: u32, d: i32, h: u32, min: u32) -> Timestamp {
		date(y as i16, m as i8, d as i8)
			.at(h as i8, min as i8, 0, 0)
			.to_zoned_datetime(Tz::system())
			.unwrap()
			.timestamp()
	}

	fn utc(y: i16, m: i8, d: i8, h: i8, min: i8) -> Timestamp {
		date(y, m, d)
			.at(h, min, 0, 0)
			.to_zoned_datetime(Tz::UTC)
			.unwrap()
			.timestamp()
	}

	/// The reminder loop and the settings form must agree on what a valid
	/// time looks like: parse_time accepts exactly what parse_hhmm (the
	/// form's validator) accepts, and falls back otherwise.
	#[test]
	fn parse_time_matches_valid_reminder_time() {
		let corpus = [
			"09:00", "9:00", "00:00", "23:59", "24:00", "12:5", "12:60", "", "noon", "12:00:00",
		];
		for raw in corpus {
			match parse_hhmm(raw) {
				Some(parsed) => assert_eq!(parse_time(raw), parsed, "divergence on {raw:?}"),
				None => assert_eq!(parse_time(raw), (9, 0), "divergence on {raw:?}"),
			}
		}
	}

	#[test]
	fn next_due_is_today_before_the_time_and_tomorrow_after() {
		// 08:00 with a 09:00 reminder -> due in an hour
		let morning = os_local_wall(2026, 9, 30, 8, 0);
		let until = until_next_due(None, morning, 9, 0);
		assert!(
			until >= Duration::from_secs(59 * 60) && until <= Duration::from_secs(61 * 60),
			"~1h until due, got {until:?}"
		);

		// 10:00 with a 09:00 reminder -> due tomorrow 09:00 (23h)
		let after = os_local_wall(2026, 9, 30, 10, 0);
		let until = until_next_due(None, after, 9, 0);
		assert!(
			until >= Duration::from_secs(23 * 3600 - 60)
				&& until <= Duration::from_secs(23 * 3600 + 60),
			"~23h until tomorrow's reminder, got {until:?}"
		);

		// exactly on the minute counts as due already (>= comparison)
		let exact = os_local_wall(2026, 9, 30, 9, 0);
		let until = until_next_due(None, exact, 9, 0);
		assert_eq!(until.as_secs(), 24 * 3600, "due now -> tomorrow");
	}

	#[test]
	fn next_due_runs_in_the_stored_zone_not_the_os_zone() {
		// 2026-09-30 20:00 UTC is 2026-10-01 05:00 in Tokyo (UTC+9):
		// a 09:00 Tokyo reminder is due today-in-Tokyo at 09:00 JST
		// (= 00:00 UTC), four hours away. Under the OS zone of a
		// western runner it would be ~17h away instead.
		let tokyo = Some(Tz::get("Asia/Tokyo").unwrap());
		let now = utc(2026, 9, 30, 20, 0);
		assert_eq!(until_next_due(tokyo, now, 9, 0).as_secs(), 4 * 3600);
		// the same instant under a UTC-4 zone: 16:00 local, due tomorrow
		// 09:00 local = 13:00 UTC, 17h away
		let ny = Some(Tz::get("America/New_York").unwrap());
		assert_eq!(until_next_due(ny, now, 9, 0).as_secs(), 17 * 3600);
	}

	#[test]
	fn next_due_in_a_gap_time_fires_at_the_earliest_instant_after_the_gap() {
		// America/New_York springs forward on 2027-03-14: 02:00 jumps to
		// 03:00, so a 02:30 reminder time does not exist. At 01:00 EST
		// (= 06:00 UTC) the next due instant is 03:00 EDT (= 07:00 UTC):
		// one real hour later, never skipped to the next day.
		let ny = Some(Tz::get("America/New_York").unwrap());
		let now = utc(2027, 3, 14, 6, 0);
		let until = until_next_due(ny, now, 2, 30);
		assert_eq!(
			until.as_secs(),
			3600,
			"gap -> earliest instant after the gap"
		);
	}

	#[test]
	fn next_due_in_a_fold_time_fires_once_at_the_earliest_instant() {
		// America/New_York falls back on 2027-11-07: 02:00 jumps back to
		// 01:00, so 01:30 happens twice (01:30 EDT and 01:30 EST). At
		// 00:30 EDT (= 04:30 UTC) the next due instant is the FIRST
		// 01:30 (EDT, = 05:30 UTC): one hour away, one instant only -
		// the once-per-day bookkeeping keeps it from firing twice.
		let ny = Some(Tz::get("America/New_York").unwrap());
		let now = utc(2027, 11, 7, 4, 30);
		let until = until_next_due(ny, now, 1, 30);
		assert_eq!(
			until.as_secs(),
			3600,
			"fold -> earliest of the two instants"
		);
	}

	#[test]
	fn enabling_after_the_time_marks_today_handled() {
		let at = |h: i8, m: i8| date(2026, 9, 30).at(h, m, 0, 0);
		// enabling at 15:00 with a 09:00 time: today is already done
		assert_eq!(
			super::decide_initial_last_fired(at(15, 0), 9, 0).as_deref(),
			Some("2026-09-30")
		);
		// exactly on the minute counts as passed too (>= is due)
		assert_eq!(
			super::decide_initial_last_fired(at(9, 0), 9, 0).as_deref(),
			Some("2026-09-30")
		);
		// enabling before the time: the natural schedule stands
		assert_eq!(super::decide_initial_last_fired(at(8, 59), 9, 0), None);
		assert_eq!(super::decide_initial_last_fired(at(0, 0), 23, 59), None);
	}

	#[test]
	fn the_reminder_is_due_from_its_minute_on() {
		let at = |h: i8, m: i8, s: i8| Time::new(h, m, s, 0).unwrap();
		for (now, hour, minute, due) in [
			(at(8, 59, 59), 9, 0, false),
			(at(9, 0, 0), 9, 0, true),
			(at(9, 0, 59), 9, 0, true),
			(at(9, 29, 0), 9, 30, false),
			(at(10, 0, 0), 9, 30, true),
			// a later hour wins even with a smaller minute
			(at(10, 5, 0), 9, 30, true),
			(at(8, 45, 0), 9, 30, false),
			(at(0, 0, 0), 0, 0, true),
			(at(23, 58, 0), 23, 59, false),
			(at(23, 59, 0), 23, 59, true),
		] {
			assert_eq!(
				super::is_due(now, hour, minute),
				due,
				"{now} vs {hour:02}:{minute:02}"
			);
		}
	}

	#[tokio::test]
	async fn a_change_during_a_tick_still_wakes_the_next_wait() {
		// the loop is busy in tick() (not waiting) when the settings
		// change; its next wait must return right away instead of
		// sleeping until the old deadline
		super::notify_settings_changed();
		let woke = tokio::time::timeout(
			Duration::from_millis(200),
			super::REMINDER_SETTINGS_CHANGED.notified(),
		)
		.await;
		assert!(woke.is_ok(), "the wake-up was lost");
	}

	#[test]
	fn a_failed_send_is_retried_a_bounded_number_of_times_per_day() {
		let mut attempts = (String::new(), 0);
		// the first failures leave the day open for another try
		for _ in 1..super::MAX_SEND_ATTEMPTS {
			assert!(super::retry_after_failed_send(&mut attempts, "2026-09-30"));
		}
		// the last one gives up, so the day is recorded and the loop
		// stops re-sending into a backend that keeps refusing
		assert!(!super::retry_after_failed_send(&mut attempts, "2026-09-30"));
		// a new day starts over
		assert!(super::retry_after_failed_send(&mut attempts, "2026-10-01"));
		assert_eq!(attempts, ("2026-10-01".to_string(), 1));
		// the retry must come back before the loop's idle cap
		assert!(super::SEND_RETRY_DELAY < super::MAX_SLEEP);
	}

	#[test]
	fn raw_next_due_is_never_capped() {
		// 23h59m until tomorrow's reminder is returned uncapped; the
		// loop applies its own 15-minute cap on top
		let late = os_local_wall(2026, 9, 30, 23, 59);
		assert_eq!(until_next_due(None, late, 23, 58).as_secs(), 24 * 3600 - 60);
	}
}
