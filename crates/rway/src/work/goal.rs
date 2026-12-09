use super::*;
use std::io::Write;
use std::process::Command;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GoalPrimarySummary {
    pub name: String,
    pub value: f64,
    pub target: f64,
    pub dir: String,
    pub min_delta: f64,
    pub noisy: bool,
}

impl GoalPrimarySummary {
    pub(super) fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let value = obj.get("value")?.as_f64()?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("primary")
            .trim()
            .to_string();
        let target = obj.get("target").and_then(Value::as_f64).unwrap_or(0.0);
        let dir = match obj.get("dir").and_then(Value::as_str).unwrap_or("max") {
            "min" => "min".to_string(),
            _ => "max".to_string(),
        };
        let min_delta = obj
            .get("min_delta")
            .or_else(|| obj.get("minDelta"))
            .and_then(Value::as_f64)
            .unwrap_or(0.0)
            .max(0.0);
        let noisy = obj.get("noisy").and_then(Value::as_bool).unwrap_or(false);
        Some(Self {
            name,
            value,
            target,
            dir,
            min_delta,
            noisy,
        })
    }

    pub(super) fn to_json(&self) -> Value {
        let mut obj = json!({
            "name": self.name,
            "value": self.value,
            "target": self.target,
            "dir": self.dir,
            "minDelta": self.min_delta,
        });
        if self.noisy {
            obj["noisy"] = json!(true);
        }
        obj
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct GoalSpec {
    pub target_probe: String,
    pub guard_probes: Vec<String>,
    pub protect: Vec<String>,
    pub best_commit: String,
    pub best_primary: Option<f64>,
    pub round: u32,
    pub stagnant_rounds: u32,
    pub status: String,
    pub last_primary: Option<GoalPrimarySummary>,
}

impl GoalSpec {
    pub(super) fn from_value(v: &Value) -> Option<Self> {
        let obj = v.as_object()?;
        let target_probe = s(v, "targetProbe").trim().to_string();
        if target_probe.is_empty() {
            return None;
        }
        let status = match s(v, "status") {
            st @ ("active" | "passed" | "regressed" | "stagnant") => st.to_string(),
            _ => "active".to_string(),
        };
        Some(Self {
            target_probe,
            guard_probes: strings(&v["guardProbes"]),
            protect: strings(&v["protect"]),
            best_commit: s(v, "bestCommit").trim().to_string(),
            best_primary: obj.get("bestPrimary").and_then(Value::as_f64),
            round: obj.get("round").and_then(Value::as_u64).unwrap_or(0) as u32,
            stagnant_rounds: obj
                .get("stagnantRounds")
                .and_then(Value::as_u64)
                .unwrap_or(0) as u32,
            status,
            last_primary: GoalPrimarySummary::from_value(&v["lastPrimary"]),
        })
    }

    pub(super) fn to_json(&self) -> Value {
        let mut obj = json!({
            "targetProbe": self.target_probe,
            "round": self.round,
            "stagnantRounds": self.stagnant_rounds,
            "status": if self.status.is_empty() { "active" } else { self.status.as_str() },
        });
        if !self.guard_probes.is_empty() {
            obj["guardProbes"] = json!(self.guard_probes);
        }
        if !self.protect.is_empty() {
            obj["protect"] = json!(self.protect);
        }
        if !self.best_commit.is_empty() {
            obj["bestCommit"] = json!(self.best_commit);
        }
        if let Some(bp) = self.best_primary {
            obj["bestPrimary"] = json!(bp);
        }
        if let Some(ref lp) = self.last_primary {
            obj["lastPrimary"] = lp.to_json();
        }
        obj
    }
}

pub fn probe_log_path(state: &Path, id: &str) -> PathBuf {
    state.join("work-probes").join(format!("{id}.jsonl"))
}

pub(super) fn append_probe_record(state: &Path, id: &str, record: &Value) -> Res<()> {
    let path = probe_log_path(state, id);
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    }
    let mut f = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .map_err(|e| format!("{}: {e}", path.display()))?;
    let line = serde_json::to_string(record).map_err(|e| e.to_string())?;
    writeln!(f, "{line}").map_err(|e| format!("{}: {e}", path.display()))?;
    Ok(())
}

