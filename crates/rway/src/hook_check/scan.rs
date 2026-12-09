use super::*;

pub(super) fn norm_path_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let p = Path::new(trimmed);
    fs::canonicalize(p)
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .into_owned()
}

pub(super) fn norm_repo_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(top) = git_toplevel_pure(trimmed) {
        return norm_path_str(&top.to_string_lossy());
    }
    if let Some((prefix, _)) = trimmed.split_once("/.git/worktrees/") {
        if !prefix.is_empty() {
            return norm_path_str(prefix);
        }
    }
    norm_path_str(trimmed)
}

fn resolve_worktree_main_root(worktree_top: &Path, git_file: &Path) -> Option<PathBuf> {
    let content = read(git_file);
    let first = content.lines().next()?.trim();
    let raw_gitdir = first.strip_prefix("gitdir:")?.trim();
    if raw_gitdir.is_empty() {
        return None;
    }
    let gd_path = Path::new(raw_gitdir);
    let resolved_gitdir = if gd_path.is_absolute() {
        gd_path.to_path_buf()
    } else {
        worktree_top.join(gd_path)
    };
    let commondir_file = resolved_gitdir.join("commondir");
    if commondir_file.is_file() {
        let raw_common = read(&commondir_file);
        let raw_common = raw_common.trim();
        if !raw_common.is_empty() {
            let cp = Path::new(raw_common);
            let common_dir = if cp.is_absolute() {
                cp.to_path_buf()
            } else {
                resolved_gitdir.join(cp)
            };
            let canon_common = fs::canonicalize(&common_dir).unwrap_or(common_dir);
            if canon_common.file_name() == Some(std::ffi::OsStr::new(".git")) {
                if let Some(parent) = canon_common.parent() {
                    return Some(fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf()));
                }
            }
        }
    }
    let gd_str = resolved_gitdir.to_string_lossy();
    if let Some((repo_part, _)) = gd_str.split_once("/.git/worktrees/") {
        if !repo_part.is_empty() {
            let rp = PathBuf::from(repo_part);
            return Some(fs::canonicalize(&rp).unwrap_or(rp));
        }
    }
    None
}

pub(super) fn git_toplevel_pure(path: &str) -> Option<PathBuf> {
    if path.is_empty() {
        return None;
    }
    let p = Path::new(path);
    if !p.is_dir() {
        return None;
    }
    let mut cur = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    // Step out if inside `.git/...`
    let mut prefix = PathBuf::new();
    let mut inside_git = false;
    for comp in cur.components() {
        if comp.as_os_str() == std::ffi::OsStr::new(".git") {
            inside_git = true;
            break;
        }
        prefix.push(comp);
    }
    if inside_git && !prefix.as_os_str().is_empty() {
        cur = prefix;
    }
    let mut walk: &Path = cur.as_path();
    loop {
        let dot_git = walk.join(".git");
        if dot_git.is_dir() {
            return Some(walk.to_path_buf());
        }
        if dot_git.is_file() {
            return Some(
                resolve_worktree_main_root(walk, &dot_git)
                    .unwrap_or_else(|| walk.to_path_buf()),
            );
        }
        walk = walk.parent()?;
    }
}

pub(super) fn item_matches_repo(item: &WorkItem, current_repo_str: &str) -> bool {
    if current_repo_str.is_empty() {
        return true;
    }
    let mut has_explicit = false;
    if !item.repo.trim().is_empty() {
        has_explicit = true;
        if norm_repo_str(&item.repo) == current_repo_str {
            return true;
        }
    }
    for r in &item.repos {
        if !r.trim().is_empty() {
            has_explicit = true;
            if norm_repo_str(r) == current_repo_str {
                return true;
            }
        }
    }
    if !has_explicit {
        if let Some(ref ad) = item.auto_dispatch {
            if !ad.repo.trim().is_empty() && norm_repo_str(&ad.repo) == current_repo_str {
                return true;
            }
            if !ad.cwd.trim().is_empty() && norm_repo_str(&ad.cwd) == current_repo_str {
                return true;
            }
        }
    }
    false
}

pub(super) fn event_repo_norm(
    ev: &Value,
    work_by_id: &HashMap<String, &WorkItem>,
    all_runs_by_id: &HashMap<String, Value>,
) -> String {
    let raw = s(ev, "repo").trim();
    if !raw.is_empty() {
        return norm_repo_str(raw);
    }
    let wid = s(&ev["payload"], "workId").trim();
    if !wid.is_empty() {
        if let Some(w) = work_by_id.get(wid) {
            if !w.repo.trim().is_empty() {
                return norm_repo_str(&w.repo);
            }
            if let Some(r) = w.repos.iter().find(|r| !r.trim().is_empty()) {
                return norm_repo_str(r);
            }
            if let Some(ref ad) = w.auto_dispatch {
                if !ad.repo.trim().is_empty() {
                    return norm_repo_str(&ad.repo);
                }
                if !ad.cwd.trim().is_empty() {
                    return norm_repo_str(&ad.cwd);
                }
            }
        }
    }
    let rid = s(ev, "run").trim();
    if !rid.is_empty() {
        if let Some(ro) = all_runs_by_id.get(rid) {
            for cand in [
                s(&ro["worktree"], "source"),
                s(ro, "repo"),
                s(ro, "top"),
                s(ro, "workdir"),
            ] {
                if !cand.trim().is_empty() {
                    return norm_repo_str(cand);
                }
            }
            let rdir = s(ro, "dir").trim();
            if !rdir.is_empty() {
                if let Some(rp) = Path::new(rdir).parent().and_then(repo_from_runs_dir) {
                    return norm_repo_str(&rp.to_string_lossy());
                }
            }
        }
    }
    String::new()
}

pub(super) fn event_belongs_to_caller(
    ev: &Value,
    caller_id: &str,
    all_runs_by_id: &HashMap<String, Value>,
    work_by_id: &HashMap<String, &WorkItem>,
) -> bool {
    if caller_id.is_empty() {
        return false;
    }
    let rid = s(ev, "run").trim();
    if !rid.is_empty() {
        if let Some(ro) = all_runs_by_id.get(rid) {
            if get_run_caller_readonly(ro) == caller_id {
                return true;
            }
        }
    }
    let wid = s(&ev["payload"], "workId").trim();
    if !wid.is_empty() {
        if let Some(w) = work_by_id.get(wid) {
            if w.caller.trim() == caller_id {
                return true;
            }
        }
    }
    false
}

pub(super) fn repo_from_runs_dir(runs_dir: &Path) -> Option<PathBuf> {
    let comps: Vec<_> = runs_dir.components().collect();
    if comps.len() >= 4 {
        let last3: Vec<String> = comps[comps.len() - 3..]
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect();
        if (last3[0] == ".local" && last3[1] == "run")
            && (last3[2] == "delegate" || last3[2] == "pi")
        {
            return runs_dir
                .parent()
                .and_then(Path::parent)
                .and_then(Path::parent)
                .map(Path::to_path_buf);
        }
    }
    None
}

pub(super) fn load_index_runs(state: &Path) -> HashMap<String, Value> {
    let doc = json(state.join("index.json"));
    let mut out = HashMap::new();
    if let Some(map) = doc["runs"].as_object() {
        for (k, v) in map {
            if v.is_object() {
                out.insert(k.clone(), v.clone());
            }
        }
    }
    out
}

#[derive(Clone, Debug)]
pub(super) struct DiscoveredRepo {
    pub(super) repo_root: Option<PathBuf>,
    pub(super) runs_dir: PathBuf,
    pub(super) label: String,
    pub(super) is_current: bool,
}

