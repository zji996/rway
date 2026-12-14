use super::*;

fn mk_account(id: &str, email: &str, active: bool, auth_failed: bool) -> AgyAccountItem {
    let quota = auth_failed.then(|| AccountRealQuota {
        ok: false,
        auth_failed_epoch: 1_796_184_000,
        error: Some("401 Unauthorized".to_string()),
        ..AccountRealQuota::default()
    });
    AgyAccountItem {
        id: id.to_string(),
        email: email.to_string(),
        label: String::new(),
        active,
        added_at: String::new(),
        last_used_at: String::new(),
        last_synced_at: String::new(),
        token_expires_at: String::new(),
        file_count: 4,
        files: Vec::new(),
        source: String::new(),
        usage: AccountUsageStats::default(),
        quota,
        quota_note: None,
        quota_estimate: None,
    }
}

fn mk_quota_app(
    auto_enabled: bool,
    live_slot: Option<&str>,
    accounts: Vec<AgyAccountItem>,
    running_agy: Vec<RunningAgyProc>,
    rate_shifts: Vec<QuotaRateShiftItem>,
) -> App {
    let active = accounts.iter().find(|a| a.active).map(|a| a.id.clone());
    let snap = AppSnapshot {
        agy_accounts: AgyAccountsState {
            active,
            live_slot: live_slot.map(str::to_string),
            accounts,
            running_agy,
            auto_switch: AgyAutoSwitchInfo {
                enabled: auto_enabled,
                ..AgyAutoSwitchInfo::default()
            },
            rate_shifts,
            ..AgyAccountsState::default()
        },
        ..AppSnapshot::default()
    };
    let mut app = App::new(snap, PathBuf::from("delegate"), PathBuf::from("."), 5);
    app.tab = ViewTab::Quota;
    app
}

#[test]
fn key_a_guards_already_auto_and_fewer_than_two_available_slots() {
    // 1. Fewer than 2 healthy slots (1 healthy + 1 auth_failed) -> toast, no modal.
    let mut app_one = mk_quota_app(
        false,
        Some("alpha"),
        vec![
            mk_account("alpha", "alpha@example.test", true, false),
            mk_account("broken", "broken@example.test", false, true),
        ],
        vec![],
        vec![],
    );
    app_one.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert_eq!(app_one.overlay, Overlay::None);
    assert_eq!(
        app_one.toast.as_ref().map(|(m, _)| m.as_str()),
        Some("开启 auto 负载均衡需要至少 2 个可用槽位")
    );

    // 2. Already in auto mode -> toast, no modal.
    let mut app_auto = mk_quota_app(
        true,
        Some("nova"),
        vec![
            mk_account("alpha", "alpha@example.test", true, false),
            mk_account("nova", "nova@example.test", false, false),
        ],
        vec![],
        vec![],
    );
    app_auto.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert_eq!(app_auto.overlay, Overlay::None);
    assert_eq!(
        app_auto.toast.as_ref().map(|(m, _)| m.as_str()),
        Some("委派当前已是 auto 负载均衡")
    );

    // 3. Fixed mode with >= 2 healthy slots -> opens ConfirmAccountSwitch("auto") from any row.
    let mut app_fixed = mk_quota_app(
        false,
        Some("nova"),
        vec![
            mk_account("alpha", "alpha@example.test", true, false),
            mk_account("nova", "nova@example.test", false, false),
        ],
        vec![],
        vec![],
    );
    app_fixed.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)); // on `nova`
    app_fixed.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
    assert!(matches!(
        app_fixed.overlay,
        Overlay::ConfirmAccountSwitch { ref id, .. } if id == "auto"
    ));
    assert_eq!(
        app_fixed.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        AppAction::SwitchAgyAccount("auto".to_string())
    );
}