pub(super) fn read_probe_records(state: &Path, id: &str) -> Vec<Value> {
    let path = probe_log_path(state, id);
    let Ok(raw) = fs::read_to_string(&path) else {
        return Vec::new();
    };
    raw.lines()
        .filter(|l| !l.trim().is_empty())
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .collect()
}

pub fn inherited_goal_protect(item: &WorkItem, state: &Path) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    if let Some(g) = &item.goal {
        for p in &g.protect {
            if !out.contains(p) {
                out.push(p.clone());
            }
        }
    }
    if !item.parent.is_empty() {
        let items = load_raw_readonly(state);
        if let Some(g) = items
            .iter()
            .find(|w| w.id == item.parent)
            .and_then(|p| p.goal.as_ref())
        {
            for p in &g.protect {
                if !out.contains(p) {
                    out.push(p.clone());
                }
            }
        }
    }
    out
}

pub fn inherited_goal_protect_for_id(wid: &str, state: &Path) -> Vec<String> {
    let Some(norm) = normalize_work_id(wid) else {
        return Vec::new();
    };
    let items = load_raw_readonly(state);
    let Some(item) = items.iter().find(|w| w.id == norm) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    if let Some(g) = &item.goal {
        for p in &g.protect {
            if !out.contains(p) {
                out.push(p.clone());
            }
        }
    }
    if !item.parent.is_empty() {
        if let Some(g) = items
            .iter()
            .find(|w| w.id == item.parent)
            .and_then(|p| p.goal.as_ref())
        {
            for p in &g.protect {
                if !out.contains(p) {
                    out.push(p.clone());
                }
            }
        }
    }
    out
}

pub(super) fn is_primary_improved(best: Option<f64>, p: &GoalPrimarySummary) -> bool {
    let Some(prev) = best else {
        return true;
    };
    let delta = if p.dir == "min" {
        prev - p.value
    } else {
        p.value - prev
    };
    if p.min_delta > 0.0 {
        delta + 1e-12 >= p.min_delta
    } else {
        delta > 0.0
    }
}

struct ProbeRunOutput {
    cmd: String,
    exit_code: i32,
    passed: bool,
    primary: Option<GoalPrimarySummary>,
    submetrics: Option<serde_json::Map<String, Value>>,
    artifacts: Vec<String>,
    raw_json: Option<Value>,
}

fn parse_probe_stdout(cmd: &str, stdout: &str, exit_code: i32) -> ProbeRunOutput {
    let last_line = stdout.lines().rev().find(|l| !l.trim().is_empty()).unwrap_or("");
    if let Ok(v) = serde_json::from_str::<Value>(last_line.trim()) {
        if v.is_object() {
            let passed_field = v.get("passed").and_then(Value::as_bool);
            let passed = exit_code == 0 && passed_field.unwrap_or(true);
            let primary = v.get("primary").and_then(GoalPrimarySummary::from_value);
            let submetrics = v.get("submetrics").and_then(Value::as_object).cloned();
            let artifacts = strings(&v["artifacts"]);
            return ProbeRunOutput {
                cmd: cmd.to_string(),
                exit_code,
                passed,
                primary,
                submetrics,
                artifacts,
                raw_json: Some(v),
            };
        }
    }
    ProbeRunOutput {
        cmd: cmd.to_string(),
        exit_code,
        passed: exit_code == 0,
        primary: None,
        submetrics: None,
        artifacts: Vec::new(),
        raw_json: None,
    }
}

