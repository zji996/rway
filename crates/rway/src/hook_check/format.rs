use super::*;

pub(super) fn run_label(obj: &Value, repo_label: &str, is_current: bool) -> String {
    let raw = {
        let c = s(obj, "chainName");
        if !c.is_empty() {
            c
        } else {
            let n = s(obj, "name");
            if !n.is_empty() {
                n
            } else {
                let r = s(obj, "run");
                if !r.is_empty() {
                    r
                } else {
                    "?"
                }
            }
        }
    };
    let clean = raw.replace(['\n', '\r'], " ");
    if is_current {
        clean
    } else {
        format!("【{repo_label}】{clean}")
    }
}

pub(super) fn build_chain_ids_for_run(
    rid: &str,
    obj: &Value,
    parent_map: &HashMap<String, String>,
    repo_root: Option<&Path>,
    state: &Path,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if !rid.is_empty() && seen.insert(rid.to_string()) {
        out.push(rid.to_string());
    }
    let mut cur = s(obj, "parent").trim().to_string();
    for _ in 0..64 {
        if cur.is_empty() || !seen.insert(cur.clone()) {
            break;
        }
        out.push(cur.clone());
        if let Some(next) = parent_map.get(&cur) {
            cur = next.clone();
        } else {
            let repo_str = repo_root.map(|p| p.to_string_lossy().into_owned());
            let tail = work::run_chain_ids_for_ref(&cur, repo_str.as_deref(), state);
            for t in tail.into_iter().skip(1) {
                if seen.insert(t.clone()) {
                    out.push(t);
                }
            }
            break;
        }
    }
    out
}

pub(super) fn format_downstream_preview(ids: &[String]) -> String {
    if ids.len() <= 3 {
        ids.join("、")
    } else {
        format!("{} 等", ids[..3].join("、"))
    }
}

pub(super) fn build_unmerged_reason(
    obj: &Value,
    expired_deferred: bool,
    blocked_downstream: &[String],
    wait_mins: u64,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    let pm = &obj["premerge"];
    if pm.is_object() {
        match s(pm, "status") {
            "failed" => {
                let layer = s(pm, "failedLayer").trim();
                if !layer.is_empty() {
                    parts.push(format!("预合并失败：{layer}"));
                } else {
                    parts.push("预合并失败".to_string());
                }
            }
            "conflict" => {
                let conflicts = strings(&pm["conflicts"]);
                if let Some(first) = conflicts.first() {
                    if conflicts.len() > 1 {
                        parts.push(format!("预合并冲突：{first} 等 {} 个文件", conflicts.len()));
                    } else {
                        parts.push(format!("预合并冲突：{first}"));
                    }
                } else {
                    parts.push("预合并冲突".to_string());
                }
            }
            _ => {}
        }
    }
    if s(&obj["review"], "verdict") == "NEEDS_CONTROLLER" && !b(&obj["sign"], "valid") {
        parts.push("需主控审查签字".to_string());
    }
    if expired_deferred {
        parts.push("暂缓已到期".to_string());
    }
    if s(obj, "state") == "rejected" {
        parts.push("验收未通过".to_string());
    }
    if !blocked_downstream.is_empty() {
        let preview = format_downstream_preview(blocked_downstream);
        parts.push(format!(
            "挡 {} 个下游（{preview}），已等 {wait_mins} 分钟",
            blocked_downstream.len()
        ));
    }
    parts.join("；")
}

pub(super) fn repo_prefix_cmd(repo_root: Option<&Path>, is_current: bool, cmd: &str) -> String {
    if is_current {
        cmd.to_string()
    } else if let Some(rr) = repo_root {
        format!("cd {} && {cmd}", shell_quote(&rr.to_string_lossy()))
    } else {
        cmd.to_string()
    }
}