#[test]
fn filter_input_supports_terminal_word_editing_shortcuts() {
    let mut app = App::new(
        AppSnapshot::default(),
        PathBuf::from("rway"),
        PathBuf::from("."),
        5,
    );

    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE)),
        AppAction::Redraw
    );
    for c in "alpha beta".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(
        KeyCode::Char('w'),
        KeyModifiers::CONTROL,
    ));
    assert_eq!(app.filter, "alpha ");

    app.handle_key(KeyEvent::new(
        KeyCode::Char('u'),
        KeyModifiers::CONTROL,
    ));
    assert!(app.filter.is_empty());
    assert!(app.filter_mode);
}

#[test]
fn key_m_and_c_handle_host_switch_force_and_rate_shift_ack() {
    let bare_proc = RunningAgyProc {
        pid: 9001,
        run: None,
        run_name: None,
        repo: None,
        tier: None,
        mode: None,
        role: None,
        round: None,
        account: Some("nova".to_string()),
        cmdline: "agy".to_string(),
    };
    let shift = QuotaRateShiftItem {
        account: "alpha".to_string(),
        pool: "gemini".to_string(),
        pool_label: "Gemini".to_string(),
        window: "weekly".to_string(),
        window_label: "周额度".to_string(),
        baseline_rate: 2_000_000,
        current_rate: 1_000_000,
        acked: false,
        ..QuotaRateShiftItem::default()
    };
    let mut app = mk_quota_app(
        false,
        Some("nova"),
        vec![
            mk_account("alpha", "alpha@example.test", true, false),
            mk_account("nova", "nova@example.test", false, false),
        ],
        vec![bare_proc],
        vec![shift],
    );

    // Selected row is `alpha`: `c` acks `alpha`'s rate shift.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)),
        AppAction::AckQuotaRateShift(Some("alpha".to_string()))
    );

    // `m` on `alpha` opens host login modal with bare_running_count=1 and force_suggested=true.
    app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
    assert!(matches!(
        app.overlay,
        Overlay::ConfirmHostLoginSwitch {
            ref id,
            bare_running_count: 1,
            ref current_host,
            force_suggested: true,
            ..
        } if id == "alpha" && current_host == "nova"
    ));
    // `f` emits force=true.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE)),
        AppAction::SwitchAgyHostLogin {
            id: "alpha".to_string(),
            force: true,
        }
    );
    app.switching_account = None;

    // `m` on `nova` (already host) without pending -> toast.
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
    assert_eq!(app.overlay, Overlay::None);
    assert_eq!(
        app.toast.as_ref().map(|(m, _)| m.as_str()),
        Some("nova 已是当前主控登录")
    );

    // `m` on `nova` (already host) WITH pending_host_login -> directly emits SwitchAgyHostLogin to cancel pending.
    app.snapshot.agy_accounts.pending_host_login = Some("alpha".to_string());
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE)),
        AppAction::SwitchAgyHostLogin {
            id: "nova".to_string(),
            force: false,
        }
    );
    assert_eq!(app.overlay, Overlay::None);
    app.switching_account = None;
    app.snapshot.agy_accounts.pending_host_login = None;

    // `m` on `auto` row -> toast; `c` on `auto` row -> ack all.
    app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char('m'), KeyModifiers::NONE));
    assert_eq!(app.overlay, Overlay::None);
    assert_eq!(
        app.toast.as_ref().map(|(m, _)| m.as_str()),
        Some("主控登录不支持 auto，请先选中具体账号再按 m")
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)),
        AppAction::AckQuotaRateShift(None)
    );
}

#[test]
fn build_work_next_command_accepts_both_rway_and_delegate_prefixes() {
    let bin = Path::new("/usr/local/bin/rway");
    let cwd = Path::new("/tmp/repo");

    let w_rway = WorkItem {
        id: "W010".to_string(),
        next: "rway start --work W010 --prompt-file docs/w010.md".to_string(),
        ..Default::default()
    };
    assert_eq!(
        build_work_next_command(bin, cwd, &w_rway),
        "/usr/local/bin/rway start --work W010 --prompt-file docs/w010.md"
    );

    let w_legacy = WorkItem {
        id: "W011".to_string(),
        next: "delegate work close W011 --evidence \"ok\"".to_string(),
        ..Default::default()
    };
    assert_eq!(
        build_work_next_command(bin, cwd, &w_legacy),
        "/usr/local/bin/rway work close W011 --evidence \"ok\""
    );
}

