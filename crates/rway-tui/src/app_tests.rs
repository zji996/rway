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

    let mut w_rway = WorkItem::default();
    w_rway.id = "W010".to_string();
    w_rway.next = "rway start --work W010 --prompt-file docs/w010.md".to_string();
    assert_eq!(
        build_work_next_command(bin, cwd, &w_rway),
        "/usr/local/bin/rway start --work W010 --prompt-file docs/w010.md"
    );

    let mut w_legacy = WorkItem::default();
    w_legacy.id = "W011".to_string();
    w_legacy.next = "delegate work close W011 --evidence \"ok\"".to_string();
    assert_eq!(
        build_work_next_command(bin, cwd, &w_legacy),
        "/usr/local/bin/rway work close W011 --evidence \"ok\""
    );
}

#[test]
fn first_run_untracked_host_auto_focuses_quota_and_enter_imports() {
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
    assert_eq!(
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        AppAction::ImportHostAgyAccount
    );
}

#[test]
fn first_run_inactive_slots_auto_focus_quota_and_double_enter_switches() {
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
    // First Enter opens confirm modal for alpha
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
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
    use crate::colab::ColabState;
    use crate::gpu::{GpuDevice, GpuNodeState, GpuState};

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
