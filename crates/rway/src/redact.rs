//! Shared P7 positive-whitelist redaction primitives for `snapshot --json --redact`
//! and `events --json --redact`.
//!
//! All public progress projections are constructed via explicit typed structs;
//! internal ETA / blocker / run objects are never cloned into redacted output.

use crate::common::*;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;

/// Shared positive predicate for public work items.
/// Excludes `private`, owner items (`owner.is_some()`), empty IDs, and `Q*`/`D*` owner IDs.
pub(crate) fn is_public_work_item(w: &crate::work::WorkItem) -> bool {
    let id = w.id.trim();
    !w.private
        && w.owner.is_none()
        && !id.is_empty()
        && !id.starts_with('Q')
        && !id.starts_with('D')
}

/// Shared positive public work ID set and internal `run -> public_work_id` lookup.
/// The `run_to_public_work` map is strictly internal and MUST NEVER be serialized.
#[derive(Debug, Default)]
pub(crate) struct PublicWorkContext {
    pub(crate) public_work_ids: HashSet<String>,
    pub(crate) run_to_public_work: HashMap<String, String>,
}

impl PublicWorkContext {
    pub(crate) fn from_work_items(work_items: &[crate::work::WorkItem]) -> Self {
        let mut ctx = Self::default();
        let mut non_public_runs: HashSet<String> = HashSet::new();

        for w in work_items {
            if is_public_work_item(w) {
                let wid = w.id.trim().to_string();
                ctx.public_work_ids.insert(wid.clone());
                for rid in &w.runs {
                    let rid = rid.trim();
                    if !rid.is_empty() {
                        ctx.run_to_public_work.insert(rid.to_string(), wid.clone());
                    }
                }
            } else {
                for rid in &w.runs {
                    let rid = rid.trim();
                    if !rid.is_empty() {
                        non_public_runs.insert(rid.to_string());
                    }
                }
            }
        }

        for rid in &non_public_runs {
            ctx.run_to_public_work.remove(rid);
        }
        ctx
    }

    /// Strictly load the positive public work context from `<state>/work.jsonl` and
    /// `<state>/index.json`, returning both the opened-file signatures and the context.
    ///
    /// Fail-closed (P7): any IO error (other than `NotFound`), permission error, or
    /// malformed JSON/schema error propagates as `Err` instead of silently skipping lines
    /// or falling back to stale data.
    fn try_from_state_with_sig(state: &Path) -> Res<(PublicWorkStateSig, Self)> {
        let work_path = state.join("work.jsonl");
        let index_path = state.join("index.json");
        let (work_sig, mut ctx, non_public_runs) = read_work_jsonl_strict(&work_path)?;
        let (index_sig, idx_opt) = read_index_json_strict(&index_path)?;

        if let Some(idx) = idx_opt {
            if idx.get("schemaVersion").and_then(Value::as_u64) == Some(crate::index::SCHEMA_VERSION)
            {
                if let Some(runs) = idx.get("runs").and_then(Value::as_object) {
                    for entry in runs.values() {
                        let wid = [
                            s(&entry["status"], "workId").trim(),
                            s(&entry["meta"], "workId").trim(),
                            s(entry, "workId").trim(),
                        ]
                        .into_iter()
                        .find(|v| !v.is_empty())
                        .unwrap_or("");
                        let rid = [
                            s(&entry["status"], "run").trim(),
                            s(&entry["status"], "id").trim(),
                            s(&entry["meta"], "run").trim(),
                            s(entry, "id").trim(),
                            s(entry, "run").trim(),
                        ]
                        .into_iter()
                        .find(|v| !v.is_empty())
                        .unwrap_or("");
                        if !rid.is_empty()
                            && !non_public_runs.contains(rid)
                            && ctx.is_public_work(wid)
                        {
                            ctx.run_to_public_work
                                .entry(rid.to_string())
                                .or_insert_with(|| wid.to_string());
                        }
                    }
                }
            }
        }

        let sig = PublicWorkStateSig {
            work_jsonl: work_sig,
            index_json: index_sig,
        };
        Ok((sig, ctx))
    }

    /// Strictly build the positive public work context from `<state>/work.jsonl` and
    /// `<state>/index.json`. Propagates IO, permission, and JSON parse errors (P7 fail-closed).
    #[cfg(test)]
    pub(crate) fn try_from_state(state: &Path) -> Res<Self> {
        Self::try_from_state_with_sig(state).map(|(_, ctx)| ctx)
    }

    /// Build the positive public work context from `<state>/work.jsonl` and `<state>/index.json`.
    /// On error, fails closed to an empty context (rejecting all work/run events).
    #[cfg(test)]
    pub(crate) fn from_state(state: &Path) -> Self {
        Self::try_from_state(state).unwrap_or_default()
    }

    pub(crate) fn is_public_work(&self, work_id: &str) -> bool {
        let wid = work_id.trim();
        !wid.is_empty()
            && !wid.starts_with('Q')
            && !wid.starts_with('D')
            && self.public_work_ids.contains(wid)
    }

