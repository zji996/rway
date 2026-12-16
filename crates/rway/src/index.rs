//! Atomic materialized index (`<state>/index.json`) and zero-lock, zero-subprocess
//! `delegate snapshot --json` command.
//!
//! Disk files remain the single source of truth: every cached run entry carries a cheap
//! stat-based `sig` (mtime + length of key files in the run dir + `work.jsonl`). Readers
//! validate `sig` lock-free; if an older CLI or external edit modified a run directory directly,
//! readers seamlessly fall back to reading that run from disk without losing freshness.

use crate::common::*;
use crate::runs;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

pub const SCHEMA_VERSION: u64 = 2;
/// Retain active runs plus terminal runs from the last 7 days in `<state>/index.json`.
/// Older cleaned/archived history remains queryable on demand from disk/archive (P11).
pub const INDEX_RETENTION_SECS: i64 = 7 * 86_400;

fn entry_reference_epoch(entry: &Value) -> Option<i64> {
    iso_epoch(s(&entry["status"], "finishedAt"))
        .or_else(|| iso_epoch(s(&entry["status"], "startedAt")))
        .or_else(|| {
            entry["startedNs"]
                .as_u64()
                .filter(|&ns| ns > 0)
                .map(|ns| (ns / 1_000_000_000) as i64)
        })
        .or_else(|| iso_epoch(s(&entry["meta"], "appliedAt")))
}

/// Pure in-memory retention predicate for `<state>/index.json` (zero `stat()` syscalls).
/// Retains all active runs regardless of age and terminal/uncleaned runs within 7 days.
pub(crate) fn should_retain_in_index(entry: &Value, now_ep: i64) -> bool {
    let st = s(&entry["status"], "state");
    if runs::active(st) {
        return true;
    }
    if let Some(ts) = entry_reference_epoch(entry) {
        if now_ep > 0 && now_ep - ts > INDEX_RETENTION_SECS {
            return false;
        }
    }
    true
}

pub fn index_path(state: &Path) -> PathBuf {
    state.join("index.json")
}

fn stat_token(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(m) => format!("{}.{}:{}", m.mtime(), m.mtime_nsec(), m.len()),
        Err(_) => "-".to_string(),
    }
}

pub fn work_file_sig(state: &Path) -> String {
    stat_token(&state.join("work.jsonl"))
}

/// Cheap stat-only fingerprint of a run directory (zero file reads, zero git calls).
/// Deliberately excludes `work.jsonl` so unrelated work-table writes never invalidate
/// cached run entries; notes overlays are applied separately only when notes exist.
pub fn run_sig(run: &Path, _work_sig: &str) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(256);
    let mut path = run.to_path_buf();
    for (idx, name) in [
        "meta.json",
        "summary.json",
        "exit_code",
        ".applied",
        ".applied-cleaned",
        ".delivered",
        ".truncated",
        ".sync-base",
        ".generate-pending",
        ".waiting",
        "review.json",
        "card.json",
        "premerge.json",
        "stall-warning.json",
        "missing-objects.json",
        "result.md",
        "appends.json",
        "pending-reply.json",
        "sign.json",
    ]
    .iter()
    .enumerate()
    {
        if idx > 0 {
            out.push('|');
        }
        path.push(name);
        match fs::metadata(&path) {
            Ok(m) => {
                let _ = write!(out, "{}.{}:{}", m.mtime(), m.mtime_nsec(), m.len());
            }
            Err(_) => out.push('-'),
        }
        path.pop();
    }
    out
}

