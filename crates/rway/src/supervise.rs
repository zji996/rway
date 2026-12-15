use crate::agents;
use crate::changes;
use crate::common::*;
use crate::lane;
use crate::launch;
use crate::probe;
use crate::runs;
use crate::transient;
use crate::worktree;
use serde_json::{json, Value};
use std::fs::{self, File};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicI32, Ordering},
    Arc, Mutex, OnceLock,
};
use std::time::Duration;

type Recorded = Option<(Vec<Value>, Value)>;

static EXTRA_STOP_HOLDERS: OnceLock<Mutex<Vec<Arc<AtomicI32>>>> = OnceLock::new();

pub(crate) fn register_stop_holder(h: Arc<AtomicI32>) {
    let list = EXTRA_STOP_HOLDERS.get_or_init(|| Mutex::new(Vec::new()));
    if let Ok(mut guard) = list.lock() {
        guard.push(h);
    }
}

pub(crate) fn unregister_stop_holder(h: &Arc<AtomicI32>) {
    if let Some(list) = EXTRA_STOP_HOLDERS.get() {
        if let Ok(mut guard) = list.lock() {
            guard.retain(|x| !Arc::ptr_eq(x, h));
        }
    }
}

fn kill_extra_stop_holders(runpath: &Path) {
    if let Some(list) = EXTRA_STOP_HOLDERS.get() {
        if let Ok(guard) = list.lock() {
            for h in guard.iter() {
                let pid = h.load(Ordering::SeqCst);
                if pid > 0 {
                    crate::cleanup::record(runpath, pid);
                    kill_group(pid, 5.0);
                }
            }
        }
    }
}

fn evidence(meta: &Value, run: &Path, holder: Arc<AtomicI32>) -> Value {
    let path = run.join("evidence.log");
    let mut result = json!({"exit":null,"timedOut":false,"seconds":0,"tail":"","log":path});
    let execute = || -> Res<(i32, bool, f64)> {
        let ev_cmd = s(meta, "evidenceCommand");
        let _slot = lane::acquire_shell_for_commands("evidence", &[ev_cmd], Some(run), Some(run), |ahead, _| {
            log_event(run, json!({"e":"queue","role":"evidence","ahead":ahead}));
        })?;
        if lane::stopped() {
            return Err("stopped while queued for the heavy lane".into());
        }
        let mut log = File::create(&path).map_err(|e| e.to_string())?;
        let started = epoch();
        let outcome = run_shell(
            (s(meta, "evidenceCommand"), "evidence"),
            Path::new(s(meta, "workdir")),
            run,
            &meta["env"],
            Some(meta["evidenceTimeoutSeconds"].as_f64().unwrap_or(1800.0)),
            &mut log,
            Some(&holder),
        );
        let elapsed = epoch() - started;
        outcome.map(|(code, timed)| (code, timed, elapsed))
    };
    match execute() {
        Ok((code, timed, elapsed)) => {
            result["exit"] = json!(code);
            result["timedOut"] = json!(timed);
            // Milliseconds: serde_json does not round-trip every f64, so meta and --json could differ.
            result["seconds"] = json!((elapsed * 1000.0).round() / 1000.0);
            result["tail"] = json!(read(&path)
                .chars()
                .rev()
                .take(1500)
                .collect::<String>()
                .chars()
                .rev()
                .collect::<String>()
                .trim());
        }
        Err(error) => {
            result["tail"] = json!(error);
        }
    }
    result
}

pub fn log_event(run: &Path, mut event: Value) {
    event["at"] = json!(iso());
    let _ = append(run.join("events.jsonl"), &format!("{event}\n"));
}
fn attempts_raw(
    meta: &Value,
    run: &Path,
    first: i64,
    holder: Arc<AtomicI32>,
    grace: Arc<std::sync::Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (mut verdict, mut answer, mut attempt) = ("failed".to_string(), String::new(), first - 1);
    for current in first..first + n(meta, "retries") + 1 {
        attempt = current;
        if lane::stopped() {
            verdict = "stopped".into();
            break;
        }
        match agents::run_agent(meta, run, attempt, holder.clone(), grace.clone()) {
            Ok((v, a)) => {
                verdict = v;
                answer = a;
            }
            Err(e) => {
                verdict = "failed".into();
                let _ = append(run.join("stderr.log"), &format!("supervisor error: {e}\n"));
                break;
            }
        }
        if verdict != "malformed" || attempt >= first + n(meta, "retries") {
            break;
        }
        log_event(run, json!({"e":"rerun","reason":"malformed answer"}));
    }
    (verdict, answer, attempt)
}

/// For Pi runs (which lack live RPC steer), drain any appended follow-up messages at each
/// turn boundary inside the same run and same forked session before accept/review/compression.
pub(crate) struct DrainResult {
    pub(crate) verdict: String,
    pub(crate) answer: String,
    pub(crate) attempts: i64,
    pub(crate) resumes: i64,
    pub(crate) error: String,
    pub(crate) auth_failed: bool,
    pub(crate) ran_append: bool,
}

/// For Pi/Codex runs (which lack live RPC steer), drain any appended follow-up messages at each
/// turn boundary inside the same run and same forked session before accept/review/compression.
pub(crate) fn drain_pi_appends_with_state(
    meta: &Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<std::sync::Mutex<Option<f64>>>,
) -> DrainResult {
    drain_pi_appends_with_waits(meta, run, first, holder, grace, &transient::waits())
}

fn drain_pi_appends_with_waits(
    meta: &Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<std::sync::Mutex<Option<f64>>>,
    waits: &[f64],
) -> DrainResult {
    let (mut verdict, mut answer, mut attempts) = first;
    let (mut resumes, mut error, mut auth_failed, mut ran_append) =
        (0i64, String::new(), false, false);
    if agents::BackendKind::from_meta(meta).supports_live_stdin_append()
        || b(meta, "isReviewer")
        || b(meta, "isRework")
        || b(meta, "noAppend")
    {
        return DrainResult {
            verdict,
            answer,
            attempts,
            resumes,
            error,
            auth_failed,
            ran_append,
        };
    }
    while verdict == "ok" && !lane::stopped() {
        let current_round = runs::max_round_result_num(run) + 1;
        match crate::pending_reply::take_or_close_in_run(run, current_round + 1) {
            Ok(crate::pending_reply::TakeInRun::Messages(batch)) => {
                ran_append = true;
                if !answer.trim().is_empty() {
                    let formatted = format!("{}\n", answer.trim_end_matches('\n'));
                    let _ = write(
                        run.join(format!("round-{current_round}-result.md")),
                        &formatted,
                    );
                }
                let next_round = current_round + 1;
                let prompt_file = run.join(format!("append-round-{next_round}-prompt.md"));
                let merged_text = crate::pending_reply::format_merged_followup(&batch);
                let next = write(&prompt_file, format!("{merged_text}\n"))
                    .ok()
                    .and_then(|()| continuation_with_file(meta, run, &prompt_file));
                let Some(mut next_meta) = next else {
                    let _ = crate::pending_reply::revert_to_fallback(run, &batch);
                    break;
                };
                next_meta["noAppend"] = json!(true);
                next_meta["images"] = json!(crate::pending_reply::merged_images(&batch));
                let seqs: Vec<u64> = batch.iter().map(|it| it.seq).collect();
                log_event(
                    run,
                    json!({
                        "e": "append_delivered",
                        "round": next_round,
                        "seqs": seqs,
                        "count": batch.len(),
                        "mode": "in_run",
                    }),
                );
                crate::index::upsert_run(run);
                crate::board::refresh_for_run(run);
                let (v, a, att) =
                    attempts_raw(&next_meta, run, attempts + 1, holder.clone(), grace.clone());
                let resumed = resume_transient_with_waits(
                    &next_meta,
                    run,
                    (v, a, att),
                    holder.clone(),
                    grace.clone(),
                    waits,
                );
                resumes += resumed.resumes;
                error = resumed.error;
                auth_failed = resumed.auth_failed;
                let (v, a, att) = resume_stalled(
                    &next_meta,
                    run,
                    (resumed.verdict, resumed.answer, resumed.attempts),
                    holder.clone(),
                    grace.clone(),
                );
                verdict = v;
                answer = a;
                attempts = att;
            }
            Ok(crate::pending_reply::TakeInRun::Closed) | Err(_) => {
                if current_round > 1 && !answer.trim().is_empty() {
                    let formatted = format!("{}\n", answer.trim_end_matches('\n'));
                    let _ = write(
                        run.join(format!("round-{current_round}-result.md")),
                        &formatted,
                    );
                }
                break;
            }
        }
    }
    DrainResult {
        verdict,
        answer,
        attempts,
        resumes,
        error,
        auth_failed,
        ran_append,
    }
}

pub(crate) fn drain_pi_appends(
    meta: &Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<std::sync::Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let drained = drain_pi_appends_with_state(meta, run, first, holder, grace);
    (drained.verdict, drained.answer, drained.attempts)
}

pub(crate) fn attempts_from(
    meta: &Value,
    run: &Path,
    first: i64,
    holder: Arc<AtomicI32>,
    grace: Arc<std::sync::Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (verdict, answer, attempt) = attempts_raw(meta, run, first, holder.clone(), grace.clone());
    let (verdict, mut answer, mut attempt) =
        drain_pi_appends(meta, run, (verdict, answer, attempt), holder.clone(), grace.clone());
    if verdict == "ok" {
        (answer, attempt) = compress_answer(meta, run, answer, attempt, holder, grace);
    }
    (verdict, answer, attempt)
}

fn compression_continuation(meta: &Value, run: &Path, prompt: &Path) -> Res<Value> {
    let _session = runs::events(run)
        .into_iter()
        .rev()
        .find(|e| s(e, "e") == "session" && !s(e, "id").is_empty())
        .ok_or("no saved session for answer compression")?;
    let mut continuation = continuation_with_file(meta, run, prompt)
        .ok_or("missing session file for answer compression")?;
    continuation["noAppend"] = json!(true);
    Ok(continuation)
}

fn compress_answer(
    meta: &Value,
    run: &Path,
    answer: String,
    attempt: i64,
    holder: Arc<AtomicI32>,
    grace: Arc<std::sync::Mutex<Option<f64>>>,
) -> (String, i64) {
    let Some(limit) = meta["maxAnswer"].as_u64() else {
        return (answer, attempt);
    };
    if answer.chars().count() as u64 <= limit.saturating_add(limit / 2)
        || run.join("compression.json").exists()
        || lane::stopped()
    {
        return (answer, attempt);
    }
    let original = run.join("result-original.md");
    let mut record = json!({"ok":false,"original":original,"maxAnswer":limit});
    let execute = || -> Res<(String, String)> {
        write(&original, &answer)?;
        let prompt = run.join("compression-prompt.md");
        let continuation = compression_continuation(meta, run, &prompt)?;
        write(&prompt, format!("压缩到 {limit} 字以内，保留结论与证据。只答复文字，不执行命令或修改文件。 / Compress your previous answer to at most {limit} characters, preserving conclusions and evidence. Respond with text only.\n"))?;
        log_event(run, json!({"e":"answer_compression","maxAnswer":limit}));
        agents::run_agent(&continuation, run, attempt + 1, holder, grace)
    };
    let mut used_attempt = attempt;
    let result = match execute() {
        Ok((verdict, compressed)) => {
            used_attempt += 1;
            // Same tolerance as the trigger: a shorter answer slightly over the limit beats the original.
            let length = compressed.chars().count() as u64;
            if verdict == "ok"
                && !compressed.trim().is_empty()
                && length <= limit.saturating_add(limit / 2)
                && length < answer.chars().count() as u64
            {
                record["ok"] = json!(true);
                Some(compressed)
            } else {
                record["error"] = json!(format!(
                    "compression returned {verdict}, {} characters",
                    compressed.chars().count()
                ));
                None
            }
        }
        Err(error) => {
            record["error"] = json!(error);
            None
        }
    };
    let _ = write_json(run.join("compression.json"), &record);
    (result.unwrap_or(answer), used_attempt)
}
pub(crate) struct PreAccept {
    pub state: String,
    pub sum: Value,
    pub rec: Recorded,
    pub changed: Vec<String>,
    pub can_accept: bool,
}

