use super::*;
use std::process::Command;

fn temp_goal_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "rway-goal-{tag}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn init_git_repo(dir: &Path) -> String {
    Command::new("git")
        .args(["init", "-q"])
        .current_dir(dir)
        .status()
        .unwrap();
    Command::new("git")
        .args(["config", "user.email", "test@example.com"])
        .current_dir(dir)
        .status()
        .unwrap();
    Command::new("git")
        .args(["config", "user.name", "Test"])
        .current_dir(dir)
        .status()
        .unwrap();
    fs::write(dir.join("README.md"), "init\n").unwrap();
    Command::new("git")
        .args(["add", "README.md"])
        .current_dir(dir)
        .status()
        .unwrap();
    Command::new("git")
        .args(["commit", "-q", "-m", "init"])
        .current_dir(dir)
        .status()
        .unwrap();
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

fn commit_change(dir: &Path, file: &str, content: &str, msg: &str) -> String {
    fs::write(dir.join(file), content).unwrap();
    Command::new("git")
        .args(["add", file])
        .current_dir(dir)
        .status()
        .unwrap();
    Command::new("git")
        .args(["commit", "-q", "-m", msg])
        .current_dir(dir)
        .status()
        .unwrap();
    let out = Command::new("git")
        .args(["rev-parse", "HEAD"])
        .current_dir(dir)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().to_string()
}

