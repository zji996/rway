//! Canonical repository root resolution and `RepoScope` filtering for CLI views.
//!
//! Pure-filesystem (<0.05ms, zero git subprocesses) resolution that maps linked
//! git worktrees back to their main repository root while preserving submodules
//! and returning `None` outside git repositories (never falling back to `cwd`).

use crate::common::*;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::path::{Path, PathBuf};

/// Resolve the canonical main repository root for `path` without spawning git.
///
/// - Regular repo (`.git` directory): returns canonical `top`.
/// - Linked worktree (`.git` file with `gitdir:` + `commondir` pointing to `<main>/.git`,
///   or fallback `/.git/worktrees/` prefix): returns canonical `<main>`.
/// - Git submodule (`.git` file pointing to `/.git/modules/<name>` with no `commondir`):
///   returns canonical `top`.
/// - Non-git directory: returns `None` (never falls back to `cwd`).
pub fn main_repo_root_fast(path: &Path) -> Option<PathBuf> {
    let top = git_top_fast(path)?;
    let dot_git = top.join(".git");
    if dot_git.is_dir() {
        return Some(top);
    }
    if dot_git.is_file() {
        let text = fs::read_to_string(&dot_git).ok()?;
        let raw = text
            .lines()
            .next()?
            .trim()
            .strip_prefix("gitdir:")?
            .trim();
        let git_dir = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            top.join(raw)
        };
        if let Ok(common_raw) = fs::read_to_string(git_dir.join("commondir")) {
            let trimmed = common_raw.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                let resolved = if p.is_absolute() { p } else { git_dir.join(p) };
                let common_dir = fs::canonicalize(&resolved).unwrap_or(resolved);
                if common_dir.file_name() == Some(OsStr::new(".git")) {
                    if let Some(parent) = common_dir.parent() {
                        return Some(
                            fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf()),
                        );
                    }
                }
            }
        }
        // Fallback for synthetic worktrees without a `commondir` file.
        let git_dir_norm = fs::canonicalize(&git_dir)
            .unwrap_or(git_dir)
            .to_string_lossy()
            .replace('\\', "/");
        if let Some((prefix, _)) = git_dir_norm.split_once("/.git/worktrees/") {
            if !prefix.is_empty() {
                let p = PathBuf::from(prefix);
                return Some(fs::canonicalize(&p).unwrap_or(p));
            }
        }
        // Submodule or other `.git` file without `commondir` / worktrees marker.
        return Some(top);
    }
    None
}

/// Canonical main repository key for the process `cwd`, or `None` outside git.
pub fn current_main_repo_key() -> Option<String> {
    let cwd = std::env::current_dir().ok()?;
    main_repo_root_fast(&cwd).map(|p| p.to_string_lossy().into_owned())
}

/// Normalize a repository path string to its canonical main repository key.
///
/// Strips `/.git/worktrees/...`, resolves linked worktrees and symlinks when
/// the path exists on disk, and trims trailing slashes for virtual paths.
pub fn canonical_repo_key(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let normalized = trimmed.replace('\\', "/");
    let candidate = match normalized.split_once("/.git/worktrees/") {
        Some((prefix, _)) if !prefix.is_empty() => prefix,
        _ => trimmed,
    };
    let p = Path::new(candidate);
    if p.exists() {
        if let Some(main) = main_repo_root_fast(p) {
            return main.to_string_lossy().into_owned();
        }
        if let Ok(canon) = fs::canonicalize(p) {
            return canon.to_string_lossy().into_owned();
        }
    }
    let stripped = candidate.trim_end_matches(['/', '\\']);
    if stripped.is_empty() && candidate.starts_with('/') {
        "/".to_string()
    } else {
        stripped.to_string()
    }
}

