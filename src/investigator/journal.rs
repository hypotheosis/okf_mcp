//! Private, locked persistence for exact mutation replay.
//!
//! A save error is fatal to the caller's current operation: in particular, a
//! directory-sync error can mean the complete new journal is already visible.
//! Reopen and recover; never infer that a failed save permits a fresh request.
//! This module stores no bearer credential and deliberately implements no Debug.
//!
//! ```compile_fail
//! use okf_mcp::investigator::{journal::Journal, types::Binding};
//! fn leak(state: &Journal) { println!("{state:?}"); }
//! ```

use serde::{Deserialize, Serialize};
use std::{collections::HashSet, path::Path};

use super::{
    collect::clean,
    contract,
    error::RunnerError,
    types::{AllowedTool, Binding, ModelUsage, Packet, Proposal, ToolRequest},
};
use crate::maintenance::types::{Lease, Receipt};

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Journal {
    pub schema_version: u32,
    pub binding: Binding,
    pub run_id: Option<String>,
    pub leases: Vec<Lease>,
    pub work: Vec<WorkState>,
    pub pending: Option<PendingMutation>,
    pub receipts: Vec<Receipt>,
    pub invocations: u32,
    pub reserved_microusd: u64,
    pub usage: ModelUsage,
    pub accounting_known: bool,
    /// First operational stop cause; independent of per-work accounting markers.
    #[serde(default)]
    pub stop_reason: Option<String>,
    pub terminal: bool,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingMutation {
    pub request_id: String,
    pub request: ToolRequest,
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Claimed,
    PacketReady,
    InvocationStarted,
    ProposalReady,
    SubmissionPending,
    Reported,
    Abandoned,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkState {
    pub work_id: String,
    pub phase: Phase,
    pub packet: Option<Packet>,
    pub proposal: Option<Proposal>,
    pub usage: Option<ModelUsage>,
    pub failure: Option<String>,
    /// Why the proposal was rejected, beside `failure: invalid_proposal`: a
    /// rendered `ProposalRejection` (indices and check names only). Optional,
    /// so journals written before it existed still load.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rejection: Option<String>,
}

impl Phase {
    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "per-element predicate: a pure check called per item"
        )
    )]
    fn permits(self, next: Self) -> bool {
        self == next
            || matches!(
                (self, next),
                (
                    Self::Claimed,
                    Self::PacketReady | Self::SubmissionPending | Self::Abandoned
                ) | (
                    Self::PacketReady,
                    Self::InvocationStarted | Self::SubmissionPending | Self::Abandoned
                ) | (
                    Self::InvocationStarted,
                    Self::ProposalReady | Self::SubmissionPending | Self::Abandoned
                ) | (
                    Self::ProposalReady,
                    Self::SubmissionPending | Self::Abandoned
                ) | (Self::SubmissionPending, Self::Reported | Self::Abandoned)
            )
    }
}

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
    )
)]
fn usage_totals(usage: &ModelUsage) -> [u64; 5] {
    [
        usage.input,
        usage.output,
        usage.cache_creation,
        usage.cache_read,
        usage.cost_microusd,
    ]
}

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate: a pure check called per item"
    )
)]
fn valid_failure(value: &str) -> bool {
    matches!(
        value,
        "config"
            | "permission"
            | "maintenance_off"
            | "contract"
            | "transport"
            | "lease_lost"
            | "budget"
            | "invalid_evidence"
            | "invalid_proposal"
            | "unknown_accounting"
            | "child"
            | "journal"
            | "cancelled"
            | "provider_http"
            | "provider_busy"
            | "truncated"
            | "provider_reply"
            | "io"
    )
}

/// Codes of a flat-rate model call that came back with an error: saved as
/// `ProposalReady` with zero usage and no proposal. A proposal rejected later
/// keeps its proposal, so it never relies on this.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate: a pure check called per item"
    )
)]
pub(super) fn failed_call(code: &str) -> bool {
    matches!(
        code,
        "provider_http"
            | "provider_busy"
            | "truncated"
            | "provider_reply"
            | "invalid_proposal"
            | "child"
    )
}

/// A rejection is short, single-line and secret-free, so it can go verbatim
/// into a Submit summary and a log line.
#[tracing::instrument(level = "trace", skip_all)]
fn valid_rejection(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && !value.chars().any(char::is_control)
        && clean(value).is_ok()
}

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate: a pure check called per item"
    )
)]
fn unresolved(work: &WorkState) -> bool {
    work.usage.is_none()
        && (work.phase == Phase::InvocationStarted
            || work.failure.as_deref() == Some("unknown_accounting"))
}

#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate: a pure check called per item"
    )
)]
fn valid_key(key: &str) -> bool {
    !key.is_empty() && key.len() <= 128 && key.bytes().all(|b| b.is_ascii_graphic())
}

impl PendingMutation {
    /// Normalize once, before persistence and before the first remote call.
    /// Keys are generated by the controller with maintenance::types::new_id.
    #[tracing::instrument(level = "debug", skip_all)]
    pub fn new(request: ToolRequest, catalog: &str) -> Result<Self, RunnerError> {
        let tool = request.tool;
        if !matches!(
            tool,
            AllowedTool::Claim | AllowedTool::Renew | AllowedTool::Submit | AllowedTool::Close
        ) {
            return Err(RunnerError::Journal);
        }
        let args = serde_json::Value::Object(
            contract::arguments(request, catalog).map_err(|_| RunnerError::Journal)?,
        );
        let request_id = args
            .get("idempotency_key")
            .and_then(|v| v.as_str())
            .filter(|key| valid_key(key))
            .ok_or(RunnerError::Journal)?
            .to_owned();
        Ok(Self {
            request_id,
            request: ToolRequest { tool, args },
        })
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn validate(&self, catalog: &str) -> Result<(), RunnerError> {
        let normalized = Self::new(self.request.clone(), catalog)?;
        if normalized.request_id != self.request_id || normalized.request.args != self.request.args
        {
            return Err(RunnerError::Journal);
        }
        Ok(())
    }
}

#[tracing::instrument(level = "trace", skip_all)]
fn validate_binding(binding: &Binding) -> Result<(), RunnerError> {
    let url = reqwest::Url::parse(&binding.endpoint).map_err(|_| RunnerError::Journal)?;
    if url.scheme() != "https"
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
        || url.as_str() != binding.endpoint
        || url.origin().ascii_serialization() != binding.origin
        || binding.catalog.trim().is_empty()
        || binding.credential_sha256.len() != 64
        || !binding
            .credential_sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(RunnerError::Journal);
    }
    Ok(())
}

/// Whether `stored` and `current` name the same server endpoint and catalog
/// and differ only in the credential hash: the one difference a rotated
/// maintenance key makes.
///
/// The destructuring names every `Binding` field, so adding a field fails to
/// compile here until it is compared too (a field missed here would let a
/// journal be adopted across that difference).
///
/// # Arguments
/// * `stored` - the binding saved in the journal.
/// * `current` - the binding of the credential opening the store.
///
/// # Returns
/// `true` only when origin, endpoint and catalog are equal and the credential
/// hashes differ.
#[cfg_attr(
    dylint_lib = "hyp_tracing",
    allow(
        uninstrumented_fn,
        reason = "per-element predicate: a pure check called per item"
    )
)]
fn only_credential_differs(stored: &Binding, current: &Binding) -> bool {
    let Binding {
        origin,
        endpoint,
        catalog,
        credential_sha256,
    } = stored;
    *origin == current.origin
        && *endpoint == current.endpoint
        && *catalog == current.catalog
        && *credential_sha256 != current.credential_sha256
}

