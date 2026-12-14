#![forbid(unsafe_code)]
//! Overview shares the work table and panel navigation across terminal sizes.

use crate::tui::app::{App, OverviewAttentionEntry, OverviewFocus, Overlay, WorkRow};
use crate::tui::model::*;
use crate::tui::ui::{
    bold_primary, format_tokens_short, muted, primary, rounded_block, run_glyph_color,
    short_repo_display, tab_columns, STATUS_FAILED, STATUS_PENDING, STATUS_QUEUED, STATUS_RUNNING,
};
use crate::tui::ui_compute::{build_colab_detail_lines, build_gpu_detail_lines};
use crate::tui::ui_quota::{
    evaluate_window_outcome, format_eta_compact, format_quota_updated, format_reset_countdown_zh,
    inline_spark_text, quota_bar_color, render_quota_bar_spans, short_pool_name,
    WindowEstimateOutcome,
};
use crate::tui::ui_work::{render_work_item_wide, WorkColWidths};
use crate::tui::width::{display_width, pad_left, pad_right, truncate};
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

fn format_disk_bytes_short(bytes: u64) -> String {
    const TIB: f64 = 1024.0 * 1024.0 * 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    let b = bytes as f64;
    if b >= TIB {
        format!("{:.1}T", b / TIB)
    } else if b >= GIB {
        format!("{:.0}G", b / GIB)
    } else if b >= MIB {
        format!("{:.0}M", b / MIB)
    } else {
        format!("{bytes}B")
    }
}

pub(crate) fn format_overview_disk_line(dh: &DiskHealthSnapshot) -> Option<(String, Color)> {
    if !dh.should_display_in_overview() {
        return None;
    }
    let mut parts = Vec::new();
    if let Some(ref p) = dh.primary {
        let pct = (p.used_pct_tenths + 5) / 10;
        parts.push(format!(
            "主盘 {pct}%(余{})",
            format_disk_bytes_short(p.avail_bytes)
        ));
    }
    if let Some(ref o) = dh.overflow {
        let pct = (o.used_pct_tenths + 5) / 10;
        parts.push(format!(
            "溢出盘 {pct}%(余{})",
            format_disk_bytes_short(o.avail_bytes)
        ));
    }
    if dh.overflow.is_some() || !dh.overflow_slots.is_empty() {
        parts.push(format!("溢出槽 {}", dh.overflow_slots.len()));
    }
    if let Some(top) = dh.stale_runs.first() {
        let extra = if dh.stale_runs.len() > 1 {
            format!("+{}", dh.stale_runs.len() - 1)
        } else {
            String::new()
        };
        parts.push(format!(
            "⚠占槽>24h: {}({}h/{}){}",
            top.name,
            top.idle_hours,
            format_disk_bytes_short(top.bytes),
            extra
        ));
    }
    if parts.is_empty() {
        return None;
    }
    let color = match dh.level.as_str() {
        "critical" => STATUS_FAILED,
        "high" | "warn" => STATUS_PENDING,
        _ if !dh.stale_runs.is_empty() => STATUS_PENDING,
        _ => Color::DarkGray,
    };
    Some((format!("磁盘: {}", parts.join(" · ")), color))
}

fn proportional(height: u16, numerator: u32, denominator: u32) -> u16 {
    ((u32::from(height) * numerator + denominator / 2) / denominator) as u16
}

fn split_rows(area: Rect, height: u16) -> [Rect; 2] {
    let height = height.min(area.height);
    [
        Rect { height, ..area },
        Rect {
            y: area.y + height,
            height: area.height - height,
            ..area
        },
    ]
}

pub(crate) fn render_overview_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    let pulse = app.scoped_pulse();
    let attention = app.overview_attention_entries();
    let table_alert = attention
        .iter()
        .any(|e| matches!(e, OverviewAttentionEntry::TableAlert { .. }));
    let pending = pulse.owner_open > 0 || pulse.controller_pending > 0;
    if app.overview_focus == OverviewFocus::Attention && !pending && !table_alert {
        app.overview_focus = OverviewFocus::WorkChains;
    }
    let entries = app.overview_running_entries();
    let rows = app.overview_work_chain_rows();
    let dag = app
        .snapshot
        .dag_queue
        .iter()
        .filter(|q| {
            matches!(q.status.as_str(), "pending" | "paused") && app.matches_repo_scope(&q.repo)
        })
        .count();
    let deliveries = app.overview_delivery_entries();
    let wide = crate::tui::ui::dual_pane(area.width);
    if !wide && app.overview_focus == OverviewFocus::Deliveries {
        render_recent_deliveries_card(frame, app, &deliveries, area);
        return;
    }
    let [alerts, body] = split_rows(area, if pending { 2 } else { 0 });
    if pending {
        render_attention_card(frame, app, &attention, alerts);
    }
    let resources = if let Some([left, right]) = tab_columns(app.tab, body) {
        let [work, recent] = split_rows(left, proportional(left.height, 4, 7));
        let [running, resources] = split_rows(right, proportional(right.height, 16, 35));
        render_work_chains_card(frame, app, &rows, work);
        render_recent_deliveries_card(frame, app, &deliveries, recent);
        render_running_card(frame, app, &entries, dag, running);
        resources
    } else {
        // 80×24: 10 + 7 + 4. Give up resource rows before shrinking the two lists.
        let h = body.height;
        let res_h = h.saturating_sub(17).clamp(1, 10);
        let lists = h.saturating_sub(res_h);
        let [work, rest] = split_rows(body, proportional(lists, 10, 17));
        let [running, resources] = split_rows(rest, lists - work.height);
        render_work_chains_card(frame, app, &rows, work);
        render_running_card(frame, app, &entries, dag, running);
        resources
    };
    let resources = if !pending && table_alert {
        // Table-only alerts remain actionable without reserving a healthy attention strip.
        let [table, rest] = split_rows(resources, if wide { 2 } else { 1 });
        render_attention_card(frame, app, &attention, table);
        rest
    } else {
        resources
    };
    render_resources(frame, app, resources, wide);
}

fn render_attention_card(
    frame: &mut Frame,
    app: &mut App,
    entries: &[OverviewAttentionEntry],
    area: Rect,
) {
    let focused =
        app.overview_focus == OverviewFocus::Attention && matches!(app.overlay, Overlay::None);
    let pulse = app.scoped_pulse();
    let sel = app
        .overview_attention_sel
        .min(entries.len().saturating_sub(1));
    app.overview_attention_sel = sel;
    app.overview_attention_scroll = sel;
    let width = area.width as usize;
    let count = (entries.len() > 1).then(|| format!("{}/{}", sel + 1, entries.len()));
    let pending = pulse.owner_open > 0 || pulse.controller_pending > 0;
    let mut lines = Vec::new();
    if pending {
        let mut title = format!(
            " 需要关注 · 等你 {} · 待主控 {}",
            pulse.owner_open, pulse.controller_pending
        );
        if let Some(count) = &count {
            title.push_str(&format!(" · {count}"));
        }
        lines.push(Line::styled(
            truncate(&title, width),
            bold_primary().fg(STATUS_PENDING),
        ));
    }
    if let Some(ent) = entries.get(sel) {
        let (text, color) = match ent {
            OverviewAttentionEntry::OwnerWork { work_idx } => {
                let w = &app.snapshot.work[*work_idx];
                (format!("{} · {}", w.id, w.display_title()), STATUS_PENDING)
            }
            OverviewAttentionEntry::TableAlert {
                table_idx,
                alert_idx,
            } => {
                let tbl = &app.snapshot.tables[*table_idx];
                let al = &tbl.alerts[*alert_idx];
                let mut text = format!("[外挂表] {} · {}", tbl.title, al.message);
                if let Some(count) = count.filter(|_| !pending) {
                    text = format!("{count} {text}");
                }
                if !al.next.trim().is_empty() {
                    if !pending && area.height > 1 {
                        text = truncate(&text, width.saturating_sub(2));
                        text.push_str(&format!("\n下一步：{}", al.next));
                    } else {
                        text.push_str(&format!(" · 下一步：{}", al.next));
                    }
                }
                (
                    text,
                    if al.severity == "high" {
                        STATUS_FAILED
                    } else {
                        STATUS_PENDING
                    },
                )
            }
            OverviewAttentionEntry::PendingRun { repo_idx, run_idx } => {
                let r = &app.snapshot.repos[*repo_idx].runs[*run_idx];
                (
                    format!(
                        "{} · {} · {} · {}",
                        r.state_badge(),
                        r.display_repo_name(),
                        r.display_name_with_round(),
                        live_run_one_liner(r)
                    ),
                    run_glyph_color(r).1.unwrap_or(STATUS_PENDING),
                )
            }
            OverviewAttentionEntry::StaleFold { count } => {
                let arrow = if app.overview_stale_expanded {
                    "▾"
                } else {
                    "▸"
                };
                (
                    format!(
                        "{arrow} 更早陈旧待处理 {count} 条（静默 >24h，Space 展开或按 2 查看）"
                    ),
                    Color::DarkGray,
                )
            }
        };
        for part in crate::tui::width::wrap_text(&text, width.saturating_sub(2)) {
            lines.push(style_overview_row(&part, color, focused, width));
        }
    }
    frame.render_widget(Paragraph::new(lines), area);
}

