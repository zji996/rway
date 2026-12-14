#![forbid(unsafe_code)]
//! `2 工作` — Work tree, run sub-rows, detail panes, external tables, and work card overlay.

use crate::tui::app::{App, FocusPane, Overlay, WorkFilterMode, WorkFoldKind, WorkRow};
use crate::tui::data::read_work_brief_markdown;
use crate::tui::markdown::render_markdown;
use crate::tui::model::*;
use crate::tui::ui::{
    bold_primary, format_tokens_short, muted, primary, push_indented_wrapped, push_wrapped,
    rounded_block, run_glyph_color, section_header, tab_columns, COMPACT_BREAKPOINT, STATUS_FAILED,
    STATUS_PENDING, STATUS_QUEUED, STATUS_RUNNING,
};
use crate::tui::width::{display_width, pad_left, pad_right, truncate, wrap_text};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use ratatui::Frame;

fn render_merge_fold_entry(m: &MergeRunItem, selected: bool, width: usize) -> Line<'static> {
    let (badge, color) = if m.applied {
        ("已合回", Some(STATUS_RUNNING))
    } else if !m.merge_accept_ok && !m.merge_accept_skipped {
        ("验✗", Some(STATUS_FAILED))
    } else {
        ("待合回", Some(STATUS_PENDING))
    };
    let text = format!(
        "[{}] {} · {} ({}合/{}跳)",
        badge, m.repo_label, m.name, m.merged_count, m.skipped_count
    );
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let accent = color.map(|c| Style::default().fg(c).add_modifier(Modifier::BOLD)).unwrap_or_else(bold_primary);
        let clipped = truncate(&text, width.saturating_sub(2));
        let pad = width.saturating_sub(2 + display_width(&clipped));
        Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(" ", rev),
            Span::styled(clipped, rev.add_modifier(Modifier::BOLD)),
            Span::styled(" ".repeat(pad), rev),
        ])
    } else {
        let style = color.map(|c| Style::default().fg(c)).unwrap_or_else(primary);
        Line::from(Span::styled(truncate(&format!("   {text}"), width), style))
    }
}

fn render_detail_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::Detail && matches!(app.overlay, Overlay::None);
    if let Some(m) = app.selected_merge_row().cloned() {
        render_merge_detail_item(frame, app, &m, area, focused);
        return;
    }
    if let Some(q) = app.selected_dag_queue().cloned() {
        render_dag_queue_detail_pane(frame, app, &q, area, focused);
        return;
    }
    let Some((repo_idx, run_idx)) = app.preview_run_indices() else {
        let block = rounded_block(Line::from(Span::styled(" 审查卡详情 ", muted())), focused);
        frame.render_widget(block, area);
        return;
    };
    let run = app.snapshot.repos[repo_idx].runs[run_idx].clone();
    let card_l1 = app.get_or_load_run_card(repo_idx, run_idx).cloned();

    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let lines = build_detail_lines(app, &run, card_l1.as_ref(), inner_w);
    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }

    let scroll_hint = if total > inner_h {
        format!(" {}/{} ", app.detail_scroll + 1, total)
    } else {
        String::new()
    };
    let round_tag = if run.chain_round > 1 {
        format!(" · 第{}轮", run.chain_round)
    } else {
        String::new()
    };
    let card_tag = if card_l1.is_some()
        || (run.card_l0.is_some() && run.group != GroupKind::Running)
    {
        " [L1 审查卡 · 按 d 看 Diff]"
    } else {
        ""
    };
    let max_title_w = inner_w.saturating_sub(display_width(&scroll_hint) + 4);
    let title_core = truncate(
        &format!("{}{round_tag}{card_tag}", run.display_name),
        max_title_w,
    );

    let title = Line::from(Span::styled(
        format!(" {title_core} "),
        if focused { bold_primary() } else { muted() },
    ));
    let mut block = rounded_block(title, focused);
    if !scroll_hint.is_empty() {
        block = block.title_bottom(Line::from(Span::styled(scroll_hint, muted())));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible: Vec<Line> = lines
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn build_detail_lines(
    app: &App,
    run: &RunItem,
    card_l1: Option<&RunCardL1>,
    width: usize,
) -> Vec<Line<'static>> {
    let mut out: Vec<Line<'static>> = Vec::new();
    let (_, status_color) = run_glyph_color(run);

    // 1. Metadata header
    let badge_style = match status_color {
        Some(c) => Style::default()
            .fg(c)
            .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        None => Style::default().add_modifier(Modifier::REVERSED),
    };
    let mut head_spans = vec![Span::styled(format!(" {} ", run.state_badge()), badge_style)];
    let mut head_prefix_w = display_width(&run.state_badge()) + 2;
    if let Some(stage) = run.stage_tag() {
        let st_col = run_stage_color(stage);
        let tag = stage.bracketed();
        head_prefix_w += 1 + display_width(tag);
        head_spans.push(Span::raw(" "));
        head_spans.push(Span::styled(
            tag,
            Style::default().fg(st_col).add_modifier(Modifier::BOLD),
        ));
    }
    head_spans.push(Span::raw(" "));
    head_spans.push(Span::styled(
        truncate(&run.run, width.saturating_sub(head_prefix_w + 2)),
        bold_primary(),
    ));
    if run.applied {
        head_spans.push(Span::styled(
            format!(" ({})", run.applied_by.as_deref().unwrap_or("已合入")),
            muted(),
        ));
    }
    let linked_wid = app.snapshot.work_id_for_run(run);
    out.push(Line::from(head_spans));
    if let Some(ref wid) = linked_wid {
        let w_title = app
            .snapshot
            .work_item_by_id(wid)
            .map(|w| format!(" {}", w.display_title()))
            .unwrap_or_default();
        push_wrapped(
            &mut out,
            &format!("工作项: [{wid}]{w_title}"),
            width,
            Style::default().fg(STATUS_QUEUED),
        );
    }
    if !run.applied {
        if let Some(eta) = &run.eta {
            if eta.stage != "done" && !eta.detail_text.is_empty() {
                let eta_style = if eta.stopped_clock {
                    let severe = eta.blocker_kind.as_deref().is_some_and(|k| {
                        matches!(
                            k,
                            "premerge_conflict"
                                | "premerge_failed"
                                | "mainline_blocked"
                                | "stall_warning"
                        )
                    });
                    Style::default()
                        .fg(if severe { STATUS_FAILED } else { STATUS_PENDING })
                        .add_modifier(Modifier::BOLD)
                } else if eta.anomaly {
                    Style::default().fg(STATUS_PENDING)
                } else {
                    Style::default().fg(STATUS_QUEUED)
                };
                push_wrapped(&mut out, &eta.detail_text, width, eta_style);
            }
        }
    }

    let tier_part = run
        .tier
        .as_deref()
        .filter(|t| !t.is_empty())
        .map(|t| format!(" · {t}"))
        .unwrap_or_default();
    let mode_part = if run.mode.is_empty() || run.tier.as_deref() == Some(run.mode.as_str()) {
        String::new()
    } else {
        format!(" · {}", run.mode)
    };
    let model_display = match run.thinking.as_deref().and_then(thinking_short_zh) {
        Some(level) => format!("{}·{level}", run.model),
        None => run.model.clone(),
    };
    push_wrapped(
        &mut out,
        &format!("{}  ·  {}{tier_part}{mode_part}", run.repo_label, model_display),
        width,
        muted(),
    );

    let mut timing_parts = Vec::new();
    if let Some(fin_ago) = run.finished_ago_seconds {
        timing_parts.push(format!("{}完成", format_relative_time(Some(fin_ago))));
    } else if let Some(age) = run.age_seconds {
        timing_parts.push(format!("{}发起", format_relative_time(Some(age))));
    }
    if run.elapsed_seconds.is_some() {
        timing_parts.push(format!("用时 {}", format_duration_zh(run.elapsed_seconds)));
    }
    if let Some(idle) = run.idle_seconds {
        timing_parts.push(format!("静默 {}", format_duration_zh(Some(idle))));
    }
    if let Some(q) = run.queued_seconds.filter(|&s| s > 0) {
        timing_parts.push(format!("排队 {}", format_duration_zh(Some(q))));
    }
    if let Some(turns) = run.turns {
        timing_parts.push(format!("{turns} 轮"));
    }
    // `chain_round` is already shown in the detail pane title (`第N轮`).
    if run.appended_total > 0 {
        timing_parts.push(format!(
            "已追加 {} 条，待投递 {} 条",
            run.appended_total, run.appended_pending
        ));
    } else if run.pending_reply {
        timing_parts.push("有待续追问".to_string());
    }
    if !timing_parts.is_empty() {
        push_wrapped(&mut out, &timing_parts.join(" · "), width, muted());
    }
    if let Some(ref cl) = run.claim_label {
        push_wrapped(
            &mut out,
            cl,
            width,
            Style::default().fg(STATUS_RUNNING),
        );
    } else if let Some(ref dl) = run.defer_label {
        push_wrapped(&mut out, dl, width, muted());
    }
    if run.interrupted_by_now {
        push_wrapped(
            &mut out,
            "中断: 本轮被 rway reply --now 打断",
            width,
            Style::default().fg(STATUS_PENDING),
        );
    } else if run.reply_now {
        push_wrapped(
            &mut out,
            "续做来源: 由 rway reply --now 打断上一轮后在同会话发起",
            width,
            Style::default().fg(STATUS_PENDING),
        );
    }

    // Three-gate horizontal bar (验收 │ 审查 │ 预合并)
    let accept_part = match &run.accept {
        AcceptStatus::Passed { .. } => {
            if let Some(c) = card_l1.filter(|c| c.accept_layers_total > 0) {
                format!("验收 ✓ ({}/{}步)", c.accept_layers_passed, c.accept_layers_total)
            } else {
                "验收 ✓".to_string()
            }
        }
        AcceptStatus::Failed { exit_code, .. } => match exit_code {
            Some(code) => format!("验收 ✗(exit={code})"),
            None => "验收 ✗".to_string(),
        },
        AcceptStatus::NotExecuted { .. } => "验收 未执行".to_string(),
        AcceptStatus::None => "验收 -".to_string(),
    };
    let review_part = run
        .review
        .as_ref()
        .map(ReviewInfo::detail_label)
        .filter(|s| !s.is_empty())
        .map(|s| format!("审查 {s}"))
        .unwrap_or_else(|| "审查 -".to_string());
    let premerge_part = run
        .premerge
        .as_ref()
        .map(PremergeInfo::full_label)
        .filter(|s| !s.is_empty())
        .map(|s| format!("预合并 {s}"))
        .unwrap_or_else(|| "预合并 -".to_string());
    push_wrapped(
        &mut out,
        &format!("门禁: {accept_part}  │  {review_part}  │  {premerge_part}"),
        width,
        primary(),
    );

    // L1 Review Card risks & reviewer focus (loaded on demand from `<runsDir>/<run>/card.json`,
    // with graceful fallback to L0 `status["card"]`).
    if let Some(card) = card_l1 {
        out.push(Line::raw(""));
        let test_delta = if card.tests_added > 0 || card.tests_modified > 0 || card.tests_deleted > 0
        {
            format!(
                " · 测试 +{}/~{}/-{}",
                card.tests_added, card.tests_modified, card.tests_deleted
            )
        } else {
            String::new()
        };
        let risk_hdr = if card.risks.is_empty() {
            format!("审查卡风险与焦点 (L1{test_delta})")
        } else {
            format!(
                "审查卡风险与焦点 (L1 · 命中 {} 项风险{test_delta})",
                card.risks.len()
            )
        };
        out.push(section_header(&risk_hdr));
        if card.risks.is_empty() {
            push_indented_wrapped(
                &mut out,
                "  ",
                "✓ 0 风险项（规则与审查员均未检出高风险改动）",
                width,
                Style::default().fg(STATUS_RUNNING),
            );
        } else {
            for r in &card.risks {
                let sev_low = r.severity.to_ascii_lowercase();
                let sev_zh = match sev_low.as_str() {
                    "critical" => "严重",
                    "high" => "高",
                    "medium" => "中",
                    "low" => "低",
                    other if !other.is_empty() => other,
                    _ => "风险",
                };
                let sev_color = match sev_low.as_str() {
                    "critical" | "high" => STATUS_FAILED,
                    "medium" => STATUS_PENDING,
                    _ => STATUS_QUEUED,
                };
                let loc = match r.line {
                    Some(l) if !r.path.is_empty() => format!("{}:{l}", r.path),
                    _ => r.path.clone(),
                };
                let delta = if r.added > 0 || r.deleted > 0 {
                    format!(" (+{}/-{})", r.added, r.deleted)
                } else {
                    String::new()
                };
                let cat = if r.category.is_empty() {
                    sev_zh.to_string()
                } else {
                    format!("{sev_zh} · {}", r.category)
                };
                push_indented_wrapped(
                    &mut out,
                    "  ",
                    &format!("[{cat}] {loc}{delta}"),
                    width,
                    Style::default()
                        .fg(sev_color)
                        .add_modifier(Modifier::BOLD),
                );
                if !r.reason.is_empty() {
                    push_indented_wrapped(&mut out, "    └ ", &r.reason, width, muted());
                }
            }
        }
        if !card.review_summary.is_empty() {
            let round_prefix = if card.review_round > 0 {
                format!("Reviewer 第{}轮结论: ", card.review_round)
            } else {
                "Reviewer 结论: ".to_string()
            };
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("{round_prefix}{}", card.review_summary),
                width,
                primary(),
            );
        }
    } else if let Some(l0) = &run.card_l0 {
        out.push(Line::raw(""));
        out.push(section_header("审查卡摘要 (L0)"));
        if l0.risk_count == 0 {
            push_indented_wrapped(
                &mut out,
                "  ",
                "✓ 0 风险项",
                width,
                Style::default().fg(STATUS_RUNNING),
            );
        } else {
            let sev_part = l0
                .max_severity
                .as_deref()
                .filter(|s| !s.is_empty())
                .map(|s| format!("（最高 {s}）"))
                .unwrap_or_default();
            let sum_part = if l0.summary.is_empty() {
                String::new()
            } else {
                format!(" · {}", l0.summary)
            };
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("命中 {} 项风险{sev_part}{sum_part}", l0.risk_count),
                width,
                Style::default().fg(STATUS_PENDING),
            );
        }
    }

    // Liveness activity ("正在做什么") & stall warning
    if let Some(act) = &run.activity {
        if !act.label.is_empty() {
            let act_color = match act.kind.as_str() {
                "running_command" | "thinking" => STATUS_RUNNING,
                "waiting" => STATUS_QUEUED,
                "quota" => STATUS_PENDING,
                "error" => STATUS_FAILED,
                _ => STATUS_RUNNING,
            };
            push_wrapped(
                &mut out,
                &format!("正在做什么: {}", act.label),
                width,
                Style::default().fg(act_color).add_modifier(Modifier::BOLD),
            );
        }
    }
    if let Some(sw) = &run.stall_warning {
        let det = sw.detail.as_deref().unwrap_or(&sw.kind);
        push_wrapped(
            &mut out,
            &format!("⚠ 卡住提醒 ({}): {det}", sw.kind),
            width,
            Style::default()
                .fg(STATUS_PENDING)
                .add_modifier(Modifier::BOLD),
        );
        if let Some(sc) = &sw.self_check {
            push_wrapped(&mut out, &format!("  自检: {sc}"), width, muted());
        }
    }
    if let Some(sw) = &run.agy_account_switch {
        push_wrapped(
            &mut out,
            &sw.format_line(false),
            width,
            Style::default().fg(STATUS_PENDING),
        );
    }
    if let Some(sw) = &run.review_agy_account_switch {
        push_wrapped(
            &mut out,
            &sw.format_line(true),
            width,
            Style::default().fg(STATUS_PENDING),
        );
    }

    // Remote execution details & output tail (no ssh required)
    if let Some(re) = &run.remote_exec {
        let queue_zh = match re.queue.as_deref() {
            Some("remote-light") => "轻队列",
            Some("remote-heavy") => "重队列",
            _ => "远端",
        };
        let header_line = if re.active {
            let st_zh = if re.running { "运行中" } else { "排队中" };
            let dur_s = re
                .elapsed_seconds
                .map(|s| format!(" · 已跑 {}", format_duration_zh(Some(s))))
                .unwrap_or_default();
            format!("远端执行: @{} · {queue_zh} · {st_zh}{dur_s}", re.host)
        } else {
            format!("远端机器: @{}", re.host)
        };
        let re_style = if re.active && re.running {
            Style::default()
                .fg(STATUS_RUNNING)
                .add_modifier(Modifier::BOLD)
        } else if re.active {
            Style::default()
                .fg(STATUS_QUEUED)
                .add_modifier(Modifier::BOLD)
        } else {
            muted()
        };
        push_wrapped(&mut out, &header_line, width, re_style);
        if let Some(cmd) = &re.cmd {
            push_indented_wrapped(&mut out, "  命令: ", cmd, width, primary());
        }
        if !re.output_tail.is_empty() {
            out.push(Line::raw(""));
            out.push(section_header(&format!(
                "远端输出尾部 (最近 {} 行)",
                re.output_tail.len()
            )));
            for line in &re.output_tail {
                push_indented_wrapped(&mut out, "  ", line, width, muted());
            }
        }
    }

    // Reply / rework / append rounds (aligned with `delegate card` each-round original pointers)
    if run.chain_rounds.len() > 1 {
        let total_rounds = run.chain_rounds.len().max(run.chain_round);
        let multi_run = run
            .chain_rounds
            .iter()
            .map(|r| r.run.as_str())
            .filter(|id| !id.is_empty())
            .collect::<std::collections::BTreeSet<_>>()
            .len()
            > 1;
        out.push(Line::raw(""));
        out.push(section_header(&format!(
            "会话轮次与各轮原文 (共 {total_rounds} 轮)"
        )));
        for r in &run.chain_rounds {
            let kind_zh = match r.kind.as_str() {
                "rework" => "返工",
                "append" => "追加",
                "reply" => "续复",
                _ => "初稿",
            };
            let st_zh = if r.question {
                "提问"
            } else {
                match r.state.as_str() {
                    "running" => "运行中",
                    "scouting" => "探路中",
                    "waiting" => "等待中",
                    "starting" => "启动中",
                    "delivered" => "已交付",
                    "answered" => "已答复",
                    "rejected" => "未通过",
                    "stopped" if r.interrupted_by_now => "已停止（被 --now 打断）",
                    "stopped" => "已停止",
                    "failed" => "失败",
                    "archived" => "已归档",
                    _ => "",
                }
            };
            let mut tags = Vec::new();
            if multi_run && !r.run.is_empty() {
                tags.push(r.run.clone());
            }
            tags.push(kind_zh.to_string());
            if !st_zh.is_empty() {
                tags.push(st_zh.to_string());
            }
            let tag_str = if r.current {
                format!("{}，当前", tags.join(" · "))
            } else {
                tags.join(" · ")
            };
            let dur = r
                .elapsed_seconds
                .map(|s| format!(" · {}", format_duration_zh(Some(s))))
                .unwrap_or_default();
            let header = format!("第 {} 轮（{tag_str}）{dur}", r.round);
            let style = if r.current { primary() } else { muted() };
            push_indented_wrapped(&mut out, "  - ", &header, width, style);
            if let Some(ref p) = r.path {
                let fname = std::path::Path::new(p)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or(p.as_str());
                let stats = match (r.total_lines, r.total_chars) {
                    (Some(l), Some(c)) => format!(" ({l} 行 / {c} 字)"),
                    (None, Some(c)) => format!(" ({c} 字)"),
                    _ => String::new(),
                };
                push_indented_wrapped(&mut out, "    └ ", &format!("{fname}{stats}"), width, muted());
            }
        }
    }

    // Queue info
    if run.queue_reason.is_some()
        || run.queue_ahead.is_some()
        || run.measure_waiting_ahead.is_some()
    {
        let mut q_parts = Vec::new();
        if let Some(reason) = &run.queue_reason {
            q_parts.push(reason.clone());
        }
        if let Some(ahead) = run.queue_ahead.or(run.measure_waiting_ahead) {
            q_parts.push(format!("前方 {ahead} 个"));
        }
        push_wrapped(
            &mut out,
            &format!("排队: {}", q_parts.join(" · ")),
            width,
            Style::default().fg(STATUS_QUEUED),
        );
    }

    // Acceptance (only expand when there is command/failure detail beyond the `门禁:` bar)
    match &run.accept {
        AcceptStatus::Passed { command } if !command.is_empty() => {
            push_wrapped(
                &mut out,
                &format!("验收 ✓ {command}"),
                width,
                Style::default().fg(STATUS_RUNNING),
            );
        }
        AcceptStatus::Passed { .. } => {}
        AcceptStatus::Failed { command, exit_code } => {
            let code_s = exit_code.map(|c| format!(" exit={c}")).unwrap_or_default();
            push_wrapped(
                &mut out,
                &format!("验收 ✗ 未通过{code_s} ({command})"),
                width,
                Style::default()
                    .fg(STATUS_FAILED)
                    .add_modifier(Modifier::BOLD),
            );
        }
        AcceptStatus::NotExecuted { command, infra } => {
            let reason = if *infra { "基础设施/排队" } else { "未执行" };
            push_wrapped(
                &mut out,
                &format!("验收 ! {reason} ({command})"),
                width,
                Style::default().fg(STATUS_PENDING),
            );
        }
        AcceptStatus::None => {}
    }

    // Review status (only expand when actionable or carrying extra detail beyond `门禁:`)
    if let Some(rev) = &run.review {
        let label = rev.detail_label();
        let has_extra = rev.upgraded_by.is_some()
            || !rev.controller_paths.is_empty()
            || rev.sign_hash.is_some()
            || (rev.needs_attention && rev.verdict.as_deref() != Some("PASS"));
        let is_plain_pass = rev.verdict.as_deref() == Some("PASS")
            && rev.status != "reviewing"
            && rev.status != "reworking"
            && !has_extra;
        if !label.is_empty() && !is_plain_pass {
            let (rev_color, bold) = if rev.status == "reviewing" {
                (STATUS_QUEUED, true)
            } else if rev.status == "reworking" || rev.verdict.as_deref() == Some("REWORK") {
                (STATUS_PENDING, true)
            } else if rev.verdict.as_deref() == Some("PASS") {
                (STATUS_RUNNING, false)
            } else if rev.verdict.as_deref() == Some("NEEDS_CONTROLLER") {
                (STATUS_FAILED, true)
            } else {
                (STATUS_PENDING, false)
            };
            let mut style = Style::default().fg(rev_color);
            if bold {
                style = style.add_modifier(Modifier::BOLD);
            }
            let attn = if rev.needs_attention && rev.verdict.as_deref() != Some("PASS") {
                " · ⚠ 需主控关注"
            } else {
                ""
            };
            push_wrapped(&mut out, &format!("审查: {label}{attn}"), width, style);
            if let Some(up) = &rev.upgraded_by {
                push_wrapped(&mut out, &format!("  升级原因: {up}"), width, muted());
            }
            if !rev.controller_paths.is_empty() {
                push_wrapped(
                    &mut out,
                    &format!("  controllerReviewPaths: {}", rev.controller_paths.join("、")),
                    width,
                    Style::default().fg(STATUS_PENDING),
                );
            }
            if let Some(hash) = &rev.sign_hash {
                let sign_note = if rev.sign_valid {
                    "已签字有效"
                } else if rev.sign_invalidated {
                    "签字已失效"
                } else {
                    "待签字"
                };
                push_wrapped(
                    &mut out,
                    &format!("  签字哈希 ({sign_note}): {hash}"),
                    width,
                    muted(),
                );
            }
        }
    }

    // Premerge / fast-forward status (only expand on stale/conflict/failed; ready/running is already in `门禁:`)
    if !run.applied {
        if let Some(pm) = &run.premerge {
            let lbl = pm.full_label();
            if !lbl.is_empty() && matches!(pm.status.as_str(), "stale" | "conflict" | "failed") {
                let (pm_color, bold) = match pm.status.as_str() {
                    "ready" => (STATUS_RUNNING, false),
                    "running" | "pending" => (STATUS_QUEUED, true),
                    "stale" => (STATUS_PENDING, true),
                    "conflict" | "failed" => (STATUS_FAILED, true),
                    _ => (STATUS_PENDING, false),
                };
                let mut style = Style::default().fg(pm_color);
                if bold {
                    style = style.add_modifier(Modifier::BOLD);
                }
                push_wrapped(&mut out, &format!("预合并: {lbl}"), width, style);
                if matches!(pm.status.as_str(), "conflict" | "failed") {
                    if let Some(log) = &pm.log {
                        push_wrapped(&mut out, &format!("  日志: {log}"), width, muted());
                    }
                }
            }
        }
    }

    // Alerts (only when present)
    if !run.protect_violation.is_empty() {
        push_wrapped(
            &mut out,
            &format!("! 受保护路径改动: {}", run.protect_violation.join(", ")),
            width,
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        );
    }
    if run.source_write_violation {
        push_wrapped(
            &mut out,
            "! 源仓库写入违规",
            width,
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        );
    }
    if !run.prompt_protected_paths.is_empty() {
        push_wrapped(
            &mut out,
            &format!(
                "受保护路径提示: {}",
                run.prompt_protected_paths.join(", ")
            ),
            width,
            Style::default().fg(STATUS_PENDING),
        );
    }
    if !run.conflict_markers.is_empty() {
        push_wrapped(
            &mut out,
            &format!("! 冲突标记未解: {}", run.conflict_markers.join(", ")),
            width,
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        );
    }
    if let Some(err) = &run.error {
        push_wrapped(
            &mut out,
            &format!("错误: {err}"),
            width,
            Style::default().fg(STATUS_FAILED),
        );
    } else if let Some(terr) = &run.transient_error {
        push_wrapped(
            &mut out,
            &format!("上游中断 (续做 {} 次): {terr}", run.resumes),
            width,
            Style::default().fg(STATUS_PENDING),
        );
    }

    // 2. 结论摘要 (Markdown rendered cleanly)
    if let Some((excerpt, truncated, total_chars)) = app.selected_result_excerpt() {
        if !excerpt.trim().is_empty() {
            out.push(Line::raw(""));
            out.push(section_header("结论摘要"));
            out.extend(render_markdown(&excerpt, "  ", width));
            if truncated {
                out.push(Line::from(Span::styled(
                    format!("  … 共 {total_chars} 字"),
                    muted(),
                )));
            }
        }
    } else if let Some(err) = app.selected_result_error() {
        out.push(Line::raw(""));
        out.push(section_header("结论摘要"));
        push_indented_wrapped(&mut out, "  ", err, width, muted());
    } else if run.has_result {
        out.push(Line::raw(""));
        out.push(section_header("结论摘要"));
        out.push(Line::from(Span::styled("  加载中…", muted())));
    }

    // 3. 最近命令 (only when present; accept command is already shown in the 验收 line above)
    if let Some(last) = &run.last_command {
        out.push(Line::raw(""));
        out.push(section_header("最近命令"));
        // Idle duration is already shown in the timing metadata line above.
        push_indented_wrapped(&mut out, "  ", last, width, primary());
    }

    // 4. 改动文件（按目录汇总 + 小条形图，仅在有改动时展示）
    let (files, added, deleted) = run.display_changes();
    if files > 0 || !run.dir_changes.is_empty() {
        out.push(Line::raw(""));
        let summary = if added > 0 || deleted > 0 {
            format!("改动分布 ({files} 文件 +{added}/-{deleted})")
        } else {
            format!("改动分布 ({files} 文件)")
        };
        out.push(section_header(&summary));
        let max_dir_lines = run
            .dir_changes
            .iter()
            .map(|d| d.added.saturating_add(d.deleted))
            .max()
            .unwrap_or(0);
        let bar_slots: usize = if width >= 48 { 8 } else { 5 };
        let stats_w: usize = 20 + bar_slots;
        let dir_w = width.saturating_sub(stats_w + 3).max(8);

        for d in &run.dir_changes {
            let dir_col = pad_right(&d.path, dir_w);
            let files_part = if d.files > 0 {
                format!("{:>2}f ", d.files)
            } else {
                "    ".to_string()
            };
            let delta_part = if d.added > 0 || d.deleted > 0 {
                pad_left(&format!("+{}/-{}", d.added, d.deleted), 12)
            } else {
                " ".repeat(12)
            };

            let mut row_spans = vec![
                Span::raw("  "),
                Span::styled(dir_col, primary()),
                Span::raw(" "),
                Span::styled(files_part, muted()),
                Span::styled(delta_part, muted()),
                Span::raw(" "),
            ];

            let (a_c, d_c, n_c) = if max_dir_lines > 0 {
                let tot = d.added.saturating_add(d.deleted);
                let filled = (((tot as f64 / max_dir_lines as f64) * bar_slots as f64).ceil()
                    as usize)
                    .clamp(usize::from(tot > 0), bar_slots);
                if d.deleted == 0 {
                    (filled, 0, 0)
                } else if d.added == 0 {
                    (0, filled, 0)
                } else if filled == 1 {
                    if d.added >= d.deleted {
                        (1, 0, 0)
                    } else {
                        (0, 1, 0)
                    }
                } else {
                    let mut dc = ((d.deleted as f64 / tot as f64) * filled as f64).round() as usize;
                    dc = dc.clamp(1, filled - 1);
                    (filled - dc, dc, 0)
                }
            } else {
                diff_bar_segments(0, 0, d.files as u64, bar_slots)
            };
            let empty_c = bar_slots.saturating_sub(a_c + d_c + n_c);
            if a_c > 0 {
                row_spans.push(Span::styled(
                    "▪".repeat(a_c),
                    Style::default().fg(STATUS_RUNNING),
                ));
            }
            if d_c > 0 {
                row_spans.push(Span::styled(
                    "▪".repeat(d_c),
                    Style::default().fg(STATUS_FAILED),
                ));
            }
            if n_c > 0 {
                row_spans.push(Span::styled("▪".repeat(n_c), muted()));
            }
            if empty_c > 0 {
                row_spans.push(Span::styled("·".repeat(empty_c), muted()));
            }
            out.push(Line::from(row_spans));
        }
        if run.dirs_more > 0 {
            out.push(Line::from(Span::styled(
                format!("  … 另有 {} 个目录", run.dirs_more),
                muted(),
            )));
        }
    }

    // Pending notes (only when present)
    if !run.notes.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header(&format!("待办 ({})", run.pending_notes)));
        for note in &run.notes {
            let mark = if note.done { "[✓]" } else { "[ ]" };
            let style = if note.done {
                muted()
            } else {
                Style::default().fg(STATUS_PENDING)
            };
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("{mark} #{}: {}", note.index, note.text),
                width,
                style,
            );
        }
    }

    // 5. 下一步 (only when present)
    if run.next_step.is_some() || run.recovery.is_some() {
        out.push(Line::raw(""));
        out.push(section_header("下一步"));
        if let Some(next) = &run.next_step {
            push_indented_wrapped(
                &mut out,
                "  ",
                next,
                width,
                Style::default().fg(STATUS_PENDING),
            );
        }
        if let Some(rec) = &run.recovery {
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("恢复: {rec}"),
                width,
                Style::default().fg(STATUS_FAILED),
            );
        }
    }

    out
}