fn run_key(run: &Path) -> String {
    fs::canonicalize(run)
        .unwrap_or_else(|_| run.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Strictly lock-free read of `<state>/index.json`. Returns an empty skeleton if missing/corrupt.
pub fn load_index(state: &Path) -> Value {
    let v = json(index_path(state));
    if v.is_object()
        && v["runs"].is_object()
        && v["schemaVersion"].as_u64() == Some(SCHEMA_VERSION)
    {
        v
    } else {
        json!({
            "schemaVersion": SCHEMA_VERSION,
            "updatedAt": "",
            "seq": 0,
            "runs": {}
        })
    }
}

/// Returns true if `<state>/index.json` is missing, corrupt, has a mismatched `schemaVersion`,
/// or contains pre-6.33 entries lacking the `meta` block. Only `_gc-worker` acts on this.
pub fn needs_rebuild(state: &Path) -> bool {
    let path = index_path(state);
    if !path.is_file() {
        return true;
    }
    let Ok(raw) = fs::read_to_string(&path) else {
        return true;
    };
    let Ok(v) = serde_json::from_str::<Value>(&raw) else {
        return true;
    };
    if !v.is_object()
        || v["schemaVersion"].as_u64() != Some(SCHEMA_VERSION)
        || !v["runs"].is_object()
    {
        return true;
    }
    v["runs"]
        .as_object()
        .is_some_and(|m| m.values().any(|entry| !entry["meta"].is_object()))
}

/// Fast lock-free lookup of a run's `startedNs` from `index.json` (zero `meta.json` opens on hit).
pub fn cached_started_ns(run: &Path, index: &Value) -> Option<u64> {
    let raw = run.to_string_lossy();
    let entry = index["runs"]
        .get(raw.as_ref())
        .or_else(|| {
            let key = run_key(run);
            if key == raw {
                None
            } else {
                index["runs"].get(&key)
            }
        })?;
    entry["startedNs"].as_u64()
}

/// Fast lock-free, zero-side-effect `(status, meta)` lookup backed by `index.json`.
/// Uses cached entry for finished runs whose stat `sig` still matches; recomputes in-memory
/// for active runs, missing entries, or runs edited externally / by an older CLI.
#[allow(dead_code)]
pub fn status_and_meta_cached(run: &Path, index: &Value, work_sig: &str) -> (Value, Value) {
    status_and_meta_cached_with_work(run, index, work_sig, None)
}

fn status_and_meta_cached_with_work(
    run: &Path,
    index: &Value,
    work_sig: &str,
    work_ctx: Option<&runs::StatusWorkCtx<'_>>,
) -> (Value, Value) {
    let raw = run.to_string_lossy();
    let entry = index["runs"]
        .get(raw.as_ref())
        .or_else(|| {
            let key = run_key(run);
            if key == raw {
                None
            } else {
                index["runs"].get(&key)
            }
        });
    if let Some(entry) = entry {
        let cached_state = s(&entry["status"], "state");
        if !cached_state.is_empty()
            && !runs::active(cached_state)
            && entry["status"].is_object()
            && entry["meta"].is_object()
            && s(entry, "sig") == run_sig(run, work_sig)
        {
            return (entry["status"].clone(), entry["meta"].clone());
        }
    }
    let st = match work_ctx {
        Some(ctx) => runs::status_with_work_ctx(run, ctx),
        None => runs::status(run),
    };
    (st, runs::index_meta(run))
}

/// Fast lock-free, zero-side-effect status lookup backed by `index.json`.
pub fn status_cached(run: &Path, index: &Value, work_sig: &str) -> Value {
    let raw = run.to_string_lossy();
    let entry = index["runs"]
        .get(raw.as_ref())
        .or_else(|| {
            let key = run_key(run);
            if key == raw {
                None
            } else {
                index["runs"].get(&key)
            }
        });
    if let Some(entry) = entry {
        let cached_state = s(&entry["status"], "state");
        if !cached_state.is_empty()
            && !runs::active(cached_state)
            && entry["status"].is_object()
            && s(entry, "sig") == run_sig(run, work_sig)
        {
            return entry["status"].clone();
        }
    }
    runs::status(run)
}

fn repo_for_run_status(run: &Path, status: &Value) -> String {
    let meta = json(run.join("meta.json"));
    let src = s(&meta["worktree"], "source");
    let raw = if !src.is_empty() {
        src
    } else if !s(&meta, "top").is_empty() {
        s(&meta, "top")
    } else if !s(&meta, "workdir").is_empty() {
        s(&meta, "workdir")
    } else {
        s(status, "dir")
    };
    if raw.is_empty() {
        return String::new();
    }
    let p = Path::new(raw);
    fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

/// Upsert a single run into `<state>/index.json` (computes status outside lock, then commits
/// under `<state>/.state.lock` in <1ms). Must only be called from write paths.
pub fn upsert_run(run: &Path) {
    if !run.join("meta.json").is_file() {
        return;
    }
    let state = state_dir();
    let meta = json(run.join("meta.json"));
    let started_ns = meta["startedNs"].as_u64().unwrap_or(0);
    let status = runs::status(run);
    let idx_meta = runs::index_meta(run);
    let key = run_key(run);
    let repo = repo_for_run_status(run, &status);
    let runs_root_str = run
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let Ok(_guard) = crate::locks::acquire_state(&state) else {
        return;
    };
    let wsig = work_file_sig(&state);
    let sig = run_sig(run, &wsig);
    upsert_entry_locked(
        &state,
        &key,
        &repo,
        &runs_root_str,
        started_ns,
        &sig,
        status,
        idx_meta,
    );
}

/// Upsert a pre-built run status while caller ALREADY holds `<state>/.state.lock`.
/// Zero subprocesses, <1ms.
pub fn upsert_run_locked(state: &Path, run: &Path, repo: &str, status: Value) {
    let key = run_key(run);
    let started_ns = json(run.join("meta.json"))["startedNs"].as_u64().unwrap_or(0);
    let idx_meta = runs::index_meta(run);
    let runs_root_str = run
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let wsig = work_file_sig(state);
    let sig = run_sig(run, &wsig);
    upsert_entry_locked(
        state,
        &key,
        repo,
        &runs_root_str,
        started_ns,
        &sig,
        status,
        idx_meta,
    );
}

#[allow(clippy::too_many_arguments)]
fn upsert_entry_locked(
    state: &Path,
    key: &str,
    repo: &str,
    runs_root: &str,
    started_ns: u64,
    sig: &str,
    status: Value,
    idx_meta: Value,
) {
    upsert_entry_locked_at(
        state,
        key,
        repo,
        runs_root,
        started_ns,
        sig,
        status,
        idx_meta,
        epoch() as i64,
    );
}

#[allow(clippy::too_many_arguments)]
fn upsert_entry_locked_at(
    state: &Path,
    key: &str,
    repo: &str,
    runs_root: &str,
    started_ns: u64,
    sig: &str,
    status: Value,
    idx_meta: Value,
    now_ep: i64,
) {
    let _ = fs::create_dir_all(state);
    let mut doc = load_index(state);
    if !doc["runs"].is_object() {
        doc["runs"] = json!({});
    }
    doc["schemaVersion"] = json!(SCHEMA_VERSION);
    doc["updatedAt"] = json!(iso());
    doc["seq"] = json!(crate::events::latest_seq());
    let entry = json!({
        "sig": sig,
        "repo": repo,
        "runsRoot": runs_root,
        "startedNs": started_ns,
        "status": status,
        "meta": idx_meta,
    });
    if let Some(map) = doc["runs"].as_object_mut() {
        // Pure in-memory 7-day retention pruning: ZERO per-entry `stat()` inside `.state.lock`.
        // Deleted run directories are pruned out-of-lock by `_gc-worker` (`prune_stale_in`).
        map.retain(|k, v| k == key || should_retain_in_index(v, now_ep));
        if should_retain_in_index(&entry, now_ep) {
            map.insert(key.to_string(), entry);
        } else {
            map.remove(key);
        }
    }
    let _ = write_json(index_path(state), &doc);
}

/// Remove missing run directories and >7d terminal entries from `<state>/index.json`.
/// Performs all filesystem `stat()` checks OUTSIDE `.state.lock` so the global lock is only
/// held briefly for the final atomic commit when entries actually need pruning.
pub fn prune_stale_in(state: &Path) {
    prune_stale_in_at(state, epoch() as i64);
}

fn is_stale_applied_cleaned_shell(run_dir: &Path, entry: &Value, now_ep: i64) -> bool {
    let marker = run_dir.join(".applied-cleaned");
    if !marker.exists() {
        return false;
    }
    let ts = entry_reference_epoch(entry)
        .or_else(|| fs::metadata(&marker).ok().map(|m| m.mtime()))
        .or_else(|| fs::metadata(run_dir.join("meta.json")).ok().map(|m| m.mtime()));
    ts.is_some_and(|t| now_ep > 0 && now_ep - t > INDEX_RETENTION_SECS)
}

pub(crate) fn prune_stale_in_at(state: &Path, now_ep: i64) -> usize {
    let doc = load_index(state);
    let Some(map) = doc["runs"].as_object() else {
        return 0;
    };
    let mut to_remove: HashSet<String> = HashSet::new();
    for (k, v) in map {
        let run_dir = Path::new(k);
        if !should_retain_in_index(v, now_ep)
            || !run_dir.join("meta.json").is_file()
            || is_stale_applied_cleaned_shell(run_dir, v, now_ep)
        {
            to_remove.insert(k.clone());
        }
    }
    if to_remove.is_empty() {
        return 0;
    }
    let Ok(_guard) = crate::locks::acquire_state(state) else {
        return 0;
    };
    let mut latest = load_index(state);
    let mut removed = 0usize;
    if let Some(latest_map) = latest["runs"].as_object_mut() {
        let before = latest_map.len();
        latest_map.retain(|k, v| !to_remove.contains(k) && should_retain_in_index(v, now_ep));
        removed = before.saturating_sub(latest_map.len());
    }
    if removed > 0 {
        latest["schemaVersion"] = json!(SCHEMA_VERSION);
        latest["updatedAt"] = json!(iso());
        latest["seq"] = json!(crate::events::latest_seq());
        let _ = write_json(index_path(state), &latest);
    }
    removed
}

/// Remove a cleaned run from `<state>/index.json` under `<state>/.state.lock`.
pub fn remove_run(run: &Path) {
    let state = state_dir();
    let key = run_key(run);
    let raw_key = run.to_string_lossy().into_owned();
    let Ok(_guard) = crate::locks::acquire_state(&state) else {
        return;
    };
    let mut doc = load_index(&state);
    doc["schemaVersion"] = json!(SCHEMA_VERSION);
    doc["updatedAt"] = json!(iso());
    doc["seq"] = json!(crate::events::latest_seq());
    if let Some(map) = doc["runs"].as_object_mut() {
        map.remove(&key);
        map.remove(&raw_key);
    }
    let _ = write_json(index_path(&state), &doc);
}

/// Rebuild `<state>/index.json` from all known repositories and runs (retaining active runs
/// plus terminal runs from the last 7 days; older history stays on disk/archive).
pub fn rebuild_all() {
    let state = state_dir();
    let wsig = work_file_sig(&state);
    let now_ep = epoch() as i64;
    let repos = discover_snapshot_repos(&state, &[], None);
    let mut entries = serde_json::Map::new();
    for (repo_path, runs_dir) in repos {
        let repo_str = repo_path.to_string_lossy().into_owned();
        let runs_root_str = runs_dir.to_string_lossy().into_owned();
        for run in runs::all_runs_in(&runs_dir) {
            let key = run_key(&run);
            let started_ns = json(run.join("meta.json"))["startedNs"].as_u64().unwrap_or(0);
            let st = runs::status(&run);
            let idx_meta = runs::index_meta(&run);
            let sig = run_sig(&run, &wsig);
            let entry = json!({
                "sig": sig,
                "repo": repo_str,
                "runsRoot": runs_root_str,
                "startedNs": started_ns,
                "status": st,
                "meta": idx_meta,
            });
            if should_retain_in_index(&entry, now_ep) {
                entries.insert(key, entry);
            }
        }
    }
    let Ok(_guard) = crate::locks::acquire_state(&state) else {
        return;
    };
    let doc = json!({
        "schemaVersion": SCHEMA_VERSION,
        "updatedAt": iso(),
        "seq": crate::events::latest_seq(),
        "runs": Value::Object(entries),
    });
    let _ = write_json(index_path(&state), &doc);
}

fn repo_from_runs_dir(runs_dir: &Path) -> Option<PathBuf> {
    let comps: Vec<&str> = runs_dir
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    if comps.len() >= 4 {
        let tail = &comps[comps.len() - 3..];
        if tail == [".local", "run", "delegate"] || tail == [".local", "run", "pi"] {
            return runs_dir
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .map(Path::to_path_buf);
        }
    }
    None
}

/// Discover `(repo_root, runs_dir)` pairs lock-free and side-effect-free.
pub fn discover_snapshot_repos(
    state: &Path,
    explicit_repos: &[PathBuf],
    _root: Option<&Path>,
) -> Vec<(PathBuf, PathBuf)> {
    let mut out: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut seen_runs: HashSet<PathBuf> = HashSet::new();

    let mut push_pair = |repo: PathBuf, runs_dir: PathBuf| {
        let canon_runs = fs::canonicalize(&runs_dir).unwrap_or(runs_dir);
        if seen_runs.insert(canon_runs.clone()) {
            let canon_repo = fs::canonicalize(&repo).unwrap_or(repo);
            out.push((canon_repo, canon_runs));
        }
    };

    if !explicit_repos.is_empty() {
        for repo in explicit_repos {
            let runs_dir = if !setting("RUNS", "").is_empty() && explicit_repos.len() == 1 {
                PathBuf::from(setting("RUNS", ""))
            } else {
                repo.join(".local/run/delegate")
            };
            push_pair(repo.clone(), runs_dir);
        }
        return out;
    }

    // 1. Current repo / DELEGATE_RUNS
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let cur_runs = runs_root();
    let cur_repo = git_top_fast(&cwd)
        .or_else(|| repo_from_runs_dir(&cur_runs))
        .unwrap_or_else(|| cwd.clone());
    if cur_runs.is_dir() {
        push_pair(cur_repo, cur_runs);
    }

    // 2. Machine repo registry (`state/repos.json`)
    let repos_doc = json(state.join("repos.json"));
    if let Some(map) = repos_doc["repos"].as_object() {
        for entry in map.values() {
            let runs_str = s(entry, "runs");
            if runs_str.is_empty() {
                continue;
            }
            let rdir = PathBuf::from(runs_str);
            if !rdir.is_dir() {
                continue;
            }
            let repo_str = s(entry, "repo");
            let repo_p = if !repo_str.is_empty() {
                PathBuf::from(repo_str)
            } else {
                repo_from_runs_dir(&rdir).unwrap_or_else(|| rdir.clone())
            };
            push_pair(repo_p, rdir);
        }
    }

    // 3. Live slot files under state_dir
    if let Ok(rd) = fs::read_dir(state) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("slot") {
                continue;
            }
            let raw = read(&p);
            let run_dir = PathBuf::from(raw.trim());
            if !run_dir.join("meta.json").is_file() {
                continue;
            }
            if let Some(parent) = run_dir.parent() {
                let meta = json(run_dir.join("meta.json"));
                let repo_p = repo_from_runs_dir(parent)
                    .or_else(|| {
                        let src = s(&meta["worktree"], "source");
                        let raw_r = if !src.is_empty() {
                            src
                        } else if !s(&meta, "top").is_empty() {
                            s(&meta, "top")
                        } else {
                            s(&meta, "workdir")
                        };
                        (!raw_r.is_empty()).then(|| PathBuf::from(raw_r))
                    })
                    .unwrap_or_else(|| parent.to_path_buf());
                push_pair(repo_p, parent.to_path_buf());
            }
        }
    }

    out
}

/// `delegate snapshot --json [--redact] [--all] [--repo <PATH>...] [--root <DIR>] [--events-limit <N>]`
/// Zero locks, zero disk writes, zero child processes.
pub fn snapshot_command(args: &[String]) -> Res<i32> {
    let mut explicit_repos: Vec<PathBuf> = Vec::new();
    let mut root: Option<PathBuf> = None;
    let mut events_limit: usize = 200;
    let mut show_all = false;
    let mut redact = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {}
            "--redact" => redact = true,
            "--all" => show_all = true,
            "--repo" => {
                i += 1;
                let v = args.get(i).ok_or("argument --repo: expected a path")?;
                explicit_repos.push(PathBuf::from(v));
            }
            "--root" => {
                i += 1;
                let v = args.get(i).ok_or("argument --root: expected a path")?;
                root = Some(PathBuf::from(v));
            }
            "--events-limit" => {
                i += 1;
                let v = args
                    .get(i)
                    .ok_or("argument --events-limit: expected a number")?;
                events_limit = v
                    .parse::<usize>()
                    .map_err(|_| format!("invalid --events-limit: {v}"))?;
            }
            other => {
                return Err(unrecognized_arg(
                    other,
                    &[
                        "--json",
                        "--redact",
                        "--all",
                        "--repo",
                        "--root",
                        "--events-limit",
                    ],
                    "snapshot",
                ));
            }
        }
        i += 1;
    }

    let payload = if redact {
        build_snapshot_value_with_options(&explicit_repos, root.as_deref(), events_limit, show_all, true)
    } else {
        build_snapshot_value(&explicit_repos, root.as_deref(), events_limit, show_all)
    };
    println!("{payload}");
    Ok(0)
}

/// Build the unified snapshot JSON document in-process (zero locks, zero disk writes, zero subprocesses).
/// Shared directly by `rway snapshot --json` and the in-process `rway tui` worker.
pub fn build_snapshot_value(
    explicit_repos: &[PathBuf],
    root: Option<&Path>,
    events_limit: usize,
    show_all: bool,
) -> Value {
    build_snapshot_value_with_options(explicit_repos, root, events_limit, show_all, false)
}