fn render_running_card(
    frame: &mut Frame,
    app: &mut App,
    entries: &[(usize, usize)],
    dag_pending: usize,
    area: Rect,
) {
    let focused =
        app.overview_focus == OverviewFocus::Running && matches!(app.overlay, Overlay::None);
    let pulse = app.scoped_pulse();
    let wave = &app.snapshot.eta.wave;
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let title_str = format!(
        " 运行与波次 · 在跑 {} · 排队 {} ",
        pulse.running_runs, pulse.queued_runs
    );
    let mut summary = Vec::new();
    if app.repo_scope.is_none() {
        let mut estimates = Vec::new();
        if let Some(clock) = &wave.earliest_p50_clock {
            estimates.push(format!("最快 {clock}"));
        }
        if let Some(clock) = &wave.wave_p50_clock {
            estimates.push(format!("本波 P50 {clock}"));
        }
        if let Some(clock) = &wave.wave_p75_clock {
            estimates.push(format!("P75 {clock}"));
        }
        for part in estimates {
            let join = summary
                .last()
                .is_some_and(|s: &String| display_width(s) + 3 + display_width(&part) <= inner_w);
            if let Some(line) = summary.last_mut().filter(|_| join) {
                line.push_str(" · ");
                line.push_str(&part);
            } else {
                summary.push(part);
            }
        }
    }
    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );

    if entries.is_empty() && dag_pending == 0 {
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width > 0 && inner.height > 0 {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(
                    truncate(" 空闲 · 无在跑或排队运行", inner_w),
                    muted(),
                ))),
                inner,
            );
        }
        return;
    }

    let show_header = inner_h >= 7;
    let show_footer = dag_pending > 0;
    let list_h =
        inner_h.saturating_sub(summary.len() + usize::from(show_header) + usize::from(show_footer));

    if app.overview_running_sel >= entries.len() {
        app.overview_running_sel = entries.len().saturating_sub(1);
    }
    let sel = app.overview_running_sel;
    if sel < app.overview_running_scroll {
        app.overview_running_scroll = sel;
    } else if list_h > 0 && sel >= app.overview_running_scroll + list_h {
        app.overview_running_scroll = sel + 1 - list_h;
    }
    let max_scroll = entries.len().saturating_sub(list_h);
    if app.overview_running_scroll > max_scroll {
        app.overview_running_scroll = max_scroll;
    }
    if entries.len() > list_h && list_h > 0 {
        let first = app.overview_running_scroll + 1;
        let last = (app.overview_running_scroll + list_h).min(entries.len());
        block = block.title_bottom(Line::from(Span::styled(
            format!(" {first}-{last}/{} ", entries.len()),
            muted(),
        )));
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let state_w = 7usize;
    let mut repos = entries
        .iter()
        .map(|&(ri, rj)| app.snapshot.repos[ri].runs[rj].display_repo_name());
    let mixed = repos
        .next()
        .is_some_and(|first| repos.any(|name| name != first));
    let repo_w = if inner_w >= 54 || inner_w >= 42 && mixed {
        9
    } else {
        0
    };
    let elapsed_w = 6;
    let eta_w = if entries.iter().any(|&(ri, rj)| {
        app.snapshot.repos[ri].runs[rj]
            .eta
            .as_ref()
            .and_then(|e| e.p50_clock.as_deref())
            .is_some_and(|c| display_width(c) > 6)
    }) {
        11
    } else {
        6
    };
    let name_w = inner_w.saturating_sub(2 + state_w + 1 + repo_w + 1 + elapsed_w + 1 + eta_w);
    let mut lines = Vec::with_capacity(inner_h);
    for text in summary {
        lines.push(Line::styled(text, Style::default().fg(STATUS_QUEUED)));
    }
    if show_header {
        let repo = if repo_w > 0 {
            pad_right("仓库", repo_w)
        } else {
            String::new()
        };
        let hdr = format!(
            "  {} {repo}{} {} {}",
            pad_right("状态", state_w),
            pad_right("任务", name_w),
            pad_left("已跑", elapsed_w),
            pad_left("预计", eta_w)
        );
        lines.push(Line::styled(hdr, muted()));
    }

    for (idx, &(ri, rj)) in entries
        .iter()
        .enumerate()
        .skip(app.overview_running_scroll)
        .take(list_h)
    {
        let r = &app.snapshot.repos[ri].runs[rj];
        let is_sel = focused && idx == sel;
        let (glyph, color) = run_glyph_color(r);
        let elapsed = format_duration(r.elapsed_seconds.or(r.age_seconds));
        let eta = r
            .eta
            .as_ref()
            .and_then(|e| {
                if e.stopped_clock {
                    Some("停表")
                } else {
                    e.p50_clock.as_deref()
                }
            })
            .or_else(|| r.eta_badge().map(|(b, _)| b.trim_start_matches('~')))
            .unwrap_or("—");
        let mut task = r.display_name_with_round();
        if let Some(re) = &r.remote_exec {
            let tag = format!(" [@{}]", re.host);
            let cmd = r
                .activity
                .as_ref()
                .and_then(|a| a.cmd.as_deref())
                .map(shorten_running_cmd);
            let mut suffix = tag;
            if let Some(cmd) = cmd.filter(|cmd| {
                !re.active && display_width(cmd) + display_width(&suffix) + 5 <= name_w
            }) {
                suffix.push_str(&format!(" {cmd}"));
            }
            task = format!(
                "{}{suffix}",
                truncate(&task, name_w.saturating_sub(display_width(&suffix)))
            );
        }
        let accent = Style::default().fg(color.unwrap_or(STATUS_RUNNING));
        let mut spans = vec![
            Span::styled(if is_sel { "▎" } else { glyph }, accent),
            Span::styled(
                format!(" {} ", pad_right(&r.state_badge(), state_w)),
                accent,
            ),
        ];
        if repo_w > 0 {
            spans.push(Span::styled(
                format!("{} ", pad_right(&r.display_repo_name(), repo_w - 1)),
                muted(),
            ));
        }
        spans.push(Span::styled(pad_right(&task, name_w), primary()));
        spans.push(Span::styled(
            format!(" {} ", pad_left(&elapsed, elapsed_w)),
            muted(),
        ));
        spans.push(Span::styled(
            pad_left(eta, eta_w),
            Style::default().fg(if eta == "停表" {
                STATUS_PENDING
            } else {
                STATUS_QUEUED
            }),
        ));
        if is_sel {
            for span in &mut spans[1..] {
                span.style = Style::default().add_modifier(Modifier::REVERSED);
            }
        }
        lines.push(Line::from(spans));
    }

    if show_footer {
        let footer = format!("待续派 {dag_pending} 项（按 2 查看续派队列）");
        lines.push(Line::from(Span::styled(
            truncate(&format!(" {footer}"), inner_w),
            muted(),
        )));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_work_chains_card(
    frame: &mut Frame,
    app: &mut App,
    rows: &[WorkRow],
    area: Rect,
) {
    let focused =
        app.overview_focus == OverviewFocus::WorkChains && matches!(app.overlay, Overlay::None);
    let pulse = app.scoped_pulse();
    let wc = app.filtered_work_counts();
    let we = &app.snapshot.eta.work;

    let active_pool = wc.active_pool();
    let title_str = if active_pool == 0 {
        " 工作推进 (推进 0 项 · 空闲) ".to_string()
    } else {
        let mut tparts = Vec::new();
        if app.repo_scope.is_none() {
            if we.write_chains > 0 {
                tparts.push(format!("{} 条活跃链", we.write_chains));
            }
            if !we.dev_wall_range.is_empty() {
                tparts.push(format!("剩余 {}", we.dev_wall_range));
            }
            if let Some(ref cl) = we.earliest_finish_p50_clock {
                tparts.push(format!("活跃链预计 {cl}"));
            }
        }
        let mut title = format!(" 工作推进 {active_pool} 项");
        for part in tparts {
            if display_width(&title) + display_width(&part) + 4
                <= area.width.saturating_sub(2) as usize
            {
                title.push_str(&format!(" · {part}"));
            }
        }
        title.push(' ');
        title
    };
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;

    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );

    let has_footnote = pulse.work_timed > 0 || pulse.work_deferred > 0;
    let foot_h = usize::from(has_footnote && inner_h >= 2);
    let list_h = inner_h.saturating_sub(foot_h + 1);

    if rows.is_empty() {
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width > 0 && inner.height > 0 {
            let mut lines = vec![Line::from(Span::styled(
                truncate(
                    &format!(
                        " 当前无推进中工作链（共完成 {} 项，按 2 查看工作表）",
                        wc.done_total
                    ),
                    inner_w,
                ),
                muted(),
            ))];
            if has_footnote && inner_h >= 2 {
                lines.push(build_timed_deferred_footnote(app, inner_w));
            }
            frame.render_widget(Paragraph::new(lines), inner);
        }
        return;
    }

    if app.overview_work_sel >= rows.len() {
        app.overview_work_sel = rows.len().saturating_sub(1);
    }
    let sel = app.overview_work_sel;
    if sel < app.overview_work_scroll {
        app.overview_work_scroll = sel;
    } else if list_h > 0 && sel >= app.overview_work_scroll + list_h {
        app.overview_work_scroll = sel + 1 - list_h;
    }
    let max_scroll = rows.len().saturating_sub(list_h);
    if app.overview_work_scroll > max_scroll {
        app.overview_work_scroll = max_scroll;
    }
    if rows.len() > list_h && list_h > 0 {
        let first = app.overview_work_scroll + 1;
        let last = (app.overview_work_scroll + list_h).min(rows.len());
        block = block.title_bottom(Line::from(Span::styled(
            format!(" {first}-{last}/{} ", rows.len()),
            muted(),
        )));
    }

    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let (cols, _) = WorkColWidths::compute(app, rows, inner_w).for_group(app, rows);
    let mut lines = vec![cols.header()];
    for (idx, row) in rows
        .iter()
        .enumerate()
        .skip(app.overview_work_scroll)
        .take(list_h)
    {
        lines.push(render_work_item_wide(app, row, focused && idx == sel, cols));
    }

    if foot_h > 0 {
        while lines.len() < list_h + 1 {
            lines.push(Line::raw(""));
        }
        lines.push(build_timed_deferred_footnote(app, inner_w));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn build_timed_deferred_footnote(app: &App, inner_w: usize) -> Line<'static> {
    let pulse = app.scoped_pulse();
    let we = &app.snapshot.eta.work;
    let unscoped = app.repo_scope.is_none();
    let mut parts = Vec::new();
    if pulse.work_timed > 0 {
        match we.earliest_date_wait_clock.as_deref().filter(|_| unscoped) {
            Some(c) => parts.push(format!("定时等待 {} 项（最早 {c}）", pulse.work_timed)),
            None => parts.push(format!("定时等待 {} 项", pulse.work_timed)),
        }
    }
    if pulse.work_deferred > 0 {
        match we.earliest_deferred_clock.as_deref().filter(|_| unscoped) {
            Some(c) => parts.push(format!("暂缓 {} 项（最早 {c}）", pulse.work_deferred)),
            None => parts.push(format!("暂缓 {} 项", pulse.work_deferred)),
        }
    }
    let txt = format!(" 另有 {}（不入 ETA）→ 按 2 详", parts.join(" · "));
    Line::from(Span::styled(truncate(&txt, inner_w), muted()))
}

fn stats_summary(app: &App, width: usize) -> Line<'static> {
    let mut label = "代码量".to_string();
    let mut style = muted();
    if let Some(tl) = app
        .snapshot
        .line_stats
        .as_ref()
        .and_then(|ls| ls.total_lines.as_ref())
    {
        let mut over = tl
            .by_repo
            .iter()
            .filter_map(|r| {
                let limit = r.size_budget?.limit();
                let extra = r.gate_code().saturating_sub(limit);
                (extra > 0)
                    .then(|| format!("{} +{}", App::repo_lane_key(&r.repo), format_lines_k(extra)))
            })
            .peekable();
        if over.peek().is_some() {
            style = bold_primary().fg(STATUS_PENDING);
            label = format!("超体检线 {}", over.collect::<Vec<_>>().join(" · "));
        } else {
            label.push_str(&format!(
                " {} 行",
                format_lines_k(tl.prod_code.unwrap_or(tl.counts.code))
            ));
        }
    } else if app.lines_refreshing {
        label.push_str(" 统计中");
    } else if app.line_stats_error.is_some() {
        label.push_str(" 读取失败");
    } else {
        label.push_str(" 未加载");
    }
    let hint = "  i 详情";
    Line::from(vec![
        Span::styled(
            truncate(&label, width.saturating_sub(display_width(hint))),
            style,
        ),
        Span::styled(hint, muted()),
    ])
}

fn render_resources(frame: &mut Frame, app: &App, area: Rect, wide: bool) {
    let quota_summary = app.snapshot.quota_alert_summary(&app.revealed_accounts);
    let (title, style) = match quota_summary.tier {
        QuotaAlertTier::AuthFailed => (
            " 资源健康 · 认证失效 ",
            bold_primary().fg(STATUS_FAILED),
        ),
        QuotaAlertTier::LowOrDepleting => (
            " 资源健康 · 额度预警 ",
            bold_primary().fg(STATUS_PENDING),
        ),
        QuotaAlertTier::Stale => (" 资源健康 · 额度·旧 ", muted()),
        QuotaAlertTier::None => (" 资源健康 ", bold_primary()),
    };
    let inner = if wide {
        let block = rounded_block(Line::styled(title, style), false);
        let inner = block.inner(area);
        frame.render_widget(block, area);
        inner
    } else {
        area
    };
    let w = inner.width as usize;
    let h = inner.height as usize;
    if w == 0 || h == 0 {
        return;
    }
    let mut lines = Vec::new();
    if !wide && h >= 8 {
        lines.push(Line::styled(title, style));
    }
    let disk = app
        .snapshot
        .disk_health
        .as_ref()
        .and_then(format_overview_disk_line);
    let now = current_utc_epoch();
    if !wide && h < 8 {
        let agy = &app.snapshot.agy_accounts;
        let mut header = title.to_string();
        let del = if agy.auto_switch.enabled {
            "auto 负载均衡".into()
        } else if let Some(id) = &agy.active {
            let name = if app.is_account_revealed(id) {
                id.clone()
            } else {
                mask_account_name(id)
            };
            format!("固定 {name}")
        } else {
            "未设".into()
        };
        if !agy.accounts.is_empty() {
            header.push_str(&format!(
                "· 委派: {del} · 主控: {}",
                agy.host_login_summary_for(&app.revealed_accounts)
            ));
        }
        if let Some(acct) = agy
            .accounts
            .iter()
            .find(|a| a.active)
            .or_else(|| agy.accounts.first())
        {
            if let Some(q) = &acct.quota {
                if q.is_auth_failed() {
                    header.push_str(" 登录已失效");
                } else if q.identity_mismatch {
                    header.push_str(" 身份不符，未更新");
                } else if q.ok {
                    for entry in q.entries.iter().take(2) {
                        let window = if entry.window == "fiveHour" {
                            "5h"
                        } else {
                            "本周"
                        };
                        header.push_str(&format!(
                            " {window} {}%",
                            (entry.remaining_pct_x100 + 50) / 100
                        ));
                    }
                }
            }
        } else {
            header.push_str("· 未配置 agy 账号");
        }
        lines.push(Line::styled(truncate(&header, w), style));
        let mut parts = Vec::new();
        if let Some(gpu) = &app.gpu {
            if let Some(txt) = crate::tui::gpu::format_gpu_capsule_candidates(gpu).first() {
                parts.push(truncate(txt, 32));
            }
        }
        if let Some(colab) = &app.colab {
            parts.push(crate::tui::colab::format_colab_capsule(colab).1);
        }
        if !parts.is_empty() {
            lines.push(Line::styled(
                truncate(&format!(" {}", parts.join(" · ")), w),
                primary(),
            ));
        }
        let mut accounts = String::new();
        for acct in &agy.accounts {
            let name = acct.display_name(app.is_account_revealed(&acct.id));
            let n = agy.running_count_for(&acct.id);
            let chip = if agy.is_host_login(&acct.id) {
                format!(" {name} [主控]")
            } else if agy.is_pending_host_login(&acct.id) {
                format!(" {name} [待切主控]")
            } else if !agy.auto_switch.enabled {
                continue;
            } else if n > 0 {
                format!(" ● {name} (池内·{n}进程)")
            } else {
                format!(" · {name} (池内)")
            };
            if display_width(&accounts) + display_width(&chip) > w {
                lines.push(Line::styled(std::mem::take(&mut accounts), muted()));
            }
            accounts.push_str(&chip);
        }
        if !accounts.is_empty() {
            lines.push(Line::styled(truncate(&accounts, w), muted()));
        }
    } else {
        let mut compute = Vec::new();
        if let Some(gpu) = &app.gpu {
            let gpu_title = if gpu.is_managed_table() {
                "GPU 节点表 (V) "
            } else {
                "GPU 算力 "
            };
            let mut gpu_lines = build_gpu_detail_lines(app, gpu, w, now);
            if let Some(head) = gpu_lines.first_mut() {
                *head = Line::from(vec![
                    Span::styled(gpu_title, bold_primary()),
                    Span::styled(
                        truncate(
                            &head.to_string(),
                            w.saturating_sub(display_width(gpu_title)),
                        ),
                        muted(),
                    ),
                ]);
            }
            compute.extend(gpu_lines.into_iter().take(4));
        }
        if let Some(colab) = &app.colab {
            let status = if colab.idle_alert.is_some() {
                "空转告警"
            } else if colab.active_assignments > 0 {
                "运行中"
            } else {
                "空闲"
            };
            let prefix = format!("Colab 算力 · {status}  ");
            let mut colab_lines = build_colab_detail_lines(app, colab, w, now);
            if let Some(head) = colab_lines.first_mut() {
                *head = if colab.is_multi_account() {
                    let (_, summary) = crate::tui::colab::format_colab_capsule(colab);
                    Line::styled(truncate(&summary, w), bold_primary())
                } else {
                    Line::from(vec![
                        Span::styled(prefix.clone(), bold_primary()),
                        Span::styled(
                            truncate(&head.to_string(), w.saturating_sub(display_width(&prefix))),
                            muted(),
                        ),
                    ])
                };
            }
            compute.extend(
                colab_lines
                    .into_iter()
                    .take(if colab.active_assignments > 0 { 4 } else { 1 }),
            );
        }
        let avail = h.saturating_sub(lines.len() + 1 + usize::from(disk.is_some()));
        let quota = quota_lines(app, w, avail.saturating_sub(compute.len()));
        let quota_h = avail
            .saturating_sub(compute.len())
            .max(if wide { 6 } else { 1 })
            .min(avail);
        lines.extend(quota.into_iter().take(quota_h));
        lines.extend(compute);
    }
    let tail = usize::from(disk.is_some()) + 1;
    lines.truncate(h.saturating_sub(tail).max(1));
    if let Some((txt, color)) = disk {
        lines.push(Line::styled(truncate(&txt, w), Style::default().fg(color)));
    }
    if lines.len() < h {
        lines.resize(h - 1, Line::default());
        lines.push(stats_summary(app, w));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn quota_lines(app: &App, inner_w: usize, inner_h: usize) -> Vec<Line<'static>> {
    let agy = &app.snapshot.agy_accounts;
    let an = &app.snapshot.analytics;
    let total_24h: u64 = an.hourly_24h_total.iter().sum();
    let total_7d = an.by_purpose.total();
    let upd = if app.quota_refreshing {
        "刷新中…".to_string()
    } else if let Some(age) = agy.quota_age_seconds {
        format_quota_updated(age)
    } else {
        "未同步".to_string()
    };
    let is_auto_mode = agy.auto_switch.enabled;
    let host_lbl = agy.host_login_summary_for(&app.revealed_accounts);
    let del_lbl = if is_auto_mode {
        "auto 负载均衡".to_string()
    } else if let Some(active) = agy.active.as_deref().filter(|s| !s.is_empty()) {
        let disp = if app.is_account_revealed(active) {
            active.to_string()
        } else {
            mask_account_name(active)
        };
        format!("固定 {disp}")
    } else {
        "未设".to_string()
    };
    let title_str = if !agy.accounts.is_empty() {
        let full = format!(
            " 额度 · 委派: {del_lbl} · 主控: {host_lbl} (24h {} · 7d {} · {upd}) ",
            format_tokens_short(total_24h),
            format_tokens_short(total_7d)
        );
        if display_width(&full) <= inner_w {
            full
        } else {
            let mid = format!(" 额度 · 委派: {del_lbl} · 主控: {host_lbl} ({upd}) ");
            if display_width(&mid) <= inner_w {
                mid
            } else {
                format!(" 额度 · 委派: {del_lbl} · 主控: {host_lbl} ")
            }
        }
    } else {
        format!(
            " 额度与消耗 (近24h {} · 近7d {} · {upd}) ",
            format_tokens_short(total_24h),
            format_tokens_short(total_7d)
        )
    };
    let mut lines = vec![Line::styled(truncate(&title_str, inner_w), primary())];
    let quota_summary = app.snapshot.quota_alert_summary(&app.revealed_accounts);
    if let Some(first_reason) = quota_summary.reasons.first() {
        let (prefix, rstyle) = match quota_summary.tier {
            QuotaAlertTier::AuthFailed => (
                " ⚠ 认证异常：",
                Style::default()
                    .fg(STATUS_FAILED)
                    .add_modifier(Modifier::BOLD),
            ),
            QuotaAlertTier::LowOrDepleting => (
                " ⚠ 额度预警：",
                Style::default()
                    .fg(STATUS_PENDING)
                    .add_modifier(Modifier::BOLD),
            ),
            QuotaAlertTier::Stale => (" · 缓存陈旧：", muted()),
            QuotaAlertTier::None => ("", muted()),
        };
        if !prefix.is_empty() {
            let extra = if quota_summary.reasons.len() > 1 {
                format!(" 等{}项", quota_summary.reasons.len())
            } else {
                String::new()
            };
            lines.push(Line::styled(
                truncate(&format!("{prefix}{first_reason}{extra}"), inner_w),
                rstyle,
            ));
        }
    }
    if agy.accounts.is_empty() {
        lines.push(Line::from(Span::styled(
            truncate(
                &format!(
                    " 本地账本：近24h {} · 近7d {}",
                    format_tokens_short(total_24h),
                    format_tokens_short(total_7d)
                ),
                inner_w,
            ),
            primary(),
        )));
        lines.push(Line::from(Span::styled(
            truncate(" 未配置 agy 账号 · 运行 rway agy account add 接入额度监控", inner_w),
            muted(),
        )));
    } else {
        let mut sorted: Vec<&AgyAccountItem> = agy.accounts.iter().collect();
        if is_auto_mode {
            let quota_score = |a: &AgyAccountItem| -> (i64, i64) {
                let Some(q) = a.quota.as_ref().filter(|q| q.ok && !q.identity_mismatch) else {
                    return (-1, -1);
                };
                let fh = q
                    .entries
                    .iter()
                    .find(|e| {
                        e.window == "fiveHour" && e.pool.to_ascii_lowercase().contains("gemini")
                    })
                    .or_else(|| q.entries.iter().find(|e| e.window == "fiveHour"))
                    .map(|e| e.remaining_pct_x100 as i64)
                    .unwrap_or(-1);
                let wk = q
                    .entries
                    .iter()
                    .find(|e| {
                        e.window != "fiveHour" && e.pool.to_ascii_lowercase().contains("gemini")
                    })
                    .or_else(|| q.entries.iter().find(|e| e.window != "fiveHour"))
                    .map(|e| e.remaining_pct_x100 as i64)
                    .unwrap_or(-1);
                (fh, wk)
            };
            sorted.sort_by(|a, b| {
                a.is_auth_failed()
                    .cmp(&b.is_auth_failed())
                    .then_with(|| {
                        agy.running_count_for(&b.id)
                            .cmp(&agy.running_count_for(&a.id))
                    })
                    .then_with(|| quota_score(b).cmp(&quota_score(a)))
                    .then_with(|| a.id.cmp(&b.id))
            });
        } else {
            sorted.sort_by(|a, b| b.active.cmp(&a.active).then_with(|| a.id.cmp(&b.id)));
        }
        // Overview quota card expands only the primary account (most active / highest quota in auto mode,
        // or the fixed delegation slot in fixed mode); other accounts fold into 1 compact line
        // (`同池: ...` in auto mode, `其余: ...` in fixed mode), keeping full multi-account gauges on `3 额度`.
        if let Some(&acct) = sorted.first() {
            let acct_procs = agy.running_count_for(&acct.id);
            let role = if is_auto_mode {
                if acct_procs > 0 {
                    format!("池内·{acct_procs}进程")
                } else {
                    "池内".to_string()
                }
            } else if acct.active {
                if agy.running_agy.is_empty() {
                    "固定".to_string()
                } else {
                    format!("固定·{}进程", agy.running_agy.len())
                }
            } else {
                "闲置".to_string()
            };
            let prefix = if is_auto_mode {
                if acct_procs > 0 { "●" } else { "·" }
            } else if acct.active {
                "★"
            } else {
                "·"
            };
            let name = acct.display_name(app.is_account_revealed(&acct.id));
            let is_host = agy.is_host_login(&acct.id);
            let is_pending_host = agy.is_pending_host_login(&acct.id);
            let u24: u64 = acct.usage.hourly_24h.iter().sum();
            let spark = inline_spark_text(&acct.usage.hourly_24h, 10);
            let head_style = if (is_auto_mode && acct_procs > 0) || (!is_auto_mode && acct.active) {
                Style::default()
                    .fg(STATUS_RUNNING)
                    .add_modifier(Modifier::BOLD)
            } else {
                bold_primary()
            };
            if let Some((badge, badge_fg)) = if is_host {
                Some(("[主控]", STATUS_QUEUED))
            } else if is_pending_host {
                Some(("[待切主控]", STATUS_PENDING))
            } else {
                None
            } {
                let left = format!("{prefix} {name} ");
                let right = format!(
                    " ({role})  24h {}  {spark}  近1h {}",
                    format_tokens_short(u24),
                    format_tokens_short(acct.usage.one_hour.total)
                );
                let left_w = display_width(&left);
                let badge_w = display_width(badge);
                let mut head_spans = vec![Span::styled(truncate(&left, inner_w), head_style)];
                if left_w + badge_w <= inner_w {
                    head_spans.push(Span::styled(
                        badge,
                        Style::default()
                            .fg(badge_fg)
                            .add_modifier(Modifier::BOLD),
                    ));
                    let rem = inner_w.saturating_sub(left_w + badge_w);
                    if rem > 0 {
                        head_spans.push(Span::styled(truncate(&right, rem), head_style));
                    }
                }
                lines.push(Line::from(head_spans));
            } else {
                let head = format!(
                    "{prefix} {name} ({role})  24h {}  {spark}  近1h {}",
                    format_tokens_short(u24),
                    format_tokens_short(acct.usage.one_hour.total)
                );
                lines.push(Line::from(Span::styled(truncate(&head, inner_w), head_style)));
            }

            if let Some(q) = &acct.quota {
                if q.is_auth_failed() {
                    lines.push(Line::from(Span::styled(
                        truncate(
                            &format!("  ⚠ 登录已失效 · 运行 rway agy login {}", acct.id),
                            inner_w,
                        ),
                        Style::default()
                            .fg(STATUS_FAILED)
                            .add_modifier(Modifier::BOLD),
                    )));
                } else if q.identity_mismatch {
                    lines.push(Line::from(Span::styled(
                        truncate("  ⚠ 身份不符，未更新（按 3 核对）", inner_w),
                        Style::default()
                            .fg(STATUS_FAILED)
                            .add_modifier(Modifier::BOLD),
                    )));
                } else if q.ok && !q.entries.is_empty() {
                    let bar_w = if inner_w >= 68 {
                        14
                    } else if inner_w >= 50 {
                        10
                    } else {
                        7
                    };
                    for entry in q.entries.iter().take(3) {
                        let pname = short_pool_name(&entry.pool);
                        let wname = if entry.window == "fiveHour" { "5h" } else { "本周" };
                        let lbl = pad_right(&truncate(&format!("  {pname} {wname}"), 14), 15);
                        let pct = (entry.remaining_pct_x100 + 50) / 100;
                        let reset = format_reset_countdown_zh(entry.reset_in_seconds);
                        let warn_txt = find_entry_depletion_note(acct, entry);
                        let mut spans = vec![Span::styled(lbl, muted())];
                        spans.extend(render_quota_bar_spans(
                            (entry.remaining_pct_x100 as f64 / 10000.0).clamp(0.0, 1.0),
                            bar_w,
                            quota_bar_color(entry.remaining_pct_x100),
                        ));
                        let used_left = 15 + bar_w;
                        let right = if !warn_txt.is_empty() {
                            format!(" {pct:>3}%{warn_txt}")
                        } else {
                            let full = format!(" {pct:>3}% · {reset}");
                            if display_width(&full) <= inner_w.saturating_sub(used_left) {
                                full
                            } else {
                                format!(" {pct:>3}%")
                            }
                        };
                        let style = if warn_txt.contains('⚠') {
                            Style::default()
                                .fg(STATUS_PENDING)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            muted()
                        };
                        spans.push(Span::styled(
                            truncate(&right, inner_w.saturating_sub(used_left)),
                            style,
                        ));
                        lines.push(Line::from(spans));
                    }
                } else {
                    lines.push(Line::from(Span::styled("  额度未刷新（按 Q 刷新）", muted())));
                }
            } else {
                lines.push(Line::from(Span::styled("  额度未刷新（按 Q 刷新）", muted())));
            }
        }
        if sorted.len() > 1 {
            lines.push(build_backup_accounts_compact_line(app, &sorted[1..], inner_w));
        }
        // Surface pulse-computed auth_failed / colab_auth_failed alerts right inside the Overview
        // quota card so expired backups or Colab logins stay visible even when backups are folded.
        let primary_already_shown = sorted.first().is_some_and(|a| a.is_auth_failed())
            && sorted.iter().filter(|a| a.is_auth_failed()).count() == 1;
        for alert in app
            .snapshot
            .effective_alerts()
            .into_iter()
            .filter(|a| matches!(a.kind.as_str(), "auth_failed" | "colab_auth_failed"))
        {
            if alert.kind == "auth_failed" && primary_already_shown {
                continue;
            }
            lines.push(Line::from(Span::styled(
                truncate(&format!("⚠ [{}] {}", alert.label, alert.message), inner_w),
                Style::default()
                    .fg(STATUS_FAILED)
                    .add_modifier(Modifier::BOLD),
            )));
        }
    }

    // Compact 7d purpose + 7d efficiency summary at bottom of card ④
    let bp = &an.by_purpose;
    let tot = bp.total().max(1);
    let p_line = format!(
        "7d 用途: 写 {}({}%) · 审 {}({}%) · 返 {}({}%) · 读 {}({}%)",
        format_tokens_short(bp.write),
        bp.write * 100 / tot,
        format_tokens_short(bp.review),
        bp.review * 100 / tot,
        format_tokens_short(bp.rework),
        bp.rework * 100 / tot,
        format_tokens_short(bp.read_only),
        bp.read_only * 100 / tot,
    );
    let (merged_7d, median_s, pass_pct) = summarize_7d_trend(&an.daily_7d);
    let t_line = format!(
        "7d 走势: 合入 {merged_7d} 单 · 派发→合入中位 {} · 一轮通过率 {} → 按 3 详",
        median_s
            .map(|s| format_duration(Some(s)))
            .unwrap_or_else(|| "-".to_string()),
        pass_pct
            .map(|p| format!("{p}%"))
            .unwrap_or_else(|| "-".to_string()),
    );
    if lines.len() + 3 <= inner_h {
        lines.push(Line::from(Span::styled("─".repeat(inner_w), muted())));
        lines.push(Line::from(Span::styled(truncate(&p_line, inner_w), muted())));
        lines.push(Line::from(Span::styled(truncate(&t_line, inner_w), muted())));
    } else if lines.len() + 2 <= inner_h {
        lines.push(Line::from(Span::styled(truncate(&p_line, inner_w), muted())));
        lines.push(Line::from(Span::styled(truncate(&t_line, inner_w), muted())));
    }

    lines
}

fn build_backup_accounts_compact_line(
    app: &App,
    backups: &[&AgyAccountItem],
    inner_w: usize,
) -> Line<'static> {
    let agy = &app.snapshot.agy_accounts;
    let is_auto_mode = agy.auto_switch.enabled;
    let lead = if is_auto_mode { "同池: " } else { "其余: " };
    let mut spans: Vec<Span<'static>> = vec![Span::styled(lead, muted())];
    let mut used = display_width(lead);
    for (idx, acct) in backups.iter().enumerate() {
        if idx > 0 {
            if used + 3 >= inner_w {
                break;
            }
            spans.push(Span::styled(" · ", muted()));
            used += 3;
        }
        let disp = acct.display_name(app.is_account_revealed(&acct.id));
        let short_id = disp
            .trim_end_matches('…')
            .split([' ', '(', '@'])
            .next()
            .unwrap_or(&disp);
        let is_host = agy.is_host_login(&acct.id);
        let is_pending_host = agy.is_pending_host_login(&acct.id);
        let host_sfx = if is_host {
            " [主控]"
        } else if is_pending_host {
            " [待切主控]"
        } else {
            ""
        };
        let procs = agy.running_count_for(&acct.id);
        let proc_sfx = if is_auto_mode && procs > 0 {
            format!("·跑{procs}")
        } else {
            String::new()
        };
        let (chip, color) = if let Some(q) = &acct.quota {
            if q.is_auth_failed() {
                (format!("{}{host_sfx} ⚠掉登录", acct.id), STATUS_FAILED)
            } else if q.identity_mismatch {
                (format!("{short_id}{host_sfx} ⚠"), STATUS_PENDING)
            } else if q.ok && !q.entries.is_empty() {
                let entry = q
                    .entries
                    .iter()
                    .find(|e| {
                        e.window != "fiveHour" && e.pool.to_ascii_lowercase().contains("gemini")
                    })
                    .or_else(|| q.entries.iter().find(|e| e.window != "fiveHour"))
                    .or_else(|| q.entries.first())
                    .unwrap();
                let pct = (entry.remaining_pct_x100 + 50) / 100;
                (
                    format!("{short_id}{host_sfx} {pct}%{proc_sfx}"),
                    quota_bar_color(entry.remaining_pct_x100),
                )
            } else {
                (format!("{short_id}{host_sfx} --{proc_sfx}"), Color::DarkGray)
            }
        } else {
            (format!("{short_id}{host_sfx} --{proc_sfx}"), Color::DarkGray)
        };
        let rem = inner_w.saturating_sub(used);
        if rem < 3 {
            break;
        }
        let clipped = truncate(&chip, rem);
        used += display_width(&clipped);
        let style = if color == Color::DarkGray {
            muted()
        } else {
            Style::default().fg(color)
        };
        spans.push(Span::styled(clipped, style));
    }
    let hint = "  (按 3 详)";
    if used + display_width(hint) <= inner_w {
        spans.push(Span::styled(hint, muted()));
    }
    Line::from(spans)
}

/// Format a line count using thousands abbreviations (`542k`, `62.3k`, `1.2M`, `850`).
pub(crate) fn format_lines_k(n: u64) -> String {
    if n < 1_000 {
        return n.to_string();
    }
    if n >= 999_500 {
        let tenths = (n + 50_000) / 100_000;
        let whole = tenths / 10;
        let frac = tenths % 10;
        if frac == 0 {
            format!("{whole}M")
        } else {
            format!("{whole}.{frac}M")
        }
    } else if n >= 99_950 {
        let k = (n + 500) / 1_000;
        format!("{k}k")
    } else {
        let tenths = (n + 50) / 100;
        let whole = tenths / 10;
        let frac = tenths % 10;
        if frac == 0 {
            format!("{whole}k")
        } else {
            format!("{whole}.{frac}k")
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn build_compact_repo_line(
    label: Option<(&str, usize)>,
    counts: &TotalLineCounts,
    prod_code: Option<u64>,
    size_budget: Option<RepoSizeBudget>,
    inner_w: usize,
    indent: &str,
    prefix_mark: &str,
    highlighted: bool,
) -> Line<'static> {
    let display_code = prod_code.unwrap_or(counts.code);
    let head_part = match label {
        Some((name, repo_w)) => {
            let rname = pad_right(&truncate(name, 14), repo_w);
            format!("{indent}{prefix_mark}{rname}  {}", format_lines_k(display_code))
        }
        None => format!("{indent}{prefix_mark}现有 {}", format_lines_k(display_code)),
    };
    let tail_part = format!(
        " (测{} 文{})",
        format_lines_k(counts.test),
        format_lines_k(counts.docs),
    );
    // Optional inline remaining gate budget when under limit (exceeded repos get a dedicated yellow milestone line below).
    let gate_inline = match size_budget {
        Some(budget) if display_code <= budget.limit() => {
            let rem = budget.limit().saturating_sub(display_code);
            let style = if budget.prod_allowance > 0
                && rem.saturating_mul(5) <= budget.prod_allowance
            {
                Style::default().fg(STATUS_PENDING)
            } else {
                Style::default().fg(STATUS_RUNNING)
            };
            Some((format!(" · 剩{}", format_lines_k(rem)), style))
        }
        _ => None,
    };

    let head_style = if highlighted {
        Style::default()
            .fg(STATUS_QUEUED)
            .add_modifier(Modifier::BOLD)
    } else {
        bold_primary()
    };
    let head_w = display_width(&head_part);
    let tail_w = display_width(&tail_part);
    let mut spans = vec![Span::styled(truncate(&head_part, inner_w), head_style)];
    let used = head_w.min(inner_w);
    if used < inner_w {
        let gate_w = gate_inline
            .as_ref()
            .map(|(t, _)| display_width(t))
            .unwrap_or(0);
        if used + tail_w + gate_w <= inner_w {
            spans.push(Span::styled(tail_part, muted()));
            if let Some((gt, gs)) = gate_inline {
                spans.push(Span::styled(gt, gs));
            }
        } else if let Some((gt, gs)) = gate_inline {
            let avail_tail = inner_w.saturating_sub(used + gate_w);
            if avail_tail >= 6 {
                spans.push(Span::styled(truncate(&tail_part, avail_tail), muted()));
            }
            let cur_w: usize = spans.iter().map(|s| display_width(&s.content)).sum();
            let rem_gate = inner_w.saturating_sub(cur_w);
            if rem_gate >= 3 {
                spans.push(Span::styled(truncate(&gt, rem_gate), gs));
            }
        } else if used + tail_w <= inner_w {
            spans.push(Span::styled(tail_part, muted()));
        } else {
            let rem_w = inner_w - used;
            if rem_w >= 4 {
                spans.push(Span::styled(truncate(&tail_part, rem_w), muted()));
            }
        }
    }
    Line::from(spans)
}

fn build_size_gate_line(
    code: u64,
    size_budget: Option<RepoSizeBudget>,
    inner_w: usize,
    indent: &str,
) -> Option<Line<'static>> {
    let budget = size_budget?;
    let limit = budget.limit();
    if code <= limit {
        return None;
    }
    // Reached checkup milestone: delta = current prod code - baseline.
    let delta = code.saturating_sub(budget.prod_baseline);
    let full = format!(
        "{indent}  · 距基线 +{}（达体检线 {}）· 体检或 lines baseline",
        format_lines_k(delta),
        format_lines_k(limit),
    );
    let text = if display_width(&full) <= inner_w {
        full
    } else {
        let compact = format!("{indent}  · 达体检线 +{}", format_lines_k(delta));
        truncate(&compact, inner_w)
    };
    Some(Line::from(Span::styled(
        text,
        Style::default()
            .fg(STATUS_PENDING)
            .add_modifier(Modifier::BOLD),
    )))
}

fn build_monolith_summary_line(
    tl: &TotalLinesSnapshot,
    inner_w: usize,
    indent: &str,
) -> Option<Line<'static>> {
    let total_monoliths: u64 = tl.by_repo.iter().map(|r| r.over_2500_count).sum();
    if total_monoliths == 0 {
        return None;
    }
    let biggest = tl
        .by_repo
        .iter()
        .filter_map(|r| r.top_monolith.as_ref())
        .max_by(|a, b| a.prod_lines.cmp(&b.prod_lines).then_with(|| b.path.cmp(&a.path)));
    let text = match biggest {
        Some(m) => {
            let basename = m.path.rsplit('/').next().unwrap_or(&m.path);
            format!(
                "{indent}· 巨石 {total_monoliths}（最大 {basename} {}）",
                format_lines_k(m.prod_lines)
            )
        }
        None => format!("{indent}· 巨石 {total_monoliths}"),
    };
    Some(Line::from(Span::styled(truncate(&text, inner_w), muted())))
}

fn build_change_footer_line(ls: &LineStatsSnapshot, inner_w: usize, indent: &str) -> Line<'static> {
    const MINUS: char = '\u{2212}';
    let net_7d = (ls.win_7d.total.added as i128) - (ls.win_7d.total.deleted as i128);
    let avg_abs = ((net_7d.abs() + 3) / 7) as u64;
    let avg_str = if avg_abs == 0 {
        "0".to_string()
    } else if net_7d > 0 {
        format!("+{}", format_lines_k(avg_abs))
    } else {
        format!("{MINUS}{}", format_lines_k(avg_abs))
    };
    let mut text = format!("{indent}改动  近 7 天日均 {avg_str}");
    if let Some(pct) = ls.win_7d.delegated_share_pct {
        text.push_str(&format!(" · 委派 {pct}%"));
    }
    if let Some(lpm) = ls.win_7d.lines_per_million_tokens {
        text.push_str(&format!(" · {} 行/M tok", format_lines_k(lpm)));
    }
    Line::from(Span::styled(truncate(&text, inner_w), muted()))
}