#[test]
fn first_run_untracked_host_auto_focuses_quota_and_u_imports_while_enter_only_views_detail() {
    let snap = AppSnapshot {
        agy_accounts: AgyAccountsState {
            mode: "fixed".to_string(),
            active: None,
            live_email: "alice@example.test".to_string(),
            live_has_core_token: true,
            accounts: vec![],
            ..AgyAccountsState::default()
        },
        ..AppSnapshot::default()
    };
    let mut app = App::new(snap, PathBuf::from("rway"), PathBuf::from("."), 5);
    assert_eq!(app.tab, ViewTab::Quota);
    assert_eq!(app.selected_account_row(), Some(AccountRow::UntrackedHost));
    // Enter must NEVER trigger import; it only shifts focus to Detail.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        AppAction::Redraw
    );
    assert_eq!(app.focus, FocusPane::Detail);
    // `u` explicitly imports and activates the untracked host login.
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE)),
        AppAction::ImportHostAgyAccount
    );
}

#[test]
fn first_run_inactive_slots_auto_focus_quota_and_u_opens_switch_confirm_while_enter_views_detail() {
    let snap = AppSnapshot {
        agy_accounts: AgyAccountsState {
            mode: "fixed".to_string(),
            active: None,
            accounts: vec![
                mk_account("alpha", "alpha@example.test", false, false),
                mk_account("beta", "beta@example.test", false, false),
            ],
            ..AgyAccountsState::default()
        },
        ..AppSnapshot::default()
    };
    let mut app = App::new(snap, PathBuf::from("rway"), PathBuf::from("."), 5);
    assert_eq!(app.tab, ViewTab::Quota);
    assert_eq!(app.selected_account_row(), Some(AccountRow::Slot(0)));
    // Enter only moves focus to Detail and never opens a switch modal.
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(app.overlay, Overlay::None);
    assert_eq!(app.focus, FocusPane::Detail);
    // `u` opens confirm modal for alpha; Enter inside modal confirms.
    app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
    assert!(matches!(
        app.overlay,
        Overlay::ConfirmAccountSwitch { ref id, .. } if id == "alpha"
    ));
    // Second Enter confirms and emits SwitchAgyAccount("alpha")
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        AppAction::SwitchAgyAccount("alpha".to_string())
    );
}

