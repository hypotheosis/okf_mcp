use std::{
    collections::VecDeque,
    sync::{Arc, Mutex},
    time::Duration,
};

use tokio_util::sync::CancellationToken;

use super::*;
use crate::investigator::{
    client::DirectoryEntry, config::LoopSettings, error::RunnerError, loop_state::JournalScan,
    types::RunSummary,
};

fn summary(reason: &str, run: bool) -> RunSummary {
    RunSummary {
        run_id: run.then(|| "run".into()),
        reported: u32::from(run),
        inconclusive: 0,
        failed: 0,
        skipped: 0,
        invocations: u32::from(run),
        accounting_known: true,
        reason: reason.into(),
    }
}

#[derive(Default)]
struct Fake {
    listed: Vec<DirectoryEntry>,
    unresolved: Vec<String>,
    damaged: usize,
    // Scripted results per catalog; an empty script means "no work".
    results: std::collections::HashMap<String, VecDeque<Result<RunSummary, RunnerError>>>,
    turns: Arc<Mutex<Vec<String>>>,
    cursor: Option<String>,
    cancel_after: Option<usize>,
    cancel: CancellationToken,
    // The directory call never returns (a hung server).
    hang_listing: bool,
    // Scripted listing results, taken first; once empty, `listed` is returned.
    listings: VecDeque<Result<Vec<DirectoryEntry>, RunnerError>>,
    // After this many turns, every listed catalog becomes unsuspended.
    unsuspend_after: Option<usize>,
    // Catalogs whose journal stays unfinished after each of their turns.
    stuck: Vec<String>,
    // When each turn started (paused clock).
    times: Arc<Mutex<Vec<tokio::time::Instant>>>,
    // How many full journal scans the loop asked for.
    scans: std::cell::Cell<usize>,
}

impl Turns for Fake {
    async fn catalogs(&mut self) -> Result<Vec<DirectoryEntry>, RunnerError> {
        if self.hang_listing {
            std::future::pending::<()>().await;
        }
        self.listings
            .pop_front()
            .unwrap_or_else(|| Ok(self.listed.clone()))
    }
    fn journals(&self) -> Result<JournalScan, RunnerError> {
        self.scans.set(self.scans.get() + 1);
        Ok(JournalScan {
            unresolved: self.unresolved.clone(),
            damaged: self.damaged,
        })
    }
    fn unfinished(&self, catalog: &str) -> Result<bool, RunnerError> {
        Ok(self.unresolved.iter().any(|c| c == catalog))
    }
    async fn turn(
        &mut self,
        catalog: &str,
        _: CancellationToken,
    ) -> Result<RunSummary, RunnerError> {
        let mut turns = self.turns.lock().unwrap();
        turns.push(catalog.to_owned());
        if self.cancel_after == Some(turns.len()) {
            self.cancel.cancel();
        }
        if self.unsuspend_after == Some(turns.len()) {
            self.listed
                .iter_mut()
                .for_each(|entry| entry.suspended = false);
        }
        self.times.lock().unwrap().push(tokio::time::Instant::now());
        if !self.stuck.contains(&catalog.to_owned()) {
            self.unresolved.retain(|c| c != catalog);
        }
        self.results
            .get_mut(catalog)
            .and_then(VecDeque::pop_front)
            .unwrap_or_else(|| Ok(summary("empty", false)))
    }
    fn cursor(&self) -> Result<Option<String>, RunnerError> {
        Ok(self.cursor.clone())
    }
    fn set_cursor(&mut self, catalog: &str) -> Result<(), RunnerError> {
        self.cursor = Some(catalog.into());
        Ok(())
    }
}

fn entry(name: &str, suspended: bool) -> DirectoryEntry {
    DirectoryEntry {
        name: name.into(),
        suspended,
        unavailable: false,
    }
}
fn down(name: &str) -> DirectoryEntry {
    DirectoryEntry {
        name: name.into(),
        suspended: false,
        unavailable: true,
    }
}
fn settings() -> LoopSettings {
    LoopSettings {
        idle_min_seconds: 60,
        idle_max_seconds: 240,
    }
}

