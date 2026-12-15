//! Machine-wide append-only event stream (`<state_dir>/events.jsonl`), monotonic sequence
//! numbers, read cursors (`cursors.json`), rebuild from run metadata, `delegate events`,
//! and cursor-based `delegate wait --since SEQ`.
use crate::common::*;
use crate::runs;
use serde_json::{json, Value};
use std::collections::{BTreeSet, HashMap, HashSet};
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Event kinds that require controller attention and trigger the Stop hook race lock
/// when unread past the controller's cursor.
pub const ALERT_KINDS: [&str; 13] = [
    "delivered",
    "question",
    "rejected",
    "failed",
    "stall_warning",
    "queue_paused",
    "needs_attention",
    "premerge_conflict",
    "premerge_failed",
    "work_ready",
    "work_defer_expired",
    "work_stale",
    "owner_drop",
];

/// Whether an event record requires controller attention for cursor advancement & Stop hook.
pub fn is_alert_event(ev: &Value) -> bool {
    let kind = s(ev, "kind");
    ALERT_KINDS.contains(&kind)
        || (kind == "review_verdict" && s(&ev["payload"], "verdict") == "NEEDS_CONTROLLER")
        || (kind == "work_woken" && s(&ev["payload"], "trigger") != "manual")
}

pub fn events_path() -> PathBuf {
    state_dir().join("events.jsonl")
}

/// Rotate `<state>/events.jsonl` when it exceeds 8 MiB by archiving contiguous old events
/// (> 14 days old and strictly earlier than all active read cursors) into
/// `<state>/archive/events/events-<from_seq>-<to_seq>.jsonl.gz` (P11 lossless archive).
/// When the 14-day threshold cannot roll any prefix out of an oversized (>8 MiB) log,
/// falls back to keeping the recent 48h (and at least 2,000 tail events in the hot file).
pub const EVENTS_ROTATE_THRESHOLD_BYTES: u64 = 8 * 1024 * 1024;
pub const EVENTS_ARCHIVE_MIN_AGE_SECS: i64 = 14 * 86_400;
pub const EVENTS_FALLBACK_MIN_AGE_SECS: i64 = 48 * 3600;
pub const EVENTS_CURSOR_ACTIVE_WINDOW_SECS: i64 = 48 * 3600;
pub const EVENTS_FALLBACK_KEEP_TAIL_LINES: usize = 2_000;

pub fn events_archive_dir(state: &Path) -> PathBuf {
    state.join("archive").join("events")
}

fn parse_archive_segment_name(name: &str) -> Option<(u64, u64, bool)> {
    let (core, is_gz) = if let Some(s) = name.strip_suffix(".jsonl.gz") {
        (s, true)
    } else {
        let s = name.strip_suffix(".jsonl")?;
        (s, false)
    };
    let rest = core.strip_prefix("events-")?;
    let (from_s, to_s) = rest.split_once('-')?;
    let from_seq = from_s.parse::<u64>().ok()?;
    let to_seq = to_s.parse::<u64>().ok()?;
    (from_seq <= to_seq).then_some((from_seq, to_seq, is_gz))
}

fn read_archive_segment_lines(path: &Path, is_gz: bool) -> Option<String> {
    if !is_gz {
        return fs::read_to_string(path).ok();
    }
    let out = std::process::Command::new("gzip")
        .arg("-dc")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    Some(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn read_archived_events_since(
    state: &Path,
    since: u64,
    upper_exclusive: Option<u64>,
) -> Vec<Value> {
    let dir = events_archive_dir(state);
    let Ok(rd) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut segments: Vec<(u64, u64, bool, PathBuf)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name();
            let name_str = name.to_str()?;
            let (from_seq, to_seq, is_gz) = parse_archive_segment_name(name_str)?;
            if to_seq <= since {
                return None;
            }
            if upper_exclusive.is_some_and(|hi| from_seq >= hi) {
                return None;
            }
            Some((from_seq, to_seq, is_gz, e.path()))
        })
        .collect();
    if segments.is_empty() {
        return Vec::new();
    }
    segments.sort_by_key(|(from, to, _, _)| (*from, *to));
    let mut out = Vec::new();
    let mut seen_max = since;
    for (_, _, is_gz, path) in segments {
        let Some(text) = read_archive_segment_lines(&path, is_gz) else {
            continue;
        };
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            let Some(seq) = v["seq"].as_u64() else {
                continue;
            };
            if seq > seen_max && upper_exclusive.is_none_or(|hi| seq < hi) {
                seen_max = seq;
                out.push(v);
            }
        }
    }
    out
}

fn min_active_cursor_seq(state: &Path, now_ep: i64, active_window_secs: i64) -> Option<u64> {
    let doc = load_cursors_doc(state);
    let mut min_seq: Option<u64> = None;
    let mut consider = |entry: &Value| {
        let seq = entry["seq"].as_u64().unwrap_or(0);
        if seq == 0 {
            return;
        }
        let updated = s(entry, "updatedAt").trim();
        let is_active = !updated.is_empty()
            && iso_epoch(updated)
                .is_some_and(|ts| now_ep <= 0 || now_ep.saturating_sub(ts) <= active_window_secs);
        if is_active {
            min_seq = Some(min_seq.map_or(seq, |cur| cur.min(seq)));
        }
    };
    consider(&doc["default"]);
    if let Some(callers) = doc["callers"].as_object() {
        for entry in callers.values() {
            consider(entry);
        }
    }
    min_seq
}

fn write_archive_segment(dir: &Path, from_seq: u64, to_seq: u64, content: &[u8]) -> Res<PathBuf> {
    fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let gz_path = dir.join(format!("events-{from_seq}-{to_seq}.jsonl.gz"));
    let tmp = atomic_tmp_path(&gz_path);
    let compressed = (|| -> io::Result<bool> {
        let output = fs::File::create(&tmp)?;
        let mut child = std::process::Command::new("gzip")
            .arg("-c")
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::from(output))
            .stderr(std::process::Stdio::null())
            .spawn()?;
        if let Some(stdin) = child.stdin.take() {
            crate::common::write_child_stdin(stdin, content)?;
        }
        let status = child.wait()?;
        if status.success() {
            if let Ok(f) = fs::File::open(&tmp) {
                let _ = f.sync_data();
            }
        }
        Ok(status.success())
    })();
    match compressed {
        Ok(true) => {
            fs::rename(&tmp, &gz_path).map_err(|e| e.to_string())?;
            Ok(gz_path)
        }
        _ => {
            let _ = fs::remove_file(&tmp);
            let plain_path = dir.join(format!("events-{from_seq}-{to_seq}.jsonl"));
            let plain_tmp = atomic_tmp_path(&plain_path);
            let mut f = fs::File::create(&plain_tmp).map_err(|e| e.to_string())?;
            f.write_all(content).map_err(|e| e.to_string())?;
            let _ = f.sync_data();
            drop(f);
            fs::rename(&plain_tmp, &plain_path).map_err(|e| e.to_string())?;
            Ok(plain_path)
        }
    }
}

/// Losslessly roll old events (>14d and earlier than all active cursors) out of
/// `<state>/events.jsonl` when the file exceeds 8 MiB. Safe to invoke from `_gc-worker`.
pub fn rotate_old_events_in(state: &Path) -> Res<Option<PathBuf>> {
    rotate_old_events_in_at(
        state,
        epoch() as i64,
        EVENTS_ROTATE_THRESHOLD_BYTES,
        EVENTS_ARCHIVE_MIN_AGE_SECS,
    )
}

pub(crate) fn rotate_old_events_in_at(
    state: &Path,
    now_ep: i64,
    threshold_bytes: u64,
    min_age_secs: i64,
) -> Res<Option<PathBuf>> {
    rotate_old_events_in_at_with_tail(
        state,
        now_ep,
        threshold_bytes,
        min_age_secs,
        EVENTS_FALLBACK_KEEP_TAIL_LINES,
    )
}

pub(crate) fn rotate_old_events_in_at_with_tail(
    state: &Path,
    now_ep: i64,
    threshold_bytes: u64,
    min_age_secs: i64,
    fallback_keep_tail_lines: usize,
) -> Res<Option<PathBuf>> {
    let events_file = state.join("events.jsonl");
    if fs::metadata(&events_file).map(|m| m.len()).unwrap_or(0) <= threshold_bytes {
        return Ok(None);
    }
    let _guard = crate::locks::acquire_state(state).map_err(|e| e.to_string())?;
    if fs::metadata(&events_file).map(|m| m.len()).unwrap_or(0) <= threshold_bytes {
        return Ok(None);
    }

    let cursor_window = min_age_secs.min(EVENTS_CURSOR_ACTIVE_WINDOW_SECS);
    let min_cursor = min_active_cursor_seq(state, now_ep, cursor_window);
    let f = OpenOptions::new()
        .read(true)
        .open(&events_file)
        .map_err(|e| e.to_string())?;
    let reader = BufReader::new(f);

    let mut lines: Vec<String> = Vec::new();
    for line_res in reader.lines() {
        let line = line_res.map_err(|e| e.to_string())?;
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            lines.push(trimmed.to_string());
        }
    }

    let find_archive_prefix =
        |cutoff_ep: i64, max_archive_lines: usize| -> Option<(usize, u64, u64)> {
            let mut first_seq: Option<u64> = None;
            let mut last_seq: u64 = 0;
            let mut count = 0usize;
            for trimmed in lines.iter().take(max_archive_lines) {
                let eligible = serde_json::from_str::<Value>(trimmed).ok().and_then(|v| {
                    let seq = v["seq"].as_u64()?;
                    let ts = iso_epoch(s(&v, "at"))?;
                    let old_enough = ts < cutoff_ep;
                    let before_cursor = min_cursor.is_none_or(|c| seq < c);
                    (old_enough && before_cursor).then_some(seq)
                });
                let Some(seq) = eligible else {
                    break;
                };
                if first_seq.is_none() {
                    first_seq = Some(seq);
                }
                last_seq = seq;
                count += 1;
            }
            first_seq.map(|from| (count, from, last_seq))
        };

    let cutoff_primary = now_ep.saturating_sub(min_age_secs);
    let mut split = find_archive_prefix(cutoff_primary, lines.len());
    if split.is_none() {
        let fallback_age = min_age_secs.min(EVENTS_FALLBACK_MIN_AGE_SECS);
        let cutoff_fallback = now_ep.saturating_sub(fallback_age);
        let max_archive = lines.len().saturating_sub(fallback_keep_tail_lines);
        if max_archive > 0 {
            split = find_archive_prefix(cutoff_fallback, max_archive);
        }
    }

    let Some((archive_count, from_seq, last_archived_seq)) = split else {
        return Ok(None);
    };
    let mut archive_buf = Vec::new();
    for trimmed in &lines[..archive_count] {
        archive_buf.extend_from_slice(trimmed.as_bytes());
        archive_buf.push(b'\n');
    }
    let mut keep_buf = Vec::new();
    for trimmed in &lines[archive_count..] {
        keep_buf.extend_from_slice(trimmed.as_bytes());
        keep_buf.push(b'\n');
    }

    let archive_path = write_archive_segment(
        &events_archive_dir(state),
        from_seq,
        last_archived_seq,
        &archive_buf,
    )?;

    // Preserve monotonic seq even if keep_buf is empty.
    let seq_file = state.join("events.seq");
    let preserved_seq = current_max_seq_locked(&events_file, &seq_file).max(last_archived_seq);
    let _ = atomic_write(&seq_file, format!("{preserved_seq}\n"));

    let tmp_events = atomic_tmp_path(&events_file);
    let mut out_f = fs::File::create(&tmp_events).map_err(|e| e.to_string())?;
    out_f.write_all(&keep_buf).map_err(|e| e.to_string())?;
    let _ = out_f.sync_data();
    drop(out_f);
    fs::rename(&tmp_events, &events_file).map_err(|e| e.to_string())?;

    Ok(Some(archive_path))
}

/// Resolve a canonical repository root path string for a run's `meta.json`.
pub fn repo_for_meta(meta: &Value) -> String {
    let src = crate::history::source_root_for_meta(meta);
    if !src.is_empty() {
        return fs::canonicalize(&src)
            .unwrap_or_else(|_| PathBuf::from(&src))
            .to_string_lossy()
            .into_owned();
    }
    let cwd = std::env::current_dir().unwrap_or_default();
    if let Some(top) = git_top(&cwd) {
        return fs::canonicalize(&top)
            .unwrap_or(top)
            .to_string_lossy()
            .into_owned();
    }
    String::new()
}

pub fn repo_for_run(run: &Path) -> String {
    let meta = json(run.join("meta.json"));
    if meta.is_object() {
        repo_for_meta(&meta)
    } else {
        String::new()
    }
}

pub fn run_id_for(run: &Path, meta: &Value) -> String {
    let id = s(meta, "run");
    if !id.is_empty() {
        id.to_string()
    } else {
        run.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }
}

fn last_seq_from_file(path: &Path) -> u64 {
    let Ok(mut f) = OpenOptions::new().read(true).open(path) else {
        return 0;
    };
    let Ok(len) = f.metadata().map(|m| m.len()) else {
        return 0;
    };
    if len == 0 {
        return 0;
    }
    let back = len.min(16 * 1024);
    let _ = f.seek(SeekFrom::End(-(back as i64)));
    let mut buf = String::new();
    let _ = io::Read::read_to_string(&mut f, &mut buf);
    for line in buf.lines().rev() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
            if let Some(seq) = v["seq"].as_u64() {
                return seq;
            }
        }
    }
    0
}

fn current_max_seq_locked(events_file: &Path, seq_file: &Path) -> u64 {
    let from_seq = read(seq_file).trim().parse::<u64>().unwrap_or(0);
    let from_log = last_seq_from_file(events_file);
    from_seq.max(from_log)
}

/// Latest sequence number currently recorded in `<state>/events.jsonl` (0 if empty/missing).
pub fn latest_seq_in(state: &Path) -> u64 {
    let from_seq = read(state.join("events.seq"))
        .trim()
        .parse::<u64>()
        .unwrap_or(0);
    let from_log = last_seq_from_file(&state.join("events.jsonl"));
    from_seq.max(from_log)
}

/// Latest sequence number currently recorded in `events.jsonl` (0 if empty/missing).
pub fn latest_seq() -> u64 {
    latest_seq_in(&state_dir())
}