    pub(crate) fn resolve_public_work_for_run(&self, run_id: &str) -> Option<&str> {
        let rid = run_id.trim();
        if rid.is_empty() {
            return None;
        }
        self.run_to_public_work
            .get(rid)
            .map(String::as_str)
            .filter(|wid| self.is_public_work(wid))
    }
}

/// Metadata fingerprint for a single state file backing `PublicWorkContext`.
/// Tracks existence, byte length, nanosecond `mtime`, and (on Unix) `dev`/`ino`/`ctime`/`mode`
/// so same-second overwrites, atomic inode replacements, and permission changes (`chmod 000`)
/// all invalidate the cache immediately.
#[derive(Debug, Clone, PartialEq, Eq)]
enum FileSig {
    Missing,
    #[cfg(unix)]
    Present {
        dev: u64,
        ino: u64,
        len: u64,
        mtime: i64,
        mtime_nsec: i64,
        ctime: i64,
        ctime_nsec: i64,
        mode: u32,
    },
    #[cfg(not(unix))]
    Present {
        len: u64,
        modified_secs: u64,
        modified_nanos: u32,
    },
}

impl FileSig {
    fn from_metadata(m: &std::fs::Metadata) -> Self {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            Self::Present {
                dev: m.dev(),
                ino: m.ino(),
                len: m.len(),
                mtime: m.mtime(),
                mtime_nsec: m.mtime_nsec(),
                ctime: m.ctime(),
                ctime_nsec: m.ctime_nsec(),
                mode: m.mode(),
            }
        }
        #[cfg(not(unix))]
        {
            let (modified_secs, modified_nanos) = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| (d.as_secs(), d.subsec_nanos()))
                .unwrap_or((0, 0));
            Self::Present {
                len: m.len(),
                modified_secs,
                modified_nanos,
            }
        }
    }

    fn capture(path: &Path) -> Res<Self> {
        match std::fs::metadata(path) {
            Ok(m) => Ok(Self::from_metadata(&m)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::Missing),
            Err(e) => Err(format!("redact: failed to stat {}: {e}", path.display())),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PublicWorkStateSig {
    work_jsonl: FileSig,
    index_json: FileSig,
}

impl PublicWorkStateSig {
    fn capture(state: &Path) -> Res<Self> {
        Ok(Self {
            work_jsonl: FileSig::capture(&state.join("work.jsonl"))?,
            index_json: FileSig::capture(&state.join("index.json"))?,
        })
    }
}

fn read_work_jsonl_strict(path: &Path) -> Res<(FileSig, PublicWorkContext, HashSet<String>)> {
    let f = match std::fs::OpenOptions::new().read(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((
                FileSig::Missing,
                PublicWorkContext::default(),
                HashSet::new(),
            ));
        }
        Err(e) => return Err(format!("redact: failed to open {}: {e}", path.display())),
    };
    let meta = f
        .metadata()
        .map_err(|e| format!("redact: failed to stat opened {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("redact: {} is not a regular file", path.display()));
    }
    let sig = FileSig::from_metadata(&meta);
    let mut reader = BufReader::new(f);
    let mut ctx = PublicWorkContext::default();
    let mut non_public_runs: HashSet<String> = HashSet::new();
    let mut line = String::new();
    let mut line_no = 0usize;
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .map_err(|e| format!("redact: failed to read {}: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        line_no += 1;
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let v: Value = serde_json::from_str(trimmed).map_err(|e| {
            format!(
                "redact: invalid JSON in {} line {line_no}: {e}",
                path.display()
            )
        })?;
        if !v.is_object() {
            return Err(format!(
                "redact: expected JSON object in {} line {line_no}",
                path.display()
            ));
        }
        let id = s(&v, "id").trim();
        if id.is_empty() {
            return Err(format!(
                "redact: missing work id in {} line {line_no}",
                path.display()
            ));
        }
        let is_private = match v.get("private") {
            None | Some(Value::Null) => false,
            Some(Value::Bool(flag)) => *flag,
            Some(_) => true,
        };
        let has_owner = v.get("owner").is_some_and(|o| !o.is_null());
        let is_public =
            !is_private && !has_owner && !id.starts_with('Q') && !id.starts_with('D');
        let runs = strings(&v["runs"]);
        if is_public {
            ctx.public_work_ids.insert(id.to_string());
            for rid in &runs {
                let rid = rid.trim();
                if !rid.is_empty() {
                    ctx.run_to_public_work
                        .insert(rid.to_string(), id.to_string());
                }
            }
        } else {
            for rid in &runs {
                let rid = rid.trim();
                if !rid.is_empty() {
                    non_public_runs.insert(rid.to_string());
                }
            }
        }
    }
    for rid in &non_public_runs {
        ctx.run_to_public_work.remove(rid);
    }
    Ok((sig, ctx, non_public_runs))
}

fn read_index_json_strict(path: &Path) -> Res<(FileSig, Option<Value>)> {
    let mut f = match std::fs::OpenOptions::new().read(true).open(path) {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return Ok((FileSig::Missing, None));
        }
        Err(e) => return Err(format!("redact: failed to open {}: {e}", path.display())),
    };
    let meta = f
        .metadata()
        .map_err(|e| format!("redact: failed to stat opened {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("redact: {} is not a regular file", path.display()));
    }
    let sig = FileSig::from_metadata(&meta);
    let mut raw = String::new();
    f.read_to_string(&mut raw)
        .map_err(|e| format!("redact: failed to read {}: {e}", path.display()))?;
    let v: Value = serde_json::from_str(&raw)
        .map_err(|e| format!("redact: invalid JSON in {}: {e}", path.display()))?;
    if !v.is_object() {
        return Err(format!(
            "redact: expected JSON object in {}",
            path.display()
        ));
    }
    if v.get("schemaVersion").and_then(Value::as_u64) == Some(crate::index::SCHEMA_VERSION) {
        if let Some(runs_val) = v.get("runs") {
            if !runs_val.is_object() && !runs_val.is_null() {
                return Err(format!(
                    "redact: expected 'runs' object in {}",
                    path.display()
                ));
            }
        }
    }
    Ok((sig, Some(v)))
}

/// File-signature-backed cache for `PublicWorkContext` (used by `events --follow --redact`).
///
/// - When neither `<state>/work.jsonl` nor `<state>/index.json` changed metadata signature,
///   reuses the cached `PublicWorkContext` with zero file opens/reads/JSON parses.
/// - When any tracked file is created, modified, truncated, deleted, replaced (inode change),
///   or changes permissions, invalidates immediately and reloads.
/// - Fail-closed (P7): on any stat/IO/permission/JSON error, clears any cached context and
///   propagates `Err` without falling back to stale data.
#[derive(Debug, Default)]
pub(crate) struct CachedPublicWorkContext {
    cached: Option<(PublicWorkStateSig, PublicWorkContext)>,
    load_count: usize,
}

impl CachedPublicWorkContext {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn get(&mut self, state: &Path) -> Res<&PublicWorkContext> {
        let current_sig = match PublicWorkStateSig::capture(state) {
            Ok(sig) => sig,
            Err(e) => {
                self.cached = None;
                return Err(e);
            }
        };
        let hit = self
            .cached
            .as_ref()
            .is_some_and(|(sig, _)| *sig == current_sig);
        if !hit {
            // Fail-closed: clear stale cache before attempting reload so an error
            // can never leave a stale context behind.
            self.cached = None;
            self.load_count += 1;
            let (loaded_sig, ctx) = PublicWorkContext::try_from_state_with_sig(state)?;
            self.cached = Some((loaded_sig, ctx));
        }
        Ok(&self.cached.as_ref().unwrap().1)
    }

    #[cfg(test)]
    pub(crate) fn load_count(&self) -> usize {
        self.load_count
    }

    #[cfg(test)]
    pub(crate) fn is_cached(&self) -> bool {
        self.cached.is_some()
    }
}

/// Strictly validated ETA projection for public `work[].eta` and `activeRuns[].eta`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RedactedEta {
    pub(crate) p50_clock: Option<String>,
    pub(crate) p75_clock: Option<String>,
    pub(crate) stopped_clock: bool,
    pub(crate) anomaly: bool,
    pub(crate) is_prior: bool,
}

impl RedactedEta {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "p50Clock": self.p50_clock,
            "p75Clock": self.p75_clock,
            "stoppedClock": self.stopped_clock,
            "anomaly": self.anomaly,
            "isPrior": self.is_prior,
        })
    }
}

