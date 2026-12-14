#![forbid(unsafe_code)]
//! `4 事件` — Event stream list and event detail pane.

use crate::tui::app::{App, FocusPane, Overlay};
use crate::tui::model::*;
use crate::tui::ui::{
    bold_primary, muted, primary, push_indented_wrapped, push_wrapped, rounded_block,
    section_header, tab_columns, STATUS_FAILED, STATUS_PENDING, STATUS_QUEUED,
    STATUS_RUNNING,
};
use crate::tui::width::{display_width, pad_right, truncate};
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use ratatui::Frame;

fn event_kind_color(kind: &str) -> Option<Color> {
    match kind {
        "delivered" | "applied" | "queue_dispatched" | "merge_done" | "radar_done"
        | "premerge_ready" | "work_ready" | "work_dispatched" => Some(STATUS_RUNNING),
        "question" | "stall_warning" | "loop_review" | "review_verdict" | "rework_sent"
        | "merge_item" | "work_defer_expired" | "work_stale" => Some(STATUS_PENDING),
        "rejected" | "failed" | "queue_paused" | "needs_attention" | "premerge_conflict"
        | "premerge_failed" => Some(STATUS_FAILED),
        "started" | "queued" | "lane_acquired" | "review_started" | "merge_started"
        | "work_woken" => Some(STATUS_QUEUED),
        _ => None,
    }
}

fn short_event_time(at: &str, today_ymd: &str) -> String {
    if let Some(loc) = format_iso_local_short(at, today_ymd) {
        return loc;
    }
    if at.len() >= 16 {
        at[11..16].to_string()
    } else {
        at.to_string()
    }
}

pub(crate) fn render_events_tab(frame: &mut Frame, app: &mut App, area: Rect) {
    if let Some(body) = tab_columns(app.tab, area) {
        render_events_list_pane(frame, app, body[0]);
        render_event_detail_pane(frame, app, body[1]);
    } else {
        let body = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Percentage(55), Constraint::Percentage(45)])
            .split(area);
        render_events_list_pane(frame, app, body[0]);
        render_event_detail_pane(frame, app, body[1]);
    }
}