pub(super) fn discover_repos(
    state: &Path,
    cache: &Path,
    cwd: &str,
    index_runs: &HashMap<String, Value>,
    current_only: bool,
) -> Vec<DiscoveredRepo> {
    let mut candidates: Vec<(Option<PathBuf>, PathBuf, bool)> = Vec::new();
    let current_repo = git_toplevel_pure(cwd);
    let env_runs = env_nonempty("DELEGATE_RUNS").or_else(|| env_nonempty("PI_DELEGATE_RUNS"));
    if let Some(runs_str) = env_runs {
        let runs_p = PathBuf::from(&runs_str);
        let repo_p = current_repo
            .clone()
            .or_else(|| repo_from_runs_dir(&runs_p))
            .or_else(|| (!cwd.is_empty()).then(|| PathBuf::from(cwd)));
        candidates.push((repo_p, runs_p, true));
    } else if let Some(ref cur) = current_repo {
        candidates.push((
            Some(cur.clone()),
            cur.join(".local").join("run").join("delegate"),
            true,
        ));
    } else if !cwd.is_empty() {
        let p = PathBuf::from(cwd);
        let rd = p.join(".local").join("run").join("delegate");
        if rd.is_dir() {
            candidates.push((Some(p), rd, true));
        }
    }

    if !current_only {
        // 1) Machine repo registry (`state/repos.json`).
        let repos_doc = json(state.join("repos.json"));
        if let Some(map) = repos_doc["repos"].as_object() {
            for entry in map.values() {
                let runs_str = s(entry, "runs");
                if runs_str.is_empty() {
                    continue;
                }
                let runs_p = PathBuf::from(runs_str);
                let repo_str = s(entry, "repo");
                let repo_p = if !repo_str.is_empty() {
                    Some(PathBuf::from(repo_str))
                } else {
                    repo_from_runs_dir(&runs_p)
                };
                candidates.push((repo_p, runs_p, false));
            }
        }
        // 2) Materialized index (`state/index.json`).
        for entry in index_runs.values() {
            let runs_str = s(entry, "runsRoot");
            if runs_str.is_empty() {
                continue;
            }
            let runs_p = PathBuf::from(runs_str);
            let repo_str = s(entry, "repo");
            let repo_p = if !repo_str.is_empty() {
                Some(PathBuf::from(repo_str))
            } else {
                repo_from_runs_dir(&runs_p)
            };
            candidates.push((repo_p, runs_p, false));
        }
        // 3) Live slot files under state_dir.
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
                let Some(runs_p) = run_dir.parent().map(Path::to_path_buf) else {
                    continue;
                };
                let repo_p = repo_from_runs_dir(&runs_p).or_else(|| {
                    let meta = json(run_dir.join("meta.json"));
                    let src = s(&meta["worktree"], "source");
                    let chosen = if !src.is_empty() {
                        src
                    } else if !s(&meta, "top").is_empty() {
                        s(&meta, "top")
                    } else {
                        s(&meta, "workdir")
                    };
                    (!chosen.is_empty()).then(|| PathBuf::from(chosen))
                });
                candidates.push((repo_p, runs_p, false));
            }
        }
        // 4) Worktree directories under cache_dir.
        let wt_root = cache.join("worktrees");
        if let Ok(rd) = fs::read_dir(&wt_root) {
            for ent in rd.flatten() {
                let git_file = ent.path().join(".git");
                if !git_file.is_file() {
                    continue;
                }
                let line = read(&git_file);
                if let Some(rest) = line.trim().strip_prefix("gitdir:") {
                    let gitdir = rest.trim();
                    if let Some((repo_part, _)) = gitdir.split_once("/.git/worktrees/") {
                        let repo_p = PathBuf::from(repo_part);
                        let runs_p = repo_p.join(".local").join("run").join("delegate");
                        if runs_p.is_dir() {
                            candidates.push((Some(repo_p), runs_p, false));
                        }
                    }
                }
            }
        }
    }

    let mut dedup: HashMap<PathBuf, (Option<PathBuf>, PathBuf, bool)> = HashMap::new();
    let mut order: Vec<PathBuf> = Vec::new();
    for (repo_p, runs_p, is_cur) in candidates {
        if !runs_p.is_dir() {
            continue;
        }
        let key = fs::canonicalize(&runs_p).unwrap_or_else(|_| runs_p.clone());
        if let Some((prev_repo, _prev_runs, prev_cur)) = dedup.get_mut(&key) {
            if prev_repo.is_none() {
                *prev_repo = repo_p;
            }
            *prev_cur = *prev_cur || is_cur;
        } else {
            dedup.insert(key.clone(), (repo_p, runs_p, is_cur));
            order.push(key);
        }
    }

    let raw_items: Vec<(Option<PathBuf>, PathBuf, bool)> =
        order.into_iter().filter_map(|k| dedup.remove(&k)).collect();
    let mut base_counts: HashMap<String, usize> = HashMap::new();
    for (repo_p, runs_p, _) in &raw_items {
        let base = repo_base_name(repo_p.as_deref(), runs_p);
        *base_counts.entry(base).or_insert(0) += 1;
    }

    let current_repo_str = current_repo
        .as_deref()
        .map(|p| norm_path_str(&p.to_string_lossy()))
        .unwrap_or_default();
    raw_items
        .into_iter()
        .map(|(repo_p, runs_p, is_current)| {
            let is_current = is_current
                || (!current_repo_str.is_empty()
                    && repo_p
                        .as_deref()
                        .is_some_and(|rp| norm_repo_str(&rp.to_string_lossy()) == current_repo_str));
            let base = repo_base_name(repo_p.as_deref(), &runs_p);
            let label = if base_counts.get(&base).copied().unwrap_or(0) > 1 {
                if let Some(parent_name) = repo_p
                    .as_deref()
                    .and_then(Path::parent)
                    .and_then(Path::file_name)
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                {
                    format!("{parent_name}/{base}")
                } else {
                    base
                }
            } else {
                base
            };
            DiscoveredRepo {
                repo_root: repo_p,
                runs_dir: runs_p,
                label,
                is_current,
            }
        })
        .collect()
}

pub(super) fn repo_base_name(repo_p: Option<&Path>, runs_p: &Path) -> String {
    if let Some(rp) = repo_p {
        if let Some(n) = rp
            .file_name()
            .and_then(|x| x.to_str())
            .filter(|s| !s.is_empty())
        {
            return n.to_string();
        }
    }
    if let Some(n) = runs_p
        .parent()
        .and_then(Path::file_name)
        .and_then(|x| x.to_str())
        .filter(|s| !s.is_empty())
    {
        return n.to_string();
    }
    runs_p.to_string_lossy().into_owned()
}

pub(super) fn strip_reply_prefixes(name: &str) -> String {
    let mut cur = name.trim();
    loop {
        if cur
            .get(..9)
            .is_some_and(|p| p.eq_ignore_ascii_case("reply to "))
        {
            cur = cur[9..].trim();
        } else {
            break;
        }
    }
    if cur.is_empty() {
        name.to_string()
    } else {
        cur.to_string()
    }
}

pub(super) fn overlay_sign_status(rdir: &Path, obj: &mut Value) {
    let sign_doc = json(rdir.join("sign.json"));
    let signed_hash = s(&sign_doc, "hash").trim().to_string();
    if signed_hash.is_empty() {
        return;
    }
    let rev_file = json(rdir.join("review.json"));
    let rev = if rev_file.is_object() {
        &rev_file
    } else if obj["review"].is_object() {
        &obj["review"]
    } else {
        return;
    };
    let cur_hash = s(&rev["controllerReview"], "hash").trim().to_string();
    if cur_hash.is_empty() {
        return;
    }
    let valid = signed_hash == cur_hash;
    obj["sign"] = json!({
        "required": true,
        "signed": true,
        "valid": valid,
        "invalidated": !valid,
        "hash": cur_hash,
        "signedHash": signed_hash,
    });
}

pub(super) fn overlay_index_meta(cand: &mut Value, idx_meta: &Value, rdir: Option<&Path>) {
    if !idx_meta.is_object() {
        return;
    }
    for key in [
        "parent",
        "caller",
        "resultReadAt",
        "appliedAt",
        "repliedAt",
        "repliedBy",
        "continuedBy",
        "supersededBy",
        "scoutAdoptedBy",
        "scoutRun",
        "workClosedAt",
    ] {
        let val = s(idx_meta, key).trim();
        if !val.is_empty() && s(cand, key).trim().is_empty() {
            cand[key] = json!(val);
        }
    }
    let applied_marker = rdir.is_some_and(crate::runs::is_applied_marker);
    let gen_pending = rdir.is_some_and(|d| d.join(".generate-pending").exists());
    if applied_marker
        || (!gen_pending && (b(idx_meta, "appliedCleaned") || !s(cand, "appliedAt").trim().is_empty()))
    {
        cand["applied"] = json!(true);
    }
}