#[test]
fn goal_orthogonal_serialization_and_fill_exclusion() {
    let dir = temp_goal_dir("fill");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();

    let goal_item = WorkItem {
        id: "W100".into(),
        title: "3D gait convergence".into(),
        repo: dir.to_string_lossy().into_owned(),
        state: "ready".into(),
        class: "feat".into(),
        brief: "/tmp/brief.md".into(),
        auto_dispatch: Some(AutoDispatch {
            prompt_file: "/tmp/brief.md".into(),
            start_args: vec!["--worktree".into()],
            cwd: dir.to_string_lossy().into_owned(),
            repo: dir.to_string_lossy().into_owned(),
            runs_dir: String::new(),
            caller: String::new(),
            dispatched_run: String::new(),
        }),
        goal: Some(GoalSpec {
            target_probe: "python3 eval.py".into(),
            guard_probes: vec!["cargo test".into()],
            protect: vec!["eval.py".into()],
            status: "active".into(),
            ..Default::default()
        }),
        ..Default::default()
    };

    // Round-trip serialization preserves goal + orthogonal class and stays compact.
    let raw = goal_item.to_json();
    let parsed = WorkItem::from_value(&raw).unwrap();
    assert_eq!(parsed.class, "feat");
    assert_eq!(parsed.goal, goal_item.goal);
    assert!(raw["goal"].to_string().len() < 260);
    assert!(!parsed.is_unbriefed_unrun());
    assert!(!parsed.enters_verify_without_runs());

    // Goal parent items are excluded from automatic fill candidates.
    let items = vec![goal_item];
    let cands = select_fill_candidates(&state, &items, None, &HashSet::new());
    assert!(cands.is_empty(), "goal parent must not be auto-filled");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn goal_downstream_work_applied_waits_for_done_and_inherits_protect() {
    let dir = temp_goal_dir("downstream");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();

    let mut w_goal = WorkItem {
        id: "W200".into(),
        title: "TTS quality goal".into(),
        repo: dir.to_string_lossy().into_owned(),
        state: "ready".into(),
        applied: true, // Even if somehow flagged, goal must not unlock until done.
        goal: Some(GoalSpec {
            target_probe: "echo ok".into(),
            protect: vec!["scripts/probe.py".into(), "thresholds.json".into()],
            status: "active".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let w_child = WorkItem {
        id: "W201".into(),
        title: "Tune prosody".into(),
        repo: dir.to_string_lossy().into_owned(),
        state: "ready".into(),
        parent: "W200".into(),
        applied: true,
        ..Default::default()
    };
    let w_down = WorkItem {
        id: "W202".into(),
        title: "Downstream release".into(),
        repo: dir.to_string_lossy().into_owned(),
        state: "blocked".into(),
        wait_on: vec!["work_applied:W200".into()],
        ..Default::default()
    };

    save_raw(&state, &[w_goal.clone(), w_child.clone(), w_down.clone()]).unwrap();

    // Child inherits parent's protect paths.
    let inherited = inherited_goal_protect(&w_child, &state);
    assert_eq!(inherited, vec!["scripts/probe.py", "thresholds.json"]);
    assert_eq!(inherited_goal_protect_for_id("W201", &state), inherited);

    // Downstream waiting on `work_applied:W200` must NOT unlock while W200 is not `done`.
    let all = vec![w_goal.clone(), w_child.clone(), w_down.clone()];
    let ev_blocked = evaluate_condition_readonly("work_applied:W200", &w_down, &all, &state, 1000);
    assert!(!ev_blocked.satisfied, "goal must not unlock downstream before done");

    // Once W200 is `done` (not dropped), downstream unlocks.
    w_goal.state = "done".into();
    let all_done = vec![w_goal, w_child, w_down.clone()];
    let ev_done = evaluate_condition_readonly("work_applied:W200", &w_down, &all_done, &state, 1000);
    assert!(ev_done.satisfied);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn goal_probe_lifecycle_best_commit_guard_regression_stagnation_amend_and_show() {
    let dir = temp_goal_dir("lifecycle");
    let state = dir.join("state");
    let repo = dir.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let c0 = init_git_repo(&repo);

    // Target probe reads `score.json`, guard probe checks `guard_ok` file exists.
    let target_cmd = "cat score.json";
    let guard_cmd = "test -f guard_ok";
    fs::write(repo.join("guard_ok"), "ok\n").unwrap();
    fs::write(
        repo.join("score.json"),
        r#"{"passed":false,"primary":{"name":"g_score","value":0.60,"target":0.90,"dir":"max","min_delta":0.05},"submetrics":{"G1":0.7},"artifacts":[".local/r1.mp4"]}"#,
    )
    .unwrap();

    let w_goal = WorkItem {
        id: "W300".into(),
        title: "Gait target".into(),
        repo: repo.to_string_lossy().into_owned(),
        state: "ready".into(),
        goal: Some(GoalSpec {
            target_probe: target_cmd.into(),
            guard_probes: vec![guard_cmd.into()],
            protect: vec!["score.json".into()],
            status: "active".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    save_raw(&state, &[w_goal]).unwrap();

    // Round 1 (baseline): sets best_commit = c0, best_primary = 0.60, state = ready.
    let (item1, _) = run_probe_in_state(&state, "W300", "", "").unwrap();
    let g1 = item1.goal.as_ref().unwrap();
    assert_eq!(g1.round, 1);
    assert_eq!(g1.status, "active");
    assert_eq!(g1.best_commit, c0);
    assert_eq!(g1.best_primary, Some(0.60));
    assert_eq!(item1.state, "ready");

    // Round 2 (improvement >= min_delta): advances best_commit to c1.
    let c1 = commit_change(
        &repo,
        "score.json",
        r#"{"passed":false,"primary":{"name":"g_score","value":0.75,"target":0.90,"dir":"max","min_delta":0.05},"submetrics":{"G1":0.85},"artifacts":[".local/r2.mp4"]}"#,
        "r2",
    );
    let (item2, _) = run_probe_in_state(&state, "W300", "", "").unwrap();
    let g2 = item2.goal.as_ref().unwrap();
    assert_eq!(g2.round, 2);
    assert_eq!(g2.best_commit, c1);
    assert_eq!(g2.best_primary, Some(0.75));
    assert_eq!(g2.stagnant_rounds, 0);

    // Round 3 (guard regression): status = regressed, state = attention, best_commit stays c1!
    fs::remove_file(repo.join("guard_ok")).unwrap();
    let _c2 = commit_change(
        &repo,
        "score.json",
        r#"{"passed":false,"primary":{"name":"g_score","value":0.88,"target":0.90,"dir":"max","min_delta":0.05}}"#,
        "r3-regressed",
    );
    let (item3, _) = run_probe_in_state(&state, "W300", "调大权重导致护栏失败", "run-r3").unwrap();
    let g3 = item3.goal.as_ref().unwrap();
    assert_eq!(g3.round, 3);
    assert_eq!(g3.status, "regressed");
    assert_eq!(item3.state, "attention");
    assert_eq!(g3.best_commit, c1, "guard failure must not advance bestCommit");
    assert_eq!(g3.best_primary, Some(0.75));

    // Reconcile must preserve `attention` for regressed goal (not overwrite to `ready`).
    let mut loaded = load_raw(&state);
    reconcile_all_locked(&state, &mut loaded);
    assert_eq!(loaded[0].state, "attention");

    // Restore guard, then 3 consecutive rounds with delta < min_delta (0.76, 0.77, 0.78 vs best 0.75, min_delta 0.05) -> stagnant + attention!
    fs::write(repo.join("guard_ok"), "ok\n").unwrap();
    for v in ["0.76", "0.77", "0.78"] {
        fs::write(
            repo.join("score.json"),
            format!(r#"{{"passed":false,"primary":{{"name":"g_score","value":{v},"target":0.90,"dir":"max","min_delta":0.05}}}}"#),
        )
        .unwrap();
        let _ = run_probe_in_state(&state, "W300", "", "").unwrap();
    }
    let after_stag = load_raw(&state);
    let gs = after_stag[0].goal.as_ref().unwrap();
    assert_eq!(gs.stagnant_rounds, 3);
    assert_eq!(gs.status, "stagnant");
    assert_eq!(after_stag[0].state, "attention");

    // Amend contract appends audit record to work-probes/W300.jsonl.
    let (amended, audit) = amend_goal_in_state(
        &state,
        "W300",
        "新增护栏与保护路径",
        None,
        Some(vec![guard_cmd.into(), "true".into()]),
        Some(vec!["score.json".into(), "eval/".into()]),
    )
    .unwrap();
    assert_eq!(audit["kind"], "amend");
    assert_eq!(amended.goal.as_ref().unwrap().protect, vec!["eval/", "score.json"]);

    // `work show` renders contract, Baseline/Best/Latest, rejected hypotheses, artifacts, and amend audit.
    let card = render_card(&amended, std::slice::from_ref(&amended), &state, 2000);
    assert!(card.contains("不可变契约"), "card={card}");
    assert!(card.contains("Baseline"), "card={card}");
    assert!(card.contains("Best"), "card={card}");
    assert!(card.contains("Latest"), "card={card}");
    assert!(card.contains("已排除假设清单"), "card={card}");
    assert!(card.contains("run-r3"), "card={card}");
    assert!(card.contains("调大权重导致护栏失败"), "card={card}");
    assert!(card.contains(".local/r2.mp4"), "card={card}");
    assert!(card.contains("契约修订（1 次）"), "card={card}");

    // Probe passes with verify_on -> enters `verify`, without verify_on -> auto-closes to `done`.
    let _c_pass = commit_change(
        &repo,
        "score.json",
        r#"{"passed":true,"primary":{"name":"g_score","value":0.95,"target":0.90,"dir":"max","min_delta":0.05}}"#,
        "pass",
    );
    let (passed_item, _) = run_probe_in_state(&state, "W300", "", "").unwrap();
    assert_eq!(passed_item.goal.as_ref().unwrap().status, "passed");
    assert_eq!(passed_item.state, "done");

    // External probe log has 8 entries (7 probes + 1 amend), while work.jsonl stays compact.
    let records = read_probe_records(&state, "W300");
    assert_eq!(records.len(), 8);
    let work_raw = fs::read_to_string(work_path(&state)).unwrap();
    assert!(!work_raw.contains("调大权重导致护栏失败"), "probe notes must not bloat work.jsonl");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn goal_probe_non_json_exit_code_and_verify_on_and_min_direction() {
    let dir = temp_goal_dir("nonjson");
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();

    // Verify `dir = min` improvement math.
    let p_min = GoalPrimarySummary {
        name: "loss".into(),
        value: 0.20,
        target: 0.10,
        dir: "min".into(),
        min_delta: 0.10,
        noisy: false,
    };
    assert!(is_primary_improved(Some(0.30), &p_min));
    assert!(!is_primary_improved(Some(0.25), &p_min));

    // Non-JSON probe that exits 0 on a goal with `verify_on: ["human:看录屏"]` -> `verify`.
    let w_goal = WorkItem {
        id: "W301".into(),
        title: "Non-JSON probe goal".into(),
        repo: dir.to_string_lossy().into_owned(),
        state: "ready".into(),
        verify_on: vec!["human:看录屏".into()],
        goal: Some(GoalSpec {
            target_probe: "echo plain text ok".into(),
            status: "active".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    save_raw(&state, &[w_goal]).unwrap();

    let (item, rec) = run_probe_in_state(&state, "W301", "", "").unwrap();
    assert_eq!(rec["passed"], true);
    assert_eq!(item.goal.as_ref().unwrap().status, "passed");
    assert_eq!(item.state, "verify", "must wait in verify when verify_on is present");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn goal_probe_with_open_children_stays_active_until_children_close() {
    let dir = temp_goal_dir("open-children");
    let state = dir.join("state");
    let repo = dir.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let c0 = init_git_repo(&repo);
    fs::write(
        repo.join("score.json"),
        r#"{"passed":true,"primary":{"name":"pass_rate","value":1.0,"target":1.0,"dir":"max"}}"#,
    )
    .unwrap();

    let w_goal = WorkItem {
        id: "W400".into(),
        title: "Goal with business children".into(),
        repo: repo.to_string_lossy().into_owned(),
        state: "ready".into(),
        goal: Some(GoalSpec {
            target_probe: "cat score.json".into(),
            guard_probes: vec!["true".into()],
            status: "active".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    let w_open_ready = WorkItem {
        id: "W401".into(),
        title: "Open child ready".into(),
        repo: repo.to_string_lossy().into_owned(),
        parent: "W400".into(),
        state: "ready".into(),
        ..Default::default()
    };
    let w_open_verify = WorkItem {
        id: "W402".into(),
        title: "Open child verify".into(),
        repo: repo.to_string_lossy().into_owned(),
        parent: "W400".into(),
        state: "verify".into(),
        ..Default::default()
    };
    let w_done = WorkItem {
        id: "W403".into(),
        title: "Closed child".into(),
        repo: repo.to_string_lossy().into_owned(),
        parent: "W400".into(),
        state: "done".into(),
        ..Default::default()
    };
    let w_dropped = WorkItem {
        id: "W404".into(),
        title: "Dropped child".into(),
        repo: repo.to_string_lossy().into_owned(),
        parent: "W400".into(),
        state: "done".into(),
        closed_kind: "dropped".into(),
        ..Default::default()
    };
    save_raw(&state, &[w_goal, w_open_ready, w_open_verify, w_done, w_dropped]).unwrap();

    // 1) Probe passes while W401/W402 are still open -> records passed + best, stays `active`.
    let (item1, rec1) = run_probe_in_state(&state, "W400", "", "").unwrap();
    assert_eq!(rec1["passed"], true);
    assert_eq!(rec1["status"], "active");
    let open_ids: Vec<String> = rec1["openChildren"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_str().unwrap().to_string())
        .collect();
    assert_eq!(open_ids, vec!["W401", "W402"]);
    let g1 = item1.goal.as_ref().unwrap();
    assert_eq!(g1.round, 1);
    assert_eq!(g1.status, "active");
    assert_eq!(g1.best_primary, Some(1.0));
    assert_eq!(g1.best_commit, c0);
    assert_eq!(item1.state, "active", "must stay active while direct children are open");

    let notice = super::goal::format_open_children_probe_notice(&open_ids).unwrap();
    assert_eq!(
        notice,
        "探针通过，但仍有 2 张子卡未闭环（W401, W402），待子卡收口后再结项"
    );
    let many: Vec<String> = (1..=6).map(|n| format!("W50{n}")).collect();
    let notice_many = super::goal::format_open_children_probe_notice(&many).unwrap();
    assert_eq!(
        notice_many,
        "探针通过，但仍有 6 张子卡未闭环（W501, W502, W503, W504, W505 等），待子卡收口后再结项"
    );

    // Reconcile must keep W400 active (neither auto-close to done nor demote to ready).
    let mut loaded = load_raw(&state);
    reconcile_all_locked(&state, &mut loaded);
    let g_after_reconcile = loaded.iter().find(|w| w.id == "W400").unwrap();
    assert_eq!(g_after_reconcile.state, "active");

    // 2) Close W401 (done) and drop W402 (dropped), then run probe again -> auto-closes to `done`.
    for w in &mut loaded {
        if w.id == "W401" {
            w.state = "done".into();
        } else if w.id == "W402" {
            w.state = "done".into();
            w.closed_kind = "dropped".into();
        }
    }
    save_raw(&state, &loaded).unwrap();

    let (item2, rec2) = run_probe_in_state(&state, "W400", "", "").unwrap();
    assert_eq!(rec2["passed"], true);
    assert!(rec2.get("openChildren").is_none());
    assert_eq!(item2.goal.as_ref().unwrap().status, "passed");
    assert_eq!(item2.state, "done", "must auto-close once all direct children are closed/dropped");

    let _ = fs::remove_dir_all(&dir);
}