fn run_probe_cmd(cmd: &str, cwd: &Path) -> Res<ProbeRunOutput> {
    let out = Command::new("sh")
        .arg("-c")
        .arg(cmd)
        .current_dir(cwd)
        .output()
        .map_err(|e| format!("failed to run probe `{cmd}`: {e}"))?;
    let exit_code = out.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(parse_probe_stdout(cmd, &stdout, exit_code))
}

fn git_head_commit(cwd: &Path) -> String {
    Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(cwd)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

pub(super) fn is_open_direct_child(item: &WorkItem, goal_id: &str) -> bool {
    item.parent == goal_id
        && item.state != "done"
        && item.state != "dropped"
        && item.closed_kind != "dropped"
}

pub(super) fn format_open_children_probe_notice(open_children: &[String]) -> Option<String> {
    if open_children.is_empty() {
        return None;
    }
    const MAX_LISTED: usize = 5;
    let preview = if open_children.len() > MAX_LISTED {
        format!("{} 等", open_children[..MAX_LISTED].join(", "))
    } else {
        open_children.join(", ")
    };
    Some(format!(
        "探针通过，但仍有 {} 张子卡未闭环（{}），待子卡收口后再结项",
        open_children.len(),
        preview
    ))
}

pub(super) fn run_probe_in_state(
    state: &Path,
    wid: &str,
    note: &str,
    rejected_run: &str,
) -> Res<(WorkItem, Value)> {
    let norm = normalize_work_id(wid).ok_or_else(|| format!("invalid work id: '{wid}'"))?;
    // 1. Read target & guard probe commands without holding the state lock.
    let (repo_str, target_probe, guard_probes) = {
        let items = load_raw_readonly(state);
        let item = items
            .iter()
            .find(|w| w.id == norm)
            .ok_or_else(|| format!("work item '{norm}' not found"))?;
        let g = item
            .goal
            .as_ref()
            .ok_or_else(|| format!("work item '{norm}' is not a --goal item"))?;
        (
            item.repo.clone(),
            g.target_probe.clone(),
            g.guard_probes.clone(),
        )
    };
    let cwd = if !repo_str.is_empty() && Path::new(&repo_str).is_dir() {
        PathBuf::from(&repo_str)
    } else {
        std::env::current_dir().map_err(|e| e.to_string())?
    };

    // 2. Run guard probes and target probe outside lock.
    let mut guard_outputs = Vec::with_capacity(guard_probes.len());
    for gp in &guard_probes {
        guard_outputs.push(run_probe_cmd(gp, &cwd)?);
    }
    let target_out = run_probe_cmd(&target_probe, &cwd)?;
    let commit = git_head_commit(&cwd);
    let now_iso = iso();

    let all_guards_ok = guard_outputs.iter().all(|g| g.passed);
    let overall_passed = all_guards_ok && target_out.passed;

    // 3. Acquire lock, append probe record, update summary in work.jsonl, and reconcile.
    let prefetch = prefetch_reconcile_for_state(state, &[]);
    let _guard = crate::locks::acquire_state(state).map_err(|e| e.to_string())?;
    let mut items = load_raw(state);
    let pos = items
        .iter()
        .position(|w| w.id == norm)
        .ok_or_else(|| format!("work item '{norm}' not found"))?;
    let open_children: Vec<String> = items
        .iter()
        .filter(|w| is_open_direct_child(w, &norm))
        .map(|w| w.id.clone())
        .collect();
    let (record, updated_item) = {
        let item = &mut items[pos];
        let has_open_closure = item.has_open_closure();
        let blocked_by_open_children = overall_passed && !open_children.is_empty();
        let (round, status) = {
            let g = item
                .goal
                .as_mut()
                .ok_or_else(|| format!("work item '{norm}' is not a --goal item"))?;
            g.round = g.round.saturating_add(1);
            if !all_guards_ok {
                g.status = "regressed".to_string();
            } else {
                let improved = match &target_out.primary {
                    Some(p) => is_primary_improved(g.best_primary, p),
                    None => overall_passed,
                };
                if improved {
                    if let Some(ref p) = target_out.primary {
                        g.best_primary = Some(p.value);
                    }
                    if !commit.is_empty() {
                        g.best_commit = commit.clone();
                    }
                    g.stagnant_rounds = 0;
                } else {
                    g.stagnant_rounds = g.stagnant_rounds.saturating_add(1);
                }

                if overall_passed {
                    g.stagnant_rounds = 0;
                    if g.best_commit.is_empty() && !commit.is_empty() {
                        g.best_commit = commit.clone();
                    }
                    if blocked_by_open_children {
                        g.status = "active".to_string();
                    } else {
                        g.status = "passed".to_string();
                    }
                } else if g.stagnant_rounds >= 3 {
                    g.status = "stagnant".to_string();
                } else {
                    g.status = "active".to_string();
                }
            }
            g.last_primary = target_out.primary.clone();
            (g.round, g.status.clone())
        };

        if blocked_by_open_children {
            item.set_state("active", &now_iso);
        } else {
            match status.as_str() {
                "regressed" | "stagnant" => {
                    item.set_state("attention", &now_iso);
                }
                "passed" => {
                    if has_open_closure {
                        item.set_state("verify", &now_iso);
                    } else {
                        item.closed_kind = "auto".into();
                        item.close_evidence = format!("goal probe passed (round {round})");
                        item.defer_streak = 0;
                        item.clear_all_claims();
                        item.set_state("done", &now_iso);
                    }
                }
                _ => {
                    if matches!(item.state.as_str(), "attention" | "deferred") {
                        item.set_state("ready", &now_iso);
                    }
                }
            }
        }
        item.updated_at = now_iso.clone();

        let guards_json: Vec<Value> = guard_outputs
            .iter()
            .map(|go| {
                json!({
                    "cmd": go.cmd,
                    "passed": go.passed,
                    "exitCode": go.exit_code,
                })
            })
            .collect();
        let mut target_json = json!({
            "cmd": target_out.cmd,
            "passed": target_out.passed,
            "exitCode": target_out.exit_code,
        });
        if let Some(ref p) = target_out.primary {
            target_json["primary"] = p.to_json();
        }
        if let Some(ref sm) = target_out.submetrics {
            target_json["submetrics"] = Value::Object(sm.clone());
        }
        if let Some(ref raw) = target_out.raw_json {
            target_json["output"] = raw.clone();
        }
        let mut rec = json!({
            "kind": "probe",
            "at": now_iso,
            "round": round,
            "commit": commit,
            "passed": overall_passed,
            "status": status,
            "target": target_json,
            "guards": guards_json,
        });
        if !note.trim().is_empty() {
            rec["note"] = json!(note.trim());
        }
        if !rejected_run.trim().is_empty() {
            rec["rejectedRun"] = json!(rejected_run.trim());
        }
        if !target_out.artifacts.is_empty() {
            rec["artifacts"] = json!(target_out.artifacts);
        }
        if blocked_by_open_children {
            rec["openChildren"] = json!(open_children);
        }
        append_probe_record(state, &norm, &rec)?;
        (rec, item.clone())
    };

    let idle_scope = idle_scope_for_repos(&[updated_item.repo.as_str()]);
    let outcome = reconcile_all_locked_scoped(
        state,
        &mut items,
        None,
        Some(&prefetch),
        Some(&idle_scope),
    );
    save_raw(state, &items)?;
    let final_item = items
        .into_iter()
        .find(|w| w.id == norm)
        .unwrap_or(updated_item);
    drop(_guard);
    let _ = emit_reconcile_events_and_dispatch(state, &outcome);
    Ok((final_item, record))
}

pub(super) fn probe_cmd(args: &[String]) -> Res<i32> {
    let mut wid: Option<String> = None;
    let mut note = String::new();
    let mut rejected_run = String::new();
    let mut json_mode = crate::output::json_enabled();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        let take_val = |k: &str, idx: &mut usize| -> Res<String> {
            match inline {
                Some(v) => Ok(v.to_string()),
                None => {
                    *idx += 1;
                    args.get(*idx)
                        .cloned()
                        .ok_or_else(|| format!("argument {k}: expected one argument"))
                }
            }
        };
        match key {
            "--json" => json_mode = true,
            "--note" => note = take_val(key, &mut i)?,
            "--record-rejected" => rejected_run = take_val(key, &mut i)?,
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--note", "--record-rejected", "--json"],
                    &format!(
                        "{} work probe <Wxx> [--note \"失败假设\"] [--record-rejected <run>] [--json]",
                        crate::common::cli_name()
                    ),
                ));
            }
            other => {
                if wid.is_some() {
                    return Err(format!("unexpected extra argument: '{other}'"));
                }
                wid = Some(other.to_string());
            }
        }
        i += 1;
    }
    let wid = wid.ok_or_else(|| {
        format!(
            "usage: {} work probe <Wxx> [--note \"失败假设\"] [--record-rejected <run>] [--json]",
            crate::common::cli_name()
        )
    })?;

    let state = state_dir();
    let (item, rec) = run_probe_in_state(&state, &wid, &note, &rejected_run)?;
    if json_mode {
        println!(
            "{}",
            json!({
                "item": item.to_json(),
                "probe": rec,
            })
        );
    } else if let Some(ref g) = item.goal {
        let primary_str = g
            .last_primary
            .as_ref()
            .map(|p| format!(" · {}={}/{}({})", p.name, p.value, p.target, p.dir))
            .unwrap_or_default();
        println!(
            "[{}] probe r{} · goal={} · state={}{}",
            item.id, g.round, g.status, item.state, primary_str
        );
        let open_children: Vec<String> = rec["openChildren"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|v| v.as_str().map(str::to_string))
                    .collect()
            })
            .unwrap_or_default();
        if let Some(notice) = format_open_children_probe_notice(&open_children) {
            println!("{notice}");
        }
    }
    Ok(0)
}