fn build_line_stats_lines(
    ls: &LineStatsSnapshot,
    inner_w: usize,
    indent: &str,
    active_scope: Option<&str>,
) -> Vec<Line<'static>> {
    let mut lines: Vec<Line<'static>> = Vec::with_capacity(12);
    match ls.total_lines.as_ref() {
        Some(tl) if !tl.by_repo.is_empty() => {
            let shown = &tl.by_repo;
            let has_highlight = active_scope
                .is_some_and(|sc| shown.iter().any(|r| App::repo_lane_key(&r.repo) == sc));
            let repo_w = shown
                .iter()
                .map(|r| display_width(&r.repo).min(14))
                .max()
                .unwrap_or(4);
            for r in shown {
                let is_active = active_scope.is_some_and(|sc| App::repo_lane_key(&r.repo) == sc);
                let prefix_mark = if is_active {
                    "▸ "
                } else if has_highlight {
                    "  "
                } else {
                    ""
                };
                lines.push(build_compact_repo_line(
                    Some((&r.repo, repo_w)),
                    &r.counts,
                    r.prod_code,
                    r.size_budget,
                    inner_w,
                    indent,
                    prefix_mark,
                    is_active,
                ));
                if let Some(alert_line) = build_size_gate_line(
                    r.gate_code(),
                    r.size_budget,
                    inner_w,
                    indent,
                ) {
                    lines.push(alert_line);
                }
            }
            if let Some(mono_line) = build_monolith_summary_line(tl, inner_w, indent) {
                lines.push(mono_line);
            }
        }
        Some(tl) if tl.counts.total > 0 => {
            lines.push(build_compact_repo_line(
                None,
                &tl.counts,
                tl.prod_code,
                None,
                inner_w,
                indent,
                "",
                false,
            ));
        }
        _ => {
            lines.push(Line::from(Span::styled(
                truncate(&format!("{indent}暂无仓库代码量统计"), inner_w),
                muted(),
            )));
        }
    }
    lines.push(build_change_footer_line(ls, inner_w, indent));
    lines
}