/// Extract canonical main repo key from a run's `meta.json` (zero subprocesses).
pub fn repo_key_from_meta(meta: &Value) -> String {
    for candidate in [
        s(&meta["worktree"], "source"),
        s(meta, "sourceBuildRoot"),
        s(meta, "top"),
        s(meta, "workdir"),
        s(meta, "repo"),
    ] {
        let key = canonical_repo_key(candidate);
        if !key.is_empty() {
            return key;
        }
    }
    String::new()
}

/// Collect effective canonical repository keys for a `WorkItem`.
///
/// Checks `w.repo` + `w.repos`, falling back to `w.auto_dispatch.{repo,cwd}`
/// when both are empty.
pub fn item_effective_repos(w: &crate::work::WorkItem) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let push_unique = |out: &mut Vec<String>, raw: &str| {
        let key = canonical_repo_key(raw);
        if !key.is_empty() && !out.contains(&key) {
            out.push(key);
        }
    };
    push_unique(&mut out, &w.repo);
    for r in &w.repos {
        push_unique(&mut out, r);
    }
    if out.is_empty() {
        if let Some(ref ad) = w.auto_dispatch {
            push_unique(&mut out, &ad.repo);
            if out.is_empty() {
                push_unique(&mut out, &ad.cwd);
            }
        }
    }
    out
}

/// Returns true if a `--repo` argument looks like a filesystem path rather than a short label.
pub fn is_path_like_repo_filter(raw: &str) -> bool {
    let t = raw.trim();
    t.contains('/') || t.contains('\\') || t == "." || t == ".." || Path::new(t).exists()
}

/// Three-state repository scope for CLI read views (`work`, `board --resume`, `status`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RepoScope {
    /// Machine-wide view (`--all-repos`, non-git `cwd`, TUI/snapshot/events).
    All,
    /// Default inside a git repository (or linked worktree): exact canonical match.
    CurrentCanonical(String),
    /// Explicit `--repo <VAL>`: exact canonical match for paths, case-insensitive substring for short labels.
    Explicit(String),
}

impl RepoScope {
    /// Resolve `RepoScope` from CLI `--repo` and `--all-repos` flags and current `cwd`.
    pub fn resolve(repo_flag: Option<&str>, all_repos: bool) -> Res<Self> {
        let rf = repo_flag.map(str::trim).filter(|s| !s.is_empty());
        if all_repos && rf.is_some() {
            return Err("--all-repos cannot be combined with --repo".into());
        }
        if all_repos {
            return Ok(Self::All);
        }
        if let Some(val) = rf {
            return Ok(Self::Explicit(val.to_string()));
        }
        Ok(match current_main_repo_key() {
            Some(key) => Self::CurrentCanonical(key),
            None => Self::All,
        })
    }

    pub fn is_all(&self) -> bool {
        matches!(self, Self::All)
    }

    /// Filter string suitable for `eta::estimate_work_dag_in`.
    pub fn dag_repo_filter(&self) -> Option<&str> {
        match self {
            Self::All => None,
            Self::CurrentCanonical(k) => Some(k.as_str()),
            Self::Explicit(v) => Some(v.as_str()),
        }
    }

    /// Current canonical repo path if this scope targets a single canonical repo.
    pub fn canonical_path(&self) -> Option<PathBuf> {
        match self {
            Self::CurrentCanonical(k) => Some(PathBuf::from(k)),
            Self::Explicit(v) if is_path_like_repo_filter(v) => {
                let k = canonical_repo_key(v);
                (!k.is_empty()).then(|| PathBuf::from(k))
            }
            _ => None,
        }
    }