pub(super) fn amend_goal_in_state(
    state: &Path,
    wid: &str,
    reason: &str,
    target_probe: Option<String>,
    guard_probes: Option<Vec<String>>,
    protect: Option<Vec<String>>,
) -> Res<(WorkItem, Value)> {
    let norm = normalize_work_id(wid).ok_or_else(|| format!("invalid work id: '{wid}'"))?;
    let reason = reason.trim();
    if reason.is_empty() {
        return Err("--reason is required and must be non-empty".into());
    }
    if target_probe.is_none() && guard_probes.is_none() && protect.is_none() {
        return Err("amend requires at least one of --target-probe, --guard-probe, or --protect".into());
    }
    let norm_protect = if let Some(mut p) = protect {
        crate::launch::normalize_protect(&mut p)?;
        Some(p)
    } else {
        None
    };

    let now_iso = iso();
    let _guard = crate::locks::acquire_state(state).map_err(|e| e.to_string())?;
    let mut items = load_raw(state);
    let pos = items
        .iter()
        .position(|w| w.id == norm)
        .ok_or_else(|| format!("work item '{norm}' not found"))?;
    let item = &mut items[pos];
    let g = item
        .goal
        .as_mut()
        .ok_or_else(|| format!("work item '{norm}' is not a --goal item"))?;

    let before = json!({
        "targetProbe": g.target_probe,
        "guardProbes": g.guard_probes,
        "protect": g.protect,
    });
    if let Some(tp) = target_probe {
        let tp = tp.trim().to_string();
        if tp.is_empty() {
            return Err("--target-probe cannot be empty".into());
        }
        g.target_probe = tp;
    }
    if let Some(gp) = guard_probes {
        g.guard_probes = gp;
    }
    if let Some(pr) = norm_protect {
        g.protect = pr;
    }
    let after = json!({
        "targetProbe": g.target_probe,
        "guardProbes": g.guard_probes,
        "protect": g.protect,
    });
    item.updated_at = now_iso.clone();

    let audit = json!({
        "kind": "amend",
        "at": now_iso,
        "reason": reason,
        "before": before,
        "after": after,
    });
    append_probe_record(state, &norm, &audit)?;
    let updated = item.clone();
    save_raw(state, &items)?;
    Ok((updated, audit))
}