impl Journal {
    /// Only after an authoritative terminal read or acknowledged close, with no
    /// ambiguous mutation left. Abandonment is not a submission receipt.
    #[tracing::instrument(level = "debug", skip_all)]
    pub(super) fn mark_terminal(&mut self) -> Result<(), RunnerError> {
        if self.pending.is_some() {
            return Err(RunnerError::Journal);
        }
        for work in &mut self.work {
            if work.phase != Phase::Reported {
                if work.phase == Phase::InvocationStarted && work.usage.is_none() {
                    work.failure = Some("unknown_accounting".into());
                }
                work.phase = Phase::Abandoned;
            }
        }
        self.terminal = true;
        Ok(())
    }

    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub fn new(binding: Binding) -> Self {
        Self {
            schema_version: 1,
            binding,
            run_id: None,
            leases: Vec::new(),
            work: Vec::new(),
            pending: None,
            receipts: Vec::new(),
            invocations: 0,
            reserved_microusd: 0,
            usage: ModelUsage {
                input: 0,
                output: 0,
                cache_creation: 0,
                cache_read: 0,
                cost_microusd: 0,
            },
            accounting_known: true,
            stop_reason: None,
            terminal: false,
        }
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn validate(&self, binding: &Binding) -> Result<(), RunnerError> {
        let bad = RunnerError::Journal;
        validate_binding(binding)?;
        if self.schema_version != 1
            || &self.binding != binding
            || self.run_id.as_ref().is_some_and(|id| id.is_empty())
            || self
                .stop_reason
                .as_deref()
                .is_some_and(|reason| !valid_failure(reason))
        {
            return Err(bad);
        }
        let run = self.run_id.as_deref();
        if run.is_none()
            && (!self.leases.is_empty() || !self.work.is_empty() || !self.receipts.is_empty())
        {
            return Err(bad);
        }
        if self.accounting_known && self.work.iter().any(unresolved) {
            return Err(bad);
        }
        let mut work_ids = HashSet::new();
        for work in &self.work {
            if work.work_id.is_empty() || !work_ids.insert(&work.work_id) {
                return Err(bad);
            }
            if let Some(failure) = &work.failure {
                if !valid_failure(failure) {
                    return Err(bad);
                }
            }
            if work.rejection.as_deref().is_some_and(|rejection| {
                work.failure.as_deref() != Some("invalid_proposal") || !valid_rejection(rejection)
            }) {
                return Err(bad);
            }
            if work
                .packet
                .as_ref()
                .is_some_and(|p| p.work_id != work.work_id)
                || work.proposal.is_some() && work.packet.is_none()
                || work.usage.is_some() && work.packet.is_none()
            {
                return Err(bad);
            }
            match work.phase {
                Phase::Claimed
                    if work.packet.is_some() || work.proposal.is_some() || work.usage.is_some() =>
                {
                    return Err(bad)
                }
                Phase::PacketReady | Phase::InvocationStarted
                    if work.packet.is_none() || work.proposal.is_some() || work.usage.is_some() =>
                {
                    return Err(bad)
                }
                Phase::ProposalReady
                    if work.packet.is_none()
                        || work.usage.is_none()
                        || work.proposal.is_none()
                            && !work.failure.as_deref().is_some_and(failed_call) =>
                {
                    return Err(bad)
                }
                _ => {}
            }
            if self.terminal && !matches!(work.phase, Phase::Reported | Phase::Abandoned) {
                return Err(bad);
            }
        }
        let mut leased = HashSet::new();
        for lease in &self.leases {
            if Some(lease.run_id.as_str()) != run
                || !work_ids.contains(&lease.work_id)
                || !leased.insert(&lease.work_id)
                || lease.token.is_empty()
                || lease.pin.revision <= 0
            {
                return Err(bad);
            }
        }
        let mut receipted = HashSet::new();
        for receipt in &self.receipts {
            if Some(receipt.run_id.as_str()) != run
                || !work_ids.contains(&receipt.work_id)
                || !receipted.insert(&receipt.work_id)
                || !self
                    .work
                    .iter()
                    .any(|w| w.work_id == receipt.work_id && w.phase == Phase::Reported)
            {
                return Err(bad);
            }
        }
        for work in &self.work {
            if work.phase == Phase::Reported && !receipted.contains(&work.work_id)
                || !matches!(work.phase, Phase::Reported | Phase::Abandoned)
                    && !leased.contains(&work.work_id)
            {
                return Err(bad);
            }
        }
        if let Some(pending) = &self.pending {
            pending.validate(&binding.catalog)?;
            if self.terminal {
                return Err(bad);
            }
            let args = &pending.request.args;
            match pending.request.tool {
                AllowedTool::Claim if run.is_none() => {}
                AllowedTool::Close if run.is_some() && args["run_id"].as_str() == run => {}
                AllowedTool::Renew | AllowedTool::Submit if run.is_some() => {
                    let lease = self
                        .leases
                        .iter()
                        .find(|l| args["work_id"] == l.work_id && args["token"] == l.token)
                        .ok_or(bad)?;
                    let work = self
                        .work
                        .iter()
                        .find(|w| w.work_id == lease.work_id)
                        .ok_or(bad)?;
                    if matches!(work.phase, Phase::Reported | Phase::Abandoned)
                        || pending.request.tool == AllowedTool::Submit
                            && work.phase != Phase::SubmissionPending
                    {
                        return Err(bad);
                    }
                }
                _ => return Err(bad),
            }
        }
        for work in &self.work {
            if work.phase == Phase::SubmissionPending
                && !self.pending.as_ref().is_some_and(|p| {
                    p.request.tool == AllowedTool::Submit
                        && p.request.args["work_id"] == work.work_id
                })
            {
                return Err(bad);
            }
        }
        Ok(())
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn follows(&self, previous: &Self) -> Result<(), RunnerError> {
        let bad = RunnerError::Journal;
        // Only an explicit fresh state may replace a terminal run. Ordinary
        // saves cannot discard work, receipts, or an ambiguous request.
        if previous.terminal {
            let fresh = Self::new(self.binding.clone());
            if serde_json::to_value(self).map_err(|_| bad)?
                == serde_json::to_value(fresh).map_err(|_| bad)?
            {
                return Ok(());
            }
            if !self.terminal {
                return Err(bad);
            }
        }
        if previous.stop_reason.is_some() && self.stop_reason != previous.stop_reason {
            return Err(bad);
        }
        if previous.run_id.is_some() && self.run_id != previous.run_id
            || previous
                .work
                .iter()
                .any(|old| !self.work.iter().any(|w| w.work_id == old.work_id))
            || previous
                .receipts
                .iter()
                .any(|old| !self.receipts.contains(old))
        {
            return Err(bad);
        }
        if self.invocations < previous.invocations
            || self.reserved_microusd < previous.reserved_microusd
            || usage_totals(&self.usage)
                .iter()
                .zip(usage_totals(&previous.usage))
                .any(|(new, old)| *new < old)
        {
            return Err(bad);
        }
        let mut added_usage = [0u64; 5];
        let mut recorded_usage = false;
        let mut started = 0u32;
        for old in &previous.work {
            let new = self
                .work
                .iter()
                .find(|w| w.work_id == old.work_id)
                .ok_or(bad)?;
            if !old.phase.permits(new.phase) {
                return Err(bad);
            }
            if new.phase == Phase::InvocationStarted && old.phase != Phase::InvocationStarted {
                started += 1;
            }
            if let Some(usage) = &old.usage {
                if new.usage.as_ref() != Some(usage) {
                    return Err(bad);
                }
            } else if let Some(usage) = &new.usage {
                // Usage resolves an actual started invocation, including a later
                // reconciliation of one explicitly marked unknown; never retry.
                if !unresolved(old) {
                    return Err(bad);
                }
                recorded_usage = true;
                for (sum, value) in added_usage.iter_mut().zip(usage_totals(usage)) {
                    *sum = sum.checked_add(value).ok_or(bad)?;
                }
            }
            if unresolved(old) && new.usage.is_none() && !unresolved(new) {
                return Err(bad);
            }
        }
        if started > 0
            && (started != 1
                || !previous.accounting_known
                || self.accounting_known
                || self.invocations != previous.invocations.checked_add(1).ok_or(bad)?)
        {
            return Err(bad);
        }
        if recorded_usage {
            for ((new, old), added) in usage_totals(&self.usage)
                .into_iter()
                .zip(usage_totals(&previous.usage))
                .zip(added_usage)
            {
                if new != old.checked_add(added).ok_or(bad)? {
                    return Err(bad);
                }
            }
        }
        if !previous.accounting_known
            && self.accounting_known
            && (!recorded_usage
                || self.work.iter().any(unresolved)
                || self.invocations != previous.invocations
                || self.reserved_microusd != previous.reserved_microusd)
        {
            return Err(bad);
        }
        if let Some(old) = &previous.pending {
            if let Some(new) = &self.pending {
                if old.request_id != new.request_id
                    || old.request.tool != new.request.tool
                    || old.request.args != new.request.args
                {
                    return Err(bad);
                }
            } else {
                match old.request.tool {
                    AllowedTool::Claim if self.run_id.is_some() => {}
                    AllowedTool::Renew
                        if self
                            .leases
                            .iter()
                            .any(|l| old.request.args["work_id"] == l.work_id) => {}
                    AllowedTool::Submit
                        if self
                            .receipts
                            .iter()
                            .any(|r| old.request.args["work_id"] == r.work_id) => {}
                    AllowedTool::Close if self.terminal => {}
                    _ => return Err(bad),
                }
            }
        }
        Ok(())
    }
}

#[cfg(target_os = "linux")]
pub use linux::JournalStore;
#[cfg(target_os = "linux")]
pub(in crate::investigator) use linux::{
    anchored, parse_uid, private_file, private_metadata, state_directory, take_lock,
};

// No Unix shim: filesystem identity and no-follow rules below are Linux policy.
#[cfg(not(target_os = "linux"))]
pub struct JournalStore;
#[cfg(not(target_os = "linux"))]
impl JournalStore {
    /// Unsupported platform: fails explicitly before touching any state.
    pub fn open(_: &Path, _: &Binding) -> Result<Self, RunnerError> {
        Err(RunnerError::Config)
    }
    pub fn load(&self) -> Result<Option<Journal>, RunnerError> {
        Err(RunnerError::Config)
    }
    pub fn fresh_journal(&self) -> Result<Journal, RunnerError> {
        Err(RunnerError::Config)
    }
    pub fn save(&self, _: &Journal) -> Result<(), RunnerError> {
        Err(RunnerError::Config)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use std::{
        fs::{self, File, Metadata, OpenOptions},
        io::{ErrorKind, Write},
        os::{
            fd::AsRawFd,
            unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
        },
        path::{Component, PathBuf},
    };

    // Linux open(2) flags are architecture-specific. open() rejects other
    // architectures rather than silently applying x86 flags to them.
    const O_NOFOLLOW: i32 = if cfg!(target_arch = "aarch64") {
        0x8000
    } else {
        0x20000
    };
    const O_DIRECTORY: i32 = if cfg!(target_arch = "aarch64") {
        0x4000
    } else {
        0x10000
    };
    const O_NONBLOCK: i32 = 0x800;

    pub struct JournalStore {
        directory: File,
        lock: File,
        path: PathBuf,
        binding: Binding,
        uid: u32,
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub(in crate::investigator) fn parse_uid(status: &str) -> Result<u32, RunnerError> {
        let mut rows = status.lines().filter_map(|line| line.strip_prefix("Uid:"));
        let row = rows.next().ok_or(RunnerError::Permission)?;
        if rows.next().is_some() {
            return Err(RunnerError::Permission);
        }
        let ids: Vec<u32> = row
            .split_whitespace()
            .map(str::parse)
            .collect::<Result<_, _>>()
            .map_err(|_| RunnerError::Permission)?;
        if ids.len() != 4 || ids.iter().any(|id| *id != ids[0]) {
            return Err(RunnerError::Permission);
        }
        Ok(ids[0])
    }

    #[tracing::instrument(level = "debug", skip_all)]
    pub(in crate::investigator) fn private_metadata(
        meta: &Metadata,
        directory: bool,
        uid: u32,
    ) -> Result<(), RunnerError> {
        if meta.uid() != uid
            || meta.mode() & 0o7777 != if directory { 0o700 } else { 0o600 }
            || if directory {
                !meta.is_dir()
            } else {
                !meta.is_file() || meta.nlink() != 1
            }
        {
            return Err(RunnerError::Permission);
        }
        Ok(())
    }

    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "per-element predicate: a pure check called per item"
        )
    )]
    fn same_inode(a: &Metadata, b: &Metadata) -> bool {
        a.dev() == b.dev() && a.ino() == b.ino()
    }

    #[cfg_attr(
        dylint_lib = "hyp_tracing",
        allow(
            uninstrumented_fn,
            reason = "trivial accessor or conversion: returns or maps a value, a span would record nothing new"
        )
    )]
    pub(in crate::investigator) fn anchored(directory: &File, name: &str) -> PathBuf {
        PathBuf::from(format!("/proc/self/fd/{}/{}", directory.as_raw_fd(), name))
    }

    #[tracing::instrument(level = "trace", skip_all)]
    fn open_directory(path: &Path) -> Result<File, RunnerError> {
        OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW | O_DIRECTORY)
            .open(path)
            .map_err(|_| RunnerError::Permission)
    }

    // Walk using pinned directory descriptors, rejecting symlinks in every input
    // component. Only the final state directory is created; ancestors must exist.
    #[tracing::instrument(level = "trace", skip_all)]
    fn trusted_ancestor(owner: u32, mode: u32, uid: u32) -> Result<(), RunnerError> {
        // Sticky protects entries from other writers, but NOT from the parent
        // owner. Even a sticky ancestor therefore needs a trusted owner.
        if (owner != 0 && owner != uid) || (mode & 0o022 != 0 && mode & 0o1000 == 0) {
            return Err(RunnerError::Permission);
        }
        Ok(())
    }

    #[tracing::instrument(level = "trace", skip_all)]
    pub(in crate::investigator) fn state_directory(
        path: &Path,
        create: bool,
        uid: u32,
    ) -> Result<File, RunnerError> {
        if !path.is_absolute() {
            return Err(RunnerError::Permission);
        }
        let parts: Vec<_> = path.components().collect();
        let mut directory = open_directory(Path::new("/"))?;
        let root = directory.metadata().map_err(|_| RunnerError::Io)?;
        trusted_ancestor(root.uid(), root.mode(), uid)?;
        for (i, part) in parts.iter().enumerate() {
            match part {
                Component::RootDir => continue,
                Component::Normal(name) => {
                    let next = anchored(&directory, name.to_str().ok_or(RunnerError::Permission)?);
                    if create && i + 1 == parts.len() {
                        match fs::DirBuilder::new().mode(0o700).create(&next) {
                            Ok(()) => directory.sync_all().map_err(|_| RunnerError::Io)?,
                            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
                            Err(_) => return Err(RunnerError::Permission),
                        }
                    }
                    directory = open_directory(&next)?;
                    let meta = directory.metadata().map_err(|_| RunnerError::Io)?;
                    trusted_ancestor(meta.uid(), meta.mode(), uid)?;
                }
                _ => return Err(RunnerError::Permission),
            }
        }
        Ok(directory)
    }

    #[tracing::instrument(level = "trace", skip_all)]
    pub(in crate::investigator) fn private_file(
        path: &Path,
        uid: u32,
    ) -> Result<Option<File>, RunnerError> {
        let before = match fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(_) => return Err(RunnerError::Permission),
        };
        private_metadata(&before, false, uid)?;
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .custom_flags(O_NOFOLLOW | O_NONBLOCK)
            .open(path)
            .map_err(|_| RunnerError::Permission)?;
        let after = file.metadata().map_err(|_| RunnerError::Io)?;
        private_metadata(&after, false, uid)?;
        if !same_inode(&before, &after) {
            return Err(RunnerError::Permission);
        }
        Ok(Some(file))
    }

    /// Create or open `directory/lock` (private, no symlinks) and take an
    /// exclusive advisory lock on it.
    ///
    /// # Errors
    /// `Busy` when another process holds the lock; `Permission` for an unsafe
    /// lock file; `Io` for other failures.
    #[tracing::instrument(level = "trace", skip_all)]
    pub(in crate::investigator) fn take_lock(
        directory: &File,
        uid: u32,
    ) -> Result<File, RunnerError> {
        let lock_path = anchored(directory, "lock");
        let lock = match OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .custom_flags(O_NOFOLLOW)
            .open(&lock_path)
        {
            Ok(file) => {
                file.sync_all().map_err(|_| RunnerError::Io)?;
                directory.sync_all().map_err(|_| RunnerError::Io)?;
                file
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {
                private_file(&lock_path, uid)?.ok_or(RunnerError::Permission)?
            }
            Err(_) => return Err(RunnerError::Permission),
        };
        private_metadata(&lock.metadata().map_err(|_| RunnerError::Io)?, false, uid)?;
        lock.try_lock().map_err(|e| match e {
            std::fs::TryLockError::WouldBlock => RunnerError::Busy,
            std::fs::TryLockError::Error(_) => RunnerError::Io,
        })?;
        Ok(lock)
    }

    impl Drop for JournalStore {
        #[cfg_attr(
            dylint_lib = "hyp_tracing",
            allow(
                uninstrumented_fn,
                reason = "one-line adapter that only delegates to an instrumented function"
            )
        )]
        fn drop(&mut self) {
            // Release at store lifetime end, even if a fork/exec in another
            // thread briefly inherited this open file description.
            let _ = self.lock.unlock();
        }
    }

    impl JournalStore {
        /// Linux x86/x86_64/aarch64 only; other platforms return Config.
        /// Hold a stable, private lock inode until this store drops.
        #[tracing::instrument(level = "debug", skip_all)]
        pub fn open(state_dir: &Path, binding: &Binding) -> Result<Self, RunnerError> {
            if !cfg!(any(
                target_arch = "x86",
                target_arch = "x86_64",
                target_arch = "aarch64"
            )) {
                return Err(RunnerError::Config);
            }
            validate_binding(binding)?;
            let status =
                fs::read_to_string("/proc/self/status").map_err(|_| RunnerError::Permission)?;
            let uid = parse_uid(&status)?;
            let directory = state_directory(state_dir, true, uid)?;
            private_metadata(
                &directory.metadata().map_err(|_| RunnerError::Io)?,
                true,
                uid,
            )?;
            let lock = take_lock(&directory, uid)?;
            let store = Self {
                directory,
                lock,
                path: state_dir.to_owned(),
                binding: binding.clone(),
                uid,
            };
            store.rebind_rotated_credential()?;
            store.load()?;
            Ok(store)
        }

        /// Re-bind a finished journal to a rotated maintenance credential.
        ///
        /// A journal whose binding differs from this store's only in the
        /// credential hash, and that is not unfinished by the loop's own
        /// definition (`loop_state::unfinished_journal`: terminal, or no run id
        /// and no pending mutation), gets this store's binding. The journal
        /// must first validate under its own binding, then under the new one,
        /// and the write is the same atomic, private write `save` uses, under
        /// the lock `open` already holds. Any other journal is left untouched
        /// for `load` to accept or refuse exactly as before: an unfinished
        /// journal and any endpoint, origin or catalog difference still fail
        /// with `Journal`. The log line carries no credential or hash.
        ///
        /// # Errors
        /// `Journal` when a re-bindable journal is invalid; `Permission` or
        /// `Io` from the path checks and the write.
        #[tracing::instrument(level = "debug", skip_all)]
        fn rebind_rotated_credential(&self) -> Result<(), RunnerError> {
            self.check_paths()?;
            let Some(file) = private_file(&anchored(&self.directory, "journal.json"), self.uid)?
            else {
                return Ok(());
            };
            let previous: Journal =
                serde_json::from_reader(file).map_err(|_| RunnerError::Journal)?;
            if !only_credential_differs(&previous.binding, &self.binding)
                || crate::investigator::loop_state::unfinished_journal(&previous)
            {
                return Ok(());
            }
            previous.validate(&previous.binding)?;
            let mut rebound = previous.clone();
            rebound.binding = self.binding.clone();
            rebound.validate(&self.binding)?;
            rebound.follows(&previous)?;
            self.persist(&rebound)?;
            tracing::info!(
                terminal = rebound.terminal,
                "re-bound a finished journal to a rotated maintenance credential"
            );
            Ok(())
        }

        #[tracing::instrument(level = "trace", skip_all)]
        fn check_paths(&self) -> Result<(), RunnerError> {
            let current = state_directory(&self.path, false, self.uid)?;
            let meta = self.directory.metadata().map_err(|_| RunnerError::Io)?;
            private_metadata(&meta, true, self.uid)?;
            if !same_inode(&meta, &current.metadata().map_err(|_| RunnerError::Io)?) {
                return Err(RunnerError::Permission);
            }
            let lock = private_file(&anchored(&self.directory, "lock"), self.uid)?
                .ok_or(RunnerError::Permission)?;
            if !same_inode(
                &self.lock.metadata().map_err(|_| RunnerError::Io)?,
                &lock.metadata().map_err(|_| RunnerError::Io)?,
            ) {
                return Err(RunnerError::Permission);
            }
            Ok(())
        }

        /// Construct initial state using the credential binding already locked by this store.
        #[tracing::instrument(level = "debug", skip_all)]
        pub fn fresh_journal(&self) -> Result<Journal, RunnerError> {
            self.check_paths()?;
            Ok(Journal::new(self.binding.clone()))
        }

        /// Only a missing journal is empty state. Every other invalid state fails closed.
        #[tracing::instrument(level = "debug", skip_all)]
        pub fn load(&self) -> Result<Option<Journal>, RunnerError> {
            self.check_paths()?;
            let Some(file) = private_file(&anchored(&self.directory, "journal.json"), self.uid)?
            else {
                return Ok(None);
            };
            let state: Journal = serde_json::from_reader(file).map_err(|_| RunnerError::Journal)?;
            state.validate(&self.binding)?;
            Ok(Some(state))
        }

        /// Write + file fsync + atomic rename + directory fsync under the stable lock.
        /// The caller must save pending before dispatch and acknowledge in one save.
        ///
        /// Within a run, phases only advance and invocation/reservation/usage totals
        /// never decrease. The first fixed run stop_reason can be added once and
        /// cannot be cleared or replaced, except by fresh state after a terminal run.
        /// PacketReady -> InvocationStarted reserves a new invocation
        /// (+1 count, a reservation that never decreases, accounting unknown) before any
        /// paid call. A flat-rate provider reserves nothing, so the reservation may
        /// stay unchanged.
        /// Completion records immutable work usage and adds exactly that usage to
        /// aggregate totals. Unknown usage must retain InvocationStarted or carry
        /// failure = "unknown_accounting" on a later phase, including Abandoned.
        /// Reconciliation may add missing usage there without another invocation.
        /// Unknown -> known must be atomic with that recording, leave invocation
        /// count/reservation unchanged, and leave no unresolved work. Only an explicit
        /// fresh Journal::new replacing a terminal run may reset counters.
        #[tracing::instrument(level = "debug", skip_all)]
        pub fn save(&self, state: &Journal) -> Result<(), RunnerError> {
            #[cfg(test)]
            super::begin_save();
            state.validate(&self.binding)?;
            if let Some(previous) = self.load()? {
                state.follows(&previous)?;
            }
            self.persist(state)
        }

        /// Write `state` to `journal.json`: a private (0600) temporary file in
        /// the state directory, file fsync, path re-check, atomic rename over
        /// the old journal, directory fsync. The caller validates `state` first.
        ///
        /// # Errors
        /// `Io` when a write, sync or rename fails; `Permission` when the
        /// directory, lock or old journal no longer pass the ownership checks.
        #[tracing::instrument(level = "trace", skip_all)]
        fn persist(&self, state: &Journal) -> Result<(), RunnerError> {
            let mut temporary = tempfile::Builder::new()
                .prefix(".journal-")
                .permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))
                .tempfile_in(anchored(&self.directory, ""))
                .map_err(|_| RunnerError::Io)?;
            serde_json::to_writer(temporary.as_file_mut(), state)
                .map_err(|_| RunnerError::Journal)?;
            temporary.flush().map_err(|_| RunnerError::Io)?;
            #[cfg(test)]
            super::inject(super::Fault::FileSync)?;
            temporary
                .as_file()
                .sync_all()
                .map_err(|_| RunnerError::Io)?;
            self.check_paths()?;
            private_file(&anchored(&self.directory, "journal.json"), self.uid)?;
            #[cfg(test)]
            super::inject(super::Fault::Rename)?;
            temporary
                .persist(anchored(&self.directory, "journal.json"))
                .map_err(|_| RunnerError::Io)?;
            #[cfg(test)]
            super::inject(super::Fault::DirectorySync)?;
            self.directory.sync_all().map_err(|_| RunnerError::Io)
        }
    }

    #[cfg(test)]
    mod lifetime_tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        #[test]
        fn investigator_journal_trusted_ancestor_policy() {
            for (owner, mode, allowed) in [
                (0, 0o755, true),
                (1000, 0o700, true),
                (0, 0o1777, true),
                (1000, 0o1777, true),
                (0, 0o777, false),
                (1000, 0o770, false),
                (1234, 0o755, false),
                (1234, 0o1777, false),
            ] {
                assert_eq!(trusted_ancestor(owner, mode, 1000).is_ok(), allowed);
            }
        }

        #[test]
        fn investigator_journal_drop_releases_duplicated_description() {
            let dir = tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir_in("/var/tmp")
                .unwrap();
            let binding = Binding {
                origin: "https://example.com".into(),
                endpoint: "https://example.com/mcp".into(),
                catalog: "pg".into(),
                credential_sha256: "a".repeat(64),
            };
            let store = JournalStore::open(dir.path(), &binding).unwrap();
            // Like a descriptor inherited between fork and exec: the shared
            // description must not extend the store's lock lifetime past drop.
            let inherited = store.lock.try_clone().unwrap();
            assert!(matches!(
                JournalStore::open(dir.path(), &binding),
                Err(RunnerError::Busy)
            ));
            drop(store);
            assert!(JournalStore::open(dir.path(), &binding).is_ok());
            drop(inherited);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    FileSync,
    Rename,
    DirectorySync,
}
#[cfg(all(test, target_os = "linux"))]
thread_local! { static FAULT: std::cell::Cell<Option<Fault>> = const { std::cell::Cell::new(None) }; }
#[cfg(all(test, target_os = "linux"))]
thread_local! { static SAVE_FAULT: std::cell::Cell<Option<(usize, Fault)>> = const { std::cell::Cell::new(None) }; }
#[cfg(all(test, target_os = "linux"))]
pub(super) fn fail_save_after(saves: usize, fault: Fault) {
    SAVE_FAULT.with(|slot| slot.set(Some((saves, fault))));
}
#[cfg(all(test, target_os = "linux"))]
fn begin_save() {
    SAVE_FAULT.with(|slot| {
        if let Some((remaining, fault)) = slot.get() {
            if remaining == 0 {
                slot.set(None);
                FAULT.with(|active| active.set(Some(fault)));
            } else {
                slot.set(Some((remaining - 1, fault)));
            }
        }
    });
}
#[cfg(all(test, target_os = "linux"))]
fn inject(stage: Fault) -> Result<(), RunnerError> {
    FAULT.with(|fault| {
        if fault.get() == Some(stage) {
            fault.set(None);
            Err(RunnerError::Io)
        } else {
            Ok(())
        }
    })
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::os::unix::fs::{symlink, MetadataExt, PermissionsExt};

    fn binding() -> Binding {
        Binding {
            origin: "https://example.com".into(),
            endpoint: "https://example.com/mcp?catalog=pg".into(),
            catalog: "pg".into(),
            credential_sha256: "a".repeat(64),
        }
    }

    fn claim() -> PendingMutation {
        PendingMutation::new(
            ToolRequest {
                tool: AllowedTool::Claim,
                args: json!({"batch_size":1,"idempotency_key":"claim-key"}),
            },
            "pg",
        )
        .unwrap()
    }

    #[test]
    fn investigator_journal_initial_and_terminal_replacement() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let store = JournalStore::open(dir.path(), &binding()).unwrap();
        assert!(store.load().unwrap().is_none());
        let mut state = Journal::new(binding());
        assert_eq!(state.schema_version, 1);
        assert_eq!(state.invocations, 0);
        assert_eq!(state.reserved_microusd, 0);
        assert!(state.accounting_known);
        assert!(!state.terminal);
        assert_eq!(
            serde_json::to_value(&state.usage).unwrap(),
            json!({"input":0,"output":0,"cache_creation":0,"cache_read":0,"cost_microusd":0})
        );
        state.terminal = true;
        store.save(&state).unwrap();
        assert!(store.load().unwrap().unwrap().terminal);
        store.save(&Journal::new(binding())).unwrap();
        assert!(!store.load().unwrap().unwrap().terminal);
        assert_eq!(std::fs::metadata(dir.path()).unwrap().mode() & 0o777, 0o700);
        assert_eq!(
            std::fs::metadata(dir.path().join("journal.json"))
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );
    }

    #[test]
    fn investigator_journal_rejects_corruption_and_rebinding() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let store = JournalStore::open(dir.path(), &binding()).unwrap();
        let state = Journal::new(binding());
        store.save(&state).unwrap();
        drop(store);
        // A credential-only difference on this finished journal re-binds it:
        // `investigator_journal_rebinds_only_a_finished_journal_to_a_rotated_key`.
        let mut variants = Vec::new();
        let mut other = binding();
        other.catalog = "other".into();
        variants.push(other);
        for endpoint in [
            "https://example.com/other?catalog=pg",
            "https://example.com/mcp?catalog=other",
        ] {
            let mut other = binding();
            other.endpoint = endpoint.into();
            variants.push(other);
        }
        let mut other = binding();
        other.origin = "https://other.example.com".into();
        other.endpoint = "https://other.example.com/mcp?catalog=pg".into();
        variants.push(other);
        for other in variants {
            assert!(validate_binding(&other).is_ok());
            assert_eq!(
                JournalStore::open(dir.path(), &other).err(),
                Some(RunnerError::Journal)
            );
        }
        let store = JournalStore::open(dir.path(), &binding()).unwrap();
        let original = serde_json::to_value(state).unwrap();
        for (key, value) in [
            ("schema_version", json!(2)),
            ("extra", json!(true)),
            ("usage", json!({})),
            ("terminal", json!(null)),
        ] {
            let mut bad = original.clone();
            bad[key] = value;
            std::fs::write(
                dir.path().join("journal.json"),
                serde_json::to_vec(&bad).unwrap(),
            )
            .unwrap();
            assert!(matches!(store.load(), Err(RunnerError::Journal)));
        }
        for bad in [b"{".as_slice(), b"", b"null", b"{}"] {
            std::fs::write(dir.path().join("journal.json"), bad).unwrap();
            assert!(matches!(store.load(), Err(RunnerError::Journal)));
        }
        // Saving must not silently replace corrupt state either.
        assert!(store.save(&Journal::new(binding())).is_err());
    }

    #[test]
    fn investigator_journal_normalized_pending_and_cross_fields() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let store = JournalStore::open(dir.path(), &binding()).unwrap();
        let mut state = Journal::new(binding());
        state.pending = Some(claim());
        assert_eq!(
            state.pending.as_ref().unwrap().request.args["catalog"],
            "pg"
        );
        store.save(&state).unwrap();
        let original = serde_json::to_value(&state).unwrap();
        for (pointer, value) in [
            ("/pending/request_id", json!("other")),
            ("/pending/request/args/catalog", json!("other")),
            ("/pending/request/args/idempotency_key", json!("")),
            ("/pending/request/tool", json!("search")),
            ("/terminal", json!(true)),
            ("/run_id", json!("already-claimed")),
        ] {
            let mut bad = original.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            let bad: Journal = serde_json::from_value(bad).unwrap();
            assert!(store.save(&bad).is_err());
            std::fs::write(
                dir.path().join("journal.json"),
                serde_json::to_vec(&bad).unwrap(),
            )
            .unwrap();
            assert!(store.load().is_err());
            std::fs::write(
                dir.path().join("journal.json"),
                serde_json::to_vec(&state).unwrap(),
            )
            .unwrap();
        }
        let mut unnormalized = original;
        unnormalized["pending"]["request"]["args"]
            .as_object_mut()
            .unwrap()
            .remove("catalog");
        std::fs::write(
            dir.path().join("journal.json"),
            serde_json::to_vec(&unnormalized).unwrap(),
        )
        .unwrap();
        assert!(store.load().is_err());
    }

    #[test]
    fn investigator_journal_private_paths() {
        for name in ["journal.json", "lock"] {
            let dir = tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in("/var/tmp")
                .unwrap();
            let target = tempfile::NamedTempFile::new().unwrap();
            symlink(target.path(), dir.path().join(name)).unwrap();
            assert!(JournalStore::open(dir.path(), &binding()).is_err());
        }
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(matches!(
            JournalStore::open(dir.path(), &binding()),
            Err(RunnerError::Permission)
        ));
        let parent = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let real = parent.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o700)).unwrap();
        symlink(&real, parent.path().join("link")).unwrap();
        assert!(JournalStore::open(&parent.path().join("link/nested"), &binding()).is_err());
        for name in ["journal.json", "lock"] {
            let dir = tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in("/var/tmp")
                .unwrap();
            {
                let store = JournalStore::open(dir.path(), &binding()).unwrap();
                store.save(&Journal::new(binding())).unwrap();
            }
            std::fs::set_permissions(
                dir.path().join(name),
                std::fs::Permissions::from_mode(0o644),
            )
            .unwrap();
            assert!(matches!(
                JournalStore::open(dir.path(), &binding()),
                Err(RunnerError::Permission)
            ));
        }
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let store = JournalStore::open(&dir.path().join("created"), &binding()).unwrap();
        store.save(&Journal::new(binding())).unwrap();
        let journal = dir.path().join("created/journal.json");
        std::fs::hard_link(&journal, dir.path().join("alias")).unwrap();
        assert!(store.load().is_err());
        assert!(store.save(&Journal::new(binding())).is_err());
    }

    #[test]
    fn investigator_journal_renewal_and_redacted_failures() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let store = JournalStore::open(dir.path(), &binding()).unwrap();
        let (mut state, _) = claimed_state();
        state.pending = Some(PendingMutation::new(ToolRequest { tool: AllowedTool::Renew, args: json!({"work_id":"work-1","token":"fixture-private-lease","idempotency_key":"renew-key"}) }, "pg").unwrap());
        store.save(&state).unwrap();
        let mut premature = state.clone();
        premature.pending = None;
        premature.leases.clear();
        premature.work[0].phase = Phase::Abandoned;
        assert!(store.save(&premature).is_err());
        state.pending = None;
        state.leases[0].expires_at = "2026-11-07T12:30:00Z".into();
        store.save(&state).unwrap();
        assert_eq!(
            store.load().unwrap().unwrap().leases[0].expires_at,
            "2026-11-07T12:30:00Z"
        );
        std::fs::write(
            dir.path().join("journal.json"),
            b"fixture-sensitive-source bearer-never-persist",
        )
        .unwrap();
        let error = store.load().err().unwrap();
        assert_eq!(error.to_string(), "runner journal failed");
        assert!(!format!("{error:?}").contains("fixture-sensitive"));
        for key in ["", "has space", "non-ascii-\u{00e9}", "\n"] {
            assert!(PendingMutation::new(
                ToolRequest {
                    tool: AllowedTool::Claim,
                    args: json!({"idempotency_key":key})
                },
                "pg"
            )
            .is_err());
        }
    }

    #[test]
    fn investigator_journal_rejects_path_replacement_after_open() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let path = dir.path().join("state");
        let store = JournalStore::open(&path, &binding()).unwrap();
        store.save(&Journal::new(binding())).unwrap();
        std::fs::rename(&path, dir.path().join("moved")).unwrap();
        assert!(store.load().is_err());
        assert!(store.save(&Journal::new(binding())).is_err());
        assert!(!path.exists());
        symlink(dir.path().join("moved"), &path).unwrap();
        assert!(store.load().is_err());
        assert!(store.save(&Journal::new(binding())).is_err());
    }

    #[test]
    fn investigator_journal_kernel_identity_policy() {
        assert_eq!(
            parse_uid("Name:\ttest\nUid:\t123 123 123 123\n").unwrap(),
            123
        );
        for bad in [
            "Uid: 1 2 1 1",
            "Uid: 1 1 1 2",
            "Uid: 1 1 1",
            "Uid: 1 1 1 1 1",
            "Uid: x x x x",
            "",
            "Uid: 1 1 1 1\nUid: 1 1 1 1",
        ] {
            assert!(parse_uid(bad).is_err());
        }
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let metadata = std::fs::metadata(dir.path()).unwrap();
        assert!(private_metadata(&metadata, true, metadata.uid().wrapping_add(1)).is_err());
    }

    fn claimed_state() -> (Journal, serde_json::Value) {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../tests/fixtures/investigator/journal/recovery.json"
        ))
        .unwrap();
        let result: crate::maintenance::types::ClaimResult =
            serde_json::from_value(fixture["claim"].clone()).unwrap();
        let mut state = Journal::new(binding());
        state.run_id = Some(result.run_id);
        state.leases = result.leases;
        state.work.push(WorkState {
            work_id: "work-1".into(),
            phase: Phase::Claimed,
            packet: None,
            proposal: None,
            usage: None,
            failure: None,
            rejection: None,
        });
        (state, fixture)
    }

    #[test]
    fn investigator_journal_ancestor_rename_cannot_create_second_store() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let parent = dir.path().join("ancestor");
        std::fs::create_dir(&parent).unwrap();
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = parent.join("state");
        let store = JournalStore::open(&path, &binding()).unwrap();
        let mut state = Journal::new(binding());
        state.pending = Some(claim());
        store.save(&state).unwrap();
        let bytes = std::fs::read(path.join("journal.json")).unwrap();
        // Non-sticky writable parent grants another UID this same rename ability.
        // Exercise it with our own scratch files; no chown or privileged process.
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o777)).unwrap();
        let moved = parent.join("moved");
        std::fs::rename(&path, &moved).unwrap();
        assert!(matches!(
            JournalStore::open(&path, &binding()),
            Err(RunnerError::Permission)
        ));
        assert!(!path.exists());
        assert!(store.load().is_err());
        assert!(store.save(&state).is_err());
        assert_eq!(std::fs::read(moved.join("journal.json")).unwrap(), bytes);
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o1700)).unwrap();
        std::fs::rename(&moved, &path).unwrap();
        assert_eq!(
            store.load().unwrap().unwrap().pending.unwrap().request_id,
            "claim-key"
        );
        assert!(matches!(
            JournalStore::open(&path, &binding()),
            Err(RunnerError::Busy)
        ));
        drop(store);
        assert!(JournalStore::open(&path, &binding())
            .unwrap()
            .load()
            .unwrap()
            .is_some());
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o1777)).unwrap();
        assert!(JournalStore::open(&path, &binding()).is_ok());
        std::fs::set_permissions(&parent, std::fs::Permissions::from_mode(0o770)).unwrap();
        assert!(matches!(
            JournalStore::open(&path, &binding()),
            Err(RunnerError::Permission)
        ));
    }

    fn started_state() -> (Journal, serde_json::Value) {
        let (mut state, fixture) = claimed_state();
        state.work[0].packet = Some(serde_json::from_value(fixture["packet"].clone()).unwrap());
        state.work[0].phase = Phase::InvocationStarted;
        state.invocations = 1;
        state.reserved_microusd = 100_000;
        state.accounting_known = false;
        state.usage = ModelUsage {
            input: 11,
            output: 12,
            cache_creation: 13,
            cache_read: 14,
            cost_microusd: 15,
        };
        (state, fixture)
    }

    #[test]
    fn a_failed_flatrate_call_saves_as_proposal_ready_without_a_proposal() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let store = JournalStore::open(dir.path(), &binding()).unwrap();
        let (mut state, _) = started_state();
        state.reserved_microusd = 0;
        store.save(&state).unwrap();
        let mut failed = state.clone();
        failed.work[0].phase = Phase::ProposalReady;
        failed.work[0].usage = Some(ModelUsage::default());
        failed.work[0].failure = Some("truncated".into());
        failed.accounting_known = true;
        store.save(&failed).unwrap();
        // A proposal-less ProposalReady is refused for any other failure.
        let mut other = failed.clone();
        other.work[0].failure = Some("permission".into());
        assert_eq!(other.validate(&binding()), Err(RunnerError::Journal));
        other.work[0].failure = None;
        assert_eq!(other.validate(&binding()), Err(RunnerError::Journal));
        // It stays valid when the run is abandoned.
        let mut abandoned = failed;
        abandoned.mark_terminal().unwrap();
        abandoned.leases.clear();
        store.save(&abandoned).unwrap();
        assert_eq!(abandoned.work[0].failure.as_deref(), Some("truncated"));
    }

    #[test]
    fn investigator_journal_rejects_paid_boundary_rollback() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let store = JournalStore::open(dir.path(), &binding()).unwrap();
        let (state, _) = started_state();
        store.save(&state).unwrap();
        let bytes = std::fs::read(dir.path().join("journal.json")).unwrap();
        let original = serde_json::to_value(&state).unwrap();
        for (pointer, value) in [
            ("/work/0/phase", json!("packet_ready")),
            ("/invocations", json!(0)),
            ("/reserved_microusd", json!(0)),
            ("/usage/input", json!(0)),
            ("/usage/output", json!(0)),
            ("/usage/cache_creation", json!(0)),
            ("/usage/cache_read", json!(0)),
            ("/usage/cost_microusd", json!(0)),
            ("/accounting_known", json!(true)),
        ] {
            let mut bad = original.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            let bad: Journal = serde_json::from_value(bad).unwrap();
            assert_eq!(store.save(&bad), Err(RunnerError::Journal), "{pointer}");
            assert_eq!(
                std::fs::read(dir.path().join("journal.json")).unwrap(),
                bytes
            );
            assert_eq!(
                serde_json::to_value(store.load().unwrap().unwrap()).unwrap(),
                original
            );
        }
    }

    #[test]
    fn investigator_journal_flatrate_start_keeps_reservation() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let store = JournalStore::open(dir.path(), &binding()).unwrap();
        let (mut state, fixture) = claimed_state();
        store.save(&state).unwrap();
        state.work[0].packet = Some(serde_json::from_value(fixture["packet"].clone()).unwrap());
        state.work[0].phase = Phase::PacketReady;
        store.save(&state).unwrap();
        let original = std::fs::read(dir.path().join("journal.json")).unwrap();
        state.work[0].phase = Phase::InvocationStarted;
        state.accounting_known = false;
        // Flat rate reserves nothing, but the invocation count must still rise.
        assert_eq!(store.save(&state), Err(RunnerError::Journal));
        assert_eq!(
            std::fs::read(dir.path().join("journal.json")).unwrap(),
            original
        );
        state.invocations = 1;
        store.save(&state).unwrap();
        assert_eq!(store.load().unwrap().unwrap().reserved_microusd, 0);
    }

    #[test]
    fn investigator_journal_forward_start_and_no_model_failure() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let store = JournalStore::open(dir.path(), &binding()).unwrap();
        let (mut state, fixture) = claimed_state();
        store.save(&state).unwrap();
        state.work[0].packet = Some(serde_json::from_value(fixture["packet"].clone()).unwrap());
        state.work[0].phase = Phase::PacketReady;
        store.save(&state).unwrap();
        let original = std::fs::read(dir.path().join("journal.json")).unwrap();
        state.work[0].phase = Phase::InvocationStarted;
        state.accounting_known = false;
        assert_eq!(store.save(&state), Err(RunnerError::Journal));
        assert_eq!(
            std::fs::read(dir.path().join("journal.json")).unwrap(),
            original
        );
        state.invocations = 1;
        state.reserved_microusd = 100_000;
        store.save(&state).unwrap();
        state.work[0].phase = Phase::Abandoned;
        state.work[0].failure = Some("unknown_accounting".into());
        state.leases.clear();
        state.terminal = true;
        store.save(&state).unwrap();
        store.save(&Journal::new(binding())).unwrap();
        let (mut state, _) = claimed_state();
        store.save(&state).unwrap();
        state.work[0].phase = Phase::SubmissionPending;
        state.work[0].failure = Some("invalid_evidence".into());
        state.pending = Some(
            PendingMutation::new(
                ToolRequest {
                    tool: AllowedTool::Submit,
                    args: fixture["submit"].clone(),
                },
                "pg",
            )
            .unwrap(),
        );
        store.save(&state).unwrap();
        state.work[0].phase = Phase::Reported;
        state
            .receipts
            .push(serde_json::from_value(fixture["receipt"].clone()).unwrap());
        state.pending = None;
        state.leases.clear();
        store.save(&state).unwrap();
        assert_eq!(store.load().unwrap().unwrap().invocations, 0);
        assert!(store.load().unwrap().unwrap().accounting_known);
    }

    #[test]
    fn investigator_journal_accounting_resolution_is_evidenced() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let store = JournalStore::open(dir.path(), &binding()).unwrap();
        let (state, fixture) = started_state();
        store.save(&state).unwrap();
        let mut complete = state.clone();
        complete.work[0].phase = Phase::ProposalReady;
        complete.work[0].proposal =
            Some(serde_json::from_value(fixture["proposal"].clone()).unwrap());
        complete.work[0].usage = Some(serde_json::from_value(fixture["usage"].clone()).unwrap());
        complete.accounting_known = true;
        // Missing aggregate completion usage must not clear unknown accounting.
        assert_eq!(store.save(&complete), Err(RunnerError::Journal));
        complete.usage.input += 10;
        complete.usage.output += 5;
        complete.usage.cost_microusd += 20;
        store.save(&complete).unwrap();
        let mut backwards = complete.clone();
        backwards.work[0].phase = Phase::InvocationStarted;
        backwards.work[0].proposal = None;
        backwards.work[0].usage = None;
        backwards.accounting_known = false;
        assert_eq!(store.save(&backwards), Err(RunnerError::Journal));
        let mut abandoned = complete;
        abandoned.work[0].phase = Phase::Abandoned;
        abandoned.leases.clear();
        abandoned.terminal = true;
        store.save(&abandoned).unwrap();
        store.save(&Journal::new(binding())).unwrap();
        store.save(&state).unwrap();
        let mut unresolved = state;
        unresolved.work[0].phase = Phase::Abandoned;
        unresolved.leases.clear();
        // Unknown usage cannot be hidden by abandoning the invocation.
        assert_eq!(store.save(&unresolved), Err(RunnerError::Journal));
        unresolved.work[0].failure = Some("unknown_accounting".into());
        store.save(&unresolved).unwrap();
        let bytes = std::fs::read(dir.path().join("journal.json")).unwrap();
        let mut bad = unresolved.clone();
        bad.accounting_known = true;
        assert_eq!(store.save(&bad), Err(RunnerError::Journal));
        assert_eq!(
            std::fs::read(dir.path().join("journal.json")).unwrap(),
            bytes
        );
        // Explicit reconciliation supplies trustworthy usage without another call.
        unresolved.work[0].usage = Some(serde_json::from_value(fixture["usage"].clone()).unwrap());
        unresolved.usage.input += 10;
        unresolved.usage.output += 5;
        unresolved.usage.cost_microusd += 20;
        unresolved.accounting_known = true;
        store.save(&unresolved).unwrap();
        assert_eq!(store.load().unwrap().unwrap().invocations, 1);
        let mut reset = unresolved.clone();
        reset.usage.input = 0;
        reset.terminal = true;
        assert_eq!(store.save(&reset), Err(RunnerError::Journal));
        unresolved.terminal = true;
        store.save(&unresolved).unwrap();
        store.save(&Journal::new(binding())).unwrap();
        assert_eq!(store.load().unwrap().unwrap().reserved_microusd, 0);
    }

    #[test]
    fn investigator_journal_phases_and_receipt_recovery() {
        for fault in [Fault::FileSync, Fault::Rename, Fault::DirectorySync] {
            let dir = tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in("/var/tmp")
                .unwrap();
            let store = JournalStore::open(dir.path(), &binding()).unwrap();
            let (mut state, fixture) = claimed_state();
            store.save(&state).unwrap();
            assert!(store.save(&Journal::new(binding())).is_err());
            state.work[0].packet = Some(serde_json::from_value(fixture["packet"].clone()).unwrap());
            state.work[0].phase = Phase::PacketReady;
            store.save(&state).unwrap();
            state.work[0].phase = Phase::InvocationStarted;
            state.invocations = 1;
            state.reserved_microusd = 100_000;
            state.accounting_known = false;
            store.save(&state).unwrap();
            assert!(!store.load().unwrap().unwrap().accounting_known);
            state.work[0].proposal =
                Some(serde_json::from_value(fixture["proposal"].clone()).unwrap());
            state.work[0].usage = Some(serde_json::from_value(fixture["usage"].clone()).unwrap());
            state.usage = state.work[0].usage.clone().unwrap();
            state.accounting_known = true;
            state.work[0].phase = Phase::ProposalReady;
            store.save(&state).unwrap();
            state.work[0].phase = Phase::SubmissionPending;
            state.pending = Some(
                PendingMutation::new(
                    ToolRequest {
                        tool: AllowedTool::Submit,
                        args: fixture["submit"].clone(),
                    },
                    "pg",
                )
                .unwrap(),
            );
            store.save(&state).unwrap();
            let original = serde_json::to_value(&state).unwrap();
            let mut ack = state.clone();
            ack.work[0].phase = Phase::Reported;
            ack.receipts
                .push(serde_json::from_value(fixture["receipt"].clone()).unwrap());
            ack.pending = None;
            ack.leases.clear();
            FAULT.with(|f| f.set(Some(fault)));
            assert!(store.save(&ack).is_err());
            drop(store);
            let store = JournalStore::open(dir.path(), &binding()).unwrap();
            let recovered = store.load().unwrap().unwrap();
            if fault != Fault::DirectorySync {
                assert_eq!(serde_json::to_value(&recovered).unwrap(), original);
                store.save(&ack).unwrap();
            }
            let recovered = store.load().unwrap().unwrap();
            assert!(recovered.pending.is_none());
            assert!(recovered.leases.is_empty());
            assert_eq!(
                serde_json::to_value(&recovered.receipts[0]).unwrap(),
                fixture["receipt"]
            );
            assert_eq!(
                recovered.work[0].proposal.as_ref().unwrap().summary,
                "fixture-sensitive-proposal"
            );
            let mut close = ack.clone();
            close.pending = Some(PendingMutation::new(ToolRequest { tool: AllowedTool::Close, args: json!({"run_id":"run-1","state":"completed","rationale":"completed","idempotency_key":"close-key"}) }, "pg").unwrap());
            store.save(&close).unwrap();
            close.pending = None;
            close.terminal = true;
            store.save(&close).unwrap();
            store.save(&Journal::new(binding())).unwrap();
            assert!(store.load().unwrap().unwrap().run_id.is_none());
        }
    }

    #[test]
    fn investigator_journal_rejection_requires_invalid_proposal_and_clean_text() {
        let (mut state, _) = claimed_state();
        assert!(!serde_json::to_string(&state).unwrap().contains("rejection"));
        state.work[0].failure = Some("invalid_proposal".into());
        state.work[0].rejection = Some("finding 0 evidence 1: unknown source_id s7".into());
        let round: Journal = serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
        assert!(round.validate(&binding()).is_ok());
        assert_eq!(round.work[0].rejection, state.work[0].rejection);
        let secret = ["ghp_", "Ab3dEf7hIj9kLm2nOp4qRs6tUv8wXy0z1234"].concat();
        for (failure, rejection) in [
            (None, "finding 0: excerpt is empty".to_owned()),
            (Some("child"), "finding 0: excerpt is empty".to_owned()),
            (Some("invalid_proposal"), String::new()),
            (Some("invalid_proposal"), "finding 0:\nexcerpt".to_owned()),
            (Some("invalid_proposal"), "x".repeat(257)),
            (Some("invalid_proposal"), format!("summary: {secret}")),
        ] {
            let mut bad = state.clone();
            bad.work[0].failure = failure.map(Into::into);
            bad.work[0].rejection = Some(rejection);
            assert!(bad.validate(&binding()).is_err());
        }
    }

    #[test]
    fn investigator_journal_keeps_provider_failure_codes_exactly() {
        for code in [
            "provider_http",
            "provider_busy",
            "truncated",
            "provider_reply",
        ] {
            let dir = tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in("/var/tmp")
                .unwrap();
            let store = JournalStore::open(dir.path(), &binding()).unwrap();
            let (mut state, _) = claimed_state();
            state.stop_reason = Some(code.into());
            store.save(&state).unwrap();
            let loaded = store.load().unwrap().unwrap();
            assert_eq!(loaded.stop_reason.as_deref(), Some(code));

            let (mut state, _) = claimed_state();
            state.work[0].failure = Some(code.into());
            let round: Journal =
                serde_json::from_str(&serde_json::to_string(&state).unwrap()).unwrap();
            assert!(round.validate(&binding()).is_ok());
            assert_eq!(round.work[0].failure.as_deref(), Some(code));
        }
    }

    #[test]
    fn investigator_journal_rejects_work_and_receipt_inconsistency() {
        let (state, fixture) = claimed_state();
        let original = serde_json::to_value(&state).unwrap();
        for (pointer, value) in [
            ("/leases/0/run_id", json!("other")),
            ("/leases/0/work_id", json!("other")),
            ("/leases/0/token", json!("")),
            ("/leases/0/pin/revision", json!(0)),
            ("/work/0/phase", json!("packet_ready")),
            ("/work/0/phase", json!("reported")),
            ("/work/0/failure", json!("secret raw error")),
            ("/work/0/proposal", fixture["proposal"].clone()),
            (
                "/work/0/packet",
                json!({"work_id":"other","reasons":[],"primary_id":"s","sources":[]}),
            ),
            ("/terminal", json!(true)),
            ("/receipts", json!([fixture["receipt"]])),
            ("/work", json!([original["work"][0], original["work"][0]])),
            ("/leases", json!([])),
        ] {
            let mut bad = original.clone();
            *bad.pointer_mut(pointer).unwrap() = value;
            let bad: Journal = serde_json::from_value(bad).unwrap();
            assert!(bad.validate(&binding()).is_err());
        }
        for (tool, args) in [
            (
                AllowedTool::Renew,
                json!({"work_id":"other","token":"fixture-private-lease","idempotency_key":"renew"}),
            ),
            (
                AllowedTool::Renew,
                json!({"work_id":"work-1","token":"other","idempotency_key":"renew"}),
            ),
            (
                AllowedTool::Close,
                json!({"run_id":"other","state":"failed","rationale":"failed","idempotency_key":"close"}),
            ),
            (AllowedTool::Submit, fixture["submit"].clone()),
        ] {
            let mut bad = state.clone();
            bad.pending = Some(PendingMutation::new(ToolRequest { tool, args }, "pg").unwrap());
            assert!(bad.validate(&binding()).is_err());
        }
        let mut abandoned = state;
        abandoned.work[0].phase = Phase::Abandoned;
        abandoned.work[0].failure = Some("lease_lost".into());
        abandoned.leases.clear();
        abandoned.terminal = true;
        assert!(abandoned.validate(&binding()).is_ok());
    }

    #[test]
    fn investigator_journal_never_discards_unresolved_mutation() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        let store = JournalStore::open(dir.path(), &binding()).unwrap();
        let mut state = Journal::new(binding());
        state.pending = Some(claim());
        store.save(&state).unwrap();
        assert!(store.save(&Journal::new(binding())).is_err());
        let mut changed = state.clone();
        changed.pending.as_mut().unwrap().request.args["batch_size"] = json!(2);
        assert!(store.save(&changed).is_err());
        changed.pending = Some(
            PendingMutation::new(
                ToolRequest {
                    tool: AllowedTool::Claim,
                    args: json!({"batch_size":1,"idempotency_key":"replacement-key"}),
                },
                "pg",
            )
            .unwrap(),
        );
        assert!(store.save(&changed).is_err());
        assert_eq!(
            store.load().unwrap().unwrap().pending.unwrap().request.args["batch_size"],
            1
        );
    }

    #[test]
    fn investigator_journal_rejects_raw_credential_binding() {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        for fingerprint in [
            "raw-bearer-token".to_owned(),
            "A".repeat(64),
            "g".repeat(64),
            "a".repeat(63),
        ] {
            let mut bad = binding();
            bad.credential_sha256 = fingerprint;
            assert!(JournalStore::open(dir.path(), &bad).is_err());
        }
    }

    #[test]
    fn investigator_journal_faults_preserve_replay() {
        for stage in [Fault::FileSync, Fault::Rename, Fault::DirectorySync] {
            let dir = tempfile::Builder::new()
                .permissions(std::fs::Permissions::from_mode(0o700))
                .tempdir_in("/var/tmp")
                .unwrap();
            let store = JournalStore::open(dir.path(), &binding()).unwrap();
            let mut state = Journal::new(binding());
            state.pending = Some(claim());
            store.save(&state).unwrap();
            let mut acknowledged = state.clone();
            acknowledged.pending = None;
            acknowledged.run_id = Some("empty-claimed-run".into());
            acknowledged.terminal = true;
            FAULT.with(|fault| fault.set(Some(stage)));
            assert!(store.save(&acknowledged).is_err());
            drop(store);
            let recovered = JournalStore::open(dir.path(), &binding())
                .unwrap()
                .load()
                .unwrap()
                .unwrap();
            if stage == Fault::DirectorySync {
                assert!(recovered.terminal);
                assert!(recovered.pending.is_none());
            } else {
                assert_eq!(recovered.pending.unwrap().request_id, "claim-key");
            }
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
        }
    }

    /// The binding a rotated maintenance key produces: same endpoint and
    /// catalog, another credential hash.
    fn rotated() -> Binding {
        Binding {
            credential_sha256: "b".repeat(64),
            ..binding()
        }
    }

    /// A private state directory holding `state` saved under `binding()`.
    fn saved(state: &Journal) -> tempfile::TempDir {
        let dir = tempfile::Builder::new()
            .permissions(std::fs::Permissions::from_mode(0o700))
            .tempdir_in("/var/tmp")
            .unwrap();
        JournalStore::open(dir.path(), &binding())
            .unwrap()
            .save(state)
            .unwrap();
        dir
    }

    /// A finished run: claimed, then marked terminal (work abandoned).
    fn terminal_state() -> Journal {
        let (mut state, _) = claimed_state();
        state.mark_terminal().unwrap();
        state
    }

    #[test]
    fn investigator_journal_rebinds_only_a_finished_journal_to_a_rotated_key() {
        // Arrange: a terminal run and a never-started journal (no run id, no
        // pending mutation) are both finished by the loop's definition.
        let never_started = Journal::new(binding());
        for state in [terminal_state(), never_started] {
            let dir = saved(&state);
            let path = dir.path().join("journal.json");

            // Act: the rotated key opens the store.
            let store = JournalStore::open(dir.path(), &rotated()).unwrap();

            // Assert: re-bound in place, everything else kept, still private
            // and still locked by this store.
            let loaded = store.load().unwrap().unwrap();
            assert!(loaded.binding == rotated());
            let mut expected = serde_json::to_value(&state).unwrap();
            expected["binding"] = serde_json::to_value(rotated()).unwrap();
            assert_eq!(serde_json::to_value(&loaded).unwrap(), expected);
            assert_eq!(std::fs::metadata(&path).unwrap().mode() & 0o7777, 0o600);
            assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
            assert_eq!(
                JournalStore::open(dir.path(), &rotated()).err(),
                Some(RunnerError::Busy)
            );
            // The next run starts fresh under the new key, as usual.
            store.save(&Journal::new(rotated())).unwrap();
            drop(store);
            // Rolling back to the old key re-binds a finished journal the same way.
            assert!(JournalStore::open(dir.path(), &binding()).is_ok());
        }
    }

    #[test]
    fn investigator_journal_unfinished_journal_refuses_a_rotated_key() {
        // A run in progress, and a claim whose response was lost (pending,
        // no run id yet): both unfinished.
        let (running, _) = claimed_state();
        let mut lost_claim = Journal::new(binding());
        lost_claim.pending = Some(claim());
        for state in [running, lost_claim] {
            let dir = saved(&state);
            let before = std::fs::read(dir.path().join("journal.json")).unwrap();
            assert_eq!(
                JournalStore::open(dir.path(), &rotated()).err(),
                Some(RunnerError::Journal)
            );
            assert_eq!(
                std::fs::read(dir.path().join("journal.json")).unwrap(),
                before
            );
            // The old key still resolves it.
            assert!(JournalStore::open(dir.path(), &binding()).is_ok());
        }
    }

    #[test]
    fn investigator_journal_finished_journal_never_crosses_endpoint_or_catalog() {
        let mut variants = Vec::new();
        for credential in ["a", "b"] {
            let credential_sha256 = credential.repeat(64);
            variants.push(Binding {
                catalog: "other".into(),
                credential_sha256: credential_sha256.clone(),
                ..binding()
            });
            variants.push(Binding {
                endpoint: "https://example.com/other?catalog=pg".into(),
                credential_sha256: credential_sha256.clone(),
                ..binding()
            });
            variants.push(Binding {
                origin: "https://other.example.com".into(),
                endpoint: "https://other.example.com/mcp?catalog=pg".into(),
                catalog: "pg".into(),
                credential_sha256,
            });
        }
        for state in [terminal_state(), Journal::new(binding())] {
            let dir = saved(&state);
            let before = std::fs::read(dir.path().join("journal.json")).unwrap();
            for other in &variants {
                assert!(validate_binding(other).is_ok());
                assert_eq!(
                    JournalStore::open(dir.path(), other).err(),
                    Some(RunnerError::Journal)
                );
                assert_eq!(
                    std::fs::read(dir.path().join("journal.json")).unwrap(),
                    before
                );
            }
        }
    }

    #[test]
    fn investigator_journal_rebind_logs_no_credential_hash() {
        let capture = crate::telemetry::subscriber::capture::Capture::default();
        let subscriber = tracing_subscriber::fmt()
            .with_writer(capture.clone())
            .with_ansi(false)
            .with_max_level(tracing::Level::TRACE)
            .with_span_events(tracing_subscriber::fmt::format::FmtSpan::FULL)
            .finish();
        let dir = saved(&terminal_state());
        {
            let _guard = crate::test_tracing::set_default(subscriber);
            let store = JournalStore::open(dir.path(), &rotated()).unwrap();
            store.save(&Journal::new(rotated())).unwrap();
        }
        let logs = capture.text();
        assert!(
            logs.contains("re-bound a finished journal"),
            "nothing was captured: {logs}"
        );
        for hash in [binding().credential_sha256, rotated().credential_sha256] {
            assert!(!logs.contains(&hash), "a credential hash leaked: {logs}");
        }
    }
}