/// Public wave ETA summary re-aggregated strictly from public active runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RedactedWave {
    pub(crate) earliest_p50_clock: Option<String>,
    pub(crate) wave_p50_clock: Option<String>,
    pub(crate) wave_p75_clock: Option<String>,
    pub(crate) blocked_count: usize,
}

impl RedactedWave {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "earliestP50Clock": self.earliest_p50_clock,
            "waveP50Clock": self.wave_p50_clock,
            "waveP75Clock": self.wave_p75_clock,
            "blockedCount": self.blocked_count,
        })
    }
}

/// Typed redacted active-run projection.
/// Anonymous / non-public runs keep `workId: null` and legacy 4 fields, with all new
/// progress fields forced to `null` / `false`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RedactedActiveRun {
    pub(crate) work_id: Option<String>,
    pub(crate) tier: Option<&'static str>,
    pub(crate) stage: Option<&'static str>,
    pub(crate) started_at: Option<String>,
    pub(crate) stage_detail: Option<&'static str>,
    pub(crate) review_round: Option<u32>,
    pub(crate) queue_ahead: Option<u32>,
    pub(crate) elapsed_seconds: Option<u64>,
    pub(crate) stalled: bool,
    pub(crate) blocker_kind: Option<&'static str>,
    pub(crate) eta: Option<RedactedEta>,
}