pub fn build_snapshot_value_with_options(
    explicit_repos: &[PathBuf],
    root: Option<&Path>,
    events_limit: usize,
    show_all: bool,
    redact: bool,
) -> Value {
    let _json_cache = ReadonlyJsonCacheGuard::enter();
    let state = state_dir();
    let now_ts = epoch() as i64;
    let index = load_index(&state);
    let wsig = work_file_sig(&state);
    let repos = discover_snapshot_repos(&state, explicit_repos, root);
    let lane = crate::lane::status_json_readonly().unwrap_or_else(|_| json!({}));

    struct RawSnapshotGroup {
        repo_path: PathBuf,
        runs_dir: PathBuf,
        run_pairs: Vec<(PathBuf, Value)>,
        cleaned_notes: Vec<Value>,
    }

    // Load work.jsonl once up front so the runs loop, cleaned notes, wave blockers, and
    // `build_unified_work_view` all share the same in-memory snapshot.
    let work_struct_items = crate::work::load_readonly_in(&state);
    let any_notes_exist = work_struct_items.iter().any(|w| !w.followups.is_empty());

    let mut raw_groups: Vec<RawSnapshotGroup> = Vec::new();
    let mut all_seen_runs: BTreeMap<String, Value> = BTreeMap::new();
    let mut all_run_dirs: Vec<PathBuf> = Vec::new();
    let mut precomputed_statuses: std::collections::HashMap<PathBuf, Value> =
        std::collections::HashMap::new();
    let mut superseded_ids: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut head_cache: std::collections::HashMap<PathBuf, Option<String>> =
        std::collections::HashMap::new();
    for (repo_path, runs_dir) in repos {
        let run_dirs = runs::all_runs_in_with_index(&runs_dir, &index);
        let work_ctx = runs::StatusWorkCtx {
            items: &work_struct_items,
            any_notes: any_notes_exist,
            all_runs: &run_dirs,
        };
        let mut run_pairs = Vec::with_capacity(run_dirs.len());
        for run in &run_dirs {
            let (mut st, idx_meta) =
                status_and_meta_cached_with_work(run, &index, &wsig, Some(&work_ctx));
            for key in [
                "resultReadAt",
                "appliedAt",
                "repliedAt",
                "repliedBy",
                "continuedBy",
                "supersededBy",
                "scoutAdoptedBy",
                "workClosedAt",
            ] {
                if s(&st, key).is_empty() && !s(&idx_meta, key).is_empty() {
                    st[key] = idx_meta[key].clone();
                }
            }
            if runs::is_applied_marker(run)
                || (!run.join(".generate-pending").exists()
                    && (b(&idx_meta, "appliedCleaned") || !s(&st, "appliedAt").is_empty()))
            {
                st["applied"] = json!(true);
            }
            crate::premerge::overlay_live_status(&mut st, run, &mut head_cache);
            let rid = s(&st, "run").to_string();
            let parent_id = s(&st, "parent").to_string();
            if !parent_id.is_empty() {
                superseded_ids.insert(parent_id);
            }
            if !rid.is_empty() {
                all_seen_runs.insert(rid, st.clone());
            }
            all_run_dirs.push(run.clone());
            precomputed_statuses.insert(run.clone(), st.clone());
            run_pairs.push((run.clone(), st));
        }
        let cleaned_notes: Vec<Value> = crate::notes::cleaned_pending_chains_for_root_with_items(
            &runs_dir,
            &run_dirs,
            &work_struct_items,
            any_notes_exist,
        )
        .into_iter()
        .map(|c| crate::output::cleaned_note_json(&c))
        .collect();
        raw_groups.push(RawSnapshotGroup {
            repo_path,
            runs_dir,
            run_pairs,
            cleaned_notes,
        });
    }

    let work_overlays = crate::work::collect_active_run_overlays(&work_struct_items, now_ts);

    // Strictly zero-lock, zero-disk-write, zero-git ETA projection for snapshot & TUI.
    let eta_model = crate::speed::load_or_refresh_eta_model_in(&state, now_ts, false);
    let eta_ctx = crate::eta::LiveContext::capture_readonly_with_work(
        &state,
        now_ts,
        &all_run_dirs,
        precomputed_statuses,
        Some(&lane),
        &work_struct_items,
    );
    let all_runs_by_id: std::collections::HashMap<String, &Value> = all_seen_runs
        .iter()
        .map(|(k, v)| (k.clone(), v))
        .collect();
    let superseded_id_refs: std::collections::HashSet<&str> =
        superseded_ids.iter().map(String::as_str).collect();
    let mut wave_etas: Vec<crate::eta::RunEta> = Vec::new();
    let discovered_repo_paths: Vec<PathBuf> =
        raw_groups.iter().map(|g| g.repo_path.clone()).collect();
    let mut repo_groups = Vec::with_capacity(raw_groups.len());
    for RawSnapshotGroup {
        repo_path,
        runs_dir,
        run_pairs,
        cleaned_notes,
    } in raw_groups
    {
        let mut run_statuses = Vec::with_capacity(run_pairs.len());
        for (run, mut st) in run_pairs {
            let st_str = s(&st, "state");
            let rid = s(&st, "run").to_string();
            let is_live = runs::active(st_str);
            let is_superseded = crate::hook_check::is_run_superseded_ref(
                &st,
                &rid,
                &superseded_id_refs,
                &all_runs_by_id,
            );
            let is_applied = b(&st, "applied") || !s(&st, "appliedAt").trim().is_empty();
            let is_cleaned = b(&st, "cleaned") || st_str == "cleaned";
            let is_replied = is_superseded || !s(&st, "repliedAt").trim().is_empty();
            let is_adopted_scout =
                !s(&st, "scoutAdoptedBy").trim().is_empty() || b(&st, "scoutAdopted");
            let is_work_closed = !s(&st, "workClosedAt").trim().is_empty();
            let is_question =
                b(&st, "question") && !is_replied && !is_adopted_scout && !is_work_closed;
            let result_read = !s(&st, "resultReadAt").trim().is_empty();
            let mode = s(&st, "mode");
            let wid = s(&st, "workId").to_string();
            let zero_change = crate::hook_check::is_zero_change_delivery_ref(&st, &all_runs_by_id);
            let is_actionable_terminal = !is_live
                && !is_adopted_scout
                && !is_work_closed
                && ((st_str == "blocked_mainline"
                    && !is_applied
                    && !is_cleaned
                    && !is_superseded)
                    || crate::hook_check::is_run_pending_actionable(
                        st_str,
                        mode,
                        is_applied,
                        is_cleaned,
                        is_question,
                        result_read,
                        is_superseded,
                        zero_change,
                    ));
            let active_claim = if is_actionable_terminal {
                work_overlays.claim_for(&rid, &wid)
            } else {
                None
            };
            let active_defer = if is_actionable_terminal {
                work_overlays.defer_for(&rid, &wid)
            } else {
                None
            };
            let is_claimed_run = active_claim.is_some();
            let is_deferred_run = active_defer.is_some();
            if let Some(c) = active_claim {
                st["claim"] = json!({
                    "note": c.note,
                    "at": c.at,
                    "until": c.until,
                    "workId": c.work_id,
                    "label": crate::work::active_claim_label(&c.note, &c.at, now_ts),
                });
            }
            if let Some(d) = active_defer {
                st["defer"] = json!({
                    "reason": d.reason,
                    "until": d.until,
                    "workId": d.work_id,
                    "label": crate::work::active_defer_label(&d.reason, &d.until, now_ts),
                });
            }
            if is_live || is_actionable_terminal || is_claimed_run || is_deferred_run {
                let re = crate::eta::estimate_run_with_status(&run, &st, &eta_model, &eta_ctx);
                let skip_zero_change_merge = zero_change
                    && re
                        .blocker
                        .as_ref()
                        .is_some_and(|bl| bl.kind == crate::eta::BlockerKind::ControllerMerge);
                if re.stage != crate::eta::Stage::Done && !skip_zero_change_merge {
                    st["eta"] = re.to_json();
                }
                if is_live
                    || (is_actionable_terminal
                        && !is_deferred_run
                        && !is_claimed_run
                        && re.stage != crate::eta::Stage::Done
                        && !skip_zero_change_merge)
                {
                    wave_etas.push(re);
                }
            }
            run_statuses.push(st);
        }
        repo_groups.push(json!({
            "path": repo_path.to_string_lossy(),
            "runsDir": runs_dir.to_string_lossy(),
            "runs": run_statuses,
            "cleanedNotes": cleaned_notes,
        }));
    }

    let events_tail = crate::events::read_tail_in(&state, events_limit);
    let events_all = events_tail.events;
    let seq = crate::events::latest_seq().max(events_tail.latest_seq.unwrap_or(0));
    let unified_work = crate::work::build_unified_work_view(
        work_struct_items,
        &state,
        now_ts,
        &crate::repo_scope::RepoScope::All,
        &eta_model,
        &eta_ctx,
        true,
    );
    let work_items = unified_work.snapshot_items_json;
    let work_dag_json = unified_work
        .dag_eta
        .as_ref()
        .map(crate::eta::DagEtaSummary::to_json)
        .unwrap_or_else(|| {
            crate::eta::estimate_work_dag_in(&[], None, &eta_model, &eta_ctx).to_json()
        });
    let dag_queue = filter_snapshot_dag_queue(crate::dag_queue::load_items(&state), now_ts, show_all);
    let queue_dag = crate::eta::estimate_queue_dag_in(&dag_queue, None, &eta_model, &eta_ctx);
    let eta_summary = json!({
        "wave": crate::eta::summarize_wave_eta(&wave_etas, now_ts),
        "work": work_dag_json,
        "queue": queue_dag.to_json(),
    });
    let merges = crate::merge::load_merge_reports(None);
    let candidates = crate::radar::load_all_candidates(None);
    let precollected_usage = crate::usage::collect_snapshot_usage_7d(now_ts);
    let agy_accounts = crate::agy_accounts::snapshot_json_fast_with_usage(Some(&precollected_usage));
    let analytics_bundle = crate::usage::tui_analytics_and_deliveries_with_usage(
        &state,
        &all_seen_runs,
        &unified_work.items,
        now_ts,
        Some(&precollected_usage),
    );

    let all_run_refs: Vec<&Value> = repo_groups
        .iter()
        .filter_map(|g| g["runs"].as_array())
        .flatten()
        .collect();
    let (mut pulse, mut alerts) = crate::pulse::compute_pulse_and_alerts(
        &all_run_refs,
        &work_items,
        &agy_accounts,
        analytics_bundle.merged_today,
        now_ts,
    );
    let disk_health = crate::disk::inspect_readonly_with_runs(
        &state,
        &cache_dir(),
        &all_run_dirs,
        Some(eta_ctx.precomputed_statuses()),
        now_ts,
    );
    crate::pulse::append_disk_alerts(&mut pulse, &mut alerts, &disk_health);
    if let Some(colab_snap) = crate::colab::inspect_readonly_in(&cache_dir(), now_ts) {
        crate::pulse::append_colab_auth_alerts(&mut pulse, &mut alerts, &colab_snap);
    }

    let table_repos = collect_snapshot_table_repos(
        &state,
        explicit_repos,
        root,
        &discovered_repo_paths,
        &unified_work.items,
    );
    let tables_json = collect_snapshot_tables_and_alerts(
        &state,
        &table_repos,
        &unified_work.items,
        now_ts,
        &mut pulse,
        &mut alerts,
    );

    let alerts_json: Vec<Value> = alerts
        .iter()
        .map(crate::pulse::ActiveAlert::to_json)
        .collect();

    let drop_snap = crate::owner_drop::inspect_readonly(&state, &unified_work.items, root);
    let gpu_snap = crate::gpu::inspect_readonly_in(&state, &cache_dir(), now_ts);
    let mut payload = json!({
        "schemaVersion": SCHEMA_VERSION,
        "generatedAt": iso(),
        "seq": seq,
        "repos": repo_groups,
        "work": work_items,
        "events": events_all,
        "eventsHasMore": events_tail.has_earlier,
        "eventsEarliestSeq": events_tail.earliest_seq,
        "lane": lane,
        "dagQueue": dag_queue,
        "merges": merges,
        "candidates": candidates,
        "tables": tables_json,
        "agyAccounts": agy_accounts,
        "analytics": analytics_bundle.analytics,
        "recentDeliveries": analytics_bundle.recent_deliveries,
        "pulse": pulse.to_json(),
        "alerts": alerts_json,
        "eta": eta_summary,
        "diskHealth": disk_health.to_json(),
    });
    if let Some(ref gpus) = gpu_snap {
        payload["gpus"] = gpus.to_snapshot_json();
    }
    if !drop_snap.pending.is_empty() {
        payload["ownerDrops"] = json!(drop_snap
            .pending
            .iter()
            .map(|d| d.to_json())
            .collect::<Vec<_>>());
    }
    if !drop_snap.diagnostics.is_empty() {
        payload["ownerDropWarnings"] = json!(drop_snap
            .diagnostics
            .iter()
            .map(|d| d.to_json())
            .collect::<Vec<_>>());
    }
    if redact {
        redact_snapshot_value(&payload, &unified_work.items)
    } else {
        payload
    }
}