#[derive(Clone, Debug)]
pub(super) enum TemplateKind {
    UnreadDelivery {
        name: String,
        run: String,
    },
    Question {
        name: String,
        run: String,
    },
    Waiter {
        name: String,
        count: usize,
        any_current: bool,
        run_ids: Vec<String>,
        fastest_eta: Option<String>,
    },
    Unmerged {
        name: String,
        run: String,
        reason: String,
    },
    WorkReady {
        wid: String,
        title: String,
        hours: u64,
        brief: String,
    },
    WorkMissingBrief {
        wid: String,
        title: String,
    },
    GoalIdle {
        wid: String,
        title: String,
        round: u32,
        status: String,
    },
    WorkVerify {
        wid: String,
        title: String,
        wait_secs: i64,
        blocked_downstream: Vec<String>,
        applied: bool,
    },
    WorkApplyConflict {
        wid: String,
        title: String,
        run: Option<String>,
        files: Vec<String>,
    },
    WorkStaleDefer {
        wid: String,
        title: String,
        detail: String,
        is_yield: bool,
    },
    UnreadEvent {
        preview: String,
        cursor_seq: u64,
    },
    Adopt {
        name: String,
        run: String,
    },
    OwnerDrop {
        repo_prefix: String,
        primary_path: String,
        count: usize,
        size_text: String,
        time_text: String,
        matched_qid: Option<String>,
        matched_title: Option<String>,
        sole_open_act_id: Option<String>,
    },
    ColabIdle {
        gpu: String,
        idle_mins: u64,
        rate: String,
        session: Option<String>,
        reason: String,
    },
    AuthFailed {
        provider: String,
        account: String,
        login_cmd: String,
        reason: String,
        auth_failed_epoch: i64,
        dedup_key: String,
    },
    TableAlert {
        table_id: String,
        table_title: String,
        alert_id: String,
        severity: String,
        message: String,
        next: String,
        work_id: Option<String>,
        detail_path: Option<String>,
        repo_prefix: String,
        cooldown_key: String,
    },
}

pub(super) fn quote_path_if_needed(p: &str) -> String {
    if !p.is_empty()
        && p.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
    {
        p.to_string()
    } else {
        shell_quote(p)
    }
}

#[derive(Clone, Debug)]
pub struct PendingItem {
    pub(super) priority_tier: u8,
    pub(super) stall_score: u64,
    pub(super) blocked_downstream: Vec<String>,
    pub(super) wait_secs: i64,
    pub(super) is_orphan: bool,
    pub(super) hook_kind: &'static str,
    pub(super) category: &'static str,
    pub(super) category_label: &'static str,
    pub(super) target_id: String,
    pub(super) display_name: String,
    pub(super) repo_root: Option<PathBuf>,
    pub(super) is_current: bool,
    pub(super) status_text: String,
    pub(super) work_id_for_cooldown: Option<String>,
    pub(super) template: TemplateKind,
}