    /// Match a single repository `(repo_path, repo_label)` against this scope.
    pub fn matches_repo(&self, repo_path: &str, repo_label: &str) -> bool {
        match self {
            Self::All => true,
            Self::CurrentCanonical(cur) => {
                let key = canonical_repo_key(repo_path);
                !key.is_empty() && key == *cur
            }
            Self::Explicit(val) => {
                if is_path_like_repo_filter(val) {
                    let target = canonical_repo_key(val);
                    let key = canonical_repo_key(repo_path);
                    !target.is_empty() && !key.is_empty() && key == target
                } else {
                    let vl = val.to_ascii_lowercase();
                    let lbl = if !repo_label.trim().is_empty() {
                        repo_label.trim().to_string()
                    } else {
                        crate::speed::short_repo_name(repo_path)
                    };
                    !lbl.is_empty() && lbl.to_ascii_lowercase().contains(&vl)
                }
            }
        }
    }

    /// Match a `WorkItem` against this scope (handling `w.repo`, `w.repos`, and `auto_dispatch`).
    /// Items with no repository at all are excluded under `CurrentCanonical` / `Explicit`
    /// and retained under `All`.
    pub fn matches_item(&self, w: &crate::work::WorkItem) -> bool {
        if self.is_all() {
            return true;
        }
        let repos = item_effective_repos(w);
        if repos.is_empty() {
            return false;
        }
        repos
            .iter()
            .any(|rp| self.matches_repo(rp, &crate::speed::short_repo_name(rp)))
    }

    /// Match a table row carrying primary `repo_path`, `extra_repos`, and display `repo_label`.
    pub fn matches_row_repos(
        &self,
        repo_path: &str,
        extra_repos: &[String],
        repo_label: &str,
    ) -> bool {
        if self.is_all() {
            return true;
        }
        if !repo_path.trim().is_empty() && self.matches_repo(repo_path, repo_label) {
            return true;
        }
        extra_repos
            .iter()
            .any(|rp| !rp.trim().is_empty() && self.matches_repo(rp, &crate::speed::short_repo_name(rp)))
    }
}

/// Resolve canonical repo key for a run discovered by `all_machine_runs_sorted_with_index`.
pub fn resolve_indexed_run_repo_key(repo_root: &Path, run_dir: &Path, idx: &Value) -> String {
    let raw_key = run_dir.to_string_lossy();
    let entry = idx["runs"].get(raw_key.as_ref()).or_else(|| {
        let canon = fs::canonicalize(run_dir)
            .unwrap_or_else(|_| run_dir.to_path_buf())
            .to_string_lossy()
            .into_owned();
        if canon == raw_key {
            None
        } else {
            idx["runs"].get(&canon)
        }
    });
    if let Some(entry) = entry {
        for cand in [
            s(&entry["meta"], "worktreeSource"),
            s(&entry["status"], "repo"),
            s(entry, "repo"),
        ] {
            let k = canonical_repo_key(cand);
            if !k.is_empty() {
                return k;
            }
        }
    }
    if std::env::var_os("DELEGATE_RUNS").is_some() || std::env::var_os("RWAY_RUNS").is_some() {
        let meta = json(run_dir.join("meta.json"));
        if meta.is_object() {
            let k = repo_key_from_meta(&meta);
            if !k.is_empty() {
                return k;
            }
        }
    }
    canonical_repo_key(&repo_root.to_string_lossy())
}

/// Filter `all_machine_runs_sorted_with_index` output by `RepoScope` for `rway status`,
/// returning `(in_scope_runs, out_of_scope_runs, repo_tag_by_run)`.
pub fn partition_status_runs(
    all_with_repos: Vec<(PathBuf, PathBuf)>,
    idx: &Value,
    scope: &RepoScope,
    cur_repo_key: &str,
) -> (Vec<PathBuf>, Vec<PathBuf>, HashMap<PathBuf, String>) {
    let mut in_scope = Vec::new();
    let mut out_of_scope = Vec::new();
    let mut repo_tag_by_run = HashMap::new();
    for (repo_root, run_dir) in all_with_repos {
        let repo_key = resolve_indexed_run_repo_key(&repo_root, &run_dir, idx);
        let label = crate::speed::short_repo_name(&repo_key);
        if !scope.matches_repo(&repo_key, &label) {
            out_of_scope.push(run_dir);
            continue;
        }
        if !cur_repo_key.is_empty() && repo_key != cur_repo_key && !label.is_empty() {
            repo_tag_by_run.insert(run_dir.clone(), label);
        }
        in_scope.push(run_dir);
    }
    (in_scope, out_of_scope, repo_tag_by_run)
}

