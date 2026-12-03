#![forbid(unsafe_code)]
//! Thin TUI adapter and formatter for Colab compute-unit telemetry.
//!
//! All binary discovery, status-file parsing, CLI probing, isolated-slot discovery,
//! idle-waste detection, and session stop logic live in `crate::colab` (single source of truth).

use crate::colab as core_colab;
use crate::tui::model::{current_utc_epoch, parse_iso_utc_epoch};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

pub const COLAB_IDLE_POLL_SECS: u64 = 300;
pub const COLAB_ACTIVE_POLL_SECS: u64 = 30;
pub const COLAB_CLI_TIMEOUT: Duration = Duration::from_secs(core_colab::STATUS_CMD_TIMEOUT_SECS);
pub const COLAB_STOP_TIMEOUT: Duration = Duration::from_secs(core_colab::STOP_CMD_TIMEOUT_SECS);

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColabSession {
    pub name: String,
    pub gpu: String,
    pub account: Option<String>,
    pub endpoint: Option<String>,
    pub started_at: Option<String>,
    pub local_pid: Option<u32>,
    pub run_name: Option<String>,
    pub step: Option<u64>,
    pub last_log_at: Option<String>,
    pub last_ckpt_at: Option<String>,
    pub log_path: Option<String>,
    pub status: String,
    pub remote_independent: bool,
    pub from_status_file: bool,
}

