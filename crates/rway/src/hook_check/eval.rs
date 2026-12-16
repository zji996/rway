use super::format::*;
use super::scan::*;
use super::*;

#[derive(Default)]
pub(super) struct ResolvingSeqs {
    pub(super) applied: HashMap<String, u64>,
    pub(super) cleaned: HashMap<String, u64>,
    pub(super) stopped: HashMap<String, u64>,
    pub(super) terminal: HashMap<String, u64>,
    pub(super) premerge_ready: HashMap<String, u64>,
    pub(super) review_pass: HashMap<String, u64>,
    pub(super) replied: HashMap<String, u64>,
}

impl ResolvingSeqs {
    pub(super) fn bump(map: &mut HashMap<String, u64>, key: &str, seq: u64) {
        if key.is_empty() {
            return;
        }
        let e = map.entry(key.to_string()).or_insert(0);
        if seq > *e {
            *e = seq;
        }
    }
}

pub(super) fn inspect_run_resolution(
    rid: &str,
    seq: u64,
    run_obj: Option<&Value>,
    replied_parents: &HashSet<String>,
    resolving: &ResolvingSeqs,
    cache: &Path,
) -> (bool, bool, bool, bool) {
    let snap = run_obj.map(crate::runs::RunStateSnapshot::from_run_obj);
    let is_applied = resolving.applied.get(rid).copied().unwrap_or(0) > seq
        || snap.as_ref().is_some_and(|s| s.applied);
    let mut is_cleaned = resolving.cleaned.get(rid).copied().unwrap_or(0) > seq
        || snap.as_ref().is_some_and(|s| s.cleaned);
    let is_replied = replied_parents.contains(rid)
        || resolving.replied.get(rid).copied().unwrap_or(0) > seq
        || snap.as_ref().is_some_and(|s| s.replied);
    let has_result_read = snap.as_ref().is_some_and(|s| s.result_read);
    if run_obj.is_none() && !is_cleaned && cache.join("archive").join(rid).join("record").is_dir() {
        is_cleaned = true;
    }
    (is_applied, is_cleaned, is_replied, has_result_read)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn is_alert_event_stale(
    ev: &Value,
    seq: u64,
    now: i64,
    work_by_id: &HashMap<String, &WorkItem>,
    work_overlays: &work::ActiveRunOverlays,
    all_runs_by_id: &HashMap<String, Value>,
    replied_parents: &HashSet<String>,
    resolving: &ResolvingSeqs,
    queue_items_by_name: Option<&HashMap<String, Vec<Value>>>,
    cache: &Path,
    verbatim_head_cache: &mut HashMap<String, bool>,
) -> bool {
    let kind = s(ev, "kind");
    let pl = &ev["payload"];

    if matches!(
        kind,
        "work_ready" | "work_defer_expired" | "work_woken" | "work_stale"
    ) {
        let wid = s(pl, "workId").trim();
        if wid.is_empty() {
            return false;
        }
        let Some(w) = work_by_id.get(wid) else {
            return true;
        };
        if w.active_claim(now).is_some() {
            return true;
        }
        if matches!(w.state.as_str(), "done" | "dropped") || w.closed_kind == "dropped" {
            return true;
        }
        if kind == "work_ready" {
            return w.state != "ready" || w.applied;
        }
        if w.state == "deferred" && iso_epoch(w.defer_until.trim()).is_some_and(|ts| ts > now) {
            return true;
        }
        if matches!(kind, "work_defer_expired" | "work_woken") {
            return w.state == "active";
        }
        if kind == "work_stale" {
            let ev_state = s(pl, "state").trim();
            if !ev_state.is_empty() && w.state != ev_state {
                return true;
            }
            return false;
        }
    }

    if kind == "queue_paused" {
        let qname = {
            let q = s(pl, "queueName").trim();
            if !q.is_empty() {
                q
            } else {
                s(pl, "name").trim()
            }
        };
        if !qname.is_empty() {
            if let Some(entries) = queue_items_by_name.and_then(|m| m.get(qname)) {
                if !entries.is_empty() && !entries.iter().any(|e| s(e, "status") == "paused") {
                    return true;
                }
            }
        }
        return false;
    }

    let rid = s(ev, "run").trim();
    if rid.is_empty() {
        return false;
    }
    let run_obj = all_runs_by_id.get(rid);
    let wid_for_run = run_obj.map(|o| s(o, "workId").trim()).unwrap_or("");
    if work_overlays.claim_for(rid, wid_for_run).is_some()
        || work_overlays.defer_for(rid, wid_for_run).is_some()
    {
        return true;
    }
    let (is_applied, is_cleaned, is_replied, has_result_read) =
        inspect_run_resolution(rid, seq, run_obj, replied_parents, resolving, cache);
    if is_applied
        || is_cleaned
        || is_replied
        || run_obj.is_some_and(|ro| !s(ro, "workClosedAt").trim().is_empty())
    {
        return true;
    }
    if let Some(ro) = run_obj {
        if s(ro, "mode") == "write"
            && matches!(s(ro, "state"), "delivered" | "rejected")
            && is_run_verbatim_in_source_head(ro, None, verbatim_head_cache)
        {
            return true;
        }
    }
    if has_result_read
        && (matches!(kind, "delivered" | "question" | "rejected" | "failed")
            || (kind == "needs_attention" && b(pl, "policyRefused")))
    {
        return true;
    }
    if kind == "stall_warning" {
        if resolving.stopped.get(rid).copied().unwrap_or(0) > seq
            || resolving.terminal.get(rid).copied().unwrap_or(0) > seq
        {
            return true;
        }
        if let Some(ro) = run_obj {
            let rst = s(ro, "state");
            if !rst.is_empty() && !matches!(rst, "running" | "starting" | "waiting" | "queued" | "scouting") {
                return true;
            }
        }
        return false;
    }
    if matches!(kind, "premerge_conflict" | "premerge_failed") {
        if resolving.premerge_ready.get(rid).copied().unwrap_or(0) > seq {
            return true;
        }
        if let Some(ro) = run_obj {
            if s(&ro["premerge"], "status") == "ready" {
                return true;
            }
        }
        return false;
    }
    if kind == "needs_attention"
        || (kind == "review_verdict" && s(pl, "verdict") == "NEEDS_CONTROLLER")
    {
        if resolving.review_pass.get(rid).copied().unwrap_or(0) > seq {
            return true;
        }
        if let Some(ro) = run_obj {
            if b(&ro["sign"], "valid") {
                return true;
            }
        }
        return false;
    }
    false
}


pub(super) struct EvalOutput {
    pub(super) items: Vec<PendingItem>,
    pub(super) claimed_items: Vec<ClaimedDisplay>,
    pub(super) pending_runs: Vec<String>,
    pub(super) controller_pending_runs: Vec<String>,
    pub(super) stale_pending_runs: Vec<String>,
    pub(super) caller_id: String,
    pub(super) allow_cross_session: bool,
    pub(super) table_warnings: Vec<Value>,
    pub(super) fresh_table_keys: BTreeSet<String>,
    pub(super) active_table_alert_keys: BTreeSet<String>,
    pub(super) active_auth_fail_keys: BTreeSet<String>,
}

/// Whether `caller_id` has actually used delegate in the current repo (recorded in
/// `sessions.json` for this repo, or owns a run/work item in this repo). Sessions
/// that have never used delegate in this repo never receive cross-session penetration,
/// orphan takeover, adoptable, or ownerless reminders.
pub(super) fn session_used_delegate_in_repo(
    caller_id: &str,
    sessions: &serde_json::Map<String, Value>,
    current_repo_str: &str,
    cur_cwd: &str,
    repo_items: &[(DiscoveredRepo, Vec<Value>)],
    work_items: &[WorkItem],
) -> bool {
    if caller_id.is_empty() {
        return true;
    }
    if let Some(rec) = sessions.get(caller_id) {
        let rec_repos = strings(&rec["repos"]);
        if !rec_repos.is_empty() {
            if current_repo_str.is_empty() && cur_cwd.is_empty() {
                return true;
            }
            let matched = if !current_repo_str.is_empty() {
                rec_repos
                    .iter()
                    .any(|r| norm_path_str(r) == current_repo_str)
            } else {
                rec_repos.iter().any(|r| {
                    let nr = norm_path_str(r);
                    !nr.is_empty()
                        && (nr == cur_cwd || cur_cwd.starts_with(&format!("{nr}/")))
                })
            };
            if matched {
                return true;
            }
        } else {
            let rec_cwd = norm_path_str(s(rec, "cwd"));
            if current_repo_str.is_empty() && cur_cwd.is_empty() {
                return true;
            }
            if !rec_cwd.is_empty() {
                let matched = if !current_repo_str.is_empty() {
                    rec_cwd == current_repo_str
                        || rec_cwd.starts_with(&format!("{current_repo_str}/"))
                } else {
                    rec_cwd == cur_cwd
                };
                if matched {
                    return true;
                }
            }
        }
    }
    for (repo, items) in repo_items {
        if !repo.is_current {
            continue;
        }
        if items.iter().any(|obj| {
            if get_run_caller_readonly(obj) != caller_id {
                return false;
            }
            if current_repo_str.is_empty() {
                return true;
            }
            let raw_wd = {
                let direct = s(obj, "workdir").trim();
                if !direct.is_empty() {
                    direct.to_string()
                } else {
                    let rdir = s(obj, "dir").trim();
                    if !rdir.is_empty() {
                        s(&json(Path::new(rdir).join("meta.json")), "workdir")
                            .trim()
                            .to_string()
                    } else {
                        String::new()
                    }
                }
            };
            if raw_wd.is_empty() {
                return true;
            }
            let wd_repo = git_toplevel_pure(&raw_wd)
                .map(|p| norm_path_str(&p.to_string_lossy()))
                .unwrap_or_else(|| norm_path_str(&raw_wd));
            wd_repo == current_repo_str
        }) {
            return true;
        }
    }
    if work_items
        .iter()
        .any(|w| w.caller.trim() == caller_id && item_matches_repo(w, current_repo_str))
    {
        return true;
    }
    false
}

pub(super) fn evaluate_core(
    state: &Path,
    cache: &Path,
    payload: &Value,
    cwd: &str,
    now: i64,
    mode: EvalMode,
) -> EvalOutput {
    let (caller_id, caller_source) = resolve_caller(payload);
    let (cur_harness, cur_tty, cur_cwd) = touch_caller_session_for(
        state,
        &caller_id,
        &caller_source,
        cwd,
        now,
        mode == EvalMode::Check,
    );
    let orphan_secs = parse_pos_f64_env(
        "DELEGATE_ORPHAN_TAKEOVER_HOURS",
        DEFAULT_ORPHAN_TAKEOVER_HOURS,
    ) * 3600.0;
    let stall_penetrate_secs = (parse_pos_f64_env(
        "DELEGATE_STALL_PENETRATE_MINUTES",
        DEFAULT_STALL_PENETRATE_MINUTES,
    ) * 60.0) as i64;
    let stall_verify_secs = (parse_pos_f64_env(
        "DELEGATE_STALL_VERIFY_MINUTES",
        DEFAULT_STALL_VERIFY_MINUTES,
    ) * 60.0) as i64;
    let verify_stale_secs = (parse_pos_f64_env(
        "DELEGATE_WORK_STALE_VERIFY_HOURS",
        DEFAULT_STALE_VERIFY_HOURS,
    ) * 3600.0) as i64;
    let ready_stale_secs =
        (parse_pos_f64_env("DELEGATE_WORK_STALE_READY_HOURS", DEFAULT_STALE_READY_HOURS) * 3600.0)
            as i64;
    let missing_brief_grace_secs = (parse_pos_f64_env(
        "DELEGATE_WORK_MISSING_BRIEF_GRACE_HOURS",
        DEFAULT_MISSING_BRIEF_GRACE_HOURS,
    ) * 3600.0) as i64;
    let cooldown_secs = (parse_pos_f64_env(
        "DELEGATE_WORK_REMIND_COOLDOWN_HOURS",
        DEFAULT_REMIND_COOLDOWN_HOURS,
    ) * 3600.0) as i64;

    let current_only = setting("STOP_HOOK_CURRENT_ONLY", "") == "1";
    let cross_repo_penetrate = !current_only
        && (mode == EvalMode::Pending
            || setting("STOP_HOOK_CROSS_REPO_PENETRATE", "") == "1");
    let cursors_doc = json(state.join("cursors.json"));
    let mut liveness = CallerLivenessChecker::new(
        state,
        cursors_doc.clone(),
        now,
        orphan_secs,
        caller_id.clone(),
        cur_harness,
        cur_tty,
        cur_cwd,
    );

    let index_runs = load_index_runs(state);
    let work_items = work::load_readonly_in_at(state, now);
    let work_by_id: HashMap<String, &WorkItem> = work_items
        .iter()
        .filter(|w| !w.id.is_empty())
        .map(|w| (w.id.clone(), w))
        .collect();
    let repos = discover_repos(state, cache, cwd, &index_runs, current_only);

    let mut repo_items: Vec<(DiscoveredRepo, Vec<Value>)> = Vec::new();
    let mut all_runs_by_id: HashMap<String, Value> = HashMap::new();
    let mut replied_parents: HashSet<String> = HashSet::new();
    let mut parent_map: HashMap<String, String> = HashMap::new();

    for (rdir_key, entry) in &index_runs {
        if entry["status"].is_object() {
            let mut st_obj = entry["status"].clone();
            if s(&st_obj, "dir").is_empty() {
                st_obj["dir"] = json!(rdir_key);
            }
            overlay_index_meta(
                &mut st_obj,
                &entry["meta"],
                (!rdir_key.is_empty()).then(|| Path::new(rdir_key.as_str())),
            );
            let rid = s(&st_obj, "run").to_string();
            let par = s(&st_obj, "parent").to_string();
            if !rid.is_empty() {
                if !par.is_empty() {
                    parent_map.insert(rid.clone(), par.clone());
                    replied_parents.insert(par);
                }
                all_runs_by_id.insert(rid, st_obj);
            }
        }
    }

    let mut all_repo_runs_flat: Vec<Value> = Vec::new();
    for repo in repos {
        let items = fetch_status(&repo.runs_dir, &index_runs, now);
        for obj in &items {
            let rid = s(obj, "run").to_string();
            let par = s(obj, "parent").to_string();
            if !rid.is_empty() {
                if !par.is_empty() {
                    parent_map.insert(rid.clone(), par.clone());
                    replied_parents.insert(par);
                }
                all_runs_by_id.insert(rid, obj.clone());
            }
            all_repo_runs_flat.push(obj.clone());
        }
        repo_items.push((repo, items));
    }

    let pending_runs = classify_pending_runs(&all_repo_runs_flat);
    let work_items_json: Vec<Value> = work_items.iter().map(work::WorkItem::to_json).collect();
    let pending_split = crate::pulse::split_pending_runs(&all_repo_runs_flat, &work_items_json, now);

    let current_repo = git_toplevel_pure(cwd);
    let current_repo_str = current_repo
        .as_deref()
        .map(|p| norm_path_str(&p.to_string_lossy()))
        .unwrap_or_default();
    let caller_used_delegate = session_used_delegate_in_repo(
        &caller_id,
        &liveness.sessions,
        &current_repo_str,
        &liveness.cur_cwd,
        &repo_items,
        &work_items,
    );
    let allow_cross_session =
        mode == EvalMode::Pending || caller_id.is_empty() || caller_used_delegate;

    let mut out_items: Vec<PendingItem> = Vec::new();
    let mut covered_run_ids: HashSet<String> = HashSet::new();
    let mut adoptable_runs: Vec<(String, String, Option<PathBuf>, bool)> = Vec::new();
    let mut adoptable_seen: HashSet<String> = HashSet::new();

    let (work_fresh_def, work_expired_def) = work_deferred_runs(&work_items, now);
    let (work_owner_blocked_wids, work_owner_blocked_runs) = work_owner_blocked_refs(&work_items);
    let work_overlays = work::collect_active_run_overlays(&work_items, now);
    let mut claimed_items: Vec<ClaimedDisplay> = Vec::new();
    for item in &work_items {
        if item.state == "done" {
            continue;
        }
        if mode == EvalMode::Check
            && !current_repo_str.is_empty()
            && !item_matches_repo(item, &current_repo_str)
            && !(!caller_id.is_empty() && item.caller.trim() == caller_id)
        {
            continue;
        }
        if let Some((note, at, until)) = item.active_claim(now) {
            claimed_items.push(ClaimedDisplay {
                target: item.id.clone(),
                title: item.title.replace(['\n', '\r'], " ").trim().to_string(),
                label: work::active_claim_label(note, at, now),
                note: note.to_string(),
                at: at.to_string(),
                until: until.to_string(),
            });
        }
        for (rid, rc) in &item.run_claims {
            if rc.is_active(now) {
                claimed_items.push(ClaimedDisplay {
                    target: rid.clone(),
                    title: item.title.replace(['\n', '\r'], " ").trim().to_string(),
                    label: work::active_claim_label(&rc.note, &rc.at, now),
                    note: rc.note.clone(),
                    at: rc.at.clone(),
                    until: rc.until.clone(),
                });
            }
        }
    }
    let procs = if !repo_items.is_empty() {
        list_processes()
    } else {
        Vec::new()
    };
    let applying_procs: Vec<(Vec<String>, Option<PathBuf>)> = procs
        .iter()
        .filter_map(|(argv, pcwd)| {
            match_delegate_subcmd(argv, "apply")
                .or_else(|| match_delegate_subcmd(argv, "land"))
                .map(|a| (a, pcwd.clone()))
        })
        .collect();
    let merging_procs: Vec<(Vec<String>, Option<PathBuf>)> = procs
        .iter()
        .filter_map(|(argv, pcwd)| match_delegate_subcmd(argv, "merge").map(|a| (a, pcwd.clone())))
        .collect();
    let (gate_cwds, lane_runs) = active_lane_state(state, &procs);
    let locked_inodes = if !repo_items.is_empty() {
        read_locked_inodes()
    } else {
        None
    };

    let mut live_current: Vec<(String, String, Value, Option<PathBuf>)> = Vec::new();
    let mut live_other: Vec<(String, String, Value, Option<PathBuf>)> = Vec::new();
    let mut pending_unmerged_candidates: Vec<PendingItem> = Vec::new();
    let mut pending_unread_fallback_runs: Vec<PendingItem> = Vec::new();
    let mut verbatim_head_cache: HashMap<String, bool> = HashMap::new();
    let preparing_companion_scouts: HashSet<String> = all_runs_by_id
        .values()
        .filter(|obj| matches!(s(obj, "state"), "scouting" | "starting" | "running"))
        .filter_map(|obj| {
            let sr = s(obj, "scoutRun").trim();
            (!sr.is_empty()).then(|| sr.to_string())
        })
        .collect();

    // ------------------------------------------------------------------
    // 1. Scan leaf runs across discovered repositories
    // ------------------------------------------------------------------
    for (repo, items) in &repo_items {
        if items.is_empty() {
            continue;
        }
        let mut all_by_id: HashMap<String, Value> = HashMap::new();
        let mut parents: HashSet<String> = HashSet::new();
        let mut active_merge_sources: HashSet<String> = HashSet::new();
        for obj in items {
            let rid = s(obj, "run");
            if !rid.is_empty() {
                all_by_id.insert(rid.to_string(), obj.clone());
            }
            let par = s(obj, "parent");
            if !par.is_empty() {
                parents.insert(par.to_string());
            }
            if b(obj, "isMerge")
                && matches!(
                    s(obj, "state"),
                    "running" | "waiting" | "starting" | "queued" | "scouting"
                )
            {
                for src in strings(&obj["merge"]["sourceRuns"]) {
                    if !src.is_empty() {
                        active_merge_sources.insert(src);
                    }
                }
            }
        }

        for orig_obj in items {
            let mut obj = orig_obj.clone();
            let rid = s(&obj, "run").to_string();
            if rid.is_empty() || parents.contains(&rid) || replied_parents.contains(&rid) {
                continue;
            }
            let snap = crate::runs::RunStateSnapshot::from_run_obj(&obj);
            let st = snap.state.clone();
            let run_mode = snap.mode.clone();
            let is_applied = snap.applied;
            let is_cleaned = snap.cleaned;
            let is_adopted_scout = snap.scout_adopted;
            let is_work_closed = snap.work_closed;
            let all_runs_refs: HashMap<String, &Value> = all_runs_by_id
                .iter()
                .map(|(k, v)| (k.clone(), v))
                .collect();
            let empty_parents: HashSet<&str> = HashSet::new();
            let is_replied_by_other =
                is_run_superseded_ref(&obj, "", &empty_parents, &all_runs_refs);
            let is_replied = snap.replied
                || !s(&obj, "continuedBy").trim().is_empty()
                || !s(&obj, "supersededBy").trim().is_empty()
                || is_work_closed;
            let is_question = b(&obj, "question") && !is_replied;
            let is_active_state =
                matches!(st.as_str(), "running" | "waiting" | "starting" | "queued" | "scouting");
            if is_cleaned
                || is_applied
                || is_adopted_scout
                || is_replied_by_other
                || (is_work_closed && !is_active_state)
            {
                continue;
            }

            let base_disp = run_label(&obj, &repo.label, repo.is_current);
            let run_caller = get_run_caller(&mut obj);
            let unclaimed_ts = get_run_unclaimed_ts(&obj);
            let wait_secs = unclaimed_ts.map_or(0, |ts| (now - ts).max(0));
            let wait_mins = (wait_secs / 60) as u64;

            // Compute chain IDs and transitive blocked downstream work items for unmerged write runs
            let chain_ids =
                build_chain_ids_for_run(&rid, &obj, &parent_map, repo.repo_root.as_deref(), state);
            let mut owning_wids = Vec::new();
            let wid_meta = s(&obj, "workId").trim();
            if !wid_meta.is_empty() {
                owning_wids.push(wid_meta.to_string());
            }
            let blocked_downstream = if st == "delivered" && run_mode == "write" {
                work::blocked_downstream_in(&work_items, &chain_ids, &owning_wids)
            } else {
                Vec::new()
            };

            let is_deferred_chain = chain_ids.iter().any(|cid| work_fresh_def.contains(cid))
                || work_overlays.defer_for(&rid, wid_meta).is_some();
            let is_expired_def_chain = chain_ids.iter().any(|cid| work_expired_def.contains(cid));
            let is_claimed_chain = chain_ids
                .iter()
                .any(|cid| work_overlays.run_claims.contains_key(cid))
                || work_overlays.claim_for(&rid, wid_meta).is_some();
            if (is_claimed_chain || is_deferred_chain)
                && !matches!(st.as_str(), "running" | "waiting" | "starting" | "queued" | "scouting")
            {
                continue;
            }

            let is_adoptable = liveness.is_adoptable(&run_caller);
            let in_normal_scope = run_belongs_to_scope(&obj, &caller_id);

            // Check stall-chain cross-repo / cross-session penetration (追加 1)
            let zero_change = is_zero_change_delivery(&obj, &all_by_id);
            let is_unmerged_write = st == "delivered" && run_mode == "write" && !zero_change;
            let has_result_read_for_owner_gate = snap.result_read;
            let is_owner_blocked_chain = is_unmerged_write
                && has_result_read_for_owner_gate
                && ((!wid_meta.is_empty() && work_owner_blocked_wids.contains(wid_meta))
                    || chain_ids
                        .iter()
                        .any(|cid| work_owner_blocked_runs.contains(cid)));
            if is_unmerged_write
                && is_run_verbatim_in_source_head(
                    &obj,
                    repo.repo_root.as_deref(),
                    &mut verbatim_head_cache,
                )
            {
                continue;
            }
            let caller_dead = !run_caller.is_empty() && !liveness.is_alive(&run_caller);
            let stall_penetrates = allow_cross_session
                && is_unmerged_write
                && !blocked_downstream.is_empty()
                && !is_deferred_chain
                && !is_owner_blocked_chain
                && (caller_dead || wait_secs >= stall_penetrate_secs)
                && (repo.is_current || current_repo_str.is_empty() || cross_repo_penetrate);
            let can_takeover = allow_cross_session
                && repo.is_current
                && !run_caller.is_empty()
                && liveness.can_takeover(&run_caller, unclaimed_ts);
            let adopt_in_scope = allow_cross_session
                && is_adoptable
                && (repo.is_current
                    || ((current_repo_str.is_empty() || cross_repo_penetrate)
                        && liveness.same_terminal(&run_caller)));

            if !in_normal_scope && !can_takeover && !adopt_in_scope && !stall_penetrates {
                continue;
            }

            let mut adopt_only = false;
            let mut is_orphan = false;
            let mut disp = base_disp.clone();
            if !in_normal_scope {
                if stall_penetrates {
                    // Cross-session stall-chain penetration: directly blocks active controller!
                    if caller_dead {
                        is_orphan = true;
                    }
                } else if can_takeover {
                    is_orphan = true;
                    disp = format!("[接盘]{base_disp}");
                } else if adopt_in_scope {
                    adopt_only = true;
                } else {
                    continue;
                }
            }

            let mut record_adoptable = || {
                if is_adoptable && adoptable_seen.insert(rid.clone()) {
                    adoptable_runs.push((
                        base_disp.clone(),
                        rid.clone(),
                        repo.repo_root.clone(),
                        repo.is_current,
                    ));
                }
            };

            // 1) Questioning runs -> Tier 1
            if is_question {
                record_adoptable();
                if !adopt_only {
                    covered_run_ids.insert(rid.clone());
                    out_items.push(PendingItem {
                        priority_tier: 1,
                        stall_score: 0,
                        blocked_downstream: Vec::new(),
                        wait_secs,
                        is_orphan,
                        hook_kind: "question",
                        category: "question",
                        category_label: "提问",
                        target_id: rid.clone(),
                        display_name: disp.clone(),
                        repo_root: repo.repo_root.clone(),
                        is_current: repo.is_current,
                        status_text: "等你决定".to_string(),
                        work_id_for_cooldown: None,
                        template: TemplateKind::Question {
                            name: disp,
                            run: rid,
                        },
                    });
                }
                continue;
            }

            // 2) Live runs -> Tier 4 (collected for waiter check)
            if matches!(st.as_str(), "running" | "waiting" | "starting" | "queued" | "scouting") {
                record_adoptable();
                if !adopt_only {
                    if repo.is_current {
                        live_current.push((disp, rid, obj, repo.repo_root.clone()));
                    } else {
                        live_other.push((disp, rid, obj, repo.repo_root.clone()));
                    }
                }
                continue;
            }

            // 3) Unmerged write delivery (non-zero-change)
            if is_unmerged_write {
                if is_run_being_handled(
                    &rid,
                    &obj,
                    repo.repo_root.as_deref(),
                    &applying_procs,
                    &merging_procs,
                    &active_merge_sources,
                    &gate_cwds,
                    &lane_runs,
                    locked_inodes.as_ref(),
                ) {
                    continue;
                }
                if is_deferred_chain || is_owner_blocked_chain {
                    continue;
                }
                record_adoptable();
                if adopt_only {
                    continue;
                }
                let reason = build_unmerged_reason(
                    &obj,
                    is_expired_def_chain,
                    &blocked_downstream,
                    wait_mins,
                );
                let stall_score = (blocked_downstream.len() as u64).saturating_mul(wait_mins);
                let status_text = if reason.is_empty() {
                    "已交付未合入".to_string()
                } else {
                    format!("已交付未合入（{reason}）")
                };
                if !blocked_downstream.is_empty() {
                    // Tier 2: Stall-chain blocking unmerged run (always supersedes unread delivery)
                    covered_run_ids.insert(rid.clone());
                    out_items.push(PendingItem {
                        priority_tier: 2,
                        stall_score,
                        blocked_downstream,
                        wait_secs,
                        is_orphan,
                        hook_kind: "unmerged",
                        category: "stall_unmerged",
                        category_label: "卡链未合",
                        target_id: rid.clone(),
                        display_name: disp.clone(),
                        repo_root: repo.repo_root.clone(),
                        is_current: repo.is_current,
                        status_text,
                        work_id_for_cooldown: None,
                        template: TemplateKind::Unmerged {
                            name: disp,
                            run: rid,
                            reason,
                        },
                    });
                } else {
                    // Candidate for Tier 6 (added after unread events so we don't duplicate Tier 4)
                    pending_unmerged_candidates.push(PendingItem {
                        priority_tier: 6,
                        stall_score: 0,
                        blocked_downstream: Vec::new(),
                        wait_secs,
                        is_orphan,
                        hook_kind: "unmerged",
                        category: "unmerged",
                        category_label: "未合入",
                        target_id: rid.clone(),
                        display_name: disp.clone(),
                        repo_root: repo.repo_root.clone(),
                        is_current: repo.is_current,
                        status_text,
                        work_id_for_cooldown: None,
                        template: TemplateKind::Unmerged {
                            name: disp,
                            run: rid,
                            reason,
                        },
                    });
                }
                continue;
            }

            // 4) Other actionable runs (unread answered / unread failed / unread launch_failed /
            //    unread rejected / unread zero-change).
            //    - `launch_failed` is always tracked in both `hook check` (Stop hook) and `hook pending`
            //      so an orphaned dead launcher is never silently missed.
            //    - Other unread actionable states are tracked for `hook pending` fallback.
            let result_read = !s(&obj, "resultReadAt").trim().is_empty();
            let rdir_str = s(&obj, "dir");
            let rdir_path = (!rdir_str.is_empty()).then(|| Path::new(rdir_str));
            if st == "launch_failed" && !adopt_only && mode == EvalMode::Check {
                if let Some(rdir) = rdir_path {
                    let _ = crate::launch::reap_dead_launch(rdir);
                }
            }
            // In `EvalMode::Check` (Stop hook), once `exit_code` exists (from `fail_launch` or
            // `reap_dead_launch`), a `"failed"` event has already been emitted and `collect_unread_events`
            // governs blocking via the caller's read cursor (`wait` / `events --ack` clears it).
            // Only fall back here when `exit_code` is still absent (e.g. unwritable run dir).
            let check_launch_failed_fallback = mode == EvalMode::Check
                && st == "launch_failed"
                && rdir_path.is_none_or(|p| !p.join("exit_code").exists());
            if (mode == EvalMode::Pending || check_launch_failed_fallback)
                && !adopt_only
                && !is_deferred_chain
                && !is_claimed_chain
                && !(preparing_companion_scouts.contains(&rid)
                    && matches!(st.as_str(), "answered" | "delivered"))
                && is_run_pending_actionable(
                    &st,
                    &run_mode,
                    is_applied,
                    is_cleaned,
                    is_question,
                    result_read,
                    false,
                    zero_change,
                )
            {
                let status_text = match st.as_str() {
                    "launch_failed" => "启动失败未读",
                    "failed" => "失败未读",
                    "rejected" => "被拒未读",
                    "answered" => "已答复未读",
                    _ => "已交付待看",
                }
                .to_string();
                pending_unread_fallback_runs.push(PendingItem {
                    priority_tier: 4,
                    stall_score: 0,
                    blocked_downstream: Vec::new(),
                    wait_secs,
                    is_orphan,
                    hook_kind: "events",
                    category: "unread_delivery",
                    category_label: if st == "launch_failed" {
                        "启动失败"
                    } else {
                        "未读交付"
                    },
                    target_id: rid.clone(),
                    display_name: disp.clone(),
                    repo_root: repo.repo_root.clone(),
                    is_current: repo.is_current,
                    status_text,
                    work_id_for_cooldown: None,
                    template: TemplateKind::UnreadDelivery {
                        name: disp,
                        run: rid,
                    },
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // 2. Work items (evaluated before unread events so `covered_work_ids`
    //    suppresses duplicate raw `work_*` events for the same `wid`):
    //    - Blocking `verify` (>= 30m, never gated by has_idle_slot, penetrates cross-repo/session) -> Tier 2
    //    - Non-blocking `verify` (>= 4h, never gated by has_idle_slot) -> Tier 7
    //    - `ready` with brief (>= 8h, gated by has_idle_slot) -> Tier 7
    //    - `ready` missing brief (>= 1h grace period, gated by has_idle_slot) -> Tier 7
    //    - `blocked` items NEVER alert (only the upstream item blocking them alerts).
    // ------------------------------------------------------------------
    let idle_slot = has_idle_slot(state, current_repo.as_deref(), &repo_items, now);
    let remind_map = if mode == EvalMode::Check {
        load_work_remind(state)
    } else {
        BTreeMap::new()
    };
    let caller_key = if caller_id.is_empty() {
        "default"
    } else {
        caller_id.as_str()
    };

    let yield_ids = if idle_slot {
        work::stop_hook_yield_ids(&work_items, state, now)
    } else {
        HashSet::new()
    };
    for item in &work_items {
        if item.owner.is_some() || item.id.trim().is_empty() {
            continue;
        }
        if item.active_claim_for_latest_or_item(now).is_some() {
            continue;
        }
        let is_apply_conflict = item.state == "attention" && !item.apply_conflicts.is_empty();
        let is_goal_idle = item.goal.as_ref().is_some_and(|g| {
            g.round >= 1
                && g.status != "passed"
                && matches!(item.state.as_str(), "ready" | "attention")
                && !work_items.iter().any(|w| {
                    w.parent == item.id
                        && matches!(w.state.as_str(), "active" | "attention" | "verify")
                })
        });
        if !is_apply_conflict
            && !is_goal_idle
            && !matches!(item.state.as_str(), "ready" | "verify" | "deferred")
        {
            continue;
        }
        if out_items
            .iter()
            .any(|p| p.work_id_for_cooldown.as_deref() == Some(item.id.as_str()))
        {
            continue;
        }
        let item_is_current = item_matches_repo(item, &current_repo_str);
        let item_repo_path =
            (!item.repo.trim().is_empty()).then(|| PathBuf::from(item.repo.trim()));

        let since_ts = (!item.state_since.trim().is_empty())
            .then(|| iso_epoch(item.state_since.trim()))
            .flatten()
            .or_else(|| iso_epoch(item.created_at.trim()));
        let age_secs = since_ts.map_or(0, |ts| (now - ts).max(0));
        let wait_mins = (age_secs / 60) as u64;

        if mode == EvalMode::Check && !is_apply_conflict && !is_goal_idle {
            if let Some(&last_rem) = remind_map.get(&item.id).and_then(|m| m.get(caller_key)) {
                if (now - last_rem) < cooldown_secs {
                    continue;
                }
            }
        }

        let item_caller = item.caller.trim();
        let title_raw = if item.title.trim().is_empty() {
            item.id.clone()
        } else {
            item.title.replace(['\n', '\r'], " ").trim().to_string()
        };

        if is_apply_conflict {
            let blocked_downstream =
                work::blocked_downstream_in(&work_items, &[], std::slice::from_ref(&item.id));
            let is_blocking = !blocked_downstream.is_empty();
            let is_own_item = !caller_id.is_empty() && item_caller == caller_id;
            if !current_repo_str.is_empty()
                && !item_is_current
                && (current_only
                    || (mode == EvalMode::Check
                        && !is_own_item
                        && !(is_blocking && cross_repo_penetrate)))
            {
                continue;
            }
            let caller_dead = !item_caller.is_empty() && !liveness.is_alive(item_caller);
            let mut is_orphan = false;
            if item_caller.is_empty() && !allow_cross_session {
                continue;
            }
            if !item_caller.is_empty() && item_caller != caller_id {
                if !allow_cross_session {
                    continue;
                }
                let penetrates = is_blocking && (caller_dead || age_secs >= stall_penetrate_secs);
                if penetrates {
                    is_orphan = caller_dead;
                } else if liveness.can_takeover(item_caller, since_ts) {
                    is_orphan = true;
                } else {
                    continue;
                }
            }
            let priority_tier = if is_blocking { 2 } else { 4 };
            let stall_score = (blocked_downstream.len() as u64).saturating_mul(wait_mins);
            let files_preview = item.apply_conflicts.join("、");
            out_items.push(PendingItem {
                priority_tier,
                stall_score,
                blocked_downstream,
                wait_secs: age_secs,
                is_orphan,
                hook_kind: "work",
                category: "work_apply_conflict",
                category_label: "合入中（有冲突）",
                target_id: item.id.clone(),
                display_name: title_raw.clone(),
                repo_root: item_repo_path,
                is_current: item_is_current,
                status_text: format!("合入中（有冲突）：{files_preview}"),
                work_id_for_cooldown: Some(item.id.clone()),
                template: TemplateKind::WorkApplyConflict {
                    wid: item.id.clone(),
                    title: title_raw,
                    run: item.latest_run_id().map(str::to_string),
                    files: item.apply_conflicts.clone(),
                },
            });
            continue;
        }

        if item.state == "verify" {
            let blocked_downstream =
                work::blocked_downstream_in(&work_items, &[], std::slice::from_ref(&item.id));
            let is_blocking = !blocked_downstream.is_empty();
            let threshold_secs = if is_blocking {
                stall_verify_secs
            } else {
                verify_stale_secs
            };
            if age_secs < threshold_secs && item.transient_woken.is_none() {
                continue;
            }
            let is_own_item = !caller_id.is_empty() && item_caller == caller_id;
            if !current_repo_str.is_empty()
                && !item_is_current
                && (current_only
                    || (mode == EvalMode::Check
                        && !is_own_item
                        && !(is_blocking && cross_repo_penetrate)))
            {
                continue;
            }
            let caller_dead = !item_caller.is_empty() && !liveness.is_alive(item_caller);
            let mut is_orphan = false;
            if item_caller.is_empty() && !allow_cross_session {
                continue;
            }
            if !item_caller.is_empty() && item_caller != caller_id {
                if !allow_cross_session {
                    continue;
                }
                let penetrates = is_blocking && (caller_dead || age_secs >= stall_penetrate_secs);
                if penetrates {
                    is_orphan = caller_dead;
                } else if liveness.can_takeover(item_caller, since_ts) {
                    is_orphan = true;
                } else {
                    continue;
                }
            }
            let is_applied = item.applied && item.apply_conflicts.is_empty();
            let verify_label = if is_applied { "已合入待结项" } else { "待闭环" };
            let stall_score = (blocked_downstream.len() as u64).saturating_mul(wait_mins);
            let (priority_tier, category, category_label, status_text) = if is_blocking {
                let preview = format_downstream_preview(&blocked_downstream);
                (
                    2,
                    "stall_verify",
                    "卡链待闭环",
                    format!(
                        "{verify_label} {} 分钟（挡 {} 个下游：{preview}）",
                        wait_mins,
                        blocked_downstream.len()
                    ),
                )
            } else {
                let hours = age_secs / 3600;
                let st_text = if is_applied && hours == 0 {
                    "已合入待结项".to_string()
                } else {
                    format!("{verify_label} {hours} 小时")
                };
                (8, "work_verify", verify_label, st_text)
            };
            out_items.push(PendingItem {
                priority_tier,
                stall_score,
                blocked_downstream: blocked_downstream.clone(),
                wait_secs: age_secs,
                is_orphan,
                hook_kind: "work",
                category,
                category_label,
                target_id: item.id.clone(),
                display_name: title_raw.clone(),
                repo_root: item_repo_path,
                is_current: item_is_current,
                status_text,
                work_id_for_cooldown: Some(item.id.clone()),
                template: TemplateKind::WorkVerify {
                    wid: item.id.clone(),
                    title: title_raw,
                    wait_secs: age_secs,
                    blocked_downstream,
                    applied: is_applied,
                },
            });
            continue;
        }

        if is_goal_idle {
            let is_own_item = !caller_id.is_empty() && item_caller == caller_id;
            if !current_repo_str.is_empty()
                && !item_is_current
                && (current_only || (mode == EvalMode::Check && !is_own_item))
            {
                continue;
            }
            let mut is_orphan = false;
            if item_caller.is_empty() && !allow_cross_session {
                continue;
            }
            if !item_caller.is_empty() && item_caller != caller_id {
                if !allow_cross_session || !liveness.can_takeover(item_caller, since_ts) {
                    continue;
                }
                is_orphan = true;
            }
            if let Some(ref g) = item.goal {
                out_items.push(PendingItem {
                    priority_tier: 6,
                    stall_score: 0,
                    blocked_downstream: Vec::new(),
                    wait_secs: age_secs,
                    is_orphan,
                    hook_kind: "work",
                    category: "goal_idle",
                    category_label: "目标空闲",
                    target_id: item.id.clone(),
                    display_name: title_raw.clone(),
                    repo_root: item_repo_path,
                    is_current: item_is_current,
                    status_text: format!(
                        "第 {} 轮未达标（{}），无活跃子卡",
                        g.round, g.status
                    ),
                    work_id_for_cooldown: None,
                    template: TemplateKind::GoalIdle {
                        wid: item.id.clone(),
                        title: title_raw,
                        round: g.round,
                        status: g.status.clone(),
                    },
                });
            }
            continue;
        }

        // `ready` items: gated by `has_idle_slot`
        if !idle_slot {
            continue;
        }
        let is_own_item = !caller_id.is_empty() && item_caller == caller_id;
        if !current_repo_str.is_empty()
            && !item_is_current
            && (current_only || (mode == EvalMode::Check && !is_own_item))
        {
            continue;
        }
        let mut is_orphan = false;
        if item_caller.is_empty() && !allow_cross_session {
            continue;
        }
        if !item_caller.is_empty() && item_caller != caller_id {
            if !allow_cross_session || !liveness.can_takeover(item_caller, since_ts) {
                continue;
            }
            is_orphan = true;
        }

        let tier8 = if item.state == "deferred" {
            work::deferred_hook_reminder(item, &work_items, &yield_ids, now).map(
                |(detail, status_text, cat, lbl, is_yield)| {
                    let tpl = TemplateKind::WorkStaleDefer {
                        wid: item.id.clone(),
                        title: title_raw.clone(),
                        detail,
                        is_yield,
                    };
                    (cat, lbl, age_secs, status_text, tpl)
                },
            )
        } else {
            let brief = item.brief.trim();
            if brief.is_empty() && item.goal.is_none() {
                // Requirement D: 1h grace period for missing-brief ready items (measured from entering `ready`).
                (age_secs >= missing_brief_grace_secs || item.transient_woken.is_some())
                    .then(|| {
                        let tpl = TemplateKind::WorkMissingBrief {
                            wid: item.id.clone(),
                            title: title_raw.clone(),
                        };
                        ("work_missing_brief", "缺说明", age_secs, "没有任务说明".into(), tpl)
                    })
            } else if item.goal.is_none()
                && (age_secs >= ready_stale_secs || item.transient_woken.is_some())
            {
                let hours = (age_secs / 3600) as u64;
                let st = if item.transient_woken.is_some() && hours == 0 {
                    "暂缓已唤醒待派".into()
                } else {
                    format!("就绪 {hours} 小时没派")
                };
                let tpl = TemplateKind::WorkReady {
                    wid: item.id.clone(),
                    title: title_raw.clone(),
                    hours,
                    brief: brief.to_string(),
                };
                Some(("work_ready", "就绪未派", age_secs, st, tpl))
            } else {
                None
            }
        };
        if let Some((category, category_label, wait_secs, status_text, template)) = tier8 {
            out_items.push(PendingItem {
                priority_tier: 8,
                stall_score: 0,
                blocked_downstream: Vec::new(),
                wait_secs,
                is_orphan,
                hook_kind: "work",
                category,
                category_label,
                target_id: item.id.clone(),
                display_name: title_raw,
                repo_root: item_repo_path,
                is_current: item_is_current,
                status_text,
                work_id_for_cooldown: Some(item.id.clone()),
                template,
            });
        }
    }

    let mut covered_work_ids: HashSet<String> = out_items
        .iter()
        .filter_map(|p| {
            p.work_id_for_cooldown
                .clone()
                .or_else(|| (p.hook_kind == "work" && !p.target_id.is_empty()).then(|| p.target_id.clone()))
        })
        .collect();

    // ------------------------------------------------------------------
    // 3. Unread alert events past caller's cursor (Tier 3)
    // ------------------------------------------------------------------
    collect_unread_events(
        state,
        cache,
        cwd,
        now,
        orphan_secs,
        mode,
        current_only,
        cross_repo_penetrate,
        allow_cross_session,
        &caller_id,
        &cursors_doc,
        &work_by_id,
        &work_overlays,
        &all_runs_by_id,
        &replied_parents,
        &preparing_companion_scouts,
        &mut liveness,
        &mut covered_run_ids,
        &mut covered_work_ids,
        &mut adoptable_runs,
        &mut adoptable_seen,
        &mut verbatim_head_cache,
        &mut out_items,
    );

    // Add Tier 5 unmerged runs that were NOT already emitted as Tier 2 or Tier 3 unread deliveries
    for item in pending_unmerged_candidates {
        if !covered_run_ids.contains(&item.target_id) {
            covered_run_ids.insert(item.target_id.clone());
            out_items.push(item);
        }
    }

    // Include unread fallback runs not already covered by unread events:
    // - In `hook pending` mode: all unread actionable runs.
    // - In `hook check` (Stop hook) mode: `launch_failed` runs (even if launcher died before emitting an event).
    for item in pending_unread_fallback_runs {
        if (mode == EvalMode::Pending || item.category_label == "启动失败")
            && !covered_run_ids.contains(&item.target_id)
        {
            covered_run_ids.insert(item.target_id.clone());
            out_items.push(item);
        }
    }

    // ------------------------------------------------------------------
    // 4. Uncovered live runs -> Tier 4 (`waiter`)
    //    Active parent runs covered by a waiter transitively cover their
    //    companion `scoutRun` so `wait <parent>` does not trigger a false
    //    waiter block on the companion scout run.
    // ------------------------------------------------------------------
    if !live_current.is_empty() || !live_other.is_empty() {
        let waiters = active_waiters(&procs);
        let mut covered_companion_scouts: HashSet<String> = HashSet::new();
        let mut raw_uncovered: Vec<(String, String, bool, Option<PathBuf>, Value)> = Vec::new();
        for (is_cur, list) in [(true, &live_current), (false, &live_other)] {
            for (disp, rid, obj, rroot) in list {
                let rdir_str = s(obj, "dir");
                let rdir = (!rdir_str.is_empty()).then(|| Path::new(rdir_str));
                if waiter_covers_run(
                    rdir,
                    rid,
                    obj,
                    rroot.as_deref(),
                    is_cur,
                    &waiters,
                    locked_inodes.as_ref(),
                ) {
                    let sr = s(obj, "scoutRun").trim();
                    if !sr.is_empty() {
                        covered_companion_scouts.insert(sr.to_string());
                    }
                } else {
                    raw_uncovered.push((
                        disp.clone(),
                        rid.clone(),
                        is_cur,
                        rdir.map(Path::to_path_buf),
                        obj.clone(),
                    ));
                }
            }
        }
        let mut uncovered: Vec<(String, String, bool, Option<PathBuf>, Value)> = raw_uncovered
            .into_iter()
            .filter(|(_, rid, _, _, _)| !covered_companion_scouts.contains(rid))
            .collect();
        if !uncovered.is_empty() {
            uncovered.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.1.cmp(&b.1)));
            let any_current = uncovered.iter().any(|(_, _, cur, _, _)| *cur);
            let first_name = uncovered[0].0.clone();
            let count = uncovered.len();
            let run_ids: Vec<String> = uncovered
                .iter()
                .take(8)
                .map(|(_, r, _, _, _)| r.clone())
                .collect();
            let target_id = uncovered[0].1.clone();
            let fastest_eta = fastest_waiter_eta(state, now, &uncovered);
            out_items.push(PendingItem {
                priority_tier: 5,
                stall_score: 0,
                blocked_downstream: Vec::new(),
                wait_secs: 0,
                is_orphan: false,
                hook_kind: "waiter",
                category: "waiter",
                category_label: "在跑无人等",
                target_id,
                display_name: first_name.clone(),
                repo_root: None,
                is_current: any_current,
                status_text: format!("等 {count} 个委派在跑，没有挂等待"),
                work_id_for_cooldown: None,
                template: TemplateKind::Waiter {
                    name: first_name,
                    count,
                    any_current,
                    run_ids,
                    fastest_eta,
                },
            });
        }
    }

    // ------------------------------------------------------------------
    // 5. Adoptable runs from dead same-terminal/same-cwd session -> Tier 6
    // ------------------------------------------------------------------
    for (disp, rid, rroot, is_cur) in adoptable_runs {
        if covered_run_ids.contains(&rid) {
            continue;
        }
        out_items.push(PendingItem {
            priority_tier: 7,
            stall_score: 0,
            blocked_downstream: Vec::new(),
            wait_secs: 0,
            is_orphan: true,
            hook_kind: "adopt",
            category: "adopt",
            category_label: "待接手",
            target_id: rid.clone(),
            display_name: disp.clone(),
            repo_root: rroot,
            is_current: is_cur,
            status_text: "原会话已失效，同终端/同目录可接手".to_string(),
            work_id_for_cooldown: None,
            template: TemplateKind::Adopt {
                name: disp,
                run: rid,
            },
        });
    }


    // ------------------------------------------------------------------
    // 5b. Owner drop directory pending files (zero-lock, metadata-only lstat)
    //     - Tier 2 when any matched Q/D item blocks >= 1 downstream work item
    //     - Tier 3 otherwise (grouped per repository, 1 summary item per repo)
    // ------------------------------------------------------------------
    {
        let has_caller_cursor =
            !caller_id.is_empty() && cursors_doc["callers"][&caller_id].is_object();
        let is_new_caller = !caller_id.is_empty() && !has_caller_cursor;
        let cursor_entry = if has_caller_cursor {
            &cursors_doc["callers"][&caller_id]
        } else if cursors_doc["default"].is_object() {
            &cursors_doc["default"]
        } else {
            &Value::Null
        };
        let cursor_seq = cursor_entry["seq"].as_u64().unwrap_or(0);
        let new_caller_window_secs =
            (orphan_secs as i64).saturating_add(18 * 3600).max(NEW_CALLER_EVENT_WINDOW_SECS);
        let new_caller_alert_floor = if is_new_caller {
            new_caller_event_floors(&cursors_doc, crate::events::latest_seq_in(state)).1
        } else {
            cursor_seq
        };
        let drop_snap = crate::owner_drop::inspect_readonly(state, &work_items, current_repo.as_deref());
        let mut by_repo: BTreeMap<String, Vec<crate::owner_drop::PendingDrop>> = BTreeMap::new();
        for d in drop_snap.pending {
            if !allow_cross_session {
                continue;
            }
            if d.seen_seq > 0 && d.seen_seq <= cursor_seq {
                continue;
            }
            if is_new_caller
                && d.seen_seq > 0
                && d.seen_seq <= new_caller_alert_floor
                && (now - d.mtime_sec()) >= new_caller_window_secs
            {
                continue;
            }
            let drop_repo_norm = norm_repo_str(&d.repo);
            let drop_is_current = !current_repo_str.is_empty() && drop_repo_norm == current_repo_str;
            if !drop_is_current && current_only {
                continue;
            }
            by_repo.entry(d.repo.clone()).or_default().push(d);
        }

        for (repo_key, mut drops) in by_repo {
            if drops.is_empty() {
                continue;
            }
            let drop_repo_norm = norm_repo_str(&repo_key);
            let drop_is_current =
                !current_repo_str.is_empty() && drop_repo_norm == current_repo_str;
            let repo_label = drops[0].repo_label.clone();
            let repo_prefix = if drop_is_current || repo_label.is_empty() {
                String::new()
            } else {
                format!("【{repo_label}】")
            };

            let mut all_blocked_set: HashSet<String> = HashSet::new();
            let mut drop_blocks: HashMap<String, Vec<String>> = HashMap::new();
            for d in &drops {
                let mut blk = Vec::new();
                for qid in &d.matched_ids {
                    for down in work::blocked_downstream_in(&work_items, &[], std::slice::from_ref(qid)) {
                        all_blocked_set.insert(down.clone());
                        if !blk.contains(&down) {
                            blk.push(down);
                        }
                    }
                }
                drop_blocks.insert(d.rel_path.clone(), blk);
            }
            let mut blocked_downstream: Vec<String> = all_blocked_set.into_iter().collect();
            blocked_downstream.sort();

            drops.sort_by(|a, b| {
                let a_blk = drop_blocks.get(&a.rel_path).map_or(0, Vec::len);
                let b_blk = drop_blocks.get(&b.rel_path).map_or(0, Vec::len);
                b_blk
                    .cmp(&a_blk)
                    .then_with(|| (!b.matched_ids.is_empty()).cmp(&(!a.matched_ids.is_empty())))
                    .then_with(|| b.mtime_ns.cmp(&a.mtime_ns))
                    .then_with(|| a.rel_path.cmp(&b.rel_path))
            });

            let count = drops.len();
            let primary = &drops[0];
            let matched_qid = primary.matched_ids.first().cloned();
            let matched_title = matched_qid
                .as_deref()
                .and_then(|qid| work_by_id.get(qid))
                .map(|w| w.title.replace(['\n', '\r'], " ").trim().to_string());
            let size_text = crate::owner_drop::format_size_human(primary.size);
            let time_text = primary.local_time_short();
            let wait_secs = (now - primary.mtime_sec()).max(0);
            let wait_mins = (wait_secs / 60) as u64;
            let is_blocking = !blocked_downstream.is_empty();
            let owns_drop = !caller_id.is_empty()
                && drops.iter().any(|d| {
                    d.matched_ids.iter().any(|qid| {
                        work_by_id
                            .get(qid.as_str())
                            .is_some_and(|w| w.caller.trim() == caller_id)
                    }) || d.sole_open_act_id.as_deref().is_some_and(|sid| {
                        work_by_id
                            .get(sid)
                            .is_some_and(|w| w.caller.trim() == caller_id)
                    })
                });
            if mode == EvalMode::Check
                && !current_repo_str.is_empty()
                && !drop_is_current
                && (current_only || (!owns_drop && !(is_blocking && cross_repo_penetrate)))
            {
                continue;
            }
            let (priority_tier, category, category_label, stall_score) = if is_blocking {
                (
                    2,
                    "stall_owner_drop",
                    "卡链交接",
                    (blocked_downstream.len() as u64).saturating_mul(wait_mins.max(1)),
                )
            } else {
                (4, "owner_drop", "交接投递", 0)
            };
            let display_name = if count > 1 {
                format!("{repo_prefix}{} 等 {count} 个文件", primary.rel_path)
            } else {
                format!("{repo_prefix}{}", primary.rel_path)
            };
            let status_text = if let Some(ref qid) = matched_qid {
                format!("{size_text}，{time_text}，可能对应 [{qid}]")
            } else if let Some(ref sid) = primary.sole_open_act_id {
                format!("{size_text}，{time_text}，本仓待动手项：{sid}")
            } else {
                format!("{size_text}，{time_text}")
            };

            out_items.push(PendingItem {
                priority_tier,
                stall_score,
                blocked_downstream,
                wait_secs,
                is_orphan: false,
                hook_kind: "owner_drop",
                category,
                category_label,
                target_id: primary.rel_path.clone(),
                display_name,
                repo_root: Some(PathBuf::from(&repo_key)),
                is_current: drop_is_current,
                status_text,
                work_id_for_cooldown: None,
                template: TemplateKind::OwnerDrop {
                    repo_prefix,
                    primary_path: primary.rel_path.clone(),
                    count,
                    size_text,
                    time_text,
                    matched_qid,
                    matched_title,
                    sole_open_act_id: primary.sole_open_act_id.clone(),
                },
            });
        }
    }

    // ------------------------------------------------------------------
    // 5b. Colab idle guard (strictly read-only local cache file, P13)
    //     Tier 0: burning remote GPU credits while idle (dead PID / stale
    //     log > 5m / orphan assignment > 2m). Missing file is silently skipped.
    // ------------------------------------------------------------------
    let colab_snap_opt = crate::colab::inspect_readonly_in(cache, now);
    if let Some(ref colab_snap) = colab_snap_opt {
        for alert in &colab_snap.idle_alerts {
            let rate_str = alert.format_rate();
            let target_id = alert
                .session
                .clone()
                .unwrap_or_else(|| format!("colab-{}", alert.reason_code));
            let display_name = format!(
                "{} 空转 {}m ({} CU/h)",
                alert.gpu, alert.idle_mins, rate_str
            );
            out_items.push(PendingItem {
                priority_tier: 0,
                stall_score: u64::MAX / 2,
                blocked_downstream: Vec::new(),
                wait_secs: (alert.idle_mins as i64).saturating_mul(60),
                is_orphan: false,
                hook_kind: "colab_idle",
                category: "colab_idle",
                category_label: "Colab 空转",
                target_id,
                display_name,
                repo_root: None,
                is_current: true,
                status_text: alert.reason_text.clone(),
                work_id_for_cooldown: None,
                template: TemplateKind::ColabIdle {
                    gpu: alert.gpu.clone(),
                    idle_mins: alert.idle_mins,
                    rate: rate_str,
                    session: alert.session.clone(),
                    reason: alert.reason_text.clone(),
                },
            });
        }
    }

    // ------------------------------------------------------------------
    // 5b-auth. Account login-expired guard (`agy` + `colab`, read-only).
    //     Reports each newly expired account (`<provider>:<id>:<authFailedEpoch>`)
    //     once per Stop Hook caller (`auth-remind.json` dedup) and always in
    //     `hook pending`; automatically disappears once re-login clears `authFailedEpoch`.
    // ------------------------------------------------------------------
    let mut active_auth_fail_keys: BTreeSet<String> = BTreeSet::new();
    {
        let auth_remind = if mode == EvalMode::Check {
            load_auth_remind(state)
        } else {
            BTreeMap::new()
        };
        for af in crate::agy_accounts::detect_auth_failures_in(state) {
            let dedup_key = format!("agy:{}:{}", af.id, af.auth_failed_epoch);
            active_auth_fail_keys.insert(dedup_key.clone());
            if mode == EvalMode::Check
                && auth_remind
                    .get(&dedup_key)
                    .and_then(|m| m.get(caller_key))
                    .is_some()
            {
                continue;
            }
            let login_cmd = format!("{cli} agy login {}", af.id, cli = crate::common::cli_name());
            let reason = af
                .last_error
                .unwrap_or_else(|| "登录已失效".to_string());
            let wait_secs = (now - af.auth_failed_epoch).max(0);
            out_items.push(PendingItem {
                priority_tier: 0,
                stall_score: u64::MAX / 4,
                blocked_downstream: Vec::new(),
                wait_secs,
                is_orphan: false,
                hook_kind: "auth_failed",
                category: "auth_failed",
                category_label: "账号登录失效",
                target_id: format!("agy:{}", af.id),
                display_name: format!("agy 账号 {}", af.id),
                repo_root: None,
                is_current: true,
                status_text: "登录已失效".to_string(),
                work_id_for_cooldown: None,
                template: TemplateKind::AuthFailed {
                    provider: "agy".to_string(),
                    account: af.id,
                    login_cmd,
                    reason,
                    auth_failed_epoch: af.auth_failed_epoch,
                    dedup_key,
                },
            });
        }
        if let Some(ref colab_snap) = colab_snap_opt {
            for af in &colab_snap.auth_failures {
                let acct = af.display_account().to_string();
                let dedup_key = format!("colab:{acct}:{}", af.auth_failed_epoch);
                active_auth_fail_keys.insert(dedup_key.clone());
                if mode == EvalMode::Check
                    && auth_remind
                        .get(&dedup_key)
                        .and_then(|m| m.get(caller_key))
                        .is_some()
                {
                    continue;
                }
                let login_cmd = af.login_command();
                let reason = af
                    .last_error
                    .clone()
                    .unwrap_or_else(|| "登录已失效".to_string());
                let wait_secs = (now - af.auth_failed_epoch).max(0);
                out_items.push(PendingItem {
                    priority_tier: 0,
                    stall_score: u64::MAX / 4,
                    blocked_downstream: Vec::new(),
                    wait_secs,
                    is_orphan: false,
                    hook_kind: "auth_failed",
                    category: "auth_failed",
                    category_label: "账号登录失效",
                    target_id: format!("colab:{acct}"),
                    display_name: format!("Colab 账号 {acct}"),
                    repo_root: None,
                    is_current: true,
                    status_text: "登录已失效".to_string(),
                    work_id_for_cooldown: None,
                    template: TemplateKind::AuthFailed {
                        provider: "colab".to_string(),
                        account: acct,
                        login_cmd,
                        reason,
                        auth_failed_epoch: af.auth_failed_epoch,
                        dedup_key,
                    },
                });
            }
        }
    }

    // ------------------------------------------------------------------
    // 5c. Repository external tables (`.delegate.json` `"tables"`)
    //     Strictly zero-subprocess, zero-lock, read-only JSON snapshots.
    //     - Stale snapshots suppress all `alerts[]`.
    //     - Unused delegate sessions (`!allow_cross_session`) silently pass.
    //     - `EvalMode::Check` isolates to current repo or alerts whose `workId`
    //       belongs to current caller (or high alerts blocking downstream >= 30m).
    //     - Active `work claim` on `alert.workId` exempts the alert.
    //     - `high` (with config `hook == "high"`) -> Tier 3 (after stall, before unread/waiter).
    //     - `normal` -> Tier 8 (shared with low-priority work reminders, default 6h cooldown).
    // ------------------------------------------------------------------
    let mut table_warnings: Vec<Value> = Vec::new();
    let mut fresh_table_keys: BTreeSet<String> = BTreeSet::new();
    let mut active_table_alert_keys: BTreeSet<String> = BTreeSet::new();
    {
        let discovered_roots: Vec<PathBuf> = repo_items
            .iter()
            .filter_map(|(r, _)| r.repo_root.clone())
            .collect();
        let table_repos = crate::tables::collect_target_repos(
            state,
            &work_items,
            current_repo.as_deref(),
            &discovered_roots,
        );
        let loaded_tables = crate::tables::inspect_repos_readonly(state, &table_repos, now);
        if !loaded_tables.is_empty() {
            let table_remind = crate::tables::TableRemindState::load(state);
            for lt in loaded_tables {
                match lt.state {
                    crate::tables::TableLoadState::Missing => {}
                    crate::tables::TableLoadState::Invalid { ref reason } => {
                        let tbl_cur = current_repo_str.is_empty()
                            || norm_repo_str(&lt.repo_key) == current_repo_str;
                        if mode == EvalMode::Pending || tbl_cur || cross_repo_penetrate {
                            table_warnings.push(json!({
                                "id": lt.config.id,
                                "title": lt.config.title,
                                "repo": lt.repo_key,
                                "repoLabel": lt.repo_label,
                                "snapshotPath": lt.config.snapshot_path,
                                "error": reason,
                            }));
                        }
                    }
                    crate::tables::TableLoadState::Ok(ref snap) => {
                        if snap.is_stale {
                            continue;
                        }
                        fresh_table_keys.insert(lt.table_key());
                        for alert in &snap.alerts {
                            let full_alert_key = crate::tables::alert_key(
                                &lt.repo_key,
                                &lt.config.id,
                                &alert.id,
                            );
                            active_table_alert_keys.insert(full_alert_key.clone());

                            if !allow_cross_session {
                                continue;
                            }
                            let Some(eff_sev) = lt.config.hook.effective_severity(&alert.severity)
                            else {
                                continue;
                            };
                            if table_remind.is_snoozed(&lt.repo_key, &lt.config.id, &alert.id, now)
                            {
                                continue;
                            }
                            let bound_work = alert
                                .work_id
                                .as_deref()
                                .and_then(|wid| work_by_id.get(wid).copied());
                            if crate::tables::is_alert_work_claimed(
                                &lt.repo_key,
                                &lt.config.id,
                                alert,
                                &work_by_id,
                                &work_items,
                                now,
                            ) {
                                continue;
                            }

                            let table_is_current = current_repo_str.is_empty()
                                || norm_repo_str(&lt.repo_key) == current_repo_str;
                            let bound_to_caller = !caller_id.is_empty()
                                && bound_work.is_some_and(|w| w.caller.trim() == caller_id);
                            let blocking_penetrate = eff_sev == "high"
                                && bound_work.is_some_and(|w| {
                                    let bd = work::blocked_downstream_in(
                                        &work_items,
                                        &[],
                                        std::slice::from_ref(&w.id),
                                    );
                                    if bd.is_empty() {
                                        return false;
                                    }
                                    let wc = w.caller.trim();
                                    let dead = !wc.is_empty() && !liveness.is_alive(wc);
                                    let since = if !w.state_since.trim().is_empty() {
                                        w.state_since.trim()
                                    } else {
                                        w.created_at.trim()
                                    };
                                    let age = iso_epoch(since).map_or(0, |ts| (now - ts).max(0));
                                    dead || age >= stall_penetrate_secs
                                });

                            if !current_repo_str.is_empty() && !table_is_current {
                                if current_only {
                                    continue;
                                }
                                if mode == EvalMode::Check
                                    && !bound_to_caller
                                    && !(blocking_penetrate && cross_repo_penetrate)
                                {
                                    continue;
                                }
                            }

                            if mode == EvalMode::Check {
                                let eff_cd = alert.cooldown_seconds.unwrap_or_else(|| {
                                    if eff_sev == "high" {
                                        crate::tables::DEFAULT_HIGH_COOLDOWN_SECONDS
                                    } else {
                                        crate::tables::DEFAULT_NORMAL_COOLDOWN_SECONDS
                                    }
                                });
                                if table_remind.is_in_cooldown(
                                    &lt.repo_key,
                                    &lt.config.id,
                                    &alert.id,
                                    caller_key,
                                    eff_cd,
                                    now,
                                ) {
                                    continue;
                                }
                            }

                            let priority_tier = if eff_sev == "high" { 3 } else { 8 };
                            let (category, category_label) = if eff_sev == "high" {
                                ("table_high", "外挂表告警")
                            } else {
                                ("table_normal", "外挂表")
                            };
                            let repo_prefix = if table_is_current || lt.repo_label.is_empty() {
                                String::new()
                            } else {
                                format!("【{}】", lt.repo_label)
                            };
                            let display_name = format!("{repo_prefix}[{}]", lt.config.title);
                            let token = crate::tables::hook_token(&lt.config.id, &alert.id);
                            out_items.push(PendingItem {
                                priority_tier,
                                stall_score: 0,
                                blocked_downstream: Vec::new(),
                                wait_secs: snap.age_seconds,
                                is_orphan: false,
                                hook_kind: "table",
                                category,
                                category_label,
                                target_id: token,
                                display_name,
                                repo_root: Some(lt.repo_root.clone()),
                                is_current: table_is_current,
                                status_text: alert.message.clone(),
                                work_id_for_cooldown: None,
                                template: TemplateKind::TableAlert {
                                    table_id: lt.config.id.clone(),
                                    table_title: lt.config.title.clone(),
                                    alert_id: alert.id.clone(),
                                    severity: eff_sev.to_string(),
                                    message: alert.message.clone(),
                                    next: alert.next.clone(),
                                    work_id: alert.work_id.clone(),
                                    detail_path: alert.detail_path.clone(),
                                    repo_prefix,
                                    cooldown_key: full_alert_key,
                                },
                            });
                        }
                    }
                }
            }
        }
    }

    // ------------------------------------------------------------------
    // 6. Deterministic priority ordering
    //    Tier 0: Colab idle GPU guard (real credit burn)
    //    Tier 1: question
    //    Tier 2: stall-chain blocking items (highest stall_score first)
    //    Tier 3: external table high-severity alerts (`table_high`)
    //    Tier 4: unread deliveries, unread alert events & non-blocking owner drops
    //    Tier 5: uncovered live runs (waiter)
    //    Tier 6: non-blocking unmerged write runs
    //    Tier 7: adoptable dead-caller runs
    //    Tier 8: work items & external table normal alerts (`table_normal`)
    // ------------------------------------------------------------------
    out_items.sort_by(|a, b| {
        a.priority_tier
            .cmp(&b.priority_tier)
            .then_with(|| b.stall_score.cmp(&a.stall_score))
            .then_with(|| b.blocked_downstream.len().cmp(&a.blocked_downstream.len()))
            .then_with(|| a.is_orphan.cmp(&b.is_orphan))
            .then_with(|| b.wait_secs.cmp(&a.wait_secs))
            .then_with(|| a.target_id.cmp(&b.target_id))
    });

    EvalOutput {
        items: out_items,
        claimed_items,
        pending_runs,
        controller_pending_runs: pending_split.active_pending,
        stale_pending_runs: pending_split.stale_pending,
        caller_id,
        allow_cross_session,
        table_warnings,
        fresh_table_keys,
        active_table_alert_keys,
        active_auth_fail_keys,
    }
}

/// Compute `(non_own_seq_floor, non_own_alert_seq_floor)` for a caller not yet recorded in
/// `cursors["callers"]`.
/// - `non_own_seq_floor`: baseline floor for non-own events (`default.seq`, lifted to
///   `latest_seq - NEW_CALLER_MAX_SEQ_LAG` when `default.seq` lags far behind `events.jsonl`).
/// - `non_own_alert_seq_floor`: floor for non-own non-delivery alerts (`work_ready`,
///   `queue_paused`, `needs_attention`, etc., which emit `delegate events --since`), also lifted
///   to the highest cursor among existing callers so a new session does not inherit ancient
///   alerts already read by prior sessions when `default` stayed frozen at an old seq.
pub(super) fn new_caller_event_floors(cursors_doc: &Value, latest_seq: u64) -> (u64, u64) {
    let default_seq = cursors_doc["default"]["seq"].as_u64().unwrap_or(0);
    let tail_floor = latest_seq.saturating_sub(NEW_CALLER_MAX_SEQ_LAG);
    let non_own_seq_floor = default_seq.max(tail_floor);
    let max_other_caller_seq = cursors_doc["callers"]
        .as_object()
        .map(|m| {
            m.values()
                .filter_map(|v| v["seq"].as_u64())
                .max()
                .unwrap_or(0)
        })
        .unwrap_or(0);
    let non_own_alert_seq_floor = non_own_seq_floor.max(max_other_caller_seq);
    (non_own_seq_floor, non_own_alert_seq_floor)
}

#[allow(clippy::too_many_arguments)]
pub(super) fn collect_unread_events(
    state: &Path,
    cache: &Path,
    cwd: &str,
    now: i64,
    orphan_secs: f64,
    mode: EvalMode,
    current_only: bool,
    cross_repo_penetrate: bool,
    allow_cross_session: bool,
    caller_id: &str,
    cursors_doc: &Value,
    work_by_id: &HashMap<String, &WorkItem>,
    work_overlays: &work::ActiveRunOverlays,
    all_runs_by_id: &HashMap<String, Value>,
    replied_parents: &HashSet<String>,
    preparing_companion_scouts: &HashSet<String>,
    liveness: &mut CallerLivenessChecker,
    covered_run_ids: &mut HashSet<String>,
    covered_work_ids: &mut HashSet<String>,
    adoptable_runs: &mut Vec<(String, String, Option<PathBuf>, bool)>,
    adoptable_seen: &mut HashSet<String>,
    verbatim_head_cache: &mut HashMap<String, bool>,
    out_items: &mut Vec<PendingItem>,
) {
    let has_caller_cursor = !caller_id.is_empty() && cursors_doc["callers"][caller_id].is_object();
    let is_new_caller = !caller_id.is_empty() && !has_caller_cursor;
    let entry = if has_caller_cursor {
        &cursors_doc["callers"][caller_id]
    } else if cursors_doc["default"].is_object() {
        &cursors_doc["default"]
    } else {
        &Value::Null
    };
    let cursor_seq = entry["seq"].as_u64().unwrap_or(0);
    let read_floor = if is_new_caller { 0 } else { cursor_seq };
    let evs = crate::events::read_since_in(state, read_floor);
    if evs.is_empty() {
        return;
    }
    let (new_caller_non_own_floor, new_caller_alert_floor) = if is_new_caller {
        new_caller_event_floors(cursors_doc, crate::events::latest_seq_in(state))
    } else {
        (cursor_seq, cursor_seq)
    };
    let new_caller_window_secs =
        (orphan_secs as i64).saturating_add(18 * 3600).max(NEW_CALLER_EVENT_WINDOW_SECS);
    let new_caller_cutoff_ts = now.saturating_sub(new_caller_window_secs);
    let mut read_runs: HashMap<String, u64> = HashMap::new();
    if let Some(rr) = entry["readRuns"].as_object() {
        for (k, v) in rr {
            if let Some(seq) = v.as_u64() {
                read_runs.insert(k.clone(), seq);
            }
        }
    }

    let current_repo_str = git_toplevel_pure(cwd).map(|p| norm_path_str(&p.to_string_lossy()));

    let mut candidates: Vec<(u64, Value, bool)> = Vec::new();
    let mut resolving = ResolvingSeqs::default();

    for ev in evs {
        if !ev.is_object() {
            continue;
        }
        let Some(seq) = ev["seq"].as_u64() else {
            continue;
        };
        if !is_new_caller && seq <= cursor_seq {
            continue;
        }
        let kind = s(&ev, "kind");
        let pl = &ev["payload"];
        let run_id = s(&ev, "run").trim();

        match kind {
            "applied" => ResolvingSeqs::bump(&mut resolving.applied, run_id, seq),
            "cleaned" => ResolvingSeqs::bump(&mut resolving.cleaned, run_id, seq),
            "stopped" => ResolvingSeqs::bump(&mut resolving.stopped, run_id, seq),
            "delivered" | "rejected" | "failed" | "question" => {
                ResolvingSeqs::bump(&mut resolving.terminal, run_id, seq);
            }
            "premerge_ready" => ResolvingSeqs::bump(&mut resolving.premerge_ready, run_id, seq),
            "review_verdict" if s(pl, "verdict") == "PASS" => {
                ResolvingSeqs::bump(&mut resolving.review_pass, run_id, seq);
            }
            "started" => {
                let par = s(pl, "parent").trim();
                if !par.is_empty() {
                    ResolvingSeqs::bump(&mut resolving.replied, par, seq);
                }
            }
            _ => {}
        }

        let is_alert = UNREAD_ALERT_KINDS.contains(&kind)
            || (kind == "review_verdict" && s(pl, "verdict") == "NEEDS_CONTROLLER")
            || (kind == "work_woken" && s(pl, "trigger") != "manual");
        if !is_alert {
            continue;
        }
        // `owner_drop` is already evaluated authoritatively from live drop state by
        // `owner_drop::inspect_readonly` in `evaluate_core`; skip raw event duplicates here.
        if kind == "owner_drop" {
            continue;
        }
        if is_new_caller && !event_belongs_to_caller(&ev, caller_id, all_runs_by_id, work_by_id) {
            let is_run_delivery_or_question =
                matches!(kind, "delivered" | "failed" | "rejected" | "question")
                    && !run_id.is_empty();
            let floor = if is_run_delivery_or_question {
                new_caller_non_own_floor
            } else {
                new_caller_alert_floor
            };
            if seq <= floor {
                continue;
            }
            if iso_epoch(s(&ev, "at")).is_some_and(|ts| ts < new_caller_cutoff_ts) {
                continue;
            }
        }
        let ev_repo_norm = event_repo_norm(&ev, work_by_id, all_runs_by_id);
        let ev_is_current = current_repo_str
            .as_deref()
            .is_some_and(|cur| !ev_repo_norm.is_empty() && ev_repo_norm == cur);
        if current_only && current_repo_str.is_some() && !ev_is_current {
            continue;
        }
        let is_non_run_event = run_id.is_empty()
            || matches!(
                kind,
                "work_ready"
                    | "work_defer_expired"
                    | "work_woken"
                    | "work_stale"
                    | "queue_paused"
                    | "needs_attention"
            );
        if mode == EvalMode::Check
            && current_repo_str.is_some()
            && !ev_is_current
            && is_non_run_event
            && !event_belongs_to_caller(&ev, caller_id, all_runs_by_id, work_by_id)
        {
            continue;
        }
        if !run_id.is_empty() && !ev_is_current {
            if let Some(run_obj) = all_runs_by_id.get(run_id) {
                if !run_belongs_to_scope(run_obj, caller_id) {
                    let rc = get_run_caller_readonly(run_obj);
                    if !((current_repo_str.is_none() || cross_repo_penetrate)
                        && liveness.is_adoptable(&rc)
                        && liveness.same_terminal(&rc))
                    {
                        continue;
                    }
                }
            } else if mode == EvalMode::Check
                && current_repo_str.is_some()
                && !event_belongs_to_caller(&ev, caller_id, all_runs_by_id, work_by_id)
            {
                continue;
            }
        }
        if !run_id.is_empty() && read_runs.get(run_id).is_some_and(|&rseq| seq <= rseq) {
            continue;
        }
        candidates.push((seq, ev, ev_is_current));
    }

    if candidates.is_empty() {
        return;
    }

    let need_queue = candidates
        .iter()
        .any(|(_, ev, _)| s(ev, "kind") == "queue_paused");
    let queue_items_by_name = if need_queue {
        load_queue_items_by_name(state)
    } else {
        None
    };

    let mut seen_event_keys: HashSet<String> = HashSet::new();

    for (seq, ev, ev_is_current) in candidates {
        if is_alert_event_stale(
            &ev,
            seq,
            now,
            work_by_id,
            work_overlays,
            all_runs_by_id,
            replied_parents,
            &resolving,
            queue_items_by_name.as_ref(),
            cache,
            verbatim_head_cache,
        ) {
            continue;
        }
        let kind = s(&ev, "kind");
        let pl = &ev["payload"];
        let rid = s(&ev, "run").trim().to_string();
        let ev_repo_path = {
            let r = s(&ev, "repo").trim();
            (!r.is_empty()).then(|| PathBuf::from(r))
        };
        let ev_ts = iso_epoch(s(&ev, "at"));

        let mut is_orphan = false;
        if kind == "work_stale" {
            let wid = s(pl, "workId").trim();
            if let Some(w) = (!wid.is_empty()).then(|| work_by_id.get(wid)).flatten() {
                let w_caller = w.caller.trim();
                if w_caller.is_empty() && !allow_cross_session {
                    continue;
                }
                if !w_caller.is_empty() && w_caller != caller_id {
                    let since_ts = iso_epoch(w.state_since.trim()).or(ev_ts);
                    if allow_cross_session && liveness.can_takeover(w_caller, since_ts) {
                        is_orphan = true;
                    } else {
                        continue;
                    }
                }
            } else if !allow_cross_session {
                continue;
            }
        } else if !rid.is_empty()
            && !matches!(kind, "work_ready" | "work_defer_expired" | "work_woken")
        {
            if let Some(run_obj) = all_runs_by_id.get(&rid) {
                let run_caller = get_run_caller_readonly(run_obj);
                if run_caller.is_empty() && !allow_cross_session {
                    continue;
                }
                if !run_caller.is_empty() && run_caller != caller_id {
                    if !allow_cross_session {
                        continue;
                    }
                    let adoptable = liveness.is_adoptable(&run_caller);
                    if !ev_is_current
                        && !((current_repo_str.is_none() || cross_repo_penetrate)
                            && adoptable
                            && liveness.same_terminal(&run_caller))
                    {
                        continue;
                    }
                    if adoptable && adoptable_seen.insert(rid.clone()) {
                        let raw_name = {
                            let n = s(pl, "name");
                            if !n.is_empty() {
                                n
                            } else {
                                let rn = s(run_obj, "name");
                                if !rn.is_empty() {
                                    rn
                                } else {
                                    rid.as_str()
                                }
                            }
                        };
                        adoptable_runs.push((
                            strip_reply_prefixes(raw_name),
                            rid.clone(),
                            ev_repo_path.clone(),
                            ev_is_current,
                        ));
                    }
                    let ts = ev_ts.or_else(|| get_run_unclaimed_ts(run_obj));
                    if ev_is_current && liveness.can_takeover(&run_caller, ts) {
                        is_orphan = true;
                    } else {
                        continue;
                    }
                }
            } else if !allow_cross_session {
                continue;
            }
        } else if !allow_cross_session {
            continue;
        }

        // Deduplicate against runs already emitted in Tier 1 (question) or Tier 2 (stall_unmerged)
        if !rid.is_empty() && covered_run_ids.contains(&rid) {
            continue;
        }

        let wait_secs = ev_ts.map_or(0, |t| (now - t).max(0));
        let raw_name = {
            let n = s(pl, "name");
            if !n.is_empty() {
                n.to_string()
            } else {
                let qn = s(pl, "queueName");
                if !qn.is_empty() {
                    qn.to_string()
                } else if !rid.is_empty() {
                    rid.clone()
                } else {
                    "?".to_string()
                }
            }
        };
        let clean_name = strip_reply_prefixes(&raw_name.replace(['\n', '\r'], " "));
        let repo_label = ev_repo_path
            .as_deref()
            .and_then(Path::file_name)
            .and_then(|n| n.to_str())
            .unwrap_or("");
        let base_disp = if ev_is_current || repo_label.is_empty() {
            clean_name.clone()
        } else {
            format!("【{repo_label}】{clean_name}")
        };
        let disp = if is_orphan {
            format!("[接盘]{base_disp}")
        } else {
            base_disp
        };

        if matches!(kind, "delivered" | "failed" | "rejected") && !rid.is_empty() {
            if kind == "delivered" && preparing_companion_scouts.contains(&rid) {
                continue;
            }
            covered_run_ids.insert(rid.clone());
            out_items.push(PendingItem {
                priority_tier: 4,
                stall_score: 0,
                blocked_downstream: Vec::new(),
                wait_secs,
                is_orphan,
                hook_kind: "events",
                category: "unread_delivery",
                category_label: "未读交付",
                target_id: rid.clone(),
                display_name: disp.clone(),
                repo_root: ev_repo_path,
                is_current: ev_is_current,
                status_text: "已交付待看".to_string(),
                work_id_for_cooldown: None,
                template: TemplateKind::UnreadDelivery {
                    name: disp,
                    run: rid,
                },
            });
            continue;
        }

        if kind == "question" && !rid.is_empty() {
            covered_run_ids.insert(rid.clone());
            out_items.push(PendingItem {
                priority_tier: 1,
                stall_score: 0,
                blocked_downstream: Vec::new(),
                wait_secs,
                is_orphan,
                hook_kind: "question",
                category: "question",
                category_label: "提问",
                target_id: rid.clone(),
                display_name: disp.clone(),
                repo_root: ev_repo_path,
                is_current: ev_is_current,
                status_text: "等你决定".to_string(),
                work_id_for_cooldown: None,
                template: TemplateKind::Question {
                    name: disp,
                    run: rid,
                },
            });
            continue;
        }

        // Other alert events (`work_ready`, `queue_paused`, `needs_attention`, `review_verdict`, ...)
        let wid = s(pl, "workId").trim();
        if !wid.is_empty() && covered_work_ids.contains(wid) {
            continue;
        }
        if kind == "work_ready" && !wid.is_empty() {
            if let Some(w) = work_by_id.get(wid) {
                if w.brief.trim().is_empty() && w.auto_dispatch.is_none() {
                    continue;
                }
            }
        }
        if matches!(kind, "work_stale" | "work_defer_expired" | "work_woken") && !wid.is_empty() {
            if let Some(w) = work_by_id.get(wid) {
                if w.state == "verify" && w.applied && w.apply_conflicts.is_empty() {
                    let dedup_key = format!("work_verify:{wid}");
                    if !seen_event_keys.insert(dedup_key) {
                        continue;
                    }
                    covered_work_ids.insert(w.id.clone());
                    let title_raw = if w.title.trim().is_empty() {
                        w.id.clone()
                    } else {
                        w.title.replace(['\n', '\r'], " ").trim().to_string()
                    };
                    let since_raw = if !w.state_since.trim().is_empty() {
                        w.state_since.trim()
                    } else {
                        w.created_at.trim()
                    };
                    let age_secs = iso_epoch(since_raw).map_or(wait_secs, |ts| (now - ts).max(0));
                    let hours = age_secs / 3600;
                    let status_text = if hours == 0 {
                        "已合入待结项".to_string()
                    } else {
                        format!("已合入待结项 {hours} 小时")
                    };
                    out_items.push(PendingItem {
                        priority_tier: 4,
                        stall_score: 0,
                        blocked_downstream: Vec::new(),
                        wait_secs: age_secs,
                        is_orphan,
                        hook_kind: "work",
                        category: "work_verify",
                        category_label: "已合入待结项",
                        target_id: w.id.clone(),
                        display_name: title_raw.clone(),
                        repo_root: ev_repo_path,
                        is_current: ev_is_current,
                        status_text,
                        work_id_for_cooldown: Some(w.id.clone()),
                        template: TemplateKind::WorkVerify {
                            wid: w.id.clone(),
                            title: title_raw,
                            wait_secs: age_secs,
                            blocked_downstream: Vec::new(),
                            applied: true,
                        },
                    });
                    continue;
                }
            }
        }
        let label = if !wid.is_empty() {
            format!("{wid}:{}", raw_name.replace(['\n', '\r'], " "))
        } else {
            raw_name.replace(['\n', '\r'], " ")
        };
        let dedup_key = format!("{kind}:{rid}:{wid}:{label}");
        if !seen_event_keys.insert(dedup_key) {
            continue;
        }
        let prefix = if is_orphan { "[接盘]" } else { "" };
        let preview = format!("{prefix}{}:{label}", kind_label(kind));
        let target_id = if !rid.is_empty() {
            rid
        } else if !wid.is_empty() {
            wid.to_string()
        } else {
            label.clone()
        };
        if !wid.is_empty() {
            covered_work_ids.insert(wid.to_string());
        }
        out_items.push(PendingItem {
            priority_tier: 4,
            stall_score: 0,
            blocked_downstream: Vec::new(),
            wait_secs,
            is_orphan,
            hook_kind: "events",
            category: "unread_event",
            category_label: "未读事件",
            target_id,
            display_name: label,
            repo_root: ev_repo_path,
            is_current: ev_is_current,
            status_text: preview.clone(),
            work_id_for_cooldown: (!wid.is_empty()).then(|| wid.to_string()),
            template: TemplateKind::UnreadEvent {
                preview,
                cursor_seq: seq.saturating_sub(1),
            },
        });
    }
}