pub(super) fn amend_meta_in_state(
    state: &Path,
    work_id: &str,
    product: Option<String>,
    refs: &[String],
    clear_refs: bool,
    private: Option<bool>,
) -> Res<WorkItem> {
    let norm = normalize_work_id(work_id)
        .ok_or_else(|| format!("invalid work id '{work_id}' (expected W001...)"))?;
    let _guard = crate::locks::acquire_state(state).map_err(|e| e.to_string())?;
    let mut items = load_raw(state);
    let _ = migrate_legacy_locked(state, &mut items);
    let pos = items
        .iter()
        .position(|w| w.id == norm)
        .ok_or_else(|| format!("work item '{norm}' not found"))?;
    let item = &mut items[pos];
    if let Some(p) = product {
        item.product = p;
    }
    if clear_refs {
        item.external_refs.clear();
    }
    if !refs.is_empty() {
        merge_external_refs(&mut item.external_refs, refs);
    }
    if let Some(priv_flag) = private {
        item.private = priv_flag;
    }
    item.updated_at = iso();
    let updated = item.clone();
    save_raw(state, &items)?;
    Ok(updated)
}

pub(super) fn amend_cmd(args: &[String]) -> Res<i32> {
    let mut wid: Option<String> = None;
    let mut reason = String::new();
    let mut target_probe: Option<String> = None;
    let mut guard_probes: Option<Vec<String>> = None;
    let mut protect: Option<Vec<String>> = None;
    let mut product: Option<String> = None;
    let mut refs: Vec<String> = Vec::new();
    let mut clear_refs = false;
    let mut private: Option<bool> = None;
    let mut saw_private = false;
    let mut saw_no_private = false;
    let mut json_mode = crate::output::json_enabled();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        let take_val = |k: &str, idx: &mut usize| -> Res<String> {
            match inline {
                Some(v) => Ok(v.to_string()),
                None => {
                    *idx += 1;
                    args.get(*idx)
                        .cloned()
                        .ok_or_else(|| format!("argument {k}: expected one argument"))
                }
            }
        };
        match key {
            "--json" => json_mode = true,
            "--reason" => reason = take_val(key, &mut i)?,
            "--target-probe" => target_probe = Some(take_val(key, &mut i)?),
            "--guard-probe" => {
                let v = take_val(key, &mut i)?;
                guard_probes.get_or_insert_with(Vec::new).push(v);
            }
            "--protect" => {
                let v = take_val(key, &mut i)?;
                protect.get_or_insert_with(Vec::new).push(v);
            }
            "--product" => {
                let v = take_val(key, &mut i)?;
                product = Some(validate_product(&v)?);
            }
            "--ref" => {
                let v = take_val(key, &mut i)?;
                let norm = validate_external_ref(&v)?;
                if !refs.contains(&norm) {
                    refs.push(norm);
                }
            }
            "--clear-refs" => clear_refs = true,
            "--private" => {
                saw_private = true;
                private = Some(true);
            }
            "--no-private" => {
                saw_no_private = true;
                private = Some(false);
            }
            "--note" => {
                return Err(format!(
                    "work amend does not accept --note; use '{cli} note <Wxx> \"...\"' to add a followup note, or '--reason' to amend contract fields",
                    cli = crate::common::cli_name()
                ));
            }
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &[
                        "--reason",
                        "--target-probe",
                        "--guard-probe",
                        "--protect",
                        "--product",
                        "--ref",
                        "--clear-refs",
                        "--private",
                        "--no-private",
                        "--json",
                    ],
                    &format!(
                        "{} work amend <Wxx> [--product TAG] [--ref REF...] [--clear-refs] [--private|--no-private] [--reason \"<理由>\" --target-probe <cmd> ...] [--json]",
                        crate::common::cli_name()
                    ),
                ));
            }
            other => {
                if wid.is_some() {
                    return Err(format!("unexpected extra argument: '{other}'"));
                }
                wid = Some(other.to_string());
            }
        }
        i += 1;
    }
    if saw_private && saw_no_private {
        return Err("--private and --no-private cannot be combined".into());
    }
    let wid = wid.ok_or_else(|| {
        format!(
            "usage: {} work amend <Wxx> [--product TAG] [--ref REF...] [--clear-refs] [--private|--no-private] [--reason \"<理由>\" --target-probe <cmd> ...]",
            crate::common::cli_name()
        )
    })?;

    let has_goal_amend =
        target_probe.is_some() || guard_probes.is_some() || protect.is_some();
    let has_meta_amend =
        product.is_some() || !refs.is_empty() || clear_refs || private.is_some();

    let state = state_dir();
    let mut audit_opt: Option<Value> = None;
    let mut final_item: Option<WorkItem> = None;

    if has_goal_amend || !has_meta_amend {
        let (item, audit) = amend_goal_in_state(
            &state,
            &wid,
            &reason,
            target_probe,
            guard_probes,
            protect,
        )?;
        audit_opt = Some(audit);
        final_item = Some(item);
    }
    if has_meta_amend {
        let item = amend_meta_in_state(&state, &wid, product, &refs, clear_refs, private)?;
        final_item = Some(item);
    }

    let item = final_item.expect("at least one amend branch executed");
    emit_work_updated(&state, &item);
    if json_mode {
        if let Some(audit) = audit_opt {
            println!("{}", json!({ "item": item.to_json(), "audit": audit }));
        } else {
            println!("{}", json!({ "item": item.to_json() }));
        }
    } else if audit_opt.is_some() {
        println!("[{}] 已修订目标契约（理由：{}）", item.id, reason.trim());
    } else {
        println!("[{}] 已更新元数据", item.id);
    }
    Ok(0)
}