pub(super) fn read_run_snapshot(rdir: &Path, now: i64) -> Option<Value> {
    let meta = json(rdir.join("meta.json"));
    if !meta.is_object() {
        return None;
    }
    let rid = {
        let r = s(&meta, "run");
        if !r.is_empty() {
            r.to_string()
        } else {
            rdir.file_name()
                .and_then(|x| x.to_str())
                .unwrap_or("")
                .to_string()
        }
    };
    if rid.is_empty() {
        return None;
    }
    let name = {
        let n = s(&meta, "name");
        if !n.is_empty() {
            n.to_string()
        } else {
            rid.clone()
        }
    };
    let mode = s(&meta, "mode").to_string();
    let parent = s(&meta, "parent").to_string();
    let summary = json(rdir.join("summary.json"));
    let exit_file = rdir.join("exit_code");
    let st = if exit_file.is_file() {
        let ss = s(&summary, "state");
        if !ss.is_empty() {
            ss.to_string()
        } else {
            let code = read(&exit_file).trim().to_string();
            if code == "0" {
                if mode == "write" {
                    "delivered".to_string()
                } else {
                    "answered".to_string()
                }
            } else {
                "failed".to_string()
            }
        }
    } else {
        let mut alive = false;
        for pf in [rdir.join("pid"), rdir.join("agent.pid")] {
            if pf.is_file() {
                if let Ok(pid) = read(&pf).trim().parse::<i32>() {
                    if pid_alive(pid) {
                        alive = true;
                        break;
                    }
                }
            }
        }
        if alive {
            if rdir.join(".scouting").exists() {
                "scouting".to_string()
            } else if rdir.join(".waiting").exists() {
                "waiting".to_string()
            } else {
                "running".to_string()
            }
        } else {
            let mut launch_alive = false;
            let mut launch_dead = false;
            if !rdir.join("pid").is_file() {
                for pf in [rdir.join("launch.pid"), rdir.join("supervisor.pid")] {
                    if pf.is_file() {
                        if let Ok(pid) = read(&pf).trim().parse::<i32>() {
                            if pid_alive(pid) {
                                launch_alive = true;
                                break;
                            }
                            launch_dead = true;
                        }
                    }
                }
            }
            if launch_alive {
                if rdir.join(".scouting").exists() {
                    "scouting".to_string()
                } else if rdir.join(".waiting").exists() {
                    "waiting".to_string()
                } else {
                    "starting".to_string()
                }
            } else if launch_dead {
                "launch_failed".to_string()
            } else if rdir.join(".scouting").exists() {
                "scouting".to_string()
            } else if rdir.join(".waiting").exists() {
                "waiting".to_string()
            } else {
                let started_ep = meta["startedEpoch"].as_f64().unwrap_or(0.0);
                if started_ep > 0.0 && (now as f64 - started_ep) < 10.0 {
                    "starting".to_string()
                } else {
                    "crashed".to_string()
                }
            }
        }
    };

    let is_applied = crate::runs::is_applied_marker(rdir)
        || ((rdir.join(".applied-cleaned").exists()
            || !s(&meta, "appliedAt").trim().is_empty())
            && !rdir.join(".generate-pending").exists());

    let wt_path = s(&meta["worktree"], "path").to_string();
    let pm = json(rdir.join("premerge.json"));
    let rev_file = json(rdir.join("review.json"));
    let rev = if rev_file.is_object() {
        rev_file
    } else if summary["review"].is_object() {
        summary["review"].clone()
    } else {
        Value::Null
    };

    let mut obj = json!({
        "run": rid,
        "name": name,
        "chainName": strip_reply_prefixes(&name),
        "state": st,
        "mode": mode,
        "parent": parent,
        "caller": s(&meta, "caller").trim(),
        "applied": is_applied,
        "cleaned": false,
        "question": b(&summary, "question") && s(&meta, "workClosedAt").trim().is_empty(),
        "worktree": wt_path,
        "dir": rdir.to_string_lossy(),
    });
    for mkey in [
        "resultReadAt",
        "appliedAt",
        "repliedAt",
        "repliedBy",
        "continuedBy",
        "supersededBy",
        "scoutAdoptedBy",
        "scoutRun",
        "workClosedAt",
        "startedAt",
        "workId",
        "netBase",
        "top",
    ] {
        let mval = s(&meta, mkey).trim();
        if !mval.is_empty() {
            obj[mkey] = json!(mval);
        }
    }
    if s(&obj, "supersededBy").trim().is_empty() && rdir.join(".applied").is_file() {
        let sb = s(&json(rdir.join(".applied")), "supersededBy").trim().to_string();
        if !sb.is_empty() {
            obj["supersededBy"] = json!(sb);
        }
    }
    if let Some(ep) = meta["startedEpoch"].as_f64() {
        obj["startedEpoch"] = json!(ep);
    }
    let fin_at = s(&summary, "finishedAt").trim();
    if !fin_at.is_empty() {
        obj["finishedAt"] = json!(fin_at);
    }
    if summary["pendingChanges"].is_object() {
        obj["pendingChanges"] = summary["pendingChanges"].clone();
    }
    if summary["changes"].is_object() {
        obj["changes"] = summary["changes"].clone();
    }
    if summary["files"].is_array() {
        obj["files"] = summary["files"].clone();
    }
    if b(&meta, "isMerge") {
        obj["isMerge"] = json!(true);
        if meta["merge"].is_object() {
            obj["merge"] = meta["merge"].clone();
        }
    }
    if pm.is_object() {
        obj["premerge"] = pm;
    }
    if rev.is_object() {
        obj["review"] = rev;
    }
    overlay_sign_status(rdir, &mut obj);

    if st == "delivered" && mode == "write" && !is_applied {
        let rev_verdict = s(&obj["review"], "verdict");
        let next = if rev_verdict == crate::review::REVIEW_VERDICT_ENV_ERROR
            || b(&obj["review"], "envError")
        {
            format!("card {rid}")
        } else if rev_verdict == "NEEDS_CONTROLLER" {
            format!("review {rid}")
        } else {
            format!("apply {rid}")
        };
        obj["next"] = json!(next);
    }
    Some(obj)
}