fn render_events_list_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::List && matches!(app.overlay, Overlay::None);
    let scope_tag = app
        .repo_scope
        .as_deref()
        .map(|sc| format!(" · 仓:{}", truncate(sc, 14)))
        .unwrap_or_default();
    let follow_tag = if app.events_follow { " · 跟随最新" } else { " · 暂停跟随" };
    let lane_tag = if app.hidden_lane_events > 0 {
        format!(" · 已隐{}槽位", app.hidden_lane_events)
    } else if app.show_lane_events {
        " · 含槽位".to_string()
    } else {
        String::new()
    };
    let fold_tag = if app.hidden_folded_events > 0 {
        format!(" · 已折{}重复", app.hidden_folded_events)
    } else {
        String::new()
    };
    let filter_tag = if app.filter.is_empty() { "" } else { " · 过滤" };
    let title = Line::from(Span::styled(
        truncate(
            &format!(
                " 事件时间线 (显示 {} 条{}{}{}{}{}) ",
                app.filtered_events.len(),
                scope_tag,
                lane_tag,
                fold_tag,
                follow_tag,
                filter_tag
            ),
            area.width.saturating_sub(2) as usize,
        ),
        if focused { bold_primary() } else { muted() },
    ));
    let block = rounded_block(title, focused);
    let inner = block.inner(area);
    frame.render_widget(block, area);
    if inner.width == 0 || inner.height == 0 {
        return;
    }
    if app.filtered_events.is_empty() {
        let msg = if let Some(ref sc) = app.repo_scope {
            if app.filter.is_empty() {
                format!("仓库「{sc}」下暂无事件记录（按 L/. 切换或 Esc 恢复全部）")
            } else {
                format!(
                    "仓库「{sc}」下无匹配“{}”的事件（Esc 清除过滤，l 显示槽位事件）",
                    app.filter
                )
            }
        } else if app.filter.is_empty() {
            "暂无事件记录".to_string()
        } else {
            format!(
                "无匹配“{}”的事件（Esc 清除过滤，l 显示槽位事件）",
                app.filter
            )
        };
        frame.render_widget(
            Paragraph::new(Line::from(Span::styled(
                format!(" {}", truncate(&msg, inner.width.saturating_sub(1) as usize)),
                muted(),
            ))),
            inner,
        );
        return;
    }

    let inner_w = inner.width as usize;
    let show_earlier_hint = inner.height >= 3
        && (app.snapshot.events_has_more
            || app.snapshot.events_earliest_seq.is_some_and(|s| s > 1));
    let view_h = (inner.height as usize).saturating_sub(usize::from(show_earlier_hint));
    if let Some(sel) = app.selected_event {
        if sel < app.events_scroll {
            app.events_scroll = sel;
        } else if view_h > 0 && sel >= app.events_scroll + view_h {
            app.events_scroll = sel + 1 - view_h;
        }
    }
    let max_scroll = app.filtered_events.len().saturating_sub(view_h);
    if app.events_scroll > max_scroll {
        app.events_scroll = max_scroll;
    }

    // Fixed columns: 选中(2) + 时间(11) + 空格(1) + 类型(4) + 空格(1) + 工作ID(6) + 空格(1) = 26 cols.
    const TIME_W: usize = 11;
    const KIND_W: usize = 4;
    const WORK_W: usize = 6;
    const FIXED_PREFIX_W: usize = 2 + TIME_W + 1 + KIND_W + 1 + WORK_W + 1;

    let mut lines: Vec<Line> = Vec::with_capacity(inner.height as usize);
    for (pos, &ev_idx) in app
        .filtered_events
        .iter()
        .enumerate()
        .skip(app.events_scroll)
        .take(view_h)
    {
        let ev = &app.snapshot.events[ev_idx];
        let folded_group = app
            .filtered_event_folded
            .get(pos)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let folded_extra = folded_group.len().saturating_sub(1);
        let selected = app.selected_event == Some(pos);
        let color = event_kind_color(&ev.kind);
        let ev_time = short_event_time(&ev.at, &app.snapshot.today_ymd);
        let time_cell = pad_right(&truncate(&ev_time, TIME_W), TIME_W);
        let badge_cell = pad_right(&truncate(ev.kind_badge(), KIND_W), KIND_W);
        let work_id_str = if !ev.work_id.is_empty() {
            ev.work_id.as_str()
        } else {
            folded_group
                .iter()
                .filter_map(|&idx| app.snapshot.events.get(idx))
                .find(|e| !e.work_id.is_empty())
                .map(|e| e.work_id.as_str())
                .unwrap_or("")
        };
        let work_cell = if work_id_str.is_empty() {
            pad_right("—", WORK_W)
        } else {
            pad_right(&truncate(work_id_str, WORK_W), WORK_W)
        };

        let base_summary = if !ev.summary.is_empty() {
            ev.summary.clone()
        } else if !ev.kind.is_empty() {
            ev.kind.clone()
        } else {
            "未知事件".to_string()
        };
        let mut full_summary = if app.repo_scope.is_some() || ev.repo.is_empty() {
            base_summary
        } else if ev.is_known_kind() {
            format!("[{}] {base_summary}", ev.repo)
        } else {
            format!("{base_summary} [{}]", ev.repo)
        };
        if folded_extra > 0 {
            full_summary.push_str(&format!(" (+{folded_extra})"));
        }
        let rest_avail = inner_w.saturating_sub(FIXED_PREFIX_W);
        let rest = truncate(&full_summary, rest_avail);

        if selected {
            let rev = Style::default().add_modifier(Modifier::REVERSED);
            let accent = match color {
                Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
                None => bold_primary(),
            };
            let prefix = format!("{time_cell} {badge_cell} {work_cell} ");
            let used = 2 + display_width(&prefix) + display_width(&rest);
            let pad = inner_w.saturating_sub(used);
            lines.push(Line::from(vec![
                Span::styled("▎", accent),
                Span::styled(" ", rev),
                Span::styled(prefix, rev.add_modifier(Modifier::BOLD)),
                Span::styled(rest, rev),
                Span::styled(" ".repeat(pad), rev),
            ]));
        } else {
            let badge_style = match color {
                Some(c) => Style::default().fg(c).add_modifier(Modifier::BOLD),
                None => muted(),
            };
            let work_style = if work_id_str.is_empty() {
                muted()
            } else {
                Style::default().fg(STATUS_QUEUED)
            };
            lines.push(Line::from(vec![
                Span::raw("  "),
                Span::styled(format!("{time_cell} "), muted()),
                Span::styled(format!("{badge_cell} "), badge_style),
                Span::styled(format!("{work_cell} "), work_style),
                Span::styled(rest, primary()),
            ]));
        }
    }
    if show_earlier_hint {
        while lines.len() < view_h {
            lines.push(Line::raw(""));
        }
        let earliest = app
            .snapshot
            .events_earliest_seq
            .or_else(|| app.snapshot.events.first().map(|e| e.seq))
            .unwrap_or(1);
        let hint_seq = earliest.saturating_sub(200);
        let hint = format!(" 更早的事件：rway events --since {hint_seq}");
        lines.push(Line::from(Span::styled(truncate(&hint, inner_w), muted())));
    }
    frame.render_widget(Paragraph::new(lines), inner);
}