#[test]
fn gpu_state_sync_preserves_across_collect_snapshot_probe_error_and_clamps_overlay() {
    use crate::tui::colab::ColabState;
    use crate::tui::gpu::{GpuDevice, GpuNodeState, GpuState};

    let mk_dev = |id: &str| GpuDevice {
        id: id.to_string(),
        host: "gpu-box".to_string(),
        name: "RTX 3080 20GB".to_string(),
        short_name: "3080".to_string(),
        state: GpuNodeState::Ready,
        online: true,
        ..GpuDevice::default()
    };
    let three = GpuState {
        devices: vec![
            mk_dev("gpu-box-3080-0"),
            mk_dev("gpu-box-3080-1"),
            mk_dev("local-170hx"),
        ],
        stale: false,
        ..GpuState::default()
    };

    let mut app = App::new(
        AppSnapshot::default(),
        PathBuf::from("rway"),
        PathBuf::from("."),
        5,
    );
    app.colab = Some(ColabState::default());

    // 1. Snapshot with gpus populates app.gpu
    let snap_with_gpu = AppSnapshot {
        alerts_from_snapshot: true,
        gpus: Some(three.clone()),
        ..AppSnapshot::default()
    };
    app.apply_snapshot(snap_with_gpu, true);
    assert_eq!(app.gpu.as_ref().map(|g| g.devices.len()), Some(3));

    // 2. Fallback / `--repo` collect_snapshot (`alerts_from_snapshot == false`, `gpus == None`)
    //    must NOT wipe the managed GPU node table!
    let snap_collect = AppSnapshot {
        alerts_from_snapshot: false,
        gpus: None,
        refreshed_at: "03:00:01".to_string(),
        ..AppSnapshot::default()
    };
    app.apply_snapshot(snap_collect, true);
    assert_eq!(app.gpu.as_ref().map(|g| g.devices.len()), Some(3));

    // 3. First background probe failure (`state = None, error = Some(...)`) preserves snapshot-loaded
    //    GPU table marked stale instead of clearing to None, and dedicated refresh emits toast even
    //    when Colab is also configured!
    app.apply_gpu_refresh(None, Some("超时 (>10s)".to_string()), true, true);
    let kept = app.gpu.as_ref().expect("gpu table must survive probe failure");
    assert_eq!(kept.devices.len(), 3);
    assert!(kept.stale);
    assert_eq!(kept.last_error.as_deref(), Some("超时 (>10s)"));
    assert!(
        app.toast
            .as_ref()
            .is_some_and(|(m, _)| m.contains("GPU 刷新失败") && m.contains("超时")),
        "dedicated RefreshGpu should toast even when colab is present: {:?}",
        app.toast
    );

    // Dedicated successful refresh also emits toast with Colab present
    app.apply_gpu_refresh(Some(three.clone()), None, true, true);
    assert!(
        app.toast
            .as_ref()
            .is_some_and(|(m, _)| m.contains("GPU 状态已刷新")),
        "dedicated RefreshGpu success should toast: {:?}",
        app.toast
    );

    // 4. Open Overlay::GpuDetail on index 2, then shrink devices to 1 -> selection clamps to 0
    //    and `k` / `y` never go out of bounds.
    app.overlay = Overlay::GpuDetail {
        selected: 2,
        scroll: 4,
    };
    let one = GpuState {
        devices: vec![mk_dev("gpu-box-3080-0")],
        ..GpuState::default()
    };
    app.set_gpu_state(Some(one));
    assert_eq!(
        app.overlay,
        Overlay::GpuDetail {
            selected: 0,
            scroll: 0
        }
    );
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        AppAction::CopyClipboard("rway gpu show gpu-box-3080-0".to_string())
    );
    // Also verify direct out-of-bounds clamping inside handle_key if mutated directly
    app.overlay = Overlay::GpuDetail {
        selected: 9,
        scroll: 0,
    };
    app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE));
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        AppAction::CopyClipboard("rway gpu show gpu-box-3080-0".to_string())
    );

    // 5. Real `rway snapshot --json` with `gpus == None` clears managed table AND closes Overlay::GpuDetail
    let snap_unconfigured = AppSnapshot {
        alerts_from_snapshot: true,
        gpus: None,
        ..AppSnapshot::default()
    };
    app.apply_snapshot(snap_unconfigured, true);
    assert!(app.gpu.is_none());
    assert_eq!(app.overlay, Overlay::None);

    // 6. If Overlay::GpuDetail were ever left open with empty devices, pressing any key auto-closes
    //    it instead of swallowing keys forever.
    app.overlay = Overlay::GpuDetail {
        selected: 0,
        scroll: 0,
    };
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)),
        AppAction::Redraw
    );
    assert_eq!(app.overlay, Overlay::None);
}