pub(super) fn fetch_status(runs_dir: &Path, index_runs: &HashMap<String, Value>, now: i64) -> Vec<Value> {
    let Ok(rd) = fs::read_dir(runs_dir) else {
        return Vec::new();
    };
    let mut actual_dirs = Vec::new();
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() && p.join("meta.json").is_file() {
            actual_dirs.push(fs::canonicalize(&p).unwrap_or(p));
        }
    }
    if actual_dirs.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::with_capacity(actual_dirs.len());
    for rdir in actual_dirs {
        let key = rdir.to_string_lossy().into_owned();
        let mut st_obj: Option<Value> = None;
        if let Some(entry) = index_runs.get(&key) {
            if entry["status"].is_object() {
                let mut cand = entry["status"].clone();
                let st = s(&cand, "state").to_string();
                let mut stale = false;
                if matches!(st.as_str(), "running" | "starting" | "waiting" | "queued" | "scouting") {
                    if rdir.join("exit_code").is_file() {
                        stale = true;
                    } else {
                        let pf = rdir.join("pid");
                        if pf.is_file() {
                            match read(&pf).trim().parse::<i32>() {
                                Ok(pid) if pid_alive(pid) => {}
                                _ => stale = true,
                            }
                        } else {
                            let mut any_launch_alive = false;
                            for lpf in [rdir.join("launch.pid"), rdir.join("supervisor.pid")] {
                                if lpf.is_file() {
                                    if let Ok(pid) = read(&lpf).trim().parse::<i32>() {
                                        if pid_alive(pid) {
                                            any_launch_alive = true;
                                            break;
                                        }
                                    }
                                    stale = true;
                                }
                            }
                            if any_launch_alive {
                                stale = false;
                            }
                        }
                    }
                } else {
                    let has_applied_marker = crate::runs::is_applied_marker(&rdir)
                        || (rdir.join(".applied-cleaned").exists()
                            && !rdir.join(".generate-pending").exists());
                    if has_applied_marker && !b(&cand, "applied") {
                        stale = true;
                    }
                }
                if !stale {
                    if s(&cand, "dir").is_empty() {
                        cand["dir"] = json!(key);
                    }
                    overlay_index_meta(&mut cand, &entry["meta"], Some(&rdir));
                    let pm = json(rdir.join("premerge.json"));
                    if pm.is_object() {
                        cand["premerge"] = pm;
                    }
                    overlay_sign_status(&rdir, &mut cand);
                    if matches!(st.as_str(), "running" | "starting" | "waiting" | "queued" | "scouting")
                    {
                        let need_meta = !b(&cand, "isMerge")
                            || s(&cand, "parent").trim().is_empty()
                            || s(&cand, "caller").trim().is_empty()
                            || s(&cand, "workId").trim().is_empty()
                            || s(&cand, "scoutRun").trim().is_empty();
                        if need_meta {
                            let meta = json(rdir.join("meta.json"));
                            if meta.is_object() {
                                if !b(&cand, "isMerge") && b(&meta, "isMerge") {
                                    cand["isMerge"] = json!(true);
                                    if meta["merge"].is_object() {
                                        cand["merge"] = meta["merge"].clone();
                                    }
                                }
                                for key in ["parent", "caller", "workId", "scoutRun"] {
                                    let val = s(&meta, key).trim();
                                    if !val.is_empty() && s(&cand, key).trim().is_empty() {
                                        cand[key] = json!(val);
                                    }
                                }
                            }
                        }
                    }
                    st_obj = Some(cand);
                }
            }
        }
        let obj = st_obj.or_else(|| read_run_snapshot(&rdir, now));
        if let Some(v) = obj {
            if !s(&v, "run").is_empty() {
                out.push(v);
            }
        }
    }
    out
}

