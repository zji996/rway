//! Shared P7 positive-whitelist redaction primitives for `snapshot --json --redact`
//! and `events --json --redact`.
//!
//! All public progress projections are constructed via explicit typed structs;
//! internal ETA / blocker / run objects are never cloned into redacted output.

use crate::common::*;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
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

    /// Build the positive public work context from `<state>/work.jsonl` and `<state>/index.json`.
    pub(crate) fn from_state(state: &Path) -> Self {
        let work_items = crate::work::load_readonly_in(state);
        let mut non_public_runs: HashSet<String> = HashSet::new();
        for w in &work_items {
            if !is_public_work_item(w) {
                for rid in &w.runs {
                    let rid = rid.trim();
                    if !rid.is_empty() {
                        non_public_runs.insert(rid.to_string());
                    }
                }
            }
        }

        let mut ctx = Self::from_work_items(&work_items);
        let idx = crate::index::load_index(state);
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
        ctx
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
}