fn is_run_converged_or_terminal(r: &Value) -> bool {
    b(r, "applied")
        || !s(r, "appliedAt").trim().is_empty()
        || b(r, "cleaned")
        || !s(r, "repliedAt").trim().is_empty()
        || b(r, "superseded")
        || !s(r, "supersededBy").trim().is_empty()
        || !s(r, "workClosedAt").trim().is_empty()
        || !s(r, "finishedAt").trim().is_empty()
}

fn redact_active_run_stage(r: &Value) -> Option<&'static str> {
    let eta_stage = s(&r["eta"], "stage").trim();
    match eta_stage {
        "capacity_queue" => return Some("capacity_queue"),
        "agent_work" => return Some("agent_work"),
        "lane_queue" => return Some("lane_queue"),
        "accept" => return Some("accept"),
        "review_parallel" => return Some("review_parallel"),
        "rework" => return Some("rework"),
        "premerge" => return Some("premerge"),
        "merge_wait" => return Some("merge_wait"),
        "blocked" => return Some("blocked"),
        "review" => return Some("review"),
        _ => {}
    }
    let state = s(r, "state").trim();
    match state {
        "running" => Some("running"),
        "starting" => Some("starting"),
        "waiting" => Some("waiting"),
        "scouting" => Some("scouting"),
        "queued" => Some("queued"),
        "blocked_mainline" => Some("blocked_mainline"),
        _ => None,
    }
}

/// Deterministic whitelist-only redaction for `rway snapshot --json --redact`.
/// Physically strips repo paths, runsDir, agyAccounts, analytics, diskHealth, gpus,
/// ownerDrops, Qxx/Dxxx titles/bodies, private work items, private waitOn IDs, and all
/// commands/logs/stack traces.
pub(crate) fn redact_snapshot_value(payload: &Value, work_items: &[crate::work::WorkItem]) -> Value {
    use crate::redact::{
        derive_run_stage_detail, has_valid_stall_warning, is_public_work_item,
        redact_eta_from_nested, sanitize_iso_timestamp, whitelist_blocker_kind,
        PublicWaveAccumulator, PublicWorkContext, RedactedActiveRun,
    };

    let mut pulse_obj = serde_json::Map::new();
    if let Some(p) = payload.get("pulse").and_then(Value::as_object) {
        for key in [
            "ownerOpen",
            "controllerPending",
            "stalePending",
            "runningRuns",
            "queuedRuns",
            "workActivePool",
            "workDeferred",
            "staleDeferCount",
            "workTimed",
            "mergedToday",
            "pendingHasUrgent",
            "quotaAlert",
            "p0Alert",
        ] {
            if let Some(v) = p.get(key) {
                if v.is_number() || v.is_boolean() {
                    pulse_obj.insert(key.to_string(), v.clone());
                }
            }
        }
    }
    let waiting_owner_count = payload["pulse"]["ownerOpen"].as_u64().unwrap_or(0);

    let mut run_stage_by_id: std::collections::HashMap<&str, &str> = std::collections::HashMap::new();
    if let Some(repos) = payload.get("repos").and_then(Value::as_array) {
        for rg in repos {
            if let Some(runs) = rg.get("runs").and_then(Value::as_array) {
                for r in runs {
                    let rid = {
                        let a = s(r, "id");
                        if !a.is_empty() { a } else { s(r, "run") }
                    };
                    let stage = s(&r["eta"], "stage");
                    if !rid.is_empty() && !stage.is_empty() {
                        run_stage_by_id.insert(rid, stage);
                    }
                }
            }
        }
    }

    let mut work_json_by_id: std::collections::HashMap<&str, &Value> = std::collections::HashMap::new();
    if let Some(w_arr) = payload.get("work").and_then(Value::as_array) {
        for wj in w_arr {
            let wid = s(wj, "id");
            if !wid.is_empty() {
                work_json_by_id.insert(wid, wj);
            }
        }
    }

    let public_ctx = PublicWorkContext::from_work_items(work_items);

    let mut redacted_work: Vec<Value> = Vec::new();
    for w in work_items {
        if !is_public_work_item(w) {
            continue;
        }
        let wj_opt = work_json_by_id.get(w.id.as_str()).copied();
        let active_run = wj_opt
            .and_then(|wj| wj["eta"]["activeRun"].as_str())
            .filter(|x| !x.is_empty())
            .or_else(|| w.latest_run_id());
        let active_stage: Value = active_run
            .and_then(|rid| run_stage_by_id.get(rid).copied())
            .map(|st| json!(st))
            .unwrap_or(Value::Null);
        let goal_summary: Value = match &w.goal {
            Some(g) => {
                let mut gs = json!({
                    "status": g.status,
                    "round": g.round,
                    "stagnantRounds": g.stagnant_rounds,
                });
                if let Some(best) = g.best_primary {
                    gs["bestPrimary"] = json!(best);
                }
                if let Some(ref lp) = g.last_primary {
                    gs["primary"] = json!({
                        "name": lp.name,
                        "value": lp.value,
                        "target": lp.target,
                        "dir": lp.dir,
                    });
                }
                gs
            }
            None => Value::Null,
        };
        let blocker_kind = wj_opt
            .and_then(|wj| wj["eta"]["blocker"]["kind"].as_str())
            .and_then(whitelist_blocker_kind);
        let work_eta = wj_opt.and_then(|wj| redact_eta_from_nested(&wj["eta"], "remaining"));
        let mut filtered_wait_on: Vec<String> = Vec::new();
        for cond in &w.wait_on {
            let candidate = cond
                .strip_prefix("work_closed:")
                .or_else(|| cond.strip_prefix("work_applied:"))
                .unwrap_or(cond.as_str())
                .trim();
            if public_ctx.is_public_work(candidate)
                && !filtered_wait_on.iter().any(|x| x == candidate)
            {
                filtered_wait_on.push(candidate.to_string());
            }
        }
        redacted_work.push(json!({
            "id": w.id,
            "title": w.title,
            "product": w.product,
            "class": w.class,
            "state": w.state,
            "applied": w.applied,
            "externalRefs": w.external_refs,
            "updatedAt": w.updated_at,
            "activeStage": active_stage,
            "goalSummary": goal_summary,
            "blockerKind": blocker_kind,
            "waitOn": filtered_wait_on,
            "eta": work_eta.as_ref().map(crate::redact::RedactedEta::to_json),
        }));
    }

    let mut redacted_active_runs: Vec<RedactedActiveRun> = Vec::new();
    let mut wave_acc = PublicWaveAccumulator::default();
    if let Some(repos) = payload.get("repos").and_then(Value::as_array) {
        for rg in repos {
            if let Some(runs) = rg.get("runs").and_then(Value::as_array) {
                for r in runs {
                    let is_active = crate::pulse::is_run_active_running_state(r)
                        || crate::pulse::is_run_queued_state(r);
                    if !is_active || is_run_converged_or_terminal(r) {
                        continue;
                    }
                    let work_id_raw = s(r, "workId").trim();
                    let public_work_id = if public_ctx.is_public_work(work_id_raw) {
                        Some(work_id_raw.to_string())
                    } else {
                        None
                    };
                    let tier_raw = s(r, "tier").trim();
                    let tier = crate::agents::ALL_TIERS
                        .iter()
                        .copied()
                        .find(|&t| t == tier_raw);
                    let stage = redact_active_run_stage(r);
                    let started_at = sanitize_iso_timestamp(s(r, "startedAt"));

                    let entry = if let Some(wid) = public_work_id {
                        let stage_detail = derive_run_stage_detail(r);
                        let review_round = if matches!(stage_detail, Some("reviewing" | "reworking")) {
                            r["review"]["round"]
                                .as_u64()
                                .and_then(|v| u32::try_from(v).ok())
                                .filter(|&round| round > 0)
                        } else {
                            None
                        };
                        let queue_ahead = if stage_detail == Some("queued") {
                            r["queue"]["ahead"]
                                .as_u64()
                                .or_else(|| r["eta"]["capacityWait"]["ahead"].as_u64())
                                .or_else(|| r["eta"]["laneWait"]["ahead"].as_u64())
                                .and_then(|v| u32::try_from(v).ok())
                        } else {
                            None
                        };
                        let elapsed_seconds = if stage_detail == Some("queued") {
                            None
                        } else {
                            r.get("elapsedSeconds").and_then(Value::as_u64)
                        };
                        let stalled = has_valid_stall_warning(r);
                        let blocker_kind = r["eta"]["blocker"]["kind"]
                            .as_str()
                            .and_then(whitelist_blocker_kind);
                        let run_eta = redact_eta_from_nested(&r["eta"], "toDelivered");

                        wave_acc.record_public_run(r, blocker_kind, run_eta.as_ref());

                        RedactedActiveRun {
                            work_id: Some(wid),
                            tier,
                            stage,
                            started_at,
                            stage_detail,
                            review_round,
                            queue_ahead,
                            elapsed_seconds,
                            stalled,
                            blocker_kind,
                            eta: run_eta,
                        }
                    } else {
                        // Anonymous / private / owner / unknown run: preserve legacy 4 fields only,
                        // never populate progress fields and never include in public wave.
                        RedactedActiveRun {
                            work_id: None,
                            tier,
                            stage,
                            started_at,
                            stage_detail: None,
                            review_round: None,
                            queue_ahead: None,
                            elapsed_seconds: None,
                            stalled: false,
                            blocker_kind: None,
                            eta: None,
                        }
                    };
                    redacted_active_runs.push(entry);
                }
            }
        }
    }

    let active_runs_json: Vec<Value> = redacted_active_runs
        .iter()
        .map(RedactedActiveRun::to_json)
        .collect();
    let wave_json = wave_acc
        .finish()
        .as_ref()
        .map(crate::redact::RedactedWave::to_json);

    json!({
        "generatedAt": payload["generatedAt"],
        "seq": payload["seq"],
        "pulse": Value::Object(pulse_obj),
        "waitingOwnerCount": waiting_owner_count,
        "work": redacted_work,
        "activeRuns": active_runs_json,
        "wave": wave_json,
    })
}