#[test]
fn work_tab_hides_empty_and_historical_redundant_fold_buckets_by_default() {
    let raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-12-04T03:00:00Z",
        "repos": [{
            "path": "/tmp/demo",
            "runsDir": "/tmp/demo/.local/run/delegate",
            "runs": [{
                "run": "20261203-080000-old-scout",
                "name": "old-scout",
                "state": "delivered",
                "mode": "read-only",
                "resultReadAt": "2026-12-03T08:05:00Z"
            }],
            "cleanedNotes": []
        }],
        "work": [{
            "id": "W001",
            "title": "核心工作项",
            "state": "ready",
            "repo": "/tmp/demo",
            "repoName": "demo"
        }],
        "merges": [{
            "mergeRun": "20261201-100000-merge",
            "name": "merge",
            "repo": "/tmp/demo",
            "state": "delivered",
            "applied": true
        }],
        "candidates": [{
            "id": "r-picked",
            "repo": "/tmp/demo",
            "repoName": "demo",
            "title": "已挑候选",
            "pickedAt": "2026-12-03T10:00:00Z"
        }],
        "dagQueue": [{
            "name": "q-done",
            "repo": "/tmp/demo",
            "status": "dispatched",
            "dispatchedAt": "2026-12-04T02:00:00Z"
        }],
        "events": [],
        "lane": {}
    }"#;
    let snap = crate::tui::data::parse_snapshot_json(raw, None, Some(Path::new("/tmp/demo")))
        .expect("parse fixture snapshot");

    let mut app = App::new(snap, PathBuf::from("rway"), PathBuf::from("/tmp/demo"), 5);
    app.tab = ViewTab::Work;
    app.rebuild_work_rows(None);

    let fold_kinds: Vec<WorkFoldKind> = app
        .work_rows
        .iter()
        .filter_map(|r| match r {
            WorkRow::FoldToggle { kind, .. } => Some(*kind),
            _ => None,
        })
        .collect();
    assert!(
        fold_kinds.is_empty(),
        "default Work view must hide historical/empty Candidates/Merges/DAG/Unregistered folds, got {fold_kinds:?}"
    );

    // Under --all (`show_all = true`), historical folds become accessible.
    app.show_all = true;
    app.rebuild_work_rows(None);
    let all_kinds: Vec<WorkFoldKind> = app
        .work_rows
        .iter()
        .filter_map(|r| match r {
            WorkRow::FoldToggle { kind, .. } => Some(*kind),
            _ => None,
        })
        .collect();
    assert!(all_kinds.contains(&WorkFoldKind::Candidates), "{all_kinds:?}");
    assert!(all_kinds.contains(&WorkFoldKind::Merges), "{all_kinds:?}");
    assert!(all_kinds.contains(&WorkFoldKind::DagQueueHistory), "{all_kinds:?}");
    assert!(all_kinds.contains(&WorkFoldKind::Unregistered), "{all_kinds:?}");
}