fn render_dag_queue_row(q: &DagQueueItem, selected: bool, width: usize) -> Line<'static> {
    let (glyph, color) = match q.status.as_str() {
        "pending" | "dispatching" => ("▸", Some(STATUS_QUEUED)),
        "dispatched" => ("✓", Some(STATUS_RUNNING)),
        "paused" => ("!", Some(STATUS_FAILED)),
        _ => ("·", None),
    };
    let after = q.after.join(",");
    let extra = if let Some(reason) = &q.pause_reason {
        format!(" · {reason}")
    } else if let Some(rid) = &q.run_id {
        format!(" -> {rid}")
    } else {
        format!(" · after: {after}")
    };
    let text = format!("{} {} [{}{}]", q.status_badge(), q.name, q.repo, extra);
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let accent = match color {
            Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
            None => bold_primary(),
        };
        let body = truncate(&text, width.saturating_sub(4));
        let used = 4 + display_width(&body);
        let pad = width.saturating_sub(used);
        return Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(format!(" {glyph} "), rev.add_modifier(Modifier::BOLD)),
            Span::styled(body, rev),
            Span::styled(" ".repeat(pad), rev),
        ]);
    }
    let st = match color {
        Some(c) => Style::default().fg(c),
        None => muted(),
    };
    Line::from(vec![
        Span::raw("  "),
        Span::styled(format!("{glyph} "), st.add_modifier(Modifier::BOLD)),
        Span::styled(truncate(&text, width.saturating_sub(4)), st),
    ])
}