impl RedactedActiveRun {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "workId": self.work_id,
            "tier": self.tier,
            "stage": self.stage,
            "startedAt": self.started_at,
            "stageDetail": self.stage_detail,
            "reviewRound": self.review_round,
            "queueAhead": self.queue_ahead,
            "elapsedSeconds": self.elapsed_seconds,
            "stalled": self.stalled,
            "blockerKind": self.blocker_kind,
            "eta": self.eta.as_ref().map(RedactedEta::to_json),
        })
    }
}

/// Typed redacted event payload (all string fields except verified public `workId` are `&'static str`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RedactedEventPayload {
    pub(crate) work_id: String,
    pub(crate) state: Option<&'static str>,
    pub(crate) applied: Option<bool>,
    pub(crate) stage_detail: Option<&'static str>,
    pub(crate) review_round: Option<u32>,
    pub(crate) queue_ahead: Option<u32>,
    pub(crate) verdict: Option<&'static str>,
    pub(crate) stalled: Option<bool>,
}

impl RedactedEventPayload {
    pub(crate) fn to_json(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("workId".into(), json!(self.work_id));
        if let Some(v) = self.state {
            obj.insert("state".into(), json!(v));
        }
        if let Some(v) = self.applied {
            obj.insert("applied".into(), json!(v));
        }
        if let Some(v) = self.stage_detail {
            obj.insert("stageDetail".into(), json!(v));
        }
        if let Some(v) = self.review_round {
            obj.insert("reviewRound".into(), json!(v));
        }
        if let Some(v) = self.queue_ahead {
            obj.insert("queueAhead".into(), json!(v));
        }
        if let Some(v) = self.verdict {
            obj.insert("verdict".into(), json!(v));
        }
        if let Some(v) = self.stalled {
            obj.insert("stalled".into(), json!(v));
        }
        Value::Object(obj)
    }
}

/// Typed redacted event envelope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RedactedEvent {
    pub(crate) seq: u64,
    pub(crate) at: String,
    pub(crate) kind: &'static str,
    pub(crate) payload: RedactedEventPayload,
}

impl RedactedEvent {
    pub(crate) fn to_json(&self) -> Value {
        json!({
            "seq": self.seq,
            "at": self.at,
            "kind": self.kind,
            "payload": self.payload.to_json(),
        })
    }
}

/// Strict whitelist for `BlockerKind` strings matching `eta.rs:343-360`.
pub(crate) fn whitelist_blocker_kind(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "controller_question" => Some("controller_question"),
        "controller_review" => Some("controller_review"),
        "controller_sign" => Some("controller_sign"),
        "controller_merge" => Some("controller_merge"),
        "controller_attention" => Some("controller_attention"),
        "controller_claimed" => Some("controller_claimed"),
        "deferred" => Some("deferred"),
        "premerge_conflict" => Some("premerge_conflict"),
        "premerge_failed" => Some("premerge_failed"),
        "mainline_blocked" => Some("mainline_blocked"),
        "owner" => Some("owner"),
        "external_time" => Some("external_time"),
        "stall_warning" => Some("stall_warning"),
        "memory_wait" => Some("memory_wait"),
        "queue_paused" => Some("queue_paused"),
        _ => None,
    }
}

/// Strict whitelist for `stageDetail` enum values.
pub(crate) fn whitelist_stage_detail(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "scouting" => Some("scouting"),
        "coding" => Some("coding"),
        "accepting" => Some("accepting"),
        "reviewing" => Some("reviewing"),
        "reworking" => Some("reworking"),
        "premerging" => Some("premerging"),
        "merge_wait" => Some("merge_wait"),
        "queued" => Some("queued"),
        "blocked" => Some("blocked"),
        _ => None,
    }
}

/// Strict whitelist for work-item states (`work::STATES`).
pub(crate) fn whitelist_work_state(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "attention" => Some("attention"),
        "ready" => Some("ready"),
        "verify" => Some("verify"),
        "active" => Some("active"),
        "blocked" => Some("blocked"),
        "deferred" => Some("deferred"),
        "done" => Some("done"),
        _ => None,
    }
}

/// Strict whitelist for review verdict enum values.
pub(crate) fn whitelist_review_verdict(raw: &str) -> Option<&'static str> {
    match raw.trim() {
        "PASS" => Some("PASS"),
        "REWORK" => Some("REWORK"),
        "NEEDS_CONTROLLER" => Some("NEEDS_CONTROLLER"),
        "ENV_ERROR" => Some("ENV_ERROR"),
        _ => None,
    }
}

/// Strictly validate `YYYY-MM-DDTHH:MM:SSZ` ISO-8601 UTC timestamp.
pub(crate) fn sanitize_iso_timestamp(ts: &str) -> Option<String> {
    let ts = ts.trim();
    if ts.len() == 20
        && ts.as_bytes()[4] == b'-'
        && ts.as_bytes()[7] == b'-'
        && ts.as_bytes()[10] == b'T'
        && ts.as_bytes()[13] == b':'
        && ts.as_bytes()[16] == b':'
        && ts.as_bytes()[19] == b'Z'
        && iso_epoch(ts).is_some()
    {
        Some(ts.to_string())
    } else {
        None
    }
}