pub(super) fn split_cmdline(line: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut escaped = false;
    for ch in line.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        if ch == '\\' && !in_single {
            escaped = true;
            continue;
        }
        if ch == '\'' && !in_double {
            in_single = !in_single;
            continue;
        }
        if ch == '"' && !in_single {
            in_double = !in_double;
            continue;
        }
        if ch.is_whitespace() && !in_single && !in_double {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

pub(super) fn list_processes() -> Vec<(Vec<String>, Option<PathBuf>)> {
    // Strictly zero full-/proc scan in production: in-flight `wait`/`apply`/`lane`/`premerge`
    // are detected via lock files (`waiter.lock`, `apply.lock`), lane tickets, and `premerge.json`
    // targeted single-PID probes. `DELEGATE_STOP_HOOK_PROCS` remains as a test injection hook.
    if let Ok(raw) = env::var("DELEGATE_STOP_HOOK_PROCS") {
        return raw
            .lines()
            .map(str::trim)
            .filter(|ln| !ln.is_empty())
            .map(|ln| (split_cmdline(ln), None))
            .collect();
    }
    Vec::new()
}

pub(super) fn cwd_in_repo(proc_cwd: Option<&Path>, repo_root: Option<&Path>) -> bool {
    let Some(pcwd) = proc_cwd else {
        return true;
    };
    let Some(rroot) = repo_root else {
        return false;
    };
    let p = fs::canonicalize(pcwd).unwrap_or_else(|_| pcwd.to_path_buf());
    let r = fs::canonicalize(rroot).unwrap_or_else(|_| rroot.to_path_buf());
    p == r || p.starts_with(&r)
}

pub(super) fn match_delegate_subcmd(tokens: &[String], subcmd: &str) -> Option<Vec<String>> {
    if tokens.is_empty() {
        return None;
    }
    let mut idx = 0usize;
    let first_base = Path::new(&tokens[0])
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(&tokens[0]);
    if first_base == "env" {
        idx = 1;
        while idx < tokens.len() {
            let tok = &tokens[idx];
            if tok == "--" {
                idx += 1;
                break;
            }
            if matches!(tok.as_str(), "-u" | "-C" | "-S") {
                idx += 2;
                continue;
            }
            if tok.starts_with('-') || tok.contains('=') {
                idx += 1;
                continue;
            }
            break;
        }
    }
    let cmd = tokens.get(idx)?;
    let base = Path::new(cmd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(cmd);
    if base != "rway" && base != "delegate" {
        return None;
    }
    idx += 1;
    while tokens.get(idx).is_some_and(|t| t.starts_with('-')) {
        idx += 1;
    }
    if tokens.get(idx).map(String::as_str) == Some(subcmd) {
        Some(tokens[idx + 1..].to_vec())
    } else {
        None
    }
}

pub(super) fn get_run_caller(obj: &mut Value) -> String {
    let raw = s(obj, "caller").trim();
    if !raw.is_empty() {
        return raw.to_string();
    }
    let rdir = s(obj, "dir").to_string();
    if !rdir.is_empty() {
        let meta = json(Path::new(&rdir).join("meta.json"));
        let val = s(&meta, "caller").trim().to_string();
        if !val.is_empty() {
            obj["caller"] = json!(val);
            return val;
        }
    }
    String::new()
}

pub(super) fn get_run_caller_readonly(obj: &Value) -> String {
    let raw = s(obj, "caller").trim();
    if !raw.is_empty() {
        return raw.to_string();
    }
    let rdir = s(obj, "dir");
    if !rdir.is_empty() {
        let meta = json(Path::new(rdir).join("meta.json"));
        let val = s(&meta, "caller").trim();
        if !val.is_empty() {
            return val.to_string();
        }
    }
    String::new()
}

pub(super) fn run_belongs_to_scope(obj: &Value, caller_id: &str) -> bool {
    let run_caller = get_run_caller_readonly(obj);
    crate::runs::run_belongs_to_session(&run_caller, caller_id)
}

pub(super) fn touch_caller_session_for(
    state: &Path,
    caller_id: &str,
    caller_source: &str,
    cwd: &str,
    now: i64,
    write_disk: bool,
) -> (Option<(u32, u64)>, String, String) {
    let source_opt = (!caller_source.is_empty()).then_some(caller_source);
    let harness = find_session_harness_pid(source_opt);
    let mut harness_pt = harness.map(|(p, t, _)| (p, t));
    let mut cur_tty = current_terminal_id(harness.map_or(0, |(_, _, tty)| tty)).unwrap_or_default();
    let mut cur_cwd = norm_path_str(cwd);
    if caller_id.is_empty() || !write_disk {
        return (harness_pt, cur_tty, cur_cwd);
    }
    // NEVER register a brand-new session from Stop hook: only refresh sessions
    // that have already invoked delegate, so stranger sessions stay outside
    // cross-session penetration/takeover scope.
    let Some(prev) = load_session_record_in(state, caller_id) else {
        return (harness_pt, cur_tty, cur_cwd);
    };
    let mut rec = json!({
        "id": caller_id,
        "lastSeenAt": format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ"),
    });
    if let Some((pid, ticks, _)) = harness {
        rec["pid"] = json!(pid);
        rec["startTicks"] = json!(ticks);
    } else if let Some(prev_pid) = prev["pid"]
        .as_u64()
        .filter(|&p| p > 0 && p <= u32::MAX as u64)
    {
        let prev_ticks = prev["startTicks"].as_u64();
        if pid_alive_with_ticks(prev_pid as u32, prev_ticks) {
            rec["pid"] = json!(prev_pid);
            if let Some(t) = prev_ticks {
                rec["startTicks"] = json!(t);
                if harness_pt.is_none() {
                    harness_pt = Some((prev_pid as u32, t));
                }
            }
        }
    }
    if !cur_tty.is_empty() {
        rec["tty"] = json!(cur_tty);
    } else {
        let prev_tty = s(&prev, "tty").trim();
        if !prev_tty.is_empty() {
            rec["tty"] = json!(prev_tty);
            cur_tty = prev_tty.to_string();
        }
    }
    let prev_cwd = s(&prev, "cwd").trim();
    let mut prev_repos = strings(&prev["repos"]);
    // Legacy sessions.json entries only stored `cwd` (no `repos`). Migrate the
    // previous `cwd` into `repos` BEFORE updating `rec["cwd"] = cur_cwd`, so
    // refreshing `lastSeenAt` in a new unrelated repo never overwrites the
    // original repo or grants cross-session scope to `cur_cwd`.
    if prev_repos.is_empty() && !prev_cwd.is_empty() {
        let migrated = git_toplevel_pure(prev_cwd)
            .map(|p| norm_path_str(&p.to_string_lossy()))
            .unwrap_or_else(|| norm_path_str(prev_cwd));
        if !migrated.is_empty() {
            prev_repos.push(migrated);
        }
    }
    if !cur_cwd.is_empty() {
        rec["cwd"] = json!(cur_cwd);
    } else if !prev_cwd.is_empty() {
        let nc = norm_path_str(prev_cwd);
        rec["cwd"] = json!(nc);
        cur_cwd = nc;
    }
    if !prev_repos.is_empty() {
        rec["repos"] = json!(prev_repos);
    }
    let _ = write_session_shard_in(state, caller_id, rec);
    (harness_pt, cur_tty, cur_cwd)
}

pub(super) fn get_run_unclaimed_ts(obj: &Value) -> Option<i64> {
    let st = s(obj, "state");
    let is_active = matches!(st, "running" | "starting" | "waiting" | "queued" | "scouting");
    if !is_active {
        if let Some(fin) = iso_epoch(s(obj, "finishedAt")) {
            return Some(fin);
        }
        let rdir = s(obj, "dir");
        if !rdir.is_empty() {
            let summary = json(Path::new(rdir).join("summary.json"));
            if let Some(fin) = iso_epoch(s(&summary, "finishedAt")) {
                return Some(fin);
            }
        }
    }
    if let Some(st_at) = iso_epoch(s(obj, "startedAt")) {
        return Some(st_at);
    }
    if let Some(ep) = obj["startedEpoch"].as_f64().filter(|&v| v > 0.0) {
        return Some(ep as i64);
    }
    let rdir = s(obj, "dir");
    if !rdir.is_empty() {
        let meta = json(Path::new(rdir).join("meta.json"));
        if let Some(st_at) = iso_epoch(s(&meta, "startedAt")) {
            return Some(st_at);
        }
        if let Some(ep) = meta["startedEpoch"].as_f64().filter(|&v| v > 0.0) {
            return Some(ep as i64);
        }
    }
    None
}

pub(super) struct CallerLivenessChecker {
    pub(super) cursors_doc: Value,
    pub(super) sessions: serde_json::Map<String, Value>,
    pub(super) now: i64,
    pub(super) orphan_secs: f64,
    pub(super) cur_caller: String,
    pub(super) cur_harness: Option<(u32, u64)>,
    pub(super) cur_tty: String,
    pub(super) cur_cwd: String,
    pub(super) alive_cache: HashMap<String, bool>,
}

impl CallerLivenessChecker {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        state: &Path,
        cursors_doc: Value,
        now: i64,
        orphan_secs: f64,
        cur_caller: String,
        cur_harness: Option<(u32, u64)>,
        cur_tty: String,
        cur_cwd: String,
    ) -> Self {
        let sessions = load_all_sessions_in(state);
        Self {
            cursors_doc,
            sessions,
            now,
            orphan_secs,
            cur_caller,
            cur_harness,
            cur_tty,
            cur_cwd: norm_path_str(&cur_cwd),
            alive_cache: HashMap::new(),
        }
    }

    pub(super) fn is_superseded_same_harness(&self, orig_caller: &str, rec: &Value) -> bool {
        let Some(pid) = rec["pid"]
            .as_u64()
            .filter(|&p| p > 0 && p <= u32::MAX as u64)
        else {
            return false;
        };
        let pid_u32 = pid as u32;
        let ticks = rec["startTicks"].as_u64();
        if let Some((hp, ht)) = self.cur_harness {
            if !self.cur_caller.is_empty()
                && self.cur_caller != orig_caller
                && hp == pid_u32
                && ticks.is_none_or(|t| t == ht)
            {
                return true;
            }
        }
        let orig_ts = iso_epoch(s(rec, "lastSeenAt"));
        for (other_id, other_rec) in &self.sessions {
            if other_id == orig_caller || !other_rec.is_object() {
                continue;
            }
            if other_rec["pid"].as_u64() != Some(pid) {
                continue;
            }
            let other_ticks = other_rec["startTicks"].as_u64();
            if let (Some(t1), Some(t2)) = (ticks, other_ticks) {
                if t1 != t2 {
                    continue;
                }
            }
            if other_id == &self.cur_caller {
                return true;
            }
            if let Some(other_ts) = iso_epoch(s(other_rec, "lastSeenAt")) {
                if orig_ts.is_none_or(|ots| other_ts > ots) {
                    return true;
                }
            }
        }
        false
    }

    pub(super) fn is_alive(&mut self, orig_caller: &str) -> bool {
        if orig_caller.is_empty() {
            return false;
        }
        if let Some(&cached) = self.alive_cache.get(orig_caller) {
            return cached;
        }
        let mut alive = false;
        let mut has_recorded_pid = false;
        let rec_opt = self.sessions.get(orig_caller).cloned();
        if let Some(ref rec) = rec_opt {
            if let Some(pid) = rec["pid"]
                .as_u64()
                .filter(|&p| p > 0 && p <= u32::MAX as u64)
            {
                has_recorded_pid = true;
                if !self.is_superseded_same_harness(orig_caller, rec)
                    && pid_alive_with_ticks(pid as u32, rec["startTicks"].as_u64())
                {
                    alive = true;
                }
            }
        }
        if !alive && !has_recorded_pid {
            let mut last_ts: Option<i64> =
                rec_opt.as_ref().and_then(|r| iso_epoch(s(r, "lastSeenAt")));
            if let Some(cts) = self.cursors_doc["callers"]
                .get(orig_caller)
                .and_then(|c| iso_epoch(s(c, "updatedAt")))
            {
                if last_ts.is_none_or(|lt| cts > lt) {
                    last_ts = Some(cts);
                }
            }
            if let Some(lt) = last_ts {
                if ((self.now - lt) as f64) < self.orphan_secs {
                    alive = true;
                }
            }
        }
        self.alive_cache.insert(orig_caller.to_string(), alive);
        alive
    }

    pub(super) fn same_terminal(&self, orig_caller: &str) -> bool {
        let Some(rec) = self.sessions.get(orig_caller) else {
            return false;
        };
        if let (Some((hp, ht)), Some(pid)) = (
            self.cur_harness,
            rec["pid"]
                .as_u64()
                .filter(|&p| p > 0 && p <= u32::MAX as u64),
        ) {
            let ticks = rec["startTicks"].as_u64();
            if hp == pid as u32 && ticks.is_none_or(|t| t == ht) {
                return true;
            }
        }
        if !self.cur_tty.is_empty() {
            let orig_tty = s(rec, "tty").trim();
            if !orig_tty.is_empty() && orig_tty == self.cur_tty {
                return true;
            }
        }
        false
    }

    pub(super) fn same_cwd(&self, orig_caller: &str) -> bool {
        if self.cur_cwd.is_empty() {
            return false;
        }
        let Some(rec) = self.sessions.get(orig_caller) else {
            return false;
        };
        let orig_cwd = norm_path_str(s(rec, "cwd"));
        !orig_cwd.is_empty() && orig_cwd == self.cur_cwd
    }

    pub(super) fn same_terminal_or_cwd(&self, orig_caller: &str) -> bool {
        self.same_terminal(orig_caller) || self.same_cwd(orig_caller)
    }

    pub(super) fn is_adoptable(&mut self, orig_caller: &str) -> bool {
        if self.cur_caller.is_empty() || orig_caller.is_empty() || orig_caller == self.cur_caller {
            return false;
        }
        if self.is_alive(orig_caller) {
            return false;
        }
        self.same_terminal_or_cwd(orig_caller)
    }

    pub(super) fn can_takeover(&mut self, orig_caller: &str, unclaimed_since_ts: Option<i64>) -> bool {
        if orig_caller.is_empty() {
            return true;
        }
        if self.is_alive(orig_caller) {
            return false;
        }
        match unclaimed_since_ts {
            None => true,
            Some(ts) => ((self.now - ts) as f64) >= self.orphan_secs,
        }
    }
}

/// Shared caller liveness check backed by `<state>/sessions.json`, `<state>/cursors.json`,
/// `/proc`, and `DELEGATE_ORPHAN_TAKEOVER_HOURS` (same predicate used by the Stop hook).
pub(crate) fn is_caller_alive_in_at(
    state: &Path,
    orig_caller: &str,
    now: i64,
    cur_caller: &str,
    cur_harness: Option<(u32, u64)>,
) -> bool {
    if orig_caller.is_empty() {
        return false;
    }
    let orphan_secs = parse_pos_f64_env(
        "DELEGATE_ORPHAN_TAKEOVER_HOURS",
        DEFAULT_ORPHAN_TAKEOVER_HOURS,
    ) * 3600.0;
    let cursors_doc = json(state.join("cursors.json"));
    let mut checker = CallerLivenessChecker::new(
        state,
        cursors_doc,
        now,
        orphan_secs,
        cur_caller.to_string(),
        cur_harness,
        String::new(),
        String::new(),
    );
    checker.is_alive(orig_caller)
}

pub(crate) fn is_caller_alive_in(state: &Path, orig_caller: &str) -> bool {
    let (cur_caller, cur_source) = caller_source()
        .map(|(id, src)| (id, src.to_string()))
        .unwrap_or_default();
    let cur_harness =
        find_session_harness_pid((!cur_source.is_empty()).then_some(cur_source.as_str()))
            .map(|(p, t, _)| (p, t));
    is_caller_alive_in_at(state, orig_caller, epoch() as i64, &cur_caller, cur_harness)
}

pub(super) fn read_locked_inodes() -> Option<HashSet<(u32, u32, u64)>> {
    let fh = fs::File::open("/proc/locks").ok()?;
    let mut inodes = HashSet::new();
    for line in BufReader::new(fh).lines().map_while(Result::ok) {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 6 || fields[1] == "->" {
            continue;
        }
        let parts: Vec<&str> = fields[5].split(':').collect();
        if parts.len() != 3 {
            continue;
        }
        let (Ok(maj), Ok(min), Ok(ino)) = (
            u32::from_str_radix(parts[0], 16),
            u32::from_str_radix(parts[1], 16),
            parts[2].parse::<u64>(),
        ) else {
            continue;
        };
        inodes.insert((maj, min, ino));
    }
    Some(inodes)
}

pub(super) fn has_active_waiter_lock(
    run_dir: Option<&Path>,
    locked_inodes: Option<&HashSet<(u32, u32, u64)>>,
) -> bool {
    let Some(rdir) = run_dir else {
        return false;
    };
    for name in ["waiter.lock", "waiter-attach.lock"] {
        let lock_path = rdir.join(name);
        if !lock_path.is_file() {
            continue;
        }
        let Ok(md) = fs::metadata(&lock_path) else {
            continue;
        };
        if let Some(inodes) = locked_inodes {
            let dev = md.dev();
            let maj = libc::major(dev) as u32;
            let min = libc::minor(dev) as u32;
            if inodes.contains(&(maj, min, md.ino())) {
                return true;
            }
            continue;
        }
        if read(&lock_path)
            .lines()
            .filter_map(|line| line.trim().parse::<i32>().ok())
            .any(|pid| pid > 0 && pid_alive(pid))
        {
            return true;
        }
    }
    false
}

pub(super) fn has_active_apply_lock(
    run_dir: Option<&Path>,
    locked_inodes: Option<&HashSet<(u32, u32, u64)>>,
) -> bool {
    let Some(rdir) = run_dir else {
        return false;
    };
    let lock_path = rdir.join("apply.lock");
    if !lock_path.is_file() {
        return false;
    }
    let Ok(md) = fs::metadata(&lock_path) else {
        return false;
    };
    let locked = if let Some(inodes) = locked_inodes {
        let dev = md.dev();
        let maj = libc::major(dev) as u32;
        let min = libc::minor(dev) as u32;
        inodes.contains(&(maj, min, md.ino()))
    } else {
        let doc = json(&lock_path);
        doc["pid"]
            .as_i64()
            .is_some_and(|p| p > 0 && p <= i32::MAX as i64 && pid_alive(p as i32))
    };
    if !locked {
        return false;
    }
    let doc = json(&lock_path);
    let role = s(&doc, "role");
    role.is_empty() || role == "apply"
}

pub(super) fn active_waiters(procs: &[(Vec<String>, Option<PathBuf>)]) -> Vec<(Vec<String>, Option<PathBuf>)> {
    if let Ok(raw) = env::var("DELEGATE_STOP_HOOK_WAITERS") {
        let mut out = Vec::new();
        for ln in raw.lines().map(str::trim).filter(|l| !l.is_empty()) {
            if let Some(args) = match_delegate_subcmd(&split_cmdline(ln), "wait") {
                out.push((args, None));
            }
        }
        return out;
    }
    let mut out = Vec::new();
    for (argv, pcwd) in procs {
        if let Some(args) = match_delegate_subcmd(argv, "wait") {
            out.push((args, pcwd.clone()));
        }
    }
    out
}

pub(super) fn extract_positional_targets(args: &[String], value_flags: &[&str]) -> Vec<String> {
    let mut pos = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--" {
            pos.extend(args[i + 1..].iter().cloned());
            break;
        }
        if value_flags.contains(&tok.as_str()) {
            i += 2;
            continue;
        }
        if tok.starts_with('-') {
            i += 1;
            continue;
        }
        pos.push(tok.clone());
        i += 1;
    }
    pos
}