fn render_dag_queue_detail_pane(
    frame: &mut Frame,
    app: &mut App,
    q: &DagQueueItem,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let mut out: Vec<Line<'static>> = Vec::new();
    let badge_color = match q.status.as_str() {
        "pending" | "dispatching" => STATUS_QUEUED,
        "dispatched" => STATUS_RUNNING,
        "paused" => STATUS_FAILED,
        _ => Color::DarkGray,
    };
    out.push(Line::from(vec![
        Span::styled(
            format!(" {} ", q.status_badge()),
            Style::default()
                .fg(badge_color)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(q.name.clone(), bold_primary()),
    ]));
    let created_display = format_iso_local_short(&q.created_at, &app.snapshot.today_ymd)
        .unwrap_or_else(|| q.created_at.clone());
    push_wrapped(
        &mut out,
        &format!("仓库: {} · 状态: {} · 创建于 {}", q.repo, q.status, created_display),
        inner_w,
        muted(),
    );
    out.push(Line::raw(""));
    out.push(section_header("上游依赖"));
    for dep in &q.after {
        push_indented_wrapped(&mut out, "  - ", dep, inner_w, primary());
    }
    if let Some(rid) = &q.run_id {
        out.push(Line::raw(""));
        out.push(section_header("已派发任务"));
        push_indented_wrapped(&mut out, "  ", rid, inner_w, Style::default().fg(STATUS_RUNNING));
    }
    if let Some(reason) = &q.pause_reason {
        out.push(Line::raw(""));
        out.push(section_header("暂停原因"));
        push_indented_wrapped(
            &mut out,
            "  ",
            reason,
            inner_w,
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        );
    }
    out.push(Line::raw(""));
    out.push(section_header("提示词文件"));
    push_indented_wrapped(&mut out, "  ", &q.prompt_file, inner_w, muted());

    let max_scroll = out.len().saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let title = Line::from(Span::styled(
        format!(" 续派: {} ", truncate(&q.name, inner_w.saturating_sub(10))),
        if focused { bold_primary() } else { muted() },
    ));
    let block = rounded_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let visible: Vec<Line> = out
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}


fn render_merge_detail_item(
    frame: &mut Frame,
    app: &mut App,
    m: &MergeRunItem,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let mut out: Vec<Line<'static>> = Vec::new();
    let badge_color = if m.applied {
        Color::DarkGray
    } else if m.merged_count > 0 && m.merge_accept_ok {
        STATUS_RUNNING
    } else {
        STATUS_FAILED
    };
    let badge_text = if m.applied {
        "已合回"
    } else if m.merged_count > 0 && m.merge_accept_ok {
        "待主控 apply"
    } else {
        "需检查"
    };
    // Merge run ID is shown in the detail pane title; body starts with status badge + repo/baseline.
    let base_short = &m.base_head[..m.base_head.len().min(7)];
    let head_short = &m.head[..m.head.len().min(7)];
    out.push(Line::from(vec![
        Span::styled(
            format!(" {badge_text} "),
            Style::default()
                .fg(badge_color)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(
            format!("{} · {base_short} → {head_short}", m.repo_label),
            bold_primary(),
        ),
    ]));
    push_wrapped(
        &mut out,
        &format!(
            "合入 {} / 跳过 {} / 可自主合入 {}",
            m.merged_count, m.skipped_count, m.auto_merge_count
        ),
        inner_w,
        muted(),
    );
    let ma_label = if m.merge_accept_skipped {
        "未执行".to_string()
    } else if m.merge_accept_ok {
        format!("PASS ({})", m.merge_accept_cmd)
    } else {
        format!("FAIL ({})", m.merge_accept_cmd)
    };
    push_wrapped(&mut out, &format!("总验收 mergeAccept: {ma_label}"), inner_w, primary());
    if !m.report_path.is_empty() {
        push_wrapped(&mut out, &format!("报告: {}", m.report_path), inner_w, muted());
    }

    out.push(Line::raw(""));
    out.push(section_header("逐项明细"));
    for it in &m.items {
        let is_merged = it.status == "MERGED";
        let st_style = if is_merged {
            Style::default().fg(STATUS_RUNNING).add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(STATUS_FAILED).add_modifier(Modifier::BOLD)
        };
        let short_commit = &it.commit[..it.commit.len().min(7)];
        let auto_str = if is_merged {
            if it.auto_merge {
                " [可自主合入]"
            } else {
                " [待主控点头]"
            }
        } else {
            ""
        };
        let acc_str = match it.accept_ok {
            Some(true) => " 验✓",
            Some(false) => " 验✗",
            None => "",
        };
        let header = if is_merged {
            format!("{} {} {}{acc_str}{auto_str}", it.run, short_commit, it.title)
        } else {
            format!("{} {}", it.run, it.reason)
        };
        out.push(Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("{:<7} ", it.status), st_style),
            Span::styled(truncate(&header, inner_w.saturating_sub(10)), primary()),
        ]));
    }

    out.push(Line::raw(""));
    // Keybind `a` is already shown in the Merges bottom bar.
    out.push(section_header("下一步"));
    push_indented_wrapped(
        &mut out,
        "  ",
        &format!("rway apply --keep-commits {}", m.merge_run),
        inner_w,
        Style::default().fg(STATUS_QUEUED),
    );

    let max_scroll = out.len().saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let title = Line::from(Span::styled(
        format!(" {} ", truncate(&m.merge_run, inner_w.saturating_sub(4))),
        if focused { bold_primary() } else { muted() },
    ));
    let block = rounded_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let visible: Vec<Line> = out
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn render_candidate_detail_item(
    frame: &mut Frame,
    app: &mut App,
    c: &RadarCandidateItem,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let mut out: Vec<Line<'static>> = Vec::new();
    let (badge, badge_color) = if c.brief_ready {
        ("可直接写成任务说明", STATUS_RUNNING)
    } else {
        ("需主控细化", STATUS_PENDING)
    };
    // Candidate ID is shown in the detail pane title; body starts with readiness badge + title.
    out.push(Line::from(vec![
        Span::styled(
            format!(" {badge} "),
            Style::default()
                .fg(badge_color)
                .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        ),
        Span::raw(" "),
        Span::styled(c.title.clone(), bold_primary()),
    ]));
    push_wrapped(
        &mut out,
        &format!(
            "仓库: {} · 粗估成本: {} · 首次发现: {}",
            c.repo_label, c.cost, c.first_seen_at
        ),
        inner_w,
        muted(),
    );
    if !c.brief_note.is_empty() {
        push_wrapped(&mut out, &format!("说明: {}", c.brief_note), inner_w, muted());
    }
    if !c.picked_at.is_empty() {
        push_wrapped(&mut out, &format!("已于 {} 生成任务草稿", c.picked_at), inner_w, muted());
    }

    out.push(Line::raw(""));
    out.push(section_header("证据锚点"));
    for ev in &c.evidence {
        push_indented_wrapped(&mut out, "  - ", ev, inner_w, Style::default().fg(STATUS_QUEUED));
    }

    out.push(Line::raw(""));
    out.push(section_header("建议做法"));
    for line in c.suggestion.lines() {
        push_indented_wrapped(&mut out, "  ", line, inner_w, primary());
    }

    out.push(Line::raw(""));
    // `radar pick` only creates a brief draft and does not dispatch automatically.
    // Keybind `p` is already shown in the Candidates bottom bar.
    out.push(section_header("生成任务草稿"));
    push_indented_wrapped(
        &mut out,
        "  ",
        &format!("rway radar pick {}", c.id),
        inner_w,
        Style::default().fg(STATUS_RUNNING),
    );
    if !c.board_path.is_empty() {
        push_wrapped(&mut out, &format!("候选板: {}", c.board_path), inner_w, muted());
    }

    let max_scroll = out.len().saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let title = Line::from(Span::styled(
        format!(" {} ", c.id),
        if focused { bold_primary() } else { muted() },
    ));
    let block = rounded_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let visible: Vec<Line> = out
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}


// ---------------------------------------------------------------------------
// `2 工作` View: Left Dependency Tree + Right Live Work Card
// ---------------------------------------------------------------------------

pub(crate) fn run_stage_color(stage: RunStage) -> Color {
    match stage {
        RunStage::Scout => STATUS_QUEUED,
        RunStage::Code => STATUS_RUNNING,
        RunStage::Accept => STATUS_QUEUED,
        RunStage::Review => STATUS_QUEUED,
        RunStage::Rework => STATUS_PENDING,
        RunStage::ReadyMerge => STATUS_PENDING,
    }
}

fn work_bucket_color(bucket: WorkBucket) -> Option<Color> {
    match bucket {
        WorkBucket::Owner => Some(STATUS_FAILED),
        WorkBucket::NeedsAction => Some(STATUS_PENDING),
        WorkBucket::InProgress => Some(STATUS_RUNNING),
        WorkBucket::Ready => Some(STATUS_QUEUED),
        WorkBucket::Waiting
        | WorkBucket::TimedWait
        | WorkBucket::Deferred
        | WorkBucket::Done
        | WorkBucket::Dropped => None,
    }
}

pub(crate) fn work_item_glyph_color(w: &WorkItem) -> (&'static str, Option<Color>) {
    if w.state == "done" {
        return if w.closed_kind == "dropped" {
            ("✕", Some(STATUS_FAILED))
        } else {
            ("✓", None)
        };
    }
    if let Some(ow) = &w.owner {
        return match ow.kind {
            OwnerKind::Act => ("★", Some(STATUS_FAILED)),
            OwnerKind::Nod => ("◆", Some(STATUS_PENDING)),
            OwnerKind::Card => ("◈", Some(STATUS_PENDING)),
            OwnerKind::Direction => ("◇", Some(STATUS_QUEUED)),
        };
    }
    match w.state.as_str() {
        "attention" => ("!", Some(STATUS_PENDING)),
        "verify" => ("◎", Some(STATUS_PENDING)),
        "active" => ("●", Some(STATUS_RUNNING)),
        "ready" => ("▸", Some(STATUS_QUEUED)),
        "blocked" => ("◌", Some(STATUS_QUEUED)),
        "deferred" => ("·", None),
        _ => ("·", None),
    }
}

pub(crate) fn table_row_state_glyph_color(state: &str) -> (&'static str, Option<Color>) {
    match state {
        "attention" => ("!", Some(STATUS_PENDING)),
        "verify" => ("◎", Some(STATUS_PENDING)),
        "active" => ("●", Some(STATUS_RUNNING)),
        "ready" => ("▸", Some(STATUS_QUEUED)),
        "blocked" => ("◌", Some(STATUS_QUEUED)),
        "deferred" => ("·", None),
        "done" => ("✓", None),
        _ => ("·", None),
    }
}

pub(crate) fn render_work_tab(frame: &mut Frame, app: &mut App, area: Rect) {
    if let Some(body) = tab_columns(app.tab, area) {
        render_work_tree_pane(frame, app, body[0], true);
        render_work_detail_pane(frame, app, body[1]);
    } else {
        app.focus = FocusPane::List;
        render_work_tree_pane(frame, app, area, false);
    }
}

fn render_work_detail_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::Detail && matches!(app.overlay, Overlay::None);
    if app.selected_run_indices().is_some()
        || app.selected_merge_row().is_some()
        || app.selected_dag_queue().is_some()
    {
        render_detail_pane(frame, app, area);
        return;
    }
    if let Some(cand) = app.selected_work_candidate().cloned() {
        render_candidate_detail_item(frame, app, &cand, area, focused);
        return;
    }
    if let Some((tbl, row)) = app
        .selected_external_table_row()
        .map(|(t, r)| (t.clone(), r.clone()))
    {
        render_external_table_row_detail(frame, app, &tbl, &row, area, focused);
        return;
    }
    if let Some(tbl) = app.selected_external_table_header().cloned() {
        render_external_table_header_detail(frame, app, &tbl, area, focused);
        return;
    }
    if let Some((tbl, count, expanded)) = app
        .selected_external_table_folded_rows()
        .map(|(t, c, e)| (t.clone(), c, e))
    {
        render_external_table_folded_detail(frame, &tbl, count, expanded, area, focused);
        return;
    }
    if let Some(&WorkRow::FoldToggle {
        kind,
        count,
        expanded,
    }) = app.selected_work_row.and_then(|i| app.work_rows.get(i))
    {
        render_fold_toggle_detail(frame, app, kind, count, expanded, area, focused);
        return;
    }
    let Some(item) = app.selected_work_item().cloned() else {
        let block = rounded_block(Line::from(Span::styled(" 工作卡 / 审查卡 ", muted())), focused);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                " 选择左侧工作项或运行子行查看详情",
                muted(),
            ))),
            inner,
        );
        return;
    };

    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let lines = build_work_card_lines(app, &item, inner_w);
    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let scroll_hint = if total > inner_h {
        format!(" {}/{} ", app.detail_scroll + 1, total)
    } else {
        String::new()
    };
    let repo_part = if item.repo_label.is_empty() {
        String::new()
    } else {
        format!(" [{}]", item.repo_label)
    };
    let title_str = format!(" 工作卡{repo_part} · i 详情 ");
    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.saturating_sub(2)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );
    if !scroll_hint.is_empty() {
        block = block.title_bottom(Line::from(Span::styled(scroll_hint, muted())));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible: Vec<Line> = lines
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn render_fold_toggle_detail(
    frame: &mut Frame,
    app: &App,
    kind: WorkFoldKind,
    count: usize,
    expanded: bool,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let group_name = match kind {
        WorkFoldKind::Deferred => "暂缓",
        WorkFoldKind::Candidates => "侦察候选",
        WorkFoldKind::Done => "已完成",
        WorkFoldKind::Dropped => "已否/已放弃",
        WorkFoldKind::Unregistered => "未登记运行",
        WorkFoldKind::UnregisteredHistory => "历史已收敛",
        WorkFoldKind::DagQueue => "续派队列",
        WorkFoldKind::DagQueueHistory => "历史已派",
        WorkFoldKind::Merges => "合入批次",
        WorkFoldKind::ExternalTables => "外挂表",
    };
    let title_str = format!(" 分组摘要 · {group_name} ({count} 条) ");
    let block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.saturating_sub(2)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let state_label = if expanded { "已展开" } else { "已折叠" };
    let state_style = if expanded {
        Style::default().fg(STATUS_RUNNING).add_modifier(Modifier::BOLD)
    } else {
        muted()
    };
    lines.push(Line::from(vec![
        Span::styled(" 状态：", muted()),
        Span::styled(state_label, state_style),
        Span::styled(format!("  ·  共 {count} 条"), primary()),
    ]));

    let counts = app.snapshot.work_counts();
    match kind {
        WorkFoldKind::Deferred => {
            if let Some(cl) = app.snapshot.eta.work.earliest_deferred_clock.as_deref() {
                lines.push(Line::from(vec![
                    Span::styled(" 最早唤醒：", muted()),
                    Span::styled(cl.to_string(), Style::default().fg(STATUS_QUEUED)),
                ]));
            }
            let deferred_items: Vec<&WorkItem> = app
                .snapshot
                .work
                .iter()
                .filter(|w| !w.ephemeral && w.state == "deferred")
                .collect();
            if !deferred_items.is_empty() {
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled(" 暂缓清单预览", bold_primary())));
                for w in deferred_items.iter().take(6) {
                    let live = app.snapshot.work_live_status(w);
                    let wake = live.strip_prefix("暂缓至 ").unwrap_or(&live);
                    let row = format!("  · {}  {}  {}", w.id, wake, w.display_title());
                    lines.push(Line::from(Span::styled(truncate(&row, inner_w), primary())));
                }
                if deferred_items.len() > 6 {
                    lines.push(Line::from(Span::styled(
                        format!("  … 另有 {} 条", deferred_items.len() - 6),
                        muted(),
                    )));
                }
            }
        }
        WorkFoldKind::Candidates => {
            let ready = app.snapshot.candidates.iter().filter(|c| c.picked_at.is_empty() && c.brief_ready).count();
            let refine = app.snapshot.candidates.iter().filter(|c| c.picked_at.is_empty() && !c.brief_ready).count();
            lines.push(Line::from(vec![
                Span::styled(" 概况：", muted()),
                Span::styled(format!("可直派 {ready} 条"), Style::default().fg(STATUS_RUNNING)),
                Span::styled(format!(" · 需细化 {refine} 条"), Style::default().fg(STATUS_PENDING)),
            ]));
            if !app.snapshot.candidates.is_empty() {
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled(" 候选预览", bold_primary())));
                for c in app.snapshot.candidates.iter().take(5) {
                    let row = format!("  · {} [{}] {}", c.id, c.repo_label, c.title);
                    lines.push(Line::from(Span::styled(truncate(&row, inner_w), primary())));
                }
            }
        }
        WorkFoldKind::Done => {
            lines.push(Line::from(vec![
                Span::styled(" 今日完成：", muted()),
                Span::styled(format!("{} 条", counts.done_today), primary()),
            ]));
        }
        WorkFoldKind::Dropped => {
            lines.push(Line::from(Span::styled(
                " 包含已否定或已放弃的历史工作项。",
                muted(),
            )));
        }
        WorkFoldKind::Unregistered => {
            lines.push(Line::from(Span::styled(
                " 未关联工作项的独立运行（活跃与待主控置顶，历史已收敛默认折叠）。",
                muted(),
            )));
        }
        WorkFoldKind::UnregisteredHistory => {
            lines.push(Line::from(Span::styled(
                " 已合入、已采图、已收取或已续作收敛的未登记历史运行。",
                muted(),
            )));
        }
        WorkFoldKind::DagQueue => {
            lines.push(Line::from(Span::styled(
                " 等待前置完成后自动派发的续派队列项。",
                muted(),
            )));
        }
        WorkFoldKind::DagQueueHistory => {
            lines.push(Line::from(Span::styled(
                " 已自动派发的续派历史记录（默认隐藏超 24 小时记录，--all 可查看全部）。",
                muted(),
            )));
        }
        WorkFoldKind::Merges => {
            lines.push(Line::from(Span::styled(
                " 批量合入记录与冲突检查状态。",
                muted(),
            )));
        }
        WorkFoldKind::ExternalTables => {
            let visible_tables: Vec<&ExternalTableItem> = app
                .snapshot
                .tables
                .iter()
                .filter(|t| {
                    t.status != "missing"
                        && (!t.is_empty_quiet() || app.show_all)
                        && app.matches_repo_scope(&t.repo_label)
                })
                .collect();
            let active_alerts: usize = visible_tables.iter().map(|t| t.active_alerts().len()).sum();
            let stale_cnt = visible_tables.iter().filter(|t| t.stale).count();
            let broken_cnt = visible_tables.iter().filter(|t| t.error.is_some()).count();
            lines.push(Line::from(vec![
                Span::styled(" 概况：", muted()),
                Span::styled(
                    format!("活跃告警 {active_alerts}"),
                    if active_alerts > 0 {
                        Style::default().fg(STATUS_FAILED).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(STATUS_RUNNING)
                    },
                ),
                Span::styled(format!(" · 过旧 {stale_cnt} · 异常 {broken_cnt}"), muted()),
            ]));
            if !visible_tables.is_empty() {
                lines.push(Line::raw(""));
                lines.push(Line::from(Span::styled(" 外挂表预览", bold_primary())));
                for t in visible_tables.iter().take(6) {
                    let status_note = if let Some(ref err) = t.error {
                        format!("⚠ {err}")
                    } else if t.stale {
                        "⚠ 快照过旧".to_string()
                    } else if !t.summary.is_empty() {
                        t.summary.clone()
                    } else {
                        format!("{} 行", t.rows.len())
                    };
                    let row = format!("  · [{}] {} — {}", t.id, t.title, status_note);
                    lines.push(Line::from(Span::styled(truncate(&row, inner_w), primary())));
                }
            }
        }
    }

    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(" 操作提示", bold_primary())));
    if expanded {
        lines.push(Line::from(vec![
            Span::styled("  j / ↓  ", Style::default().fg(STATUS_QUEUED)),
            Span::styled("进入首项查看详情", primary()),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  Space  ", Style::default().fg(STATUS_QUEUED)),
            Span::styled("折叠此分组（Enter 同效）", primary()),
        ]));
    } else {
        lines.push(Line::from(vec![
            Span::styled("  Space  ", Style::default().fg(STATUS_QUEUED)),
            Span::styled("展开此分组（Enter / → 同效）", primary()),
        ]));
        lines.push(Line::from(vec![
            Span::styled("  j / ↓  ", Style::default().fg(STATUS_QUEUED)),
            Span::styled("移动到下一项", primary()),
        ]));
    }

    let visible: Vec<Line> = lines.into_iter().take(inner_h).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn format_table_age_compact(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m", s / 60)
    } else if s < 86_400 {
        let h = s / 3600;
        let m = (s % 3600) / 60;
        if m > 0 && h < 6 {
            format!("{h}h{m}m")
        } else {
            format!("{h}h")
        }
    } else {
        format!("{}d", s / 86_400)
    }
}