impl ColabSession {
    pub fn has_concrete_name(&self) -> bool {
        let trimmed = self.name.trim();
        !trimmed.is_empty() && trimmed != "?"
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColabAccountState {
    pub id: String,
    pub label: Option<String>,
    pub email: Option<String>,
    pub balance_x100: i64,
    pub rate_per_hr_x100: u64,
    pub active_assignments: usize,
    pub max_concurrent: usize,
    pub auth_failed: bool,
    pub last_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColabIdleReason {
    DeadPid {
        session_name: String,
        pid: u32,
    },
    LogStalled {
        session_name: String,
        stalled_secs: i64,
    },
    OrphanAssignment {
        elapsed_secs: i64,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColabIdleAlert {
    pub gpu: String,
    pub idle_mins: u64,
    pub reason: ColabIdleReason,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ColabState {
    pub cli_available: bool,
    pub balance_x100: Option<i64>,
    pub rate_per_hr_x100: u64,
    pub active_assignments: usize,
    pub total_capacity: Option<usize>,
    pub sessions: Vec<ColabSession>,
    pub accounts: Vec<ColabAccountState>,
    pub updated_at_epoch: Option<i64>,
    pub orphan_active_since: Option<i64>,
    pub stale: bool,
    pub last_error: Option<String>,
    pub idle_alert: Option<ColabIdleAlert>,
    pub auth_failed_accounts: Vec<String>,
}

impl ColabState {
    pub fn is_multi_account(&self) -> bool {
        self.accounts.len() > 1 || self.total_capacity.is_some_and(|cap| cap > 2)
    }

    pub fn effective_capacity(&self) -> Option<usize> {
        if let Some(cap) = self.total_capacity.filter(|&c| c > 0) {
            return Some(cap);
        }
        if self.accounts.len() > 1 {
            let sum: usize = self
                .accounts
                .iter()
                .map(|a| a.max_concurrent.max(1))
                .sum();
            if sum > 0 {
                return Some(sum);
            }
        }
        None
    }

    /// Preferred target session for stop actions and status summary:
    /// 1. Session referenced by an active `DeadPid` / `LogStalled` alert.
    /// 2. First session with a concrete name.
    /// 3. Fallback to `sessions.first()`.
    pub fn primary_stop_session(&self) -> Option<&ColabSession> {
        if let Some(ref alert) = self.idle_alert {
            match &alert.reason {
                ColabIdleReason::DeadPid { session_name, pid } => {
                    let target_name = session_name.trim();
                    if !target_name.is_empty() && target_name != "?" {
                        if let Some(s) = self.sessions.iter().find(|s| s.name.trim() == target_name)
                        {
                            return Some(s);
                        }
                    }
                    if let Some(s) = self.sessions.iter().find(|s| s.local_pid == Some(*pid)) {
                        return Some(s);
                    }
                }
                ColabIdleReason::LogStalled { session_name, .. } => {
                    let target_name = session_name.trim();
                    if !target_name.is_empty() && target_name != "?" {
                        if let Some(s) = self.sessions.iter().find(|s| s.name.trim() == target_name)
                        {
                            return Some(s);
                        }
                    }
                }
                ColabIdleReason::OrphanAssignment { .. } => {}
            }
        }
        self.sessions
            .iter()
            .find(|s| s.has_concrete_name())
            .or_else(|| self.sessions.first())
    }

    pub fn primary_stop_session_name(&self) -> Option<String> {
        self.primary_stop_session()
            .filter(|s| s.has_concrete_name())
            .map(|s| s.name.trim().to_string())
    }

    pub fn primary_gpu(&self) -> String {
        if let Some(s) = self.primary_stop_session() {
            if !s.gpu.trim().is_empty() {
                return s.gpu.trim().to_string();
            }
        }
        self.sessions
            .iter()
            .find(|s| !s.gpu.trim().is_empty())
            .map(|s| s.gpu.trim().to_string())
            .unwrap_or_else(|| "GPU".to_string())
    }

    /// Convert a core `crate::colab::ColabSnapshot` into the TUI `ColabState`.
    pub fn from_core_snapshot(
        snap: &core_colab::ColabSnapshot,
        cli_available: bool,
        stale: bool,
        last_error: Option<String>,
    ) -> Self {
        let sessions: Vec<ColabSession> = snap
            .sessions
            .iter()
            .map(|s| ColabSession {
                name: s.name.clone(),
                gpu: s.gpu.clone(),
                account: s.account.clone(),
                endpoint: (!s.endpoint.is_empty()).then(|| s.endpoint.clone()),
                started_at: None,
                local_pid: s.local_pid.and_then(|p| u32::try_from(p).ok()),
                run_name: s.run_name.clone(),
                step: s.step.as_deref().and_then(|st| st.trim().parse::<u64>().ok()),
                last_log_at: s
                    .last_log_raw
                    .clone()
                    .or_else(|| s.last_log_at.map(core_colab::format_utc_iso)),
                last_ckpt_at: None,
                log_path: None,
                status: if s.remote_independent {
                    "remote".to_string()
                } else {
                    "running".to_string()
                },
                remote_independent: s.remote_independent,
                from_status_file: true,
            })
            .collect();

        let accounts: Vec<ColabAccountState> = snap
            .accounts
            .iter()
            .map(|a| ColabAccountState {
                id: a.id.clone(),
                label: a.label.clone(),
                email: a.email.clone(),
                balance_x100: f64_to_x100_i64(a.balance).unwrap_or(0),
                rate_per_hr_x100: f64_to_x100_u64(a.usage_rate).unwrap_or(0),
                active_assignments: a.active_assignments as usize,
                max_concurrent: a.max_concurrent.max(1) as usize,
                auth_failed: a.is_auth_failed(),
                last_error: a.last_error.clone(),
            })
            .collect();

        let auth_failed_accounts: Vec<String> = snap
            .auth_failures
            .iter()
            .map(|f| f.display_account().to_string())
            .collect();

        let idle_alert = snap.idle_alerts.first().map(|a| {
            let sess_name = a.session.clone().unwrap_or_default();
            let reason = match a.reason_code {
                "dead_pid" => {
                    let pid = snap
                        .sessions
                        .iter()
                        .find(|s| !sess_name.is_empty() && s.name == sess_name)
                        .and_then(|s| s.local_pid)
                        .and_then(|p| u32::try_from(p).ok())
                        .unwrap_or(0);
                    ColabIdleReason::DeadPid {
                        session_name: sess_name,
                        pid,
                    }
                }
                "log_stalled" => ColabIdleReason::LogStalled {
                    session_name: sess_name,
                    stalled_secs: (a.idle_mins as i64) * 60,
                },
                _ => ColabIdleReason::OrphanAssignment {
                    elapsed_secs: (a.idle_mins as i64) * 60,
                },
            };
            ColabIdleAlert {
                gpu: a.gpu.clone(),
                idle_mins: a.idle_mins,
                reason,
            }
        });

        Self {
            cli_available,
            balance_x100: f64_to_x100_i64(snap.balance),
            rate_per_hr_x100: f64_to_x100_u64(snap.usage_rate).unwrap_or(0),
            active_assignments: snap.active_assignments as usize,
            total_capacity: (snap.total_capacity > 0).then_some(snap.total_capacity as usize),
            sessions,
            accounts,
            updated_at_epoch: snap.updated_epoch,
            orphan_active_since: None,
            stale,
            last_error,
            idle_alert,
            auth_failed_accounts,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColabCapsuleKind {
    Idle,
    Running,
    IdleAlert,
}

pub enum ColabCmd {
    Refresh { manual: bool },
    Stop { session_name: Option<String> },
    Shutdown,
}

pub enum ColabEvent {
    Refreshed {
        state: Option<ColabState>,
        manual: bool,
        unauthorized_silent: bool,
        error: Option<String>,
    },
    Stopped {
        session_name: Option<String>,
        result: Result<String, String>,
        state: Option<ColabState>,
    },
}

fn f64_to_x100_i64(v: f64) -> Option<i64> {
    v.is_finite().then(|| (v * 100.0).round() as i64)
}

fn f64_to_x100_u64(v: f64) -> Option<u64> {
    (v.is_finite() && v >= 0.0).then(|| (v * 100.0).round() as u64)
}

pub fn format_balance_clean(x100: i64) -> String {
    if x100 % 100 == 0 {
        format!("{}", x100 / 100)
    } else {
        format_balance_1dp(x100)
    }
}

pub fn format_balance_1dp(x100: i64) -> String {
    format!("{:.1}", x100 as f64 / 100.0)
}

pub fn format_balance_2dp(x100: i64) -> String {
    format!("{:.2}", x100 as f64 / 100.0)
}

pub fn format_rate_1dp(x100: u64) -> String {
    format!("{:.1}", x100 as f64 / 100.0)
}

pub fn format_rate_2dp(x100: u64) -> String {
    format!("{:.2}", x100 as f64 / 100.0)
}

pub fn format_duration_short(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        if m == 0 {
            format!("{h}h")
        } else {
            format!("{h}h{m}m")
        }
    }
}

pub fn format_relative_iso(iso: Option<&str>, now_epoch: i64) -> String {
    let Some(raw) = iso else {
        return "-".to_string();
    };
    let Some(epoch) = parse_iso_utc_epoch(raw) else {
        return "-".to_string();
    };
    format!("{}前", format_duration_short((now_epoch - epoch).max(0)))
}

pub fn format_elapsed_since(iso: Option<&str>, now_epoch: i64) -> String {
    let Some(raw) = iso else {
        return "-".to_string();
    };
    let Some(epoch) = parse_iso_utc_epoch(raw) else {
        return "-".to_string();
    };
    format_duration_short((now_epoch - epoch).max(0))
}

/// Format top-bar status capsule text and severity kind.
pub fn format_colab_capsule(state: &ColabState) -> (ColabCapsuleKind, String) {
    let stale_suffix = if state.stale { " (旧)" } else { "" };

    if state.is_multi_account() {
        let cap = state
            .effective_capacity()
            .unwrap_or_else(|| state.accounts.len().max(1) * 2);
        let rate = format_rate_1dp(state.rate_per_hr_x100);
        if let Some(ref alert) = state.idle_alert {
            return (
                ColabCapsuleKind::IdleAlert,
                format!(
                    "Colab {}/{cap} ⚠ {} 空转 {}m ({rate} CU/h) · 按 X 停机",
                    state.active_assignments, alert.gpu, alert.idle_mins
                ),
            );
        }
        if !state.auth_failed_accounts.is_empty() {
            return (
                ColabCapsuleKind::IdleAlert,
                format!(
                    "Colab {}/{cap} ⚠ 登录失效({})",
                    state.active_assignments,
                    state.auth_failed_accounts.join(",")
                ),
            );
        }
        let bal = state
            .balance_x100
            .map(format_balance_clean)
            .unwrap_or_else(|| "--".to_string());
        if state.active_assignments == 0 {
            let txt = if state.stale {
                format!("Colab 0/{cap} · {bal} CU · 空闲(旧)")
            } else {
                format!("Colab 0/{cap} · {bal} CU · 空闲")
            };
            return (ColabCapsuleKind::Idle, txt);
        }
        let txt = if state.rate_per_hr_x100 > 0 {
            format!(
                "Colab {}/{cap} · {bal} CU · {rate} CU/h{stale_suffix}",
                state.active_assignments
            )
        } else {
            format!(
                "Colab {}/{cap} · {bal} CU{stale_suffix}",
                state.active_assignments
            )
        };
        return (ColabCapsuleKind::Running, txt);
    }

    if !state.auth_failed_accounts.is_empty() && state.idle_alert.is_none() {
        return (
            ColabCapsuleKind::IdleAlert,
            format!(
                "Colab ⚠ 登录失效({})",
                state.auth_failed_accounts.join(",")
            ),
        );
    }

    if state.active_assignments == 0 {
        let bal = state
            .balance_x100
            .map(format_balance_1dp)
            .unwrap_or_else(|| "--".to_string());
        let txt = if state.stale {
            format!("Colab {bal} CU · 空闲(旧)")
        } else {
            format!("Colab {bal} CU · 空闲")
        };
        return (ColabCapsuleKind::Idle, txt);
    }

    let rate = format_rate_1dp(state.rate_per_hr_x100);
    if let Some(ref alert) = state.idle_alert {
        return (
            ColabCapsuleKind::IdleAlert,
            format!(
                "Colab ⚠ {} 空转 {}m ({rate} CU/h) · 按 X 停机",
                alert.gpu, alert.idle_mins
            ),
        );
    }

    let gpu = state.primary_gpu();
    let bal = state
        .balance_x100
        .map(format_balance_1dp)
        .unwrap_or_else(|| "--".to_string());
    let tail = match state.primary_stop_session() {
        Some(s) => match (
            s.run_name.as_deref().filter(|r| !r.trim().is_empty()),
            s.step,
        ) {
            (Some(rn), Some(step)) => format!(" · {rn} step {step}"),
            (Some(rn), None) => format!(" · {rn}"),
            (None, Some(step)) => format!(" · step {step}"),
            (None, None) if s.has_concrete_name() => format!(" · {}", s.name.trim()),
            _ => String::new(),
        },
        None => String::new(),
    };

    (
        ColabCapsuleKind::Running,
        format!("Colab ⚡ {gpu} · {rate} CU/h · 剩 {bal} CU{tail}{stale_suffix}"),
    )
}

/// Format a compact idle reason description for the detail card / confirm modal.
pub fn format_idle_reason_detail(alert: &ColabIdleAlert) -> String {
    match &alert.reason {
        ColabIdleReason::DeadPid { session_name, pid } => {
            if session_name.is_empty() || session_name == "?" {
                format!("本地进程 PID {pid} 已不存在")
            } else {
                format!("会话 {session_name} 本地进程 PID {pid} 已不存在")
            }
        }
        ColabIdleReason::LogStalled {
            session_name,
            stalled_secs,
        } => {
            let dur = format_duration_short(*stalled_secs);
            if session_name.is_empty() || session_name == "?" {
                format!("日志已停滞 {dur} (>5m)")
            } else {
                format!("会话 {session_name} 日志已停滞 {dur} (>5m)")
            }
        }
        ColabIdleReason::OrphanAssignment { elapsed_secs } => {
            let dur = format_duration_short(*elapsed_secs);
            format!("有活跃卡但无登记训练会话已持续 {dur} (>2m)")
        }
    }
}

pub fn colab_status_path(_home: Option<&Path>) -> Option<PathBuf> {
    Some(core_colab::resolve_status_path())
}

/// Read-only load of `colab-status.json` via `crate::colab::inspect_readonly_path`
/// (zero subprocesses, zero writes).
pub fn load_colab_state_from_file(home: Option<&Path>) -> Option<ColabState> {
    let path = colab_status_path(home)?;
    let now = current_utc_epoch();
    let snap = core_colab::inspect_readonly_path(&path, now)?;
    Some(ColabState::from_core_snapshot(&snap, false, false, None))
}

/// Spawn the background worker thread for sparse Colab sampling and stop actions,
/// delegating all probing and stop execution to `crate::colab`.
pub fn spawn_colab_worker(
    _home: Option<PathBuf>,
) -> (
    mpsc::Sender<ColabCmd>,
    mpsc::Receiver<ColabEvent>,
    thread::JoinHandle<()>,
) {
    let (tx_cmd, rx_cmd) = mpsc::channel::<ColabCmd>();
    let (tx_ev, rx_ev) = mpsc::channel::<ColabEvent>();
    let handle = thread::spawn(move || {
        let colab_bin = core_colab::resolve_colab_bin();
        let status_path = core_colab::resolve_status_path();
        let accounts_dir = core_colab::colab_accounts_root();
        let mut cached: Option<ColabState> = None;

        while let Ok(cmd) = rx_cmd.recv() {
            match cmd {
                ColabCmd::Refresh { manual } => {
                    let now = current_utc_epoch();
                    let outcome = core_colab::run_status_in(
                        &accounts_dir,
                        &status_path,
                        colab_bin.as_deref(),
                        now,
                        COLAB_CLI_TIMEOUT,
                        core_colab::default_pid_alive,
                    );
                    let (state, unauthorized_silent, error) = match outcome {
                        Ok(out) => {
                            let err = out.refresh_error.clone();
                            let unauth_silent = out.snapshot.is_none()
                                && cached.is_none()
                                && err
                                    .as_deref()
                                    .is_some_and(crate::agy_accounts::is_auth_failure_error);
                            let next = out.snapshot.as_ref().map(|snap| {
                                ColabState::from_core_snapshot(
                                    snap,
                                    colab_bin.is_some(),
                                    !out.refreshed && colab_bin.is_some(),
                                    err.clone(),
                                )
                            });
                            (next.or_else(|| cached.clone()), unauth_silent, err)
                        }
                        Err(err) => {
                            let mut prev = cached.clone();
                            if let Some(ref mut st) = prev {
                                st.stale = true;
                                st.last_error = Some(err.clone());
                            }
                            (prev, false, Some(err))
                        }
                    };
                    if state.is_some() {
                        cached = state.clone();
                    }
                    if tx_ev
                        .send(ColabEvent::Refreshed {
                            state,
                            manual,
                            unauthorized_silent,
                            error,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                ColabCmd::Stop { session_name } => {
                    let now = current_utc_epoch();
                    let target_account = cached.as_ref().and_then(|st| {
                        session_name
                            .as_deref()
                            .and_then(|nm| st.sessions.iter().find(|s| s.name.trim() == nm.trim()))
                            .or_else(|| st.primary_stop_session())
                            .and_then(|s| s.account.clone())
                    });
                    let stop_res = core_colab::run_stop_in(
                        &accounts_dir,
                        &status_path,
                        colab_bin.as_deref(),
                        session_name.as_deref(),
                        target_account.as_deref(),
                        now,
                        COLAB_STOP_TIMEOUT,
                        COLAB_CLI_TIMEOUT,
                        core_colab::default_pid_alive,
                    );
                    let (result, state) = match stop_res {
                        Ok(out) => {
                            let summary = out
                                .stop_stdout
                                .lines()
                                .map(str::trim)
                                .rev()
                                .find(|l| !l.is_empty())
                                .unwrap_or("已停止")
                                .to_string();
                            let next = out.snapshot.as_ref().map(|snap| {
                                ColabState::from_core_snapshot(
                                    snap,
                                    colab_bin.is_some(),
                                    out.refresh_error.is_some(),
                                    out.refresh_error.clone(),
                                )
                            });
                            if next.is_some() {
                                cached = next.clone();
                            }
                            (Ok(summary), next.or_else(|| cached.clone()))
                        }
                        Err(err) => (Err(err), cached.clone()),
                    };
                    if tx_ev
                        .send(ColabEvent::Stopped {
                            session_name,
                            result,
                            state,
                        })
                        .is_err()
                    {
                        break;
                    }
                }
                ColabCmd::Shutdown => break,
            }
        }
    });
    (tx_cmd, rx_ev, handle)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn from_core_snapshot_maps_accounts_sessions_and_alerts() {
        let raw_doc = serde_json::json!({
            "version": 2,
            "updatedAt": "2026-12-03T10:00:00Z",
            "balance": 195.5,
            "usageRate": 11.77,
            "activeAssignments": 1,
            "totalCapacity": 4,
            "accounts": [
                {"id": "acct-a", "balance": 100.0, "usageRate": 11.77, "activeAssignments": 1, "maxConcurrent": 2},
                {"id": "acct-b", "balance": 95.5, "usageRate": 0.0, "activeAssignments": 0, "maxConcurrent": 2}
            ],
            "sessions": [
                {"name": "train-a100", "gpu": "A100", "account": "acct-a", "localPid": 4242, "runName": "exp-1", "step": "120"}
            ]
        });
        let snap = core_colab::evaluate_document(
            &raw_doc,
            PathBuf::from("/tmp/colab-status.json"),
            1_796_292_600,
            |_| false,
        );
        let st = ColabState::from_core_snapshot(&snap, true, false, None);
        assert!(st.is_multi_account());
        assert_eq!(st.effective_capacity(), Some(4));
        assert_eq!(st.balance_x100, Some(19550));
        assert_eq!(st.rate_per_hr_x100, 1177);
        assert_eq!(st.sessions.len(), 1);
        assert_eq!(st.sessions[0].step, Some(120));
        assert!(matches!(
            st.idle_alert.as_ref().map(|a| &a.reason),
            Some(ColabIdleReason::DeadPid { pid: 4242, .. })
        ));
        let (kind, cap) = format_colab_capsule(&st);
        assert_eq!(kind, ColabCapsuleKind::IdleAlert);
        assert!(cap.contains("Colab 1/4") && cap.contains("A100"));
    }

    #[test]
    fn format_helpers_match_expected_precision() {
        assert_eq!(format_balance_clean(10000), "100");
        assert_eq!(format_balance_clean(10050), "100.5");
        assert_eq!(format_balance_2dp(9875), "98.75");
        assert_eq!(format_rate_1dp(1177), "11.8");
        assert_eq!(format_duration_short(3665), "1h1m");
    }
}
