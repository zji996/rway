use super::eval::*;
use super::format::*;
use super::scan::*;
use super::*;

pub(crate) fn work_deferred_runs_for_test(
    work_items: &[WorkItem],
    now: i64,
) -> (HashSet<String>, HashSet<String>) {
    work_deferred_runs(work_items, now)
}

pub(crate) fn evaluate_check_categories_for_test(
    state: &Path,
    cache: &Path,
    payload: &Value,
    cwd: &str,
    now: i64,
) -> Vec<(String, String, String)> {
    let out = evaluate_core(state, cache, payload, cwd, now, EvalMode::Check);
    out.items
        .into_iter()
        .map(|it| {
            (
                it.category.to_string(),
                it.target_id.clone(),
                it.format_block_reason(0, HookFormat::Claude),
            )
        })
        .collect()
}

#[test]
fn strip_reply_prefixes_handles_multibyte_names() {
    assert_eq!(strip_reply_prefixes("暂缓到期时间测试"), "暂缓到期时间测试");
    assert_eq!(strip_reply_prefixes("reply to reply to 青禾"), "青禾");
    assert_eq!(strip_reply_prefixes("Reply To eta-1"), "eta-1");
}

#[test]
fn shared_pending_classification_fixture_matches_hook_kernel() {
    let fixture_raw = include_str!("../../../../tests/fixtures/pending_classification.json");
    let doc: Value = serde_json::from_str(fixture_raw).expect("valid shared fixture json");
    let expected_count = doc["expectedPendingCount"].as_u64().unwrap() as usize;
    let mut expected_pending: Vec<String> = doc["expectedPendingRuns"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(Value::as_str)
        .map(str::to_string)
        .collect();
    expected_pending.sort();

    let runs: Vec<Value> = doc["runs"].as_array().unwrap().clone();
    let actual_pending = classify_pending_runs(&runs);
    assert_eq!(actual_pending.len(), expected_count);
    assert_eq!(actual_pending, expected_pending);
}

#[test]
fn clip_title_truncates_over_40_chars_with_ellipsis() {
    let exact_40 = "一".repeat(40);
    assert_eq!(clip_title(&exact_40, TITLE_MAX_CHARS), exact_40);

    let over_40 = "一".repeat(45);
    let clipped = clip_title(&over_40, TITLE_MAX_CHARS);
    assert_eq!(clipped, format!("{}…", "一".repeat(40)));
}

#[test]
fn entry_guards_bypass_colleagues_loops_and_non_no_tool_call_termination() {
    let empty = json!({});
    assert_eq!(
        check_entry_guards_with(&empty, HookFormat::Claude, |k| {
            (k == "PI_DELEGATE_ACTIVE").then(|| "1".into())
        }),
        Some("colleague")
    );
    assert_eq!(
        check_entry_guards_with(&empty, HookFormat::Agy, |k| {
            (k == "DELEGATE_AGENT").then(|| "aia".into())
        }),
        Some("colleague")
    );
    assert_eq!(
        check_entry_guards_with(&empty, HookFormat::Agy, |k| {
            (k == "DELEGATE_RUN_DIR").then(|| "/tmp/run".into())
        }),
        Some("colleague")
    );
    assert_eq!(
        check_entry_guards_with(
            &json!({"stop_hook_active": true}),
            HookFormat::Claude,
            |_| { None }
        ),
        Some("loop")
    );
    assert_eq!(
        check_entry_guards_with(
            &json!({"continuationActive": true}),
            HookFormat::Agy,
            |_| None
        ),
        Some("loop")
    );
    assert_eq!(
        check_entry_guards_with(
            &json!({"terminationReason": "USER_CANCELED"}),
            HookFormat::Agy,
            |_| None
        ),
        Some("termination")
    );
    assert_eq!(
        check_entry_guards_with(
            &json!({"terminationReason": "NO_TOOL_CALL"}),
            HookFormat::Agy,
            |_| None
        ),
        None
    );
}

#[test]
fn caller_resolution_priority_matches_spec() {
    let payload = json!({
        "session_id": "claude-payload",
        "conversationId": "agy-payload",
    });
    assert_eq!(
        resolve_caller_with(&payload, |k| match k {
            "DELEGATE_CALLER" => Some("explicit".into()),
            "CLAUDE_CODE_SESSION_ID" => Some("claude-env".into()),
            _ => None,
        }),
        ("explicit".into(), "DELEGATE_CALLER".into())
    );
    assert_eq!(
        resolve_caller_with(&payload, |k| {
            (k == "CLAUDE_CODE_SESSION_ID").then(|| "claude-env".into())
        }),
        ("claude-payload".into(), "CLAUDE_CODE_SESSION_ID".into())
    );
    assert_eq!(
        resolve_caller_with(&json!({"conversationId": "agy-payload"}), |k| {
            (k == "CLAUDE_CODE_SESSION_ID").then(|| "claude-env".into())
        }),
        ("agy-payload".into(), "ANTIGRAVITY_CONVERSATION_ID".into())
    );
    assert_eq!(
        resolve_caller_with(&json!({}), |k| match k {
            "ANTIGRAVITY_AGENT" => Some("1".into()),
            "ANTIGRAVITY_CONVERSATION_ID" => Some("agy-env".into()),
            "CLAUDE_CODE_SESSION_ID" => Some("claude-env".into()),
            _ => None,
        }),
        ("agy-env".into(), "ANTIGRAVITY_CONVERSATION_ID".into())
    );
}

#[test]
fn all_seven_verbatim_templates_and_agy_waiter_match_spec() {
    let make = |template: TemplateKind| PendingItem {
        priority_tier: 1,
        stall_score: 0,
        blocked_downstream: Vec::new(),
        wait_secs: 0,
        is_orphan: false,
        hook_kind: "test",
        category: "test",
        category_label: "测",
        target_id: "x".into(),
        display_name: "x".into(),
        repo_root: None,
        is_current: true,
        status_text: String::new(),
        work_id_for_cooldown: None,
        template,
    };

    let t1 = make(TemplateKind::UnreadDelivery {
        name: "feat-a".into(),
        run: "r1".into(),
    });
    assert_eq!(
        t1.format_block_reason(0, HookFormat::Claude),
        "feat-a 已交付待看。下一步：`rway card r1`"
    );
    assert_eq!(
        t1.format_block_reason(2, HookFormat::Claude),
        "feat-a 已交付待看。下一步：`rway card r1`（另有 2 件：`rway hook pending`）"
    );

    let t2 = make(TemplateKind::Question {
        name: "feat-q".into(),
        run: "r2".into(),
    });
    assert_eq!(
        t2.format_block_reason(1, HookFormat::Claude),
        "feat-q 在等你决定。下一步：`rway result r2`，再 `rway reply r2 \"<决定>\"`（另有 1 件：`rway hook pending`）"
    );

    let t3 = make(TemplateKind::Waiter {
        name: "job-1".into(),
        count: 3,
        any_current: true,
        run_ids: vec!["r3".into()],
        fastest_eta: None,
    });
    assert_eq!(
        t3.format_block_reason(0, HookFormat::Claude),
        "job-1 等 3 个委派在跑，没有挂等待。下一步：后台跑 `rway wait --any`"
    );
    assert_eq!(
        t3.format_block_reason(0, HookFormat::Agy),
        "job-1 等 3 个委派在跑，没有挂等待。下一步：run_command 设 WaitMsBeforeAsync=500 后台跑 `rway wait --any`"
    );
    assert_eq!(
        t3.format_block_reason(0, HookFormat::Codex),
        "job-1 等 3 个委派在跑，没有挂等待。下一步：前台分段跑 `rway wait --any --max 5m`"
    );
    let t3_eta = make(TemplateKind::Waiter {
        name: "job-1".into(),
        count: 3,
        any_current: true,
        run_ids: vec!["r3".into()],
        fastest_eta: Some("02:52 交付".into()),
    });
    assert_eq!(
        t3_eta.format_block_reason(0, HookFormat::Claude),
        "job-1 等 3 个委派在跑，没有挂等待。下一步：后台跑 `rway wait --any`（最快预计 02:52 交付）"
    );
    assert_eq!(
        t3_eta.format_block_reason(2, HookFormat::Claude),
        "job-1 等 3 个委派在跑，没有挂等待。下一步：后台跑 `rway wait --any`（最快预计 02:52 交付；另有 2 件：`rway hook pending`）"
    );

    let t4_plain = make(TemplateKind::Unmerged {
        name: "feat-u".into(),
        run: "r4".into(),
        reason: String::new(),
    });
    assert_eq!(
        t4_plain.format_block_reason(0, HookFormat::Claude),
        "feat-u 已交付未合入。下一步：`rway card r4`；合不了用 `rway work defer r4 --until 4h --reason \"…\"`"
    );

    let t4_reason = make(TemplateKind::Unmerged {
        name: "feat-u".into(),
        run: "r4".into(),
        reason: "预合并失败：generate".into(),
    });
    assert_eq!(
        t4_reason.format_block_reason(3, HookFormat::Claude),
        "feat-u 已交付未合入（预合并失败：generate）。下一步：`rway card r4`；合不了用 `rway work defer r4 --until 4h --reason \"…\"`（另有 3 件：`rway hook pending`）"
    );

    let t5 = make(TemplateKind::WorkReady {
        wid: "W012".into(),
        title: "实现增量索引".into(),
        hours: 9,
        brief: "docs/w012.md".into(),
    });
    assert_eq!(
        t5.format_block_reason(0, HookFormat::Claude),
        "[W012] 实现增量索引 就绪 9 小时没派。下一步：`rway start --work W012 --prompt-file docs/w012.md`"
    );

    let t6 = make(TemplateKind::WorkMissingBrief {
        wid: "W059".into(),
        title: "补测试说明".into(),
    });
    assert_eq!(
        t6.format_block_reason(0, HookFormat::Claude),
        "[W059] 补测试说明 没有任务说明。下一步：`rway work wait W059 --brief <文件>`（无需派活则 `rway work close W059 --evidence \"…\"`）"
    );

    let t7 = make(TemplateKind::WorkVerify {
        wid: "W054".into(),
        title: "真机验过".into(),
        wait_secs: 5 * 3600,
        blocked_downstream: Vec::new(),
        applied: false,
    });
    assert_eq!(
        t7.format_block_reason(0, HookFormat::Claude),
        "[W054] 真机验过 待闭环 5 小时。下一步：`rway work close W054 --evidence \"…\"`"
    );
}

#[test]
fn replied_question_with_result_read_is_not_pending() {
    let runs = vec![
        json!({
            "run": "scout-replied",
            "state": "answered",
            "mode": "read-only",
            "question": true,
            "resultReadAt": "2026-11-27T05:00:00Z",
            "repliedAt": "2026-11-27T05:00:01Z",
        }),
        json!({
            "run": "scout-unreplied",
            "state": "answered",
            "mode": "read-only",
            "question": true,
            "resultReadAt": "2026-11-27T05:00:00Z",
        }),
    ];
    assert_eq!(
        classify_pending_runs(&runs),
        vec!["scout-unreplied".to_string()]
    );
}

#[test]
fn entry_guards_allow_cursor_by_env_or_payload_and_unknown_hosts() {
    let empty = json!({});
    // Cursor via env only
    assert_eq!(
        check_entry_guards_with(&empty, HookFormat::Claude, |k| {
            (k == "CURSOR_VERSION").then(|| "0.50.0".into())
        }),
        Some("unsupported_host")
    );
    assert_eq!(
        check_entry_guards_with(&empty, HookFormat::Claude, |k| {
            (k == "CURSOR_PROJECT_DIR").then(|| "/tmp/p".into())
        }),
        Some("unsupported_host")
    );
    // Cursor via payload only (clean env)
    assert_eq!(
        check_entry_guards_with(
            &json!({"cursor_version": "0.50.0", "cwd": "/tmp/p"}),
            HookFormat::Claude,
            |_| None
        ),
        Some("unsupported_host")
    );
    assert_eq!(
        check_entry_guards_with(
            &json!({"workspace_roots": ["/tmp/p"], "conversation_id": "c-1"}),
            HookFormat::Claude,
            |_| None
        ),
        Some("unsupported_host")
    );
    // Unknown foreign host payload -> allowed
    assert_eq!(
        check_entry_guards_with(
            &json!({"cwd": "/tmp/p", "foreign_tool_version": "1.2"}),
            HookFormat::Claude,
            |_| None
        ),
        Some("unsupported_host")
    );
    // Codex payload resolves caller to CODEX_THREAD_ID and is NOT blocked by entry guard
    let codex_payload = json!({
        "cwd": "/tmp/p",
        "session_id": "01a22178-test",
        "turn_id": "turn-1",
        "stop_hook_active": false,
    });
    assert_eq!(
        check_entry_guards_with(&codex_payload, HookFormat::Codex, |_| None),
        None
    );
    assert_eq!(
        resolve_caller_with(&codex_payload, |_| None),
        ("01a22178-test".into(), "CODEX_THREAD_ID".into())
    );
}

#[test]
fn stranger_session_not_in_sessions_json_does_not_get_cross_session_scope() {
    let mut sessions = serde_json::Map::new();
    sessions.insert(
        "used-in-a".into(),
        json!({ "lastSeenAt": "2026-11-28T09:00:00Z", "repos": ["/repo/a"] }),
    );
    sessions.insert(
        "legacy-in-a".into(),
        json!({ "lastSeenAt": "2026-11-28T09:00:00Z", "cwd": "/repo/a/sub" }),
    );
    sessions.insert(
        "used-in-parent-non-git".into(),
        json!({ "lastSeenAt": "2026-11-28T09:00:00Z", "repos": ["/tmp/parent"] }),
    );
    assert!(!session_used_delegate_in_repo(
        "stranger",
        &sessions,
        "/repo/a",
        "/repo/a",
        &[],
        &[],
    ));
    assert!(session_used_delegate_in_repo(
        "used-in-a",
        &sessions,
        "/repo/a",
        "/repo/a",
        &[],
        &[],
    ));
    assert!(!session_used_delegate_in_repo(
        "used-in-a",
        &sessions,
        "/repo/b",
        "/repo/b",
        &[],
        &[],
    ));
    assert!(session_used_delegate_in_repo(
        "legacy-in-a",
        &sessions,
        "/repo/a",
        "/repo/a",
        &[],
        &[],
    ));
    // Ancestor non-git dir (e.g. $HOME or /tmp/parent) must NOT penetrate child git repos.
    assert!(!session_used_delegate_in_repo(
        "used-in-parent-non-git",
        &sessions,
        "/tmp/parent/repo-b",
        "/tmp/parent/repo-b",
        &[],
        &[],
    ));
    // When outside any git repo, non-git subdir fallback still matches.
    assert!(session_used_delegate_in_repo(
        "used-in-parent-non-git",
        &sessions,
        "",
        "/tmp/parent/sub",
        &[],
        &[],
    ));
}

#[test]
fn owner_drop_blocks_without_gc_worker_upgrades_to_tier2_and_clears_on_ack_or_cursor() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-hook-owner-drop-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo = dir.join("demo-repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(repo.join("tmp")).unwrap();
    write_json(repo.join(".delegate.json"), &json!({"ownerDrop": ["tmp/"]})).unwrap();

    let repo_canon = fs::canonicalize(&repo).unwrap();
    let repo_str = repo_canon.to_string_lossy().into_owned();

    // Write Q01 (deferred) and W001 (blocked on owner:Q01) to work.jsonl
    let q1 = WorkItem {
        id: "Q01".into(),
        title: "建 Acme OAuth App".into(),
        repo: repo_str.clone(),
        state: "deferred".into(),
        defer_until: "2099-01-01T00:00:00Z".into(),
        owner: Some(work::OwnerInfo {
            kind: "act".into(),
            ask: "请把 Acme OAuth 凭据放到交接目录".into(),
            recommendation: "建议完成".into(),
            if_undecided: "阻塞".into(),
            cost: "5m".into(),
            ..Default::default()
        }),
        created_at: "2026-11-28T00:00:00Z".into(),
        updated_at: "2026-11-28T00:00:00Z".into(),
        state_since: "2026-11-28T00:00:00Z".into(),
        ..Default::default()
    };
    let w1 = WorkItem {
        id: "W001".into(),
        title: "接入 Acme OAuth".into(),
        repo: repo_str.clone(),
        state: "blocked".into(),
        wait_on: vec!["owner:Q01".into()],
        created_at: "2026-11-28T00:00:00Z".into(),
        updated_at: "2026-11-28T00:00:00Z".into(),
        state_since: "2026-11-28T00:00:00Z".into(),
        ..Default::default()
    };
    let work_lines = format!("{}\n{}\n", q1.to_json(), w1.to_json());
    fs::write(state.join("work.jsonl"), work_lines).unwrap();

    // Initialize silent baseline (as happens on first write command)
    let mut items = vec![q1.clone(), w1.clone()];
    let _ = crate::owner_drop::sync_locked(&state, &mut items, Some(&repo_canon));

    let now = epoch() as i64;
    let known_caller = "known-controller-session";
    let nongit_caller = "known-nongit-session";
    let non_git_dir = dir.join("non-git-cwd");
    fs::create_dir_all(&non_git_dir).unwrap();
    let non_git_str = non_git_dir.to_string_lossy().into_owned();
    write_json(
        state.join("sessions.json"),
        &json!({
            known_caller: {
                "lastSeenAt": format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ"),
                "repos": [repo_str],
            },
            nongit_caller: {
                "lastSeenAt": format_epoch(now, false, "%Y-%m-%dT%H:%M:%SZ"),
                "cwd": non_git_str,
            }
        }),
    )
    .unwrap();
    let payload = json!({"cwd": repo_str, "session_id": known_caller});

    // No new files yet -> hook_check produces 0 items
    let out0 = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(out0.items.is_empty());

    // Drop a 0 B empty file matching Q01 WITHOUT running _gc-worker!
    fs::create_dir_all(repo_canon.join("tmp/secret")).unwrap();
    fs::write(repo_canon.join("tmp/secret/acme-oauth"), "").unwrap();

    let out1 = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert_eq!(out1.items.len(), 1);
    let top = &out1.items[0];
    assert_eq!(top.priority_tier, 2, "blocking Q01 drop must upgrade to Tier 2");
    assert_eq!(top.blocked_downstream, vec!["W001"]);
    let msg = top.format_block_reason(0, HookFormat::Claude);
    assert!(msg.contains("tmp/secret/acme-oauth"), "got: {msg}");
    assert!(msg.contains("0 B 空文件"), "got: {msg}");
    assert!(msg.contains("可能对应 [Q01]"), "got: {msg}");
    assert!(msg.contains("rway work close Q01"), "got: {msg}");
    assert!(msg.contains("rway work ack-drop tmp/secret/acme-oauth"), "got: {msg}");

    // Persist event so `seenSeq > 0`, then verify `events --since` cursor clears it for caller
    let sync_res = crate::owner_drop::sync_locked(&state, &mut items, Some(&repo_canon));
    assert_eq!(sync_res.new_events, 1);
    let seen_state = crate::owner_drop::SeenState::load(&state);
    let seen_seq = seen_state.repos[&repo_str].files["tmp/secret/acme-oauth"].seen_seq;
    assert!(seen_seq > 0);
    write_json(
        state.join("cursors.json"),
        &json!({"callers": {known_caller: {"seq": seen_seq}}}),
    )
    .unwrap();
    let out_read = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        out_read.items.is_empty(),
        "cursor past seenSeq must treat drop as read"
    );

    // Reset cursor, then verify stranger session (never used delegate in this repo) is NOT blocked!
    write_json(
        state.join("cursors.json"),
        &json!({"callers": {known_caller: {"seq": 0}}}),
    )
    .unwrap();
    let stranger_payload = json!({
        "cwd": repo_str,
        "session_id": "stranger-session-never-used-delegate",
    });
    let out_stranger =
        evaluate_core(&state, &cache, &stranger_payload, &repo_str, now, EvalMode::Check);
    assert!(
        out_stranger.items.is_empty(),
        "stranger session must not be blocked by OwnerDrop, got: {:?}",
        out_stranger.items
    );

    // Verify running from a non-git directory marks `is_current = false`, adds `【repo】` prefix,
    // and appends `--repo <dir>` to `ack-drop` so the command is executable (both Check & Pending).
    let non_git_payload = json!({"cwd": non_git_str, "session_id": nongit_caller});
    for mode in [EvalMode::Check, EvalMode::Pending] {
        let out_nongit =
            evaluate_core(&state, &cache, &non_git_payload, &non_git_str, now, mode);
        assert_eq!(out_nongit.items.len(), 1);
        let ng_top = &out_nongit.items[0];
        assert!(
            !ng_top.is_current,
            "non-git cwd must not treat repo drop as current"
        );
        let ng_msg = ng_top.format_block_reason(0, HookFormat::Claude);
        assert!(
            ng_msg.contains("【demo-repo】"),
            "missing repo prefix: {ng_msg}"
        );
        assert!(
            ng_msg.contains("--repo "),
            "non-git cwd ack-drop command must include --repo: {ng_msg}"
        );
    }

    // Ack via work close Q01 helper -> clears completely
    let acked = crate::owner_drop::ack_matched_for_work_locked(&state, &q1);
    assert_eq!(acked, 1);
    let out_acked = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(out_acked.items.is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stop_hook_suppresses_claimed_items_and_adopted_scouts_until_expiry() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-hook-claim-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo = dir.join("demo-repo");
    let runs_dir = repo.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&runs_dir).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();

    let now = iso_epoch("2026-11-29T05:00:00Z").unwrap();
    let caller = "claude:claim-test-session";
    let repo_str = repo.to_string_lossy().into_owned();

    // 1) Delivered write run (normally nags Stop hook as unmerged), claimed by controller.
    let r1_id = "20261129-120000-claimed-write";
    let r1 = runs_dir.join(r1_id);
    fs::create_dir_all(&r1).unwrap();
    write_json(
        r1.join("meta.json"),
        &json!({
            "run": r1_id,
            "name": "claimed-write",
            "mode": "write",
            "caller": caller,
            "workdir": repo_str,
            "startedAt": "2026-11-29T03:00:00Z",
        }),
    )
    .unwrap();
    write_json(
        r1.join("summary.json"),
        &json!({
            "state": "delivered",
            "finishedAt": "2026-11-29T04:00:00Z",
            "files": ["src/lib.rs"],
            "changes": {"files": 1, "added": 10, "deleted": 0},
        }),
    )
    .unwrap();
    fs::write(r1.join("exit_code"), "0\n").unwrap();

    // 2) Adopted scout run with question:true in summary.json (must NEVER nag Stop hook).
    let rs_id = "20261129-062918-探路-adopted";
    let rs = runs_dir.join(rs_id);
    fs::create_dir_all(&rs).unwrap();
    write_json(
        rs.join("meta.json"),
        &json!({
            "run": rs_id,
            "name": "探路-adopted",
            "mode": "read-only",
            "caller": caller,
            "workdir": repo_str,
            "startedAt": "2026-11-29T02:00:00Z",
            "scoutAdoptedBy": "20261129-062918-writer",
        }),
    )
    .unwrap();
    write_json(
        rs.join("summary.json"),
        &json!({
            "state": "answered",
            "question": true,
            "finishedAt": "2026-11-29T02:10:00Z",
        }),
    )
    .unwrap();
    fs::write(rs.join("exit_code"), "0\n").unwrap();

    // Write work.jsonl with active claim on r1 (until 07:00Z > 05:00Z) and claimed stale verify W002.
    let w1 = json!({
        "id": "W001",
        "title": "claimed-write",
        "repo": repo_str,
        "state": "attention",
        "runs": [r1_id],
        "claimNote": "在工作树跑真机评测",
        "claimAt": "2026-11-29T04:50:00Z",
        "claimUntil": "2026-11-29T07:00:00Z",
        "caller": caller,
        "createdAt": "2026-11-29T03:00:00Z",
        "updatedAt": "2026-11-29T04:50:00Z",
        "stateSince": "2026-11-29T04:00:00Z",
    });
    let w2 = json!({
        "id": "W002",
        "title": "claimed-verify",
        "repo": repo_str,
        "state": "verify",
        "needsVerify": true,
        "claimNote": "人工核对中",
        "claimAt": "2026-11-29T04:40:00Z",
        "claimUntil": "2026-11-29T07:00:00Z",
        "caller": caller,
        "createdAt": "2026-11-28T12:00:00Z",
        "updatedAt": "2026-11-29T04:40:00Z",
        "stateSince": "2026-11-28T12:00:00Z",
    });
    fs::write(state.join("work.jsonl"), format!("{w1}\n{w2}\n")).unwrap();
    write_json(
        state.join("repos.json"),
        &json!([{ "path": repo_str, "runsDir": runs_dir }]),
    )
    .unwrap();

    let payload = json!({"cwd": repo_str, "session_id": caller});
    let out_claimed = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        out_claimed.items.is_empty(),
        "Stop hook must not nag on claimed run/work or adopted scout: {:?}",
        out_claimed.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
    );
    assert_eq!(out_claimed.claimed_items.len(), 2);
    assert!(out_claimed.claimed_items[0].label.contains("主控处理中：在工作树跑真机评测（已 10 分钟）"));

    // After claim expires (now + 3h), Stop hook immediately reminds again!
    let later = now + 3 * 3600;
    let out_expired = evaluate_core(&state, &cache, &payload, &repo_str, later, EvalMode::Check);
    assert!(
        out_expired.items.iter().any(|i| i.target_id == r1_id),
        "expired claim must re-surface in Stop hook: {:?}",
        out_expired.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
    );
    assert!(
        !out_expired.items.iter().any(|i| i.target_id == rs_id),
        "adopted scout must stay silent even later"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn deferred_question_run_is_suppressed_by_stop_hook_until_expiry() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-hook-defer-q-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&dir);
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo = dir.join("repo");
    let runs_dir = repo.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&runs_dir).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    let repo_str = repo.to_string_lossy().into_owned();
    let caller = "claude:sess-defer-q-1";
    let now = iso_epoch("2026-11-29T05:00:00Z").unwrap();

    let rq_id = "20261129-132456-cleanup-scout-crates-control-plane";
    let rq = runs_dir.join(rq_id);
    fs::create_dir_all(&rq).unwrap();
    write_json(
        rq.join("meta.json"),
        &json!({
            "run": rq_id,
            "name": "cleanup-scout-crates-control-plane",
            "mode": "read-only",
            "caller": caller,
            "workdir": repo_str,
            "startedAt": "2026-11-29T04:00:00Z",
        }),
    )
    .unwrap();
    write_json(
        rq.join("summary.json"),
        &json!({
            "state": "answered",
            "question": true,
            "finishedAt": "2026-11-29T04:10:00Z",
        }),
    )
    .unwrap();
    fs::write(rq.join("exit_code"), "0\n").unwrap();

    let payload = json!({"cwd": repo_str, "session_id": caller});
    // Baseline without defer: Stop hook MUST report Tier 1 question for rq_id.
    let out_before = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        out_before.items.iter().any(|i| i.target_id == rq_id && i.category == "question"),
        "baseline question run must surface in Stop hook: {:?}",
        out_before.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
    );

    // Work item W280 defers the question run until 07:00Z (> now 05:00Z).
    let w280 = json!({
        "id": "W280",
        "title": "cleanup-scout-crates-control-plane",
        "repo": repo_str,
        "state": "deferred",
        "runs": [rq_id],
        "deferReason": "误判提问，已记录",
        "deferUntil": "2026-11-29T07:00:00Z",
        "caller": caller,
        "createdAt": "2026-11-29T04:15:00Z",
        "updatedAt": "2026-11-29T04:15:00Z",
        "stateSince": "2026-11-29T04:15:00Z",
    });
    fs::write(state.join("work.jsonl"), format!("{w280}\n")).unwrap();

    let out_deferred = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        out_deferred.items.is_empty(),
        "deferred question run must NOT nag Stop hook: {:?}",
        out_deferred.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
    );

    // Once defer expires (now + 3h), it re-surfaces in Stop hook.
    let later = now + 3 * 3600;
    let out_expired = evaluate_core(&state, &cache, &payload, &repo_str, later, EvalMode::Check);
    assert!(
        out_expired.items.iter().any(|i| i.target_id == rq_id && i.category == "question"),
        "expired deferred question must re-surface: {:?}",
        out_expired.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn applied_verify_conflict_and_event_cursor_precision() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-hook-w307-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo = dir.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    let repo_str = repo.to_string_lossy().into_owned();
    let caller = "claude:sess-w307";
    let now = iso_epoch("2026-11-30T10:00:00Z").unwrap();

    // Seed 5 old unrelated events (seq 1..5), a stale `work_ready` for applied W292 (seq 6),
    // and a genuinely ready `work_ready` for W308 (seq 7). Caller cursor stays at 0!
    let mut ev_lines = Vec::new();
    for seq in 1..=5u64 {
        ev_lines.push(
            json!({
                "seq": seq,
                "at": "2026-11-29T00:00:00Z",
                "run": format!("20261129-00000{seq}-old-unrelated"),
                "repo": repo_str,
                "kind": "applied",
                "payload": {"name": "old-unrelated"},
            })
            .to_string(),
        );
    }
    ev_lines.push(
        json!({
            "seq": 6,
            "at": "2026-11-30T04:00:00Z",
            "run": "",
            "repo": repo_str,
            "kind": "work_ready",
            "payload": {"workId": "W292", "name": "已合入待结项工作"},
        })
        .to_string(),
    );
    ev_lines.push(
        json!({
            "seq": 7,
            "at": "2026-11-30T09:55:00Z",
            "run": "",
            "repo": repo_str,
            "kind": "work_ready",
            "payload": {"workId": "W308", "name": "真正就绪工作"},
        })
        .to_string(),
    );
    fs::write(state.join("events.jsonl"), format!("{}\n", ev_lines.join("\n"))).unwrap();
    write_json(
        state.join("cursors.json"),
        &json!({"callers": {caller: {"seq": 0}}}),
    )
    .unwrap();

    let w292 = json!({
        "id": "W292",
        "title": "已合入待结项工作",
        "repo": repo_str,
        "state": "ready",
        "applied": true,
        "cleaned": true,
        "caller": caller,
        "createdAt": "2026-11-30T04:00:00Z",
        "updatedAt": "2026-11-30T04:00:00Z",
        "stateSince": "2026-11-30T04:00:00Z",
    });
    let w308 = json!({
        "id": "W308",
        "title": "真正就绪工作",
        "repo": repo_str,
        "state": "ready",
        "brief": "docs/w308.md",
        "caller": caller,
        "createdAt": "2026-11-30T09:50:00Z",
        "updatedAt": "2026-11-30T09:50:00Z",
        "stateSince": "2026-11-30T09:55:00Z",
    });
    let w305 = json!({
        "id": "W305",
        "title": "冲突待解项",
        "repo": repo_str,
        "state": "attention",
        "runs": ["20261130-090000-w305-run"],
        "applyConflicts": ["shared.txt"],
        "caller": caller,
        "createdAt": "2026-11-30T09:00:00Z",
        "updatedAt": "2026-11-30T09:10:00Z",
        "stateSince": "2026-11-30T09:10:00Z",
    });
    fs::write(
        state.join("work.jsonl"),
        format!("{w292}\n{w308}\n{w305}\n"),
    )
    .unwrap();

    let payload = json!({"cwd": repo_str, "session_id": caller});
    let out = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Pending);

    // W292's stale `work_ready` event (seq 6) MUST be suppressed; W292 surfaces as `已合入待结项`!
    assert!(
        !out.items.iter().any(|i| i.category == "unread_event" && i.target_id == "W292"),
        "applied W292 must never surface as work_ready unread_event"
    );
    let w292_item = out
        .items
        .iter()
        .find(|i| i.target_id == "W292")
        .expect("aged applied W292 must surface in verify");
    let w292_msg = w292_item.format_block_reason(0, HookFormat::Claude);
    assert!(w292_msg.contains("已合入待结项"), "got: {w292_msg}");
    assert!(
        w292_msg.contains("rway work close W292 --evidence"),
        "got: {w292_msg}"
    );
    assert!(!w292_msg.contains("rway start") && !w292_msg.contains("delegate start"), "got: {w292_msg}");

    // W308's `work_ready` event (seq 7) MUST point cursor to `seq - 1 = 6`, NOT old `0`!
    let w308_ev = out
        .items
        .iter()
        .find(|i| i.category == "unread_event" && i.target_id == "W308")
        .expect("W308 work_ready event must surface");
    let w308_msg = w308_ev.format_block_reason(0, HookFormat::Claude);
    assert!(
        w308_msg.contains("rway events --since 6"),
        "cursor must point to seq-1=6, not old cursor 0: {w308_msg}"
    );

    // W305's apply conflict MUST surface with `合入中（有冲突）`, `work close`, and `reply --sync=agent`!
    let w305_item = out
        .items
        .iter()
        .find(|i| i.target_id == "W305" && i.category == "work_apply_conflict")
        .expect("W305 conflict item must surface");
    let w305_msg = w305_item.format_block_reason(0, HookFormat::Claude);
    assert!(w305_msg.contains("合入中（有冲突）"), "got: {w305_msg}");
    assert!(
        w305_msg.contains("rway work close W305 --evidence"),
        "got: {w305_msg}"
    );
    assert!(
        w305_msg.contains("rway reply 20261130-090000-w305-run --sync=agent"),
        "got: {w305_msg}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn new_caller_does_not_fallback_to_stale_default_cursor_while_keeping_own_and_recent_events() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-hook-new-caller-cursor-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo = dir.join("repo");
    let runs_dir = repo.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&runs_dir).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    let repo_canon = fs::canonicalize(&repo).unwrap();
    let repo_str = repo_canon.to_string_lossy().into_owned();

    let now = iso_epoch("2026-11-30T10:00:00Z").unwrap();
    let week_ago = format_epoch(now - 7 * 86_400, false, "%Y-%m-%dT%H:%M:%SZ");
    let two_min_ago = format_epoch(now - 120, false, "%Y-%m-%dT%H:%M:%SZ");
    let seven_hours_ago = format_epoch(now - 7 * 3600, false, "%Y-%m-%dT%H:%M:%SZ");

    let new_agy = "agy-brand-new-conv";
    let prev_claude = "claude-prev-session";
    let dead_claude = "claude-dead-7h";

    // Build 1200 historical events:
    // - seq 28 (7 days ago): unresolved `work_ready` for W010 (ancient history!)
    // - seq 29..1198 (7 days ago): filler applied events
    // - seq 1199 (2 min ago): fresh `work_ready` for W900
    let mut ev_lines = Vec::new();
    ev_lines.push(
        json!({
            "seq": 28,
            "at": week_ago,
            "run": "",
            "repo": repo_str,
            "kind": "work_ready",
            "payload": {"workId": "W010", "name": "一周前的旧工作项"},
        })
        .to_string(),
    );
    for seq in 29..=1198u64 {
        ev_lines.push(
            json!({
                "seq": seq,
                "at": week_ago,
                "run": format!("20261123-000000-hist-{seq}"),
                "repo": repo_str,
                "kind": "applied",
                "payload": {"name": "hist"},
            })
            .to_string(),
        );
    }
    ev_lines.push(
        json!({
            "seq": 1199,
            "at": two_min_ago,
            "run": "",
            "repo": repo_str,
            "kind": "work_ready",
            "payload": {"workId": "W900", "name": "刚解锁的新工作项"},
        })
        .to_string(),
    );
    fs::write(state.join("events.jsonl"), format!("{}\n", ev_lines.join("\n"))).unwrap();
    fs::write(state.join("events.seq"), "1199\n").unwrap();

    // Work items W010 (ancient ready) and W900 (recent ready)
    let w10 = json!({
        "id": "W010",
        "title": "一周前的旧工作项",
        "repo": repo_str,
        "state": "ready",
        "brief": "docs/w010.md",
        "caller": prev_claude,
        "createdAt": week_ago,
        "updatedAt": week_ago,
        "stateSince": week_ago,
    });
    let w900 = json!({
        "id": "W900",
        "title": "刚解锁的新工作项",
        "repo": repo_str,
        "state": "ready",
        "brief": "docs/w900.md",
        "caller": prev_claude,
        "createdAt": two_min_ago,
        "updatedAt": two_min_ago,
        "stateSince": two_min_ago,
    });
    fs::write(state.join("work.jsonl"), format!("{w10}\n{w900}\n")).unwrap();

    // `default` cursor is stuck at seq=27 from a week ago; `new_agy` is NOT in `callers`.
    write_json(
        state.join("cursors.json"),
        &json!({
            "default": {"seq": 27, "updatedAt": week_ago, "readRuns": {}},
            "callers": {
                prev_claude: {"seq": 1100, "updatedAt": two_min_ago, "readRuns": {}},
            }
        }),
    )
    .unwrap();
    write_json(
        state.join("sessions.json"),
        &json!({
            new_agy: {"lastSeenAt": two_min_ago, "repos": [repo_str]},
            dead_claude: {"pid": 999999999u64, "lastSeenAt": seven_hours_ago, "repos": [repo_str]},
        }),
    )
    .unwrap();

    // 1) New agy caller MUST NOT surface ancient seq=28 (`--since 27`); only recent W900 (`--since 1198`)!
    let payload = json!({"cwd": repo_str, "conversationId": new_agy});
    let out = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        !out.items.iter().any(|i| i.target_id == "W010"),
        "ancient seq=28 must not surface for new caller: {:?}",
        out.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
    );
    let w900_ev = out
        .items
        .iter()
        .find(|i| i.category == "unread_event" && i.target_id == "W900")
        .expect("recent W900 event past prev_claude cursor must still surface");
    let msg = w900_ev.format_block_reason(0, HookFormat::Agy);
    assert!(
        msg.contains("rway events --since 1198"),
        "must suggest recent seq-1=1198, never stale default 27: {msg}"
    );

    // 2) If prev_claude already read up to 1199, new_agy has zero unread alerts!
    write_json(
        state.join("cursors.json"),
        &json!({
            "default": {"seq": 27, "updatedAt": week_ago, "readRuns": {}},
            "callers": {
                prev_claude: {"seq": 1199, "updatedAt": two_min_ago, "readRuns": {}},
            }
        }),
    )
    .unwrap();
    let out_clean = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        !out_clean.items.iter().any(|i| i.category == "unread_event"),
        "already-read non-own alert must not ambush new caller: {:?}",
        out_clean.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
    );

    // 3) New agy caller's OWN unread delivery MUST still block even when prev_claude read past its seq!
    let own_rid = "20261130-095900-own-ro";
    let own_dir = runs_dir.join(own_rid);
    fs::create_dir_all(&own_dir).unwrap();
    write_json(
        own_dir.join("meta.json"),
        &json!({
            "run": own_rid,
            "name": "own-ro",
            "mode": "read-only",
            "caller": new_agy,
            "workdir": repo_str,
            "startedAt": two_min_ago,
        }),
    )
    .unwrap();
    write_json(
        own_dir.join("summary.json"),
        &json!({"state": "answered", "finishedAt": two_min_ago}),
    )
    .unwrap();
    fs::write(own_dir.join("exit_code"), "0\n").unwrap();

    // Also add a 7h-old orphan delivery from dead_claude at seq 1201 (within 24h & 500-seq tail).
    let orph_rid = "20261130-030000-orphan-ro";
    let orph_dir = runs_dir.join(orph_rid);
    fs::create_dir_all(&orph_dir).unwrap();
    write_json(
        orph_dir.join("meta.json"),
        &json!({
            "run": orph_rid,
            "name": "orphan-ro",
            "mode": "read-only",
            "caller": dead_claude,
            "workdir": repo_str,
            "startedAt": seven_hours_ago,
        }),
    )
    .unwrap();
    write_json(
        orph_dir.join("summary.json"),
        &json!({"state": "answered", "finishedAt": seven_hours_ago}),
    )
    .unwrap();
    fs::write(orph_dir.join("exit_code"), "0\n").unwrap();

    ev_lines.push(
        json!({
            "seq": 1200,
            "at": two_min_ago,
            "run": own_rid,
            "repo": repo_str,
            "kind": "delivered",
            "payload": {"name": "own-ro", "mode": "read-only", "state": "answered"},
        })
        .to_string(),
    );
    ev_lines.push(
        json!({
            "seq": 1201,
            "at": seven_hours_ago,
            "run": orph_rid,
            "repo": repo_str,
            "kind": "delivered",
            "payload": {"name": "orphan-ro", "mode": "read-only", "state": "answered"},
        })
        .to_string(),
    );
    fs::write(state.join("events.jsonl"), format!("{}\n", ev_lines.join("\n"))).unwrap();
    fs::write(state.join("events.seq"), "1201\n").unwrap();
    write_json(
        state.join("cursors.json"),
        &json!({
            "default": {"seq": 27, "updatedAt": week_ago, "readRuns": {}},
            "callers": {
                prev_claude: {"seq": 1205, "updatedAt": two_min_ago, "readRuns": {}},
            }
        }),
    )
    .unwrap();

    let out_own = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        out_own
            .items
            .iter()
            .any(|i| i.category == "unread_delivery" && i.target_id == own_rid),
        "new caller's own unread delivery must still block: {:?}",
        out_own.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
    );
    assert!(
        out_own
            .items
            .iter()
            .any(|i| i.category == "unread_delivery" && i.target_id == orph_rid && i.is_orphan),
        "7h-old orphan delivery must still be taken over: {:?}",
        out_own.items.iter().map(|i| (&i.category, &i.target_id, i.is_orphan)).collect::<Vec<_>>()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn active_reply_child_suppresses_parent_unmerged_across_index_and_repos() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-hook-reply-suppress-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo_a = dir.join("repo-a");
    let repo_b = dir.join("repo-b");
    let runs_a = repo_a.join(".local/run/delegate");
    let runs_b = repo_b.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&runs_a).unwrap();
    fs::create_dir_all(&runs_b).unwrap();
    fs::create_dir_all(repo_a.join(".git")).unwrap();
    fs::create_dir_all(repo_b.join(".git")).unwrap();

    let repo_a_canon = fs::canonicalize(&repo_a).unwrap();
    let repo_b_canon = fs::canonicalize(&repo_b).unwrap();
    let repo_a_str = repo_a_canon.to_string_lossy().into_owned();
    let repo_b_str = repo_b_canon.to_string_lossy().into_owned();
    let now = iso_epoch("2026-11-30T10:00:00Z").unwrap();
    let caller = "agy-reply-test-conv";
    let live_pid = std::process::id();

    let mk_delivered_parent = |runs_dir: &Path, rid: &str, name: &str, extra_replied: Option<&str>| {
        let rdir = runs_dir.join(rid);
        fs::create_dir_all(&rdir).unwrap();
        let mut m = json!({
            "run": rid,
            "name": name,
            "mode": "write",
            "caller": caller,
            "workdir": repo_a_str,
            "startedAt": "2026-11-30T08:00:00Z",
        });
        if let Some(child_id) = extra_replied {
            m["repliedAt"] = json!("2026-11-30T09:50:00Z");
            m["repliedBy"] = json!(child_id);
        }
        write_json(rdir.join("meta.json"), &m).unwrap();
        write_json(
            rdir.join("summary.json"),
            &json!({
                "state": "delivered",
                "finishedAt": "2026-11-30T08:30:00Z",
                "files": ["src/runner.rs"],
                "changes": {"files": 1, "added": 20, "deleted": 2},
            }),
        )
        .unwrap();
        fs::write(rdir.join("exit_code"), "0\n").unwrap();
        fs::canonicalize(&rdir).unwrap()
    };

    // Case 1: Same repo — parent delivered, child is active (`starting`) whose stale
    // `index.json` `initial_status` omits `"parent"` (reproduces pre-fix launch.rs bug).
    let p1_id = "20261130-042005-w332-colab-runner";
    let c1_id = "20261130-095000-reply-w332-colab-runner";
    let _p1_dir = mk_delivered_parent(&runs_a, p1_id, "w332-colab-runner", None);
    let c1_dir = runs_a.join(c1_id);
    fs::create_dir_all(&c1_dir).unwrap();
    write_json(
        c1_dir.join("meta.json"),
        &json!({
            "run": c1_id,
            "name": "reply to w332-colab-runner",
            "mode": "write",
            "parent": p1_id,
            "caller": caller,
            "workdir": repo_a_str,
            "startedAt": "2026-11-30T09:50:00Z",
        }),
    )
    .unwrap();
    fs::write(c1_dir.join("pid"), format!("{live_pid}\n")).unwrap();
    let c1_canon = fs::canonicalize(&c1_dir).unwrap();

    // Case 2: Cross-repo — parent in repo_a, active reply child only recorded in index.json under repo_b.
    let p2_id = "20261130-043000-cross-repo-parent";
    let c2_id = "20261130-095100-cross-repo-child";
    let _p2_dir = mk_delivered_parent(&runs_a, p2_id, "cross-repo-parent", None);
    let c2_dir = runs_b.join(c2_id);
    fs::create_dir_all(&c2_dir).unwrap();
    write_json(
        c2_dir.join("meta.json"),
        &json!({
            "run": c2_id,
            "name": "reply to cross-repo-parent",
            "mode": "write",
            "parent": p2_id,
            "caller": caller,
            "workdir": repo_b_str,
            "startedAt": "2026-11-30T09:51:00Z",
        }),
    )
    .unwrap();
    fs::write(c2_dir.join("pid"), format!("{live_pid}\n")).unwrap();
    let c2_canon = fs::canonicalize(&c2_dir).unwrap();

    // Case 3: Parent has `repliedAt` + `repliedBy` for a child not present in scanned repos.
    let p3_id = "20261130-044000-replied-by-only";
    let _p3_dir = mk_delivered_parent(
        &runs_a,
        p3_id,
        "replied-by-only",
        Some("20261130-095200-remote-or-unscanned-child"),
    );

    // Case 4 (control): Unreplied delivered write run MUST still surface as `[未合入]`.
    let p4_id = "20261130-045000-genuinely-unmerged";
    let _p4_dir = mk_delivered_parent(&runs_a, p4_id, "genuinely-unmerged", None);

    // Seed index.json with pre-fix `initial_status` (missing `parent` in status for c1,
    // and `parent` only in `meta` for c2).
    write_json(
        state.join("index.json"),
        &json!({
            "schemaVersion": 2,
            "runs": {
                c1_canon.to_string_lossy().to_string(): {
                    "repo": repo_a_str,
                    "runsRoot": runs_a.to_string_lossy().to_string(),
                    "status": {
                        "run": c1_id,
                        "name": "reply to w332-colab-runner",
                        "state": "starting",
                        "mode": "write",
                        "dir": c1_canon.to_string_lossy().to_string(),
                    },
                    "meta": {}
                },
                c2_canon.to_string_lossy().to_string(): {
                    "repo": repo_b_str,
                    "runsRoot": runs_b.to_string_lossy().to_string(),
                    "status": {
                        "run": c2_id,
                        "name": "reply to cross-repo-parent",
                        "state": "running",
                        "mode": "write",
                        "dir": c2_canon.to_string_lossy().to_string(),
                    },
                    "meta": {
                        "parent": p2_id,
                        "caller": caller,
                    }
                }
            }
        }),
    )
    .unwrap();

    let payload = json!({"cwd": repo_a_str, "conversationId": caller});
    for mode in [EvalMode::Check, EvalMode::Pending] {
        let out = evaluate_core(&state, &cache, &payload, &repo_a_str, now, mode);
        for suppressed in [p1_id, p2_id, p3_id] {
            assert!(
                !out.items
                    .iter()
                    .any(|i| i.target_id == suppressed && i.hook_kind == "unmerged"),
                "mode={mode:?}: replied parent {suppressed} must NOT surface as unmerged: {:?}",
                out.items.iter().map(|i| (&i.category, &i.target_id)).collect::<Vec<_>>()
            );
            assert!(
                !out.pending_runs.iter().any(|r| r == suppressed),
                "mode={mode:?}: replied parent {suppressed} must not be in pending_runs: {:?}",
                out.pending_runs
            );
        }
        assert!(
            out.items
                .iter()
                .any(|i| i.target_id == p4_id && i.hook_kind == "unmerged"),
            "mode={mode:?}: unreplied delivered write run {p4_id} must still surface as unmerged"
        );
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn agy_loop_guards_handle_execution_num_and_stateful_fallback_without_blocking_next_turn() {
    // 1) Payload entry guards accept executionNum > 0 (int or protojson string),
    //    execution_num > 0, and continuation_active: true, while executionNum = 0 passes through.
    assert_eq!(
        check_entry_guards_with(
            &json!({"conversationId": "c1", "executionNum": 0, "terminationReason": "NO_TOOL_CALL"}),
            HookFormat::Agy,
            |_| None
        ),
        None
    );
    assert_eq!(
        check_entry_guards_with(
            &json!({"conversationId": "c1", "executionNum": 1, "terminationReason": "NO_TOOL_CALL"}),
            HookFormat::Agy,
            |_| None
        ),
        Some("loop")
    );
    assert_eq!(
        check_entry_guards_with(
            &json!({"conversationId": "c1", "executionNum": "2", "terminationReason": "NO_TOOL_CALL"}),
            HookFormat::Agy,
            |_| None
        ),
        Some("loop")
    );
    assert_eq!(
        check_entry_guards_with(
            &json!({"conversationId": "c1", "execution_num": 1}),
            HookFormat::Agy,
            |_| None
        ),
        Some("loop")
    );
    assert_eq!(
        check_entry_guards_with(
            &json!({"conversationId": "c1", "continuation_active": true}),
            HookFormat::Agy,
            |_| None
        ),
        Some("loop")
    );

    // 2) Stateful fallback guard when agy omits continuationActive & executionNum:
    let dir = std::env::temp_dir().join(format!(
        "delegate-agy-stop-guard-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    fs::create_dir_all(&state).unwrap();

    let caller = "agy-conv-loop-test";
    let t0 = 1_800_000_000i64;
    let turn1 = json!({
        "conversationId": caller,
        "lastUserInput": "汇报一下当前状态",
        "terminationReason": "NO_TOOL_CALL"
    });
    let turn2 = json!({
        "conversationId": caller,
        "lastUserInput": "好，接着处理下一项",
        "terminationReason": "NO_TOOL_CALL"
    });
    let no_input = json!({
        "conversationId": caller,
        "terminationReason": "NO_TOOL_CALL"
    });

    // Fresh turn: does not bypass; record 1st block.
    assert!(!agy_stop_guard_check_and_clear(
        &state,
        caller,
        &turn1,
        t0,
        DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
    ));
    agy_stop_guard_record_block(&state, caller, &turn1, t0);

    // Different caller is unaffected.
    assert!(!agy_stop_guard_check_and_clear(
        &state,
        "other-agy-conv",
        &turn1,
        t0 + 5,
        DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
    ));

    // Same turn (same lastUserInput), even 5 minutes later -> fallback allows AND clears guard!
    assert!(agy_stop_guard_check_and_clear(
        &state,
        caller,
        &turn1,
        t0 + 300,
        DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
    ));
    // Next Stop after allow (e.g. reactive wakeup with identical lastUserInput) starts fresh!
    assert!(!agy_stop_guard_check_and_clear(
        &state,
        caller,
        &turn1,
        t0 + 310,
        DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
    ));

    // New user input immediately starts a new turn even 3s after a block (e.g. cancelled prior turn).
    agy_stop_guard_record_block(&state, caller, &turn1, t0 + 400);
    assert!(!agy_stop_guard_check_and_clear(
        &state,
        caller,
        &turn2,
        t0 + 403,
        DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
    ));

    // Without lastUserInput: triggers within short window (180s), expires after window.
    agy_stop_guard_record_block(&state, caller, &no_input, t0 + 500);
    assert!(agy_stop_guard_check_and_clear(
        &state,
        caller,
        &no_input,
        t0 + 510,
        DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
    ));
    agy_stop_guard_record_block(&state, caller, &no_input, t0 + 600);
    assert!(!agy_stop_guard_check_and_clear(
        &state,
        caller,
        &no_input,
        t0 + 600 + DEFAULT_AGY_STOP_LOOP_WINDOW_SECS + 1,
        DEFAULT_AGY_STOP_LOOP_WINDOW_SECS
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn colab_idle_hook_blocks_with_top_priority_and_skips_when_unconfigured_or_healthy() {
    let dir = env::temp_dir().join(format!(
        "delegate-hook-colab-test-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let cwd_dir = dir.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&cwd_dir).unwrap();

    let now = iso_epoch("2026-11-30T06:30:00Z").unwrap();
    let payload = json!({ "session_id": "ctrl-colab-test", "cwd": cwd_dir.to_string_lossy() });
    let cwd_str = cwd_dir.to_string_lossy().into_owned();

    // 1. Missing colab-status.json => silently skipped (zero items, zero subprocess).
    let out_missing = evaluate_core(&state, &cache, &payload, &cwd_str, now, EvalMode::Pending);
    assert!(out_missing.items.is_empty());

    // 2. Healthy active Colab training (current process PID is alive, log updated 1m ago) => no block.
    let status_file = cache.join(crate::colab::STATUS_FILE_NAME);
    let healthy = json!({
        "updatedAt": "2026-11-30T06:29:30Z",
        "balance": 90.0,
        "usageRate": 1.96,
        "activeAssignments": 1,
        "sessions": [{
            "name": "train-a100",
            "endpoint": "m-s-live",
            "gpu": "A100",
            "localPid": std::process::id(),
            "runName": "exp-1",
            "step": 100,
            "lastLogAt": "2026-11-30T06:29:00Z"
        }]
    });
    write_json(&status_file, &healthy).unwrap();
    let out_healthy = evaluate_core(&state, &cache, &payload, &cwd_str, now, EvalMode::Check);
    assert!(out_healthy.items.is_empty());

    // 3. Stale log (> 5m) => high-priority tier 0 block & pending line matches exact spec.
    let stale = json!({
        "updatedAt": "2026-11-30T06:29:30Z",
        "balance": 88.5,
        "usageRate": 1.96,
        "activeAssignments": 1,
        "sessions": [{
            "name": "train-a100",
            "endpoint": "m-s-live",
            "gpu": "A100",
            "localPid": std::process::id(),
            "lastLogAt": "2026-11-30T06:22:00Z"
        }]
    });
    write_json(&status_file, &stale).unwrap();
    let out_stale = evaluate_core(&state, &cache, &payload, &cwd_str, now, EvalMode::Pending);
    assert_eq!(out_stale.items.len(), 1);
    let item = &out_stale.items[0];
    assert_eq!(item.priority_tier, 0);
    assert_eq!(item.hook_kind, "colab_idle");
    assert_eq!(item.category, "colab_idle");
    assert_eq!(
        item.format_pending_line(),
        "[Colab 空转] A100 空转 8m (1.96 CU/h) · 下一步：rway colab stop train-a100"
    );
    let block_reason = item.format_block_reason(0, HookFormat::Claude);
    assert!(
        block_reason.contains("[Colab 空转] A100 空转 8m (1.96 CU/h)"),
        "reason={block_reason}"
    );
    assert!(
        block_reason.contains("rway colab stop train-a100"),
        "reason={block_reason}"
    );

    // 4. Orphan assignment (> 2m, empty sessions) => next command degrades to `delegate colab stop`.
    let orphan = json!({
        "updatedAt": "2026-11-30T06:29:30Z",
        "orphanSinceAt": "2026-11-30T06:24:00Z",
        "balance": 50.0,
        "usageRate": 1.96,
        "activeAssignments": 1,
        "sessions": []
    });
    write_json(&status_file, &orphan).unwrap();
    let out_orphan = evaluate_core(&state, &cache, &payload, &cwd_str, now, EvalMode::Check);
    assert_eq!(out_orphan.items.len(), 1);
    assert_eq!(
        out_orphan.items[0].format_pending_line(),
        "[Colab 空转] Colab GPU 空转 6m (1.96 CU/h) · 下一步：rway colab stop"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stop_hook_check_isolates_cross_repo_non_blocking_work_while_preserving_pending_own_same_repo_and_tier2() {
    let dir = env::temp_dir().join(format!(
        "delegate-hook-cross-repo-isolation-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo_cur = dir.join("pi-rust");
    let repo_other = dir.join("norvane");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(repo_cur.join(".git")).unwrap();
    fs::create_dir_all(repo_other.join(".git")).unwrap();
    let cur_str = fs::canonicalize(&repo_cur)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let other_str = fs::canonicalize(&repo_other)
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let now = iso_epoch("2026-11-30T12:00:00Z").unwrap();
    let two_min_ago = format_epoch(now - 120, false, "%Y-%m-%dT%H:%M:%SZ");
    let two_days_ago = format_epoch(now - 48 * 3600, false, "%Y-%m-%dT%H:%M:%SZ");
    let one_hour_ago = format_epoch(now - 3600, false, "%Y-%m-%dT%H:%M:%SZ");

    let ctrl_cur = "agy:sess-pi-rust";
    let ctrl_other = "agy:sess-norvane";
    let ctrl_dead = "agy:sess-dead";

    // Current caller has used delegate in `repo_cur` so `allow_cross_session == true`.
    write_json(
        state.join("sessions.json"),
        &json!({
            ctrl_cur: {"lastSeenAt": two_min_ago, "repos": [cur_str]},
            ctrl_dead: {"pid": 999999999u64, "lastSeenAt": two_days_ago, "repos": [other_str]},
        }),
    )
    .unwrap();
    write_json(
        state.join("cursors.json"),
        &json!({
            "callers": {
                ctrl_cur: {"seq": 1, "updatedAt": two_min_ago, "readRuns": {}},
            }
        }),
    )
    .unwrap();

    // Cross-repo non-blocking items in `norvane` owned by other/dead callers:
    // - W346: unread `work_ready` event (other caller)
    // - W347: stale ordinary `ready` item (dead caller, 48h old)
    // - W348: non-blocking aged `verify` item (dead caller, 48h old)
    // - W349: non-blocking `apply_conflict` item (dead caller)
    let ev_w346 = json!({
        "seq": 2,
        "at": two_min_ago,
        "run": "",
        "repo": other_str,
        "kind": "work_ready",
        "payload": {"workId": "W346", "name": "norvane 就绪项"},
    });
    fs::write(state.join("events.jsonl"), format!("{ev_w346}\n")).unwrap();
    fs::write(state.join("events.seq"), "2\n").unwrap();

    let w346 = json!({
        "id": "W346",
        "title": "norvane 就绪项",
        "repo": other_str,
        "state": "ready",
        "brief": "docs/w346.md",
        "caller": ctrl_other,
        "createdAt": two_min_ago,
        "updatedAt": two_min_ago,
        "stateSince": two_min_ago,
    });
    let w347 = json!({
        "id": "W347",
        "title": "norvane 陈旧就绪项",
        "repo": other_str,
        "state": "ready",
        "brief": "docs/w347.md",
        "caller": ctrl_dead,
        "createdAt": two_days_ago,
        "updatedAt": two_days_ago,
        "stateSince": two_days_ago,
    });
    let w348 = json!({
        "id": "W348",
        "title": "norvane 非阻塞待闭环",
        "repo": other_str,
        "state": "verify",
        "caller": ctrl_dead,
        "createdAt": two_days_ago,
        "updatedAt": two_days_ago,
        "stateSince": two_days_ago,
    });
    let w349 = json!({
        "id": "W349",
        "title": "norvane 非阻塞冲突",
        "repo": other_str,
        "state": "attention",
        "applyConflicts": ["lib.rs"],
        "caller": ctrl_dead,
        "createdAt": two_days_ago,
        "updatedAt": two_days_ago,
        "stateSince": two_days_ago,
    });
    fs::write(
        state.join("work.jsonl"),
        format!("{w346}\n{w347}\n{w348}\n{w349}\n"),
    )
    .unwrap();

    let payload = json!({"cwd": cur_str, "session_id": ctrl_cur});

    // 1. In EvalMode::Check (Stop hook), none of the other repo's non-blocking items block `pi-rust`.
    let out_check = evaluate_core(&state, &cache, &payload, &cur_str, now, EvalMode::Check);
    assert!(
        out_check.items.is_empty(),
        "EvalMode::Check must not block on cross-repo non-blocking items, got: {:?}",
        out_check
            .items
            .iter()
            .map(|i| (&i.category, &i.target_id))
            .collect::<Vec<_>>()
    );

    // 2. In EvalMode::Pending (global view), all cross-repo items remain visible.
    let out_pending = evaluate_core(&state, &cache, &payload, &cur_str, now, EvalMode::Pending);
    assert!(
        out_pending
            .items
            .iter()
            .any(|i| i.category == "unread_event" && i.target_id == "W346"),
        "EvalMode::Pending must keep cross-repo work_ready event visible"
    );
    assert!(
        out_pending
            .items
            .iter()
            .any(|i| i.category == "work_ready" && i.target_id == "W347"),
        "EvalMode::Pending must keep cross-repo ready work item visible"
    );
    assert!(
        out_pending
            .items
            .iter()
            .any(|i| i.category == "work_verify" && i.target_id == "W348"),
        "EvalMode::Pending must keep cross-repo non-blocking verify visible"
    );
    assert!(
        out_pending
            .items
            .iter()
            .any(|i| i.category == "work_apply_conflict" && i.target_id == "W349"),
        "EvalMode::Pending must keep cross-repo non-blocking apply_conflict visible"
    );

    // 3. Add:
    //    - W351: cross-repo `work_ready` created by `ctrl_cur` itself (must still surface in Check)
    //    - W352: same-repo `work_ready` created by `ctrl_other` (must still surface in Check)
    //    - W353 -> W354: cross-repo Tier 2 blocking `verify` (must penetrate in Check)
    let ev_w351 = json!({
        "seq": 3,
        "at": two_min_ago,
        "run": "",
        "repo": other_str,
        "kind": "work_ready",
        "payload": {"workId": "W351", "name": "本会话建的跨仓项"},
    });
    let ev_w352 = json!({
        "seq": 4,
        "at": two_min_ago,
        "run": "",
        "repo": cur_str,
        "kind": "work_ready",
        "payload": {"workId": "W352", "name": "同仓另一会话就绪项"},
    });
    fs::write(
        state.join("events.jsonl"),
        format!("{ev_w346}\n{ev_w351}\n{ev_w352}\n"),
    )
    .unwrap();
    fs::write(state.join("events.seq"), "4\n").unwrap();

    let w351 = json!({
        "id": "W351",
        "title": "本会话建的跨仓项",
        "repo": other_str,
        "state": "ready",
        "brief": "docs/w351.md",
        "caller": ctrl_cur,
        "createdAt": two_min_ago,
        "updatedAt": two_min_ago,
        "stateSince": two_min_ago,
    });
    let w352 = json!({
        "id": "W352",
        "title": "同仓另一会话就绪项",
        "repo": cur_str,
        "state": "ready",
        "brief": "docs/w352.md",
        "caller": ctrl_other,
        "createdAt": two_min_ago,
        "updatedAt": two_min_ago,
        "stateSince": two_min_ago,
    });
    let w353 = json!({
        "id": "W353",
        "title": "norvane 卡链阻塞项",
        "repo": other_str,
        "state": "verify",
        "caller": ctrl_dead,
        "createdAt": one_hour_ago,
        "updatedAt": one_hour_ago,
        "stateSince": one_hour_ago,
    });
    let w354 = json!({
        "id": "W354",
        "title": "norvane 下游被挡项",
        "repo": other_str,
        "state": "waiting",
        "waitOn": ["work_applied:W353"],
        "caller": ctrl_dead,
        "createdAt": one_hour_ago,
        "updatedAt": one_hour_ago,
        "stateSince": one_hour_ago,
    });
    fs::write(
        state.join("work.jsonl"),
        format!("{w346}\n{w347}\n{w348}\n{w349}\n{w351}\n{w352}\n{w353}\n{w354}\n"),
    )
    .unwrap();

    let _env_guard = HOOK_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let out_check2 = evaluate_core(&state, &cache, &payload, &cur_str, now, EvalMode::Check);
    assert!(
        !out_check2.items.iter().any(|i| i.target_id == "W346"),
        "cross-repo other-caller W346 must stay filtered in Check"
    );
    assert!(
        !out_check2.items.iter().any(|i| i.target_id == "W347"),
        "cross-repo non-blocking ready W347 must stay filtered in Check"
    );
    assert!(
        out_check2
            .items
            .iter()
            .any(|i| i.category == "unread_event" && i.target_id == "W351"),
        "caller's own cross-repo work_ready W351 must still surface in Check"
    );
    assert!(
        out_check2
            .items
            .iter()
            .any(|i| i.category == "unread_event" && i.target_id == "W352"),
        "same-repo other-caller work_ready W352 must still surface in Check"
    );
    assert!(
        !out_check2.items.iter().any(|i| i.target_id == "W353"),
        "cross-repo blocking stall_verify W353 must NOT penetrate in default Check"
    );
    let out_pend2 = evaluate_core(&state, &cache, &payload, &cur_str, now, EvalMode::Pending);
    assert!(
        out_pend2
            .items
            .iter()
            .any(|i| i.category == "stall_verify" && i.priority_tier == 2 && i.target_id == "W353"),
        "cross-repo Tier 2 blocking stall_verify W353 must still surface in Pending"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stop_hook_table_alerts_priority_isolation_stale_claim_snooze_and_cooldown() {
    let dir = env::temp_dir().join(format!(
        "delegate-hook-tables-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo_cur = dir.join("norvane");
    let repo_other = dir.join("other-repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(repo_cur.join(".git")).unwrap();
    fs::create_dir_all(repo_cur.join(".local/run")).unwrap();
    fs::create_dir_all(repo_other.join(".git")).unwrap();
    fs::create_dir_all(repo_other.join(".local/run")).unwrap();

    let cur_str = fs::canonicalize(&repo_cur)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let other_str = fs::canonicalize(&repo_other)
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let now = iso_epoch("2026-12-01T20:20:00Z").unwrap();
    let fresh_ts = format_epoch(now - 120, false, "%Y-%m-%dT%H:%M:%SZ");
    let stale_ts = format_epoch(now - 3600, false, "%Y-%m-%dT%H:%M:%SZ");

    let ctrl_cur = "agy:sess-norvane";
    let ctrl_unused = "agy:sess-never-used-delegate";
    let ctrl_other = "agy:sess-other";

    write_json(
        state.join("sessions.json"),
        &json!({
            ctrl_cur: {"lastSeenAt": fresh_ts, "repos": [cur_str]},
        }),
    )
    .unwrap();
    write_json(state.join("repos.json"), &json!([cur_str, other_str])).unwrap();

    // Configure repo_cur with 3 tables: high, normal (caps high->normal), off, and broken
    write_json(
        repo_cur.join(".delegate.json"),
        &json!({
            "tables": [
                {
                    "id": "gpu-queue",
                    "title": "GPU 训练队列",
                    "snapshotPath": ".local/run/gpu.json",
                    "hook": "high"
                },
                {
                    "id": "capped-table",
                    "title": "普通表",
                    "snapshotPath": ".local/run/capped.json"
                },
                {
                    "id": "muted-table",
                    "title": "静默表",
                    "snapshotPath": ".local/run/muted.json",
                    "hook": "off"
                },
                {
                    "id": "broken-table",
                    "title": "坏表",
                    "snapshotPath": ".local/run/broken.json",
                    "hook": "high"
                }
            ]
        }),
    )
    .unwrap();

    // Configure repo_other with a high table
    write_json(
        repo_other.join(".delegate.json"),
        &json!({
            "tables": [
                {
                    "id": "other-queue",
                    "title": "他仓队列",
                    "snapshotPath": ".local/run/other.json",
                    "hook": "high"
                }
            ]
        }),
    )
    .unwrap();

    // Snapshots
    write_json(
        repo_cur.join(".local/run/gpu.json"),
        &json!({
            "version": 1,
            "updatedAt": fresh_ts,
            "staleAfterSeconds": 900,
            "summary": "8.18 空卡",
            "alerts": [{
                "id": "8.18-idle-p0",
                "severity": "high",
                "message": "8.18 RTX 5090 空闲，P0 就绪",
                "next": "uv run python scripts/train_queue.py dispatch --next",
                "workId": "W416",
                "detailPath": ".local/run/qwen3.yaml",
                "cooldownSeconds": 1800
            }]
        }),
    )
    .unwrap();
    write_json(
        repo_cur.join(".local/run/capped.json"),
        &json!({
            "version": 1,
            "updatedAt": fresh_ts,
            "summary": "低优",
            "alerts": [{
                "id": "norm-1",
                "severity": "high",
                "message": "默认 hook=normal 应降为 normal",
                "next": "echo ok"
            }]
        }),
    )
    .unwrap();
    write_json(
        repo_cur.join(".local/run/muted.json"),
        &json!({
            "version": 1,
            "updatedAt": fresh_ts,
            "summary": "关",
            "alerts": [{
                "id": "off-1",
                "severity": "high",
                "message": "hook=off 永不拦截",
                "next": "echo ok"
            }]
        }),
    )
    .unwrap();
    fs::write(repo_cur.join(".local/run/broken.json"), "not-json").unwrap();

    write_json(
        repo_other.join(".local/run/other.json"),
        &json!({
            "version": 1,
            "updatedAt": fresh_ts,
            "summary": "他仓",
            "alerts": [
                {
                    "id": "other-unowned",
                    "severity": "high",
                    "message": "他仓无主高优",
                    "next": "echo other"
                },
                {
                    "id": "other-owned",
                    "severity": "high",
                    "message": "绑定本会话 workId 的跨仓高优",
                    "next": "echo owned",
                    "workId": "W500"
                }
            ]
        }),
    )
    .unwrap();

    // Work items: W416 (unclaimed initially), W500 (owned by ctrl_cur in other_repo),
    // plus an unread event in repo_cur (Tier 4) so we can verify Tier 3 beats Tier 4!
    let w416 = json!({
        "id": "W416",
        "title": "训练队列母卡",
        "repo": cur_str,
        "state": "active",
        "brief": "docs/w416.md",
        "caller": ctrl_cur,
        "createdAt": fresh_ts,
        "updatedAt": fresh_ts,
        "stateSince": fresh_ts
    });
    let w500 = json!({
        "id": "W500",
        "title": "本会话他仓卡",
        "repo": other_str,
        "state": "active",
        "caller": ctrl_cur,
        "createdAt": fresh_ts,
        "updatedAt": fresh_ts,
        "stateSince": fresh_ts
    });
    let w501 = json!({
        "id": "W501",
        "title": "他会话卡",
        "repo": other_str,
        "state": "active",
        "caller": ctrl_other,
        "createdAt": fresh_ts,
        "updatedAt": fresh_ts,
        "stateSince": fresh_ts
    });
    fs::write(state.join("work.jsonl"), format!("{w416}\n{w500}\n{w501}\n")).unwrap();

    // Add an unread alert event (Tier 4) in cur_repo
    let ev = json!({
        "seq": 2,
        "at": fresh_ts,
        "run": "",
        "repo": cur_str,
        "kind": "work_ready",
        "payload": {"workId": "W416", "name": "unread-tier4"}
    });
    fs::write(state.join("events.jsonl"), format!("{ev}\n")).unwrap();
    fs::write(state.join("events.seq"), "2\n").unwrap();
    write_json(
        state.join("cursors.json"),
        &json!({"callers": {ctrl_cur: {"seq": 1, "updatedAt": fresh_ts, "readRuns": {}}}}),
    )
    .unwrap();

    // 1. Unused delegate session -> silently allowed (zero table items!)
    let unused_payload = json!({"cwd": cur_str, "session_id": ctrl_unused});
    let out_unused = evaluate_core(
        &state,
        &cache,
        &unused_payload,
        &cur_str,
        now,
        EvalMode::Check,
    );
    assert!(
        !out_unused.items.iter().any(|i| i.hook_kind == "table"),
        "unused session must not be blocked by table alerts"
    );

    // 2. Active delegate session in cur_repo:
    //    - broken-table recorded in table_warnings (no crash)
    //    - muted-table (hook=off) absent
    //    - other-unowned isolated out in EvalMode::Check, while other-owned (bound to ctrl_cur) surfaces
    //    - Tier 3 table_high beats Tier 4 unread_event, which beats Tier 8 table_normal (capped-table)
    let cur_payload = json!({"cwd": cur_str, "session_id": ctrl_cur});
    let out_cur = evaluate_core(&state, &cache, &cur_payload, &cur_str, now, EvalMode::Check);
    assert_eq!(out_cur.table_warnings.len(), 1);
    assert_eq!(out_cur.table_warnings[0]["id"], "broken-table");
    assert!(!out_cur.items.iter().any(|i| i.target_id.contains("muted-table")));
    assert!(!out_cur.items.iter().any(|i| i.target_id.contains("other-unowned")));
    assert!(out_cur.items.iter().any(|i| i.target_id == "table:other-queue:other-owned"));

    let top = &out_cur.items[0];
    assert_eq!(top.priority_tier, 3);
    assert_eq!(top.category, "table_high");
    assert_eq!(top.hook_kind, "table");
    assert_eq!(top.target_id, "table:gpu-queue:8.18-idle-p0");
    let reason = top.format_block_reason(1, HookFormat::Claude);
    assert!(reason.contains("GPU 训练队列"), "{reason}");
    assert!(reason.contains("原文：.local/run/qwen3.yaml"), "{reason}");
    assert!(reason.contains("rway table snooze gpu-queue:8.18-idle-p0"), "{reason}");

    let rec = top.stop_log_record(HookFormat::Claude);
    assert_eq!(rec["hook"], "table");
    assert_eq!(rec["tableId"], "gpu-queue");
    assert_eq!(rec["alertId"], "8.18-idle-p0");
    assert_eq!(rec["workIds"], json!(["W416"]));

    // Verify unread_event is Tier 4 and capped-table is Tier 8 (capped from high -> normal)
    let unread = out_cur
        .items
        .iter()
        .find(|i| i.category == "unread_event")
        .expect("unread event present");
    assert_eq!(unread.priority_tier, 4);
    let capped = out_cur
        .items
        .iter()
        .find(|i| i.target_id == "table:capped-table:norm-1")
        .expect("capped table present");
    assert_eq!(capped.priority_tier, 8);
    assert_eq!(capped.category, "table_normal");

    // 3. In EvalMode::Pending, cross-repo unowned alert IS visible
    let out_pending = evaluate_core(&state, &cache, &cur_payload, &cur_str, now, EvalMode::Pending);
    assert!(out_pending
        .items
        .iter()
        .any(|i| i.target_id == "table:other-queue:other-unowned"));

    // 4. Stale snapshot suppresses alerts in BOTH Check and Pending
    write_json(
        repo_cur.join(".local/run/gpu.json"),
        &json!({
            "version": 1,
            "updatedAt": stale_ts,
            "staleAfterSeconds": 900,
            "summary": "旧数据",
            "alerts": [{
                "id": "8.18-idle-p0",
                "severity": "high",
                "message": "过期告警",
                "next": "echo stale"
            }]
        }),
    )
    .unwrap();
    let out_stale = evaluate_core(&state, &cache, &cur_payload, &cur_str, now, EvalMode::Check);
    assert!(!out_stale
        .items
        .iter()
        .any(|i| i.target_id == "table:gpu-queue:8.18-idle-p0"));

    // 5. Restore fresh snapshot, then claim W416 -> alert automatically exempted!
    write_json(
        repo_cur.join(".local/run/gpu.json"),
        &json!({
            "version": 1,
            "updatedAt": fresh_ts,
            "staleAfterSeconds": 900,
            "summary": "空卡",
            "alerts": [{
                "id": "8.18-idle-p0",
                "severity": "high",
                "message": "8.18 空卡",
                "next": "echo dispatch",
                "workId": "W416"
            }]
        }),
    )
    .unwrap();
    let w416_claimed = json!({
        "id": "W416",
        "title": "训练队列母卡",
        "repo": cur_str,
        "state": "active",
        "caller": ctrl_cur,
        "claimNote": "手动排障中",
        "claimAt": fresh_ts,
        "claimUntil": format_epoch(now + 3600, false, "%Y-%m-%dT%H:%M:%SZ"),
        "createdAt": fresh_ts,
        "updatedAt": fresh_ts,
        "stateSince": fresh_ts
    });
    fs::write(state.join("work.jsonl"), format!("{w416_claimed}\n{w500}\n")).unwrap();
    let out_claimed = evaluate_core(&state, &cache, &cur_payload, &cur_str, now, EvalMode::Check);
    assert!(!out_claimed
        .items
        .iter()
        .any(|i| i.target_id == "table:gpu-queue:8.18-idle-p0"));

    // 6. Cooldown skips in EvalMode::Check but remains visible in EvalMode::Pending
    fs::write(state.join("work.jsonl"), format!("{w416}\n{w500}\n")).unwrap();
    let mut tr = crate::tables::TableRemindState::default();
    tr.record_reminded(
        &crate::tables::alert_key(&cur_str, "gpu-queue", "8.18-idle-p0"),
        ctrl_cur,
        now - 60,
    );
    tr.save(&state, now).unwrap();
    let out_cd = evaluate_core(&state, &cache, &cur_payload, &cur_str, now, EvalMode::Check);
    assert!(!out_cd
        .items
        .iter()
        .any(|i| i.target_id == "table:gpu-queue:8.18-idle-p0"));
    let out_cd_pending =
        evaluate_core(&state, &cache, &cur_payload, &cur_str, now, EvalMode::Pending);
    assert!(out_cd_pending
        .items
        .iter()
        .any(|i| i.target_id == "table:gpu-queue:8.18-idle-p0"));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn auth_failed_hook_reports_once_with_dedup_and_clears_after_relogin() {
    let dir = std::env::temp_dir().join(format!(
        "delegate-hook-auth-fail-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo = dir.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();

    let now = 1_770_030_000i64;
    let auth_ep = now - 120;
    write_json(
        state.join("agy-quota.json"),
        &json!({
            "schemaVersion": 1,
            "accounts": {
                "primary": {
                    "fetchedEpoch": now - 60,
                    "ok": true,
                    "entries": []
                },
                "orbit": {
                    "fetchedAt": "",
                    "fetchedEpoch": 0,
                    "ok": false,
                    "authFailedEpoch": auth_ep,
                    "authFailedAt": format_epoch(auth_ep, false, "%Y-%m-%dT%H:%M:%SZ"),
                    "lastError": "HTTP 401 Unauthorized: invalid_grant"
                }
            }
        }),
    )
    .unwrap();
    write_json(
        cache.join("colab-status.json"),
        &json!({
            "schemaVersion": 1,
            "account": "colab-main",
            "accounts": [
                {
                    "id": "colab-main",
                    "active": true,
                    "balance": 50.0,
                    "usageRate": 0.0,
                    "activeAssignments": 0,
                    "authFailedEpoch": auth_ep + 10,
                    "authFailedAt": format_epoch(auth_ep + 10, false, "%Y-%m-%dT%H:%M:%SZ"),
                    "lastError": "401 unauthorized"
                }
            ],
            "sessions": []
        }),
    )
    .unwrap();

    let cwd = repo.to_string_lossy().to_string();
    let payload = json!({
        "cwd": cwd,
        "session_id": "ctrl-auth-1"
    });

    // 1. Both agy backup and Colab auth failures appear in EvalMode::Check and EvalMode::Pending.
    let out1 = evaluate_core(&state, &cache, &payload, &cwd, now, EvalMode::Check);
    let agy_item = out1
        .items
        .iter()
        .find(|i| i.target_id == "agy:orbit")
        .expect("agy auth_failed item expected");
    assert_eq!(agy_item.category, "auth_failed");
    let agy_reason = agy_item.format_block_reason(0, HookFormat::Claude);
    assert!(
        agy_reason.contains("orbit")
            && agy_reason.contains("rway agy login orbit"),
        "unexpected agy block reason: {agy_reason}"
    );
    let colab_item = out1
        .items
        .iter()
        .find(|i| i.target_id == "colab:colab-main")
        .expect("colab auth_failed item expected");
    let colab_reason = colab_item.format_block_reason(0, HookFormat::Claude);
    assert!(
        colab_reason.contains("colab-main")
            && colab_reason.contains("rway colab login colab-main"),
        "unexpected colab block reason: {colab_reason}"
    );

    // 2. Recording dedup key in auth-remind.json suppresses repeated Stop Hook blocks for same
    //    authFailedEpoch, while `hook pending` still shows it until resolved.
    let mut remind_map = load_auth_remind(&state);
    remind_map
        .entry(format!("agy:orbit:{auth_ep}"))
        .or_default()
        .insert("ctrl-auth-1".to_string(), now);
    save_auth_remind(&state, &remind_map, now);

    let out2 = evaluate_core(&state, &cache, &payload, &cwd, now + 30, EvalMode::Check);
    assert!(
        !out2.items.iter().any(|i| i.target_id == "agy:orbit"),
        "already-reminded auth_failed must be deduplicated in EvalMode::Check"
    );
    let out_pending =
        evaluate_core(&state, &cache, &payload, &cwd, now + 30, EvalMode::Pending);
    assert!(
        out_pending
            .items
            .iter()
            .any(|i| i.target_id == "agy:orbit"),
        "unresolved auth_failed must stay visible in EvalMode::Pending"
    );

    // 3. Clearing authFailedEpoch (re-login) removes items from BOTH Check and Pending and prunes remind file.
    crate::agy_accounts::clear_slot_auth_failed_in(&state, "orbit").unwrap();
    write_json(
        cache.join("colab-status.json"),
        &json!({
            "schemaVersion": 1,
            "account": "colab-main",
            "accounts": [
                {
                    "id": "colab-main",
                    "active": true,
                    "balance": 50.0,
                    "usageRate": 0.0,
                    "activeAssignments": 0
                }
            ],
            "sessions": []
        }),
    )
    .unwrap();

    let out3 = evaluate_core(&state, &cache, &payload, &cwd, now + 60, EvalMode::Check);
    reconcile_auth_remind(&state, &out3.active_auth_fail_keys, now + 60);
    assert!(!out3.items.iter().any(|i| i.category == "auth_failed"));
    let out3_pending =
        evaluate_core(&state, &cache, &payload, &cwd, now + 60, EvalMode::Pending);
    assert!(!out3_pending.items.iter().any(|i| i.category == "auth_failed"));
    assert!(load_auth_remind(&state).is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unread_alert_kinds_matches_events_alert_kinds_including_owner_drop() {
    assert_eq!(UNREAD_ALERT_KINDS, &crate::events::ALERT_KINDS);
    assert!(UNREAD_ALERT_KINDS.contains(&"owner_drop"));
    assert_eq!(kind_label("owner_drop"), "交接投递");
}

#[test]
fn run_state_snapshot_reads_meta_and_dot_markers() {
    let dir = std::env::temp_dir().join(format!(
        "rway-snap-test-{}-{}",
        std::process::id(),
        epoch()
    ));
    let rdir = dir.join("run-1");
    fs::create_dir_all(&rdir).unwrap();
    write_json(
        rdir.join("meta.json"),
        &json!({
            "run": "run-1",
            "mode": "write",
            "caller": "sess-alpha",
            "resultReadAt": "2026-12-04T00:00:00Z",
            "workClosedAt": "2026-12-04T00:01:00Z"
        }),
    )
    .unwrap();
    fs::write(rdir.join(".applied"), r#"{"appliedBy":"manual"}"#).unwrap();
    fs::write(rdir.join(".generate-pending"), "1").unwrap();

    let obj = json!({
        "run": "run-1",
        "state": "delivered",
        "mode": "write",
        "dir": rdir.to_string_lossy(),
    });
    let snap = crate::runs::RunStateSnapshot::from_run_obj(&obj);
    assert_eq!(snap.run_id, "run-1");
    assert_eq!(snap.state, "delivered");
    assert_eq!(snap.caller, "sess-alpha");
    assert!(snap.applied, "manual .applied overrides .generate-pending");
    assert!(snap.result_read);
    assert!(snap.work_closed);
    assert!(!snap.cleaned);
    assert!(!snap.replied);

    let dir_snap = crate::runs::RunStateSnapshot::from_run_dir(&rdir);
    assert_eq!(dir_snap.run_id, "run-1");
    assert_eq!(dir_snap.caller, "sess-alpha");
    assert!(dir_snap.applied);
    assert!(dir_snap.result_read);
    assert!(dir_snap.work_closed);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn verbatim_head_detection_uses_pure_filesystem_without_git() {
    let dir = std::env::temp_dir().join(format!(
        "rway-verbatim-fs-{}-{}",
        std::process::id(),
        epoch()
    ));
    let src = dir.join("repo");
    let rdir = dir.join("run-v1");
    fs::create_dir_all(&src).unwrap();
    fs::create_dir_all(&rdir).unwrap();

    let content = b"hello verbatim\n";
    fs::write(src.join("a.txt"), content).unwrap();
    let hash = sha1_smol::Sha1::from(content).digest().to_string();
    write_json(
        rdir.join("changes.json"),
        &json!({
            "finalEntries": {
                "a.txt": {
                    "mode": "100644",
                    "size": content.len(),
                    "hash": hash,
                }
            }
        }),
    )
    .unwrap();

    let obj = json!({
        "run": "run-v1",
        "mode": "write",
        "state": "delivered",
        "dir": rdir.to_string_lossy(),
    });
    let mut cache = HashMap::new();
    assert!(is_run_verbatim_in_source_head(
        &obj,
        Some(&src),
        &mut cache
    ));

    // Mutate file -> pure filesystem check immediately returns false (fresh cache).
    fs::write(src.join("a.txt"), b"different\n").unwrap();
    let mut cache2 = HashMap::new();
    assert!(!is_run_verbatim_in_source_head(
        &obj,
        Some(&src),
        &mut cache2
    ));

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stop_hook_tier6_goal_idle_and_missing_brief_exemption() {
    let dir = env::temp_dir().join(format!(
        "delegate-hook-goal-idle-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo = dir.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let now = iso_epoch("2026-11-30T12:00:00Z").unwrap();
    let two_hours_ago = format_epoch(now - 7200, false, "%Y-%m-%dT%H:%M:%SZ");
    let caller = "agy:sess-goal";

    let payload = json!({
        "session_id": caller,
        "cwd": repo_str,
    });

    // 1. Goal at round 0 without brief (older than 1h): exempt from `work_missing_brief` and no `goal_idle`.
    let w_goal_r0 = json!({
        "id": "W700",
        "title": "Unstarted goal",
        "repo": repo_str,
        "state": "ready",
        "caller": caller,
        "createdAt": two_hours_ago,
        "stateSince": two_hours_ago,
        "goal": {
            "targetProbe": "false",
            "round": 0,
            "stagnantRounds": 0,
            "status": "active"
        }
    });
    fs::write(state.join("work.jsonl"), format!("{w_goal_r0}\n")).unwrap();
    let out_r0 = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        out_r0.items.is_empty(),
        "round=0 goal should neither fire work_missing_brief nor goal_idle, got: {:?}",
        out_r0.items.iter().map(|i| i.category).collect::<Vec<_>>()
    );

    // 2. Goal at round >= 1, not passed, no active/pending child: fires Tier 6 `goal_idle` with zero cooldown.
    let w_goal_r1 = json!({
        "id": "W700",
        "title": "Running goal",
        "repo": repo_str,
        "state": "ready",
        "caller": caller,
        "createdAt": two_hours_ago,
        "stateSince": two_hours_ago,
        "goal": {
            "targetProbe": "false",
            "round": 1,
            "stagnantRounds": 0,
            "status": "active"
        }
    });
    fs::write(state.join("work.jsonl"), format!("{w_goal_r1}\n")).unwrap();
    let out_r1 = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert_eq!(out_r1.items.len(), 1);
    assert_eq!(out_r1.items[0].priority_tier, 6);
    assert_eq!(out_r1.items[0].category, "goal_idle");
    assert_eq!(out_r1.items[0].work_id_for_cooldown, None);

    // 3. Adding an active child card suppresses `goal_idle`.
    let w_child = json!({
        "id": "W701",
        "title": "Round 2 child",
        "repo": repo_str,
        "state": "active",
        "parent": "W700",
        "caller": caller,
        "createdAt": two_hours_ago,
        "stateSince": two_hours_ago
    });
    fs::write(
        state.join("work.jsonl"),
        format!("{w_goal_r1}\n{w_child}\n"),
    )
    .unwrap();
    let out_busy = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        out_busy.items.iter().all(|i| i.category != "goal_idle"),
        "active child should suppress goal_idle"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn waiter_on_parent_transitively_covers_companion_scout_and_suppresses_premature_delivery() {
    let dir = env::temp_dir().join(format!(
        "delegate-hook-companion-scout-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo = dir.join("repo");
    let runs_dir = repo.join(".local/run/delegate");
    let parent_dir = runs_dir.join("20261208-040000-parent-w");
    let scout_dir = runs_dir.join("20261208-040001-scout-companion");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    fs::create_dir_all(&parent_dir).unwrap();
    fs::create_dir_all(&scout_dir).unwrap();

    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let now = iso_epoch("2026-12-08T04:05:00Z").unwrap();
    let started_at = "2026-12-08T04:00:00Z";
    let caller = "agy:sess-companion";
    let pid = std::process::id();

    let parent_meta = json!({
        "run": "20261208-040000-parent-w",
        "name": "parent-w",
        "mode": "write",
        "top": repo_str,
        "workdir": repo_str,
        "caller": caller,
        "startedAt": started_at,
        "scoutRun": "20261208-040001-scout-companion",
    });
    let scout_meta = json!({
        "run": "20261208-040001-scout-companion",
        "name": "探路-parent-w",
        "mode": "read-only",
        "top": repo_str,
        "workdir": repo_str,
        "caller": caller,
        "startedAt": started_at,
    });
    fs::write(parent_dir.join("meta.json"), parent_meta.to_string()).unwrap();
    fs::write(parent_dir.join("supervisor.pid"), format!("{pid}\n")).unwrap();
    fs::write(
        parent_dir.join("status.json"),
        json!({"run": "20261208-040000-parent-w", "name": "parent-w", "state": "scouting", "mode": "write", "caller": caller}).to_string(),
    )
    .unwrap();

    fs::write(scout_dir.join("meta.json"), scout_meta.to_string()).unwrap();
    fs::write(scout_dir.join("supervisor.pid"), format!("{pid}\n")).unwrap();
    fs::write(
        scout_dir.join("status.json"),
        json!({"run": "20261208-040001-scout-companion", "name": "探路-parent-w", "state": "running", "mode": "read-only", "caller": caller}).to_string(),
    )
    .unwrap();

    // Hold flock on parent's waiter.lock to simulate `rway wait parent-w` without locking scout.
    let (_claimed, waiter_guard) =
        crate::waiting::claim(std::slice::from_ref(&parent_dir), true)
            .expect("acquire parent waiter lock");
    let payload = json!({
        "session_id": caller,
        "cwd": repo_str,
    });

    // 1. Both parent and companion scout are live; only parent has waiter.lock -> scout is transitively covered.
    let out_live = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        out_live.items.is_empty(),
        "companion scout must be transitively covered by parent waiter, got: {:?}",
        out_live
            .items
            .iter()
            .map(|i| (i.category, &i.target_id))
            .collect::<Vec<_>>()
    );

    // 2. Companion scout delivers while parent is still `scouting` preparing to adopt the map ->
    //    suppress premature `unread_delivery` for the companion scout.
    let _ = fs::remove_file(scout_dir.join("supervisor.pid"));
    fs::write(scout_dir.join("exit_code"), "0\n").unwrap();
    fs::write(
        scout_dir.join("summary.json"),
        json!({"state": "answered", "finishedAt": "2026-12-08T04:02:00Z"}).to_string(),
    )
    .unwrap();
    fs::write(
        scout_dir.join("status.json"),
        json!({"run": "20261208-040001-scout-companion", "name": "探路-parent-w", "state": "answered", "mode": "read-only", "caller": caller}).to_string(),
    )
    .unwrap();
    fs::write(
        state.join("events.jsonl"),
        format!(
            "{}\n",
            json!({
                "seq": 10,
                "at": "2026-12-08T04:02:00Z",
                "run": "20261208-040001-scout-companion",
                "repo": repo_str,
                "kind": "delivered",
                "payload": {"name": "探路-parent-w", "mode": "read-only", "state": "answered"}
            })
        ),
    )
    .unwrap();
    fs::write(
        state.join("cursors.json"),
        json!({"default": {"seq": 0}, "callers": {caller: {"seq": 5, "updatedAt": started_at, "readRuns": {}}}}).to_string(),
    )
    .unwrap();

    let out_preparing = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        out_preparing
            .items
            .iter()
            .all(|i| i.target_id != "20261208-040001-scout-companion"),
        "companion scout delivery should be suppressed while parent is scouting, got: {:?}",
        out_preparing
            .items
            .iter()
            .map(|i| (i.category, &i.target_id))
            .collect::<Vec<_>>()
    );

    // 3. Parent crashes and leaves active state without adopting scout ->
    //    companion scout automatically resumes normal unread_delivery alert.
    drop(waiter_guard);
    let _ = fs::remove_file(parent_dir.join("supervisor.pid"));
    fs::write(parent_dir.join("exit_code"), "1\n").unwrap();
    fs::write(
        parent_dir.join("summary.json"),
        json!({"state": "failed", "finishedAt": "2026-12-08T04:03:00Z"}).to_string(),
    )
    .unwrap();
    fs::write(
        parent_dir.join("status.json"),
        json!({"run": "20261208-040000-parent-w", "name": "parent-w", "state": "failed", "mode": "write", "caller": caller}).to_string(),
    )
    .unwrap();

    let out_parent_dead = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        out_parent_dead
            .items
            .iter()
            .any(|i| i.category == "unread_delivery"
                && i.target_id == "20261208-040001-scout-companion"),
        "companion scout should resume unread_delivery once parent crashes, got: {:?}",
        out_parent_dead
            .items
            .iter()
            .map(|i| (i.category, &i.target_id))
            .collect::<Vec<_>>()
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stale_work_events_for_missing_or_dropped_items_are_ignored_and_wid_deduped() {
    let dir = env::temp_dir().join(format!(
        "delegate-hook-work-event-dedup-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo = dir.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(repo.join(".git")).unwrap();
    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let now = iso_epoch("2026-12-08T12:00:00Z").unwrap();
    let ten_hours_ago = format_epoch(now - 10 * 3600, false, "%Y-%m-%dT%H:%M:%SZ");
    let ten_mins_ago = format_epoch(now - 600, false, "%Y-%m-%dT%H:%M:%SZ");
    let caller = "agy:sess-work-dedup";

    let w_dropped = json!({
        "id": "W902",
        "title": "Dropped task",
        "repo": repo_str,
        "state": "done",
        "closedKind": "dropped",
        "caller": caller,
        "createdAt": ten_hours_ago,
        "stateSince": ten_hours_ago,
    });
    let w_stale_ready = json!({
        "id": "W903",
        "title": "Stale ready task",
        "repo": repo_str,
        "state": "ready",
        "brief": "implement feature",
        "caller": caller,
        "createdAt": ten_hours_ago,
        "stateSince": ten_hours_ago,
    });
    let w_fresh_ready = json!({
        "id": "W904",
        "title": "Fresh ready task",
        "repo": repo_str,
        "state": "ready",
        "brief": "implement fresh feature",
        "caller": caller,
        "createdAt": ten_mins_ago,
        "stateSince": ten_mins_ago,
    });
    fs::write(
        state.join("work.jsonl"),
        format!("{w_dropped}\n{w_stale_ready}\n{w_fresh_ready}\n"),
    )
    .unwrap();

    // Events:
    // - W901: missing from work.jsonl -> must be stale
    // - W902: state == "dropped" -> must be stale
    // - W903: ready >8h (already emitted by work table) -> must be deduped against work alert
    // - W904: ready 10m (not emitted by work table) -> emits unread_event with work_id_for_cooldown=Some("W904")
    let ev_lines = [
        json!({"seq": 11, "at": ten_mins_ago, "run": "", "repo": repo_str, "kind": "work_ready", "payload": {"workId": "W901", "name": "Ghost task"}}),
        json!({"seq": 12, "at": ten_mins_ago, "run": "", "repo": repo_str, "kind": "work_stale", "payload": {"workId": "W902", "name": "Dropped task", "state": "dropped"}}),
        json!({"seq": 13, "at": ten_mins_ago, "run": "", "repo": repo_str, "kind": "work_ready", "payload": {"workId": "W903", "name": "Stale ready task"}}),
        json!({"seq": 14, "at": ten_mins_ago, "run": "", "repo": repo_str, "kind": "work_ready", "payload": {"workId": "W904", "name": "Fresh ready task"}}),
    ];
    fs::write(
        state.join("events.jsonl"),
        ev_lines
            .iter()
            .map(|v| format!("{v}\n"))
            .collect::<String>(),
    )
    .unwrap();
    fs::write(
        state.join("cursors.json"),
        json!({"default": {"seq": 0}, "callers": {caller: {"seq": 10, "updatedAt": ten_mins_ago, "readRuns": {}}}}).to_string(),
    )
    .unwrap();

    let payload = json!({
        "session_id": caller,
        "cwd": repo_str,
    });
    let out = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);

    assert!(
        out.items.iter().all(|i| i.target_id != "W901"),
        "missing W901 event must be ignored as stale"
    );
    assert!(
        out.items.iter().all(|i| i.target_id != "W902"),
        "dropped W902 event must be ignored as stale"
    );
    let w903_items: Vec<_> = out.items.iter().filter(|i| i.target_id == "W903").collect();
    assert_eq!(
        w903_items.len(),
        1,
        "W903 must not emit duplicate work + unread_event alerts: {:?}",
        w903_items
            .iter()
            .map(|i| (i.hook_kind, i.category))
            .collect::<Vec<_>>()
    );
    assert_eq!(w903_items[0].hook_kind, "work");

    let w904_items: Vec<_> = out.items.iter().filter(|i| i.target_id == "W904").collect();
    assert_eq!(w904_items.len(), 1);
    assert_eq!(w904_items[0].category, "unread_event");
    assert_eq!(
        w904_items[0].work_id_for_cooldown.as_deref(),
        Some("W904")
    );

    let _ = fs::remove_dir_all(&dir);
}

static HOOK_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn epoch_iso(ts: i64) -> String {
    format_epoch(ts, false, "%Y-%m-%dT%H:%M:%SZ")
}

struct EnvRestore(&'static str, Option<String>);
impl Drop for EnvRestore {
    fn drop(&mut self) {
        match &self.1 {
            Some(v) => env::set_var(self.0, v),
            None => env::remove_var(self.0),
        }
    }
}

#[test]
fn worktree_cwd_resolves_to_main_repo_without_misclassifying_submodule() {
    let dir = env::temp_dir().join(format!(
        "rway-hook-wt-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let main_repo = dir.join("main-repo");
    let wt_common = dir.join("wt-common");
    let wt_fallback = dir.join("wt-fallback");
    let submod = main_repo.join("third_party/sub");
    let state = dir.join("state");
    let cache = dir.join("cache");
    fs::create_dir_all(main_repo.join(".git/worktrees/wt1")).unwrap();
    fs::create_dir_all(main_repo.join(".git/modules/sub")).unwrap();
    fs::create_dir_all(main_repo.join(".local/run/delegate")).unwrap();
    fs::create_dir_all(wt_common.join("nested")).unwrap();
    fs::create_dir_all(&wt_fallback).unwrap();
    fs::create_dir_all(&submod).unwrap();
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();

    let main_canon = fs::canonicalize(&main_repo).unwrap();
    fs::write(main_repo.join(".git/worktrees/wt1/commondir"), "../..\n").unwrap();
    fs::write(
        wt_common.join(".git"),
        format!("gitdir: {}\n", main_canon.join(".git/worktrees/wt1").display()),
    )
    .unwrap();
    fs::write(
        wt_fallback.join(".git"),
        format!("gitdir: {}/.git/worktrees/wt2\n", main_canon.display()),
    )
    .unwrap();
    fs::write(
        submod.join(".git"),
        format!("gitdir: {}\n", main_canon.join(".git/modules/sub").display()),
    )
    .unwrap();

    assert_eq!(
        git_toplevel_pure(&wt_common.join("nested").to_string_lossy()),
        Some(main_canon.clone())
    );
    assert_eq!(
        git_toplevel_pure(&wt_fallback.to_string_lossy()),
        Some(main_canon.clone())
    );
    assert_eq!(
        git_toplevel_pure(&submod.to_string_lossy()),
        Some(fs::canonicalize(&submod).unwrap())
    );

    fs::write(
        state.join("repos.json"),
        json!({"repos": {"main": {"repo": main_canon.to_string_lossy(), "runs": main_canon.join(".local/run/delegate").to_string_lossy()}}})
            .to_string(),
    )
    .unwrap();
    let discovered = discover_repos(
        &state,
        &cache,
        &wt_common.to_string_lossy(),
        &HashMap::new(),
        false,
    );
    assert!(
        discovered.iter().any(|r| r.is_current
            && r.repo_root.as_deref().map(|p| norm_path_str(&p.to_string_lossy()))
                == Some(norm_path_str(&main_canon.to_string_lossy()))),
        "linked worktree cwd must resolve main repo as is_current"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stop_hook_cross_repo_five_blocking_paths_and_table_warnings_isolated_by_default() {
    let _env_guard = HOOK_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = env::temp_dir().join(format!(
        "rway-hook-5paths-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo_cur = dir.join("repo-cur");
    let repo_other = dir.join("repo-other");
    let runs_other = repo_other.join(".local/run/delegate");
    let drop_other = repo_other.join("owner-drop");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(repo_cur.join(".git")).unwrap();
    fs::create_dir_all(repo_cur.join(".local/run/delegate")).unwrap();
    fs::create_dir_all(repo_other.join(".git")).unwrap();
    fs::create_dir_all(&runs_other).unwrap();
    fs::create_dir_all(&drop_other).unwrap();
    fs::create_dir_all(repo_other.join(".local/tables")).unwrap();

    let cur_str = norm_path_str(&repo_cur.to_string_lossy());
    let other_str = norm_path_str(&repo_other.to_string_lossy());
    let now: i64 = 1_760_000_000;
    let old_iso = epoch_iso(now - 3600);
    let fresh_iso = epoch_iso(now - 60);
    let ctrl_cur = "sess-cur-5p";
    let ctrl_dead = "sess-dead-5p";

    fs::write(
        state.join("sessions.json"),
        json!({
            ctrl_cur: {"lastSeenAt": fresh_iso, "cwd": cur_str, "repos": [cur_str], "tty": "/dev/pts/1"},
            ctrl_dead: {"lastSeenAt": epoch_iso(now - 10 * 3600), "cwd": other_str, "repos": [other_str], "tty": "/dev/pts/2"},
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        state.join("repos.json"),
        json!({"repos": {"other": {"repo": other_str, "runs": runs_other.to_string_lossy()}}}).to_string(),
    )
    .unwrap();

    // 1) stall_unmerged in repo_other
    let r_stall = runs_other.join("20261209-100000-stall");
    fs::create_dir_all(&r_stall).unwrap();
    fs::write(
        r_stall.join("meta.json"),
        json!({"run": "20261209-100000-stall", "name": "stall-other", "mode": "write", "caller": ctrl_dead, "startedAt": old_iso, "top": other_str}).to_string(),
    ).unwrap();
    fs::write(
        r_stall.join("summary.json"),
        json!({"state": "delivered", "finishedAt": old_iso, "files": ["src/a.rs"], "changes": {"files": 1, "added": 5, "deleted": 0}}).to_string(),
    ).unwrap();
    fs::write(r_stall.join("exit_code"), "0\n").unwrap();
    fs::write(r_stall.join("result.md"), "done\n").unwrap();

    // 4) stall_owner_drop + 5) table_high + invalid table in repo_other
    fs::write(
        repo_other.join(".delegate.json"),
        json!({
            "ownerDrop": ["owner-drop/"],
            "tables": [
                {"id": "t-ok", "title": "Other Table", "snapshotPath": ".local/tables/ok.json", "hook": "high"},
                {"id": "t-bad", "title": "Bad Table", "snapshotPath": ".local/tables/bad.json", "hook": "high"}
            ]
        })
        .to_string(),
    ).unwrap();
    let _ = crate::owner_drop::sync_locked(&state, &mut Vec::new(), Some(&fs::canonicalize(&repo_other).unwrap()));
    fs::write(drop_other.join("Q701-reply.txt"), "approved\n").unwrap();
    fs::write(
        repo_other.join(".local/tables/ok.json"),
        json!({
            "version": 1, "updatedAt": fresh_iso, "staleAfterSeconds": 3600, "summary": "gpu hung",
            "alerts": [{"id": "a1", "severity": "high", "message": "gpu hung", "next": "check gpu", "workId": "W704"}]
        })
        .to_string(),
    ).unwrap();
    fs::write(repo_other.join(".local/tables/bad.json"), "{broken json").unwrap();

    // Work items for 1..5 in repo_other
    let works = [
        json!({"id": "W700", "title": "Downstream of stall run", "repo": other_str, "state": "blocked", "waitOn": ["run_applied:20261209-100000-stall"], "caller": ctrl_dead, "createdAt": old_iso, "stateSince": old_iso}),
        json!({"id": "W701", "title": "Apply conflict", "repo": other_str, "state": "attention", "applyConflicts": ["src/a.rs"], "caller": ctrl_dead, "createdAt": old_iso, "stateSince": old_iso}),
        json!({"id": "W701B", "title": "Blocked by conflict", "repo": other_str, "state": "blocked", "waitOn": ["work_closed:W701"], "caller": ctrl_dead, "createdAt": old_iso, "stateSince": old_iso}),
        json!({"id": "W702", "title": "Verify blocking", "repo": other_str, "state": "verify", "caller": ctrl_dead, "createdAt": old_iso, "stateSince": old_iso}),
        json!({"id": "W702B", "title": "Blocked by verify", "repo": other_str, "state": "blocked", "waitOn": ["work_closed:W702"], "caller": ctrl_dead, "createdAt": old_iso, "stateSince": old_iso}),
        json!({"id": "Q701", "title": "Owner Q", "repo": other_str, "state": "ready", "owner": {"kind": "act", "ask": "drop file", "recommendation": "r", "ifUndecided": "u", "cost": "c"}, "caller": ctrl_dead, "createdAt": old_iso, "stateSince": old_iso}),
        json!({"id": "W703", "title": "Blocked by Q701", "repo": other_str, "state": "blocked", "waitOn": ["owner:Q701"], "caller": ctrl_dead, "createdAt": old_iso, "stateSince": old_iso}),
        json!({"id": "W704", "title": "Table bound", "repo": other_str, "state": "active", "caller": ctrl_dead, "createdAt": old_iso, "stateSince": old_iso}),
        json!({"id": "W704B", "title": "Blocked by W704", "repo": other_str, "state": "blocked", "waitOn": ["work_closed:W704"], "caller": ctrl_dead, "createdAt": old_iso, "stateSince": old_iso}),
    ];
    fs::write(state.join("work.jsonl"), works.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();

    let payload = json!({"session_id": ctrl_cur, "cwd": cur_str});
    let out_default = evaluate_core(&state, &cache, &payload, &cur_str, now, EvalMode::Check);
    assert!(out_default.items.is_empty(), "default Check must block all 5 cross-repo paths: {:?}", out_default.items.iter().map(|i| (i.category, &i.target_id)).collect::<Vec<_>>());
    assert!(out_default.table_warnings.is_empty(), "default Check must suppress cross-repo invalid table warnings");

    let _restore = EnvRestore("DELEGATE_STOP_HOOK_CROSS_REPO_PENETRATE", env::var("DELEGATE_STOP_HOOK_CROSS_REPO_PENETRATE").ok());
    env::set_var("DELEGATE_STOP_HOOK_CROSS_REPO_PENETRATE", "1");
    let out_pen = evaluate_core(&state, &cache, &payload, &cur_str, now, EvalMode::Check);
    for cat in ["stall_unmerged", "work_apply_conflict", "stall_verify", "stall_owner_drop", "table_high"] {
        assert!(out_pen.items.iter().any(|i| i.category == cat), "escape hatch must re-enable {cat}");
    }
    assert!(!out_pen.table_warnings.is_empty(), "escape hatch must surface cross-repo table_warnings");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn stop_hook_same_terminal_empty_repo_claimed_and_missing_run_events_isolated() {
    let _env_guard = HOOK_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = env::temp_dir().join(format!(
        "rway-hook-edge-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo_cur = dir.join("repo-cur");
    let repo_other = dir.join("repo-other");
    let runs_other = repo_other.join(".local/run/delegate");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(repo_cur.join(".git")).unwrap();
    fs::create_dir_all(repo_cur.join(".local/run/delegate")).unwrap();
    fs::create_dir_all(repo_other.join(".git")).unwrap();
    fs::create_dir_all(&runs_other).unwrap();

    let cur_str = norm_path_str(&repo_cur.to_string_lossy());
    let other_str = norm_path_str(&repo_other.to_string_lossy());
    let now: i64 = 1_760_000_000;
    let old_iso = epoch_iso(now - 10 * 3600);
    let recent_iso = epoch_iso(now - 300);
    let future_iso = epoch_iso(now + 3600);
    let ctrl_cur = "sess-cur-edge";
    let ctrl_dead_same_tty = "sess-dead-same-tty";

    // Same tty `/dev/pts/9` across different repos
    fs::write(
        state.join("sessions.json"),
        json!({
            ctrl_cur: {"lastSeenAt": recent_iso, "cwd": cur_str, "repos": [cur_str], "tty": "/dev/pts/9"},
            ctrl_dead_same_tty: {"lastSeenAt": old_iso, "cwd": other_str, "repos": [other_str], "tty": "/dev/pts/9"},
        })
        .to_string(),
    ).unwrap();
    fs::write(
        state.join("repos.json"),
        json!({"repos": {"other": {"repo": other_str, "runs": runs_other.to_string_lossy()}}}).to_string(),
    ).unwrap();
    fs::write(
        state.join("cursors.json"),
        json!({"default": {"seq": 0}, "callers": {ctrl_cur: {"seq": 1, "updatedAt": recent_iso, "readRuns": {}}}}).to_string(),
    ).unwrap();

    // Dead same-tty run in repo_other (questioning, so adoptable if same_terminal leaked)
    let r_adopt = runs_other.join("20261209-100000-adopt");
    fs::create_dir_all(&r_adopt).unwrap();
    fs::write(
        r_adopt.join("meta.json"),
        json!({"run": "20261209-100000-adopt", "name": "adopt-other", "mode": "write", "caller": ctrl_dead_same_tty, "startedAt": old_iso, "top": other_str}).to_string(),
    ).unwrap();
    fs::write(
        r_adopt.join("summary.json"),
        json!({"state": "delivered", "question": true, "finishedAt": old_iso}).to_string(),
    ).unwrap();
    fs::write(r_adopt.join("exit_code"), "0\n").unwrap();

    // Empty-repo work items + claimed items
    let works = [
        json!({"id": "W801", "title": "Empty repo other caller", "repo": "", "state": "verify", "caller": ctrl_dead_same_tty, "createdAt": old_iso, "stateSince": old_iso}),
        json!({"id": "W802", "title": "Empty repo own caller", "repo": "", "state": "verify", "caller": ctrl_cur, "createdAt": old_iso, "stateSince": old_iso}),
        json!({"id": "W803", "title": "Claimed in other repo", "repo": other_str, "state": "active", "caller": ctrl_dead_same_tty, "claimNote": "busy", "claimAt": recent_iso, "claimUntil": future_iso, "createdAt": old_iso, "stateSince": old_iso}),
        json!({"id": "W804", "title": "Claimed in cur repo", "repo": cur_str, "state": "active", "caller": ctrl_dead_same_tty, "claimNote": "local", "claimAt": recent_iso, "claimUntil": future_iso, "createdAt": old_iso, "stateSince": old_iso}),
    ];
    fs::write(state.join("work.jsonl"), works.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();

    // Unread events: archived missing run_obj in repo_other + empty-repo work_ready from other caller
    let evs = [
        json!({"seq": 2, "at": recent_iso, "run": "20261209-090000-archived", "repo": other_str, "kind": "delivered", "payload": {"name": "archived-other"}}),
        json!({"seq": 3, "at": recent_iso, "run": "", "repo": "", "kind": "work_ready", "payload": {"workId": "W801", "name": "Empty repo other"}}),
    ];
    fs::write(state.join("events.jsonl"), evs.iter().map(|v| format!("{v}\n")).collect::<String>()).unwrap();

    let payload = json!({"session_id": ctrl_cur, "cwd": cur_str});
    let out = evaluate_core(&state, &cache, &payload, &cur_str, now, EvalMode::Check);

    assert!(!out.items.iter().any(|i| i.category == "adopt"), "same_terminal across repos must not emit adopt");
    assert!(!out.items.iter().any(|i| i.target_id == "W801"), "empty-repo other-caller item/event must be filtered");
    assert!(out.items.iter().any(|i| i.target_id == "W802"), "empty-repo own item must remain visible");
    assert!(!out.items.iter().any(|i| i.target_id == "20261209-090000-archived"), "missing run_obj cross-repo event must not leak");
    assert!(!out.claimed_items.iter().any(|c| c.target == "W803"), "claimed_items must exclude other-repo other-caller items");
    assert!(out.claimed_items.iter().any(|c| c.target == "W804"), "claimed_items must keep current-repo items");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn missing_brief_downstream_unlock_respects_state_since_grace_and_skips_tier4_work_ready() {
    let _env_guard = HOOK_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = env::temp_dir().join(format!(
        "rway-hook-w820-missing-brief-{}-{}",
        std::process::id(),
        now_ns()
    ));
    let state = dir.join("state");
    let cache = dir.join("cache");
    let repo = dir.join("repo");
    fs::create_dir_all(&state).unwrap();
    fs::create_dir_all(&cache).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let repo_str = repo.to_string_lossy().into_owned();

    let caller = "agy:conv-w820";
    let now = iso_epoch("2026-12-11T12:00:00Z").unwrap();
    let created_2h_ago = "2026-12-11T10:00:00Z";
    let created_3h_ago = "2026-12-11T09:00:00Z";
    let ready_65m_ago = "2026-12-11T10:55:00Z";
    let unlocked_60s_ago = "2026-12-11T11:59:00Z";

    write_json(
        state.join("cursors.json"),
        &json!({"callers": {caller: {"seq": 10, "updatedAt": unlocked_60s_ago, "readRuns": {}}}}),
    )
    .unwrap();

    // 1. Downstream card created 2h ago, unlocked 60s ago, no brief & no auto_dispatch,
    //    with an unread `work_ready` event -> must NOT block in Stop hook.
    let w821 = json!({
        "id": "W821",
        "title": "无 brief 刚解锁下游卡",
        "repo": repo_str,
        "state": "ready",
        "caller": caller,
        "createdAt": created_2h_ago,
        "updatedAt": unlocked_60s_ago,
        "stateSince": unlocked_60s_ago,
    });
    fs::write(state.join("work.jsonl"), format!("{w821}\n")).unwrap();
    fs::write(
        state.join("events.jsonl"),
        format!(
            "{}\n",
            json!({
                "seq": 11,
                "at": unlocked_60s_ago,
                "run": "",
                "repo": repo_str,
                "kind": "work_ready",
                "payload": {"workId": "W821", "name": "无 brief 刚解锁下游卡"},
            })
        ),
    )
    .unwrap();
    fs::write(state.join("events.seq"), "11\n").unwrap();

    let payload = json!({"cwd": repo_str, "session_id": caller});
    let out1 = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        out1.items.is_empty(),
        "newly unlocked missing-brief card with work_ready event must not block, got: {:?}",
        out1.items
            .iter()
            .map(|i| (i.priority_tier, i.category, &i.target_id))
            .collect::<Vec<_>>()
    );

    // 2. Downstream card WITH brief (W822) and card WITH autoDispatch (W823) still surface
    //    their Tier 4 `work_ready` unread_event promptly.
    let w822 = json!({
        "id": "W822",
        "title": "有 brief 刚解锁下游卡",
        "repo": repo_str,
        "state": "ready",
        "brief": "docs/w822.md",
        "caller": caller,
        "createdAt": created_2h_ago,
        "updatedAt": unlocked_60s_ago,
        "stateSince": unlocked_60s_ago,
    });
    let w823 = json!({
        "id": "W823",
        "title": "开启 auto_dispatch 刚解锁下游卡",
        "repo": repo_str,
        "state": "ready",
        "autoDispatch": {"promptFile": "docs/w823.md", "startArgs": [], "cwd": repo_str, "repo": repo_str, "runsDir": "", "caller": caller, "dispatchedRun": ""},
        "caller": caller,
        "createdAt": created_2h_ago,
        "updatedAt": unlocked_60s_ago,
        "stateSince": unlocked_60s_ago,
    });
    fs::write(state.join("work.jsonl"), format!("{w821}\n{w822}\n{w823}\n")).unwrap();
    let evs2 = [
        json!({"seq": 11, "at": unlocked_60s_ago, "run": "", "repo": repo_str, "kind": "work_ready", "payload": {"workId": "W821", "name": "无 brief 刚解锁下游卡"}}),
        json!({"seq": 12, "at": unlocked_60s_ago, "run": "", "repo": repo_str, "kind": "work_ready", "payload": {"workId": "W822", "name": "有 brief 刚解锁下游卡"}}),
        json!({"seq": 13, "at": unlocked_60s_ago, "run": "", "repo": repo_str, "kind": "work_ready", "payload": {"workId": "W823", "name": "开启 auto_dispatch 刚解锁下游卡"}}),
    ];
    fs::write(
        state.join("events.jsonl"),
        evs2.iter().map(|v| format!("{v}\n")).collect::<String>(),
    )
    .unwrap();
    fs::write(state.join("events.seq"), "13\n").unwrap();

    let out2 = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    assert!(
        !out2.items.iter().any(|i| i.target_id == "W821"),
        "W821 must stay suppressed during 1h grace"
    );
    assert!(
        out2.items
            .iter()
            .any(|i| i.priority_tier == 4 && i.category == "unread_event" && i.target_id == "W822"),
        "W822 (with brief) must surface Tier 4 work_ready"
    );
    assert!(
        out2.items
            .iter()
            .any(|i| i.priority_tier == 4 && i.category == "unread_event" && i.target_id == "W823"),
        "W823 (with auto_dispatch) must surface Tier 4 work_ready"
    );

    // 3. Missing-brief card in `ready` for >1h (stateSince = 65m ago, createdAt = 3h ago)
    //    must surface as Tier 8 `work_missing_brief` with wait_secs measured from stateSince (65m).
    //    Also verify fallback to createdAt when stateSince is empty (W825).
    let w824 = json!({
        "id": "W824",
        "title": "超 1h 宽限期无 brief 卡",
        "repo": repo_str,
        "state": "ready",
        "caller": caller,
        "createdAt": created_3h_ago,
        "updatedAt": ready_65m_ago,
        "stateSince": ready_65m_ago,
    });
    let w825 = json!({
        "id": "W825",
        "title": "缺 stateSince 回退 createdAt 卡",
        "repo": repo_str,
        "state": "ready",
        "caller": caller,
        "createdAt": created_2h_ago,
        "updatedAt": created_2h_ago,
    });
    fs::write(state.join("work.jsonl"), format!("{w824}\n{w825}\n")).unwrap();
    fs::write(
        state.join("events.jsonl"),
        format!(
            "{}\n",
            json!({"seq": 14, "at": ready_65m_ago, "run": "", "repo": repo_str, "kind": "work_ready", "payload": {"workId": "W824", "name": "超 1h 宽限期无 brief 卡"}})
        ),
    )
    .unwrap();
    fs::write(state.join("events.seq"), "14\n").unwrap();

    let out3 = evaluate_core(&state, &cache, &payload, &repo_str, now, EvalMode::Check);
    let w824_item = out3
        .items
        .iter()
        .find(|i| i.target_id == "W824")
        .expect("W824 past 1h ready grace must surface in Tier 8");
    assert_eq!(w824_item.priority_tier, 8);
    assert_eq!(w824_item.category, "work_missing_brief");
    assert_eq!(w824_item.wait_secs, 65 * 60);

    let w825_item = out3
        .items
        .iter()
        .find(|i| i.target_id == "W825")
        .expect("W825 without stateSince must fall back to createdAt");
    assert_eq!(w825_item.priority_tier, 8);
    assert_eq!(w825_item.category, "work_missing_brief");
    assert_eq!(w825_item.wait_secs, 2 * 3600);

    let _ = fs::remove_dir_all(&dir);
}
