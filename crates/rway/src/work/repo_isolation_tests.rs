use super::*;
use crate::repo_scope::RepoScope;

fn mk_state(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rway-work-iso-{tag}-{}-{}",
        std::process::id(),
        now_ns()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn mk_item(id: &str, title: &str, repo: &str, ts: &str) -> WorkItem {
    WorkItem {
        id: id.into(),
        title: title.into(),
        repo: repo.into(),
        created_at: ts.into(),
        updated_at: ts.into(),
        state_since: ts.into(),
        ..Default::default()
    }
}

#[test]
fn unified_work_view_scopes_by_repo_and_counts_other_repos_open() {
    let state = mk_state("view");
    let now = 1_796_800_000i64;
    let iso_now = format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ");

    let mut w_cur = mk_item("W001", "edgefabric task", "/work/edgefabric", &iso_now);
    w_cur.state = "ready".into();

    let mut w_prefix = mk_item(
        "W002",
        "prefix sibling task",
        "/work/edgefabric-extra",
        &iso_now,
    );
    w_prefix.state = "ready".into();

    let mut w_other = mk_item("W003", "polygod task", "/work/polygod", &iso_now);
    w_other.state = "active".into();

    let mut w_other_done = mk_item("W004", "polygod done", "/work/polygod", &iso_now);
    w_other_done.state = "done".into();

    let mut w_empty = mk_item("W005", "legacy empty repo", "", &iso_now);
    w_empty.state = "ready".into();

    let items = vec![w_cur, w_prefix, w_other, w_other_done, w_empty];
    let model = crate::speed::load_or_refresh_eta_model_in(&state, now, true);
    let ctx = crate::eta::LiveContext::capture(&state, now, &[]);

    // 1. CurrentCanonical: exact match only; excludes prefix sibling, other repo, and empty repo.
    let scope_cur = RepoScope::CurrentCanonical("/work/edgefabric".into());
    let v_cur = build_unified_work_view(items.clone(), &state, now, &scope_cur, &model, &ctx, false);
    let ids_cur: Vec<&str> = v_cur.all_rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids_cur, vec!["W001"]);
    // W002 (ready) + W003 (active) + W005 (ready empty repo); W004 (done) excluded.
    assert_eq!(v_cur.other_repos_open, 3);

    // 2. All: keeps everything including empty repo; other_repos_open == 0.
    let v_all = build_unified_work_view(items.clone(), &state, now, &RepoScope::All, &model, &ctx, false);
    assert_eq!(v_all.all_rows.len(), 5);
    assert_eq!(v_all.other_repos_open, 0);

    // 3. Explicit short label: substring match on repo label.
    let scope_short = RepoScope::Explicit("edgefabric".into());
    let v_short =
        build_unified_work_view(items.clone(), &state, now, &scope_short, &model, &ctx, false);
    let ids_short: Vec<&str> = v_short.all_rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids_short, vec!["W001", "W002"]);
    assert_eq!(v_short.other_repos_open, 2); // W003 + W005

    // 4. Explicit path: exact canonical match (no prefix collision).
    let scope_path = RepoScope::Explicit("/work/edgefabric".into());
    let v_path = build_unified_work_view(items, &state, now, &scope_path, &model, &ctx, false);
    let ids_path: Vec<&str> = v_path.all_rows.iter().map(|r| r.id.as_str()).collect();
    assert_eq!(ids_path, vec!["W001"]);
    assert_eq!(v_path.other_repos_open, 3);

    let _ = fs::remove_dir_all(&state);
}

#[test]
fn reconcile_idle_wakes_respects_repo_scope_without_blocking_explicit_cross_repo_wait() {
    let state = mk_state("idle-scope");
    let now = 1_796_800_000i64;
    let old_iso = format_epoch(now - 3600, false, "%Y-%m-%dT%H:%M:%SZ");

    let mut w_closed = mk_item("W001", "closed in edgefabric", "/work/edgefabric", &old_iso);
    w_closed.state = "done".into();
    w_closed.closed_kind = "closed".into();

    // Yield item in edgefabric (should wake when scoped to edgefabric)
    let mut w_yield_same = mk_item("W002", "yield edgefabric", "/work/edgefabric", &old_iso);
    w_yield_same.state = "deferred".into();
    w_yield_same.defer_at = old_iso.clone();
    w_yield_same.defer_until = format_epoch(now + 3600, false, "%Y-%m-%dT%H:%M:%SZ");
    w_yield_same.defer_wake_on = vec!["idle".into()];

    // Yield item in polygod (MUST NOT wake when scoped to edgefabric)
    let mut w_yield_other = mk_item("W003", "yield polygod", "/work/polygod", &old_iso);
    w_yield_other.state = "deferred".into();
    w_yield_other.defer_at = old_iso.clone();
    w_yield_other.defer_until = format_epoch(now + 3600, false, "%Y-%m-%dT%H:%M:%SZ");
    w_yield_other.defer_wake_on = vec!["idle".into()];

    // Explicit cross-repo wait_on in polygod waiting on edgefabric's W001 (MUST STILL unlock!)
    let mut w_cross_wait = mk_item("W004", "cross wait polygod", "/work/polygod", &old_iso);
    w_cross_wait.state = "blocked".into();
    w_cross_wait.wait_on = vec!["work_closed:W001".into()];

    let mut items = vec![w_closed, w_yield_same, w_yield_other, w_cross_wait];
    let scope = vec!["/work/edgefabric".to_string()];
    let out = reconcile_all_locked_core(
        &state,
        &mut items,
        None,
        None,
        false,
        now,
        false,
        Some(&scope),
    );

    assert_eq!(items[1].state, "ready", "same-repo yield item should wake");
    assert_eq!(
        items[2].state, "deferred",
        "other-repo yield item must stay deferred under repo scope"
    );
    assert_eq!(
        items[3].state, "ready",
        "explicit cross-repo work_closed:W001 must still unlock"
    );
    assert!(out.unlocked_ready.iter().any(|w| w.id == "W004"));

    // Verify stdout hint filter: keeps same-repo W002 and explicit cross-repo W004, hides unrelated W003.
    let target_wids = vec!["W001".to_string()];
    assert!(should_show_reconcile_hint(&items[1], Some("idle"), &scope, &target_wids, &[]));
    assert!(!should_show_reconcile_hint(&items[2], Some("idle"), &scope, &target_wids, &[]));
    assert!(should_show_reconcile_hint(&items[3], None, &scope, &target_wids, &[]));

    let _ = fs::remove_dir_all(&state);
}