pub(super) fn run_matches_target(rid: &str, obj: &Value, target: &str) -> bool {
    if target.is_empty() {
        return false;
    }
    let name = s(obj, "name");
    let chain = s(obj, "chainName");
    if target == rid || target == name || target == chain {
        return true;
    }
    rid.ends_with(&format!("-{target}")) || (target.len() >= 4 && rid.contains(target))
}

pub(super) fn waiter_covers_run(
    run_dir: Option<&Path>,
    rid: &str,
    obj: &Value,
    repo_root: Option<&Path>,
    is_current: bool,
    waiters: &[(Vec<String>, Option<PathBuf>)],
    locked_inodes: Option<&HashSet<(u32, u32, u64)>>,
) -> bool {
    if has_active_waiter_lock(run_dir, locked_inodes) {
        return true;
    }
    for (args, pcwd) in waiters {
        if args.iter().any(|a| a == "--machine") {
            return true;
        }
        let targets = extract_positional_targets(args, &["--max", "--since"]);
        if args.iter().any(|a| a == "--since") && targets.is_empty() {
            return true;
        }
        if targets.is_empty() {
            // Untargeted `delegate wait` covers this session's runs across all repos by default;
            // only `--current-repo` restricts coverage to the waiter's own repo.
            if !args.iter().any(|a| a == "--current-repo") {
                return true;
            }
            if pcwd.is_some() {
                if cwd_in_repo(pcwd.as_deref(), repo_root) {
                    return true;
                }
            } else if is_current {
                return true;
            }
        } else if targets.iter().any(|t| run_matches_target(rid, obj, t)) {
            return true;
        }
    }
    false
}