pub(super) fn render_line_stats_card(frame: &mut Frame, app: &mut App, area: Rect) {
    frame.render_widget(ratatui::widgets::Clear, area);
    let title_str = if app.lines_refreshing {
        " 代码量 (统计中…) ".to_string()
    } else if let Some(ref ls) = app.snapshot.line_stats {
        if ls.errors.is_empty() {
            " 代码量 ".to_string()
        } else {
            format!(" 代码量 ({} 仓读取失败) ", ls.errors.len())
        }
    } else {
        " 代码量 ".to_string()
    };
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let block = rounded_block(
        Line::styled(truncate(&title_str, inner_w), bold_primary()),
        true,
    )
    .title_bottom(Line::styled(" jk 滚动 · i/Esc 返回 ", muted()));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let lines = if let Some(ref ls) = app.snapshot.line_stats {
        build_line_stats_lines(ls, inner_w, "", app.repo_scope.as_deref())
    } else if let Some(ref err) = app.line_stats_error {
        vec![Line::from(Span::styled(
            truncate(&format!(" 统计失败：{err}"), inner_w),
            Style::default().fg(STATUS_FAILED),
        ))]
    } else if app.lines_refreshing {
        vec![Line::from(Span::styled(" 统计各仓库默认分支代码量中…", muted()))]
    } else {
        vec![Line::from(Span::styled(" 未加载（按 Q 刷新）", muted()))]
    };

    let Overlay::LineStats { scroll } = &mut app.overlay else {
        return;
    };
    *scroll = (*scroll).min(lines.len().saturating_sub(inner_h));
    let visible: Vec<Line> = lines.into_iter().skip(*scroll).take(inner_h).collect();
    frame.render_widget(Paragraph::new(visible), inner);
}