/// Build the standard `started` event payload from `meta.json`.
pub fn started_payload(meta: &Value, from_queue: bool) -> Value {
    let mut payload = json!({
        "name": s(meta, "name"),
        "mode": s(meta, "mode"),
        "tier": meta["tier"],
        "model": meta["model"],
        "parent": meta["parent"],
    });
    if !s(meta, "class").is_empty() {
        payload["class"] = meta["class"].clone();
    }
    if !s(meta, "thinking").is_empty() {
        payload["thinking"] = meta["thinking"].clone();
    }
    if !s(meta, "workId").is_empty() {
        payload["workId"] = meta["workId"].clone();
    }
    if from_queue {
        payload["fromQueue"] = json!(true);
    }
    payload
}

/// Append one event to `<state_dir>/events.jsonl` with a strictly monotonic `seq`.
/// Write failures only print a diagnostic to stderr and never fail or block a run.
pub fn emit(run: &str, repo: &str, kind: &str, payload: Value) -> Option<u64> {
    match emit_in(&state_dir(), run, repo, kind, payload) {
        Ok(seq) => Some(seq),
        Err(err) => {
            eprintln!("{cli}: event stream write failed ({kind}): {err}", cli = crate::common::cli_name());
            None
        }
    }
}

pub fn emit_in(state: &Path, run: &str, repo: &str, kind: &str, payload: Value) -> Res<u64> {
    fs::create_dir_all(state).map_err(|e| e.to_string())?;
    let _guard = crate::locks::acquire_state(state).map_err(|e| e.to_string())?;
    let events_file = state.join("events.jsonl");
    let seq_file = state.join("events.seq");
    let next_seq = current_max_seq_locked(&events_file, &seq_file).saturating_add(1);
    let record = json!({
        "seq": next_seq,
        "at": iso(),
        "run": run,
        "repo": repo,
        "kind": kind,
        "payload": if payload.is_object() { payload } else { json!({}) },
    });
    let line = format!("{record}\n");
    append_synced(&events_file, &line)?;
    let _ = atomic_write(&seq_file, format!("{next_seq}\n"));
    Ok(next_seq)
}

fn build_cmd_out_event_payload(meta: &Value, summary: &Value) -> Option<Value> {
    let co = &summary["cmdOut"];
    if !co.is_object() {
        return None;
    }
    let author_input_tokens = crate::runs::effective_tokens_delta(summary)
        .map(|tok| n(&tok, "input").saturating_add(n(&tok, "cacheRead")))
        .unwrap_or(0);
    let is_first_round = s(meta, "parent").is_empty() && meta["rework"].is_null();
    let has_accept = is_first_round
        && summary["accept"].is_object()
        && !b(&summary["accept"], "notExecuted");
    let accept_first_pass = has_accept
        && b(&summary["accept"], "ok")
        && summary["review"]["reworkRounds"].as_u64().unwrap_or(0) == 0;
    Some(json!({
        "group": co["group"],
        "enabled": co["enabled"],
        "triggers": co["triggers"],
        "truncatedBytes": co["truncatedBytes"],
        "authorSteps": co["authorSteps"],
        "compileTestSteps": co["compileTestSteps"],
        "authorInputTokens": author_input_tokens,
        "hasAccept": has_accept,
        "acceptFirstPass": accept_first_pass,
    }))
}

/// Emit the terminal run event for `finish_run` (`delivered` / `question` / `rejected` / `stopped` / `failed`).
pub fn emit_run_finished(run: &Path, meta: &Value, summary: &Value) {
    let run_id = run_id_for(run, meta);
    let repo = repo_for_meta(meta);
    let state = s(summary, "state");
    let name = s(meta, "name");
    let mode = s(meta, "mode");
    let question = b(summary, "question");

    let kind = if question {
        "question"
    } else if b(summary, "policyRefused") {
        "needs_attention"
    } else if state == "delivered" || state == "answered" {
        "delivered"
    } else if state == "stopped" {
        "stopped"
    } else if state == "blocked_mainline" {
        "accept_blocked_mainline"
    } else if state == "rejected" {
        "rejected"
    } else {
        "failed"
    };

    let mut payload = json!({
        "name": name,
        "state": state,
        "mode": mode,
    });
    if !s(meta, "workId").trim().is_empty() {
        payload["workId"] = json!(s(meta, "workId").trim());
    }
    if state == "blocked_mainline" && summary["mainlineBlock"].is_object() {
        let mb = &summary["mainlineBlock"];
        payload["blockingFiles"] = mb["blockingFiles"].clone();
        payload["failedLayers"] = mb["failedLayers"].clone();
        payload["baseHead"] = mb["blockedBaseHead"].clone();
        if !s(mb, "logFile").is_empty() {
            payload["logFile"] = mb["logFile"].clone();
        }
    }
    if b(summary, "policyRefused") {
        payload["policyRefused"] = json!(true);
        payload["reason"] = json!("policyRefused");
        payload["detail"] = json!("结论被模型服务拒绝");
    }
    let change_totals = if summary["pendingChanges"].is_object() {
        &summary["pendingChanges"]
    } else {
        &summary["changes"]
    };
    if change_totals["files"].as_u64().is_some() {
        payload["files"] = change_totals["files"].clone();
        payload["added"] = change_totals["added"].clone();
        payload["deleted"] = change_totals["deleted"].clone();
        if n(change_totals, "renamed") > 0 {
            payload["renamed"] = change_totals["renamed"].clone();
        }
    }
    if summary["accept"].is_object() {
        payload["acceptOk"] = summary["accept"]["ok"].clone();
        payload["acceptLabel"] = json!(crate::accept::human_accept_label(
            &summary["accept"],
            b(summary, "infrastructureFailure"),
        ));
    }
    if summary["review"].is_object() {
        if !s(&summary["review"], "verdict").is_empty() {
            payload["reviewVerdict"] = summary["review"]["verdict"].clone();
        } else if b(&summary["review"], "cancelled") {
            payload["reviewVerdict"] = json!("cancelled");
        }
    }
    if summary["card"].is_object() {
        payload["card"] = summary["card"].clone();
    }
    if let Some(co) = build_cmd_out_event_payload(meta, summary) {
        payload["cmdOut"] = co;
    }
    if let Some(pm) = crate::premerge::status_for_run(run, meta, summary, None) {
        payload["premerge"] = pm;
    }
    if mode == "write" && kind == "delivered" {
        payload["next"] = json!(format!("{cli} card {run_id}", cli = crate::common::cli_name()));
    }
    if !s(summary, "error").is_empty() {
        payload["error"] = json!(clip(s(summary, "error"), 200));
    }
    if question {
        payload["question"] = json!(true);
    }
    emit(&run_id, &repo, kind, payload);
}

/// Read all events from `events.jsonl` with `seq > since`.
pub fn read_since(since: u64) -> Vec<Value> {
    read_since_in(&state_dir(), since)
}

fn file_sig(path: &Path) -> Option<(i64, i64, u64)> {
    let m = fs::metadata(path).ok()?;
    Some((m.mtime(), m.mtime_nsec(), m.len()))
}

pub fn read_since_in(state: &Path, since: u64) -> Vec<Value> {
    let path = state.join("events.jsonl");
    if since == 0 {
        let mut active = Vec::new();
        if let Ok(f) = OpenOptions::new().read(true).open(&path) {
            let reader = BufReader::new(f);
            for line in reader.lines().map_while(Result::ok) {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if v["seq"].as_u64().is_some_and(|seq| seq > since) {
                    active.push(v);
                }
            }
        }
        let first_active_seq = active.first().and_then(|v| v["seq"].as_u64());
        let mut archived = read_archived_events_since(state, 0, first_active_seq);
        archived.extend(active);
        return archived;
    }

    // `events.jsonl` has strictly monotonic `seq`: read growing chunks from EOF and stop as soon
    // as we cross `seq <= since`, avoiding full-file scans on multi-megabyte event logs.
    let Ok(mut f) = OpenOptions::new().read(true).open(&path) else {
        return read_archived_events_since(state, since, None);
    };
    let Ok(meta) = f.metadata() else {
        return read_archived_events_since(state, since, None);
    };
    let file_len = meta.len();
    if file_len == 0 {
        return read_archived_events_since(state, since, None);
    }

    let mut window_bytes: u64 = 16 * 1024;
    loop {
        let start = file_len.saturating_sub(window_bytes);
        if f.seek(SeekFrom::Start(start)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::with_capacity((file_len - start) as usize);
        if f.read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        let slice = if start > 0 {
            match buf.iter().position(|&b| b == b'\n') {
                Some(nl) => &buf[nl + 1..],
                None => &[],
            }
        } else {
            &buf[..]
        };

        let text = String::from_utf8_lossy(slice);
        let mut saw_at_or_below = false;
        let mut out = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if let Some(seq) = v["seq"].as_u64() {
                if seq <= since {
                    saw_at_or_below = true;
                } else {
                    out.push(v);
                }
            }
        }
        if saw_at_or_below {
            return out;
        }
        if start == 0 {
            // Reached start of active `events.jsonl` without seeing `seq <= since`:
            // transparently read older archived segments on demand (P11).
            let first_active_seq = out.first().and_then(|v| v["seq"].as_u64());
            let mut archived = read_archived_events_since(state, since, first_active_seq);
            archived.extend(out);
            return archived;
        }
        window_bytes = window_bytes.saturating_mul(4);
    }
}

/// Tail window returned by [`read_tail_in`].
#[derive(Debug, Clone, Default)]
pub struct EventsTail {
    pub events: Vec<Value>,
    /// True when `events.jsonl` contains valid events earlier than the returned window.
    pub has_earlier: bool,
    pub earliest_seq: Option<u64>,
    pub latest_seq: Option<u64>,
}

/// Read the last `limit` valid events from `<state>/events.jsonl` by reading growing chunks
/// from EOF instead of deserializing the entire log. When `limit == 0`, reads all events.
pub fn read_tail_in(state: &Path, limit: usize) -> EventsTail {
    if limit == 0 {
        let events = read_since_in(state, 0);
        let earliest_seq = events.first().and_then(|v| v["seq"].as_u64());
        let latest_seq = events.last().and_then(|v| v["seq"].as_u64());
        return EventsTail {
            events,
            has_earlier: false,
            earliest_seq,
            latest_seq,
        };
    }

    let path = state.join("events.jsonl");
    let Ok(mut f) = OpenOptions::new().read(true).open(&path) else {
        return EventsTail::default();
    };
    let Ok(meta) = f.metadata() else {
        return EventsTail::default();
    };
    let file_len = meta.len();
    if file_len == 0 {
        return EventsTail::default();
    }

    let mut window_bytes: u64 = 128 * 1024;
    loop {
        let start = file_len.saturating_sub(window_bytes);
        if f.seek(SeekFrom::Start(start)).is_err() {
            return EventsTail::default();
        }
        let mut buf = Vec::with_capacity((file_len - start) as usize);
        if f.read_to_end(&mut buf).is_err() {
            return EventsTail::default();
        }
        let slice = if start > 0 {
            match buf.iter().position(|&b| b == b'\n') {
                Some(nl) => &buf[nl + 1..],
                None => &[],
            }
        } else {
            &buf[..]
        };

        let text = String::from_utf8_lossy(slice);
        let mut parsed = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if v["seq"].as_u64().is_some_and(|seq| seq > 0) {
                parsed.push(v);
            }
        }

        if parsed.len() > limit || start == 0 {
            let has_earlier = start > 0 || parsed.len() > limit;
            if parsed.len() > limit {
                let drain_n = parsed.len() - limit;
                parsed.drain(0..drain_n);
            }
            let earliest_seq = parsed.first().and_then(|v| v["seq"].as_u64());
            let latest_seq = parsed.last().and_then(|v| v["seq"].as_u64());
            return EventsTail {
                events: parsed,
                has_earlier,
                earliest_seq,
                latest_seq,
            };
        }

        window_bytes = window_bytes.saturating_mul(4);
    }
}

fn load_cursors_doc(state: &Path) -> Value {
    let v = json(state.join("cursors.json"));
    if v.is_object() {
        v
    } else {
        json!({"default": {"seq": 0, "readRuns": {}}, "callers": {}})
    }
}

fn update_cursor_entry(entry: &mut Value, seq: u64) {
    if !entry.is_object() {
        *entry = json!({"seq": 0, "readRuns": {}});
    }
    let old = entry["seq"].as_u64().unwrap_or(0);
    if seq > old {
        entry["seq"] = json!(seq);
    }
    entry["updatedAt"] = json!(iso());
    // Trim readRuns entries already covered by seq.
    let cur = entry["seq"].as_u64().unwrap_or(0);
    if let Some(map) = entry["readRuns"].as_object_mut() {
        map.retain(|_, v| v.as_u64().unwrap_or(0) > cur);
    }
}

/// Record that the current caller (from `wait` / `run` / human `events`) has read up to `seq`.
pub fn record_cursor(seq: u64) {
    touch_caller_session();
    record_cursor_in(&state_dir(), caller().as_deref(), seq);
}

pub fn record_cursor_in(state: &Path, caller_id: Option<&str>, seq: u64) {
    if fs::create_dir_all(state).is_err() {
        return;
    }
    let Ok(_guard) = crate::locks::acquire_state(state) else {
        return;
    };
    let mut doc = load_cursors_doc(state);
    if let Some(id) = caller_id.filter(|x| !x.is_empty()) {
        if !doc["callers"].is_object() {
            doc["callers"] = json!({});
        }
        update_cursor_entry(&mut doc["callers"][id], seq);
    } else {
        update_cursor_entry(&mut doc["default"], seq);
    }
    let _ = write_json(state.join("cursors.json"), &doc);
}

/// Record that the current caller has read a specific run's output (via `result` or `wait`).
/// Marks `readRuns[run_id] = max_seq` and advances `seq` if all alert events up to `max_seq`
/// are now covered.
pub fn mark_run_read(run_id: &str) {
    mark_runs_read(&[run_id.to_string()]);
}

pub fn mark_runs_read(run_ids: &[String]) {
    mark_runs_read_through(run_ids, u64::MAX);
}

fn mark_runs_read_through(run_ids: &[String], through: u64) {
    if run_ids.is_empty() {
        return;
    }
    touch_caller_session();
    mark_runs_read_in(&state_dir(), caller().as_deref(), run_ids, through);
}