fn short_sha(sha: &str) -> &str {
    let s = sha.trim();
    if s.is_empty() {
        "-"
    } else {
        &s[..s.len().min(7)]
    }
}

fn format_probe_row(label: &str, rec: &Value) -> String {
    let round = rec["round"].as_u64().unwrap_or(0);
    let sha = short_sha(s(rec, "commit"));
    let primary_str = GoalPrimarySummary::from_value(&rec["target"]["primary"])
        .map(|p| format!("{}={}/{}({})", p.name, p.value, p.target, p.dir))
        .unwrap_or_else(|| {
            let code = rec["target"]["exitCode"].as_i64().unwrap_or(-1);
            format!("exit={code}")
        });
    let guards = rec["guards"].as_array();
    let guard_str = match guards {
        Some(arr) if !arr.is_empty() => {
            let ok = arr.iter().filter(|g| b(g, "passed")).count();
            format!("{ok}/{}", arr.len())
        }
        _ => "-".to_string(),
    };
    let status = s(rec, "status");
    let res = match status {
        "passed" => "通过",
        "regressed" => "回退",
        "stagnant" => "停滞",
        _ => if b(rec, "passed") { "通过" } else { "未达标" },
    };
    format!("  {label:<8}  r{round:<3}  {sha:<7}  {primary_str:<24}  护栏:{guard_str:<5}  {res}")
}