fn render_external_table_header_detail(
    frame: &mut Frame,
    app: &mut App,
    tbl: &ExternalTableItem,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let repo_part = if tbl.repo_label.is_empty() {
        String::new()
    } else {
        format!(" [{}]", tbl.repo_label)
    };
    let title_str = format!(" 外挂表 · {} ({}){repo_part} ", tbl.title, tbl.id);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let (status_label, status_color) = if tbl.error.is_some() {
        ("快照异常", STATUS_FAILED)
    } else if tbl.stale {
        ("快照过旧", STATUS_PENDING)
    } else if !tbl.active_high_alerts().is_empty() {
        ("高优告警", STATUS_FAILED)
    } else if !tbl.active_alerts().is_empty() {
        ("有告警", STATUS_PENDING)
    } else {
        ("正常", STATUS_RUNNING)
    };
    lines.push(Line::from(vec![
        Span::styled(" 状态：", muted()),
        Span::styled(
            status_label,
            Style::default()
                .fg(status_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            format!(
                "  ·  行 {} 条（活跃 {} / 折叠 {}）",
                tbl.rows.len(),
                tbl.rows.iter().filter(|r| !r.is_folded_by_default()).count(),
                tbl.rows.iter().filter(|r| r.is_folded_by_default()).count()
            ),
            muted(),
        ),
    ]));

    if let Some(ref ts) = tbl.updated_at {
        let stale_note = if tbl.stale {
            let age_part = tbl
                .age_seconds
                .map(|a| format!(" {}", format_table_age_compact(a)))
                .unwrap_or_default();
            format!("（⚠ 快照过旧{age_part} · 告警已自动静默）")
        } else {
            String::new()
        };
        let ts_line = format!(" 更新时间：{ts}{stale_note}");
        let ts_style = if tbl.stale {
            Style::default().fg(STATUS_PENDING)
        } else {
            primary()
        };
        lines.push(Line::from(Span::styled(truncate(&ts_line, inner_w), ts_style)));
    } else {
        lines.push(Line::from(Span::styled(" 更新时间：未知", muted())));
    }

    if let Some(ref err) = tbl.error {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            " ⚠ 快照解析错误",
            Style::default()
                .fg(STATUS_FAILED)
                .add_modifier(Modifier::BOLD),
        )));
        for l in render_markdown(err, "  ", inner_w.max(8)) {
            lines.push(l);
        }
    }

    if !tbl.summary.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(" 摘要", bold_primary())));
        for l in render_markdown(&tbl.summary, "  ", inner_w.max(8)) {
            lines.push(l);
        }
    }

    if !tbl.alerts.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            format!(" 告警 ({})", tbl.alerts.len()),
            Style::default()
                .fg(if !tbl.active_high_alerts().is_empty() {
                    STATUS_FAILED
                } else {
                    STATUS_PENDING
                })
                .add_modifier(Modifier::BOLD),
        )));
        for al in &tbl.alerts {
            let sev_tag = if al.severity == "high" { "HIGH" } else { "NORM" };
            let mut flags = Vec::new();
            if tbl.stale {
                flags.push("过旧静默");
            }
            if al.snoozed {
                flags.push("已暂缓");
            }
            if al.claimed {
                flags.push("已认领");
            }
            let flag_part = if flags.is_empty() {
                String::new()
            } else {
                format!(" [{}]", flags.join("/"))
            };
            let wid_part = al
                .work_id
                .as_deref()
                .map(|w| format!(" ({w})"))
                .unwrap_or_default();
            let head_col = if !al.is_active() || tbl.stale {
                Color::DarkGray
            } else if al.severity == "high" {
                STATUS_FAILED
            } else {
                STATUS_PENDING
            };
            let head = format!("[{sev_tag}]{flag_part}{wid_part} {}", al.message);
            for wline in wrap_text(&head, inner_w.saturating_sub(2).max(8)) {
                lines.push(Line::from(Span::styled(
                    format!("  {wline}"),
                    Style::default().fg(head_col).add_modifier(Modifier::BOLD),
                )));
            }
            if !al.next.is_empty() {
                let nxt = format!("下一步：{}", al.next);
                for wline in wrap_text(&nxt, inner_w.saturating_sub(4).max(8)) {
                    lines.push(Line::from(Span::styled(
                        format!("    {wline}"),
                        Style::default().fg(STATUS_QUEUED),
                    )));
                }
            }
            if let Some(ref dp) = al.detail_path {
                let raw = format!("原文：{dp}");
                for wline in wrap_text(&raw, inner_w.saturating_sub(4).max(8)) {
                    lines.push(Line::from(Span::styled(format!("    {wline}"), muted())));
                }
            }
        }
    } else if tbl.error.is_none() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(
            " 告警：0 条",
            Style::default().fg(STATUS_RUNNING),
        )));
    }

    if tbl.stale || tbl.error.is_some() {
        if let Some(ref cmd) = tbl.refresh_cmd {
            lines.push(Line::raw(""));
            let hint = format!(" 刷新命令：rway table refresh {}  ({cmd})", tbl.id);
            lines.push(Line::from(Span::styled(
                truncate(&hint, inner_w),
                Style::default().fg(STATUS_QUEUED),
            )));
        }
    }

    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        truncate(" 提示：Space 展收行项 · j/↓ 查看行详情 · y 复制命令", inner_w),
        muted(),
    )));

    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.saturating_sub(2).max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );
    if total > inner_h && inner_h > 0 {
        block = block.title_bottom(Line::from(Span::styled(
            format!(" {}/{} ", app.detail_scroll + 1, total),
            muted(),
        )));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let visible: Vec<Line> = lines
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn render_external_table_row_detail(
    frame: &mut Frame,
    app: &mut App,
    tbl: &ExternalTableItem,
    row: &ExternalTableRow,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let title_str = format!(" 外挂表行 · {} · {} ", tbl.title, row.id);

    let (glyph, col) = table_row_state_glyph_color(&row.state);
    let badge_style = col
        .map(|c| Style::default().fg(c).add_modifier(Modifier::BOLD))
        .unwrap_or_else(muted);

    let mut lines: Vec<Line<'static>> = Vec::new();
    let mut header_spans = vec![
        Span::raw(" "),
        Span::styled(format!("{glyph} [{}]", row.state_badge()), badge_style),
        Span::styled(format!("  {}", row.id), bold_primary()),
    ];
    if let Some(ref wid) = row.work_id {
        header_spans.push(Span::styled(
            format!("  · 关联 {wid}"),
            Style::default().fg(STATUS_QUEUED),
        ));
    }
    if !tbl.repo_label.is_empty() {
        header_spans.push(Span::styled(format!("  [{}]", tbl.repo_label), muted()));
    }
    lines.push(Line::from(header_spans));

    if !row.title.is_empty() {
        for wline in wrap_text(&row.title, inner_w.saturating_sub(1).max(8)) {
            lines.push(Line::from(Span::styled(format!(" {wline}"), bold_primary())));
        }
    }

    if !row.focus.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(" 焦点", bold_primary())));
        for l in render_markdown(&row.focus, "  ", inner_w.max(8)) {
            lines.push(l);
        }
    }

    if !row.next.is_empty() {
        lines.push(Line::raw(""));
        lines.push(Line::from(vec![
            Span::styled(" 下一步", bold_primary()),
            Span::styled("（按 y 复制）", muted()),
        ]));
        for wline in wrap_text(&row.next, inner_w.saturating_sub(2).max(8)) {
            lines.push(Line::from(Span::styled(
                format!("  {wline}"),
                Style::default().fg(STATUS_QUEUED),
            )));
        }
    }

    if let Some(ref detail) = row.detail {
        lines.push(Line::raw(""));
        lines.push(Line::from(Span::styled(" 详情", bold_primary())));
        lines.extend(render_markdown(detail, "  ", inner_w.max(8)));
    }

    if let Some(ref dp) = row.detail_path {
        lines.push(Line::raw(""));
        let raw_line = format!("原文：{dp}");
        for wline in wrap_text(&raw_line, inner_w.saturating_sub(1).max(8)) {
            lines.push(Line::from(Span::styled(format!(" {wline}"), muted())));
        }
    }

    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.saturating_sub(2).max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );
    if total > inner_h && inner_h > 0 {
        block = block.title_bottom(Line::from(Span::styled(
            format!(" {}/{} ", app.detail_scroll + 1, total),
            muted(),
        )));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);
    let visible: Vec<Line> = lines
        .into_iter()
        .skip(app.detail_scroll)
        .take(inner_h)
        .collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn render_external_table_folded_detail(
    frame: &mut Frame,
    tbl: &ExternalTableItem,
    count: usize,
    expanded: bool,
    area: Rect,
    focused: bool,
) {
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let title_str = format!(" 已折叠行 · {} ({count} 条) ", tbl.title);
    let block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.saturating_sub(2).max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let mut lines: Vec<Line<'static>> = Vec::new();
    lines.push(Line::from(vec![
        Span::styled(" 状态：", muted()),
        Span::styled(
            if expanded { "已展开" } else { "已折叠" },
            if expanded {
                Style::default()
                    .fg(STATUS_RUNNING)
                    .add_modifier(Modifier::BOLD)
            } else {
                muted()
            },
        ),
        Span::styled(format!("  ·  共 {count} 条（等待/暂缓/完成）"), primary()),
    ]));
    lines.push(Line::raw(""));
    for r in tbl.rows.iter().filter(|r| r.is_folded_by_default()).take(8) {
        let row = format!("  · [{}] {}  {}", r.state_badge(), r.id, r.title);
        lines.push(Line::from(Span::styled(truncate(&row, inner_w), muted())));
    }
    lines.push(Line::raw(""));
    lines.push(Line::from(Span::styled(
        truncate(
            if expanded {
                " 按 Space 折叠等待/暂缓/完成行项"
            } else {
                " 按 Space 展开等待/暂缓/完成行项"
            },
            inner_w,
        ),
        Style::default().fg(STATUS_QUEUED),
    )));
    let visible: Vec<Line> = lines.into_iter().take(inner_h).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn render_work_tree_pane(frame: &mut Frame, app: &mut App, area: Rect, dual_pane: bool) {
    let focused = (!dual_pane || app.focus == FocusPane::List) && matches!(app.overlay, Overlay::None);
    let compact = !dual_pane && area.width < COMPACT_BREAKPOINT;
    let c = app.filtered_work_counts();
    let pulse = app.scoped_pulse();
    let active_pool = c.active_pool();
    let timed_or_def = c.timed + c.deferred;
    let stale_suffix = if c.stale > 0 {
        format!(" · 老化 {}", c.stale)
    } else {
        String::new()
    };
    let work_eta_suffix = if !compact {
        let we = &app.snapshot.eta.work;
        let clock = if active_pool > 0 && app.repo_scope.is_none() {
            we.earliest_finish_p50_clock
                .as_deref()
                .map(|cl| format!(" · 活跃链预计 {cl}"))
                .unwrap_or_default()
        } else {
            String::new()
        };
        if timed_or_def > 0 {
            format!(" · 定时/暂缓 {timed_or_def}{clock}")
        } else {
            clock
        }
    } else {
        String::new()
    };
    let mode_tag = match app.work_filter_mode {
        WorkFilterMode::All => {
            if app.filter.is_empty() {
                if compact {
                    format!(" 工作表 (推进 {active_pool}{stale_suffix}) ")
                } else {
                    let mut title = format!(
                        " 工作表 (推进 {active_pool}{stale_suffix} · 今日完成 {} / 共 {}{work_eta_suffix}) ",
                        c.done_today, c.done_total
                    );
                    if display_width(&title) > area.width.saturating_sub(2) as usize {
                        title = title
                            .replace("活跃链预计 ", "预计 ")
                            .replace("今日完成 ", "今日 ");
                    }
                    title
                }
            } else {
                format!(" 工作表 · 滤:{} ", truncate(&app.filter, 16))
            }
        }
        WorkFilterMode::OwnerOnly => format!(" 工作表 · 等你 ({}) ", c.owner),
        WorkFilterMode::RunningOnly => {
            format!(
                " 工作表 · 仅看在跑 (在跑 {} · 排队 {}) ",
                pulse.running_runs, pulse.queued_runs
            )
        }
        WorkFilterMode::DroppedOnly => format!(" 工作表 · 已否 ({}) ", c.dropped_total),
    };

    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;

    let multi_repo = app.available_work_repos().len() > 1;
    let show_inline_repo = app.repo_scope.is_none() && multi_repo;
    let build_title_line = || -> Line<'static> {
        let title_style = if focused { bold_primary() } else { muted() };
        if let Some(ref lane) = app.repo_scope {
            let pill = format!(" 泳道:{} ", truncate(lane, 14));
            let pill_w = display_width(&pill);
            let rem = inner_w.saturating_sub(pill_w + 1).max(6);
            Line::from(vec![
                Span::styled(
                    pill,
                    Style::default()
                        .fg(STATUS_QUEUED)
                        .add_modifier(Modifier::REVERSED | Modifier::BOLD),
                ),
                Span::styled(truncate(&mode_tag, rem), title_style),
            ])
        } else if !compact && multi_repo {
            let hint = " 泳道:全部(l) ";
            let hint_w = display_width(hint);
            if display_width(&mode_tag) + hint_w <= inner_w {
                Line::from(vec![
                    Span::styled(mode_tag.clone(), title_style),
                    Span::styled(hint, muted()),
                ])
            } else {
                Line::from(Span::styled(
                    truncate(&mode_tag, inner_w.max(8)),
                    title_style,
                ))
            }
        } else {
            Line::from(Span::styled(
                truncate(&mode_tag, inner_w.max(8)),
                title_style,
            ))
        }
    };

    if app.work_rows.is_empty() {
        let block = rounded_block(build_title_line(), focused);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        let msg = if app.loading {
            "加载中…".to_string()
        } else if let Some(ref lane) = app.repo_scope {
            format!("泳道「{lane}」下暂无匹配工作项（按 L/. 切换或 Esc 恢复全部）")
        } else if app.work_filter_mode == WorkFilterMode::RunningOnly {
            "当前没有正在运行的工作项或运行（按 u 或 Esc 恢复全部）".to_string()
        } else if app.work_filter_mode == WorkFilterMode::DroppedOnly {
            "暂无已否/已放弃的工作项".to_string()
        } else if app.work_filter_mode == WorkFilterMode::OwnerOnly {
            "暂无所有者事项（用 rway work add --owner-kind 新建）".to_string()
        } else if !app.filter.is_empty() {
            format!("无匹配“{}”的工作项或运行", app.filter)
        } else {
            "当前无开放工作项（用 rway work add 新建）".to_string()
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {}", truncate(&msg, inner_w.saturating_sub(1))),
                muted(),
            ))),
            inner,
        );
        return;
    }

    let has_any_open = active_pool > 0 || c.timed > 0 || c.deferred > 0;
    let empty_open_banner = !has_any_open
        && app.work_filter_mode == WorkFilterMode::All
        && app.filter.is_empty()
        && c.done_total > 0;

    let show_col_header = !compact && inner_h >= 4;
    let header_h: usize = usize::from(show_col_header) + usize::from(empty_open_banner);
    let view_h = inner_h.saturating_sub(header_h);

    let mut row_spans_meta: Vec<(usize, usize)> = Vec::with_capacity(app.work_rows.len());
    let mut total_lines = 0usize;
    for row in &app.work_rows {
        let h = match row {
            WorkRow::Item { .. } if compact => 2,
            _ => 1,
        };
        row_spans_meta.push((total_lines, h));
        total_lines += h;
    }

    if let Some(sel) = app.selected_work_row {
        if let Some(&(sel_start, sel_h)) = row_spans_meta.get(sel) {
            if sel_start < app.work_scroll_line {
                app.work_scroll_line = sel_start.saturating_sub(1);
            } else if view_h > 0 && sel_start + sel_h > app.work_scroll_line + view_h {
                app.work_scroll_line = (sel_start + sel_h).saturating_sub(view_h);
            }
        }
    }
    let max_scroll = total_lines.saturating_sub(view_h);
    if app.work_scroll_line > max_scroll {
        app.work_scroll_line = max_scroll;
    }

    let scroll_hint = if total_lines > view_h {
        let first_v = (app.work_scroll_line + 1).min(total_lines);
        let last_v = (app.work_scroll_line + view_h).min(total_lines);
        format!(" {first_v}-{last_v}/{total_lines} ")
    } else {
        String::new()
    };

    let mut block = rounded_block(build_title_line(), focused);
    if !scroll_hint.is_empty() {
        block = block.title_bottom(Line::from(Span::styled(scroll_hint, muted())));
    }
    let inner = block.inner(area);
    frame.render_widget(block, area);

    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut lines: Vec<Line> = Vec::with_capacity(inner_h);
    let base = WorkColWidths::compute(app, &app.work_rows, inner_w);
    let mut cols = base;
    let mut repo = None;
    if show_col_header {
        // A separate repo header only fits when every work group reserves that column.
        // Otherwise the shared title heading spans both the repo hint and the title.
        let header = app
            .work_rows
            .split(|r| matches!(r, WorkRow::GroupHeader { .. } | WorkRow::FoldToggle { .. }))
            .filter(|group| group.iter().any(|row| matches!(row, WorkRow::Item { .. })))
            .map(|group| base.for_group(app, group).0)
            .min_by_key(|cols| cols.repo_w)
            .unwrap_or(base);
        lines.push(header.header());
    }
    if empty_open_banner {
        let banner = format!(
            " 当前无开放工作项（已完成 {} 项，按 Space 展开）",
            c.done_total
        );
        lines.push(Line::from(Span::styled(truncate(&banner, inner_w), muted())));
    }

    let win_start = app.work_scroll_line;
    let win_end = win_start + view_h;

    for (row_idx, row) in app.work_rows.iter().enumerate() {
        if matches!(
            row,
            WorkRow::GroupHeader { .. } | WorkRow::FoldToggle { .. }
        ) {
            let group = &app.work_rows[row_idx + 1..];
            let end = group
                .iter()
                .position(|r| matches!(r, WorkRow::GroupHeader { .. } | WorkRow::FoldToggle { .. }))
                .unwrap_or(group.len());
            (cols, repo) = base.for_group(app, &group[..end]);
        }
        let (r_start, r_h) = row_spans_meta[row_idx];
        if r_start + r_h <= win_start || r_start >= win_end {
            continue;
        }
        let selected = app.selected_work_row == Some(row_idx);
        let rendered_row: Vec<Line<'static>> = match row {
            WorkRow::GroupHeader {
                bucket,
                own_count,
                attached_downstream,
            } => vec![render_work_group_header(
                *bucket,
                *own_count,
                *attached_downstream,
                repo,
                inner_w,
            )],
            WorkRow::FoldToggle {
                kind,
                count,
                expanded,
            } => vec![render_work_fold_row(
                *kind,
                *count,
                *expanded,
                selected,
                (
                    app.snapshot.eta.work.earliest_deferred_clock.as_deref(),
                    app.snapshot
                        .work
                        .iter()
                        .filter(|w| {
                            !w.ephemeral && w.state == "deferred" && w.stale_defer.is_some()
                        })
                        .count(),
                ),
                c.done_today,
                repo,
                inner_w,
            )],
            WorkRow::Candidate { cand_idx } => vec![render_work_candidate_row(
                &app.snapshot.candidates[*cand_idx],
                selected,
                inner_w,
            )],
            WorkRow::DagQueueEntry { idx } => vec![render_dag_queue_row(
                &app.snapshot.dag_queue[*idx],
                selected,
                inner_w,
            )],
            WorkRow::MergeEntry { idx } => vec![render_merge_fold_entry(
                &app.snapshot.merges[*idx],
                selected,
                inner_w,
            )],
            WorkRow::ExternalTableHeader {
                table_idx,
                expanded,
                row_count,
            } => vec![render_external_table_header_row(
                &app.snapshot.tables[*table_idx],
                *expanded,
                *row_count,
                selected,
                show_inline_repo,
                inner_w,
            )],
            WorkRow::ExternalTableRow { table_idx, row_idx } => {
                let tbl = &app.snapshot.tables[*table_idx];
                vec![render_external_table_item_row(
                    &tbl.rows[*row_idx],
                    selected,
                    inner_w,
                )]
            }
            WorkRow::ExternalTableFoldedRows {
                count, expanded, ..
            } => vec![render_external_table_folded_row(*count, *expanded, selected, inner_w)],
            WorkRow::Item {
                work_idx,
                depth,
                extra_deps,
                run_count,
                runs_expanded,
                ..
            } => {
                let item = &app.snapshot.work[*work_idx];
                if compact {
                    let live = app.snapshot.work_live_status(item);
                    let stale_info = app.snapshot.work_item_stale_info(item);
                    let tokens_total = app.snapshot.work_tokens_total(item);
                    let stage_tag = app.snapshot.work_stage_tag(item);
                    render_work_item_compact(
                        item,
                        &live,
                        stage_tag,
                        stale_info,
                        tokens_total,
                        *depth,
                        *extra_deps,
                        *run_count,
                        *runs_expanded,
                        selected,
                        cols.mixed,
                        inner_w,
                    )
                } else {
                    vec![render_work_item_wide(app, row, selected, cols)]
                }
            }
            WorkRow::RunSub {
                work_idx,
                repo_idx,
                run_idx,
                round_idx,
                parent_depth,
                branch_guides,
                is_last,
                ..
            } => {
                let run = &app.snapshot.repos[*repo_idx].runs[*run_idx];
                vec![render_work_run_sub_row(
                    run,
                    *round_idx,
                    *parent_depth,
                    branch_guides,
                    *is_last,
                    selected,
                    &app.snapshot.today_ymd,
                    cols.tokens_w,
                    work_idx.is_none() && show_inline_repo,
                    inner_w,
                )]
            }
        };

        for (offset, ln) in rendered_row.into_iter().enumerate() {
            let line_pos = r_start + offset;
            if line_pos >= win_start && line_pos < win_end {
                lines.push(ln);
            }
        }
    }

    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_work_candidate_row(
    c: &RadarCandidateItem,
    selected: bool,
    width: usize,
) -> Line<'static> {
    let (glyph, color) = if !c.picked_at.is_empty() {
        ("✓", None)
    } else if c.brief_ready {
        ("◆", Some(STATUS_RUNNING))
    } else {
        ("◇", Some(STATUS_PENDING))
    };
    let tag = if !c.picked_at.is_empty() {
        "已挑"
    } else if c.brief_ready {
        "可直派"
    } else {
        "需细化"
    };
    let text = format!("{} [{}] [{}] {}", c.id, c.repo_label, tag, c.title);
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let accent = color
            .map(|col| Style::default().fg(col).add_modifier(Modifier::BOLD))
            .unwrap_or_else(bold_primary);
        let clipped = truncate(&text, width.saturating_sub(4));
        let pad = width.saturating_sub(4 + display_width(&clipped));
        Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(format!(" {glyph} "), rev.add_modifier(Modifier::BOLD)),
            Span::styled(clipped, rev),
            Span::styled(" ".repeat(pad), rev),
        ])
    } else {
        let st = color
            .map(|col| Style::default().fg(col).add_modifier(Modifier::BOLD))
            .unwrap_or_else(muted);
        Line::from(vec![
            Span::raw("  "),
            Span::styled(format!("{glyph} "), st),
            Span::styled(truncate(&text, width.saturating_sub(4)), primary()),
        ])
    }
}

