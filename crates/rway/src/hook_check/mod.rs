//! Unified, strictly zero-lock, zero-git, zero-subprocess Stop hook kernel
//! serving `delegate hook check --format claude|agy|json` and `delegate hook pending [--json]`.
//!
//! Shares the exact actionable-pending run classification rule with `delegate-tui`:
//! - Actionable pending runs: unapplied non-zero-change write deliveries (leaf of chain),
//!   unanswered questioning runs, unread failed/rejected/error runs (`resultReadAt` empty),
//!   unread read-only `answered` (and unread zero-change) deliveries.
//! - Non-pending runs: read `answered` / read zero-change / read failed/rejected (collected),
//!   `cleaned`, superseded ancestor rounds in a continuation chain, applied, stopped, active.

use crate::common::*;
use crate::work::{self, WorkItem};
use serde_json::{json, Value};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::env;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const DEFAULT_STALE_VERIFY_HOURS: f64 = 4.0;
pub const DEFAULT_STALE_READY_HOURS: f64 = 8.0;
pub const DEFAULT_MISSING_BRIEF_GRACE_HOURS: f64 = 1.0;
pub const DEFAULT_REMIND_COOLDOWN_HOURS: f64 = 6.0;
pub const DEFAULT_ORPHAN_TAKEOVER_HOURS: f64 = 6.0;
pub const NEW_CALLER_EVENT_WINDOW_SECS: i64 = 24 * 3600;
pub const NEW_CALLER_MAX_SEQ_LAG: u64 = 500;
pub const DEFAULT_AGY_STOP_LOOP_WINDOW_SECS: i64 = 180;
pub const AGY_STOP_SAME_INPUT_WINDOW_SECS: i64 = 30 * 60;
pub const DEFAULT_AGY_STOP_MAX_BLOCKS: u64 = 1;
pub const DEFAULT_STALL_PENETRATE_MINUTES: f64 = 30.0;
pub const DEFAULT_STALL_VERIFY_MINUTES: f64 = 30.0;
pub const TITLE_MAX_CHARS: usize = 40;
pub const DEFAULT_MAX_ACTIVE: usize = 32;
pub const DEFAULT_REPO_MAX_ACTIVE: usize = 0;

pub(crate) const UNREAD_ALERT_KINDS: &[&str] = &crate::events::ALERT_KINDS;

pub(super) fn kind_label(kind: &str) -> &str {
    match kind {
        "delivered" => "交付",
        "question" => "提问",
        "rejected" => "未通过",
        "failed" => "失败",
        "stall_warning" => "卡住提醒",
        "queue_paused" => "续派暂停",
        "review_started" => "开始审查",
        "review_verdict" => "审查判定",
        "rework_sent" => "退回返工",
        "needs_attention" => "需主控关注",
        "premerge_ready" => "预合并就绪",
        "premerge_conflict" => "预合并冲突",
        "premerge_failed" => "预合并失败",
        "premerge_cache_healed" => "预合并缓存自愈",
        "accept_blocked_mainline" => "主干阻塞",
        "accept_rerun" => "自动重验",
        "adopted" => "接手会话",
        "merge_started" => "开始合入",
        "merge_item" => "合入进度",
        "merge_done" => "合入完成",
        "radar_unchanged" => "侦察未变",
        "radar_done" => "侦察完成",
        "work_ready" => "工作项就绪",
        "work_dispatched" => "工作项自动派发",
        "work_defer_expired" => "暂缓到期",
        "work_woken" => "提前唤醒",
        "work_stale" => "工作项停滞",
        "owner_drop" => "交接投递",
        other => other,
    }
}

pub use crate::hosts::HookFormat;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EvalMode {
    Check,
    Pending,
}