#[test]
fn work_run_sub_stop_and_clean_use_confirm_modal_and_emit_direct_actions() {
    let raw = r#"{
        "schemaVersion": 1,
        "generatedAt": "2026-12-04T03:00:00Z",
        "repos": [{
            "path": "/tmp/demo",
            "runsDir": "/tmp/demo/.local/run/delegate",
            "runs": [
                {
                    "run": "20261204-010000-live",
                    "name": "live",
                    "state": "running",
                    "mode": "write"
                },
                {
                    "run": "20261204-020000-pend",
                    "name": "pend",
                    "state": "delivered",
                    "mode": "write",
                    "applied": false,
                    "hasWorktree": true
                }
            ],
            "cleanedNotes": []
        }],
        "work": [{
            "id": "W010",
            "title": "测试直跑",
            "state": "active",
            "repo": "/tmp/demo",
            "repoName": "demo",
            "runs": ["20261204-010000-live", "20261204-020000-pend"]
        }],
        "events": [],
        "lane": {}
    }"#;
    let snap = crate::tui::data::parse_snapshot_json(raw, None, Some(Path::new("/tmp/demo")))
        .expect("parse fixture snapshot");

    let mut app = App::new(snap, PathBuf::from("rway"), PathBuf::from("/tmp/demo"), 5);
    app.tab = ViewTab::Work;
    app.work_item_expanded.insert("W010".to_string(), true);
    app.rebuild_work_rows(None);

    // Select first RunSub (`live`) -> `s` opens ConfirmRunOp::Stop, Enter emits StopRun
    let live_idx = app
        .work_rows
        .iter()
        .position(|r| match r {
            WorkRow::RunSub { repo_idx, run_idx, .. } => {
                app.snapshot.repos[*repo_idx].runs[*run_idx].run == "20261204-010000-live"
            }
            _ => false,
        })
        .expect("live RunSub");
    app.selected_work_row = Some(live_idx);
    app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
    assert!(matches!(
        app.overlay,
        Overlay::ConfirmRunOp {
            kind: RunOpKind::Stop,
            ref run_id,
            ..
        } if run_id == "20261204-010000-live"
    ));
    // `c` inside modal copies command without executing
    assert!(matches!(
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE)),
        AppAction::CopyClipboard(ref cmd) if cmd.contains("stop 20261204-010000-live")
    ));
    // Reopen `s` and confirm with Enter -> emits StopRun
    app.handle_key(KeyEvent::new(KeyCode::Char('s'), KeyModifiers::NONE));
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        AppAction::StopRun {
            repo_path: PathBuf::from("/tmp/demo"),
            run_id: "20261204-010000-live".to_string(),
        }
    );
    assert_eq!(app.overlay, Overlay::None);

    // Select second RunSub (`pend`, unapplied Pending) -> `c` opens ConfirmRunOp::Clean { force: true }
    let pend_idx = app
        .work_rows
        .iter()
        .position(|r| match r {
            WorkRow::RunSub { repo_idx, run_idx, .. } => {
                app.snapshot.repos[*repo_idx].runs[*run_idx].run == "20261204-020000-pend"
            }
            _ => false,
        })
        .expect("pend RunSub");
    app.selected_work_row = Some(pend_idx);
    app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
    assert!(matches!(
        app.overlay,
        Overlay::ConfirmRunOp {
            kind: RunOpKind::Clean { force: true },
            ref run_id,
            ..
        } if run_id == "20261204-020000-pend"
    ));
    // Confirm with `y` -> emits CleanRun { force: true }
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)),
        AppAction::CleanRun {
            repo_path: PathBuf::from("/tmp/demo"),
            run_id: "20261204-020000-pend".to_string(),
            force: true,
        }
    );
    assert_eq!(app.overlay, Overlay::None);
}

#[test]
fn structured_active_alert_item_renders_cleanly_across_tabs_without_string_slicing() {
    let nav_alert = ActiveAlertItem::new_structured(
        AlertLevel::P0,
        "premerge_conflict",
        "失败/冲突",
        "demo-run 预合并冲突",
        Some("按 2 查审查卡处理".to_string()),
        true,
        2,
        Some("r1".to_string()),
    );
    assert_eq!(nav_alert.summary, "demo-run 预合并冲突");
    assert_eq!(nav_alert.action_hint.as_deref(), Some("按 2 查审查卡处理"));
    // Cross-tab (Overview = 1) keeps full summary + action_hint
    assert_eq!(nav_alert.render_for_tab(1), "demo-run 预合并冲突 → 按 2 查审查卡处理");
    // Same-tab (Work = 2) with target_id renders structured locate hint
    assert_eq!(nav_alert.render_for_tab(2), "demo-run 预合并冲突（按 2 定位）");

    let cmd_alert = ActiveAlertItem::new_structured(
        AlertLevel::P1,
        "disk_high",
        "磁盘高水位",
        "磁盘超过高水位",
        Some("可运行 rway disk prune".to_string()),
        false,
        1,
        None,
    );
    // Non-navigation action hint stays visible even on its target tab (Overview = 1)
    assert_eq!(cmd_alert.render_for_tab(1), "磁盘超过高水位 → 可运行 rway disk prune");
}