/// Count out-of-scope open work items + out-of-scope unattached active/pending runs
/// for the silent footer count in `rway status` and `rway board --resume`.
pub fn count_other_repos_open(
    scope: &RepoScope,
    work_items: &[crate::work::WorkItem],
    out_of_scope_runs: &[PathBuf],
) -> usize {
    if scope.is_all() {
        return 0;
    }
    let mut linked_runs: HashSet<&str> = HashSet::new();
    let mut other_open_items = 0usize;
    for w in work_items {
        for r in &w.runs {
            linked_runs.insert(r.as_str());
        }
        if w.state != "done" && !scope.matches_item(w) {
            other_open_items += 1;
        }
    }
    let mut other_unattached_runs = 0usize;
    for run in out_of_scope_runs {
        let meta = json(run.join("meta.json"));
        let wid = s(&meta, "workId").trim();
        if !wid.is_empty() {
            continue;
        }
        let rid = crate::events::run_id_for(run, &meta);
        if linked_runs.contains(rid.as_str()) {
            continue;
        }
        let st = crate::runs::state(run);
        if crate::runs::active(&st) {
            other_unattached_runs += 1;
            continue;
        }
        if matches!(st.as_str(), "delivered" | "answered") {
            let applied = run.join(".applied").exists()
                || run.join(".applied-cleaned").exists()
                || !s(&meta, "appliedAt").trim().is_empty();
            let replied = !s(&meta, "repliedBy").trim().is_empty()
                || !s(&meta, "supersededBy").trim().is_empty();
            if !applied && !replied {
                let sum = json(run.join("summary.json"));
                let pending_files = crate::runs::chain_pending_apply_files(run, &meta, &sum, out_of_scope_runs);
                if pending_files > 0 || (b(&sum, "question") && s(&meta, "repliedAt").trim().is_empty()) {
                    other_unattached_runs += 1;
                }
            }
        }
    }
    other_open_items + other_unattached_runs
}

/// Extract `owner/repo` from common git remote URLs (`https://...`, `ssh://...`,
/// `git@host:owner/repo.git`, `alias:owner/repo.git`) with zero subprocesses.
pub fn parse_git_remote_owner_repo(raw_url: &str) -> Option<String> {
    let url = raw_url.trim();
    if url.is_empty() || url.contains(['\0', '\n', '\r']) {
        return None;
    }
    let path_part = if let Some(pos) = url.find("://") {
        let rest = &url[pos + 3..];
        let slash = rest.find('/')?;
        &rest[slash + 1..]
    } else if let Some((_, rhs)) = url.split_once(':') {
        // SCP-like syntax: git@host:owner/repo.git or forgejo-lan:owner/repo.git
        if url.starts_with('/') {
            return None;
        }
        rhs
    } else {
        return None;
    };
    let trimmed = path_part.trim().trim_end_matches('/');
    let without_git = trimmed.strip_suffix(".git").unwrap_or(trimmed);
    let segs: Vec<&str> = without_git
        .split('/')
        .filter(|s| !s.is_empty())
        .collect();
    if segs.len() < 2 {
        return None;
    }
    let owner = segs[segs.len() - 2];
    let repo = segs[segs.len() - 1];
    let valid_seg = |s: &str| {
        !s.is_empty()
            && s != "."
            && s != ".."
            && !s.chars().any(|c| c.is_whitespace() || c.is_control())
    };
    if valid_seg(owner) && valid_seg(repo) {
        Some(format!("{owner}/{repo}"))
    } else {
        None
    }
}

