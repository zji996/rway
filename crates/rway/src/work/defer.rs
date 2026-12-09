use super::*;

pub const DEFAULT_IDLE_QUIET_SECS: i64 = 120;
const DEFAULT_WAKE_ON_UNTIL: &str = "24h";

const WAIT_CLAUSE_KEYWORDS: &[&str] = &[
    "等",
    "待",
    "先让",
    "让路",
    "卡在",
    "依赖",
    "阻塞",
    "前置",
    "合入后",
    "上线后",
    "完成后",
    "结束后",
    "wait",
    "after",
    "until",
    "blocked",
];

const COMPLETED_MARKERS: &[&str] = &[
    "已合入",
    "已关闭",
    "已完成",
    "已上线",
    "已落地",
    "已修",
    "已解",
    "已过",
    "merged",
    "landed",
    "closed",
    "done",
];

const MERGE_KEYWORDS: &[&str] = &["合入", "上线", "落地", "合并", "apply", "land", "merge"];

const EXTERNAL_WAIT_KEYWORDS: &[&str] = &[
    "真机",
    "外部",
    "所有者",
    "配额",
    "额度",
    "窗口",
    "监控",
    "复测",
];

const RESIDUAL_WAIT_VERBS: &[&str] = &["等", "待", "观察"];

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StaleDeferInfo {
    pub waiting_on: Vec<String>,
    pub label: String,
}

impl StaleDeferInfo {
    pub fn to_json(&self) -> Value {
        json!({
            "waitingOn": self.waiting_on,
            "label": self.label,
        })
    }
}

pub(crate) fn idle_quiet_secs() -> i64 {
    crate::common::setting_opt("IDLE_QUIET_SECS")
        .and_then(|v| v.trim().parse::<i64>().ok())
        .filter(|&v| v >= 0)
        .unwrap_or(DEFAULT_IDLE_QUIET_SECS)
}

fn split_clauses(text: &str) -> Vec<&str> {
    text.split(['，', ',', '；', ';', '。', '(', ')', '（', '）', '\n', '\r'])
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect()
}