#[tokio::test(start_paused = true)]
async fn goes_round_robin_after_the_cursor_and_skips_suspended() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![
            entry("a", false),
            entry("b", true),
            entry("c", false),
            entry("d", false),
        ],
        cursor: Some("c".into()),
        cancel_after: Some(6),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    assert_eq!(*fake.turns.lock().unwrap(), ["d", "a", "c", "d", "a", "c"]);
    assert_eq!(fake.cursor.as_deref(), Some("c"));
}

#[tokio::test(start_paused = true)]
async fn unresolved_journals_go_first_even_when_unlisted() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false)],
        unresolved: vec!["b".into(), "gone".into()],
        cancel_after: Some(3),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    assert_eq!(*fake.turns.lock().unwrap(), ["b", "gone", "a"]);
}

#[tokio::test(start_paused = true)]
async fn an_unavailable_store_is_skipped_for_the_lap_even_with_an_unfinished_journal() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), down("b")],
        unresolved: vec!["b".into()],
        cancel_after: Some(2),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // "b" is neither turned nor set aside: it is tried again once listed.
    assert_eq!(*fake.turns.lock().unwrap(), ["a", "a"]);
}

#[tokio::test(start_paused = true)]
async fn a_suspended_catalog_with_an_unfinished_journal_waits_for_unsuspension() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", true)],
        unresolved: vec!["b".into()],
        unsuspend_after: Some(2),
        cancel_after: Some(4),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Two laps skip suspended "b" (no turn, so no failure toward set-aside);
    // once the listing shows it active, its journal goes first.
    assert_eq!(*fake.turns.lock().unwrap(), ["a", "a", "b", "a"]);
}

#[tokio::test(start_paused = true)]
async fn idle_laps_back_off_doubling_to_the_cap_and_reset_on_work() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    // Laps 1-4 idle, lap 5 works, lap 6 idle.
    fake.results.insert(
        "a".into(),
        VecDeque::from(vec![
            Ok(summary("empty", false)),
            Ok(summary("empty", false)),
            Ok(summary("empty", false)),
            Ok(summary("empty", false)),
            Ok(summary("completed", true)),
            Ok(summary("empty", false)),
        ]),
    );
    // Lap 7 only starts a turn (and cancels), so the sleep after lap 6 shows
    // whether the work in lap 5 reset the delay.
    fake.cancel_after = Some(7);
    let started = tokio::time::Instant::now();
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Sleeps after laps 1-4: 60 + 120 + 240 + 240 (capped); none after lap 5;
    // 60 after lap 6 (reset, not the capped 240).
    assert_eq!(started.elapsed(), Duration::from_secs(720));
}

#[tokio::test(start_paused = true)]
async fn work_then_a_busy_provider_in_one_lap_resets_the_backoff() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false)],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    // Laps 1 and 2 are idle (sleeps 60, 120; the next would be 240). In lap 3
    // "a" completes and "b" is busy, which ends the lap.
    fake.results.insert(
        "a".into(),
        VecDeque::from(vec![
            Ok(summary("empty", false)),
            Ok(summary("empty", false)),
            Ok(summary("completed", true)),
        ]),
    );
    fake.results.insert(
        "b".into(),
        VecDeque::from(vec![
            Ok(summary("empty", false)),
            Ok(summary("empty", false)),
            Ok(summary("provider_busy", true)),
        ]),
    );
    // Turns 1-6 are laps 1-3; turn 7 starts lap 4.
    fake.cancel_after = Some(7);
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    let times = fake.times.lock().unwrap();
    assert_eq!(times.len(), 7);
    assert_eq!(times[6] - times[5], Duration::from_secs(60));
}

#[tokio::test(start_paused = true)]
async fn a_journal_failure_sets_only_that_catalog_aside() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false)],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results
        .insert("a".into(), VecDeque::from(vec![Err(RunnerError::Journal)]));
    fake.cancel_after = Some(4);
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    assert_eq!(*fake.turns.lock().unwrap(), ["a", "b", "b", "b"]);
}