impl PendingItem {
    pub(super) fn next_command(&self, format: HookFormat) -> String {
        let cli = crate::common::cli_name();
        match &self.template {
            TemplateKind::UnreadDelivery { run, .. } => {
                let cmd = repo_prefix_cmd(
                    self.repo_root.as_deref(),
                    self.is_current,
                    &format!("{cli} card {run}"),
                );
                format!("`{cmd}`")
            }
            TemplateKind::Question { run, .. } => {
                let c1 = repo_prefix_cmd(
                    self.repo_root.as_deref(),
                    self.is_current,
                    &format!("{cli} result {run}"),
                );
                let c2 = repo_prefix_cmd(
                    self.repo_root.as_deref(),
                    self.is_current,
                    &format!("{cli} reply {run} \"<决定>\""),
                );
                format!("`{c1}`，再 `{c2}`")
            }
            TemplateKind::Waiter { any_current, .. } => {
                let wcmd = if *any_current {
                    format!("{cli} wait --any")
                } else {
                    format!("{cli} wait --machine")
                };
                crate::hosts::waiter_next_command_hint(format, &wcmd)
            }
            TemplateKind::Unmerged { run, .. } => {
                let card_cmd = repo_prefix_cmd(
                    self.repo_root.as_deref(),
                    self.is_current,
                    &format!("{cli} card {run}", cli = crate::common::cli_name()),
                );
                format!(
                    "`{card_cmd}`；合不了用 `{cli} work defer {run} --until 4h --reason \"…\"`", cli = crate::common::cli_name()
                )
            }
            TemplateKind::WorkReady { wid, brief, .. } => {
                let start_cmd = repo_prefix_cmd(
                    self.repo_root.as_deref(),
                    self.is_current,
                    &format!("{cli} start --work {wid} --prompt-file {brief}", cli = crate::common::cli_name()),
                );
                format!("`{start_cmd}`")
            }
            TemplateKind::WorkMissingBrief { wid, .. } => {
                format!(
                    "`{cli} work wait {wid} --brief <文件>`（无需派活则 `{cli} work close {wid} --evidence \"…\"`）", cli = crate::common::cli_name()
                )
            }
            TemplateKind::GoalIdle { wid, .. } => format!(
                "`{cli} work show {wid}` 后派下一轮子卡（`--parent {wid}`），或 `{cli} work defer {wid} --until 4h --reason \"…\"`",
                cli = crate::common::cli_name()
            ),
            TemplateKind::WorkVerify { wid, .. } => {
                format!("`{cli} work close {wid} --evidence \"…\"`", cli = crate::common::cli_name())
            }
            TemplateKind::WorkApplyConflict { wid, run, .. } => {
                let close_cmd = format!("{cli} work close {wid} --evidence \"…\"", cli = crate::common::cli_name());
                if let Some(r) = run.as_deref().filter(|s| !s.is_empty()) {
                    let reply_cmd = repo_prefix_cmd(
                        self.repo_root.as_deref(),
                        self.is_current,
                        &format!("{cli} reply {r} --sync=agent \"…\"", cli = crate::common::cli_name()),
                    );
                    format!("解冲突后 `{close_cmd}`，或撤销后 `{reply_cmd}`")
                } else {
                    format!("解冲突后 `{close_cmd}`")
                }
            }
            TemplateKind::WorkStaleDefer { wid, is_yield, .. } if *is_yield => {
                format!("`{cli} work wake {wid}`", cli = crate::common::cli_name())
            }
            TemplateKind::WorkStaleDefer { wid, .. } => format!(
                "`{cli} work wake {wid}`（确需继续等用 `{cli} work defer {wid} --until 4h --reason \"…\" --time-only`）", cli = crate::common::cli_name()
            ),
            TemplateKind::UnreadEvent { cursor_seq, .. } => {
                format!("`{cli} events --since {cursor_seq}`", cli = crate::common::cli_name())
            }
            TemplateKind::Adopt { run, .. } => {
                format!("`{cli} adopt {run}`", cli = crate::common::cli_name())
            }
            TemplateKind::OwnerDrop {
                primary_path,
                count,
                matched_qid,
                ..
            } => {
                let ack_arg = if *count > 1 {
                    "--all".to_string()
                } else {
                    quote_path_if_needed(primary_path)
                };
                let repo_flag = if !self.is_current {
                    self.repo_root
                        .as_deref()
                        .map(|r| format!(" --repo {}", shell_quote(&r.to_string_lossy())))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                let ack_cmd = format!("{cli} work ack-drop {ack_arg}{repo_flag}", cli = crate::common::cli_name());
                if let Some(qid) = matched_qid {
                    format!("核实后 `{cli} work close {qid} --evidence \"…\"`；若无关则 `{ack_cmd}`", cli = crate::common::cli_name())
                } else {
                    format!("处理后 `{ack_cmd}`")
                }
            }
            TemplateKind::ColabIdle { session, .. } => {
                crate::colab::colab_stop_command(session.as_deref())
            }
            TemplateKind::AuthFailed { login_cmd, .. } => format!("`{login_cmd}`"),
            TemplateKind::TableAlert { next, .. } => {
                let cmd = repo_prefix_cmd(self.repo_root.as_deref(), self.is_current, next);
                format!("`{cmd}`")
            }
        }
    }

    pub fn format_block_reason(&self, remaining: usize, format: HookFormat) -> String {
        let more = if remaining > 0 {
            format!("（另有 {remaining} 件：`{cli} hook pending`）", cli = crate::common::cli_name())
        } else {
            String::new()
        };
        let next = self.next_command(format);
        match &self.template {
            TemplateKind::UnreadDelivery { name, .. } => {
                format!("{name} 已交付待看。下一步：{next}{more}")
            }
            TemplateKind::Question { name, .. } => {
                format!("{name} 在等你决定。下一步：{next}{more}")
            }
            TemplateKind::Waiter {
                name,
                count,
                fastest_eta,
                ..
            } => {
                let tail = match (
                    fastest_eta.as_deref().filter(|s| !s.is_empty()),
                    remaining > 0,
                ) {
                    (Some(eta), true) => {
                        format!("（最快预计 {eta}；另有 {remaining} 件：`{cli} hook pending`）", cli = crate::common::cli_name())
                    }
                    (Some(eta), false) => format!("（最快预计 {eta}）"),
                    (None, true) => more,
                    (None, false) => String::new(),
                };
                format!("{name} 等 {count} 个委派在跑，没有挂等待。下一步：{next}{tail}")
            }
            TemplateKind::Unmerged { name, reason, .. } => {
                let paren = if reason.is_empty() {
                    String::new()
                } else {
                    format!("（{reason}）")
                };
                format!("{name} 已交付未合入{paren}。下一步：{next}{more}")
            }
            TemplateKind::WorkReady {
                wid, title, hours, ..
            } => {
                let t = clip_title(title, TITLE_MAX_CHARS);
                format!("[{wid}] {t} 就绪 {hours} 小时没派。下一步：{next}{more}")
            }
            TemplateKind::WorkMissingBrief { wid, title } => {
                let t = clip_title(title, TITLE_MAX_CHARS);
                format!("[{wid}] {t} 没有任务说明。下一步：{next}{more}")
            }
            TemplateKind::GoalIdle {
                wid,
                title,
                round,
                status,
            } => {
                let t = clip_title(title, TITLE_MAX_CHARS);
                format!(
                    "[{wid}] {t} 第 {round} 轮未达标（{status}）且无活跃子卡。下一步：{next}{more}"
                )
            }
            TemplateKind::WorkVerify {
                wid,
                title,
                wait_secs,
                blocked_downstream,
                applied,
            } => {
                let t = clip_title(title, TITLE_MAX_CHARS);
                let label = if *applied { "已合入待结项" } else { "待闭环" };
                if blocked_downstream.is_empty() {
                    let h = (*wait_secs).max(0) / 3600;
                    if *applied && h == 0 {
                        format!("[{wid}] {t} {label}。下一步：{next}{more}")
                    } else {
                        format!("[{wid}] {t} {label} {h} 小时。下一步：{next}{more}")
                    }
                } else {
                    let preview = format_downstream_preview(blocked_downstream);
                    let dur = if *wait_secs < 3600 {
                        format!("{} 分钟", (*wait_secs).max(0) / 60)
                    } else {
                        format!("{} 小时", (*wait_secs).max(0) / 3600)
                    };
                    format!(
                        "[{wid}] {t} {label} {dur}（挡 {} 个下游：{preview}）。下一步：{next}{more}",
                        blocked_downstream.len()
                    )
                }
            }
            TemplateKind::WorkApplyConflict {
                wid, title, files, ..
            } => {
                let t = clip_title(title, TITLE_MAX_CHARS);
                let files_tag = if files.is_empty() {
                    String::new()
                } else {
                    let shown: Vec<&str> = files.iter().take(3).map(String::as_str).collect();
                    if files.len() > 3 {
                        format!("（{} 等 {} 个文件）", shown.join("、"), files.len())
                    } else {
                        format!("（{}）", shown.join("、"))
                    }
                };
                format!("[{wid}] {t} 合入中（有冲突）{files_tag}。下一步：{next}{more}")
            }
            TemplateKind::WorkStaleDefer {
                wid, title, detail, ..
            } => {
                format!(
                    "[{wid}] {} {detail}。下一步：{next}{more}",
                    clip_title(title, TITLE_MAX_CHARS)
                )
            }
            TemplateKind::UnreadEvent { preview, .. } => {
                format!("{preview}。下一步：{next}{more}")
            }
            TemplateKind::Adopt { name, .. } => {
                format!("{name} 属同终端/同工作目录已失效会话。下一步：{next}{more}")
            }
            TemplateKind::OwnerDrop {
                repo_prefix,
                primary_path,
                count,
                size_text,
                time_text,
                matched_qid,
                matched_title,
                sole_open_act_id,
            } => {
                let path_disp = if *count > 1 {
                    format!("{primary_path} 等 {count} 个文件")
                } else {
                    primary_path.clone()
                };
                let detail = if let Some(qid) = matched_qid {
                    let t = matched_title
                        .as_deref()
                        .map(|s| format!(" {}", clip_title(s, TITLE_MAX_CHARS)))
                        .unwrap_or_default();
                    format!("{size_text}，{time_text}，可能对应 [{qid}]{t}")
                } else if let Some(sid) = sole_open_act_id {
                    format!("{size_text}，{time_text}，本仓待动手项：{sid}")
                } else {
                    format!("{size_text}，{time_text}")
                };
                format!("{repo_prefix}交接目录新文件 {path_disp}（{detail}）。下一步：{next}{more}")
            }
            TemplateKind::ColabIdle {
                gpu,
                idle_mins,
                rate,
                reason,
                ..
            } => {
                let detail = if reason.is_empty() {
                    String::new()
                } else {
                    format!("（{reason}）")
                };
                format!(
                    "[Colab 空转] {gpu} 空转 {idle_mins}m ({rate} CU/h){detail} · 下一步：{next}{more}"
                )
            }
            TemplateKind::AuthFailed {
                provider,
                account,
                reason,
                ..
            } => {
                let detail = if reason.is_empty() || reason == "登录已失效" {
                    String::new()
                } else {
                    format!("（{reason}）")
                };
                format!(
                    "[账号登录失效] {provider} 账号 {account} 登录已失效{detail}。下一步：{next}{more}"
                )
            }
            TemplateKind::TableAlert {
                table_id,
                table_title,
                alert_id,
                message,
                detail_path,
                repo_prefix,
                ..
            } => {
                let dp = detail_path
                    .as_deref()
                    .filter(|p| !p.is_empty())
                    .map(|p| format!("（原文：{p}）"))
                    .unwrap_or_default();
                format!(
                    "{repo_prefix}[{table_title}] {message}{dp}。下一步：{next}；暂缓：`{cli} table snooze {table_id}:{alert_id} --until 4h --reason \"…\"`{more}", cli = crate::common::cli_name()
                )
            }
        }
    }

    pub(super) fn format_pending_line(&self) -> String {
        if let TemplateKind::ColabIdle {
            gpu,
            idle_mins,
            rate,
            session,
            ..
        } = &self.template
        {
            let stop_cmd = crate::colab::colab_stop_command(session.as_deref());
            return format!(
                "[Colab 空转] {gpu} 空转 {idle_mins}m ({rate} CU/h) · 下一步：{stop_cmd}"
            );
        }
        let next = self.next_command(HookFormat::Claude);
        let obj = match &self.template {
            TemplateKind::WorkReady { wid, title, .. }
            | TemplateKind::WorkMissingBrief { wid, title }
            | TemplateKind::GoalIdle { wid, title, .. }
            | TemplateKind::WorkVerify { wid, title, .. }
            | TemplateKind::WorkApplyConflict { wid, title, .. }
            | TemplateKind::WorkStaleDefer { wid, title, .. } => {
                format!("[{wid}] {}", clip_title(title, TITLE_MAX_CHARS))
            }
            _ => self.display_name.clone(),
        };
        format!(
            "[{}] {obj} · {} · 下一步：{next}",
            self.category_label, self.status_text
        )
    }

    pub(super) fn to_json(&self, format: HookFormat) -> Value {
        let mut obj = json!({
            "category": self.category,
            "categoryLabel": self.category_label,
            "hook": self.hook_kind,
            "priority": self.priority_tier,
            "stallScore": self.stall_score,
            "blockedDownstream": self.blocked_downstream,
            "target": self.target_id,
            "name": self.display_name,
            "repo": self.repo_root.as_ref().map(|p| p.to_string_lossy().into_owned()).unwrap_or_default(),
            "isCurrent": self.is_current,
            "status": self.status_text,
            "next": self.next_command(format),
            "message": self.format_block_reason(0, format),
        });
        if let TemplateKind::Waiter {
            fastest_eta: Some(eta),
            ..
        } = &self.template
        {
            obj["fastestEta"] = json!(eta);
        }
        if let TemplateKind::ColabIdle {
            gpu,
            idle_mins,
            rate,
            session,
            ..
        } = &self.template
        {
            obj["gpu"] = json!(gpu);
            obj["idleMins"] = json!(idle_mins);
            obj["rate"] = json!(rate);
            if let Some(sess) = session {
                obj["session"] = json!(sess);
            }
        }
        if let TemplateKind::AuthFailed {
            provider,
            account,
            login_cmd,
            auth_failed_epoch,
            dedup_key,
            ..
        } = &self.template
        {
            obj["provider"] = json!(provider);
            obj["account"] = json!(account);
            obj["loginCommand"] = json!(login_cmd);
            obj["authFailedEpoch"] = json!(auth_failed_epoch);
            obj["dedupKey"] = json!(dedup_key);
        }
        if let TemplateKind::TableAlert {
            table_id,
            table_title,
            alert_id,
            severity,
            work_id,
            detail_path,
            ..
        } = &self.template
        {
            obj["tableId"] = json!(table_id);
            obj["tableTitle"] = json!(table_title);
            obj["alertId"] = json!(alert_id);
            obj["severity"] = json!(severity);
            if let Some(wid) = work_id {
                obj["workId"] = json!(wid);
            }
            if let Some(dp) = detail_path {
                obj["detailPath"] = json!(dp);
            }
        }
        obj
    }

    pub(super) fn stop_log_record(&self, format: HookFormat) -> Value {
        let fmt_str = format.as_str();
        match &self.template {
            TemplateKind::Waiter { run_ids, .. } => json!({
                "hook": self.hook_kind,
                "runs": self.display_name,
                "runIds": run_ids,
                "format": fmt_str,
            }),
            TemplateKind::WorkReady { wid, .. }
            | TemplateKind::WorkMissingBrief { wid, .. }
            | TemplateKind::GoalIdle { wid, .. }
            | TemplateKind::WorkVerify { wid, .. }
            | TemplateKind::WorkApplyConflict { wid, .. }
            | TemplateKind::WorkStaleDefer { wid, .. } => json!({
                "hook": self.hook_kind,
                "runs": wid,
                "workIds": [wid],
                "format": fmt_str,
            }),
            TemplateKind::TableAlert {
                table_id,
                alert_id,
                work_id,
                ..
            } => {
                let token = crate::tables::hook_token(table_id, alert_id);
                let mut rec = json!({
                    "hook": self.hook_kind,
                    "runs": token,
                    "runIds": [token],
                    "tableId": table_id,
                    "alertId": alert_id,
                    "format": fmt_str,
                });
                if let Some(wid) = work_id.as_deref().filter(|s| !s.is_empty()) {
                    rec["workIds"] = json!([wid]);
                }
                rec
            }
            _ => json!({
                "hook": self.hook_kind,
                "runs": self.display_name,
                "runIds": if self.target_id.is_empty() { Vec::<String>::new() } else { vec![self.target_id.clone()] },
                "format": fmt_str,
            }),
        }
    }
}

/// Strictly zero-lock, zero-disk-write, zero-git fastest delivery clock for uncovered
/// live runs in the existing `waiter` reminder (never adds new blocking conditions).
pub(super) fn fastest_waiter_eta(
    state: &Path,
    now: i64,
    uncovered: &[(String, String, bool, Option<PathBuf>, Value)],
) -> Option<String> {
    if uncovered.is_empty() {
        return None;
    }
    let model = crate::speed::load_or_refresh_eta_model_in(state, now, false);
    let mut visible: Vec<PathBuf> = Vec::new();
    let mut precomputed: HashMap<PathBuf, Value> = HashMap::new();
    for (_, _, _, rdir, obj) in uncovered {
        if let Some(p) = rdir {
            visible.push(p.clone());
            precomputed.insert(p.clone(), obj.clone());
        }
    }
    let ctx = crate::eta::LiveContext::capture_readonly(state, now, &visible, precomputed, None);
    let mut best: Option<(i64, String)> = None;
    for (_, _, _, rdir, obj) in uncovered {
        let re = if let Some(p) = rdir.as_deref().filter(|p| p.join("meta.json").is_file()) {
            crate::eta::estimate_run_with_status(p, obj, &model, &ctx)
        } else if let Some(fb) = crate::eta::estimate_live_status_fallback(obj, &model, now) {
            fb
        } else {
            continue;
        };
        if re.blocker.is_some() {
            continue;
        }
        let Some(del) = re.to_delivered else {
            continue;
        };
        let verb = if re.mode == "write" { "交付" } else { "答复" };
        let text = if del.p50_sec < 300.0 {
            format!("<5m {verb}")
        } else {
            format!("{} {verb}", crate::eta::format_clock(del.rounded_p50_at, now))
        };
        if best.as_ref().is_none_or(|(ts, _)| del.rounded_p50_at < *ts) {
            best = Some((del.rounded_p50_at, text));
        }
    }
    best.map(|(_, text)| text)
}

pub(super) struct ClaimedDisplay {
    pub(super) target: String,
    pub(super) title: String,
    pub(super) label: String,
    pub(super) note: String,
    pub(super) at: String,
    pub(super) until: String,
}

impl ClaimedDisplay {
    pub(super) fn to_json(&self) -> Value {
        json!({
            "target": self.target,
            "title": self.title,
            "label": self.label,
            "note": self.note,
            "at": self.at,
            "until": self.until,
        })
    }
}