fn render_event_detail_pane(frame: &mut Frame, app: &mut App, area: Rect) {
    let focused = app.focus == FocusPane::Detail && matches!(app.overlay, Overlay::None);
    let Some(ev) = app.selected_event_item().cloned() else {
        let block = rounded_block(Line::from(Span::styled(" 事件详情 ", muted())), focused);
        frame.render_widget(block, area);
        return;
    };
    let inner_w = area.width.saturating_sub(2) as usize;
    let inner_h = area.height.saturating_sub(2) as usize;
    let mut out: Vec<Line<'static>> = Vec::new();
    let badge_style = match event_kind_color(&ev.kind) {
        Some(c) => Style::default()
            .fg(c)
            .add_modifier(Modifier::REVERSED | Modifier::BOLD),
        None => Style::default().add_modifier(Modifier::REVERSED),
    };
    out.push(Line::from(vec![
        Span::styled(format!(" {} ", ev.kind_badge()), badge_style),
        Span::raw(" "),
        Span::styled(ev.kind.clone(), bold_primary()),
    ]));
    let local_at = format_iso_local_hms(&ev.at, &app.snapshot.today_ymd)
        .or_else(|| format_iso_local_short(&ev.at, &app.snapshot.today_ymd))
        .unwrap_or_else(|| ev.at.clone());
    push_wrapped(&mut out, &format!("时间: {local_at}（本地时间）"), inner_w, muted());
    if !ev.repo.is_empty() {
        push_wrapped(&mut out, &format!("仓库: {}", ev.repo), inner_w, muted());
    }
    let folded_indices: Vec<usize> = app.selected_event_folded_indices().to_vec();
    let effective_work_id = if !ev.work_id.is_empty() {
        ev.work_id.clone()
    } else {
        folded_indices
            .iter()
            .filter_map(|&idx| app.snapshot.events.get(idx))
            .find(|e| !e.work_id.is_empty())
            .map(|e| e.work_id.clone())
            .unwrap_or_default()
    };
    if !effective_work_id.is_empty() {
        push_wrapped(
            &mut out,
            &format!("工作项: {effective_work_id}（按 Enter 跳到「2 工作」）"),
            inner_w,
            primary(),
        );
    }
    if !ev.run.is_empty() {
        let run_hint = if app.snapshot.find_run_by_id(&ev.run).is_some() {
            format!("运行: {}（按 t/Enter 跳到「2 工作」）", ev.run)
        } else {
            format!("运行: {}（已清理 · rway show {}）", ev.run, ev.run)
        };
        push_wrapped(&mut out, &run_hint, inner_w, primary());
    }
    if !ev.summary.is_empty() {
        out.push(Line::raw(""));
        out.push(section_header("事件摘要"));
        push_indented_wrapped(&mut out, "  ", &ev.summary, inner_w, primary());
    }
    if folded_indices.len() > 1 {
        out.push(Line::raw(""));
        out.push(section_header(&format!(
            "已折叠原始事件 ({} 条)",
            folded_indices.len()
        )));
        for &idx in &folded_indices {
            if let Some(fe) = app.snapshot.events.get(idx) {
                let t = short_event_time(&fe.at, &app.snapshot.today_ymd);
                let mark = if fe.seq == ev.seq { "▸" } else { "•" };
                let line_txt = format!(
                    "{mark} {t} #{} {} ({}) {}",
                    fe.seq,
                    fe.kind_badge(),
                    fe.kind,
                    fe.summary
                );
                let st = if fe.seq == ev.seq { bold_primary() } else { muted() };
                push_indented_wrapped(&mut out, "  ", &line_txt, inner_w, st);
            }
        }
    }
    if !ev.run.is_empty() {
        let chain_events: Vec<&EventItem> = app
            .snapshot
            .events
            .iter()
            .filter(|e| e.run == ev.run && !matches!(e.kind.as_str(), "lane_acquired" | "lane_released"))
            .collect();
        if !chain_events.is_empty() {
            out.push(Line::raw(""));
            out.push(section_header(&format!("同一任务近期事件链 ({} 条)", chain_events.len())));
            for ce in chain_events.iter().rev().take(8).rev() {
                let t = short_event_time(&ce.at, &app.snapshot.today_ymd);
                let mark = if ce.seq == ev.seq { "▸" } else { "•" };
                let line_txt = format!("{mark} {t} #{} {} {}", ce.seq, ce.kind_badge(), ce.summary);
                let st = if ce.seq == ev.seq { bold_primary() } else { muted() };
                push_indented_wrapped(&mut out, "  ", &line_txt, inner_w, st);
            }
        }
    }
    out.push(Line::raw(""));
    out.push(section_header("原始载荷 (Payload)"));
    for line in ev.payload_pretty.lines() {
        push_indented_wrapped(&mut out, "  ", line, inner_w, muted());
    }

    let max_scroll = out.len().saturating_sub(inner_h);
    if app.detail_scroll > max_scroll {
        app.detail_scroll = max_scroll;
    }
    let title = Line::from(Span::styled(
        format!(" 事件 #{} · {} ", ev.seq, ev.kind_badge()),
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