/// Shared actionable-pending rule (mirrored in `delegate-tui/src/data.rs`):
/// - Counted: unapplied write delivery (non-zero-change, not superseded); questioning run;
///   failed/rejected/error run whose result has not been read (`resultReadAt` empty);
///   read-only `answered` (or zero-change delivery) whose result has not been read.
/// - Excluded: read `answered` / read zero-change / read failed/rejected; `cleaned`;
///   superseded ancestor rounds in a continuation chain; applied; stopped; active runs.
#[allow(clippy::too_many_arguments)]
pub fn is_run_pending_actionable(
    state: &str,
    mode: &str,
    applied: bool,
    cleaned: bool,
    question: bool,
    result_read: bool,
    superseded: bool,
    zero_change: bool,
) -> bool {
    if superseded || cleaned || state == "cleaned" || applied {
        return false;
    }
    if matches!(
        state,
        "running" | "starting" | "waiting" | "queued" | "scouting" | "stopped" | "blocked_mainline"
    ) {
        return false;
    }
    if question {
        return true;
    }
    if matches!(state, "delivered" | "answered") && mode == "write" {
        return if zero_change { !result_read } else { true };
    }
    !result_read
}

/// Returns `true` when `obj` has been superseded by a continuation run:
/// - a live child exists in `parents` (`parent == rid`), OR
/// - `supersededBy` is non-empty, OR
/// - `repliedBy` or `continuedBy` points to a child that is either absent from `by_id`
///   (merged/cleaned/archived or in another repo) or present in a non-aborted / terminal-converged
///   state (i.e. active, queued, delivered, answered, applied, cleaned, etc. — not a live
///   unapplied/uncleaned `stopped|crashed|malformed|launch_failed` attempt).
pub(crate) fn is_run_superseded_ref(
    obj: &Value,
    rid: &str,
    parents: &HashSet<&str>,
    by_id: &HashMap<String, &Value>,
) -> bool {
    if !rid.is_empty() && parents.contains(rid) {
        return true;
    }
    if !s(obj, "supersededBy").trim().is_empty() {
        return true;
    }
    for key in ["repliedBy", "continuedBy"] {
        let child_id = s(obj, key).trim();
        if !child_id.is_empty()
            && by_id.get(child_id).is_none_or(|child| {
                b(child, "applied")
                    || !s(child, "appliedAt").trim().is_empty()
                    || b(child, "cleaned")
                    || !matches!(
                        s(child, "state"),
                        "stopped" | "crashed" | "malformed" | "launch_failed"
                    )
            })
        {
            return true;
        }
    }
    false
}

/// Count and list actionable pending run IDs from a slice of run status JSON objects
/// using the exact shared rule (used by both `hook pending` and shared fixture tests).
pub fn classify_pending_runs(runs: &[Value]) -> Vec<String> {
    let mut by_id: HashMap<String, &Value> = HashMap::new();
    let mut parents: HashSet<&str> = HashSet::new();
    for obj in runs {
        let rid = s(obj, "run");
        if !rid.is_empty() {
            by_id.insert(rid.to_string(), obj);
        }
        let parent = s(obj, "parent");
        if !parent.is_empty() {
            parents.insert(parent);
        }
    }
    let mut out = Vec::new();
    for obj in runs {
        let rid = s(obj, "run");
        if rid.is_empty() {
            continue;
        }
        let superseded = is_run_superseded_ref(obj, rid, &parents, &by_id);
        let state = s(obj, "state");
        let mode = s(obj, "mode");
        let applied = b(obj, "applied") || !s(obj, "appliedAt").trim().is_empty();
        let cleaned = b(obj, "cleaned") || state == "cleaned";
        let replied = superseded
            || !s(obj, "repliedAt").trim().is_empty()
            || !s(obj, "scoutAdoptedBy").trim().is_empty()
            || b(obj, "scoutAdopted");
        if !s(obj, "scoutAdoptedBy").trim().is_empty() || b(obj, "scoutAdopted") {
            continue;
        }
        let question = b(obj, "question") && !replied;
        let result_read = !s(obj, "resultReadAt").trim().is_empty();
        let zero_change = is_zero_change_delivery_ref(obj, &by_id);
        if is_run_pending_actionable(
            state,
            mode,
            applied,
            cleaned,
            question,
            result_read,
            superseded,
            zero_change,
        ) {
            out.push(rid.to_string());
        }
    }
    out.sort();
    out
}

