//! `run-loop`: round-robin `run_once` turns over every catalog, forever.
//!
//! One turn at a time, so at most one model call is in flight. Laps with no
//! work back off; a busy provider or a refused credential ends the lap; a
//! catalog whose journal is unusable, or whose run stays unfinished for
//! `FAILED_TURNS` turns in a row, is set aside until the process restarts.

use std::{
    collections::{HashMap, HashSet},
    future::Future,
    time::Duration,
};

use tokio_util::sync::CancellationToken;

use super::{
    client::DirectoryEntry, config::LoopSettings, error::RunnerError, loop_state::JournalScan,
    types::RunSummary,
};

/// Turn reasons (`reason_code` of `Config` and `Contract`) that stop the
/// loop, whether the turn returned them as `Err` or inside its summary.
const FATAL_REASONS: [&str; 2] = ["config", "contract"];

/// Tracing target of the loop's one line per turn and per lap. The CLI's
/// fixed filter lets it through; its fields are catalog ids, counts and fixed
/// codes. The lap line (message `lap`) carries `catalogs` (turns taken),
/// `skipped` (suspended or unavailable), `worked`, `failed`, `idle`,
/// `set_aside` (total so far), `ended` and `sleep_seconds` (0 when the next lap
/// starts at once). `ended` is `complete`, `global` or `listing` for a lap that
/// finished, and `cancelled` or `fatal` for one cut short by a signal or by an
/// error that stops the loop; those two log the lap's counts so far.
pub const LOOP_LOG_TARGET: &str = "okf_maintenance::loop";

/// What the loop needs from the outside world.
pub trait Turns {
    /// Every catalog the key reaches, sorted by id.
    fn catalogs(&mut self) -> impl Future<Output = Result<Vec<DirectoryEntry>, RunnerError>>;
    /// Unfinished and damaged per-catalog journals: a full scan, once per lap.
    fn journals(&self) -> Result<JournalScan, RunnerError>;
    /// Whether one catalog's journal is unfinished, after its turn.
    fn unfinished(&self, catalog: &str) -> Result<bool, RunnerError>;
    /// One `run_once` for `catalog`, with its own journal and connection.
    fn turn(
        &mut self,
        catalog: &str,
        cancel: CancellationToken,
    ) -> impl Future<Output = Result<RunSummary, RunnerError>>;
    /// The last catalog served.
    fn cursor(&self) -> Result<Option<String>, RunnerError>;
    /// Record the last catalog served.
    fn set_cursor(&mut self, catalog: &str) -> Result<(), RunnerError>;
}

/// Failed turns in a row after which a catalog is set aside.
const FAILED_TURNS: u32 = 3;

// How one turn ended, for the loop's bookkeeping.
#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    // The run closed, or met its invocation limit, during this turn.
    Worked,
    // Nothing to do for this catalog right now.
    Idle,
    // Affects every catalog: end the lap.
    Global,
    // This catalog's run is still unfinished: retry on a later lap, and set
    // the catalog aside after FAILED_TURNS of these in a row.
    Failed,
    // This catalog's journal is unusable: skip it for the rest of the process.
    SetAside,
}

// Judged only by how this turn ended. `run_id` and `invocations` are never
// progress: a recovered run carries both from earlier turns, so a refused
// recovery would otherwise look like work on every lap.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate: a pure check called per item"
    )
)]
fn verdict(result: &Result<RunSummary, RunnerError>) -> Verdict {
    match result {
        Ok(summary) => match summary.reason.as_str() {
            // Provisional: `run_loop` downgrades it to `Failed` when the
            // catalog's journal is still unfinished after the turn.
            "completed" | "budget" => Verdict::Worked,
            "empty" => Verdict::Idle,
            // Owners turned maintenance off before anything was claimed.
            // With a run already open, the run is stranded: a failure.
            "maintenance_off" if summary.run_id.is_none() => Verdict::Idle,
            "provider_busy" | "transport" => Verdict::Global,
            // permission, lease_lost, unknown_accounting, child, ...: the run is
            // left unfinished for a later recovery. (A run deadline reports as
            // `budget`.)
            _ => Verdict::Failed,
        },
        // Lock held by another process for this catalog: try again next lap.
        Err(RunnerError::Busy) => Verdict::Idle,
        Err(RunnerError::Transport | RunnerError::ProviderBusy) => Verdict::Global,
        Err(RunnerError::Journal | RunnerError::Io) => Verdict::SetAside,
        Err(_) => Verdict::Failed,
    }
}