fn find_entry_depletion_note(acct: &AgyAccountItem, entry: &QuotaPoolEntry) -> String {
    let Some(est) = &acct.quota_estimate else {
        return String::new();
    };
    let mut matched: Option<&QuotaWindowEstimate> = None;
    for pe in &est.pools {
        if pe.pool == entry.pool {
            matched = if entry.window == "fiveHour" {
                pe.five_hour.as_ref()
            } else {
                pe.weekly.as_ref()
            };
        }
    }
    if matched.is_none() {
        let candidate = if entry.window == "fiveHour" {
            est.five_hour.as_ref()
        } else {
            est.weekly.as_ref()
        };
        if let Some(w) = candidate {
            if w.pool
                .as_deref()
                .is_none_or(|p| p.is_empty() || p == entry.pool)
            {
                matched = Some(w);
            }
        }
    }
    let Some(w) = matched else {
        return String::new();
    };
    match evaluate_window_outcome(acct, &entry.window, w) {
        Some(WindowEstimateOutcome::RunsOutIn {
            fast_m,
            mid_m,
            slow_m,
            reset_secs,
            alert: true,
        }) => {
            let compact = format_eta_compact(fast_m, mid_m, slow_m, reset_secs);
            if mid_m == 0 || compact == "即将用完" {
                "  ⚠ 即将用完".to_string()
            } else {
                let stripped = compact.strip_prefix('~').unwrap_or(&compact);
                format!("  ⚠ 约 {stripped} 用完")
            }
        }
        _ => String::new(),
    }
}