fn contains_ascii_word_ci(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.to_ascii_lowercase();
    let hb = h.as_bytes();
    let nb = needle_lower.as_bytes();
    if nb.is_empty() || hb.len() < nb.len() {
        return false;
    }
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut start = 0;
    while let Some(pos) = h[start..].find(needle_lower) {
        let abs = start + pos;
        let before_ok = abs == 0 || !is_word(hb[abs - 1]);
        let after = abs + nb.len();
        let after_ok = after >= hb.len() || !is_word(hb[after]);
        if before_ok && after_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

fn clause_has_any_keyword(clause: &str, keywords: &[&str]) -> bool {
    keywords.iter().any(|kw| {
        if kw.is_ascii() {
            contains_ascii_word_ci(clause, kw)
        } else {
            clause.contains(kw)
        }
    })
}

fn has_date_signal(clause: &str) -> bool {
    let b = clause.as_bytes();
    let n = b.len();
    let mut i = 0;
    while i < n {
        if b[i].is_ascii_digit() {
            let start = i;
            while i < n && b[i].is_ascii_digit() {
                i += 1;
            }
            let len1 = i - start;
            if i < n && b[i] == b'-' && (len1 == 1 || len1 == 2 || len1 == 4) {
                let p2 = i + 1;
                let mut j = p2;
                while j < n && b[j].is_ascii_digit() {
                    j += 1;
                }
                let len2 = j - p2;
                let before_ok = start == 0 || !b[start - 1].is_ascii_alphanumeric();
                if len1 == 4 && len2 == 2 && j < n && b[j] == b'-' {
                    let p3 = j + 1;
                    let mut k = p3;
                    while k < n && b[k].is_ascii_digit() {
                        k += 1;
                    }
                    let len3 = k - p3;
                    let after_ok = k >= n || !b[k].is_ascii_alphanumeric();
                    if before_ok && len3 == 2 && after_ok {
                        return true;
                    }
                } else if (len1 == 1 || len1 == 2) && (len2 == 1 || len2 == 2) {
                    let after_ok = j >= n || !b[j].is_ascii_alphanumeric();
                    if before_ok && after_ok {
                        let m: u32 = clause[start..i].parse().unwrap_or(0);
                        let d: u32 = clause[p2..j].parse().unwrap_or(0);
                        if (1..=12).contains(&m) && (1..=31).contains(&d) {
                            return true;
                        }
                    }
                }
            }
        } else {
            i += 1;
        }
    }
    false
}

/// Extract word-bounded `W\d+` / `Q\d+` / `D\d+` mentions with their byte end offset in `clause`.
fn scan_clause_work_ids(clause: &str, self_id: &str) -> Vec<(String, usize)> {
    let bytes = clause.as_bytes();
    let n = bytes.len();
    let is_word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    let mut out = Vec::new();
    let mut i = 0;
    while i < n {
        let ch = bytes[i];
        let is_prefix = matches!(ch, b'W' | b'w' | b'Q' | b'q' | b'D' | b'd');
        if is_prefix && (i == 0 || !is_word(bytes[i - 1])) {
            let mut j = i + 1;
            while j < n && bytes[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && (j >= n || !is_word(bytes[j])) {
                let raw = &clause[i..j];
                if let Some(norm) = normalize_work_id(raw) {
                    if norm != self_id {
                        out.push((norm, j));
                    }
                }
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// True when `clause[end_byte..]` immediately indicates completion (background past-context statement).
fn followed_by_completed_marker(clause: &str, end_byte: usize) -> bool {
    let tail = &clause[end_byte..];
    // Skip leading whitespace and simple connectors (e.g. " / W470 也" or " 的").
    let trimmed = tail.trim_start_matches(|c: char| {
        c.is_whitespace()
            || matches!(
                c,
                '的' | '都' | '均' | '也' | '刚' | '现' | '/' | '、' | '和' | '与'
            )
    });
    let window: String = trimmed.chars().take(12).collect();
    clause_has_any_keyword(&window, COMPLETED_MARKERS)
}

/// Gate 1: extract deduplicated waiting work IDs along with the clause text they appeared in.
fn extract_waiting_ids_with_clauses<'a>(
    reason: &'a str,
    self_id: &str,
) -> (Vec<(String, &'a str)>, Vec<&'a str>) {
    let trimmed = reason.trim();
    let whole_starts_wait = trimmed.starts_with('等') || trimmed.starts_with('待');
    let clauses = split_clauses(trimmed);
    let mut waiting: Vec<(String, &'a str)> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut non_waiting_clauses: Vec<&'a str> = Vec::new();

    for clause in clauses {
        let mentions = scan_clause_work_ids(clause, self_id);
        let clause_has_wait =
            whole_starts_wait || clause_has_any_keyword(clause, WAIT_CLAUSE_KEYWORDS);
        let mut clause_matched_any = false;
        if clause_has_wait {
            for (wid, end_pos) in mentions {
                if followed_by_completed_marker(clause, end_pos) {
                    continue;
                }
                clause_matched_any = true;
                if seen.insert(wid.clone()) {
                    waiting.push((wid, clause));
                }
            }
        }
        if !clause_matched_any {
            non_waiting_clauses.push(clause);
        }
    }
    (waiting, non_waiting_clauses)
}

/// Gate 2: true if any clause without waiting Wxx still expresses an external/date wait.
fn has_residual_external_wait(other_clauses: &[&str]) -> bool {
    other_clauses.iter().any(|clause| {
        let has_verb = RESIDUAL_WAIT_VERBS.iter().any(|v| clause.contains(v));
        if !has_verb {
            return false;
        }
        has_date_signal(clause) || clause_has_any_keyword(clause, EXTERNAL_WAIT_KEYWORDS)
    })
}

/// Four-gate deterministic stale-defer detector for legacy/plain `deferred` items.
pub fn detect_stale_defer(
    item: &WorkItem,
    all_items: &[WorkItem],
    now_epoch: i64,
) -> Option<StaleDeferInfo> {
    if item.state != "deferred"
        || !item.defer_wake_on.is_empty()
        || item.defer_time_only
        || item.defer_reason.trim().is_empty()
    {
        return None;
    }
    let until_ts = parse_iso_or_date_epoch(item.defer_until.trim())?;
    if until_ts <= now_epoch {
        return None;
    }

    // Gate 1: clause split + completed-polarity exclusion + wait semantics
    let (waiting_pairs, other_clauses) =
        extract_waiting_ids_with_clauses(&item.defer_reason, &item.id);
    if waiting_pairs.is_empty() {
        return None;
    }

    // Gate 2: residual external/date condition gate
    if has_residual_external_wait(&other_clauses) {
        return None;
    }

    // Gate 3: all-closed gate (`state == "done" && closed_kind != "dropped"`)
    let defer_ts = parse_iso_or_date_epoch(item.defer_at.trim())
        .or_else(|| parse_iso_or_date_epoch(item.state_since.trim()));
    let mut any_done_after_defer = false;
    let mut waiting_on = Vec::with_capacity(waiting_pairs.len());

    for (wid, _) in waiting_pairs {
        let target = all_items.iter().find(|w| w.id == wid)?;
        if target.state != "done" || target.closed_kind == "dropped" {
            return None;
        }
        let done_ts = parse_iso_or_date_epoch(target.state_since.trim())
            .or_else(|| parse_iso_or_date_epoch(target.updated_at.trim()));
        if let (Some(dts), Some(tts)) = (defer_ts, done_ts) {
            if tts > dts {
                any_done_after_defer = true;
            }
        }
        waiting_on.push(wid);
    }

    // Gate 4: timestamp causality gate (at least one target finished AFTER defer_at)
    if !any_done_after_defer {
        return None;
    }

    let label = format!("所等 {} 已完", waiting_on.join("/"));
    Some(StaleDeferInfo { waiting_on, label })
}

pub fn count_stale_defers(items: &[WorkItem], now_epoch: i64) -> usize {
    items
        .iter()
        .filter(|w| detect_stale_defer(w, items, now_epoch).is_some())
        .count()
}

pub fn deferred_hook_reminder(
    item: &WorkItem,
    all_items: &[WorkItem],
    yield_ids: &HashSet<String>,
    now_epoch: i64,
) -> Option<(String, String, &'static str, &'static str, bool)> {
    if let Some(sd) = detect_stale_defer(item, all_items, now_epoch) {
        let until_short = parse_iso_or_date_epoch(item.defer_until.trim())
            .map(|ts| crate::eta::format_local_short(ts, now_epoch))
            .unwrap_or_else(|| {
                let u = item.defer_until.trim();
                u[..u.len().min(16)].to_string()
            });
        let ids = sd.waiting_on.join("/");
        let detail = if until_short.is_empty() {
            format!("所等 {ids} 已完成，仍处于暂缓")
        } else {
            format!("所等 {ids} 已完成，仍暂缓至 {until_short}")
        };
        return Some((
            detail,
            format!("⚡ {}", sd.label),
            "work_stale_defer",
            "可唤醒",
            false,
        ));
    }
    if yield_ids.contains(&item.id) {
        return Some((
            "让路暂缓且同仓已空闲".into(),
            "让路项可唤醒".into(),
            "work_yield_idle",
            "闲时唤醒",
            true,
        ));
    }
    None
}

// ---------------------------------------------------------------------------
// Cycle check & `--wake-on` condition validation
// ---------------------------------------------------------------------------

fn extract_dep_id(c: &str) -> Option<String> {
    c.strip_prefix("work_closed:")
        .or_else(|| c.strip_prefix("work_applied:"))
        .or_else(|| c.strip_prefix("owner:"))
        .and_then(normalize_work_id)
}

pub(super) fn has_work_or_defer_cycle(
    items: &[WorkItem],
    from_id: &str,
    new_conds: &[String],
) -> bool {
    let mut adj: HashMap<String, Vec<String>> = HashMap::new();
    for item in items {
        let mut deps: Vec<String> = item
            .wait_on
            .iter()
            .filter_map(|c| extract_dep_id(c))
            .collect();
        deps.extend(item.defer_wake_on.iter().filter_map(|c| extract_dep_id(c)));
        adj.insert(item.id.clone(), deps);
    }
    let added: Vec<String> = new_conds.iter().filter_map(|c| extract_dep_id(c)).collect();
    adj.entry(from_id.to_string())
        .or_default()
        .extend(added.clone());

    let mut stack = added;
    let mut visited = HashSet::new();
    while let Some(cur) = stack.pop() {
        if cur == from_id {
            return true;
        }
        if !visited.insert(cur.clone()) {
            continue;
        }
        if let Some(nexts) = adj.get(&cur) {
            for n in nexts {
                stack.push(n.clone());
            }
        }
    }
    false
}

pub(super) fn normalize_wake_on_condition(raw: &str) -> Res<String> {
    if raw.contains(['\n', '\r', '\0']) {
        return Err(format!(
            "invalid --wake-on {:?} (must be single-line without control characters)",
            raw
        ));
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("--wake-on requires a non-empty condition".into());
    }
    const SUPPORTED: &str = "work_applied:<Wxx>, work_closed:<Wxx>, run_applied:<run>, run_delivered:<run>, owner:<Qxx>, commit_exists:<sha>, idle";
    if trimmed == "idle" {
        return Ok("idle".to_string());
    }
    if !trimmed.contains(':') {
        if let Some(norm) = normalize_work_id(trimmed) {
            return Err(format!(
                "invalid --wake-on '{trimmed}': expected 'work_applied:{norm}' or 'work_closed:{norm}'"
            ));
        }
        return Err(format!(
            "invalid --wake-on '{trimmed}' (supported: {SUPPORTED})"
        ));
    }
    for forbidden in ["cmd:", "probe:", "human:", "after_time:"] {
        if trimmed.starts_with(forbidden) {
            return Err(format!(
                "--wake-on does not support {forbidden} (supported: {SUPPORTED})"
            ));
        }
    }
    if let Some(wid) = trimmed.strip_prefix("work_applied:") {
        let norm = normalize_work_id(wid)
            .ok_or_else(|| format!("invalid work id in --wake-on: '{wid}'"))?;
        return Ok(format!("work_applied:{norm}"));
    }
    if let Some(wid) = trimmed.strip_prefix("work_closed:") {
        let norm = normalize_work_id(wid)
            .ok_or_else(|| format!("invalid work id in --wake-on: '{wid}'"))?;
        return Ok(format!("work_closed:{norm}"));
    }
    if let Some(run_ref) = trimmed.strip_prefix("run_applied:") {
        let r = validate_run_ref(run_ref, "--wake-on run_applied:")?;
        return Ok(format!("run_applied:{r}"));
    }
    if let Some(run_ref) = trimmed.strip_prefix("run_delivered:") {
        let r = validate_run_ref(run_ref, "--wake-on run_delivered:")?;
        return Ok(format!("run_delivered:{r}"));
    }
    if let Some(oref) = trimmed.strip_prefix("owner:") {
        let norm = validate_owner_ref(oref, "--wake-on owner:")?;
        return Ok(format!("owner:{norm}"));
    }
    if let Some(sha) = trimmed.strip_prefix("commit_exists:") {
        let s_clean = sha.trim();
        if s_clean.len() < 4
            || s_clean.len() > 40
            || !s_clean.bytes().all(|b| b.is_ascii_hexdigit())
        {
            return Err(format!(
                "invalid commit sha in --wake-on '{trimmed}' (expected 4..=40 hex chars)"
            ));
        }
        return Ok(format!("commit_exists:{}", s_clean.to_ascii_lowercase()));
    }
    Err(format!(
        "invalid --wake-on '{trimmed}' (supported: {SUPPORTED})"
    ))
}

/// Entry auto-attachment: extract open, non-self, acyclic Wxx waiting references from `--reason`.
pub(super) fn extract_entry_auto_wake_on(
    reason: &str,
    self_id: &str,
    all_items: &[WorkItem],
) -> (Vec<String>, Vec<String>) {
    let (waiting_pairs, _) = extract_waiting_ids_with_clauses(reason, self_id);
    let mut conds: Vec<String> = Vec::new();
    let mut ids: Vec<String> = Vec::new();

    for (wid, clause) in waiting_pairs {
        let Some(target) = all_items.iter().find(|w| w.id == wid) else {
            continue;
        };
        if target.id == self_id || target.state == "done" {
            continue;
        }
        let has_merge_word = clause_has_any_keyword(clause, MERGE_KEYWORDS);
        let cond = if target.owner.is_none() && !target.applied && has_merge_word {
            format!("work_applied:{wid}")
        } else {
            format!("work_closed:{wid}")
        };
        if !self_id.is_empty()
            && has_work_or_defer_cycle(all_items, self_id, std::slice::from_ref(&cond))
        {
            continue;
        }
        if !conds.contains(&cond) {
            conds.push(cond);
            ids.push(wid);
        }
    }
    (conds, ids)
}

// ---------------------------------------------------------------------------
// `yield` / `idle` three-gate anti-storm reconciliation & Stop Hook candidate
// ---------------------------------------------------------------------------

struct RepoIdleScan {
    any_queued_global: bool,
    busy_repos: HashSet<String>,
}

fn scan_repo_run_activity(
    state: &Path,
    items: &[WorkItem],
    exclude_run: Option<&str>,
    target_repos: &HashSet<String>,
) -> RepoIdleScan {
    let mut any_queued_global = false;
    let mut busy_repos: HashSet<String> = HashSet::new();
    let mut seen_dirs: HashSet<PathBuf> = HashSet::new();

    let mut inspect = |rdir: PathBuf, fallback_repo: &str| {
        let canon = fs::canonicalize(&rdir).unwrap_or_else(|_| rdir.clone());
        if !seen_dirs.insert(canon) {
            return;
        }
        if !rdir.join("meta.json").is_file() || is_archived_run_dir(&rdir) {
            return;
        }
        let meta = json(rdir.join("meta.json"));
        let rid = notes::run_id(&rdir, &meta);
        if rid.is_empty() || exclude_run.is_some_and(|ex| ex == rid) {
            return;
        }
        let st = runs::state(&rdir);
        let is_replied = !s(&meta, "repliedAt").trim().is_empty()
            || !s(&meta, "repliedBy").trim().is_empty()
            || !s(&meta, "continuedBy").trim().is_empty()
            || !s(&meta, "supersededBy").trim().is_empty();
        let is_work_closed = !s(&meta, "workClosedAt").trim().is_empty();
        let is_cleaned = st == "cleaned" || rdir.join(".cleaned").exists();
        let is_applied = !is_replied
            && !is_applied_marker_superseded(&rdir)
            && (rdir.join(".applied").exists() || rdir.join(".applied-cleaned").exists());

        if matches!(st.as_str(), "waiting" | "queued")
            || (st == "blocked_mainline"
                && !is_applied
                && !is_cleaned
                && !is_replied
                && !is_work_closed)
        {
            any_queued_global = true;
        }

        let run_repo = {
            let from_meta = crate::history::source_root_for_meta(&meta);
            if !from_meta.is_empty() {
                canonical_repo_key(&from_meta)
            } else {
                canonical_repo_key(fallback_repo)
            }
        };
        if run_repo.is_empty() || !target_repos.contains(&run_repo) {
            return;
        }

        // Any active run (INCLUDING read-only scout/review) makes the repo busy.
        if runs::active(&st) {
            busy_repos.insert(run_repo);
            return;
        }
        if is_applied || is_cleaned || is_replied || is_work_closed {
            return;
        }
        let sum = json(rdir.join("summary.json"));
        if is_adopted_scout_run(&rid, &rdir, &meta, &sum, None).is_some() {
            return;
        }
        let has_conflicts = !run_conflict_markers_from_summary(&sum).is_empty();
        let is_question = b(&sum, "question");
        let is_unmerged_write = st == "delivered"
            && s(&meta, "mode") == "write"
            && delivered_pending_files(&rdir, &meta, &sum) > 0;
        let is_unread_failure = matches!(
            st.as_str(),
            "failed"
                | "launch_failed"
                | "crashed"
                | "timeout"
                | "stalled"
                | "malformed"
                | "rejected"
        ) && s(&meta, "resultReadAt").trim().is_empty();
        if has_conflicts || is_question || is_unmerged_write || is_unread_failure {
            busy_repos.insert(run_repo);
        }
    };

    for (repo_root, runs_dir) in registered_repo_runs(state) {
        if !runs_dir.is_dir() {
            continue;
        }
        let fallback = repo_root.to_string_lossy().into_owned();
        if let Ok(rd) = fs::read_dir(&runs_dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    inspect(p, &fallback);
                }
            }
        }
    }
    for item in items {
        for dir_s in item.run_dirs.values() {
            let p = PathBuf::from(dir_s);
            if p.is_dir() {
                inspect(p, &item.repo);
            }
        }
    }
    RepoIdleScan {
        any_queued_global,
        busy_repos,
    }
}

/// Select at most Top-1 `yield`/`idle` item index per truly-idle repository.
#[allow(clippy::too_many_arguments)]
fn select_idle_yield_indices(
    state: &Path,
    items: &[WorkItem],
    exclude_run: Option<&str>,
    prefetch: Option<&ReconcilePrefetch>,
    now_epoch: i64,
    allow_subprocess: bool,
    check_repo_quiet_window: bool,
    idle_repo_scope: Option<&[String]>,
) -> Vec<usize> {
    let quiet_secs = idle_quiet_secs();

    // Fast path: bail immediately if no deferred item carries `idle`.
    let mut candidate_repos: HashSet<String> = HashSet::new();
    let mut raw_yield_indices: Vec<usize> = Vec::new();
    for (idx, w) in items.iter().enumerate() {
        if w.state != "deferred" || !w.defer_wake_on.iter().any(|c| c == "idle") {
            continue;
        }
        let rkey = canonical_repo_key(&w.repo);
        if let Some(allowed) = idle_repo_scope {
            if !allowed.is_empty() && (rkey.is_empty() || !allowed.iter().any(|a| a == &rkey)) {
                continue;
            }
        }
        let defer_ts = parse_iso_or_date_epoch(w.defer_at.trim())
            .or_else(|| parse_iso_or_date_epoch(w.state_since.trim()));
        if !defer_ts.is_some_and(|ts| now_epoch - ts >= quiet_secs) {
            continue;
        }
        // Any additional non-idle conditions in `defer_wake_on` must also be satisfied.
        let other_ok = w
            .defer_wake_on
            .iter()
            .filter(|c| c.as_str() != "idle")
            .all(|c| {
                evaluate_condition_with_prefetch_opts(
                    c,
                    w,
                    items,
                    state,
                    now_epoch,
                    prefetch,
                    allow_subprocess,
                )
                .satisfied
            });
        if !other_ok {
            continue;
        }
        candidate_repos.insert(rkey);
        raw_yield_indices.push(idx);
    }
    if raw_yield_indices.is_empty() {
        return Vec::new();
    }

    // Gate 2a: scan live runs (once) for active/unmerged/question/unread-failure runs & global queue.
    let run_scan = scan_repo_run_activity(state, items, exclude_run, &candidate_repos);
    if run_scan.any_queued_global {
        return Vec::new();
    }

    // Gate 2b: check same-repo work items & repo non-deferred quiet window.
    let mut busy_repos = run_scan.busy_repos;
    for w in items {
        let rkey = canonical_repo_key(&w.repo);
        if !candidate_repos.contains(&rkey) || busy_repos.contains(&rkey) {
            continue;
        }
        if w.owner.is_none() && matches!(w.state.as_str(), "active" | "ready" | "attention") {
            busy_repos.insert(rkey);
            continue;
        }
        if w.state == "verify" && w.active_claim_for_latest_or_item(now_epoch).is_some() {
            busy_repos.insert(rkey);
            continue;
        }
        if check_repo_quiet_window && w.state != "deferred" {
            let upd = parse_iso_or_date_epoch(w.updated_at.trim());
            let ss = parse_iso_or_date_epoch(w.state_since.trim());
            let latest = match (upd, ss) {
                (Some(a), Some(b)) => Some(a.max(b)),
                (a, b) => a.or(b),
            };
            if latest.is_some_and(|ts| now_epoch - ts < quiet_secs) {
                busy_repos.insert(rkey);
            }
        }
    }

    // Gate 3: group eligible candidates by repo, sort, and pick AT MOST 1 per idle repo.
    let mut by_repo: BTreeMap<String, Vec<(usize, u8, usize, i64)>> = BTreeMap::new();
    for idx in raw_yield_indices {
        let w = &items[idx];
        let rkey = canonical_repo_key(&w.repo);
        if busy_repos.contains(&rkey) {
            continue;
        }
        let prio = work_class_priority(&w.class);
        let out_deg = waiting_out_degree(&w.id, items);
        let defer_ts = parse_iso_or_date_epoch(w.defer_at.trim())
            .or_else(|| parse_iso_or_date_epoch(w.state_since.trim()))
            .unwrap_or(i64::MAX);
        by_repo
            .entry(rkey)
            .or_default()
            .push((idx, prio, out_deg, defer_ts));
    }

    let mut chosen = Vec::new();
    for (_rkey, mut group) in by_repo {
        group.sort_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.3.cmp(&b.3))
                .then_with(|| items[a.0].id.cmp(&items[b.0].id))
        });
        if let Some((top_idx, _, _, _)) = group.first() {
            chosen.push(*top_idx);
        }
    }
    chosen
}

/// Independent post-convergence phase for `yield`/`idle` wake-ups.
#[allow(clippy::too_many_arguments)]
pub(super) fn reconcile_idle_wakes(
    state: &Path,
    items: &mut [WorkItem],
    exclude_run: Option<&str>,
    prefetch: Option<&ReconcilePrefetch>,
    now_epoch: i64,
    now_iso: &str,
    allow_subprocess: bool,
    idle_repo_scope: Option<&[String]>,
    out: &mut ReconcileOutcome,
) {
    let chosen = select_idle_yield_indices(
        state,
        items,
        exclude_run,
        prefetch,
        now_epoch,
        allow_subprocess,
        true,
        idle_repo_scope,
    );
    if chosen.is_empty() {
        return;
    }
    let snapshot: Vec<WorkItem> = items.to_vec();
    for idx in chosen {
        let prev_reason = items[idx].defer_reason.clone();
        items[idx].clear_defer();
        items[idx].transient_woken = Some("idle".to_string());

        let next_st = if !items[idx].apply_conflicts.is_empty() {
            "attention"
        } else if !items[idx].wait_on.is_empty()
            && !items[idx].wait_on.iter().all(|c| {
                evaluate_condition_with_prefetch_opts(
                    c,
                    &items[idx],
                    &snapshot,
                    state,
                    now_epoch,
                    prefetch,
                    allow_subprocess,
                )
                .satisfied
            })
        {
            "blocked"
        } else if let Some(ow) = &items[idx].owner {
            if ow.kind == "direction" {
                "active"
            } else {
                "attention"
            }
        } else if items[idx].enters_verify_without_runs()
            || (items[idx].applied && items[idx].apply_conflicts.is_empty())
            || (items[idx].has_open_closure()
                && (items[idx].cleaned || !items[idx].runs.is_empty()))
        {
            "verify"
        } else {
            "ready"
        };

        items[idx].set_state(next_st, now_iso);
        out.defer_woken_prev_reasons
            .insert(items[idx].id.clone(), prev_reason);
        out.defer_woken
            .push((items[idx].clone(), "idle".to_string()));
        out.changed = true;
    }
}

/// Stop-hook fallback: return at most Top-1 `yield` candidate per truly-idle repo where
/// `now - item.defer_at >= 120s` (ignoring the repo activity quiet window so stopping immediately
/// after `apply` with nothing left to do still surfaces the top yielded work item).
pub fn stop_hook_yield_ids(items: &[WorkItem], state: &Path, now_epoch: i64) -> HashSet<String> {
    select_idle_yield_indices(state, items, None, None, now_epoch, false, false, None)
        .into_iter()
        .map(|idx| items[idx].id.clone())
        .collect()
}

fn apply_item_defer(
    w: &mut WorkItem,
    reason: String,
    until_iso: String,
    now_iso: &str,
    wake_on: Vec<String>,
    is_yield: bool,
    time_only: bool,
) {
    let eff_yield = is_yield || wake_on.iter().any(|c| c == "idle");
    w.defer_reason = reason;
    w.defer_until = until_iso;
    w.defer_at = now_iso.to_string();
    w.defer_kind = if eff_yield {
        "yield".into()
    } else {
        String::new()
    };
    w.defer_wake_on = wake_on;
    w.defer_time_only = time_only;
    w.defer_streak = w.defer_streak.saturating_add(1);
    w.clear_all_claims();
    if let Some(ow) = w.owner.as_mut() {
        ow.last_drop_hint.clear();
    }
    w.set_state("deferred", now_iso);
}

// ---------------------------------------------------------------------------
// CLI: `delegate work defer ...`
// ---------------------------------------------------------------------------

pub(super) fn defer_cmd(args: &[String]) -> Res<i32> {
    let mut target_raw: Option<String> = None;
    let mut reason: Option<String> = None;
    let mut until_raw: Option<String> = None;
    let mut wake_on_raw: Vec<String> = Vec::new();
    let mut kind_raw: Option<String> = None;
    let mut time_only = false;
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
            "--reason" => reason = Some(take_val("--reason", &mut i)?),
            "--until" => until_raw = Some(take_val("--until", &mut i)?),
            "--wake-on" => {
                let raw_val = take_val("--wake-on", &mut i)?;
                for part in raw_val.split(',') {
                    let p = part.trim();
                    if p.is_empty() {
                        return Err("--wake-on contains an empty condition".into());
                    }
                    wake_on_raw.push(p.to_string());
                }
            }
            "--kind" => kind_raw = Some(take_val("--kind", &mut i)?),
            "--time-only" => time_only = true,
            "--json" => json_mode = true,
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--reason", "--until", "--wake-on", "--kind", "--time-only", "--json"],
                    "delegate work defer <Wxx|Qxx|Dxxx|run> --reason \"<text>\" [--until <4h|24h|YYYY-MM-DD|ISO>] [--wake-on <cond>[,<cond>]] [--kind external|yield] [--time-only] [--json]",
                ));
            }
            other => {
                if target_raw.is_none() {
                    target_raw = Some(other.to_string());
                } else {
                    return Err(format!("unexpected positional argument: {other}"));
                }
            }
        }
        i += 1;
    }

    let raw = target_raw.ok_or_else(|| {
        format!("usage: {} work defer <Wxx|run> --reason \"<暂缓原因>\" [--until <4h|24h|YYYY-MM-DD|ISO>] [--wake-on <cond>] [--kind external|yield] [--time-only]", crate::common::cli_name())
    })?;
    let r = reason
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            format!("work defer requires --reason \"<原因>\" (e.g. {cli} work defer {raw} --reason \"等上游窗口\" --until 4h)", cli = crate::common::cli_name())
        })?;

    let kind = match kind_raw.as_deref().map(str::trim) {
        None | Some("") | Some("external") => "external",
        Some("yield") => "yield",
        Some(other) => {
            return Err(format!(
                "invalid --kind '{other}' (expected: external|yield)"
            ));
        }
    };

    if time_only && (!wake_on_raw.is_empty() || kind == "yield") {
        return Err("--time-only cannot be combined with --wake-on or --kind yield".into());
    }

    let mut explicit_wake_on: Vec<String> = Vec::new();
    for raw_c in &wake_on_raw {
        let norm_c = normalize_wake_on_condition(raw_c)?;
        if !explicit_wake_on.contains(&norm_c) {
            explicit_wake_on.push(norm_c);
        }
    }
    if kind == "yield" && !explicit_wake_on.iter().any(|c| c == "idle") {
        explicit_wake_on.push("idle".to_string());
    }
    let has_explicit_wake = !explicit_wake_on.is_empty();
    let is_yield = kind == "yield" || explicit_wake_on.iter().any(|c| c == "idle");

    let u = match until_raw
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
    {
        Some(val) => val,
        None if has_explicit_wake || is_yield => DEFAULT_WAKE_ON_UNTIL.to_string(),
        None => {
            return Err(format!(
                "work defer requires --until <4h|24h|YYYY-MM-DD|ISO> (e.g. {cli} work defer {raw} --reason \"等上游窗口\" --until 4h；或附 --wake-on / --kind yield 默认 24h)", cli = crate::common::cli_name()
            ));
        }
    };
    let now_epoch = epoch() as i64;
    let until_iso = parse_time_spec(&u, now_epoch)?;

    let state = state_dir();
    fs::create_dir_all(&state).map_err(|e| e.to_string())?;
    let now_iso = iso();
    let raw_reason = r.clone();

    // Pre-fetch explicit wake_on conditions outside lock so entry validation never spawns git under lock.
    let pre_items = load_raw(&state);
    let pre_repo_hint = normalize_work_id(&raw)
        .and_then(|norm| pre_items.iter().find(|w| w.id == norm))
        .map(|w| w.repo.as_str())
        .unwrap_or("");
    let extra_prefetch: Vec<(&str, &str)> = explicit_wake_on
        .iter()
        .map(|c| (pre_repo_hint, c.as_str()))
        .collect();
    let prefetch = prefetch_reconcile_conditions(&state, &pre_items, &extra_prefetch);

    let (
        deferred_item,
        deferred_run_only,
        has_open_owner_wait,
        open_repo_owners,
        auto_attached_wake_on,
        auto_attached_ids,
    ) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);
        let _ = crate::owner_drop::sync_locked(&state, &mut items, None);

        // Helper closure to validate explicit wake_on or compute auto wake_on for a known target item.
        let resolve_wake_on = |target_item: &WorkItem,
                               all: &[WorkItem]|
         -> Res<(Vec<String>, Vec<String>, Vec<String>)> {
            if has_explicit_wake {
                // Self-reference & cycle check
                for c in &explicit_wake_on {
                    if extract_dep_id(c).as_deref() == Some(target_item.id.as_str()) {
                        return Err(format!(
                            "invalid --wake-on '{c}': cannot wake on self ({})",
                            target_item.id
                        ));
                    }
                }
                if !target_item.id.is_empty()
                    && has_work_or_defer_cycle(all, &target_item.id, &explicit_wake_on)
                {
                    return Err(format!(
                        "invalid --wake-on: adding {} to {} creates a dependency cycle",
                        explicit_wake_on.join(","),
                        target_item.id
                    ));
                }
                // Entry rejection if explicit non-idle wake_on is already completely satisfied.
                if !explicit_wake_on.iter().any(|c| c == "idle") {
                    let evals: Vec<CondEval> = explicit_wake_on
                        .iter()
                        .map(|c| {
                            evaluate_condition_with_prefetch(
                                c,
                                target_item,
                                all,
                                &state,
                                now_epoch,
                                Some(&prefetch),
                            )
                        })
                        .collect();
                    if evals.iter().all(|e| e.satisfied) {
                        let details: Vec<String> = evals.iter().map(|e| e.detail.clone()).collect();
                        let label = if target_item.id.is_empty() {
                            raw.as_str()
                        } else {
                            target_item.id.as_str()
                        };
                        return Err(format!(
                            "无需暂缓：唤醒条件已满足（{}），请直接处理 {}",
                            details.join("；"),
                            label
                        ));
                    }
                }
                Ok((explicit_wake_on.clone(), Vec::new(), Vec::new()))
            } else if !time_only {
                let (auto_c, auto_ids) =
                    extract_entry_auto_wake_on(&raw_reason, &target_item.id, all);
                Ok((auto_c.clone(), auto_c, auto_ids))
            } else {
                Ok((Vec::new(), Vec::new(), Vec::new()))
            }
        };

        let (snap, run_only_rid, auto_c, auto_ids) = if let Some(norm) = normalize_work_id(&raw) {
            let pos = items.iter().position(|w| w.id == norm).ok_or_else(|| {
                format!("work item '{norm}' not found (list with: {cli} work --all)", cli = crate::common::cli_name())
            })?;
            let (final_wake, auto_c, auto_ids) = resolve_wake_on(&items[pos], &items)?;
            apply_item_defer(
                &mut items[pos],
                r,
                until_iso,
                &now_iso,
                final_wake,
                is_yield,
                time_only,
            );
            let snap = items[pos].clone();
            save_raw(&state, &items)?;
            (snap, None, auto_c, auto_ids)
        } else {
            let rdir = resolve_run_ref_checked(&raw, &state)?;
            let meta = json(rdir.join("meta.json"));
            let rid = events::run_id_for(&rdir, &meta);
            let repo = events::repo_for_meta(&meta);
            if let Some(pos) = items
                .iter()
                .position(|w| w.state != "done" && w.matches_run(&rid))
                .or_else(|| items.iter().position(|w| w.matches_run(&rid)))
            {
                let (final_wake, auto_c, auto_ids) = resolve_wake_on(&items[pos], &items)?;
                let run_only = items[pos].runs.len() > 1 || items[pos].origin != "materialize";
                if run_only {
                    items[pos].clear_claims_for_run(&rid);
                    items[pos].run_defers.insert(
                        rid.clone(),
                        RunDeferral {
                            reason: r,
                            until: until_iso,
                            at: now_iso.clone(),
                            wake_on: final_wake,
                            time_only,
                        },
                    );
                    items[pos].updated_at = now_iso;
                    let snap = items[pos].clone();
                    save_raw(&state, &items)?;
                    (snap, Some(rid), auto_c, auto_ids)
                } else {
                    apply_item_defer(
                        &mut items[pos],
                        r,
                        until_iso,
                        &now_iso,
                        final_wake,
                        is_yield,
                        time_only,
                    );
                    let snap = items[pos].clone();
                    save_raw(&state, &items)?;
                    (snap, None, auto_c, auto_ids)
                }
            } else {
                let id = next_id_locked(&state, &items);
                let (chain_name, _) = notes::chain_display_info(&rdir);
                let mut w = WorkItem {
                    id,
                    title: chain_name,
                    repo: repo.clone(),
                    created_at: now_iso.clone(),
                    origin: "materialize".into(),
                    ..Default::default()
                };
                let (final_wake, auto_c, auto_ids) = resolve_wake_on(&w, &items)?;
                apply_item_defer(
                    &mut w, r, until_iso, &now_iso, final_wake, is_yield, time_only,
                );
                w.add_run(&rid, Some(&rdir), Some(&repo));
                let snap = w.clone();
                items.push(w);
                save_raw(&state, &items)?;
                (snap, None, auto_c, auto_ids)
            }
        };

        let open_owners = open_owner_ids(&items);
        let has_owner_wait = item_has_open_owner_wait(&snap, &open_owners);
        let target_repo_key = canonical_repo_key(&snap.repo);
        let mut same_repo_owners: Vec<(&WorkItem, bool, i64)> = items
            .iter()
            .filter(|w| is_owner_pending_item(w))
            .filter(|w| {
                target_repo_key.is_empty() || canonical_repo_key(&w.repo) == target_repo_key
            })
            .map(|w| {
                let has_bl = !owner_blocking_ids(&w.id, &items).is_empty();
                let ws = owner_waiting_secs(w, now_epoch);
                (w, has_bl, ws)
            })
            .collect();
        same_repo_owners.sort_by(|a, b| {
            b.1.cmp(&a.1)
                .then_with(|| b.2.cmp(&a.2))
                .then_with(|| a.0.id.cmp(&b.0.id))
        });
        let top_owners: Vec<(String, String)> = same_repo_owners
            .into_iter()
            .take(2)
            .map(|(w, _, _)| {
                let label = w
                    .owner
                    .as_ref()
                    .map(|o| o.ask.trim())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(w.title.as_str());
                (w.id.clone(), label.to_string())
            })
            .collect();
        (
            snap,
            run_only_rid,
            has_owner_wait,
            top_owners,
            auto_c,
            auto_ids,
        )
    };

    emit_work_updated(&state, &deferred_item);
    if !auto_attached_wake_on.is_empty() {
        let first_wid = auto_attached_ids
            .first()
            .map(String::as_str)
            .unwrap_or("Wxx");
        eprintln!(
            "提示：已从原因自动挂载提前唤醒（{}）；纯时间暂缓加 --time-only，纯等前置用 {cli} work wait {} --after-applied {}",
            auto_attached_wake_on.join(","),
            deferred_item.id,
            first_wid, cli = crate::common::cli_name()
        );
    }

    if deferred_item.owner.is_none()
        && !has_open_owner_wait
        && matches_owner_defer_keyword(&raw_reason)
    {
        if !open_repo_owners.is_empty() {
            let existing_hints: Vec<String> = open_repo_owners
                .iter()
                .map(|(qid, label)| {
                    format!(
                        "[{qid}] {} → {cli} work wait {} --wait-owner {qid}",
                        clip_chars(label, 24),
                        deferred_item.id, cli = crate::common::cli_name()
                    )
                })
                .collect();
            eprintln!(
                "提示：暂缓原因含所有者拍板语义；若在等所有者决定，优先关联既有项（{}），或新建：{cli} work ask nod \"<问题>\" --rec \"…\" --if-undecided \"…\" --cost \"…\" --blocks {}",
                existing_hints.join("；"),
                deferred_item.id, cli = crate::common::cli_name()
            );
        } else {
            eprintln!(
                "提示：暂缓原因含所有者拍板语义；若在等所有者决定，建议登记所有者案头以免遗忘：{cli} work ask nod \"<问题>\" --rec \"…\" --if-undecided \"…\" --cost \"…\" --blocks {}",
                deferred_item.id, cli = crate::common::cli_name()
            );
        }
    }

    if let Some(ref rid) = deferred_run_only {
        events::mark_runs_read(std::slice::from_ref(rid));
        crate::hook::record_action(
            "defer",
            std::slice::from_ref(rid),
            Some(&deferred_item.id),
            false,
        );
    } else {
        if !deferred_item.runs.is_empty() {
            events::mark_runs_read(&deferred_item.runs);
        }
        crate::hook::record_action("defer", &deferred_item.runs, Some(&deferred_item.id), false);
    }

    if json_mode {
        let mut out = deferred_item.to_json();
        if let Some(ref rid) = deferred_run_only {
            out["deferredRun"] = json!(rid);
            out["runOnly"] = json!(true);
        }
        println!("{out}");
    } else if let Some(ref rid) = deferred_run_only {
        let rdef = deferred_item.run_defers.get(rid);
        let until_str = rdef.map(|d| d.until.as_str()).unwrap_or("");
        let reason_str = rdef.map(|d| d.reason.as_str()).unwrap_or("");
        let wake_part = rdef
            .filter(|d| !d.wake_on.is_empty())
            .map(|d| format!(" · 提前唤醒：{}", d.wake_on.join(",")))
            .unwrap_or_default();
        println!(
            "已暂缓 run {} 的待合入提醒至 {}（原因：{}{wake_part}；工作项 [{}] 状态保持 {} 不变，整项暂缓请用 {cli} work defer {}）",
            rid,
            until_str,
            reason_str,
            deferred_item.id,
            deferred_item.state,
            deferred_item.id, cli = crate::common::cli_name()
        );
    } else {
        let wake_part = if !deferred_item.defer_wake_on.is_empty() {
            format!(" · 提前唤醒：{}", deferred_item.defer_wake_on.join(","))
        } else {
            String::new()
        };
        let kind_part = if deferred_item.defer_kind == "yield" {
            "（让路暂缓）"
        } else {
            ""
        };
        println!(
            "已暂缓 [{}] {} · deferred{kind_part} 至 {}（原因：{}{wake_part} · 卡片：{cli} work show {}）",
            deferred_item.id,
            deferred_item.title,
            deferred_item.defer_until,
            deferred_item.defer_reason,
            deferred_item.id, cli = crate::common::cli_name()
        );
    }
    Ok(0)
}