pub(crate) fn is_zero_change_delivery_ref(obj: &Value, all_by_id: &HashMap<String, &Value>) -> bool {
    if !matches!(s(obj, "state"), "delivered" | "answered") {
        return false;
    }
    if s(obj, "mode") != "write" {
        return false;
    }
    if let Some(files) = obj
        .get("pendingChanges")
        .and_then(|p| p.get("files"))
        .and_then(Value::as_u64)
    {
        return files == 0;
    }
    let cur_changes = obj
        .get("changes")
        .and_then(|c| c.get("files"))
        .and_then(Value::as_u64);
    if cur_changes.is_some_and(|n| n > 0) {
        return false;
    }
    let wt = s(obj, "worktree");
    let mut parent = s(obj, "parent").to_string();
    let mut visited = HashSet::new();
    while !parent.is_empty() && visited.insert(parent.clone()) {
        let Some(anc) = all_by_id.get(&parent) else {
            break;
        };
        if b(anc, "applied") {
            break;
        }
        if !wt.is_empty() && s(anc, "worktree") != wt {
            break;
        }
        if anc
            .get("pendingChanges")
            .and_then(|p| p.get("files"))
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
        {
            return false;
        }
        if anc
            .get("changes")
            .and_then(|c| c.get("files"))
            .and_then(Value::as_u64)
            .is_some_and(|n| n > 0)
        {
            return false;
        }
        parent = s(anc, "parent").to_string();
    }
    if let Some(files) = cur_changes {
        return files == 0;
    }
    if let Some(files) = obj.get("files").and_then(Value::as_array) {
        return files.is_empty();
    }
    false
}

pub(super) fn is_zero_change_delivery(obj: &Value, all_by_id: &HashMap<String, Value>) -> bool {
    let refs: HashMap<String, &Value> = all_by_id.iter().map(|(k, v)| (k.clone(), v)).collect();
    is_zero_change_delivery_ref(obj, &refs)
}

pub fn clip_title(text: &str, max_chars: usize) -> String {
    let clean = text.replace(['\n', '\r', '\t'], " ");
    let clean = clean.trim();
    if clean.chars().count() <= max_chars {
        return clean.to_string();
    }
    let mut out: String = clean.chars().take(max_chars).collect();
    out.push('…');
    out
}

pub(super) fn env_nonempty(name: &str) -> Option<String> {
    env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

pub(super) fn parse_pos_f64_env(name: &str, default: f64) -> f64 {
    env_nonempty(name)
        .and_then(|raw| raw.parse::<f64>().ok())
        .filter(|&v| v > 0.0 && v.is_finite())
        .unwrap_or(default)
}

pub(super) fn parse_nonneg_usize_env(name: &str) -> Option<usize> {
    env_nonempty(name).and_then(|raw| raw.parse::<usize>().ok())
}

pub(super) fn bool_or_true_str(v: &Value) -> bool {
    v.as_bool() == Some(true)
        || v.as_str()
            .is_some_and(|st| st.trim().eq_ignore_ascii_case("true"))
}

pub(super) fn positive_u64(v: &Value) -> bool {
    v.as_u64().is_some_and(|n| n > 0)
        || v.as_i64().is_some_and(|n| n > 0)
        || v.as_str()
            .and_then(|st| st.trim().parse::<u64>().ok())
            .is_some_and(|n| n > 0)
}

/// Entry guards evaluated BEFORE touching disk:
/// - Colleague env (`PI_DELEGATE_ACTIVE`, `DELEGATE_AGENT`, `DELEGATE_RUN_DIR`) -> allow
/// - Unsupported / external host (Cursor, Kilo, or unrecognized foreign payload) -> allow
/// - Loop guard (`stop_hook_active`, `continuationActive`/`continuation_active`, or `executionNum`/`execution_num` > 0) -> allow
/// - `agy` `terminationReason` non-empty and != `"NO_TOOL_CALL"` -> allow
pub fn check_entry_guards(payload: &Value, format: HookFormat) -> Option<&'static str> {
    check_entry_guards_with(payload, format, env_nonempty)
}