pub(crate) fn settle_pre_accept(
    meta: &mut Value,
    run: &Path,
    verdict: &str,
    setup_error: &Option<String>,
    holder: Arc<AtomicI32>,
    answer: &str,
) -> PreAccept {
    let mut state = if verdict == "ok" {
        "answered".to_string()
    } else {
        verdict.into()
    };
    let mut sum = json!({"state":state});
    if verdict == "stalled" {
        let reason = json(run.join("stall.json"));
        if reason.is_object() {
            sum["stall"] = reason;
        }
    }
    let initial = if setup_error.is_none() {
        changes::record(meta, run)
    } else {
        None
    };
    let inputs = strings(&meta["protectGenerated"]["inputs"]);
    let needs_generation = inputs.is_empty()
        || initial.as_ref().is_some_and(|rec| {
            rec.0
                .iter()
                .any(|c| worktree::matches_rule(s(c, "path"), &inputs))
        });
    let generated_checked = meta["protectGenerated"].is_object()
        && setup_error.is_none()
        && !lane::stopped()
        && needs_generation;
    let (generated_violations, generation_error) = if generated_checked {
        check_generated(meta, run, holder.clone())
    } else {
        (vec![], None)
    };
    let rec = if generated_checked {
        changes::record(meta, run)
    } else {
        initial
    };
    let changed = rec
        .as_ref()
        .map(|x| {
            x.0.iter()
                .map(|c| s(c, "path").to_string())
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let question_kind = if verdict == "ok" {
        agents::classify_question(answer, changed.is_empty())
    } else {
        agents::QuestionKind::None
    };
    let question = question_kind == agents::QuestionKind::Blocking;
    if question {
        // A blocking question waits for the delegator; acceptance and escalation do not apply.
        sum["question"] = json!(true);
    } else if question_kind == agents::QuestionKind::TrailingNote {
        // Files changed without an opening stop-to-ask signal: run acceptance & review as usual,
        // and carry a factual note to the card.
        sum["answerHasQuestion"] = json!(true);
    }
    let source_changed = crate::source_watch::changed(meta);
    let attributed_source = if s(meta, "mode") == "write" || b(meta, "shell") {
        crate::source_watch::attributed(meta, run, &source_changed)
    } else {
        vec![]
    };
    let source_leaks = crate::source_watch::worktree_leaks(meta);
    let worktree_nm_links = crate::source_watch::worktree_source_node_modules_links(meta);
    let outside_write = !attributed_source.is_empty()
        || !source_leaks.is_empty()
        || !worktree_nm_links.is_empty();
    let protected = meta["protect"]
        .as_array()
        .map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>())
        .unwrap_or_default();
    let allowed = strings(&meta["allow"]);
    let generated_paths = meta["protectGenerated"]["paths"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect::<Vec<_>>();
    let protect_paths = if meta["worktree"].is_object() && s(meta, "mode") == "write" {
        worktree::pending_changed_paths(run, meta).unwrap_or_else(|| changed.clone())
    } else {
        changed.clone()
    };
    let mut violations = protect_paths
        .iter()
        .filter(|path| {
            if worktree::matches_rule(path, &allowed) { return false; }
            if generated_checked
                && generation_error.is_none()
                && worktree::matches_rule(path, &generated_paths)
            {
                return false;
            }
            protected.iter().any(|rule| {
                if rule.ends_with('/') {
                    path.starts_with(rule)
                } else {
                    path == rule
                }
            })
        })
        .cloned()
        .collect::<Vec<_>>();
    violations.extend(
        generated_violations
            .iter()
            .filter(|path| {
                !worktree::matches_rule(path, &allowed) && protected
                    .iter()
                    .any(|rule| worktree::matches_rule(path, &[rule.to_string()]))
            })
            .cloned(),
    );
    violations.sort();
    violations.dedup();
    if let Some((changes, totals)) = &rec {
        sum["changes"] = totals.clone();
        if let Some(pending) = worktree::pending_changes(run, meta) {
            sum["pendingChanges"] = pending;
        }
        if let Ok(Some(shape)) = changes::shape(meta, run, changes) {
            sum["shape"] = shape;
        }
    } else if !s(meta, "top").is_empty() && setup_error.is_none() {
        sum["warning"] = json!("could not snapshot the working tree; changes are unknown");
    }
    if s(meta, "mode") == "read-only" && !changed.is_empty() && verdict == "ok" {
        if meta["worktree"].is_object() {
            sum["readOnlyViolation"] = json!(changed);
            sum["warning"] = json!("the read-only run changed files in its own worktree; they stay there, never applied");
        } else {
            sum["workspaceChanged"] = json!(changed);
            sum["warning"] = json!("the working tree changed during this in-place read-only run; the changes may be the caller's own");
        }
    }
    if !violations.is_empty() {
        state = "rejected".into();
        sum["state"] = json!(state);
        sum["protectViolation"] = json!(violations);
        let reasons = meta["protectReasons"]
            .as_object()
            .map(|reasons| {
                reasons
                    .iter()
                    .filter(|(rule, _)| {
                        violations.iter().any(|path| {
                            path == *rule
                                || (rule.ends_with('/') && path.starts_with(rule.as_str()))
                        })
                    })
                    .map(|(path, reason)| (path.clone(), reason.clone()))
                    .collect::<serde_json::Map<String, Value>>()
            })
            .unwrap_or_default();
        if !reasons.is_empty() {
            sum["protectViolationReasons"] = json!(reasons);
        }
        sum["error"] = json!("protected paths were changed; review protectViolation and remove those changes before retrying");
        if !generated_violations.is_empty() {
            sum["error"] = json!("生成物被手改 / generated output was manually edited; it differs from generated.command output");
        }
    }
    if let Some(error) = &generation_error {
        state = "rejected".into();
        sum["state"] = json!(state);
        sum["error"] = json!(error);
    }
    let mut sync_markers_found = false;
    let sync = json(run.join("sync.json"));
    if b(&sync, "agent") {
        let top = Path::new(s(&meta["worktree"], "path"));
        let mut paths = changed.clone();
        paths.extend(strings(&sync["conflicts"]));
        paths.extend(changes::uncommitted(meta).unwrap_or_default());
        paths.sort();
        paths.dedup();
        let markers = paths
            .into_iter()
            .filter(|p| worktree::has_conflict_markers(&top.join(p)))
            .collect::<Vec<_>>();
        if !markers.is_empty() {
            sync_markers_found = true;
            state = "rejected".into();
            sum["state"] = json!(state);
            sum["syncConflictMarkers"] = json!(markers);
            sum["accept"] = json!({"ok":false,"error":"unresolved sync conflict markers"});
            sum["error"] = json!("resolve sync conflict markers before delivery");
        }
    }
    if !source_changed.is_empty() {
        sum["sourceWorkspaceChanges"] = json!(source_changed);
    }
    if outside_write {
        state = "rejected".into();
        sum["state"] = json!(state);
        let mut violation = if !source_leaks.is_empty() {
            source_leaks.clone()
        } else if !worktree_nm_links.is_empty() {
            worktree_nm_links.clone()
        } else {
            attributed_source.clone()
        };
        if !source_leaks.is_empty() && !attributed_source.is_empty() {
            violation.extend(attributed_source.iter().cloned());
            violation.sort();
            violation.dedup();
        }
        sum["sourceWriteViolation"] = json!(violation);
        if !source_leaks.is_empty() {
            sum["error"] = json!(format!(
                "source node_modules points into this worktree ({}); restore source dependencies before cleaning the worktree / 源仓库的 node_modules 指向了本工作树，清理工作树前请先恢复源仓库依赖",
                source_leaks.join(", ")
            ));
        } else if !worktree_nm_links.is_empty() {
            sum["error"] = json!(format!(
                "worktree node_modules symlinks into the source checkout ({}); package managers would follow it and overwrite the source checkout / 工作树的 node_modules 软链指向了源仓库，包管理器会顺着软链改写源仓库",
                worktree_nm_links.join(", ")
            ));
        }
        sum.as_object_mut().unwrap().remove("question");
    }
    if b(meta, "shell") && (!changed.is_empty() || outside_write) {
        state = "rejected".into();
        sum["state"] = json!(state);
        let mut paths = changed.clone();
        let mut src_hits = attributed_source.clone();
        src_hits.extend(source_leaks.iter().cloned());
        src_hits.extend(worktree_nm_links.iter().cloned());
        src_hits.sort();
        src_hits.dedup();
        paths.extend(src_hits.iter().map(|p| format!("source:{p}")));
        sum["readOnlyViolation"] = json!(paths);
        sum["error"] = json!("只读任务产生了写入 / read-only shell task wrote files");
        sum.as_object_mut().unwrap().remove("question");
    }
    let can_accept = violations.is_empty()
        && !outside_write
        && generation_error.is_none()
        && !sync_markers_found
        && verdict == "ok"
        && !question
        && !lane::stopped();
    PreAccept {
        state,
        sum,
        rec,
        changed,
        can_accept,
    }
}

pub(crate) fn finalize_post_accept(meta: &Value, run: &Path, state: &mut String, sum: &mut Value) {
    // Acceptance commands may edit files too: inspect the actual delivered tree.
    if let Ok(paths) = changes::uncommitted(meta) {
        if !paths.is_empty() {
            sum["commitsDiffer"] = json!(paths);
        }
    }
    let post_leaks = crate::source_watch::worktree_leaks(meta);
    if !post_leaks.is_empty() {
        let source_changed = crate::source_watch::changed(meta);
        if !source_changed.is_empty() {
            sum["sourceWorkspaceChanges"] = json!(source_changed);
        }
        *state = "rejected".into();
        sum["state"] = json!(*state);
        sum["sourceWriteViolation"] = json!(post_leaks);
        sum["error"] = json!(format!(
            "source node_modules points into this worktree ({}); restore source dependencies before cleaning the worktree / 源仓库的 node_modules 指向了本工作树，清理工作树前请先恢复源仓库依赖",
            post_leaks.join(", ")
        ));
        sum.as_object_mut().unwrap().remove("question");
    }
    let sync = json(run.join("sync.json"));
    if b(&sync, "agent") && sum["syncConflictMarkers"].is_null() {
        let top = Path::new(s(&meta["worktree"], "path"));
        let mut paths = strings(&sync["conflicts"]);
        paths.extend(changes::uncommitted(meta).unwrap_or_default());
        paths.sort();
        paths.dedup();
        let markers = paths
            .into_iter()
            .filter(|p| worktree::has_conflict_markers(&top.join(p)))
            .collect::<Vec<_>>();
        if !markers.is_empty() {
            *state = "rejected".into();
            sum["state"] = json!(*state);
            sum["syncConflictMarkers"] = json!(markers);
            sum["accept"] = json!({"ok":false,"error":"unresolved sync conflict markers"});
            sum["error"] = json!("resolve sync conflict markers before delivery");
        }
    }
}

/// Sync `changes`/`pendingChanges`/`shape` fields on `sum` from a recorded `changes::record` snapshot.
pub(crate) fn apply_recorded_changes_to_summary(
    run: &Path,
    meta: &Value,
    rec: &Option<(Vec<Value>, Value)>,
    sum: &mut Value,
) {
    if let Some((entries, totals)) = rec {
        sum["changes"] = totals.clone();
        if let Some(pending) = worktree::pending_changes(run, meta) {
            sum["pendingChanges"] = pending;
        } else if let Some(obj) = sum.as_object_mut() {
            obj.remove("pendingChanges");
        }
        if let Ok(Some(shape)) = changes::shape(meta, run, entries) {
            sum["shape"] = shape;
        } else if let Some(obj) = sum.as_object_mut() {
            obj.remove("shape");
        }
    }
}

/// Restore preserved baseline run statistics after `reaccept` (especially when auto-rework
/// replaced `*sum` via `settle_pre_accept`), and recompute live event/usage stats from disk.
pub(crate) fn refresh_reaccept_summary(
    run: &Path,
    meta: &mut Value,
    sum: &mut Value,
    baseline: &Value,
) {
    for key in [
        "elapsedSeconds",
        "model",
        "turns",
        "session",
        "tokens",
        "tokensDelta",
        "usage",
        "preEditSteps",
        "queuedSeconds",
        "graceSeconds",
        "resumes",
        "transientError",
        "escalatedFrom",
        "cleanup",
        "warnings",
        "evidence",
        "scout",
        "agyAccountSwitch",
        "reviewAgyAccountSwitch",
        "agy404AutoRecovered",
        "agy404AutoRecovery",
        "policyRefused",
        "policyRewriteAttempted",
    ] {
        if sum[key].is_null() && !baseline[key].is_null() {
            sum[key] = baseline[key].clone();
        }
    }

    let evs = runs::events(run);
    if !evs.is_empty() {
        let turns = evs
            .iter()
            .filter(|x| s(x, "e") == "turn")
            .collect::<Vec<_>>();
        let session_id = evs
            .iter()
            .rfind(|x| s(x, "e") == "session" && !s(x, "id").is_empty())
            .map(|last| s(last, "id").to_string())
            .unwrap_or_else(|| s(sum, "session").to_string());
        if !session_id.is_empty() {
            sum["session"] = json!(&session_id);
        }
        if !turns.is_empty() {
            let (tokens, tokens_delta) = compute_tokens_from_events(run, meta, &evs, &session_id);
            if let Some(model) = turns.last().map(|x| &x["model"]).filter(|m| !m.is_null()) {
                sum["model"] = model.clone();
            }
            sum["turns"] = json!(turns.len());
            sum["tokens"] = tokens;
            if let Some(delta) = tokens_delta {
                sum["tokensDelta"] = delta;
            }
        }
        if s(meta, "mode") == "write" {
            sum["preEditSteps"] = json!(crate::scout_first::compute_pre_edit_steps(&evs));
        }
    }

    apply_scout_summary(meta, sum);
    crate::usage::summarize_run_into_summary(run, meta, sum);
    sync_agy_account_fields(run, meta);
    for key in ["agyAccountSwitch", "reviewAgyAccountSwitch"] {
        if meta[key].is_object() {
            sum[key] = meta[key].clone();
        }
    }
    if b(meta, "agy404AutoRecovered") {
        sum["agy404AutoRecovered"] = json!(true);
        if meta["agy404AutoRecovery"].is_object() {
            sum["agy404AutoRecovery"] = meta["agy404AutoRecovery"].clone();
        }
    }
}
fn generated_manifest(
    top: &Path,
    rules: &[String],
) -> Res<std::collections::BTreeMap<String, String>> {
    fn visit(
        top: &Path,
        path: &Path,
        out: &mut std::collections::BTreeMap<String, String>,
    ) -> Res<()> {
        use std::os::unix::fs::PermissionsExt;
        let info = match fs::symlink_metadata(path) {
            Ok(info) => info,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.to_string()),
        };
        if info.is_dir() {
            for item in fs::read_dir(path).map_err(|e| e.to_string())? {
                visit(top, &item.map_err(|e| e.to_string())?.path(), out)?;
            }
        } else {
            let bytes = if info.file_type().is_symlink() {
                use std::os::unix::ffi::OsStrExt;
                fs::read_link(path)
                    .map_err(|e| e.to_string())?
                    .as_os_str()
                    .as_bytes()
                    .to_vec()
            } else if info.is_file() {
                fs::read(path).map_err(|e| e.to_string())?
            } else {
                return Err(format!("unsupported generated file: {}", path.display()));
            };
            let digest = sha1_smol::Sha1::from(&bytes).digest();
            out.insert(
                path.strip_prefix(top)
                    .map_err(|e| e.to_string())?
                    .to_string_lossy()
                    .into(),
                format!(
                    "{}:{}:{digest}",
                    info.file_type().is_symlink(),
                    info.permissions().mode()
                ),
            );
        }
        Ok(())
    }
    let mut out = std::collections::BTreeMap::new();
    for rule in rules {
        visit(top, &top.join(rule.trim_end_matches('/')), &mut out)?;
    }
    Ok(out)
}
fn check_generated(
    meta: &Value,
    run: &Path,
    holder: Arc<AtomicI32>,
) -> (Vec<String>, Option<String>) {
    let spec = &meta["protectGenerated"];
    if !spec.is_object() || s(meta, "mode") != "write" {
        return (vec![], None);
    }
    let result = (|| -> Res<Vec<String>> {
        let top = Path::new(s(meta, "top"));
        let rules = spec["paths"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect::<Vec<_>>();
        let _slot = lane::acquire_shell_for_commands(
            "check protected generation",
            &[s(spec, "command")],
            None,
            Some(run),
            |ahead, _| {
                log_event(run, json!({"e":"queue","ahead":ahead}));
            },
        )?;
        if lane::stopped() {
            return Err("stopped before generation check".into());
        }
        let before = generated_manifest(top, &rules)?;
        let mut log = File::create(run.join("protect-generate.log")).map_err(|e| e.to_string())?;
        let (code, _) = run_shell(
            (s(spec, "command"), "generate"),
            top,
            run,
            &meta["env"],
            crate::worktree::generate_timeout_seconds()?,
            &mut log,
            Some(&holder),
        )?;
        if code != 0 {
            return Err(format!(
                "generated.command failed (exit {code}); see protect-generate.log"
            ));
        }
        let after = generated_manifest(top, &rules)?;
        Ok(before
            .keys()
            .chain(after.keys())
            .filter(|path| before.get(*path) != after.get(*path))
            .cloned()
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect())
    })();
    match result {
        Ok(paths) => (paths, None),
        Err(error) => (vec![], Some(error)),
    }
}
/// The model a run asked Pi for; "default" when it left the choice to Pi.
fn model_label(meta: &Value) -> String {
    Some(s(meta, "model"))
        .filter(|m| !m.is_empty())
        .unwrap_or("default")
        .to_string()
}

/// An attempt on the session this run already has: Pi copies the saved session with `--fork`, so
/// the colleague keeps what it read and changed and only has to carry on. `None` when the attempt
/// saved no session (the agent failed before writing one) — there is nothing to continue.
fn continuation(meta: &Value, run: &Path) -> Option<Value> {
    continuation_with(meta, run, transient::PROMPT)
}

pub(crate) fn continuation_with_file(meta: &Value, run: &Path, prompt_file: &Path) -> Option<Value> {
    let id = runs::events(run)
        .into_iter()
        .rev()
        .find(|event| s(event, "e") == "session" && !s(event, "id").is_empty())
        .map(|event| s(&event, "id").to_string())?;
    let session = agents::continuation_target(meta, &id)?;
    let mut next = meta.clone();
    next["fork"] = json!(session);
    next["agentPromptFile"] = json!(prompt_file);
    // The images went out with the first message and stay in the session; attaching them to a
    // continuation would send them a second time for no reason.
    next["images"] = json!([]);
    // Same-session continuations (e.g. reviewer format-retry after a fallback model start)
    // must keep the slot pinned by the first attempt rather than re-running as a fresh session.
    if let Some(obj) = next.as_object_mut() {
        obj.remove("freshAgySession");
        obj.remove("preferredAgyAccount");
        obj.remove("stickyModelMissing");
        obj.remove("isAgy404Retry");
    }
    Some(next)
}

fn continuation_with(meta: &Value, run: &Path, message: &str) -> Option<Value> {
    let prompt = run.join("resume-prompt.md");
    write(&prompt, format!("{message}\n")).ok()?;
    continuation_with_file(meta, run, &prompt)
}

/// A command that hangs (a test waiting forever, a server that never exits) is killed at the
/// command stall limit. Killing the whole colleague then left no answer at all; instead the same
/// session gets one more turn that names the command, so the colleague can find what hung.
pub(crate) fn resume_stalled(
    meta: &Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (verdict, answer, attempts) = first;
    let reason = json(run.join("stall.json"));
    if verdict != "stalled" || s(&reason, "kind") != "command" || lane::stopped() {
        return (verdict, answer, attempts);
    }
    let minutes = (n(&reason, "seconds") + 30) / 60;
    let message = format!(
        "Delegate stopped your command after {minutes} minutes without it finishing: `{}`. \
         Do not rerun it as is. Find what hung — run the narrower parts on their own, with a \
         timeout and per-test output — fix it if your change caused it, otherwise name it in \
         your answer, then finish the task.",
        s(&reason, "cmd")
    );
    let Some(next) = continuation_with(meta, run, &message) else {
        return (verdict, answer, attempts);
    };
    log_event(
        run,
        json!({"e":"resume","n":1,"error":"command stalled","detail":format!("命令停滞，续做一次：{}", s(&reason, "cmd"))}),
    );
    let attempts = attempts + 1;
    match agents::run_agent(&next, run, attempts, holder, grace) {
        Ok((outcome, text)) => (outcome, text, attempts),
        Err(failure) => {
            let _ = append(
                run.join("stderr.log"),
                &format!("supervisor error: {failure}\n"),
            );
            (verdict, answer, attempts)
        }
    }
}

/// Outcome of checking and (at most once) recovering from a Gemini/agy content-policy refusal
/// at the final conclusion step.
pub(crate) struct PolicyRecovery {
    pub(crate) verdict: String,
    pub(crate) answer: String,
    pub(crate) attempts: i64,
    pub(crate) refused: bool,
    pub(crate) rewrite_attempted: bool,
}

fn attempt_has_policy_refusal(run: &Path, attempt: i64) -> bool {
    let evs = runs::events(run);
    let mut saw_attempt = false;
    let mut matched = false;
    for ev in &evs {
        if ev.get("attempt").and_then(Value::as_i64) == Some(attempt) {
            saw_attempt = true;
            if s(ev, "e") == "turn_error"
                && crate::agy::is_policy_refusal_error(s(ev, "detail"))
            {
                matched = true;
            }
        }
    }
    if saw_attempt {
        return matched;
    }
    evs.iter()
        .rev()
        .find(|ev| s(ev, "e") == "turn_error")
        .is_some_and(|ev| crate::agy::is_policy_refusal_error(s(ev, "detail")))
}

/// If the final conclusion was blocked by Gemini/agy content-policy filtering, append ONE short
/// rewrite prompt at the tail of the SAME session (preserving prefix cache & model binding).
/// Never loops: a second failure marks `refused = true` so callers write a readable fallback and
/// flag status as 「结论被模型服务拒绝」 instead of treating it as a normal conclusion.
pub(crate) fn recover_policy_refusal(
    meta: &Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
) -> PolicyRecovery {
    let (verdict, answer, attempts) = first;
    if lane::stopped() {
        return PolicyRecovery {
            verdict,
            answer,
            attempts,
            refused: false,
            rewrite_attempted: false,
        };
    }
    let answer_refused = verdict == "ok" && crate::agy::is_policy_refusal(&answer);
    let turn_err_refused = verdict == "failed"
        && answer.trim().is_empty()
        && attempt_has_policy_refusal(run, attempts);
    if !answer_refused && !turn_err_refused {
        return PolicyRecovery {
            verdict,
            answer,
            attempts,
            refused: false,
            rewrite_attempted: false,
        };
    }
    let prompt_file = run.join("policy-rewrite-prompt.md");
    let next = write(&prompt_file, format!("{}\n", crate::agy::POLICY_REWRITE_PROMPT))
        .ok()
        .and_then(|()| continuation_with_file(meta, run, &prompt_file))
        .map(|mut m| {
            m["noAppend"] = json!(true);
            m
        });
    let Some(next) = next else {
        log_event(
            run,
            json!({"e":"policy_rewrite_skipped","reason":"no saved session to continue"}),
        );
        return PolicyRecovery {
            verdict: if answer_refused { "ok".into() } else { verdict },
            answer: String::new(),
            attempts,
            refused: true,
            rewrite_attempted: false,
        };
    };
    log_event(
        run,
        json!({"e":"policy_rewrite","n":1,"detail":"最终结论被模型服务策略拦截，同会话尾部重写 1 次"}),
    );
    let next_attempt = attempts + 1;
    match agents::run_agent(&next, run, next_attempt, holder, grace) {
        Ok((rv, rtext))
            if rv == "ok"
                && !rtext.trim().is_empty()
                && !crate::agy::is_policy_refusal(&rtext) =>
        {
            log_event(
                run,
                json!({"e":"policy_rewrite_ok","attempt":next_attempt}),
            );
            PolicyRecovery {
                verdict: rv,
                answer: rtext,
                attempts: next_attempt,
                refused: false,
                rewrite_attempted: true,
            }
        }
        Ok((rv, _)) => {
            log_event(
                run,
                json!({"e":"policy_rewrite_failed","attempt":next_attempt,"verdict":rv}),
            );
            PolicyRecovery {
                verdict: if answer_refused { "ok".into() } else { verdict },
                answer: String::new(),
                attempts: next_attempt,
                refused: true,
                rewrite_attempted: true,
            }
        }
        Err(failure) => {
            let _ = append(
                run.join("stderr.log"),
                &format!("supervisor error: {failure}\n"),
            );
            log_event(
                run,
                json!({"e":"policy_rewrite_failed","attempt":next_attempt,"error":clip(&failure,200)}),
            );
            PolicyRecovery {
                verdict: if answer_refused { "ok".into() } else { verdict },
                answer: String::new(),
                attempts: next_attempt,
                refused: true,
                rewrite_attempted: true,
            }
        }
    }
}

fn format_policy_refused_result(
    run: &Path,
    meta: &Value,
    files: &[String],
    rewrite_attempted: bool,
) -> String {
    let run_id = crate::events::run_id_for(run, meta);
    let review_path = run.join("review.md");
    let mut lines = vec![if rewrite_attempted {
        "结论被模型服务拒绝（已在原会话尾部重写 1 次仍被内容策略拦截）；工作区改动已保留，不当作正常结论。".to_string()
    } else {
        "结论被模型服务拒绝（被内容策略拦截且无可用会话续写）；工作区改动已保留，不当作正常结论。".to_string()
    }];
    if review_path.is_file() {
        lines.push(format!("- 审查报告：{}", review_path.display()));
    } else {
        lines.push("- 审查报告：无（未生成 review.md）".to_string());
    }
    if files.is_empty() {
        lines.push(format!("- 改动文件清单：无改动（或查 `{cli} files {run_id}`）", cli = crate::common::cli_name()));
    } else {
        let preview = if files.len() <= 10 {
            files.join(", ")
        } else {
            format!("{} 等 {} 个文件", files[..10].join(", "), files.len())
        };
        lines.push(format!(
            "- 改动文件清单：`{cli} files {run_id}`（{} 个：{preview}）",
            files.len(), cli = crate::common::cli_name()
        ));
    }
    format!("{}\n", lines.join("\n"))
}

/// What a run did after waiting out an upstream outage.
pub(crate) struct Resumed {
    pub(crate) verdict: String,
    pub(crate) answer: String,
    pub(crate) attempts: i64,
    pub(crate) resumes: i64,
    pub(crate) error: String,
    pub(crate) auth_failed: bool,
}

/// A provider outage is not the task failing: wait for it to pass, check through Pi that the
/// model answers again, then let the same session carry on in this run — same model, same
/// worktree, changes kept. Only when the tries run out does the run fail (and escalate) as before.
///
/// For `agy` OAuth2 401 (`Kind::AuthRefresh`), wait once and re-probe once so `agy` can refresh
/// its access token; if the re-probe or resumed attempt still fails, judge permanent failure.
fn missing_tool_error(meta: &Value) -> String {
    format!(
        "missing required tools: {}",
        agents::BackendKind::from_meta(meta).bin()
    )
}

pub(crate) fn resume_transient(
    meta: &Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
) -> Resumed {
    resume_transient_with_waits(meta, run, first, holder, grace, &transient::waits())
}

fn resume_transient_with_waits(
    meta: &Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
    waits: &[f64],
) -> Resumed {
    let (mut verdict, mut answer, mut attempts) = first;
    let is_agy =
        crate::agy::is_agy(s(meta, "model")) || s(meta, "agent") == crate::agy::BIN;
    let (mut tried, mut resumes, mut error) = (0usize, 0i64, String::new());
    let mut auth_probed = false;
    let mut auth_failed = false;
    while verdict == "failed" && !lane::stopped() {
        let Some((found_kind, found)) = transient::ended_by_kind(run, attempts) else {
            // The latest failed attempt is permanent or unknown: clear any stale transient basis
            // from an earlier attempt so escalation cannot trigger on a permanent failure.
            error.clear();
            break;
        };
        if found_kind == transient::Kind::AuthRefresh {
            if !is_agy {
                error.clear();
                break;
            }
            if auth_probed || waits.is_empty() {
                auth_failed = true;
                error.clear();
                break;
            }
            auth_probed = true;
            let wait = waits[tried.min(waits.len() - 1)];
            tried += 1;
            let waiting = format!(
                "agy 401 鉴权过期，等待 {}s 后重探刷新令牌（仅 1 次）",
                (wait * 10.0).round() / 10.0
            );
            log_event(
                run,
                json!({"e":"resume","n":tried,"waitSeconds":wait,"kind":"auth_refresh","error":found,"detail":waiting}),
            );
            if !transient::wait(wait) {
                break;
            }
            let bin = Some(s(meta, "agentBin"))
                .filter(|path| !path.is_empty())
                .map(PathBuf::from)
                .or_else(|| agents::agent_bin(agents::colleague(s(meta, "model"))));
            let pinned_acct = {
                let disk = json(run.join("meta.json"));
                let d = s(&disk, "agyAccount");
                if !d.is_empty() {
                    Some(d.to_string())
                } else {
                    let m = s(meta, "agyAccount");
                    (!m.is_empty()).then(|| m.to_string())
                }
            };
            let down = match bin {
                Some(bin) => probe::recovered_for_account(
                    &bin,
                    s(meta, "model"),
                    &meta["env"],
                    &meta["agy"],
                    transient::probe_timeout(),
                    pinned_acct.as_deref(),
                ),
                None => Err("missing required tools: agy".to_string()),
            };
            if let Err(down) = down {
                log_event(
                    run,
                    json!({"e":"resume_skipped","n":tried,"kind":"auth_refresh","error":down}),
                );
                if let Some(ref acct) = pinned_acct {
                    let _ = crate::agy_accounts::mark_slot_auth_failed(acct, epoch() as i64, &down);
                }
                auth_failed = true;
                error.clear();
                break;
            }
            let next = match continuation(meta, run) {
                Some(next) => next,
                None if attempts == 1 => meta.clone(),
                None => {
                    log_event(
                        run,
                        json!({"e":"resume_skipped","n":tried,"kind":"auth_refresh","error":"no saved session to continue"}),
                    );
                    auth_failed = true;
                    error.clear();
                    break;
                }
            };
            resumes += 1;
            attempts += 1;
            match agents::run_agent(&next, run, attempts, holder.clone(), grace.clone()) {
                Ok((outcome, text)) => {
                    verdict = outcome;
                    answer = text;
                }
                Err(failure) => {
                    error = failure.clone();
                    let _ = append(
                        run.join("stderr.log"),
                        &format!("supervisor error: {failure}\n"),
                    );
                    auth_failed = true;
                    break;
                }
            }
            continue;
        }
        if tried >= waits.len() {
            error = found;
            break;
        }
        error = found;
        let wait = waits[tried];
        tried += 1;
        let waiting = format!(
            "上游中断，第 {tried} 次续做，等待 {}s",
            (wait * 10.0).round() / 10.0
        );
        log_event(
            run,
            json!({"e":"resume","n":tried,"waitSeconds":wait,"error":error,"detail":waiting}),
        );
        if !transient::wait(wait) {
            break;
        }
        // Ask the same executable the attempt ran on: Pi, agy and codex keep different sessions.
        let colleague = agents::BackendKind::from_meta(meta).bin();
        let bin = Some(s(meta, "agentBin"))
            .filter(|path| !path.is_empty())
            .map(PathBuf::from)
            .or_else(|| agents::agent_bin(colleague));
        let down = match bin {
            Some(bin) => probe::recovered(
                &bin,
                s(meta, "model"),
                &meta["env"],
                &meta["agy"],
                transient::probe_timeout(),
            ),
            None => Err(missing_tool_error(meta)),
        };
        if let Err(down) = down {
            // Still down: sending the task would fail again, so spend no attempt on it.
            log_event(run, json!({"e":"resume_skipped","n":tried,"error":down}));
            continue;
        }
        let next = match continuation(meta, run) {
            Some(next) => next,
            None if attempts == 1 => meta.clone(),
            None => {
                log_event(
                    run,
                    json!({"e":"resume_skipped","n":tried,"error":"no saved session to continue"}),
                );
                break;
            }
        };
        resumes += 1;
        attempts += 1;
        match agents::run_agent(&next, run, attempts, holder.clone(), grace.clone()) {
            Ok((outcome, text)) => {
                verdict = outcome;
                answer = text;
            }
            Err(failure) => {
                error = failure.clone();
                let _ = append(
                    run.join("stderr.log"),
                    &format!("supervisor error: {failure}\n"),
                );
                break;
            }
        }
    }
    if lane::stopped() {
        verdict = "stopped".into();
    }
    if auth_failed && is_agy {
        let disk = json(run.join("meta.json"));
        let acct = {
            let d = s(&disk, "agyAccount");
            if !d.is_empty() { d } else { s(meta, "agyAccount") }
        };
        if !acct.is_empty() {
            let _ = crate::agy_accounts::mark_slot_auth_failed(acct, epoch() as i64, "agy 401 auth failed");
        }
    }
    Resumed {
        verdict,
        answer,
        attempts,
        resumes,
        error,
        auth_failed,
    }
}
#[derive(Debug, PartialEq, Eq)]
enum EscalateOutcome {
    Skipped,
    Ready,
    Queued(String),
}

fn build_escalate_prompt_with_delivered_appends(
    run: &Path,
    meta: &Value,
    delivered: &[crate::pending_reply::AppendItem],
) -> String {
    let mut sections: Vec<String> = Vec::new();
    let orig_prompt = if !s(meta, "fork").is_empty() {
        build_model_missing_fresh_prompt(run, meta)
    } else {
        read(run.join("prompt.md"))
    };
    if !orig_prompt.trim().is_empty() {
        sections.push(orig_prompt.trim().to_string());
    }
    let mut lines = Vec::new();
    for item in delivered {
        lines.push(format!(
            "### 追加 #{}（{}）\n\n{}",
            item.seq,
            item.queued_at,
            item.message.trim()
        ));
    }
    if let Some(note) = crate::pending_reply::merge_git_ignored_notes(delivered) {
        lines.push(note);
    }
    sections.push(format!(
        "## 运行期间已投递的追加指令（升档切换新会话后必须一并落实）\n\n{}",
        lines.join("\n\n")
    ));
    let max_round = runs::max_round_result_num(run);
    if max_round > 0 {
        let mut refs = Vec::new();
        for idx in 1..=max_round {
            let p = run.join(format!("round-{idx}-result.md"));
            if p.is_file() {
                refs.push(format!("- 第 {idx} 轮结果：`{}`", p.display()));
            }
        }
        if !refs.is_empty() {
            sections.push(format!("## 前序轮次答复文件索引\n\n{}", refs.join("\n")));
        }
    }
    format!("{}\n", sections.join("\n\n"))
}

fn resolve_escalation_model_cap(meta: &Value, next_model: &str, next_candidate: &Value) -> Value {
    let mut cap = if meta["tierConfig"].is_object() {
        crate::models::model_cap(&meta["tierConfig"], next_model).unwrap_or(Value::Null)
    } else {
        let top = if !s(&meta["worktree"], "source").is_empty() {
            Some(PathBuf::from(s(&meta["worktree"], "source")))
        } else if !s(meta, "top").is_empty() {
            Some(PathBuf::from(s(meta, "top")))
        } else {
            None
        };
        crate::config::load(top.as_deref())
            .ok()
            .and_then(|cfg| crate::models::model_cap(&cfg.value, next_model).ok())
            .unwrap_or(Value::Null)
    };
    if let Some(cand_limit) = next_candidate["maxActive"].as_u64() {
        if cap["limit"].as_u64().is_none_or(|n| cand_limit < n) {
            let name = {
                let n = s(next_candidate, "name");
                if !n.is_empty() {
                    n
                } else {
                    next_model
                }
            };
            cap = json!({"name": name, "limit": cand_limit});
        }
    }
    cap
}

fn escalate_checked(
    meta: &mut Value,
    run: &Path,
    state: &str,
    recorded: bool,
    changed: &[String],
    protected: bool,
) -> Res<EscalateOutcome> {
    if runs::agent_pinned(meta)
        || protected
        || !["malformed", "failed", "timeout", "rejected"].contains(&state)
    {
        return Ok(EscalateOutcome::Skipped);
    }
    if !changed.is_empty() || (s(meta, "mode") != "read-only" && !recorded) {
        return Ok(EscalateOutcome::Skipped);
    }
    let candidates = meta["tierCandidates"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    let Some(next) = crate::models::next_candidate(
        s(meta, "model"),
        &candidates,
        meta["tierCandidateIndex"].as_u64().unwrap_or(0) as usize,
    ) else {
        return Ok(EscalateOutcome::Skipped);
    };
    let next_model = s(&next, "model").to_string();

    // Preserve any in-run follow-up appends (text + images) when escalating into a fresh session.
    let delivered = crate::pending_reply::delivered_in_run_items(run);
    let mut merged_images = meta["images"].as_array().cloned().unwrap_or_default();
    if !delivered.is_empty() {
        for img in crate::pending_reply::merged_images(&delivered) {
            if !merged_images.contains(&img) {
                merged_images.push(img);
            }
        }
    }
    if !merged_images.is_empty()
        && agents::BackendKind::from_model(&next_model) == agents::BackendKind::Pi
    {
        let listed = agents::pi_models();
        crate::models::guard_images(&next_model, &listed)?;
    }

    // Resolve target colleague identity & config cap outside `.state.lock` (no subprocess in lock).
    let colleague = agents::colleague(&next_model);
    let new_identity = if s(meta, "agent") != colleague {
        Some(agents::agent_identity(colleague)?)
    } else {
        None
    };
    let target_model_cap = resolve_escalation_model_cap(meta, &next_model, &next);

    let escalate_prompt_file = if !delivered.is_empty() {
        let prompt_path = run.join("escalate-prompt.md");
        let body = build_escalate_prompt_with_delivered_appends(run, meta, &delivered);
        write(&prompt_path, body)?;
        Some(prompt_path)
    } else {
        None
    };

    let mut candidate_meta = meta.clone();
    candidate_meta["escalatedFrom"] = json!(model_label(meta));
    candidate_meta["model"] = next["model"].clone();
    candidate_meta["modelName"] = next["name"].clone();
    candidate_meta["tierCandidateIndex"] = next["index"].clone();
    candidate_meta["thinking"] = next["thinking"].clone();
    candidate_meta["modelCap"] = target_model_cap;
    candidate_meta["fork"] = Value::Null;
    candidate_meta["freshAgySession"] = json!(true);
    if !delivered.is_empty() {
        candidate_meta["images"] = json!(merged_images);
    }
    if let Some(ref prompt_path) = escalate_prompt_file {
        candidate_meta["agentPromptFile"] = json!(prompt_path);
    }
    if let Some((bin, version)) = new_identity {
        candidate_meta["agent"] = json!(colleague);
        candidate_meta["agentBin"] = json!(bin);
        candidate_meta["agentVersion"] = json!(version);
    }
    sync_agy_account_fields(run, &mut candidate_meta);

    // Atomically validate target model concurrency cap and transfer slot reservation under `.state.lock`.
    let slots = state_dir();
    let _state_guard = crate::locks::acquire_state(&slots).map_err(|e| e.to_string())?;
    let self_name = run.file_name();
    let others: Vec<PathBuf> = launch::active_machine(&slots)
        .into_iter()
        .filter(|other| other != run && other.file_name() != self_name)
        .collect();
    candidate_meta["queuedNs"] = json!(now_ns() as u64);
    let reason = crate::queue::reason(&candidate_meta, &others)?;

    *meta = candidate_meta;
    if let Some(reason) = reason {
        touch(run.join(".waiting"));
        meta["queuedAt"] = json!(iso());
        write_meta_preserving_caller_clearing(run, meta, &["agyAccount", "agyAccountSwitch"])?;
        crate::queue::update(run, &reason, crate::queue::ahead(meta))?;
        return Ok(EscalateOutcome::Queued(reason));
    }

    write_meta_preserving_caller_clearing(run, meta, &["agyAccount", "agyAccountSwitch"])?;
    Ok(EscalateOutcome::Ready)
}

fn wait_for_escalation_slot(run: &Path, meta: &mut Value) -> Res<bool> {
    let slots = state_dir();
    loop {
        let state_guard = crate::locks::acquire_state(&slots).map_err(|e| e.to_string())?;
        if lane::stopped() {
            let _ = fs::remove_file(run.join(".waiting"));
            return Ok(false);
        }
        let others = launch::active_machine(&slots);
        if let Some(reason) = crate::queue::reason(meta, &others)? {
            crate::queue::update(run, &reason, crate::queue::ahead(meta))?;
        } else {
            let waiting_file = run.join(".waiting");
            if waiting_file.exists() {
                fs::remove_file(&waiting_file)
                    .map_err(|e| format!("failed to remove {}: {e}", waiting_file.display()))?;
            }
            drop(state_guard);
            crate::index::upsert_run(run);
            crate::board::refresh_for_run(run);
            return Ok(true);
        }
        drop(state_guard);
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[cfg(test)]
fn escalate(
    meta: &mut Value,
    run: &Path,
    state: &str,
    recorded: bool,
    changed: &[String],
    protected: bool,
) -> Res<bool> {
    Ok(matches!(
        escalate_checked(meta, run, state, recorded, changed, protected)?,
        EscalateOutcome::Ready
    ))
}

fn collect_modified_files_index(workdir: &Path) -> Vec<String> {
    let Ok(out) = git(workdir, &["status", "--porcelain"]) else {
        return Vec::new();
    };
    let text = String::from_utf8_lossy(&out);
    let mut files: Vec<String> = text
        .lines()
        .filter_map(|line| {
            if line.len() < 4 {
                return None;
            }
            let path = line[3..].trim();
            if path.is_empty() {
                None
            } else {
                Some(path.to_string())
            }
        })
        .collect();
    files.sort();
    files.dedup();
    files
}

/// Build an index-style handoff prompt when a writer exhausts its `agy` account mid-run.
/// Includes:
/// 1. Original `prompt.md`
/// 2. Already-consumed `in_run` follow-up messages from `appends.json`
/// 3. Current rework round's `verdict_file` (when in a rework round)
/// 4. Index of modified files in `workdir` (instructing the new session to run `git status` / `git diff`
///    and continue without inlining a huge diff).
pub(crate) fn build_writer_handoff_prompt(
    run: &Path,
    workdir: &Path,
    verdict_file: Option<&Path>,
) -> String {
    let mut sections: Vec<String> = Vec::new();
    sections.push(
        "上一会话在执行中途遇到账号额度耗尽，已自动切换账号开启新会话接力。\n\
         当前工作目录与所有已有文件改动均保留在磁盘上。\n\
         请先执行 `git status` 和 `git diff` 核对已有改动，在此基础上继续完成任务，不要推翻已完成的正确改动。"
            .to_string(),
    );

    let orig_prompt = read(run.join("prompt.md"));
    if !orig_prompt.trim().is_empty() {
        sections.push(format!("## 原始任务说明\n\n{}", orig_prompt.trim()));
    }

    let delivered = crate::pending_reply::delivered_in_run_items(run);
    if !delivered.is_empty() {
        let mut lines = Vec::new();
        for item in &delivered {
            lines.push(format!(
                "### 追加 #{}（{}）\n\n{}",
                item.seq,
                item.queued_at,
                item.message.trim()
            ));
        }
        if let Some(note) = crate::pending_reply::merge_git_ignored_notes(&delivered) {
            lines.push(note);
        }
        sections.push(format!(
            "## 运行期间已消费的追加指令（必须一并落实）\n\n{}",
            lines.join("\n\n")
        ));
    }

    if let Some(vf) = verdict_file {
        let verdict_text = read(vf);
        if !verdict_text.trim().is_empty() {
            sections.push(format!(
                "## 本轮返工审查意见（原文：{}）\n\n{}",
                vf.display(),
                verdict_text.trim()
            ));
        }
    }

    let modified = collect_modified_files_index(workdir);
    if modified.is_empty() {
        sections.push(
            "## 当前工作区已改动文件索引\n\n（当前无未提交改动，请先运行 `git status` / `git log -n 3` 确认状态后继续）"
                .to_string(),
        );
    } else {
        let max_show = 40usize;
        let mut list: Vec<String> = modified
            .iter()
            .take(max_show)
            .map(|p| format!("- `{p}`"))
            .collect();
        if modified.len() > max_show {
            list.push(format!("- … 等共 {} 个文件", modified.len()));
        }
        sections.push(format!(
            "## 当前工作区已改动文件索引（共 {} 个，请先执行 `git status` / `git diff` 查看后再续做）\n\n{}",
            modified.len(),
            list.join("\n")
        ));
    }

    let max_round = runs::max_round_result_num(run);
    if max_round > 0 {
        let mut refs = Vec::new();
        for r in 1..=max_round {
            let p = run.join(format!("round-{r}-result.md"));
            if p.is_file() {
                refs.push(format!("- `{}`", p.display()));
            }
        }
        if !refs.is_empty() {
            sections.push(format!(
                "## 先前轮次答复原文索引（按需查看）\n\n{}",
                refs.join("\n")
            ));
        }
    }

    format!("{}\n", sections.join("\n\n"))
}

/// Hot KV-cache window for fast `accept` retry staying on the same session/tier (seconds).
pub(crate) const HOT_CACHE_MAX_SECS: f64 = 240.0;
/// Cold KV-cache TTL threshold: past 300s, resuming `--conversation` misses KV cache and
/// re-ingests full history, so reopen a fresh compact session instead.
pub(crate) const COLD_CACHE_TTL_SECS: f64 = 300.0;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReworkPlan {
    /// Escalate model/thinking to the configured higher-tier `autoEscalate`-eligible target.
    pub escalate: bool,
    /// Open a fresh compact session (`freshAgySession: true`, `fork: null`) instead of
    /// resuming the previous `--conversation`.
    pub fresh_compact: bool,
    /// Machine-readable reason tag for events/logs/tests.
    pub reason: &'static str,
}

/// Decide escalation & session-reopen strategy for automatic reviewer `REWORK` inside supervisor.
///
/// P18 empirical probe (`agy 1.5.25`): resuming `--conversation` across `medium -> high` yields
/// `delta cache_read_tokens = 0` (full KV-cache miss). Therefore both cold cache (`>300s`) and
/// tier escalation reopen a fresh compact session; non-`agy` (Pi) runs keep legacy continuation.
pub(crate) fn decide_review_rework_plan(
    is_agy: bool,
    agent_pinned: bool,
    has_escalation_target: bool,
    elapsed_since_author_secs: f64,
    _rework_rounds: u64,
) -> ReworkPlan {
    if !is_agy {
        return ReworkPlan {
            escalate: false,
            fresh_compact: false,
            reason: "non_agy",
        };
    }
    let cold_cache = elapsed_since_author_secs > COLD_CACHE_TTL_SECS;
    let escalate = !agent_pinned && has_escalation_target;
    let fresh_compact = cold_cache || escalate;
    let reason = match (escalate, cold_cache) {
        (true, true) => "rework_cold_cache_escalate",
        (true, false) => "rework_escalate",
        (false, true) => "cold_cache_compact",
        (false, false) => "same_session",
    };
    ReworkPlan {
        escalate,
        fresh_compact,
        reason,
    }
}

/// Decide escalation & session-reopen strategy for `rway reply` continuing a finished/rejected run:
/// - First `accept` failure (`rejected`, `prior_reworks == 0`) within hot cache (`<240s`):
///   stay on the same model and session (no escalation, preserve KV cache).
/// - Repeat failure (`rejected` with `prior_reworks >= 1`) or cold cache (`>300s`):
///   escalate to the configured higher `autoEscalate`-eligible tier (unless `--model` pinned) and reopen a
///   fresh compact session.
#[allow(clippy::too_many_arguments)]
pub(crate) fn decide_reply_rework_plan(
    is_agy: bool,
    is_write: bool,
    switching: bool,
    already_fresh: bool,
    agent_pinned: bool,
    has_escalation_target: bool,
    parent_state: &str,
    prior_reworks: u64,
    elapsed_since_parent_secs: f64,
) -> ReworkPlan {
    if !is_agy || !is_write || switching || already_fresh {
        return ReworkPlan {
            escalate: false,
            fresh_compact: false,
            reason: "skip",
        };
    }
    let cold_cache = elapsed_since_parent_secs > COLD_CACHE_TTL_SECS;
    let hot_cache = elapsed_since_parent_secs < HOT_CACHE_MAX_SECS;
    let is_rejected = parent_state == "rejected";

    if is_rejected && prior_reworks == 0 && hot_cache {
        return ReworkPlan {
            escalate: false,
            fresh_compact: false,
            reason: "accept_hot_stay",
        };
    }

    let repeat_failure = is_rejected && prior_reworks >= 1;
    if repeat_failure || cold_cache {
        let escalate = !agent_pinned && has_escalation_target;
        let fresh_compact = cold_cache || escalate;
        let reason = match (escalate, cold_cache) {
            (true, true) => "reply_cold_cache_escalate",
            (true, false) => "reply_repeat_failure_escalate",
            (false, true) => "reply_cold_cache_compact",
            (false, false) => "same_session",
        };
        return ReworkPlan {
            escalate,
            fresh_compact,
            reason,
        };
    }

    ReworkPlan {
        escalate: false,
        fresh_compact: false,
        reason: "same_session",
    }
}

fn thinking_rank(level: &str) -> u8 {
    match level.trim().to_ascii_lowercase().as_str() {
        "off" | "minimal" => 1,
        "low" => 2,
        "medium" => 3,
        "high" => 4,
        "xhigh" => 5,
        "max" => 6,
        _ => 0,
    }
}

fn cost_rank(cost: &str) -> Option<u8> {
    match cost.trim().to_ascii_lowercase().as_str() {
        "low" => Some(1),
        "main" => Some(2),
        "high" => Some(3),
        _ => None,
    }
}

fn alias_cost_rank(config: &Value, raw_alias: &str) -> Option<u8> {
    let entry = config.get("models")?.get(raw_alias)?;
    cost_rank(s(entry, "cost"))
}

fn model_cost_rank(
    config: &Value,
    model_id: &str,
    listed: &[crate::models::PiModel],
) -> Option<u8> {
    let aliases = config.get("models").and_then(Value::as_object)?;
    let mut best: Option<u8> = None;
    for (key, entry) in aliases {
        let Ok(resolved) = crate::models::resolve_model(key, config, listed) else {
            continue;
        };
        if resolved != model_id {
            continue;
        }
        if let Some(rank) = cost_rank(s(entry, "cost")) {
            best = Some(best.map_or(rank, |prev| prev.max(rank)));
        }
    }
    best
}

/// Pure, I/O-free resolved specification for a rework escalation target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReworkEscalationSpec {
    pub model: String,
    pub model_name: String,
    pub thinking: Option<String>,
    pub agent: &'static str,
}

/// Structured reason why rework escalation was skipped or paused (fail-closed).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReworkEscalationSkip {
    pub code: String,
    pub reason: String,
}

/// True when `target` is strictly above `(current_model, current_thinking)`.
pub(crate) fn is_strictly_higher_target(
    current_model: &str,
    current_thinking: &str,
    target_model: &str,
    target_thinking: &str,
) -> bool {
    if target_model.is_empty() {
        return false;
    }
    if target_model == current_model {
        thinking_rank(target_thinking) > thinking_rank(current_thinking)
    } else {
        true
    }
}

fn format_rework_no_eligible_reason(err: &crate::route::NoEligibleModel) -> String {
    let has_high_cost_guard = err.evaluations.iter().any(|e| {
        e.rejections
            .iter()
            .any(|r| r.code == crate::route::RejectionCode::HighCostEscalateRequiresBudget)
    });
    let has_auto_escalate_denied = err.evaluations.iter().any(|e| {
        e.rejections
            .iter()
            .any(|r| r.code == crate::route::RejectionCode::AutoEscalateNotAllowed)
    });
    let hint = if err.code == "auto_escalate_denied" && has_high_cost_guard && !has_auto_escalate_denied {
        "；迁移提示：cost=high 模型用于自动返工升档须经带 \"maxCost\": \"high\" 预算上限的 role 显式授权"
    } else if err.code == "auto_escalate_denied" {
        "；迁移提示：请在目标 models.<alias> 中显式声明 \"autoEscalate\": true（若 cost=high 须经带 \"maxCost\": \"high\" 的 role 授权），或改用含合格候选的 {\"role\": \"...\"}"
    } else {
        ""
    };
    format!("返工升档未触发（{}）：{}{}", err.code, err.summary, hint)
}

/// Collect aliases matching `(current_model, current_thinking)` (or same model at equal/lower
/// thinking) so `route::resolve()` excludes them via `exclude_aliases` and never re-selects the
/// just-failed target.
fn current_rework_exclude_aliases(
    config: &Value,
    current_model: &str,
    current_thinking: &str,
    listed: &[crate::models::PiModel],
) -> Vec<String> {
    let mut excluded = Vec::new();
    if !current_model.is_empty() {
        excluded.push(current_model.to_string());
    }
    let cur_rank = thinking_rank(current_thinking);
    if let Some(models_map) = config.get("models").and_then(Value::as_object) {
        for (alias, val) in models_map {
            let matches_model = crate::models::alias_model(val) == Some(current_model)
                || crate::models::resolve_model(alias, config, listed)
                    .ok()
                    .as_deref()
                    == Some(current_model);
            if !matches_model {
                continue;
            }
            let alias_think = crate::models::thinking(None, &json!(alias), config)
                .ok()
                .flatten()
                .unwrap_or_default();
            if thinking_rank(&alias_think) <= cur_rank && !excluded.iter().any(|x| x == alias) {
                excluded.push(alias.clone());
            }
        }
    }
    excluded
}

/// Pure configuration-level resolution of the rework escalation target through `route::resolve()`.
///
/// Priority:
/// 1. `config.review.reworkModel` (string alias or `{"role": "..."}`) — fail-closed when configured.
/// 2. `config.classModels.hard` (string alias or `{"role": "..."}`) — only when `review.reworkModel`
///    is unset.
/// 3. Deterministic scan of `config.models` for an alias on the same base model with strictly higher
///    thinking and `autoEscalate: true`.
///
/// Safety guards (enforced by `route::resolve()` with `RoutePurpose::ReworkEscalation`):
/// - `require_auto_escalate = true`: candidates MUST declare `autoEscalate: true` (`None` / `false`
///   rejected); `cost == High` requires an explicit `maxCost: "high"` budget boundary.
/// - `exclude_aliases`: prevents re-selecting the currently failing alias/model.
/// - No cost downgrade: never downgrades cross-model to a lower `cost` tier.
pub(crate) fn resolve_rework_escalation_decision(
    config: &Value,
    current_model: &str,
    current_thinking: &str,
    listed: &[crate::models::PiModel],
) -> Result<ReworkEscalationSpec, ReworkEscalationSkip> {
    if current_model.is_empty() {
        return Err(ReworkEscalationSkip {
            code: "empty_current_model".to_string(),
            reason: "当前模型为空，跳过返工升档".to_string(),
        });
    }

    let exclude_aliases =
        current_rework_exclude_aliases(config, current_model, current_thinking, listed);
    let current_cost = model_cost_rank(config, current_model, listed);
    let avail = crate::route::RouteAvailability::default();

    let validate_decision = |decision: crate::route::RouteDecision,
                             allow_same_cost_cross_model: bool|
     -> Result<ReworkEscalationSpec, ReworkEscalationSkip> {
        let think = decision.thinking.clone().unwrap_or_default();
        if !is_strictly_higher_target(current_model, current_thinking, &decision.model_id, &think) {
            return Err(ReworkEscalationSkip {
                code: "not_strictly_higher".to_string(),
                reason: format!(
                    "目标 '{}'（{}, thinking={}）不高于当前模型（{}, thinking={}），跳过返工升档",
                    decision.alias, decision.model_id, think, current_model, current_thinking
                ),
            });
        }
        if decision.model_id != current_model {
            let target_cost = alias_cost_rank(config, &decision.alias)
                .or_else(|| model_cost_rank(config, &decision.model_id, listed));
            if allow_same_cost_cross_model {
                if matches!((current_cost, target_cost), (Some(cur), Some(tgt)) if tgt < cur) {
                    return Err(ReworkEscalationSkip {
                        code: "cost_downgrade_blocked".to_string(),
                        reason: format!(
                            "目标 '{}' 的成本档位低于当前模型，拒绝跨模型降级",
                            decision.alias
                        ),
                    });
                }
            } else {
                match (current_cost, target_cost) {
                    (Some(cur), Some(tgt)) if tgt > cur => {}
                    _ => {
                        return Err(ReworkEscalationSkip {
                            code: "unproven_cost_upgrade".to_string(),
                            reason: format!(
                                "目标 '{}' 无法证明高于当前模型成本档位，拒绝未经 review.reworkModel 显式配置的跨模型切换",
                                decision.alias
                            ),
                        });
                    }
                }
            }
        }
        let col = agents::colleague(&decision.model_id);
        Ok(ReworkEscalationSpec {
            model: decision.model_id,
            model_name: decision.alias,
            thinking: decision.thinking.filter(|t| !t.is_empty()),
            agent: col,
        })
    };

    // 1. Explicit `review.reworkModel` (alias or `{"role": "..."}`): strictly fail-closed.
    let rw_val = &config["review"]["reworkModel"];
    if !rw_val.is_null() && !rw_val.as_str().is_some_and(|s| s.trim().is_empty()) {
        let rw_ref = crate::models::ModelOrRoleRef::from_value(rw_val, "review.reworkModel")
            .map_err(|err| ReworkEscalationSkip {
                code: "invalid_rework_model".to_string(),
                reason: format!("review.reworkModel 配置非法：{err}"),
            })?;
        let mut req = crate::route::RouteRequest::new(
            crate::route::RoutePurpose::ReworkEscalation,
            crate::route::RouteTarget::ModelOrRole(rw_ref),
        );
        req.exclude_aliases = exclude_aliases;
        let decision = crate::route::resolve(&req, config, &avail).map_err(|no_elig| {
            ReworkEscalationSkip {
                code: no_elig.code.clone(),
                reason: format_rework_no_eligible_reason(&no_elig),
            }
        })?;
        return validate_decision(decision, true);
    }

    let mut last_skip: Option<ReworkEscalationSkip> = None;

    // 2. Legacy fallback: `classModels.hard` (still routed through `route::resolve()` with
    //    `require_auto_escalate = true` and `exclude_aliases`).
    if config
        .get("classModels")
        .and_then(|c| c.get("hard"))
        .is_some_and(|v| !v.is_null())
    {
        let mut req = crate::route::RouteRequest::new(
            crate::route::RoutePurpose::ReworkEscalation,
            crate::route::RouteTarget::Class("hard".to_string()),
        );
        req.exclude_aliases = exclude_aliases.clone();
        match crate::route::resolve(&req, config, &avail) {
            Ok(decision) => match validate_decision(decision, false) {
                Ok(spec) => return Ok(spec),
                Err(skip) => last_skip = Some(skip),
            },
            Err(no_elig) => {
                last_skip = Some(ReworkEscalationSkip {
                    code: no_elig.code.clone(),
                    reason: format_rework_no_eligible_reason(&no_elig),
                });
            }
        }
    }

    // 3. Fallback: deterministic scan of `config.models` for an alias on the same base model with
    //    strictly higher thinking and `autoEscalate: true` (validated by `route::resolve()`).
    if let Some(aliases) = config.get("models").and_then(Value::as_object) {
        let mut keys: Vec<&String> = aliases.keys().collect();
        keys.sort();
        let mut best: Option<(u8, ReworkEscalationSpec)> = None;
        for key in keys {
            let mut req = crate::route::RouteRequest::new(
                crate::route::RoutePurpose::ReworkEscalation,
                crate::route::RouteTarget::ModelOrRole(crate::models::ModelOrRoleRef::Alias(
                    key.clone(),
                )),
            );
            req.exclude_aliases = exclude_aliases.clone();
            let Ok(decision) = crate::route::resolve(&req, config, &avail) else {
                continue;
            };
            if decision.model_id != current_model {
                continue;
            }
            let think = decision.thinking.as_deref().unwrap_or("");
            let rank = thinking_rank(think);
            if rank <= thinking_rank(current_thinking) {
                continue;
            }
            let prefer = best.as_ref().is_none_or(|(best_rank, _)| rank < *best_rank);
            if prefer {
                if let Ok(spec) = validate_decision(decision, false) {
                    best = Some((rank, spec));
                }
            }
        }
        if let Some((_, spec)) = best {
            return Ok(spec);
        }
    }

    Err(last_skip.unwrap_or_else(|| ReworkEscalationSkip {
        code: "no_rework_escalation_target".to_string(),
        reason: "未找到合格的返工升档目标（请配置 review.reworkModel 并确保候选模型声明 autoEscalate: true）".to_string(),
    }))
}

/// Pure configuration-level resolution of the higher-tier rework escalation target (no external
/// binary I/O), routed via `route::resolve()`.
pub(crate) fn resolve_rework_escalation_spec(
    config: &Value,
    current_model: &str,
    current_thinking: &str,
    listed: &[crate::models::PiModel],
) -> Option<ReworkEscalationSpec> {
    resolve_rework_escalation_decision(config, current_model, current_thinking, listed).ok()
}

/// Resolve the higher-tier rework escalation target from config and attach colleague binary
/// identity for snapshot into `meta["reworkEscalation"]`.
pub(crate) fn resolve_rework_escalation_target(
    config: &Value,
    current_model: &str,
    current_thinking: &str,
    listed: &[crate::models::PiModel],
) -> Option<Value> {
    let spec = resolve_rework_escalation_spec(config, current_model, current_thinking, listed)?;
    let (bin, ver) = agents::agent_identity(spec.agent).ok()?;
    Some(json!({
        "model": spec.model,
        "modelName": spec.model_name,
        "thinking": spec.thinking.map(|t| json!(t)).unwrap_or(Value::Null),
        "agent": spec.agent,
        "agentBin": bin,
        "agentVersion": ver,
        "autoEscalate": true,
    }))
}

/// Return the snapshotted `meta["reworkEscalation"]` target if it is authorized (`autoEscalate != false`)
/// and strictly higher than the author's current `(model, thinking)`.
pub(crate) fn active_rework_escalation_target(meta: &Value) -> Option<Value> {
    let target = meta.get("reworkEscalation").filter(|v| v.is_object())?;
    if target.get("autoEscalate").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    let cur_model = s(meta, "model");
    let cur_thinking = s(meta, "thinking");
    let cur_alias = s(meta, "modelName");
    let tgt_model = s(target, "model");
    let tgt_thinking = s(target, "thinking");
    let tgt_alias = s(target, "modelName");
    if !cur_alias.is_empty() && cur_alias == tgt_alias {
        return None;
    }
    if is_strictly_higher_target(cur_model, cur_thinking, tgt_model, tgt_thinking) {
        Some(target.clone())
    } else {
        None
    }
}

fn collect_git_diff_stat(workdir: &Path) -> String {
    let try_cmd = |args: &[&str]| -> Option<String> {
        let out = git(workdir, args).ok()?;
        let txt = String::from_utf8_lossy(&out).trim().to_string();
        if txt.is_empty() { None } else { Some(txt) }
    };
    let raw = try_cmd(&["diff", "--stat", "HEAD"])
        .or_else(|| try_cmd(&["diff", "--stat"]))
        .or_else(|| try_cmd(&["status", "--short"]))
        .unwrap_or_default();
    if raw.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = raw.lines().collect();
    let max_lines = 60usize;
    if lines.len() <= max_lines {
        raw
    } else {
        format!(
            "{}\n…（共 {} 行，请运行 `git diff --stat` 查看完整列表）",
            lines[..max_lines].join("\n"),
            lines.len()
        )
    }
}

fn clip_tail(text: &str, max_chars: usize) -> String {
    let total = text.chars().count();
    if total <= max_chars {
        return text.to_string();
    }
    let skip = total - max_chars;
    let tail: String = text.chars().skip(skip).collect();
    format!("…（前略 {} 字）\n{}", skip, tail.trim_start())
}

/// Build a P11 compact-as-index rework prompt for reopening a fresh `agy` session after tier
/// escalation or cold cache (`>300s`).
///
/// Injects:
/// - Compact task brief (with original path index)
/// - `round-N-result.md` (previous author summary + path index)
/// - `git diff --stat` (workspace change summary, without inlining full diffs)
/// - `verdict.md` (and/or `accept.log` tail + controller reply message)
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_compact_rework_prompt(
    run: &Path,
    workdir: &Path,
    prev_round_result: Option<&Path>,
    verdict_file: Option<&Path>,
    extra_reply: Option<&str>,
    accept_log: Option<&Path>,
    reason_label: &str,
) -> String {
    let mut sections: Vec<String> = Vec::new();
    sections.push(format!(
        "（本轮返工因 {reason_label} 已开启紧凑新会话，避免冷缓存重灌历史上下文。当前 worktree 保留着前几轮的所有改动，请先核对下方摘要与 `git diff`，仅针对问题精准修复，不要推翻已完成的正确改动。）"
    ));

    // 1. Original task brief (index + compact snippet).
    let raw_brief_path = run.join("raw-brief.md");
    let prompt_path = run.join("prompt.md");
    let (brief_path, brief_text) = if raw_brief_path.is_file() {
        let t = read(&raw_brief_path);
        if !t.trim().is_empty() {
            (raw_brief_path, t)
        } else {
            (prompt_path.clone(), read(&prompt_path))
        }
    } else {
        (prompt_path.clone(), read(&prompt_path))
    };
    if !brief_text.trim().is_empty() {
        let trimmed = brief_text.trim();
        let body = if trimmed.chars().count() > 2000 {
            format!(
                "{}\n\n（原文较长已截断，完整任务说明见 `{}`）",
                clip(trimmed, 2000),
                brief_path.display()
            )
        } else {
            trimmed.to_string()
        };
        sections.push(format!(
            "## 原始任务说明（原文：`{}`）\n\n{}",
            brief_path.display(),
            body
        ));
    }

    // 2. Delivered in-run appends (must not be lost across session reopen).
    let delivered = crate::pending_reply::delivered_in_run_items(run);
    if !delivered.is_empty() {
        let mut lines = Vec::new();
        for item in &delivered {
            lines.push(format!(
                "### 追加 #{}（{}）\n\n{}",
                item.seq,
                item.queued_at,
                item.message.trim()
            ));
        }
        if let Some(note) = crate::pending_reply::merge_git_ignored_notes(&delivered) {
            lines.push(note);
        }
        sections.push(format!(
            "## 运行期间已消费的追加指令（必须一并落实）\n\n{}",
            lines.join("\n\n")
        ));
    }

    // 3. Previous round result (`round-N-result.md` or fallback `result.md`) + path index.
    let resolved_prev_result: Option<PathBuf> = prev_round_result
        .filter(|p| p.is_file())
        .map(Path::to_path_buf)
        .or_else(|| {
            let max_r = runs::max_round_result_num(run);
            if max_r > 0 {
                let p = run.join(format!("round-{max_r}-result.md"));
                if p.is_file() {
                    return Some(p);
                }
            }
            let fallback = run.join("result.md");
            fallback.is_file().then_some(fallback)
        });
    if let Some(res_path) = resolved_prev_result {
        let res_text = read(&res_path);
        if !res_text.trim().is_empty() {
            let trimmed = res_text.trim();
            let body = if trimmed.chars().count() > 3000 {
                format!(
                    "{}\n\n（原文较长已截断，完整内容见 `{}`）",
                    clip(trimmed, 3000),
                    res_path.display()
                )
            } else {
                trimmed.to_string()
            };
            sections.push(format!(
                "## 上一轮答复（原文：`{}`）\n\n{}",
                res_path.display(),
                body
            ));
        }
    }

    let max_round = runs::max_round_result_num(run);
    if max_round > 1 {
        let mut refs = Vec::new();
        for r in 1..=max_round {
            let p = run.join(format!("round-{r}-result.md"));
            if p.is_file() {
                refs.push(format!("- `{}`", p.display()));
            }
        }
        if !refs.is_empty() {
            sections.push(format!(
                "## 历史轮次答复索引（按需查看）\n\n{}",
                refs.join("\n")
            ));
        }
    }

    // 4. Workspace `git diff --stat`.
    let diff_stat = collect_git_diff_stat(workdir);
    if diff_stat.is_empty() {
        sections.push(
            "## 当前工作区变更统计（`git diff --stat`）\n\n（当前无未提交改动，请先运行 `git status` / `git log -n 3` 确认状态）"
                .to_string(),
        );
    } else {
        sections.push(format!(
            "## 当前工作区变更统计（`git diff --stat`，按需运行 `git diff <file>` 查看细节）\n\n```text\n{}\n```",
            diff_stat
        ));
    }

    // 5. Optional accept failure log tail (for `rejected` reply reopens).
    if let Some(acc_path) = accept_log.filter(|p| p.is_file()) {
        let acc_text = read(acc_path);
        if !acc_text.trim().is_empty() {
            sections.push(format!(
                "## 上次验收日志摘要（完整日志：`{}`）\n\n```text\n{}\n```",
                acc_path.display(),
                clip_tail(acc_text.trim(), 2000)
            ));
        }
    }

    // 6. Reviewer verdict (`verdict.md`).
    if let Some(vf) = verdict_file.filter(|p| p.is_file()) {
        let verdict_text = read(vf);
        if !verdict_text.trim().is_empty() {
            sections.push(format!(
                "## 本轮审查意见（原文：`{}`）\n\n{}",
                vf.display(),
                verdict_text.trim()
            ));
        }
    }

    // 7. Controller follow-up reply message (if any).
    if let Some(reply_msg) = extra_reply.map(str::trim).filter(|m| !m.is_empty()) {
        sections.push(format!("## 本次追加要求\n\n{reply_msg}"));
    }

    format!("{}\n", sections.join("\n\n"))
}

/// Apply `ReworkPlan` to build the author's next-round meta:
/// - Same-session path: delegates to `continuation_with_file`.
/// - Fresh compact / escalated path: updates `meta` if escalated, clears `fork`, sets
///   `freshAgySession: true`, and points `agentPromptFile` at `prompt_file`.
pub(crate) fn apply_rework_plan_to_author_meta(
    meta: &mut Value,
    run: &Path,
    plan: &ReworkPlan,
    target: Option<&Value>,
    prompt_file: &Path,
) -> Res<Option<Value>> {
    if !plan.fresh_compact && !plan.escalate {
        return Ok(continuation_with_file(meta, run, prompt_file));
    }

    if plan.escalate {
        if let Some(tgt) = target {
            meta["escalatedFrom"] = json!(model_label(meta));
            meta["model"] = tgt["model"].clone();
            meta["modelName"] = tgt["modelName"].clone();
            meta["thinking"] = tgt["thinking"].clone();
            if !s(tgt, "agent").is_empty() {
                meta["agent"] = tgt["agent"].clone();
            }
            if !s(tgt, "agentBin").is_empty() {
                meta["agentBin"] = tgt["agentBin"].clone();
            }
            if !s(tgt, "agentVersion").is_empty() {
                meta["agentVersion"] = tgt["agentVersion"].clone();
            }
            sync_agy_account_fields(run, meta);
            write_meta_preserving_caller_clearing(run, meta, &["agyAccount", "agyAccountSwitch"])?;
        }
    }

    let mut next = meta.clone();
    next["fork"] = Value::Null;
    next["freshAgySession"] = json!(true);
    next["agentPromptFile"] = json!(prompt_file);
    if let Some(obj) = next.as_object_mut() {
        obj.remove("preferredAgyAccount");
        obj.remove("stickyModelMissing");
        obj.remove("isAgy404Retry");
        obj.remove("agyAccount");
    }
    Ok(Some(next))
}

/// Handle mid-run `agy` quota exhaustion inside the same supervisor process (at most once per run):
/// - Writer (`mode == "write"`): opens a fresh session on another healthy slot with an index-style
///   handoff prompt (`prompt.md` + delivered `appends.json` + rework `verdict_file` + modified files index).
/// - Read-only run (`mode == "read-only"`): reruns the original `prompt.md` once on another slot.
/// - Reviewers NEVER use this helper (handled by full-template retry in `review.rs`).
pub(crate) fn try_agy_exhaustion_handoff(
    meta: &mut Value,
    run: &Path,
    first: (String, String, i64),
    verdict_file: Option<&Path>,
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (verdict, answer, attempts) = first;
    if verdict != "failed" || lane::stopped() {
        return (verdict, answer, attempts);
    }
    let model = s(meta, "model").to_string();
    let is_agy = crate::agy::is_agy(&model) || s(meta, "agent") == crate::agy::BIN;
    if !is_agy || b(meta, "isReviewer") || b(meta, "isExtraReviewer") {
        return (verdict, answer, attempts);
    }
    sync_agy_account_fields(run, meta);
    if meta["agyHandoff"].is_object() {
        return (verdict, answer, attempts);
    }
    if !crate::agy_accounts::is_auto_mode_enabled() {
        return (verdict, answer, attempts);
    }
    let Some(err_detail) = crate::agy_accounts::attempt_quota_exhausted_error(run, attempts) else {
        return (verdict, answer, attempts);
    };
    let from_acct = s(meta, "agyAccount").to_string();
    if from_acct.is_empty() {
        return (verdict, answer, attempts);
    }
    let now_ep = epoch() as i64;
    let _ = crate::agy_accounts::mark_slot_quota_exhausted_passive(&from_acct, &model, now_ep);

    let thinking = s(meta, "thinking").to_string();
    let Some(to_acct) = crate::agy_accounts::select_handoff_target(
        &from_acct,
        &model,
        &thinking,
        Some(run),
        false,
    ) else {
        return (verdict, answer, attempts);
    };

    if let Some(pool) = crate::agy_accounts::classify_model_pool(&model) {
        let _ = crate::agy_accounts::set_pool_current_in(&state_dir(), pool, &to_acct);
    }

    let mode = s(meta, "mode").to_string();
    let is_write = mode == "write";
    let prompt_file = if is_write {
        let p = run.join("handoff-prompt.md");
        let body = build_writer_handoff_prompt(run, Path::new(s(meta, "workdir")), verdict_file);
        if write(&p, body).is_err() {
            return (verdict, answer, attempts);
        }
        p
    } else {
        run.join("prompt.md")
    };

    let reason = if is_write {
        "运行中额度耗尽，新会话接力".to_string()
    } else {
        "运行中额度耗尽，换号重跑".to_string()
    };
    let at = iso();
    let pool_key = crate::agy_accounts::classify_model_pool(&model).map(|p| p.key().to_string());
    let handoff_record = json!({
        "from": from_acct,
        "to": to_acct,
        "role": "author",
        "mode": mode,
        "reason": reason,
        "error": clip(&err_detail, 200),
        "at": at,
    });
    let mut sw_record = json!({
        "kind": "handoff",
        "from": from_acct,
        "to": to_acct,
        "reason": reason,
        "at": at,
    });
    if let Some(ref pk) = pool_key {
        sw_record["pool"] = json!(pk);
    }

    meta["agyHandoff"] = handoff_record.clone();
    meta["agyAccountSwitch"] = sw_record.clone();
    let _ = update_run_meta(run, |disk| {
        disk["agyHandoff"] = handoff_record;
        disk["agyAccountSwitch"] = sw_record;
        true
    });

    let run_id = crate::events::run_id_for(run, meta);
    let repo = crate::events::repo_for_meta(meta);
    let mut ev_payload = json!({
        "role": "author",
        "mode": mode,
        "from": from_acct,
        "to": to_acct,
        "model": model,
        "reason": reason,
    });
    if let Some(ref pk) = pool_key {
        ev_payload["pool"] = json!(pk);
    }
    let mut run_ev = ev_payload.clone();
    run_ev["e"] = json!("agy_account_handoff");
    run_ev["run"] = json!(&run_id);
    log_event(run, run_ev);
    crate::events::emit(&run_id, &repo, "agy_account_handoff", ev_payload);

    let mut next_meta = meta.clone();
    next_meta["fork"] = Value::Null;
    next_meta["agentPromptFile"] = json!(prompt_file);
    next_meta["freshAgySession"] = json!(true);
    next_meta["preferredAgyAccount"] = json!(&to_acct);
    next_meta["isAgyHandoff"] = json!(true);
    if let Some(obj) = next_meta.as_object_mut() {
        obj.remove("agyAccount");
    }

    let (v, a, att) = attempts_from(&next_meta, run, attempts + 1, holder.clone(), grace.clone());
    sync_agy_account_fields(run, meta);
    let resumed = resume_transient(&next_meta, run, (v, a, att), holder.clone(), grace.clone());
    let (v, a, att) = resume_stalled(
        &next_meta,
        run,
        (resumed.verdict, resumed.answer, resumed.attempts),
        holder,
        grace,
    );
    sync_agy_account_fields(run, meta);
    (v, a, att)
}

/// Build the fresh-reply prompt used when a sticky `agy` continuation fails at startup because
/// the original account's catalog does not include the selected model.
fn build_model_missing_fresh_prompt(run: &Path, meta: &Value) -> String {
    let reply_body = read(run.join("prompt.md"));
    let reply_trimmed = reply_body.trim();
    let ancestors = crate::runs::chain_ancestors_to_run(run);
    if ancestors.len() >= 2 {
        let parent = &ancestors[ancestors.len() - 2];
        let parent_meta = json(parent.join("meta.json"));
        let composed = crate::launch::compose_fresh_reply_prompt(parent, &parent_meta, reply_trimmed);
        return format!("{composed}\n");
    }
    let parent_id = s(meta, "parent");
    if !parent_id.is_empty() {
        if let Some(base) = run.parent() {
            let parent = base.join(parent_id);
            if parent.join("meta.json").is_file() {
                let parent_meta = json(parent.join("meta.json"));
                let composed =
                    crate::launch::compose_fresh_reply_prompt(&parent, &parent_meta, reply_trimmed);
                return format!("{composed}\n");
            }
        }
    }
    if reply_trimmed.is_empty() {
        String::new()
    } else {
        format!(
            "（这是同一任务的新会话：worktree 里保留着前几轮的改动，先看清现状再接着做。）\n\n{reply_trimmed}\n"
        )
    }
}

/// Handle startup-time `agy` unrecognized-model failure on a sticky `reply` continuation
/// (at most once per run):
/// - Triggers ONLY when `verdict == "failed"`, the attempt was a sticky `agy` continuation
///   (`fork` + `agyAccount` non-empty), not a reviewer, not already retried (`agyModelFallback`),
///   and `attempt_unrecognized_model_error` matches the strict unrecognized-model message.
/// - Records the discovered model catalog in `agy-quota.json` so subsequent replies switch
///   pre-launch without wasting a startup attempt.
/// - Switches to the current selected account (`use <id>` or `auto`), keeping the same worktree
///   and opening a fresh session with the fresh-reply prompt.
pub(crate) fn try_agy_model_missing_fresh_retry(
    meta: &mut Value,
    run: &Path,
    first: (String, String, i64),
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (verdict, answer, attempts) = first;
    if verdict != "failed" || lane::stopped() {
        return (verdict, answer, attempts);
    }
    let model = s(meta, "model").to_string();
    let is_agy = crate::agy::is_agy(&model) || s(meta, "agent") == crate::agy::BIN;
    if !is_agy || b(meta, "isReviewer") || b(meta, "isExtraReviewer") {
        return (verdict, answer, attempts);
    }
    sync_agy_account_fields(run, meta);
    if meta["agyModelFallback"].is_object() {
        return (verdict, answer, attempts);
    }
    let fork = s(meta, "fork").to_string();
    let from_acct = s(meta, "agyAccount").to_string();
    if from_acct.is_empty() {
        return (verdict, answer, attempts);
    }
    let Some(unrec) = crate::agy_accounts::attempt_unrecognized_model_error(run, attempts) else {
        return (verdict, answer, attempts);
    };
    let thinking = s(meta, "thinking").to_string();
    let eff_model = crate::agy_accounts::effective_agy_model_id(&model, &thinking);
    let _ = crate::agy_accounts::invalidate_and_refresh_slot_model_catalog(&from_acct, &eff_model);

    let Some(to_acct) = crate::agy_accounts::select_account_for_missing_model(
        &from_acct,
        &model,
        &thinking,
        Some(run),
    ) else {
        return (verdict, answer, attempts);
    };
    if to_acct == from_acct {
        return (verdict, answer, attempts);
    }

    let prompt_file = if !fork.is_empty() {
        let p = run.join("fresh-reply-prompt.md");
        let body = build_model_missing_fresh_prompt(run, meta);
        if write(&p, body).is_err() {
            return (verdict, answer, attempts);
        }
        Some(p)
    } else {
        None
    };

    let reason = if eff_model.is_empty() {
        format!("原账号 {from_acct} 不含所选模型，已换到 {to_acct} 开新会话")
    } else {
        format!("原账号 {from_acct} 不含 {eff_model}，已换到 {to_acct} 开新会话")
    };
    let at = iso();
    let pool_key = crate::agy_accounts::classify_model_pool(&model).map(|p| p.key().to_string());
    let fallback_record = json!({
        "from": from_acct,
        "to": to_acct,
        "model": eff_model,
        "reason": reason,
        "error": clip(&unrec.detail, 200),
        "at": at,
    });
    let mut sw_record = json!({
        "kind": "model_missing",
        "from": from_acct,
        "to": to_acct,
        "reason": reason,
        "at": at,
    });
    if !eff_model.is_empty() {
        sw_record["model"] = json!(&eff_model);
    }
    if let Some(ref pk) = pool_key {
        sw_record["pool"] = json!(pk);
    }

    meta["agyModelFallback"] = fallback_record.clone();
    meta["agyAccountSwitch"] = sw_record.clone();
    let _ = update_run_meta(run, |disk| {
        disk["agyModelFallback"] = fallback_record.clone();
        disk["agyAccountSwitch"] = sw_record;
        true
    });

    let run_id = crate::events::run_id_for(run, meta);
    let repo = crate::events::repo_for_meta(meta);
    let mut ev_payload = json!({
        "from": from_acct,
        "to": to_acct,
        "model": model,
        "effectiveModel": eff_model,
        "reason": reason,
    });
    if let Some(ref pk) = pool_key {
        ev_payload["pool"] = json!(pk);
    }
    let mut run_ev = ev_payload.clone();
    run_ev["e"] = json!("agy_account_model_fallback");
    run_ev["run"] = json!(&run_id);
    log_event(run, run_ev);
    crate::events::emit(&run_id, &repo, "agy_account_model_fallback", ev_payload);

    let mut next_meta = meta.clone();
    next_meta["fork"] = Value::Null;
    if let Some(ref pf) = prompt_file {
        next_meta["agentPromptFile"] = json!(pf);
    }
    next_meta["freshAgySession"] = json!(true);
    next_meta["preferredAgyAccount"] = json!(&to_acct);
    next_meta["agyModelFallback"] = fallback_record;
    if let Some(obj) = next_meta.as_object_mut() {
        obj.remove("agyAccount");
    }

    let stderr_offset = fs::metadata(run.join("stderr.log"))
        .map(|m| m.len())
        .unwrap_or(0);
    let (v, a, att) = attempts_from(&next_meta, run, attempts + 1, holder.clone(), grace.clone());
    sync_agy_account_fields(run, meta);
    if v == "failed"
        && crate::agy_accounts::attempt_unrecognized_model_error_since(run, att, stderr_offset)
            .is_some()
    {
        let _ =
            crate::agy_accounts::invalidate_and_refresh_slot_model_catalog(&to_acct, &eff_model);
        return (v, a, att);
    }
    let resumed = resume_transient(&next_meta, run, (v, a, att), holder.clone(), grace.clone());
    let (v, a, att) = resume_stalled(
        &next_meta,
        run,
        (resumed.verdict, resumed.answer, resumed.attempts),
        holder,
        grace,
    );
    sync_agy_account_fields(run, meta);
    (v, a, att)
}

/// Build the fresh-session prompt used when an `agy` attempt fails with an upstream
/// `NOT_FOUND (code 404)` server error: preserves the original task context first (including
/// parent brief for sticky continuations, delivered `in_run` appends, and any rework verdict),
/// and appends a concise continuation notice afterwards.
pub(crate) fn build_agy_404_retry_prompt(
    run: &Path,
    meta: &Value,
    verdict_file: Option<&Path>,
) -> String {
    let mut sections: Vec<String> = Vec::new();
    let base_context = if !s(meta, "fork").is_empty() {
        let composed = build_model_missing_fresh_prompt(run, meta);
        composed.trim().to_string()
    } else {
        read(run.join("prompt.md")).trim().to_string()
    };
    if !base_context.is_empty() {
        sections.push(base_context);
    }

    let delivered = crate::pending_reply::delivered_in_run_items(run);
    if !delivered.is_empty() {
        let mut lines = Vec::new();
        for item in &delivered {
            lines.push(format!(
                "### 追加 #{}（{}）\n\n{}",
                item.seq,
                item.queued_at,
                item.message.trim()
            ));
        }
        if let Some(note) = crate::pending_reply::merge_git_ignored_notes(&delivered) {
            lines.push(note);
        }
        sections.push(format!(
            "## 运行期间已消费的追加指令（必须一并落实）\n\n{}",
            lines.join("\n\n")
        ));
    }

    if let Some(vf) = verdict_file {
        let verdict_text = read(vf);
        if !verdict_text.trim().is_empty() {
            sections.push(format!(
                "## 本轮返工审查意见（原文：{}）\n\n{}",
                vf.display(),
                verdict_text.trim()
            ));
        }
    }

    let notice = if s(meta, "mode") == "read-only" {
        "---\n\n\
         【自动续跑提示】上一次因上游偶发 404（NOT_FOUND）中断，已原地开启新会话续接。\
         请继续完成上述只读任务并给出完整结论。"
    } else {
        "---\n\n\
         【自动续跑提示】上一次因上游偶发 404（NOT_FOUND）中断，已原地开启新会话续接（当前 worktree 已有未提交改动均保留）。\
         请先检查当前 worktree 的 `git status` / `git diff` 核对已有改动，在此基础上继续完成剩余工作与验收，不要推翻已完成的正确改动。"
    };
    sections.push(notice.to_string());

    format!("{}\n", sections.join("\n\n"))
}

/// Handle transient upstream `agy` server `NOT_FOUND (code 404)` entity-not-found errors
/// inside the same supervisor process (STRICTLY at most once per run lifecycle):
/// - Triggers ONLY when `verdict == "failed"`, `!lane::stopped()`, colleague is `agy`,
///   not a reviewer, not yet recovered (`!meta["agy404AutoRecovered"]`), and
///   `attempt_agy_404_error` strictly matches `NOT_FOUND (code 404)` / `AGY_ERROR` 404.
/// - Persists `agy404AutoRecovered: true` in `meta.json` BEFORE spawning the retry so a 2nd
///   404 (in the same round or a later rework round) fails immediately without looping.
/// - Opens a fresh `agy` session in the same worktree (keeping uncommitted changes and the
///   existing account-selection policy, without reusing the disappeared server session id).
pub(crate) fn try_agy_404_auto_retry(
    meta: &mut Value,
    run: &Path,
    first: (String, String, i64),
    verdict_file: Option<&Path>,
    holder: Arc<AtomicI32>,
    grace: Arc<Mutex<Option<f64>>>,
) -> (String, String, i64) {
    let (verdict, answer, attempts) = first;
    if verdict != "failed" || lane::stopped() {
        return (verdict, answer, attempts);
    }
    let model = s(meta, "model").to_string();
    let is_agy = crate::agy::is_agy(&model) || s(meta, "agent") == crate::agy::BIN;
    if !is_agy || b(meta, "isReviewer") || b(meta, "isExtraReviewer") {
        return (verdict, answer, attempts);
    }
    sync_agy_account_fields(run, meta);
    if b(meta, "agy404AutoRecovered") || meta["agy404AutoRecovery"].is_object() {
        return (verdict, answer, attempts);
    }
    let Some(err_detail) = crate::agy_accounts::attempt_agy_404_error(run, attempts) else {
        return (verdict, answer, attempts);
    };

    let prompt_file = run.join("agy-404-retry-prompt.md");
    let body = build_agy_404_retry_prompt(run, meta, verdict_file);
    if write(&prompt_file, body).is_err() {
        return (verdict, answer, attempts);
    }

    let mode = s(meta, "mode").to_string();
    let at = iso();
    let next_attempt = attempts + 1;
    let recovery_record = json!({
        "attempt": attempts,
        "nextAttempt": next_attempt,
        "model": model,
        "error": clip(&err_detail, 200),
        "at": at,
    });

    meta["agy404AutoRecovered"] = json!(true);
    meta["agy404AutoRecovery"] = recovery_record.clone();
    let _ = update_run_meta(run, |disk| {
        disk["agy404AutoRecovered"] = json!(true);
        disk["agy404AutoRecovery"] = recovery_record.clone();
        true
    });

    let run_id = crate::events::run_id_for(run, meta);
    let repo = crate::events::repo_for_meta(meta);
    let ev_payload = json!({
        "attempt": attempts,
        "nextAttempt": next_attempt,
        "model": model,
        "mode": mode,
        "error": clip(&err_detail, 200),
        "reason": "上游偶发 NOT_FOUND (404)，原地新会话自动续跑（限 1 次）",
    });
    let mut run_ev = ev_payload.clone();
    run_ev["e"] = json!("agy_404_auto_retry");
    run_ev["run"] = json!(&run_id);
    log_event(run, run_ev);
    crate::events::emit(&run_id, &repo, "agy_404_auto_retry", ev_payload);

    let mut next_meta = meta.clone();
    next_meta["fork"] = Value::Null;
    next_meta["agentPromptFile"] = json!(prompt_file);
    next_meta["freshAgySession"] = json!(true);
    next_meta["isAgy404Retry"] = json!(true);
    if verdict_file.is_some() {
        next_meta["isRework"] = json!(true);
    }
    if let Some(obj) = next_meta.as_object_mut() {
        obj.remove("agyAccount");
        obj.remove("preferredAgyAccount");
    }

    let (v, a, att) = attempts_from(&next_meta, run, next_attempt, holder.clone(), grace.clone());
    sync_agy_account_fields(run, meta);
    let resumed = resume_transient(&next_meta, run, (v, a, att), holder.clone(), grace.clone());
    let (v, a, att) = resume_stalled(
        &next_meta,
        run,
        (resumed.verdict, resumed.answer, resumed.attempts),
        holder,
        grace,
    );
    sync_agy_account_fields(run, meta);
    (v, a, att)
}

fn sync_agy_account_fields(run: &Path, meta: &mut Value) {
    let disk = json(run.join("meta.json"));
    if !disk.is_object() {
        return;
    }
    for key in [
        "agyAccount",
        "agyAccountSwitch",
        "agyHandoff",
        "agyModelFallback",
        "agy404AutoRecovered",
        "agy404AutoRecovery",
        "reviewAgyAccount",
        "reviewAgyAccountSwitch",
    ] {
        let v = &disk[key];
        if !v.is_null() && !v.as_str().is_some_and(str::is_empty) {
            meta[key] = v.clone();
        }
    }
}
fn append_prepare_notice(run: &Path, line: &str) {
    let _ = append(run.join("prepare-notices.txt"), &format!("{line}\n"));
}

fn prepare_run_in_supervisor(run: &Path, meta: &mut Value) -> Res<()> {
    // 1. Deferred fork session copy (moved out of foreground `reply`).
    if meta["pendingFork"].is_object() {
        let source = PathBuf::from(s(&meta["pendingFork"], "source"));
        let target = PathBuf::from(s(&meta["pendingFork"], "target"));
        if !source.is_file() {
            return Err(format!("missing parent session: {}", source.display()));
        }
        if let Some(dir) = target.parent() {
            fs::create_dir_all(dir)
                .map_err(|e| format!("failed to create directory {}: {e}", dir.display()))?;
        }
        fs::copy(&source, &target).map_err(|e| {
            format!(
                "failed to copy {} -> {}: {e}",
                source.display(),
                target.display()
            )
        })?;
        let beside = |path: &Path| {
            let mut name = path.as_os_str().to_owned();
            name.push(".progress.jsonl");
            PathBuf::from(name)
        };
        let beside_src = beside(&source);
        if beside_src.is_file() {
            let beside_dst = beside(&target);
            fs::copy(&beside_src, &beside_dst).map_err(|e| {
                format!(
                    "failed to copy {} -> {}: {e}",
                    beside_src.display(),
                    beside_dst.display()
                )
            })?;
        }
        if let Some(obj) = meta.as_object_mut() {
            obj.remove("pendingFork");
        }
    }

    // 2. Deferred `reply` Auto / Agent baseline sync (moved out of foreground `reply`).
    if meta["pendingSync"].is_object() {
        let mode_str = s(&meta["pendingSync"], "mode").to_string();
        let parent_dir = PathBuf::from(s(&meta["pendingSync"], "parentDir"));
        let mode = match mode_str.as_str() {
            "agent" => worktree::SyncMode::Agent,
            "strict" => worktree::SyncMode::Strict,
            _ => worktree::SyncMode::Auto,
        };
        let parent_meta = json(parent_dir.join("meta.json"));
        let report = worktree::sync_with_mode(&parent_dir, &parent_meta, mode)?;
        let prompt_path = run.join("prompt.md");
        let prompt_text = read(&prompt_path);
        let (notices, updated_prompt) = worktree::format_sync_feedback(mode, &report, &prompt_text);
        for notice in notices {
            append_prepare_notice(run, &notice);
        }
        if report.synced {
            let prompt_with_nl = if updated_prompt.ends_with('\n') {
                updated_prompt
            } else {
                format!("{updated_prompt}\n")
            };
            write(&prompt_path, &prompt_with_nl)?;

            let mut sync_doc = json!({
                "paths": report.paths,
                "conflicts": report.conflicts,
                "mode": mode_str,
                "baseHead": report.base_head,
            });
            if !report.gitlink_mainline.is_empty() {
                sync_doc["gitlinkMainline"] = json!(report.gitlink_mainline);
            }
            if !report.regenerate_paths.is_empty() {
                sync_doc["regeneratePaths"] = json!(report.regenerate_paths);
                if !report.generate_command.is_empty() {
                    sync_doc["generateCommand"] = json!(report.generate_command);
                }
            }
            write_json(run.join("sync.json"), &sync_doc)?;
            if !report.base_tree.is_empty() {
                meta["chainBase"] = json!(report.base_tree);
            }
            if !report.base_head.is_empty() {
                meta["netBase"] = json!(report.base_head);
            }
            if let Some(commit) = &report.base_commit {
                if !commit.is_empty() {
                    write(run.join("worktree-base-commit"), commit)?;
                    crate::refs::pin_slot(run, meta, "worktree-base", commit);
                }
            }
            let synced_base = json(parent_dir.join(".sync-base"));
            if !s(&synced_base, "tree").is_empty() {
                meta["appliedBase"] = synced_base;
            }
            let refreshed_parent = json(parent_dir.join("meta.json"));
            if b(&refreshed_parent, "netBaseRebased") {
                meta["netBaseRebased"] = json!(true);
                if !s(&refreshed_parent, "netBaseTree").is_empty() {
                    meta["netBaseTree"] = refreshed_parent["netBaseTree"].clone();
                }
            }
        } else if mode != worktree::SyncMode::Auto {
            let prompt_with_nl = if updated_prompt.ends_with('\n') {
                updated_prompt
            } else {
                format!("{updated_prompt}\n")
            };
            write(&prompt_path, &prompt_with_nl)?;
        }
        if let Some(obj) = meta.as_object_mut() {
            obj.remove("pendingSync");
        }
    }

    // 3. Deferred `numbers_taken`, `changes::snapshot`, `source_watch::baseline`, `refs::pin_run`.
    if b(meta, "pendingPrepare") {
        if cfg!(debug_assertions) && std::env::var("DELEGATE_TEST_FAIL_PREPARE").as_deref() == Ok("1") {
            return Err("injected prepare failure".into());
        }
        let mode = s(meta, "mode").to_string();
        if mode != "read-only" && meta["worktree"].is_object() {
            let taken = crate::worktree::numbers_taken(
                Path::new(s(&meta["worktree"], "source")),
                Path::new(s(&meta["worktree"], "path")),
            );
            if !taken.is_empty() {
                let list = taken
                    .iter()
                    .map(|(directory, prefix, owner)| format!("{directory} {prefix} ({owner})"))
                    .collect::<Vec<_>>()
                    .join("、");
                let prompt_path = run.join("prompt.md");
                let mut text = read(&prompt_path);
                text.push_str(&format!(
                    "\n\n未提交的编号文件已占用这些编号，你的工作区里看不到；在同目录新增编号文件时用更大的编号 / Numbered files not yet committed hold these numbers and are not in your worktree; number new files in those directories above them: {list}\n"
                ));
                write(&prompt_path, &text)?;
                append_prepare_notice(run, &format!("{cli}: 已占用编号 {list}", cli = crate::common::cli_name()));
            }
        }

        let mut is_new_tree = false;
        if meta["worktree"]["in"].is_null() {
            let run_id = run.file_name().unwrap_or_default().to_string_lossy();
            let claimed_slot = b(&meta["worktree"], "pooled")
                && s(&meta["worktree"], "claimedBy") == run_id;
            let wt_path = PathBuf::from(s(&meta["worktree"], "path"));
            let new_tree = meta["worktree"].is_object()
                && (claimed_slot || !wt_path.exists());
            is_new_tree = new_tree;
            let snap_top = if meta["worktree"].is_object() {
                if wt_path.exists() && !claimed_slot {
                    Some(wt_path.clone())
                } else {
                    Some(PathBuf::from(s(&meta["worktree"], "source")))
                }
            } else {
                git_top_fast(Path::new(s(meta, "workdir")))
            };
            if let Some(source) = snap_top.as_deref().filter(|_| meta["verifyFixes"].is_object()) {
                let expected = Path::new(s(&meta["verifyFixes"], "prevGitCommonDir"));
                crate::refs::check_verify_source(source, expected)?;
            }
            let exclude = strings(&meta["snapshotExclude"]);
            let mut base = snap_top
                .as_deref()
                .and_then(|p| changes::snapshot(p, run, &exclude));
            if meta["worktree"].is_object() && base.is_none() {
                return Err(format!(
                    "cannot snapshot {} for the worktree",
                    s(&meta["worktree"], "source")
                ));
            }
            if new_tree {
                if let Some(v) = &mut base {
                    v["large"] = json!({});
                    v["submodules"] = json!({});
                }
            }
            if s(meta, "chainBase").is_empty() {
                if let Some(tree_sha) = base.as_ref().map(|x| s(x, "tree")).filter(|x| !x.is_empty()) {
                    meta["chainBase"] = json!(tree_sha);
                }
            }
            meta["base"] = base.unwrap_or(Value::Null);
            if new_tree {
                meta["top"] = json!(wt_path);
            } else if let Some(st) = snap_top {
                if meta["top"].is_null() {
                    meta["top"] = json!(st);
                }
            }
        }

        if meta["worktree"].is_object() {
            let source = PathBuf::from(s(&meta["worktree"], "source"));
            meta["sourceStatusBaseline"] = crate::source_watch::baseline(&source)?;
            let refresh_net_base = s(meta, "netBase").is_empty()
                || (is_new_tree
                    && (b(meta, "scoutFirst")
                        || b(meta, "scoutReply")
                        || !s(meta, "mapSource").is_empty()));
            if refresh_net_base {
                if let Ok(head) = git_text(&source, &["rev-parse", "-q", "--verify", "HEAD^{commit}"]) {
                    if !head.is_empty() {
                        meta["netBase"] = json!(head);
                    }
                }
            }
        }

        // Compare scout-recorded file blobs against the writer's freshly snapped baseline tree.
        // Never drop the map on drift; append one factual line to the end of the scout note in prompt.md.
        // Reused scout map (`--map <run|file>`): compare `mapBaseCommit..` writer baseline
        // on paths mentioned in the map, and append a drift warning below the map only if drifted.
        if !s(meta, "mapSource").is_empty() {
            let map_text = read(run.join("scout-map.md"));
            let map_base = s(meta, "mapBaseCommit").to_string();
            let writer_tree = s(&meta["base"], "tree").to_string();
            let source_root = {
                let src = s(&meta["worktree"], "source");
                if !src.is_empty() {
                    PathBuf::from(src)
                } else {
                    let wd = PathBuf::from(s(meta, "workdir"));
                    git_top_fast(&wd).unwrap_or(wd)
                }
            };
            let writer_head = {
                let bh = s(&meta["base"], "head");
                if !bh.is_empty() {
                    bh.to_string()
                } else {
                    let nb = s(meta, "netBase");
                    if !nb.is_empty() {
                        nb.to_string()
                    } else {
                        git_text(&source_root, &["rev-parse", "-q", "--verify", "HEAD^{commit}"])
                            .unwrap_or_default()
                    }
                }
            };
            let mut root_bufs: Vec<PathBuf> = Vec::new();
            let wd_buf = PathBuf::from(s(meta, "workdir"));
            let mut candidate_roots: Vec<PathBuf> = vec![source_root.clone(), wd_buf];
            for sr in strings(&meta["scout"]["sourceRoots"]) {
                if !sr.is_empty() {
                    candidate_roots.push(PathBuf::from(sr));
                }
            }
            for p in &candidate_roots {
                if !p.as_os_str().is_empty() {
                    if !root_bufs.contains(p) {
                        root_bufs.push(p.clone());
                    }
                    if let Ok(canon) = fs::canonicalize(p) {
                        if !root_bufs.contains(&canon) {
                            root_bufs.push(canon);
                        }
                    }
                }
            }
            let strip_roots: Vec<&Path> = root_bufs.iter().map(PathBuf::as_path).collect();
            let drift = crate::scout_first::detect_map_drift(
                &source_root,
                &map_text,
                &strip_roots,
                &map_base,
                &writer_tree,
                &writer_head,
            );
            meta["mapDriftedFiles"] = json!(&drift.drifted_files);
            if meta["scout"].is_object() {
                meta["scout"]["pathsTotal"] = json!(drift.mentioned_paths.len());
                meta["scout"]["driftedPaths"] = json!(&drift.drifted_files);
                if !drift.commits.is_empty() {
                    meta["scout"]["driftedCommits"] = json!(&drift.commits);
                }
                if !drift.diff_stat.is_empty() {
                    meta["scout"]["driftedDiffStat"] = json!(&drift.diff_stat);
                }
            }
            if let Some(drift_note) = crate::scout_first::format_map_drift_note(
                &drift.drifted_files,
                &drift.commits,
                &drift.diff_stat,
            ) {
                let prompt_path = run.join("prompt.md");
                let prompt_text = read(&prompt_path);
                let map_end = meta["scoutMapEnd"].as_u64().map(|v| v as usize);
                let (updated, delta) =
                    crate::scout_first::insert_note_at(&prompt_text, map_end, &drift_note);
                if delta > 0 {
                    write(&prompt_path, &updated)?;
                    if let Some(end) = map_end {
                        meta["scoutMapEnd"] = json!(end + delta);
                    }
                    if let Some(ulen) = meta["userPromptLen"].as_u64() {
                        meta["userPromptLen"] = json!(ulen + delta as u64);
                    }
                }
            }
        } else if meta["scout"].is_object() && s(&meta["scout"], "status") == "accepted" {
            let scout_blobs: std::collections::BTreeMap<String, String> = meta["scout"]["blobs"]
                .as_object()
                .map(|obj| {
                    obj.iter()
                        .filter_map(|(k, v)| v.as_str().map(|s| (k.clone(), s.to_string())))
                        .collect()
                })
                .unwrap_or_default();
            if !scout_blobs.is_empty() {
                let writer_tree = s(&meta["base"], "tree").to_string();
                let source_root = {
                    let src = s(&meta["worktree"], "source");
                    if !src.is_empty() {
                        PathBuf::from(src)
                    } else {
                        PathBuf::from(s(meta, "workdir"))
                    }
                };
                let changed = if !writer_tree.is_empty() && source_root.is_dir() {
                    crate::scout_first::TreeSource::GitTree {
                        repo: &source_root,
                        tree: &writer_tree,
                    }
                    .diff_blobs(&scout_blobs)
                } else {
                    crate::scout_first::TreeSource::Dir(&source_root).diff_blobs(&scout_blobs)
                };
                if !changed.is_empty() {
                    meta["scout"]["changedPaths"] = json!(&changed);
                    if let Some(note_line) =
                        crate::scout_first::format_changed_paths_note(&changed)
                    {
                        let prompt_path = run.join("prompt.md");
                        let prompt_text = read(&prompt_path);
                        let map_end = meta["scoutMapEnd"].as_u64().map(|v| v as usize);
                        let (updated, delta) =
                            crate::scout_first::insert_note_at(&prompt_text, map_end, &note_line);
                        if delta > 0 {
                            write(&prompt_path, &updated)?;
                            if let Some(end) = map_end {
                                meta["scoutMapEnd"] = json!(end + delta);
                            }
                            if let Some(ulen) = meta["userPromptLen"].as_u64() {
                                meta["userPromptLen"] = json!(ulen + delta as u64);
                            }
                        }
                    }
                }
            }
        }

        meta["phase"] = json!("running");
        if let Some(obj) = meta.as_object_mut() {
            obj.remove("pendingPrepare");
            obj.remove("newTree");
        }
        write_meta_preserving_caller(run, meta)?;
        if run.join("worktree-base-commit").is_file() {
            let commit = read(run.join("worktree-base-commit"));
            let commit = commit.trim();
            if !commit.is_empty() {
                crate::refs::pin_slot(run, meta, "worktree-base", commit);
            }
        }
        crate::refs::pin_run(run, meta);
        crate::index::upsert_run(run);
        crate::board::refresh_for_run(run);
        runs::prune();
    }
    Ok(())
}

fn stop_scout_run(scout_dir: &Path) {
    if !scout_dir.is_dir() {
        return;
    }
    if runs::active(&runs::state(scout_dir)) || runs::supervisor_alive(scout_dir) {
        let pid = read(scout_dir.join("pid")).trim().parse::<i32>().unwrap_or(0);
        if pid > 0 {
            unsafe {
                libc::kill(pid, libc::SIGTERM);
            }
        }
    }
}

pub(crate) fn mark_scout_consumed(scout_dir: &Path) {
    mark_scout_consumed_by(scout_dir, None, false);
}

pub(crate) fn mark_scout_consumed_by(
    scout_dir: &Path,
    writer_id: Option<&str>,
    adopted: bool,
) {
    if !scout_dir.is_dir() {
        return;
    }
    let meta_path = scout_dir.join("meta.json");
    if meta_path.is_file() && !crate::archive::is_record(scout_dir) {
        let now = iso();
        let meta_ok = json(&meta_path).is_object();
        if meta_ok {
            let _ = update_run_meta(scout_dir, |smeta| {
                let mut changed = false;
                if s(smeta, "repliedAt").trim().is_empty() {
                    smeta["repliedAt"] = json!(&now);
                    changed = true;
                }
                if s(smeta, "resultReadAt").trim().is_empty() {
                    smeta["resultReadAt"] = json!(&now);
                    changed = true;
                }
                if adopted {
                    let wid = writer_id.unwrap_or("").trim();
                    if !wid.is_empty() && s(smeta, "scoutAdoptedBy").trim() != wid {
                        smeta["scoutAdoptedBy"] = json!(wid);
                        changed = true;
                    } else if wid.is_empty() && s(smeta, "scoutAdoptedBy").trim().is_empty() {
                        smeta["scoutAdoptedBy"] = json!("writer");
                        changed = true;
                    }
                    if s(smeta, "scoutAdoptedAt").trim().is_empty() {
                        smeta["scoutAdoptedAt"] = json!(&now);
                        changed = true;
                    }
                }
                changed
            });
            if adopted {
                let sum_path = scout_dir.join("summary.json");
                if sum_path.is_file() {
                    let mut ssum = json(&sum_path);
                    if let Some(obj) = ssum.as_object_mut() {
                        let mut sum_changed = obj.remove("question").is_some();
                        if !b(&Value::Object(obj.clone()), "scoutAdopted") {
                            obj.insert("scoutAdopted".into(), json!(true));
                            sum_changed = true;
                        }
                        if let Some(wid) = writer_id.filter(|w| !w.trim().is_empty()) {
                            obj.insert("scoutAdoptedBy".into(), json!(wid));
                            sum_changed = true;
                        }
                        if sum_changed {
                            let _ = write_json(&sum_path, &ssum);
                        }
                    }
                }
            }
            touch(scout_dir.join(".delivered"));
            crate::index::upsert_run(scout_dir);
        }
    } else {
        touch(scout_dir.join(".delivered"));
        crate::mark_result_read(scout_dir);
    }
    let smeta = json(&meta_path);
    crate::events::mark_run_read(&crate::events::run_id_for(scout_dir, &smeta));
    if adopted {
        crate::work::on_scout_adopted(scout_dir, writer_id);
    }
    crate::board::refresh_for_run(scout_dir);
}

fn emit_scout_map_dropped(
    run: &Path,
    meta: &Value,
    scout_id: &str,
    code: &str,
    reason: &str,
    details: &[String],
) {
    let mut ev_log = json!({
        "e": "scout_map_dropped",
        "scoutRun": scout_id,
        "code": code,
        "reason": reason,
    });
    let mut ev_global = json!({
        "scoutRun": scout_id,
        "code": code,
        "reason": reason,
    });
    if !details.is_empty() {
        ev_log["details"] = json!(details);
        ev_global["details"] = json!(details);
    }
    log_event(run, ev_log);
    crate::events::emit(
        &crate::events::run_id_for(run, meta),
        &crate::events::repo_for_meta(meta),
        "scout_map_dropped",
        ev_global,
    );
}

fn apply_scout_summary(meta: &Value, sum: &mut Value) {
    let map_source = s(meta, "mapSource");
    if !map_source.is_empty() {
        sum["mapSource"] = json!(map_source);
    }
    let map_base = s(meta, "mapBaseCommit");
    if !map_base.is_empty() {
        sum["mapBaseCommit"] = json!(map_base);
    }
    if meta["mapDriftedFiles"].is_array() {
        sum["mapDriftedFiles"] = meta["mapDriftedFiles"].clone();
    }
    let scout = &meta["scout"];
    if !scout.is_object() {
        let sr = s(meta, "scoutRun");
        if !sr.is_empty() {
            sum["scoutRun"] = json!(sr);
        }
        return;
    }
    let sr = {
        let r = s(scout, "run");
        if !r.is_empty() {
            r
        } else {
            s(meta, "scoutRun")
        }
    };
    if !sr.is_empty() {
        sum["scoutRun"] = json!(sr);
    }
    if scout["tokens"].as_object().is_some_and(|o| !o.is_empty()) {
        sum["scoutTokens"] = scout["tokens"].clone();
    }
    let st = s(scout, "status");
    if !st.is_empty() {
        sum["scoutMapStatus"] = json!(st);
    }
    let reason = s(scout, "dropReason");
    if !reason.is_empty() {
        sum["scoutMapDropReason"] = json!(reason);
    }
    if scout["dropDetails"]
        .as_array()
        .is_some_and(|a| !a.is_empty())
    {
        sum["scoutMapDropDetails"] = scout["dropDetails"].clone();
    }
    if let Some(bad) = scout["badAnchors"].as_u64() {
        sum["scoutBadAnchors"] = json!(bad);
    }
    if let Some(total) = scout["anchorsTotal"].as_u64() {
        sum["scoutAnchorsTotal"] = json!(total);
    }
    sum["scout"] = scout.clone();
}

/// Settle the result of a waited-upon shared `--map <active-scout|review>` run once it exits.
/// Never modifies or consumes the shared scout run.
/// Returns `Ok(Some(note))` when the shared map is valid and adopted;
/// returns `Ok(None)` when the write run has been fail-closed (`state = "failed"`) per P7.
fn settle_shared_map_wait(
    run: &Path,
    meta: &mut Value,
    scout_dir: &Path,
    scout_id: &str,
    source_repo: &Path,
    phase_start: f64,
) -> Res<Option<String>> {
    let map_source = {
        let ms = s(meta, "mapSource");
        if !ms.is_empty() {
            ms.to_string()
        } else {
            scout_id.to_string()
        }
    };
    let scout_read_dir = if scout_dir.is_dir() {
        scout_dir.to_path_buf()
    } else {
        let archived = cache_dir().join("archive").join(scout_id).join("record");
        if archived.is_dir() {
            archived
        } else {
            scout_dir.to_path_buf()
        }
    };
    let scout_state = runs::state(&scout_read_dir);
    let scout_meta = json(scout_read_dir.join("meta.json"));
    let scout_sum = json(scout_read_dir.join("summary.json"));
    let scout_result = read(scout_read_dir.join("result.md"));
    let scout_policy_refused = b(&scout_sum, "policyRefused")
        || b(&scout_sum, "policyRefusal")
        || crate::agy::is_policy_refusal(&scout_result);

    if !["answered", "delivered"].contains(&scout_state.as_str())
        || scout_result.trim().is_empty()
        || scout_policy_refused
    {
        let err_msg = if scout_policy_refused {
            format!("共享地图来源 {map_source} 被内容策略拦截，无法复用")
        } else if !["answered", "delivered"].contains(&scout_state.as_str()) {
            format!("共享地图来源 {map_source} 未正常完成（状态：{scout_state}），无法复用")
        } else {
            format!("共享地图来源 {map_source} 未产出有效结果（result.md 为空），无法复用")
        };
        let _ = crate::pending_reply::close_scouting_channel(run);
        let _ = fs::remove_file(run.join(".scouting"));
        meta["phase"] = json!("finished");
        meta["scout"] = json!({
            "run": scout_id,
            "status": "failed",
            "reused": true,
            "mapSource": map_source,
            "mapSourceKind": "run",
            "error": err_msg,
        });
        write_meta_preserving_caller(run, meta)?;
        let mut sum = json!({
            "state": "failed",
            "error": err_msg,
            "elapsedSeconds": (epoch() - phase_start).max(0.0) as i64,
            "turns": 0,
            "files": [],
        });
        apply_scout_summary(meta, &mut sum);
        finish_run(run, sum, 1)?;
        return Ok(None);
    }

    write(run.join("scout-map.md"), &scout_result)?;
    let map_base = crate::scout_first::resolve_map_base_commit(
        &scout_read_dir,
        None,
        &scout_meta,
        source_repo.is_dir().then_some(source_repo),
    );
    if !map_base.is_empty() {
        meta["mapBaseCommit"] = json!(&map_base);
    }
    let mut source_roots = strings(&meta["scout"]["sourceRoots"]);
    for root in crate::scout_first::collect_map_source_roots(&scout_meta) {
        if !root.is_empty() && !source_roots.contains(&root) {
            source_roots.push(root);
        }
    }
    let map_abs = run
        .join("scout-map.md")
        .canonicalize()
        .unwrap_or_else(|_| run.join("scout-map.md"));
    let mut scout_doc = json!({
        "run": scout_id,
        "status": "accepted",
        "reused": true,
        "mapSource": map_source,
        "mapSourceKind": "run",
        "mapPath": map_abs,
    });
    if !map_base.is_empty() {
        scout_doc["mapBaseCommit"] = json!(&map_base);
    }
    if !source_roots.is_empty() {
        scout_doc["sourceRoots"] = json!(source_roots);
    }
    meta["scout"] = scout_doc;
    Ok(Some(scout_result.trim().to_string()))
}

/// Execute the scouting phase for a two-step write run (or shared `--map <active-run>` wait):
/// wait for the read-only scout run, loosely scan paths & record git blob SHAs against the
/// scout's own snapshot tree (before marking scout consumed), save `scout-map.md`, enter
/// `question` state when scout asks the controller to decide, or transition to writer admission.
/// For shared `--map` waits (`meta["mapSource"]` non-empty), never stop or consume the shared
/// scout run, and fail-closed per P7 if the shared scout fails, stops, or yields no valid result.
/// Returns `Ok(Some(()))` if the write run has already finished (stopped, failed, or question);
/// returns `Ok(None)` to proceed with writer execution.
fn run_scout_phase(run: &Path, meta: &mut Value) -> Res<Option<()>> {
    let phase_start = epoch();
    let scout_dir = PathBuf::from(s(meta, "scoutRunDir"));
    let scout_id = s(meta, "scoutRun").to_string();
    let is_shared_map = !s(meta, "mapSource").is_empty();

    while runs::active(&runs::state(&scout_dir)) {
        if lane::stopped() {
            if !is_shared_map {
                stop_scout_run(&scout_dir);
            }
            let _ = crate::pending_reply::close_scouting_channel(run);
            let _ = fs::remove_file(run.join(".scouting"));
            let mut sum = json!({"state":"stopped","scoutRun":scout_id});
            apply_scout_summary(meta, &mut sum);
            finish_run(run, sum, 1)?;
            return Ok(Some(()));
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    if lane::stopped() {
        let _ = crate::pending_reply::close_scouting_channel(run);
        let _ = fs::remove_file(run.join(".scouting"));
        let mut sum = json!({"state":"stopped","scoutRun":scout_id});
        apply_scout_summary(meta, &mut sum);
        finish_run(run, sum, 1)?;
        return Ok(Some(()));
    }

    let source_repo = {
        let src = s(&meta["worktree"], "source");
        if !src.is_empty() {
            PathBuf::from(src)
        } else {
            PathBuf::from(s(meta, "workdir"))
        }
    };

    let prompt_md = read(run.join("prompt.md"));
    let split = meta["scoutPromptSplit"]
        .as_u64()
        .map(|v| v as usize)
        .filter(|&n| n <= prompt_md.len() && prompt_md.is_char_boundary(n));
    let orig_brief_owned = if let Some(idx) = split {
        prompt_md[..idx].to_string()
    } else {
        read(run.join("raw-brief.md"))
    };
    let mut accepted_note: Option<String> = None;

    if is_shared_map {
        match settle_shared_map_wait(run, meta, &scout_dir, &scout_id, &source_repo, phase_start)? {
            Some(note) => accepted_note = Some(note),
            None => return Ok(Some(())),
        }
    } else {
        // Read scout artifacts and inspect its own snapshot tree BEFORE calling `mark_scout_consumed`,
        // so concurrent GC cannot reclaim the scout worktree while we read files/blobs from it.
        let scout_state = runs::state(&scout_dir);
        let scout_meta = json(scout_dir.join("meta.json"));
        let scout_sum = json(scout_dir.join("summary.json"));
        let scout_result = read(scout_dir.join("result.md"));
        let scout_tokens = if scout_sum["tokens"]
            .as_object()
            .is_some_and(|o| !o.is_empty())
        {
            scout_sum["tokens"].clone()
        } else {
            Value::Null
        };
        if !scout_result.trim().is_empty() {
            let _ = write(run.join("scout-map.md"), &scout_result);
        }

        let scout_wt = PathBuf::from(s(&scout_meta["worktree"], "path"));
        let scout_tree = s(&scout_meta["base"], "tree").to_string();
        let tree_source = if !scout_wt.as_os_str().is_empty() && scout_wt.is_dir() {
            crate::scout_first::TreeSource::Dir(&scout_wt)
        } else if !scout_tree.is_empty() && source_repo.is_dir() {
            crate::scout_first::TreeSource::GitTree {
                repo: &source_repo,
                tree: &scout_tree,
            }
        } else {
            crate::scout_first::TreeSource::Dir(&source_repo)
        };

        let mut root_bufs: Vec<PathBuf> = Vec::new();
        for p in [&scout_wt, &source_repo] {
            if !p.as_os_str().is_empty() {
                if !root_bufs.contains(p) {
                    root_bufs.push(p.clone());
                }
                if let Ok(canon) = fs::canonicalize(p) {
                    if !root_bufs.contains(&canon) {
                        root_bufs.push(canon);
                    }
                }
            }
        }
        let strip_roots: Vec<&Path> = root_bufs.iter().map(PathBuf::as_path).collect();

        let scout_policy_refused =
            b(&scout_sum, "policyRefused") || b(&scout_sum, "policyRefusal");
        if !["answered", "delivered"].contains(&scout_state.as_str())
            || scout_result.trim().is_empty()
            || scout_policy_refused
        {
            mark_scout_consumed(&scout_dir);
            let (code, reason) = if scout_policy_refused {
                ("policy_refusal", "探路被内容策略拦截".to_string())
            } else if !["answered", "delivered"].contains(&scout_state.as_str()) {
                ("scout_failed", format!("探路失败（{scout_state}）"))
            } else {
                ("empty_map", "探路输出为空".to_string())
            };
            emit_scout_map_dropped(run, meta, &scout_id, code, &reason, &[]);
            meta["scout"] = json!({
                "run": scout_id,
                "status": "dropped",
                "dropCode": code,
                "dropReason": reason,
                "dropDetails": [],
                "tokens": scout_tokens,
            });
        } else {
            let brief_has_existing = crate::scout_first::brief_has_existing_paths(
                &orig_brief_owned,
                &tree_source,
                &strip_roots,
            );
            let outcome = crate::scout_first::evaluate_map(
                &scout_result,
                &tree_source,
                &strip_roots,
                brief_has_existing,
            );
            let writer_run_id = crate::events::run_id_for(run, meta);
            match outcome {
                crate::scout_first::MapOutcome::Dropped {
                    code,
                    reason,
                    details,
                    blobs,
                } => {
                    mark_scout_consumed(&scout_dir);
                    emit_scout_map_dropped(run, meta, &scout_id, code, &reason, &details);
                    meta["scout"] = json!({
                        "run": scout_id,
                        "status": "dropped",
                        "dropCode": code,
                        "dropReason": reason,
                        "dropDetails": details,
                        "blobs": blobs,
                        "tokens": scout_tokens,
                    });
                }
                crate::scout_first::MapOutcome::Accepted {
                    note,
                    is_question,
                    check,
                } => {
                    let will_ask = is_question || b(&scout_sum, "question");
                    mark_scout_consumed_by(
                        &scout_dir,
                        (!writer_run_id.is_empty()).then_some(writer_run_id.as_str()),
                        !will_ask,
                    );
                    let map_abs = run
                        .join("scout-map.md")
                        .canonicalize()
                        .unwrap_or_else(|_| run.join("scout-map.md"));
                    let paths_total = check.existing_paths.len() + check.missing_paths.len();
                    let mut scout_doc = json!({
                        "run": scout_id,
                        "status": "accepted",
                        "pathsTotal": paths_total,
                        "existingPaths": check.existing_paths.len(),
                        "blobs": check.blobs,
                        "tokens": scout_tokens,
                        "mapPath": map_abs,
                    });
                    if !check.missing_paths.is_empty() {
                        scout_doc["missingPaths"] = json!(check.missing_paths);
                    }
                    meta["scout"] = scout_doc;
                    if will_ask {
                        let run_id = crate::events::run_id_for(run, meta);
                        meta["scoutQuestion"] = json!(true);
                        meta["scoutNote"] = json!(&note);
                        meta["scoutMapPath"] = json!(&map_abs);
                        meta["phase"] = json!("finished");
                        write_meta_preserving_caller(run, meta)?;
                        let role_word = if s(meta, "mode") == "read-only" {
                            "审阅"
                        } else {
                            "写手"
                        };
                        let q_text = format!(
                            "{}\n\n回复后起{role_word}：{cli} reply {run_id} \"<修正或决定>\"\n",
                            note.trim(),
                            cli = crate::common::cli_name()
                        );
                        write(run.join("result.md"), &q_text)?;
                        let _ = crate::pending_reply::close_scouting_channel(run);
                        let mut sum = json!({
                            "state": "answered",
                            "question": true,
                            "scoutQuestion": true,
                            "elapsedSeconds": (epoch() - phase_start).max(0.0) as i64,
                            "turns": 0,
                            "files": [],
                            "preEditSteps": 0,
                        });
                        apply_scout_summary(meta, &mut sum);
                        crate::lane::save_priority(run)?;
                        crate::card::generate_and_save(run, meta, &mut sum);
                        finish_run(run, sum, 0)?;
                        return Ok(Some(()));
                    }
                    accepted_note = Some(note);
                }
            }
        }
    }

    let scouting_appends = crate::pending_reply::take_scouting_appends(run, true)?;
    let append_block = if scouting_appends.is_empty() {
        None
    } else {
        Some(crate::pending_reply::format_scouting_appends(
            &scouting_appends,
        ))
    };
    if let Some(note) = accepted_note {
        let map_path = run.join("scout-map.md");
        let (mut composed, map_end) = if let Some(idx) = split {
            crate::scout_first::build_writer_brief_with_end(
                &prompt_md[..idx],
                &note,
                None,
                Some(&map_path),
            )
        } else {
            crate::scout_first::build_writer_brief_with_end(
                &orig_brief_owned,
                &note,
                None,
                Some(&map_path),
            )
        };
        if let Some(ref block) = append_block {
            composed.push_str("\n\n");
            composed.push_str(block);
        }
        let suffix_body = split
            .map(|idx| prompt_md[idx..].trim_start_matches('\n'))
            .unwrap_or("");
        let rewritten = if suffix_body.is_empty() {
            format!("{}\n", composed.trim_end_matches('\n'))
        } else {
            format!("{}\n\n{suffix_body}", composed.trim_end_matches('\n'))
        };
        write(run.join("prompt.md"), rewritten)?;
        meta["scoutMapEnd"] = json!(map_end);
        meta["userPromptLen"] = json!(composed.trim_end_matches('\n').len());
    } else if let Some(ref block) = append_block {
        let base_brief = orig_brief_owned.trim_end_matches('\n');
        let composed = if base_brief.is_empty() {
            block.clone()
        } else {
            format!("{base_brief}\n\n{block}")
        };
        let suffix_body = split
            .map(|idx| prompt_md[idx..].trim_start_matches('\n'))
            .unwrap_or("");
        let rewritten = if suffix_body.is_empty() {
            format!("{}\n", composed.trim_end_matches('\n'))
        } else {
            format!("{}\n\n{suffix_body}", composed.trim_end_matches('\n'))
        };
        write(run.join("prompt.md"), rewritten)?;
        meta["userPromptLen"] = json!(composed.trim_end_matches('\n').len());
    }
    if !scouting_appends.is_empty() {
        let extra_imgs = crate::pending_reply::merged_images(&scouting_appends);
        if !extra_imgs.is_empty() {
            let mut imgs = meta["images"].as_array().cloned().unwrap_or_default();
            for img in extra_imgs {
                if !imgs.contains(&img) {
                    imgs.push(img);
                }
            }
            meta["images"] = json!(imgs);
        }
    }

    meta["phase"] = json!("preparing");
    write_meta_preserving_caller(run, meta)?;
    crate::queue::enter(run, meta)?;
    crate::board::refresh_for_run(run);
    if !admit_waiting(run, meta)? {
        let mut sum = json!({"state":"stopped"});
        apply_scout_summary(meta, &mut sum);
        finish_run(run, sum, 1)?;
        return Ok(Some(()));
    }
    Ok(None)
}

const VERIFY_FIXES_NO_DELTA_MSG: &str =
    "未发现代码增量；纯截图或证据更新请走普通只读审查（去掉 --verify-fixes）。";

/// Assemble the independent `--verify-fixes` two-tree incremental review prompt after the final
/// baseline (`meta.base.tree`, including live `--in` re-snapshot or archive reconstruction) is fixed,
/// and before `worktree::prepare` / `attempts_raw`.
/// Returns `Ok(Some(()))` if `prevTree == currentTree` short-circuited the run with zero model calls.
pub(crate) fn prepare_verify_fixes_in_supervisor(run: &Path, meta: &mut Value) -> Res<Option<()>> {
    if !meta["verifyFixes"].is_object() {
        return Ok(None);
    }
    let prev_run = s(&meta["verifyFixes"], "prevRun").to_string();
    let root_review_run = {
        let r = s(&meta["verifyFixes"], "rootReviewRun");
        if r.is_empty() {
            prev_run.clone()
        } else {
            r.to_string()
        }
    };
    let round = meta["verifyFixes"]["round"].as_u64().unwrap_or(2);
    let prev_tree = s(&meta["verifyFixes"], "prevTree").trim().to_string();
    let current_tree = s(&meta["base"], "tree").trim().to_string();
    if prev_tree.is_empty() || current_tree.is_empty() {
        return Err(format!(
            "--verify-fixes 缺少精确基线树（prevTree={prev_tree:?}, currentTree={current_tree:?}）；请重新发起完整只读审查"
        ));
    }
    let repo_dir = PathBuf::from(s(&meta["worktree"], "source"));
    let expected = Path::new(s(&meta["verifyFixes"], "prevGitCommonDir"));
    crate::refs::check_verify_source(&repo_dir, expected)?;

    // Re-verify the verify-from pin and both Git tree objects (fail-closed against clean/gc races).
    crate::refs::pin_slot_verified(run, meta, "verify-from", &prev_tree).map_err(|e| {
        format!("--verify-fixes 钉住上轮基线树校验失败（fail-closed）：{e}")
    })?;
    if crate::launch::git_object_type(&repo_dir, &prev_tree).as_deref() != Some("tree") {
        return Err(format!(
            "--verify-fixes 上轮基线树 {prev_tree} 不可用或非 Git tree（可能已被清理回收），请重新发起完整只读审查"
        ));
    }
    if crate::launch::git_object_type(&repo_dir, &current_tree).as_deref() != Some("tree") {
        return Err(format!(
            "--verify-fixes 当前快照基线树 {current_tree} 不可用或非 Git tree，拒绝继续"
        ));
    }

    crate::refs::pin_slot_verified(run, meta, "base", &current_tree)
        .map_err(|e| format!("--verify-fixes 钉住当前基线树失败（fail-closed）：{e}"))?;

    meta["verifyFixes"]["currentTree"] = json!(&current_tree);
    write_meta_preserving_caller(run, meta)?;

    // Same-tree short-circuit: terminate before any model call.
    if prev_tree == current_tree {
        let short = &current_tree[..current_tree.len().min(12)];
        let msg = format!("{VERIFY_FIXES_NO_DELTA_MSG}（tree={short}）");
        let _ = append(run.join("stderr.log"), &format!("{msg}\n"));
        finish_run(
            run,
            json!({
                "state": "failed",
                "error": msg,
                "verifyFixesNoDelta": true,
            }),
            1,
        )?;
        return Ok(Some(()));
    }

    let diff = crate::review::generate_verify_fixes_diff(&repo_dir, &prev_tree, &current_tree)?;
    let patch_path = run.join("verify-fixes.patch");
    write(&patch_path, &diff.raw_diff)?;
    let patch_abs = fs::canonicalize(&patch_path).unwrap_or(patch_path);

    let manifest_abs = if !diff.name_status.trim().is_empty() {
        let mf = run.join("verify-fixes-files.txt");
        write(&mf, &diff.name_status)?;
        Some(fs::canonicalize(&mf).unwrap_or(mf))
    } else {
        None
    };

    let prev_result_path = run.join("verify-prev-result.md");
    let prev_result_text = read(&prev_result_path);
    if prev_result_text.trim().is_empty() {
        return Err(format!(
            "--verify-fixes 留存的上轮审查结论缺失或为空（{}），请重新发起完整只读审查",
            prev_result_path.display()
        ));
    }
    let prev_result_abs = fs::canonicalize(&prev_result_path).unwrap_or(prev_result_path);
    let root_result_path = run.join("verify-root-result.md");
    let root_result_abs = root_result_path
        .is_file()
        .then(|| fs::canonicalize(&root_result_path).unwrap_or(root_result_path));

    let prompt_path = run.join("prompt.md");
    let prompt_md = read(&prompt_path);
    let split = meta["userPromptLen"]
        .as_u64()
        .map(|n| n as usize)
        .filter(|&idx| idx <= prompt_md.len() && prompt_md.is_char_boundary(idx));
    let raw_brief = {
        let rb = read(run.join("raw-brief.md"));
        if !rb.trim().is_empty() {
            rb
        } else if let Some(idx) = split {
            prompt_md[..idx].to_string()
        } else {
            prompt_md.clone()
        }
    };

    let risks = crate::card::evaluate_diff_rule_risks(meta, &diff.raw_diff);
    let composed = crate::review::build_verify_fixes_prompt(
        &raw_brief,
        &prev_run,
        &root_review_run,
        round,
        &prev_tree,
        &current_tree,
        &prev_result_text,
        &prev_result_abs,
        root_result_abs.as_deref(),
        &diff,
        &patch_abs,
        manifest_abs.as_deref(),
        &repo_dir,
        &risks,
    );
    let suffix_body = split
        .map(|idx| prompt_md[idx..].trim_start_matches('\n'))
        .unwrap_or("");
    let rewritten = if suffix_body.is_empty() {
        format!("{}\n", composed.trim_end_matches('\n'))
    } else {
        format!("{}\n\n{suffix_body}", composed.trim_end_matches('\n'))
    };
    write(&prompt_path, &rewritten)?;
    meta["userPromptLen"] = json!(composed.trim_end_matches('\n').len());
    write_meta_preserving_caller(run, meta)?;
    crate::refs::pin_run(run, meta);
    Ok(None)
}

fn resolve_meta_model_cost(meta: &Value) -> Option<String> {
    let model_name = s(meta, "modelName");
    let model_id = s(meta, "model");
    if model_name.is_empty() && model_id.is_empty() {
        return None;
    }
    if let Some(costs) = meta["modelCosts"].as_object() {
        if !model_name.is_empty() {
            if let Some(cost) = costs.get(model_name).and_then(Value::as_str) {
                return Some(cost.to_string());
            }
        }
        if !model_id.is_empty() {
            if let Some(cost) = costs.get(model_id).and_then(Value::as_str) {
                return Some(cost.to_string());
            }
        }
        return None;
    }
    let lookup = |cfg: &Value| -> Option<String> {
        if !model_name.is_empty() {
            if let Some(cost) = crate::models::model_cost(model_name, cfg) {
                return Some(cost.to_string());
            }
        }
        if !model_id.is_empty() {
            if let Some(cost) = crate::models::model_cost(model_id, cfg) {
                return Some(cost.to_string());
            }
        }
        None
    };
    if meta["tierConfig"].is_object() {
        return lookup(&meta["tierConfig"]);
    }
    let top = if !s(&meta["worktree"], "source").is_empty() {
        Some(PathBuf::from(s(&meta["worktree"], "source")))
    } else if !s(meta, "top").is_empty() {
        Some(PathBuf::from(s(meta, "top")))
    } else {
        None
    };
    crate::config::load(top.as_deref())
        .ok()
        .and_then(|cfg| lookup(&cfg.value))
}

fn brief_authorizes_scope(raw_brief: &str) -> (bool, bool) {
    let lower = raw_brief.to_ascii_lowercase();
    let allows_full_scan = [
        "全仓审计",
        "全仓扫描",
        "全仓排查",
        "全仓检查",
        "通读全仓",
        "全面审计",
        "全仓库审计",
        "扫描整个仓库",
        "审计整个仓库",
        "排查整个仓库",
        "检查整个仓库",
        "通读整个仓库",
        "扫描全仓",
        "扫描全仓库",
        "审计全仓",
        "整仓扫描",
        "整仓审计",
        "全项目扫描",
        "全项目审计",
        "full-repo audit",
        "full repo audit",
        "repo-wide audit",
        "full-repo scan",
        "full repo scan",
        "repo-wide scan",
        "audit the entire repo",
        "scan the entire repo",
        "audit the whole repo",
        "scan the whole repo",
        "entire repository",
        "whole repository",
        "entire codebase",
        "whole codebase",
    ]
    .iter()
    .any(|kw| lower.contains(kw));
    let allows_build_or_test = [
        "运行测试",
        "跑测试",
        "执行测试",
        "跑一遍测试",
        "运行全量测试",
        "执行全量测试",
        "跑全量测试",
        "执行全部测试",
        "运行全部测试",
        "跑全部测试",
        "执行所有测试",
        "运行所有测试",
        "跑所有测试",
        "运行构建",
        "跑构建",
        "执行构建",
        "全量构建",
        "执行验证",
        "运行验证",
        "cargo test",
        "cargo build",
        "cargo check",
        "npm test",
        "pnpm test",
        "pytest",
        "go test",
        "./scripts/verify.sh",
        "run tests",
        "run the tests",
        "run all tests",
        "execute all tests",
        "run full test",
        "full test suite",
        "entire test suite",
        "run build",
        "run the build",
        "run full build",
        "run verification",
    ]
    .iter()
    .any(|kw| lower.contains(kw));
    (allows_full_scan, allows_build_or_test)
}

pub(crate) fn high_cost_read_only_guardrail(
    meta: &Value,
    raw_brief: &str,
) -> Option<(String, &'static str, &'static str)> {
    if s(meta, "mode") != "read-only"
        || s(meta, "tier") == "scout"
        || !meta["fork"].is_null()
        || b(meta, "standingInherited")
    {
        return None;
    }
    if resolve_meta_model_cost(meta).as_deref() != Some("high") {
        return None;
    }

    let has_verify_fixes = meta["verifyFixes"].is_object();
    let has_map = s(&meta["scout"], "status") == "accepted";
    let has_images = meta["images"]
        .as_array()
        .is_some_and(|items| !items.is_empty());
    let scout_dropped = s(&meta["scout"], "status") == "dropped";

    let kind = match (has_verify_fixes, has_map, has_images, scout_dropped) {
        (true, _, true, _) => "verify_fixes_and_image",
        (true, _, false, _) => "verify_fixes",
        (false, true, true, _) => "map_and_image",
        (false, true, false, _) => "map",
        (false, false, true, _) => "image",
        (false, false, false, true) => "missing_material",
        (false, false, false, false) => return None,
    };

    let lang_sample = raw_brief.replace("\n\n## 探路交接笔记\n", "\n\n");
    let zh = lang_sample.chars().any(|c| {
        (0x3040..=0x30ff).contains(&(c as u32)) || (0x4e00..=0x9fff).contains(&(c as u32))
    });
    let lang = if zh { "zh" } else { "en" };
    let (allows_full_scan, allows_build_or_test) = brief_authorizes_scope(raw_brief);

    let note = if kind == "missing_material" {
        if zh {
            let scope_clause = match (allows_full_scan, allows_build_or_test) {
                (false, false) => "请先围绕本轮问题收敛最小检索范围；除非本轮任务明确要求，避免无目标全仓泛扫，不触发全量构建或测试。",
                (true, false) => "请按本轮要求核对相关源码；除非本轮任务明确要求，不触发全量构建或测试。",
                (false, true) => "请先围绕本轮问题收敛最小检索范围；除非本轮任务明确要求，避免无目标全仓泛扫，如需验证仅运行本轮要求的最小命令。",
                (true, true) => "请按本轮要求核对相关源码并控制检索成本。",
            };
            format!("前置探路未产出可用定位材料，当前无预置地图。{scope_clause}无法静态确认的结论请注明验证缺口。")
        } else {
            let scope_clause = match (allows_full_scan, allows_build_or_test) {
                (false, false) => "Keep lookups narrowly scoped to this question; unless explicitly requested above, avoid repo-wide sweeps and do not trigger full builds or tests.",
                (true, false) => "Inspect relevant source files as requested; unless explicitly requested above, do not trigger full builds or tests.",
                (false, true) => "Keep lookups narrowly scoped to this question; unless explicitly requested above, avoid repo-wide sweeps and run only the minimal verification requested.",
                (true, true) => "Inspect relevant source files as requested while keeping lookup cost bounded.",
            };
            format!("Pre-scout produced no usable location material; no map is attached. {scope_clause} Note verification gaps for anything that cannot be confirmed statically.")
        }
    } else if zh {
        let lead = match kind {
            "verify_fixes_and_image" => "已附上轮结论、本轮增量与截图。",
            "verify_fixes" => "已附上轮结论与本轮增量。",
            "map_and_image" => "已附定位材料与截图。",
            "map" => "已附定位材料。",
            "image" => "已附截图。",
            _ => unreachable!(),
        };
        let guard_clause = match (allows_full_scan, allows_build_or_test) {
            (false, false) => "除非本轮任务明确要求，避免全仓泛扫，不触发全量构建或测试。",
            (true, false) => "除非本轮任务明确要求，不触发全量构建或测试。",
            (false, true) => "除非本轮任务明确要求，避免全仓泛扫；如需验证，仅运行本轮要求的最小命令。",
            (true, true) => "",
        };
        format!("{lead}以本轮问题为范围，证据不足时按需核对相关源码。{guard_clause}无法静态确认的结论请注明验证缺口。")
    } else {
        let lead = match kind {
            "verify_fixes_and_image" => "Previous findings, this round's diff, and screenshots are attached.",
            "verify_fixes" => "Previous findings and this round's diff are attached.",
            "map_and_image" => "Location material and screenshots are attached.",
            "map" => "Location material is attached.",
            "image" => "Screenshots are attached.",
            _ => unreachable!(),
        };
        let guard_clause = match (allows_full_scan, allows_build_or_test) {
            (false, false) => " Unless explicitly requested above, avoid repo-wide sweeps and do not trigger full builds or tests.",
            (true, false) => " Unless explicitly requested above, do not trigger full builds or tests.",
            (false, true) => " Unless explicitly requested above, avoid repo-wide sweeps; run only the minimal verification requested.",
            (true, true) => "",
        };
        format!("{lead} Stay scoped to this question and inspect relevant source files only as needed.{guard_clause} Note verification gaps for anything that cannot be confirmed statically.")
    };

    Some((note, kind, lang))
}

const HIGH_COST_GUARDRAIL_PROMPT_FILE: &str = "high-cost-guardrail-prompt.md";

pub(crate) fn prepare_high_cost_guardrail_in_supervisor(run: &Path, meta: &mut Value) -> Res<bool> {
    let default_prompt_path = run.join("prompt.md");
    let guardrail_prompt_path = run.join(HIGH_COST_GUARDRAIL_PROMPT_FILE);
    let agent_pf = s(meta, "agentPromptFile").to_string();
    let prev_base_pf = s(meta, "highCostGuardrailBasePromptFile").to_string();

    let base_prompt_path = if !agent_pf.is_empty()
        && Path::new(&agent_pf) != guardrail_prompt_path
        && Path::new(&agent_pf).is_file()
    {
        PathBuf::from(&agent_pf)
    } else if !prev_base_pf.is_empty() && Path::new(&prev_base_pf).is_file() {
        PathBuf::from(&prev_base_pf)
    } else {
        default_prompt_path.clone()
    };

    if !base_prompt_path.is_file() {
        return Ok(false);
    }

    let base_prompt_text = read(&base_prompt_path);
    let raw_brief = {
        let rb = read(run.join("raw-brief.md"));
        if !rb.trim().is_empty() {
            rb
        } else if let Some(idx) = meta["userPromptLen"]
            .as_u64()
            .map(|n| n as usize)
            .filter(|&idx| idx <= base_prompt_text.len() && base_prompt_text.is_char_boundary(idx))
        {
            base_prompt_text[..idx].to_string()
        } else {
            base_prompt_text.clone()
        }
    };

    let Some((note, kind, lang)) = high_cost_read_only_guardrail(meta, &raw_brief) else {
        let had_guardrail = meta["highCostGuardrail"].is_object()
            || Path::new(&agent_pf) == guardrail_prompt_path
            || !prev_base_pf.is_empty();
        if had_guardrail {
            if let Some(obj) = meta.as_object_mut() {
                obj.remove("highCostGuardrail");
                obj.remove("highCostGuardrailBasePromptFile");
                if Path::new(&agent_pf) == guardrail_prompt_path {
                    if base_prompt_path == default_prompt_path {
                        obj.remove("agentPromptFile");
                    } else {
                        obj.insert("agentPromptFile".into(), json!(&base_prompt_path));
                    }
                }
            }
            let _ = fs::remove_file(&guardrail_prompt_path);
            write_meta_preserving_caller(run, meta)?;
        }
        return Ok(false);
    };

    let updated = if base_prompt_text.ends_with('\n') {
        format!("{base_prompt_text}\n{note}\n")
    } else {
        format!("{base_prompt_text}\n\n{note}\n")
    };
    write(&guardrail_prompt_path, &updated)?;
    meta["highCostGuardrailBasePromptFile"] = json!(&base_prompt_path);
    meta["agentPromptFile"] = json!(&guardrail_prompt_path);
    meta["highCostGuardrail"] = json!({
        "kind": kind,
        "lang": lang,
    });
    write_meta_preserving_caller(run, meta)?;
    Ok(true)
}

fn inner(run: &Path, holder: Arc<AtomicI32>, grace: Arc<Mutex<Option<f64>>>) -> Res<()> {
    let mut meta = json(run.join("meta.json"));
    if !s(&meta, "after").is_empty() {
        return finish_run(
            run,
            json!({"state":"needs-redispatch","error":"--after was removed in 6.22.0; re-dispatch this run"}),
            1,
        );
    }
    if run.join(".scouting").exists() {
        if run_scout_phase(run, &mut meta)?.is_some() {
            return Ok(());
        }
    } else if !s(&meta, "scoutLaunchError").is_empty() && !meta["scout"].is_object() {
        let err = s(&meta, "scoutLaunchError").to_string();
        let reason = format!("探路启动失败（{err}）");
        emit_scout_map_dropped(run, &meta, "", "scout_launch_failed", &reason, &[]);
        meta["scout"] = json!({
            "status": "dropped",
            "dropCode": "scout_launch_failed",
            "dropReason": reason,
            "dropDetails": [],
        });
        let _ = write_meta_preserving_caller(run, &mut meta);
    }
    if run.join(".waiting").exists() {
        if !run.join("queue.json").is_file() {
            crate::queue::enter(run, &mut meta)?;
        }
        crate::board::refresh_for_run(run);
        if !admit_waiting(run, &mut meta)? {
            return finish_run(run, json!({"state":"stopped"}), 1);
        }
    }
    prepare_run_in_supervisor(run, &mut meta)?;
    if meta["worktree"]["in"].is_string() {
        let reconstructed_tree = s(&meta["worktree"], "reconstructedTree").to_string();
        if !reconstructed_tree.is_empty() {
            let reconstructed_base = s(&meta["worktree"], "reconstructedBase").to_string();
            let mut base = json!({
                "tree": reconstructed_tree,
                "large": {},
                "submodules": {},
            });
            if !reconstructed_base.is_empty() {
                base["head"] = json!(reconstructed_base);
            }
            meta["chainBase"] = json!(reconstructed_tree);
            meta["base"] = base;
            write_meta_preserving_caller(run, &mut meta)?;
            crate::refs::pin_run(run, &meta);
        } else {
            let in_run = Path::new(s(&meta["worktree"], "in"));
            let source = Path::new(s(&meta["worktree"], "source"));
            if !source.is_dir() || !source.join(".git").exists() {
                return Err(format!(
                    "--in upstream worktree vanished before snapshot ({}); refusing to fall back to trunk",
                    source.display()
                ));
            }
            let upstream = json(in_run.join("meta.json"));
            let exclude = upstream["snapshotExclude"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect::<Vec<_>>()
                })
                .unwrap_or_default();
            let base =
                changes::snapshot(source, run, &exclude).ok_or("cannot snapshot upstream worktree")?;
            meta["chainBase"] = base["tree"].clone();
            meta["base"] = base;
            write_meta_preserving_caller(run, &mut meta)?;
            crate::refs::pin_run(run, &meta);
        }
    }
    if prepare_verify_fixes_in_supervisor(run, &mut meta)?.is_some() {
        return Ok(());
    }
    let _ = prepare_high_cost_guardrail_in_supervisor(run, &mut meta)?;
    let started = epoch();
    let mut setup_error = None;
    let claimed_slot = b(&meta["worktree"], "pooled")
        && s(&meta["worktree"], "claimedBy")
            == run.file_name().unwrap_or_default().to_string_lossy();
    if meta["worktree"].is_object()
        && (claimed_slot || !Path::new(s(&meta["worktree"], "path")).exists())
    {
        setup_error = match worktree::prepare(&meta, run) {
            Ok(error) => error,
            Err(e) => Some(clip(&format!("worktree setup failed: {e}"), 300)),
        };
    }
    if setup_error.is_none() && meta["worktree"].is_object() {
        ensure_worktree_workdir_exists(run, &mut meta)?;
    }
    if setup_error.is_none() {
        crate::deny::prepare(&meta, run)?;
    }
    let (mut verdict, mut answer, mut attempts) = if setup_error.is_none() {
        attempts_raw(&meta, run, 1, holder.clone(), grace.clone())
    } else {
        ("failed".into(), String::new(), 0)
    };
    let (mut resumes, mut transient_error, mut auth_failed) = (0i64, String::new(), false);
    let (mut policy_refused, mut policy_rewrite_attempted) = (false, false);
    if setup_error.is_none() {
        sync_agy_account_fields(run, &mut meta);
        let resumed = resume_transient(
            &meta,
            run,
            (verdict, answer, attempts),
            holder.clone(),
            grace.clone(),
        );
        (verdict, answer, attempts) = (resumed.verdict, resumed.answer, resumed.attempts);
        (resumes, transient_error, auth_failed) =
            (resumed.resumes, resumed.error, resumed.auth_failed);
        sync_agy_account_fields(run, &mut meta);
        (verdict, answer, attempts) = try_agy_model_missing_fresh_retry(
            &mut meta,
            run,
            (verdict, answer, attempts),
            holder.clone(),
            grace.clone(),
        );
        sync_agy_account_fields(run, &mut meta);
        (verdict, answer, attempts) = try_agy_exhaustion_handoff(
            &mut meta,
            run,
            (verdict, answer, attempts),
            None,
            holder.clone(),
            grace.clone(),
        );
        sync_agy_account_fields(run, &mut meta);
        (verdict, answer, attempts) = try_agy_404_auto_retry(
            &mut meta,
            run,
            (verdict, answer, attempts),
            None,
            holder.clone(),
            grace.clone(),
        );
        sync_agy_account_fields(run, &mut meta);
        (verdict, answer, attempts) = resume_stalled(
            &meta,
            run,
            (verdict, answer, attempts),
            holder.clone(),
            grace.clone(),
        );
        let drained = drain_pi_appends_with_state(
            &meta,
            run,
            (verdict, answer, attempts),
            holder.clone(),
            grace.clone(),
        );
        (verdict, answer, attempts) = (drained.verdict, drained.answer, drained.attempts);
        resumes += drained.resumes;
        if drained.ran_append {
            if !drained.error.is_empty() || verdict == "failed" {
                transient_error = drained.error;
            }
            auth_failed = drained.auth_failed;
        }
        sync_agy_account_fields(run, &mut meta);
        let recovered = recover_policy_refusal(
            &meta,
            run,
            (verdict, answer, attempts),
            holder.clone(),
            grace.clone(),
        );
        (verdict, answer, attempts) = (recovered.verdict, recovered.answer, recovered.attempts);
        policy_refused = recovered.refused;
        policy_rewrite_attempted = recovered.rewrite_attempted;
        if verdict == "ok" && !policy_refused {
            (answer, attempts) =
                compress_answer(&meta, run, answer, attempts, holder.clone(), grace.clone());
        }
    }
    if setup_error.is_some() || verdict == "ok" || lane::stopped() {
        let _ = crate::pending_reply::close_in_run(run);
    }
    let mut pre = settle_pre_accept(
        &mut meta,
        run,
        &verdict,
        &setup_error,
        holder.clone(),
        &answer,
    );
    if verdict == "failed" {
        crate::cooldown::record_run_attempt_rate_limit(&meta, run, attempts);
        if auth_failed {
            transient_error.clear();
        } else {
            match transient::ended_by_kind(run, attempts) {
                Some((kind, msg)) if kind != transient::Kind::AuthRefresh => {
                    if transient_error.is_empty() {
                        transient_error = msg;
                    }
                }
                _ => {
                    // Latest failed attempt is permanent, unknown, or auth-refresh: clear any
                    // stale transient error from an earlier attempt so we never mis-escalate.
                    transient_error.clear();
                }
            }
        }
    }
    let original_model = model_label(&meta);
    let protected = !pre.sum["protectViolation"].is_null();
    if !lane::stopped() && pre.sum["question"].is_null() && !transient_error.is_empty() {
        let outcome =
            escalate_checked(&mut meta, run, &pre.state, pre.rec.is_some(), &pre.changed, protected)?;
        let proceed = match outcome {
            EscalateOutcome::Skipped => false,
            EscalateOutcome::Ready => true,
            EscalateOutcome::Queued(reason) => {
                log_event(
                    run,
                    json!({
                        "e": "queue",
                        "role": "escalate",
                        "from": original_model,
                        "to": model_label(&meta),
                        "reason": reason,
                    }),
                );
                crate::index::upsert_run(run);
                crate::board::refresh_for_run(run);
                if wait_for_escalation_slot(run, &mut meta)? {
                    true
                } else {
                    pre.state = "stopped".into();
                    pre.sum["state"] = json!("stopped");
                    pre.can_accept = false;
                    false
                }
            }
        };
        if proceed {
            log_event(
                run,
                json!({"e":"escalate","from":original_model,"to":model_label(&meta),"after":pre.state}),
            );
            let _ = prepare_high_cost_guardrail_in_supervisor(run, &mut meta)?;
            (verdict, answer, attempts) =
                attempts_from(&meta, run, attempts + 1, holder.clone(), grace.clone());
            pre = settle_pre_accept(
                &mut meta,
                run,
                &verdict,
                &setup_error,
                holder.clone(),
                &answer,
            );
            if verdict == "failed" {
                crate::cooldown::record_run_attempt_rate_limit(&meta, run, attempts);
            }
            pre.sum["escalatedFrom"] = json!(original_model);
        }
    }
    let _ = crate::pending_reply::close_in_run(run);
    let PreAccept {
        mut state,
        mut sum,
        mut rec,
        mut changed,
        can_accept,
    } = pre;
    sum["attempts"] = json!(attempts);
    if resumes > 0 {
        sum["resumes"] = json!(resumes);
    }
    if !transient_error.is_empty() {
        sum["transientError"] = json!(clip(&transient_error, 300));
    }
    if !policy_refused && !answer.trim().is_empty() {
        write(
            run.join("result.md"),
            format!("{}\n", answer.trim_end_matches('\n')),
        )?;
    }
    sync_agy_account_fields(run, &mut meta);
    crate::review::run_accept_and_review(
        &mut meta,
        run,
        can_accept,
        &mut state,
        &mut sum,
        &mut rec,
        &mut changed,
        &mut answer,
        &mut attempts,
        &mut policy_refused,
        &mut policy_rewrite_attempted,
        holder.clone(),
        grace.clone(),
    )?;
    finalize_post_accept(&meta, run, &mut state, &mut sum);
    sum["attempts"] = json!(attempts);
    if resumes > 0 {
        sum["resumes"] = json!(resumes);
    }
    if !transient_error.is_empty() {
        sum["transientError"] = json!(clip(&transient_error, 300));
    }
    if !policy_refused && !answer.trim().is_empty() {
        write(
            run.join("result.md"),
            format!("{}\n", answer.trim_end_matches('\n')),
        )?;
    }
    sync_agy_account_fields(run, &mut meta);
    if ["delivered", "answered"].contains(&state.as_str())
        && !s(&meta, "evidenceCommand").is_empty()
    {
        let result = evidence(&meta, run, holder.clone());
        sum["evidence"] = result.clone();
        meta["evidence"] = result;
        let _ = write_meta_preserving_caller(run, &mut meta);
    }
    let evs = runs::events(run);
    let turns = evs
        .iter()
        .filter(|x| s(x, "e") == "turn")
        .collect::<Vec<_>>();
    let mut files = if rec.is_some() {
        changed
    } else {
        evs.iter()
            .filter(|e| ["edit", "write"].contains(&s(e, "e")) && !s(e, "path").is_empty())
            .map(|e| {
                repository_relative(
                    s(e, "path"),
                    if s(&meta, "top").is_empty() {
                        s(&meta, "workdir")
                    } else {
                        s(&meta, "top")
                    },
                )
            })
            .collect::<Vec<_>>()
    };
    files.sort();
    files.dedup();
    if policy_refused {
        sum["policyRefused"] = json!(true);
        if policy_rewrite_attempted {
            sum["policyRewriteAttempted"] = json!(true);
        }
        let fallback = format_policy_refused_result(run, &meta, &files, policy_rewrite_attempted);
        write(run.join("result.md"), &fallback)?;
    } else if policy_rewrite_attempted {
        sum["policyRewriteAttempted"] = json!(true);
    }
    let sessions = evs
        .iter()
        .filter(|x| s(x, "e") == "session" && !s(x, "id").is_empty())
        .collect::<Vec<_>>();
    let session_id = sessions
        .last()
        .map(|last| s(last, "id").to_string())
        .unwrap_or_default();
    if !session_id.is_empty() {
        sum["session"] = json!(&session_id);
    }
    let (tokens, tokens_delta) = compute_tokens_from_events(run, &meta, &evs, &session_id);
    sum["elapsedSeconds"] = json!((epoch() - started) as i64);
    sum["model"] = turns
        .last()
        .map(|x| x["model"].clone())
        .unwrap_or(Value::Null);
    sum["turns"] = json!(turns.len());
    sum["files"] = json!(files);
    if s(&meta, "mode") == "write" {
        sum["preEditSteps"] = json!(crate::scout_first::compute_pre_edit_steps(&evs));
    } else if s(&meta, "mode") == "read-only" {
        let read_steps = crate::scout_first::compute_read_steps(&evs);
        sum["readSteps"] = json!(read_steps);
        let has_map = !s(&meta, "mapSource").is_empty()
            || !s(&meta, "scoutRun").is_empty()
            || b(&meta, "scoutFirst")
            || meta["scout"].is_object();
        let is_review = s(&meta, "tier") != "scout" && !b(&meta, "scoutForWrite");
        if is_review && !has_map && read_steps > crate::scout_first::NO_MAP_HIGH_READ_STEPS_THRESHOLD
        {
            sum["noMapHighReadHint"] = json!(format!(
                "本次只读审阅未传 --map 且读文件 {read_steps} 步（>{} 步），下次可先派 scout 探路或传 --map 减少重复扫盘",
                crate::scout_first::NO_MAP_HIGH_READ_STEPS_THRESHOLD
            ));
        }
    }
    apply_scout_summary(&meta, &mut sum);
    sum["tokens"] = tokens;
    if let Some(delta) = tokens_delta {
        sum["tokensDelta"] = delta;
    }
    crate::usage::summarize_run_into_summary(run, &meta, &mut sum);
    if lane::queued_seconds(run) >= 1.0 {
        sum["queuedSeconds"] = json!(lane::queued_seconds(run) as i64);
    }
    if let Ok(x) = grace.lock() {
        if let Some(g) = *x {
            sum["graceSeconds"] = json!(g);
        }
    }
    if !["delivered", "answered", "rejected", "stopped", "blocked_mainline"].contains(&state.as_str()) {
        let errors = evs
            .iter()
            .filter(|e| ["turn_error", "tool_error"].contains(&s(e, "e")))
            .map(|e| s(e, "detail"))
            .collect::<Vec<_>>();
        let stderr = read(run.join("stderr.log"));
        let tail = stderr
            .trim()
            .lines()
            .rev()
            .take(3)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect::<Vec<_>>()
            .join("; ");
        let is_agy_run =
            crate::agy::is_agy(s(&meta, "model")) || s(&meta, "agent") == crate::agy::BIN;
        let quota_exhausted = state == "failed"
            && is_agy_run
            && crate::agy_accounts::attempt_quota_exhausted_error(run, attempts).is_some();
        let hint = if auth_failed && state == "failed" {
            format!("agy 登录失效，`{} agy account status`", crate::common::cli_name())
        } else if quota_exhausted {
            format!("agy 账号额度耗尽，请切换账号（`{} agy account use <id|auto>`）", crate::common::cli_name())
        } else {
            match state.as_str() {
                "malformed" => "answer was empty or a leaked tool call".into(),
                "timeout" => format!("{} exceeded {}", s(&meta, "agent"), s(&meta, "timeout")),
                "stalled" => {
                    let reason = json(run.join("stall.json"));
                    if s(&reason, "kind") == "command" {
                        format!(
                            "命令 {} 连续 {} 秒无新动作而停滞",
                            s(&reason, "cmd"),
                            n(&reason, "seconds")
                        )
                    } else {
                        format!("idle：已 {} 秒无新动作而停滞", n(&reason, "seconds"))
                    }
                }
                _ => String::new(),
            }
        };
        let message = [
            setup_error.unwrap_or(hint),
            errors.last().unwrap_or(&"").to_string(),
            tail,
        ]
        .into_iter()
        .filter(|x| !x.is_empty())
        .collect::<Vec<_>>()
        .join("; ");
        if !message.is_empty() {
            sum["error"] = json!(clip(&message, 600));
        }
    }
    let pgid = read(run.join("agent.pid")).trim().parse().unwrap_or(0);
    if b(&sum, "question") {
        crate::lane::save_priority(run)?;
    }
    crate::cleanup::record(run, pgid);
    if pgid > 0 && group_members(pgid) {
        end_group(pgid, 2.0);
    }
    if let Some(cleanup) = crate::cleanup::summary(run) {
        sum["cleanup"] = cleanup;
    }
    let warnings = json(run.join("warnings.json"));
    if warnings.is_array() && !warnings.as_array().unwrap().is_empty() {
        sum["warnings"] = warnings;
    }
    sync_agy_account_fields(run, &mut meta);
    for key in ["agyAccountSwitch", "reviewAgyAccountSwitch"] {
        if meta[key].is_object() {
            sum[key] = meta[key].clone();
        }
    }
    if b(&meta, "agy404AutoRecovered") {
        sum["agy404AutoRecovered"] = json!(true);
        if meta["agy404AutoRecovery"].is_object() {
            sum["agy404AutoRecovery"] = meta["agy404AutoRecovery"].clone();
        }
    }
    worktree::capture_final_entries(&meta, run);
    crate::card::generate_and_save(run, &meta, &mut sum);
    finish_run(
        run,
        sum,
        if ["delivered", "answered"].contains(&state.as_str()) {
            0
        } else {
            1
        },
    )?;
    Ok(())
}
fn admit_waiting(run: &Path, meta: &mut Value) -> Res<bool> {
    let slots = state_dir();
    loop {
        let state_guard = crate::locks::acquire_state(&slots).map_err(|e| e.to_string())?;
        if lane::stopped() {
            return Ok(false);
        }
        let others = launch::active_machine(&slots);
        if let Some(reason) = crate::queue::reason(meta, &others)? {
            crate::queue::update(run, &reason, crate::queue::ahead(meta))?;
        } else {
            if s(meta, "mode") == "write" && !b(meta, "parallel") && !meta["worktree"].is_object() {
                for other in &others {
                    let m = json(other.join("meta.json"));
                    if s(&m, "mode") == "write" && s(&m, "workdir") == s(meta, "workdir") {
                        return Err(format!(
                            "write run {} is still active in {}",
                            other.display(),
                            s(meta, "workdir")
                        ));
                    }
                }
            }
            meta["startedEpoch"] = json!(epoch() as i64);
            meta["startedAt"] = json!(iso());
            write_meta_preserving_caller(run, meta)?;
            let waiting_file = run.join(".waiting");
            fs::remove_file(&waiting_file)
                .map_err(|e| format!("failed to remove {}: {e}", waiting_file.display()))?;
            drop(state_guard);
            // Claim worktree pool slot outside `.state.lock` under `PoolClaim`.
            let origin = PathBuf::from(s(meta, "workdir"));
            let mut wd = origin.clone();
            let mut tree = meta["worktree"].clone();
            let share = strings(&meta["share"]);
            let fallback =
                launch::allocate_tree(&mut tree, &mut wd, &origin, run, s(meta, "mode"), &share);
            if tree.is_object() && s(&meta["worktree"], "path").is_empty() {
                meta["top"] = tree["path"].clone();
            }
            meta["workdir"] = json!(wd);
            meta["worktree"] = tree;
            if let Some(rel) = fallback {
                if s(meta, "workdirFallback").is_empty() {
                    meta["workdirFallback"] = json!(rel);
                }
            }
            write_meta_preserving_caller(run, meta)?;
            crate::events::emit(
                &crate::events::run_id_for(run, meta),
                &crate::events::repo_for_meta(meta),
                "started",
                crate::events::started_payload(meta, true),
            );
            crate::index::upsert_run(run);
            crate::board::refresh_for_run(run);
            crate::eta::record_pred_started(run, meta);
            return Ok(true);
        }
        drop(state_guard);
        // Poll also when memory is the only blocker, or no run is active.
        std::thread::sleep(Duration::from_millis(100));
    }
}
fn ensure_worktree_workdir_exists(run: &Path, meta: &mut Value) -> Res<()> {
    let wt_path_str = s(&meta["worktree"], "path").to_string();
    let wd_str = s(meta, "workdir").to_string();
    if wt_path_str.is_empty() || wd_str.is_empty() {
        return Ok(());
    }
    let wt_path = Path::new(&wt_path_str);
    let wd = Path::new(&wd_str);
    if wd.is_dir() || !wt_path.is_dir() {
        return Ok(());
    }
    let rel = launch::worktree_rel_workdir(wt_path, wd)
        .or_else(|| {
            let src = s(&meta["worktree"], "source");
            let sw = s(&meta["worktree"], "sourceWorkdir");
            (!src.is_empty() && !sw.is_empty())
                .then(|| launch::worktree_rel_workdir(Path::new(src), Path::new(sw)))
                .flatten()
        })
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    meta["workdir"] = json!(wt_path_str);
    if !rel.is_empty() && s(meta, "workdirFallback").is_empty() {
        meta["workdirFallback"] = json!(&rel);
    }
    write_meta_preserving_caller(run, meta)?;
    Ok(())
}

pub fn supervise(run: &Path) -> Res<()> {
    let setup = (|| -> Res<(File, File)> {
        if cfg!(debug_assertions) {
            if let Ok(delay) = std::env::var("DELEGATE_TEST_SUPERVISOR_DELAY") {
                let delay = seconds(&delay)?;
                write(run.join("startup.pid"), std::process::id().to_string())?;
                std::thread::sleep(Duration::from_secs_f64(delay));
            }
        }
        crate::cleanup::probe_systemd();
        let lock_path = run.join("supervisor.lock");
        let life = locked_file(&lock_path, &std::process::id().to_string())?;
        let pid_path = run.join("pid");
        write(&pid_path, std::process::id().to_string())?;
        let signals = lane::supervisor_signal_pipe()
            .map_err(|e| format!("failed to create supervisor signal pipe: {e}"))?;
        Ok((life, signals))
    })();
    let (_life, mut signals) = match setup {
        Ok(pair) => pair,
        Err(e) => {
            let _ = append(run.join("stderr.log"), &format!("supervisor launch error: {e}\n"));
            let _ = crate::launch::fail_launch(run, &e);
            return Err(e);
        }
    };
    let holder = Arc::new(AtomicI32::new(0));
    let grace = Arc::new(Mutex::new(None));
    let h = holder.clone();
    let runpath = run.to_path_buf();
    std::thread::spawn(move || {
        let mut byte = [0];
        if signals.read_exact(&mut byte).is_ok() {
            lane::wake_lane_waiter_after_stop();
            let pid = h.load(Ordering::SeqCst);
            if pid > 0 {
                crate::cleanup::record(&runpath, pid);
                kill_group(pid, 5.0);
            }
            kill_extra_stop_holders(&runpath);
        }
    });
    if let Err(e) = inner(run, holder, grace) {
        let _ = crate::pending_reply::close_in_run(run);
        let _ = append(run.join("stderr.log"), &format!("supervisor error: {e}\n"));
        if !run.join("exit_code").exists() {
            let pgid = read(run.join("agent.pid")).trim().parse().unwrap_or(0);
            crate::cleanup::record(run, pgid);
            if pgid > 0 && group_members(pgid) {
                end_group(pgid, 2.0);
            }
            let mut summary = json!({"state":"failed","error":clip(&e,600)});
            if let Some(cleanup) = crate::cleanup::summary(run) {
                summary["cleanup"] = cleanup;
            }
            let warnings = json(run.join("warnings.json"));
            if warnings.as_array().is_some_and(|items| !items.is_empty()) {
                summary["warnings"] = warnings;
            }
            let _ = finish_run(run, summary, 1);
        }
    }
    Ok(())
}

/// Compute `summary.json["tokens"]` and (for `agy` reply runs continuing the same session)
/// `summary.json["tokensDelta"]`.
///
/// Pi reports per-turn delta usage on each `turn` event, so turns are summed.
/// `agy` reports session-cumulative usage on every `turn` event; when a run spans multiple
/// `agy` sessions (e.g. mid-run account handoff or model escalation), each session's last
/// turn is taken and summed across sessions so no tokens from the earlier session are lost.
fn compute_tokens_from_events(
    run: &Path,
    meta: &Value,
    evs: &[Value],
    session_id: &str,
) -> (Value, Option<Value>) {
    // Always classify each `turn` event by its provider (`agy`/`codex` cumulative per session
    // vs Pi incremental) so mixed-backend runs ending on Pi never sum prior cumulative turns
    // and trailing empty failed turns (`usage: {}`) never zero out cumulative totals.
    let meta_backend = agents::BackendKind::from_meta(meta);
    let mut current_sess = String::new();
    let mut cumulative_segments: Vec<(String, String, crate::usage::TokenCounts)> = Vec::new();
    let mut pi_extra = crate::usage::TokenCounts::default();
    for ev in evs {
        match s(ev, "e") {
            "session" => {
                let id = s(ev, "id");
                if !id.is_empty() {
                    current_sess = id.to_string();
                }
            }
            "turn" => {
                let prov = s(ev, "provider");
                let turn_is_cumulative = match prov {
                    crate::agy::BIN | crate::codex::BIN => true,
                    "" => meta_backend.reports_cumulative_usage(),
                    _ => false,
                };
                let tc = crate::usage::TokenCounts::from_json(&ev["usage"]);
                if turn_is_cumulative {
                    // Failed turns (e.g. Codex `turn.failed` with `usage: {}`) carry zero usage
                    // and must never overwrite or zero out the session's cumulative high-water mark.
                    if tc.is_zero() {
                        continue;
                    }
                    let prov_key = if prov.is_empty() {
                        meta_backend.bin()
                    } else {
                        prov
                    };
                    if let Some((_, _, last_tc)) = cumulative_segments
                        .iter_mut()
                        .rev()
                        .find(|(p, sid, _)| p == prov_key && sid == &current_sess)
                    {
                        *last_tc = tc;
                    } else {
                        cumulative_segments.push((prov_key.to_string(), current_sess.clone(), tc));
                    }
                } else {
                    pi_extra.add(tc);
                }
            }
            _ => {}
        }
    }

    let mut total = pi_extra;
    for (_, _, seg) in &cumulative_segments {
        total.add(*seg);
    }

    // Subtract ancestor session baseline only for cumulative segments matching an ancestor session.
    let mut matched_ancestor = false;
    let mut delta_total = pi_extra;
    for (_, sid, seg) in &cumulative_segments {
        let lookup_sid = if !sid.is_empty() {
            sid.as_str()
        } else {
            session_id
        };
        if let Some(pu) = crate::usage::ancestor_session_usage(run, meta, lookup_sid) {
            matched_ancestor = true;
            delta_total.add(seg.sub_clamped(pu));
        } else {
            delta_total.add(*seg);
        }
    }
    let delta = matched_ancestor.then(|| delta_total.to_json());
    (total.to_json(), delta)
}

#[cfg(test)]
fn compute_tokens(
    run: &Path,
    meta: &Value,
    turns: &[&Value],
    session_id: &str,
) -> (Value, Option<Value>) {
    let evs: Vec<Value> = turns.iter().map(|v| (*v).clone()).collect();
    compute_tokens_from_events(run, meta, &evs, session_id)
}

#[cfg(test)]
mod token_tests {
    use super::*;

    #[test]
    fn agy_takes_last_turn_cumulative_and_pi_sums_turns() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-tokens-test-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        let t1 = json!({"e":"turn","provider":"agy","usage":{"input":100,"output":20,"cacheRead":47_570_000}});
        let t2 = json!({"e":"turn","provider":"agy","usage":{"input":130,"output":35,"cacheRead":56_680_000}});
        let turns = vec![&t1, &t2];

        let agy_meta = json!({"model":"agy/gemini-4-neon"});
        let (tok, delta) = compute_tokens(&dir, &agy_meta, &turns, "conv-1");
        assert_eq!(tok, json!({"input": 130, "output": 35, "cacheRead": 56_680_000}));
        assert!(delta.is_none());

        let pi_t1 = json!({"e":"turn","provider":"anthropic","usage":{"input":100,"output":20,"cacheRead":500}});
        let pi_t2 = json!({"e":"turn","provider":"anthropic","usage":{"input":80,"output":15,"cacheRead":700}});
        let pi_meta = json!({"model":"anthropic/claude"});
        let (pi_tok, pi_delta) = compute_tokens(&dir, &pi_meta, &[&pi_t1, &pi_t2], "s-1");
        assert_eq!(pi_tok, json!({"input": 180, "output": 35, "cacheRead": 1200}));
        assert!(pi_delta.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn agy_reply_records_tokens_delta_for_same_session_only() {
        let base = std::env::temp_dir().join(format!(
            "delegate-tokens-delta-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let parent = base.join("run-parent");
        let child = base.join("run-child");
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir_all(&child).unwrap();
        write_json(
            parent.join("summary.json"),
            &json!({"session":"conv-42","tokens":{"input":999,"output":999,"cacheRead":999}}),
        )
        .unwrap();
        // Parent events.jsonl has two cumulative turns; child must subtract parent's LAST turn.
        write(
            parent.join("events.jsonl"),
            format!(
                "{}\n{}\n",
                json!({"e":"turn","provider":"agy","usage":{"input":100,"output":10,"cacheRead":1000}}),
                json!({"e":"turn","provider":"agy","usage":{"input":250,"output":40,"cacheRead":5000}})
            ),
        )
        .unwrap();

        let ct = json!({"e":"turn","provider":"agy","usage":{"input":310,"output":65,"cacheRead":8200}});
        let child_meta = json!({"model":"agy/gemini-4-neon","parent":"run-parent"});
        let (tok, delta) = compute_tokens(&child, &child_meta, &[&ct], "conv-42");
        assert_eq!(tok, json!({"input": 310, "output": 65, "cacheRead": 8200}));
        assert_eq!(
            delta,
            Some(json!({"input": 60, "output": 25, "cacheRead": 3200}))
        );

        // Fresh session (`reply --fresh`) -> different session id -> no subtraction delta.
        let (_, fresh_delta) = compute_tokens(&child, &child_meta, &[&ct], "conv-99");
        assert!(fresh_delta.is_none());

        // Codex cumulative turns also take the last turn per session and subtract ancestor baseline.
        let codex_parent = base.join("codex-parent");
        let codex_child = base.join("codex-child");
        fs::create_dir_all(&codex_parent).unwrap();
        fs::create_dir_all(&codex_child).unwrap();
        write_json(
            codex_parent.join("summary.json"),
            &json!({"session":"01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c","tokens":{"input":1211,"output":48,"cacheRead":19968}}),
        )
        .unwrap();
        write(
            codex_parent.join("events.jsonl"),
            format!(
                "{}\n{}\n{}\n",
                json!({"e":"session","id":"01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c"}),
                json!({"e":"turn","provider":"codex","usage":{"input":1211,"output":48,"cacheRead":19968}}),
                json!({"e":"turn","provider":"codex","usage":{"input":1253,"output":57,"cacheRead":30592}})
            ),
        )
        .unwrap();
        let codex_t3 = json!({"e":"turn","provider":"codex","usage":{"input":2606,"output":100,"cacheRead":50688}});
        let codex_child_meta = json!({"model":"codex/gpt-6.3-astra","parent":"codex-parent"});
        let (ctok, cdelta) = compute_tokens(
            &codex_child,
            &codex_child_meta,
            &[&codex_t3],
            "01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c",
        );
        assert_eq!(ctok, json!({"input": 2606, "output": 100, "cacheRead": 50688}));
        assert_eq!(
            cdelta,
            Some(json!({"input": 1353, "output": 43, "cacheRead": 20096}))
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn continuation_with_file_clears_fresh_agy_session() {
        let base = std::env::temp_dir().join(format!(
            "delegate-cont-fresh-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        write(
            base.join("events.jsonl"),
            format!("{}\n", json!({"e":"session","id":"conv-fb-1"})),
        )
        .unwrap();
        let prompt_file = base.join("format-retry-prompt.md");
        write(&prompt_file, "retry\n").unwrap();
        let meta = json!({
            "model": "agy/gemini-4-neon",
            "freshAgySession": true,
            "isReviewer": true
        });
        let next = continuation_with_file(&meta, &base, &prompt_file).expect("continuation meta");
        assert_eq!(s(&next, "fork"), "conv-fb-1");
        assert!(
            next.get("freshAgySession").is_none(),
            "continuation must strip freshAgySession so format-retry stays pinned"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn compress_answer_clears_images_and_fresh_agy_session() {
        let base = std::env::temp_dir().join(format!(
            "delegate-compress-clean-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let _ = fs::remove_dir_all(&base);
        let state_root = base.join("state");
        let config_root = base.join("config");
        let run = base.join("run");
        let workdir = base.join("work");
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&config_root).unwrap();
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&workdir).unwrap();
        let _state_guard = crate::common::override_test_state_dir(state_root.clone());
        let _config_guard = crate::common::override_test_config_dir(config_root.clone());
        seed_test_agy_account(&config_root, &state_root);

        let fake_img = base.join("shot.png");
        write(&fake_img, "fake-png").unwrap();

        let meta_base = json!({
            "run": "20261214-000000-compress-clean",
            "dir": run,
            "repo": workdir,
            "workdir": workdir,
            "mode": "read-only",
            "agent": "agy",
            "model": "agy/gemini-4-neon",
            "thinking": "medium",
            "maxAnswer": 20,
            "images": [fake_img.to_string_lossy()],
            "freshAgySession": true,
            "preferredAgyAccount": "acct-a",
            "timeoutSeconds": 30,
        });

        // 1. Without a saved session event, compression_continuation preserves the exact error text.
        let prompt_file = run.join("compression-prompt.md");
        let err_no_session = compression_continuation(&meta_base, &run, &prompt_file).unwrap_err();
        assert!(
            err_no_session.contains("no saved session for answer compression"),
            "{err_no_session}"
        );

        // 2. With a saved session event, continuation strips freshAgySession/preferredAgyAccount
        //    and resets images to an empty array while setting noAppend=true.
        write(
            run.join("events.jsonl"),
            format!("{}\n", json!({"e":"session","id":"conv-compress-1"})),
        )
        .unwrap();
        let cont = compression_continuation(&meta_base, &run, &prompt_file).unwrap();
        assert_eq!(s(&cont, "fork"), "conv-compress-1");
        assert_eq!(cont["images"], json!([]));
        assert_eq!(cont["noAppend"], json!(true));
        assert!(
            cont.get("freshAgySession").is_none(),
            "compression continuation must strip freshAgySession"
        );
        assert!(
            cont.get("preferredAgyAccount").is_none(),
            "compression continuation must strip preferredAgyAccount"
        );

        // 3. End-to-end compress_answer via mock agy binary: receives --conversation and no image.
        let args_log = base.join("args.log");
        let stdin_log = base.join("stdin.log");
        let mock_bin = base.join("mock-agy.sh");
        write_exec_script(
            &mock_bin,
            &format!(
                "#!/bin/sh\n\
                 printf '%s\\n' \"$*\" >> '{alog}'\n\
                 IFS= read -r first_line || true\n\
                 printf '%s\\n' \"$first_line\" >> '{slog}'\n\
                 printf '%s\\n' '{{\"event\":\"init\",\"conversation_id\":\"conv-compress-1\"}}'\n\
                 printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"conv-compress-1\",\"status\":\"SUCCESS\",\"response\":\"short summary\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":5}}}}}}'\n\
                 exit 0\n",
                alog = args_log.display(),
                slog = stdin_log.display(),
            ),
        );
        let mut meta = meta_base;
        meta["agentBin"] = json!(mock_bin);
        write_json(run.join("meta.json"), &meta).unwrap();

        let holder = Arc::new(AtomicI32::new(0));
        let grace = Arc::new(Mutex::new(None));
        let long_answer = "x".repeat(80);
        let (compressed, used_attempt) =
            compress_answer(&meta, &run, long_answer, 1, holder, grace);
        let comp = json(run.join("compression.json"));
        assert_eq!(
            compressed, "short summary",
            "compression.json={comp} stderr={}",
            read(run.join("stderr.log"))
        );
        assert_eq!(used_attempt, 2);
        assert_eq!(comp["ok"], json!(true), "compression.json={comp}");
        let args_txt = read(&args_log);
        assert!(
            args_txt.contains("--conversation conv-compress-1"),
            "freshAgySession must be cleared so compression resumes the session: {args_txt}"
        );
        assert!(
            !args_txt.contains("shot.png"),
            "images must be cleared so compression does not re-pass image args: {args_txt}"
        );
        let stdin_txt = read(&stdin_log);
        assert!(
            !stdin_txt.contains("shot.png"),
            "images must be cleared so compression does not re-attach images in stdin: {stdin_txt}"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn writer_handoff_prompt_includes_prompt_delivered_appends_verdict_and_modified_index() {
        let base = std::env::temp_dir().join(format!(
            "delegate-handoff-prompt-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let run = base.join("run");
        let workdir = base.join("work");
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&workdir).unwrap();
        git(&workdir, &["init", "-q"]).unwrap();
        git(&workdir, &["config", "user.name", "t"]).unwrap();
        git(&workdir, &["config", "user.email", "t@t"]).unwrap();
        write(workdir.join("src.rs"), "fn main() {}\n").unwrap();
        git(&workdir, &["add", "."]).unwrap();
        git(&workdir, &["commit", "-q", "-m", "init"]).unwrap();
        // Modify tracked file and create untracked file with large body (must NOT inline diff!).
        write(workdir.join("src.rs"), "fn main() { println!(\"UNIQUE_DIFF_BODY_SHOULD_NOT_BE_INLINED\"); }\n").unwrap();
        write(workdir.join("new_file.rs"), "pub fn extra() {}\n").unwrap();

        write(run.join("prompt.md"), "Implement feature XYZ cleanly.\n").unwrap();
        write_json(
            run.join("appends.json"),
            &json!({
                "items": [
                    {
                        "seq": 1,
                        "delivery": "in_run",
                        "message": "Also handle edge case Q.",
                        "queuedAt": "2026-11-27T10:05:00Z",
                        "deliveredAt": "2026-11-27T10:06:00Z"
                    },
                    {
                        "seq": 2,
                        "delivery": "in_run",
                        "message": "Not yet delivered.",
                        "queuedAt": "2026-11-27T10:07:00Z",
                        "deliveredAt": null
                    }
                ]
            }),
        )
        .unwrap();
        let verdict_file = run.join("round-1-verdict.md");
        write(&verdict_file, "REWORK\nFix missing null check in src.rs.\n").unwrap();

        let prompt = build_writer_handoff_prompt(&run, &workdir, Some(&verdict_file));
        assert!(prompt.contains("Implement feature XYZ cleanly."), "{prompt}");
        assert!(prompt.contains("Also handle edge case Q."), "{prompt}");
        assert!(!prompt.contains("Not yet delivered."), "{prompt}");
        assert!(prompt.contains("Fix missing null check in src.rs."), "{prompt}");
        assert!(prompt.contains("`src.rs`"), "{prompt}");
        assert!(prompt.contains("`new_file.rs`"), "{prompt}");
        assert!(prompt.contains("git status") && prompt.contains("git diff"), "{prompt}");
        assert!(
            !prompt.contains("UNIQUE_DIFF_BODY_SHOULD_NOT_BE_INLINED"),
            "handoff prompt must index files rather than inlining full diff"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn compute_tokens_segments_across_agy_sessions_and_preserves_reply_delta() {
        let base = std::env::temp_dir().join(format!(
            "delegate-tokens-seg-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let parent = base.join("run-parent");
        let child = base.join("run-child");
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir_all(&child).unwrap();
        write_json(parent.join("summary.json"), &json!({"session": "conv-1"})).unwrap();
        write(
            parent.join("events.jsonl"),
            format!(
                "{}\n",
                json!({"e":"turn","provider":"agy","usage":{"input":100,"output":20,"cacheRead":1000}})
            ),
        )
        .unwrap();

        // Child continues parent's conv-1 (2 cumulative turns), then hands off to fresh conv-2 (1 turn).
        let evs = vec![
            json!({"e":"session","id":"conv-1","attempt":1}),
            json!({"e":"turn","provider":"agy","usage":{"input":120,"output":25,"cacheRead":1500}}),
            json!({"e":"turn","provider":"agy","usage":{"input":150,"output":35,"cacheRead":2000}}),
            json!({"e":"session","id":"conv-2","attempt":2}),
            json!({"e":"turn","provider":"agy","usage":{"input":60,"output":15,"cacheRead":500}}),
        ];
        let child_meta = json!({"model":"agy/gemini-4-neon","parent":"run-parent"});
        let (tok, delta) = compute_tokens_from_events(&child, &child_meta, &evs, "conv-2");
        // Total = last(conv-1) {150,35,2000} + last(conv-2) {60,15,500} = {210,50,2500}
        assert_eq!(tok, json!({"input": 210, "output": 50, "cacheRead": 2500}));
        // Delta = (last(conv-1) - parent(conv-1)) {50,15,1000} + last(conv-2) {60,15,500} = {110,30,1500}
        assert_eq!(
            delta,
            Some(json!({"input": 110, "output": 30, "cacheRead": 1500}))
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn escalate_sets_fresh_agy_session_and_clears_stale_account_and_switch() {
        let base = std::env::temp_dir().join(format!(
            "delegate-escalate-fresh-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state_root = base.join("state");
        let config_root = base.join("config");
        let run = base.join("run");
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&config_root).unwrap();
        fs::create_dir_all(&run).unwrap();
        let _state_guard = crate::common::override_test_state_dir(state_root);
        let _config_guard = crate::common::override_test_config_dir(config_root);
        let mut meta = json!({
            "model": "agy/gemini-4-neon",
            "agent": "agy",
            "tier": "scout",
            "mode": "read-only",
            "agyAccount": "acct-a",
            "agyAccountSwitch": {"kind": "auto", "from": "acct-b", "to": "acct-a", "reason": "old"},
            "tierCandidates": [
                {"model": "agy/gemini-4-neon", "name": "neon", "thinking": "high"},
                {"model": "agy/claude-opus-4-6-thinking", "name": "opus", "thinking": "high"}
            ],
            "tierCandidateIndex": 0
        });
        write_json(run.join("meta.json"), &meta).unwrap();

        let escalated = escalate(&mut meta, &run, "failed", false, &[], false).unwrap();
        assert!(escalated);
        assert_eq!(meta["freshAgySession"], json!(true));
        assert!(meta.get("agyAccount").is_none());
        assert!(meta.get("agyAccountSwitch").is_none());
        let disk = json(run.join("meta.json"));
        assert_eq!(disk["freshAgySession"], json!(true));
        assert!(disk.get("agyAccount").is_none());
        assert!(disk.get("agyAccountSwitch").is_none());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn continuation_strips_preferred_and_sticky_model_missing_fields() {
        let base = std::env::temp_dir().join(format!(
            "delegate-cont-strip-model-missing-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&base).unwrap();
        write(
            base.join("events.jsonl"),
            format!("{}\n", json!({"e":"session","id":"conv-mm-1"})),
        )
        .unwrap();
        let prompt_file = base.join("resume.md");
        write(&prompt_file, "continue\n").unwrap();
        let meta = json!({
            "model": "agy/gemini-4-neon",
            "freshAgySession": true,
            "preferredAgyAccount": "acct-b",
            "stickyModelMissing": {"from": "acct-a", "to": "acct-b", "model": "gemini-4-neon-high"}
        });
        let next = continuation_with_file(&meta, &base, &prompt_file).expect("continuation meta");
        assert!(next.get("freshAgySession").is_none());
        assert!(next.get("preferredAgyAccount").is_none());
        assert!(next.get("stickyModelMissing").is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn build_model_missing_fresh_prompt_uses_parent_chain_raw_brief() {
        let base = std::env::temp_dir().join(format!(
            "delegate-mm-fresh-prompt-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let root = base.join("20261129-010000-root");
        let child = base.join("20261129-010500-child");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&child).unwrap();
        write_json(root.join("meta.json"), &json!({"run": "20261129-010000-root"})).unwrap();
        write(root.join("raw-brief.md"), "ROOT-BRIEF-W287").unwrap();
        let child_meta = json!({
            "run": "20261129-010500-child",
            "parent": "20261129-010000-root",
            "dir": child
        });
        write_json(child.join("meta.json"), &child_meta).unwrap();
        write(child.join("prompt.md"), "FOLLOWUP-REPLY-W287\n").unwrap();

        let composed = build_model_missing_fresh_prompt(&child, &child_meta);
        assert!(composed.contains("ROOT-BRIEF-W287"), "{composed}");
        assert!(composed.contains("FOLLOWUP-REPLY-W287"), "{composed}");
        assert!(composed.contains("新会话"), "{composed}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn write_meta_preserving_caller_keeps_mid_run_adopted_caller_and_syncs_memory() {
        let base = std::env::temp_dir().join(format!(
            "delegate-sup-preserve-caller-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let run = base.join("20261130-010000-scouting-task");
        let wt = base.join("wt");
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&wt).unwrap();

        // Supervisor loaded stale in-memory `meta` belonging to old dead Claude session.
        let mut mem_meta = json!({
            "run": "20261130-010000-scouting-task",
            "phase": "scouting",
            "caller": "old-dead-claude",
            "callerSource": "CLAUDE_CODE_SESSION_ID",
            "workdir": wt.join("missing-subdir"),
            "worktree": { "path": wt },
        });
        write_json(run.join("meta.json"), &mem_meta).unwrap();

        // While supervisor is running, `delegate adopt` updates `caller` & `callerSource` on disk.
        let mut adopted_disk = json(run.join("meta.json"));
        adopted_disk["caller"] = json!("new-agy-conv-1");
        adopted_disk["callerSource"] = json!("ANTIGRAVITY_CONVERSATION_ID");
        write_json(run.join("meta.json"), &adopted_disk).unwrap();

        // Supervisor transitions phase and persists meta using helper.
        mem_meta["phase"] = json!("preparing");
        write_meta_preserving_caller(&run, &mut mem_meta).unwrap();

        // Both on-disk meta.json and in-memory `mem_meta` keep the adopted caller AND new phase!
        let disk_after = json(run.join("meta.json"));
        assert_eq!(s(&disk_after, "caller"), "new-agy-conv-1");
        assert_eq!(s(&disk_after, "callerSource"), "ANTIGRAVITY_CONVERSATION_ID");
        assert_eq!(s(&disk_after, "phase"), "preparing");
        assert_eq!(s(&mem_meta, "caller"), "new-agy-conv-1");
        assert_eq!(s(&mem_meta, "callerSource"), "ANTIGRAVITY_CONVERSATION_ID");

        // Subsequent supervisor helper (`ensure_worktree_workdir_exists`) also preserves a second adopt.
        let mut adopted_disk2 = json(run.join("meta.json"));
        adopted_disk2["caller"] = json!("new-agy-conv-2");
        adopted_disk2["callerSource"] = json!("DELEGATE_CALLER");
        write_json(run.join("meta.json"), &adopted_disk2).unwrap();

        ensure_worktree_workdir_exists(&run, &mut mem_meta).unwrap();
        let disk_after2 = json(run.join("meta.json"));
        assert_eq!(s(&disk_after2, "caller"), "new-agy-conv-2");
        assert_eq!(s(&disk_after2, "callerSource"), "DELEGATE_CALLER");
        assert_eq!(s(&disk_after2, "workdir"), wt.to_string_lossy());
        assert_eq!(s(&mem_meta, "caller"), "new-agy-conv-2");

        // Same caller with updated callerSource on disk is preserved too.
        let mut disk_src_change = json(run.join("meta.json"));
        disk_src_change["callerSource"] = json!("ANTIGRAVITY_CONVERSATION_ID");
        write_json(run.join("meta.json"), &disk_src_change).unwrap();
        mem_meta["phase"] = json!("running");
        write_meta_preserving_caller(&run, &mut mem_meta).unwrap();
        assert_eq!(
            s(&json(run.join("meta.json")), "callerSource"),
            "ANTIGRAVITY_CONVERSATION_ID"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn settle_shared_map_wait_adopts_without_consuming_scout_and_fails_closed_on_error() {
        let base = std::env::temp_dir().join(format!(
            "delegate-shared-map-wait-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();

        // Case 1: shared scout succeeds -> writer adopts map, does NOT consume scout, classified as reused-map.
        let scout_ok = base.join("20261130-130000-scout-shared");
        let writer_ok = base.join("20261130-130005-writer-1");
        fs::create_dir_all(&scout_ok).unwrap();
        fs::create_dir_all(&writer_ok).unwrap();
        write_json(
            scout_ok.join("meta.json"),
            &json!({
                "run": "20261130-130000-scout-shared",
                "mode": "read-only",
                "tier": "scout",
                "workdir": repo,
                "base": {"head": "abc1234567890"},
            }),
        )
        .unwrap();
        write(scout_ok.join("result.md"), "请改 `src/lib.rs` 第 10 行。\n").unwrap();
        write(scout_ok.join("exit_code"), "0\n").unwrap();
        write_json(scout_ok.join("summary.json"), &json!({"state": "answered"})).unwrap();

        let mut w_meta = json!({
            "run": "20261130-130005-writer-1",
            "mode": "write",
            "tier": "write",
            "workdir": repo,
            "mapSource": "20261130-130000-scout-shared",
            "scoutRun": "20261130-130000-scout-shared",
            "scoutRunDir": scout_ok,
            "scout": {
                "run": "20261130-130000-scout-shared",
                "status": "waiting",
                "reused": true,
                "mapSource": "20261130-130000-scout-shared",
                "mapSourceKind": "run",
            },
        });
        write_json(writer_ok.join("meta.json"), &w_meta).unwrap();
        touch(writer_ok.join(".scouting"));

        let note = settle_shared_map_wait(
            &writer_ok,
            &mut w_meta,
            &scout_ok,
            "20261130-130000-scout-shared",
            &repo,
            epoch(),
        )
        .unwrap()
        .expect("expected adopted note");
        assert!(note.contains("src/lib.rs"), "{note}");
        assert!(read(writer_ok.join("scout-map.md")).contains("src/lib.rs"));
        assert_eq!(s(&w_meta, "mapSource"), "20261130-130000-scout-shared");
        assert_eq!(s(&w_meta, "mapBaseCommit"), "abc1234567890");
        assert_eq!(s(&w_meta["scout"], "status"), "accepted");
        assert!(b(&w_meta["scout"], "reused"));
        // Shared scout must NOT be marked consumed or delivered.
        assert!(!scout_ok.join(".delivered").exists());
        let scout_meta_after = json(scout_ok.join("meta.json"));
        assert!(s(&scout_meta_after, "repliedAt").is_empty());
        assert!(s(&scout_meta_after, "scoutAdoptedBy").is_empty());

        // Verify `usage --by scout` sees this writer as `reused-map`.
        write_json(writer_ok.join("meta.json"), &w_meta).unwrap();
        let mut w_sum = json!({"state": "delivered"});
        apply_scout_summary(&w_meta, &mut w_sum);
        write_json(writer_ok.join("summary.json"), &w_sum).unwrap();
        assert_eq!(s(&w_sum, "mapSource"), "20261130-130000-scout-shared");
        assert!(b(&w_sum["scout"], "reused"));

        // Case 2: shared scout fails / stops / policyRefused / empty -> fail-closed per P7.
        for (tag, scout_state, result_body, sum_doc, expected_err) in [
            ("failed", "failed", "", json!({"state": "failed"}), "未正常完成（状态：failed）"),
            ("stopped", "stopped", "", json!({"state": "stopped"}), "未正常完成（状态：stopped）"),
            ("empty", "answered", "   \n", json!({"state": "answered"}), "result.md 为空"),
            (
                "policy",
                "answered",
                "some text",
                json!({"state": "answered", "policyRefused": true}),
                "内容策略拦截",
            ),
        ] {
            let s_dir = base.join(format!("scout-{tag}"));
            let w_dir = base.join(format!("writer-{tag}"));
            fs::create_dir_all(&s_dir).unwrap();
            fs::create_dir_all(&w_dir).unwrap();
            let sid = format!("20261130-130100-scout-{tag}");
            write_json(
                s_dir.join("meta.json"),
                &json!({"run": sid, "mode": "read-only", "tier": "scout"}),
            )
            .unwrap();
            if !result_body.is_empty() {
                write(s_dir.join("result.md"), result_body).unwrap();
            }
            write(s_dir.join("exit_code"), if scout_state == "answered" { "0\n" } else { "1\n" })
                .unwrap();
            write_json(s_dir.join("summary.json"), &sum_doc).unwrap();

            let mut wm = json!({
                "run": format!("20261130-130105-writer-{tag}"),
                "mode": "write",
                "tier": "write",
                "workdir": repo,
                "mapSource": sid,
                "scoutRun": sid,
                "scoutRunDir": s_dir,
            });
            write_json(w_dir.join("meta.json"), &wm).unwrap();
            touch(w_dir.join(".scouting"));

            let res = settle_shared_map_wait(&w_dir, &mut wm, &s_dir, &sid, &repo, epoch()).unwrap();
            assert!(res.is_none(), "case {tag} must fail-closed");
            assert!(!w_dir.join(".scouting").exists(), "case {tag} must remove .scouting");
            assert_eq!(read(w_dir.join("exit_code")).trim(), "1");
            let wsum = json(w_dir.join("summary.json"));
            assert_eq!(s(&wsum, "state"), "failed");
            assert!(
                s(&wsum, "error").contains(expected_err),
                "case {tag} unexpected error: {}",
                s(&wsum, "error")
            );
            assert!(!s_dir.join(".delivered").exists(), "case {tag} must not touch shared scout");
        }

        let _ = fs::remove_dir_all(&base);
    }

    fn seed_test_agy_account(config_root: &Path, state_root: &Path) {
        let acct_root = config_root.join("agy-accounts");
        let slot_dir = acct_root.join("acct-a");
        fs::create_dir_all(&slot_dir).unwrap();
        write_json(
            acct_root.join("accounts.json"),
            &json!({
                "version": 1,
                "active": "acct-a",
                "mode": "fixed",
                "accounts": {
                    "acct-a": {
                        "email": "test@example.com",
                        "addedAt": "2026-12-01T00:00:00Z",
                        "loginGen": 1
                    }
                }
            }),
        )
        .unwrap();
        write(
            slot_dir.join("oauth_creds.json"),
            r#"{"access_token":"tok","refresh_token":"ref","expiry_date":4102444800000}"#,
        )
        .unwrap();
        write_json(
            state_root.join("agy-quota.json"),
            &json!({
                "version": 1,
                "accounts": {
                    "acct-a": {
                        "modelCatalog": [
                            {"id": "gemini-4-neon-high", "name": "Gemini 4 Neon (High)"}
                        ],
                        "modelCatalogUpdatedEpoch": epoch() as i64
                    }
                }
            }),
        )
        .unwrap();
    }

    fn write_exec_script(path: &Path, body: &str) {
        use std::os::unix::fs::PermissionsExt;
        write(path, body).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn agy_404_auto_retry_recovers_once_preserves_worktree_and_records_trace() {
        let base = std::env::temp_dir().join(format!(
            "delegate-agy-404-recover-once-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state_root = base.join("state");
        let config_root = base.join("config");
        let run = base.join("run");
        let wt = base.join("wt");
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&config_root).unwrap();
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&wt).unwrap();
        let _state_guard = crate::common::override_test_state_dir(state_root.clone());
        let _config_guard = crate::common::override_test_config_dir(config_root.clone());
        seed_test_agy_account(&config_root, &state_root);

        // Pre-existing uncommitted edit in worktree must survive intact across 404 auto-retry.
        write(wt.join("wip.txt"), "keep-me-uncommitted\n").unwrap();
        write(run.join("prompt.md"), "ORIGINAL_TASK_CONTEXT_404\n").unwrap();

        let count_file = base.join("calls.txt");
        let args_log = base.join("args.log");
        let stdin_log = base.join("stdin.log");
        let mock_bin = base.join("mock-agy.sh");
        write_exec_script(
            &mock_bin,
            &format!(
                "#!/bin/sh\n\
                 n=0\n\
                 [ -f '{cnt}' ] && n=$(cat '{cnt}')\n\
                 n=$((n + 1))\n\
                 printf '%s' \"$n\" > '{cnt}'\n\
                 printf 'CALL=%s ARGS=%s\\n' \"$n\" \"$*\" >> '{alog}'\n\
                 IFS= read -r first_line || true\n\
                 printf 'CALL=%s STDIN=%s\\n' \"$n\" \"$first_line\" >> '{slog}'\n\
                 if [ \"$n\" -eq 1 ]; then\n\
                   printf '%s\\n' '{{\"event\":\"init\",\"conversation_id\":\"conv-404-old\"}}'\n\
                   printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"conv-404-old\",\"status\":\"ERROR\",\"error\":\"AGY_ERROR: {{\\\"short_error\\\":\\\"NOT_FOUND (code 404): Requested entity was not found.\\\",\\\"status\\\":\\\"NOT_FOUND\\\",\\\"error_code\\\":404,\\\"code_kind\\\":\\\"http\\\",\\\"retryable\\\":false}}\",\"response\":\"\"}}}}'\n\
                   exit 1\n\
                 fi\n\
                 printf '%s\\n' '{{\"event\":\"init\",\"conversation_id\":\"conv-404-fresh\"}}'\n\
                 printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"conv-404-fresh\",\"status\":\"SUCCESS\",\"response\":\"Recovered cleanly after 404.\\n\",\"usage\":{{\"input_tokens\":10,\"output_tokens\":5}}}}}}'\n\
                 exit 0\n",
                cnt = count_file.display(),
                alog = args_log.display(),
                slog = stdin_log.display(),
            ),
        );

        let mut meta = json!({
            "run": "20261202-030000-agy-404-once",
            "dir": run,
            "repo": wt,
            "workdir": wt,
            "mode": "write",
            "agent": "agy",
            "model": "agy/gemini-4-neon",
            "thinking": "high",
            "fork": "conv-404-parent",
            "agentBin": mock_bin,
            "noAppend": true,
            "agyAccountSwitch": {"kind": "auto", "from": "acct-b", "to": "acct-a", "reason": "initial auto"},
            "timeoutSeconds": 30,
        });
        write_json(run.join("meta.json"), &meta).unwrap();

        let holder = Arc::new(AtomicI32::new(0));
        let grace = Arc::new(Mutex::new(None));
        let first = attempts_from(&meta, &run, 1, holder.clone(), grace.clone());
        assert_eq!(first.0, "failed");
        assert_eq!(first.2, 1);

        let (v, ans, att) =
            try_agy_404_auto_retry(&mut meta, &run, first, None, holder, grace);
        assert_eq!(
            v,
            "ok",
            "first 404 should auto-recover once; stderr={} events={}",
            read(run.join("stderr.log")),
            read(run.join("events.jsonl"))
        );
        assert!(ans.contains("Recovered cleanly after 404"), "{ans}");
        assert_eq!(att, 2);
        assert_eq!(read(&count_file).trim(), "2");

        // Uncommitted worktree file must be untouched.
        assert_eq!(read(wt.join("wip.txt")), "keep-me-uncommitted\n");

        // Call 1 must have carried `--conversation conv-404-parent`; Call 2 (404 auto-retry)
        // must open a fresh session without `--conversation` or any old session id, and carry
        // original task context followed by the 404 continuation hint.
        let args_txt = read(&args_log);
        let call1_args = args_txt
            .lines()
            .find(|l| l.starts_with("CALL=1 "))
            .expect("call 1 args");
        assert!(
            call1_args.contains("--conversation conv-404-parent"),
            "initial sticky call must pass --conversation: {call1_args}"
        );
        let call2_args = args_txt
            .lines()
            .find(|l| l.starts_with("CALL=2 "))
            .expect("call 2 args");
        assert!(
            !call2_args.contains("--conversation"),
            "404 retry must open fresh session without --conversation: {call2_args}"
        );
        assert!(
            !call2_args.contains("conv-404-parent") && !call2_args.contains("conv-404-old"),
            "404 retry must not reuse old session id: {call2_args}"
        );
        let retry_prompt = read(run.join("agy-404-retry-prompt.md"));
        let orig_pos = retry_prompt
            .find("ORIGINAL_TASK_CONTEXT_404")
            .expect("original task in retry prompt");
        let hint_pos = retry_prompt
            .find("git status")
            .expect("git status hint in retry prompt");
        assert!(orig_pos < hint_pos, "404 continuation hint must follow original task context");
        assert!(retry_prompt.contains("git diff"), "{retry_prompt}");
        assert!(retry_prompt.contains("404"), "{retry_prompt}");

        // Meta persistence & preserved prior switch.
        assert!(b(&meta, "agy404AutoRecovered"));
        let disk_meta = json(run.join("meta.json"));
        assert!(b(&disk_meta, "agy404AutoRecovered"));
        assert_eq!(disk_meta["agy404AutoRecovery"]["attempt"], json!(1));
        assert_eq!(disk_meta["agy404AutoRecovery"]["nextAttempt"], json!(2));
        assert_eq!(s(&disk_meta["agyAccountSwitch"], "kind"), "auto");

        // Diagnostic event logged in run/events.jsonl and global state/events.jsonl.
        let run_evs = crate::runs::events(&run);
        let retry_ev = run_evs
            .iter()
            .find(|e| s(e, "e") == "agy_404_auto_retry")
            .expect("agy_404_auto_retry in run events.jsonl");
        assert_eq!(retry_ev["attempt"], json!(1));
        assert_eq!(retry_ev["nextAttempt"], json!(2));
        let global_evs = read(state_root.join("events.jsonl"));
        assert!(global_evs.contains("agy_404_auto_retry"), "{global_evs}");

        // Status exposes the recovery trace.
        let st = crate::runs::status(&run);
        assert!(b(&st, "agy404AutoRecovered"));
        assert_eq!(st["agy404AutoRecovery"]["nextAttempt"], json!(2));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn agy_404_auto_retry_stops_after_second_404_without_looping() {
        let base = std::env::temp_dir().join(format!(
            "delegate-agy-404-second-fail-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state_root = base.join("state");
        let config_root = base.join("config");
        let run = base.join("run");
        let wt = base.join("wt");
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&config_root).unwrap();
        fs::create_dir_all(&run).unwrap();
        fs::create_dir_all(&wt).unwrap();
        let _state_guard = crate::common::override_test_state_dir(state_root.clone());
        let _config_guard = crate::common::override_test_config_dir(config_root.clone());
        seed_test_agy_account(&config_root, &state_root);

        write(run.join("prompt.md"), "TASK_ALWAYS_404\n").unwrap();
        let count_file = base.join("calls.txt");
        let mock_bin = base.join("mock-agy-always-404.sh");
        write_exec_script(
            &mock_bin,
            &format!(
                "#!/bin/sh\n\
                 n=0\n\
                 [ -f '{cnt}' ] && n=$(cat '{cnt}')\n\
                 n=$((n + 1))\n\
                 printf '%s' \"$n\" > '{cnt}'\n\
                 printf '%s\\n' '{{\"event\":\"init\",\"conversation_id\":\"conv-404-'\"$n\"'\"}}'\n\
                 printf '%s\\n' '{{\"event\":\"result\",\"result\":{{\"conversation_id\":\"conv-404-'\"$n\"'\",\"status\":\"ERROR\",\"error\":\"AGY_ERROR: {{\\\"short_error\\\":\\\"NOT_FOUND (code 404): Requested entity was not found.\\\",\\\"status\\\":\\\"NOT_FOUND\\\",\\\"error_code\\\":404,\\\"code_kind\\\":\\\"http\\\",\\\"retryable\\\":false}}\",\"response\":\"\"}}}}'\n\
                 exit 1\n",
                cnt = count_file.display(),
            ),
        );

        let mut meta = json!({
            "run": "20261202-030100-agy-404-twice",
            "dir": run,
            "repo": wt,
            "workdir": wt,
            "mode": "write",
            "agent": "agy",
            "model": "agy/gemini-4-neon",
            "thinking": "high",
            "agentBin": mock_bin,
            "noAppend": true,
            "timeoutSeconds": 30,
        });
        write_json(run.join("meta.json"), &meta).unwrap();

        let holder = Arc::new(AtomicI32::new(0));
        let grace = Arc::new(Mutex::new(None));
        let first = attempts_from(&meta, &run, 1, holder.clone(), grace.clone());
        assert_eq!(first.0, "failed");

        let (v, _ans, att) =
            try_agy_404_auto_retry(&mut meta, &run, first, None, holder.clone(), grace.clone());
        assert_eq!(v, "failed", "second 404 must fail directly");
        assert_eq!(att, 2);
        assert_eq!(read(&count_file).trim(), "2", "must execute at most 1 auto-retry");
        assert!(b(&meta, "agy404AutoRecovered"));

        // Even if called again later in the same run lifecycle (e.g. rework round), 0 extra retries.
        let (v2, _ans2, att2) =
            try_agy_404_auto_retry(&mut meta, &run, (v, String::new(), att), None, holder, grace);
        assert_eq!(v2, "failed");
        assert_eq!(att2, 2);
        assert_eq!(read(&count_file).trim(), "2");

        let retry_events = crate::runs::events(&run)
            .into_iter()
            .filter(|e| s(e, "e") == "agy_404_auto_retry")
            .count();
        assert_eq!(retry_events, 1);

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn agy_404_auto_retry_never_triggers_on_401_403_429_non_404_timeout_or_non_agy() {
        let base = std::env::temp_dir().join(format!(
            "delegate-agy-404-exclusions-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state_root = base.join("state");
        let config_root = base.join("config");
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&config_root).unwrap();
        let _state_guard = crate::common::override_test_state_dir(state_root.clone());
        let _config_guard = crate::common::override_test_config_dir(config_root.clone());
        seed_test_agy_account(&config_root, &state_root);

        let cases = [
            (
                "401-auth",
                "agy",
                "agy/gemini-4-neon",
                "failed",
                false,
                r#"AGY_ERROR: {"short_error":"UNAUTHENTICATED (code 401): Expected OAuth 2 access token","status":"UNAUTHENTICATED","error_code":401}"#,
            ),
            (
                "403-forbidden",
                "agy",
                "agy/gemini-4-neon",
                "failed",
                false,
                r#"AGY_ERROR: {"short_error":"PERMISSION_DENIED (code 403): Forbidden","status":"PERMISSION_DENIED","error_code":403}"#,
            ),
            (
                "429-quota",
                "agy",
                "agy/gemini-4-neon",
                "failed",
                false,
                r#"AGY_ERROR: {"short_error":"RESOURCE_EXHAUSTED (code 429): Individual quota reached.","status":"RESOURCE_EXHAUSTED","error_code":429}"#,
            ),
            (
                "generic-404-text",
                "agy",
                "agy/gemini-4-neon",
                "failed",
                false,
                "HTTP 404 Not Found: endpoint missing",
            ),
            (
                "model-not-found",
                "agy",
                "agy/gemini-4-neon",
                "failed",
                false,
                r#"AGY_ERROR: {"short_error":"NOT_FOUND (code 404): Model not found","status":"NOT_FOUND","error_code":404}"#,
            ),
            (
                "timeout-verdict",
                "agy",
                "agy/gemini-4-neon",
                "timeout",
                false,
                r#"AGY_ERROR: {"short_error":"NOT_FOUND (code 404): Requested entity was not found.","status":"NOT_FOUND","error_code":404}"#,
            ),
            (
                "non-agy-pi",
                "pi",
                "openai/gpt-5",
                "failed",
                false,
                r#"AGY_ERROR: {"short_error":"NOT_FOUND (code 404): Requested entity was not found.","status":"NOT_FOUND","error_code":404}"#,
            ),
            (
                "reviewer",
                "agy",
                "agy/gemini-4-neon",
                "failed",
                true,
                r#"AGY_ERROR: {"short_error":"NOT_FOUND (code 404): Requested entity was not found.","status":"NOT_FOUND","error_code":404}"#,
            ),
        ];

        for (tag, agent, model, verdict, is_reviewer, err_detail) in cases {
            let run = base.join(format!("run-{tag}"));
            let wt = base.join(format!("wt-{tag}"));
            fs::create_dir_all(&run).unwrap();
            fs::create_dir_all(&wt).unwrap();
            write(run.join("prompt.md"), "DO_NOT_RETRY\n").unwrap();
            write(
                run.join("events.jsonl"),
                format!(
                    "{}\n",
                    json!({"e": "turn_error", "attempt": 1, "detail": err_detail})
                ),
            )
            .unwrap();

            let count_file = base.join(format!("calls-{tag}.txt"));
            let mock_bin = base.join(format!("mock-{tag}.sh"));
            write_exec_script(
                &mock_bin,
                &format!(
                    "#!/bin/sh\necho 1 > '{}'\nexit 0\n",
                    count_file.display()
                ),
            );

            let mut meta = json!({
                "run": format!("20261202-030200-{tag}"),
                "dir": run,
                "repo": wt,
                "workdir": wt,
                "mode": "write",
                "agent": agent,
                "model": model,
                "agentBin": mock_bin,
                "isReviewer": is_reviewer,
                "noAppend": true,
            });
            write_json(run.join("meta.json"), &meta).unwrap();

            let holder = Arc::new(AtomicI32::new(0));
            let grace = Arc::new(Mutex::new(None));
            let (v, _a, att) = try_agy_404_auto_retry(
                &mut meta,
                &run,
                (verdict.into(), String::new(), 1),
                None,
                holder,
                grace,
            );
            assert_eq!(v, verdict, "case {tag} must keep original verdict");
            assert_eq!(att, 1, "case {tag} must not increment attempts");
            assert!(!count_file.exists(), "case {tag} must never invoke mock_bin");
            assert!(!b(&meta, "agy404AutoRecovered"), "case {tag} must not set agy404AutoRecovered");
            assert!(
                !crate::runs::events(&run)
                    .iter()
                    .any(|e| s(e, "e") == "agy_404_auto_retry"),
                "case {tag} must not emit agy_404_auto_retry"
            );
        }

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn decide_review_rework_plan_covers_hot_cold_pinned_and_non_agy() {
        // Non-agy (Pi) always stays on legacy same-session continuation.
        let pi = decide_review_rework_plan(false, false, true, 500.0, 2);
        assert!(!pi.escalate && !pi.fresh_compact && pi.reason == "non_agy");

        // agy REWORK with escalation target in hot cache: escalate + fresh compact (P18 cache miss).
        let hot_esc = decide_review_rework_plan(true, false, true, 90.0, 1);
        assert!(hot_esc.escalate && hot_esc.fresh_compact);
        assert_eq!(hot_esc.reason, "rework_escalate");

        // agy REWORK with escalation target in cold cache (>300s): escalate + fresh compact.
        let cold_esc = decide_review_rework_plan(true, false, true, 360.0, 1);
        assert!(cold_esc.escalate && cold_esc.fresh_compact);
        assert_eq!(cold_esc.reason, "rework_cold_cache_escalate");

        // agy pinned (--model) in hot cache: never override pinned model, keep same session.
        let pinned_hot = decide_review_rework_plan(true, true, true, 120.0, 1);
        assert!(!pinned_hot.escalate && !pinned_hot.fresh_compact);
        assert_eq!(pinned_hot.reason, "same_session");

        // agy pinned (--model) in cold cache (>300s): keep pinned model, reopen compact fresh session.
        let pinned_cold = decide_review_rework_plan(true, true, true, 305.0, 1);
        assert!(!pinned_cold.escalate && pinned_cold.fresh_compact);
        assert_eq!(pinned_cold.reason, "cold_cache_compact");

        // No higher target at exact 300s boundary: still same session.
        let at_300 = decide_review_rework_plan(true, false, false, 300.0, 1);
        assert!(!at_300.escalate && !at_300.fresh_compact);
        assert_eq!(at_300.reason, "same_session");

        // No higher target past 300s: cold cache compact reopen.
        let past_300 = decide_review_rework_plan(true, false, false, 301.0, 1);
        assert!(!past_300.escalate && past_300.fresh_compact);
        assert_eq!(past_300.reason, "cold_cache_compact");
    }

    #[test]
    fn decide_reply_rework_plan_covers_accept_hot_stay_repeat_and_cold_cache() {
        // First accept failure (<240s hot cache): stay on same tier & same session.
        let hot_stay =
            decide_reply_rework_plan(true, true, false, false, false, true, "rejected", 0, 120.0);
        assert!(!hot_stay.escalate && !hot_stay.fresh_compact);
        assert_eq!(hot_stay.reason, "accept_hot_stay");

        // Repeat failure (prior_reworks >= 1) even in hot cache: escalate + fresh compact.
        let repeat =
            decide_reply_rework_plan(true, true, false, false, false, true, "rejected", 1, 60.0);
        assert!(repeat.escalate && repeat.fresh_compact);
        assert_eq!(repeat.reason, "reply_repeat_failure_escalate");

        // First accept failure past 300s cold cache: escalate + fresh compact.
        let cold_rej =
            decide_reply_rework_plan(true, true, false, false, false, true, "rejected", 0, 360.0);
        assert!(cold_rej.escalate && cold_rej.fresh_compact);
        assert_eq!(cold_rej.reason, "reply_cold_cache_escalate");

        // Pinned model past 300s cold cache: do not escalate, still reopen compact fresh session.
        let pinned_cold =
            decide_reply_rework_plan(true, true, false, false, true, true, "rejected", 0, 360.0);
        assert!(!pinned_cold.escalate && pinned_cold.fresh_compact);
        assert_eq!(pinned_cold.reason, "reply_cold_cache_compact");

        // Non-agy / read-only / explicit switching / already fresh: skip.
        assert_eq!(
            decide_reply_rework_plan(false, true, false, false, false, true, "rejected", 2, 500.0)
                .reason,
            "skip"
        );
        assert_eq!(
            decide_reply_rework_plan(true, false, false, false, false, true, "rejected", 2, 500.0)
                .reason,
            "skip"
        );
        assert_eq!(
            decide_reply_rework_plan(true, true, true, false, false, true, "rejected", 2, 500.0)
                .reason,
            "skip"
        );
        assert_eq!(
            decide_reply_rework_plan(true, true, false, true, false, true, "rejected", 2, 500.0)
                .reason,
            "skip"
        );
    }

    #[test]
    fn resolve_rework_escalation_spec_covers_rework_model_roles_auto_escalate_and_no_downgrade() {
        let cfg = json!({
            "models": {
                "worker-med": {
                    "model": "agy/demo-worker",
                    "thinking": "medium",
                    "cost": "main"
                },
                "worker-high": {
                    "model": "agy/demo-worker",
                    "thinking": "high",
                    "cost": "main",
                    "autoEscalate": true
                },
                "worker-xhigh": {
                    "model": "agy/demo-worker",
                    "thinking": "xhigh",
                    "cost": "main",
                    "autoEscalate": true
                },
                "lite": {
                    "model": "agy/demo-lite",
                    "thinking": "high",
                    "cost": "low"
                },
                "flagship": {
                    "model": "agy/demo-flagship",
                    "thinking": "high",
                    "cost": "high"
                },
                "expensive-denied": {
                    "model": "acme/zephyr-pro",
                    "thinking": "high",
                    "cost": "high",
                    "autoEscalate": false
                },
                "expensive-unset": {
                    "model": "acme/zephyr-pro",
                    "thinking": "high",
                    "cost": "main"
                },
                "zephyr-ok": {
                    "model": "acme/zephyr-pro",
                    "thinking": "high",
                    "cost": "main",
                    "autoEscalate": true
                },
                "zephyr-high-budget": {
                    "model": "acme/zephyr-max",
                    "thinking": "high",
                    "cost": "high",
                    "autoEscalate": true
                },
                "untagged": {
                    "model": "agy/demo-untagged",
                    "thinking": "medium"
                }
            },
            "roles": {
                "rework-pool": {
                    "candidates": ["worker-med", "expensive-denied", "expensive-unset", "zephyr-ok"],
                    "maxCost": "main"
                },
                "rework-high-no-budget": {
                    "candidates": ["zephyr-high-budget"]
                },
                "rework-high-budget": {
                    "candidates": ["zephyr-high-budget"],
                    "maxCost": "high"
                }
            },
            "classModels": {
                "build": "worker-med",
                "hard": "worker-high",
                "design": "expensive-denied"
            }
        });

        // 1. Explicit `review.reworkModel: {"role": "rework-pool"}` excludes current alias
        //    `worker-med`, skips `autoEscalate: false` / omitted `None`, and selects `zephyr-ok`.
        let mut cfg_rework_role = cfg.clone();
        cfg_rework_role["review"] = json!({"reworkModel": {"role": "rework-pool"}});
        let role_spec =
            resolve_rework_escalation_spec(&cfg_rework_role, "agy/demo-worker", "medium", &[])
                .expect("role rework-pool should escalate to zephyr-ok");
        assert_eq!(role_spec.model_name, "zephyr-ok");
        assert_eq!(role_spec.model, "acme/zephyr-pro");
        assert_eq!(role_spec.thinking.as_deref(), Some("high"));

        // 2. Rework escalation NEVER selects back the currently failing model/alias (`exclude_aliases`).
        let repeat_err = resolve_rework_escalation_decision(
            &cfg_rework_role,
            "acme/zephyr-pro",
            "high",
            &[],
        )
        .expect_err("must not re-select the same failing model acme/zephyr-pro");
        assert_eq!(repeat_err.code, "no_eligible_candidate");

        // 3. Explicit `review.reworkModel` with `autoEscalate: false` or omitted `None` fails
        //    closed with a clear migration hint (never bypasses to `classModels.hard`).
        let mut cfg_rework_denied = cfg.clone();
        cfg_rework_denied["review"] = json!({"reworkModel": "expensive-unset"});
        let denied_err = resolve_rework_escalation_decision(
            &cfg_rework_denied,
            "agy/demo-worker",
            "medium",
            &[],
        )
        .expect_err("autoEscalate=None must be rejected for rework escalation");
        assert_eq!(denied_err.code, "auto_escalate_denied");
        assert!(denied_err.reason.contains("autoEscalate"));

        // 4. `cost: "high"` with `autoEscalate: true` requires explicit `maxCost: "high"` budget.
        let mut cfg_high_no_budget = cfg.clone();
        cfg_high_no_budget["review"] = json!({"reworkModel": {"role": "rework-high-no-budget"}});
        let budget_err = resolve_rework_escalation_decision(
            &cfg_high_no_budget,
            "agy/demo-worker",
            "medium",
            &[],
        )
        .expect_err("cost=high without maxCost=high must be rejected");
        assert_eq!(budget_err.code, "auto_escalate_denied");
        assert!(budget_err.reason.contains("maxCost"));

        let mut cfg_high_budget = cfg.clone();
        cfg_high_budget["review"] = json!({"reworkModel": {"role": "rework-high-budget"}});
        let budget_ok =
            resolve_rework_escalation_spec(&cfg_high_budget, "agy/demo-worker", "medium", &[])
                .expect("cost=high with autoEscalate=true and maxCost=high should pass");
        assert_eq!(budget_ok.model_name, "zephyr-high-budget");
        assert_eq!(budget_ok.model, "acme/zephyr-max");

        // 5. Legacy `classModels.hard` (when `review.reworkModel` unset) hits directly when
        //    authorized (`autoEscalate: true`, `medium -> high` on same base model).
        let spec = resolve_rework_escalation_spec(&cfg, "agy/demo-worker", "medium", &[])
            .expect("should escalate worker-med -> worker-high via classModels.hard");
        assert_eq!(spec.model, "agy/demo-worker");
        assert_eq!(spec.model_name, "worker-high");
        assert_eq!(spec.thinking.as_deref(), Some("high"));
        assert_eq!(spec.agent, "agy");

        // 6. Without `review.reworkModel` or `classModels.hard`, falls back to scanning
        //    `config.models` for the smallest strictly higher thinking alias with `autoEscalate: true`
        //    on the same base model (`worker-high`, not `worker-xhigh`).
        let mut cfg_no_hard = cfg.clone();
        cfg_no_hard["classModels"] = json!({"build": "worker-med"});
        let fallback_spec =
            resolve_rework_escalation_spec(&cfg_no_hard, "agy/demo-worker", "medium", &[])
                .expect("should fall back to config.models same-base higher thinking");
        assert_eq!(fallback_spec.model_name, "worker-high");
        assert_eq!(fallback_spec.thinking.as_deref(), Some("high"));

        // 7. When `classModels.hard` points to an `autoEscalate: false` model, reject it and fall
        //    back to `config.models` same-base higher thinking (`worker-high`).
        let mut cfg_denied_hard = cfg.clone();
        cfg_denied_hard["classModels"]["hard"] = json!("expensive-denied");
        let after_denied =
            resolve_rework_escalation_spec(&cfg_denied_hard, "agy/demo-worker", "medium", &[])
                .expect("should reject autoEscalate=false hard and fall back to worker-high");
        assert_eq!(after_denied.model_name, "worker-high");
        assert_eq!(after_denied.model, "agy/demo-worker");

        // 8. Current model has higher `cost` (`high`) than `classModels.hard` (`main`): NEVER downgrade.
        assert!(
            resolve_rework_escalation_spec(&cfg, "agy/demo-flagship", "high", &[]).is_none(),
            "high-cost model must never be downgraded to main-cost classModels.hard"
        );
        // Same no-downgrade protection applies even with explicit `review.reworkModel`.
        assert!(
            resolve_rework_escalation_spec(&cfg_rework_role, "agy/demo-flagship", "high", &[])
                .is_none(),
            "high-cost model must never be downgraded to main-cost review.reworkModel"
        );

        // 9. Cross-model true escalation (`low` -> `main`): allowed.
        let low_to_main = resolve_rework_escalation_spec(&cfg, "agy/demo-lite", "high", &[])
            .expect("low-cost model should escalate to main-cost classModels.hard");
        assert_eq!(low_to_main.model_name, "worker-high");
        assert_eq!(low_to_main.model, "agy/demo-worker");

        // 10. Current model has no `cost` metadata: refuse unproven cross-model switch via legacy
        //     `classModels.hard`.
        assert!(
            resolve_rework_escalation_spec(&cfg, "agy/demo-untagged", "medium", &[]).is_none(),
            "cross-model switch without provable cost upgrade must be rejected"
        );

        // 11. `active_rework_escalation_target` filters already-escalated, same-alias, and
        //     `autoEscalate: false` targets.
        let meta_med = json!({
            "model": "agy/demo-worker",
            "modelName": "worker-med",
            "thinking": "medium",
            "reworkEscalation": {
                "model": "agy/demo-worker",
                "modelName": "worker-high",
                "thinking": "high",
                "agent": "agy",
                "autoEscalate": true
            }
        });
        assert!(active_rework_escalation_target(&meta_med).is_some());

        let meta_already_high = json!({
            "model": "agy/demo-worker",
            "modelName": "worker-high",
            "thinking": "high",
            "reworkEscalation": {
                "model": "agy/demo-worker",
                "modelName": "worker-high",
                "thinking": "high",
                "agent": "agy",
                "autoEscalate": true
            }
        });
        assert!(active_rework_escalation_target(&meta_already_high).is_none());

        let meta_auto_escalate_false = json!({
            "model": "agy/demo-worker",
            "modelName": "worker-med",
            "thinking": "medium",
            "reworkEscalation": {
                "model": "acme/zephyr-pro",
                "modelName": "zephyr-denied",
                "thinking": "high",
                "agent": "agy",
                "autoEscalate": false
            }
        });
        assert!(active_rework_escalation_target(&meta_auto_escalate_false).is_none());
    }

    #[test]
    fn build_compact_rework_prompt_includes_round_result_diff_stat_and_verdict() {
        let base = std::env::temp_dir().join(format!(
            "rway-compact-rework-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let repo = base.join("repo");
        let run = base.join("run");
        fs::create_dir_all(repo.join("src")).unwrap();
        fs::create_dir_all(run.join("review")).unwrap();

        assert!(git(&repo, &["init", "-q"]).is_ok());
        assert!(git(&repo, &["config", "user.email", "test@example.com"]).is_ok());
        assert!(git(&repo, &["config", "user.name", "Test"]).is_ok());
        write(repo.join("src/lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
        assert!(git(&repo, &["add", "."]).is_ok());
        assert!(git(&repo, &["commit", "-q", "-m", "init"]).is_ok());

        // Make an uncommitted change so `git diff --stat HEAD` reports src/lib.rs.
        write(repo.join("src/lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();

        let brief_path = run.join("raw-brief.md");
        let r1_path = run.join("round-1-result.md");
        let verdict_path = run.join("review/round-1-verdict.md");
        write(&brief_path, "实现目标功能并补齐测试\n").unwrap();
        write(&r1_path, "第 1 轮已完成 src/lib.rs 基础修改。\n").unwrap();
        write(&verdict_path, "REWORK\n1. src/lib.rs 缺少边界处理\n").unwrap();

        let prompt = build_compact_rework_prompt(
            &run,
            &repo,
            Some(&r1_path),
            Some(&verdict_path),
            None,
            None,
            "审查返工自动升档",
        );

        assert!(prompt.contains("审查返工自动升档"), "{prompt}");
        assert!(prompt.contains(&brief_path.display().to_string()), "{prompt}");
        assert!(prompt.contains(&r1_path.display().to_string()), "{prompt}");
        assert!(prompt.contains("第 1 轮已完成 src/lib.rs 基础修改"), "{prompt}");
        assert!(prompt.contains("src/lib.rs"), "{prompt}");
        assert!(prompt.contains(&verdict_path.display().to_string()), "{prompt}");
        assert!(prompt.contains("src/lib.rs 缺少边界处理"), "{prompt}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn apply_rework_plan_sets_fresh_agy_session_and_clears_fork() {
        let base = std::env::temp_dir().join(format!(
            "rway-apply-rework-plan-test-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        let run = base.join("run");
        fs::create_dir_all(&run).unwrap();
        let prompt_file = run.join("review/round-1-rework-prompt.md");
        write(&prompt_file, "compact prompt\n").unwrap();

        let mut meta = json!({
            "run": "20261206-010000-demo",
            "model": "agy/demo-model",
            "modelName": "demo-med",
            "thinking": "medium",
            "agent": "agy",
            "fork": "conv-old-123",
            "agyAccount": "slot-1",
            "preferredAgyAccount": "slot-1",
        });
        write_json(run.join("meta.json"), &meta).unwrap();

        let target = json!({
            "model": "agy/demo-model",
            "modelName": "demo-high",
            "thinking": "high",
            "agent": "agy",
            "agentBin": "/usr/bin/agy",
            "agentVersion": "1.5.25",
        });
        let plan = ReworkPlan {
            escalate: true,
            fresh_compact: true,
            reason: "rework_escalate",
        };
        let next = apply_rework_plan_to_author_meta(
            &mut meta,
            &run,
            &plan,
            Some(&target),
            &prompt_file,
        )
        .unwrap()
        .expect("fresh compact meta");

        assert_eq!(next["model"], json!("agy/demo-model"));
        assert_eq!(next["modelName"], json!("demo-high"));
        assert_eq!(next["thinking"], json!("high"));
        assert_eq!(next["fork"], Value::Null);
        assert_eq!(next["freshAgySession"], json!(true));
        assert_eq!(next["agentPromptFile"], json!(prompt_file));
        assert!(next.get("agyAccount").is_none());
        assert!(next.get("preferredAgyAccount").is_none());
        assert_eq!(meta["escalatedFrom"], json!("agy/demo-model"));

        let disk = json(run.join("meta.json"));
        assert_eq!(disk["thinking"], json!("high"));
        assert_eq!(disk["modelName"], json!("demo-high"));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn failed_empty_turn_does_not_zero_cumulative_and_mixed_codex_to_pi_does_not_double_count() {
        let base = std::env::temp_dir().join(format!(
            "delegate-tokens-codex-pi-mix-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let parent = base.join("codex-parent");
        let child = base.join("codex-to-pi-child");
        fs::create_dir_all(&parent).unwrap();
        fs::create_dir_all(&child).unwrap();

        let sid = "01a26b84-8ddd-7eb0-bce8-331ebf2f4f2c";
        // Parent finished round 1 (21,227 total: 1211 in, 48 out, 19968 cacheRead) and then had a failed empty turn.
        write_json(
            parent.join("summary.json"),
            &json!({"session": sid, "tokens": {"input": 1211, "output": 48, "cacheRead": 19968}}),
        )
        .unwrap();
        write(
            parent.join("events.jsonl"),
            format!(
                "{}\n{}\n{}\n",
                json!({"e":"session","id":sid}),
                json!({"e":"turn","provider":"codex","usage":{"input":1211,"output":48,"cacheRead":19968}}),
                json!({"e":"turn","provider":"codex","stopReason":"error","usage":{}})
            ),
        )
        .unwrap();

        // Child continues the Codex session for two turns (21,227 -> 31,902), suffers a failed empty turn,
        // and then escalates to Pi (incremental usage: 500 in, 100 out, 200 cacheRead).
        // Final meta.model is Pi, which previously took the fast sum path and double-counted Codex.
        let child_meta = json!({
            "model": "anthropic/claude-sonnet-4",
            "agent": "pi",
            "parent": "codex-parent",
        });
        let evs = vec![
            json!({"e":"session","id":sid}),
            json!({"e":"turn","provider":"codex","usage":{"input":1211,"output":48,"cacheRead":19968}}),
            json!({"e":"turn","provider":"codex","usage":{"input":1253,"output":57,"cacheRead":30592}}),
            json!({"e":"turn","provider":"codex","stopReason":"error","usage":{}}),
            json!({"e":"session","id":"pi-sess-9"}),
            json!({"e":"turn","provider":"anthropic","usage":{"input":500,"output":100,"cacheRead":200}}),
        ];

        let (total, delta) = compute_tokens_from_events(&child, &child_meta, &evs, "pi-sess-9");
        // Total = Codex last non-zero {1253, 57, 30592} + Pi {500, 100, 200} = {1753, 157, 30792}.
        assert_eq!(
            total,
            json!({"input": 1753, "output": 157, "cacheRead": 30792})
        );
        // Delta = (Codex {1253, 57, 30592} - Parent {1211, 48, 19968}) + Pi {500, 100, 200}
        //       = {42, 9, 10624} + {500, 100, 200} = {542, 109, 10824}.
        assert_eq!(
            delta,
            Some(json!({"input": 542, "output": 109, "cacheRead": 10824}))
        );

        // Single-backend Codex with trailing empty failed turn preserves non-zero cumulative total.
        let codex_only_meta = json!({"model": "codex/gpt-6.3-astra", "agent": "codex"});
        let codex_evs = vec![
            json!({"e":"session","id":"thread-solo"}),
            json!({"e":"turn","provider":"codex","usage":{"input":1253,"output":57,"cacheRead":30592}}),
            json!({"e":"turn","provider":"codex","stopReason":"error","usage":{}}),
        ];
        let (solo_total, solo_delta) =
            compute_tokens_from_events(&child, &codex_only_meta, &codex_evs, "thread-solo");
        assert_eq!(
            solo_total,
            json!({"input": 1253, "output": 57, "cacheRead": 30592})
        );
        assert!(solo_delta.is_none());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn escalate_enforces_target_model_cap_queues_when_full_and_preserves_delivered_appends() {
        let base = std::env::temp_dir().join(format!(
            "delegate-escalate-cap-append-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state_root = base.join("state");
        let config_root = base.join("config");
        let run_holder = base.join("20261214-010000-holder");
        let run_escalating = base.join("20261214-010001-escalating");
        fs::create_dir_all(&state_root).unwrap();
        fs::create_dir_all(&config_root).unwrap();
        fs::create_dir_all(&run_holder).unwrap();
        fs::create_dir_all(&run_escalating).unwrap();
        let _state_guard = crate::common::override_test_state_dir(state_root.clone());
        let _config_guard = crate::common::override_test_config_dir(config_root.clone());

        // User config declares `opus` with `maxActive = 1` (rule list ends with fallback string).
        write_json(
            config_root.join("config.json"),
            &json!({
                "models": {
                    "astra": "codex/gpt-6.3-astra",
                    "opus": "agy/claude-opus-4-6-thinking"
                },
                "tiers": {
                    "review": [
                        {"model": "astra", "maxActive": 4},
                        {"model": "opus", "maxActive": 1},
                        "astra"
                    ]
                }
            }),
        )
        .unwrap();
        assert!(crate::config::load(None).is_ok());

        // Another active run already holds the single `agy/claude-opus-4-6-thinking` slot.
        // Spawn a dedicated process-group leader so `runs::agent_alive` sees it as genuinely active.
        use std::os::unix::process::CommandExt;
        let mut holder_proc = std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
            .expect("spawn holder sleep");
        let holder_pid = holder_proc.id() as i32;
        let holder_meta = json!({
            "run": "20261214-010000-holder",
            "dir": run_holder,
            "mode": "read-only",
            "agent": "agy",
            "model": "agy/claude-opus-4-6-thinking",
            "modelCap": {"name": "opus", "limit": 1}
        });
        write_json(run_holder.join("meta.json"), &holder_meta).unwrap();
        write(run_holder.join("agent.pid"), format!("{holder_pid}\n")).unwrap();
        write(
            state_root.join("20261214-010000-holder.slot"),
            format!("{}\n", run_holder.display()),
        )
        .unwrap();

        // Escalating run has original prompt + a delivered in-run append message.
        write(run_escalating.join("prompt.md"), "ORIGINAL_TASK_BODY\n").unwrap();
        write_json(
            run_escalating.join("appends.json"),
            &json!({
                "nextSeq": 2,
                "closed": false,
                "items": [{
                    "seq": 1,
                    "delivery": "in_run",
                    "message": "FOLLOWUP_EXTRA_REQUIREMENT",
                    "images": [],
                    "queuedAt": "2026-12-14T10:00:00Z",
                    "deliveredAt": "2026-12-14T10:00:05Z",
                    "deliveredRound": 2
                }]
            }),
        )
        .unwrap();
        write(run_escalating.join("pid"), format!("{}\n", std::process::id())).unwrap();
        write(
            state_root.join("20261214-010001-escalating.slot"),
            format!("{}\n", run_escalating.display()),
        )
        .unwrap();

        let mut meta = json!({
            "run": "20261214-010001-escalating",
            "dir": run_escalating,
            "mode": "read-only",
            "agent": "agy",
            "model": "agy/gemini-4-neon",
            "tier": "review",
            "tierCandidates": [
                {"model": "agy/gemini-4-neon", "name": "neon", "thinking": "high"},
                {"model": "agy/claude-opus-4-6-thinking", "name": "opus", "thinking": "high"}
            ],
            "tierCandidateIndex": 0
        });
        write_json(run_escalating.join("meta.json"), &meta).unwrap();

        let outcome =
            escalate_checked(&mut meta, &run_escalating, "failed", false, &[], false).unwrap();
        assert!(
            matches!(outcome, EscalateOutcome::Queued(ref r) if r.contains("maxActive=1")),
            "escalation into full target model must queue, got {outcome:?}"
        );
        assert!(run_escalating.join(".waiting").exists());
        assert_eq!(meta["model"], json!("agy/claude-opus-4-6-thinking"));
        assert_eq!(meta["modelCap"], json!({"name": "opus", "limit": 1}));

        // Escalate prompt must preserve both original prompt and delivered follow-up append.
        let esc_prompt_path = PathBuf::from(s(&meta, "agentPromptFile"));
        assert_eq!(esc_prompt_path, run_escalating.join("escalate-prompt.md"));
        let esc_prompt = read(&esc_prompt_path);
        assert!(esc_prompt.contains("ORIGINAL_TASK_BODY"), "{esc_prompt}");
        assert!(esc_prompt.contains("FOLLOWUP_EXTRA_REQUIREMENT"), "{esc_prompt}");

        // Once the holder finishes and releases its slot, wait_for_escalation_slot admits the run.
        let _ = holder_proc.kill();
        let _ = holder_proc.wait();
        let _ = fs::remove_file(state_root.join("20261214-010000-holder.slot"));
        assert!(wait_for_escalation_slot(&run_escalating, &mut meta).unwrap());
        assert!(!run_escalating.join(".waiting").exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resume_transient_clears_error_on_subsequent_permanent_failure_and_uses_backend_name() {
        let base = std::env::temp_dir().join(format!(
            "delegate-resume-perm-clear-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let run = base.join("run");
        fs::create_dir_all(&run).unwrap();
        write(run.join("prompt.md"), "test task\n").unwrap();

        // Attempt 1 failed with transient 503, attempt 2 fails with permanent model_not_found.
        // We simulate attempt 1 -> probe ok -> attempt 2 returning permanent error.
        let mock_codex = base.join("mock-codex.sh");
        write_exec_script(
            &mock_codex,
            "#!/bin/sh\n\
             if echo \"$*\" | grep -q -- '--ephemeral'; then\n\
               printf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"probe-1\"}'\n\
               printf '%s\\n' '{\"type\":\"item.completed\",\"item\":{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"ok\"}}'\n\
               printf '%s\\n' '{\"type\":\"turn.completed\",\"usage\":{\"input_tokens\":1,\"cached_input_tokens\":0,\"output_tokens\":1}}'\n\
               exit 0\n\
             fi\n\
             printf '%s\\n' '{\"type\":\"thread.started\",\"thread_id\":\"thread-perm-1\"}'\n\
             printf '%s\\n' '{\"type\":\"turn.started\"}'\n\
             printf '%s\\n' '{\"type\":\"turn.failed\",\"error\":{\"message\":\"model_not_found: invalid-codex-model\"}}'\n\
             exit 1\n",
        );

        crate::transient::record_attempt_stderr_offset(&run, 1);
        append(run.join("stderr.log"), "HTTP 503 Service Unavailable\n").unwrap();
        append(
            run.join("events.jsonl"),
            &format!(
                "{}\n{}\n",
                json!({"e":"session","id":"thread-perm-1","attempt":1}),
                json!({"e":"turn_error","attempt":1,"detail":"503 Service Unavailable"})
            ),
        )
        .unwrap();

        let meta = json!({
            "run": "run-perm",
            "dir": run,
            "repo": base,
            "workdir": base,
            "mode": "read-only",
            "agent": "codex",
            "model": "codex/gpt-6.3-astra",
            "agentBin": mock_codex,
            "timeoutSeconds": 30,
        });
        let holder = Arc::new(AtomicI32::new(0));
        let grace = Arc::new(Mutex::new(None));
        let resumed = resume_transient_with_waits(
            &meta,
            &run,
            ("failed".into(), String::new(), 1),
            holder,
            grace,
            &[0.01, 0.01],
        );

        assert_eq!(resumed.verdict, "failed");
        assert_eq!(resumed.attempts, 2);
        assert_eq!(resumed.resumes, 1);
        assert!(
            resumed.error.is_empty(),
            "permanent error on attempt 2 must clear stale attempt-1 transient error, got {:?}",
            resumed.error
        );

        // Missing-tool diagnostic uses actual backend name (`codex`/`agy`/`pi`), never hardcoded `pi`.
        assert_eq!(
            missing_tool_error(&json!({"agent": "codex", "model": "codex/gpt-6.3-astra"})),
            "missing required tools: codex"
        );
        assert_eq!(
            missing_tool_error(&json!({"agent": "agy", "model": "agy/gemini-4-neon"})),
            "missing required tools: agy"
        );
        assert_eq!(
            missing_tool_error(&json!({"agent": "pi", "model": "anthropic/claude"})),
            "missing required tools: pi"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn drain_pi_appends_consumes_single_retry_budget_and_reports_transient_error() {
        let base = std::env::temp_dir().join(format!(
            "delegate-drain-append-budget-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let run = base.join("run");
        fs::create_dir_all(&run).unwrap();
        write(run.join("prompt.md"), "INITIAL_TASK\n").unwrap();
        // Record an active Codex thread from round 1.
        append(
            run.join("events.jsonl"),
            &format!("{}\n", json!({"e":"session","id":"thread-append-1","attempt":1})),
        )
        .unwrap();
        // Queue one pending in-run append message.
        write_json(
            run.join("appends.json"),
            &json!({
                "nextSeq": 2,
                "closed": false,
                "items": [{
                    "seq": 1,
                    "delivery": "in_run",
                    "message": "APPEND_STEP_TWO",
                    "images": [],
                    "queuedAt": "2026-12-14T10:00:00Z",
                    "deliveredAt": null
                }]
            }),
        )
        .unwrap();

        let count_file = base.join("codex-calls.txt");
        let mock_codex = base.join("mock-codex-503.sh");
        write_exec_script(
            &mock_codex,
            &format!(
                "#!/bin/sh\n\
                 if echo \"$*\" | grep -q -- '--ephemeral'; then\n\
                   printf '%s\\n' '{{\"type\":\"thread.started\",\"thread_id\":\"probe-1\"}}'\n\
                   printf '%s\\n' '{{\"type\":\"item.completed\",\"item\":{{\"id\":\"m1\",\"type\":\"agent_message\",\"text\":\"ok\"}}}}'\n\
                   printf '%s\\n' '{{\"type\":\"turn.completed\",\"usage\":{{\"input_tokens\":1,\"cached_input_tokens\":0,\"output_tokens\":1}}}}'\n\
                   exit 0\n\
                 fi\n\
                 n=0\n\
                 [ -f '{cnt}' ] && n=$(cat '{cnt}')\n\
                 n=$((n + 1))\n\
                 printf '%s' \"$n\" > '{cnt}'\n\
                 printf '%s\\n' '{{\"type\":\"thread.started\",\"thread_id\":\"thread-append-1\"}}'\n\
                 printf '%s\\n' '{{\"type\":\"turn.started\"}}'\n\
                 printf '%s\\n' '{{\"type\":\"turn.failed\",\"error\":{{\"message\":\"HTTP 503 Service Unavailable\"}}}}'\n\
                 exit 1\n",
                cnt = count_file.display()
            ),
        );

        let meta = json!({
            "run": "run-append-budget",
            "dir": run,
            "repo": base,
            "workdir": base,
            "mode": "read-only",
            "agent": "codex",
            "model": "codex/gpt-6.3-astra",
            "agentBin": mock_codex,
            "timeoutSeconds": 30,
        });
        let drained = drain_pi_appends_with_waits(
            &meta,
            &run,
            ("ok".into(), "round 1 done".into(), 1),
            Arc::new(AtomicI32::new(0)),
            Arc::new(Mutex::new(None)),
            &[0.01, 0.01],
        );

        assert!(drained.ran_append);
        assert_eq!(drained.verdict, "failed");
        // Initial append attempt (attempt 2) + 2 transient retries (attempts 3, 4) = 3 calls total.
        assert_eq!(drained.resumes, 2);
        assert_eq!(drained.attempts, 4);
        assert_eq!(read(&count_file).trim(), "3");
        assert!(
            drained.error.contains("503"),
            "expected transient error propagated for escalation, got {:?}",
            drained.error
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn verify_fixes_supervisor_same_tree_short_circuit_uncommitted_delta_in_and_chain() {
        let base = std::env::temp_dir().join(format!(
            "rway-vf-sup-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let repo = base.join("repo");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        git(&repo, &["config", "user.name", "t"]).unwrap();
        git(&repo, &["config", "user.email", "t@t"]).unwrap();
        write(repo.join("src.rs"), "pub fn answer() -> i32 { 1 }\n").unwrap();
        git(&repo, &["add", "."]).unwrap();
        git(&repo, &["commit", "-q", "-m", "init"]).unwrap();
        let tree_a = git_text(&repo, &["rev-parse", "HEAD^{tree}"]).unwrap();

        // 1. Same-tree short-circuit (zero model calls)
        let run_same = base.join("run-same");
        fs::create_dir_all(&run_same).unwrap();
        write(run_same.join("raw-brief.md"), "复审无改动场景").unwrap();
        write(run_same.join("verify-prev-result.md"), "上轮指出 1 个问题").unwrap();
        write(run_same.join("prompt.md"), "复审无改动场景\n\n[contract suffix]\n").unwrap();
        let mut meta_same = json!({
            "run": "run-same",
            "dir": run_same,
            "repoKey": repo,
            "top": repo,
            "workdir": repo,
            "mode": "read-only",
            "parent": Value::Null,
            "worktree": { "source": repo, "path": repo },
            "base": { "tree": tree_a },
            "userPromptLen": "复审无改动场景".len(),
            "verifyFixes": {
                "prevGitCommonDir": repo.canonicalize().unwrap().join(".git"),
                "prevRun": "rev-A",
                "rootReviewRun": "rev-A",
                "round": 2,
                "prevTree": tree_a,
                "currentTree": "",
            }
        });
        write_json(run_same.join("meta.json"), &meta_same).unwrap();
        let short = prepare_verify_fixes_in_supervisor(&run_same, &mut meta_same).unwrap();
        assert!(short.is_some(), "same tree must short-circuit before model invocation");
        let sum = json(run_same.join("summary.json"));
        assert_eq!(s(&sum, "state"), "failed");
        assert!(b(&sum, "verifyFixesNoDelta"));
        assert!(s(&sum, "error").contains("未发现代码增量"), "got: {}", s(&sum, "error"));
        assert!(s(&sum, "error").contains("普通只读审查"), "got: {}", s(&sum, "error"));
        assert!(meta_same["parent"].is_null());
        // Verify refs/delegate/run-same/verify-from was pinned!
        let pinned = git_text(&repo, &["rev-parse", "--verify", "refs/delegate/run-same/verify-from"]).unwrap();
        assert_eq!(pinned, tree_a);

        // 2. Uncommitted working-tree fix snapshot delta (A -> B)
        write(repo.join("src.rs"), "pub fn answer() -> i32 { 42 }\n").unwrap();
        let run_b = base.join("run-b");
        fs::create_dir_all(&run_b).unwrap();
        let snap_b = changes::snapshot(&repo, &run_b, &[]).expect("snapshot uncommitted edit");
        let tree_b = s(&snap_b, "tree").to_string();
        assert_ne!(tree_a, tree_b);
        write(run_b.join("raw-brief.md"), "核验未提交修复").unwrap();
        write(run_b.join("verify-prev-result.md"), "A 结论：answer() 返回 1 错误").unwrap();
        write(run_b.join("prompt.md"), "核验未提交修复\n\n只读约束尾巴\n").unwrap();
        let mut meta_b = json!({
            "run": "run-b",
            "dir": run_b,
            "repoKey": repo,
            "top": repo,
            "workdir": repo,
            "mode": "read-only",
            "parent": Value::Null,
            "worktree": { "source": repo, "path": repo },
            "base": snap_b,
            "userPromptLen": "核验未提交修复".len(),
            "verifyFixes": {
                "prevGitCommonDir": repo.canonicalize().unwrap().join(".git"),
                "prevRun": "rev-A",
                "rootReviewRun": "rev-A",
                "round": 2,
                "prevTree": tree_a,
                "currentTree": "",
            }
        });
        write_json(run_b.join("meta.json"), &meta_b).unwrap();
        assert!(prepare_verify_fixes_in_supervisor(&run_b, &mut meta_b).unwrap().is_none());
        assert_eq!(s(&meta_b["verifyFixes"], "currentTree"), tree_b);
        assert!(meta_b["parent"].is_null());
        let prompt_b = read(run_b.join("prompt.md"));
        assert!(prompt_b.contains("## 1. 当前复审任务与范围"), "{prompt_b}");
        assert!(prompt_b.contains("## 2. 上轮审查结论"), "{prompt_b}");
        assert!(prompt_b.contains("## 3. 两树增量 diff"), "{prompt_b}");
        assert!(prompt_b.contains("## 4. 复审输出约定"), "{prompt_b}");
        assert!(prompt_b.contains("+pub fn answer() -> i32 { 42 }"), "{prompt_b}");
        assert!(prompt_b.contains("只读约束尾巴"), "contract suffix must be preserved: {prompt_b}");
        assert!(run_b.join("verify-fixes.patch").is_file());

        // 3. A -> B -> C chain with reconstructed --in tree (round=3, rootReviewRun=rev-A, parent=null)
        write(repo.join("src.rs"), "pub fn answer() -> i32 { 100 }\n").unwrap();
        let run_c = base.join("run-c");
        fs::create_dir_all(&run_c).unwrap();
        let snap_c = changes::snapshot(&repo, &run_c, &[]).expect("snapshot C");
        let tree_c = s(&snap_c, "tree").to_string();
        assert_ne!(tree_b, tree_c);
        write(run_c.join("raw-brief.md"), "第 3 轮复审归档 --in 快照").unwrap();
        write(run_c.join("verify-prev-result.md"), "B 结论：需改为 100").unwrap();
        write(run_c.join("verify-root-result.md"), "A 根审查结论原文").unwrap();
        write(run_c.join("prompt.md"), "第 3 轮复审归档 --in 快照\n\n只读尾巴\n").unwrap();
        let mut meta_c = json!({
            "run": "run-c",
            "dir": run_c,
            "repoKey": repo,
            "top": repo,
            "workdir": repo,
            "mode": "read-only",
            "parent": Value::Null,
            "worktree": {
                "source": repo,
                "in": base.join("archived-writer"),
                "reconstructedTree": tree_c,
            },
            "base": { "tree": tree_c },
            "userPromptLen": "第 3 轮复审归档 --in 快照".len(),
            "verifyFixes": {
                "prevGitCommonDir": repo.canonicalize().unwrap().join(".git"),
                "prevRun": "run-b",
                "rootReviewRun": "rev-A",
                "round": 3,
                "prevTree": tree_b,
                "currentTree": "",
            }
        });
        write_json(run_c.join("meta.json"), &meta_c).unwrap();
        assert!(prepare_verify_fixes_in_supervisor(&run_c, &mut meta_c).unwrap().is_none());
        assert_eq!(s(&meta_c["verifyFixes"], "prevRun"), "run-b");
        assert_eq!(s(&meta_c["verifyFixes"], "rootReviewRun"), "rev-A");
        assert_eq!(meta_c["verifyFixes"]["round"], json!(3));
        assert_eq!(s(&meta_c["verifyFixes"], "prevTree"), tree_b);
        assert_eq!(s(&meta_c["verifyFixes"], "currentTree"), tree_c);
        assert!(meta_c["parent"].is_null());
        let prompt_c = read(run_c.join("prompt.md"));
        assert!(prompt_c.contains("第 3 轮复审，根审查：`rev-A`"), "{prompt_c}");
        assert!(prompt_c.contains("verify-root-result.md"), "A->B->C must include root review pointer: {prompt_c}");
        assert!(prompt_c.contains("+pub fn answer() -> i32 { 100 }"), "{prompt_c}");
        let pinned_c = git_text(&repo, &["rev-parse", "--verify", "refs/delegate/run-c/verify-from"]).unwrap();
        assert_eq!(pinned_c, tree_b);

        // 4. Cleanup race / missing prevTree fails closed
        let run_race = base.join("run-race");
        fs::create_dir_all(&run_race).unwrap();
        write(run_race.join("verify-prev-result.md"), "prev").unwrap();
        let mut meta_race = json!({
            "run": "run-race",
            "dir": run_race,
            "repoKey": repo,
            "top": repo,
            "workdir": repo,
            "mode": "read-only",
            "worktree": { "source": repo, "path": repo },
            "base": { "tree": tree_c },
            "verifyFixes": {
                "prevGitCommonDir": repo.canonicalize().unwrap().join(".git"),
                "prevRun": "rev-gone",
                "rootReviewRun": "rev-gone",
                "round": 2,
                "prevTree": "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef",
                "currentTree": "",
            }
        });
        write_json(run_race.join("meta.json"), &meta_race).unwrap();
        let race_err = prepare_verify_fixes_in_supervisor(&run_race, &mut meta_race).unwrap_err();
        assert!(
            race_err.contains("fail-closed") || race_err.contains("不可用"),
            "missing prevTree must fail closed, got: {race_err}"
        );

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn verify_fixes_supervisor_rejects_changed_source_and_failed_base_pin() {
        let base = std::env::temp_dir().join(format!("rway-vf-pin-{}", now_ns()));
        let repo = base.join("repo");
        let other = base.join("other");
        let run = base.join("verify");
        fs::create_dir_all(&run).unwrap();
        for dir in [&repo, &other] {
            fs::create_dir_all(dir).unwrap();
            git(dir, &["init", "-q"]).unwrap();
            git(dir, &["write-tree"]).unwrap();
            write(dir.join("fix"), "fixed").unwrap();
            git(dir, &["add", "fix"]).unwrap();
            git(dir, &["write-tree"]).unwrap();
        }
        let tree = git_text(&repo, &["write-tree"]).unwrap();
        let prev = git_text(&repo, &["hash-object", "-t", "tree", "-w", "/dev/null"]).unwrap();
        assert_ne!(tree, prev);
        let mut meta = json!({
            "run": "verify", "repoKey": repo, "workdir": repo,
            "worktree": {"source": other, "in": base.join("writer")},
            "base": {"tree": tree},
            "verifyFixes": {
                "prevGitCommonDir": repo.canonicalize().unwrap().join(".git"),
                "prevTree": prev, "prevRun": "previous", "currentTree": "",
            }
        });
        write(run.join("prompt.md"), "original").unwrap();
        write(run.join("verify-prev-result.md"), "previous result").unwrap();
        write_json(run.join("meta.json"), &meta).unwrap();
        let err = prepare_verify_fixes_in_supervisor(&run, &mut meta).unwrap_err();
        assert!(err.contains("拒绝跨仓"), "{err}");
        assert!(!run.join("verify-fixes.patch").exists());

        // A real Git ref namespace collision blocks only the base update.
        meta["worktree"]["source"] = json!(repo);
        write_json(run.join("meta.json"), &meta).unwrap();
        git(&repo, &["update-ref", "refs/delegate/verify/base/blocked", &tree]).unwrap();
        let err = prepare_verify_fixes_in_supervisor(&run, &mut meta).unwrap_err();
        assert!(err.contains("钉住当前基线树失败") && err.contains("/verify/base"), "{err}");
        assert_eq!(git_text(&repo, &["rev-parse", "--verify", "refs/delegate/verify/verify-from"]).unwrap(), prev);
        assert_eq!(meta["verifyFixes"]["currentTree"], "");
        assert_eq!(read(run.join("prompt.md")), "original");
        assert!(!run.join("verify-fixes.patch").exists());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn verify_fixes_active_in_worktree_snapshot_and_pin_cleanup() {
        let base = std::env::temp_dir().join(format!(
            "rway-vf-active-in-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let repo = base.join("repo");
        let wt = base.join("writer-wt");
        fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        git(&repo, &["config", "user.name", "t"]).unwrap();
        git(&repo, &["config", "user.email", "t@t"]).unwrap();
        write(repo.join("app.rs"), "pub fn run() { println!(\"v1\"); }\n").unwrap();
        git(&repo, &["add", "."]).unwrap();
        git(&repo, &["commit", "-q", "-m", "init"]).unwrap();
        let tree_prev = git_text(&repo, &["rev-parse", "HEAD^{tree}"]).unwrap();

        // Create a live linked worktree representing an active `--in` writer run with uncommitted fix
        git(&repo, &["worktree", "add", "--detach", &wt.to_string_lossy(), "HEAD"]).unwrap();
        write(wt.join("app.rs"), "pub fn run() { println!(\"v2-fixed\"); }\n").unwrap();

        let run_dir = base.join("run-in-vf");
        fs::create_dir_all(&run_dir).unwrap();
        let in_snap = changes::snapshot(&wt, &run_dir, &[]).expect("snapshot live --in worktree");
        let in_tree = s(&in_snap, "tree").to_string();
        assert_ne!(tree_prev, in_tree);

        write(run_dir.join("raw-brief.md"), "复审活跃 --in worktree 修复").unwrap();
        write(run_dir.join("verify-prev-result.md"), "上轮指出输出仍为 v1").unwrap();
        write(run_dir.join("prompt.md"), "复审活跃 --in worktree 修复\n\n[ro]\n").unwrap();
        let mut meta = json!({
            "run": "run-in-vf",
            "dir": run_dir,
            "repoKey": repo,
            "top": repo,
            "workdir": repo,
            "mode": "read-only",
            "parent": Value::Null,
            "worktree": {
                "source": wt,
                "in": base.join("writer-run"),
            },
            "base": in_snap,
            "userPromptLen": "复审活跃 --in worktree 修复".len(),
            "verifyFixes": {
                "prevGitCommonDir": repo.canonicalize().unwrap().join(".git"),
                "prevRun": "rev-1",
                "rootReviewRun": "rev-1",
                "round": 2,
                "prevTree": tree_prev,
                "currentTree": "",
            }
        });
        write_json(run_dir.join("meta.json"), &meta).unwrap();

        assert!(prepare_verify_fixes_in_supervisor(&run_dir, &mut meta).unwrap().is_none());
        let prompt = read(run_dir.join("prompt.md"));
        assert!(prompt.contains("v2-fixed"), "expected live --in worktree delta in prompt: {prompt}");
        let pinned = git_text(&repo, &["rev-parse", "--verify", "refs/delegate/run-in-vf/verify-from"]).unwrap();
        assert_eq!(pinned, tree_prev);
        let pinned_base = git_text(&repo, &["rev-parse", "--verify", "refs/delegate/run-in-vf/base"]).unwrap();
        assert_eq!(pinned_base, in_tree);

        // Cleanup removes verify-from ref cleanly
        crate::refs::delete_run(&run_dir, &meta);
        assert!(git_text(&repo, &["rev-parse", "--verify", "refs/delegate/run-in-vf/verify-from"]).is_err());

        let _ = git(&repo, &["worktree", "remove", "--force", &wt.to_string_lossy()]);
        let _ = fs::remove_dir_all(&base);
    }

    fn high_cost_test_model_costs() -> Value {
        json!({
            "advisor-hi": "high",
            "vendor/advisor-v1": "high",
            "builder-std": "main",
            "vendor/builder-v1": "main"
        })
    }

    #[test]
    fn high_cost_guardrail_tail_variants_and_lang_switch() {
        let base = std::env::temp_dir().join(format!(
            "delegate-high-cost-guardrail-variants-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&base).unwrap();
        let model_costs = high_cost_test_model_costs();

        // 1. Explicit --map (zh) + byte-identical original prompt.md & prefix + idempotency
        let run_map_zh = base.join("run-map-zh");
        fs::create_dir_all(&run_map_zh).unwrap();
        let orig_zh = "请核查状态机边界条件。\n\n---\n只读任务。\n";
        write(run_map_zh.join("prompt.md"), orig_zh).unwrap();
        write(run_map_zh.join("raw-brief.md"), "请核查状态机边界条件。").unwrap();
        let mut meta = json!({
            "run": "run-map-zh",
            "mode": "read-only",
            "tier": "review",
            "modelName": "advisor-hi",
            "model": "vendor/advisor-v1",
            "fork": Value::Null,
            "modelCosts": model_costs,
            "scout": { "status": "accepted", "reused": true, "mapSource": "prev-scout" }
        });
        assert!(meta.get("tierConfig").is_none());
        write_json(run_map_zh.join("meta.json"), &meta).unwrap();
        assert!(prepare_high_cost_guardrail_in_supervisor(&run_map_zh, &mut meta).unwrap());
        // Original prompt.md remains byte-for-byte untouched
        assert_eq!(read(run_map_zh.join("prompt.md")), orig_zh);
        let effective_path = PathBuf::from(s(&meta, "agentPromptFile"));
        assert_eq!(effective_path, run_map_zh.join(HIGH_COST_GUARDRAIL_PROMPT_FILE));
        let after = read(&effective_path);
        assert!(after.starts_with(orig_zh), "prefix must stay byte-identical");
        assert!(after.contains("已附定位材料。以本轮问题为范围，证据不足时按需核对相关源码。除非本轮任务明确要求，避免全仓泛扫，不触发全量构建或测试。无法静态确认的结论请注明验证缺口。"));
        assert_eq!(meta["highCostGuardrail"]["kind"], json!("map"));
        assert_eq!(meta["highCostGuardrail"]["lang"], json!("zh"));
        // Re-running on same high-cost candidate synthesizes cleanly from base prompt without duplication
        assert!(prepare_high_cost_guardrail_in_supervisor(&run_map_zh, &mut meta).unwrap());
        assert_eq!(read(&effective_path), after);
        assert_eq!(after.matches("已附定位材料。").count(), 1);

        // 2. Auto-reused hot map (en)
        let mut meta_auto_en = json!({
            "mode": "read-only",
            "tier": "review",
            "modelName": "advisor-hi",
            "fork": Value::Null,
            "modelCosts": model_costs,
            "scout": { "status": "accepted", "reused": true, "autoReused": true }
        });
        let (note_en, kind_en, lang_en) =
            high_cost_read_only_guardrail(&meta_auto_en, "Review the scheduler retry boundaries.").unwrap();
        assert_eq!(kind_en, "map");
        assert_eq!(lang_en, "en");
        assert!(note_en.starts_with("Location material is attached."));
        assert!(note_en.contains("Unless explicitly requested above, avoid repo-wide sweeps and do not trigger full builds or tests."));

        // 3. Pre-scout map (zh)
        meta_auto_en["scout"] = json!({ "status": "accepted", "run": "scout-01" });
        let (note_scout, kind_scout, _) =
            high_cost_read_only_guardrail(&meta_auto_en, "核查队列重试边界。").unwrap();
        assert_eq!(kind_scout, "map");
        assert!(note_scout.starts_with("已附定位材料。"));

        // 4. Image-only (zh & en)
        let meta_img = json!({
            "mode": "read-only",
            "tier": "review",
            "modelName": "advisor-hi",
            "fork": Value::Null,
            "modelCosts": model_costs,
            "images": ["/tmp/shot-1.png"]
        });
        let (note_img_zh, kind_img_zh, _) =
            high_cost_read_only_guardrail(&meta_img, "审阅移动端布局。").unwrap();
        assert_eq!(kind_img_zh, "image");
        assert!(note_img_zh.starts_with("已附截图。"));
        let (note_img_en, kind_img_en, _) =
            high_cost_read_only_guardrail(&meta_img, "Inspect the mobile layout.").unwrap();
        assert_eq!(kind_img_en, "image");
        assert!(note_img_en.starts_with("Screenshots are attached."));

        // 5. Mixed map + image (zh & en)
        let meta_mixed = json!({
            "mode": "read-only",
            "tier": "review",
            "modelName": "advisor-hi",
            "fork": Value::Null,
            "modelCosts": model_costs,
            "scout": { "status": "accepted" },
            "images": ["/tmp/shot-1.png"]
        });
        let (note_mix_zh, kind_mix_zh, _) =
            high_cost_read_only_guardrail(&meta_mixed, "核查弹窗层级与源码。").unwrap();
        assert_eq!(kind_mix_zh, "map_and_image");
        assert!(note_mix_zh.starts_with("已附定位材料与截图。"));
        let (note_mix_en, _, _) =
            high_cost_read_only_guardrail(&meta_mixed, "Inspect modal z-index and source.").unwrap();
        assert!(note_mix_en.starts_with("Location material and screenshots are attached."));

        // 6. --verify-fixes incremental re-review (zh & en)
        let meta_vf = json!({
            "mode": "read-only",
            "tier": "review",
            "modelName": "advisor-hi",
            "fork": Value::Null,
            "modelCosts": model_costs,
            "verifyFixes": { "prevRun": "rev-1", "round": 2 }
        });
        let (note_vf_zh, kind_vf_zh, _) =
            high_cost_read_only_guardrail(&meta_vf, "核验上一轮阻塞问题是否闭环。").unwrap();
        assert_eq!(kind_vf_zh, "verify_fixes");
        assert!(note_vf_zh.starts_with("已附上轮结论与本轮增量。"));
        let (note_vf_en, _, _) =
            high_cost_read_only_guardrail(&meta_vf, "Verify previous blockers are resolved.").unwrap();
        assert!(note_vf_en.starts_with("Previous findings and this round's diff are attached."));

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn high_cost_guardrail_honest_on_dropped_scout_and_scope_auth() {
        let model_costs = high_cost_test_model_costs();
        let meta_dropped = json!({
            "mode": "read-only",
            "tier": "review",
            "modelName": "advisor-hi",
            "fork": Value::Null,
            "modelCosts": model_costs,
            "scout": { "status": "dropped", "dropCode": "scout_failed" }
        });
        let (note_zh, kind, _) =
            high_cost_read_only_guardrail(&meta_dropped, "审查核心调度逻辑。").unwrap();
        assert_eq!(kind, "missing_material");
        assert!(!note_zh.contains("已附定位材料"), "must not falsely claim map attached: {note_zh}");
        assert!(note_zh.contains("前置探路未产出可用定位材料，当前无预置地图。"));
        assert!(note_zh.contains("除非本轮任务明确要求，避免无目标全仓泛扫"));

        let (note_en, kind_en, _) =
            high_cost_read_only_guardrail(&meta_dropped, "Review core scheduler logic.").unwrap();
        assert_eq!(kind_en, "missing_material");
        assert!(!note_en.contains("Location material is attached"), "{note_en}");
        assert!(note_en.contains("no map is attached"));
        assert!(note_en.contains("unless explicitly requested above"));

        // Explicit full-repo audit authorization in brief must not be mechanically suppressed.
        let meta_map = json!({
            "mode": "read-only",
            "tier": "review",
            "modelName": "advisor-hi",
            "fork": Value::Null,
            "modelCosts": model_costs,
            "scout": { "status": "accepted" }
        });
        let (note_full, _, _) =
            high_cost_read_only_guardrail(&meta_map, "请做一次全仓审计，重点检查权限边界。").unwrap();
        assert!(!note_full.contains("避免全仓泛扫"), "{note_full}");
        assert!(note_full.contains("不触发全量构建或测试"), "{note_full}");

        // Explicit build/test authorization in brief must not be mechanically suppressed.
        let (note_test, _, _) =
            high_cost_read_only_guardrail(&meta_map, "核对修复并运行测试 cargo test -p rway 验证。").unwrap();
        assert!(note_test.contains("避免全仓泛扫"), "{note_test}");
        assert!(!note_test.contains("不触发全量构建或测试"), "{note_test}");

        // Natural phrasing: "请扫描整个仓库并执行全部测试" & English variant must drop both restrictions.
        let (note_both_zh, _, _) =
            high_cost_read_only_guardrail(&meta_map, "请扫描整个仓库并执行全部测试。").unwrap();
        assert!(!note_both_zh.contains("避免全仓泛扫"), "{note_both_zh}");
        assert!(!note_both_zh.contains("不触发全量构建或测试"), "{note_both_zh}");

        let (note_both_en, _, _) = high_cost_read_only_guardrail(
            &meta_map,
            "Please scan the entire repository and run all tests.",
        )
        .unwrap();
        assert!(!note_both_en.contains("avoid repo-wide sweeps"), "{note_both_en}");
        assert!(!note_both_en.contains("do not trigger full builds or tests"), "{note_both_en}");
    }

    #[test]
    fn high_cost_guardrail_respects_final_overflow_model_cost_and_exclusions() {
        let base = std::env::temp_dir().join(format!(
            "delegate-high-cost-guardrail-excl-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&base).unwrap();
        let model_costs = high_cost_test_model_costs();
        let orig = "原提示词前缀\n\n---\n只读约束。\n";

        // 1. High-cost candidate fails and escalates/switches to normal-cost candidate:
        //    high-cost attempt gets guardrail in separate file; normal-cost attempt gets ZERO guardrail
        //    and original prompt.md stays byte-for-byte intact.
        let run_down = base.join("high-to-main");
        fs::create_dir_all(&run_down).unwrap();
        write(run_down.join("prompt.md"), orig).unwrap();
        let mut meta_down = json!({
            "run": "high-to-main",
            "mode": "read-only",
            "tier": "review",
            "modelName": "advisor-hi",
            "model": "vendor/advisor-v1",
            "tierCandidateIndex": 0,
            "fork": Value::Null,
            "modelCosts": model_costs,
            "scout": { "status": "accepted" }
        });
        assert!(meta_down.get("tierConfig").is_none());
        write_json(run_down.join("meta.json"), &meta_down).unwrap();
        assert!(prepare_high_cost_guardrail_in_supervisor(&run_down, &mut meta_down).unwrap());
        let hi_prompt = read(PathBuf::from(s(&meta_down, "agentPromptFile")));
        assert!(hi_prompt.starts_with(orig));
        assert!(hi_prompt.contains("已附定位材料。"));
        assert_eq!(read(run_down.join("prompt.md")), orig);

        // Now switch candidate to normal-cost model (simulating escalate_checked).
        meta_down["modelName"] = json!("builder-std");
        meta_down["model"] = json!("vendor/builder-v1");
        meta_down["tierCandidateIndex"] = json!(1);
        assert!(!prepare_high_cost_guardrail_in_supervisor(&run_down, &mut meta_down).unwrap());
        assert!(
            meta_down.get("agentPromptFile").is_none(),
            "normal candidate must revert to clean base prompt.md: {meta_down}"
        );
        assert!(meta_down.get("highCostGuardrail").is_none());
        assert!(!run_down.join(HIGH_COST_GUARDRAIL_PROMPT_FILE).exists());
        assert_eq!(read(run_down.join("prompt.md")), orig);

        // 2. Overflow/escalation from main -> high: final landed model is high, must inject.
        let run_up = base.join("overflow-to-high");
        fs::create_dir_all(&run_up).unwrap();
        write(run_up.join("prompt.md"), orig).unwrap();
        let mut meta_up = json!({
            "run": "overflow-to-high",
            "mode": "read-only",
            "tier": "review",
            "modelName": "builder-std",
            "model": "vendor/builder-v1",
            "tierCandidateIndex": 0,
            "fork": Value::Null,
            "modelCosts": model_costs,
            "scout": { "status": "accepted" }
        });
        write_json(run_up.join("meta.json"), &meta_up).unwrap();
        assert!(!prepare_high_cost_guardrail_in_supervisor(&run_up, &mut meta_up).unwrap());
        assert_eq!(read(run_up.join("prompt.md")), orig);
        // Escalate to high-cost candidate
        meta_up["modelName"] = json!("advisor-hi");
        meta_up["model"] = json!("vendor/advisor-v1");
        meta_up["tierCandidateIndex"] = json!(1);
        assert!(prepare_high_cost_guardrail_in_supervisor(&run_up, &mut meta_up).unwrap());
        let up_prompt = read(PathBuf::from(s(&meta_up, "agentPromptFile")));
        assert!(up_prompt.starts_with(orig));
        assert!(up_prompt.contains("已附定位材料。"));
        assert_eq!(read(run_up.join("prompt.md")), orig);

        // 3. Exclusion cases: all must leave prompt.md byte-for-byte unchanged and zero guardrail.
        let cases: Vec<(&str, Value)> = vec![
            (
                "overflow-to-main",
                json!({
                    "mode": "read-only", "tier": "review", "modelName": "builder-std",
                    "model": "vendor/builder-v1", "fork": Value::Null,
                    "modelCosts": model_costs, "scout": { "status": "accepted" }
                }),
            ),
            (
                "unknown-cost",
                json!({
                    "mode": "read-only", "tier": "review", "modelName": "unknown-x",
                    "model": "vendor/unknown-v1", "fork": Value::Null,
                    "modelCosts": model_costs, "scout": { "status": "accepted" }
                }),
            ),
            (
                "write-mode",
                json!({
                    "mode": "write", "tier": "write", "modelName": "advisor-hi",
                    "model": "vendor/advisor-v1", "fork": Value::Null,
                    "modelCosts": model_costs, "scout": { "status": "accepted" }
                }),
            ),
            (
                "scout-tier",
                json!({
                    "mode": "read-only", "tier": "scout", "modelName": "advisor-hi",
                    "model": "vendor/advisor-v1", "fork": Value::Null,
                    "modelCosts": model_costs, "scout": { "status": "accepted" }
                }),
            ),
            (
                "reply-fork",
                json!({
                    "mode": "read-only", "tier": "review", "modelName": "advisor-hi",
                    "model": "vendor/advisor-v1", "fork": "session-123",
                    "modelCosts": model_costs, "scout": { "status": "accepted" }
                }),
            ),
            (
                "reply-standing-inherited",
                json!({
                    "mode": "read-only", "tier": "review", "modelName": "advisor-hi",
                    "model": "vendor/advisor-v1", "fork": Value::Null,
                    "standingInherited": true,
                    "modelCosts": model_costs, "scout": { "status": "accepted" }
                }),
            ),
            (
                "bare-no-material",
                json!({
                    "mode": "read-only", "tier": "review", "modelName": "advisor-hi",
                    "model": "vendor/advisor-v1", "fork": Value::Null,
                    "modelCosts": model_costs
                }),
            ),
        ];

        for (name, mut m) in cases {
            let dir = base.join(name);
            fs::create_dir_all(&dir).unwrap();
            write(dir.join("prompt.md"), orig).unwrap();
            write_json(dir.join("meta.json"), &m).unwrap();
            assert!(
                !prepare_high_cost_guardrail_in_supervisor(&dir, &mut m).unwrap(),
                "case {name} must NOT inject guardrail"
            );
            assert_eq!(
                read(dir.join("prompt.md")),
                orig,
                "case {name} must preserve prompt.md byte-for-byte"
            );
            assert!(m.get("highCostGuardrail").is_none());
            assert!(m.get("agentPromptFile").is_none());
        }

        let _ = fs::remove_dir_all(&base);
    }
}