pub(super) fn active_lane_state(
    state: &Path,
    procs: &[(Vec<String>, Option<PathBuf>)],
) -> (Vec<Option<PathBuf>>, HashSet<String>) {
    let mut gate_cwds: Vec<Option<PathBuf>> = Vec::new();
    for (argv, pcwd) in procs {
        if match_delegate_subcmd(argv, "lane").is_some() {
            gate_cwds.push(pcwd.clone());
        }
    }
    let mut lane_runs = HashSet::new();
    for sub in ["lane", "lane-remote", "lane-remote-light"] {
        let ldir = state.join(sub);
        let Ok(rd) = fs::read_dir(&ldir) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("ticket") {
                continue;
            }
            let doc = json(&p);
            if !b(&doc, "running") {
                continue;
            }
            let pid = doc["pid"].as_i64().unwrap_or(0) as i32;
            if pid > 0 && !pid_alive(pid) {
                continue;
            }
            let run_val = s(&doc, "run").trim().to_string();
            let label = s(&doc, "label").trim();
            if run_val.is_empty()
                || label.starts_with("premerge-")
                || label.starts_with("merge-")
                || label.starts_with("apply-")
            {
                let tcwd = (pid > 0)
                    .then(|| fs::read_link(format!("/proc/{pid}/cwd")).ok())
                    .flatten();
                gate_cwds.push(tcwd);
            }
            if !run_val.is_empty() {
                if let Some(fname) = Path::new(&run_val).file_name().and_then(|x| x.to_str()) {
                    lane_runs.insert(fname.to_string());
                }
                lane_runs.insert(run_val);
            }
        }
    }
    (gate_cwds, lane_runs)
}

pub(super) fn is_premerge_running(obj: &Value) -> bool {
    let pm = &obj["premerge"];
    if !pm.is_object() || s(pm, "status") != "running" {
        return false;
    }
    if let Some(wpid) = pm["workerPid"].as_i64().filter(|&p| p > 0) {
        return pid_alive(wpid as i32);
    }
    true
}

#[allow(clippy::too_many_arguments)]
pub(super) fn is_run_being_handled(
    rid: &str,
    obj: &Value,
    repo_root: Option<&Path>,
    applying_procs: &[(Vec<String>, Option<PathBuf>)],
    merging_procs: &[(Vec<String>, Option<PathBuf>)],
    active_merge_sources: &HashSet<String>,
    gate_cwds: &[Option<PathBuf>],
    lane_runs: &HashSet<String>,
    locked_inodes: Option<&HashSet<(u32, u32, u64)>>,
) -> bool {
    let rdir_str = s(obj, "dir").trim();
    if !rdir_str.is_empty() && has_active_apply_lock(Some(Path::new(rdir_str)), locked_inodes) {
        return true;
    }
    if gate_cwds
        .iter()
        .any(|gcwd| cwd_in_repo(gcwd.as_deref(), repo_root))
    {
        return true;
    }
    if lane_runs.contains(rid) || lane_runs.iter().any(|lr| lr.contains(rid)) {
        return true;
    }
    if active_merge_sources.contains(rid) {
        return true;
    }
    if is_premerge_running(obj) {
        return true;
    }
    for (args, pcwd) in applying_procs {
        let targets = extract_positional_targets(args, &["--closes", "--message", "-m", "--work"]);
        if targets.is_empty() {
            if cwd_in_repo(pcwd.as_deref(), repo_root) {
                return true;
            }
        } else if targets.iter().any(|t| {
            ((t == "last" || t == "--all") && cwd_in_repo(pcwd.as_deref(), repo_root))
                || run_matches_target(rid, obj, t)
        }) {
            return true;
        }
    }
    for (args, pcwd) in merging_procs {
        if args.iter().any(|a| a == "--ready") {
            if cwd_in_repo(pcwd.as_deref(), repo_root) {
                return true;
            }
            continue;
        }
        let targets = extract_positional_targets(args, &["--name", "--base"]);
        if targets.is_empty() {
            if cwd_in_repo(pcwd.as_deref(), repo_root) {
                return true;
            }
        } else if targets.iter().any(|t| run_matches_target(rid, obj, t)) {
            return true;
        }
    }
    false
}

pub(super) fn work_deferred_runs(work_items: &[WorkItem], now: i64) -> (HashSet<String>, HashSet<String>) {
    let mut fresh = HashSet::new();
    let mut expired = HashSet::new();
    for item in work_items {
        if item.state == "done" {
            continue;
        }
        let until_raw = item.defer_until.trim();
        let reason_raw = item.defer_reason.trim();
        if !item.runs.is_empty() {
            if item.state == "deferred" {
                if iso_epoch(until_raw).is_some_and(|ts| ts > now) {
                    for r in &item.runs {
                        fresh.insert(r.clone());
                    }
                } else {
                    for r in &item.runs {
                        expired.insert(r.clone());
                    }
                }
            } else if !reason_raw.is_empty() && until_raw.is_empty() {
                for r in &item.runs {
                    expired.insert(r.clone());
                }
            }
        }
        for (rid, rdef) in &item.run_defers {
            if rid.is_empty() {
                continue;
            }
            if iso_epoch(rdef.until.trim()).is_some_and(|ts| ts > now) {
                fresh.insert(rid.clone());
            } else {
                expired.insert(rid.clone());
            }
        }
    }
    (fresh, expired)
}

pub(super) fn work_owner_blocked_refs(work_items: &[WorkItem]) -> (HashSet<String>, HashSet<String>) {
    let open_owners = work::open_owner_ids(work_items);
    let mut blocked_wids = HashSet::new();
    let mut blocked_runs = HashSet::new();
    if open_owners.is_empty() {
        return (blocked_wids, blocked_runs);
    }
    for item in work_items {
        if item.state == "done" || item.owner.is_some() {
            continue;
        }
        if work::item_has_open_owner_wait(item, &open_owners) {
            blocked_wids.insert(item.id.clone());
            for r in &item.runs {
                if !r.is_empty() {
                    blocked_runs.insert(r.clone());
                }
            }
        }
    }
    (blocked_wids, blocked_runs)
}

pub(super) fn resolve_source_repo_for_run(obj: &Value, repo_root: Option<&Path>) -> Option<PathBuf> {
    if let Some(rr) = repo_root {
        if rr.is_dir() {
            return Some(rr.to_path_buf());
        }
    }
    let pms = s(&obj["premerge"], "source").trim();
    if !pms.is_empty() && Path::new(pms).is_dir() {
        return Some(PathBuf::from(pms));
    }
    let rdir_raw = s(obj, "dir").trim();
    if !rdir_raw.is_empty() {
        let meta = json(Path::new(rdir_raw).join("meta.json"));
        let src = s(&meta["worktree"], "source").trim();
        if !src.is_empty() && Path::new(src).is_dir() {
            return Some(PathBuf::from(src));
        }
    }
    let top = s(obj, "top").trim();
    if !top.is_empty() && Path::new(top).is_dir() {
        return Some(PathBuf::from(top));
    }
    None
}

/// Return true if all of a write run's net changes already appear verbatim in source HEAD /
/// working tree. Strictly zero-git, zero-subprocess: checks `read_git_head(source_root) == netBase`
/// first, then verifies `changes.json["finalEntries"]` against the source tree via pure filesystem
/// metadata + SHA-1 reads.
pub(super) fn is_run_verbatim_in_source_head(
    obj: &Value,
    repo_root: Option<&Path>,
    cache: &mut HashMap<String, bool>,
) -> bool {
    let rid = s(obj, "run").trim().to_string();
    if !rid.is_empty() {
        if let Some(&cached) = cache.get(&rid) {
            return cached;
        }
    }
    let mut store = |val: bool| -> bool {
        if !rid.is_empty() {
            cache.insert(rid.clone(), val);
        }
        val
    };
    if b(obj, "applied") {
        return store(true);
    }
    if s(obj, "mode") != "write" {
        return store(false);
    }
    let rdir_raw = s(obj, "dir").trim();
    if rdir_raw.is_empty() {
        return store(false);
    }
    let rdir = Path::new(rdir_raw);
    let Some(source_root) = resolve_source_repo_for_run(obj, repo_root) else {
        return store(false);
    };

    // Zero-subprocess fast path: if source HEAD has not advanced past `netBase` and no
    // `.sync-base` rebased the worktree, HEAD cannot contain non-empty diffs against itself.
    let net_base = {
        let nb = s(obj, "netBase").trim();
        if !nb.is_empty() {
            nb.to_string()
        } else {
            let meta = json(rdir.join("meta.json"));
            s(&meta, "netBase").trim().to_string()
        }
    };
    if !net_base.is_empty() && !rdir.join(".sync-base").exists() {
        if let Some(cur_head) = read_git_head(&source_root) {
            if cur_head == net_base {
                return store(false);
            }
        }
    }

    let rec = json(rdir.join("changes.json"));
    if !rec.is_object() {
        return store(false);
    }

    if let Some(final_entries) = rec["finalEntries"].as_object().filter(|m| !m.is_empty()) {
        return store(crate::worktree::entries_match_working_tree(
            &source_root,
            final_entries,
        ));
    }

    store(false)
}