fn mark_runs_read_in(state: &Path, caller_id: Option<&str>, run_ids: &[String], through: u64) {
    if run_ids.is_empty() || fs::create_dir_all(state).is_err() {
        return;
    }
    let Ok(_guard) = crate::locks::acquire_state(state) else {
        return;
    };
    let mut doc = load_cursors_doc(state);
    let entry = if let Some(id) = caller_id.filter(|x| !x.is_empty()) {
        if !doc["callers"].is_object() {
            doc["callers"] = json!({});
        }
        &mut doc["callers"][id]
    } else {
        &mut doc["default"]
    };
    if !entry.is_object() {
        *entry = json!({"seq": 0, "readRuns": {}});
    }
    if !entry["readRuns"].is_object() {
        entry["readRuns"] = json!({});
    }
    let cur_seq = entry["seq"].as_u64().unwrap_or(0);
    let mut events = read_since_in(state, cur_seq);
    if through != u64::MAX {
        events.retain(|ev| ev["seq"].as_u64().is_some_and(|seq| seq <= through));
    }

    // Find max seq per requested run id.
    let target_set: HashSet<&str> = run_ids.iter().map(String::as_str).collect();
    let mut max_for_run: HashMap<String, u64> = HashMap::new();
    for ev in &events {
        let r = s(ev, "run");
        if target_set.contains(r) {
            let seq = ev["seq"].as_u64().unwrap_or(0);
            let e = max_for_run.entry(r.to_string()).or_insert(0);
            if seq > *e {
                *e = seq;
            }
        }
    }
    if let Some(map) = entry["readRuns"].as_object_mut() {
        for (rid, mseq) in &max_for_run {
            let old = map.get(rid).and_then(Value::as_u64).unwrap_or(0);
            if *mseq > old {
                map.insert(rid.clone(), json!(mseq));
            }
        }
    }

    // Advance `seq` contiguously across any events whose alert events are all covered by `readRuns`.
    let read_runs_snapshot: HashMap<String, u64> = entry["readRuns"]
        .as_object()
        .into_iter()
        .flatten()
        .filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n)))
        .collect();
    let mut new_seq = cur_seq;
    for ev in &events {
        let seq = ev["seq"].as_u64().unwrap_or(0);
        if is_alert_event(ev) {
            let r = s(ev, "run");
            let covered = read_runs_snapshot
                .get(r)
                .is_some_and(|&read_up_to| seq <= read_up_to);
            if !covered {
                break;
            }
        }
        new_seq = seq;
    }
    update_cursor_entry(entry, new_seq);
    let _ = write_json(state.join("cursors.json"), &doc);
}

/// Discover all known run directories across the machine for `events --rebuild`.
fn discover_all_runs_for_rebuild(state: &Path, extra_runs_dirs: &[PathBuf]) -> Vec<PathBuf> {
    let mut runs_dirs: Vec<PathBuf> = extra_runs_dirs.to_vec();
    let repos_doc = json(state.join("repos.json"));
    if let Some(map) = repos_doc["repos"].as_object() {
        for entry in map.values() {
            let r = s(entry, "runs");
            if !r.is_empty() {
                runs_dirs.push(PathBuf::from(r));
            }
        }
    }
    // Live slot files
    let mut individual_runs: Vec<PathBuf> = Vec::new();
    if let Ok(entries) = fs::read_dir(state) {
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|ext| ext == "slot") {
                let run_dir = PathBuf::from(read(&p).trim());
                if run_dir.join("meta.json").is_file() {
                    individual_runs.push(run_dir);
                }
            }
        }
    }

    let mut seen_dirs: BTreeSet<PathBuf> = BTreeSet::new();
    let mut found: Vec<PathBuf> = Vec::new();
    let mut push_run = |p: PathBuf| {
        if !p.join("meta.json").is_file() {
            return;
        }
        let key = fs::canonicalize(&p).unwrap_or_else(|_| p.clone());
        if seen_dirs.insert(key) {
            found.push(p);
        }
    };

    for dir in runs_dirs {
        if !dir.is_dir() {
            continue;
        }
        if let Ok(entries) = fs::read_dir(&dir) {
            for e in entries.flatten() {
                push_run(e.path());
            }
        }
        let applied_dir = dir.join(".applied");
        if let Ok(entries) = fs::read_dir(&applied_dir) {
            for e in entries.flatten() {
                push_run(e.path());
            }
        }
    }
    for r in individual_runs {
        push_run(r);
    }
    found
}

/// Rebuild `<state_dir>/events.jsonl` deterministically from all run `meta.json` / `summary.json` files.
pub fn rebuild() -> Res<Value> {
    let mut extras = vec![runs_root()];
    if let Some(old) = legacy_runs_root() {
        extras.push(old);
    }
    rebuild_in(&state_dir(), &extras)
}