#[test]
fn quota_alert_summary_deduplicates_depletions_respects_fixed_mode_and_auth_priority() {
    let empty_revealed = HashSet::new();
    let depleting_win = QuotaWindowEstimate {
        status: QuotaEtaStatus::Depletes,
        alert: true,
        mid_minutes: Some(90),
        pool: Some("Gemini".to_string()),
        ..Default::default()
    };
    let mut active_acct = mk_account("alpha", "alpha@example.test", true, false);
    active_acct.quota = Some(AccountRealQuota {
        fetched_at: "2026-12-14T14:00:00Z".to_string(),
        age_seconds: 60,
        ok: true,
        entries: vec![QuotaPoolEntry {
            pool: "Gemini".to_string(),
            window: "weekly".to_string(),
            remaining_pct_x100: 4500,
            reset_in_seconds: Some(86400),
            ..Default::default()
        }],
        ..Default::default()
    });
    // Both `pools[0].weekly` and top-level `weekly` report the same Gemini weekly depletion.
    active_acct.quota_estimate = Some(QuotaEstimate {
        weekly: Some(depleting_win.clone()),
        five_hour: None,
        pools: vec![QuotaPoolEstimate {
            pool: "Gemini".to_string(),
            weekly: Some(depleting_win.clone()),
            five_hour: None,
        }],
    });

    // Inactive backup account with a stale depletion estimate in `fixed` mode.
    let mut backup_acct = mk_account("beta", "beta@example.test", false, false);
    backup_acct.quota = Some(AccountRealQuota {
        fetched_at: "2026-12-14T14:00:00Z".to_string(),
        age_seconds: 60,
        ok: true,
        entries: vec![QuotaPoolEntry {
            pool: "Claude".to_string(),
            window: "fiveHour".to_string(),
            remaining_pct_x100: 6000,
            reset_in_seconds: Some(14400),
            ..Default::default()
        }],
        ..Default::default()
    });
    backup_acct.quota_estimate = Some(QuotaEstimate {
        weekly: None,
        five_hour: Some(QuotaWindowEstimate {
            status: QuotaEtaStatus::Depletes,
            alert: true,
            mid_minutes: Some(30),
            pool: Some("Claude".to_string()),
            ..Default::default()
        }),
        pools: vec![],
    });

    // 1. Deduplication + fixed-mode backup exclusion: only 1 reason (alpha Gemini weekly).
    let snap = AppSnapshot {
        agy_accounts: AgyAccountsState {
            mode: "fixed".to_string(),
            active: Some("alpha".to_string()),
            accounts: vec![active_acct.clone(), backup_acct.clone()],
            ..Default::default()
        },
        ..Default::default()
    };
    let sum = snap.quota_alert_summary(&empty_revealed);
    assert_eq!(sum.tier, QuotaAlertTier::LowOrDepleting);
    assert_eq!(
        sum.reasons.len(),
        1,
        "duplicate pool+top-level depletion and inactive backup estimate must not inflate reasons: {:?}",
        sum.reasons
    );
    assert!(sum.reasons[0].contains("Gemini 本周预计 1h30m 耗尽"));

    // 2. Fixed mode with healthy active account ignores inactive backup's depletion estimate.
    let mut healthy_active = active_acct.clone();
    healthy_active.quota_estimate = None;
    let snap_fixed_healthy = AppSnapshot {
        agy_accounts: AgyAccountsState {
            mode: "fixed".to_string(),
            active: Some("alpha".to_string()),
            accounts: vec![healthy_active, backup_acct],
            ..Default::default()
        },
        ..Default::default()
    };
    assert_eq!(
        snap_fixed_healthy.quota_alert_summary(&empty_revealed).tier,
        QuotaAlertTier::None
    );

    // 3. `pulse.quota_alert_tier == AuthFailed` overrides local `low_reasons`.
    let mut snap_auth_override = snap;
    snap_auth_override.pulse = Some(SnapshotPulse {
        quota_alert: true,
        quota_alert_tier: QuotaAlertTier::AuthFailed,
        ..Default::default()
    });
    let sum_auth = snap_auth_override.quota_alert_summary(&empty_revealed);
    assert_eq!(sum_auth.tier, QuotaAlertTier::AuthFailed);
}