fn filter_snapshot_dag_queue(items: Vec<Value>, now_ts: i64, show_all: bool) -> Vec<Value> {
    items
        .into_iter()
        .filter(|i| {
            if s(i, "status") == "cancelled" {
                return false;
            }
            if !show_all && crate::dag_queue::is_stale_dispatched(i, now_ts) {
                return false;
            }
            true
        })
        .collect()
}

fn collect_snapshot_table_repos(
    state: &Path,
    explicit_repos: &[PathBuf],
    root: Option<&Path>,
    discovered_repo_paths: &[PathBuf],
    work_items: &[crate::work::WorkItem],
) -> Vec<PathBuf> {
    if !explicit_repos.is_empty() {
        let mut set: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for p in explicit_repos {
            let k = crate::owner_drop::canonical_repo_key(&p.to_string_lossy());
            if !k.is_empty() {
                set.insert(k);
            }
        }
        return set.into_iter().map(PathBuf::from).collect();
    }
    let mut extra = discovered_repo_paths.to_vec();
    if let Some(r) = root {
        if crate::config::repo_config_path(r).is_file() {
            extra.push(r.to_path_buf());
        }
    }
    let cur_repo = std::env::current_dir()
        .ok()
        .and_then(|d| crate::repo_scope::main_repo_root_fast(&d));
    crate::tables::collect_target_repos(state, work_items, cur_repo.as_deref(), &extra)
}