pub fn rebuild_in(state: &Path, extra_runs_dirs: &[PathBuf]) -> Res<Value> {
    fs::create_dir_all(state).map_err(|e| e.to_string())?;
    let runs = discover_all_runs_for_rebuild(state, extra_runs_dirs);

    // (timestamp_epoch, phase_order, run_id, at_iso, repo, kind, payload)
    let mut raw: Vec<(i64, u8, String, String, String, &'static str, Value)> = Vec::new();

    for run in &runs {
        let meta = json(run.join("meta.json"));
        if !meta.is_object() {
            continue;
        }
        let sum = json(run.join("summary.json"));
        let run_id = run_id_for(run, &meta);
        let repo = repo_for_meta(&meta);
        let name = s(&meta, "name").to_string();
        let mode = s(&meta, "mode").to_string();

        let started_at = {
            let at = s(&meta, "startedAt");
            if at.is_empty() {
                format_epoch(meta["startedEpoch"].as_i64().unwrap_or(0), false, "%Y-%m-%dT%H:%M:%SZ")
            } else {
                at.to_string()
            }
        };
        let started_ts = iso_epoch(&started_at).unwrap_or(0);

        let queued_at = s(&meta, "queuedAt");
        if !queued_at.is_empty() {
            let qts = iso_epoch(queued_at).unwrap_or(started_ts);
            let qrec = json(run.join("queue.json"));
            raw.push((
                qts,
                1,
                run_id.clone(),
                queued_at.to_string(),
                repo.clone(),
                "queued",
                json!({
                    "scope": "capacity",
                    "name": name,
                    "reason": s(&qrec, "reason"),
                }),
            ));
        }

        if !started_at.is_empty() {
            raw.push((
                started_ts,
                2,
                run_id.clone(),
                started_at.clone(),
                repo.clone(),
                "started",
                started_payload(&meta, false),
            ));
        }

        // Stall warning / stall record
        let sw = json(run.join("stall-warning.json"));
        let stall = if sw.is_object() {
            sw
        } else {
            json(run.join("stall.json"))
        };
        let mut rebuilt_stall = false;
        if stall.is_object() {
            rebuilt_stall = true;
            let at = if !s(&stall, "at").is_empty() {
                s(&stall, "at").to_string()
            } else if !s(&sum, "finishedAt").is_empty() {
                s(&sum, "finishedAt").to_string()
            } else {
                started_at.clone()
            };
            let ts = iso_epoch(&at).unwrap_or(started_ts);
            raw.push((
                ts,
                3,
                run_id.clone(),
                at,
                repo.clone(),
                "stall_warning",
                json!({
                    "name": name,
                    "stallKind": s(&stall, "kind"),
                    "cmd": stall["cmd"],
                    "seconds": stall["seconds"],
                    "elapsedSeconds": stall["elapsedSeconds"],
                    "lastLine": stall["lastLine"],
                    "detail": stall["detail"],
                }),
            ));
        }
        if !rebuilt_stall {
            for ev in crate::runs::events(run) {
                if s(&ev, "e") == "stall_warning" {
                    let at = if !s(&ev, "at").is_empty() {
                        s(&ev, "at").to_string()
                    } else {
                        started_at.clone()
                    };
                    let ts = iso_epoch(&at).unwrap_or(started_ts);
                    raw.push((
                        ts,
                        3,
                        run_id.clone(),
                        at,
                        repo.clone(),
                        "stall_warning",
                        json!({
                            "name": name,
                            "stallKind": s(&ev, "kind"),
                            "cmd": ev["cmd"],
                            "seconds": ev["seconds"],
                            "elapsedSeconds": ev["elapsedSeconds"],
                            "lastLine": ev["lastLine"],
                            "detail": ev["detail"],
                        }),
                    ));
                }
            }
        }

        if sum.is_object() {
            let fin_at = if !s(&sum, "finishedAt").is_empty() {
                s(&sum, "finishedAt").to_string()
            } else {
                started_at.clone()
            };
            let fin_ts = iso_epoch(&fin_at).unwrap_or(started_ts);

            if sum["accept"].is_object() {
                let acc = &sum["accept"];
                let mut acc_payload = json!({
                    "name": name,
                    "ok": b(acc, "ok"),
                    "exitCode": acc["exitCode"],
                    "command": clip(s(acc, "command"), 120),
                    "notExecuted": b(acc, "notExecuted"),
                });
                if b(acc, "tiered") {
                    acc_payload["tiered"] = json!(true);
                    acc_payload["failClosed"] = acc["failClosed"].clone();
                    acc_payload["ranLayers"] = acc["ranLayers"].clone();
                    acc_payload["skippedLayers"] = acc["skippedLayers"].clone();
                }
                if let Some(el) = acc["elapsedSeconds"].as_f64() {
                    acc_payload["elapsedSeconds"] = json!((el * 100.0).round() / 100.0);
                }
                if let Some(q) = acc["queuedSeconds"].as_f64() {
                    acc_payload["queuedSeconds"] = json!((q * 100.0).round() / 100.0);
                }
                if acc["layerSeconds"].is_object() {
                    acc_payload["layerSeconds"] = acc["layerSeconds"].clone();
                }
                raw.push((
                    fin_ts,
                    4,
                    run_id.clone(),
                    fin_at.clone(),
                    repo.clone(),
                    "accept",
                    acc_payload,
                ));
            }

            // Reconstruct 6.29 review events from review.json / summary.review.
            let rev = {
                let f = json(run.join("review.json"));
                if f.is_object() {
                    f
                } else {
                    sum["review"].clone()
                }
            };
            if rev.is_object() {
                if let Some(rounds) = rev["rounds"].as_array() {
                    for (idx, r) in rounds.iter().enumerate() {
                        let rnum = n(r, "round").max((idx + 1) as i64);
                        let r_start = if !s(r, "startedAt").is_empty() {
                            s(r, "startedAt").to_string()
                        } else {
                            fin_at.clone()
                        };
                        let r_end = if !s(r, "finishedAt").is_empty() {
                            s(r, "finishedAt").to_string()
                        } else {
                            r_start.clone()
                        };
                        let r_sts = iso_epoch(&r_start).unwrap_or(fin_ts);
                        let r_ets = iso_epoch(&r_end).unwrap_or(r_sts);
                        raw.push((
                            r_sts,
                            4,
                            run_id.clone(),
                            r_start,
                            repo.clone(),
                            "review_started",
                            json!({
                                "name": name,
                                "round": rnum,
                                "incremental": b(r, "incremental"),
                                "model": rev["model"],
                                "tier": rev["tier"],
                            }),
                        ));
                        let r_verdict = s(r, "verdict");
                        if !r_verdict.is_empty() {
                            let mut vp = json!({
                                "name": name,
                                "round": rnum,
                                "verdict": r_verdict,
                                "verdictFile": r["verdictFile"],
                            });
                            if !s(r, "upgradedBy").is_empty() {
                                vp["upgradedBy"] = r["upgradedBy"].clone();
                            }
                            if b(r, "formatError") {
                                vp["formatError"] = json!(true);
                            }
                            raw.push((
                                r_ets,
                                4,
                                run_id.clone(),
                                r_end.clone(),
                                repo.clone(),
                                "review_verdict",
                                vp,
                            ));
                            if r_verdict == "REWORK" {
                                raw.push((
                                    r_ets,
                                    4,
                                    run_id.clone(),
                                    r_end.clone(),
                                    repo.clone(),
                                    "rework_sent",
                                    json!({
                                        "name": name,
                                        "round": rnum,
                                        "reworkRounds": rnum,
                                        "verdictFile": r["verdictFile"],
                                    }),
                                ));
                                if rnum >= 3 {
                                    raw.push((
                                        r_ets,
                                        4,
                                        run_id.clone(),
                                        r_end.clone(),
                                        repo.clone(),
                                        "needs_attention",
                                        json!({
                                            "name": name,
                                            "round": rnum,
                                            "reworkRounds": rnum,
                                            "reason": "rework_rounds",
                                            "verdict": "REWORK",
                                            "detail": format!("审-改返工已达第 {rnum} 轮"),
                                        }),
                                    ));
                                }
                            } else if r_verdict == "NEEDS_CONTROLLER" {
                                raw.push((
                                    r_ets,
                                    4,
                                    run_id.clone(),
                                    r_end.clone(),
                                    repo.clone(),
                                    "needs_attention",
                                    json!({
                                        "name": name,
                                        "round": rnum,
                                        "reason": if s(r, "upgradedBy").is_empty() { "needs_controller" } else { s(r, "upgradedBy") },
                                        "verdict": "NEEDS_CONTROLLER",
                                        "detail": s(r, "parseError"),
                                    }),
                                ));
                            }
                        }
                    }
                } else if s(&rev, "verdict") == "NEEDS_CONTROLLER" {
                    let at = if !s(&rev, "finishedAt").is_empty() {
                        s(&rev, "finishedAt").to_string()
                    } else {
                        fin_at.clone()
                    };
                    let ts = iso_epoch(&at).unwrap_or(fin_ts);
                    raw.push((
                        ts,
                        4,
                        run_id.clone(),
                        at.clone(),
                        repo.clone(),
                        "review_verdict",
                        json!({
                            "name": name,
                            "round": n(&rev, "round"),
                            "verdict": "NEEDS_CONTROLLER",
                            "upgradedBy": rev["upgradedBy"],
                        }),
                    ));
                    raw.push((
                        ts,
                        4,
                        run_id.clone(),
                        at,
                        repo.clone(),
                        "needs_attention",
                        json!({
                            "name": name,
                            "round": n(&rev, "round"),
                            "reason": if s(&rev, "upgradedBy").is_empty() { "needs_controller" } else { s(&rev, "upgradedBy") },
                            "verdict": "NEEDS_CONTROLLER",
                        }),
                    ));
                }
            }

            let state_str = s(&sum, "state");
            let question = b(&sum, "question");
            let kind = if question {
                "question"
            } else if state_str == "delivered" || state_str == "answered" {
                "delivered"
            } else if state_str == "stopped" {
                "stopped"
            } else if state_str == "blocked_mainline" {
                "accept_blocked_mainline"
            } else if state_str == "rejected" {
                "rejected"
            } else {
                "failed"
            };
            let mut payload = json!({
                "name": name,
                "state": state_str,
                "mode": mode,
            });
            if !s(&sum, "error").is_empty() {
                payload["error"] = json!(clip(s(&sum, "error"), 200));
            }
            if question {
                payload["question"] = json!(true);
            }
            if let Some(co) = build_cmd_out_event_payload(&meta, &sum) {
                payload["cmdOut"] = co;
            }
            raw.push((
                fin_ts,
                5,
                run_id.clone(),
                fin_at.clone(),
                repo.clone(),
                kind,
                payload,
            ));
        }

        let applied = json(run.join(".applied"));
        let applied_at = if !s(&applied, "at").is_empty() {
            s(&applied, "at").to_string()
        } else {
            s(&meta, "appliedAt").to_string()
        };
        if !applied_at.is_empty() {
            let ats = iso_epoch(&applied_at).unwrap_or(started_ts);
            raw.push((
                ats,
                6,
                run_id.clone(),
                applied_at,
                repo.clone(),
                "applied",
                json!({
                    "name": name,
                    "head": s(&applied, "head"),
                    "appliedBy": if s(&applied, "appliedBy").is_empty() { "delegate" } else { s(&applied, "appliedBy") },
                }),
            ));
        }
    }

    raw.sort_by(|a, b| {
        a.0.cmp(&b.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    let _guard = crate::locks::acquire_state(state).map_err(|e| e.to_string())?;
    let events_file = state.join("events.jsonl");
    let seq_file = state.join("events.seq");
    let mut out_buf = String::new();
    let mut seq: u64 = 0;
    for (_, _, run_id, at, repo, kind, payload) in raw {
        seq += 1;
        let line = json!({
            "seq": seq,
            "at": at,
            "run": run_id,
            "repo": repo,
            "kind": kind,
            "payload": payload,
        });
        out_buf.push_str(&line.to_string());
        out_buf.push('\n');
    }
    atomic_write(&events_file, out_buf)?;
    atomic_write(&seq_file, format!("{seq}\n"))?;

    Ok(json!({
        "rebuilt": true,
        "runs": runs.len(),
        "events": seq,
        "cursor": seq,
    }))
}

fn short_repo_name(repo: &str) -> &str {
    if repo.is_empty() {
        return "-";
    }
    Path::new(repo)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(repo)
}

fn short_time(at: &str) -> &str {
    // ISO: 2026-11-23T09:05:01Z -> 09:05:01
    if at.len() >= 19 {
        &at[11..19]
    } else {
        at
    }
}

pub fn format_human(ev: &Value) -> String {
    let seq = ev["seq"].as_u64().unwrap_or(0);
    let time = short_time(s(ev, "at"));
    let repo = short_repo_name(s(ev, "repo"));
    let kind = s(ev, "kind");
    let run = s(ev, "run");
    let p = &ev["payload"];
    let name = s(p, "name");
    let display_run = if !name.is_empty() && !run.is_empty() {
        format!("{run} ({})", name.replace(['\n', '\r'], " "))
    } else if !run.is_empty() {
        run.to_string()
    } else if !s(p, "queueName").is_empty() {
        format!("queue:{}", s(p, "queueName"))
    } else if !s(p, "label").is_empty() {
        s(p, "label").to_string()
    } else {
        "-".to_string()
    };

    let detail = match kind {
        "started" => {
            let model = s(p, "model");
            let mode = s(p, "mode");
            if !model.is_empty() {
                format!("{mode} {model}")
            } else {
                mode.to_string()
            }
        }
        "queued" => {
            let scope = s(p, "scope");
            let reason = s(p, "reason");
            let label = s(p, "label");
            if scope == "dag" {
                let after = strings(&p["after"]).join(",");
                format!("DAG 队列 {} (after: {after})", s(p, "queueName"))
            } else if !reason.is_empty() {
                format!("{scope}: {reason}")
            } else if !label.is_empty() {
                format!("{scope}: {label}")
            } else {
                scope.to_string()
            }
        }
        "lane_acquired" => {
            let q = p["queuedSeconds"].as_f64().unwrap_or(0.0);
            format!("{} (等 {:.0}s)", s(p, "label"), q)
        }
        "lane_released" => {
            let h = p["heldSeconds"].as_f64().unwrap_or(0.0);
            let label = s(p, "label");
            if let Some(cpu) = crate::lane::format_cpu_summary(
                h,
                p["cpuUserSecs"].as_f64(),
                p["cpuSysSecs"].as_f64(),
            ) {
                format!("{label} ({cpu})")
            } else {
                format!("{label} (持 {h:.0}s)")
            }
        }
        "accept" => {
            let ok = if b(p, "ok") {
                "通过"
            } else if b(p, "notExecuted") {
                "未执行"
            } else {
                "失败"
            };
            format!("验收{ok}: {}", clip(s(p, "command"), 60))
        }
        "delivered" => {
            let st = s(p, "state");
            let mut segs = vec![if st == "answered" {
                "已答复".to_string()
            } else {
                "已交付".to_string()
            }];
            let acc_lbl = s(p, "acceptLabel");
            if !acc_lbl.is_empty() {
                segs.push(acc_lbl.to_string());
            } else if let Some(ok) = p["acceptOk"].as_bool() {
                segs.push(if ok { "验收通过" } else { "验收失败" }.into());
            }
            let rv = s(p, "reviewVerdict");
            if !rv.is_empty() {
                segs.push(format!("审查 {rv}"));
            }
            if let Some(files) = p["files"].as_u64() {
                if files > 0 {
                    let renamed = n(p, "renamed");
                    let rename_note = if renamed > 0 {
                        format!("（含重命名 {renamed}）")
                    } else {
                        String::new()
                    };
                    if p["added"].as_u64().is_some() {
                        segs.push(format!(
                            "改 {files} 个文件 +{}/-{}{rename_note}",
                            n(p, "added"),
                            n(p, "deleted")
                        ));
                    } else {
                        segs.push(format!("改 {files} 个文件{rename_note}"));
                    }
                }
            }
            if p["card"].is_object() {
                let risk_str = crate::card::format_l0_risk(&p["card"]);
                if !risk_str.is_empty() {
                    segs.push(risk_str);
                }
                segs.push(crate::card::format_l0_fast_forward(
                    &p["card"],
                    p.get("premerge"),
                ));
            } else if p["premerge"].is_object() {
                segs.push(crate::premerge::format_l0(&p["premerge"]));
            } else if s(p, "mode") == "write" {
                segs.push("快进 —".into());
            }
            let next_cmd = s(p, "next");
            if !next_cmd.is_empty() {
                segs.push(format!("下一步：{next_cmd}"));
            }
            segs.join(" · ")
        }
        "question" => "需要主控决定".to_string(),
        "accept_blocked_mainline" => {
            let files = strings(&p["blockingFiles"]);
            let layers = strings(&p["failedLayers"]);
            let fpart = if files.is_empty() {
                "主干文件".to_string()
            } else {
                files.join("、")
            };
            if layers.is_empty() {
                format!("主干阻塞：{fpart}（主干修复后自动重验）")
            } else {
                format!("主干阻塞：{fpart}（层：{}；主干修复后自动重验）", layers.join("、"))
            }
        }
        "accept_rerun" => {
            let ok = b(p, "ok");
            let layers = strings(&p["ranLayers"]);
            let head = s(p, "baseHead");
            let short = &head[..head.len().min(7)];
            let lpart = if layers.is_empty() {
                String::new()
            } else {
                format!(" [{}]", layers.join("、"))
            };
            if ok {
                format!("主干阻塞解除，自动重验通过（基线 {short}{lpart}）")
            } else if !s(p, "syncError").is_empty() {
                format!("主干阻塞解除但自动同步失败：{}", clip(s(p, "syncError"), 80))
            } else if p["syncConflicts"].as_array().is_some_and(|a| !a.is_empty()) {
                format!(
                    "主干阻塞解除但自动同步冲突：{}",
                    strings(&p["syncConflicts"]).join("、")
                )
            } else {
                format!("自动重验仍失败（基线 {short}{lpart}），交主控处理")
            }
        }
        "rejected" | "failed" => {
            let err = s(p, "error");
            if err.is_empty() {
                s(p, "state").to_string()
            } else {
                clip(err, 80)
            }
        }
        "stopped" => "已停止".to_string(),
        "applied" => {
            let head = s(p, "head");
            if head.is_empty() {
                "已合入".to_string()
            } else {
                format!("已合入 {}", &head[..head.len().min(7)])
            }
        }
        "cleaned" => "已清理".to_string(),
        "stall_warning" => {
            let sk = s(p, "stallKind");
            let det = s(p, "detail");
            if !det.is_empty() {
                format!("⚠ {sk}: {det}")
            } else {
                format!("⚠ {sk}")
            }
        }
        "loop_review" => {
            let stop = b(p, "stop");
            format!("自检 stop={stop}: {}", clip(s(p, "reason"), 80))
        }
        "agy_account_auto" => {
            let from = s(p, "from");
            let to = s(p, "to");
            let reason = s(p, "reason");
            if reason.is_empty() {
                format!("自动选号 {from} → {to}")
            } else {
                format!("自动选号 {from} → {to}（{}）", clip(reason, 80))
            }
        }
        "agy_account_handoff" => {
            let from = s(p, "from");
            let to = s(p, "to");
            let reason = s(p, "reason");
            if reason.is_empty() {
                format!("换号接力 {from} → {to}")
            } else {
                format!("换号接力 {from} → {to}（{}）", clip(reason, 80))
            }
        }
        "agy_404_auto_retry" => {
            let att = n(p, "attempt");
            let next_att = n(p, "nextAttempt");
            if att > 0 && next_att > 0 {
                format!("上游 404 自动续跑（第 {att} 次中断 → 第 {next_att} 次新会话）")
            } else {
                "上游 404 自动续跑（原地新会话，限 1 次）".to_string()
            }
        }
        "quota_would_hold" => {
            let pool = {
                let lbl = s(p, "poolLabel");
                if !lbl.is_empty() {
                    lbl
                } else {
                    s(p, "pool")
                }
            };
            let rem = n(p, "remainingMinutes");
            let req = n(p, "requiredMinutes");
            let aw = n(p, "activeWrites");
            let age_m = n(p, "cacheAgeSeconds") / 60;
            let src = s(p, "source");
            let src_part = if src.is_empty() {
                String::new()
            } else {
                format!(" [{src}]")
            };
            format!(
                "影子门控{src_part} {pool} 预计余 {rem}m < 需 {req}m（在跑写 {aw}，缓存 {age_m}m）"
            )
        }
        "quota_rate_shift" => crate::quota_rate::format_shift_one_line(p, true)
            .trim_start_matches("⚠ ")
            .to_string(),
        "queue_dispatched" => {
            format!("自动续派 {} -> {}", s(p, "queueName"), s(p, "nextRun"))
        }
        "queue_paused" => {
            format!("续派暂停 {}: {}", s(p, "queueName"), clip(s(p, "reason"), 80))
        }
        "review_started" => {
            let round = n(p, "round").max(1);
            let inc = if b(p, "incremental") { "，增量 diff" } else { "" };
            let model = s(p, "model");
            if model.is_empty() {
                format!("开始审查（第 {round} 轮{inc}）")
            } else {
                format!("开始审查（第 {round} 轮{inc}，{model}）")
            }
        }
        "review_verdict" => {
            let verdict = s(p, "verdict");
            let round = n(p, "round");
            if verdict == crate::review::REVIEW_VERDICT_ENV_ERROR || b(p, "envError") {
                let err = s(p, "error");
                let prefix = if round > 0 {
                    format!("审查环境错误（第 {round} 轮）")
                } else {
                    "审查环境错误".to_string()
                };
                if err.is_empty() {
                    prefix
                } else {
                    format!("{prefix}：{}", clip(err, 80))
                }
            } else {
                let up = s(p, "upgradedBy");
                let mut msg = if round > 0 {
                    format!("审查判定 {verdict}（第 {round} 轮）")
                } else {
                    format!("审查判定 {verdict}")
                };
                if !up.is_empty() {
                    msg.push_str(&format!(" [升级:{up}]"));
                }
                msg
            }
        }
        "rework_sent" => {
            let round = n(p, "reworkRounds").max(n(p, "round")).max(1);
            format!("原样退回作者返工（第 {round} 轮）")
        }
        "needs_attention" => {
            let det = s(p, "detail");
            let reason = s(p, "reason");
            if !det.is_empty() {
                format!("⚠ 需要主控关注：{}", clip(det, 80))
            } else if !reason.is_empty() {
                format!("⚠ 需要主控关注（{reason}）")
            } else {
                "⚠ 需要主控关注".to_string()
            }
        }
        "merge_started" => {
            let cnt = n(p, "count");
            let base = s(p, "baseHead");
            let short = &base[..base.len().min(7)];
            if short.is_empty() {
                format!("开始串行合入（{cnt} 个 run）")
            } else {
                format!("开始串行合入（{cnt} 个 run，基线 {short}）")
            }
        }
        "owner_drop" => {
            let path = s(p, "path");
            let size = p["size"].as_u64().unwrap_or(0);
            let sz = crate::owner_drop::format_size_human(size);
            let matched = strings(&p["matchedIds"]);
            if !matched.is_empty() {
                format!("交接目录新文件 {path}（{sz}，可能对应 {}）", matched.join("、"))
            } else {
                format!("交接目录新文件 {path}（{sz}）")
            }
        }
        "merge_item" => {
            let src = s(p, "sourceRun");
            let st = s(p, "status");
            if st == "MERGED" {
                let commit = s(p, "commit");
                let short = &commit[..commit.len().min(7)];
                let tag = if b(p, "autoMerge") {
                    "可自主合入"
                } else {
                    "待主控点头"
                };
                format!("已合入 {src} → {short}（{tag}）")
            } else {
                let reason = s(p, "reason");
                format!("已跳过 {src}：{}", clip(reason, 80))
            }
        }
        "merge_done" => {
            let merged = n(p, "mergedCount");
            let skipped = n(p, "skippedCount");
            let auto = n(p, "autoMergeCount");
            let ok = if b(p, "mergeAcceptOk") {
                "mergeAccept✓"
            } else {
                "mergeAccept✗"
            };
            format!("合入完成：合入 {merged} · 跳过 {skipped} · 自主 {auto} · {ok}")
        }
        "premerge_ready" => {
            let short = {
                let bs = s(p, "baseShort");
                if !bs.is_empty() {
                    bs
                } else {
                    let bh = s(p, "baseHead");
                    &bh[..bh.len().min(7)]
                }
            };
            let secs = p["elapsedSeconds"].as_f64().unwrap_or(0.0);
            format!("快进 ✓（基于 {short}，{secs:.1}s）")
        }
        "premerge_conflict" => {
            let files = strings(&p["conflicts"]);
            let log = s(p, "log");
            let fpart = if files.is_empty() {
                "存在冲突".to_string()
            } else {
                files.join("、")
            };
            if log.is_empty() {
                format!("预合并冲突：{fpart}")
            } else {
                format!("预合并冲突：{fpart}（日志 {log}）")
            }
        }
        "premerge_cache_healed" => {
            let step = s(p, "step");
            let layer = s(p, "layer");
            let crates = strings(&p["crates"]);
            let removed = n(p, "removed");
            let scope = if !layer.is_empty() {
                layer
            } else if !step.is_empty() {
                step
            } else {
                "premerge"
            };
            if crates.is_empty() {
                format!("预合并缓存自愈（{scope}，清理 {removed} 项后重试）")
            } else {
                format!(
                    "预合并缓存自愈（{scope}，清理 {} 共 {removed} 项后重试）",
                    crates.join("、")
                )
            }
        }
        "adopted" => {
            let from = s(p, "fromCaller");
            let to = s(p, "toCaller");
            let rounds = strings(&p["rounds"]).len().max(1);
            let from_disp = if from.is_empty() { "(无)" } else { from };
            format!("已接手会话（{from_disp} → {to}，共 {rounds} 轮）")
        }
        "premerge_failed" => {
            let layer = s(p, "failedLayer");
            let log = s(p, "log");
            let err = s(p, "error");
            let head = if !layer.is_empty() {
                format!("预合并验收失败（{layer}）")
            } else if !err.is_empty() {
                format!("预合并失败：{}", clip(err, 80))
            } else {
                "预合并失败".to_string()
            };
            if log.is_empty() {
                head
            } else {
                format!("{head}（日志 {log}）")
            }
        }
        "radar_unchanged" => {
            let fp = s(p, "fingerprint");
            format!("侦察指纹未变化（{}，0 token）", &fp[..fp.len().min(15)])
        }
        "radar_done" => {
            let added = n(p, "added");
            let deduped = n(p, "deduped");
            let dropped = n(p, "droppedNoAnchor");
            let total = n(p, "total");
            format!("侦察完成：新增 {added} · 去重 {deduped} · 无锚丢弃 {dropped} · 共 {total} 条")
        }
        "work_ready" => {
            let wid = s(p, "workId");
            let brief = s(p, "brief");
            if brief.is_empty() {
                format!("工作项就绪 [{wid}]（卡片：{cli} work show {wid}）", cli = crate::common::cli_name())
            } else {
                format!("工作项就绪 [{wid}] · 说明 {brief}（卡片：{cli} work show {wid}）", cli = crate::common::cli_name())
            }
        }
        "work_dispatched" => {
            let wid = s(p, "workId");
            let next = s(p, "nextRun");
            let repo_raw = {
                let pr = s(p, "repo");
                if !pr.is_empty() {
                    pr
                } else {
                    s(ev, "repo")
                }
            };
            if s(p, "reason") == "fill" {
                let cls = s(p, "class");
                let active = n(p, "activeWriteRuns");
                let repo_part = if !repo_raw.is_empty() {
                    format!(" · {}", crate::work::short_repo_name(repo_raw))
                } else {
                    String::new()
                };
                format!(
                    "工作项补位派发 [{wid}]（{cls} · 在跑 {active}{repo_part}）-> {next}（卡片：{cli} work show {wid}）", cli = crate::common::cli_name()
                )
            } else {
                let repo_tag = if !repo_raw.is_empty() {
                    format!("（{}）", crate::work::short_repo_name(repo_raw))
                } else {
                    String::new()
                };
                format!("工作项自动派发 [{wid}]{repo_tag} -> {next}（卡片：{cli} work show {wid}）", cli = crate::common::cli_name())
            }
        }
        "work_defer_expired" => {
            let wid = s(p, "workId");
            let reason = s(p, "reason");
            format!("暂缓到期 [{wid}]（{} · 卡片：{cli} work show {wid}）", clip(reason, 60), cli = crate::common::cli_name())
        }
        "work_woken" => {
            let wid = s(p, "workId");
            let trigger = s(p, "trigger");
            let new_state = s(p, "newState");
            format!("提前唤醒 [{wid}] → {new_state}（触发：{trigger} · 卡片：{cli} work show {wid}）", cli = crate::common::cli_name())
        }
        "work_stale" => {
            let wid = s(p, "workId");
            let reason = s(p, "reason");
            format!("工作项停滞 [{wid}]（{} · 卡片：{cli} work show {wid}）", clip(reason, 60), cli = crate::common::cli_name())
        }
        "work_updated" => {
            let wid = s(p, "workId");
            let st = s(p, "state");
            let prod = s(p, "product");
            let prod_part = if prod.is_empty() {
                String::new()
            } else {
                format!(" · {prod}")
            };
            format!("工作项更新 [{wid}] {st}{prod_part}")
        }
        "work_migrated" => {
            let ids = strings(&p["workIds"]);
            let label = if !ids.is_empty() {
                ids.join(", ")
            } else {
                s(p, "workId").to_string()
            };
            format!("迁移去掉旧手动前置 [{label}]（已记入 followup）")
        }
        _ => String::new(),
    };

    if detail.is_empty() {
        format!("#{seq:<4} {time} [{repo}] {kind:<14} {display_run}")
    } else {
        format!("#{seq:<4} {time} [{repo}] {kind:<14} {display_run} · {detail}")
    }
}

/// Deterministic three-layer positive-whitelist redaction (`kind` + public `workId`/state + typed field values)
/// for a single event record under `rway events --json --redact`.
/// Returns `None` when the event kind is not whitelisted, references a private/owner/unknown work item,
/// or is a run event whose public work association cannot be confirmed.
pub(crate) fn redact_event(ev: &Value, ctx: &crate::redact::PublicWorkContext) -> Option<Value> {
    use crate::redact::{
        derive_started_stage_detail, sanitize_iso_timestamp, whitelist_review_verdict,
        whitelist_work_state, RedactedEvent, RedactedEventPayload,
    };

    let p = &ev["payload"];
    if p["private"].as_bool() == Some(true) {
        return None;
    }

    let seq = ev.get("seq").and_then(Value::as_u64)?;
    let at = sanitize_iso_timestamp(s(ev, "at"))?;

    // Layer 1: positive event kind whitelist.
    let kind: &'static str = match s(ev, "kind").trim() {
        "work_updated" => "work_updated",
        "work_ready" => "work_ready",
        "work_woken" => "work_woken",
        "queued" => "queued",
        "started" => "started",
        "review_started" => "review_started",
        "rework_sent" => "rework_sent",
        "review_verdict" => "review_verdict",
        "stall_warning" => "stall_warning",
        "delivered" => "delivered",
        "applied" => "applied",
        "failed" => "failed",
        "stopped" => "stopped",
        _ => return None,
    };

    let is_work_event = matches!(kind, "work_updated" | "work_ready" | "work_woken");

    // Layer 2: positive public workId resolution (explicit payload.workId or internal run->work map).
    let explicit_wid = s(p, "workId").trim();
    let work_id: String = if !explicit_wid.is_empty() {
        if !ctx.is_public_work(explicit_wid) {
            return None;
        }
        explicit_wid.to_string()
    } else if !is_work_event {
        ctx.resolve_public_work_for_run(s(ev, "run"))?.to_string()
    } else {
        return None;
    };

    // Layer 3: typed per-kind field whitelist (no arbitrary runtime strings).
    let mut payload = RedactedEventPayload {
        work_id,
        state: None,
        applied: None,
        stage_detail: None,
        review_round: None,
        queue_ahead: None,
        verdict: None,
        stalled: None,
    };

    match kind {
        "work_updated" => {
            payload.state = p
                .get("state")
                .and_then(Value::as_str)
                .and_then(whitelist_work_state);
            payload.applied = p.get("applied").and_then(Value::as_bool);
        }
        "work_ready" => {
            payload.state = p
                .get("state")
                .or_else(|| p.get("newState"))
                .and_then(Value::as_str)
                .and_then(whitelist_work_state)
                .or(Some("ready"));
        }
        "work_woken" => {
            payload.state = p
                .get("newState")
                .or_else(|| p.get("state"))
                .and_then(Value::as_str)
                .and_then(whitelist_work_state);
        }
        "queued" => {
            payload.stage_detail = Some("queued");
            payload.queue_ahead = p
                .get("ahead")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok());
        }
        "started" => {
            payload.stage_detail = derive_started_stage_detail(p);
        }
        "review_started" => {
            payload.stage_detail = Some("reviewing");
            payload.review_round = p
                .get("round")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&r| r > 0);
        }
        "rework_sent" => {
            payload.stage_detail = Some("reworking");
            payload.review_round = p
                .get("round")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&r| r > 0);
        }
        "review_verdict" => {
            let verdict = p
                .get("verdict")
                .and_then(Value::as_str)
                .and_then(whitelist_review_verdict)?;
            payload.verdict = Some(verdict);
            payload.review_round = p
                .get("round")
                .and_then(Value::as_u64)
                .and_then(|v| u32::try_from(v).ok())
                .filter(|&r| r > 0);
        }
        "stall_warning" => {
            payload.stalled = Some(true);
        }
        "delivered" => {
            payload.state = match s(p, "state").trim() {
                "answered" => Some("answered"),
                _ => Some("delivered"),
            };
            payload.applied = p.get("applied").and_then(Value::as_bool);
        }
        "applied" => {
            payload.applied = Some(true);
            payload.state = match s(p, "state").trim() {
                "applied" => Some("applied"),
                "delivered" => Some("delivered"),
                "done" => Some("done"),
                _ => None,
            };
        }
        "failed" => {
            payload.state = match s(p, "state").trim() {
                "rejected" => Some("rejected"),
                "error" => Some("error"),
                "timed_out" => Some("timed_out"),
                "cancelled" => Some("cancelled"),
                _ => Some("failed"),
            };
        }
        "stopped" => {
            payload.state = match s(p, "state").trim() {
                "cancelled" => Some("cancelled"),
                _ => Some("stopped"),
            };
        }
        _ => return None,
    }

    Some(
        RedactedEvent {
            seq,
            at,
            kind,
            payload,
        }
        .to_json(),
    )
}