const PROGRESS_W: usize = 12;
const ETA_W: usize = 11;

#[derive(Clone, Copy)]
pub(super) struct WorkColWidths {
    id_w: usize,
    repo_w: usize,
    title_w: usize,
    tokens_w: usize,
    mixed: bool,
}

impl WorkColWidths {
    // Measure all filtered rows, including those above and below the viewport.
    pub(super) fn compute(app: &App, rows: &[WorkRow], width: usize) -> Self {
        let id_w = rows
            .iter()
            .filter_map(|row| match row {
                WorkRow::Item { work_idx, .. } => {
                    Some(display_width(&app.snapshot.work[*work_idx].id))
                }
                _ => None,
            })
            .max()
            .unwrap_or(4)
            .clamp(4, 8);
        let mut title_w = width.saturating_sub(6 + id_w + PROGRESS_W + ETA_W + 4);
        let tokens_w = if width >= 86
            && title_w >= 28 + 7
            && rows.iter().any(|row| {
                match row {
                    WorkRow::Item { work_idx, .. } => app
                        .snapshot
                        .work_tokens_total(&app.snapshot.work[*work_idx]),
                    WorkRow::RunSub {
                        repo_idx, run_idx, ..
                    } => app.snapshot.repos[*repo_idx].runs[*run_idx].effective_tokens_total(),
                    _ => None,
                }
                .unwrap_or_default()
                    > 0
            }) {
            title_w -= 7;
            6
        } else {
            0
        };
        Self {
            id_w,
            repo_w: 0,
            title_w,
            tokens_w,
            mixed: false,
        }
    }

    /// Only work items determine a group's repository. Runs may be cross-repository.
    pub(super) fn for_group<'a>(
        mut self,
        app: &'a App,
        rows: &[WorkRow],
    ) -> (Self, Option<&'a str>) {
        let mut repos = rows.iter().filter_map(|row| match row {
            WorkRow::Item { work_idx, .. } => {
                Some(app.snapshot.work[*work_idx].repo_label.as_str())
            }
            _ => None,
        });
        let first = repos.next();
        self.mixed = app.repo_scope.is_none() && repos.any(|repo| Some(repo) != first);
        if self.mixed && self.title_w >= 28 + 9 {
            self.repo_w = 8;
            self.title_w -= 9;
        }
        (self, first.filter(|s| !self.mixed && !s.is_empty()))
    }

    pub(super) fn header(self) -> Line<'static> {
        let mut s = format!("      {} ", pad_right("ID", self.id_w));
        if self.repo_w > 0 {
            s.push_str(&pad_right("仓库", self.repo_w));
            s.push(' ');
        }
        s.push_str(&pad_right("标题", self.title_w));
        s.push_str(&format!(
            " {}  {}",
            pad_right("进度", PROGRESS_W),
            pad_left("预计合入", ETA_W)
        ));
        if self.tokens_w > 0 {
            s.push_str(&format!(" {}", pad_left("用量", self.tokens_w)));
        }
        Line::from(Span::styled(s, muted()))
    }
}

fn render_work_group_header(
    bucket: WorkBucket,
    own_count: usize,
    attached_downstream: usize,
    repo: Option<&str>,
    width: usize,
) -> Line<'static> {
    let tag = repo.map(|name| format!(" [{name}]")).unwrap_or_default();
    if bucket == WorkBucket::Owner {
        let badge = format!(" ◆ 待你拍板 {own_count} 条 ");
        let badge_w = display_width(&badge);
        let badge_style = Style::default()
            .fg(STATUS_PENDING)
            .add_modifier(Modifier::REVERSED | Modifier::BOLD);
        let rule_style = Style::default().fg(STATUS_PENDING);
        if width <= badge_w + 1 {
            return Line::from(Span::styled(truncate(&badge, width), badge_style));
        }
        let mut spans = vec![Span::raw(" "), Span::styled(badge, badge_style)];
        let mut used = 1 + badge_w;
        let hint = format!("{tag} Enter 查详情 ");
        let hint_w = display_width(&hint);
        if used + hint_w + 3 <= width {
            spans.push(Span::styled(hint, muted()));
            used += hint_w;
        } else if used + 1 < width {
            spans.push(Span::raw(" "));
            used += 1;
        }
        let rem = width.saturating_sub(used);
        if rem > 0 {
            spans.push(Span::styled("─".repeat(rem), rule_style));
        }
        return Line::from(spans);
    }

    let style = match work_bucket_color(bucket) {
        Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
        None => muted().add_modifier(Modifier::BOLD),
    };
    let mut details = vec![format!("{own_count}")];
    if attached_downstream > 0 {
        details.push(format!("阻下游 {attached_downstream}"));
    }
    if bucket == WorkBucket::TimedWait {
        details.push("不计入当前推进 ETA".to_string());
    }
    let label = format!(" ▾ {} ({}){tag}", bucket.label(), details.join(" · "));
    Line::from(Span::styled(truncate(&label, width), style))
}

#[allow(clippy::too_many_arguments)]
fn render_work_fold_row(
    kind: WorkFoldKind,
    count: usize,
    expanded: bool,
    selected: bool,
    deferred_meta: (Option<&str>, usize),
    done_today: usize,
    repo: Option<&str>,
    width: usize,
) -> Line<'static> {
    let (earliest_deferred, stale_deferred) = deferred_meta;
    let arrow = if expanded { "▾" } else { "▸" };
    let label = match kind {
        WorkFoldKind::Deferred if stale_deferred > 0 => {
            if expanded {
                format!("{arrow} 暂缓 ({count} · ⚡ 可唤醒 {stale_deferred})")
            } else {
                format!("{arrow} 暂缓 ({count} · ⚡ 可唤醒 {stale_deferred} · Space 展开)")
            }
        }
        WorkFoldKind::Deferred => match (expanded, earliest_deferred) {
            (true, Some(cl)) => format!("{arrow} 暂缓 {count} 条（最早 {cl}）"),
            (true, None) => format!("{arrow} 暂缓 {count} 条"),
            (false, Some(cl)) => format!("{arrow} 暂缓 {count} 条（最早 {cl} · Space 展开）"),
            (false, None) => format!("{arrow} 暂缓 {count} 条（Space 展开）"),
        },
        WorkFoldKind::Candidates => {
            if expanded {
                format!("{arrow} 侦察候选 {count} 条（p 挑草稿）")
            } else {
                format!("{arrow} 侦察候选 {count} 条（Space 展开 · p 挑草稿）")
            }
        }
        WorkFoldKind::Done => {
            if done_today > 0 {
                format!("{arrow} 已完成 {count} 条（今日 {done_today} 条）")
            } else {
                format!("{arrow} 已完成 {count} 条")
            }
        }
        WorkFoldKind::Dropped => format!("{arrow} 已否/已放弃 {count} 条"),
        WorkFoldKind::Unregistered => format!("{arrow} 未登记 {count} 条（未挂工作项的运行）"),
        WorkFoldKind::UnregisteredHistory => {
            if expanded {
                format!("  {arrow} 历史已收敛 {count} 条")
            } else {
                format!("  {arrow} 历史已收敛 {count} 条（Space 展开）")
            }
        }
        WorkFoldKind::DagQueue => format!("{arrow} 续派队列 {count} 条"),
        WorkFoldKind::DagQueueHistory => {
            if expanded {
                format!("{arrow} 历史已派 {count} 条")
            } else {
                format!("{arrow} 历史已派 {count} 条（Space 展开）")
            }
        }
        WorkFoldKind::Merges => format!("{arrow} 合入批次 {count} 条"),
        WorkFoldKind::ExternalTables => {
            if expanded {
                format!("{arrow} 外挂表 {count} 张")
            } else {
                format!("{arrow} 外挂表 {count} 张（Space 展开）")
            }
        }
    };
    let label = if let Some(repo) = repo {
        format!("{label} [{repo}]")
    } else {
        label
    };
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let hint = if width >= COMPACT_BREAKPOINT as usize {
            if expanded { "Space 折叠 " } else { "Space 展开 " }
        } else if expanded {
            "折叠 "
        } else {
            "展开 "
        };
        let hint_w = display_width(hint);
        let avail = width.saturating_sub(2 + hint_w + 1);
        let clipped = truncate(&label, avail);
        let gap = width.saturating_sub(2 + display_width(&clipped) + hint_w);
        return Line::from(vec![
            Span::styled("▎", bold_primary()),
            Span::styled(" ", rev),
            Span::styled(clipped, rev.add_modifier(Modifier::BOLD)),
            Span::styled(" ".repeat(gap), rev),
            Span::styled(hint, rev),
        ]);
    }
    let style = match kind {
        WorkFoldKind::Candidates
        | WorkFoldKind::DagQueue
        | WorkFoldKind::Merges
        | WorkFoldKind::ExternalTables => Style::default().fg(STATUS_QUEUED),
        WorkFoldKind::Unregistered => Style::default().fg(STATUS_PENDING),
        _ => muted(),
    };
    Line::from(Span::styled(truncate(&format!(" {label}"), width), style))
}

fn render_external_table_header_row(
    tbl: &ExternalTableItem,
    expanded: bool,
    row_count: usize,
    selected: bool,
    show_repo: bool,
    width: usize,
) -> Line<'static> {
    let arrow = if row_count == 0 {
        "·"
    } else if expanded {
        "▾"
    } else {
        "▸"
    };
    let active_high = tbl.active_high_alerts().len();
    let active_all = tbl.active_alerts().len();
    let repo_part = if show_repo && !tbl.repo_label.is_empty() {
        format!(" [{}]", tbl.repo_label)
    } else {
        String::new()
    };
    let (status_tag, accent) = if tbl.error.is_some() {
        ("⚠ 快照异常".to_string(), Some(STATUS_FAILED))
    } else if tbl.stale {
        let age = tbl
            .age_seconds
            .map(|a| format!(" {}", format_table_age_compact(a)))
            .unwrap_or_default();
        (format!("⚠ 过旧{age}"), Some(STATUS_PENDING))
    } else if active_high > 0 {
        (format!("▲ 告警 {active_all}"), Some(STATUS_FAILED))
    } else if active_all > 0 {
        (format!("! 告警 {active_all}"), Some(STATUS_PENDING))
    } else {
        (String::new(), Some(STATUS_QUEUED))
    };
    let mut tail_parts: Vec<String> = Vec::new();
    if !status_tag.is_empty() {
        tail_parts.push(status_tag);
    }
    if !tbl.summary.is_empty() {
        tail_parts.push(tbl.summary.clone());
    } else if row_count > 0 && tbl.error.is_none() {
        tail_parts.push(format!("{row_count} 行"));
    }
    let tail = if tail_parts.is_empty() {
        String::new()
    } else {
        format!(" · {}", tail_parts.join(" · "))
    };
    let body = format!("{arrow} [{}] {}{repo_part}{tail}", tbl.id, tbl.title);
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let accent_style = accent
            .map(|c| Style::default().fg(c).add_modifier(Modifier::BOLD))
            .unwrap_or_else(bold_primary);
        let clipped = truncate(&body, width.saturating_sub(3));
        let pad = width.saturating_sub(3 + display_width(&clipped));
        Line::from(vec![
            Span::styled("▎", accent_style),
            Span::styled("  ", rev),
            Span::styled(clipped, rev.add_modifier(Modifier::BOLD)),
            Span::styled(" ".repeat(pad), rev),
        ])
    } else {
        let lead_style = accent
            .map(|c| Style::default().fg(c).add_modifier(Modifier::BOLD))
            .unwrap_or_else(bold_primary);
        let head = format!("  {arrow} [{}] {}{repo_part}", tbl.id, tbl.title);
        let head_clipped = truncate(&head, width);
        let head_w = display_width(&head_clipped);
        let rem = width.saturating_sub(head_w);
        if rem > 1 && !tail.is_empty() {
            let tail_style = if tbl.error.is_some() || active_high > 0 {
                Style::default().fg(STATUS_FAILED)
            } else if tbl.stale || active_all > 0 {
                Style::default().fg(STATUS_PENDING)
            } else {
                muted()
            };
            Line::from(vec![
                Span::styled(head_clipped, lead_style),
                Span::styled(truncate(&tail, rem), tail_style),
            ])
        } else {
            Line::from(Span::styled(head_clipped, lead_style))
        }
    }
}