/// Strictly read-only (zero locks, zero subprocesses) external table snapshot export +
/// active `high` alert ingestion into `pulse` / `alerts`.
pub(crate) fn collect_snapshot_tables_and_alerts(
    state: &Path,
    table_repos: &[PathBuf],
    work_items: &[crate::work::WorkItem],
    now_ts: i64,
    pulse: &mut crate::pulse::SnapshotPulse,
    alerts: &mut Vec<crate::pulse::ActiveAlert>,
) -> Vec<Value> {
    if table_repos.is_empty() {
        return Vec::new();
    }
    let loaded = crate::tables::inspect_repos_readonly(state, table_repos, now_ts);
    if loaded.is_empty() {
        return Vec::new();
    }
    let remind = crate::tables::TableRemindState::load(state);
    crate::pulse::append_table_alerts(pulse, alerts, &loaded, &remind, work_items, now_ts);
    crate::tables::export_snapshot_tables_json(&loaded, &remind, work_items, now_ts)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_tables_export_fields_and_pulse_alerts_handle_active_stale_broken_empty_and_missing() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-index-tables-test-{}-{}",
            std::process::id(),
            epoch()
        ));
        let _ = fs::remove_dir_all(&dir);
        let state = dir.join("state");
        let repo = dir.join("norvane");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&repo).unwrap();

        let now_ts = 1_764_000_000i64;
        let fresh_ts = format_epoch(now_ts - 120, false, "%Y-%m-%dT%H:%M:%SZ");
        let stale_ts = format_epoch(now_ts - 7200, false, "%Y-%m-%dT%H:%M:%SZ");
        let until_ts = format_epoch(now_ts + 3600, false, "%Y-%m-%dT%H:%M:%SZ");

        // Configure 5 tables: active, stale, empty, broken, missing.
        // Also attach a refreshCmd that would fail if ever executed (verifies zero-subprocess constraint).
        write_json(
            repo.join(".delegate.json"),
            &json!({
                "tables": [
                    {
                        "id": "gpu-queue",
                        "title": "GPU 训练队列",
                        "snapshotPath": "gpu.json",
                        "refreshCmd": "exit 99",
                        "hook": "high"
                    },
                    {
                        "id": "stale-qa",
                        "title": "过旧 QA 表",
                        "snapshotPath": "stale.json",
                        "hook": "high"
                    },
                    {
                        "id": "empty-tbl",
                        "title": "空表",
                        "snapshotPath": "empty.json",
                        "hook": "normal"
                    },
                    {
                        "id": "broken-tbl",
                        "title": "损坏表",
                        "snapshotPath": "broken.json",
                        "hook": "high"
                    },
                    {
                        "id": "missing-tbl",
                        "title": "尚未生成表",
                        "snapshotPath": "does-not-exist.json",
                        "hook": "high"
                    }
                ]
            }),
        )
        .unwrap();

        write_json(
            repo.join("gpu.json"),
            &json!({
                "version": 1,
                "updatedAt": fresh_ts,
                "staleAfterSeconds": 900,
                "summary": "在训 1 · 待训 2 (P0×1)",
                "alerts": [
                    {
                        "id": "8.18-idle-p0",
                        "severity": "high",
                        "message": "8.18 空闲 12m，P0 任务就绪待派",
                        "next": "uv run python scripts/train_queue.py dispatch --next",
                        "workId": "W416",
                        "detailPath": "configs/qwen3.yaml",
                        "cooldownSeconds": 1800
                    },
                    {
                        "id": "snoozed-alert",
                        "severity": "high",
                        "message": "已暂缓的高优告警",
                        "next": "noop"
                    },
                    {
                        "id": "claimed-alert",
                        "severity": "high",
                        "message": "已认领工单的高优告警",
                        "next": "noop",
                        "workId": "W417"
                    },
                    {
                        "id": "p1-normal",
                        "severity": "normal",
                        "message": "普通 P1 待派",
                        "next": "uv run train p1"
                    }
                ],
                "rows": [
                    {
                        "id": "T042",
                        "title": "qwen3-rerank-v2",
                        "state": "ready",
                        "focus": "P0 · ≥24G",
                        "next": "uv run python scripts/train_queue.py dispatch T042",
                        "workId": "W416",
                        "detail": "lr=2e-5, bs=64",
                        "detailPath": "configs/qwen3.yaml"
                    },
                    {
                        "id": "T010",
                        "title": "历史已完成实验",
                        "state": "done",
                        "focus": "eval=0.91",
                        "next": ""
                    }
                ]
            }),
        )
        .unwrap();

        write_json(
            repo.join("stale.json"),
            &json!({
                "version": 1,
                "updatedAt": stale_ts,
                "staleAfterSeconds": 900,
                "summary": "过旧摘要",
                "alerts": [{
                    "id": "stale-high",
                    "severity": "high",
                    "message": "过期告警不应进 pulse",
                    "next": "noop"
                }],
                "rows": []
            }),
        )
        .unwrap();

        write_json(
            repo.join("empty.json"),
            &json!({
                "version": 1,
                "updatedAt": fresh_ts,
                "staleAfterSeconds": 3600,
                "summary": "",
                "alerts": [],
                "rows": []
            }),
        )
        .unwrap();

        fs::write(repo.join("broken.json"), "{not-valid-json").unwrap();

        let repo_canon = crate::owner_drop::canonical_repo_key(&repo.to_string_lossy());
        let mut remind = crate::tables::TableRemindState::default();
        remind.snoozes.insert(
            crate::tables::alert_key(&repo_canon, "gpu-queue", "snoozed-alert"),
            crate::tables::SnoozeEntry {
                until: until_ts.clone(),
                until_epoch: now_ts + 3600,
                reason: "人工维护".into(),
                at: fresh_ts.clone(),
            },
        );
        remind.save(&state, now_ts).unwrap();

        let w417 = crate::work::WorkItem {
            id: "W417".to_string(),
            state: "active".to_string(),
            claim_note: "手动排障中".to_string(),
            claim_at: fresh_ts.clone(),
            claim_until: until_ts,
            ..Default::default()
        };

        // Verify `repos.json` standard `{"repos": { ... }}` discovery works too.
        write_json(
            state.join("repos.json"),
            &json!({
                "repos": {
                    repo.join(".local/run/delegate").to_string_lossy().to_string(): {
                        "repo": repo.to_string_lossy().to_string(),
                        "runs": repo.join(".local/run/delegate").to_string_lossy().to_string(),
                    }
                }
            }),
        )
        .unwrap();
        let discovered = crate::tables::collect_target_repos(&state, &[], None, &[]);
        assert!(
            discovered.iter().any(|p| crate::owner_drop::canonical_repo_key(&p.to_string_lossy()) == repo_canon),
            "collect_target_repos must discover repos from standard state/repos.json schema: {discovered:?}"
        );

        let mut pulse = crate::pulse::SnapshotPulse::default();
        let mut alerts = Vec::new();
        let tables_json = collect_snapshot_tables_and_alerts(
            &state,
            std::slice::from_ref(&repo),
            &[w417],
            now_ts,
            &mut pulse,
            &mut alerts,
        );

        // Missing table is silently omitted; remaining 4 tables are exported.
        assert_eq!(tables_json.len(), 4, "got tables: {tables_json:?}");
        assert!(tables_json.iter().all(|t| s(t, "id") != "missing-tbl"));

        // Every exported table has all required canonical keys.
        for t in &tables_json {
            let obj = t.as_object().unwrap();
            for key in [
                "repo",
                "id",
                "title",
                "summary",
                "stale",
                "error",
                "updatedAt",
                "alerts",
                "rows",
            ] {
                assert!(obj.contains_key(key), "missing key '{key}' in {t}");
            }
        }

        let gpu = tables_json.iter().find(|t| s(t, "id") == "gpu-queue").unwrap();
        assert_eq!(s(gpu, "repo"), repo_canon);
        assert_eq!(s(gpu, "title"), "GPU 训练队列");
        assert_eq!(s(gpu, "summary"), "在训 1 · 待训 2 (P0×1)");
        assert!(!b(gpu, "stale"));
        assert!(gpu["error"].is_null());
        assert_eq!(s(gpu, "updatedAt"), fresh_ts);
        assert_eq!(gpu["rows"].as_array().unwrap().len(), 2);
        assert_eq!(gpu["alerts"].as_array().unwrap().len(), 4);
        assert!(b(&gpu["alerts"][0], "active"));
        assert!(b(&gpu["alerts"][1], "snoozed"));
        assert!(!b(&gpu["alerts"][1], "active"));
        assert!(b(&gpu["alerts"][2], "claimed"));
        assert!(!b(&gpu["alerts"][2], "active"));

        let stale_t = tables_json.iter().find(|t| s(t, "id") == "stale-qa").unwrap();
        assert!(b(stale_t, "stale"));
        assert!(!b(&stale_t["alerts"][0], "active"));

        let empty_t = tables_json.iter().find(|t| s(t, "id") == "empty-tbl").unwrap();
        assert_eq!(s(empty_t, "summary"), "");
        assert!(!b(empty_t, "stale"));
        assert!(empty_t["error"].is_null());
        assert!(empty_t["alerts"].as_array().unwrap().is_empty());
        assert!(empty_t["rows"].as_array().unwrap().is_empty());

        let broken_t = tables_json.iter().find(|t| s(t, "id") == "broken-tbl").unwrap();
        assert!(!b(broken_t, "stale"));
        assert!(broken_t["error"].as_str().is_some_and(|e| e.contains("JSON")));
        assert!(broken_t["updatedAt"].is_null());

        // Pulse receives ONLY the 1 active high unsnoozed unclaimed alert.
        assert!(pulse.p0_alert);
        assert_eq!(alerts.len(), 1, "unexpected pulse alerts: {alerts:?}");
        assert_eq!(alerts[0].kind, "table_alert");
        assert_eq!(alerts[0].label, "外挂表·GPU 训练队列");
        assert!(alerts[0].message.contains("8.18 空闲 12m"));
        assert_eq!(alerts[0].target_tab, 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filter_snapshot_dag_queue_hides_cancelled_and_stale_dispatched_unless_show_all() {
        let now_ts = crate::common::iso_epoch("2026-12-02T01:48:00Z").unwrap();
        let items = vec![
            json!({
                "name": "active-pending",
                "status": "pending",
                "createdAt": "2026-11-28T00:00:00Z",
            }),
            json!({
                "name": "recent-dispatched",
                "status": "dispatched",
                "dispatchedAt": "2026-12-01T20:00:00Z",
            }),
            json!({
                "name": "stale-dispatched",
                "status": "dispatched",
                "dispatchedAt": "2026-11-29T00:00:00Z",
            }),
            json!({
                "name": "cancelled-item",
                "status": "cancelled",
                "createdAt": "2026-12-02T01:00:00Z",
            }),
        ];

        let default_filtered = filter_snapshot_dag_queue(items.clone(), now_ts, false);
        let default_names: Vec<&str> = default_filtered.iter().map(|v| s(v, "name")).collect();
        assert_eq!(default_names, vec!["active-pending", "recent-dispatched"]);

        let all_filtered = filter_snapshot_dag_queue(items, now_ts, true);
        let all_names: Vec<&str> = all_filtered.iter().map(|v| s(v, "name")).collect();
        assert_eq!(
            all_names,
            vec!["active-pending", "recent-dispatched", "stale-dispatched"]
        );
    }

    #[test]
    fn index_slimming_evicts_over_7d_cleaned_history_and_keeps_active_and_recent() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-index-slim-test-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        let runs_dir = dir.join("runs");
        let active_dir = runs_dir.join("20261120-010000-long-active");
        let recent_dir = runs_dir.join("20261202-010000-recent-done");
        let fresh_dir = runs_dir.join("20261204-010000-fresh");
        let vanished_dir = runs_dir.join("20261203-010000-vanished");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&active_dir).unwrap();
        fs::create_dir_all(&recent_dir).unwrap();
        fs::create_dir_all(&fresh_dir).unwrap();
        write_json(active_dir.join("meta.json"), &json!({"run": "long-active"})).unwrap();
        write_json(recent_dir.join("meta.json"), &json!({"run": "recent-done"})).unwrap();
        write_json(fresh_dir.join("meta.json"), &json!({"run": "fresh"})).unwrap();

        let now_ep = iso_epoch("2026-12-04T03:00:00Z").unwrap();
        let old_10d_iso = format_epoch(now_ep - 10 * 86_400, false, "%Y-%m-%dT%H:%M:%SZ");
        let recent_2d_iso = format_epoch(now_ep - 2 * 86_400, false, "%Y-%m-%dT%H:%M:%SZ");
        let fresh_iso = format_epoch(now_ep - 60, false, "%Y-%m-%dT%H:%M:%SZ");

        let old_cleaned_key = runs_dir.join("20261124-010000-old-cleaned").to_string_lossy().into_owned();
        let old_applied_key = runs_dir.join("20261123-010000-old-applied").to_string_lossy().into_owned();
        let active_key = active_dir.to_string_lossy().into_owned();
        let recent_key = recent_dir.to_string_lossy().into_owned();
        let vanished_key = vanished_dir.to_string_lossy().into_owned();
        let fresh_key = fresh_dir.to_string_lossy().into_owned();

        write_json(
            index_path(&state),
            &json!({
                "schemaVersion": SCHEMA_VERSION,
                "updatedAt": fresh_iso,
                "seq": 10,
                "runs": {
                    &active_key: {
                        "sig": "s1",
                        "repo": "/repo",
                        "runsRoot": runs_dir.to_string_lossy(),
                        "startedNs": ((now_ep - 10 * 86_400) as u64) * 1_000_000_000,
                        "status": {"state": "running", "startedAt": old_10d_iso},
                        "meta": {}
                    },
                    &recent_key: {
                        "sig": "s2",
                        "repo": "/repo",
                        "runsRoot": runs_dir.to_string_lossy(),
                        "startedNs": ((now_ep - 2 * 86_400) as u64) * 1_000_000_000,
                        "status": {"state": "delivered", "finishedAt": recent_2d_iso},
                        "meta": {}
                    },
                    &old_cleaned_key: {
                        "sig": "s3",
                        "repo": "/repo",
                        "runsRoot": runs_dir.to_string_lossy(),
                        "startedNs": ((now_ep - 10 * 86_400) as u64) * 1_000_000_000,
                        "status": {"state": "cleaned", "cleaned": true, "finishedAt": old_10d_iso},
                        "meta": {}
                    },
                    &old_applied_key: {
                        "sig": "s4",
                        "repo": "/repo",
                        "runsRoot": runs_dir.to_string_lossy(),
                        "startedNs": ((now_ep - 10 * 86_400) as u64) * 1_000_000_000,
                        "status": {"state": "delivered", "applied": true, "finishedAt": old_10d_iso},
                        "meta": {}
                    },
                    &vanished_key: {
                        "sig": "s5",
                        "repo": "/repo",
                        "runsRoot": runs_dir.to_string_lossy(),
                        "startedNs": ((now_ep - 86_400) as u64) * 1_000_000_000,
                        "status": {"state": "delivered", "finishedAt": recent_2d_iso},
                        "meta": {}
                    }
                }
            }),
        )
        .unwrap();

        // Hot-path upsert evicts >7d terminal entries purely in memory (zero stat on other keys).
        {
            let _guard = crate::locks::acquire_state(&state).unwrap();
            upsert_entry_locked_at(
                &state,
                &fresh_key,
                "/repo",
                &runs_dir.to_string_lossy(),
                (now_ep as u64) * 1_000_000_000,
                "s6",
                json!({"state": "delivered", "finishedAt": fresh_iso}),
                json!({}),
                now_ep,
            );
        }

        let after_upsert = load_index(&state);
        let runs_map = after_upsert["runs"].as_object().unwrap();
        assert!(runs_map.contains_key(&active_key), "active >7d run must stay");
        assert!(runs_map.contains_key(&recent_key), "recent <=7d run must stay");
        assert!(runs_map.contains_key(&fresh_key), "fresh upserted run must stay");
        assert!(
            runs_map.contains_key(&vanished_key),
            "hot path upsert must not stat other entries inside .state.lock"
        );
        assert!(
            !runs_map.contains_key(&old_cleaned_key),
            "over-7d cleaned history must be evicted from index.json"
        );
        assert!(
            !runs_map.contains_key(&old_applied_key),
            "over-7d applied history must be evicted from index.json"
        );

        // Background GC prune stats outside `.state.lock` and removes vanished directory entry.
        let pruned = prune_stale_in_at(&state, now_ep);
        assert_eq!(pruned, 1);
        let after_prune = load_index(&state);
        let runs_map2 = after_prune["runs"].as_object().unwrap();
        assert!(!runs_map2.contains_key(&vanished_key));
        assert!(runs_map2.contains_key(&active_key));
        assert!(runs_map2.contains_key(&recent_key));
        assert!(runs_map2.contains_key(&fresh_key));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn prune_stale_in_evicts_over_7d_applied_cleaned_shell_without_json_timestamps() {
        let dir = std::env::temp_dir().join(format!(
            "rway-index-shell-prune-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let state = dir.join("state");
        let runs_dir = dir.join("runs");
        let shell_run = runs_dir.join("20261101-shell");
        fs::create_dir_all(&state).unwrap();
        fs::create_dir_all(&shell_run).unwrap();
        fs::write(shell_run.join("meta.json"), "{}\n").unwrap();
        fs::write(shell_run.join(".applied-cleaned"), "").unwrap();

        let shell_key = run_key(&shell_run);
        let shell_mtime = fs::metadata(shell_run.join(".applied-cleaned"))
            .unwrap()
            .mtime();
        let now_ep = shell_mtime + INDEX_RETENTION_SECS + 3600;

        write_json(
            index_path(&state),
            &json!({
                "schemaVersion": SCHEMA_VERSION,
                "updatedAt": "",
                "seq": 1,
                "runs": {
                    shell_key.clone(): {
                        "sig": "s1",
                        "repo": "/repo",
                        "runsRoot": runs_dir.to_string_lossy(),
                        "startedNs": 0,
                        "status": {"state": "applied"},
                        "meta": {}
                    }
                }
            }),
        )
        .unwrap();

        assert_eq!(prune_stale_in_at(&state, now_ep), 1);
        let after = load_index(&state);
        assert!(!after["runs"].as_object().unwrap().contains_key(&shell_key));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn redact_snapshot_whitelist_strips_all_sensitive_fields_and_private_items() {
        let w_pub_upstream = crate::work::WorkItem {
            id: "W2".into(),
            title: "Public upstream".into(),
            repo: "/home/secret/repo-a".into(),
            state: "active".into(),
            class: "feat".into(),
            product: "norvane".into(),
            updated_at: "2026-12-08T01:00:00Z".into(),
            ..Default::default()
        };
        let w_private = crate::work::WorkItem {
            id: "W3".into(),
            title: "SECRET-HR-PAYROLL".into(),
            repo: "/home/secret/repo-hr".into(),
            state: "active".into(),
            class: "infra".into(),
            product: "core".into(),
            private: true,
            external_refs: vec!["hr:999".into()],
            updated_at: "2026-12-08T01:00:00Z".into(),
            ..Default::default()
        };
        let q_owner = crate::work::WorkItem {
            id: "Q1".into(),
            title: "SECRET-OWNER-Q1-TITLE".into(),
            repo: "/home/secret/repo-a".into(),
            state: "attention".into(),
            owner: Some(crate::work::OwnerInfo {
                kind: "nod".into(),
                ask: "SECRET-OWNER-BODY".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let w_pub = crate::work::WorkItem {
            id: "W1".into(),
            title: "Public feature".into(),
            repo: "/home/secret/repo-a".into(),
            state: "blocked".into(),
            class: "feat".into(),
            product: "norvane".into(),
            applied: false,
            external_refs: vec!["feedback:288".into()],
            wait_on: vec![
                "work_applied:W2".into(),
                "work_closed:W3".into(),
                "owner:Q1".into(),
                "run_applied:20261208-secret-run".into(),
                "after_time:2026-12-09T00:00:00Z".into(),
            ],
            runs: vec!["20261208-run1".into()],
            goal: Some(crate::work::GoalSpec {
                target_probe: "/secret/cmd --token=xyz".into(),
                guard_probes: vec!["/secret/guard".into()],
                protect: vec!["/home/secret/file.rs".into()],
                round: 2,
                stagnant_rounds: 0,
                status: "active".into(),
                best_primary: Some(0.92),
                last_primary: Some(crate::work::GoalPrimarySummary {
                    name: "acc".into(),
                    value: 0.92,
                    target: 0.95,
                    dir: "max".into(),
                    min_delta: 0.01,
                    noisy: false,
                }),
                ..Default::default()
            }),
            updated_at: "2026-12-08T01:05:00Z".into(),
            ..Default::default()
        };

        let raw_payload = json!({
            "schemaVersion": SCHEMA_VERSION,
            "generatedAt": "2026-12-08T01:10:00Z",
            "seq": 42,
            "repos": [{
                "path": "/home/secret/repo-a",
                "runsDir": "/home/secret/repo-a/.runs",
                "runs": [{
                    "id": "20261208-run1",
                    "eta": { "stage": "working" }
                }]
            }],
            "work": [
                {
                    "id": "W1",
                    "eta": {
                        "activeRun": "20261208-run1",
                        "blocker": { "kind": "owner", "reason": "SECRET-OWNER-REASON" }
                    }
                },
                { "id": "W2" },
                { "id": "W3" },
                { "id": "Q1" }
            ],
            "pulse": {
                "ownerOpen": 1,
                "controllerPending": 2,
                "stalePending": 0,
                "runningRuns": 1,
                "queuedRuns": 0,
                "workActivePool": 2,
                "workDeferred": 0,
                "staleDeferCount": 0,
                "workTimed": 0,
                "mergedToday": 3,
                "pendingHasUrgent": false,
                "quotaAlert": false,
                "p0Alert": false,
                "leakedString": "/home/secret/should-not-pass"
            },
            "agyAccounts": [{ "email": "secret@example.com" }],
            "analytics": { "cost": 123 },
            "diskHealth": { "mount": "/home/secret" },
            "gpus": [{ "host": "gpu-internal-01" }],
            "ownerDrops": [{ "path": "/home/secret/drop.md" }],
            "alerts": [{ "message": "SECRET-ALERT" }]
        });

        let work_items = vec![w_pub, w_pub_upstream, w_private, q_owner];
        let redacted = redact_snapshot_value(&raw_payload, &work_items);

        let top_keys: std::collections::BTreeSet<&str> = redacted
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let expected_top: std::collections::BTreeSet<&str> = [
            "generatedAt",
            "seq",
            "pulse",
            "waitingOwnerCount",
            "work",
            "activeRuns",
            "wave",
        ]
        .into_iter()
        .collect();
        assert_eq!(top_keys, expected_top);
        assert_eq!(redacted["activeRuns"], json!([]));
        assert_eq!(redacted["wave"], Value::Null);
        assert_eq!(redacted["seq"], 42);
        assert_eq!(redacted["waitingOwnerCount"], 1);
        assert!(redacted["pulse"].get("leakedString").is_none());

        let work_arr = redacted["work"].as_array().unwrap();
        assert_eq!(work_arr.len(), 2);
        let w1 = work_arr.iter().find(|v| v["id"] == "W1").unwrap();
        let w1_keys: std::collections::BTreeSet<&str> = w1
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        let expected_w_keys: std::collections::BTreeSet<&str> = [
            "id",
            "title",
            "product",
            "class",
            "state",
            "applied",
            "externalRefs",
            "updatedAt",
            "activeStage",
            "goalSummary",
            "blockerKind",
            "waitOn",
            "eta",
        ]
        .into_iter()
        .collect();
        assert_eq!(w1_keys, expected_w_keys);
        assert_eq!(w1["product"], "norvane");
        assert_eq!(w1["externalRefs"], json!(["feedback:288"]));
        assert_eq!(w1["activeStage"], "working");
        assert_eq!(w1["blockerKind"], "owner");
        assert_eq!(w1["waitOn"], json!(["W2"]));
        assert_eq!(w1["eta"], Value::Null);
        assert_eq!(w1["goalSummary"]["status"], "active");
        assert_eq!(w1["goalSummary"]["round"], 2);
        assert_eq!(w1["goalSummary"]["primary"]["name"], "acc");

        let serialized = redacted.to_string();
        for forbidden in [
            "/home/secret",
            "SECRET-HR-PAYROLL",
            "SECRET-OWNER",
            "agyAccounts",
            "diskHealth",
            "ownerDrops",
            "analytics",
            "gpu-internal-01",
            "secret@example.com",
            "--token=xyz",
            "W3",
            "Q1",
            "20261208-secret-run",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "redacted snapshot leaked '{forbidden}': {serialized}"
            );
        }
    }

    #[test]
    fn redact_snapshot_active_runs_whitelists_fields_and_strips_secrets() {
        let w_pub = crate::work::WorkItem {
            id: "W101".into(),
            title: "Public task".into(),
            repo: "/home/secret/repo-a".into(),
            state: "active".into(),
            class: "feat".into(),
            product: "norvane".into(),
            updated_at: "2026-12-08T01:00:00Z".into(),
            ..Default::default()
        };
        let raw_payload = json!({
            "schemaVersion": SCHEMA_VERSION,
            "generatedAt": "2026-12-08T02:00:00Z",
            "seq": 99,
            "pulse": { "ownerOpen": 0, "runningRuns": 2, "queuedRuns": 1 },
            "repos": [{
                "path": "/home/secret/repo-a",
                "runs": [
                    {
                        "id": "20261208-secret-run-name-alpha",
                        "name": "SECRET-RUN-DISPLAY-NAME",
                        "state": "running",
                        "workId": "W101",
                        "tier": "write",
                        "startedAt": "2026-12-08T01:55:00Z",
                        "eta": { "stage": "accept" },
                        "repo": "/home/secret/repo-a",
                        "workdir": "/home/secret/worktree-1",
                        "model": "secret-model-ultra-x",
                        "provider": "secret-provider-corp",
                        "account": "secret-acct@internal.dev",
                        "prompt": "TOP-SECRET-PROMPT-BODY",
                        "command": "curl -H 'Authorization: Bearer SECRET_TOKEN'",
                        "logs": "/home/secret/run.log"
                    },
                    {
                        "id": "20261208-queued-run",
                        "state": "queued",
                        "workId": "W101",
                        "tier": "scout",
                        "startedAt": "2026-12-08T01:58:00Z"
                    },
                    {
                        "id": "20261208-injected-fields",
                        "state": "running",
                        "workId": "W101",
                        "tier": "custom-secret-tier",
                        "startedAt": "2026-12-08T01:59:00Z/leaked-path",
                        "eta": { "stage": "running /home/secret/cmd.sh" }
                    }
                ]
            }],
            "work": [{ "id": "W101" }]
        });

        let redacted = redact_snapshot_value(&raw_payload, &[w_pub]);
        let active = redacted["activeRuns"].as_array().unwrap();
        assert_eq!(active.len(), 3);
        let expected_keys: std::collections::BTreeSet<&str> = [
            "workId",
            "tier",
            "stage",
            "startedAt",
            "stageDetail",
            "reviewRound",
            "queueAhead",
            "elapsedSeconds",
            "stalled",
            "blockerKind",
            "eta",
        ]
        .into_iter()
        .collect();
        for item in active {
            let keys: std::collections::BTreeSet<&str> =
                item.as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(keys, expected_keys);
        }
        assert_eq!(
            active[0],
            json!({
                "workId": "W101",
                "tier": "write",
                "stage": "accept",
                "startedAt": "2026-12-08T01:55:00Z",
                "stageDetail": "accepting",
                "reviewRound": null,
                "queueAhead": null,
                "elapsedSeconds": null,
                "stalled": false,
                "blockerKind": null,
                "eta": null
            })
        );
        assert_eq!(
            active[1],
            json!({
                "workId": "W101",
                "tier": "scout",
                "stage": "queued",
                "startedAt": "2026-12-08T01:58:00Z",
                "stageDetail": "queued",
                "reviewRound": null,
                "queueAhead": null,
                "elapsedSeconds": null,
                "stalled": false,
                "blockerKind": null,
                "eta": null
            })
        );
        assert_eq!(
            active[2],
            json!({
                "workId": "W101",
                "tier": null,
                "stage": "running",
                "startedAt": null,
                "stageDetail": "coding",
                "reviewRound": null,
                "queueAhead": null,
                "elapsedSeconds": null,
                "stalled": false,
                "blockerKind": null,
                "eta": null
            })
        );

        let serialized = redacted.to_string();
        for forbidden in [
            "20261208-secret-run-name-alpha",
            "SECRET-RUN-DISPLAY-NAME",
            "/home/secret",
            "worktree-1",
            "secret-model-ultra-x",
            "secret-provider-corp",
            "secret-acct@internal.dev",
            "TOP-SECRET-PROMPT-BODY",
            "SECRET_TOKEN",
            "run.log",
            "custom-secret-tier",
            "leaked-path",
            "cmd.sh",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "redacted snapshot leaked '{forbidden}': {serialized}"
            );
        }
    }

    #[test]
    fn redact_snapshot_active_runs_redacts_private_owner_and_excludes_terminal() {
        let w_pub = crate::work::WorkItem {
            id: "W101".into(),
            title: "Public task".into(),
            state: "active".into(),
            ..Default::default()
        };
        let w_private = crate::work::WorkItem {
            id: "W102".into(),
            title: "SECRET-PRIVATE-TASK".into(),
            state: "active".into(),
            private: true,
            ..Default::default()
        };
        let q_owner = crate::work::WorkItem {
            id: "Q77".into(),
            title: "SECRET-OWNER-Q77".into(),
            state: "attention".into(),
            owner: Some(crate::work::OwnerInfo {
                kind: "nod".into(),
                ask: "SECRET-ASK".into(),
                ..Default::default()
            }),
            ..Default::default()
        };
        let raw_payload = json!({
            "schemaVersion": SCHEMA_VERSION,
            "generatedAt": "2026-12-08T02:00:00Z",
            "seq": 100,
            "pulse": { "ownerOpen": 1 },
            "repos": [{
                "path": "/home/secret/repo-a",
                "runs": [
                    { "id": "r-priv", "state": "running", "workId": "W102", "tier": "write", "startedAt": "2026-12-08T01:59:00Z" },
                    { "id": "r-own", "state": "scouting", "workId": "Q77", "tier": "review", "startedAt": "2026-12-08T01:59:30Z", "eta": { "stage": "review_parallel" } },
                    { "id": "r-unk", "state": "running", "workId": "W999", "tier": "scout" },
                    { "id": "r-done", "state": "delivered", "workId": "W101", "tier": "write", "eta": { "stage": "done" } },
                    { "id": "r-cancel", "state": "cancelled", "workId": "W101", "tier": "write" },
                    { "id": "r-applied", "state": "running", "workId": "W101", "tier": "write", "applied": true },
                    { "id": "r-cleaned", "state": "queued", "workId": "W101", "tier": "scout", "cleaned": true },
                    { "id": "r-replied", "state": "running", "workId": "W101", "tier": "write", "repliedAt": "2026-12-08T01:15:00Z" },
                    { "id": "r-superseded", "state": "running", "workId": "W101", "tier": "write", "superseded": true },
                    { "id": "r-closed", "state": "running", "workId": "W101", "tier": "write", "workClosedAt": "2026-12-08T01:16:00Z" }
                ]
            }],
            "work": [{ "id": "W101" }, { "id": "W102" }, { "id": "Q77" }]
        });

        let redacted = redact_snapshot_value(&raw_payload, &[w_pub, w_private, q_owner]);
        assert_eq!(
            redacted["activeRuns"],
            json!([
                {
                    "workId": null,
                    "tier": "write",
                    "stage": "running",
                    "startedAt": "2026-12-08T01:59:00Z",
                    "stageDetail": null,
                    "reviewRound": null,
                    "queueAhead": null,
                    "elapsedSeconds": null,
                    "stalled": false,
                    "blockerKind": null,
                    "eta": null
                },
                {
                    "workId": null,
                    "tier": "review",
                    "stage": "review_parallel",
                    "startedAt": "2026-12-08T01:59:30Z",
                    "stageDetail": null,
                    "reviewRound": null,
                    "queueAhead": null,
                    "elapsedSeconds": null,
                    "stalled": false,
                    "blockerKind": null,
                    "eta": null
                },
                {
                    "workId": null,
                    "tier": "scout",
                    "stage": "running",
                    "startedAt": null,
                    "stageDetail": null,
                    "reviewRound": null,
                    "queueAhead": null,
                    "elapsedSeconds": null,
                    "stalled": false,
                    "blockerKind": null,
                    "eta": null
                }
            ])
        );
        assert_eq!(redacted["wave"], Value::Null);
        let serialized = redacted.to_string();
        for forbidden in ["W102", "Q77", "W999", "SECRET-PRIVATE-TASK", "SECRET-OWNER-Q77", "SECRET-ASK"] {
            assert!(
                !serialized.contains(forbidden),
                "redacted snapshot leaked '{forbidden}': {serialized}"
            );
        }
    }

    #[test]
    fn redact_snapshot_progress_projection_eta_wave_and_p7_boundaries() {
        let w_pub_1 = crate::work::WorkItem {
            id: "W947".into(),
            title: "Public coding".into(),
            state: "active".into(),
            ..Default::default()
        };
        let w_pub_2 = crate::work::WorkItem {
            id: "W948".into(),
            title: "Public queued and stopped".into(),
            state: "blocked".into(),
            ..Default::default()
        };
        let w_pub_3 = crate::work::WorkItem {
            id: "W949".into(),
            title: "Public rework round 4".into(),
            state: "active".into(),
            ..Default::default()
        };
        let w_private = crate::work::WorkItem {
            id: "W950".into(),
            title: "SECRET-PRIVATE".into(),
            state: "active".into(),
            private: true,
            ..Default::default()
        };
        let d_owner = crate::work::WorkItem {
            id: "D12".into(),
            title: "SECRET-OWNER-DROP".into(),
            state: "attention".into(),
            ..Default::default()
        };

        let raw_payload = json!({
            "schemaVersion": SCHEMA_VERSION,
            "generatedAt": "2026-12-14T14:25:00Z",
            "seq": 38435,
            "pulse": { "ownerOpen": 1, "runningRuns": 4, "queuedRuns": 1 },
            "eta": {
                "wave": {
                    "earliestP50Clock": "22:01",
                    "blockers": [{ "run": "secret-run-leak", "label": "SECRET-BLOCKER-LABEL" }]
                }
            },
            "repos": [{
                "path": "/home/secret/repo-a",
                "runs": [
                    {
                        "id": "run-pub-1",
                        "state": "running",
                        "workId": "W947",
                        "tier": "write",
                        "startedAt": "2026-12-14T14:24:00Z",
                        "elapsedSeconds": 53,
                        "stallWarning": { "kind": "command", "cmd": "SECRET-CMD" },
                        "eta": {
                            "stage": "agent_work",
                            "stoppedClock": false,
                            "isPrior": false,
                            "shortText": "SECRET-SHORT-TEXT",
                            "detailText": "SECRET-DETAIL-TEXT",
                            "toDelivered": {
                                "p50At": "2026-12-14T14:32:00Z",
                                "p75At": "2026-12-14T14:45:00Z",
                                "p50Clock": "22:32",
                                "p75Clock": "22:45",
                                "anomaly": false
                            },
                            "toApplied": {
                                "p50At": "2026-12-14T15:00:00Z",
                                "p75At": "2026-12-14T15:20:00Z",
                                "p50Clock": "23:00",
                                "p75Clock": "23:20",
                                "anomaly": true
                            }
                        }
                    },
                    {
                        "id": "run-pub-2",
                        "state": "waiting",
                        "workId": "W948",
                        "tier": "write",
                        "startedAt": "2026-12-14T14:20:00Z",
                        "queuedSeconds": 300,
                        "queue": { "ahead": 0, "reason": "SECRET-QUEUE-REASON" },
                        "eta": {
                            "stage": "capacity_queue",
                            "stoppedClock": true,
                            "isPrior": true,
                            "blocker": { "kind": "memory_wait", "reason": "SECRET-MEM", "who": "host-01" },
                            "toDelivered": {
                                "p50At": "2026-12-14T14:40:00Z",
                                "p75At": "2026-12-14T14:50:00Z",
                                "p50Clock": "22:40",
                                "p75Clock": "22:50",
                                "anomaly": false
                            }
                        }
                    },
                    {
                        "id": "run-pub-3",
                        "state": "running",
                        "workId": "W949",
                        "tier": "write",
                        "startedAt": "2026-12-14T14:10:00Z",
                        "elapsedSeconds": 900,
                        "review": { "status": "reworking", "round": 4, "verdictFile": "/home/secret/v.md" },
                        "eta": {
                            "stage": "rework",
                            "stoppedClock": false,
                            "isPrior": false,
                            "toDelivered": {
                                "p50At": "2026-12-14T14:55:00Z",
                                "p75At": "2026-12-14T15:15:00Z",
                                "p50Clock": "22:55",
                                "p75Clock": "12-20 09:10",
                                "anomaly": true
                            }
                        }
                    },
                    {
                        "id": "run-priv",
                        "state": "running",
                        "workId": "W950",
                        "tier": "write",
                        "startedAt": "2026-12-14T14:20:00Z",
                        "elapsedSeconds": 120,
                        "review": { "status": "running", "round": 2 },
                        "stallWarning": { "kind": "command", "cmd": "SECRET-PRIV-CMD" },
                        "eta": {
                            "stage": "review_parallel",
                            "stoppedClock": false,
                            "blocker": { "kind": "stall_warning", "reason": "SECRET-PRIV-BLOCK" },
                            "toDelivered": {
                                "p50At": "2026-12-14T14:26:00Z",
                                "p75At": "2026-12-14T16:00:00Z",
                                "p50Clock": "22:26",
                                "p75Clock": "23:59"
                            }
                        }
                    }
                ]
            }],
            "work": [
                {
                    "id": "W947",
                    "eta": {
                        "stoppedClock": false,
                        "isPrior": false,
                        "p50Clock": "00:00",
                        "remaining": {
                            "p50Clock": "22:55",
                            "p75Clock": "12-20 09:10",
                            "anomaly": false
                        }
                    }
                },
                {
                    "id": "W948",
                    "eta": {
                        "stoppedClock": true,
                        "isPrior": true,
                        "blocker": { "kind": "evil/injected/kind", "reason": "SECRET-INJ" },
                        "remaining": {
                            "p50Clock": "22:55",
                            "p75Clock": "23:15",
                            "anomaly": true
                        }
                    }
                },
                {
                    "id": "W949",
                    "eta": {
                        "stoppedClock": false,
                        "isPrior": false,
                        "remaining": {
                            "p50Clock": "~22:55",
                            "p75Clock": "25:99/secret",
                            "anomaly": false
                        }
                    }
                }
            ]
        });

        let redacted = redact_snapshot_value(
            &raw_payload,
            &[w_pub_1, w_pub_2, w_pub_3, w_private, d_owner],
        );

        // Work ETA checks: nested remaining, stoppedClock clears clocks, malformed clocks rejected,
        // non-whitelisted blockerKind rejected.
        let work = redacted["work"].as_array().unwrap();
        assert_eq!(work.len(), 3);
        let w947 = work.iter().find(|w| w["id"] == "W947").unwrap();
        assert_eq!(
            w947["eta"],
            json!({
                "p50Clock": "22:55",
                "p75Clock": "12-20 09:10",
                "stoppedClock": false,
                "anomaly": false,
                "isPrior": false
            })
        );
        let w948 = work.iter().find(|w| w["id"] == "W948").unwrap();
        assert_eq!(w948["blockerKind"], Value::Null);
        assert_eq!(
            w948["eta"],
            json!({
                "p50Clock": null,
                "p75Clock": null,
                "stoppedClock": true,
                "anomaly": true,
                "isPrior": true
            })
        );
        let w949 = work.iter().find(|w| w["id"] == "W949").unwrap();
        assert_eq!(
            w949["eta"],
            json!({
                "p50Clock": null,
                "p75Clock": null,
                "stoppedClock": false,
                "anomaly": false,
                "isPrior": false
            })
        );

        // Active runs checks:
        let runs = redacted["activeRuns"].as_array().unwrap();
        assert_eq!(runs.len(), 4);

        // W947: coding, elapsedSeconds=53, stalled=true, uses toDelivered (NOT toApplied)
        assert_eq!(runs[0]["workId"], "W947");
        assert_eq!(runs[0]["stageDetail"], "coding");
        assert_eq!(runs[0]["elapsedSeconds"], 53);
        assert_eq!(runs[0]["stalled"], true);
        assert_eq!(runs[0]["eta"]["p50Clock"], "22:32");
        assert_eq!(runs[0]["eta"]["p75Clock"], "22:45");
        assert_eq!(runs[0]["eta"]["anomaly"], false);

        // W948: queued, queueAhead=0 preserved, elapsedSeconds NOT fabricated from queuedSeconds,
        // stoppedClock clears clocks, blockerKind whitelisted
        assert_eq!(runs[1]["workId"], "W948");
        assert_eq!(runs[1]["stageDetail"], "queued");
        assert_eq!(runs[1]["queueAhead"], 0);
        assert_eq!(runs[1]["elapsedSeconds"], Value::Null);
        assert_eq!(runs[1]["blockerKind"], "memory_wait");
        assert_eq!(runs[1]["eta"]["stoppedClock"], true);
        assert_eq!(runs[1]["eta"]["p50Clock"], Value::Null);
        assert_eq!(runs[1]["eta"]["p75Clock"], Value::Null);

        // W949: reworking, reviewRound=4 (no maxRounds cap/field)
        assert_eq!(runs[2]["workId"], "W949");
        assert_eq!(runs[2]["stageDetail"], "reworking");
        assert_eq!(runs[2]["reviewRound"], 4);
        assert!(runs[2].get("maxRounds").is_none());

        // Private run W950: anonymous workId=null, legacy 4 fields kept, all progress fields null/false
        assert_eq!(
            runs[3],
            json!({
                "workId": null,
                "tier": "write",
                "stage": "review_parallel",
                "startedAt": "2026-12-14T14:20:00Z",
                "stageDetail": null,
                "reviewRound": null,
                "queueAhead": null,
                "elapsedSeconds": null,
                "stalled": false,
                "blockerKind": null,
                "eta": null
            })
        );

        // Public wave: aggregated strictly from W947 + W948 (blocked) + W949,
        // ignoring raw eta.wave (22:01) and private run W950 (22:26 / 23:59 / blocker).
        assert_eq!(
            redacted["wave"],
            json!({
                "earliestP50Clock": "22:32",
                "waveP50Clock": "22:55",
                "waveP75Clock": "12-20 09:10",
                "blockedCount": 1
            })
        );

        let serialized = redacted.to_string();
        for forbidden in [
            "W950",
            "D12",
            "SECRET-",
            "secret-run-leak",
            "host-01",
            "evil/injected/kind",
            "/home/secret",
            "22:01",
            "22:26",
            "23:59",
            "23:00",
        ] {
            assert!(
                !serialized.contains(forbidden),
                "redacted snapshot leaked '{forbidden}': {serialized}"
            );
        }
    }
}