#[tokio::test(start_paused = true)]
async fn a_busy_provider_ends_the_lap_and_backs_off() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false)],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results.insert(
        "a".into(),
        VecDeque::from(vec![Ok(summary("provider_busy", true))]),
    );
    fake.cancel_after = Some(2);
    let started = tokio::time::Instant::now();
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // "b" is not tried in the busy lap; the next lap starts after the backoff.
    assert_eq!(*fake.turns.lock().unwrap(), ["a", "b"]);
    assert_eq!(started.elapsed(), Duration::from_secs(60));
}

#[tokio::test(start_paused = true)]
async fn a_lap_of_set_aside_catalogs_is_idle() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results
        .insert("a".into(), VecDeque::from(vec![Err(RunnerError::Journal)]));
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1_000)).await;
        stopper.cancel()
    });
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // One turn, then only idle laps: no busy spin.
    assert_eq!(fake.turns.lock().unwrap().len(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_damaged_journal_never_stops_healthy_catalogs() {
    // "a" has the damaged journal: the scan counts it and its own turn fails
    // on the journal, as JournalStore would. "b" keeps getting turns.
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false)],
        damaged: 1,
        cancel_after: Some(3),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results
        .insert("a".into(), VecDeque::from(vec![Err(RunnerError::Journal)]));
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    assert_eq!(*fake.turns.lock().unwrap(), ["a", "b", "b"]);
}

#[tokio::test(start_paused = true)]
async fn a_refused_recovery_is_not_progress_and_is_set_aside_after_three_turns() {
    // An unfinished run whose catalog now refuses access: every turn returns
    // the old run id and invocation count with reason "permission".
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        unresolved: vec![],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results.insert(
        "a".into(),
        VecDeque::from(vec![
            Ok(summary("permission", true)),
            Ok(summary("permission", true)),
            Ok(summary("permission", true)),
        ]),
    );
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(10_000)).await;
        stopper.cancel()
    });
    let started = tokio::time::Instant::now();
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Three turns, each followed by a backoff (60, 120, 240), never an
    // immediate retry; then the catalog is set aside and only idle laps remain.
    assert_eq!(fake.turns.lock().unwrap().len(), 3);
    assert_eq!(started.elapsed(), Duration::from_secs(10_000));
}

#[tokio::test(start_paused = true)]
async fn a_budget_summary_with_an_unfinished_journal_is_not_progress() {
    // A budget-stopped run whose close failed: every recovery reports the
    // stored stop reason "budget", but the journal stays unfinished.
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        unresolved: vec!["a".into()],
        stuck: vec!["a".into()],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results.insert(
        "a".into(),
        VecDeque::from(vec![
            Ok(summary("budget", true)),
            Ok(summary("budget", true)),
            Ok(summary("budget", true)),
        ]),
    );
    let stopper = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(10_000)).await;
        stopper.cancel()
    });
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Three turns spaced by the backoff (60 s, then 120 s), never an
    // immediate retry; then "a" is set aside and is not turned again.
    let times = fake.times.lock().unwrap();
    assert_eq!(times.len(), 3);
    assert_eq!(times[1] - times[0], Duration::from_secs(60));
    assert_eq!(times[2] - times[1], Duration::from_secs(120));
}

#[tokio::test(start_paused = true)]
async fn a_lap_of_working_catalogs_scans_the_journals_once() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false), entry("c", false)],
        cancel_after: Some(3),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    for name in ["a", "b", "c"] {
        fake.results.insert(
            name.into(),
            VecDeque::from(vec![Ok(summary("completed", true))]),
        );
    }
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Three completed turns in one lap: one scan (lap order), and the
    // after-turn checks use the per-catalog read.
    assert_eq!(fake.turns.lock().unwrap().len(), 3);
    assert_eq!(fake.scans.get(), 1);
}

#[tokio::test(start_paused = true)]
async fn a_budget_summary_with_a_finished_journal_is_progress() {
    // The same reason with the journal closed: work, so no backoff.
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        cancel: cancel.clone(),
        cancel_after: Some(2),
        ..Fake::default()
    };
    fake.results.insert(
        "a".into(),
        VecDeque::from(vec![Ok(summary("budget", true))]),
    );
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    let times = fake.times.lock().unwrap();
    assert_eq!(times[1] - times[0], Duration::ZERO);
}