pub(super) fn check_entry_guards_with(
    payload: &Value,
    format: HookFormat,
    get_env: impl Fn(&str) -> Option<String>,
) -> Option<&'static str> {
    if get_env("PI_DELEGATE_ACTIVE").is_some_and(|v| v != "0" && !v.eq_ignore_ascii_case("false"))
        || get_env("DELEGATE_AGENT").is_some()
        || get_env("DELEGATE_RUN_DIR").is_some()
    {
        return Some("colleague");
    }
    match crate::hosts::detect_host_with(payload, &get_env) {
        crate::hosts::DetectedHost::Ignored(_) => return Some("unsupported_host"),
        crate::hosts::DetectedHost::Unknown => {
            if format != HookFormat::Json
                && crate::hosts::payload_has_non_cwd_keys(payload)
                && get_env("DELEGATE_CALLER").is_none()
            {
                return Some("unsupported_host");
            }
        }
        crate::hosts::DetectedHost::Supported(_) => {}
    }
    if bool_or_true_str(&payload["stop_hook_active"])
        || bool_or_true_str(&payload["continuationActive"])
        || bool_or_true_str(&payload["continuation_active"])
        || positive_u64(&payload["executionNum"])
        || positive_u64(&payload["execution_num"])
    {
        return Some("loop");
    }
    let term_reason = s(payload, "terminationReason").trim();
    if !term_reason.is_empty()
        && term_reason != "NO_TOOL_CALL"
        && matches!(format, HookFormat::Agy | HookFormat::Json)
    {
        return Some("termination");
    }
    None
}

/// Caller resolution priority:
/// `DELEGATE_CALLER` > `payload.session_id` / `payload.conversationId` > `CALLER_ENV`.
pub fn resolve_caller(payload: &Value) -> (String, String) {
    resolve_caller_with(payload, env_nonempty)
}

pub(super) fn resolve_caller_with(
    payload: &Value,
    get_env: impl Fn(&str) -> Option<String>,
) -> (String, String) {
    crate::hosts::resolve_hook_caller_with(payload, get_env)
}


mod eval;
mod format;
mod scan;
#[cfg(test)]
pub(crate) mod tests;

#[allow(unused_imports)]
pub use format::PendingItem;
pub(crate) use scan::is_caller_alive_in;
#[cfg(test)]
pub(crate) use scan::is_caller_alive_in_at;

use eval::evaluate_core;
use format::{ClaimedDisplay, TemplateKind};
use scan::{
    append_stop_log, load_auth_remind, load_work_remind, reconcile_auth_remind, save_auth_remind,
    save_work_remind,
};

fn agy_stop_guard_path(state: &Path) -> PathBuf {
    state.join("agy-stop-guard.json")
}

fn agy_stop_guard_key(caller_id: &str) -> String {
    let t = caller_id.trim();
    if t.is_empty() {
        "default".to_string()
    } else {
        t.to_string()
    }
}

fn agy_last_user_input_hash(payload: &Value) -> String {
    let raw = s(payload, "lastUserInput").trim();
    if raw.is_empty() {
        return String::new();
    }
    sha1_smol::Sha1::from(raw.as_bytes()).digest().to_string()
}

fn agy_stop_loop_window_secs() -> i64 {
    parse_pos_f64_env(
        "DELEGATE_AGY_STOP_LOOP_WINDOW_SECS",
        DEFAULT_AGY_STOP_LOOP_WINDOW_SECS as f64,
    ) as i64
}

fn agy_stop_guard_clear(state: &Path, caller_id: &str) {
    let path = agy_stop_guard_path(state);
    if !path.is_file() {
        return;
    }
    let mut doc = json(&path);
    let Some(map) = doc.as_object_mut() else {
        return;
    };
    let key = agy_stop_guard_key(caller_id);
    if map.remove(&key).is_some() {
        let _ = write_json(&path, &doc);
    }
}

/// Fallback anti-loop guard for `agy` Stop hooks when `agy` omits `continuationActive: true`
/// and `executionNum > 0` on repeated Stop invocations within the same turn / short window.
/// Returns `true` when the stop should be allowed immediately (and clears the caller's guard
/// entry so the next user turn or reactive wakeup starts fresh).
fn agy_stop_guard_check_and_clear(
    state: &Path,
    caller_id: &str,
    payload: &Value,
    now: i64,
    window_secs: i64,
) -> bool {
    let path = agy_stop_guard_path(state);
    if !path.is_file() {
        return false;
    }
    let mut doc = json(&path);
    let Some(map) = doc.as_object_mut() else {
        return false;
    };
    let key = agy_stop_guard_key(caller_id);
    let Some(rec) = map.get(&key) else {
        return false;
    };
    let blocks = rec["consecutiveBlocks"].as_u64().unwrap_or(0);
    let last_at = rec["lastBlockAt"].as_i64().unwrap_or(0);
    if blocks < DEFAULT_AGY_STOP_MAX_BLOCKS || last_at <= 0 || now < last_at {
        return false;
    }
    let elapsed = now - last_at;
    let cur_hash = agy_last_user_input_hash(payload);
    let prev_hash = s(rec, "lastUserInputHash").trim();
    let same_turn = if !cur_hash.is_empty() && !prev_hash.is_empty() {
        cur_hash == prev_hash && elapsed <= AGY_STOP_SAME_INPUT_WINDOW_SECS
    } else {
        elapsed <= window_secs
    };
    if !same_turn {
        return false;
    }
    map.remove(&key);
    let _ = write_json(&path, &doc);
    true
}