pub(super) fn render_goal_section(item: &WorkItem, g: &GoalSpec, state: &Path) -> Vec<String> {
    let mut lines = Vec::new();
    let best_part = if g.best_commit.is_empty() {
        String::new()
    } else {
        format!(" · best={}", short_sha(&g.best_commit))
    };
    lines.push(format!(
        "长程目标（Goal）：{} · 第 {} 轮（连续未改善 {} 轮）{}",
        if g.status.is_empty() { "active" } else { g.status.as_str() },
        g.round,
        g.stagnant_rounds,
        best_part
    ));
    lines.push("不可变契约：".to_string());
    lines.push(format!("  - 目标探针：{}", g.target_probe));
    if !g.guard_probes.is_empty() {
        lines.push(format!("  - 护栏探针：{}", g.guard_probes.join(" ; ")));
    }
    if !g.protect.is_empty() {
        lines.push(format!(
            "  - 保护路径（子卡继承）：{}",
            g.protect.join("、")
        ));
    }

    let records = read_probe_records(state, &item.id);
    let probes: Vec<&Value> = records
        .iter()
        .filter(|r| s(r, "kind") == "probe" || s(r, "kind").is_empty())
        .collect();
    let amends: Vec<&Value> = records
        .iter()
        .filter(|r| s(r, "kind") == "amend")
        .collect();

    if !probes.is_empty() {
        let baseline = probes[0];
        let latest = probes[probes.len() - 1];
        let best = probes
            .iter()
            .copied()
            .filter(|r| s(r, "status") != "regressed")
            .fold(None::<&Value>, |acc, r| {
                let Some(prev) = acc else {
                    return Some(r);
                };
                match (
                    GoalPrimarySummary::from_value(&prev["target"]["primary"]),
                    GoalPrimarySummary::from_value(&r["target"]["primary"]),
                ) {
                    (Some(pp), Some(cp)) => {
                        let better = if cp.dir == "min" {
                            cp.value < pp.value
                        } else {
                            cp.value > pp.value
                        };
                        if better { Some(r) } else { Some(prev) }
                    }
                    (None, Some(_)) => Some(r),
                    _ => if b(r, "passed") { Some(r) } else { Some(prev) },
                }
            })
            .unwrap_or(baseline);

        lines.push("指标轨迹（Baseline / Best / Latest）：".to_string());
        lines.push(format_probe_row("Baseline", baseline));
        lines.push(format_probe_row("Best", best));
        lines.push(format_probe_row("Latest", latest));

        if let Some(sm) = latest["target"]["submetrics"].as_object() {
            if !sm.is_empty() {
                let parts: Vec<String> = sm.iter().map(|(k, v)| format!("{k}={v}")).collect();
                lines.push(format!("最新子指标：{}", parts.join(", ")));
            }
        }
    }

    let rejected: Vec<&Value> = probes
        .iter()
        .copied()
        .filter(|r| !s(r, "note").is_empty() || !s(r, "rejectedRun").is_empty())
        .collect();
    if !rejected.is_empty() {
        lines.push("已排除假设清单：".to_string());
        for r in rejected {
            let round = r["round"].as_u64().unwrap_or(0);
            let run_tag = {
                let rr = s(r, "rejectedRun");
                if rr.is_empty() {
                    String::new()
                } else {
                    format!(" [{rr}]")
                }
            };
            let note = s(r, "note");
            let text = if note.is_empty() { "已拒收" } else { note };
            lines.push(format!("  - r{round}{run_tag}：{text}"));
        }
    }

    if let Some(latest_arts) = probes
        .iter()
        .rev()
        .map(|r| strings(&r["artifacts"]))
        .find(|a| !a.is_empty())
    {
        lines.push("最新产物路径：".to_string());
        for p in latest_arts {
            lines.push(format!("  - {p}"));
        }
    }

    if !amends.is_empty() {
        let last = amends[amends.len() - 1];
        lines.push(format!(
            "契约修订（{} 次）：最近 {} — {}",
            amends.len(),
            s(last, "at"),
            s(last, "reason")
        ));
    }

    lines
}
