//! Read-only objective metrics aggregation for `rway fit stats`.
//!
//! Aggregates finished runs from `history.jsonl` (left-joined by `runId` to `agy-usage.jsonl`
//! for missing run costs) strictly grouped by `(class, alias, model, thinking)` so swapping
//! the underlying model ID or thinking level behind an alias never mixes prior-generation stats.
//!
//! Design invariants:
//! - Strictly read-only: never modifies `fit.json`, `config.json`, or any ledger/lock file.
//! - Sample sufficiency threshold: `MIN_SUFFICIENT_SAMPLES = 10` is reported explicitly.
//! - Fail-closed cost aggregation: only `costStatus == "known"` runs contribute to USD averages;
//!   unknown-cost runs are never treated as `0.0`. If a run falls back to `agy-usage.jsonl` and
//!   any matching round is `unknown`, the entire run remains `unknown`.

use crate::common::*;
use crate::history::{self, HistoryEntry};
use crate::usage::{ModelIdentityKey, COST_STATUS_KNOWN};
use serde_json::{json, Value};
use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_WINDOW_DAYS: u64 = 30;
pub const MIN_SUFFICIENT_SAMPLES: usize = 10;
pub const UNCLASSIFIED_CLASS: &str = "(unclassified)";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FitStatsArgs {
    pub class_filter: Option<String>,
    pub days: u64,
    pub json_out: bool,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct UsageRunCost {
    pub rounds: usize,
    pub all_known: bool,
    pub total_cost_usd: f64,
}

impl UsageRunCost {
    /// Returns the aggregated USD cost iff at least one round exists and every round is `known`.
    pub fn resolved_cost(&self) -> Option<f64> {
        if self.rounds > 0
            && self.all_known
            && self.total_cost_usd.is_finite()
            && self.total_cost_usd >= 0.0
        {
            Some(self.total_cost_usd)
        } else {
            None
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManualFitSummary {
    pub verdict: String,
    pub note: String,
    pub date: String,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FitStatsGroup {
    pub class: String,
    pub alias: String,
    pub model: String,
    pub thinking: String,
    pub samples: usize,
    pub sample_sufficient: bool,
    pub first_pass_count: usize,
    pub first_pass_rate: f64,
    pub rework_count: usize,
    pub rework_rate: f64,
    pub elapsed_p50_secs: Option<i64>,
    pub elapsed_p90_secs: Option<i64>,
    pub known_cost_samples: usize,
    pub unknown_cost_samples: usize,
    pub avg_cost_usd: Option<f64>,
    pub total_cost_usd: Option<f64>,
    pub manual_fit: Option<ManualFitSummary>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct FitStatsReport {
    pub window_days: u64,
    pub class_filter: Option<String>,
    pub min_sufficient_samples: usize,
    pub generated_at: String,
    pub unclassified_samples: usize,
    pub groups: Vec<FitStatsGroup>,
}

fn stats_usage() -> String {
    format!(
        "use {} fit stats [--class build|hard|review|design] [--days 30] [--json]",
        crate::common::cli_name()
    )
}

pub fn parse_args(args: &[String]) -> Res<FitStatsArgs> {
    let mut class_filter: Option<String> = None;
    let mut days: Option<u64> = None;
    let mut json_out = false;
    let mut i = 0;

    while i < args.len() {
        let arg = args[i].as_str();
        if arg == "--json" {
            json_out = true;
            i += 1;
        } else if arg == "--class" {
            let val = args
                .get(i + 1)
                .ok_or_else(|| format!("--class requires a value; {}", stats_usage()))?;
            if class_filter.is_some() {
                return Err(format!("duplicate --class flag; {}", stats_usage()));
            }
            crate::fit::validate_class(val)?;
            class_filter = Some(val.clone());
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--class=") {
            if class_filter.is_some() {
                return Err(format!("duplicate --class flag; {}", stats_usage()));
            }
            crate::fit::validate_class(val)?;
            class_filter = Some(val.to_string());
            i += 1;
        } else if arg == "--days" {
            let val = args
                .get(i + 1)
                .ok_or_else(|| format!("--days requires a positive integer; {}", stats_usage()))?;
            if days.is_some() {
                return Err(format!("duplicate --days flag; {}", stats_usage()));
            }
            days = Some(parse_positive_days(val)?);
            i += 2;
        } else if let Some(val) = arg.strip_prefix("--days=") {
            if days.is_some() {
                return Err(format!("duplicate --days flag; {}", stats_usage()));
            }
            days = Some(parse_positive_days(val)?);
            i += 1;
        } else {
            return Err(format!(
                "unknown argument '{arg}' for fit stats; {}",
                stats_usage()
            ));
        }
    }

    Ok(FitStatsArgs {
        class_filter,
        days: days.unwrap_or(DEFAULT_WINDOW_DAYS),
        json_out,
    })
}

fn parse_positive_days(raw: &str) -> Res<u64> {
    let trimmed = raw.trim();
    let parsed = trimmed.parse::<u64>().map_err(|_| {
        format!(
            "invalid --days value '{raw}': expected a positive integer; {}",
            stats_usage()
        )
    })?;
    if parsed == 0 {
        return Err(format!(
            "invalid --days value '{raw}': must be >= 1; {}",
            stats_usage()
        ));
    }
    if parsed
        .checked_mul(86400)
        .and_then(|secs| i64::try_from(secs).ok())
        .is_none()
    {
        return Err(format!(
            "invalid --days value '{raw}': window too large; {}",
            stats_usage()
        ));
    }
    Ok(parsed)
}

/// Parse `agy-usage.jsonl` content into per-run fail-closed USD cost aggregates.
///
/// If a `runId` has multiple rounds in the ledger and ANY round has `costStatus != "known"` or
/// a missing/invalid `estimatedCostUsd`, `all_known` becomes `false` and `resolved_cost()`
/// returns `None` so partial costs are never reported as complete.
pub fn parse_usage_run_costs_from_text(content: &str) -> HashMap<String, UsageRunCost> {
    let mut map: HashMap<String, UsageRunCost> = HashMap::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let run_id = {
            let rid = s(&v, "runId").trim();
            if !rid.is_empty() {
                rid.to_string()
            } else {
                s(&v, "run").trim().to_string()
            }
        };
        if run_id.is_empty() {
            continue;
        }
        let raw_cost = v["estimatedCostUsd"]
            .as_f64()
            .filter(|c| c.is_finite() && *c >= 0.0);
        let is_known = s(&v, "costStatus") == COST_STATUS_KNOWN && raw_cost.is_some();

        let entry = map.entry(run_id).or_insert_with(|| UsageRunCost {
            rounds: 0,
            all_known: true,
            total_cost_usd: 0.0,
        });
        entry.rounds += 1;
        if is_known {
            entry.total_cost_usd += raw_cost.unwrap_or(0.0);
        } else {
            entry.all_known = false;
        }
    }
    map
}

/// Strictly read-only load of all `history.jsonl` files under `history_root` (i.e. `<state_dir>/history`).
pub fn load_history_entries_from_dir(history_root: &Path) -> Vec<HistoryEntry> {
    let mut paths: Vec<PathBuf> = Vec::new();
    if history_root.is_dir() {
        if let Ok(read_dir) = fs::read_dir(history_root) {
            for item in read_dir.flatten() {
                let candidate = item.path().join("history.jsonl");
                if candidate.is_file() {
                    paths.push(candidate);
                }
            }
        }
        let direct = history_root.join("history.jsonl");
        if direct.is_file() {
            paths.push(direct);
        }
    }
    paths.sort();

    let mut by_run: HashMap<String, HistoryEntry> = HashMap::new();
    for path in paths {
        for entry in history::load_entries_from_text(&read(&path)) {
            merge_dedup_entry(&mut by_run, entry);
        }
    }
    by_run.into_values().collect()
}

fn load_all_history_entries_readonly() -> Vec<HistoryEntry> {
    let mut by_run: HashMap<String, HistoryEntry> = HashMap::new();
    let history_root = state_dir().join("history");
    for entry in load_history_entries_from_dir(&history_root) {
        merge_dedup_entry(&mut by_run, entry);
    }
    // Also include any un-backfilled finished runs in the current workspace (strictly read-only).
    let current_key = history::current_history_key();
    for entry in history::load_entries_readonly(&current_key) {
        merge_dedup_entry(&mut by_run, entry);
    }
    by_run.into_values().collect()
}

fn entry_epoch(entry: &HistoryEntry) -> Option<i64> {
    iso_epoch(&entry.finished_at).or_else(|| iso_epoch(&entry.started_at))
}

fn merge_dedup_entry(by_run: &mut HashMap<String, HistoryEntry>, candidate: HistoryEntry) {
    let run = candidate.run.trim();
    if run.is_empty() {
        return;
    }
    match by_run.get(run) {
        None => {
            by_run.insert(run.to_string(), candidate);
        }
        Some(existing) => {
            let existing_ts = entry_epoch(existing).unwrap_or(0);
            let cand_ts = entry_epoch(&candidate).unwrap_or(0);
            let cand_better = cand_ts > existing_ts
                || (cand_ts == existing_ts
                    && existing.effective_cost_status() != COST_STATUS_KNOWN
                    && candidate.effective_cost_status() == COST_STATUS_KNOWN);
            if cand_better {
                by_run.insert(run.to_string(), candidate);
            }
        }
    }
}

fn is_finished_entry(entry: &HistoryEntry) -> bool {
    if entry.run.trim().is_empty() {
        return false;
    }
    if crate::runs::active(&entry.state) {
        return false;
    }
    !entry.state.is_empty() || !entry.finished_at.is_empty() || !entry.applied_at.is_empty()
}

/// Returns true iff the entry reached a clean successful terminal outcome.
///
/// Mirrors `history.rs` state semantics:
/// - `delivered`, `answered`, `applied` (without `question` or `policy_refused`) are successful.
/// - Non-failure entries with `applied_at` set (from an `apply` event) are also successful.
/// - `rejected`, `failed`, `stopped`, `timeout`, `stalled`, `malformed`, `launch_failed`,
///   `crashed`, `killed`, `blocked_mainline`, `needs-redispatch` are non-successful.
pub fn is_successful_terminal(entry: &HistoryEntry) -> bool {
    if entry.question || entry.policy_refused {
        return false;
    }
    match entry.state.as_str() {
        "delivered" | "answered" | "applied" => true,
        "rejected"
        | "failed"
        | "stopped"
        | "timeout"
        | "stalled"
        | "malformed"
        | "launch_failed"
        | "crashed"
        | "killed"
        | "blocked_mainline"
        | "needs-redispatch" => false,
        "" => !entry.applied_at.is_empty(),
        _ => false,
    }
}

/// Deterministic nearest-rank percentile on a non-empty ascending-sorted slice.
///
/// For `n = sorted.len()` and percentile `p` in `1..=100`, computes 1-based rank
/// `ceil(p * n / 100)` clamped to `1..=n` and returns `sorted[rank - 1]`.
pub fn percentile_nearest_rank(sorted: &[i64], p: usize) -> Option<i64> {
    if sorted.is_empty() {
        return None;
    }
    let n = sorted.len();
    let rank = (p.saturating_mul(n)).div_ceil(100).clamp(1, n);
    Some(sorted[rank - 1])
}

fn normalize_class_bucket(raw: Option<&str>) -> String {
    match raw.map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) if crate::fit::CLASSES.contains(&c) => c.to_string(),
        _ => UNCLASSIFIED_CLASS.to_string(),
    }
}

fn class_sort_rank(class: &str) -> usize {
    match class {
        "build" => 0,
        "hard" => 1,
        "review" => 2,
        "design" => 3,
        _ => 4,
    }
}

fn lookup_manual_fit(fit_card: &Value, class: &str, alias: &str) -> Option<ManualFitSummary> {
    if !crate::fit::CLASSES.contains(&class) {
        return None;
    }
    let entry = fit_card.get(class)?.get(alias)?;
    let obj = entry.as_object()?;
    let verdict = obj
        .get("verdict")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let note = obj
        .get("note")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let date = obj
        .get("date")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if verdict.is_empty() && note.is_empty() && date.is_empty() {
        return None;
    }
    Some(ManualFitSummary {
        verdict,
        note,
        date,
    })
}

#[derive(Default)]
struct GroupAcc {
    samples: usize,
    first_pass_count: usize,
    rework_count: usize,
    elapsed_samples: Vec<i64>,
    known_cost_samples: usize,
    unknown_cost_samples: usize,
    total_cost_usd: f64,
}

/// Pure aggregation of finished history entries, per-run usage costs, and read-only `fit.json` card.
pub fn aggregate_stats(
    entries: &[HistoryEntry],
    usage_costs: &HashMap<String, UsageRunCost>,
    fit_card: &Value,
    class_filter: Option<&str>,
    days: u64,
    now_epoch: i64,
    generated_at: String,
) -> FitStatsReport {
    let window_secs = i64::try_from(days.saturating_mul(86400)).unwrap_or(i64::MAX);
    let cutoff = now_epoch.saturating_sub(window_secs);
    let mut unclassified_samples: usize = 0;
    let mut buckets: BTreeMap<(String, ModelIdentityKey), GroupAcc> = BTreeMap::new();

    for entry in entries {
        if !is_finished_entry(entry) {
            continue;
        }
        let Some(ts) = entry_epoch(entry) else {
            continue;
        };
        if ts < cutoff {
            continue;
        }
        let class_bucket = normalize_class_bucket(entry.class.as_deref());
        if let Some(cf) = class_filter {
            if class_bucket != cf {
                continue;
            }
        }
        if class_bucket == UNCLASSIFIED_CLASS {
            unclassified_samples += 1;
        }

        let id_key = entry.identity_key();
        let acc = buckets.entry((class_bucket, id_key)).or_default();
        acc.samples += 1;
        if is_successful_terminal(entry) && entry.rework_count == 0 {
            acc.first_pass_count += 1;
        }
        if entry.rework_count > 0 {
            acc.rework_count += 1;
        }
        if entry.elapsed_seconds > 0 {
            acc.elapsed_samples.push(entry.elapsed_seconds);
        }

        let resolved_cost = if entry.effective_cost_status() == COST_STATUS_KNOWN {
            entry.estimated_cost_usd
        } else {
            usage_costs
                .get(entry.run.trim())
                .and_then(UsageRunCost::resolved_cost)
        };
        if let Some(cost) = resolved_cost.filter(|c| c.is_finite() && *c >= 0.0) {
            acc.known_cost_samples += 1;
            acc.total_cost_usd += cost;
        } else {
            acc.unknown_cost_samples += 1;
        }
    }

    let mut groups: Vec<FitStatsGroup> = buckets
        .into_iter()
        .map(|((class, id_key), mut acc)| {
            acc.elapsed_samples.sort_unstable();
            let elapsed_p50_secs = percentile_nearest_rank(&acc.elapsed_samples, 50);
            let elapsed_p90_secs = percentile_nearest_rank(&acc.elapsed_samples, 90);
            let (avg_cost_usd, total_cost_usd) = if acc.known_cost_samples > 0 {
                (
                    Some(acc.total_cost_usd / acc.known_cost_samples as f64),
                    Some(acc.total_cost_usd),
                )
            } else {
                (None, None)
            };
            let manual_fit = lookup_manual_fit(fit_card, &class, &id_key.alias);
            FitStatsGroup {
                class,
                alias: id_key.alias,
                model: id_key.model,
                thinking: id_key.thinking,
                samples: acc.samples,
                sample_sufficient: acc.samples >= MIN_SUFFICIENT_SAMPLES,
                first_pass_count: acc.first_pass_count,
                first_pass_rate: acc.first_pass_count as f64 / acc.samples as f64,
                rework_count: acc.rework_count,
                rework_rate: acc.rework_count as f64 / acc.samples as f64,
                elapsed_p50_secs,
                elapsed_p90_secs,
                known_cost_samples: acc.known_cost_samples,
                unknown_cost_samples: acc.unknown_cost_samples,
                avg_cost_usd,
                total_cost_usd,
                manual_fit,
            }
        })
        .collect();

    groups.sort_by(|a, b| {
        (
            class_sort_rank(&a.class),
            Reverse(a.samples),
            a.alias.as_str(),
            a.model.as_str(),
            a.thinking.as_str(),
        )
            .cmp(&(
                class_sort_rank(&b.class),
                Reverse(b.samples),
                b.alias.as_str(),
                b.model.as_str(),
                b.thinking.as_str(),
            ))
    });

    FitStatsReport {
        window_days: days,
        class_filter: class_filter.map(str::to_string),
        min_sufficient_samples: MIN_SUFFICIENT_SAMPLES,
        generated_at,
        unclassified_samples,
        groups,
    }
}

impl FitStatsReport {
    pub fn to_json(&self) -> Value {
        let groups: Vec<Value> = self
            .groups
            .iter()
            .map(|g| {
                let manual_fit = g.manual_fit.as_ref().map(|mf| {
                    json!({
                        "verdict": mf.verdict,
                        "note": mf.note,
                        "date": mf.date,
                    })
                });
                json!({
                    "class": g.class,
                    "alias": g.alias,
                    "model": g.model,
                    "thinking": g.thinking,
                    "samples": g.samples,
                    "sampleSufficient": g.sample_sufficient,
                    "firstPassCount": g.first_pass_count,
                    "firstPassRate": g.first_pass_rate,
                    "reworkCount": g.rework_count,
                    "reworkRate": g.rework_rate,
                    "elapsedP50Secs": g.elapsed_p50_secs,
                    "elapsedP90Secs": g.elapsed_p90_secs,
                    "knownCostSamples": g.known_cost_samples,
                    "unknownCostSamples": g.unknown_cost_samples,
                    "avgCostUsd": g.avg_cost_usd,
                    "totalCostUsd": g.total_cost_usd,
                    "manualFit": manual_fit,
                })
            })
            .collect();
        json!({
            "windowDays": self.window_days,
            "classFilter": self.class_filter,
            "minSufficientSamples": self.min_sufficient_samples,
            "generatedAt": self.generated_at,
            "unclassifiedSamples": self.unclassified_samples,
            "groups": groups,
        })
    }

    pub fn render_human(&self) -> String {
        let mut lines: Vec<String> = Vec::new();
        let scope = match self.class_filter.as_deref() {
            Some(c) => format!("近 {} 天运行统计 · 类别 {c}", self.window_days),
            None => format!("近 {} 天运行统计", self.window_days),
        };
        if self.groups.is_empty() {
            lines.push(format!("{scope}：暂无已结束的运行记录。"));
            return lines.join("\n");
        }
        lines.push(format!(
            "{scope}（只读，按 alias · model · thinking 独立分桶，样本阈值 ≥ {}）",
            self.min_sufficient_samples
        ));
        lines.push(
            "类别 | 身份 (alias · model · thinking) | 样本 | 首通率 | 返工率 | 耗时 P50/P90 | 均价(USD) | 人工短评"
                .to_string(),
        );
        for g in &self.groups {
            let identity = format!("{} · {} · {}", g.alias, g.model, g.thinking);
            let samples_col = if g.sample_sufficient {
                format!("{}", g.samples)
            } else {
                format!("{} · 样本不足 (<{})", g.samples, self.min_sufficient_samples)
            };
            let first_pass_col = format!(
                "{:.1}% ({}/{})",
                g.first_pass_rate * 100.0,
                g.first_pass_count,
                g.samples
            );
            let rework_col = format!(
                "{:.1}% ({}/{})",
                g.rework_rate * 100.0,
                g.rework_count,
                g.samples
            );
            let elapsed_col = match (g.elapsed_p50_secs, g.elapsed_p90_secs) {
                (Some(p50), Some(p90)) => format!("{p50}s / {p90}s"),
                _ => "—".to_string(),
            };
            let cost_col = match g.avg_cost_usd {
                None => "unknown".to_string(),
                Some(avg) if g.unknown_cost_samples > 0 => {
                    format!("${avg:.4} ({}/{} known)", g.known_cost_samples, g.samples)
                }
                Some(avg) => format!("${avg:.4}"),
            };
            let manual_col = match g.manual_fit.as_ref() {
                Some(mf) if !mf.note.is_empty() => format!("{} · {}", mf.verdict, mf.note),
                Some(mf) if !mf.verdict.is_empty() => mf.verdict.clone(),
                _ => "—".to_string(),
            };
            lines.push(format!(
                "{} | {} | {} | {} | {} | {} | {} | {}",
                g.class,
                identity,
                samples_col,
                first_pass_col,
                rework_col,
                elapsed_col,
                cost_col,
                manual_col
            ));
        }
        if self.unclassified_samples > 0 {
            lines.push(format!(
                "注：含 {} 条未标注类别的历史记录（归入 {}）。",
                self.unclassified_samples, UNCLASSIFIED_CLASS
            ));
        }
        lines.join("\n")
    }
}

/// Strictly read-only execution over explicit paths (used by tests to avoid env mutation).
#[cfg(test)]
fn build_report_from_paths(
    history_root: &Path,
    usage_ledger_path: &Path,
    fit_path: &Path,
    parsed: &FitStatsArgs,
    now_epoch: i64,
    generated_at: String,
) -> Res<FitStatsReport> {
    let entries = load_history_entries_from_dir(history_root);
    let usage_costs = if usage_ledger_path.is_file() {
        parse_usage_run_costs_from_text(&read(usage_ledger_path))
    } else {
        HashMap::new()
    };
    let mut fit_card = crate::config::read_file(fit_path)?.unwrap_or(json!({}));
    if let Some(obj) = fit_card.as_object_mut() {
        obj.retain(|k, _| crate::fit::CLASSES.contains(&k.as_str()));
    }
    Ok(aggregate_stats(
        &entries,
        &usage_costs,
        &fit_card,
        parsed.class_filter.as_deref(),
        parsed.days,
        now_epoch,
        generated_at,
    ))
}

pub fn command(args: &[String], _config: &Value) -> Res<i32> {
    let parsed = parse_args(args)?;
    let entries = load_all_history_entries_readonly();
    let usage_path = crate::usage::ledger_path();
    let usage_costs = if usage_path.is_file() {
        parse_usage_run_costs_from_text(&read(&usage_path))
    } else {
        HashMap::new()
    };
    let fit_card = crate::fit::load()?;
    let now_epoch = epoch() as i64;
    let report = aggregate_stats(
        &entries,
        &usage_costs,
        &fit_card,
        parsed.class_filter.as_deref(),
        parsed.days,
        now_epoch,
        iso(),
    );
    if parsed.json_out {
        println!("{}", report.to_json());
    } else {
        println!("{}", report.render_human());
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    const NOW_EPOCH: i64 = 1_797_321_600; // 2026-12-15T08:00:00Z
    const NOW_ISO: &str = "2026-12-15T08:00:00Z";

    fn mk_entry(
        run: &str,
        class: Option<&str>,
        alias: &str,
        model: &str,
        thinking: &str,
        state: &str,
        rework_count: u64,
        elapsed_seconds: i64,
        cost: Option<f64>,
        finished_at: &str,
    ) -> HistoryEntry {
        HistoryEntry {
            run: run.to_string(),
            class: class.map(str::to_string),
            alias: Some(alias.to_string()),
            model: model.to_string(),
            thinking: thinking.to_string(),
            state: state.to_string(),
            rework_count,
            elapsed_seconds,
            estimated_cost_usd: cost,
            cost_status: if cost.is_some() {
                COST_STATUS_KNOWN.to_string()
            } else {
                crate::usage::COST_STATUS_UNKNOWN.to_string()
            },
            finished_at: finished_at.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn cross_generation_never_mixes_buckets() {
        let entries = vec![
            mk_entry(
                "r1",
                Some("build"),
                "builder",
                "agy/acme-v1",
                "medium",
                "delivered",
                0,
                40,
                Some(0.10),
                NOW_ISO,
            ),
            mk_entry(
                "r2",
                Some("build"),
                "builder",
                "agy/acme-v2",
                "medium",
                "delivered",
                0,
                20,
                Some(0.20),
                NOW_ISO,
            ),
            mk_entry(
                "r3",
                Some("build"),
                "builder",
                "agy/acme-v2",
                "high",
                "delivered",
                1,
                80,
                Some(0.30),
                NOW_ISO,
            ),
        ];
        let report = aggregate_stats(
            &entries,
            &HashMap::new(),
            &json!({}),
            Some("build"),
            30,
            NOW_EPOCH,
            NOW_ISO.to_string(),
        );
        assert_eq!(report.groups.len(), 3);
        let keys: Vec<(&str, &str, &str)> = report
            .groups
            .iter()
            .map(|g| (g.alias.as_str(), g.model.as_str(), g.thinking.as_str()))
            .collect();
        assert_eq!(
            keys,
            vec![
                ("builder", "agy/acme-v1", "medium"),
                ("builder", "agy/acme-v2", "high"),
                ("builder", "agy/acme-v2", "medium"),
            ]
        );
        for g in &report.groups {
            assert_eq!(g.samples, 1);
            assert!(!g.sample_sufficient);
        }
    }

    #[test]
    fn sample_sufficiency_threshold_exact_at_10() {
        let make_n = |n: usize| -> Vec<HistoryEntry> {
            (0..n)
                .map(|i| {
                    mk_entry(
                        &format!("run-{i}"),
                        Some("build"),
                        "builder",
                        "agy/acme-v1",
                        "medium",
                        "delivered",
                        0,
                        30,
                        Some(0.05),
                        NOW_ISO,
                    )
                })
                .collect()
        };

        let r9 = aggregate_stats(
            &make_n(9),
            &HashMap::new(),
            &json!({}),
            Some("build"),
            30,
            NOW_EPOCH,
            NOW_ISO.to_string(),
        );
        assert_eq!(r9.groups.len(), 1);
        assert_eq!(r9.groups[0].samples, 9);
        assert!(!r9.groups[0].sample_sufficient);
        assert!(r9.render_human().contains("样本不足 (<10)"));

        let r10 = aggregate_stats(
            &make_n(10),
            &HashMap::new(),
            &json!({}),
            Some("build"),
            30,
            NOW_EPOCH,
            NOW_ISO.to_string(),
        );
        assert_eq!(r10.groups.len(), 1);
        assert_eq!(r10.groups[0].samples, 10);
        assert!(r10.groups[0].sample_sufficient);
        assert!(!r10.render_human().contains("样本不足"));
    }

    #[test]
    fn first_pass_rework_and_percentiles_exact() {
        let mut entries = Vec::new();
        // 10 finished runs with elapsed [10, 20, ..., 100]:
        // 6 first-pass (rework=0, delivered/applied/answered)
        // 2 reworked success (rework=1, delivered)
        // 1 failed without rework (rework=0, failed)
        // 1 rejected with rework (rework=2, rejected)
        // Plus 1 active running entry (must be excluded)
        let specs = [
            ("r1", "delivered", 0, 10),
            ("r2", "applied", 0, 20),
            ("r3", "answered", 0, 30),
            ("r4", "delivered", 0, 40),
            ("r5", "delivered", 0, 50),
            ("r6", "delivered", 0, 60),
            ("r7", "delivered", 1, 70),
            ("r8", "delivered", 1, 80),
            ("r9", "failed", 0, 90),
            ("r10", "rejected", 2, 100),
            ("r-active", "running", 0, 999),
        ];
        for (run, state, rework, elapsed) in specs {
            entries.push(mk_entry(
                run,
                Some("hard"),
                "solver",
                "codex/acme-x",
                "high",
                state,
                rework,
                elapsed,
                Some(0.25),
                NOW_ISO,
            ));
        }

        let report = aggregate_stats(
            &entries,
            &HashMap::new(),
            &json!({}),
            Some("hard"),
            30,
            NOW_EPOCH,
            NOW_ISO.to_string(),
        );
        assert_eq!(report.groups.len(), 1);
        let g = &report.groups[0];
        assert_eq!(g.samples, 10);
        assert!(g.sample_sufficient);
        assert_eq!(g.first_pass_count, 6);
        assert!((g.first_pass_rate - 0.6).abs() < 1e-12);
        assert_eq!(g.rework_count, 3);
        assert!((g.rework_rate - 0.3).abs() < 1e-12);
        // Nearest-rank on [10..=100] (n=10): P50 -> rank 5 = 50, P90 -> rank 9 = 90.
        assert_eq!(g.elapsed_p50_secs, Some(50));
        assert_eq!(g.elapsed_p90_secs, Some(90));
    }

    #[test]
    fn cost_aggregation_fail_closed_and_usage_left_join() {
        let usage_text = [
            // r-join-ok: two rounds both known -> 0.12 + 0.08 = 0.20
            r#"{"runId":"r-join-ok","costStatus":"known","estimatedCostUsd":0.12}"#,
            r#"{"runId":"r-join-ok","costStatus":"known","estimatedCostUsd":0.08}"#,
            // r-join-partial: round 1 known, round 2 unknown -> entire run fail-closed unknown!
            r#"{"runId":"r-join-partial","costStatus":"known","estimatedCostUsd":0.50}"#,
            r#"{"runId":"r-join-partial","costStatus":"unknown","estimatedCostUsd":null}"#,
        ]
        .join("\n");
        let usage_costs = parse_usage_run_costs_from_text(&usage_text);
        assert!((usage_costs["r-join-ok"].resolved_cost().unwrap() - 0.20).abs() < 1e-12);
        assert_eq!(usage_costs["r-join-partial"].resolved_cost(), None);

        let entries = vec![
            // Direct known cost in history: 0.40
            mk_entry(
                "r-direct",
                Some("review"),
                "rev",
                "pi/acme-r1",
                "medium",
                "answered",
                0,
                15,
                Some(0.40),
                NOW_ISO,
            ),
            // Missing cost in history, filled by usage join: 0.20
            mk_entry(
                "r-join-ok",
                Some("review"),
                "rev",
                "pi/acme-r1",
                "medium",
                "answered",
                0,
                25,
                None,
                NOW_ISO,
            ),
            // Missing cost in history, usage join has 1 unknown round -> stays unknown
            mk_entry(
                "r-join-partial",
                Some("review"),
                "rev",
                "pi/acme-r1",
                "medium",
                "answered",
                0,
                35,
                None,
                NOW_ISO,
            ),
            // Missing cost everywhere -> stays unknown
            mk_entry(
                "r-none",
                Some("review"),
                "rev",
                "pi/acme-r1",
                "medium",
                "answered",
                0,
                45,
                None,
                NOW_ISO,
            ),
            // Separate bucket with ALL unknown costs
            mk_entry(
                "r-all-unk",
                Some("design"),
                "des",
                "pi/acme-d1",
                "high",
                "answered",
                0,
                60,
                None,
                NOW_ISO,
            ),
        ];

        let report = aggregate_stats(
            &entries,
            &usage_costs,
            &json!({}),
            None,
            30,
            NOW_EPOCH,
            NOW_ISO.to_string(),
        );
        let rev = report
            .groups
            .iter()
            .find(|g| g.class == "review")
            .expect("review group");
        assert_eq!(rev.samples, 4);
        assert_eq!(rev.known_cost_samples, 2);
        assert_eq!(rev.unknown_cost_samples, 2);
        // Must average over known_cost_samples (0.40 + 0.20) / 2 = 0.30, NEVER / 4 = 0.15!
        assert!((rev.total_cost_usd.unwrap() - 0.60).abs() < 1e-12);
        assert!((rev.avg_cost_usd.unwrap() - 0.30).abs() < 1e-12);

        let des = report
            .groups
            .iter()
            .find(|g| g.class == "design")
            .expect("design group");
        assert_eq!(des.known_cost_samples, 0);
        assert_eq!(des.unknown_cost_samples, 1);
        assert_eq!(des.avg_cost_usd, None);
        assert_eq!(des.total_cost_usd, None);
        assert!(report.render_human().contains("| unknown |"));
    }

    #[test]
    fn window_filter_and_unclassified_handling() {
        let entries = vec![
            // Inside 30-day window (2026-12-10)
            mk_entry(
                "r-in",
                Some("build"),
                "b",
                "agy/m1",
                "medium",
                "delivered",
                0,
                10,
                Some(0.1),
                "2026-12-10T00:00:00Z",
            ),
            // Outside 30-day window (2026-10-01)
            mk_entry(
                "r-old",
                Some("build"),
                "b",
                "agy/m1",
                "medium",
                "delivered",
                0,
                10,
                Some(0.1),
                "2026-10-01T00:00:00Z",
            ),
            // Missing class inside window -> (unclassified)
            mk_entry(
                "r-unclass",
                None,
                "b",
                "agy/m1",
                "medium",
                "delivered",
                0,
                10,
                None,
                "2026-12-12T00:00:00Z",
            ),
        ];

        let all = aggregate_stats(
            &entries,
            &HashMap::new(),
            &json!({}),
            None,
            30,
            NOW_EPOCH,
            NOW_ISO.to_string(),
        );
        assert_eq!(all.unclassified_samples, 1);
        assert_eq!(all.groups.len(), 2);
        assert_eq!(all.groups[0].class, "build");
        assert_eq!(all.groups[0].samples, 1);
        assert_eq!(all.groups[1].class, UNCLASSIFIED_CLASS);
        assert_eq!(all.groups[1].samples, 1);

        let only_build = aggregate_stats(
            &entries,
            &HashMap::new(),
            &json!({}),
            Some("build"),
            30,
            NOW_EPOCH,
            NOW_ISO.to_string(),
        );
        assert_eq!(only_build.unclassified_samples, 0);
        assert_eq!(only_build.groups.len(), 1);
        assert_eq!(only_build.groups[0].samples, 1);
    }

    #[test]
    fn parse_args_rejects_invalid_inputs() {
        let ok = parse_args(&[
            "--class".into(),
            "build".into(),
            "--days".into(),
            "14".into(),
            "--json".into(),
        ])
        .unwrap();
        assert_eq!(ok.class_filter.as_deref(), Some("build"));
        assert_eq!(ok.days, 14);
        assert!(ok.json_out);

        assert!(parse_args(&["--days".into(), "0".into()]).is_err());
        assert!(parse_args(&["--days=-3".into()]).is_err());
        assert!(parse_args(&["--days".into(), "abc".into()]).is_err());
        assert!(parse_args(&["--class".into(), "invalid".into()]).is_err());
        assert!(parse_args(&["--unknown".into()]).is_err());
    }

    #[test]
    fn strictly_read_only_leaves_fit_and_config_bytes_untouched() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp = std::env::temp_dir().join(format!("rway-fit-stats-ro-{nonce}"));
        let hist_dir = tmp.join("history").join("repo-0123456789ab");
        fs::create_dir_all(&hist_dir).unwrap();

        let fit_path = tmp.join("fit.json");
        let config_path = tmp.join("config.json");
        let usage_path = tmp.join("agy-usage.jsonl");

        let fit_bytes = br#"{"build":{"builder":{"verdict":"first","note":"manual 80-char verdict","date":"2026-12-01"}}}"#;
        let config_bytes = br#"{"models":{"builder":{"model":"agy/acme-v1","thinking":"medium"}}}"#;
        fs::write(&fit_path, fit_bytes).unwrap();
        fs::write(&config_path, config_bytes).unwrap();

        let mut hist_lines = Vec::new();
        for i in 0..12 {
            hist_lines.push(
                json!({
                    "runId": format!("ro-{i}"),
                    "run": format!("ro-{i}"),
                    "class": "build",
                    "alias": "builder",
                    "model": "agy/acme-v1",
                    "thinking": "medium",
                    "state": "delivered",
                    "reworkCount": 0,
                    "elapsedSeconds": 30 + i,
                    "estimatedCostUsd": 0.10,
                    "costStatus": "known",
                    "finishedAt": NOW_ISO
                })
                .to_string(),
            );
        }
        fs::write(hist_dir.join("history.jsonl"), hist_lines.join("\n")).unwrap();
        fs::write(&usage_path, "").unwrap();

        let parsed = parse_args(&["--class".into(), "build".into(), "--days".into(), "30".into()])
            .unwrap();
        let report = build_report_from_paths(
            &tmp.join("history"),
            &usage_path,
            &fit_path,
            &parsed,
            NOW_EPOCH,
            NOW_ISO.to_string(),
        )
        .unwrap();

        assert_eq!(report.groups.len(), 1);
        assert_eq!(report.groups[0].samples, 12);
        assert!(report.groups[0].sample_sufficient);
        assert_eq!(
            report.groups[0]
                .manual_fit
                .as_ref()
                .map(|m| m.note.as_str()),
            Some("manual 80-char verdict")
        );

        // Byte-for-byte unchanged
        assert_eq!(fs::read(&fit_path).unwrap(), fit_bytes);
        assert_eq!(fs::read(&config_path).unwrap(), config_bytes);
        let _ = fs::remove_dir_all(&tmp);
    }
}