pub(super) fn load_queue_items_by_name(state: &Path) -> Option<HashMap<String, Vec<Value>>> {
    let doc = json(state.join("dag-queue.json"));
    let items = doc["items"].as_array()?;
    let mut by_name: HashMap<String, Vec<Value>> = HashMap::new();
    for item in items {
        let name = s(item, "name").trim();
        if !name.is_empty() {
            by_name
                .entry(name.to_string())
                .or_default()
                .push(item.clone());
        }
    }
    Some(by_name)
}

pub(super) fn read_capacity_limits(current_repo: Option<&Path>) -> (usize, usize) {
    let user_cfg = json(config_dir().join("config.json"));
    let repo_cfg = current_repo
        .map(|r| json(crate::config::repo_config_path(r)))
        .unwrap_or(Value::Null);
    let resolve = |env_key: &str, cfg_key: &str, default: usize| -> usize {
        if let Some(v) = parse_nonneg_usize_env(env_key) {
            return v;
        }
        for cfg in [&repo_cfg, &user_cfg] {
            if let Some(v) = cfg[cfg_key].as_u64() {
                return v as usize;
            }
        }
        default
    };
    (
        resolve("DELEGATE_MAX_ACTIVE", "maxActive", DEFAULT_MAX_ACTIVE),
        resolve(
            "DELEGATE_REPO_MAX_ACTIVE",
            "repoMaxActive",
            DEFAULT_REPO_MAX_ACTIVE,
        ),
    )
}

pub(super) fn has_idle_slot(
    state: &Path,
    current_repo: Option<&Path>,
    repo_items: &[(DiscoveredRepo, Vec<Value>)],
    now: i64,
) -> bool {
    let (max_active, repo_max_active) = read_capacity_limits(current_repo);
    let mut cur_active = HashSet::new();
    let mut cur_queued = HashSet::new();
    let mut total_active = HashSet::new();

    for (repo, items) in repo_items {
        for obj in items {
            let rid = s(obj, "run").trim();
            if rid.is_empty() {
                continue;
            }
            let st = s(obj, "state");
            if matches!(st, "running" | "starting" | "waiting" | "queued" | "scouting") {
                total_active.insert(rid.to_string());
                if repo.is_current {
                    cur_active.insert(rid.to_string());
                    if matches!(st, "waiting" | "queued") {
                        cur_queued.insert(rid.to_string());
                    }
                }
            }
        }
    }
    if let Ok(rd) = fs::read_dir(state) {
        for ent in rd.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("slot") {
                continue;
            }
            let rdir = PathBuf::from(read(&p).trim());
            if !rdir.is_dir() || rdir.join("exit_code").is_file() {
                continue;
            }
            if let Some(snap) = read_run_snapshot(&rdir, now) {
                let rid = s(&snap, "run").trim();
                let st = s(&snap, "state");
                if !rid.is_empty() && matches!(st, "running" | "starting" | "waiting" | "queued" | "scouting") {
                    total_active.insert(rid.to_string());
                }
            }
        }
    }

    if !cur_queued.is_empty() {
        return false;
    }
    if repo_max_active > 0 && cur_active.len() >= repo_max_active {
        return false;
    }
    if max_active > 0 && total_active.len() >= max_active {
        return false;
    }
    true
}

pub(super) fn load_work_remind(state: &Path) -> BTreeMap<String, BTreeMap<String, i64>> {
    let doc = json(state.join("work-remind.json"));
    let mut out: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    let Some(map) = doc.as_object() else {
        return out;
    };
    for (k, v) in map {
        let wid = k.trim();
        if wid.is_empty() {
            continue;
        }
        if let Some(inner) = v.as_object() {
            let mut per_caller = BTreeMap::new();
            for (ck, cv) in inner {
                let c = ck.trim();
                if c.is_empty() {
                    continue;
                }
                if let Some(ts) = parse_remind_ts(cv) {
                    per_caller.insert(c.to_string(), ts);
                }
            }
            if !per_caller.is_empty() {
                out.insert(wid.to_string(), per_caller);
            }
        } else if let Some(ts) = parse_remind_ts(v) {
            let mut per_caller = BTreeMap::new();
            per_caller.insert("default".to_string(), ts);
            out.insert(wid.to_string(), per_caller);
        }
    }
    out
}

pub(super) fn parse_remind_ts(v: &Value) -> Option<i64> {
    if let Some(n) = v.as_i64() {
        return Some(n);
    }
    if let Some(f) = v.as_f64() {
        return Some(f as i64);
    }
    v.as_str().and_then(iso_epoch)
}

pub(super) fn save_work_remind(state: &Path, remind_map: &BTreeMap<String, BTreeMap<String, i64>>, now: i64) {
    let _ = fs::create_dir_all(state);
    let cutoff = now - 7 * 86_400;
    let mut root = serde_json::Map::new();
    for (wid, per_caller) in remind_map {
        let mut inner = serde_json::Map::new();
        for (ck, &ts) in per_caller {
            if ts >= cutoff {
                inner.insert(
                    ck.clone(),
                    json!(format_epoch(ts, false, "%Y-%m-%dT%H:%M:%SZ")),
                );
            }
        }
        if !inner.is_empty() {
            root.insert(wid.clone(), Value::Object(inner));
        }
    }
    let _ = write_json(state.join("work-remind.json"), &Value::Object(root));
}

pub(super) fn load_auth_remind(state: &Path) -> BTreeMap<String, BTreeMap<String, i64>> {
    let doc = json(state.join("auth-remind.json"));
    let mut out: BTreeMap<String, BTreeMap<String, i64>> = BTreeMap::new();
    let Some(map) = doc.as_object() else {
        return out;
    };
    for (k, v) in map {
        let key = k.trim();
        if key.is_empty() {
            continue;
        }
        if let Some(inner) = v.as_object() {
            let mut per_caller = BTreeMap::new();
            for (ck, cv) in inner {
                let c = ck.trim();
                if c.is_empty() {
                    continue;
                }
                if let Some(ts) = parse_remind_ts(cv) {
                    per_caller.insert(c.to_string(), ts);
                }
            }
            if !per_caller.is_empty() {
                out.insert(key.to_string(), per_caller);
            }
        }
    }
    out
}

pub(super) fn save_auth_remind(state: &Path, remind_map: &BTreeMap<String, BTreeMap<String, i64>>, now: i64) {
    let _ = fs::create_dir_all(state);
    let cutoff = now - 30 * 86_400;
    let mut root = serde_json::Map::new();
    for (key, per_caller) in remind_map {
        let mut inner = serde_json::Map::new();
        for (ck, &ts) in per_caller {
            if ts >= cutoff {
                inner.insert(
                    ck.clone(),
                    json!(format_epoch(ts, false, "%Y-%m-%dT%H:%M:%SZ")),
                );
            }
        }
        if !inner.is_empty() {
            root.insert(key.clone(), Value::Object(inner));
        }
    }
    let _ = write_json(state.join("auth-remind.json"), &Value::Object(root));
}

pub(super) fn reconcile_auth_remind(state: &Path, active_keys: &BTreeSet<String>, now: i64) {
    let path = state.join("auth-remind.json");
    if !path.is_file() {
        return;
    }
    let mut remind_map = load_auth_remind(state);
    let before = remind_map.len();
    remind_map.retain(|k, _| active_keys.contains(k));
    if remind_map.len() != before {
        save_auth_remind(state, &remind_map, now);
    }
}

pub(super) fn append_stop_log(state: &Path, rec: Value, now: i64) {
    let _ = fs::create_dir_all(state);
    let path = state.join("stop-hook.jsonl");
    let mut row = rec.as_object().cloned().unwrap_or_default();
    row.insert(
        "ts".to_string(),
        json!(format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ")),
    );
    let line = format!("{}\n", Value::Object(row));
    if let Ok(mut fh) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = fh.write_all(line.as_bytes());
    }
}