fn render_external_table_item_row(
    row: &ExternalTableRow,
    selected: bool,
    width: usize,
) -> Line<'static> {
    let (glyph, color) = table_row_state_glyph_color(&row.state);
    let badge = pad_right(row.state_badge(), 6);
    let focus_part = if row.focus.is_empty() {
        String::new()
    } else {
        format!(" · {}", row.focus)
    };
    let text = format!("{badge} {} {}{focus_part}", row.id, row.title);
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let accent = color
            .map(|c| Style::default().fg(c).add_modifier(Modifier::BOLD))
            .unwrap_or_else(bold_primary);
        let avail = width.saturating_sub(6);
        let clipped = truncate(&text, avail);
        let pad = width.saturating_sub(6 + display_width(&clipped));
        Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(format!("   {glyph} "), rev.add_modifier(Modifier::BOLD)),
            Span::styled(clipped, rev),
            Span::styled(" ".repeat(pad), rev),
        ])
    } else {
        let st = color
            .map(|c| Style::default().fg(c).add_modifier(Modifier::BOLD))
            .unwrap_or_else(muted);
        let badge_w = display_width(&badge);
        let prefix_w = 4 + 2 + badge_w + 1; // "    " + "{glyph} " + "{badge}" + " "
        let rest_raw = format!("{} {}{focus_part}", row.id, row.title);
        let rest_style = if row.is_folded_by_default() {
            muted()
        } else {
            primary()
        };
        if width <= prefix_w {
            let flat = format!("    {glyph} {text}");
            Line::from(Span::styled(truncate(&flat, width), st))
        } else {
            Line::from(vec![
                Span::raw("    "),
                Span::styled(format!("{glyph} {badge} "), st),
                Span::styled(truncate(&rest_raw, width.saturating_sub(prefix_w)), rest_style),
            ])
        }
    }
}

fn render_external_table_folded_row(
    count: usize,
    expanded: bool,
    selected: bool,
    width: usize,
) -> Line<'static> {
    let arrow = if expanded { "▾" } else { "▸" };
    let label = if expanded {
        format!("{arrow} 已折叠 {count} 条（等待/暂缓/完成）")
    } else {
        format!("{arrow} 已折叠 {count} 条（等待/暂缓/完成 · Space 展开）")
    };
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let avail = width.saturating_sub(5);
        let clipped = truncate(&label, avail);
        let pad = width.saturating_sub(5 + display_width(&clipped));
        Line::from(vec![
            Span::styled("▎", bold_primary()),
            Span::styled("    ", rev),
            Span::styled(clipped, rev),
            Span::styled(" ".repeat(pad), rev),
        ])
    } else {
        Line::from(Span::styled(
            truncate(&format!("    {label}"), width),
            muted(),
        ))
    }
}

fn format_tree_prefix_compact(depth: usize) -> String {
    if depth == 0 {
        return String::new();
    }
    let capped = depth.min(4);
    format!("{}↳ ", " ".repeat(capped.saturating_sub(1)))
}

fn work_item_eta_tag(item: &WorkItem) -> Option<(String, Color)> {
    if item.state == "done" {
        return None;
    }
    let eta = item.eta.as_ref()?;
    let raw = eta.compact_badge.trim();
    if raw.is_empty() || raw == "-" || raw == "完成" {
        return None;
    }
    let badge = truncate(raw, 6);
    let color = if eta.stopped_clock {
        let severe = eta.blocker_kind.as_deref().is_some_and(|k| {
            matches!(
                k,
                "premerge_conflict" | "premerge_failed" | "mainline_blocked" | "stall_warning"
            )
        });
        if severe {
            STATUS_FAILED
        } else {
            STATUS_PENDING
        }
    } else {
        STATUS_QUEUED
    };
    Some((format!(" {badge}"), color))
}

/// Combine `live_status` and `eta_tag` cleanly without repeating upstream targets
/// (e.g. `等 W119 关闭` + `等W119(~04:40)` -> `等 W119 关闭` + ` (~04:40)`;
/// `等 阶段 2 · T3.1 合入` + `等 阶段 2 · T3.1（交付 ~03:47，合入 ~03:55）` -> single sentence).
fn merge_work_live_and_eta(
    item: &WorkItem,
    live_status: &str,
) -> (String, Option<(String, Color)>) {
    let Some((raw_tag, color)) = work_item_eta_tag(item) else {
        return (live_status.to_string(), None);
    };
    let badge = raw_tag.trim();
    if live_status.contains(badge) {
        return (live_status.to_string(), None);
    }
    if (live_status.starts_with("暂缓至 ") || live_status.starts_with("等到 "))
        && badge.starts_with('等')
    {
        return (live_status.to_string(), None);
    }
    // Upstream run wait badge already includes full name + delivery/apply times: replace verbose wait status.
    if item.state == "blocked"
        && live_status.starts_with("等 ")
        && badge.starts_with("等 ")
    {
        return (badge.to_string(), None);
    }
    // Deduplicate `等 W119 关闭` + `等W119(~04:40)` into `等 W119 关闭` + ` (~04:40)`.
    if let Some(after_wait) = badge.strip_prefix('等') {
        if let Some(paren_pos) = after_wait.find('(') {
            let target = after_wait[..paren_pos].trim();
            let clock_part = &after_wait[paren_pos..];
            if !target.is_empty() && live_status.contains(target) {
                return (live_status.to_string(), Some((format!(" {clock_part}"), color)));
            }
        }
    }
    if item.state == "ready" && badge.starts_with("预计耗时") && !live_status.is_empty() {
        return (live_status.to_string(), Some((format!(" · {badge}"), color)));
    }
    (live_status.to_string(), Some((raw_tag, color)))
}

fn work_item_tail_tags(
    item: &WorkItem,
    eta_tag: Option<(String, Color)>,
    stale_info: Option<(u64, bool)>,
    live_status: &str,
) -> Vec<(String, Color)> {
    let mut tags = Vec::new();
    if let Some(t) = eta_tag {
        tags.push(t);
    }
    if let Some((hours, is_2x)) = stale_info {
        let color = if is_2x { STATUS_FAILED } else { STATUS_PENDING };
        tags.push((format!(" 停 {hours}h"), color));
    }
    if item.is_missing_brief() && !live_status.contains("缺说明") {
        tags.push((" 缺说明".to_string(), STATUS_PENDING));
    }
    if item.is_missing_owner_advice() {
        tags.push((" 缺建议".to_string(), STATUS_PENDING));
    }
    tags
}

/// When the row tail already displays `停 Nh`, drop a trailing ` {N}[smhd]` age from
/// `可派发 {age}` / `就绪 {age}` / `待闭环 {age}` / `缺说明 {age}` so the same duration is never shown twice on one row.
fn dedup_stale_live_status(live_status: &str, has_stale_tag: bool) -> &str {
    if !has_stale_tag {
        return live_status;
    }
    if let Some((head, tail)) = live_status.rsplit_once(' ') {
        let is_age_token = tail.len() >= 2
            && matches!(tail.as_bytes().last(), Some(b's' | b'm' | b'h' | b'd'))
            && tail[..tail.len() - 1].bytes().all(|b| b.is_ascii_digit());
        if is_age_token
            && (head.ends_with("可派发")
                || head.ends_with("就绪")
                || head.ends_with("待闭环")
                || head.ends_with("缺说明"))
        {
            return head;
        }
    }
    live_status
}

/// Shorten verbose `verify` focus strings (`已合入待结项 ...` / `待闭环 ...` / `待验(...)`)
/// under narrow dual-pane status columns so they never collapse to a single-char `已…`.
fn compact_verify_live_status(live_status: &str, avail: usize) -> String {
    if display_width(live_status) <= avail {
        return live_status.to_string();
    }
    if let Some(rest) = live_status.strip_prefix("已合入待结项") {
        if let Some(after) = rest.strip_prefix(" · ") {
            let tighter = format!("已合入·{after}");
            if display_width(&tighter) <= avail {
                return tighter;
            }
            if avail >= display_width("已合入") {
                return "已合入".to_string();
            }
            if after.starts_with("待验") && avail >= display_width("待验") {
                return "待验".to_string();
            }
        } else {
            let tighter = format!("已合入{rest}");
            if display_width(&tighter) <= avail {
                return tighter;
            }
            if avail >= display_width("已合入") {
                return "已合入".to_string();
            }
        }
        if avail >= display_width("已合") {
            return "已合".to_string();
        }
    } else if let Some(after) = live_status.strip_prefix("待闭环 ") {
        if !after.is_empty() && display_width(after) <= avail {
            return after.to_string();
        }
    } else if live_status.starts_with("待验(") && avail < 8 && avail >= display_width("待验") {
        return "待验".to_string();
    }
    live_status.to_string()
}

fn compact_inline_repo_tag(raw_repo: &str, avail_w: usize) -> Option<String> {
    if avail_w < 14 {
        return None;
    }
    let key = App::repo_lane_key(raw_repo);
    if key.is_empty() {
        return None;
    }
    let max_key = if avail_w >= 26 {
        10
    } else if avail_w >= 20 {
        8
    } else {
        6
    };
    let tag = format!("[{}] ", truncate(&key, max_key));
    let tag_w = display_width(&tag);
    if avail_w > tag_w + 5 {
        Some(tag)
    } else {
        None
    }
}

fn repo_prefix(repo: &str, budget: usize) -> String {
    let key = App::repo_lane_key(repo);
    let mut prefix = String::new();
    for c in key.chars() {
        prefix.push(c);
        if display_width(&prefix) > budget {
            prefix.pop();
            break;
        }
    }
    prefix
}

fn wait_target(raw: &str) -> Option<&str> {
    let (kind, id) = raw.split_once(':')?;
    matches!(kind, "work_applied" | "work_closed" | "owner").then_some(id.trim())
}

fn work_eta(item: &WorkItem) -> (&str, Color) {
    match item.eta.as_ref().filter(|_| item.state != "done") {
        Some(eta) if eta.stopped_clock => ("停表", STATUS_PENDING),
        Some(eta) => {
            let raw = eta.p50_clock.as_deref().unwrap_or(&eta.compact_badge);
            let clock = raw.trim().trim_matches(['(', ')', '~']);
            if matches!(clock.len(), 5 | 11) && clock.as_bytes()[clock.len() - 3] == b':' {
                (clock, STATUS_QUEUED)
            } else {
                ("—", Color::DarkGray)
            }
        }
        _ => ("—", Color::DarkGray),
    }
}

fn work_progress(app: &App, item: &WorkItem) -> (String, Color) {
    let snap = &app.snapshot;
    let color = work_item_glyph_color(item).1.unwrap_or(Color::DarkGray);
    if item.state == "done" {
        if item.closed_kind == "dropped" && !item.close_reason.is_empty() {
            return (item.close_reason.clone(), color);
        }
        return (snap.work_live_status(item), color);
    }
    if let Some(eta) = item.eta.as_ref().filter(|eta| eta.stopped_clock) {
        let (label, color) = match eta.blocker_kind.as_deref() {
            Some("premerge_failed") => ("预合并失败", STATUS_FAILED),
            Some("premerge_conflict") => ("预合并冲突", STATUS_FAILED),
            Some("stall_warning") => ("运行卡住", STATUS_FAILED),
            Some("controller_question") => ("等主控答复", STATUS_PENDING),
            Some("controller_sign") => ("等主控签字", STATUS_PENDING),
            Some("controller_review") => ("等主控审查", STATUS_PENDING),
            Some("controller_merge") => ("等主控合入", STATUS_PENDING),
            Some("owner") => (eta.focus_badge.as_str(), STATUS_PENDING),
            Some("external_time") => ("等定时", STATUS_PENDING),
            _ if item.is_pure_timed_wait() => ("等定时", STATUS_PENDING),
            _ => (eta.compact_badge.as_str(), STATUS_PENDING),
        };
        let label = if label.is_empty() || label == "-" {
            eta.blocker_label.as_deref().unwrap_or("阻塞")
        } else {
            label
        };
        return (label.to_string(), color);
    }
    if item.state == "blocked" {
        let mut pending = item
            .wait_on_status
            .iter()
            .filter(|ws| !ws.satisfied)
            .map(|ws| ws.condition.as_str())
            .chain(
                item.wait_on
                    .iter()
                    .filter(|_| item.wait_on_status.is_empty())
                    .map(String::as_str),
            );
        if let Some(target) = pending.next().and_then(wait_target) {
            let extra = pending.count();
            let suffix = if extra > 0 {
                format!(" +{extra}")
            } else {
                String::new()
            };
            return (format!("等 {target}{suffix}"), STATUS_PENDING);
        }
        return (snap.work_live_status(item), STATUS_PENDING);
    }
    if item.is_missing_owner_advice() {
        return ("缺建议".into(), STATUS_PENDING);
    }
    if !item.claimed && item.owner.is_none() {
        if let Some((_, _, run)) = snap.find_run_for_work(item) {
            if run.group == GroupKind::Queued {
                let ahead = run
                    .queue_ahead
                    .or(run.measure_waiting_ahead)
                    .map(|n| format!(" 前{n}"))
                    .unwrap_or_default();
                return (format!("排队{ahead}"), STATUS_QUEUED);
            }
            if let Some(pm) = run.premerge.as_ref().filter(|_| !run.applied) {
                if matches!(pm.status.as_str(), "failed" | "conflict") {
                    return (pm.full_label(), STATUS_FAILED);
                }
                if matches!(
                    pm.status.as_str(),
                    "ready" | "running" | "pending" | "stale"
                ) {
                    return (pm.full_label(), STATUS_PENDING);
                }
            }
            if !run.applied
                && (matches!(
                    run.state.as_str(),
                    "failed" | "rejected" | "crashed" | "timeout" | "launch_failed"
                ) || matches!(run.accept, AcceptStatus::Failed { .. }))
            {
                return (run.state_badge().into_owned(), STATUS_FAILED);
            }
            if let Some(stage) = snap.work_stage_tag(item) {
                let suffix = if matches!(stage, RunStage::Review | RunStage::Rework) {
                    let round = run
                        .review
                        .as_ref()
                        .map(|rev| {
                            if stage == RunStage::Rework {
                                rev.round.max(rev.rework_rounds)
                            } else {
                                rev.round
                            }
                        })
                        .filter(|&n| n > 0)
                        .or_else(|| {
                            run.chain_rounds
                                .iter()
                                .find(|r| r.current && r.kind == "rework")
                                .map(|r| r.round as u64)
                        });
                    round.map(|n| format!(" R{n}")).unwrap_or_default()
                } else if run.group == GroupKind::Running {
                    run.elapsed_seconds
                        .or(run.age_seconds)
                        .map(|s| format!(" {}", format_duration(Some(s))))
                        .unwrap_or_default()
                } else {
                    String::new()
                };
                return (format!("{}{suffix}", stage.label()), run_stage_color(stage));
            }
        }
    }
    let live = snap.work_live_status(item);
    if let Some((hours, severe)) = snap.work_item_stale_info(item) {
        let prefix = if item.is_missing_brief() {
            "缺说明"
        } else {
            ""
        };
        let tag = format!("停 {hours}h");
        let text = format!("{prefix}{tag}");
        return (
            if display_width(&text) <= PROGRESS_W {
                text.trim().into()
            } else {
                tag
            },
            if severe {
                STATUS_FAILED
            } else {
                STATUS_PENDING
            },
        );
    }
    if item.is_missing_brief() {
        return (
            if live.starts_with("缺说明") {
                live
            } else {
                "缺说明".into()
            },
            STATUS_PENDING,
        );
    }
    if item.state == "verify" {
        return (compact_verify_live_status(&live, PROGRESS_W), color);
    }
    if item.state == "deferred" {
        let label = if let Some(sd) = &item.stale_defer {
            format!("⚡ {sd}")
        } else {
            live.strip_prefix("暂缓至 ").unwrap_or(&live).to_string()
        };
        return (label, STATUS_PENDING);
    }
    (live, color)
}

pub(super) fn render_work_item_wide(
    app: &App,
    row: &WorkRow,
    selected: bool,
    cols: WorkColWidths,
) -> Line<'static> {
    let WorkRow::Item {
        work_idx,
        depth,
        is_last_sibling,
        run_count,
        runs_expanded,
        ..
    } = row
    else {
        return Line::default();
    };
    let item = &app.snapshot.work[*work_idx];
    let (glyph, _) = work_item_glyph_color(item);
    let (progress, color) = work_progress(app, item);
    let (eta, eta_color) = work_eta(item);
    let overview = app.tab == crate::tui::app::ViewTab::Overview;
    let expand = if *run_count == 0 || overview {
        " "
    } else if *runs_expanded {
        "▾"
    } else {
        "▸"
    };
    // Six cells even at arbitrary depth. Keep the final branch and expansion affordance.
    let branch = if *depth == 0 {
        " "
    } else if *is_last_sibling {
        "└"
    } else {
        "├"
    };
    let expand = if *depth > 0 && expand == " " {
        "─"
    } else {
        expand
    };
    let accent = Style::default().fg(color).add_modifier(Modifier::BOLD);
    // On the overview there is no inline expansion. Fit a mixed-repo hint in its place.
    let short_repo = cols.mixed && cols.repo_w == 0 && overview;
    let prefix = if short_repo {
        let label = repo_prefix(&item.repo_label, 2);
        if *depth == 0 {
            format!("{} ", pad_right(&label, 2))
        } else {
            format!("{branch}{}", pad_right(&label, 2))
        }
    } else {
        format!("{branch}{expand} ")
    };
    let mut spans = vec![
        Span::styled(if selected { "▎" } else { " " }, accent),
        Span::styled(prefix, muted()),
        Span::styled(format!("{glyph} "), accent),
        Span::styled(pad_right(&item.id, cols.id_w), bold_primary()),
        Span::raw(" "),
    ];
    let mut title_w = cols.title_w;
    if cols.repo_w > 0 {
        spans.push(Span::styled(
            format!("{} ", pad_right(&item.repo_label, cols.repo_w)),
            muted(),
        ));
    } else if cols.mixed && !short_repo && title_w >= 10 {
        let tag = format!("[{}] ", repo_prefix(&item.repo_label, 3));
        title_w -= display_width(&tag);
        spans.push(Span::styled(tag, muted()));
    }
    spans.push(Span::styled(
        pad_right(item.display_title(), title_w),
        if item.state == "done" {
            muted()
        } else {
            primary()
        },
    ));
    spans.push(Span::raw(" "));
    spans.push(Span::styled(
        pad_right(&progress, PROGRESS_W),
        Style::default().fg(color),
    ));
    spans.push(Span::raw("  "));
    spans.push(Span::styled(
        pad_left(eta, ETA_W),
        Style::default().fg(eta_color),
    ));
    if cols.tokens_w > 0 {
        let tokens = app
            .snapshot
            .work_tokens_total(item)
            .filter(|&n| n > 0)
            .map(format_tokens_short)
            .unwrap_or_default();
        spans.push(Span::styled(
            format!(" {}", pad_left(&tokens, cols.tokens_w)),
            muted(),
        ));
    }
    if selected {
        for span in &mut spans[1..] {
            span.style =
                Style::default().add_modifier(Modifier::REVERSED | span.style.add_modifier);
        }
    }
    Line::from(spans)
}