/// Run until `cancel` fires. Returns `Ok` on cancellation.
///
/// # Errors
/// `Config` when a turn ends with reason `config` or `contract` (as `Err` or
/// inside its summary), or the catalog listing fails with `Config` or
/// `Contract`: the configuration or the server contract is wrong, so looping
/// cannot help.
#[tracing::instrument(level = "debug", skip_all)]
pub async fn run_loop(
    settings: &LoopSettings,
    turns: &mut impl Turns,
    cancel: CancellationToken,
) -> Result<(), RunnerError> {
    let min = Duration::from_secs(settings.idle_min_seconds);
    let max = Duration::from_secs(settings.idle_max_seconds);
    let mut idle_sleep = min;
    let mut set_aside: HashSet<String> = HashSet::new();
    let mut failures: HashMap<String, u32> = HashMap::new();
    while !cancel.is_cancelled() {
        // Discovery makes up to 100 listing calls and touches no journal, so
        // a signal drops it at once rather than waiting out the listing.
        let mut lap = LapCounts::default();
        let listing = tokio::select! {
            _ = cancel.cancelled() => {
                lap.log(set_aside.len(), 0, "cancelled");
                return Ok(());
            }
            listing = lap_order(turns, &set_aside) => listing,
        };
        let (order, mut global) = match listing {
            Ok((order, skipped)) => {
                lap.skipped = skipped;
                (order, false)
            }
            Err(RunnerError::Config | RunnerError::Contract) => {
                lap.log(set_aside.len(), 0, "fatal");
                return Err(RunnerError::Config);
            }
            Err(error) => {
                tracing::warn!(target: LOOP_LOG_TARGET, reason = super::supervisor::reason_code(error), "catalog listing failed");
                lap.ended = Some("listing");
                (Vec::new(), true)
            }
        };
        let mut worked = false;
        for catalog in order {
            if cancel.is_cancelled() {
                lap.log(set_aside.len(), 0, "cancelled");
                return Ok(());
            }
            let result = turns.turn(&catalog, cancel.child_token()).await;
            if let Err(RunnerError::Cancelled) = result {
                lap.log(set_aside.len(), 0, "cancelled");
                return Ok(());
            }
            let reason = match &result {
                Ok(summary) => summary.reason.clone(),
                Err(error) => super::supervisor::reason_code(*error).to_owned(),
            };
            tracing::info!(target: LOOP_LOG_TARGET, %catalog, %reason, "turn");
            // Judged by reason, not by `Err`: `run_once` hands most runtime
            // failures back as `Ok(summary)` with `reason` set to the error's
            // code, so a malformed server response mid-turn arrives as
            // `Ok(RunSummary { reason: "contract", .. })`. Either way it is
            // the configuration or the server contract, and looping over the
            // other catalogs cannot help.
            if FATAL_REASONS.contains(&reason.as_str()) {
                lap.catalogs += 1;
                lap.log(set_aside.len(), 0, "fatal");
                return Err(RunnerError::Config);
            }
            if let Err(error) = turns.set_cursor(&catalog) {
                lap.catalogs += 1;
                lap.log(set_aside.len(), 0, "fatal");
                return Err(error);
            }
            let mut verdict = verdict(&result);
            // The reason alone cannot show the run finished: `summary` prefers
            // the journal's first stop cause, so a budget-stopped run whose
            // close failed keeps reporting "budget" on every later recovery.
            // Work counts only when the journal is no longer unfinished; a
            // read that fails counts as unfinished. One journal read, not a
            // scan, so a lap stays linear in the number of catalogs.
            if verdict == Verdict::Worked && turns.unfinished(&catalog).unwrap_or(true) {
                verdict = Verdict::Failed;
            }
            if verdict != Verdict::Failed {
                failures.remove(&catalog);
            }
            lap.catalogs += 1;
            match verdict {
                Verdict::Worked => {
                    worked = true;
                    lap.worked += 1;
                }
                Verdict::Idle => lap.idle += 1,
                Verdict::Failed => {
                    lap.failed += 1;
                    // A failed turn is not work, so the lap still backs off.
                    let count = failures.entry(catalog.clone()).or_insert(0);
                    *count += 1;
                    if *count >= FAILED_TURNS {
                        failures.remove(&catalog);
                        set_aside.insert(catalog);
                    }
                }
                Verdict::SetAside => {
                    lap.failed += 1;
                    set_aside.insert(catalog);
                }
                Verdict::Global => {
                    global = true;
                    lap.ended = Some("global");
                    break;
                }
            }
        }
        // A signal during the lap's last turn can come back as an `Ok` summary
        // (reason "cancelled"), not `Err(Cancelled)`, so the lap would look
        // finished and log a sleep that never happens. Every way out of the
        // turn loop (all turns done, a global stop, a failed listing) passes
        // here, so one check covers them.
        if cancel.is_cancelled() {
            lap.log(set_aside.len(), 0, "cancelled");
            return Ok(());
        }
        // Any lap with work resets the delay, even one that ends globally
        // (a catalog completed, then the provider was busy for the next).
        if worked {
            idle_sleep = min;
        }
        let sleeps = !worked || global;
        lap.log(
            set_aside.len(),
            if sleeps { idle_sleep.as_secs() } else { 0 },
            lap.ended.unwrap_or("complete"),
        );
        if !sleeps {
            continue;
        }
        tokio::select! {
            _ = cancel.cancelled() => return Ok(()),
            _ = tokio::time::sleep(idle_sleep) => {}
        }
        idle_sleep = (idle_sleep * 2).min(max);
    }
    Ok(())
}