#[tokio::test(start_paused = true)]
async fn a_failed_turn_between_successes_does_not_count_toward_set_aside() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results.insert(
        "a".into(),
        VecDeque::from(vec![
            Ok(summary("permission", true)),
            Ok(summary("permission", true)),
            Ok(summary("completed", true)),
            Ok(summary("permission", true)),
            Ok(summary("permission", true)),
        ]),
    );
    fake.cancel_after = Some(6);
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // The success resets the count, so "a" is still served on turn 6.
    assert_eq!(fake.turns.lock().unwrap().len(), 6);
}

#[tokio::test(start_paused = true)]
async fn a_signal_during_catalog_discovery_stops_the_loop_at_once() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        hang_listing: true,
        ..Fake::default()
    };
    let signal = cancel.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        signal.cancel();
    });
    let started = tokio::time::Instant::now();
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    assert_eq!(started.elapsed(), Duration::from_secs(1));
    assert!(fake.turns.lock().unwrap().is_empty());
}

#[tokio::test(start_paused = true)]
async fn configuration_errors_stop_the_loop() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results
        .insert("a".into(), VecDeque::from(vec![Err(RunnerError::Config)]));
    assert_eq!(
        run_loop(&settings(), &mut fake, cancel).await,
        Err(RunnerError::Config)
    );
}

#[tokio::test(start_paused = true)]
async fn a_contract_failure_reported_in_the_summary_stops_the_loop() {
    // `run_once` reports a malformed server response mid-turn as a summary
    // whose reason is "contract", not as `Err(Contract)`.
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false)],
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results.insert(
        "a".into(),
        VecDeque::from(vec![Ok(summary("contract", true))]),
    );
    assert_eq!(
        run_loop(&settings(), &mut fake, cancel).await,
        Err(RunnerError::Config)
    );
    // The loop stopped at once rather than moving on to "b".
    assert_eq!(*fake.turns.lock().unwrap(), ["a"]);
}

#[tokio::test(start_paused = true)]
async fn a_config_or_contract_listing_failure_stops_the_loop() {
    for error in [RunnerError::Config, RunnerError::Contract] {
        let cancel = CancellationToken::new();
        let mut fake = Fake {
            listed: vec![entry("a", false)],
            listings: VecDeque::from(vec![Err(error)]),
            cancel: cancel.clone(),
            ..Fake::default()
        };
        let result = run_loop(&settings(), &mut fake, cancel).await;
        assert_eq!(result, Err(RunnerError::Config), "{error:?}");
        assert!(fake.turns.lock().unwrap().is_empty(), "{error:?}");
    }
}

#[tokio::test(start_paused = true)]
async fn a_transient_listing_failure_backs_off_and_retries_without_turns() {
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        // Two failed listings, then the real one.
        listings: VecDeque::from(vec![Err(RunnerError::Transport), Err(RunnerError::Io)]),
        cancel_after: Some(1),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    let started = tokio::time::Instant::now();
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // No turn runs while listing fails; the sleeps double (60, then 120) and
    // the first turn starts after both.
    let times = fake.times.lock().unwrap();
    assert_eq!(times.len(), 1);
    assert_eq!(times[0] - started, Duration::from_secs(180));
}

#[tokio::test(start_paused = true)]
async fn a_transport_result_from_a_turn_ends_the_lap_in_either_form() {
    let cases: [Result<RunSummary, RunnerError>; 2] =
        [Err(RunnerError::Transport), Ok(summary("transport", true))];
    for case in cases {
        let cancel = CancellationToken::new();
        let mut fake = Fake {
            listed: vec![entry("a", false), entry("b", false)],
            cancel_after: Some(2),
            cancel: cancel.clone(),
            ..Fake::default()
        };
        fake.results
            .insert("a".into(), VecDeque::from(vec![case.clone()]));
        let started = tokio::time::Instant::now();
        run_loop(&settings(), &mut fake, cancel).await.unwrap();
        // "b" is not served in the failed lap: it runs only after the backoff.
        assert_eq!(*fake.turns.lock().unwrap(), ["a", "b"]);
        assert_eq!(started.elapsed(), Duration::from_secs(60));
    }
}