/// `delegate events [--since SEQ] [--follow] [--rebuild] [--json] [--redact]`
pub fn command(args: &[String]) -> Res<i32> {
    let mut since: u64 = 0;
    let mut since_given = false;
    let mut follow = false;
    let mut rebuild_flag = false;
    let mut json_mode = false;
    let mut redact = false;

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = if a.starts_with("--") {
            a.split_once('=')
                .map_or((a.as_str(), None), |(k, v)| (k, Some(v)))
        } else {
            (a.as_str(), None)
        };
        match key {
            "--since" => {
                let raw = match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --since: expected a sequence number")?
                    }
                };
                since = raw
                    .parse::<u64>()
                    .map_err(|_| format!("invalid --since sequence number: {raw}"))?;
                since_given = true;
            }
            "--follow" | "-f" => follow = true,
            "--rebuild" => rebuild_flag = true,
            "--json" => json_mode = true,
            "--redact" => redact = true,
            other => {
                return Err(unrecognized_arg(
                    other,
                    &["--since", "--follow", "-f", "--rebuild", "--json", "--redact"],
                    "events",
                ));
            }
        }
        i += 1;
    }

    if rebuild_flag {
        if follow {
            return Err("--rebuild and --follow cannot be combined".into());
        }
        crate::refs::backfill_all();
        crate::history::ensure_backfilled();
        let info = rebuild()?;
        crate::index::rebuild_all();
        if json_mode {
            println!("{info}");
        } else {
            println!(
                "已从 {} 个 run 重建 {} 条事件（当前游标：{}）",
                info["runs"], info["events"], info["cursor"]
            );
        }
        return Ok(0);
    }

    let state = state_dir();
    let mut cursor = since;
    let initial = read_since(cursor);
    let mut public_ctx_cache = crate::redact::CachedPublicWorkContext::new();
    let mut last_printed_seq: Option<u64> = None;
    let mut write_ok = true;
    {
        let initial_ctx = if redact {
            Some(public_ctx_cache.get(&state)?)
        } else {
            None
        };
        let mut out = io::stdout().lock();
        for ev in &initial {
            if let Some(seq) = ev["seq"].as_u64() {
                cursor = cursor.max(seq);
            }
            let effective = if let Some(ctx) = initial_ctx {
                match redact_event(ev, ctx) {
                    Some(v) => std::borrow::Cow::Owned(v),
                    None => continue,
                }
            } else {
                std::borrow::Cow::Borrowed(ev)
            };
            let line = if json_mode {
                effective.to_string()
            } else {
                format_human(&effective)
            };
            if writeln!(out, "{line}").is_err() {
                write_ok = false;
                break;
            }
            if let Some(seq) = ev["seq"].as_u64() {
                last_printed_seq = Some(last_printed_seq.map_or(seq, |prev| prev.max(seq)));
            }
        }
        if write_ok && out.flush().is_err() {
            write_ok = false;
        }
    }

    if !follow {
        let current = latest_seq().max(cursor);
        if !json_mode {
            if write_ok {
                if let Some(printed) = last_printed_seq {
                    record_cursor(printed);
                }
            }
            if initial.is_empty() && since_given {
                println!("无新事件（当前游标：{current}）");
            } else if !initial.is_empty() || since_given {
                let shown_cursor = last_printed_seq.unwrap_or(current);
                println!("游标：{shown_cursor}");
            }
        }
        return Ok(0);
    }

    // Follow mode: watch state directory with Linux `inotify` for instant event delivery,
    // skipping disk reads when `events.jsonl` metadata is unchanged and backing off fallback poll.
    // Initialize `last_sig` to `None` so we always perform one post-watch read and never miss
    // events written between the initial dump and `StateWatcher::watch`.
    crate::lane::install_signals();
    let ev_path = state.join("events.jsonl");
    let watcher = crate::inotify::StateWatcher::watch(&state);
    let stdout = io::stdout();
    let _ = stdout.lock().flush();
    let mut last_sig: Option<Option<(i64, i64, u64)>> = None;
    let mut idle_poll_ms: u64 = if watcher.is_some() { 1000 } else { 500 };
    while !crate::lane::stopped() {
        let cur_sig = file_sig(&ev_path);
        let fresh = if last_sig != Some(cur_sig) {
            last_sig = Some(cur_sig);
            read_since_in(&state, cursor)
        } else {
            Vec::new()
        };
        if !fresh.is_empty() {
            idle_poll_ms = if watcher.is_some() { 1000 } else { 500 };
            let batch_ctx = if redact {
                Some(public_ctx_cache.get(&state)?)
            } else {
                None
            };
            let mut out = stdout.lock();
            for ev in &fresh {
                if let Some(seq) = ev["seq"].as_u64() {
                    cursor = cursor.max(seq);
                }
                let effective = if let Some(ctx) = batch_ctx {
                    match redact_event(ev, ctx) {
                        Some(v) => std::borrow::Cow::Owned(v),
                        None => continue,
                    }
                } else {
                    std::borrow::Cow::Borrowed(ev)
                };
                let line = if json_mode {
                    effective.to_string()
                } else {
                    format_human(&effective)
                };
                if writeln!(out, "{line}").is_err() {
                    return Ok(0);
                }
            }
            let _ = out.flush();
            continue;
        }
        let woke = crate::inotify::wait_or_sleep(
            watcher.as_ref(),
            Duration::from_millis(idle_poll_ms),
        );
        if woke {
            idle_poll_ms = if watcher.is_some() { 1000 } else { 500 };
        } else if watcher.is_some() {
            idle_poll_ms = (idle_poll_ms * 2).min(5000);
        }
    }
    Ok(0)
}