fn agy_stop_guard_record_block(state: &Path, caller_id: &str, payload: &Value, now: i64) {
    let _ = fs::create_dir_all(state);
    let path = agy_stop_guard_path(state);
    let mut doc = json(&path);
    if !doc.is_object() {
        doc = json!({});
    }
    let key = agy_stop_guard_key(caller_id);
    let cutoff = now - 86_400;
    let cur_hash = agy_last_user_input_hash(payload);
    if let Some(map) = doc.as_object_mut() {
        let prev_blocks = map
            .get(&key)
            .filter(|rec| {
                let last_at = rec["lastBlockAt"].as_i64().unwrap_or(0);
                let prev_hash = s(rec, "lastUserInputHash").trim();
                last_at > 0
                    && now >= last_at
                    && (cur_hash.is_empty() || prev_hash.is_empty() || prev_hash == cur_hash)
                    && (now - last_at) <= AGY_STOP_SAME_INPUT_WINDOW_SECS
            })
            .and_then(|rec| rec["consecutiveBlocks"].as_u64())
            .unwrap_or(0);
        map.retain(|k, v| k == &key || v["lastBlockAt"].as_i64().is_some_and(|t| t >= cutoff));
        let mut entry = json!({
            "lastBlockAt": now,
            "consecutiveBlocks": prev_blocks.saturating_add(1),
        });
        if !cur_hash.is_empty() {
            entry["lastUserInputHash"] = json!(cur_hash);
        }
        map.insert(key, entry);
    }
    let _ = write_json(&path, &doc);
}

fn emit_allow(format: HookFormat, guard: Option<&str>) {
    let decision = crate::hosts::StopDecision::Allow {
        guard: guard.map(str::to_string),
        disk_reminder: None,
    };
    if let Some(line) = crate::hosts::render_stop_decision(format, &decision, None) {
        println!("{line}");
    }
}