#[tokio::test(start_paused = true)]
async fn lap_order_deduplicates_without_a_quadratic_scan() {
    // A catalog both unfinished and listed is queued once, and a large listing
    // still gives exactly one turn per catalog, in order (the lap order's
    // membership check is a set, so building it is linear).
    let names: Vec<String> = (0..2_000).map(|n| format!("c{n:05}")).collect();
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: names.iter().map(|name| entry(name, false)).collect(),
        unresolved: vec![names[7].clone(), names[1_999].clone()],
        cancel_after: Some(2_000),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    let turns = fake.turns.lock().unwrap();
    assert_eq!(turns.len(), 2_000);
    assert_eq!(turns[..2], [names[7].clone(), names[1_999].clone()]);
    assert_eq!(
        turns.iter().collect::<std::collections::HashSet<_>>().len(),
        2_000
    );
}

#[derive(Clone, Default)]
struct Captured(Arc<Mutex<Vec<u8>>>);
impl std::io::Write for Captured {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}
impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Captured {
    type Writer = Captured;
    fn make_writer(&'a self) -> Captured {
        self.clone()
    }
}

#[tokio::test(start_paused = true)]
async fn each_lap_and_each_turn_logs_exactly_one_line_with_fixed_codes() {
    // Arrange: lap 1 works on "a" and idles "c" ("b" is suspended); lap 2 is
    // idle for both; lap 3 starts a turn and is cancelled.
    let logs = Captured::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish(),
    );
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", true), entry("c", false)],
        cancel_after: Some(5),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results.insert(
        "a".into(),
        VecDeque::from(vec![Ok(summary("completed", true))]),
    );
    // Act
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Assert
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let laps: Vec<&str> = text.lines().filter(|l| l.contains("loop: lap ")).collect();
    let turns = text.lines().filter(|l| l.contains("loop: turn ")).count();
    assert_eq!(turns, 5, "{text}");
    // Lap 3 is cut short by the cancellation after its first turn.
    assert_eq!(laps.len(), 3, "{text}");
    assert!(laps[2].contains("ended=\"cancelled\"") && laps[2].contains("catalogs=1"));
    assert!(laps[2].contains("sleep_seconds=0"), "{}", laps[2]);
    for field in [
        "catalogs=2",
        "skipped=1",
        "worked=1",
        "idle=1",
        "failed=0",
        "set_aside=0",
    ] {
        assert!(laps[0].contains(field), "{field}: {}", laps[0]);
    }
    assert!(laps[0].contains("ended=\"complete\"") && laps[0].contains("sleep_seconds=0"));
    for field in ["worked=0", "idle=2", "sleep_seconds=60"] {
        assert!(laps[1].contains(field), "{field}: {}", laps[1]);
    }
    assert!(
        !text.contains("idle\n") && !text.contains("catalogs set aside"),
        "{text}"
    );
}

#[tokio::test(start_paused = true)]
async fn a_failed_listing_logs_one_lap_line_with_its_ending() {
    // Arrange: the first listing fails transiently; lap 2 lists and cancels.
    let logs = Captured::default();
    let _guard = tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish(),
    );
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        listings: VecDeque::from(vec![Err(RunnerError::Transport)]),
        cancel_after: Some(1),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    // Act
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Assert
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    let laps: Vec<&str> = text.lines().filter(|l| l.contains("loop: lap ")).collect();
    // The loop then lists again and cancels in the first turn of lap 2.
    assert_eq!(laps.len(), 2, "{text}");
    assert!(laps[0].contains("ended=\"listing\"") && laps[0].contains("catalogs=0"));
    assert!(laps[0].contains("sleep_seconds=60"), "{}", laps[0]);
}

fn capture_logs(logs: &Captured) -> tracing::subscriber::DefaultGuard {
    tracing::subscriber::set_default(
        tracing_subscriber::fmt()
            .with_writer(logs.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::INFO)
            .finish(),
    )
}

fn lap_lines(logs: &Captured) -> Vec<String> {
    let text = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
    text.lines()
        .filter(|line| line.contains("loop: lap "))
        .map(str::to_owned)
        .collect()
}