// One lap's counts, for its single log line.
#[derive(Default)]
struct LapCounts {
    catalogs: usize,
    skipped: usize,
    worked: usize,
    failed: usize,
    idle: usize,
    // None means every catalog was visited: "complete".
    ended: Option<&'static str>,
}

impl LapCounts {
    // The lap's one line: counts and fixed codes only, never a catalog name.
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "emits one log line: a span would record nothing new"
        )
    )]
    fn log(&self, set_aside: usize, sleep_seconds: u64, ended: &'static str) {
        tracing::info!(
            target: LOOP_LOG_TARGET,
            catalogs = self.catalogs,
            skipped = self.skipped,
            worked = self.worked,
            failed = self.failed,
            idle = self.idle,
            set_aside,
            ended,
            sleep_seconds,
            "lap"
        );
    }
}

// Unfinished journals first (listed or not), then the listed catalogs
// starting after the cursor. Set-aside catalogs, and catalogs that this
// listing shows suspended or with their store unavailable, are left out, even
// with an unfinished journal: the server would refuse the recovery, and three
// refusals would set the catalog aside until restart. They are tried again on
// the first lap whose listing shows them active.
#[tracing::instrument(level = "trace", skip_all)]
async fn lap_order(
    turns: &mut impl Turns,
    set_aside: &HashSet<String>,
) -> Result<(Vec<String>, usize), RunnerError> {
    let directory = turns.catalogs().await?;
    let skipped: HashSet<String> = directory
        .iter()
        .filter(|entry| entry.suspended || entry.unavailable)
        .map(|entry| entry.name.clone())
        .collect();
    let listed: Vec<String> = directory
        .into_iter()
        .filter(|entry| !entry.suspended && !entry.unavailable)
        .map(|entry| entry.name)
        .collect();
    let cursor = turns.cursor()?;
    // Index of the first catalog sorting after the cursor (wraps to 0).
    let start = cursor.map_or(0, |c| {
        listed.partition_point(|name| name.as_str() <= c.as_str())
    });
    let rotated = listed[start..].iter().chain(&listed[..start]).cloned();
    let journals = turns.journals()?;
    if journals.damaged > 0 {
        tracing::warn!(target: LOOP_LOG_TARGET, damaged = journals.damaged, "damaged journals left untouched");
    }
    // `order` keeps the sequence; `seen` answers "already queued?" in O(1), so
    // the whole pass is O(N) however many catalogs the directory lists (a
    // `Vec::contains` here would make it quadratic).
    let mut order: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    for catalog in journals.unresolved.into_iter().chain(rotated) {
        if !set_aside.contains(&catalog)
            && !skipped.contains(&catalog)
            && seen.insert(catalog.clone())
        {
            order.push(catalog);
        }
    }
    Ok((order, skipped.len()))
}

#[cfg(test)]
#[path = "runloop_tests.rs"]
mod tests;