struct RunNameLayout {
    name: String,
    meta_part: String,
    cmd_part: String,
    badges: Vec<(String, Color)>,
    pad: usize,
}

fn layout_run_name_and_tags(
    name_base: &str,
    cmd_snippet: Option<&str>,
    meta_tags: &[String],
    status_badges: &[(String, Color)],
    avail: usize,
) -> RunNameLayout {
    if avail == 0 {
        return RunNameLayout {
            name: String::new(),
            meta_part: String::new(),
            cmd_part: String::new(),
            badges: Vec::new(),
            pad: 0,
        };
    }

    let min_name = avail.min(8);
    let mut rem = avail;

    // 1. Reserve protect / accept badges first (outside any command brackets) so
    //    `保?` / `保!` / `源!` / `验✓` / `验✗` are never glued inside `[cmd...]` or clipped away.
    let mut kept_badges: Vec<(String, Color)> = Vec::new();
    for (badge, col) in status_badges {
        let piece = format!(" {badge}");
        let pw = display_width(&piece);
        if rem >= min_name + pw {
            rem -= pw;
            kept_badges.push((piece, *col));
        }
    }

    // 2. Non-command metadata tags (`@host`, review, premerge) in their own `[...]` block.
    let mut meta_part = String::new();
    if !meta_tags.is_empty() {
        let candidate = format!(" [{}]", meta_tags.join(" "));
        let mw = display_width(&candidate);
        if rem >= min_name + mw {
            rem -= mw;
            meta_part = candidate;
        }
    }

    // 3. Running command snippet in its own `[cmd]` bracket, completely separate from badges.
    let mut cmd_part = String::new();
    if let Some(cmd) = cmd_snippet.filter(|s| !s.is_empty()) {
        let full = format!(" [{cmd}]");
        let cw = display_width(&full);
        if rem >= min_name + cw {
            rem -= cw;
            cmd_part = full;
        } else if rem >= min_name + 8 {
            let inner_budget = rem - min_name - 3;
            let clipped = truncate(cmd, inner_budget);
            let piece = format!(" [{clipped}]");
            let pw = display_width(&piece);
            if rem >= min_name + pw {
                rem -= pw;
                cmd_part = piece;
            }
        }
    }

    let name = truncate(name_base, rem);
    let used = display_width(&name)
        + display_width(&meta_part)
        + display_width(&cmd_part)
        + kept_badges
            .iter()
            .map(|(b, _)| display_width(b))
            .sum::<usize>();
    let pad = avail.saturating_sub(used);

    RunNameLayout {
        name,
        meta_part,
        cmd_part,
        badges: kept_badges,
        pad,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_work_run_sub_row(
    run: &RunItem,
    round_idx: Option<usize>,
    parent_depth: usize,
    branch_guides: &[bool],
    is_last: bool,
    selected: bool,
    today_ymd: &str,
    tokens_w: usize,
    show_inline_repo: bool,
    width: usize,
) -> Line<'static> {
    let round_info = round_idx.and_then(|i| run.chain_rounds.get(i));
    let is_historical_round = round_info.is_some_and(|cr| !cr.current);

    let (glyph, status_color, stage_status, start_clock, dur_text, tok_opt) =
        if let Some(cr) = round_info.filter(|_| is_historical_round) {
            let (g, col) = if cr.question {
                ("·", None)
            } else if cr.applied {
                ("✓", Some(STATUS_RUNNING))
            } else {
                match cr.state.as_str() {
                    "rejected" | "failed" => ("✕", Some(STATUS_FAILED)),
                    "applied" => ("✓", Some(STATUS_RUNNING)),
                    "delivered" | "answered" => ("✓", None),
                    "stopped" => ("■", None),
                    _ => ("·", None),
                }
            };
            let role = match cr.kind.as_str() {
                "reply" => format!("复{}", cr.round),
                "rework" => format!("返{}", cr.round),
                "append" => format!("追{}", cr.round),
                _ => run.role_short().to_string(),
            };
            let st_zh = if cr.question {
                "曾提问"
            } else if cr.applied {
                "已合入"
            } else {
                match cr.state.as_str() {
                    "rejected" => "未通过",
                    "applied" => "已合入",
                    "delivered" => "已交付",
                    "answered" => "已答复",
                    "stopped" => "已停止",
                    "failed" => "失败",
                    "archived" => "已归档",
                    _ => "历史",
                }
            };
            let start = format_run_start_clock(cr.started_at.as_deref(), &cr.run, today_ymd, true);
            let dur = format_duration(cr.elapsed_seconds);
            (
                g,
                col,
                format!("{role}·{st_zh}"),
                start,
                dur,
                cr.tokens_total,
            )
        } else {
            let (g, col) = run_glyph_color(run);
            let role = match round_info.map(|cr| cr.kind.as_str()) {
                Some("reply") => format!("复{}", round_info.map(|c| c.round).unwrap_or(run.chain_round)),
                Some("rework") => format!("返{}", round_info.map(|c| c.round).unwrap_or(run.chain_round)),
                Some("append") => format!("追{}", round_info.map(|c| c.round).unwrap_or(run.chain_round)),
                _ => run.role_short().to_string(),
            };
            let badge = run.state_badge();
            let start = if let Some(cr) = round_info {
                format_run_start_clock(
                    cr.started_at.as_deref().or(run.started_at.as_deref()),
                    if cr.run.is_empty() { &run.run } else { &cr.run },
                    today_ymd,
                    true,
                )
            } else {
                format_run_start_clock(run.started_at.as_deref(), &run.run, today_ymd, true)
            };
            let dur = if run.group == GroupKind::Queued {
                if let Some(ahead) = run.queue_ahead.or(run.measure_waiting_ahead) {
                    format!("前{ahead}位")
                } else {
                    format_duration(run.queued_seconds.or(run.age_seconds))
                }
            } else if run.group == GroupKind::Running {
                format_duration(run.elapsed_seconds.or(run.age_seconds))
            } else {
                format_duration(run.elapsed_seconds)
            };
            let tok = if let Some(cr) = round_info {
                cr.tokens_total.or(run.tokens_total)
            } else {
                run.effective_tokens_total()
            };
            (
                g,
                col,
                format!("{role}·{badge}"),
                start,
                dur,
                tok,
            )
        };

    // Build run name with concise round / review / protect / accept tags when space allows.
    // Stage column already displays `复N`/`返N`/`追N`/`写`; keep name suffix ultra-short (`#N`).
    let name_base = if let Some(cr) = round_info {
        format!("{} #{}", run.display_name, cr.round)
    } else {
        run.display_name.clone()
    };

    let mut meta_tags = Vec::new();
    let mut cmd_snippet: Option<String> = None;
    let mut status_badges: Vec<(String, Color)> = Vec::new();
    if !is_historical_round {
        if let Some(re) = run.remote_exec.as_ref().filter(|r| r.active) {
            meta_tags.push(format!("@{}", re.host));
        }
        if let Some(rev) = &run.review {
            let snip = rev.row_snippet();
            if !snip.is_empty() && !stage_status.contains(&snip) {
                meta_tags.push(snip);
            }
        }
        if matches!(run.group, GroupKind::Running | GroupKind::Queued) {
            if let Some(act) = run.activity.as_ref() {
                if act.kind == "running_command" {
                    if let Some(cmd) = &act.cmd {
                        let short = shorten_running_cmd(cmd);
                        if !short.is_empty() {
                            cmd_snippet = Some(short);
                        }
                    }
                }
            }
        } else if !run.applied {
            if let Some(pm) = &run.premerge {
                let snip = pm.row_snippet();
                if !snip.is_empty() {
                    meta_tags.push(snip);
                }
            }
        }
        if run.source_write_violation {
            status_badges.push(("源!".to_string(), STATUS_FAILED));
        } else if !run.protect_violation.is_empty() {
            status_badges.push(("保!".to_string(), STATUS_FAILED));
        } else if !run.prompt_protected_paths.is_empty() && !run.applied {
            status_badges.push(("保?".to_string(), STATUS_PENDING));
        }
        match run.accept {
            AcceptStatus::Passed { .. } => status_badges.push(("验✓".to_string(), STATUS_RUNNING)),
            AcceptStatus::Failed { .. } => status_badges.push(("验✗".to_string(), STATUS_FAILED)),
            _ => {}
        }
    }

    // Tree indent for run sub-row
    let mut tree_prefix = String::from("  ");
    if parent_depth > 0 && branch_guides.last().copied().unwrap_or(false) {
        tree_prefix = "│ ".to_string();
    }
    tree_prefix.push_str(if is_last { "└─ " } else { "├─ " });

    let stage_w = if width >= 54 { 10 } else { 8 };
    let show_unreg_repo = show_inline_repo && parent_depth == 0;
    let start_w = if width >= 58 && !(show_unreg_repo && width < 72) {
        5
    } else {
        0
    };
    let dur_w = if width >= 50 { 5 } else { 0 };
    let tok_w = tokens_w;

    let run_stage = if is_historical_round {
        None
    } else {
        run.stage_tag()
    };

    let left_w = 2 + display_width(&tree_prefix) + 2;
    let right_w = (1 + stage_w)
        + if start_w > 0 { 1 + start_w } else { 0 }
        + if dur_w > 0 { 1 + dur_w } else { 0 }
        + if tok_w > 0 { 1 + tok_w } else { 0 };
    let raw_name_w = width.saturating_sub(left_w + right_w).max(6);
    let inline_repo_tag = if show_unreg_repo {
        let dname = run.display_repo_name();
        compact_inline_repo_tag(&dname, raw_name_w)
    } else {
        None
    };
    let repo_tag_w = inline_repo_tag
        .as_deref()
        .map(display_width)
        .unwrap_or(0);
    let est_meta_w = if meta_tags.is_empty() {
        0
    } else {
        display_width(&format!(" [{}]", meta_tags.join(" ")))
    };
    let est_cmd_w = cmd_snippet
        .as_deref()
        .map(|c| display_width(&format!(" [{c}]")))
        .unwrap_or(0);
    let est_badges_w: usize = status_badges
        .iter()
        .map(|(b, _)| 1 + display_width(b))
        .sum();
    let est_tags_w = est_meta_w + est_cmd_w + est_badges_w;
    let show_stage_pill = run_stage.is_some()
        && (raw_name_w >= 32 + repo_tag_w
            || raw_name_w >= display_width(&name_base) + est_tags_w + repo_tag_w + 7);
    let name_w = if show_stage_pill {
        raw_name_w.saturating_sub(7).max(6)
    } else {
        raw_name_w
    };
    let name_inner_w = name_w.saturating_sub(repo_tag_w).max(6);

    let name_layout = layout_run_name_and_tags(
        &name_base,
        cmd_snippet.as_deref(),
        &meta_tags,
        &status_badges,
        name_inner_w,
    );
    let stage_col = pad_right(&truncate(&stage_status, stage_w), stage_w);
    let start_col = pad_left(&truncate(&start_clock, start_w), start_w);
    let dur_col = pad_left(&truncate(&dur_text, dur_w), dur_w);
    let tok_raw = tok_opt
        .filter(|&t| t > 0)
        .map(format_tokens_short)
        .unwrap_or_default();
    let tok_col = pad_left(&truncate(&tok_raw, tok_w), tok_w);

    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let rev_bold = rev.add_modifier(Modifier::BOLD);
        let accent = match status_color {
            Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
            None => bold_primary(),
        };
        let mut spans = vec![
            Span::styled("▎", accent),
            Span::styled(" ", rev),
            Span::styled(tree_prefix, rev),
            Span::styled(format!("{glyph} "), rev_bold),
        ];
        if show_stage_pill {
            if let Some(st) = run_stage {
                spans.push(Span::styled(format!("{} ", st.bracketed()), rev_bold));
            }
        }
        if let Some(tag) = inline_repo_tag {
            spans.push(Span::styled(tag, rev));
        }
        spans.push(Span::styled(name_layout.name, rev_bold));
        if !name_layout.meta_part.is_empty() {
            spans.push(Span::styled(name_layout.meta_part, rev));
        }
        if !name_layout.cmd_part.is_empty() {
            spans.push(Span::styled(name_layout.cmd_part, rev));
        }
        for (badge, _) in name_layout.badges {
            spans.push(Span::styled(badge, rev_bold));
        }
        if name_layout.pad > 0 {
            spans.push(Span::styled(" ".repeat(name_layout.pad), rev));
        }
        spans.push(Span::styled(" ", rev));
        spans.push(Span::styled(stage_col, rev));
        if start_w > 0 {
            spans.push(Span::styled(" ", rev));
            spans.push(Span::styled(start_col, rev));
        }
        if dur_w > 0 {
            spans.push(Span::styled(" ", rev));
            spans.push(Span::styled(dur_col, rev));
        }
        if tok_w > 0 {
            spans.push(Span::styled(" ", rev));
            spans.push(Span::styled(tok_col, rev));
        }
        let used: usize = spans.iter().map(|s| display_width(&s.content)).sum();
        if used < width {
            spans.push(Span::styled(" ".repeat(width - used), rev));
        }
        return Line::from(spans);
    }

    let state_style = match status_color {
        Some(c) => Style::default().fg(c),
        None => muted(),
    };
    let name_style = if is_historical_round
        || matches!(
            run.group,
            GroupKind::Collected | GroupKind::MergedUncleaned | GroupKind::Stopped
        ) {
        muted()
    } else {
        primary()
    };

    let mut spans = vec![
        Span::raw("  "),
        Span::styled(tree_prefix, muted()),
        Span::styled(format!("{glyph} "), state_style.add_modifier(Modifier::BOLD)),
    ];
    if show_stage_pill {
        if let Some(st) = run_stage {
            spans.push(Span::styled(
                format!("{} ", st.bracketed()),
                Style::default()
                    .fg(run_stage_color(st))
                    .add_modifier(Modifier::BOLD),
            ));
        }
    }
    if let Some(tag) = inline_repo_tag {
        spans.push(Span::styled(tag, muted()));
    }
    spans.push(Span::styled(name_layout.name, name_style));
    if !name_layout.meta_part.is_empty() {
        spans.push(Span::styled(name_layout.meta_part, muted()));
    }
    if !name_layout.cmd_part.is_empty() {
        spans.push(Span::styled(name_layout.cmd_part, muted()));
    }
    for (badge, col) in name_layout.badges {
        spans.push(Span::styled(badge, Style::default().fg(col)));
    }
    if name_layout.pad > 0 {
        spans.push(Span::raw(" ".repeat(name_layout.pad)));
    }
    spans.push(Span::raw(" "));
    spans.push(Span::styled(stage_col, state_style));
    if start_w > 0 {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(start_col, muted()));
    }
    if dur_w > 0 {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(dur_col, muted()));
    }
    if tok_w > 0 {
        spans.push(Span::raw(" "));
        spans.push(Span::styled(
            tok_col,
            if tok_opt.is_some_and(|t| t > 0) {
                primary()
            } else {
                muted()
            },
        ));
    }
    Line::from(spans)
}

/// Compact 2-line layout for narrow / phone screens (< 70 cols):
/// Line 1: [sel] [↳] [▾/▸] [glyph] ID [repo] ... [tok] [state] [+N]
/// Line 2:     title · live_status [停 Nh] [缺说明]
#[allow(clippy::too_many_arguments)]
fn render_work_item_compact(
    item: &WorkItem,
    live_status: &str,
    stage_tag: Option<RunStage>,
    stale_info: Option<(u64, bool)>,
    tokens_total: Option<u64>,
    depth: usize,
    extra_deps: usize,
    run_count: usize,
    runs_expanded: bool,
    selected: bool,
    show_repo_tag: bool,
    width: usize,
) -> Vec<Line<'static>> {
    let (glyph, status_color) = work_item_glyph_color(item);
    let tree_prefix = format_tree_prefix_compact(depth);
    let expand_prefix = if run_count == 0 {
        ""
    } else if runs_expanded {
        "▾"
    } else {
        "▸"
    };
    let tok_part = tokens_total
        .filter(|&t| t > 0)
        .map(|t| format!("{} ", format_tokens_short(t)))
        .unwrap_or_default();
    let badge_text = stage_tag
        .map(RunStage::bracketed)
        .unwrap_or_else(|| item.state_badge());
    let state_text = if extra_deps > 0 {
        format!("{tok_part}{badge_text} +{extra_deps}")
    } else {
        format!("{tok_part}{badge_text}")
    };
    let state_w = display_width(&state_text);

    // Line 1: ID + repo on left, state badge (+N) right-aligned
    let left_lead = format!("{tree_prefix}{expand_prefix}{glyph} {}", item.id);
    let repo_avail = width.saturating_sub(2 + display_width(&left_lead) + state_w + 3);
    let repo_part = if show_repo_tag && repo_avail >= 4 {
        format!(" [{}]", truncate(&item.repo_label, repo_avail.saturating_sub(2)))
    } else {
        String::new()
    };
    let left_full = format!("{left_lead}{repo_part}");
    let left_clipped = truncate(&left_full, width.saturating_sub(2 + state_w + 1));
    let gap1 = width.saturating_sub(2 + display_width(&left_clipped) + state_w);

    // Line 2: title · live_status [tail_tags]
    let (merged_live, eta_tag) = merge_work_live_and_eta(item, live_status);
    let tail_tags = work_item_tail_tags(item, eta_tag, stale_info, &merged_live);
    let live_status = dedup_stale_live_status(&merged_live, stale_info.is_some());
    let tail_w: usize = tail_tags.iter().map(|(t, _)| display_width(t)).sum();
    let indent2 = format!("  {}", " ".repeat(display_width(&tree_prefix)));
    let avail2 = width.saturating_sub(display_width(&indent2) + 2 + tail_w);
    let title = item.display_title();
    let title_w = display_width(title);
    let status_w = display_width(live_status);
    let (title_part, status_part) = if live_status.is_empty() {
        (truncate(title, avail2), String::new())
    } else if title_w + 3 + status_w <= avail2 {
        (title.to_string(), live_status.to_string())
    } else {
        let s_budget = status_w.min((avail2 * 46) / 100).max(8);
        let t_budget = avail2.saturating_sub(s_budget + 3).max(6);
        (truncate(title, t_budget), truncate(live_status, s_budget))
    };

    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let rev_bold = rev.add_modifier(Modifier::BOLD);
        let accent = match status_color {
            Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
            None => bold_primary(),
        };
        let line1 = Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(" ", rev),
            Span::styled(left_clipped, rev_bold),
            Span::styled(" ".repeat(gap1), rev),
            Span::styled(state_text, rev_bold),
        ]);
        let tail_plain: String = tail_tags.iter().map(|(t, _)| t.as_str()).collect();
        let line2_body = if status_part.is_empty() {
            format!("{title_part}{tail_plain}")
        } else {
            format!("{title_part} · {status_part}{tail_plain}")
        };
        let line2_prefix = format!(" {indent2}");
        let used2 = 1 + display_width(&line2_prefix) + display_width(&line2_body);
        let pad2 = width.saturating_sub(used2);
        let line2 = Line::from(vec![
            Span::styled("▎", accent),
            Span::styled(line2_prefix, rev),
            Span::styled(line2_body, rev),
            Span::styled(" ".repeat(pad2), rev),
        ]);
        return vec![line1, line2];
    }

    let state_style = match status_color {
        Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
        None => muted(),
    };
    let line1 = Line::from(vec![
        Span::raw("  "),
        Span::styled(tree_prefix, muted()),
        Span::styled(expand_prefix, primary()),
        Span::styled(format!("{glyph} "), state_style),
        Span::styled(item.id.clone(), bold_primary()),
        Span::styled(repo_part, muted()),
        Span::raw(" ".repeat(gap1)),
        Span::styled(state_text, state_style),
    ]);

    let title_style = if item.state == "done" {
        muted()
    } else {
        primary()
    };
    let status_style = if (item.owner.is_some() && item.state != "done")
        || (item.is_missing_brief() && status_part.contains("缺说明"))
    {
        Style::default().fg(STATUS_PENDING)
    } else {
        muted()
    };
    let mut l2_spans = vec![
        Span::raw(format!("  {indent2}")),
        Span::styled(title_part, title_style),
    ];
    if !status_part.is_empty() {
        l2_spans.push(Span::styled(" · ", muted()));
        l2_spans.push(Span::styled(status_part, status_style));
    }
    for (tag, col) in tail_tags {
        l2_spans.push(Span::styled(tag, Style::default().fg(col)));
    }
    vec![line1, Line::from(l2_spans)]
}