#[tokio::test(start_paused = true)]
async fn a_worked_turn_then_a_fatal_turn_logs_the_lap_so_far_as_fatal() {
    // Arrange: "a" completes, then "b" reports a contract failure.
    let logs = Captured::default();
    let _guard = capture_logs(&logs);
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false)],
        ..Fake::default()
    };
    fake.results.insert(
        "a".into(),
        VecDeque::from(vec![Ok(summary("completed", true))]),
    );
    fake.results.insert(
        "b".into(),
        VecDeque::from(vec![Ok(summary("contract", false))]),
    );
    // Act
    let result = run_loop(&settings(), &mut fake, CancellationToken::new()).await;
    // Assert: the loop stops, with exactly one lap line carrying the counts.
    assert_eq!(result, Err(RunnerError::Config));
    let laps = lap_lines(&logs);
    assert_eq!(laps.len(), 1, "{laps:?}");
    for field in [
        "catalogs=2",
        "worked=1",
        "ended=\"fatal\"",
        "sleep_seconds=0",
    ] {
        assert!(laps[0].contains(field), "{field}: {}", laps[0]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_fatal_listing_logs_the_lap_as_fatal() {
    // Arrange
    let logs = Captured::default();
    let _guard = capture_logs(&logs);
    let mut fake = Fake {
        listings: VecDeque::from(vec![Err(RunnerError::Config)]),
        ..Fake::default()
    };
    // Act
    let result = run_loop(&settings(), &mut fake, CancellationToken::new()).await;
    // Assert
    assert_eq!(result, Err(RunnerError::Config));
    let laps = lap_lines(&logs);
    assert_eq!(laps.len(), 1, "{laps:?}");
    assert!(laps[0].contains("ended=\"fatal\"") && laps[0].contains("catalogs=0"));
}

#[tokio::test(start_paused = true)]
async fn cancellation_midway_through_a_lap_logs_the_lap_so_far_as_cancelled() {
    // Arrange: three catalogs; the signal arrives during the second turn.
    let logs = Captured::default();
    let _guard = capture_logs(&logs);
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false), entry("b", false), entry("c", false)],
        cancel_after: Some(2),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results.insert(
        "a".into(),
        VecDeque::from(vec![Ok(summary("completed", true))]),
    );
    // Act
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Assert: "c" never ran; one lap line with the two finished turns.
    assert_eq!(*fake.turns.lock().unwrap(), ["a", "b"]);
    let laps = lap_lines(&logs);
    assert_eq!(laps.len(), 1, "{laps:?}");
    for field in [
        "catalogs=2",
        "worked=1",
        "idle=1",
        "ended=\"cancelled\"",
        "sleep_seconds=0",
    ] {
        assert!(laps[0].contains(field), "{field}: {}", laps[0]);
    }
}

#[tokio::test(start_paused = true)]
async fn a_signal_in_the_last_turn_returned_as_a_summary_logs_the_lap_as_cancelled() {
    // Arrange: one catalog whose turn cancels the token and reports a
    // cancellation summary (what the supervisor returns), not `Err`.
    let logs = Captured::default();
    let _guard = capture_logs(&logs);
    let cancel = CancellationToken::new();
    let mut fake = Fake {
        listed: vec![entry("a", false)],
        cancel_after: Some(1),
        cancel: cancel.clone(),
        ..Fake::default()
    };
    fake.results.insert(
        "a".into(),
        VecDeque::from(vec![Ok(summary("cancelled", false))]),
    );
    let started = tokio::time::Instant::now();
    // Act
    run_loop(&settings(), &mut fake, cancel).await.unwrap();
    // Assert: one lap line, cancelled, no sleep logged or taken.
    let laps = lap_lines(&logs);
    assert_eq!(laps.len(), 1, "{laps:?}");
    assert!(laps[0].contains("ended=\"cancelled\"") && laps[0].contains("sleep_seconds=0"));
    assert!(laps[0].contains("catalogs=1"), "{}", laps[0]);
    assert_eq!(started.elapsed(), Duration::ZERO);
}