/// Resolve a git repository's `config` file path without spawning git.
fn git_config_path_fast(repo_root: &Path) -> Option<PathBuf> {
    let dot_git = repo_root.join(".git");
    if dot_git.is_dir() {
        return Some(dot_git.join("config"));
    }
    if dot_git.is_file() {
        let text = fs::read_to_string(&dot_git).ok()?;
        let raw = text
            .lines()
            .next()?
            .trim()
            .strip_prefix("gitdir:")?
            .trim();
        let git_dir = if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            repo_root.join(raw)
        };
        if let Ok(common_raw) = fs::read_to_string(git_dir.join("commondir")) {
            let trimmed = common_raw.trim();
            if !trimmed.is_empty() {
                let p = PathBuf::from(trimmed);
                let resolved = if p.is_absolute() { p } else { git_dir.join(p) };
                return Some(resolved.join("config"));
            }
        }
        return Some(git_dir.join("config"));
    }
    None
}

/// Human-readable repository identifier (zero subprocesses):
/// prefers `owner/repo` parsed from `[remote "origin"] url`, falling back to canonical repo short name.
pub fn repo_display_name_fast(canonical_repo_path: &str) -> String {
    let trimmed = canonical_repo_path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(cfg_path) = git_config_path_fast(Path::new(trimmed)) {
        if let Ok(text) = fs::read_to_string(&cfg_path) {
            let mut in_origin = false;
            for line in text.lines() {
                let t = line.trim();
                if t.starts_with('[') && t.ends_with(']') {
                    in_origin = t == "[remote \"origin\"]";
                    continue;
                }
                if in_origin {
                    if let Some((k, v)) = t.split_once('=') {
                        if k.trim().eq_ignore_ascii_case("url") {
                            if let Some(slug) = parse_git_remote_owner_repo(v) {
                                return slug;
                            }
                        }
                    }
                }
            }
        }
    }
    crate::speed::short_repo_name(trimmed)
}

/// Pure testable cross-repo write guard for `work add --repo` / `work wait --repo`.
pub fn check_cross_repo_work_write(cwd_main_repo: Option<&str>, target_repo: &str) -> Res<()> {
    let Some(cwd_raw) = cwd_main_repo.map(str::trim).filter(|s| !s.is_empty()) else {
        // Non-git directory (unbound multi-repo management) -> allow.
        return Ok(());
    };
    let cwd_key = canonical_repo_key(cwd_raw);
    let target_key = canonical_repo_key(target_repo);
    if cwd_key.is_empty() || target_key.is_empty() || cwd_key == target_key {
        return Ok(());
    }
    let src = repo_display_name_fast(&cwd_key);
    let dst = repo_display_name_fast(&target_key);
    Err(format!(
        "当前主控属于 {src}，未向 {dst} 写入工作表。跨仓建议可用 repoctl proposal create {dst} --title \"…\" --body-file -"
    ))
}