// ---------------------------------------------------------------------------
// CLI: `delegate work wake ...`
// ---------------------------------------------------------------------------

pub(super) fn wake_cmd(args: &[String]) -> Res<i32> {
    let mut target_raw: Option<String> = None;
    let mut wake_reason: Option<String> = None;
    let mut json_mode = crate::output::json_enabled();

    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = a
            .split_once('=')
            .map_or((a.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--reason" => {
                wake_reason = Some(match inline {
                    Some(v) => v.to_string(),
                    None => {
                        i += 1;
                        args.get(i)
                            .cloned()
                            .ok_or("argument --reason: expected one argument")?
                    }
                });
            }
            "--json" => json_mode = true,
            other if other.starts_with('-') => {
                return Err(unrecognized_arg(
                    a,
                    &["--reason", "--json"],
                    "delegate work wake <Wxx|Qxx|Dxxx|run> [--reason \"<text>\"] [--json]",
                ));
            }
            other => {
                if target_raw.is_none() {
                    target_raw = Some(other.to_string());
                } else {
                    return Err(format!("unexpected positional argument: {other}"));
                }
            }
        }
        i += 1;
    }

    let raw = target_raw
        .ok_or_else(|| format!("usage: {} work wake <Wxx|Qxx|Dxxx|run> [--reason \"<唤醒说明>\"] [--json]", crate::common::cli_name()))?;
    let wake_reason_clean = wake_reason
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let state = state_dir();
    fs::create_dir_all(&state).map_err(|e| e.to_string())?;
    let now_iso = iso();
    let now_epoch = epoch() as i64;
    let prefetch = prefetch_reconcile_for_state(&state, &[]);

    let (woken_item, all_items, was_woken, woken_run_only, prev_reason, outcome) = {
        let _guard = crate::locks::acquire_state(&state).map_err(|e| e.to_string())?;
        let mut items = load_raw(&state);
        let _ = migrate_legacy_locked(&state, &mut items);

        let (pos, target_rid) = if let Some(norm) = normalize_work_id(&raw) {
            let pos = items.iter().position(|w| w.id == norm).ok_or_else(|| {
                format!("work item '{norm}' not found (list with: {cli} work --all)", cli = crate::common::cli_name())
            })?;
            (pos, None)
        } else {
            let rdir = resolve_run_ref_checked(&raw, &state)?;
            let meta = json(rdir.join("meta.json"));
            let rid = events::run_id_for(&rdir, &meta);
            let pos = items
                .iter()
                .position(|w| w.state != "done" && w.matches_run(&rid))
                .or_else(|| items.iter().position(|w| w.matches_run(&rid)))
                .ok_or_else(|| format!("no work item found for run '{rid}'"))?;
            (pos, Some(rid))
        };

        if let Some(rid) = target_rid.as_ref().filter(|rid| {
            items[pos].run_defers.contains_key(*rid) && items[pos].state != "deferred"
        }) {
            let prev = items[pos]
                .run_defers
                .remove(rid)
                .map(|rd| rd.reason)
                .unwrap_or_default();
            items[pos].updated_at = now_iso.clone();
            let idle_scope = idle_scope_for_repos(&[items[pos].repo.as_str()]);
            let rec = reconcile_all_locked_scoped(
                &state,
                &mut items,
                None,
                Some(&prefetch),
                Some(&idle_scope),
            );
            save_raw(&state, &items)?;
            (
                items[pos].clone(),
                items,
                true,
                Some(rid.clone()),
                prev,
                Some(rec),
            )
        } else {
            let is_deferred = items[pos].state == "deferred"
                || !items[pos].defer_until.is_empty()
                || !items[pos].defer_reason.is_empty()
                || !items[pos].defer_wake_on.is_empty()
                || !items[pos].run_defers.is_empty();
            if !is_deferred {
                (items[pos].clone(), items, false, None, String::new(), None)
            } else {
                let prev = items[pos].defer_reason.clone();
                items[pos].clear_defer();
                items[pos].updated_at = now_iso.clone();
                let idle_scope = idle_scope_for_repos(&[items[pos].repo.as_str()]);
                let rec = reconcile_all_locked_scoped(
                    &state,
                    &mut items,
                    None,
                    Some(&prefetch),
                    Some(&idle_scope),
                );
                save_raw(&state, &items)?;
                (items[pos].clone(), items, true, None, prev, Some(rec))
            }
        }
    };

    if was_woken {
        emit_work_updated(&state, &woken_item);
        let mut payload = json!({
            "workId": woken_item.id,
            "name": woken_item.title,
            "trigger": "manual",
            "prevReason": prev_reason,
            "newState": woken_item.state,
        });
        if let Some(ref wr) = wake_reason_clean {
            payload["wakeReason"] = json!(wr);
        }
        if let Some(ref rid) = woken_run_only {
            payload["runOnly"] = json!(true);
            payload["wokenRun"] = json!(rid);
        }
        let ev_run = woken_run_only
            .as_deref()
            .or_else(|| woken_item.latest_run_id())
            .unwrap_or("");
        let _ = events::emit_in(&state, ev_run, &woken_item.repo, "work_woken", payload);

        if let Some(ref rec) = outcome {
            let _ = emit_reconcile_events_and_dispatch(&state, rec);
        }
        if let Some(ref rid) = woken_run_only {
            crate::hook::record_action(
                "wake",
                std::slice::from_ref(rid),
                Some(&woken_item.id),
                false,
            );
        } else {
            crate::hook::record_action("wake", &woken_item.runs, Some(&woken_item.id), false);
        }
    }

    let focus = focus_for_item(&woken_item, &all_items, &state, now_epoch);
    let next = next_action_for_at(&woken_item, &all_items, &state, now_epoch);

    if json_mode {
        let mut obj = woken_item.to_json();
        obj["woken"] = json!(was_woken);
        obj["focus"] = json!(focus);
        obj["next"] = json!(next);
        if let Some(ref rid) = woken_run_only {
            obj["wokenRun"] = json!(rid);
            obj["runOnly"] = json!(true);
        }
        println!("{obj}");
    } else if !was_woken {
        println!(
            "[{}] 当前未处于暂缓（状态：{} · 下一步：{}）",
            woken_item.id, woken_item.state, next
        );
    } else if let Some(ref rid) = woken_run_only {
        println!(
            "已唤醒 run {}（工作项 [{}] · {} · 下一步：{} · 卡片：{cli} work show {}）",
            rid, woken_item.id, woken_item.state, next, woken_item.id, cli = crate::common::cli_name()
        );
    } else {
        println!(
            "已唤醒 [{}] {} · {}（{} · 下一步：{} · 卡片：{cli} work show {}）",
            woken_item.id, woken_item.title, woken_item.state, focus, next, woken_item.id, cli = crate::common::cli_name()
        );
    }
    Ok(0)
}