pub(crate) fn summarize_7d_trend(days: &[DailyTrendPoint]) -> (u64, Option<u64>, Option<u64>) {
    let merged: u64 = days.iter().map(|d| d.merged_count).sum();
    let total_chains: u64 = days.iter().map(|d| d.total_chains).sum();
    let first_pass: u64 = days.iter().map(|d| d.first_round_pass).sum();
    let pass_pct = (first_pass * 100 + total_chains / 2).checked_div(total_chains);
    let mut meds: Vec<u64> = days.iter().filter_map(|d| d.median_merge_secs).collect();
    meds.sort_unstable();
    let median = if meds.is_empty() {
        None
    } else {
        Some(meds[meds.len() / 2])
    };
    (merged, median, pass_pct)
}

fn render_recent_deliveries_card(
    frame: &mut Frame,
    app: &mut App,
    deliveries: &[RecentDeliveryItem],
    area: Rect,
) {
    let focused =
        app.overview_focus == OverviewFocus::Deliveries && matches!(app.overlay, Overlay::None);
    let pulse = app.scoped_pulse();
    let title_str = format!(
        " 最近交付 (今日合入 {} · 近7d {}) ",
        pulse.merged_today,
        deliveries.len()
    );
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;

    let mut block = rounded_block(
        Line::from(Span::styled(
            truncate(&title_str, inner_w.max(8)),
            if focused { bold_primary() } else { muted() },
        )),
        focused,
    );

    if deliveries.is_empty() {
        let inner = block.inner(area);
        frame.render_widget(block, area);
        if inner.width > 0 && inner.height > 0 {
            frame.render_widget(
                Paragraph::new(Line::from(Span::styled(" 近 7 天暂无已合入交付", muted()))),
                inner,
            );
        }
        return;
    }

    // 2 lines per delivery (header + one-line conclusion), scrollable over ALL 7-day deliveries.
    let items_per_view = (inner_h / 2).max(1);
    if app.overview_deliveries_sel >= deliveries.len() {
        app.overview_deliveries_sel = deliveries.len().saturating_sub(1);
    }
    let sel = app.overview_deliveries_sel;
    if sel < app.overview_deliveries_scroll {
        app.overview_deliveries_scroll = sel;
    } else if sel >= app.overview_deliveries_scroll + items_per_view {
        app.overview_deliveries_scroll = sel + 1 - items_per_view;
    }
    let max_scroll = deliveries.len().saturating_sub(items_per_view);
    if app.overview_deliveries_scroll > max_scroll {
        app.overview_deliveries_scroll = max_scroll;
    }

    let footer = if deliveries.len() > items_per_view {
        let first = app.overview_deliveries_scroll + 1;
        let last = (app.overview_deliveries_scroll + items_per_view).min(deliveries.len());
        format!(" {first}-{last}/{} · Enter 看结论 ", deliveries.len())
    } else {
        " Enter 看结论 ".to_string()
    };
    block = block.title_bottom(Line::from(Span::styled(footer, muted())));
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }

    let mut lines = Vec::with_capacity(inner_h);
    for (idx, d) in deliveries
        .iter()
        .enumerate()
        .skip(app.overview_deliveries_scroll)
        .take(items_per_view)
    {
        let is_sel = focused && idx == sel;
        let when_raw = format_iso_local_short(&d.applied_at, &app.snapshot.today_ymd)
            .unwrap_or_else(|| "-".to_string());
        // Today -> `HH:MM` (5 cols); earlier day -> `MM-DD` (5 cols), never `11-25…`.
        let when = when_raw.split_whitespace().next().unwrap_or("-").to_string();
        let wid = d
            .work_id
            .as_deref()
            .map(|w| format!(" [{w}]"))
            .unwrap_or_default();
        let chg = if d.changes_files > 0 {
            format!("{}f +{}/-{}", d.changes_files, d.added, d.deleted)
        } else {
            String::new()
        };
        let dur = format_duration(Some(d.elapsed_seconds.max(0) as u64));
        let right = if chg.is_empty() {
            format!("{dur} · {}轮", d.rounds.max(1))
        } else {
            format!("{chg} · {dur} · {}轮", d.rounds.max(1))
        };
        let right_w = display_width(&right);
        let short_repo = short_repo_display(std::path::Path::new(&d.repo), &d.repo);
        let left_prefix = format!(
            "{} {} ",
            pad_right(&when, 5),
            pad_right(&truncate(&short_repo, 10), 10)
        );
        let name_budget = inner_w.saturating_sub(2 + display_width(&left_prefix) + right_w + 2);
        let name_col = pad_right(&truncate(&format!("{}{wid}", d.name), name_budget), name_budget);
        let line1_txt = format!("{left_prefix}{name_col} {right}");
        lines.push(style_overview_row(&line1_txt, STATUS_RUNNING, is_sel, inner_w));

        if lines.len() < inner_h {
            let head_tag = if d.applied_head.is_empty() {
                String::new()
            } else {
                format!(
                    " (合入 {})",
                    d.applied_head.chars().take(7).collect::<String>()
                )
            };
            let conc_clean = clean_delivery_one_liner(&d.conclusion);
            let line2 = if conc_clean.is_empty() {
                format!(
                    "      └ 已合入 · {}f · +{}/-{}",
                    d.changes_files, d.added, d.deleted
                )
            } else {
                format!("      └ {conc_clean}{head_tag}")
            };
            lines.push(Line::from(Span::styled(truncate(&line2, inner_w), muted())));
        }
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn clean_delivery_one_liner(raw: &str) -> String {
    let mut fenced = false;
    for line in crate::history::extract_conclusion(raw).lines() {
        let line = line.trim();
        if line.starts_with("```") || line.starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced || line.starts_with('#') || line.starts_with('|') || line.starts_with('>') {
            continue;
        }
        let plain = line
            .trim_start_matches(['-', '*', '•', ' '])
            .replace("**", "")
            .replace('`', "");
        let text = plain.trim().trim_end_matches([':', '：']);
        // Drop ordered-list markers before looking for a sentence boundary in "1. …".
        let text = text
            .trim_start_matches(|c: char| c.is_ascii_digit())
            .strip_prefix(". ")
            .unwrap_or(text)
            .trim_start();
        let lower = text.to_ascii_lowercase();
        if !text.chars().any(char::is_alphabetic)
            || matches!(
                lower.as_str(),
                "结论"
                    | "核心结论"
                    | "总结"
                    | "summary"
                    | "conclusion"
                    | "摘要"
                    | "改动摘要"
                    | "改动摘要与证据"
                    | "验证"
                    | "证据"
                    | "---"
            )
            || [
                "running ",
                "checking ",
                "compiling ",
                "finished ",
                "test result:",
                "test ",
                "cargo ",
                "git ",
                "npm ",
                "pnpm ",
                "python3 ",
                "bash ",
                "./",
                "$ ",
                "正在",
                "我会",
                "我将",
                "接下来",
                "改动摘要与证据",
            ]
            .iter()
            .any(|p| lower.starts_with(p))
        {
            continue;
        }
        let end = text
            .char_indices()
            .find_map(|(i, c)| {
                (matches!(c, '。' | '！' | '？') || c == '.' && text[i..].starts_with(". "))
                    .then_some(i + c.len_utf8())
            })
            .unwrap_or(text.len());
        let sentence = text[..end].split("，正在").next().unwrap_or_default();
        if sentence.chars().any(char::is_alphabetic) {
            return sentence.to_string();
        }
    }
    String::new()
}

fn style_overview_row(text: &str, accent_color: Color, selected: bool, width: usize) -> Line<'static> {
    if selected {
        let rev = Style::default().add_modifier(Modifier::REVERSED);
        let clipped = truncate(text, width.saturating_sub(2));
        let pad = width.saturating_sub(2 + display_width(&clipped));
        Line::from(vec![
            Span::styled(
                "▎",
                Style::default()
                    .fg(accent_color)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(" ", rev),
            Span::styled(clipped, rev.add_modifier(Modifier::BOLD)),
            Span::styled(" ".repeat(pad), rev),
        ])
    } else {
        let clipped = truncate(&format!(" {text}"), width);
        let st = if accent_color == Color::DarkGray {
            muted()
        } else {
            primary()
        };
        Line::from(Span::styled(clipped, st))
    }
}

#[cfg(test)]
mod tests {
    use super::{
        build_change_footer_line, build_compact_repo_line, build_line_stats_lines,
        build_size_gate_line, find_entry_depletion_note, format_lines_k, STATUS_PENDING,
    };
    use crate::tui::model::*;

    #[test]
    fn find_entry_depletion_note_does_not_duplicate_imminent_wording() {
        let entry = QuotaPoolEntry {
            pool: "Gemini Models".to_string(),
            window: "fiveHour".to_string(),
            window_label: "5h".to_string(),
            remaining_pct_x100: 500,
            reset_at: String::new(),
            reset_in_seconds: Some(90),
        };
        let acct = AgyAccountItem {
            id: "slot-a".to_string(),
            email: String::new(),
            label: String::new(),
            active: true,
            added_at: String::new(),
            last_used_at: String::new(),
            last_synced_at: String::new(),
            token_expires_at: String::new(),
            file_count: 0,
            files: Vec::new(),
            source: String::new(),
            usage: AccountUsageStats::default(),
            quota: Some(AccountRealQuota {
                ok: true,
                entries: vec![entry.clone()],
                ..AccountRealQuota::default()
            }),
            quota_note: None,
            quota_estimate: Some(QuotaEstimate {
                five_hour: Some(QuotaWindowEstimate {
                    status: QuotaEtaStatus::Depletes,
                    alert: true,
                    fast_minutes: Some(1),
                    mid_minutes: Some(1),
                    slow_minutes: None,
                    reset_in_seconds: Some(90),
                    running_count: 1,
                    basis: "30m".to_string(),
                    pool: Some("Gemini Models".to_string()),
                    ..QuotaWindowEstimate::default()
                }),
                ..QuotaEstimate::default()
            }),
        };
        let note = find_entry_depletion_note(&acct, &entry);
        assert_eq!(note, "  ⚠ 即将用完");
    }

    #[test]
    fn format_lines_k_abbreviates_cleanly() {
        assert_eq!(format_lines_k(0), "0");
        assert_eq!(format_lines_k(850), "850");
        assert_eq!(format_lines_k(999), "999");
        assert_eq!(format_lines_k(1_000), "1k");
        assert_eq!(format_lines_k(1_250), "1.3k");
        assert_eq!(format_lines_k(60_000), "60k");
        assert_eq!(format_lines_k(62_345), "62.3k");
        assert_eq!(format_lines_k(99_949), "99.9k");
        assert_eq!(format_lines_k(99_950), "100k");
        assert_eq!(format_lines_k(542_400), "542k");
        assert_eq!(format_lines_k(542_710), "543k");
        assert_eq!(format_lines_k(999_499), "999k");
        assert_eq!(format_lines_k(999_500), "1M");
        assert_eq!(format_lines_k(1_250_000), "1.3M");
    }

    #[test]
    fn size_gate_boundary_exact_limit_and_negative_net_change() {
        let budget = RepoSizeBudget {
            prod_baseline: 50_000,
            prod_allowance: 5_000,
        };
        // Exact boundary (code == limit = 55,000): NOT exceeded, no alert line, inline remaining 0.
        assert!(build_size_gate_line(55_000, Some(budget), 64, "").is_none());
        let at_limit = build_compact_repo_line(
            Some(("api", 6)),
            &TotalLineCounts {
                code: 55_000,
                test: 2_000,
                docs: 500,
                total: 57_500,
            },
            None,
            Some(budget),
            64,
            "",
            "",
            false,
        );
        let at_limit_str: String = at_limit.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(at_limit_str.contains("剩0"), "{at_limit_str}");
        assert!(!at_limit_str.contains("需要整理"), "{at_limit_str}");

        // 1 line over limit (55,001 > 55,000): reached checkup milestone in yellow, delta = 55,001 - 50,000 = 5,001 -> 5k.
        let over = build_size_gate_line(55_001, Some(budget), 64, "").expect("milestone line");
        let over_str: String = over.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(over.spans[0].style.fg, Some(STATUS_PENDING));
        assert!(
            over_str.contains("· 距基线 +5k（达体检线 55k）· 体检或 lines baseline"),
            "{over_str}"
        );
        assert!(!over_str.contains("需要整理"), "{over_str}");

        // Narrow width falls back to `· 达体检线 +{delta}`
        let narrow_over = build_size_gate_line(55_001, Some(budget), 24, "").expect("narrow milestone");
        let narrow_str: String = narrow_over.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(narrow_str.contains("· 达体检线 +5k"), "{narrow_str}");
        assert!(!narrow_str.contains("需要整理"), "{narrow_str}");

        // Monolith summary line: N=0 emits nothing; N>0 emits single compact line with basename.
        let mut mono_ls = LineStatsSnapshot {
            total_lines: Some(TotalLinesSnapshot {
                counts: TotalLineCounts::default(),
                by_repo: vec![RepoTotalLines {
                    repo: "demo".into(),
                    counts: TotalLineCounts { code: 10_000, test: 500, docs: 100, total: 10_600 },
                    over_2500_count: 0,
                    ..RepoTotalLines::default()
                }],
                ..TotalLinesSnapshot::default()
            }),
            ..LineStatsSnapshot::default()
        };
        let no_mono = build_line_stats_lines(&mono_ls, 64, "", None);
        let no_mono_txt: String = no_mono
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!no_mono_txt.contains("巨石"), "{no_mono_txt}");

        let tl = mono_ls.total_lines.as_mut().unwrap();
        tl.by_repo[0].over_2500_count = 3;
        tl.by_repo[0].top_monolith = Some(MonolithFile {
            path: "crates/core/src/foo.rs".into(),
            prod_lines: 6_200,
        });
        let with_mono = build_line_stats_lines(&mono_ls, 64, "", None);
        let with_mono_txt: String = with_mono
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(with_mono_txt.contains("· 巨石 3（最大 foo.rs 6.2k）"), "{with_mono_txt}");

        // Unconfigured gate emits no redundant alert line.
        assert!(build_size_gate_line(10_000, None, 64, "").is_none());

        // Negative 7d net change displays U+2212 minus sign.
        let mut ls = LineStatsSnapshot::default();
        ls.win_7d.total = LineCountPair {
            added: 500,
            deleted: 1_900,
            churn: 2_400,
        };
        let footer = build_change_footer_line(&ls, 64, "");
        let footer_str: String = footer.spans.iter().map(|s| s.content.as_ref()).collect();
        assert!(footer_str.contains("改动  近 7 天日均 \u{2212}200"), "{footer_str}");
    }

    #[test]
    fn line_stats_highlights_active_scope_and_includes_all_repos() {
        let mut by_repo = Vec::new();
        for idx in 1..=8 {
            by_repo.push(RepoTotalLines {
                repo: format!("repo-{idx}"),
                counts: TotalLineCounts {
                    code: (9 - idx as u64) * 10_000,
                    test: 1_000,
                    docs: 500,
                    total: (9 - idx as u64) * 10_000 + 1_500,
                },
                ..RepoTotalLines::default()
            });
        }
        let ls = LineStatsSnapshot {
            total_lines: Some(TotalLinesSnapshot {
                counts: TotalLineCounts::default(),
                by_repo,
                ..TotalLinesSnapshot::default()
            }),
            ..LineStatsSnapshot::default()
        };

        // Expanded statistics include every repository.
        let unscoped = build_line_stats_lines(&ls, 64, "", None);
        let unscoped_txt: String = unscoped
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(unscoped_txt.contains("repo-1") && unscoped_txt.contains("repo-6"), "{unscoped_txt}");
        assert!(unscoped_txt.contains("repo-7"), "{unscoped_txt}");
        assert!(!unscoped_txt.contains("▸ "), "{unscoped_txt}");
        assert!(unscoped_txt.contains("repo-8"), "{unscoped_txt}");

        // Scoped to repo-7 (originally outside top 6): pulled into visible 6 with `▸ ` highlight
        let scoped = build_line_stats_lines(&ls, 64, "", Some("repo-7"));
        let scoped_txt: String = scoped
            .iter()
            .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(scoped_txt.contains("▸ repo-7"), "repo-7 must be visible and highlighted:\n{scoped_txt}");
        assert!(scoped_txt.contains("repo-1"), "host-wide comparison must remain:\n{scoped_txt}");
        assert!(scoped_txt.contains("repo-8"), "{scoped_txt}");
    }
}