fn parse_two_digits(b: &[u8]) -> Option<u32> {
    if b.len() != 2 || !b[0].is_ascii_digit() || !b[1].is_ascii_digit() {
        return None;
    }
    Some(((b[0] - b'0') as u32) * 10 + ((b[1] - b'0') as u32))
}

fn is_valid_hh_mm(b: &[u8]) -> Option<(u32, u32)> {
    if b.len() != 5 || b[2] != b':' {
        return None;
    }
    let hh = parse_two_digits(&b[0..2])?;
    let mm = parse_two_digits(&b[3..5])?;
    if hh <= 23 && mm <= 59 {
        Some((hh, mm))
    } else {
        None
    }
}

/// Strictly validate ETA clock string: ONLY `HH:MM` or `MM-DD HH:MM`.
pub(crate) fn sanitize_clock_str(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let b = trimmed.as_bytes();
    if b.len() == 5 {
        is_valid_hh_mm(b)?;
        return Some(trimmed.to_string());
    }
    if b.len() == 11 && b[2] == b'-' && b[5] == b' ' {
        let mon = parse_two_digits(&b[0..2])?;
        let day = parse_two_digits(&b[3..5])?;
        if (1..=12).contains(&mon) && (1..=31).contains(&day) {
            is_valid_hh_mm(&b[6..11])?;
            return Some(trimmed.to_string());
        }
    }
    None
}

/// Parse a validated clock string (`HH:MM` or `MM-DD HH:MM`) into a fallback comparable key
/// when neither `p50At`/`p75At` nor `rawP50Epoch`/`rawP75Epoch` is present.
pub(crate) fn clock_fallback_sort_key(clock: &str) -> Option<i64> {
    let b = clock.as_bytes();
    if b.len() == 5 {
        let (hh, mm) = is_valid_hh_mm(b)?;
        return Some((hh * 60 + mm) as i64);
    }
    if b.len() == 11 && b[2] == b'-' && b[5] == b' ' {
        let mon = parse_two_digits(&b[0..2])?;
        let day = parse_two_digits(&b[3..5])?;
        let (hh, mm) = is_valid_hh_mm(&b[6..11])?;
        return Some(1_000_000 + (mon as i64) * 50_000 + (day as i64) * 1_440 + (hh * 60 + mm) as i64);
    }
    None
}

/// Extract a strictly typed `RedactedEta` from a nested range field (`"remaining"` for work,
/// `"toDelivered"` for runs). Never reads flat `eta.p50Clock` or `toApplied`.
pub(crate) fn redact_eta_from_nested(eta_val: &Value, nested_key: &str) -> Option<RedactedEta> {
    let eta_obj = eta_val.as_object()?;
    let stopped_clock = eta_obj
        .get("stoppedClock")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let is_prior = eta_obj
        .get("isPrior")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let range_obj = eta_obj.get(nested_key).and_then(Value::as_object);

    if range_obj.is_none() && !stopped_clock {
        return None;
    }

    let anomaly = range_obj
        .and_then(|r| r.get("anomaly"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (p50_clock, p75_clock) = if stopped_clock {
        (None, None)
    } else if let Some(r) = range_obj {
        (
            r.get("p50Clock")
                .and_then(Value::as_str)
                .and_then(sanitize_clock_str),
            r.get("p75Clock")
                .and_then(Value::as_str)
                .and_then(sanitize_clock_str),
        )
    } else {
        (None, None)
    };

    Some(RedactedEta {
        p50_clock,
        p75_clock,
        stopped_clock,
        anomaly,
        is_prior,
    })
}

/// Derive whitelisted `stageDetail` from a run JSON object.
pub(crate) fn derive_run_stage_detail(r: &Value) -> Option<&'static str> {
    let eta_stage = s(&r["eta"], "stage").trim();
    let state = s(r, "state").trim();
    let tier = s(r, "tier").trim();
    let mode = s(r, "mode").trim();

    match eta_stage {
        "blocked" => return Some("blocked"),
        "capacity_queue" | "lane_queue" => return Some("queued"),
        "rework" => return Some("reworking"),
        "review_parallel" | "review" => return Some("reviewing"),
        "accept" => return Some("accepting"),
        "premerge" => return Some("premerging"),
        "merge_wait" => return Some("merge_wait"),
        "agent_work" => {
            if tier == "scout" || state == "scouting" || mode == "scout" {
                return Some("scouting");
            }
            if tier == "review" {
                return Some("reviewing");
            }
            return Some("coding");
        }
        _ => {}
    }

    if whitelist_blocker_kind(s(&r["eta"]["blocker"], "kind")).is_some()
        || state == "blocked_mainline"
    {
        return Some("blocked");
    }
    if state == "queued" || state == "waiting" || r.get("queue").is_some_and(Value::is_object) {
        return Some("queued");
    }
    if let Some(rev_status) = r["review"]["status"].as_str().map(str::trim) {
        if rev_status == "reworking" {
            return Some("reworking");
        }
        if rev_status == "running" {
            return Some("reviewing");
        }
    }
    if state == "scouting" {
        return Some("scouting");
    }
    if matches!(state, "running" | "starting") {
        if tier == "scout" || mode == "scout" {
            return Some("scouting");
        }
        if tier == "review" {
            return Some("reviewing");
        }
        return Some("coding");
    }
    None
}

/// Derive whitelisted `stageDetail` for a `started` event payload.
pub(crate) fn derive_started_stage_detail(p: &Value) -> Option<&'static str> {
    if let Some(explicit) = p
        .get("stageDetail")
        .and_then(Value::as_str)
        .and_then(whitelist_stage_detail)
    {
        return Some(explicit);
    }
    let tier = s(p, "tier").trim();
    let mode = s(p, "mode").trim();
    match tier {
        "scout" => return Some("scouting"),
        "review" => return Some("reviewing"),
        "write" => return Some("coding"),
        _ => {}
    }
    match mode {
        "scout" | "read-only" => return Some("scouting"),
        "write" => return Some("coding"),
        _ => {}
    }
    match s(p, "stage").trim() {
        "blocked" => Some("blocked"),
        "capacity_queue" | "lane_queue" | "queued" => Some("queued"),
        "rework" => Some("reworking"),
        "review_parallel" | "review" => Some("reviewing"),
        "accept" => Some("accepting"),
        "premerge" => Some("premerging"),
        "merge_wait" => Some("merge_wait"),
        "agent_work" => Some("coding"),
        _ => None,
    }
}