/// Enforce cross-repo hard guard for `work add --repo` and `work wait --repo` (P8).
pub fn guard_cross_repo_work_write(target_repo: &str) -> Res<()> {
    if crate::common::setting_opt("ALLOW_CROSS_REPO_WORK_WRITE")
        .is_some_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
    {
        return Ok(());
    }
    let cwd_main = current_main_repo_key();
    check_cross_repo_work_write(cwd_main.as_deref(), target_repo)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::work::{AutoDispatch, WorkItem};

    fn mk_temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "rway-repo-scope-{tag}-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn main_repo_root_fast_handles_main_worktree_symlink_submodule_and_non_git() {
        let root = mk_temp("roots");
        // 1. Regular git repo
        let main_repo = root.join("rway");
        fs::create_dir_all(main_repo.join(".git/worktrees/wt1")).unwrap();
        fs::create_dir_all(main_repo.join("sub/dir")).unwrap();
        let main_canon = fs::canonicalize(&main_repo).unwrap();
        assert_eq!(main_repo_root_fast(&main_repo), Some(main_canon.clone()));
        assert_eq!(
            main_repo_root_fast(&main_repo.join("sub/dir")),
            Some(main_canon.clone())
        );

        // 2. Linked worktree with commondir
        let wt1 = root.join("wt1");
        fs::create_dir_all(&wt1).unwrap();
        let wt1_gitdir = main_canon.join(".git/worktrees/wt1");
        fs::write(
            wt1.join(".git"),
            format!("gitdir: {}\n", wt1_gitdir.display()),
        )
        .unwrap();
        fs::write(wt1_gitdir.join("commondir"), "../..\n").unwrap();
        assert_eq!(main_repo_root_fast(&wt1), Some(main_canon.clone()));
        assert_eq!(
            canonical_repo_key(&wt1.to_string_lossy()),
            main_canon.to_string_lossy()
        );

        // 3. Synthetic worktree without commondir (gitdir contains /.git/worktrees/)
        let wt2 = root.join("wt2");
        fs::create_dir_all(&wt2).unwrap();
        let wt2_gitdir = main_canon.join(".git/worktrees/wt2");
        fs::create_dir_all(&wt2_gitdir).unwrap();
        fs::write(
            wt2.join(".git"),
            format!("gitdir: {}\n", wt2_gitdir.display()),
        )
        .unwrap();
        assert_eq!(main_repo_root_fast(&wt2), Some(main_canon.clone()));

        // 4. Symlink to main repo
        #[cfg(unix)]
        {
            let link = root.join("rway-link");
            std::os::unix::fs::symlink(&main_repo, &link).unwrap();
            assert_eq!(main_repo_root_fast(&link), Some(main_canon.clone()));
            assert_eq!(
                canonical_repo_key(&link.to_string_lossy()),
                main_canon.to_string_lossy()
            );
        }

        // 5. Git submodule (gitdir points to /.git/modules/<name>, no commondir)
        let submod = main_repo.join("vendor/sub");
        let submod_gitdir = main_canon.join(".git/modules/sub");
        fs::create_dir_all(&submod).unwrap();
        fs::create_dir_all(&submod_gitdir).unwrap();
        fs::write(
            submod.join(".git"),
            format!("gitdir: {}\n", submod_gitdir.display()),
        )
        .unwrap();
        let submod_canon = fs::canonicalize(&submod).unwrap();
        assert_eq!(main_repo_root_fast(&submod), Some(submod_canon));

        // 6. Non-git directory returns None (never falls back to cwd)
        let non_git = root.join("plain-dir");
        fs::create_dir_all(&non_git).unwrap();
        assert_eq!(main_repo_root_fast(&non_git), None);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn scope_prefix_collision_and_empty_repo_handling() {
        let scope = RepoScope::CurrentCanonical("/work/rway".to_string());
        assert!(scope.matches_repo("/work/rway", "rway"));
        assert!(scope.matches_repo("/work/rway/", "rway"));
        // Prefix-named sibling repo MUST NOT match
        assert!(!scope.matches_repo("/work/rway-tui", "rway-tui"));
        // Empty repo MUST NOT match in CurrentCanonical
        assert!(!scope.matches_repo("", ""));

        // All matches everything including empty repo
        assert!(RepoScope::All.matches_repo("", ""));
        assert!(RepoScope::All.matches_repo("/work/rway-tui", "rway-tui"));

        // Explicit short label matches case-insensitively
        let exp_short = RepoScope::Explicit("rway".to_string());
        assert!(exp_short.matches_repo("/work/rway", "rway"));
        assert!(exp_short.matches_repo("/work/rway-tui", "rway-tui"));

        // Explicit path matches canonically (no prefix collision)
        let exp_path = RepoScope::Explicit("/work/rway".to_string());
        assert!(exp_path.matches_repo("/work/rway", "rway"));
        assert!(!exp_path.matches_repo("/work/rway-tui", "rway-tui"));

        // --all-repos + --repo conflict
        let err = RepoScope::resolve(Some("rway"), true).unwrap_err();
        assert!(err.contains("--all-repos cannot be combined with --repo"));
    }

    #[test]
    fn item_effective_repos_falls_back_to_auto_dispatch_and_handles_empty() {
        let mut w = WorkItem {
            id: "W001".into(),
            title: "empty repo".into(),
            repo: String::new(),
            created_at: "2026-12-09T00:00:00Z".into(),
            ..Default::default()
        };
        assert!(item_effective_repos(&w).is_empty());
        let cur = RepoScope::CurrentCanonical("/work/rway".to_string());
        assert!(!cur.matches_item(&w));
        assert!(RepoScope::All.matches_item(&w));

        w.auto_dispatch = Some(AutoDispatch {
            prompt_file: String::new(),
            start_args: Vec::new(),
            cwd: "/work/rway".to_string(),
            repo: String::new(),
            runs_dir: String::new(),
            caller: String::new(),
            dispatched_run: String::new(),
        });
        assert_eq!(item_effective_repos(&w), vec!["/work/rway".to_string()]);
        assert!(cur.matches_item(&w));
    }

    #[test]
    fn parse_git_remote_owner_repo_and_cross_repo_write_guard() {
        assert_eq!(
            parse_git_remote_owner_repo("https://forgejo.example.com/zji996/rway.git").as_deref(),
            Some("zji996/rway")
        );
        assert_eq!(
            parse_git_remote_owner_repo("git@github.com:org/target-repo.git").as_deref(),
            Some("org/target-repo")
        );
        assert_eq!(
            parse_git_remote_owner_repo("forgejo-lan:zji996/aia-skills.git").as_deref(),
            Some("zji996/aia-skills")
        );
        assert_eq!(
            parse_git_remote_owner_repo("ssh://git@host:2222/team/app").as_deref(),
            Some("team/app")
        );
        assert_eq!(parse_git_remote_owner_repo("/local/bare/repo.git"), None);

        let dir = mk_temp("cross-guard");
        let repo_a = dir.join("repo-a");
        let repo_a_wt = dir.join("repo-a-wt");
        let repo_b = dir.join("repo-b");
        fs::create_dir_all(repo_a.join(".git/worktrees/wt1")).unwrap();
        fs::create_dir_all(&repo_a_wt).unwrap();
        fs::create_dir_all(repo_b.join(".git")).unwrap();
        fs::write(
            repo_a_wt.join(".git"),
            format!("gitdir: {}\n", repo_a.join(".git/worktrees/wt1").display()),
        )
        .unwrap();
        fs::write(repo_a.join(".git/worktrees/wt1/commondir"), "../..\n").unwrap();
        fs::write(
            repo_b.join(".git/config"),
            "[remote \"origin\"]\n\turl = forgejo-lan:zji996/target-b.git\n",
        )
        .unwrap();

        let a_str = repo_a.to_string_lossy().into_owned();
        let a_wt_str = repo_a_wt.to_string_lossy().into_owned();
        let b_str = repo_b.to_string_lossy().into_owned();

        // Unbound (non-git cwd) -> allowed
        assert!(check_cross_repo_work_write(None, &b_str).is_ok());

        // Same canonical main repo (including linked worktree) -> allowed
        assert!(check_cross_repo_work_write(Some(&a_str), &a_wt_str).is_ok());
        assert!(check_cross_repo_work_write(Some(&a_wt_str), &a_str).is_ok());

        // Different repo -> hard blocked with exact Astra verbatim message
        let err = check_cross_repo_work_write(Some(&a_str), &b_str).unwrap_err();
        assert_eq!(
            err,
            "当前主控属于 repo-a，未向 zji996/target-b 写入工作表。跨仓建议可用 repoctl proposal create zji996/target-b --title \"…\" --body-file -"
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