// Never acknowledge an event appended after the read, even on timeout or
// when the last run finishes between checking the log and checking its state.
fn read_wait_batch(
    state: &Path,
    since: u64,
    matches: impl Fn(&Value) -> bool,
) -> (Vec<Value>, u64) {
    let mut events = read_since_in(state, since);
    let last_seen = events
        .last()
        .and_then(|e| e["seq"].as_u64())
        .unwrap_or(since);
    events.retain(matches);
    let cursor = events
        .last()
        .and_then(|e| e["seq"].as_u64())
        .unwrap_or(last_seen);
    (events, cursor)
}

/// Cursor-based wait: `delegate wait --since SEQ [runs...] [--max DURATION] [--ignore-stall] [--json]`
pub fn wait_since(
    since: u64,
    run_filter: &[String],
    max: Option<f64>,
    ignore_stall: bool,
) -> Res<i32> {
    let mut resolved_runs: Vec<(String, PathBuf)> = Vec::new();
    for r in run_filter {
        let p = runs::resolve_head(r)?;
        let id = run_id_for(&p, &json(p.join("meta.json")));
        resolved_runs.push((id, p));
    }
    let resolved_ids: HashSet<String> = resolved_runs.iter().map(|(id, _)| id.clone()).collect();

    let matches_filter = |ev: &Value| -> bool {
        if ignore_stall && s(ev, "kind") == "stall_warning" {
            return false;
        }
        if resolved_ids.is_empty() {
            return true;
        }
        resolved_ids.contains(s(ev, "run"))
    };

    // Start inotify watch BEFORE initial read so events written concurrently are never missed.
    let state = state_dir();
    let ev_path = state.join("events.jsonl");
    let mut watcher = crate::inotify::StateWatcher::watch(&state);
    if let Some(ref mut w) = watcher {
        for (_, path) in &resolved_runs {
            w.add_run_dir(path);
        }
    }
    let base_poll = setting("POLL", "0.5")
        .parse::<f64>()
        .unwrap_or(0.5)
        .clamp(0.05, 1.0);
    let max_fallback_poll = if watcher.is_some() { 15.0 } else { 5.0 };
    let mut cur_poll = if watcher.is_some() {
        base_poll.max(1.0)
    } else {
        base_poll
    };
    let begin = Instant::now();
    let mut last_ev_sig: Option<Option<(i64, i64, u64)>> = None;

    loop {
        let cur_sig = file_sig(&ev_path);
        if last_ev_sig != Some(cur_sig) {
            last_ev_sig = Some(cur_sig);
            if read_since_in(&state, since).iter().any(&matches_filter) {
                // Coalesce paired events (e.g. accept + delivered) before the final read.
                crate::inotify::wait_or_sleep(watcher.as_ref(), Duration::from_millis(30));
                break;
            }
        }
        if max.is_some_and(|m| begin.elapsed().as_secs_f64() >= m) {
            break;
        }
        if resolved_runs.is_empty() {
            let has_active = !crate::launch::machine_runs(&state).is_empty()
                || runs::has_any_active_run()
                || crate::dag_queue::has_pending();
            if !has_active && max.is_none() {
                break;
            }
        } else {
            // Filtered mode: only check whether the target run(s) themselves are still active.
            let target_active = resolved_runs.iter().any(|(id, path)| {
                runs::active(&runs::state(path))
                    || crate::launch::machine_runs(&state).iter().any(|mr| {
                        mr == path || mr.file_name().is_some_and(|n| n == id.as_str())
                    })
            });
            if !target_active {
                break;
            }
        }
        let wait_s = match max {
            Some(m) => (m - begin.elapsed().as_secs_f64()).max(0.0).min(cur_poll),
            None => cur_poll,
        };
        if wait_s <= 0.0 {
            break;
        }
        let woke = crate::inotify::wait_or_sleep(watcher.as_ref(), Duration::from_secs_f64(wait_s));
        if woke {
            cur_poll = if watcher.is_some() {
                base_poll.max(1.0)
            } else {
                base_poll
            };
        } else {
            cur_poll = (cur_poll * 2.0).min(max_fallback_poll);
        }
    }

    let (collected, new_cursor) = read_wait_batch(&state, since, matches_filter);

    // Record cursor when waiting unfiltered, or mark filtered runs read.
    if resolved_ids.is_empty() {
        record_cursor(new_cursor);
    } else {
        let ids: Vec<String> = collected
            .iter()
            .map(|e| s(e, "run").to_string())
            .filter(|r| !r.is_empty())
            .collect();
        mark_runs_read_through(&ids, new_cursor);
    }

    let timed_out = collected.is_empty() && max.is_some_and(|m| begin.elapsed().as_secs_f64() >= m);
    if crate::output::json_enabled() {
        for ev in &collected {
            println!("{ev}");
        }
        println!(
            "{}",
            json!({
                "cursor": new_cursor,
                "since": since,
                "count": collected.len(),
                "timedOut": timed_out,
            })
        );
    } else {
        for ev in &collected {
            println!("{}", format_human(ev));
        }
        if collected.is_empty() {
            println!("无新事件（游标：{new_cursor}）");
        } else {
            println!("游标：{new_cursor}");
            for hint in crate::work::hints_for_events(&collected) {
                println!("{hint}");
            }
        }
        let has_active = !crate::launch::machine_runs(&state_dir()).is_empty()
            || runs::all_runs().iter().any(|r| runs::active(&runs::state(r)));
        if collected.is_empty() && has_active {
            let repo_hint = resolved_runs
                .first()
                .map(|(_, p)| crate::repo_scope::canonical_repo_key(&repo_for_run(p)))
                .filter(|k| !k.is_empty())
                .or_else(crate::repo_scope::current_main_repo_key);
            if let Some(eta_line) =
                crate::work::eta_hint_for_wait(&[], &[], repo_hint.as_deref())
            {
                println!("{eta_line}");
            }
        }
        if has_active {
            println!("继续等：{} wait --since {new_cursor}", script().display());
        }
    }

    Ok(if timed_out { 75 } else { 0 })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "delegate-events-{tag}-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn wait_cursor_never_skips_completion_during_shutdown() {
        let state = temp_dir("wait-cursor");
        let started = emit_in(&state, "r1", "/repo", "started", json!({})).unwrap();
        let (empty, cursor) = read_wait_batch(&state, started, |_| true);
        assert!(empty.is_empty());
        assert_eq!(cursor, started);

        // The supervisor appends a completion after the waiter read its batch,
        // but before it records the cursor or marks a filtered run read.
        let finished = emit_in(&state, "r1", "/repo", "delivered", json!({})).unwrap();
        mark_runs_read_in(&state, Some("s1"), &["r1".into()], cursor);
        let doc = load_cursors_doc(&state);
        assert_eq!(doc["callers"]["s1"]["seq"], cursor);
        let (batch, next) = read_wait_batch(&state, cursor, |_| true);
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0]["kind"], "delivered");
        assert_eq!(next, finished);
        fs::remove_dir_all(state).unwrap();
    }

    #[test]
    fn monotonic_seq_and_read_since() {
        let state = temp_dir("mono");
        let s1 = emit_in(&state, "r1", "/repo/a", "started", json!({"name": "a"})).unwrap();
        let s2 = emit_in(&state, "r1", "/repo/a", "delivered", json!({"name": "a"})).unwrap();
        let s3 = emit_in(&state, "r2", "/repo/b", "question", json!({"name": "b"})).unwrap();
        assert_eq!((s1, s2, s3), (1, 2, 3));

        let after_1 = read_since_in(&state, 1);
        assert_eq!(after_1.len(), 2);
        assert_eq!(after_1[0]["seq"], json!(2));
        assert_eq!(after_1[1]["seq"], json!(3));

        let after_3 = read_since_in(&state, 3);
        assert!(after_3.is_empty());

        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn emit_failure_returns_err_without_panicking() {
        let state = temp_dir("fail");
        // Make events.jsonl a directory so append fails.
        fs::create_dir_all(state.join("events.jsonl")).unwrap();
        let res = emit_in(&state, "r1", "/repo", "started", json!({}));
        assert!(res.is_err());
        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn mark_runs_read_advances_cursor_only_when_contiguous() {
        let state = temp_dir("cursor");
        let _ = emit_in(&state, "r1", "/repo", "started", json!({})).unwrap(); // 1
        let _ = emit_in(&state, "r1", "/repo", "delivered", json!({})).unwrap(); // 2
        let _ = emit_in(&state, "r2", "/repo", "delivered", json!({})).unwrap(); // 3

        // Reading r2 first must not skip r1 (seq 2).
        mark_runs_read_in(&state, Some("s1"), &["r2".to_string()], u64::MAX);
        let doc = load_cursors_doc(&state);
        assert_eq!(doc["callers"]["s1"]["seq"], json!(1));
        assert_eq!(doc["callers"]["s1"]["readRuns"]["r2"], json!(3));

        // Reading r1 now advances seq all the way to 3 and clears readRuns.
        mark_runs_read_in(&state, Some("s1"), &["r1".to_string()], u64::MAX);
        let doc = load_cursors_doc(&state);
        assert_eq!(doc["callers"]["s1"]["seq"], json!(3));
        assert!(doc["callers"]["s1"]["readRuns"]
            .as_object()
            .is_none_or(|m| m.is_empty()));

        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn record_cursor_updates_named_caller_and_default_monotonically() {
        let state = temp_dir("record-cursor");
        record_cursor_in(&state, Some("sess-a"), 309);
        record_cursor_in(&state, Some("sess-a"), 994);
        record_cursor_in(&state, Some("sess-a"), 100); // must not regress
        record_cursor_in(&state, None, 42);
        record_cursor_in(&state, Some(""), 88); // empty caller maps to default

        let doc = load_cursors_doc(&state);
        assert_eq!(doc["callers"]["sess-a"]["seq"], json!(994));
        assert_eq!(doc["default"]["seq"], json!(88));

        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn rebuild_reconstructs_events_from_run_metas() {
        let state = temp_dir("rebuild");
        let runs_dir = state.join("runs");
        let r1 = runs_dir.join("20261123-010000-alpha");
        fs::create_dir_all(&r1).unwrap();
        write_json(
            r1.join("meta.json"),
            &json!({
                "run": "20261123-010000-alpha",
                "name": "alpha",
                "mode": "write",
                "workdir": "/tmp/demo",
                "startedAt": "2026-11-23T01:00:00Z",
                "startedEpoch": 1795395600,
                "queuedAt": "2026-11-23T00:59:30Z",
            }),
        )
        .unwrap();
        write_json(
            r1.join("summary.json"),
            &json!({
                "state": "delivered",
                "finishedAt": "2026-11-23T01:05:00Z",
                "accept": {"ok": true, "exitCode": 0, "command": "cargo test"},
            }),
        )
        .unwrap();
        write_json(
            r1.join(".applied"),
            &json!({"at": "2026-11-23T01:06:00Z", "head": "abcdef1234567", "appliedBy": "delegate"}),
        )
        .unwrap();
        write_json(
            state.join("repos.json"),
            &json!({"repos": {runs_dir.to_string_lossy(): {"repo": "/tmp/demo", "runs": runs_dir}}}),
        )
        .unwrap();

        let info = rebuild_in(&state, &[]).unwrap();
        assert_eq!(info["rebuilt"], json!(true));
        let evs = read_since_in(&state, 0);
        let kinds: Vec<&str> = evs.iter().map(|e| s(e, "kind")).collect();
        assert_eq!(
            kinds,
            vec!["queued", "started", "accept", "delivered", "applied"]
        );

        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn agy_account_auto_and_handoff_are_not_alert_events() {
        let auto_ev = json!({
            "kind": "agy_account_auto",
            "payload": {"from": "acct-a", "to": "acct-b", "reason": "acct-a 黄档"}
        });
        let handoff_ev = json!({
            "kind": "agy_account_handoff",
            "payload": {"from": "acct-a", "to": "acct-b", "reason": "运行中额度耗尽"}
        });
        let retry_404_ev = json!({
            "kind": "agy_404_auto_retry",
            "payload": {"attempt": 1, "nextAttempt": 2, "model": "agy/gemini-4-neon"}
        });
        let rate_shift_ev = json!({
            "kind": "quota_rate_shift",
            "payload": {
                "account": "acct-a",
                "pool": "gemini",
                "poolLabel": "Gemini",
                "window": "weekly",
                "windowLabel": "周额度",
                "baselineRate": 4_000_000.0,
                "currentRate": 1_000_000.0,
                "ratio": 4.0,
                "baselineAgyVersions": ["1.5.16"],
                "currentAgyVersions": ["1.5.17"],
                "note": "可能含本机未记录的用量"
            }
        });
        assert!(!is_alert_event(&auto_ev));
        assert!(!is_alert_event(&handoff_ev));
        assert!(!is_alert_event(&retry_404_ev));
        assert!(!is_alert_event(&rate_shift_ev));
        assert!(format_human(&auto_ev).contains("自动选号 acct-a → acct-b"));
        assert!(format_human(&handoff_ev).contains("换号接力 acct-a → acct-b"));
        assert!(format_human(&retry_404_ev).contains("上游 404 自动续跑（第 1 次中断 → 第 2 次新会话）"));
        let rs_txt = format_human(&rate_shift_ev);
        assert!(rs_txt.contains("费率漂移：acct-a"));
        assert!(rs_txt.contains("1.5.16→1.5.17"));
        assert!(rs_txt.contains("可能含本机未记录的用量"));
    }

    #[test]
    fn read_since_in_tail_chunk_matches_large_monotonic_log() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let state = std::env::temp_dir().join(format!(
            "delegate-events-tail-since-{nanos}-{}",
            std::process::id()
        ));
        fs::create_dir_all(&state).unwrap();
        let pad = "x".repeat(200);
        let mut content = String::new();
        for seq in 1..=600u64 {
            content.push_str(&format!(
                "{{\"seq\":{seq},\"at\":\"2026-11-30T00:00:00Z\",\"run\":\"r{seq}\",\"repo\":\"/tmp/r\",\"kind\":\"started\",\"payload\":{{\"pad\":\"{pad}\"}}}}\n"
            ));
        }
        fs::write(state.join("events.jsonl"), &content).unwrap();
        assert!(content.len() > 64 * 1024);

        assert!(read_since_in(&state, 600).is_empty());

        let last_one = read_since_in(&state, 599);
        assert_eq!(last_one.len(), 1);
        assert_eq!(last_one[0]["seq"].as_u64(), Some(600));

        let last_fifty = read_since_in(&state, 550);
        assert_eq!(last_fifty.len(), 50);
        assert_eq!(last_fifty.first().unwrap()["seq"].as_u64(), Some(551));
        assert_eq!(last_fifty.last().unwrap()["seq"].as_u64(), Some(600));

        let wide = read_since_in(&state, 10);
        assert_eq!(wide.len(), 590);
        assert_eq!(wide.first().unwrap()["seq"].as_u64(), Some(11));
        assert_eq!(wide.last().unwrap()["seq"].as_u64(), Some(600));

        let all = read_since_in(&state, 0);
        assert_eq!(all.len(), 600);

        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn rotate_old_events_archives_losslessly_and_read_since_reads_back() {
        let state = std::env::temp_dir().join(format!(
            "rway-events-rotate-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&state).unwrap();

        // now = 2026-12-04T00:00:00Z; cutoff (14d) = 2026-11-20T00:00:00Z
        let now_ep = iso_epoch("2026-12-04T00:00:00Z").unwrap();
        let old_ts = "2026-11-01T00:00:00Z";
        let recent_ts = "2026-12-03T00:00:00Z";
        let pad = "z".repeat(120);

        // seq 1..=20: old (>14d); seq 21..=30: recent (<14d)
        let mut lines = String::new();
        for seq in 1..=30u64 {
            let at = if seq <= 20 { old_ts } else { recent_ts };
            lines.push_str(&format!(
                "{{\"seq\":{seq},\"at\":\"{at}\",\"run\":\"r{seq}\",\"repo\":\"/tmp/r\",\"kind\":\"started\",\"payload\":{{\"pad\":\"{pad}\"}}}}\n"
            ));
        }
        fs::write(state.join("events.jsonl"), &lines).unwrap();
        fs::write(state.join("events.seq"), "30\n").unwrap();
        // Active caller cursor at seq=16 -> only seq 1..=15 (<16 and >14d) may be archived;
        // seq 16..=20 (old, >= active cursor) and seq 21..=30 (recent) MUST remain in events.jsonl.
        fs::write(
            state.join("cursors.json"),
            json!({
                "default": {"seq": 25, "updatedAt": recent_ts, "readRuns": {}},
                "callers": {
                    "sess-a": {"seq": 16, "updatedAt": recent_ts, "readRuns": {}},
                    "sess-stale": {"seq": 2, "updatedAt": "2026-10-01T00:00:00Z", "readRuns": {}}
                }
            })
            .to_string(),
        )
        .unwrap();

        // Below threshold -> no-op
        assert!(
            rotate_old_events_in_at(&state, now_ep, 100 * 1024 * 1024, EVENTS_ARCHIVE_MIN_AGE_SECS)
                .unwrap()
                .is_none()
        );

        // Above threshold (use 1 KiB threshold to trigger rotation in unit test)
        let archived = rotate_old_events_in_at(&state, now_ep, 1024, EVENTS_ARCHIVE_MIN_AGE_SECS)
            .unwrap()
            .expect("should archive old prefix");
        let fname = archived.file_name().unwrap().to_str().unwrap();
        assert!(
            fname == "events-1-15.jsonl.gz" || fname == "events-1-15.jsonl",
            "unexpected archive name: {fname}"
        );
        assert!(archived.is_file());

        // Active events.jsonl retains seq 16..=30 intact.
        let active_raw = fs::read_to_string(state.join("events.jsonl")).unwrap();
        let active_seqs: Vec<u64> = active_raw
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| v["seq"].as_u64())
            .collect();
        assert_eq!(active_seqs, (16..=30).collect::<Vec<u64>>());

        // Transparent on-demand read-back for old seq (since=5 -> seq 6..=30)
        let since_5: Vec<u64> = read_since_in(&state, 5)
            .into_iter()
            .filter_map(|v| v["seq"].as_u64())
            .collect();
        assert_eq!(since_5, (6..=30).collect::<Vec<u64>>());

        // Full stream read-back (since=0 -> seq 1..=30)
        let since_0: Vec<u64> = read_since_in(&state, 0)
            .into_iter()
            .filter_map(|v| v["seq"].as_u64())
            .collect();
        assert_eq!(since_0, (1..=30).collect::<Vec<u64>>());

        // Hot-path query inside active file (since=20 -> seq 21..=30)
        let since_20: Vec<u64> = read_since_in(&state, 20)
            .into_iter()
            .filter_map(|v| v["seq"].as_u64())
            .collect();
        assert_eq!(since_20, (21..=30).collect::<Vec<u64>>());

        // Subsequent emit continues monotonically at seq 31.
        let next_seq = emit_in(&state, "r31", "/tmp/r", "started", json!({})).unwrap();
        assert_eq!(next_seq, 31);

        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn rotate_old_events_falls_back_to_48h_keeps_tail_and_ignores_dead_cursors() {
        let state = std::env::temp_dir().join(format!(
            "rway-events-rotate-fallback-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&state).unwrap();

        // now = 2026-12-08T00:00:00Z
        // All events are within 7 days (< 14d), so the 14d primary pass rolls 0 lines.
        // Fallback pass (48h cutoff = 2026-12-06T00:00:00Z) must roll old prefix while
        // keeping at least `fallback_keep_tail_lines` tail events in the hot file.
        let now_ep = iso_epoch("2026-12-08T00:00:00Z").unwrap();
        let five_days_ago = "2026-12-03T00:00:00Z"; // >48h, <14d
        let three_days_ago = "2026-12-05T00:00:00Z"; // >48h, <14d
        let one_day_ago = "2026-12-07T00:00:00Z"; // <48h
        let pad = "x".repeat(120);

        // seq 1..=25: >48h & <14d; seq 26..=30: <48h (total 30 lines)
        let mut lines = String::new();
        for seq in 1..=30u64 {
            let at = if seq <= 15 {
                five_days_ago
            } else if seq <= 25 {
                three_days_ago
            } else {
                one_day_ago
            };
            lines.push_str(&format!(
                "{{\"seq\":{seq},\"at\":\"{at}\",\"run\":\"r{seq}\",\"repo\":\"/tmp/r\",\"kind\":\"started\",\"payload\":{{\"pad\":\"{pad}\"}}}}\n"
            ));
        }
        fs::write(state.join("events.jsonl"), &lines).unwrap();
        fs::write(state.join("events.seq"), "30\n").unwrap();
        // Dead cursors:
        // - `sess-missing-ts`: missing `updatedAt` at seq=1 -> MUST be ignored!
        // - `sess-dead-72h`: `updatedAt` 72h ago (>48h) at seq=2 -> MUST be ignored!
        // - `sess-alive`: updated 24h ago at seq=28 -> active, allows archiving < 28.
        fs::write(
            state.join("cursors.json"),
            json!({
                "default": {"seq": 30, "updatedAt": one_day_ago, "readRuns": {}},
                "callers": {
                    "sess-missing-ts": {"seq": 1, "readRuns": {}},
                    "sess-dead-72h": {"seq": 2, "updatedAt": three_days_ago, "readRuns": {}},
                    "sess-alive": {"seq": 28, "updatedAt": one_day_ago, "readRuns": {}}
                }
            })
            .to_string(),
        )
        .unwrap();

        // Keep at least 10 tail lines -> max_archive = 30 - 10 = 20 -> seq 1..=20 archived,
        // seq 21..=30 kept in hot file (even though 21..=25 are >48h, tail floor preserves them).
        let archived = rotate_old_events_in_at_with_tail(
            &state,
            now_ep,
            1024,
            EVENTS_ARCHIVE_MIN_AGE_SECS,
            10,
        )
        .unwrap()
        .expect("fallback 48h pass should archive prefix");
        let fname = archived.file_name().unwrap().to_str().unwrap();
        assert!(
            fname == "events-1-20.jsonl.gz" || fname == "events-1-20.jsonl",
            "unexpected archive name: {fname}"
        );

        let active_raw = fs::read_to_string(state.join("events.jsonl")).unwrap();
        let active_seqs: Vec<u64> = active_raw
            .lines()
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter_map(|v| v["seq"].as_u64())
            .collect();
        assert_eq!(active_seqs, (21..=30).collect::<Vec<u64>>());

        // Lossless read-back across archive + hot file
        let since_0: Vec<u64> = read_since_in(&state, 0)
            .into_iter()
            .filter_map(|v| v["seq"].as_u64())
            .collect();
        assert_eq!(since_0, (1..=30).collect::<Vec<u64>>());
        let since_10: Vec<u64> = read_since_in(&state, 10)
            .into_iter()
            .filter_map(|v| v["seq"].as_u64())
            .collect();
        assert_eq!(since_10, (11..=30).collect::<Vec<u64>>());

        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn rotate_old_events_fails_closed_on_read_error_without_truncating() {
        let state = std::env::temp_dir().join(format!(
            "rway-events-rotate-failclosed-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&state).unwrap();

        let now_ep = iso_epoch("2026-12-04T00:00:00Z").unwrap();
        let old_ts = "2026-11-01T00:00:00Z";
        let recent_ts = "2026-12-01T00:00:00Z";
        let pad = "z".repeat(120);

        let mut raw: Vec<u8> = Vec::new();
        for seq in 1..=5u64 {
            raw.extend_from_slice(
                format!(
                    "{{\"seq\":{seq},\"at\":\"{old_ts}\",\"run\":\"r{seq}\",\"repo\":\"/tmp/r\",\"kind\":\"started\",\"payload\":{{\"pad\":\"{pad}\"}}}}\n"
                )
                .as_bytes(),
            );
        }
        // Invalid UTF-8 line followed by a valid recent event.
        raw.extend_from_slice(b"\xff\xfeinvalid-utf8\n");
        raw.extend_from_slice(
            format!(
                "{{\"seq\":6,\"at\":\"{recent_ts}\",\"run\":\"r6\",\"repo\":\"/tmp/r\",\"kind\":\"started\",\"payload\":{{\"pad\":\"{pad}\"}}}}\n"
            )
            .as_bytes(),
        );
        let events_file = state.join("events.jsonl");
        fs::write(&events_file, &raw).unwrap();
        fs::write(
            state.join("cursors.json"),
            json!({"default": {"seq": 6, "updatedAt": recent_ts, "readRuns": {}}, "callers": {}})
                .to_string(),
        )
        .unwrap();

        let res = rotate_old_events_in_at(&state, now_ep, 256, EVENTS_ARCHIVE_MIN_AGE_SECS);
        assert!(res.is_err(), "invalid UTF-8 read error must fail closed");
        assert!(
            !events_archive_dir(&state).exists(),
            "no archive segment should be created on read error"
        );
        assert_eq!(
            fs::read(&events_file).unwrap(),
            raw,
            "events.jsonl must remain completely untouched on read error"
        );

        let _ = fs::remove_dir_all(&state);
    }

    #[test]
    fn redact_event_skips_private_and_owner_and_strips_sensitive_fields() {
        let w_pub = crate::work::WorkItem {
            id: "W1".into(),
            title: "Public feature".into(),
            state: "active".into(),
            runs: vec!["20261208-run".into()],
            ..Default::default()
        };
        let w_priv = crate::work::WorkItem {
            id: "W99".into(),
            title: "SECRET-PRIVATE".into(),
            state: "active".into(),
            private: true,
            runs: vec!["20261208-priv-run".into()],
            ..Default::default()
        };
        let q_owner = crate::work::WorkItem {
            id: "Q1".into(),
            title: "SECRET-OWNER".into(),
            state: "attention".into(),
            owner: Some(crate::work::OwnerInfo {
                kind: "nod".into(),
                ask: "SECRET".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let ctx = crate::redact::PublicWorkContext::from_work_items(&[w_pub, w_priv, q_owner]);

        // 1. Private work_updated skipped via payload.private == true
        let ev_priv = json!({
            "seq": 10,
            "at": "2026-12-08T01:00:00Z",
            "run": "r1",
            "repo": "/home/secret/repo",
            "kind": "work_updated",
            "payload": {
                "workId": "W1",
                "state": "active",
                "applied": false,
                "product": "core",
                "externalRefs": ["hr:1"],
                "private": true
            }
        });
        assert!(redact_event(&ev_priv, &ctx).is_none());

        // 2. Private work item not in positive public_work_ids skipped
        let ev_hidden = json!({
            "seq": 11,
            "at": "2026-12-08T01:00:01Z",
            "run": "",
            "repo": "/home/secret/repo",
            "kind": "work_ready",
            "payload": { "workId": "W99", "reason": "secret" }
        });
        assert!(redact_event(&ev_hidden, &ctx).is_none());

        // 3. Owner Q/D item skipped
        let ev_owner = json!({
            "seq": 12,
            "at": "2026-12-08T01:00:02Z",
            "run": "",
            "repo": "/home/secret/repo",
            "kind": "work_updated",
            "payload": { "workId": "Q1", "state": "attention", "private": false }
        });
        assert!(redact_event(&ev_owner, &ctx).is_none());

        // 4. Unknown workId skipped (positive whitelist, not blacklist)
        let ev_unknown_work = json!({
            "seq": 12,
            "at": "2026-12-08T01:00:02Z",
            "run": "",
            "repo": "/home/secret/repo",
            "kind": "work_updated",
            "payload": { "workId": "W999", "state": "active", "private": false }
        });
        assert!(redact_event(&ev_unknown_work, &ctx).is_none());

        // 5. Public work_updated kept with repo/run/free-strings stripped
        let ev_pub = json!({
            "seq": 13,
            "at": "2026-12-08T01:00:03Z",
            "run": "20261208-run",
            "repo": "/home/secret/repo",
            "kind": "work_updated",
            "payload": {
                "workId": "W1",
                "state": "active",
                "applied": false,
                "product": "/home/secret/leaked-product",
                "externalRefs": ["secret:999"],
                "private": false,
                "command": "secret-cmd",
                "account": "secret@example.com"
            }
        });
        let clean = redact_event(&ev_pub, &ctx).expect("public event kept");
        assert!(clean.get("repo").is_none());
        assert!(clean.get("run").is_none());
        assert_eq!(
            clean,
            json!({
                "seq": 13,
                "at": "2026-12-08T01:00:03Z",
                "kind": "work_updated",
                "payload": {
                    "workId": "W1",
                    "state": "active",
                    "applied": false
                }
            })
        );
        let serialized = clean.to_string();
        for forbidden in [
            "/home/secret/repo",
            "leaked-product",
            "secret:999",
            "secret-cmd",
            "secret@example.com",
            "20261208-run",
        ] {
            assert!(!serialized.contains(forbidden), "leaked {forbidden}: {serialized}");
        }
    }

    #[test]
    fn redact_event_three_layer_whitelist_and_run_to_work_resolution() {
        let w_pub = crate::work::WorkItem {
            id: "W947".into(),
            title: "Public task".into(),
            state: "active".into(),
            runs: vec!["20261214-pub-run".into()],
            ..Default::default()
        };
        let w_priv = crate::work::WorkItem {
            id: "W948".into(),
            title: "Private task".into(),
            state: "active".into(),
            private: true,
            runs: vec!["20261214-priv-run".into()],
            ..Default::default()
        };
        let ctx = crate::redact::PublicWorkContext::from_work_items(&[w_pub, w_priv]);

        // Unknown kind rejected even for public workId
        let ev_unknown_kind = json!({
            "seq": 100,
            "at": "2026-12-14T14:30:00Z",
            "run": "20261214-pub-run",
            "kind": "custom_evil_kind",
            "payload": { "workId": "W947", "detail": "SECRET" }
        });
        assert!(redact_event(&ev_unknown_kind, &ctx).is_none());

        // Run event without workId resolved via internal run->work mapping; run ID never emitted
        let ev_queued = json!({
            "seq": 101,
            "at": "2026-12-14T14:30:01Z",
            "run": "20261214-pub-run",
            "repo": "/home/secret/repo",
            "kind": "queued",
            "payload": { "ahead": 0, "reason": "SECRET-QUEUE-REASON" }
        });
        let clean_q = redact_event(&ev_queued, &ctx).expect("queued resolved via run->work");
        assert_eq!(
            clean_q,
            json!({
                "seq": 101,
                "at": "2026-12-14T14:30:01Z",
                "kind": "queued",
                "payload": {
                    "workId": "W947",
                    "stageDetail": "queued",
                    "queueAhead": 0
                }
            })
        );
        assert!(!clean_q.to_string().contains("20261214-pub-run"));

        // Run event with unmapped or private run skipped
        let ev_unmapped_run = json!({
            "seq": 102,
            "at": "2026-12-14T14:30:02Z",
            "run": "20261214-unknown-run",
            "kind": "started",
            "payload": { "tier": "write" }
        });
        assert!(redact_event(&ev_unmapped_run, &ctx).is_none());

        let ev_priv_run = json!({
            "seq": 103,
            "at": "2026-12-14T14:30:03Z",
            "run": "20261214-priv-run",
            "kind": "review_started",
            "payload": { "round": 2 }
        });
        assert!(redact_event(&ev_priv_run, &ctx).is_none());

        // started -> stageDetail whitelisted
        let ev_started = json!({
            "seq": 104,
            "at": "2026-12-14T14:30:04Z",
            "run": "20261214-pub-run",
            "kind": "started",
            "payload": { "tier": "write", "model": "secret-model", "name": "secret-name" }
        });
        assert_eq!(
            redact_event(&ev_started, &ctx).unwrap(),
            json!({
                "seq": 104,
                "at": "2026-12-14T14:30:04Z",
                "kind": "started",
                "payload": { "workId": "W947", "stageDetail": "coding" }
            })
        );

        // review_started & rework_sent with round=4 (no artificial cap or maxRounds)
        let ev_rev_start = json!({
            "seq": 105,
            "at": "2026-12-14T14:30:05Z",
            "run": "20261214-pub-run",
            "kind": "review_started",
            "payload": { "round": 4, "model": "secret-reviewer" }
        });
        assert_eq!(
            redact_event(&ev_rev_start, &ctx).unwrap(),
            json!({
                "seq": 105,
                "at": "2026-12-14T14:30:05Z",
                "kind": "review_started",
                "payload": {
                    "workId": "W947",
                    "stageDetail": "reviewing",
                    "reviewRound": 4
                }
            })
        );

        let ev_rework = json!({
            "seq": 106,
            "at": "2026-12-14T14:30:06Z",
            "run": "20261214-pub-run",
            "kind": "rework_sent",
            "payload": { "round": 4, "verdictFile": "/home/secret/verdict.md" }
        });
        let clean_rework = redact_event(&ev_rework, &ctx).unwrap();
        assert_eq!(
            clean_rework,
            json!({
                "seq": 106,
                "at": "2026-12-14T14:30:06Z",
                "kind": "rework_sent",
                "payload": {
                    "workId": "W947",
                    "stageDetail": "reworking",
                    "reviewRound": 4
                }
            })
        );
        assert!(!clean_rework.to_string().contains("verdict.md"));

        // review_verdict: 4 whitelisted enums pass; injected verdict rejected
        for v in ["PASS", "REWORK", "NEEDS_CONTROLLER", "ENV_ERROR"] {
            let ev_v = json!({
                "seq": 107,
                "at": "2026-12-14T14:30:07Z",
                "run": "20261214-pub-run",
                "kind": "review_verdict",
                "payload": {
                    "round": 2,
                    "verdict": v,
                    "verdictFile": "/home/secret/v.md",
                    "error": "SECRET-ERR"
                }
            });
            let clean_v = redact_event(&ev_v, &ctx).expect("valid verdict kept");
            assert_eq!(
                clean_v,
                json!({
                    "seq": 107,
                    "at": "2026-12-14T14:30:07Z",
                    "kind": "review_verdict",
                    "payload": {
                        "workId": "W947",
                        "reviewRound": 2,
                        "verdict": v
                    }
                })
            );
        }
        let ev_bad_verdict = json!({
            "seq": 108,
            "at": "2026-12-14T14:30:08Z",
            "run": "20261214-pub-run",
            "kind": "review_verdict",
            "payload": { "round": 2, "verdict": "PASS /home/secret/leak" }
        });
        assert!(redact_event(&ev_bad_verdict, &ctx).is_none());

        // stall_warning -> stalled: true only
        let ev_stall = json!({
            "seq": 109,
            "at": "2026-12-14T14:30:09Z",
            "run": "20261214-pub-run",
            "kind": "stall_warning",
            "payload": { "cmd": "SECRET-CMD", "detail": "SECRET-DETAIL" }
        });
        assert_eq!(
            redact_event(&ev_stall, &ctx).unwrap(),
            json!({
                "seq": 109,
                "at": "2026-12-14T14:30:09Z",
                "kind": "stall_warning",
                "payload": { "workId": "W947", "stalled": true }
            })
        );

        // delivered / applied / failed / stopped with malicious state string sanitized
        let ev_delivered = json!({
            "seq": 110,
            "at": "2026-12-14T14:30:10Z",
            "run": "20261214-pub-run",
            "kind": "delivered",
            "payload": { "state": "evil/state/path", "error": "SECRET-ERR" }
        });
        assert_eq!(
            redact_event(&ev_delivered, &ctx).unwrap(),
            json!({
                "seq": 110,
                "at": "2026-12-14T14:30:10Z",
                "kind": "delivered",
                "payload": { "workId": "W947", "state": "delivered" }
            })
        );

        let ev_applied = json!({
            "seq": 111,
            "at": "2026-12-14T14:30:11Z",
            "run": "20261214-pub-run",
            "kind": "applied",
            "payload": { "head": "abc12345", "appliedBy": "detected" }
        });
        assert_eq!(
            redact_event(&ev_applied, &ctx).unwrap(),
            json!({
                "seq": 111,
                "at": "2026-12-14T14:30:11Z",
                "kind": "applied",
                "payload": { "workId": "W947", "applied": true }
            })
        );

        let ev_failed = json!({
            "seq": 112,
            "at": "2026-12-14T14:30:12Z",
            "run": "20261214-pub-run",
            "kind": "failed",
            "payload": { "state": "timed_out", "error": "SECRET-TRACE" }
        });
        assert_eq!(
            redact_event(&ev_failed, &ctx).unwrap(),
            json!({
                "seq": 112,
                "at": "2026-12-14T14:30:12Z",
                "kind": "failed",
                "payload": { "workId": "W947", "state": "timed_out" }
            })
        );

        let ev_stopped = json!({
            "seq": 113,
            "at": "2026-12-14T14:30:13Z",
            "run": "20261214-pub-run",
            "kind": "stopped",
            "payload": { "state": "stopped" }
        });
        assert_eq!(
            redact_event(&ev_stopped, &ctx).unwrap(),
            json!({
                "seq": 113,
                "at": "2026-12-14T14:30:13Z",
                "kind": "stopped",
                "payload": { "workId": "W947", "state": "stopped" }
            })
        );
    }

    #[test]
    fn follow_redact_batches_cache_invalidate_and_fail_closed() {
        let dir = std::env::temp_dir().join(format!(
            "rway-events-follow-redact-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let work_path = dir.join("work.jsonl");
        let index_path = dir.join("index.json");

        let write_work = |items: &[Value]| {
            let tmp = dir.join("work.jsonl.tmp");
            let body = items
                .iter()
                .map(Value::to_string)
                .collect::<Vec<_>>()
                .join("\n")
                + "\n";
            fs::write(&tmp, body).unwrap();
            fs::rename(&tmp, &work_path).unwrap();
        };
        let write_index = |runs: Value| {
            let tmp = dir.join("index.json.tmp");
            fs::write(
                &tmp,
                json!({
                    "schemaVersion": crate::index::SCHEMA_VERSION,
                    "runs": runs,
                })
                .to_string(),
            )
            .unwrap();
            fs::rename(&tmp, &index_path).unwrap();
        };

        write_work(&[json!({
            "id": "W10",
            "title": "Public item",
            "state": "active",
            "private": false,
            "runs": ["run-10"]
        })]);
        write_index(json!({}));

        let mut cache = crate::redact::CachedPublicWorkContext::new();
        let ev_w10 = json!({
            "seq": 1,
            "at": "2026-12-15T14:00:00Z",
            "run": "run-10",
            "kind": "work_updated",
            "payload": { "workId": "W10", "state": "active", "title": "SECRET-TITLE" }
        });

        // Batch 1 & Batch 2: files unchanged -> parsed only once.
        let ctx1 = cache.get(&dir).expect("batch 1 load");
        assert!(redact_event(&ev_w10, ctx1).is_some());
        assert_eq!(cache.load_count(), 1);

        let ctx2 = cache.get(&dir).expect("batch 2 cache hit");
        assert!(redact_event(&ev_w10, ctx2).is_some());
        assert_eq!(cache.load_count(), 1);

        // Batch 3: W10 flipped to private & W12 added -> immediate invalidation, W10 suppressed.
        write_work(&[
            json!({
                "id": "W10",
                "title": "Now private",
                "state": "active",
                "private": true,
                "runs": ["run-10"]
            }),
            json!({
                "id": "W12",
                "title": "Public W12",
                "state": "active",
                "private": false,
                "runs": []
            }),
        ]);
        let ctx3 = cache.get(&dir).expect("batch 3 reload");
        assert!(
            redact_event(&ev_w10, ctx3).is_none(),
            "newly private W10 must be suppressed immediately"
        );

        // Batch 4: index.json updated with run-12 -> W12 mapping -> immediately reflected.
        let ev_run12 = json!({
            "seq": 2,
            "at": "2026-12-15T14:00:01Z",
            "run": "run-12",
            "kind": "started",
            "payload": { "tier": "write" }
        });
        assert!(redact_event(&ev_run12, ctx3).is_none());
        assert_eq!(cache.load_count(), 2);

        write_index(json!({
            "/tmp/r12": { "status": { "run": "run-12", "workId": "W12" }, "meta": {} }
        }));
        let ctx4 = cache.get(&dir).expect("batch 4 reload after index.json");
        let redacted_run12 = redact_event(&ev_run12, ctx4).expect("run-12 resolved via index.json");
        assert_eq!(redacted_run12["payload"]["workId"], "W12");
        assert_eq!(cache.load_count(), 3);

        // Batch 5: work.jsonl corrupted -> fail-closed error, cache cleared, no stale reuse.
        fs::write(&work_path, "{broken\n").unwrap();
        assert!(cache.get(&dir).is_err());
        assert!(!cache.is_cached());
        assert!(cache.get(&dir).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