/// Check if a run has a valid structured `stallWarning` object (matching `tui/data.rs`).
pub(crate) fn has_valid_stall_warning(r: &Value) -> bool {
    r.get("stallWarning")
        .or_else(|| r.get("activity").and_then(|a| a.get("stallWarning")))
        .and_then(Value::as_object)
        .and_then(|o| o.get("kind"))
        .and_then(Value::as_str)
        .is_some_and(|k| !k.trim().is_empty())
}

/// Incremental aggregator for public-only `wave` summary.
#[derive(Debug, Default)]
pub(crate) struct PublicWaveAccumulator {
    earliest_p50: Option<(i64, String)>,
    wave_p50: Option<(i64, String)>,
    wave_p75: Option<(i64, String)>,
    blocked_count: usize,
}

impl PublicWaveAccumulator {
    pub(crate) fn record_public_run(
        &mut self,
        r: &Value,
        blocker_kind: Option<&'static str>,
        eta: Option<&RedactedEta>,
    ) {
        let stopped = blocker_kind.is_some() || eta.is_some_and(|e| e.stopped_clock);
        if stopped {
            self.blocked_count += 1;
            return;
        }
        let Some(eta_redacted) = eta else {
            return;
        };
        let td = &r["eta"]["toDelivered"];
        if let Some(p50_clock) = &eta_redacted.p50_clock {
            let key = td["p50At"]
                .as_str()
                .and_then(iso_epoch)
                .or_else(|| td["rawP50Epoch"].as_i64())
                .or_else(|| clock_fallback_sort_key(p50_clock));
            if let Some(k) = key {
                match &self.earliest_p50 {
                    Some((cur, _)) if *cur <= k => {}
                    _ => self.earliest_p50 = Some((k, p50_clock.clone())),
                }
                match &self.wave_p50 {
                    Some((cur, _)) if *cur >= k => {}
                    _ => self.wave_p50 = Some((k, p50_clock.clone())),
                }
            }
        }
        if let Some(p75_clock) = &eta_redacted.p75_clock {
            let key = td["p75At"]
                .as_str()
                .and_then(iso_epoch)
                .or_else(|| td["rawP75Epoch"].as_i64())
                .or_else(|| clock_fallback_sort_key(p75_clock));
            if let Some(k) = key {
                match &self.wave_p75 {
                    Some((cur, _)) if *cur >= k => {}
                    _ => self.wave_p75 = Some((k, p75_clock.clone())),
                }
            }
        }
    }