/// CLI entrypoint for `delegate hook check [--format claude|agy|codex|json] [--cwd PATH]`.
pub fn check_cmd(args: &[String]) -> Res<i32> {
    let mut format = HookFormat::Claude;
    let mut cwd_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--format" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --format: expected claude|agy|codex|json")?
                    }
                };
                format = HookFormat::parse(&raw).ok_or_else(|| {
                    format!("invalid --format '{raw}' (expected: claude, agy, codex, json)")
                })?;
            }
            "--cwd" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --cwd: expected a path")?
                    }
                };
                cwd_override = Some(raw);
            }
            "--json" => format = HookFormat::Json,
            _ => {
                return Err(unrecognized_arg(
                    a,
                    &["--format", "--cwd", "--json"],
                    "delegate hook check [--format claude|agy|codex|json] [--cwd PATH] [--json]",
                ));
            }
        }
        i += 1;
    }

    // Read stdin payload as raw bytes (empty stdin treated as `{}`; I/O error, non-UTF8,
    // or malformed non-empty JSON fails open with exit 0).
    let mut stdin_bytes = Vec::new();
    if io::stdin().read_to_end(&mut stdin_bytes).is_err() {
        emit_allow(format, Some("io_error"));
        return Ok(0);
    }
    let Ok(stdin_raw) = String::from_utf8(stdin_bytes) else {
        emit_allow(format, Some("invalid_payload"));
        return Ok(0);
    };
    let trimmed = stdin_raw.trim();
    let payload: Value = if trimmed.is_empty() {
        json!({})
    } else {
        match serde_json::from_str::<Value>(trimmed) {
            Ok(v) if v.is_object() => v,
            _ => {
                emit_allow(format, Some("invalid_payload"));
                return Ok(0);
            }
        }
    };

    if let Some(guard) = check_entry_guards(&payload, format) {
        if format == HookFormat::Agy && matches!(guard, "loop" | "termination") {
            let (caller_id, _) = resolve_caller(&payload);
            agy_stop_guard_clear(&state_dir(), &caller_id);
        }
        emit_allow(format, Some(guard));
        return Ok(0);
    }

    let cwd = cwd_override
        .or_else(|| {
            let p = s(&payload, "cwd").trim();
            (!p.is_empty()).then(|| p.to_string())
        })
        .unwrap_or_else(|| {
            env::current_dir()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        });

    let state = state_dir();
    let cache = cache_dir();
    let now = epoch() as i64;
    if format == HookFormat::Agy {
        let (caller_id, _) = resolve_caller(&payload);
        if agy_stop_guard_check_and_clear(
            &state,
            &caller_id,
            &payload,
            now,
            agy_stop_loop_window_secs(),
        ) {
            emit_allow(format, Some("loop_fallback"));
            return Ok(0);
        }
    }
    let out = evaluate_core(&state, &cache, &payload, &cwd, now, EvalMode::Check);
    reconcile_auth_remind(&state, &out.active_auth_fail_keys, now);
    if !out.fresh_table_keys.is_empty() {
        let mut table_remind = crate::tables::TableRemindState::load(&state);
        table_remind.reconcile_disappeared_alerts(
            &state,
            &out.fresh_table_keys,
            &out.active_table_alert_keys,
            now,
        );
    }
    let auto_prune = if out.allow_cross_session {
        crate::disk::try_auto_prune_for_stop(&state, &cache, now)
    } else {
        None
    };
    let mut disk_health = crate::disk::inspect_readonly(&state, &cache, now);
    if let Some(crate::disk::AutoPruneOutcome::Pruned { ref report, .. }) = auto_prune {
        if crate::disk::has_fake_space_override() {
            disk_health.apply_prune_report_space(report);
        }
    }
    let disk_note = if out.allow_cross_session {
        disk_health.format_stop_reminder_throttled(&state, now, auto_prune.as_ref())
    } else {
        None
    };

    let Some(top) = out.items.first() else {
        if format == HookFormat::Agy {
            agy_stop_guard_clear(&state, &out.caller_id);
        }
        let decision = crate::hosts::StopDecision::Allow {
            guard: None,
            disk_reminder: disk_note,
        };
        let mut extra = json!({
            "diskHealth": disk_health.to_json(),
        });
        if !out.claimed_items.is_empty() {
            extra["claimed"] = json!(out
                .claimed_items
                .iter()
                .map(ClaimedDisplay::to_json)
                .collect::<Vec<_>>());
        }
        if !out.table_warnings.is_empty() {
            extra["tableWarnings"] = json!(out.table_warnings);
        }
        if let Some(line) = crate::hosts::render_stop_decision(format, &decision, Some(&extra)) {
            println!("{line}");
        }
        return Ok(0);
    };

    let remaining = out.items.len().saturating_sub(1);
    let next_cmd = top.next_command(format);
    let mut reason = top.format_block_reason(remaining, format);
    if let Some(ref note) = disk_note {
        reason.push_str(" | ");
        reason.push_str(note);
    }

    // Requirement E: ONLY the single displayed work item is recorded in `work-remind.json`.
    if let Some(ref wid) = top.work_id_for_cooldown {
        let mut remind_map = load_work_remind(&state);
        let caller_key = if out.caller_id.is_empty() {
            "default".to_string()
        } else {
            out.caller_id.clone()
        };
        remind_map
            .entry(wid.clone())
            .or_default()
            .insert(caller_key, now);
        save_work_remind(&state, &remind_map, now);
    }
    if let TemplateKind::TableAlert {
        ref cooldown_key, ..
    } = top.template
    {
        let mut table_remind = crate::tables::TableRemindState::load(&state);
        let caller_key = if out.caller_id.is_empty() {
            "default"
        } else {
            out.caller_id.as_str()
        };
        table_remind.record_reminded(cooldown_key, caller_key, now);
        let _ = table_remind.save(&state, now);
    }
    if let TemplateKind::AuthFailed { ref dedup_key, .. } = top.template {
        let mut remind_map = load_auth_remind(&state);
        let caller_key = if out.caller_id.is_empty() {
            "default".to_string()
        } else {
            out.caller_id.clone()
        };
        remind_map
            .entry(dedup_key.clone())
            .or_default()
            .insert(caller_key, now);
        save_auth_remind(&state, &remind_map, now);
    }

    if format == HookFormat::Agy {
        agy_stop_guard_record_block(&state, &out.caller_id, &payload, now);
    }
    append_stop_log(&state, top.stop_log_record(format), now);

    let decision = crate::hosts::StopDecision::Block {
        reason,
        next_cmd,
        remaining,
        total: out.items.len(),
    };
    let mut extra = json!({
        "item": top.to_json(format),
        "pendingRunCount": out.pending_runs.len(),
        "controllerPendingCount": out.controller_pending_runs.len(),
        "stalePendingCount": out.stale_pending_runs.len(),
        "diskHealth": disk_health.to_json(),
    });
    if !out.table_warnings.is_empty() {
        extra["tableWarnings"] = json!(out.table_warnings);
    }
    if let Some(ref note) = disk_note {
        extra["diskReminder"] = json!(note);
    }
    if let Some(line) = crate::hosts::render_stop_decision(format, &decision, Some(&extra)) {
        println!("{line}");
    }
    Ok(0)
}