pub(crate) fn render_work_card_overlay(frame: &mut Frame, app: &mut App, area: Rect) {
    let (work_id, scroll_val) = match &app.overlay {
        Overlay::WorkCard { work_id, scroll } => (work_id.clone(), *scroll),
        _ => return,
    };

    frame.render_widget(Clear, area);
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;

    let Some(item) = app.snapshot.work_item_by_id(&work_id).cloned() else {
        let block = rounded_block(
            Line::from(Span::styled(format!(" 工作卡 · {work_id} "), bold_primary())),
            true,
        )
        .title_bottom(Line::from(Span::styled(" Esc 返回 ", muted())));
        let inner = block.inner(area);
        frame.render_widget(block, area);
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(" 工作项已不存在", muted()))),
            inner,
        );
        return;
    };

    let lines = build_work_card_lines(app, &item, inner_w.max(12));
    let total = lines.len();
    let max_scroll = total.saturating_sub(inner_h);
    let clamped = scroll_val.min(max_scroll);
    if let Overlay::WorkCard { scroll, .. } = &mut app.overlay {
        *scroll = clamped;
    }

    let has_run = app.snapshot.find_run_for_work(&item).is_some();
    let jump_hint = if has_run { " · t跳run" } else { "" };
    let footer = if area.width >= COMPACT_BREAKPOINT {
        format!(
            " {}/{} · jk 滚动{jump_hint} · y 复制 · Esc/Enter 返回 ",
            (clamped + 1).min(total.max(1)),
            total.max(1)
        )
    } else {
        format!(
            " {}/{} jk滚{jump_hint} y复 Esc返 ",
            (clamped + 1).min(total.max(1)),
            total.max(1)
        )
    };
    let title = format!(" 工作卡 · {} ", item.id);
    let block = rounded_block(
        Line::from(Span::styled(truncate(&title, inner_w), bold_primary())),
        true,
    )
    .title_bottom(Line::from(Span::styled(truncate(&footer, inner_w), muted())));
    let inner = block.inner(area);
    frame.render_widget(block, area);

    let visible: Vec<Line> = lines.into_iter().skip(clamped).take(inner_h).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn next_action(item: &WorkItem) -> &'static str {
    let next = item
        .next
        .strip_prefix("rway ")
        .or_else(|| item.next.strip_prefix("delegate "))
        .unwrap_or(&item.next);
    match next.split_whitespace().next() {
        Some("wait") => "等待运行完成",
        Some("apply")
            if item.eta.as_ref().and_then(|e| e.blocker_kind.as_deref())
                == Some("controller_review") =>
        {
            "先完成主控审查"
        }
        Some("apply") => "核对后合入",
        Some("start") => "派发工作",
        Some("reply") => "回复运行",
        Some("result") => "查看结论",
        Some("status") => "查看运行状态",
        _ if next.starts_with("work close ") => "确认完成后关闭",
        _ if item.state == "done" => "查看关闭记录",
        _ if item.owner.is_some() => "查看决策事项",
        _ if item.state == "blocked" => "核对前置条件",
        _ => "查看工作项",
    }
}

fn build_work_card_lines(app: &App, item: &WorkItem, width: usize) -> Vec<Line<'static>> {
    let mut out = Vec::new();
    let expanded = matches!(app.overlay, Overlay::WorkCard { .. });
    let (progress, color) = work_progress(app, item);
    let mut status = item.state_badge().to_string();
    if let Some(stage) = app.snapshot.work_stage_tag(item) {
        status = stage.label().into();
        if let Some((_, _, run)) = app.snapshot.find_run_for_work(item) {
            if run.group == GroupKind::Queued
                || matches!(stage, RunStage::Review | RunStage::Rework)
            {
                status = progress.clone();
            }
            if run.group == GroupKind::Running {
                if let Some(s) = run.elapsed_seconds.or(run.age_seconds) {
                    status.push_str(&format!(" · 已跑 {}", format_duration(Some(s))));
                }
            }
        }
    }
    if item.eta.as_ref().is_some_and(|eta| eta.stopped_clock) {
        status = progress.clone();
    }
    push_wrapped(
        &mut out,
        &format!("{} · {status}", item.id),
        width,
        bold_primary().fg(color),
    );
    push_wrapped(&mut out, &item.title, width, bold_primary());
    if item.state != "done" && item.owner.is_none() {
        let (clock, eta_color) = work_eta(item);
        let mut eta_line = format!("预计合入 {clock}");
        if let Some(eta) = &item.eta {
            if eta.stopped_clock {
                eta_line.push_str(&format!(
                    " · {}",
                    eta.blocker_label.as_deref().unwrap_or(&progress)
                ));
            } else if let Some(p75) = &eta.p75_clock {
                eta_line.push_str(&format!("    P75 {p75}"));
            }
        }
        push_wrapped(&mut out, &eta_line, width, Style::default().fg(eta_color));
    }

    if item.state == "done" {
        out.push(Line::raw(""));
        if item.closed_kind == "dropped" {
            out.push(section_header("已否/放弃理由"));
            push_indented_wrapped(
                &mut out,
                "  ",
                &item.close_reason,
                width,
                Style::default().fg(STATUS_FAILED),
            );
        } else {
            out.push(section_header("关闭证据"));
            push_indented_wrapped(
                &mut out,
                "  ",
                &item.close_evidence,
                width,
                Style::default().fg(STATUS_RUNNING),
            );
        }
    }

    let mut satisfied = Vec::new();
    let mut waiting = Vec::new();
    if item.wait_on_status.is_empty() {
        waiting.extend(item.wait_on.iter().map(String::as_str));
    } else {
        for ws in &item.wait_on_status {
            if ws.satisfied {
                satisfied.push(wait_target(&ws.condition).unwrap_or(&ws.condition));
            } else if ws.detail.is_empty() {
                waiting.push(&ws.condition);
            } else {
                waiting.push(&ws.detail);
            }
        }
    }
    if !waiting.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("前置条件"));
        for text in &waiting {
            push_indented_wrapped(
                &mut out,
                "  ",
                text,
                width,
                Style::default().fg(STATUS_PENDING),
            );
        }
    }
    if !satisfied.is_empty() {
        let label = format!(
            "前置已满足 {}/{}  {}",
            satisfied.len(),
            satisfied.len() + waiting.len(),
            satisfied.join(" ")
        );
        out.push(Line::styled(
            truncate(&label, width),
            Style::default().fg(STATUS_RUNNING),
        ));
    }

    // Owner decision card fields
    if let Some(ow) = &item.owner {
        out.push(Line::raw(""));
        out.push(section_header(&format!("所有者事项（{}）", ow.kind.label())));
        if !ow.ask.is_empty() && ow.ask != item.title {
            push_indented_wrapped(&mut out, "  ", &format!("要你回答：{}", ow.ask), width, primary());
        }
        if !ow.recommendation.is_empty() {
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("主控建议：{}", ow.recommendation),
                width,
                Style::default()
                    .fg(STATUS_PENDING)
                    .add_modifier(Modifier::BOLD),
            );
        }
        if !ow.if_undecided.is_empty() {
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("不定会怎样：{}", ow.if_undecided),
                width,
                primary(),
            );
        }
        if !ow.cost.is_empty() {
            push_indented_wrapped(&mut out, "  ", &format!("成本：{}", ow.cost), width, muted());
        }
        let mut waiters: Vec<&WorkItem> = app
            .snapshot
            .work
            .iter()
            .filter(|w| {
                w.owner.is_none()
                    && w.state != "done"
                    && w.wait_on.iter().any(|c| {
                        c.strip_prefix("owner:").is_some_and(|raw| {
                            let norm = crate::tui::app::normalize_wid_for_match(raw);
                            norm == item.id || raw.trim().eq_ignore_ascii_case(&item.id)
                        })
                    })
            })
            .collect();
        waiters.sort_by(|a, b| a.id.cmp(&b.id));
        if !waiters.is_empty() {
            out.push(Line::raw(""));
            out.push(section_header("在等它的工作"));
            for w in waiters {
                let mut parts = vec![format!("[{}] {}", w.id, w.title)];
                if !w.done_when.trim().is_empty() {
                    parts.push(format!("完成条件：{}", w.done_when.trim()));
                }
                push_indented_wrapped(&mut out, "  - ", &parts.join(" · "), width, primary());
                if !w.brief.trim().is_empty() {
                    push_indented_wrapped(
                        &mut out,
                        "    ",
                        &format!("说明：{}", w.brief.trim()),
                        width,
                        muted(),
                    );
                }
            }
        }
    }

    // Done condition
    if !item.done_when.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("完成条件"));
        push_indented_wrapped(&mut out, "  ", &item.done_when, width, primary());
    }

    let runs = app.snapshot.runs_for_work(item);
    let missing: Vec<_> = item
        .runs
        .iter()
        .filter(|id| app.snapshot.find_run_by_id(id).is_none())
        .collect();
    let count = runs.len() + missing.len();
    if count > 0 {
        out.push(Line::raw(""));
        out.push(section_header(&format!("关联运行（{count}）")));
        for &(ri, rj) in runs.iter().rev() {
            let run = &app.snapshot.repos[ri].runs[rj];
            let (_, color) = run_glyph_color(run);
            let elapsed = run
                .elapsed_seconds
                .or(run.age_seconds)
                .map(|s| format!(" · {}", format_duration(Some(s))))
                .unwrap_or_default();
            let summary = format!("{} · {}{elapsed}", run.role_label(), run.state_badge());
            push_indented_wrapped(
                &mut out,
                "  ",
                &summary,
                width,
                Style::default().fg(color.unwrap_or(Color::Reset)),
            );
        }
        if !missing.is_empty() {
            out.push(Line::styled(
                format!("  已清理 {} 条", missing.len()),
                muted(),
            ));
        }
    }

    out.push(Line::raw(""));
    let action = format!("下一步  {}", next_action(item));
    let hint = "y 复制完整命令";
    let gap = width.saturating_sub(display_width(&action) + display_width(hint));
    push_wrapped(
        &mut out,
        &format!("{action}{}{hint}", " ".repeat(gap.max(1))),
        width,
        Style::default().fg(STATUS_QUEUED),
    );

    if expanded {
        out.push(Line::raw(""));
        out.push(section_header("详细信息"));
        if !item.repo.is_empty() {
            push_wrapped(&mut out, &format!("仓库: {}", item.repo), width, muted());
        }
        if let Some(since) = format_iso_local_short(&item.state_since, &app.snapshot.today_ymd) {
            push_wrapped(
                &mut out,
                &format!("状态: {} · 自 {since}", item.state),
                width,
                muted(),
            );
        }
        for ws in &item.wait_on_status {
            push_wrapped(
                &mut out,
                &format!("{} · {}", ws.condition, ws.detail),
                width,
                muted(),
            );
        }
        for &(ri, rj) in &runs {
            let r = &app.snapshot.repos[ri].runs[rj];
            push_wrapped(
                &mut out,
                &format!("{} · {}", r.run, live_run_one_liner(r)),
                width,
                muted(),
            );
        }
        for id in missing {
            push_wrapped(&mut out, &format!("{id}（已清理）"), width, muted());
        }
        let cmd = crate::tui::app::build_work_next_command(&app.delegate_bin, &app.cwd, item);
        push_wrapped(&mut out, &cmd, width, Style::default().fg(STATUS_QUEUED));
    }

    // Brief / Owner markdown card
    if !item.brief.is_empty() && (expanded || item.owner.is_some()) {
        out.push(Line::raw(""));
        let hdr = if item.owner.is_some() {
            "卡片正文"
        } else {
            "任务说明"
        };
        out.push(section_header(hdr));
        push_indented_wrapped(&mut out, "  ", &item.brief, width, muted());
        if item.owner.is_some() {
            if let Some(res) = read_work_brief_markdown(item) {
                out.push(Line::raw(""));
                match res {
                    Ok(md) if !md.trim().is_empty() => {
                        out.extend(render_markdown(&md, "  ", width));
                    }
                    Ok(_) => {
                        push_indented_wrapped(&mut out, "  ", "（卡片文件为空）", width, muted());
                    }
                    Err(err) => {
                        push_indented_wrapped(
                            &mut out,
                            "  ",
                            &format!("（{err}）"),
                            width,
                            Style::default().fg(STATUS_PENDING),
                        );
                    }
                }
            }
        }
    }

    // Auto-dispatch
    if expanded && !item.auto_dispatch_prompt.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("自动派发"));
        let st = if item.auto_dispatch_run.is_empty() {
            "待触发".to_string()
        } else {
            format!("已派 {}", item.auto_dispatch_run)
        };
        push_indented_wrapped(
            &mut out,
            "  ",
            &format!("{st} · {}", item.auto_dispatch_prompt),
            width,
            muted(),
        );
    }

    // Artifacts
    if !item.artifacts.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("待接线产物"));
        for art in &item.artifacts {
            let note = if art.note.is_empty() {
                String::new()
            } else {
                format!(" — {}", art.note)
            };
            push_indented_wrapped(&mut out, "  - ", &format!("{}{note}", art.path), width, primary());
        }
    }

    // Followups
    if !item.followups.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header(&format!(
            "细分待办（未完成 {} / 共 {}）",
            item.pending_followups(),
            item.followups.len()
        )));
        for f in &item.followups {
            let mark = if f.done { "[✓]" } else { "[ ]" };
            let style = if f.done {
                muted()
            } else {
                Style::default().fg(STATUS_PENDING)
            };
            let anc = if f.anchor.is_empty() {
                String::new()
            } else {
                format!(" — {}", f.anchor)
            };
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("{mark} [{}] {}{anc}", f.kind, f.text),
                width,
                style,
            );
        }
    }

    // Claim / Defer / Close / Drop evidence
    if item.claimed || !item.claim_note.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("主控处理中"));
        let text = if !item.claim_label.is_empty() {
            if item.claim_until.is_empty() {
                item.claim_label.clone()
            } else {
                format!("{}（提醒至 {}）", item.claim_label, item.claim_until)
            }
        } else if item.claim_until.is_empty() {
            item.claim_note.clone()
        } else {
            format!("{}（提醒至 {}）", item.claim_note, item.claim_until)
        };
        push_indented_wrapped(
            &mut out,
            "  ",
            &text,
            width,
            Style::default().fg(STATUS_RUNNING),
        );
    }
    if item.state == "deferred" || !item.defer_reason.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("暂缓"));
        let until = if item.defer_until.is_empty() {
            "已到期"
        } else {
            item.defer_until.as_str()
        };
        push_indented_wrapped(
            &mut out,
            "  ",
            &format!("{}（至 {until}）", item.defer_reason),
            width,
            muted(),
        );
        if let Some(ref sd) = item.stale_defer {
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("⚡ {sd}"),
                width,
                Style::default().fg(STATUS_PENDING),
            );
        }
        for ws in &item.defer_wake_on_status {
            let (mark, st) = if ws.satisfied {
                ("✓", Style::default().fg(STATUS_RUNNING))
            } else {
                ("⏳", muted())
            };
            push_indented_wrapped(&mut out, "  ", &format!("{mark} {}", ws.detail), width, st);
        }
        if item.state == "deferred" {
            push_indented_wrapped(
                &mut out,
                "  ",
                &format!("唤醒：rway work wake {}", item.id),
                width,
                Style::default().fg(STATUS_QUEUED),
            );
        }
    }

    out
}