    pub(crate) fn finish(self) -> Option<RedactedWave> {
        if self.earliest_p50.is_none()
            && self.wave_p50.is_none()
            && self.wave_p75.is_none()
            && self.blocked_count == 0
        {
            return None;
        }
        Some(RedactedWave {
            earliest_p50_clock: self.earliest_p50.map(|(_, c)| c),
            wave_p50_clock: self.wave_p50.map(|(_, c)| c),
            wave_p75_clock: self.wave_p75.map(|(_, c)| c),
            blocked_count: self.blocked_count,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn redact_clock_validation_enforces_strict_formats() {
        assert_eq!(sanitize_clock_str("22:55").as_deref(), Some("22:55"));
        assert_eq!(sanitize_clock_str("00:00").as_deref(), Some("00:00"));
        assert_eq!(sanitize_clock_str("23:59").as_deref(), Some("23:59"));
        assert_eq!(
            sanitize_clock_str("12-20 09:10").as_deref(),
            Some("12-20 09:10")
        );
        for bad in [
            "",
            "~22:55",
            "(22:55)",
            "24:00",
            "12:60",
            "00-10 09:00",
            "13-10 09:00",
            "12-00 09:00",
            "12-32 09:00",
            "22:55 /home/secret",
            "2026-12-14T14:30:00Z",
        ] {
            assert!(sanitize_clock_str(bad).is_none(), "expected reject: {bad}");
        }
    }

    #[test]
    fn redact_public_work_context_from_state_maps_index_runs_and_blocks_private() {
        let dir = std::env::temp_dir().join(format!(
            "rway-redact-state-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let work_jsonl = [
            json!({
                "id": "W10",
                "title": "Public",
                "state": "active",
                "private": false,
                "runs": ["run-from-work"]
            })
            .to_string(),
            json!({
                "id": "W11",
                "title": "Private",
                "state": "active",
                "private": true,
                "runs": ["run-priv"]
            })
            .to_string(),
            json!({
                "id": "Q5",
                "title": "Owner",
                "state": "attention",
                "private": false,
                "runs": ["run-owner"]
            })
            .to_string(),
        ]
        .join("\n")
            + "\n";
        std::fs::write(dir.join("work.jsonl"), work_jsonl).unwrap();

        let idx = json!({
            "schemaVersion": crate::index::SCHEMA_VERSION,
            "runs": {
                "/tmp/a": { "status": { "run": "run-from-index", "workId": "W10" }, "meta": {} },
                "/tmp/b": { "status": { "run": "run-priv-index", "workId": "W11" }, "meta": {} },
                "/tmp/c": { "status": { "run": "run-unknown-index", "workId": "W999" }, "meta": {} },
                "/tmp/d": { "status": { "run": "run-priv", "workId": "W10" }, "meta": {} }
            }
        });
        std::fs::write(dir.join("index.json"), idx.to_string()).unwrap();

        let ctx = PublicWorkContext::from_state(&dir);
        assert!(ctx.is_public_work("W10"));
        assert!(!ctx.is_public_work("W11"));
        assert!(!ctx.is_public_work("Q5"));
        assert!(!ctx.is_public_work("W999"));
        assert_eq!(ctx.resolve_public_work_for_run("run-from-work"), Some("W10"));
        assert_eq!(ctx.resolve_public_work_for_run("run-from-index"), Some("W10"));
        assert_eq!(ctx.resolve_public_work_for_run("run-priv-index"), None);
        assert_eq!(ctx.resolve_public_work_for_run("run-unknown-index"), None);
        assert_eq!(ctx.resolve_public_work_for_run("run-priv"), None);
        assert_eq!(ctx.resolve_public_work_for_run("run-owner"), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    fn temp_state_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rway-redact-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn cached_public_work_context_reuses_unchanged_and_invalidates_on_mutations() {
        let dir = temp_state_dir("cache-hit-inv");
        let work_path = dir.join("work.jsonl");
        let index_path = dir.join("index.json");

        let w10_pub = json!({
            "id": "W10",
            "title": "Public",
            "state": "active",
            "private": false,
            "runs": ["run-10"]
        })
        .to_string();
        std::fs::write(&work_path, format!("{w10_pub}\n")).unwrap();
        std::fs::write(
            &index_path,
            json!({
                "schemaVersion": crate::index::SCHEMA_VERSION,
                "runs": {}
            })
            .to_string(),
        )
        .unwrap();

        let mut cache = CachedPublicWorkContext::new();

        // First call loads from disk.
        {
            let ctx = cache.get(&dir).expect("initial load");
            assert!(ctx.is_public_work("W10"));
            assert_eq!(ctx.resolve_public_work_for_run("run-10"), Some("W10"));
        }
        assert_eq!(cache.load_count(), 1);
        assert!(cache.is_cached());

        // Consecutive calls with unchanged files hit cache (zero re-parse).
        for _ in 0..4 {
            let ctx = cache.get(&dir).expect("cache hit");
            assert!(ctx.is_public_work("W10"));
        }
        assert_eq!(cache.load_count(), 1);

        // Atomic inode replacement of work.jsonl flipping W10 to private and adding W12.
        let w10_priv = json!({
            "id": "W10",
            "title": "Now Secret",
            "state": "active",
            "private": true,
            "runs": ["run-10"]
        })
        .to_string();
        let w12_pub = json!({
            "id": "W12",
            "title": "New Public",
            "state": "ready",
            "private": false,
            "runs": []
        })
        .to_string();
        let tmp_work = dir.join("work.jsonl.tmp");
        std::fs::write(&tmp_work, format!("{w10_priv}\n{w12_pub}\n")).unwrap();
        std::fs::rename(&tmp_work, &work_path).unwrap();

        {
            let ctx = cache.get(&dir).expect("reload after work.jsonl change");
            assert!(!ctx.is_public_work("W10"), "W10 must immediately become private");
            assert_eq!(ctx.resolve_public_work_for_run("run-10"), None);
            assert!(ctx.is_public_work("W12"));
        }
        assert_eq!(cache.load_count(), 2);

        // Update index.json to map a run to W12 (and another to private W10).
        let tmp_idx = dir.join("index.json.tmp");
        std::fs::write(
            &tmp_idx,
            json!({
                "schemaVersion": crate::index::SCHEMA_VERSION,
                "runs": {
                    "/tmp/r12": { "status": { "run": "run-from-idx-12", "workId": "W12" }, "meta": {} },
                    "/tmp/r10": { "status": { "run": "run-from-idx-10", "workId": "W10" }, "meta": {} }
                }
            })
            .to_string(),
        )
        .unwrap();
        std::fs::rename(&tmp_idx, &index_path).unwrap();

        {
            let ctx = cache.get(&dir).expect("reload after index.json change");
            assert_eq!(
                ctx.resolve_public_work_for_run("run-from-idx-12"),
                Some("W12")
            );
            assert_eq!(ctx.resolve_public_work_for_run("run-from-idx-10"), None);
        }
        assert_eq!(cache.load_count(), 3);

        // Deleting index.json immediately invalidates.
        std::fs::remove_file(&index_path).unwrap();
        {
            let ctx = cache.get(&dir).expect("reload after index.json removal");
            assert_eq!(ctx.resolve_public_work_for_run("run-from-idx-12"), None);
            assert!(ctx.is_public_work("W12"));
        }
        assert_eq!(cache.load_count(), 4);

        // Truncating work.jsonl immediately invalidates.
        std::fs::write(&work_path, "").unwrap();
        {
            let ctx = cache.get(&dir).expect("reload after work.jsonl truncation");
            assert!(!ctx.is_public_work("W12"));
        }
        assert_eq!(cache.load_count(), 5);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cached_public_work_context_fail_closed_on_corrupt_and_unreadable_files() {
        let dir = temp_state_dir("cache-fail-closed");
        let work_path = dir.join("work.jsonl");
        let index_path = dir.join("index.json");

        let valid_work = format!(
            "{}\n",
            json!({
                "id": "W10",
                "title": "Public",
                "state": "active",
                "private": false,
                "runs": ["run-10"]
            })
        );
        let valid_index = json!({
            "schemaVersion": crate::index::SCHEMA_VERSION,
            "runs": {
                "/tmp/a": { "status": { "run": "run-idx", "workId": "W10" }, "meta": {} }
            }
        })
        .to_string();

        std::fs::write(&work_path, &valid_work).unwrap();
        std::fs::write(&index_path, &valid_index).unwrap();

        let mut cache = CachedPublicWorkContext::new();
        assert!(cache.get(&dir).unwrap().is_public_work("W10"));
        assert_eq!(cache.load_count(), 1);
        assert!(cache.is_cached());

        // 1. Corrupt work.jsonl: must return Err, clear cache, and never reuse stale cache.
        std::fs::write(&work_path, "{corrupt json\n").unwrap();
        let err = cache.get(&dir).expect_err("corrupt work.jsonl must fail closed");
        assert!(err.contains("invalid JSON"), "unexpected err: {err}");
        assert!(!cache.is_cached(), "stale cache must be cleared on error");
        assert!(
            cache.get(&dir).is_err(),
            "subsequent call while still corrupt must continue to fail closed"
        );

        // Restore valid work.jsonl and warm cache again.
        std::fs::write(&work_path, &valid_work).unwrap();
        assert!(cache.get(&dir).unwrap().is_public_work("W10"));
        assert!(cache.is_cached());

        // 2. Corrupt index.json: must return Err, clear cache, and never reuse stale cache.
        std::fs::write(&index_path, "not-valid-json").unwrap();
        let err = cache.get(&dir).expect_err("corrupt index.json must fail closed");
        assert!(err.contains("invalid JSON"), "unexpected err: {err}");
        assert!(!cache.is_cached(), "stale cache must be cleared on error");
        assert!(cache.get(&dir).is_err());

        // Restore valid index.json and warm cache again.
        std::fs::write(&index_path, &valid_index).unwrap();
        assert!(cache.get(&dir).unwrap().is_public_work("W10"));
        assert!(cache.is_cached());

        // 3. Unreadable files (chmod 000 on Unix, skipped only if running as root where chmod 000 is still readable).
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&work_path, std::fs::Permissions::from_mode(0o000)).unwrap();
            let actually_unreadable = std::fs::File::open(&work_path).is_err();
            if actually_unreadable {
                assert!(
                    cache.get(&dir).is_err(),
                    "unreadable work.jsonl must fail closed instead of hitting stale cache"
                );
                assert!(!cache.is_cached());
            }
            std::fs::set_permissions(&work_path, std::fs::Permissions::from_mode(0o644)).unwrap();

            assert!(cache.get(&dir).unwrap().is_public_work("W10"));
            assert!(cache.is_cached());

            std::fs::set_permissions(&index_path, std::fs::Permissions::from_mode(0o000)).unwrap();
            let index_unreadable = std::fs::File::open(&index_path).is_err();
            if index_unreadable {
                assert!(
                    cache.get(&dir).is_err(),
                    "unreadable index.json must fail closed instead of hitting stale cache"
                );
                assert!(!cache.is_cached());
            }
            std::fs::set_permissions(&index_path, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let _ = std::fs::remove_dir_all(&dir);
    }
}