/// CLI entrypoint for `delegate hook pending [--json] [--cwd PATH]`.
/// Strictly read-only, zero locks, zero git, zero subprocesses.
pub fn pending_cmd(args: &[String]) -> Res<i32> {
    let mut json_mode = crate::output::json_enabled();
    let mut cwd_override: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--json" => json_mode = true,
            "--cwd" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --cwd: expected a path")?
                    }
                };
                cwd_override = Some(raw);
            }
            _ => {
                return Err(unrecognized_arg(
                    a,
                    &["--json", "--cwd"],
                    "delegate hook pending [--json] [--cwd PATH]",
                ));
            }
        }
        i += 1;
    }

    let cwd = cwd_override.unwrap_or_else(|| {
        env::current_dir()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default()
    });
    let state = state_dir();
    let cache = cache_dir();
    let now = epoch() as i64;
    let payload = json!({ "cwd": cwd });
    let out = evaluate_core(&state, &cache, &payload, &cwd, now, EvalMode::Pending);
    let disk_health = crate::disk::inspect_readonly(&state, &cache, now);

    if json_mode {
        let items_json: Vec<Value> = out
            .items
            .iter()
            .map(|it| it.to_json(HookFormat::Json))
            .collect();
        let claimed_json: Vec<Value> = out
            .claimed_items
            .iter()
            .map(ClaimedDisplay::to_json)
            .collect();
        let mut doc = json!({
            "total": out.items.len(),
            "pendingRunCount": out.pending_runs.len(),
            "pendingRuns": out.pending_runs,
            "controllerPendingCount": out.controller_pending_runs.len(),
            "controllerPendingRuns": out.controller_pending_runs,
            "stalePendingCount": out.stale_pending_runs.len(),
            "stalePendingRuns": out.stale_pending_runs,
            "claimedCount": claimed_json.len(),
            "claimed": claimed_json,
            "items": items_json,
            "diskHealth": disk_health.to_json(),
        });
        if !out.table_warnings.is_empty() {
            doc["tableWarnings"] = json!(out.table_warnings);
        }
        println!("{doc}");
    } else if out.items.is_empty() {
        println!("当前没有待处理项。");
        for c in &out.claimed_items {
            println!("  [{}] {} · {}（不阻塞，到期自动复提醒）", c.target, c.title, c.label);
        }
        if let Some(note) = disk_health.format_stop_reminder() {
            println!("{note}");
        }
    } else {
        println!("待处理 {} 件（按优先级）：", out.items.len());
        for item in &out.items {
            println!("{}", item.format_pending_line());
        }
        for c in &out.claimed_items {
            println!("  [{}] {} · {}（不阻塞）", c.target, c.title, c.label);
        }
        if let Some(note) = disk_health.format_stop_reminder() {
            println!("{note}");
        }
    }
    Ok(0)
}


