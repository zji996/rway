use crate::agents::{self, agent_identity, missing_tools, nesting_error, session_file};
use crate::common::*;
use crate::route;
use crate::runs::{self, active, agent_alive, all_runs, state};
use crate::{models, worktree};
use serde_json::{json, Value};
use std::env;
use std::fs::{self, File};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Default, Clone)]
pub struct Options {
    pub words: Vec<String>,
    pub prompt: Option<String>,
    pub prompt_file: Option<String>,
    pub agent: String,
    pub tier: Option<String>,
    pub tier_inferred: bool,
    pub model_name: Option<String>,
    pub overflow: Option<String>,
    pub thinking_cli: Option<String>,
    pub class: Option<String>,
    pub class_inferred: bool,
    pub class_inferred_paths: Option<(usize, usize)>,
    pub class_model_picked: bool,
    pub class_model_fallback: Option<String>,
    pub route_decision: Option<Value>,
    pub route_config_digest: Option<String>,
    pub agent_pinned: bool,
    /// The model came from a tier rather than `--model` or the run being continued,
    /// so `launch` may pick again once it counts the machine's runs (`maxActive`).
    pub tier_picked: bool,
    pub name: Option<String>,
    pub workdir: Option<String>,
    pub images: Vec<String>,
    pub share: Vec<String>,
    pub protect: Vec<String>,
    pub allow: Vec<String>,
    pub when_done: bool,
    pub now: bool,
    pub protect_reasons: std::collections::BTreeMap<String, String>,
    pub read_only: bool,
    pub shell: bool,
    pub in_place: bool,
    pub worktree: bool,
    pub accept: Option<String>,
    pub accept_set: bool,
    pub accept_also: Vec<String>,
    pub hide_accept: bool,
    pub accept_timeout: Option<String>,
    pub evidence: Option<String>,
    pub evidence_set: bool,
    pub evidence_timeout: Option<String>,
    pub timeout: Option<String>,
    pub retries: i64,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub review_model: Option<String>,
    pub review_full: bool,
    pub thinking: Option<String>,
    pub parallel: bool,
    pub fresh: bool,
    pub sync: bool,
    pub sync_agent: bool,
    pub no_sync: bool,
    pub wait: bool,
    pub max: Option<f64>,
    pub progress: bool,
    pub full: bool,
    pub run: Option<String>,
    pub in_run: Option<String>,
    pub verify_fixes: Option<String>,
    pub minor: bool,
    pub over_limit: Option<String>,
    pub rework: Option<Value>,
    pub max_answer: Option<u64>,
    pub work: Vec<String>,
    pub card: Option<String>,
    pub no_card: bool,
    pub no_remote: bool,
    pub gpu: Option<String>,
    pub no_gpu: bool,
    pub no_brief_check: bool,
    pub no_scout: bool,
    pub map: Option<String>,
    pub brief_checked: bool,
}
impl Options {
    pub fn new() -> Self {
        Self {
            retries: 1,
            ..Default::default()
        }
    }

    fn append_accept(&mut self) {
        if !self.accept_also.is_empty() {
            let commands = self
                .accept
                .iter()
                .chain(self.accept_also.iter())
                .filter(|command| !command.is_empty())
                .map(String::as_str)
                .collect::<Vec<_>>();
            self.accept = Some(commands.join(" && ")).filter(|command| !command.is_empty());
        }
    }
}
pub(crate) fn launch_valid_flags(reply: bool, collect: bool) -> Vec<&'static str> {
    let mut flags = vec![
        "--prompt",
        "--prompt-file",
        "--tier",
        "--name",
        "--image",
        "--allow",
        "--accept",
        "--accept-also",
        "--no-accept",
        "--hide-accept",
        "--accept-timeout",
        "--evidence",
        "--no-evidence",
        "--evidence-timeout",
        "--no-remote",
        "--gpu",
        "--no-gpu",
        "--no-brief-check",
        "--timeout",
        "--max-answer",
        "--model",
        "--review-model",
        "--review-full",
        "--thinking",
        "--overflow",
        "--work",
        "--json",
    ];
    if reply {
        flags.extend_from_slice(&[
            "--fresh",
            "--sync",
            "--sync=agent",
            "--no-sync",
            "--wait",
            "--when-done",
            "--now",
            "--minor",
            "--over-limit",
        ]);
    } else {
        flags.extend_from_slice(&[
            "--workdir",
            "--share",
            "--read-only",
            "--shell",
            "--in-place",
            "--worktree",
            "--in",
            "--verify-fixes",
            "--protect",
            "--protect-reason",
            "--retries",
            "--provider",
            "--class",
            "--no-scout",
            "--map",
            "--allow-parallel-writes",
            "--card",
            "--no-card",
        ]);
    }
    if collect {
        flags.extend_from_slice(&["--max", "--progress", "--full"]);
    }
    flags
}

pub fn parse_launch(args: &[String], reply: bool, collect: bool) -> Res<Options> {
    let cmd_name = if reply {
        "reply"
    } else if collect {
        "run"
    } else {
        "start"
    };
    let mut o = Options::new();
    let mut no_accept = false;
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        let (key, inline) = if a.starts_with("--") {
            a.split_once('=')
                .map_or((a.as_str(), None), |(k, v)| (k, Some(v)))
        } else {
            (a.as_str(), None)
        };
        if reply
            && [
                "--workdir",
                "--read-only",
                "--in-place",
                "--worktree",
                "--in",
                "--verify-fixes",
                "--share",
                "--protect",
                "--protect-reason",
                "--retries",
                "--provider",
                "--map",
                "--allow-parallel-writes",
                "--card",
                "--no-card",
            ]
            .contains(&key)
        {
            return Err(unrecognized_arg(a, &launch_valid_flags(reply, collect), cmd_name));
        }
        if !reply && key == "--over-limit" {
            return Err(unrecognized_arg(a, &launch_valid_flags(reply, collect), cmd_name));
        }
        if key == "--protect-reason" {
            if inline.is_some() || i + 2 >= args.len() {
                return Err("--protect-reason expects PATH REASON as two arguments".into());
            }
            let mut paths = vec![args[i + 1].clone()];
            normalize_protect(&mut paths)?;
            let path = paths.remove(0);
            let reason = args[i + 2].clone();
            if reason.trim().is_empty() {
                return Err("--protect-reason requires a non-empty reason".into());
            }
            if o.protect_reasons
                .get(&path)
                .is_some_and(|old| old != &reason)
            {
                return Err(format!("conflicting protection reasons for {path}"));
            }
            o.protect.push(path.clone());
            o.protect_reasons.insert(path, reason);
            i += 3;
            continue;
        }
        let takes = [
            "--prompt",
            "--prompt-file",
            "--agent",
            "--tier",
            "--name",
            "--workdir",
            "--image",
            "--share",
            "--protect",
            "--allow",
            "--accept",
            "--accept-also",
            "--accept-timeout",
            "--evidence",
            "--evidence-timeout",
            "--timeout",
            "--max-answer",
            "--retries",
            "--provider",
            "--model",
            "--review-model",
            "--thinking",
            "--class",
            "--overflow",
            "--max",
            "--after",
            "--in",
            "--verify-fixes",
            "--map",
            "--over-limit",
            "--work",
            "--card",
            "--gpu",
        ]
        .contains(&key);
        if takes {
            let v = if let Some(v) = inline {
                v.to_string()
            } else {
                i += 1;
                if i == args.len() {
                    return Err(format!("argument {a}: expected one argument"));
                }
                args[i].clone()
            };
            match key {
                "--prompt" => o.prompt = Some(v),
                "--prompt-file" => o.prompt_file = Some(v),
                "--agent" => {
                    return Err(format!(
                        "--agent was removed in 6.0: delegate runs Pi only; pick its model with --tier or --model (got --agent {v})"
                    ))
                }
                "--tier" => o.tier = Some(v),
                "--overflow" => {
                    if !["queue", "next"].contains(&v.as_str()) {
                        return Err("--overflow must be next|queue".into());
                    }
                    o.overflow = Some(v);
                },
                "--name" => o.name = Some(v),
                "--workdir" => o.workdir = Some(v),
                "--image" => o.images.push(v),
                "--share" if !reply => o.share.push(v),
                "--protect" => o.protect.push(v),
                "--allow" => o.allow.push(v),
                "--accept" => {
                    o.accept_set = true;
                    o.accept = Some(v)
                }
                "--accept-also" => o.accept_also.push(v),
                "--accept-timeout" => o.accept_timeout = Some(v),
                "--evidence" => {
                    o.evidence_set = true;
                    o.evidence = Some(v);
                }
                "--evidence-timeout" => o.evidence_timeout = Some(v),
                "--timeout" => o.timeout = Some(v),
                "--max-answer" => {
                    o.max_answer = Some(
                        v.parse::<u64>()
                            .ok()
                            .filter(|n| *n > 0)
                            .ok_or("--max-answer must be a positive integer")?,
                    )
                }
                "--retries" => {
                    o.retries = v.parse().map_err(|_| "invalid --retries".to_string())?
                }
                "--provider" => o.provider = Some(v),
                "--model" => o.model = Some(v),
                "--review-model" => { models::validate_model(&v)?; o.review_model = Some(v); }
                "--class" => { crate::fit::validate_class(&v)?; o.class = Some(v); },
                "--thinking" => { models::validate_thinking(&v)?; o.thinking = Some(v.clone()); o.thinking_cli = Some(v); },
                "--max" => o.max = Some(seconds(&v)?),
                "--after" => {
                    return Err("--after was removed in 6.22.0: wait for the upstream run and start the next step directly".into())
                }
                "--in" => o.in_run = Some(v),
                "--verify-fixes" if !reply => {
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        return Err("--verify-fixes requires a non-empty previous review run id".into());
                    }
                    o.verify_fixes = Some(trimmed.to_string());
                }
                "--map" if !reply => o.map = Some(v),
                "--over-limit" if reply => o.over_limit = Some(v),
                "--work" => {
                    let mut pushed = false;
                    for part in v.split(',') {
                        let trimmed = part.trim();
                        if !trimmed.is_empty() {
                            pushed = true;
                            if !o.work.iter().any(|existing| existing == trimmed) {
                                o.work.push(trimmed.to_string());
                            }
                        }
                    }
                    if !pushed {
                        return Err(
                            "--work requires at least one work id (e.g. W001 or W001,W002)".into(),
                        );
                    }
                }
                "--gpu" => {
                    let trimmed = v.trim();
                    if trimmed.is_empty() {
                        return Err("--gpu requires a non-empty node id, tag, or 'auto'".into());
                    }
                    o.gpu = Some(trimmed.to_string());
                }
                "--card" if !reply => {
                    let trimmed = v.trim();
                    let opt_key = trimmed.split_once('=').map_or(trimmed, |(k, _)| k);
                    if inline.is_none()
                        && (trimmed.starts_with("--")
                            || launch_valid_flags(reply, collect).contains(&opt_key))
                    {
                        return Err(format!(
                            "--card requires a title (got option '{v}'); pass --card \"<title>\" or omit --card to auto-title"
                        ));
                    }
                    if trimmed.is_empty() {
                        return Err("--card requires a non-empty title".into());
                    }
                    o.card = Some(v);
                }
                _ => {}
            }
        } else {
            match a.as_str() {
                "--read-only" => o.read_only = true,
                "--shell" => o.shell = true,
                "--in-place" => o.in_place = true,
                "--worktree" => o.worktree = true,
                "--hide-accept" => o.hide_accept = true,
                "--no-accept" => {
                    no_accept = true;
                    o.accept_set = true;
                    o.accept = None;
                }
                "--no-evidence" => {
                    o.evidence_set = true;
                    o.evidence = None;
                }
                "--no-remote" => o.no_remote = true,
                "--no-gpu" => o.no_gpu = true,
                "--no-brief-check" => o.no_brief_check = true,
                "--no-scout" => o.no_scout = true,
                "--no-card" if !reply => o.no_card = true,
                "--review-full" => o.review_full = true,
                "--allow-parallel-writes" => o.parallel = true,
                "--fresh" => o.fresh = true,
                "--sync" if reply => o.sync = true,
                "--sync=agent" if reply => {
                    o.sync = true;
                    o.sync_agent = true;
                }
                "--no-sync" if reply => o.no_sync = true,
                "--wait" if reply => o.wait = true,
                "--when-done" if reply => o.when_done = true,
                "--now" if reply => o.now = true,
                "--json" => crate::output::enable_json(),
                "--minor" if reply => o.minor = true,
                "--progress" => o.progress = true,
                "--full" => o.full = true,
                "--" => {
                    if reply && o.run.is_none() {
                        if let Some(run) = args.get(i + 1) {
                            o.run = Some(run.clone());
                            o.words.extend_from_slice(&args[i + 2..]);
                        }
                    } else {
                        o.words.extend_from_slice(&args[i + 1..]);
                    }
                    break;
                }
                x if x.starts_with('-') => {
                    return Err(unrecognized_arg(
                        x,
                        &launch_valid_flags(reply, collect),
                        cmd_name,
                    ));
                }
                _ => {
                    if reply && o.run.is_none() {
                        o.run = Some(a.clone());
                    } else {
                        o.words.push(a.clone());
                    }
                }
            }
        }
        i += 1;
    }
    if no_accept && !o.accept_also.is_empty() {
        return Err("--no-accept and --accept-also contradict each other".into());
    }
    if o.sync && o.no_sync {
        return Err("--sync and --no-sync are exclusive".into());
    }
    if o.now && o.when_done {
        return Err("--now and --when-done are mutually exclusive".into());
    }
    if o.gpu.is_some() && o.no_gpu {
        return Err("--gpu and --no-gpu cannot be combined".into());
    }
    if reply {
        if o.run.is_none() {
            return Err("reply requires run".into());
        }
        if o.workdir.is_some()
            || o.read_only
            || o.in_place
            || o.worktree
            || o.parallel
            || o.provider.is_some()
            || o.in_run.is_some()
            || o.verify_fixes.is_some()
        {
            return Err("unrecognized reply option".into());
        }
    } else if o.fresh || o.sync || o.no_sync || o.wait {
        return Err("--fresh, --sync, --no-sync and --wait are only for reply".into());
    }
    if o.in_run.is_some() && !o.read_only && o.tier.as_deref() != Some("review") {
        return Err("--in requires --read-only".into());
    }
    if o.in_run.is_some() && o.in_place {
        return Err("--in and --in-place contradict each other".into());
    }
    if o.verify_fixes.is_some() {
        let is_review_tier = o.tier.as_deref() == Some("review");
        if o.tier.as_deref() == Some("scout") {
            return Err("--verify-fixes cannot combine with --tier scout".into());
        }
        if !o.read_only && !is_review_tier {
            return Err("--verify-fixes requires --read-only or --tier review".into());
        }
        if o.in_place {
            return Err("--verify-fixes and --in-place are mutually exclusive; incremental re-review requires an isolated snapshot".into());
        }
        if o.map.is_some() {
            return Err("--verify-fixes and --map are mutually exclusive".into());
        }
    }
    if o.card.is_some() && !o.work.is_empty() {
        return Err("--card and --work are mutually exclusive; pass --name \"<title>\" to name the run".into());
    }
    if o.card.is_some() && o.no_card {
        return Err("--card and --no-card are mutually exclusive".into());
    }
    if o.card.is_some() && o.read_only {
        return Err("--card is only for write tasks (cannot combine with --read-only); pass --name \"<title>\" to name the run".into());
    }
    if (!collect || (reply && !o.wait)) && (o.max.is_some() || o.progress || o.full) {
        return Err("unrecognized collecting option".into());
    }
    if o.tier
        .as_deref()
        .is_some_and(|t| !agents::ALL_TIERS.contains(&t))
    {
        return Err("argument --tier: invalid choice".into());
    }
    if let Some(model) = &o.model {
        models::validate_model(model)?;
    }
    if !(0..=3).contains(&o.retries) {
        return Err("argument --retries: invalid choice".into());
    }
    if let Some(t) = &o.accept_timeout {
        seconds(t)?;
    }
    if let Some(t) = &o.evidence_timeout {
        seconds(t)?;
    }
    if let Some(t) = &o.timeout {
        seconds(t)?;
    }
    Ok(o)
}
pub const WRITE_BOUNDARY: &str = "只在当前工作目录内改文件；提示里出现的其他绝对路径只读";
const READS_ONLY: &str = "scout and review tiers only read; writes require --tier write or --model";
fn choose_tier(o: &mut Options) -> Res<()> {
    o.agent = agents::AGENT.into();
    if o.tier
        .as_deref()
        .is_some_and(|t| ["scout", "review"].contains(&t))
    {
        o.read_only = true;
    }
    if o.card.is_some() && o.read_only {
        return Err("--card is only for write tasks (cannot combine with --read-only or --tier scout|review); pass --name \"<title>\" to name the run".into());
    }
    if o.shell && !o.read_only {
        return Err("--shell requires --read-only or --tier scout|review".into());
    }
    if o.verify_fixes.is_some() {
        if o.tier.as_deref() == Some("scout") {
            return Err("--verify-fixes cannot combine with --tier scout".into());
        }
        if !o.read_only {
            return Err("--verify-fixes requires --read-only or --tier review".into());
        }
    }
    if o.model.is_some() {
        o.agent_pinned = true;
        return Ok(());
    }
    if o.tier.is_none() {
        o.tier = Some(models::infer(o.read_only).into());
        o.tier_inferred = true;
    }
    if !o.read_only
        && o.tier
            .as_deref()
            .is_some_and(|t| ["scout", "review"].contains(&t))
    {
        return Err(READS_ONLY.into());
    }
    Ok(())
}

fn require_models(config: &Value, listed: &[models::PiModel]) -> Res<Value> {
    let mut result = json!({});
    for tier in agents::TIERS {
        match models::pick(config, tier, None, listed, agents::local_clock(), &|_| 0) {
            Ok(pick) => result[tier] = json!(pick.model),
            Err(error) => {
                return Err(format!(
                    "model tiers not configured or invalid: {tier}: {error}\n{}",
                    agents::tiers_guide(config)
                ))
            }
        }
    }
    Ok(result)
}

/// Thinking override from CLI `--thinking`, falling back to `--class` default thinking
/// (`build|review` -> `medium`, `hard|design` -> `high`) when no explicit `--thinking` was given.
fn effective_thinking_override(o: &Options) -> Option<&str> {
    o.thinking_cli
        .as_deref()
        .or_else(|| o.class.as_deref().and_then(crate::fit::default_thinking))
}

/// Infer `--class design` when no `--class` was passed and strictly more than half
/// of deduplicated repository paths in the brief fall under `.delegate.json` `designPaths`.
/// Only matches paths, never keywords. Returns `Some((matched, total))` on match.
fn infer_design_class(prompt: &str, repo: &Path, config: &Value) -> Option<(usize, usize)> {
    let prefixes = config.get("designPaths").and_then(Value::as_array)?;
    let prefixes: Vec<&str> = prefixes
        .iter()
        .filter_map(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .collect();
    if prefixes.is_empty() {
        return None;
    }
    let tokens = crate::brief_check::extract_repo_path_tokens(prompt, repo);
    let total = tokens.len();
    if total == 0 {
        return None;
    }
    let matched = tokens
        .iter()
        .filter(|cand| prefixes.iter().any(|pref| area_prefix_matches(cand, pref)))
        .count();
    if matched > 0 && matched * 2 > total {
        Some((matched, total))
    } else {
        None
    }
}

fn format_model_display(o: &Options, tier_config: &Value) -> String {
    let model = o.model.as_deref().unwrap_or("（后端默认）");
    let alias_input = o.model_name.as_deref().unwrap_or(model);
    let resolved_alias = models::selected_alias(alias_input, tier_config);
    let model_cost = models::model_cost(alias_input, tier_config);
    match model_cost {
        Some(cost) if resolved_alias != model => format!("{resolved_alias}〔{cost}〕（{model}）"),
        Some(cost) => format!("{model}〔{cost}〕"),
        None => model.to_string(),
    }
}

/// Resolve explicit identity independently of purpose, then choose thinking.
fn apply_tier_model(o: &mut Options, config: &Value) -> Res<Value> {
    let listed = agents::pi_models();
    let models = require_models(config, &listed)?;
    let thinking_override = effective_thinking_override(o).map(str::to_string);
    let env_thinking = setting("THINKING", "");
    let explicit_thinking = (!env_thinking.is_empty())
        .then_some(env_thinking.as_str())
        .or(o.thinking_cli.as_deref());
    let effective_thinking_with_env = (!env_thinking.is_empty())
        .then_some(env_thinking.as_str())
        .or(thinking_override.as_deref());
    let eff_cfg = route::effective_config(config);
    let avail = route::live_availability(&[]);
    o.class_model_picked = false;
    o.class_model_fallback = None;
    o.route_decision = None;
    o.route_config_digest = Some(route::config_digest(&eff_cfg));
    if o.agent_pinned {
        let name = o.model.as_deref().unwrap_or("").to_string();
        let model = models::resolve_model(&name, config, &listed)?;
        let normalized = models::normalize_model_name(&name, config).to_string();
        o.model_name = Some(normalized.clone());
        o.thinking = models::thinking(thinking_override.as_deref(), &json!(normalized), config)?;
        o.model = Some(model);
        let mut req = route::RouteRequest::new(
            route::RoutePurpose::Launch,
            route::RouteTarget::ExplicitModel(normalized.clone()),
        );
        req.thinking = effective_thinking_with_env.map(str::to_string);
        let dec = route::resolve(&req, &eff_cfg, &avail).ok().or_else(|| {
            let alias = models::selected_alias(&normalized, config);
            let mut alias_req = route::RouteRequest::new(
                route::RoutePurpose::Launch,
                route::RouteTarget::ExplicitModel(alias.into()),
            );
            alias_req.thinking = effective_thinking_with_env.map(str::to_string);
            route::resolve(&alias_req, &eff_cfg, &avail).ok()
        });
        o.route_decision = dec.map(|d| d.summary_value());
    } else if let Some((class_name, raw_val)) = o.class.as_deref().and_then(|class| {
        config
            .get("classModels")
            .and_then(|m| m.get(class))
            .map(|v| (class, v))
    }) {
        let parsed_ref =
            models::ModelOrRoleRef::from_value(raw_val, &format!("classModels.{class_name}"))
                .map_err(|e| format!("classModels.{class_name}: {e}"))?;
        let mut req = route::RouteRequest::new(
            route::RoutePurpose::Launch,
            route::RouteTarget::Class(class_name.into()),
        );
        req.thinking = explicit_thinking.map(str::to_string);
        match parsed_ref {
            models::ModelOrRoleRef::Role(_) => {
                if !o.images.is_empty() {
                    req.required_modalities.push("image".to_string());
                }
                let dec = route::resolve(&req, &eff_cfg, &avail)
                    .map_err(|err| route::format_no_eligible_error(&err))?;
                let model = models::resolve_model(&dec.model_id, config, &listed)
                    .map_err(|e| format!("classModels.{class_name}: {e}"))?;
                o.model_name = Some(dec.alias.clone());
                o.thinking = dec.thinking.clone();
                o.model = Some(model);
                o.class_model_picked = true;
                o.tier_picked = false;
                o.route_decision = Some(dec.summary_value());
            }
            models::ModelOrRoleRef::Alias(configured) => {
                match route::resolve(&req, &eff_cfg, &avail) {
                    Ok(dec) => {
                        let model = models::resolve_model(&dec.model_id, config, &listed)
                            .map_err(|e| format!("classModels.{class_name}: {e}"))?;
                        let normalized = models::normalize_model_name(&configured, config);
                        o.model_name = Some(normalized.into());
                        o.thinking = dec.thinking.clone();
                        o.model = Some(model);
                        o.class_model_picked = true;
                        o.tier_picked = false;
                        o.route_decision = Some(dec.summary_value());
                    }
                    Err(_) => {
                        // Legacy compatibility fallback for non-exact substring alias references.
                        let model = models::resolve_model(&configured, config, &listed)
                            .map_err(|e| format!("classModels.{class_name}: {e}"))?;
                        let normalized = models::normalize_model_name(&configured, config);
                        o.model_name = Some(normalized.into());
                        o.thinking = models::thinking(
                            thinking_override.as_deref(),
                            &json!(normalized),
                            config,
                        )?;
                        o.model = Some(model);
                        o.class_model_picked = true;
                        o.tier_picked = false;
                    }
                }
            }
        }
    } else {
        let tier = o.tier.as_deref().unwrap_or("review");
        let pick = models::pick(
            config,
            tier,
            thinking_override.as_deref(),
            &listed,
            agents::local_clock(),
            &|_| 0,
        )?;
        o.model_name = Some(pick.name);
        o.model = Some(pick.model);
        o.thinking = pick.thinking;
        o.tier_picked = true;
        let mut req = route::RouteRequest::new(
            route::RoutePurpose::Launch,
            route::RouteTarget::Tier(tier.into()),
        );
        req.thinking = effective_thinking_with_env.map(str::to_string);
        if let Ok(dec) = route::resolve(&req, &eff_cfg, &avail) {
            o.route_decision = Some(dec.summary_value());
        }
        if o.class.as_deref() == Some("design") {
            let inferred_tag = if o.class_inferred { "（推断）" } else { "" };
            o.class_model_fallback = Some(format!(
                "类别 design{inferred_tag} 未配置 classModels.design，已退回 {tier} 档默认模型；可在 ~/.config/delegate/config.json 配置 classModels.design"
            ));
        }
    }
    Ok(models)
}

/// Under the start lock, count maxActive by resolved id and snapshot candidates for retry.
/// `listed` is pre-fetched outside `.start.lock` so no subprocess runs while holding the lock.
fn pick_tier_under_cap(
    o: &mut Options,
    extra: &mut Value,
    active_runs: &[PathBuf],
    listed: &[models::PiModel],
) -> Res<()> {
    let busy = active_runs
        .iter()
        .map(|run| s(&json(run.join("meta.json")), "model").to_string())
        .collect::<Vec<_>>();
    let running = |model: &str| busy.iter().filter(|m| *m == model).count();
    let config = &extra["tierConfig"];
    let tier = o.tier.as_deref().unwrap_or("review");
    let thinking_override = effective_thinking_override(o).map(str::to_string);
    let clock = agents::local_clock();
    let pick = models::pick(
        config,
        tier,
        thinking_override.as_deref(),
        listed,
        clock,
        &running,
    )?;
    if o.model.as_deref() != Some(&pick.model) {
        eprintln!(
            "{cli}: {tier} 档首选已到本机 maxActive 上限，改用 {}",
            pick.model, cli = crate::common::cli_name()
        );
    }
    o.model_name = Some(pick.name);
    o.model = Some(pick.model.clone());
    o.thinking = pick.thinking;
    let env_thinking = setting("THINKING", "");
    let eff_cfg = route::effective_config(config);
    let avail =
        route::availability_from_models(&busy, clock).with_live_cooldowns_in(&state_dir());
    let mut route_req = route::RouteRequest::new(
        route::RoutePurpose::Launch,
        route::RouteTarget::Tier(tier.into()),
    );
    route_req.thinking = (!env_thinking.is_empty())
        .then_some(env_thinking)
        .or(thinking_override.clone());
    match route::resolve(&route_req, &eff_cfg, &avail) {
        Ok(mut dec) if dec.model_id == pick.model => {
            if o.overflow.is_none() {
                if let Some(full_digest) = &o.route_config_digest {
                    dec.config_digest = full_digest.clone();
                }
            }
            o.route_decision = Some(dec.summary_value());
        }
        _ => {
            o.route_decision = None;
        }
    }
    extra["tierModels"] = agents::ALL_TIERS
        .iter()
        .map(|t| {
            let model = models::pick(config, t, None, listed, clock, &running)
                .map(|p| p.model)
                .unwrap_or_default();
            (t.to_string(), json!(model))
        })
        .collect::<serde_json::Map<_, _>>()
        .into();
    extra["tierCandidateIndex"] = json!(pick.index);
    extra["tierCandidates"] = json!(models::candidates(
        &extra["tierConfig"],
        tier,
        thinking_override.as_deref(),
        listed
    )?
    .iter()
    .map(models::Pick::value)
    .collect::<Vec<_>>());
    Ok(())
}
pub fn read_prompt(o: &mut Options) -> Res<String> {
    let prompt = if let Some(f) = &o.prompt_file {
        if f == "-" {
            let mut x = String::new();
            std::io::stdin()
                .read_to_string(&mut x)
                .map_err(|e| e.to_string())?;
            x
        } else {
            if !Path::new(f).is_file() {
                return Err(format!("prompt file does not exist: {f}"));
            }
            read(f)
        }
    } else {
        o.prompt
            .as_ref()
            .filter(|x| !x.is_empty())
            .cloned()
            .unwrap_or_else(|| o.words.join(" "))
    };
    if prompt.trim().is_empty() {
        return Err("empty prompt; pass --prompt-file, --prompt, or trailing text".into());
    }
    let mut seen_images = std::collections::HashSet::new();
    let mut deduped_images = Vec::with_capacity(o.images.len());
    for x in &o.images {
        if !Path::new(x).is_file() {
            return Err(format!("image does not exist: {x}"));
        }
        let canon: String = fs::canonicalize(x)
            .map_err(|e| e.to_string())?
            .to_string_lossy()
            .into();
        if seen_images.insert(canon.clone()) {
            deduped_images.push(canon);
        }
    }
    o.images = deduped_images;
    Ok(prompt)
}
const READ_ONLY_ZH: &str = "只读任务：不要创建、修改或删除任何文件；结束后会核对工作目录，改动不会被采纳，并会报告给委派方。用 delegate 委派子任务产生的记录在 git 忽略的目录里，不算改动，无需改动其存放位置。";
const READ_ONLY_EN: &str = "Read-only task: do not create, modify or delete files; the working directory is checked afterwards, and any change is reported to the delegator and never adopted. Records of subtasks delegated with delegate live in git-ignored directories and do not count; leave their location as it is.";

pub fn contract(
    prompt: &str,
    accept: Option<&str>,
    read_only: bool,
    revoked: bool,
    protect: &[String],
    reasons: &std::collections::BTreeMap<String, String>,
) -> String {
    let lang_sample = prompt
        .strip_prefix(FRESH_REPLY_HEADER)
        .unwrap_or(prompt)
        .replace("\n\n## 探路交接笔记\n", "\n\n");
    let zh = lang_sample.chars().any(|c| {
        (0x3040..=0x30ff).contains(&(c as u32)) || (0x4e00..=0x9fff).contains(&(c as u32))
    });
    let mut notes = vec![];
    if revoked {
        notes.push(if zh{"完成标准有变：之前给出的验收命令不再适用。"}else{"The definition of done has changed: the earlier acceptance command no longer applies."}.to_string());
    }
    if read_only {
        notes.push(if zh { READ_ONLY_ZH } else { READ_ONLY_EN }.to_string());
    }
    if let Some(a) = accept.filter(|x| !x.is_empty()) {
        let cmd = script().display().to_string();
        notes.push(if zh{format!("完成标准：你结束后，委派方会在工作目录中运行下面的命令，退出码为 0 即视为完成。\n\n```sh\n{a}\n```\n\n自己跑这条命令或其他耗时的检查时，前面加 `{cmd} lane`（如 `{cmd} lane {}`）：它与本机其他检查排队、一次只跑一个，排队时间不计入你的时限。",shell_quote(a))}else{format!("Definition of done: after you finish, the delegator runs this command in the working directory; exit code 0 counts as complete.\n\n```sh\n{a}\n```\n\nWhen you run this or another heavy check yourself, prefix it with `{cmd} lane` (e.g. `{cmd} lane {}`): it queues with the other checks on this machine, one at a time, and time spent queued does not count against your time limit.",shell_quote(a))});
    }
    if !protect.is_empty() {
        let paths = protect
            .iter()
            .map(|path| {
                reasons
                    .get(path)
                    .map_or_else(|| path.clone(), |reason| format!("{path}: {reason}"))
            })
            .collect::<Vec<_>>()
            .join("\n");
        notes.push(if zh {
            format!("受保护路径：{paths}。不要创建、修改或删除这些路径；结束后会核对改动，触及受保护路径的任务会被拒绝。")
        } else {
            format!("Protected paths: {paths}. Do not create, modify, or delete these paths; changes to protected paths will reject the run.")
        });
        notes.push(if zh {
            "若正确完成任务必须修改受保护路径，停止该实现路线，报告路径、必要修改和原因，等待主控处理；不得为避开保护而迁移、复制逻辑或削弱测试。"
        } else {
            "If completing the task correctly requires changing a protected path, stop that implementation route, report the path, necessary changes and reason, and wait for the delegator. Do not move or copy logic or weaken tests to bypass protection."
        }.to_string());
    }
    if notes.is_empty() {
        prompt.into()
    } else {
        format!(
            "{}\n\n---\n{}\n",
            prompt.trim_end_matches('\n'),
            notes.join("\n\n")
        )
    }
}
pub(crate) fn normalize_protect(paths: &mut Vec<String>) -> Res<()> {
    for path in paths.iter_mut() {
        let directory = path.ends_with('/');
        let components = Path::new(path.as_str()).components().collect::<Vec<_>>();
        if components.is_empty()
            || components
                .iter()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            return Err(format!(
                "--protect requires a repository-relative file or directory: {path}"
            ));
        }
        let normalized = components
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        *path = normalized;
        if directory {
            path.push('/');
        }
    }
    paths.sort();
    paths.dedup();
    Ok(())
}
/// A name is typed again in later commands: stop at the first clause, not at 40 characters of prose.
fn prompt_name(prompt: &str) -> String {
    let line = prompt
        .lines()
        .find(|s| !s.trim().is_empty())
        .unwrap_or("task")
        .trim()
        .trim_start_matches(['#', '*', '-', ' ']);
    let clause = line
        .split([
            '：', '，', '。', '；', '（', '(', ':', ',', ';', '、', '—', '`', '！', '？', '!', '?',
        ])
        .map(str::trim)
        // "目标：…" and "Goal: …" label the sentence; the name is what follows.
        .find(|part| {
            !part.is_empty()
                && !["目标", "任务", "背景", "goal", "task", "objective"]
                    .contains(&part.to_lowercase().as_str())
        })
        .unwrap_or(line);
    let mut name = String::new();
    for word in clause.split_whitespace() {
        let next = name.chars().count() + word.chars().count() + usize::from(!name.is_empty());
        if next > 24 {
            break;
        }
        if !name.is_empty() {
            name.push(' ');
        }
        name.push_str(word);
    }
    if name.is_empty() {
        name = clause.chars().take(24).collect();
    }
    if name.is_empty() {
        "task".into()
    } else {
        name
    }
}

/// Derive a concise, readable run display name from a `--card` title without
/// discarding everything after `:`/`：`/`-`, so parallel cards with a shared
/// prefix (e.g. `Batch 2: 修复A` vs `Batch 2: 修复B`) stay distinct.
fn card_run_name(title: &str) -> Option<String> {
    let line = title
        .lines()
        .find(|s| !s.trim().is_empty())?
        .trim()
        .trim_start_matches(['#', '*', '-', ' ']);
    let normalized = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if normalized.is_empty() {
        return None;
    }
    let clipped: String = normalized.chars().take(40).collect();
    let trimmed = clipped.trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed)
    }
}

fn work_run_name(work_id: &str, title: &str) -> Option<String> {
    let wid = work_id.trim();
    if wid.is_empty() {
        return None;
    }
    match card_run_name(title) {
        Some(t) => {
            let full = format!("{wid}-{t}");
            let clipped: String = full.chars().take(40).collect();
            let trimmed = clipped.trim().to_string();
            if trimmed.is_empty() {
                Some(wid.to_string())
            } else {
                Some(trimmed)
            }
        }
        None => Some(wid.to_string()),
    }
}

fn default_run_name(
    card: Option<&str>,
    work: Option<(&str, &str)>,
    prompt: &str,
) -> String {
    card.and_then(card_run_name)
        .or_else(|| work.and_then(|(id, title)| work_run_name(id, title)))
        .unwrap_or_else(|| prompt_name(prompt))
}

fn effective_defaults(o: &mut Options, config: &crate::config::Config) -> Value {
    let mut applied = json!({});
    let defaults = &config.value["defaults"];
    for key in [
        "worktree",
        "protect",
        "acceptAlso",
        "timeout",
        "evidence",
        "keepCommits",
    ] {
        let Some(v) = defaults.get(key) else { continue };
        let used = match key {
            "worktree" if !o.read_only && !o.in_place && !o.worktree => {
                o.worktree = v.as_bool().unwrap();
                true
            }
            "protect" if o.protect.is_empty() && !o.read_only => {
                o.protect = v
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                true
            }
            "acceptAlso"
                if !o.read_only
                    && o.accept_also.is_empty()
                    && !(o.accept_set && o.accept.is_none()) =>
            {
                o.accept_also = v
                    .as_array()
                    .unwrap()
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect();
                true
            }
            "timeout" if o.timeout.is_none() => {
                o.timeout = v.as_str().map(str::to_string);
                true
            }
            "evidence" if !o.read_only && !o.evidence_set => {
                o.evidence = v.as_str().map(str::to_string);
                true
            }
            _ => false,
        };
        if used {
            applied[key] = json!({"value":v,"source":config.origins["defaults"][key]});
        }
    }
    if !o.read_only && o.accept_timeout.is_none() {
        if let Some(v) = config.value.get("acceptTimeout") {
            o.accept_timeout = v.as_str().map(str::to_string);
            applied["acceptTimeout"] =
                json!({"value": v, "source": config.origins["acceptTimeout"]});
        }
    }
    applied
}

fn standing_text(config: &crate::config::Config, read_only: bool, deny: &Value) -> (String, Value) {
    let mut text = Vec::new();
    let mut sources = json!({});
    for key in ["all", if read_only { "readOnly" } else { "write" }] {
        let line = crate::config::text_lines(&config.value["standing"][key]);
        if !line.trim().is_empty() {
            text.push(line);
            sources[key] = config.origins["standing"][key].clone();
        }
    }
    let rules = deny
        .as_array()
        .into_iter()
        .flatten()
        .map(|r| {
            let cmd = r["argv"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(shell_quote)
                .collect::<Vec<_>>()
                .join(" ");
            format!(
                "{cmd}{}（{}）",
                if b(r, "exact") {
                    " [exact]"
                } else {
                    " [prefix]"
                },
                s(r, "hint").replace(['\n', '\r'], " ")
            )
        })
        .collect::<Vec<_>>();
    if !rules.is_empty() {
        text.push(format!("这些命令被拦截：{}", rules.join("；")));
        sources["agentDeny"] = config.origins["agentDeny"].clone();
    }
    (text.join("\n"), sources)
}

fn area_prefix_matches(candidate: &str, prefix_raw: &str) -> bool {
    let pref = prefix_raw.trim().trim_start_matches("./");
    if pref.is_empty() {
        return false;
    }
    if pref.contains('*') || pref.contains('?') {
        return worktree::matches_rule(candidate, &[pref.to_string()]);
    }
    let clean_cand = candidate.trim_start_matches("./").trim_end_matches('/');
    let clean_pref = pref.trim_end_matches('/');
    clean_cand == clean_pref
        || clean_cand
            .strip_prefix(clean_pref)
            .is_some_and(|rest| rest.starts_with('/'))
}

fn collect_area_prefixes(spec: &Value) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(p) = spec.get("paths") {
        match p {
            Value::String(s) => out.push(s.clone()),
            Value::Array(arr) => {
                for item in arr {
                    if let Some(s) = item.as_str() {
                        out.push(s.to_string());
                    }
                }
            }
            _ => {}
        }
    }
    if let Some(s) = spec.get("prefix").and_then(Value::as_str) {
        out.push(s.to_string());
    }
    out
}

fn read_l0_three_lines(repo: &Path, l0_raw: &str) -> Option<Vec<String>> {
    let l0_path = {
        let p = Path::new(l0_raw.trim());
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            repo.join(p)
        }
    };
    let text = fs::read_to_string(&l0_path).ok()?;
    let lines: Vec<String> = text
        .lines()
        .map(|l| l.trim_end_matches('\r'))
        .filter(|l| !l.trim().is_empty())
        .take(3)
        .map(str::to_string)
        .collect();
    (!lines.is_empty()).then_some(lines)
}

fn work_item_path_hints(item: &crate::work::WorkItem, repo: &Path) -> Vec<String> {
    let mut hints = std::collections::BTreeSet::new();
    for art in &item.artifacts {
        let clean = art.path.trim().trim_start_matches("./");
        if !clean.is_empty() {
            hints.insert(clean.to_string());
        }
    }
    for tok in crate::brief_check::extract_repo_path_tokens(&item.title, repo)
        .into_iter()
        .chain(crate::brief_check::extract_repo_path_tokens(&item.done_when, repo))
    {
        hints.insert(tok);
    }
    for f in &item.followups {
        for tok in crate::brief_check::extract_repo_path_tokens(&f.text, repo) {
            hints.insert(tok);
        }
    }
    if !item.brief.trim().is_empty() {
        let bpath = {
            let p = Path::new(item.brief.trim());
            if p.is_absolute() {
                p.to_path_buf()
            } else {
                repo.join(p)
            }
        };
        if let Ok(btext) = fs::read_to_string(&bpath) {
            for tok in crate::brief_check::extract_repo_path_tokens(&btext, repo) {
                hints.insert(tok);
            }
        }
    }
    for rid in &item.runs {
        if let Some(rdir_str) = item.run_dirs.get(rid) {
            let rdir = Path::new(rdir_str);
            for p in worktree::run_files(rdir) {
                hints.insert(p);
            }
        }
    }
    hints.into_iter().collect()
}

/// Match repository `.delegate.json` `areas` against brief, `--work` paths, and `workdir`.
/// Runs OUTSIDE `state/.state.lock` so reading the L0 pointer file never touches the lock.
fn match_area_for_start(
    areas: &Value,
    repo: &Path,
    workdir: &Path,
    prompt: &str,
    work_item: Option<&crate::work::WorkItem>,
) -> Option<Value> {
    let map = areas.as_object()?;
    if map.is_empty() {
        return None;
    }
    let mut candidates = std::collections::BTreeSet::new();
    for tok in crate::brief_check::extract_repo_path_tokens(prompt, repo) {
        candidates.insert(tok);
    }
    if let Some(item) = work_item {
        for tok in work_item_path_hints(item, repo) {
            candidates.insert(tok);
        }
    }
    if let Ok(rel_wd) = workdir.strip_prefix(repo) {
        let rel_s = rel_wd.to_string_lossy().trim_matches('/').to_string();
        if !rel_s.is_empty() {
            candidates.insert(rel_s);
        }
    }
    if candidates.is_empty() {
        return None;
    }

    let mut area_names: Vec<&String> = map.keys().collect();
    area_names.sort();

    // Deterministic tie-breaking: longest matched prefix > distinct matched paths > area name.
    let mut best: Option<(usize, usize, String, String, Vec<String>)> = None;
    for name in area_names {
        let spec = &map[name];
        let prefixes = collect_area_prefixes(spec);
        let l0 = s(spec, "l0").trim();
        if prefixes.is_empty() || l0.is_empty() {
            continue;
        }
        let mut matched = Vec::new();
        let mut max_pref_len = 0usize;
        for cand in &candidates {
            let mut hit_len = 0usize;
            for pref in &prefixes {
                if area_prefix_matches(cand, pref) {
                    hit_len = hit_len.max(pref.trim().trim_start_matches("./").trim_end_matches('/').len());
                }
            }
            if hit_len > 0 {
                matched.push(cand.clone());
                max_pref_len = max_pref_len.max(hit_len);
            }
        }
        if matched.is_empty() {
            continue;
        }
        let replace = match &best {
            None => true,
            Some((best_len, best_cnt, best_name, _, _)) => {
                (max_pref_len, matched.len(), std::cmp::Reverse(name.as_str()))
                    > (*best_len, *best_cnt, std::cmp::Reverse(best_name.as_str()))
            }
        };
        if replace {
            best = Some((max_pref_len, matched.len(), name.clone(), l0.to_string(), matched));
        }
    }

    let (_, _, area, l0, matched) = best?;
    let Some(l0_lines) = read_l0_three_lines(repo, &l0) else {
        eprintln!(
            "{cli}: areas.{area}: L0 指针文件缺失或为空（{l0}），跳过 A/B 分组", cli = crate::common::cli_name()
        );
        return None;
    };
    Some(json!({
        "area": area,
        "l0": l0,
        "l0Lines": l0_lines,
        "matchedPaths": matched.into_iter().take(10).collect::<Vec<_>>(),
    }))
}

/// Atomically advance per-(repo, area) dispatch counter inside `state/.state.lock` and assign
/// deterministic A/B group by parity: odd `seq` -> `"B"` (treatment, inject L0 3 lines),
/// even `seq` -> `"A"` (control, unmodified brief).
fn assign_area_ab_locked(state: &Path, repo_key: &str, candidate: &Value) -> Value {
    let area = s(candidate, "area");
    let counter_path = state.join("area-ab.json");
    let mut doc = json(&counter_path);
    if !doc.is_object() {
        doc = json!({});
    }
    let repo_bucket = if repo_key.is_empty() {
        "_default"
    } else {
        repo_key
    };
    if !doc[repo_bucket].is_object() {
        doc[repo_bucket] = json!({});
    }
    let prev = doc[repo_bucket][area].as_u64().unwrap_or(0);
    let seq = prev.saturating_add(1);
    doc[repo_bucket][area] = json!(seq);
    let _ = write_json(&counter_path, &doc);
    let group = if seq % 2 == 1 { "B" } else { "A" };
    let injected = group == "B";
    json!({
        "area": area,
        "group": group,
        "seq": seq,
        "l0": candidate["l0"].clone(),
        "injected": injected,
        "matchedPaths": candidate["matchedPaths"].clone(),
        "l0Lines": candidate["l0Lines"].clone(),
    })
}

/// Atomically advance per-repo cmdOut A/B dispatch counter inside `state/.state.lock` and assign
/// deterministic A/B group by parity: odd `seq` -> `"B"` (treatment, enable cmdOut wrapping),
/// even `seq` -> `"A"` (control, no wrapping).
fn assign_cmd_out_ab_locked(state: &Path, repo_key: &str, candidate: &Value) -> Value {
    let counter_path = state.join("cmd-out-ab.json");
    let mut doc = json(&counter_path);
    if !doc.is_object() {
        doc = json!({});
    }
    let repo_bucket = if repo_key.is_empty() {
        "_default"
    } else {
        repo_key
    };
    let prev = doc[repo_bucket].as_u64().unwrap_or(0);
    let seq = prev.saturating_add(1);
    doc[repo_bucket] = json!(seq);
    let _ = write_json(&counter_path, &doc);
    let group = if seq % 2 == 1 { "B" } else { "A" };
    let enabled = group == "B";
    json!({
        "group": group,
        "seq": seq,
        "enabled": enabled,
        "commands": candidate["commands"].clone(),
        "maxBytes": candidate["maxBytes"].clone(),
    })
}

pub(crate) fn protected_paths_in_prompt(
    prompt: &str,
    repo: Option<&Path>,
    protect: &[String],
    allow: &[String],
) -> Vec<String> {
    if protect.is_empty() {
        return Vec::new();
    }
    let repo_prefix = repo
        .map(|p| p.to_string_lossy().trim_end_matches('/').to_string())
        .filter(|p| !p.is_empty())
        .map(|p| format!("{p}/"));
    let mut found = std::collections::BTreeSet::new();
    let bytes = prompt.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        if !(b.is_ascii_alphanumeric() || matches!(b, b'/' | b'_' | b'-' | b'.' | b'+')) {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric()
                || matches!(bytes[i], b'/' | b'_' | b'-' | b'.' | b'+'))
        {
            i += 1;
        }
        // Skip URLs such as https://example.com/apps/foo.
        if start >= 1 && bytes[start - 1] == b':' && bytes[start..i].starts_with(b"//") {
            continue;
        }
        let mut token = &prompt[start..i];
        while let Some(stripped) = token.strip_prefix("./") {
            token = stripped;
        }
        token = token.trim_end_matches('.');
        if token.is_empty() {
            continue;
        }
        if token.starts_with('/') {
            if let Some(prefix) = &repo_prefix {
                if let Some(rel) = token.strip_prefix(prefix.as_str()) {
                    token = rel;
                } else {
                    continue;
                }
            } else {
                continue;
            }
        }
        let dir = token.ends_with('/');
        let parts = Path::new(token).components().collect::<Vec<_>>();
        if parts.is_empty()
            || parts
                .iter()
                .any(|c| !matches!(c, std::path::Component::Normal(_)))
        {
            continue;
        }
        let mut norm = parts
            .iter()
            .map(|c| c.as_os_str().to_string_lossy().into_owned())
            .collect::<Vec<_>>()
            .join("/");
        if dir {
            norm.push('/');
        }
        if worktree::matches_rule(&norm, protect) && !worktree::matches_rule(&norm, allow) {
            found.insert(norm);
        }
    }
    found.into_iter().collect()
}

fn note_prompt_protected_paths(paths: &[String]) {
    if paths.is_empty() {
        return;
    }
    let flags = paths
        .iter()
        .map(|p| format!("--allow {}", shell_quote(p)))
        .collect::<Vec<_>>()
        .join(" ");
    eprintln!(
        "{cli}: note: prompt mentions protected path(s) without --allow: {} (if edits are intended, add: {flags}) / 提示：正文提到受保护路径 {}（如需修改请加：{flags}）",
        paths.join(", "),
        paths.join("、"), cli = crate::common::cli_name()
    );
}

fn validate_allow(allow: &mut Vec<String>, repo: Option<&Path>, protect: &[String]) -> Res<()> {
    for path in allow.iter_mut() {
        if repo.is_some_and(|top| top.join(&*path).is_dir()) && !path.ends_with('/') {
            path.push('/');
        }
    }
    normalize_protect(allow)?;
    for path in allow.iter() {
        if !worktree::matches_rule(path, protect) {
            return Err(format!("--allow must be inside a protected path: {path}"));
        }
    }
    Ok(())
}

pub(crate) struct ReconstructedInSnapshot {
    pub(crate) origin_repo: PathBuf,
    pub(crate) tree_sha: String,
    pub(crate) base_commit: Option<String>,
    pub(crate) archive_dir: Option<PathBuf>,
    pub(crate) summary: String,
}

struct TempRebuildDir {
    path: PathBuf,
}

impl TempRebuildDir {
    fn create() -> Res<Self> {
        let dir = env::temp_dir().join(format!(
            "delegate-in-rebuild-{}-{:016x}",
            std::process::id(),
            now_ns() as u64
        ));
        fs::create_dir_all(&dir).map_err(|e| format!("create temp dir {}: {e}", dir.display()))?;
        Ok(Self { path: dir })
    }
}

impl Drop for TempRebuildDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

fn is_upstream_worktree_live(upstream: &Path, prior: &Value) -> bool {
    let wt_str = s(&prior["worktree"], "path");
    if wt_str.is_empty() {
        return false;
    }
    let wt_path = Path::new(wt_str);
    if !wt_path.is_dir() || !wt_path.join(".git").exists() {
        return false;
    }
    if upstream.join(".applied-cleaned").exists() || crate::archive::is_record(upstream) {
        return false;
    }
    if crate::pool::is_slot(wt_path) || b(&prior["worktree"], "pooled") {
        return crate::pool::slot_belongs_to_run(wt_path, upstream, prior);
    }
    true
}

pub(crate) fn git_object_type(repo: &Path, sha: &str) -> Option<String> {
    if sha.is_empty() {
        return None;
    }
    let out = git_command()
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "-t", sha])
        .output()
        .ok()?;
    if out.status.success() {
        Some(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        None
    }
}

pub(crate) fn resolve_upstream_archive_dir(upstream: &Path, prior: &Value) -> Option<PathBuf> {
    if crate::archive::is_record(upstream) {
        if let Some(parent) = upstream.parent() {
            if parent.is_dir() {
                return Some(parent.to_path_buf());
            }
        }
    }
    let arch_json = json(upstream.join("archive.json"));
    let recorded = s(&arch_json, "path");
    if !recorded.is_empty() {
        let p = PathBuf::from(recorded);
        if p.is_dir() {
            return Some(p);
        }
    }
    let run_id = {
        let r = s(prior, "run");
        if !r.is_empty() {
            r.to_string()
        } else {
            upstream
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        }
    };
    if !run_id.is_empty() {
        let p = cache_dir().join("archive").join(run_id);
        if p.is_dir() {
            return Some(p);
        }
    }
    None
}

pub(crate) fn find_upstream_record_file(
    upstream: &Path,
    archive_dir: Option<&Path>,
    name: &str,
) -> Option<PathBuf> {
    let direct = upstream.join(name);
    if direct.is_file() {
        return Some(direct);
    }
    if let Some(arch) = archive_dir {
        let rec = arch.join("record").join(name);
        if rec.is_file() {
            return Some(rec);
        }
    }
    None
}

fn fail_closed_in_err(run_id: &str, wt_path: &str, reason: &str) -> String {
    let wt_note = if wt_path.is_empty() {
        "未记录 worktree 路径".to_string()
    } else {
        format!("{wt_path} 已清理或已释放")
    };
    format!(
        "--in {run_id}: 原 worktree 不可用（{wt_note}），且无法从归档重建只读快照（{reason}）；已拒绝启动，避免审查员静默读到主干。\n\
         下一步：用 `{cli} show {run_id}` 或 `{cli} diff {run_id}` 查看归档记录；若确需审查当前主干，去掉 `--in {run_id}` 后重跑。", cli = crate::common::cli_name()
    )
}

pub(crate) fn apply_patch_onto_base(
    origin_git_dir: &Path,
    base_sha: &str,
    patch_bytes: &[u8],
) -> Result<String, String> {
    let tmp = TempRebuildDir::create()?;
    let wt = tmp.path.join("wt");
    fs::create_dir_all(&wt).map_err(|e| format!("create rebuild worktree: {e}"))?;
    let idx = tmp.path.join("index");

    let run_git = |args: &[&str], stdin_data: Option<&[u8]>| -> Result<Vec<u8>, String> {
        let mut cmd = git_command();
        cmd.arg("--git-dir")
            .arg(origin_git_dir)
            .arg("--work-tree")
            .arg(&wt)
            .env("GIT_INDEX_FILE", &idx)
            .current_dir(&wt)
            .args(args);
        if stdin_data.is_some() {
            cmd.stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped());
            let mut child = cmd.spawn().map_err(|e| e.to_string())?;
            if let Some(bytes) = stdin_data {
                if let Some(stdin) = child.stdin.take() {
                    let _ = crate::common::write_child_stdin(stdin, bytes);
                }
            }
            let out = child.wait_with_output().map_err(|e| e.to_string())?;
            if out.status.success() {
                Ok(out.stdout)
            } else {
                Err(clip(String::from_utf8_lossy(&out.stderr).trim(), 300))
            }
        } else {
            let out = cmd.output().map_err(|e| e.to_string())?;
            if out.status.success() {
                Ok(out.stdout)
            } else {
                Err(clip(String::from_utf8_lossy(&out.stderr).trim(), 300))
            }
        }
    };

    run_git(&["read-tree", base_sha], None)
        .map_err(|e| format!("read-tree {base_sha}: {e}"))?;
    if !patch_bytes.is_empty() {
        run_git(&["apply", "--cached", "--binary"], Some(patch_bytes))
            .map_err(|e| format!("git apply 失败: {e}"))?;
    }
    let tree_bytes = run_git(&["write-tree"], None)
        .map_err(|e| format!("write-tree 失败: {e}"))?;
    let tree_sha = String::from_utf8_lossy(&tree_bytes).trim().to_string();
    if tree_sha.is_empty() {
        return Err("write-tree 返回空 SHA".into());
    }
    Ok(tree_sha)
}

/// Fail-closed reconstruction of an upstream run's read-only snapshot when its original
/// worktree has been cleaned, archived, or released from a pool slot.
pub(crate) fn reconstruct_in_snapshot(
    upstream: &Path,
    prior: &Value,
    fallback_workdir: &Path,
) -> Res<ReconstructedInSnapshot> {
    let run_id = {
        let r = s(prior, "run");
        if !r.is_empty() {
            r.to_string()
        } else {
            upstream
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        }
    };
    let wt_path = s(&prior["worktree"], "path");

    let origin_repo = {
        let src = s(&prior["worktree"], "source");
        if !src.is_empty() && Path::new(src).is_dir() && git_top_fast(Path::new(src)).is_some() {
            git_top_fast(Path::new(src)).unwrap_or_else(|| PathBuf::from(src))
        } else if let Some(top) = git_top_fast(fallback_workdir) {
            top
        } else {
            return Err(fail_closed_in_err(
                &run_id,
                wt_path,
                "找不到源 git 仓库目录",
            ));
        }
    };
    let origin_git_dir = git_text(
        &origin_repo,
        &["rev-parse", "--path-format=absolute", "--git-dir"],
    )
    .map(PathBuf::from)
    .map_err(|e| fail_closed_in_err(&run_id, wt_path, &format!("源仓库 git-dir 不可读: {e}")))?;

    let archive_dir = resolve_upstream_archive_dir(upstream, prior);
    let changes_doc = find_upstream_record_file(upstream, archive_dir.as_deref(), "changes.json")
        .map(|p| json(&p))
        .unwrap_or(Value::Null);
    let applied_doc = find_upstream_record_file(upstream, archive_dir.as_deref(), ".applied")
        .map(|p| json(&p))
        .unwrap_or(Value::Null);
    let (patch_path, patch_label) =
        if let Some(p) = find_upstream_record_file(upstream, archive_dir.as_deref(), "applied.patch") {
            (Some(p), "applied.patch")
        } else if let Some(p) =
            find_upstream_record_file(upstream, archive_dir.as_deref(), "changes.patch")
        {
            (Some(p), "changes.patch")
        } else {
            (None, "")
        };

    let wt_base_commit =
        find_upstream_record_file(upstream, archive_dir.as_deref(), "worktree-base-commit")
            .map(|p| read(&p).trim().to_string())
            .unwrap_or_default();

    let raw_bases: Vec<(&str, String)> = vec![
        ("changes.base", s(&changes_doc, "base").to_string()),
        ("meta.base.tree", s(&prior["base"], "tree").to_string()),
        ("meta.chainBase", s(prior, "chainBase").to_string()),
        ("meta.netBase", s(prior, "netBase").to_string()),
        ("worktree-base-commit", wt_base_commit),
        ("meta.base.head", s(&prior["base"], "head").to_string()),
    ];
    let mut seen_bases = std::collections::HashSet::new();
    let mut valid_bases: Vec<(&str, String, String)> = Vec::new();
    let mut first_base_commit: Option<String> = None;
    for (label, sha) in raw_bases {
        if sha.is_empty() || !seen_bases.insert(sha.clone()) {
            continue;
        }
        if let Some(ty) = git_object_type(&origin_repo, &sha) {
            if matches!(ty.as_str(), "tree" | "commit") {
                if ty == "commit" && first_base_commit.is_none() {
                    first_base_commit = Some(sha.clone());
                }
                valid_bases.push((label, sha, ty));
            }
        }
    }

    let after_tree = {
        let c_after = s(&changes_doc, "after");
        let a_after = s(&applied_doc, "tree");
        let cand = if !c_after.is_empty() { c_after } else { a_after };
        if !cand.is_empty() && git_object_type(&origin_repo, cand).as_deref() == Some("tree") {
            Some(cand.to_string())
        } else {
            None
        }
    };

    let explicit_zero_changes = changes_doc.is_object()
        && changes_doc["changes"]
            .as_array()
            .is_some_and(Vec::is_empty);

    // 1. Primary reconstruction: apply archived `applied.patch` / `changes.patch` onto base commit/tree.
    if let Some(pp) = &patch_path {
        let patch_bytes = fs::read(pp)
            .map_err(|e| fail_closed_in_err(&run_id, wt_path, &format!("读取 {patch_label} 失败: {e}")))?;
        if valid_bases.is_empty() {
            if let Some(after) = after_tree {
                return Ok(ReconstructedInSnapshot {
                    origin_repo,
                    tree_sha: after.clone(),
                    base_commit: first_base_commit,
                    archive_dir,
                    summary: format!("归档 after tree ({})", &after[..after.len().min(7)]),
                });
            }
            return Err(fail_closed_in_err(
                &run_id,
                wt_path,
                &format!("存在 {patch_label} 但原基线提交/树对象在源仓库中已不可达"),
            ));
        }
        let mut last_err = String::new();
        for (base_label, base_sha, obj_type) in &valid_bases {
            match apply_patch_onto_base(&origin_git_dir, base_sha, &patch_bytes) {
                Ok(tree_sha) => {
                    let base_commit = if obj_type == "commit" {
                        Some(base_sha.clone())
                    } else {
                        first_base_commit.clone()
                    };
                    return Ok(ReconstructedInSnapshot {
                        origin_repo,
                        tree_sha,
                        base_commit,
                        archive_dir,
                        summary: format!(
                            "{patch_label} + {base_label} ({})",
                            &base_sha[..base_sha.len().min(7)]
                        ),
                    });
                }
                Err(e) => {
                    last_err = format!("{base_label}({}): {e}", &base_sha[..base_sha.len().min(7)]);
                }
            }
        }
        return Err(fail_closed_in_err(
            &run_id,
            wt_path,
            &format!("{patch_label} 无法应用到基线提交（{last_err}）"),
        ));
    }

    // 2. Zero-change run with an intact base object.
    if explicit_zero_changes {
        if let Some((base_label, base_sha, obj_type)) = valid_bases.first() {
            let tree_sha = if obj_type == "tree" {
                base_sha.clone()
            } else {
                git_text(&origin_repo, &["rev-parse", &format!("{base_sha}^{{tree}}")])
                    .map_err(|e| fail_closed_in_err(&run_id, wt_path, &format!("解析基线树失败: {e}")))?
            };
            return Ok(ReconstructedInSnapshot {
                origin_repo,
                tree_sha,
                base_commit: if obj_type == "commit" {
                    Some(base_sha.clone())
                } else {
                    first_base_commit
                },
                archive_dir,
                summary: format!("零改动基线 {base_label} ({})", &base_sha[..base_sha.len().min(7)]),
            });
        }
    }

    // 3. Fallback if patch file is absent but `after` tree object is still intact in origin_repo.
    if let Some(after) = after_tree {
        return Ok(ReconstructedInSnapshot {
            origin_repo,
            tree_sha: after.clone(),
            base_commit: first_base_commit,
            archive_dir,
            summary: format!("归档 after tree ({})", &after[..after.len().min(7)]),
        });
    }

    Err(fail_closed_in_err(
        &run_id,
        wt_path,
        "归档缺少 applied.patch / changes.patch，且基线或 after 树对象不可达",
    ))
}

/// Build a filesystem-safe slug for a run directory name: only alphanumerics (including Unicode
/// letters/digits such as Chinese), `_`, and `-` are allowed — never `.` or `...`. Consecutive
/// `-` are collapsed and the result is truncated by character count (at most 40 chars).
pub(crate) fn sanitize_run_slug(name: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for c in name.chars() {
        if c.is_alphanumeric() || c == '_' {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    let clipped: String = trimmed.chars().take(40).collect();
    clipped.trim_end_matches('-').to_string()
}

/// Read the tail of `supervisor.log` / `stderr.log` for a run that failed during launch.
pub(crate) fn launch_stderr_tail(run: &Path) -> String {
    let mut chunks = Vec::new();
    for file in ["supervisor.log", "stderr.log"] {
        let p = run.join(file);
        if p.is_file() {
            let text = read(&p);
            let lines: Vec<&str> = text
                .lines()
                .map(str::trim_end)
                .filter(|l| !l.trim().is_empty())
                .collect();
            if !lines.is_empty() {
                let start = lines.len().saturating_sub(8);
                chunks.push(lines[start..].join("\n"));
            }
        }
    }
    let combined = chunks.join("\n");
    if combined.is_empty() {
        String::new()
    } else {
        let chars: Vec<char> = combined.chars().collect();
        if chars.len() > 600 {
            chars[chars.len() - 600..].iter().collect()
        } else {
            combined
        }
    }
}

/// Fail-closed transition for a run whose launcher or supervisor exited before writing `pid`.
/// Writes `summary.json` (`state: "launch_failed"`, stderr tail), `exit_code`, and emits a
/// `"failed"` event via `finish_run`.
pub(crate) fn fail_launch(run: &Path, reason: &str) -> Res<()> {
    if run.join("exit_code").exists() {
        return Ok(());
    }
    let _ = fs::remove_file(run.join(".scouting"));
    let _ = fs::remove_file(run.join(".waiting"));
    let tail = launch_stderr_tail(run);
    let error = if tail.is_empty() {
        reason.to_string()
    } else {
        format!("{reason}\n{tail}")
    };
    finish_run(
        run,
        json!({"state": "launch_failed", "error": clip(&error, 800)}),
        1,
    )
}

/// Reap an orphaned run whose `launch.pid` process died before writing `pid` or `exit_code`.
/// Returns `true` if the run was transitioned to `launch_failed`.
pub(crate) fn reap_dead_launch(run: &Path) -> bool {
    if run.join("exit_code").exists() || run.join("pid").is_file() {
        return false;
    }
    let mut dead_launcher = false;
    for pid_file in ["launch.pid", "supervisor.pid"] {
        let p = run.join(pid_file);
        if p.is_file() {
            if let Ok(pid) = read(&p).trim().parse::<i32>() {
                if pid_alive(pid) {
                    return false;
                }
                dead_launcher = true;
            }
        }
    }
    if !dead_launcher {
        return false;
    }
    // Re-check to avoid racing with a launcher that just wrote `pid` and exited.
    if run.join("exit_code").exists() || run.join("pid").is_file() {
        return false;
    }
    fail_launch(run, "launcher exited before supervisor started").is_ok()
}

pub(crate) fn scout_name_for_write(write_name: Option<&str>, raw_brief: &str) -> String {
    let base_name = write_name
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| prompt_name(raw_brief));
    let trimmed_base = base_name.trim().trim_end_matches(['-', '.']);
    let scout_base = if trimmed_base.is_empty() {
        base_name.trim()
    } else {
        trimmed_base
    };
    format!("探路-{scout_base}")
}

fn run_slug_for_name(name: &str) -> String {
    if let Some(rest) = name.strip_prefix("探路-") {
        let base_slug = sanitize_run_slug(rest);
        if !base_slug.is_empty() {
            return format!("探路-{base_slug}");
        }
    }
    sanitize_run_slug(name)
}

fn should_scout_high_cost_review(o: &Options, in_run: Option<&Path>, config: &Value) -> bool {
    if !o.read_only
        || o.tier.as_deref() == Some("scout")
        || !o.images.is_empty()
        || in_run.is_some()
        || o.verify_fixes.is_some()
    {
        return false;
    }
    let model_ref = o
        .model_name
        .as_deref()
        .or(o.model.as_deref())
        .unwrap_or("");
    crate::models::model_cost(model_ref, config) == Some("high")
}

pub(crate) fn high_cost_bare_scan_warning(
    o: &Options,
    has_in_run: bool,
    scout_first_enabled: bool,
    config: &Value,
) -> Option<String> {
    if !o.read_only
        || o.tier.as_deref() == Some("scout")
        || o.map.is_some()
        || !o.images.is_empty()
        || has_in_run
        || o.verify_fixes.is_some()
    {
        return None;
    }
    let model_ref = o
        .model_name
        .as_deref()
        .or(o.model.as_deref())
        .unwrap_or("");
    if crate::models::model_cost(model_ref, config) != Some("high") {
        return None;
    }
    let cli = crate::common::cli_name();
    if o.no_scout {
        Some(format!(
            "{cli}: 成本预警：高价只读任务已跳过前置探路（--no-scout），且未附 --map/--image/--in/--verify-fixes，可能直接全仓扫描。建议去掉 --no-scout 自动前置探路，或先用 `{cli} start --tier scout` 生成地图后用 --map 复用。"
        ))
    } else if !scout_first_enabled {
        Some(format!(
            "{cli}: 成本预警：高价只读任务因配置禁用前置探路（scoutFirst: false），且未附 --map/--image/--in/--verify-fixes，可能直接全仓扫描。建议启用 scoutFirst 自动前置探路，或先用 `{cli} start --tier scout` 生成地图后用 --map 复用。"
        ))
    } else {
        None
    }
}

pub(crate) fn minimal_model_costs(
    model_name: Option<&str>,
    model: Option<&str>,
    extra: &Value,
) -> serde_json::Map<String, Value> {
    let mut costs = serde_json::Map::new();
    let cfg = &extra["tierConfig"];
    if !cfg.is_object() {
        return costs;
    }
    let mut record = |key: &str| {
        if key.is_empty() || costs.contains_key(key) {
            return;
        }
        if let Some(cost) = crate::models::model_cost(key, cfg) {
            costs.insert(key.to_string(), json!(cost));
        }
    };
    if let Some(name) = model_name {
        record(name);
    }
    if let Some(model_id) = model {
        record(model_id);
    }
    if let Some(candidates) = extra["tierCandidates"].as_array() {
        for cand in candidates {
            record(s(cand, "name"));
            record(s(cand, "model"));
        }
    }
    costs
}

fn collect_reusable_map_runs(top: &Path) -> Vec<PathBuf> {
    let mut cand_runs = runs::all_runs();
    let top_runs_dir = top.join(".local/run/delegate");
    if top_runs_dir.is_dir() && top_runs_dir != runs_root() {
        let mut seen: std::collections::HashSet<PathBuf> = cand_runs
            .iter()
            .map(|p| fs::canonicalize(p).unwrap_or_else(|_| p.clone()))
            .collect();
        for r in runs::all_runs_in(&top_runs_dir) {
            let canon = fs::canonicalize(&r).unwrap_or_else(|_| r.clone());
            if seen.insert(canon) {
                cand_runs.push(r);
            }
        }
    }
    cand_runs
}

fn launch_scout_for_write(
    write_o: &Options,
    raw_brief: &str,
    workdir: &Path,
    repo: &Path,
    config: &crate::config::Config,
) -> Res<PathBuf> {
    let mut scout_o = Options::new();
    scout_o.tier = Some("scout".into());
    scout_o.read_only = true;
    scout_o.workdir = Some(workdir.to_string_lossy().into_owned());
    scout_o.no_brief_check = true;
    scout_o.no_scout = true;
    scout_o.no_remote = write_o.no_remote;
    scout_o.no_gpu = true;
    scout_o.share = write_o.share.clone();
    let preferred_name = write_o
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| write_o.card.as_deref().and_then(card_run_name));
    scout_o.name = Some(scout_name_for_write(preferred_name.as_deref(), raw_brief));
    choose_tier(&mut scout_o)?;
    let tier_models = apply_tier_model(&mut scout_o, &config.value)?;
    scout_o.agent = agents::colleague(scout_o.model.as_deref().unwrap_or("")).into();
    missing_tools(&scout_o.agent)?;
    let defaults = effective_defaults(&mut scout_o, config);
    let capacities = crate::config::capacities(&config.value)?;
    let cfg = worktree::work_config(&config.value, &crate::config::repo_config_path(repo))?;
    let mut extra = json!({
        "env": config.value["env"],
        "agentDeny": config.value["agentDeny"],
        "configSources": config.sources,
        "configCapacity": capacities,
        "tierModels": tier_models,
        "tierConfig": {
            "tiers": config.value["tiers"],
            "models": config.value["models"],
            "thinking": config.value["thinking"],
        },
        "sourceBuild": config.value["sourceBuild"],
        "sourceBuildRoot": repo,
        "defaults": defaults,
        "resultChars": config.value["resultChars"].as_u64().unwrap_or(20000),
        "cleanupKeepExecutables": config.value["cleanupKeepExecutables"],
        "share": scout_o.share,
        "acceptBlind": config.value["acceptBlind"],
        "controllerReviewPaths": config.value["controllerReviewPaths"],
        "riskRules": config.value["riskRules"],
        "diffCategories": config.value["diffCategories"],
        "resources": config.value["resources"],
        "measure": config.value["measure"],
        "measureCpus": config.value["measureCpus"],
        "stall": config.value["stall"],
        "checkIn": config.value["checkIn"],
        "agy": config.value["agy"],
        "worktree": {"source": repo, "sourceWorkdir": workdir, "config": cfg},
    });
    let remote_off =
        scout_o.no_remote || setting_opt("REMOTE").as_deref() == Some("0");
    extra["remoteOff"] = json!(remote_off);
    extra["remote"] = if remote_off {
        json!(false)
    } else {
        config.value["remote"].clone()
    };
    extra["gpu"] = json!(false);
    extra["gpuOff"] = json!(true);
    let (standing, sources) = standing_text(config, true, &extra["agentDeny"]);
    extra["standing"] = json!(standing);
    extra["standingSources"] = sources;
    extra["scoutForWrite"] = json!(true);
    let scout_prompt = crate::scout_first::build_scout_prompt(raw_brief);
    launch(scout_o, &scout_prompt, workdir, "read-only", &extra, None)
}

#[derive(Debug)]
struct ResolvedMap {
    source: String,
    kind: &'static str,
    base_commit: String,
    text: String,
    source_roots: Vec<String>,
}

#[derive(Debug)]
struct PendingMap {
    source: String,
    run_dir: PathBuf,
    source_roots: Vec<String>,
}

#[derive(Debug)]
enum ReusedMapResolution {
    Ready(ResolvedMap),
    Pending(PendingMap),
}

fn same_repo_for_map(prior_meta: &Value, workdir: &Path, repo: Option<&Path>) -> bool {
    let cur_root = repo.unwrap_or(workdir);
    let cur_key = repo_key(cur_root);
    if let Some(rk) = prior_meta["repoKey"].as_str().filter(|v| !v.is_empty()) {
        return !cur_key.is_empty() && rk == cur_key;
    }
    for field in [
        s(&prior_meta["worktree"], "source"),
        s(prior_meta, "top"),
        s(prior_meta, "workdir"),
    ] {
        if field.is_empty() {
            continue;
        }
        let p = Path::new(field);
        let key = repo_key(p);
        if !cur_key.is_empty() && !key.is_empty() && key == cur_key {
            return true;
        }
        let norm_cur = fs::canonicalize(cur_root).unwrap_or_else(|_| cur_root.to_path_buf());
        let norm_p = fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        if norm_cur == norm_p {
            return true;
        }
    }
    false
}

fn resolve_reused_map(
    raw_arg: &str,
    workdir: &Path,
    repo: Option<&Path>,
) -> Res<ReusedMapResolution> {
    let arg = raw_arg.trim();
    if arg.is_empty() {
        return Err("--map 不能为空：请指定侦察运行 id 或地图文件路径".into());
    }
    let direct = Path::new(arg);
    let candidate_file = if direct.exists() {
        Some(direct.to_path_buf())
    } else if !direct.is_absolute() {
        let rel = workdir.join(arg);
        if rel.exists() {
            Some(rel)
        } else {
            None
        }
    } else {
        None
    };

    if let Some(ref path) = candidate_file {
        if path.is_file() {
            let text = fs::read_to_string(path)
                .map_err(|e| format!("--map 文件不可读：{arg}（{e}）"))?;
            if text.trim().is_empty() {
                return Err(format!("--map 文件为空：{arg}"));
            }
            let base_commit = repo
                .and_then(|top| git_text(top, &["rev-parse", "-q", "--verify", "HEAD^{commit}"]).ok())
                .unwrap_or_default();
            return Ok(ReusedMapResolution::Ready(ResolvedMap {
                source: arg.to_string(),
                kind: "file",
                base_commit,
                text,
                source_roots: Vec::new(),
            }));
        }
        if path.is_dir() && !path.join("meta.json").is_file() {
            return Err(format!("--map 目标是目录而非地图文件或运行目录：{arg}"));
        }
    }

    let run_dir = runs::resolve_head(arg).map_err(|e| {
        format!("--map 找不到指定来源 {arg:?}（既不是可读文件，也无法解析为运行：{e}）")
    })?;
    let prior_meta = json(run_dir.join("meta.json"));
    let run_id = {
        let r = s(&prior_meta, "run");
        if !r.is_empty() {
            r.to_string()
        } else if crate::archive::is_record(&run_dir) {
            run_dir
                .parent()
                .and_then(|p| p.file_name())
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        } else {
            run_dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        }
    };
    let st = runs::state(&run_dir);
    if runs::active(&st) {
        let prior_mode = s(&prior_meta, "mode");
        let prior_tier = s(&prior_meta, "tier");
        let is_ro_scout_or_review = prior_mode == "read-only"
            && (matches!(prior_tier, "scout" | "review") || b(&prior_meta, "scoutForWrite"));
        if !is_ro_scout_or_review {
            return Err(format!(
                "--map 运行 {run_id} 尚未结束（当前状态：{st}），且不是只读 scout/review（mode={prior_mode}, tier={prior_tier}），无法共享等待"
            ));
        }
        if !same_repo_for_map(&prior_meta, workdir, repo) {
            return Err(format!(
                "--map 运行 {run_id} 属于其他仓库，无法共享等待运行中的探路"
            ));
        }
        return Ok(ReusedMapResolution::Pending(PendingMap {
            source: run_id,
            run_dir,
            source_roots: crate::scout_first::collect_map_source_roots(&prior_meta),
        }));
    }
    let archive_dir = resolve_upstream_archive_dir(&run_dir, &prior_meta);
    let Some(result_path) =
        find_upstream_record_file(&run_dir, archive_dir.as_deref(), "result.md")
    else {
        return Err(format!("--map 运行 {run_id} 没有最终结果（缺少 result.md）"));
    };
    let text = fs::read_to_string(&result_path).map_err(|e| {
        format!(
            "--map 无法读取运行 {run_id} 的结果文件 {}：{e}",
            result_path.display()
        )
    })?;
    if text.trim().is_empty() {
        return Err(format!(
            "--map 运行 {run_id} 的最终结果为空（result.md 为空）"
        ));
    }

    let base_commit = crate::scout_first::resolve_map_base_commit(
        &run_dir,
        archive_dir.as_deref(),
        &prior_meta,
        repo,
    );
    let source_roots = crate::scout_first::collect_map_source_roots(&prior_meta);

    Ok(ReusedMapResolution::Ready(ResolvedMap {
        source: run_id,
        kind: "run",
        base_commit,
        text,
        source_roots,
    }))
}

pub(crate) fn should_auto_card(o: &Options, config_value: &Value) -> bool {
    if !o.work.is_empty() || o.no_card || o.read_only {
        return false;
    }
    if o.card.is_some() {
        return true;
    }
    match crate::config::auto_card_configured(config_value) {
        Some(flag) => flag,
        None => !o.tier_inferred && o.tier.as_deref() == Some("write"),
    }
}

pub(crate) fn auto_card_title(explicit_card: Option<&str>, name: Option<&str>, prompt: &str) -> String {
    if let Some(t) = explicit_card.map(str::trim).filter(|s| !s.is_empty()) {
        return crate::history::clip_chars(&t.replace(['\n', '\r'], " "), 120);
    }
    let first_line = prompt
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.trim_start_matches(['#', '*', '-', ' ']).trim())
        .unwrap_or("");
    if !first_line.is_empty() {
        return crate::history::clip_chars(first_line, 60);
    }
    if let Some(n) = name.map(str::trim).filter(|s| !s.is_empty()) {
        return crate::history::clip_chars(n, 60);
    }
    "write task".to_string()
}

fn validate_and_dedup_work_ids(raw_ids: &[String]) -> Res<Vec<crate::work::WorkItem>> {
    let mut items = Vec::new();
    for raw in raw_ids {
        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            let item = crate::work::validate_work_id(trimmed)?;
            if !items
                .iter()
                .any(|existing: &crate::work::WorkItem| existing.id == item.id)
            {
                items.push(item);
            }
        }
    }
    Ok(items)
}

#[derive(Debug, Clone)]
pub(crate) struct ResolvedVerifyFixes {
    pub prev_run_id: String,
    pub prev_git_common_dir: PathBuf,
    pub root_review_run: String,
    pub round: u64,
    pub prev_tree: String,
    pub prev_result_text: String,
    pub root_result_text: Option<String>,
}

fn is_valid_git_oid(oid: &str) -> bool {
    let len = oid.len();
    (len == 40 || len == 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn resolve_verify_fixes_prev(prev_arg: &str, repo: &Path) -> Res<ResolvedVerifyFixes> {
    let prev_arg = prev_arg.trim();
    if prev_arg.is_empty() {
        return Err("--verify-fixes requires a non-empty previous review run id".into());
    }
    let prev_dir = runs::resolve(prev_arg)
        .map_err(|e| format!("--verify-fixes 无法解析上轮审查运行 {prev_arg:?}：{e}"))?;
    let prev_meta = json(prev_dir.join("meta.json"));
    if !prev_meta.is_object() {
        return Err(format!(
            "--verify-fixes 上轮审查 {prev_arg:?} 缺少有效 meta.json，无法安全复审；请重新发起完整只读审查"
        ));
    }
    let prev_run_id = {
        let r = s(&prev_meta, "run");
        if !r.is_empty() {
            r.to_string()
        } else if crate::archive::is_record(&prev_dir) {
            prev_dir
                .parent()
                .and_then(|p| p.file_name())
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        } else {
            prev_dir
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned()
        }
    };

    // 1. Same Git common-dir identity check (reuse refs::repo_git_dir)
    let prev_git = crate::refs::repo_git_dir(&prev_dir, &prev_meta).ok_or_else(|| {
        format!(
            "--verify-fixes {prev_run_id}: 无法识别上轮审查所属 Git 仓库，拒绝复审；请重新发起完整只读审查"
        )
    })?;
    let prev_git_common_dir = fs::canonicalize(prev_git)
        .map_err(|e| format!("--verify-fixes 无法确认上轮审查的 Git common-dir：{e}"))?;
    crate::refs::check_verify_source(repo, &prev_git_common_dir)?;

    // 2. Must be finished successfully
    let st = runs::state(&prev_dir);
    if runs::active(&st) {
        return Err(format!(
            "--verify-fixes {prev_run_id}: 上轮审查尚未完成（当前状态：{st}），请等待完成后再发起增量复审"
        ));
    }
    if st != "answered" {
        return Err(format!(
            "--verify-fixes {prev_run_id}: 上轮审查未成功完成（状态：{st}），无法作为增量复审基线；请重新发起完整只读审查"
        ));
    }

    // 3. Must be a read-only review with a provable isolated snapshot (reject --in-place)
    let prev_mode = s(&prev_meta, "mode");
    if prev_mode != "read-only" {
        return Err(format!(
            "--verify-fixes {prev_run_id}: 上轮运行不是只读审查（mode={prev_mode}），仅支持基于已完成只读审查增量复审"
        ));
    }
    if !prev_meta["worktree"].is_object() {
        return Err(format!(
            "--verify-fixes {prev_run_id}: 上轮审查未使用隔离快照（如 --in-place），无法证明基线树与审查视图一致；首版拒绝增量复审，请重新发起完整只读审查"
        ));
    }

    // 4. Non-empty result.md (supports cleaned/archived runs when result is preserved)
    let archive_dir = resolve_upstream_archive_dir(&prev_dir, &prev_meta);
    let Some(result_path) =
        find_upstream_record_file(&prev_dir, archive_dir.as_deref(), "result.md")
    else {
        return Err(format!(
            "--verify-fixes {prev_run_id}: 上轮审查结果已缺失（找不到 result.md），无法复审；请重新发起完整只读审查"
        ));
    };
    let prev_result_text = fs::read_to_string(&result_path).map_err(|e| {
        format!(
            "--verify-fixes {prev_run_id}: 无法读取上轮审查结果 {}：{e}",
            result_path.display()
        )
    })?;
    if prev_result_text.trim().is_empty() {
        return Err(format!(
            "--verify-fixes {prev_run_id}: 上轮审查结果为空（result.md 为空），无法复审；请重新发起完整只读审查"
        ));
    }

    // 5. Strict Git tree baseline: must be prev.meta.base.tree, existing, and a Git tree object.
    // Never fall back to HEAD, chainBase, or changes.patch.
    let prev_tree = s(&prev_meta["base"], "tree").trim().to_string();
    if !is_valid_git_oid(&prev_tree) {
        return Err(format!(
            "--verify-fixes {prev_run_id}: 上轮审查缺少精确基线树（meta.base.tree 缺失或无效），拒绝猜测性回退；请重新发起完整只读审查"
        ));
    }
    match git_object_type(repo, &prev_tree).as_deref() {
        Some("tree") => {}
        Some(other) => {
            return Err(format!(
                "--verify-fixes {prev_run_id}: 上轮基线对象 {prev_tree} 类型为 {other} 而非 Git tree，拒绝复审；请重新发起完整只读审查"
            ));
        }
        None => {
            return Err(format!(
                "--verify-fixes {prev_run_id}: 上轮精确基线树 {prev_tree} 在当前仓库中不存在（可能已被清理回收），请重新发起完整只读审查"
            ));
        }
    }

    // 6. A -> B -> C chain metadata (never sets `parent`)
    let (root_review_run, round, root_result_text) = if prev_meta["verifyFixes"].is_object() {
        let vf = &prev_meta["verifyFixes"];
        let root_id = {
            let r = s(vf, "rootReviewRun");
            if !r.is_empty() {
                r.to_string()
            } else {
                prev_run_id.clone()
            }
        };
        let prev_round = vf["round"].as_u64().unwrap_or(2);
        let root_text = find_upstream_record_file(
            &prev_dir,
            archive_dir.as_deref(),
            "verify-root-result.md",
        )
        .or_else(|| {
            (prev_round == 2)
                .then(|| {
                    find_upstream_record_file(
                        &prev_dir,
                        archive_dir.as_deref(),
                        "verify-prev-result.md",
                    )
                })
                .flatten()
        })
        .and_then(|p| fs::read_to_string(p).ok())
        .filter(|t| !t.trim().is_empty())
        .or_else(|| {
            let root_dir = runs::resolve(&root_id).ok()?;
            let root_meta = json(root_dir.join("meta.json"));
            let root_arch = resolve_upstream_archive_dir(&root_dir, &root_meta);
            let p = find_upstream_record_file(&root_dir, root_arch.as_deref(), "result.md")?;
            fs::read_to_string(p).ok().filter(|t| !t.trim().is_empty())
        });
        (root_id, prev_round.saturating_add(1), root_text)
    } else {
        (prev_run_id.clone(), 2, None)
    };

    Ok(ResolvedVerifyFixes {
        prev_run_id,
        prev_git_common_dir,
        root_review_run,
        round,
        prev_tree,
        prev_result_text,
        root_result_text,
    })
}

struct StartSnapshot {
    in_run: Option<PathBuf>,
    prior: Value,
    workdir: PathBuf,
    repo: Option<PathBuf>,
    resolved_verify_fixes: Option<ResolvedVerifyFixes>,
    reconstructed_in: Option<ReconstructedInSnapshot>,
}

fn resolve_start_snapshot(o: &Options) -> Res<StartSnapshot> {
    let in_run = o.in_run.as_deref().map(runs::resolve).transpose()?;
    let prior = if let Some(upstream) = &in_run {
        if active(&state(upstream)) {
            return Err("--in requires a finished run".into());
        }
        let prior = json(upstream.join("meta.json"));
        if !prior["worktree"].is_object() || s(&prior["worktree"], "path").is_empty() {
            return Err("--in requires a run with a worktree".into());
        }
        prior
    } else {
        Value::Null
    };
    let workdir = PathBuf::from(
        o.workdir
            .clone()
            .or_else(|| {
                in_run.as_ref().and_then(|_| {
                    let sw = s(&prior["worktree"], "sourceWorkdir");
                    if !sw.is_empty() && Path::new(sw).is_dir() {
                        Some(sw.to_string())
                    } else {
                        let src = s(&prior["worktree"], "source");
                        (!src.is_empty() && Path::new(src).is_dir()).then(|| src.to_string())
                    }
                })
            })
            .unwrap_or_else(|| {
                env::current_dir()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .into()
            }),
    );
    if !workdir.is_dir() {
        return Err(format!("workdir does not exist: {}", workdir.display()));
    }
    let workdir = workdir.canonicalize().map_err(|e| e.to_string())?;
    if o.in_place && o.worktree {
        return Err("--in-place and --worktree contradict each other".into());
    }
    let repo = git_top_fast(&workdir);
    if o.shell && (repo.is_none() || o.in_place) {
        return Err("--shell requires a git worktree snapshot (not --in-place)".into());
    }
    let resolved_verify_fixes = if let Some(prev_arg) = o.verify_fixes.as_deref() {
        let top = repo.as_deref().ok_or_else(|| {
            format!(
                "--verify-fixes requires a git repository: {}",
                workdir.display()
            )
        })?;
        Some(resolve_verify_fixes_prev(prev_arg, top)?)
    } else {
        None
    };
    let reconstructed_in = if let Some(upstream) = &in_run {
        if is_upstream_worktree_live(upstream, &prior) {
            if let Some(vf) = &resolved_verify_fixes {
                let source = Path::new(s(&prior["worktree"], "path"));
                crate::refs::check_verify_source(source, &vf.prev_git_common_dir)?;
            }
            None
        } else {
            if let Some(vf) = &resolved_verify_fixes {
                // Reconstruction can fall back to --workdir if the original source vanished.
                let origin = crate::refs::repo_git_dir(upstream, &prior)
                    .ok_or("--verify-fixes 无法确认 --in 上游仓库的 Git common-dir")?;
                crate::refs::check_verify_source(&origin, &vf.prev_git_common_dir)?;
            }
            let rec = reconstruct_in_snapshot(upstream, &prior, &workdir)?;
            if let Some(vf) = &resolved_verify_fixes {
                crate::refs::check_verify_source(&rec.origin_repo, &vf.prev_git_common_dir)?;
            }
            let rid = {
                let r = s(&prior, "run");
                if !r.is_empty() {
                    r.to_string()
                } else {
                    upstream
                        .file_name()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .into_owned()
                }
            };
            eprintln!(
                "{cli}: --in {rid} 的原 worktree 已清理，已从归档（{}）重建只读快照",
                rec.summary, cli = crate::common::cli_name()
            );
            Some(rec)
        }
    } else {
        None
    };
    Ok(StartSnapshot {
        in_run,
        prior,
        workdir,
        repo,
        resolved_verify_fixes,
        reconstructed_in,
    })
}

pub fn start(mut o: Options) -> Res<PathBuf> {
    if let Some(e) = nesting_error() {
        return Err(e);
    }
    let work_items = if o.work.is_empty() {
        Vec::new()
    } else {
        let validated = validate_and_dedup_work_ids(&o.work)?;
        o.work = validated.iter().map(|w| w.id.clone()).collect();
        validated
    };
    let work_item = work_items.first().cloned();
    choose_tier(&mut o)?;
    let prompt = read_prompt(&mut o)?;
    if o.name.as_deref().is_none_or(str::is_empty) && o.card.is_none() {
        if let Some(ref item) = work_item {
            o.name = Some(default_run_name(
                None,
                Some((item.id.as_str(), item.title.as_str())),
                &prompt,
            ));
        }
    }
    let StartSnapshot {
        in_run,
        prior,
        workdir,
        repo,
        resolved_verify_fixes,
        reconstructed_in,
    } = resolve_start_snapshot(&o)?;
    for item in &mut o.share {
        let path = std::path::absolute(&*item).map_err(|e| e.to_string())?;
        if !path.exists() {
            return Err(format!("--share path does not exist: {}", path.display()));
        }
        let canon = path.canonicalize().unwrap_or_else(|_| path.clone());
        if repo.as_ref().is_some_and(|top| {
            let top_canon = top.canonicalize().unwrap_or_else(|_| top.clone());
            path.starts_with(top) || canon.starts_with(&top_canon)
        }) && (worktree::has_node_modules(&path) || worktree::has_node_modules(&canon))
        {
            return Err(format!(
                "--share must not link node_modules inside the repository ({}); package managers follow the symlink and overwrite the source checkout",
                path.display()
            ));
        }
        *item = path.to_string_lossy().into_owned();
    }
    o.share.sort();
    o.share.dedup();
    let config = crate::config::load(repo.as_deref())?;
    if o.class.is_none() {
        if let Some(repo_root) = repo.as_deref() {
            if let Some((matched, total)) = infer_design_class(&prompt, repo_root, &config.value) {
                o.class = Some("design".into());
                o.class_inferred = true;
                o.class_inferred_paths = Some((matched, total));
            }
        }
    }
    let tier_models = apply_tier_model(&mut o, &config.value)?;
    o.agent = agents::colleague(o.model.as_deref().unwrap_or("")).into();
    missing_tools(&o.agent)?;
    let defaults = effective_defaults(&mut o, &config);
    let mut defaults = defaults;
    if let Some(value) = config.value["defaults"].get("keepCommits") {
        defaults["keepCommits"] = value.clone();
    }
    if !o.read_only {
        for wi in &work_items {
            for p in crate::work::inherited_goal_protect(wi, &state_dir()) {
                if !o.protect.contains(&p) {
                    o.protect.push(p);
                }
            }
        }
    }
    if !o.protect.is_empty() && repo.is_none() {
        return Err("--protect needs a git repository".into());
    }
    normalize_protect(&mut o.protect)?;
    validate_allow(&mut o.allow, repo.as_deref(), &o.protect)?;
    if o.class_inferred && o.class_model_picked {
        if let Some((matched, total)) = o.class_inferred_paths {
            let tier_config = json!({
                "tiers": config.value["tiers"],
                "models": config.value["models"],
                "thinking": config.value["thinking"],
            });
            let model_display = format_model_display(&o, &tier_config);
            eprintln!(
                "{cli}: 推断为设计类 → {model_display}（依据：{matched}/{total} 个路径在 designPaths；不对就加 --class build 重派）", cli = crate::common::cli_name()
            );
        }
    }
    if let Some(warn) = crate::agy::agent_cost_warning(&config.value["agy"]) {
        eprintln!("{warn}");
    }
    if !o.allow.is_empty() {
        eprintln!("{cli}: open for this task / 本次开放：{}", o.allow.join(", "), cli = crate::common::cli_name());
    }
    let prompt_protected = if o.read_only {
        Vec::new()
    } else {
        protected_paths_in_prompt(&prompt, repo.as_deref(), &o.protect, &o.allow)
    };
    note_prompt_protected_paths(&prompt_protected);
    if !o.no_brief_check && crate::config::brief_check_enabled(&config.value) {
        let check_root = repo.as_deref().unwrap_or(&workdir);
        crate::brief_check::run_and_report(&prompt, check_root);
    }
    let capacities = crate::config::capacities(&config.value)?;
    if !config.ignored.is_empty() {
        eprintln!(
            "{cli}: {}: ignoring repository-only fields: {}",
            crate::config::user_path().display(),
            config.ignored.join(", "), cli = crate::common::cli_name()
        );
    }
    let mut extra = json!({"env":config.value["env"],"agentDeny":config.value["agentDeny"],"configSources":config.sources,"configCapacity":capacities,"tierModels":tier_models,"tierConfig":{"tiers":config.value["tiers"],"models":config.value["models"],"thinking":config.value["thinking"]}});
    extra["sourceBuild"] = config.value["sourceBuild"].clone();
    extra["sourceBuildRoot"] = json!(repo);
    extra["defaults"] = defaults;
    extra["resultChars"] = json!(config.value["resultChars"].as_u64().unwrap_or(20000));
    extra["cleanupKeepExecutables"] = config.value["cleanupKeepExecutables"].clone();
    extra["share"] = json!(o.share);
    extra["acceptBlind"] = config.value["acceptBlind"].clone();
    extra["controllerReviewPaths"] = config.value["controllerReviewPaths"].clone();
    extra["riskRules"] = config.value["riskRules"].clone();
    extra["diffCategories"] = config.value["diffCategories"].clone();
    if !o.read_only && !o.accept_set && config.value["acceptRules"].is_array() {
        extra["acceptRules"] = config.value["acceptRules"].clone();
    }
    if !o.read_only && !o.accept_also.is_empty() {
        extra["acceptAlso"] = json!(o.accept_also);
    }
    if let Some(class) = &o.class {
        extra["class"] = json!(class);
    }
    if !o.read_only {
        if let Some(rc) = crate::review::resolve_launch_config(
            &config.value,
            repo.as_deref(),
            o.review_model.as_deref(),
            config.origins["reviewModel"].as_str(),
        )? {
            extra["reviewConfig"] = rc;
        }
        let cur_model = o.model.as_deref().unwrap_or("");
        if crate::agy::is_agy(cur_model) {
            if let Some(esc) = crate::supervise::resolve_rework_escalation_target(
                &config.value,
                cur_model,
                o.thinking.as_deref().unwrap_or(""),
                &[],
            ) {
                extra["reworkEscalation"] = esc;
            }
        }
    }
    let remote_off =
        o.no_remote || setting_opt("REMOTE").as_deref() == Some("0");
    extra["remoteOff"] = json!(remote_off);
    extra["remote"] = if remote_off {
        json!(false)
    } else {
        config.value["remote"].clone()
    };
    if let Some(bound) = crate::gpu::router::resolve_launch_gpu(
        o.gpu.as_deref(),
        o.no_gpu,
        remote_off,
        o.read_only,
        &config.value,
        repo.as_deref(),
    )? {
        extra["gpu"] = bound.meta_gpu;
        extra["gpuEcho"] = json!(bound.echo_line);
        extra["gpuOff"] = json!(false);
        if let Some(rem) = bound.meta_remote {
            extra["remote"] = rem;
            extra["remoteOff"] = json!(false);
        } else {
            extra["remote"] = json!(false);
            if let Some((order, idx)) = bound.local_cuda_env {
                if !extra["env"].is_object() {
                    extra["env"] = json!({});
                }
                if let Some(map) = extra["env"].as_object_mut() {
                    map.insert("CUDA_DEVICE_ORDER".into(), json!(order));
                    map.insert("CUDA_VISIBLE_DEVICES".into(), json!(idx));
                }
            }
        }
    } else {
        extra["gpu"] = json!(false);
        extra["gpuOff"] = json!(o.no_gpu);
    }
    extra["resources"] = config.value["resources"].clone();
    extra["measure"] = config.value["measure"].clone();
    extra["measureCpus"] = config.value["measureCpus"].clone();
    extra["stall"] = config.value["stall"].clone();
    extra["checkIn"] = config.value["checkIn"].clone();
    extra["agy"] = config.value["agy"].clone();
    let (standing, sources) = standing_text(&config, o.read_only, &extra["agentDeny"]);
    extra["standing"] = json!(standing);
    extra["standingSources"] = sources;
    if !o.read_only {
        let default_accept = config.value["accept"].as_str().filter(|c| !c.is_empty());
        if !o.accept_set {
            o.accept = config.value["accept"].as_str().map(str::to_string);
        } else if let Some(default) = default_accept {
            if o.accept
                .as_deref()
                .is_some_and(|command| command != default)
            {
                eprintln!("{cli}: --accept replaces default accept {default:?}; use --accept-also COMMAND to keep it and append task tests / --accept 替换了默认验收；任务测试用 --accept-also 追加并保留默认验收", cli = crate::common::cli_name());
            }
        }
    }
    o.append_accept();
    let deny_accept_conflicts =
        crate::deny::conflicts(o.accept.as_deref(), &prompt, &extra["agentDeny"]);
    for command in &deny_accept_conflicts {
        eprintln!("验收命令 {command}：同事环境已隔离该命令，交付时由 supervisor 验收通道自动执行");
    }
    extra["denyAcceptConflicts"] = json!(deny_accept_conflicts);
    if !o.read_only && !o.evidence_set && o.evidence.is_none() {
        o.evidence = config.value["evidence"].as_str().map(str::to_string);
    }
    if let Some(top) = &repo {
        let cfg = worktree::work_config(&config.value, &crate::config::repo_config_path(top))?;
        if !o.read_only && !o.protect.is_empty() {
            let (paths, command) = worktree::generated(top)?;
            let overlap = paths
                .iter()
                .filter(|path| {
                    !worktree::matches_rule(path, &o.allow) && o.protect.iter().any(|rule| {
                        worktree::matches_rule(
                            path.trim_end_matches('/'),
                            std::slice::from_ref(rule),
                        ) || worktree::matches_rule(
                            rule.trim_end_matches('/'),
                            std::slice::from_ref(*path),
                        ) || rule == *path
                    })
                })
                .cloned()
                .collect::<Vec<_>>();
            if !overlap.is_empty() && !command.trim().is_empty() {
                eprintln!("{cli}: protected generated paths {} may only be changed by generated.command", overlap.join(", "), cli = crate::common::cli_name());
                extra["protectGenerated"] = json!({"paths":overlap,"command":command,"inputs":worktree::generated_inputs(top)?});
            }
        }
        if let Some(upstream) = &in_run {
            if let Some(rec) = &reconstructed_in {
                let mut wt = json!({
                    "source": rec.origin_repo,
                    "sourceWorkdir": workdir,
                    "config": cfg,
                    "in": upstream,
                    "reconstructedTree": rec.tree_sha,
                    "reconstructedSummary": rec.summary,
                });
                if let Some(base_commit) = &rec.base_commit {
                    wt["reconstructedBase"] = json!(base_commit);
                }
                if let Some(arch) = &rec.archive_dir {
                    wt["reconstructedArchive"] = json!(arch);
                }
                extra["worktree"] = wt;
            } else {
                extra["worktree"] = json!({
                    "source": s(&prior["worktree"], "path"),
                    "sourceWorkdir": s(&prior, "workdir"),
                    "config": cfg,
                    "in": upstream,
                });
            }
        } else if o.worktree || (o.read_only && !o.in_place) {
            extra["worktree"] = json!({"source":top,"sourceWorkdir":workdir,"config":cfg});
        } else if !o.read_only && !o.in_place {
            // In place, this run would edit the tree other runs are applied into.
            let busy = worktree::active_writes_on(&top.to_string_lossy(), None);
            if !busy.is_empty() {
                let names = busy
                    .iter()
                    .map(|(name, _)| name.as_str())
                    .collect::<Vec<_>>();
                eprintln!(
                    "{cli}: write task {} running on this source; this run uses a worktree so the source stays free for apply / 同源已有写入任务，本任务改用 worktree",
                    names.join(", "), cli = crate::common::cli_name()
                );
                o.worktree = true;
                extra["worktree"] = json!({"source":top,"sourceWorkdir":workdir,"config":cfg});
            }
        }
    }
    if o.worktree && repo.is_none() {
        return Err(format!(
            "--worktree needs a git repository: {}",
            workdir.display()
        ));
    }
    check_read_only_isolation(
        o.model.as_deref().unwrap_or(""),
        o.read_only,
        extra["worktree"].is_object(),
        o.in_place,
        repo.is_some(),
    )?;
    let mode = if o.read_only { "read-only" } else { "write" };
    if let Some(top) = &repo {
        if let Some(cand) = match_area_for_start(
            &config.value["areas"],
            top,
            &workdir,
            &prompt,
            work_item.as_ref(),
        ) {
            extra["areaCandidate"] = cand;
        }
    }
    if !o.read_only {
        if let Some(cand) = crate::cmd_out::resolve_config(&config.value) {
            extra["cmdOutCandidate"] = cand;
        }
    }
    if !prompt_protected.is_empty() {
        extra["promptProtectedPaths"] = json!(prompt_protected);
    }
    if let Some(ref vf) = resolved_verify_fixes {
        extra["verifyFixes"] = json!({
            "prevRun": vf.prev_run_id,
            "prevGitCommonDir": vf.prev_git_common_dir,
            "rootReviewRun": vf.root_review_run,
            "round": vf.round,
            "prevTree": vf.prev_tree,
            "currentTree": "",
        });
        extra["verifyFixesPrevResult"] = json!(&vf.prev_result_text);
        if let Some(ref root_text) = vf.root_result_text {
            extra["verifyFixesRootResult"] = json!(root_text);
        }
    }
    if crate::agy::is_agy(o.model.as_deref().unwrap_or("")) {
        crate::agy_accounts::preflight_agy_model_for_dispatch(
            o.model.as_deref().unwrap_or(""),
            o.thinking.as_deref().unwrap_or(""),
            None,
        )?;
    }
    let scout_first_cfg = crate::config::scout_first_enabled(&config.value);
    extra["scoutFirstEnabled"] = json!(scout_first_cfg);
    let is_high_cost_review = should_scout_high_cost_review(&o, in_run.as_deref(), &config.value);
    let wants_auto_scout = (!o.read_only && o.worktree) || is_high_cost_review;
    let mut scout_echo: Option<String> = None;
    if let Some(map_arg) = o.map.as_deref() {
        match resolve_reused_map(map_arg, &workdir, repo.as_deref())? {
            ReusedMapResolution::Ready(resolved) => {
                extra["reusedMap"] = json!({
                    "source": resolved.source,
                    "sourceKind": resolved.kind,
                    "baseCommit": resolved.base_commit,
                    "text": resolved.text,
                    "sourceRoots": resolved.source_roots,
                });
                scout_echo = Some(format!("探路：复用地图（{}）", resolved.source));
            }
            ReusedMapResolution::Pending(pending) => {
                extra["reusedMapPending"] = json!({
                    "source": pending.source,
                    "sourceKind": "run",
                    "runDir": pending.run_dir,
                    "sourceRoots": pending.source_roots,
                });
                extra["scoutRun"] = json!(&pending.source);
                extra["scoutRunDir"] = json!(&pending.run_dir);
                extra["rawBrief"] = json!(&prompt);
                scout_echo = Some(format!("探路：共享等待地图（{}）", pending.source));
            }
        }
    } else if wants_auto_scout {
        if o.no_scout {
            scout_echo = Some("探路：跳过（--no-scout）".to_string());
        } else if !crate::config::scout_first_enabled(&config.value) {
            scout_echo = Some("探路：跳过（scoutFirst: false）".to_string());
        } else if let Some(top) = repo.as_deref() {
            let cand_runs = collect_reusable_map_runs(top);
            let candidates =
                crate::scout_first::discover_reusable_maps(&prompt, top, &cand_runs);
            let mut auto_reused = false;
            if let Some(best) = crate::scout_first::pick_auto_reusable_map(&candidates) {
                if let Ok(ReusedMapResolution::Ready(resolved)) =
                    resolve_reused_map(&best.map_arg, &workdir, repo.as_deref())
                {
                    extra["reusedMap"] = json!({
                        "source": resolved.source,
                        "sourceKind": resolved.kind,
                        "baseCommit": resolved.base_commit,
                        "text": resolved.text,
                        "sourceRoots": resolved.source_roots,
                        "autoReused": true,
                    });
                    scout_echo = Some(format!("探路：自动复用热图（{}）", resolved.source));
                    auto_reused = true;
                }
            }
            if !auto_reused {
                for line in crate::scout_first::format_reusable_map_hints(&candidates) {
                    eprintln!("{cli}: {line}", cli = crate::common::cli_name());
                }
                match launch_scout_for_write(&o, &prompt, &workdir, top, &config) {
                    Ok(scout_dir) => {
                        let scout_id = scout_dir
                            .file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned();
                        extra["scoutFirst"] = json!(true);
                        extra["scoutRun"] = json!(&scout_id);
                        extra["scoutRunDir"] = json!(&scout_dir);
                        extra["rawBrief"] = json!(&prompt);
                        scout_echo = Some(format!("探路：先探路（{scout_id}）"));
                    }
                    Err(err) => {
                        let role_word = if o.read_only { "审阅" } else { "写手" };
                        eprintln!(
                            "{cli}: 探路启动失败（{err}），跳过探路直接派{role_word}",
                            cli = crate::common::cli_name()
                        );
                        extra["scoutLaunchError"] = json!(err);
                        scout_echo = Some("探路：跳过（探路启动失败）".to_string());
                    }
                }
            }
        }
    } else if !o.read_only && !o.no_scout {
        if let Some(top) = repo.as_deref() {
            let cand_runs = collect_reusable_map_runs(top);
            let candidates =
                crate::scout_first::discover_reusable_maps(&prompt, top, &cand_runs);
            for line in crate::scout_first::format_reusable_map_hints(&candidates) {
                eprintln!("{cli}: {line}", cli = crate::common::cli_name());
            }
        }
    }
    let mut created_auto_card: Option<(String, String)> = None;
    if should_auto_card(&o, &config.value) {
        let title = auto_card_title(o.card.as_deref(), o.name.as_deref(), &prompt);
        let origin = if o.card.is_some() { "manual" } else { "auto" };
        let card_repo = repo.as_deref().unwrap_or(&workdir);
        let created = crate::work::create_auto_card(&title, card_repo, origin)?;
        o.work = vec![created.id.clone()];
        created_auto_card = Some((created.id, created.title));
    }
    let run = match launch(o, &prompt, &workdir, mode, &extra, None) {
        Ok(run) => run,
        Err(err) => {
            if let Some((ref wid, _)) = created_auto_card {
                crate::work::rollback_auto_card(wid);
            }
            return Err(err);
        }
    };
    if let Some((wid, title)) = created_auto_card {
        eprintln!("{cli}: 已建工作项 {wid}「{title}」（合入后自动关闭）", cli = crate::common::cli_name());
    }
    if let Some(line) = scout_echo {
        eprintln!("{line}");
    }
    Ok(run)
}
/// Lines a `--minor` round may change before it counts as a rework after all.
const MINOR_LINES: u64 = 60;
/// Characters a `--minor` instruction may have.
const MINOR_CHARS: usize = 600;

/// Rework rounds already spent in the write conversation ending at `run`: every
/// rework reply that changed files after a round that had delivered changes, plus
/// minor replies that grew past [`MINOR_LINES`]. Answering a question, or a first
/// build after a round that changed nothing, is not rework. Also returns the
/// conversation's name (its first run's).
fn rework_used(run: &Path) -> (u64, String) {
    let mut used = 0;
    let mut current = run.to_path_buf();
    loop {
        let meta = json(current.join("meta.json"));
        let sum = json(current.join("summary.json"));
        let changes = &sum["changes"];
        let lines =
            changes["added"].as_u64().unwrap_or(0) + changes["deleted"].as_u64().unwrap_or(0);
        match (s(&meta, "continuation"), s(&meta["rework"], "kind")) {
            _ if b(&sum, "infrastructureFailure")
                || s(&sum, "state") == "blocked_mainline"
                || runs::state(&current) == "blocked_mainline" => {}
            (continuation, _)
                if runs::interrupted(continuation) || continuation == "blocked_mainline" => {}
            // A round that changed nothing (a question, a failed start) is not rework,
            // and neither is the round after one: that is the first build.
            (_, "rework")
                if changes["files"].as_u64().unwrap_or(0) > 0 && delivered(&meta, &current) =>
            {
                used += 1
            }
            (_, "minor") if lines > MINOR_LINES => used += 1,
            _ => {}
        }
        let parent = s(&meta, "parent");
        if parent.is_empty() {
            return (used, s(&meta, "name").to_string());
        }
        current = current.with_file_name(parent);
    }
}

pub fn rework_count(run: &Path) -> u64 {
    let meta = json(run.join("meta.json"));
    let walked = rework_used(run).0;
    let recorded = meta["rework"]["used"].as_u64().unwrap_or(0);
    walked.max(recorded)
}

/// Whether the round this reply answered had delivered work: it changed files
/// and did not stop to ask.
fn delivered(meta: &Value, run: &Path) -> bool {
    let parent = s(meta, "parent");
    if parent.is_empty() {
        return false;
    }
    let parent_dir = run.with_file_name(parent);
    let sum = json(parent_dir.join("summary.json"));
    sum["changes"]["files"].as_u64().unwrap_or(0) > 0
        && !b(&sum, "question")
        && !b(&sum, "infrastructureFailure")
        && s(&sum, "state") != "blocked_mainline"
        && runs::state(&parent_dir) != "blocked_mainline"
}

/// Rework budget for write conversations (`.delegate.json` `maxRework`, default 1):
/// past it, the caller finishes the work; `--minor` covers short fixes and
/// `--over-limit REASON` is an explicit, recorded exception.
fn rework_gate(
    parent: &Path,
    meta: &Value,
    o: &Options,
    prompt: &str,
    config: &Value,
) -> Res<Option<Value>> {
    if s(meta, "mode") != "write" {
        if o.minor || o.over_limit.is_some() {
            return Err("--minor and --over-limit apply to write conversations".into());
        }
        return Ok(None);
    }
    let limit = match config.get("maxRework") {
        Some(Value::Null) => None,
        Some(value) => value.as_u64(),
        None => Some(1),
    };
    let (used, name) = rework_used(parent);
    let parent_state = runs::state(parent);
    let parent_sum = json(parent.join("summary.json"));
    if runs::interrupted(&parent_state)
        || parent_state == "blocked_mainline"
        || s(&parent_sum, "state") == "blocked_mainline"
        || b(&parent_sum, "infrastructureFailure")
    {
        return Ok(Some(
            json!({"kind":"continuation","used":used,"limit":limit}),
        ));
    }
    if o.minor {
        let chars = prompt.chars().count();
        if chars > MINOR_CHARS {
            return Err(format!(
                "--minor is for short fixes: the instruction has {chars} characters (limit {MINOR_CHARS}); drop --minor to spend a rework round"
            ));
        }
        return Ok(Some(json!({"kind":"minor","used":used,"limit":limit})));
    }
    if b(&parent_sum, "question") || parent_sum["changes"]["files"].as_u64().unwrap_or(0) == 0 {
        // Answering a question or starting the build after a round with no changes.
        return Ok(Some(json!({"kind":"answer","used":used,"limit":limit})));
    }
    if let (Some(limit), None) = (limit, &o.over_limit) {
        if used >= limit {
            return Err(format!(
                "rework limit reached ({used}/{limit}) for {name}: finish it yourself (diff {name} --total, apply {name}, then fix in your tree), use reply --minor for a fix under {MINOR_CHARS} characters, or --over-limit '<reason>' to record an exception\n返工次数已用完（{used}/{limit}）：请主控接手（diff/apply 后自己改）；短修正用 --minor（说明不超过 {MINOR_CHARS} 字，改动超过 {MINOR_LINES} 行会补记一次返工）"
            ));
        }
    }
    let mut record = json!({"kind":"rework","used":used + 1,"limit":limit});
    if let Some(reason) = &o.over_limit {
        record["overLimit"] = json!(reason);
    }
    Ok(Some(record))
}

const FRESH_REPLY_HEADER: &str = "（这是同一任务的新会话：原任务说明附在下面，worktree 里保留着前几轮的改动，先看清现状再接着做。）";

/// Compose the prompt for a `--fresh` reply: header, root run's original brief
/// (`raw-brief.md`, falling back to extracted `prompt.md` when non-scout-first),
/// root run's `scout-map.md` if present, and finally the current reply text.
pub(crate) fn compose_fresh_reply_prompt(parent: &Path, parent_meta: &Value, raw_prompt: &str) -> String {
    let ancestors = crate::runs::chain_ancestors_to_run(parent);
    let root = ancestors.first().map(PathBuf::as_path).unwrap_or(parent);
    let root_meta = if root == parent {
        parent_meta.clone()
    } else {
        json(root.join("meta.json"))
    };
    let raw_brief = read(root.join("raw-brief.md"));
    let brief = if !raw_brief.trim().is_empty() {
        raw_brief.trim().to_string()
    } else {
        crate::history::extract_user_prompt(root, &root_meta)
    };
    let map_path = root.join("scout-map.md");
    let scout_map = if s(&root_meta["scout"], "status") == "dropped" {
        String::new()
    } else {
        crate::scout_first::truncate_scout_map_for_prompt(&read(&map_path), Some(&map_path))
    };
    let scout_map = scout_map.trim();
    let mut parts = vec![FRESH_REPLY_HEADER.to_string()];
    if !brief.is_empty() {
        parts.push(brief);
    }
    if !scout_map.is_empty() {
        parts.push(format!("## 探路交接笔记\n{scout_map}"));
    }
    parts.push(raw_prompt.to_string());
    parts.join("\n\n")
}

/// Pure read-only check of whether `run` already has a session that `launch::reply` can
/// continue (in `summary.json`, `events.jsonl`, Pi `sessionDir`, or `meta["fork"]`) without
/// mutating the filesystem.
pub(crate) fn has_continuable_session_readonly(run: &Path, meta: &Value, sum: &Value) -> bool {
    let sid = s(sum, "session");
    if !sid.is_empty() && agents::continuation_target(meta, sid).is_some() {
        return true;
    }
    let evs = runs::events(run);
    if let Some(id) = evs
        .iter()
        .rev()
        .find(|x| s(x, "e") == "session" && !s(x, "id").is_empty())
        .map(|x| s(x, "id"))
    {
        if agents::continuation_target(meta, id).is_some() {
            return true;
        }
    }
    let backend = agents::BackendKind::from_meta(meta);
    if backend.uses_session_files() {
        let sdir = s(meta, "sessionDir");
        if !sdir.is_empty() {
            for f in agents::session_files(Path::new(sdir)).into_iter().rev() {
                if let Some(stem) = f.file_stem().and_then(|x| x.to_str()) {
                    if let Some((_, id)) = stem.rsplit_once('_') {
                        if !id.is_empty() && agents::continuation_target(meta, id).is_some() {
                            return true;
                        }
                    }
                }
            }
        }
    }
    let fork = s(meta, "fork");
    if !fork.is_empty() {
        if !backend.uses_session_files() {
            return true;
        } else if Path::new(fork).is_file() {
            if let Some(fname) = Path::new(fork).file_name() {
                if let Some(stem) = Path::new(fname).file_stem().and_then(|x| x.to_str()) {
                    if let Some((_, id)) = stem.rsplit_once('_') {
                        if !id.is_empty() {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Read-only preflight check verifying that `parent` can actually be continued by `launch::reply`
/// BEFORE `reply --now` interrupts or stops an active run (and for finished/archived runs).
/// Never mutates run state or files on disk.
pub(crate) fn check_reply_continuable(parent: &Path, o: &Options, is_active: bool) -> Res<()> {
    check_reply_continuable_inner(parent, o, is_active, true)
}

fn check_reply_continuable_inner(
    parent: &Path,
    o: &Options,
    is_active: bool,
    check_nesting: bool,
) -> Res<()> {
    let meta = json(parent.join("meta.json"));
    let summary = json(parent.join("summary.json"));
    let parent_id = crate::notes::run_id(parent, &meta);
    let after_apply = !is_active
        && (parent.join(".applied-cleaned").exists()
            || (crate::archive::is_record(parent) && parent.join(".applied").exists()));
    let scout_question = !is_active && b(&meta, "scoutQuestion");

    if crate::archive::is_record(parent) && !after_apply {
        return Err(format!(
            "{parent_id} 已归档（工作区与会话已清理），无法继续投递；请用 `{cli} start ... --brief` 重派", cli = crate::common::cli_name()
        ));
    }

    let read_only = s(&meta, "mode") == "read-only";
    let shell = o.shell || b(&meta, "shell");
    if shell && (!read_only || !meta["worktree"].is_object()) {
        return Err("--shell requires a read-only worktree snapshot".into());
    }
    if !read_only
        && o.tier
            .as_deref()
            .is_some_and(|t| ["scout", "review"].contains(&t))
    {
        return Err(format!("{READS_ONLY}; this conversation writes"));
    }
    if o.sync && !meta["worktree"].is_object() {
        return Err("--sync requires a worktree conversation".into());
    }
    if o.sync {
        let existing_child = all_runs().into_iter().find(|run| {
            s(&json(run.join("meta.json")), "parent") == parent_id
                && runs::continues_conversation(run)
        });
        if let Some(existing) = existing_child {
            return Err(format!(
                "{parent_id} already has a reply ({}); wait for it and reply to that",
                existing.file_name().unwrap_or_default().to_string_lossy()
            ));
        }
    }
    if check_nesting {
        if let Some(e) = nesting_error() {
            return Err(e);
        }
    }

    if !after_apply && !scout_question && meta["worktree"].is_object() {
        let wt_path = s(&meta["worktree"], "path");
        if wt_path.is_empty() || !Path::new(wt_path).exists() {
            if is_active {
                let st = state(parent);
                return Err(format!(
                    "无法用 --now 打断 {parent_id}：工作区尚未就绪或不存在（当前状态：{st}），停掉后无法在同一工作区续跑；未修改运行状态。请改用不带 --now 的 `{cli} reply {parent_id} ...` 追加、等工作区就绪后再试，或用 `{cli} start ... --brief` 重派", cli = crate::common::cli_name()
                ));
            }
            return Err(format!(
                "the worktree of {parent_id} no longer exists: {wt_path}；无法继续投递，请用 `{cli} start ... --brief` 重派", cli = crate::common::cli_name()
            ));
        }
    }

    let legacy = agents::BackendKind::from_agent(s(&meta, "agent")).is_none()
        || (s(&meta, "agent") == crate::codex::BIN && !crate::codex::is_codex(s(&meta, "model")));
    let parent_backend = agents::BackendKind::from_meta(&meta);
    let explicit_cross_backend = if !o.fresh && !legacy && !after_apply && !scout_question && (o.model.is_some() || o.tier.is_some()) {
        let top = Some(s(&meta["worktree"], "source"))
            .filter(|x| !x.is_empty())
            .unwrap_or(s(&meta, "top"));
        if let Ok(cfg) = crate::config::load((!top.is_empty()).then_some(Path::new(top))) {
            if let Some(req_model) = o.model.as_deref() {
                let resolved = models::resolve_model(req_model, &cfg.value, &agents::pi_models())
                    .unwrap_or_else(|_| req_model.to_string());
                agents::BackendKind::from_model(&resolved) != parent_backend
            } else {
                let mut probe = o.clone();
                probe.read_only = read_only;
                let _ = choose_tier(&mut probe);
                apply_tier_model(&mut probe, &cfg.value)
                    .ok()
                    .and(probe.model)
                    .is_some_and(|m| agents::BackendKind::from_model(&m) != parent_backend)
            }
        } else {
            false
        }
    } else {
        false
    };
    if !o.fresh && !legacy && !after_apply && !scout_question && !explicit_cross_backend {
        if is_active {
            if !has_continuable_session_readonly(parent, &meta, &summary) {
                let st = state(parent);
                return Err(format!(
                    "无法用 --now 打断 {parent_id}：当前轮尚未建立可续接的会话（当前状态：{st}），停掉后无法在同一会话续跑；未修改运行状态。请改用不带 --now 的 `{cli} reply {parent_id} ...` 追加、等会话建立后再试，或用 `{cli} start ... --brief` 重派", cli = crate::common::cli_name()
                ));
            }
        } else {
            let sid = summary.get("session").and_then(Value::as_str).unwrap_or("");
            if sid.is_empty() || agents::continuation_target(&meta, sid).is_none() {
                return Err(format!(
                    "{parent_id} has no saved session to continue (runs before delegate 4.1 kept none)；可使用 `--fresh` 在同工作区开新会话，或用 `{cli} start ... --brief` 重派", cli = crate::common::cli_name()
                ));
            }
        }
    }
    Ok(())
}

pub fn reply(mut o: Options) -> Res<PathBuf> {
    let timeout_overridden = o.timeout.is_some();
    let evidence_overridden = o.evidence_set;
    let accept_overridden = o.accept_set;
    let accept_timeout_overridden = o.accept_timeout.is_some();
    let parent = runs::latest(runs::resolve(o.run.as_deref().unwrap_or("last"))?);
    let meta = json(parent.join("meta.json"));
    if o.work.is_empty() {
        o.work = crate::work::meta_work_ids(&meta);
    } else {
        let validated = validate_and_dedup_work_ids(&o.work)?;
        o.work = validated.into_iter().map(|w| w.id).collect();
    }
    o.share = strings(&meta["share"]);
    if active(&state(&parent)) {
        return Err(format!(
            "{} is still running; append directly with `{cli} reply` or wait before launching a new round",
            parent.file_name().unwrap_or_default().to_string_lossy(), cli = crate::common::cli_name()
        ));
    }
    let summary = json(parent.join("summary.json"));
    let after_apply = parent.join(".applied-cleaned").exists()
        || (crate::archive::is_record(&parent) && parent.join(".applied").exists());
    let scout_question = b(&meta, "scoutQuestion");
    let parent_name = crate::notes::run_id(&parent, &meta);
    if crate::archive::is_record(&parent) && !after_apply {
        return Err(format!(
            "{parent_name} 已归档（工作区与会话已清理），无法继续投递；请用 `{cli} start ... --brief` 重派", cli = crate::common::cli_name()
        ));
    }
    let compose_after_apply = after_apply && !o.fresh;
    if after_apply {
        o.fresh = true;
        eprintln!("{cli}: 原会话已合入，已开新会话续做", cli = crate::common::cli_name());
    } else if scout_question {
        o.fresh = true;
    }
    let existing_child = all_runs().into_iter().find(|run| {
        s(&json(run.join("meta.json")), "parent") == parent_name
            && runs::continues_conversation(run)
    });
    if o.sync {
        if let Some(existing) = &existing_child {
            return Err(format!(
                "{parent_name} already has a reply ({}); wait for it and reply to that",
                existing.file_name().unwrap_or_default().to_string_lossy()
            ));
        }
    }
    let requested_tier = o.tier.clone();
    let requested_model = o.model.clone();
    let requested_thinking = o.thinking_cli.clone();
    o.read_only = s(&meta, "mode") == "read-only";
    o.shell |= b(&meta, "shell");
    if o.shell && (!o.read_only || !meta["worktree"].is_object()) {
        return Err("--shell requires a read-only worktree snapshot".into());
    }
    if !o.read_only
        && requested_tier
            .as_deref()
            .is_some_and(|t| ["scout", "review"].contains(&t))
    {
        return Err(format!("{READS_ONLY}; this conversation writes"));
    }
    let legacy = agents::BackendKind::from_agent(s(&meta, "agent")).is_none()
        || (s(&meta, "agent") == crate::codex::BIN && !crate::codex::is_codex(s(&meta, "model")));
    if legacy && !o.fresh {
        o.fresh = true;
        eprintln!(
            "{cli}: {} 的会话无法由 Pi / agy / codex 续接，已开新会话",
            s(&meta, "agent"), cli = crate::common::cli_name()
        );
    }
    let mut session = if o.fresh {
        None
    } else {
        summary
            .get("session")
            .and_then(Value::as_str)
            .map(str::to_string)
    };
    if !after_apply
        && !scout_question
        && meta["worktree"].is_object()
        && !Path::new(s(&meta["worktree"], "path")).exists()
    {
        return Err(format!(
            "the worktree of {parent_name} no longer exists: {}；无法继续投递，请用 `{cli} start ... --brief` 重派",
            s(&meta["worktree"], "path"), cli = crate::common::cli_name()
        ));
    }
    if let Some(e) = nesting_error() {
        return Err(e);
    }
    o.agent = agents::AGENT.into();
    let switching = requested_tier.is_some() || requested_model.is_some();
    o.agent_pinned = requested_model.is_some() || (!switching && runs::agent_pinned(&meta));
    if requested_model.is_none() {
        o.tier = requested_tier
            .clone()
            .or_else(|| meta["tier"].as_str().map(str::to_string));
    }
    if !switching && !legacy {
        o.provider = meta["provider"].as_str().map(str::to_string);
        o.model = meta["model"].as_str().map(str::to_string);
        o.model_name = meta["modelName"].as_str().map(str::to_string);
        o.thinking = meta["thinking"].as_str().map(str::to_string);
        o.tier_inferred = b(&meta, "tierInferred");
    }
    o.retries = n(&meta, "retries");
    let mut added_allow = std::mem::take(&mut o.allow);
    o.protect = meta["protect"]
        .as_array()
        .map(|paths| {
            paths
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    if !o.read_only {
        let mut added_protect = false;
        for wid in &o.work {
            let inherited = crate::work::inherited_goal_protect_for_id(wid, &state_dir());
            for p in inherited {
                if !o.protect.contains(&p) {
                    o.protect.push(p);
                    added_protect = true;
                }
            }
        }
        if added_protect {
            normalize_protect(&mut o.protect)?;
        }
    }
    o.protect_reasons = meta["protectReasons"]
        .as_object()
        .map(|reasons| {
            reasons
                .iter()
                .filter_map(|(path, reason)| {
                    reason
                        .as_str()
                        .map(|reason| (path.clone(), reason.to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let allow_top = Some(s(&meta["worktree"], "source"))
        .filter(|x| !x.is_empty())
        .or_else(|| Some(s(&meta, "top")).filter(|x| !x.is_empty()))
        .map(Path::new);
    validate_allow(&mut added_allow, allow_top, &o.protect)?;
    let mut merged_allow = strings(&meta["allow"]);
    merged_allow.extend(added_allow.iter().cloned());
    merged_allow.sort();
    merged_allow.dedup();
    o.allow = merged_allow;
    if !added_allow.is_empty() {
        eprintln!("{cli}: open for this task / 本次开放：{}", o.allow.join(", "), cli = crate::common::cli_name());
    }
    if o.timeout.is_none() && !s(&meta, "timeout").is_empty() {
        o.timeout = Some(s(&meta, "timeout").into());
    }
    if !o.accept_set {
        o.accept = meta["accept"].as_str().map(str::to_string);
    }
    o.append_accept();
    if o.accept.as_deref() == Some("") {
        o.accept = None;
    }
    if o.accept_timeout.is_none() {
        o.accept_timeout = meta["acceptTimeoutSeconds"]
            .as_f64()
            .filter(|seconds| *seconds > 0.0)
            .map(|seconds| format!("{seconds}s"));
    }
    if !o.evidence_set {
        o.evidence = meta["evidenceCommand"].as_str().map(str::to_string);
    }
    if o.evidence_timeout.is_none() {
        o.evidence_timeout = meta["evidenceTimeoutSeconds"]
            .as_f64()
            .map(|seconds| format!("{seconds}s"));
    }
    if o.max_answer.is_none() {
        o.max_answer = meta["maxAnswer"].as_u64();
    }
    let raw_prompt = read_prompt(&mut o)?;
    let prompt_protected = if o.read_only {
        Vec::new()
    } else {
        protected_paths_in_prompt(&raw_prompt, allow_top, &o.protect, &o.allow)
    };
    note_prompt_protected_paths(&prompt_protected);
    let top = Some(s(&meta["worktree"], "source"))
        .filter(|x| !x.is_empty())
        .unwrap_or(s(&meta, "top"));
    let config = crate::config::load(Some(Path::new(top)))?;
    if let Some(warn) = crate::agy::agent_cost_warning(&config.value["agy"]) {
        eprintln!("{warn}");
    }
    if !o.no_brief_check
        && !o.brief_checked
        && crate::config::brief_check_enabled(&config.value)
    {
        let check_root = [
            s(&meta["worktree"], "source"),
            s(&meta, "top"),
            s(&meta, "workdir"),
        ]
        .into_iter()
        .find(|p| !p.is_empty() && Path::new(p).is_dir())
        .map(Path::new);
        if let Some(root) = check_root {
            crate::brief_check::run_and_report(&raw_prompt, root);
        }
    }
    let tier_models = if switching || legacy {
        if requested_model.is_none() {
            o.model = None;
        }
        choose_tier(&mut o)?;
        apply_tier_model(&mut o, &config.value)?
    } else {
        let listed = if agents::BackendKind::from_meta(&meta) == agents::BackendKind::Pi
            && !s(&meta, "agentBin").is_empty()
        {
            agents::pi_models_for(Path::new(s(&meta, "agentBin")))
        } else {
            agents::pi_models()
        };
        require_models(&config.value, &listed)?
    };
    o.agent = agents::colleague(o.model.as_deref().unwrap_or("")).into();
    missing_tools(&o.agent)?;
    // A conversation continues only on the backend that holds it (Pi, agy, or codex).
    // Resolve cross-backend switching BEFORE requiring a parent session or composing the prompt
    // so explicit cross-backend replies never fail early on a missing parent session and always
    // preserve the original task context via `compose_fresh_reply_prompt`.
    let parent_backend = agents::BackendKind::from_meta(&meta);
    let target_backend = agents::BackendKind::from_model(o.model.as_deref().unwrap_or(""));
    if !legacy && target_backend != parent_backend {
        if !o.fresh {
            eprintln!(
                "{cli}: 换到另一个同事（Pi / agy / codex），会话无法续接，已开新会话",
                cli = crate::common::cli_name()
            );
            o.fresh = true;
        }
        session = None;
    }
    if !o.fresh
        && (session.is_none()
            || agents::continuation_target(&meta, session.as_deref().unwrap_or("")).is_none())
    {
        return Err(format!(
            "{parent_name} has no saved session to continue (runs before delegate 4.1 kept none)；可使用 `--fresh` 在同工作区开新会话，或用 `{cli} start ... --brief` 重派", cli = crate::common::cli_name()
        ));
    }
    check_read_only_isolation(
        o.model.as_deref().unwrap_or(""),
        o.read_only,
        meta["worktree"].is_object(),
        false,
        !top.is_empty() && git_top_fast(Path::new(top)).is_some(),
    )?;
    let mut prompt = if compose_after_apply {
        format!(
            "原任务说明：\n{}\n\n上次答复：\n{}\n\n这次的追加说明：\n{}",
            read(parent.join("prompt.md")).trim(),
            read(parent.join("result.md")).trim(),
            raw_prompt
        )
    } else if o.fresh && !scout_question {
        compose_fresh_reply_prompt(&parent, &meta, &raw_prompt)
    } else {
        raw_prompt.clone()
    };
    if !switching {
        // Ordinary reply keeps the captured level; only env/CLI/--class may override it.
        let env = setting("THINKING", "");
        if !env.is_empty() {
            models::validate_thinking(&env)?;
            o.thinking = Some(env);
        } else if requested_thinking.is_some() {
            o.thinking = requested_thinking;
        } else if let Some(level) = o.class.as_deref().and_then(crate::fit::default_thinking) {
            o.thinking = Some(level.into());
        }
    }
    let mut reply_escalated_from: Option<String> = None;
    let mut reply_fresh_compact = false;
    let mut reply_rework_reason: Option<&'static str> = None;
    let mut reply_compact_notice: Option<String> = None;
    {
        let cur_model = o.model.as_deref().unwrap_or("");
        let cur_thinking = o.thinking.as_deref().unwrap_or("");
        let is_agy_writer = crate::agy::is_agy(cur_model) || o.agent == crate::agy::BIN;
        let esc_target = if is_agy_writer && !o.read_only {
            crate::supervise::resolve_rework_escalation_target(
                &config.value,
                cur_model,
                cur_thinking,
                &[],
            )
        } else {
            None
        };
        let parent_state_str = {
            let st = s(&summary, "state");
            if !st.is_empty() {
                st.to_string()
            } else {
                runs::state(&parent)
            }
        };
        let prior_reworks = rework_count(&parent);
        let elapsed_since_parent = iso_epoch(s(&summary, "finishedAt"))
            .map(|fin| (epoch() - fin as f64).max(0.0))
            .unwrap_or(0.0);
        let reply_plan = crate::supervise::decide_reply_rework_plan(
            is_agy_writer,
            !o.read_only,
            switching,
            o.fresh,
            o.agent_pinned,
            esc_target.is_some(),
            &parent_state_str,
            prior_reworks,
            elapsed_since_parent,
        );
        if reply_plan.escalate {
            if let Some(ref tgt) = esc_target {
                reply_escalated_from = Some(cur_model.to_string());
                o.model = Some(s(tgt, "model").to_string());
                o.model_name = Some(s(tgt, "modelName").to_string());
                o.thinking = tgt["thinking"].as_str().map(str::to_string);
                o.agent = agents::colleague(o.model.as_deref().unwrap_or("")).into();
                missing_tools(&o.agent)?;
            }
        }
        if reply_plan.fresh_compact {
            o.fresh = true;
            session = None;
            reply_fresh_compact = true;
            reply_rework_reason = Some(reply_plan.reason);
            let parent_workdir = {
                let wt_p = PathBuf::from(s(&meta["worktree"], "path"));
                if wt_p.is_dir() {
                    wt_p
                } else {
                    PathBuf::from(s(&meta, "workdir"))
                }
            };
            let accept_log_path = parent.join("accept.log");
            let verdict_path = {
                let rev = json(parent.join("review.json"));
                let vf = s(&rev, "verdictFile");
                if !vf.is_empty() {
                    let p = PathBuf::from(vf);
                    p.is_file().then_some(p)
                } else {
                    None
                }
            };
            let reason_label = match reply_plan.reason {
                "reply_cold_cache_escalate" => format!(
                    "距上次结束已超过 {}s（冷缓存 >300s）并自动升档",
                    elapsed_since_parent.round() as i64
                ),
                "reply_repeat_failure_escalate" => {
                    "二次失败自动升档（跨档位 KV 缓存失效）".to_string()
                }
                _ => format!(
                    "距上次结束已超过 {}s（冷缓存 >300s）",
                    elapsed_since_parent.round() as i64
                ),
            };
            prompt = crate::supervise::build_compact_rework_prompt(
                &parent,
                &parent_workdir,
                None,
                verdict_path.as_deref(),
                Some(&raw_prompt),
                (parent_state_str == "rejected" && accept_log_path.is_file())
                    .then_some(accept_log_path.as_path()),
                &reason_label,
            );
            reply_compact_notice = Some(if let Some(ref from_m) = reply_escalated_from {
                format!(
                    "{cli}: {reason_label}（{from_m} -> {} / {}），已开紧凑新会话续做",
                    o.model_name
                        .as_deref()
                        .or(o.model.as_deref())
                        .unwrap_or("default"),
                    o.thinking.as_deref().unwrap_or("default"),
                    cli = crate::common::cli_name()
                )
            } else {
                format!(
                    "{cli}: {reason_label}，已开紧凑新会话续做",
                    cli = crate::common::cli_name()
                )
            });
        }
    }
    let mut sticky_model_missing: Option<(String, String, String)> = None;
    if crate::agy::is_agy(o.model.as_deref().unwrap_or("")) {
        let target_model = o.model.as_deref().unwrap_or("");
        let target_thinking = o.thinking.as_deref().unwrap_or("");
        let pinned = s(&meta, "agyAccount");
        let inherited = if !pinned.is_empty() {
            pinned
        } else {
            s(&summary, "agyAccount")
        };
        let is_sticky_agy = !o.fresh
            && session.is_some()
            && agents::colleague(s(&meta, "model")) == crate::agy::BIN
            && !inherited.is_empty();
        crate::agy_accounts::preflight_agy_model_for_dispatch(
            target_model,
            target_thinking,
            is_sticky_agy.then_some(inherited),
        )?;
        if is_sticky_agy
            && crate::agy_accounts::account_known_missing_model(
                inherited,
                target_model,
                target_thinking,
            )
        {
            if let Some(target_acct) = crate::agy_accounts::select_account_for_missing_model(
                inherited,
                target_model,
                target_thinking,
                None,
            ) {
                if target_acct != inherited {
                    let eff_model = crate::agy_accounts::effective_agy_model_id(
                        target_model,
                        target_thinking,
                    );
                    o.fresh = true;
                    session = None;
                    prompt = compose_fresh_reply_prompt(&parent, &meta, &raw_prompt);
                    eprintln!(
                        "{cli}: 原账号 {inherited} 不含 {eff_model}，已换到 {target_acct} 开新会话", cli = crate::common::cli_name()
                    );
                    sticky_model_missing = Some((inherited.to_string(), target_acct, eff_model));
                }
            }
        }
    }
    let effective_agent_deny = if o.fresh {
        &config.value["agentDeny"]
    } else {
        &meta["agentDeny"]
    };
    let deny_accept_conflicts =
        crate::deny::conflicts(o.accept.as_deref(), &prompt, effective_agent_deny);
    for command in &deny_accept_conflicts {
        eprintln!("验收命令 {command}：同事环境已隔离该命令，交付时由 supervisor 验收通道自动执行");
    }
    let capacities = crate::config::capacities(&config.value)?;
    o.rework = if after_apply {
        None
    } else {
        rework_gate(&parent, &meta, &o, &raw_prompt, &config.value)?
    };
    if let Some(ref notice) = reply_compact_notice {
        eprintln!("{notice}");
    }
    if o.sync && !meta["worktree"].is_object() {
        return Err("--sync requires a worktree conversation".into());
    }
    let sync_mode = if o.sync_agent {
        Some(worktree::SyncMode::Agent)
    } else if o.sync {
        Some(worktree::SyncMode::Strict)
    } else if !o.no_sync
        && !after_apply
        && existing_child.is_none()
        && meta["worktree"].is_object()
        && s(&meta, "mode") == "write"
        && Path::new(s(&meta["worktree"], "path")).is_dir()
    {
        Some(worktree::SyncMode::Auto)
    } else {
        None
    };
    // Explicit `--sync` (`Strict`) and `--sync=agent` (`Agent`) run synchronously in foreground
    // because callers rely on immediate conflict / non-text conflict rejection; default `Auto`
    // sync moves to `_supervise` so interactive `reply` returns in <50ms.
    let (synced, deferred_sync_mode) = match sync_mode {
        Some(mode @ (worktree::SyncMode::Strict | worktree::SyncMode::Agent)) => (
            Some((mode, worktree::sync_with_mode(&parent, &meta, mode)?)),
            None,
        ),
        Some(worktree::SyncMode::Auto) => (None, Some(worktree::SyncMode::Auto)),
        None => (None, None),
    };
    if let Some((mode, report)) = &synced {
        let (notices, updated_prompt) = worktree::format_sync_feedback(*mode, report, &prompt);
        for notice in notices {
            eprintln!("{notice}");
        }
        prompt = updated_prompt;
    }
    let mut extra =
        json!({"parent":meta,"session":session,"env":meta["env"],"worktree":meta["worktree"]});
    if let Some(dmode) = deferred_sync_mode {
        extra["pendingSync"] = json!({
            "mode": match dmode {
                worktree::SyncMode::Auto => "auto",
                worktree::SyncMode::Agent => "agent",
                worktree::SyncMode::Strict => "strict",
            },
            "parentDir": parent.to_string_lossy(),
        });
    }
    extra["denyAcceptConflicts"] = json!(deny_accept_conflicts);
    if after_apply {
        extra["newAfterApply"] = json!(true);
        if meta["worktree"].is_object() {
            extra["worktree"] = json!({"source":top,"sourceWorkdir":s(&meta["worktree"],"sourceWorkdir"),
                "config":worktree::work_config(&config.value, &crate::config::repo_config_path(Path::new(top)))?});
        }
    } else if scout_question {
        if meta["worktree"].is_object() {
            extra["worktree"] = json!({
                "source": top,
                "sourceWorkdir": s(&meta["worktree"], "sourceWorkdir"),
                "config": worktree::work_config(&config.value, &crate::config::repo_config_path(Path::new(top)))?,
            });
        }
        let raw_brief = {
            let p = parent.join("raw-brief.md");
            if p.is_file() {
                read(&p)
            } else {
                s(&meta, "rawBrief").to_string()
            }
        };
        let scout_note = {
            let n = s(&meta, "scoutNote");
            if !n.is_empty() {
                n
            } else {
                s(&meta, "scoutL0")
            }
        };
        extra["scoutReplyCompose"] = json!({
            "rawBrief": raw_brief,
            "note": scout_note,
            "controllerReply": raw_prompt,
            "sourceMap": parent.join("scout-map.md"),
        });
        extra["scoutReply"] = json!(true);
        if meta["scout"].is_object() {
            extra["scoutCarried"] = meta["scout"].clone();
        }
        if !s(&meta, "scoutRun").is_empty() {
            extra["scoutRun"] = meta["scoutRun"].clone();
        }
    }
    extra["protectGenerated"] = meta["protectGenerated"].clone();
    if !added_allow.is_empty() && extra["protectGenerated"].is_object() {
        let kept: Vec<String> = strings(&extra["protectGenerated"]["paths"])
            .into_iter()
            .filter(|path| !worktree::matches_rule(path, &o.allow))
            .collect();
        if kept.is_empty() {
            extra.as_object_mut().unwrap().remove("protectGenerated");
        } else {
            extra["protectGenerated"]["paths"] = json!(kept);
        }
    }
    if !prompt_protected.is_empty() {
        extra["promptProtectedPaths"] = json!(prompt_protected);
    }
    extra["agentDeny"] = meta["agentDeny"].clone();
    if !o.read_only && meta["cmdOut"].is_object() && crate::cmd_out::resolve_config(&config.value).is_some() {
        extra["cmdOutInherited"] = meta["cmdOut"].clone();
    }
    extra["defaults"] = meta["defaults"].clone();
    if let Some(defaults) = extra["defaults"].as_object_mut() {
        if timeout_overridden {
            defaults.remove("timeout");
        }
        if evidence_overridden {
            defaults.remove("evidence");
        }
        if accept_overridden {
            defaults.remove("acceptAlso");
        }
        if accept_timeout_overridden {
            defaults.remove("acceptTimeout");
        }
    }
    extra["resultChars"] = json!(config.value["resultChars"].as_u64().unwrap_or(20000));
    extra["cleanupKeepExecutables"] = config.value["cleanupKeepExecutables"].clone();
    extra["share"] = meta["share"].clone();
    extra["acceptBlind"] = meta["acceptBlind"].clone();
    extra["controllerReviewPaths"] = if config.value["controllerReviewPaths"].is_array() {
        config.value["controllerReviewPaths"].clone()
    } else {
        meta["controllerReviewPaths"].clone()
    };
    extra["riskRules"] = if !config.value["riskRules"].is_null() {
        config.value["riskRules"].clone()
    } else {
        meta["riskRules"].clone()
    };
    extra["diffCategories"] = if !config.value["diffCategories"].is_null() {
        config.value["diffCategories"].clone()
    } else {
        meta["diffCategories"].clone()
    };
    if !o.read_only && !accept_overridden {
        extra["acceptRules"] = if config.value["acceptRules"].is_array() {
            config.value["acceptRules"].clone()
        } else {
            meta["acceptRules"].clone()
        };
        if !o.accept_also.is_empty() {
            extra["acceptAlso"] = json!(o.accept_also);
        } else if meta["acceptAlso"].is_array() {
            extra["acceptAlso"] = meta["acceptAlso"].clone();
        }
    }
    if !o.read_only {
        let inherited_cli_review_model = if o.review_model.is_none()
            && s(&meta["reviewConfig"], "modelSource") == "cli"
        {
            let prev = s(&meta["reviewConfig"], "modelName");
            (!prev.is_empty()).then_some(prev)
        } else {
            None
        };
        let cli_rev_model = o.review_model.as_deref().or(inherited_cli_review_model);
        if let Some(rc) = crate::review::resolve_launch_config(
            &config.value,
            (!top.is_empty()).then_some(Path::new(top)),
            cli_rev_model,
            config.origins["reviewModel"].as_str(),
        )? {
            extra["reviewConfig"] = rc;
        } else if meta["reviewConfig"].is_object() {
            extra["reviewConfig"] = meta["reviewConfig"].clone();
        }
    }
    let remote_off = if o.no_remote {
        true
    } else {
        match setting_opt("REMOTE") {
            Some(value) => value == "0",
            None => b(&meta, "remoteOff"),
        }
    };
    extra["remoteOff"] = json!(remote_off);
    extra["remote"] = if remote_off {
        json!(false)
    } else {
        config.value["remote"].clone()
    };
    match crate::gpu::router::resolve_reply_gpu(
        &meta,
        o.gpu.as_deref(),
        o.no_gpu,
        remote_off,
        &config.value,
        (!top.is_empty()).then_some(Path::new(top)),
    )? {
        crate::gpu::router::ReplyGpuResolution::Disabled => {
            extra["gpu"] = json!(false);
            extra["gpuOff"] = json!(true);
            if b(&meta["gpu"], "local") {
                extra["env"] = config.value["env"].clone();
            }
        }
        crate::gpu::router::ReplyGpuResolution::Bound(bound) => {
            extra["gpu"] = bound.meta_gpu;
            extra["gpuEcho"] = json!(bound.echo_line);
            extra["gpuOff"] = json!(false);
            if let Some(rem) = bound.meta_remote {
                extra["remote"] = rem;
                extra["remoteOff"] = json!(false);
                if b(&meta["gpu"], "local") {
                    extra["env"] = config.value["env"].clone();
                }
            } else {
                extra["remote"] = json!(false);
                if let Some((order, idx)) = bound.local_cuda_env {
                    if !extra["env"].is_object() {
                        extra["env"] = json!({});
                    }
                    if let Some(map) = extra["env"].as_object_mut() {
                        map.insert("CUDA_DEVICE_ORDER".into(), json!(order));
                        map.insert("CUDA_VISIBLE_DEVICES".into(), json!(idx));
                    }
                }
            }
        }
        crate::gpu::router::ReplyGpuResolution::Unchanged => {
            extra["gpu"] = json!(false);
            extra["gpuOff"] = json!(b(&meta, "gpuOff"));
        }
    }
    extra["lanePriority"] = json(parent.join("lane-priority.json"));
    extra["resources"] = meta["resources"].clone();
    extra["measure"] = meta["measure"].clone();
    extra["measureCpus"] = meta["measureCpus"].clone();
    extra["stall"] = meta["stall"].clone();
    extra["checkIn"] = meta["checkIn"].clone();
    extra["agy"] = crate::agy::inherit_for_reply(o.fresh, &meta["agy"], &config.value["agy"]);
    if crate::agy::is_agy(o.model.as_deref().unwrap_or("")) {
        let pinned = s(&meta, "agyAccount");
        let inherited = if !pinned.is_empty() {
            pinned
        } else {
            s(&summary, "agyAccount")
        };
        if !inherited.is_empty() {
            if !o.fresh && session.is_some() {
                extra["agyAccount"] = json!(inherited);
            } else if o.fresh {
                extra["parentAgyAccount"] = json!(inherited);
            }
        }
        if let Some((ref from_acct, ref to_acct, ref eff_model)) = sticky_model_missing {
            extra["preferredAgyAccount"] = json!(to_acct);
            extra["stickyModelMissing"] = json!({
                "from": from_acct,
                "to": to_acct,
                "model": eff_model,
            });
        }
    }
    if !o.read_only {
        let cur_model = o.model.as_deref().unwrap_or("");
        if crate::agy::is_agy(cur_model) {
            if let Some(esc) = crate::supervise::resolve_rework_escalation_target(
                &config.value,
                cur_model,
                o.thinking.as_deref().unwrap_or(""),
                &[],
            ) {
                extra["reworkEscalation"] = esc;
            }
        }
    }
    if reply_fresh_compact {
        extra["freshAgySession"] = json!(true);
    }
    if let Some(ref from_m) = reply_escalated_from {
        extra["escalatedFrom"] = json!(from_m);
    }
    if let Some(reason) = reply_rework_reason {
        extra["reworkPlan"] = json!(reason);
    }
    if o.fresh {
        extra["agentDeny"] = config.value["agentDeny"].clone();
        let (text, sources) = standing_text(
            &config,
            s(&meta, "mode") == "read-only",
            &extra["agentDeny"],
        );
        extra["standing"] = json!(text);
        extra["standingSources"] = sources;
    } else {
        extra["standing"] = meta["standing"].clone();
        extra["standingSources"] = meta["standingSources"].clone();
        extra["standingInherited"] = json!(true);
    }
    let sources = ["user", "repo"]
        .into_iter()
        .filter(|source| {
            config.sources.contains(source)
                || meta["configSources"]
                    .as_array()
                    .is_some_and(|sources| sources.iter().any(|s| s.as_str() == Some(source)))
        })
        .collect::<Vec<_>>();
    extra["configSources"] = json!(sources);
    extra["configCapacity"] = capacities;
    extra["tierModels"] = tier_models;
    extra["tierConfig"] = json!({"tiers": config.value["tiers"],"models":config.value["models"],"thinking":config.value["thinking"]});
    extra["tierCandidates"] = meta["tierCandidates"].clone();
    extra["tierCandidateIndex"] = meta["tierCandidateIndex"].clone();
    let thinking_env = setting("THINKING", "");
    let override_level = if thinking_env.is_empty() {
        o.thinking_cli.as_deref()
    } else {
        Some(thinking_env.as_str())
    };
    if let (Some(level), Some(candidates)) =
        (override_level, extra["tierCandidates"].as_array_mut())
    {
        for candidate in candidates {
            candidate["thinking"] = json!(level);
        }
    }
    extra["sourceBuild"] = config.value["sourceBuild"].clone();
    extra["sourceBuildRoot"] = meta.get("sourceBuildRoot").cloned().unwrap_or(json!(top));
    let parent_state = runs::state(&parent);
    if runs::interrupted(&parent_state) && s(&meta, "mode") == "write" {
        extra["continuation"] = json!(parent_state);
    }
    if let Some((mode, report)) = synced {
        if report.synced {
            extra["syncedBase"] = json!({
                "tree": report.base_tree,
                "head": report.base_head,
                "commit": report.base_commit,
                "dirty": report.source_dirty,
            });
            let mut sync_doc = json!({
                "files": report.paths,
                "conflicts": report.conflicts,
                "agent": o.sync_agent,
                "auto": mode == worktree::SyncMode::Auto,
            });
            if !report.gitlink_mainline.is_empty() {
                sync_doc["gitlinkMainline"] = json!(report.gitlink_mainline);
            }
            if !report.regenerate_paths.is_empty() {
                sync_doc["regeneratePaths"] = json!(report.regenerate_paths);
                if !report.generate_command.is_empty() {
                    sync_doc["generateCommand"] = json!(report.generate_command);
                }
            }
            extra["sync"] = sync_doc;
        } else if mode != worktree::SyncMode::Auto {
            extra["sync"] = json!({
                "files": report.paths,
                "conflicts": report.conflicts,
                "agent": o.sync_agent,
            });
        } else {
            let previous = json(parent.join("sync.json"));
            if b(&previous, "agent") {
                extra["sync"] = previous;
            }
        }
    } else {
        let previous = json(parent.join("sync.json"));
        if b(&previous, "agent") {
            extra["sync"] = previous;
        }
    }
    if extra["worktree"].is_null() {
        extra.as_object_mut().unwrap().remove("worktree");
    }
    if o.now {
        extra["replyNow"] = json!(true);
    }
    let child = launch(
        o,
        &prompt,
        Path::new(s(&meta, "workdir")),
        s(&meta, "mode"),
        &extra,
        Some(&parent),
    )?;
    if !after_apply && parent.join("sign.json").is_file() {
        let _ = fs::copy(parent.join("sign.json"), child.join("sign.json"));
    }
    let child_meta = json(child.join("meta.json"));
    let child_id = crate::events::run_id_for(&child, &child_meta);
    if parent.join("meta.json").is_file() && !crate::archive::is_record(&parent) {
        let replied_at = iso();
        let _ = update_run_meta(&parent, |parent_meta| {
            parent_meta["repliedAt"] = json!(&replied_at);
            if !child_id.is_empty() {
                parent_meta["repliedBy"] = json!(&child_id);
            }
            true
        });
        crate::index::upsert_run(&parent);
    }
    if let Some(scout_dir) = resolve_linked_scout_dir(&parent, &meta) {
        crate::supervise::mark_scout_consumed_by(
            &scout_dir,
            (!child_id.is_empty()).then_some(child_id.as_str()),
            true,
        );
    }
    crate::work::on_run_replied(&parent, &child);
    let rc = rework_count(&child);
    crate::history::record_reply(&meta, &child, rc);
    crate::board::refresh_for_run(&child);
    Ok(child)
}

fn resolve_linked_scout_dir(parent: &Path, meta: &Value) -> Option<PathBuf> {
    let scout_dir = s(meta, "scoutRunDir").trim();
    if !scout_dir.is_empty() {
        let p = PathBuf::from(scout_dir);
        if p.is_dir() {
            return Some(p);
        }
    }
    let scout_id = {
        let direct = s(meta, "scoutRun").trim();
        if !direct.is_empty() {
            direct
        } else {
            s(&meta["scout"], "run").trim()
        }
    };
    if scout_id.is_empty() {
        return None;
    }
    if let Some(runs_dir) = parent.parent() {
        let sibling = runs_dir.join(scout_id);
        if sibling.is_dir() {
            return Some(sibling);
        }
    }
    runs::resolve(scout_id).ok().filter(|p| p.is_dir())
}
pub fn active_machine(slots: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    if let Ok(e) = fs::read_dir(slots) {
        for e in e.flatten() {
            let p = e.path();
            if p.extension().is_some_and(|x| x == "slot") {
                let run = PathBuf::from(read(&p).trim());
                if run.join("meta.json").is_file() && (active(&state(&run)) || agent_alive(&run)) {
                    if !run.join(".waiting").exists() && !run.join(".scouting").exists() {
                        out.push(run);
                    }
                } else {
                    let _ = fs::remove_file(p);
                }
            }
        }
    }
    out
}

/// Read-only mirror of [`active_machine`]: scans machine-wide `.slot` files in `slots`,
/// excludes `.waiting` and `.scouting` runs, and never deletes stale `.slot` files or locks.
pub fn active_machine_readonly(slots: &Path) -> Vec<PathBuf> {
    let mut out = vec![];
    if let Ok(entries) = fs::read_dir(slots) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.extension().is_some_and(|x| x == "slot") {
                let run = PathBuf::from(read(&p).trim());
                if run.join("meta.json").is_file()
                    && (active(&state(&run)) || agent_alive(&run))
                    && !run.join(".waiting").exists()
                    && !run.join(".scouting").exists()
                {
                    out.push(run);
                }
            }
        }
    }
    out
}
/// Read-only listing of machine-active runs from `.slot` files.
/// Never blocks on `.start.lock` so read-only callers (`status`, `work`, TUI) cannot deadlock
/// with concurrent `start` calls.
pub fn machine_runs(slots: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(slots) else {
        return vec![];
    };
    entries
        .flatten()
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "slot"))
        .map(|entry| PathBuf::from(read(entry.path()).trim()))
        .filter(|run| run.join("meta.json").is_file() && active(&state(run)))
        .collect()
}
pub fn repo_key(path: &Path) -> String {
    let common = git_common_dir_fast(path).unwrap_or_else(|| path.to_path_buf());
    fs::canonicalize(&common)
        .or_else(|_| std::path::absolute(&common))
        .unwrap_or(common)
        .to_string_lossy()
        .into_owned()
}
pub fn repo_key_for_meta(meta: &Value) -> String {
    if let Some(key) = meta["repoKey"].as_str().filter(|key| !key.is_empty()) {
        return key.to_string();
    }
    let source = s(&meta["worktree"], "source");
    repo_key(Path::new(if source.is_empty() {
        s(meta, "workdir")
    } else {
        source
    }))
}
/// Invalid settings are errors; exhausted capacity is a queue reason.
pub fn capacity(active_runs: &[PathBuf], config: &Value, repo: &str) -> Res<Option<String>> {
    let total = crate::config::capacity(config, "maxActive", "MAX_ACTIVE", 32)?;
    let repo_total = crate::config::capacity(config, "repoMaxActive", "REPO_MAX_ACTIVE", 0)?;
    let floor_setting = setting("MIN_AVAILABLE_MB", "4096");
    if floor_setting.is_empty() || !floor_setting.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("DELEGATE_MIN_AVAILABLE_MB must be a non-negative integer (0 = no check), got {floor_setting:?}"));
    }
    let floor = floor_setting.parse::<u64>().map_err(|e| e.to_string())?;
    let repo_count = active_runs
        .iter()
        .filter(|run| repo_key_for_meta(&json(run.join("meta.json"))) == repo)
        .count();
    if total > 0 && active_runs.len() >= total as usize {
        return Ok(Some(format!(
            "总路数 / machine capacity (DELEGATE_MAX_ACTIVE={total})"
        )));
    }
    if repo_total > 0 && repo_count >= repo_total as usize {
        return Ok(Some(format!(
            "仓库路数 / repository capacity (DELEGATE_REPO_MAX_ACTIVE={repo_total})"
        )));
    }
    let available = read("/proc/meminfo")
        .lines()
        .find_map(|line| {
            line.strip_prefix("MemAvailable:")?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
        .map(|kb| kb / 1024);
    if floor > 0 && available.is_some_and(|mb| mb < floor) {
        return Ok(Some(format!(
            "可用内存 / available memory (DELEGATE_MIN_AVAILABLE_MB={floor})"
        )));
    }
    Ok(None)
}
fn tree_source_warnings(extra: &Value) -> Vec<String> {
    let tree = &extra["worktree"];
    if !tree.is_object() || !tree["in"].is_null() {
        return Vec::new();
    }
    let source = Path::new(s(tree, "source"));
    let mut warnings = Vec::new();
    for key in ["copy", "link"] {
        if let Some(items) = tree["config"][key].as_array() {
            for item in items.iter().filter_map(Value::as_str) {
                let path = source.join(item);
                let empty = path.is_dir()
                    && fs::read_dir(&path).is_ok_and(|mut entries| entries.next().is_none());
                if empty {
                    let gitlink = git(source, &["ls-files", "-s", "--", item])
                        .is_ok_and(|out| out.starts_with(b"160000 "));
                    warnings.push(format!(
                        "worktree.{key} source is empty{}: {}",
                        if gitlink {
                            " (uninitialized submodule)"
                        } else {
                            ""
                        },
                        path.display()
                    ));
                } else if !path.exists() && !path.is_symlink() {
                    warnings.push(format!(
                        "worktree.{key} source missing, skipping: {}",
                        path.display()
                    ));
                }
            }
        }
    }
    warnings
}
pub fn workdir_fallback_line(rel: &str) -> String {
    format!("工作目录 {rel} 在工作区里不存在（未纳入 git），已改在工作区根目录启动")
}

pub(crate) fn worktree_rel_workdir(source: &Path, origin: &Path) -> Option<PathBuf> {
    let rel = if let Ok(r) = origin.strip_prefix(source) {
        r.to_path_buf()
    } else {
        let canon_src = fs::canonicalize(source).ok()?;
        let canon_org = fs::canonicalize(origin).ok()?;
        canon_org.strip_prefix(&canon_src).ok()?.to_path_buf()
    };
    (!rel.as_os_str().is_empty()).then_some(rel)
}

/// Predict whether `rel` (a non-empty relative path inside `source`) will exist as a directory
/// inside the newly-prepared worktree for `tree` and `share`.
fn worktree_subdir_will_exist(tree: &Value, source: &Path, rel: &Path, share: &[String]) -> bool {
    let rel_str = rel.to_string_lossy();
    let reconstructed = s(tree, "reconstructedTree");
    if !reconstructed.is_empty() {
        let rev_spec = format!("{reconstructed}:{}", rel_str.replace('\\', "/"));
        if git(source, &["cat-file", "-e", &rev_spec]).is_ok() {
            return true;
        }
        let arch_str = s(tree, "reconstructedArchive");
        if !arch_str.is_empty() {
            let manifest = json(Path::new(arch_str).join("manifest.json"));
            for file in strings(&manifest["files"]) {
                if Path::new(&file).starts_with(rel) {
                    return true;
                }
            }
        }
    } else {
        let pathspec = format!(":(literal){rel_str}");
        if let Ok(out) = git(
            source,
            &[
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
                "--",
                &pathspec,
            ],
        ) {
            if !out.is_empty() {
                return true;
            }
        }
    }
    for key in ["copy", "link"] {
        if let Some(items) = tree["config"][key].as_array() {
            for item in items.iter().filter_map(Value::as_str) {
                let item_path = Path::new(item);
                let src_item = source.join(item_path);
                if (src_item.exists() || src_item.is_symlink())
                    && (rel.starts_with(item_path) || item_path.starts_with(rel))
                {
                    return true;
                }
            }
        }
    }
    for item in share {
        let item_abs = Path::new(item);
        if !item_abs.exists() && !item_abs.is_symlink() {
            continue;
        }
        if let Some(item_rel) = worktree_rel_workdir(source, item_abs) {
            if rel.starts_with(&item_rel) || item_rel.starts_with(rel) {
                return true;
            }
        }
    }
    false
}

/// Resolve the relative workdir for a worktree run and decide whether it must fall back to the
/// worktree root because the subdirectory will not exist in the checked-out worktree.
/// Returns `(effective_rel_for_wd, fallback_rel_if_missing)`.
pub(crate) fn resolve_worktree_subdir(
    tree: &Value,
    workdir: &Path,
    share: &[String],
) -> (PathBuf, Option<String>) {
    if !tree.is_object() {
        return (PathBuf::new(), None);
    }
    let source = Path::new(s(tree, "source"));
    if source.as_os_str().is_empty() {
        return (PathBuf::new(), None);
    }
    let origin = if tree["in"].is_string() && s(tree, "reconstructedTree").is_empty() {
        let sw = s(tree, "sourceWorkdir");
        if !sw.is_empty() {
            Path::new(sw)
        } else {
            workdir
        }
    } else {
        workdir
    };
    let Some(rel) = worktree_rel_workdir(source, origin) else {
        return (PathBuf::new(), None);
    };
    if worktree_subdir_will_exist(tree, source, &rel, share) {
        (rel, None)
    } else {
        (PathBuf::new(), Some(rel.to_string_lossy().into_owned()))
    }
}

/// Queued tasks claim pool slots only after admission, under the start lock.
/// Returns `Some(relative_path)` if the workdir fell back to the worktree root.
pub fn allocate_tree(
    tree: &mut Value,
    wd: &mut PathBuf,
    workdir: &Path,
    run: &Path,
    mode: &str,
    share: &[String],
) -> Option<String> {
    if tree.is_object() && s(tree, "path").is_empty() {
        let slots = tree["config"]["pool"].as_u64().unwrap_or(0);
        let slot = (mode == "write" && slots > 0 && tree["in"].is_null())
            .then(|| crate::pool::claim(Path::new(s(tree, "source")), run, slots))
            .flatten();
        if mode == "write" && slots > 0 && tree["in"].is_null() && slot.is_none() {
            eprintln!("{cli}: all {slots} pool slots are held; this task gets its own worktree", cli = crate::common::cli_name());
        }
        let path = slot.clone().unwrap_or_else(|| {
            cache_dir().join("worktrees").join(format!(
                "{}-{}",
                Path::new(s(tree, "source"))
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy(),
                run.file_name().unwrap_or_default().to_string_lossy()
            ))
        });
        if slot.is_some() {
            tree["pooled"] = json!(true);
            // Only the run that claimed the slot resets it; a reply continuing in the slot
            // copies this record and must find its conversation's files untouched.
            tree["claimedBy"] = json!(run.file_name().unwrap_or_default().to_string_lossy());
        }
        tree["path"] = json!(path);
        let (rel, fallback) = resolve_worktree_subdir(tree, workdir, share);
        *wd = if rel.as_os_str().is_empty() {
            path
        } else {
            path.join(rel)
        };
        return fallback;
    }
    None
}
fn check_read_only_isolation(
    model: &str,
    read_only: bool,
    has_worktree: bool,
    in_place: bool,
    has_git_repo: bool,
) -> Res<()> {
    if !read_only || has_worktree {
        return Ok(());
    }
    let backend = agents::BackendKind::from_model(model);
    if !backend.needs_ro_workspace() {
        return Ok(());
    }
    let bin = backend.bin();
    if in_place {
        return Err(format!(
            "refusing read-only {bin} with --in-place: {bin} runs with full permissions and requires an isolated read-only worktree snapshot / 拒绝在 --in-place 下运行只读 {bin}（全权限执行缺少独立只读快照隔离）；请去掉 --in-place，或换用自带只读工具限制的后端（如 Pi 模型 --model）"
        ));
    }
    if !has_git_repo {
        return Err(format!(
            "refusing read-only {bin} outside a git repository: {bin} runs with full permissions and requires an isolated read-only worktree snapshot / 拒绝在非 Git 目录运行只读 {bin}（全权限执行缺少独立只读快照隔离）；请在 Git 仓内运行，或换用自带只读工具限制的后端（如 Pi 模型 --model）"
        ));
    }
    Err(format!(
        "refusing read-only {bin} without an isolated read-only worktree snapshot: {bin} runs with full permissions / 拒绝在无独立只读快照时运行只读 {bin}；请去掉 --in-place、在 Git 仓内运行，或换用自带只读工具限制的后端（如 Pi 模型 --model）"
    ))
}

fn load_config_for_extra(extra: &Value) -> Res<crate::config::Config> {
    let top = [
        s(&extra["worktree"], "source"),
        s(&extra["parent"]["worktree"], "source"),
        s(&extra["parent"], "top"),
    ]
    .into_iter()
    .find(|p| !p.is_empty());
    crate::config::load(top.map(Path::new))
}

/// Reconcile backend-dependent state after capacity selection (`pick_tier_under_cap`) has
/// determined the final model. Guarantees that cross-backend overflow clears `session`/`fork`,
/// preserves the original task context via `compose_fresh_reply_prompt`, refreshes fresh
/// standing/agentDeny/agy state, validates the target backend binary & preflight, and enforces
/// read-only isolation for full-permission backends.
fn reconcile_post_cap_backend(
    o: &mut Options,
    extra: &mut Value,
    prompt: &mut String,
    workdir: &Path,
    mode: &str,
    parent_path: Option<&Path>,
    pre_colleague: &str,
) -> Res<()> {
    reconcile_post_cap_backend_with(
        o,
        extra,
        prompt,
        workdir,
        mode,
        parent_path,
        pre_colleague,
        missing_tools,
        |model, thinking| crate::agy_accounts::preflight_agy_model_for_dispatch(model, thinking, None),
    )
}

#[allow(clippy::too_many_arguments)]
fn reconcile_post_cap_backend_with<F, G>(
    o: &mut Options,
    extra: &mut Value,
    prompt: &mut String,
    workdir: &Path,
    mode: &str,
    parent_path: Option<&Path>,
    pre_colleague: &str,
    mut check_tools: F,
    mut preflight_agy: G,
) -> Res<()>
where
    F: FnMut(&str) -> Res<()>,
    G: FnMut(&str, &str) -> Res<()>,
{
    let final_model = o.model.as_deref().unwrap_or("").to_string();
    let final_backend = agents::BackendKind::from_model(&final_model);
    let final_colleague = final_backend.bin();
    o.agent = final_colleague.into();

    let mut cached_config: Option<crate::config::Config> = None;

    if extra["parent"].is_object() {
        let parent_backend = agents::BackendKind::from_meta(&extra["parent"]);
        if final_backend != parent_backend {
            extra["session"] = Value::Null;
            if let Some(obj) = extra.as_object_mut() {
                obj.remove("agyAccount");
            }
            if !o.fresh {
                eprintln!(
                    "{cli}: 换到另一个同事（Pi / agy / codex），会话无法续接，已开新会话",
                    cli = crate::common::cli_name()
                );
                o.fresh = true;
                if let Some(p_dir) = parent_path {
                    *prompt = compose_fresh_reply_prompt(p_dir, &extra["parent"], prompt);
                }
                let cfg = load_config_for_extra(extra)?;
                let fresh_deny = cfg.value["agentDeny"].clone();
                let (text, sources) = standing_text(&cfg, mode == "read-only", &fresh_deny);
                let fresh_agy =
                    crate::agy::inherit_for_reply(true, &extra["parent"]["agy"], &cfg.value["agy"]);
                let conflicts = crate::deny::conflicts(o.accept.as_deref(), prompt, &fresh_deny);
                extra["agentDeny"] = fresh_deny;
                extra["standing"] = json!(text);
                extra["standingSources"] = sources;
                extra["agy"] = fresh_agy;
                extra["denyAcceptConflicts"] = json!(conflicts);
                if let Some(obj) = extra.as_object_mut() {
                    obj.remove("standingInherited");
                }
                cached_config = Some(cfg);
            }
        }
    }

    if final_colleague != pre_colleague {
        check_tools(final_colleague)?;
        if final_backend == agents::BackendKind::Agy {
            preflight_agy(&final_model, o.thinking.as_deref().unwrap_or(""))?;
            if mode != "read-only" && extra["reworkEscalation"].is_null() {
                let cfg_res = match cached_config.as_ref() {
                    Some(c) => Ok(c),
                    None => {
                        if let Ok(c) = load_config_for_extra(extra) {
                            cached_config = Some(c);
                            Ok(cached_config.as_ref().unwrap())
                        } else {
                            Err(())
                        }
                    }
                };
                if let Ok(cfg) = cfg_res {
                    if let Some(esc) = crate::supervise::resolve_rework_escalation_target(
                        &cfg.value,
                        &final_model,
                        o.thinking.as_deref().unwrap_or(""),
                        &[],
                    ) {
                        extra["reworkEscalation"] = esc;
                    }
                }
            }
        } else if let Some(obj) = extra.as_object_mut() {
            for k in [
                "agyAccount",
                "parentAgyAccount",
                "preferredAgyAccount",
                "stickyModelMissing",
                "reworkEscalation",
            ] {
                obj.remove(k);
            }
        }
    }

    check_read_only_isolation(
        &final_model,
        mode == "read-only",
        extra["worktree"].is_object(),
        o.in_place,
        git_top_fast(workdir).is_some(),
    )?;
    Ok(())
}

struct LaunchRollback {
    run: PathBuf,
    slot_file: PathBuf,
    claimed_slot: Option<PathBuf>,
    armed: bool,
}
impl Drop for LaunchRollback {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.run.join("launch.pid"));
        if self.armed {
            if let Some(slot) = &self.claimed_slot {
                crate::pool::release(slot, &self.run);
            }
            let _ = fs::remove_file(&self.slot_file);
            let meta = json(self.run.join("meta.json"));
            crate::refs::delete_run(&self.run, &meta);
            let _ = fs::remove_dir_all(&self.run);
        }
    }
}

pub fn launch(
    mut o: Options,
    prompt: &str,
    workdir: &Path,
    mode: &str,
    extra: &Value,
    parent_path: Option<&Path>,
) -> Res<PathBuf> {
    if o.name.as_deref() == Some("") {
        o.name = None;
    }
    if o.name.is_none() && parent_path.is_none() {
        o.name = Some(default_run_name(o.card.as_deref(), None, prompt));
    }
    let root = runs_root();
    fs::create_dir_all(&root).map_err(|e| e.to_string())?;
    let slots = state_dir();
    fs::create_dir_all(&slots).map_err(|e| e.to_string())?;
    if setting("RUNS", "").is_empty() && !root.join(".gitignore").exists() {
        write(root.join(".gitignore"), "*\n")?;
    }

    // Pre-lock work: git rev-parse, config prep, timeout validation, model listing, and
    // agent identity probing all run OUTSIDE `.start.lock` so concurrent starts never
    // serialize slow subprocesses behind the admission lock.
    let source_str = s(&extra["worktree"], "source");
    let repo = repo_key(if source_str.is_empty() {
        workdir
    } else {
        Path::new(source_str)
    });
    let mut extra = extra.clone();
    if let Some(overflow) = &o.overflow {
        if let Some(tiers) = extra["tierConfig"]["tiers"].as_object_mut() {
            for rules in tiers.values_mut().filter_map(Value::as_array_mut) {
                for rule in rules.iter_mut().filter(|rule| rule.is_object()) {
                    rule["overflow"] = json!(overflow);
                }
            }
        }
    }
    let listed_pi_models = if !o.images.is_empty() || (o.tier_picked && !o.agent_pinned) {
        agents::pi_models()
    } else {
        Vec::new()
    };
    let timeout_seconds = o
        .timeout
        .as_deref()
        .map(seconds)
        .transpose()?
        .unwrap_or(0.0);
    let accept_timeout_seconds = o
        .accept_timeout
        .as_deref()
        .map(seconds)
        .transpose()?;
    let evidence_timeout_seconds = o
        .evidence
        .as_deref()
        .filter(|command| !command.is_empty())
        .map(|_| seconds(o.evidence_timeout.as_deref().unwrap_or("30m")))
        .transpose()?;
    let fallback_name = o.name.clone().unwrap_or_else(|| {
        prompt
            .lines()
            .find(|x| !x.trim().is_empty())
            .unwrap_or("")
            .trim()
            .chars()
            .take(120)
            .collect()
    });
    let display_name = o.name.clone().unwrap_or_else(|| {
        if extra["parent"].is_object() {
            format!("reply to {}", s(&extra["parent"], "name"))
        } else {
            fallback_name.clone()
        }
    });
    let slug = run_slug_for_name(o.name.as_deref().unwrap_or(""));
    let slug = if slug.is_empty() {
        format!("{:04x}", now_ns() as u16)
    } else {
        slug
    };
    let pre_colleague = agents::colleague(o.model.as_deref().unwrap_or("")).to_string();
    let pre_fork = extra
        .get("session")
        .and_then(Value::as_str)
        .filter(|x| !x.is_empty());
    let pre_parent_bin = s(&extra["parent"], "agentBin");
    let pre_identity = if !(extra["parent"].is_object() && pre_fork.is_some() && !pre_parent_bin.is_empty()) {
        agent_identity(&pre_colleague).ok()
    } else {
        None
    };

    let scout_first = b(&extra, "scoutFirst");
    let shared_map_pending = extra["reusedMapPending"].is_object();
    let wait_for_scout = scout_first || shared_map_pending;
    // Critical section: ONLY capacity/admission checks + run directory & slot registration
    // under the single short-lived `<state>/.state.lock` (<5ms, zero git/subprocess/sleep).
    let (run, slot_file, deferred, reason, queued_ns, model_cap, started_at, started_epoch, started_ns, queued_at, q_ahead, area_experiment, cmd_out_experiment) = {
        let _state_lock = crate::locks::acquire_state(&slots).map_err(|e| e.to_string())?;

        let active_runs = active_machine(&slots);
        if !wait_for_scout {
            capacity(&active_runs, &extra["configCapacity"], &repo)?;
        }
        if o.tier_picked && !o.agent_pinned {
            pick_tier_under_cap(&mut o, &mut extra, &active_runs, &listed_pi_models)?;
            o.agent = agents::colleague(o.model.as_deref().unwrap_or("")).into();
        }
        if !o.images.is_empty() {
            let model = o.model.as_deref().unwrap_or("");
            models::guard_images(model, &listed_pi_models)?;
        }
        let model_cap = models::model_cap(&extra["tierConfig"], o.model.as_deref().unwrap_or(""))?;
        let admission = json!({
            "configCapacity": extra["configCapacity"],
            "repoKey": repo,
            "model": o.model,
            "modelCap": model_cap,
            "parent": extra["parent"]["run"],
            "queuedNs": now_ns() as u64
        });
        let reason = if wait_for_scout {
            None
        } else {
            crate::queue::reason(&admission, &active_runs)?
        };
        let deferred = reason.is_some();
        if !deferred && mode == "write" && !o.parallel && !extra["worktree"].is_object() {
            for existing in all_runs() {
                let m = json(existing.join("meta.json"));
                if s(&m, "mode") == "write"
                    && s(&m, "workdir") == workdir.to_string_lossy()
                    && (active(&state(&existing)) || agent_alive(&existing))
                {
                    return Err(format!(
                        "write run {} is still active in {}; wait for it, use --read-only, or pass --allow-parallel-writes",
                        existing.file_name().unwrap_or_default().to_string_lossy(),
                        workdir.display()
                    ));
                }
            }
        }
        if let Some(parent) = parent_path {
            let p = parent.file_name().unwrap_or_default().to_string_lossy();
            let replies = all_runs()
                .into_iter()
                .filter(|r| {
                    s(&json(r.join("meta.json")), "parent") == p && runs::continues_conversation(r)
                })
                .collect::<Vec<_>>();
            if let Some(last) = replies.last() {
                return Err(format!(
                    "{p} already has a reply ({}); wait for it and reply to that",
                    last.file_name().unwrap_or_default().to_string_lossy()
                ));
            }
        }

        let stamp = format_time(true, "%Y%m%d-%H%M%S");
        let mut run = root.join(format!("{stamp}-{slug}"));
        while run.exists()
            || cache_dir()
                .join("archive")
                .join(run.file_name().unwrap_or_default())
                .exists()
        {
            run = root.join(format!("{stamp}-{slug}-{:04x}", now_ns() as u16));
        }
        fs::create_dir(&run).map_err(|e| e.to_string())?;
        fs::set_permissions(&run, fs::Permissions::from_mode(0o700))
            .map_err(|e| e.to_string())?;
        write(run.join("launch.pid"), format!("{}\n", std::process::id()))?;

        let started_at = iso();
        let started_epoch = epoch() as i64;
        let started_ns = now_ns() as u64;
        let area_experiment = if extra["areaCandidate"].is_object() {
            Some(assign_area_ab_locked(&slots, &repo, &extra["areaCandidate"]))
        } else {
            None
        };
        let cmd_out_experiment = if extra["cmdOutInherited"].is_object() {
            Some(extra["cmdOutInherited"].clone())
        } else if extra["cmdOutCandidate"].is_object() {
            Some(assign_cmd_out_ab_locked(&slots, &repo, &extra["cmdOutCandidate"]))
        } else {
            None
        };
        let mut provisional = json!({
            "run": run.file_name().unwrap_or_default().to_string_lossy(),
            "dir": run,
            "workdir": workdir,
            "mode": mode,
            "agent": agents::colleague(o.model.as_deref().unwrap_or("")),
            "tier": o.tier,
            "name": display_name,
            "caller": caller(),
            "callerSource": caller_source().map(|(_, source)| source),
            "model": o.model,
            "modelCap": model_cap,
            "repoKey": repo,
            "configCapacity": extra["configCapacity"],
            "worktree": extra["worktree"],
            "parent": if extra["parent"].is_object() { extra["parent"]["run"].clone() } else { Value::Null },
            "parallel": o.parallel,
            "startedAt": started_at,
            "startedEpoch": started_epoch,
            "startedNs": started_ns,
            "queuedNs": admission["queuedNs"].clone(),
        });
        if let Some(exp) = &area_experiment {
            provisional["area"] = exp["area"].clone();
            provisional["areaGroup"] = exp["group"].clone();
        }
        if let Some(exp) = &cmd_out_experiment {
            provisional["cmdOutGroup"] = exp["group"].clone();
        }
        if extra["reusedMap"].is_object() {
            let ms = s(&extra["reusedMap"], "source");
            if !ms.is_empty() {
                provisional["mapSource"] = json!(ms);
            }
            let mb = s(&extra["reusedMap"], "baseCommit");
            if !mb.is_empty() {
                provisional["mapBaseCommit"] = json!(mb);
            }
        } else if shared_map_pending {
            let ms = s(&extra["reusedMapPending"], "source");
            if !ms.is_empty() {
                provisional["mapSource"] = json!(ms);
            }
        }
        let (queued_at, q_ahead, queued_ns) = if wait_for_scout {
            touch(run.join(".scouting"));
            if scout_first {
                provisional["scoutFirst"] = json!(true);
            }
            provisional["scoutRun"] = extra["scoutRun"].clone();
            write_json(run.join("meta.json"), &provisional)?;
            (String::new(), 0usize, admission["queuedNs"].clone())
        } else if deferred {
            touch(run.join(".waiting"));
            crate::queue::enter(&run, &mut provisional)?;
            let ahead = crate::queue::ahead(&provisional);
            let q_reason = reason.as_deref().unwrap_or("总路数");
            crate::queue::update(&run, q_reason, ahead)?;
            (
                s(&provisional, "queuedAt").to_string(),
                ahead,
                provisional["queuedNs"].clone(),
            )
        } else {
            write_json(run.join("meta.json"), &provisional)?;
            (String::new(), 0usize, admission["queuedNs"].clone())
        };
        let hash = sha1_smol::Sha1::from(run.to_string_lossy().as_bytes())
            .digest()
            .to_string();
        let slot_file = slots.join(format!("{}.slot", &hash[..16]));
        write(&slot_file, format!("{}\n", run.display()))?;
        (
            run,
            slot_file,
            deferred,
            reason,
            queued_ns,
            model_cap,
            started_at,
            started_epoch,
            started_ns,
            queued_at,
            q_ahead,
            area_experiment,
            cmd_out_experiment,
        )
    };

    let mut rollback = LaunchRollback {
        run: run.clone(),
        slot_file,
        claimed_slot: None,
        armed: true,
    };
    let mut prompt_owned = prompt.to_string();
    reconcile_post_cap_backend(
        &mut o,
        &mut extra,
        &mut prompt_owned,
        workdir,
        mode,
        parent_path,
        &pre_colleague,
    )?;
    let prompt = prompt_owned.as_str();
    let extra = &extra;
    let name = fallback_name;
    let warnings = tree_source_warnings(extra);
    if !warnings.is_empty() {
        for warning in &warnings {
            eprintln!("{cli}: {warning}", cli = crate::common::cli_name());
        }
        write_json(run.join("warnings.json"), &json!(warnings))?;
    }
    let parent = &extra["parent"];
    let fork = extra
        .get("session")
        .and_then(Value::as_str)
        .filter(|x| !x.is_empty());
    let changed =
        parent.is_object() && fork.is_some() && o.accept.as_deref() != parent["accept"].as_str();
    let remaining = o.protect.iter().filter(|rule| !worktree::matches_rule(rule, &o.allow)).cloned().collect::<Vec<_>>();
    let mut scout_reply_map_end: Option<usize> = None;
    let scout_reply_composed: Option<String> = if extra["scoutReplyCompose"].is_object() {
        let rc = &extra["scoutReplyCompose"];
        let raw_brief = s(rc, "rawBrief");
        let note = {
            let n = s(rc, "note");
            if !n.is_empty() {
                n
            } else {
                s(rc, "l0")
            }
        };
        let ctrl_reply = s(rc, "controllerReply");
        let src_map = PathBuf::from(s(rc, "sourceMap"));
        let dest_map = run.join("scout-map.md");
        if src_map.is_file() {
            let _ = fs::copy(&src_map, &dest_map);
        }
        let _ = write(run.join("raw-brief.md"), raw_brief);
        let (composed, map_end) = crate::scout_first::build_writer_brief_with_end(
            raw_brief,
            note,
            Some(ctrl_reply),
            Some(&dest_map),
        );
        scout_reply_map_end = Some(map_end);
        Some(composed)
    } else if extra["reusedMap"].is_object() {
        let rm = &extra["reusedMap"];
        let map_text = s(rm, "text");
        let dest_map = run.join("scout-map.md");
        let _ = write(&dest_map, map_text);
        let _ = write(run.join("raw-brief.md"), prompt);
        let (composed, map_end) =
            crate::scout_first::build_writer_brief_with_end(prompt, map_text, None, Some(&dest_map));
        scout_reply_map_end = Some(map_end);
        Some(composed)
    } else {
        if wait_for_scout {
            let raw = s(extra, "rawBrief");
            let raw = if raw.is_empty() { prompt } else { raw };
            let _ = write(run.join("raw-brief.md"), raw);
        }
        None
    };
    let base_prompt = scout_reply_composed.as_deref().unwrap_or(prompt);
    let prompt_with_area: Option<String> = area_experiment.as_ref().and_then(|exp| {
        if !b(exp, "injected") {
            return None;
        }
        let l0_lines = strings(&exp["l0Lines"]);
        if l0_lines.is_empty() {
            return None;
        }
        Some(format!("{}\n\n{}", base_prompt.trim_end(), l0_lines.join("\n")))
    });
    let effective_prompt = prompt_with_area.as_deref().unwrap_or(base_prompt);
    let mut actual = if parent.is_object() && fork.is_some() {
        contract(
            effective_prompt,
            if changed && !o.hide_accept {
                o.accept.as_deref()
            } else {
                None
            },
            false,
            changed && (o.hide_accept || o.accept.is_none()),
            &remaining,
            &o.protect_reasons,
        )
    } else {
        contract(
            effective_prompt,
            if o.hide_accept {
                None
            } else {
                o.accept.as_deref()
            },
            mode == "read-only",
            false,
            &remaining,
            &o.protect_reasons,
        )
    };
    if !o.allow.is_empty() {
        actual.push_str(&format!("\n本次开放 / Open for this task only: {}. These paths are removed from the protected set for this task; this overrides any broader protection above. Other protected paths remain closed.\n", o.allow.join(", ")));
    }
    if mode == "write" {
        actual = format!("{}\n\n{WRITE_BOUNDARY}\n", actual.trim_end_matches('\n'));
        let source = s(&extra["worktree"], "source");
        let source = if source.is_empty() {
            s(extra, "sourceBuildRoot")
        } else {
            source
        };
        if !source.is_empty() && prompt.contains(source) {
            eprintln!("{cli}: note: prompt contains the source repository absolute path; other absolute paths are read-only / 提示包含源仓库绝对路径，勿在该路径写入", cli = crate::common::cli_name());
        }
    }
    if extra["protectGenerated"].is_object() {
        actual.push_str(&format!("\n\n生成物保护例外 / Generated protection exception: {} 只允许通过生成命令改动 / may only be changed by the generator: `{}`. You may run this command; completion reruns it and rejects manually edited generated output. This exception overrides the protected-path restriction only for these generated paths.\n", extra["protectGenerated"]["paths"], s(&extra["protectGenerated"], "command")));
    }
    if let Some(limit) = o.max_answer {
        actual.push_str(&format!(
            "\n\n答复不超过 {limit} 字 / Answer in no more than {limit} characters.\n"
        ));
    }
    if !o.share.is_empty() {
        actual.push_str(&format!("\n\n可读输入：{}（只读）\n", o.share.join("、")));
    }
    if extra["worktree"].is_object() {
        let source_root = {
            let root = s(extra, "sourceBuildRoot");
            if root.is_empty() {
                s(&extra["worktree"], "source")
            } else {
                root
            }
        };
        if !source_root.is_empty() {
            let wt_path = s(&extra["worktree"], "path");
            let worktree_root = (!wt_path.is_empty()).then(|| Path::new(wt_path));
            if let Some(note) = crate::brief_check::format_git_ignored_paths_note(
                base_prompt,
                Path::new(source_root),
                worktree_root,
            ) {
                actual.push_str(&format!("\n\n{note}\n"));
            }
        }
    }
    if let Some(conflicts) = extra["denyAcceptConflicts"]
        .as_array()
        .filter(|x| !x.is_empty())
    {
        let commands = conflicts
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("；");
        actual.push_str(&format!("\n\n验收命令冲突说明：以下命令命中 agentDeny，由主控负责运行：{commands}。同事无需运行这些命令。\n"));
    }
    let standing = s(extra, "standing");
    let inherited = b(extra, "standingInherited");
    if !inherited && !standing.is_empty() {
        actual.push_str(&format!("\n\n{standing}\n"));
    }
    eprintln!(
        "{cli}: standing 附加 {} 行，来源 {}{}",
        if inherited {
            0
        } else {
            standing.lines().count()
        },
        extra["standingSources"],
        if inherited { "（已有会话）" } else { "" }, cli = crate::common::cli_name()
    );
    let model = o.model.as_deref().unwrap_or("（后端默认）");
    let alias_input = o.model_name.as_deref().unwrap_or(model);
    let resolved_alias = models::selected_alias(alias_input, &extra["tierConfig"]);
    let model_cost = models::model_cost(alias_input, &extra["tierConfig"]);
    let model_display = format_model_display(&o, &extra["tierConfig"]);
    let inferred_name = match model_cost {
        Some(cost) => format!("{resolved_alias}〔{cost}〕"),
        None => o.model_name.as_deref().unwrap_or(model).to_string(),
    };
    let rule = if o.tier_picked {
        models::tier_rules(&extra["tierConfig"], o.tier.as_deref().unwrap_or("review"))
            .into_iter()
            .nth(extra["tierCandidateIndex"].as_u64().unwrap_or(0) as usize)
            .unwrap_or(Value::Null)
    } else {
        json!(o.model_name)
    };
    let source: String = if !setting("THINKING", "").is_empty() {
        "环境".into()
    } else if o.thinking_cli.is_some() {
        "CLI".into()
    } else if let Some(class) = o
        .class
        .as_deref()
        .filter(|c| crate::fit::default_thinking(c).is_some())
    {
        if o.class_inferred {
            format!("类别 {class}（推断）")
        } else {
            format!("类别 {class}")
        }
    } else if parent_path.is_some()
        && !o.tier_picked
        && !o.agent_pinned
        && !o.class_model_picked
    {
        "原会话".into()
    } else {
        models::thinking_source(None, &rule, &extra["tierConfig"]).into()
    };
    let level = format!(
        "{}〔{}〕",
        o.thinking.as_deref().unwrap_or("后端默认"),
        source
    );
    if o.tier_inferred && o.tier_picked {
        if o.class.is_some() {
            eprintln!(
                "{}",
                models::inference_notice(
                    o.tier.as_deref().unwrap_or("review"),
                    &inferred_name,
                    model,
                    Some(&level)
                )
            );
        } else {
            eprintln!(
                "{}",
                models::inference_notice(
                    o.tier.as_deref().unwrap_or("review"),
                    &inferred_name,
                    model,
                    o.thinking.as_deref()
                ) + &format!("〔{source}〕")
            );
        }
    } else if parent_path.is_some()
        && !o.tier_picked
        && !o.agent_pinned
        && !o.class_model_picked
    {
        eprintln!("{cli}: 沿用原会话的模型 {model_display}，thinking {level}", cli = crate::common::cli_name());
    } else if o.agent_pinned {
        if o.class_inferred {
            eprintln!(
                "{cli}: 固定模型 {model_display}，thinking {level}（--model；类别 {}（推断））",
                o.class.as_deref().unwrap_or(""), cli = crate::common::cli_name()
            );
        } else {
            eprintln!("{cli}: 固定模型 {model_display}，thinking {level}（--model）", cli = crate::common::cli_name());
        }
    } else if o.class_model_picked {
        let class_tag = if o.class_inferred {
            format!("{}（推断）", o.class.as_deref().unwrap_or(""))
        } else {
            o.class.as_deref().unwrap_or("").to_string()
        };
        let role_tag = o
            .route_decision
            .as_ref()
            .and_then(|d| d["matchedRole"].as_str())
            .filter(|r| !r.is_empty())
            .map(|r| format!(" → role:{r}"))
            .unwrap_or_default();
        eprintln!(
            "{cli}: 类别 {class_tag}（classModels{role_tag}），模型 {model_display}，thinking {level}", cli = crate::common::cli_name()
        );
    } else {
        eprintln!(
            "{cli}: {} 档，模型 {model_display}，thinking {level}",
            o.tier.as_deref().unwrap_or(""), cli = crate::common::cli_name()
        );
    }
    if let Some(fallback) = &o.class_model_fallback {
        eprintln!("{cli}: {fallback}", cli = crate::common::cli_name());
    }

    if let Some(class) = &o.class {
        match crate::fit::notices(
            class,
            o.model_name.as_deref().unwrap_or(model),
            &extra["tierConfig"],
        ) {
            Ok(notices) => {
                for notice in notices {
                    eprintln!("{cli}: {notice}", cli = crate::common::cli_name());
                }
            }
            Err(error) => {
                eprintln!("{cli}: 适配卡未读取（{error}）；请检查 {cli} fit --json", cli = crate::common::cli_name())
            }
        }
    }
    if extra["defaults"].as_object().is_some_and(|d| !d.is_empty()) {
        eprintln!("{cli}: 生效默认值及来源 {}", extra["defaults"], cli = crate::common::cli_name());
    }
    if b(extra, "remoteOff") {
        eprintln!("{cli}: 远程：关", cli = crate::common::cli_name());
    }
    if !s(extra, "gpuEcho").is_empty() {
        eprintln!("{cli}: {}", s(extra, "gpuEcho"), cli = crate::common::cli_name());
    }
    if parent_path.is_none() {
        let has_in_run = extra["worktree"]["in"].is_string();
        let scout_first_cfg = extra
            .get("scoutFirstEnabled")
            .and_then(Value::as_bool)
            .unwrap_or(true);
        if let Some(warning) =
            high_cost_bare_scan_warning(&o, has_in_run, scout_first_cfg, &extra["tierConfig"])
        {
            eprintln!("{warning}");
        }
    }
    write(
        run.join("prompt.md"),
        if actual.ends_with('\n') {
            actual
        } else {
            format!("{actual}\n")
        },
    )?;
    let mut fork_value = fork.map(str::to_string);
    let mut pending_fork = Value::Null;
    if let (true, Some(fork_id), true) = (
        parent.is_object(),
        fork,
        !agents::BackendKind::from_meta(parent).uses_session_files(),
    ) {
        // agy and codex keep the conversation themselves; the reply continues it by id.
        fork_value = Some(fork_id.to_string());
    } else if let (true, Some(fork_id)) = (parent.is_object(), fork) {
        let source = session_file(s(parent, "sessionDir"), fork_id)
            .ok_or_else(|| "missing parent session".to_string())?;
        let target = run
            .join("fork")
            .join(source.file_name().unwrap_or_default());
        pending_fork = json!({
            "source": source,
            "target": target,
        });
        fork_value = Some(target.to_string_lossy().into());
    }
    let mut tree = extra["worktree"].clone();
    let mut wd = workdir.to_path_buf();
    // Only an already-allocated worktree (e.g. `reply` reusing its parent's checkout) skips
    // `worktree::prepare`; newly allocated trees and newly claimed pool slots are reset/checked
    // out by `_supervise`, so inspecting their stale on-disk directory here would misclassify
    // newly tracked subdirectories in a reused pool slot.
    let reused_existing_tree = tree.is_object() && !s(&tree, "path").is_empty();
    let mut workdir_fallback: Option<String> = None;
    if !deferred && !wait_for_scout {
        workdir_fallback = allocate_tree(&mut tree, &mut wd, workdir, &run, mode, &o.share);
    } else if tree.is_object() && s(&tree, "path").is_empty() {
        let (_, fb) = resolve_worktree_subdir(&tree, workdir, &o.share);
        workdir_fallback = fb;
    }
    if reused_existing_tree && workdir_fallback.is_none() {
        let wt_path_str = s(&tree, "path");
        if !wt_path_str.is_empty() && !wd.is_dir() && Path::new(wt_path_str).is_dir() {
            let wt_path = Path::new(wt_path_str);
            let rel = worktree_rel_workdir(wt_path, &wd)
                .or_else(|| {
                    let src = s(&tree, "source");
                    let sw = s(&tree, "sourceWorkdir");
                    (!src.is_empty() && !sw.is_empty())
                        .then(|| worktree_rel_workdir(Path::new(src), Path::new(sw)))
                        .flatten()
                })
                .map(|p| p.to_string_lossy().into_owned())
                .filter(|r| !r.is_empty());
            wd = wt_path.to_path_buf();
            workdir_fallback = rel;
        }
    }
    if let Some(ref rel) = workdir_fallback {
        if !b(extra, "scoutForWrite") {
            eprintln!("{}", workdir_fallback_line(rel));
        }
    }
    let run_id = run.file_name().unwrap_or_default().to_string_lossy();
    let claimed_slot = b(&tree, "pooled") && s(&tree, "claimedBy") == run_id;
    if claimed_slot {
        let p = PathBuf::from(s(&tree, "path"));
        if !p.as_os_str().is_empty() {
            rollback.claimed_slot = Some(p);
        }
    }
    let new_tree =
        tree.is_object() && (claimed_slot || !Path::new(s(&tree, "path")).exists());
    let top = if tree.is_object() {
        let p = PathBuf::from(s(&tree, "path"));
        if !p.as_os_str().is_empty() {
            p
        } else {
            PathBuf::from(s(&tree, "source"))
        }
    } else {
        git_top_fast(&wd).unwrap_or_default()
    };
    let mut exclude = vec![];
    if tree.is_object() {
        for key in ["copy", "link"] {
            if let Some(a) = tree["config"][key].as_array() {
                exclude.extend(a.iter().filter_map(Value::as_str).map(str::to_string));
            }
        }
        let source = Path::new(s(&tree, "source"));
        for item in &o.share {
            if let Ok(relative) = Path::new(item).strip_prefix(source) {
                if !relative.as_os_str().is_empty() {
                    exclude.push(relative.to_string_lossy().into_owned());
                }
            }
        }
    }
    let applied_base = if parent.is_object() && !b(extra, "newAfterApply") {
        let parent_dir = Path::new(s(parent, "dir"));
        let synced = json(parent_dir.join(".sync-base"));
        let state = if !s(&synced, "tree").is_empty() {
            synced
        } else {
            json(parent_dir.join(".applied"))
        };
        if !s(&state, "tree").is_empty() {
            state
        } else {
            parent["appliedBase"].clone()
        }
    } else {
        Value::Null
    };
    let chain_base = if !s(&extra["syncedBase"], "tree").is_empty() {
        s(&extra["syncedBase"], "tree").to_string()
    } else if !b(extra, "newAfterApply") && !s(parent, "chainBase").is_empty() {
        s(parent, "chainBase").to_string()
    } else {
        String::new()
    };
    let mut meta = json!({"run":run.file_name().unwrap_or_default().to_string_lossy(),"dir":run,"workdir":wd,"mode":mode,"agent":agents::colleague(o.model.as_deref().unwrap_or("")),"tier":o.tier,"name":o.name.clone().unwrap_or_else(||if parent.is_object(){format!("reply to {}",s(parent,"name"))}else{name}),"caller":caller(),"callerSource":caller_source().map(|(_, source)| source),"provider":o.provider,"model":o.model,"thinking":o.thinking,"timeout":o.timeout,"timeoutSeconds":timeout_seconds,"accept":o.accept,"acceptTimeoutSeconds":accept_timeout_seconds,"retries":o.retries,"images":o.images,"protect":o.protect,"top":if top.as_os_str().is_empty(){Value::Null}else{json!(top)},"base":Value::Null,"snapshotExclude":exclude,"worktree":tree,"env":extra.get("env").cloned().unwrap_or(json!({})),"chainBase":chain_base,"appliedBase":applied_base,"sessionDir":run.join("session"),"parent":if parent.is_object(){parent["run"].clone()}else{Value::Null},"fork":fork_value,"parallel":o.parallel,"startedAt":started_at,"startedEpoch":started_epoch,"startedNs":started_ns,"phase":"preparing","pendingPrepare":true,"newTree":new_tree});
    if pending_fork.is_object() {
        meta["pendingFork"] = pending_fork;
    }
    if extra["pendingSync"].is_object() {
        meta["pendingSync"] = extra["pendingSync"].clone();
    }
    if b(extra, "newAfterApply") {
        meta["newAfterApply"] = json!(true);
    }
    if b(extra, "replyNow") {
        meta["replyNow"] = json!(true);
    }
    if let Some(ref rel) = workdir_fallback {
        meta["workdirFallback"] = json!(rel);
    }
    // A forked session continues on the executable that wrote it: Pi and rpi
    // keep different session formats. Never reuse parent's binary across backends.
    let parent_bin = s(parent, "agentBin");
    let same_backend_as_parent = parent.is_object()
        && agents::BackendKind::from_meta(parent)
            == agents::BackendKind::from_model(o.model.as_deref().unwrap_or(""));
    let (agent_bin, agent_version) =
        if !meta["fork"].is_null() && same_backend_as_parent && !parent_bin.is_empty() {
            if !Path::new(parent_bin).is_file() {
                return Err(format!(
                    "this conversation ran on {parent_bin}, which is gone; continue with --fresh"
                ));
            }
            (
                PathBuf::from(parent_bin),
                parent["agentVersion"].as_str().map(str::to_string),
            )
        } else if s(&meta, "agent") == pre_colleague {
            if let Some(id) = pre_identity {
                id
            } else {
                agent_identity(s(&meta, "agent"))?
            }
        } else {
            agent_identity(s(&meta, "agent"))?
        };
    meta["modelCap"] = model_cap;
    meta["queuedNs"] = queued_ns;
    if !queued_at.is_empty() {
        meta["queuedAt"] = json!(queued_at);
    }
    meta["agentPinned"] = json!(o.agent_pinned);
    if let Some(command) = o.evidence.filter(|command| !command.is_empty()) {
        meta["evidenceCommand"] = json!(command);
        meta["evidenceTimeoutSeconds"] = json!(evidence_timeout_seconds.unwrap_or(1800.0));
    }
    meta["allow"] = json!(o.allow);
    meta["shell"] = json!(o.shell);
    if meta["worktree"].is_object() {
        let source = PathBuf::from(s(&meta["worktree"], "source"));
        let fresh_wt = b(extra, "newAfterApply") || b(extra, "scoutReply");
        if !s(&extra["syncedBase"], "head").is_empty() {
            meta["netBase"] = extra["syncedBase"]["head"].clone();
        } else if !fresh_wt && parent.is_object() && !s(parent, "netBase").is_empty() {
            meta["netBase"] = parent["netBase"].clone();
            if b(parent, "netBaseRebased") {
                meta["netBaseRebased"] = json!(true);
                if !s(parent, "netBaseTree").is_empty() {
                    meta["netBaseTree"] = parent["netBaseTree"].clone();
                }
            }
        } else if !wait_for_scout {
            if let Some(head) = read_git_head(&source) {
                meta["netBase"] = json!(head);
            }
        }
    }
    meta["agentBin"] = json!(agent_bin);
    meta["configSources"] = extra.get("configSources").cloned().unwrap_or(json!([]));
    meta["configCapacity"] = extra["configCapacity"].clone();
    meta["tierModels"] = extra["tierModels"].clone();
    let model_costs = minimal_model_costs(o.model_name.as_deref(), o.model.as_deref(), extra);
    if !model_costs.is_empty() {
        meta["modelCosts"] = Value::Object(model_costs);
    }
    if inherited {
        meta["standingInherited"] = json!(true);
    }
    meta["tierCandidates"] = extra["tierCandidates"].clone();
    meta["tierCandidateIndex"] = extra["tierCandidateIndex"].clone();
    meta["tierInferred"] = json!(o.tier_inferred);
    meta["modelName"] = json!(o.model_name);
    if let Some(decision) = &o.route_decision {
        meta["routeDecision"] = decision.clone();
    }
    let price_alias = o
        .route_decision
        .as_ref()
        .map(|d| s(d, "alias"))
        .filter(|a| !a.is_empty())
        .or(o.model_name.as_deref())
        .unwrap_or("");
    if let Some(price) = models::price_snapshot_for_alias(price_alias, &extra["tierConfig"]) {
        meta["priceSnapshot"] = price.to_value();
    } else if parent.is_object()
        && parent["priceSnapshot"].is_object()
        && !price_alias.is_empty()
        && s(parent, "modelName") == price_alias
        && o.model.as_deref().unwrap_or("") == s(parent, "model")
    {
        meta["priceSnapshot"] = parent["priceSnapshot"].clone();
    }
    for key in [
        "standing",
        "standingSources",
        "defaults",
        "cleanupKeepExecutables",
        "share",
        "acceptBlind",
        "acceptRules",
        "acceptAlso",
        "controllerReviewPaths",
        "riskRules",
        "diffCategories",
        "reviewConfig",
        "reworkEscalation",
        "resources",
        "remote",
        "remoteOff",
        "gpu",
        "gpuOff",
        "lanePriority",
        "measure",
        "measureCpus",
        "stall",
        "checkIn",
        "agy",
    ] {
        meta[key] = extra[key].clone();
    }
    if b(extra, "freshAgySession") {
        meta["freshAgySession"] = json!(true);
    }
    if !s(extra, "escalatedFrom").is_empty() {
        meta["escalatedFrom"] = extra["escalatedFrom"].clone();
    }
    if !s(extra, "reworkPlan").is_empty() {
        meta["reworkPlan"] = extra["reworkPlan"].clone();
    }
    if o.review_full {
        meta["reviewFull"] = json!(true);
    }
    if !s(extra, "agyAccount").is_empty() {
        meta["agyAccount"] = extra["agyAccount"].clone();
    }
    if !s(extra, "parentAgyAccount").is_empty() {
        meta["parentAgyAccount"] = extra["parentAgyAccount"].clone();
    }
    if !s(extra, "preferredAgyAccount").is_empty() {
        meta["preferredAgyAccount"] = extra["preferredAgyAccount"].clone();
    }
    if extra["stickyModelMissing"].is_object() {
        meta["stickyModelMissing"] = extra["stickyModelMissing"].clone();
        let from_acct = s(&extra["stickyModelMissing"], "from");
        let to_acct = s(&extra["stickyModelMissing"], "to");
        let eff_model = s(&extra["stickyModelMissing"], "model");
        if !from_acct.is_empty() && !to_acct.is_empty() && from_acct != to_acct {
            let reason = if eff_model.is_empty() {
                format!("原账号 {from_acct} 不含所选模型，已换到 {to_acct} 开新会话")
            } else {
                format!("原账号 {from_acct} 不含 {eff_model}，已换到 {to_acct} 开新会话")
            };
            let mut sw = json!({
                "kind": "model_missing",
                "from": from_acct,
                "to": to_acct,
                "reason": reason,
                "at": started_at,
            });
            if !eff_model.is_empty() {
                sw["model"] = json!(eff_model);
            }
            if let Some(pool) = crate::agy_accounts::classify_model_pool(s(&meta, "model")) {
                sw["pool"] = json!(pool.key());
            }
            meta["agyAccountSwitch"] = sw;
        }
    }
    meta["resultDisplayChars"] = extra["resultChars"].clone();
    if let Some(limit) = o.max_answer {
        meta["maxAnswer"] = json!(limit);
    }
    meta["sourceBuild"] = extra["sourceBuild"].clone();
    meta["sourceBuildRoot"] = extra["sourceBuildRoot"].clone();
    meta["repoKey"] = json!(repo);
    if let Some(rules) = extra.get("agentDeny").filter(|rules| !rules.is_null()) {
        meta["agentDeny"] = rules.clone();
    }
    if !extra["continuation"].is_null() {
        meta["continuation"] = extra["continuation"].clone();
    }
    if extra["protectGenerated"].is_object() {
        meta["protectGenerated"] = extra["protectGenerated"].clone();
    }
    if let Some(version) = agent_version {
        meta["agentVersion"] = json!(version);
    }
    if !o.protect_reasons.is_empty() {
        meta["protectReasons"] = json!(o.protect_reasons);
    }
    if extra["promptProtectedPaths"]
        .as_array()
        .is_some_and(|items| !items.is_empty())
    {
        meta["promptProtectedPaths"] = extra["promptProtectedPaths"].clone();
    }
    if let Some(rework) = &o.rework {
        meta["rework"] = rework.clone();
    }
    if let Some(class) = &o.class {
        meta["class"] = json!(class);
        if o.class_inferred {
            meta["classInferred"] = json!(true);
        }
    } else if !s(parent, "class").is_empty() {
        meta["class"] = parent["class"].clone();
    }
    if let Some(first_wid) = o.work.first() {
        meta["workId"] = json!(first_wid);
        if o.work.len() > 1 {
            meta["workIds"] = json!(&o.work);
        }
    }
    if let Some(exp) = &area_experiment {
        meta["area"] = exp["area"].clone();
        meta["areaGroup"] = exp["group"].clone();
        meta["areaExperiment"] = json!({
            "area": exp["area"],
            "group": exp["group"],
            "seq": exp["seq"],
            "l0": exp["l0"],
            "injected": exp["injected"],
            "matchedPaths": exp["matchedPaths"],
        });
    }
    if let Some(exp) = &cmd_out_experiment {
        meta["cmdOutGroup"] = exp["group"].clone();
        meta["cmdOut"] = exp.clone();
    }
    let effective_prompt_split = effective_prompt.trim_end_matches('\n').len();
    if wait_for_scout {
        meta["phase"] = json!("scouting");
        if scout_first {
            meta["scoutFirst"] = json!(true);
        }
        meta["scoutRun"] = extra["scoutRun"].clone();
        meta["scoutRunDir"] = extra["scoutRunDir"].clone();
        meta["scoutPromptSplit"] = json!(effective_prompt_split);
    }
    if shared_map_pending {
        let rm = &extra["reusedMapPending"];
        let map_source = s(rm, "source");
        let map_kind = s(rm, "sourceKind");
        if !map_source.is_empty() {
            meta["mapSource"] = json!(map_source);
        }
        let mut scout_doc = json!({
            "run": map_source,
            "status": "waiting",
            "reused": true,
            "mapSource": map_source,
            "mapSourceKind": if map_kind.is_empty() { "run" } else { map_kind },
        });
        let source_roots = strings(&rm["sourceRoots"]);
        if !source_roots.is_empty() {
            scout_doc["sourceRoots"] = json!(source_roots);
        }
        meta["scout"] = scout_doc;
    }
    if b(extra, "scoutForWrite") {
        meta["scoutForWrite"] = json!(true);
    }
    if b(extra, "scoutReply") {
        meta["scoutReply"] = json!(true);
    }
    if let Some(map_end) = scout_reply_map_end {
        meta["scoutMapEnd"] = json!(map_end);
    }
    if !s(extra, "scoutLaunchError").is_empty() {
        meta["scoutLaunchError"] = extra["scoutLaunchError"].clone();
    }
    if extra["reusedMap"].is_object() {
        let rm = &extra["reusedMap"];
        let map_source = s(rm, "source");
        let map_base = s(rm, "baseCommit");
        let map_kind = s(rm, "sourceKind");
        if !map_source.is_empty() {
            meta["mapSource"] = json!(map_source);
        }
        if !map_base.is_empty() {
            meta["mapBaseCommit"] = json!(map_base);
        }
        let map_abs = run
            .join("scout-map.md")
            .canonicalize()
            .unwrap_or_else(|_| run.join("scout-map.md"));
        let mut scout_doc = json!({
            "status": "accepted",
            "reused": true,
            "mapSource": map_source,
            "mapSourceKind": map_kind,
            "mapPath": map_abs,
        });
        if !map_base.is_empty() {
            scout_doc["mapBaseCommit"] = json!(map_base);
        }
        let source_roots = strings(&rm["sourceRoots"]);
        if !source_roots.is_empty() {
            scout_doc["sourceRoots"] = json!(source_roots);
        }
        meta["scout"] = scout_doc;
    }
    if extra["scoutCarried"].is_object() {
        let mut carried = extra["scoutCarried"].clone();
        if run.join("scout-map.md").is_file() {
            let abs = run
                .join("scout-map.md")
                .canonicalize()
                .unwrap_or_else(|_| run.join("scout-map.md"));
            carried["mapPath"] = json!(abs);
        }
        meta["scout"] = carried;
        let carried_run = s(&meta["scout"], "run").to_string();
        if !carried_run.is_empty() {
            meta["scoutRun"] = json!(carried_run);
        } else if !s(extra, "scoutRun").is_empty() {
            meta["scoutRun"] = extra["scoutRun"].clone();
        }
    }
    let user_prompt_len = if scout_reply_composed.is_some() || prompt_with_area.is_some() {
        effective_prompt_split
    } else {
        prompt.trim_end_matches('\n').len()
    };
    meta["userPromptLen"] = json!(user_prompt_len);
    if extra["verifyFixes"].is_object() {
        meta["verifyFixes"] = extra["verifyFixes"].clone();
        write(run.join("raw-brief.md"), prompt)?;
        let prev_res = s(extra, "verifyFixesPrevResult");
        if !prev_res.is_empty() {
            write(run.join("verify-prev-result.md"), prev_res)?;
        }
        let root_res = s(extra, "verifyFixesRootResult");
        if !root_res.is_empty() {
            write(run.join("verify-root-result.md"), root_res)?;
        }
    }
    write_json(run.join("meta.json"), &meta)?;
    if extra["verifyFixes"].is_object() {
        let prev_tree = s(&meta["verifyFixes"], "prevTree");
        crate::refs::pin_slot_verified(&run, &meta, "verify-from", prev_tree).map_err(|e| {
            format!("--verify-fixes 钉住上轮基线树失败（fail-closed）：{e}")
        })?;
    }
    if !s(&extra["syncedBase"], "commit").is_empty() {
        let commit = s(&extra["syncedBase"], "commit");
        write(run.join("worktree-base-commit"), commit)?;
    }
    if !extra["sync"].is_null() {
        write_json(run.join("sync.json"), &extra["sync"])?;
    }
    touch_caller_session_for_repo(Some(workdir));
    // Single short-lived `.state.lock` commit for work table, repo registry, event, and index (<3ms).
    {
        let _state_lock = crate::locks::acquire_state(&slots).map_err(|e| e.to_string())?;
        if let Some(first_wid) = o.work.first() {
            crate::work::on_run_started(first_wid, &run, &meta);
        }
        crate::notes::register_repo();
        if deferred {
            let q_reason = reason.as_deref().unwrap_or("总路数");
            let mut q_payload = json!({
                "scope": "capacity",
                "name": s(&meta, "name"),
                "reason": q_reason,
                "ahead": q_ahead,
            });
            if !s(&meta, "workId").trim().is_empty() {
                q_payload["workId"] = json!(s(&meta, "workId").trim());
            }
            crate::events::emit(
                &crate::events::run_id_for(&run, &meta),
                &crate::events::repo_for_meta(&meta),
                "queued",
                q_payload,
            );
        } else {
            crate::events::emit(
                &crate::events::run_id_for(&run, &meta),
                &crate::events::repo_for_meta(&meta),
                "started",
                crate::events::started_payload(&meta, false),
            );
        }
        let initial_state = if wait_for_scout {
            "scouting"
        } else if deferred {
            "waiting"
        } else {
            "starting"
        };
        let mut initial_status = json!({
            "run": meta["run"],
            "name": meta["name"],
            "state": initial_state,
            "agent": meta["agent"],
            "mode": meta["mode"],
            "dir": run.to_string_lossy(),
        });
        for key in ["parent", "caller", "workId"] {
            let val = s(&meta, key).trim();
            if !val.is_empty() {
                initial_status[key] = json!(val);
            }
        }
        if meta["workIds"].is_array() {
            initial_status["workIds"] = meta["workIds"].clone();
        }
        crate::index::upsert_run_locked(
            &slots,
            &run,
            &crate::events::repo_for_meta(&meta),
            initial_status,
        );
    }
    crate::work::check_stale_and_expired();
    if !deferred && !wait_for_scout {
        crate::eta::record_pred_started(&run, &meta);
    }
    let explicit_startup_timeout = if cfg!(debug_assertions) {
        std::env::var("DELEGATE_TEST_STARTUP_TIMEOUT")
            .ok()
            .and_then(|value| seconds(&value).ok())
    } else {
        None
    };
    touch(run.join("events.jsonl"));
    let supervisor_log = run.join("supervisor.log");
    let log = File::create(&supervisor_log)
        .map_err(|e| format!("failed to create {}: {e}", supervisor_log.display()))?;
    let supervisor_bin = script();
    let mut c = Command::new(&supervisor_bin);
    c.arg("_supervise")
        .arg(&run)
        .stdin(Stdio::null())
        .stdout(Stdio::from(log.try_clone().map_err(|e| e.to_string())?))
        .stderr(Stdio::from(log))
        .env_remove("DELEGATE_LANE_HELD");
    group(&mut c);
    let mut child = match c.spawn() {
        Ok(child) => child,
        Err(error) => {
            let msg = format!(
                "failed to spawn supervisor {}: {error}",
                supervisor_bin.display()
            );
            rollback.armed = false;
            fail_launch(&run, &msg)?;
            return Err(msg);
        }
    };
    if let Some(startup_timeout) = explicit_startup_timeout {
        let deadline = std::time::Instant::now() + Duration::from_secs_f64(startup_timeout);
        while std::time::Instant::now() < deadline {
            if run.join("pid").is_file() {
                rollback.armed = false;
                drop(rollback);
                return Ok(run);
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        rollback.armed = false;
        end_group(child.id() as i32, 2.0);
        child.wait().map_err(|e| e.to_string())?;
        fail_launch(&run, "supervisor did not start")?;
        return Err(format!(
            "supervisor did not start; see {}",
            run.join("supervisor.log").display()
        ));
    }
    // Write `pid` immediately so `status`, `stop`, and `wait` know the supervisor PID right away
    // without blocking `start`/`reply` on a polling loop (<50ms return).
    let _ = write(run.join("pid"), format!("{}\n", child.id()));
    rollback.armed = false;
    drop(rollback);
    Ok(run)
}

#[cfg(test)]
mod purpose_tests {
    use super::*;
    #[test]
    fn inference_is_explicit_and_model_tier_are_independent() {
        let mut o = Options::new();
        o.read_only = true;
        choose_tier(&mut o).unwrap();
        assert_eq!(o.tier.as_deref(), Some("review"));
        assert!(o.tier_inferred);
        let mut o = Options::new();
        choose_tier(&mut o).unwrap();
        assert_eq!(o.tier.as_deref(), Some("write"));
        for tier in ["scout", "review"] {
            let mut o = Options::new();
            o.tier = Some(tier.into());
            choose_tier(&mut o).unwrap();
            assert!(o.read_only);
        }
        let mut o = Options::new();
        o.model = Some("sol".into());
        choose_tier(&mut o).unwrap();
        assert!(o.agent_pinned);
        assert!(!o.tier_inferred);
        assert!(o.tier.is_none());
        let parse = |args: &[&str], reply| {
            parse_launch(
                &args.iter().map(|a| a.to_string()).collect::<Vec<_>>(),
                reply,
                false,
            )
        };
        assert!(parse(&["--tier", "review", "--model", "sol", "task"], false).is_ok());
        assert!(parse(&["--model", "sol:high", "task"], false).is_err());
        assert!(parse(
            &["last", "--model", "sol", "--thinking", "low", "more"],
            true
        )
        .is_ok());
        for tier in ["cheap", "strong", "default", "vision"] {
            assert!(parse(&["--tier", tier, "task"], false).is_err());
        }
        assert!(parse(&["--after", "prev", "task"], false).is_err());
        assert!(parse(&["last", "--allow", "apps/web/", "go"], true).is_ok());
        assert!(parse(&["--no-remote", "task"], false).unwrap().no_remote);
        assert!(parse(&["last", "--no-remote", "go"], true).unwrap().no_remote);
        assert!(parse(&["--no-brief-check", "task"], false)
            .unwrap()
            .no_brief_check);
        assert!(parse(&["last", "--no-brief-check", "go"], true)
            .unwrap()
            .no_brief_check);
    }

    #[test]
    fn prompt_protected_path_extraction_handles_prose_and_allow() {
        let protect = vec!["apps/".to_string(), "Cargo.toml".to_string()];
        let found = protected_paths_in_prompt(
            "请修改apps/web/src/App.tsx:42和 `apps/api/`，参考 https://example.com/apps/x 与 Cargo.toml。",
            None,
            &protect,
            &["apps/api/".to_string()],
        );
        assert_eq!(found, vec!["Cargo.toml", "apps/web/src/App.tsx"]);
    }

    #[test]
    fn areas_matching_prefers_longest_prefix_respects_boundaries_and_alternates_ab() {
        let dir = std::env::temp_dir().join(format!("delegate-area-ab-{}", now_ns()));
        let repo = dir.join("repo");
        let state = dir.join("state");
        fs::create_dir_all(repo.join(".local/notes/areas")).unwrap();
        fs::create_dir_all(&state).unwrap();
        fs::write(
            repo.join(".local/notes/areas/delegate.l0.md"),
            "L0-line-1\n\nL0-line-2\nL0-line-3\nL0-line-4-ignored\n",
        )
        .unwrap();
        fs::write(
            repo.join(".local/notes/areas/tui.l0.md"),
            "TUI-1\nTUI-2\n",
        )
        .unwrap();

        let areas = json!({
            "delegate": {"paths": ["crates/delegate"], "l0": ".local/notes/areas/delegate.l0.md"},
            "tui": {"paths": ["crates/delegate-tui/"], "l0": ".local/notes/areas/tui.l0.md"}
        });

        // Boundary check: `crates/delegate-tui/src/app.rs` matches `tui`, NOT `delegate`.
        let m_tui = match_area_for_start(
            &areas,
            &repo,
            &repo,
            "修 crates/delegate-tui/src/app.rs 的刷新",
            None,
        )
        .unwrap();
        assert_eq!(s(&m_tui, "area"), "tui");
        assert_eq!(strings(&m_tui["l0Lines"]), vec!["TUI-1", "TUI-2"]);

        // 3-line truncation on `delegate` area.
        let m_del = match_area_for_start(
            &areas,
            &repo,
            &repo,
            "改 crates/delegate/src/worktree.rs",
            None,
        )
        .unwrap();
        assert_eq!(s(&m_del, "area"), "delegate");
        assert_eq!(
            strings(&m_del["l0Lines"]),
            vec!["L0-line-1", "L0-line-2", "L0-line-3"]
        );

        // Unmatched path -> None.
        assert!(match_area_for_start(&areas, &repo, &repo, "改 docs/readme.md", None).is_none());

        // Deterministic parity alternation per area (odd -> B injected, even -> A control).
        let repo_key = repo.to_string_lossy().into_owned();
        let e1 = assign_area_ab_locked(&state, &repo_key, &m_del);
        let e2 = assign_area_ab_locked(&state, &repo_key, &m_del);
        let e3 = assign_area_ab_locked(&state, &repo_key, &m_del);
        let t1 = assign_area_ab_locked(&state, &repo_key, &m_tui);
        assert_eq!((s(&e1, "group"), b(&e1, "injected"), e1["seq"].as_u64()), ("B", true, Some(1)));
        assert_eq!((s(&e2, "group"), b(&e2, "injected"), e2["seq"].as_u64()), ("A", false, Some(2)));
        assert_eq!((s(&e3, "group"), b(&e3, "injected"), e3["seq"].as_u64()), ("B", true, Some(3)));
        assert_eq!((s(&t1, "group"), b(&t1, "injected"), t1["seq"].as_u64()), ("B", true, Some(1)));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn cmd_out_ab_alternates_per_repo() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-cmd-out-ab-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        let cand = crate::cmd_out::resolve_config(&json!({})).unwrap();
        let a1 = assign_cmd_out_ab_locked(&dir, "/repo/a", &cand);
        let a2 = assign_cmd_out_ab_locked(&dir, "/repo/a", &cand);
        let a3 = assign_cmd_out_ab_locked(&dir, "/repo/a", &cand);
        let b1 = assign_cmd_out_ab_locked(&dir, "/repo/b", &cand);
        assert_eq!((s(&a1, "group"), b(&a1, "enabled"), a1["seq"].as_u64()), ("B", true, Some(1)));
        assert_eq!((s(&a2, "group"), b(&a2, "enabled"), a2["seq"].as_u64()), ("A", false, Some(2)));
        assert_eq!((s(&a3, "group"), b(&a3, "enabled"), a3["seq"].as_u64()), ("B", true, Some(3)));
        assert_eq!((s(&b1, "group"), b(&b1, "enabled"), b1["seq"].as_u64()), ("B", true, Some(1)));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compose_fresh_reply_prompt_includes_header_root_raw_brief_scout_map_and_reply_in_order() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-fresh-brief-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let root = dir.join("20261128-010000-root");
        let mid = dir.join("20261128-010500-mid");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&mid).unwrap();
        write_json(root.join("meta.json"), &json!({"run": "20261128-010000-root"})).unwrap();
        write(root.join("raw-brief.md"), "原任务详细规格 FULL-BRIEF\n第二行").unwrap();
        write(root.join("scout-map.md"), "探路定位：foo.rs:42").unwrap();
        let mid_meta = json!({"run": "20261128-010500-mid", "parent": "20261128-010000-root"});
        write_json(mid.join("meta.json"), &mid_meta).unwrap();

        let composed = compose_fresh_reply_prompt(&mid, &mid_meta, "请继续完成阶段 2");
        let p_hdr = composed.find(FRESH_REPLY_HEADER).expect("header missing");
        let p_brief = composed.find("原任务详细规格 FULL-BRIEF\n第二行").expect("raw-brief missing");
        let p_map = composed.find("探路定位：foo.rs:42").expect("scout-map missing");
        let p_reply = composed.find("请继续完成阶段 2").expect("reply missing");
        assert!(p_hdr < p_brief && p_brief < p_map && p_map < p_reply, "wrong order:\n{composed}");

        // Without raw-brief.md or scout-map.md: falls back to root prompt.md user prompt.
        fs::remove_file(root.join("raw-brief.md")).unwrap();
        fs::remove_file(root.join("scout-map.md")).unwrap();
        write(root.join("prompt.md"), "无探路原任务\n\n完成标准：true\n").unwrap();
        let fallback = compose_fresh_reply_prompt(&mid, &mid_meta, "补测");
        assert!(fallback.contains(FRESH_REPLY_HEADER));
        assert!(fallback.contains("无探路原任务"));
        assert!(!fallback.contains("完成标准："));
        assert!(!fallback.contains("探路交接笔记"));
        assert!(fallback.ends_with("补测"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn compose_fresh_reply_prompt_skips_dropped_scout_map() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-fresh-dropped-scout-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let root = dir.join("20261128-020000-root");
        let mid = dir.join("20261128-020500-mid");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&mid).unwrap();
        write_json(
            root.join("meta.json"),
            &json!({
                "run": "20261128-020000-root",
                "scout": {"status": "dropped", "dropCode": "hallucinated_paths"}
            }),
        )
        .unwrap();
        write(root.join("raw-brief.md"), "原任务详细规格 ONLY-BRIEF").unwrap();
        write(root.join("scout-map.md"), "已丢弃的错误探路笔记 DROPPED-MAP").unwrap();
        let mid_meta = json!({"run": "20261128-020500-mid", "parent": "20261128-020000-root"});
        write_json(mid.join("meta.json"), &mid_meta).unwrap();

        let composed = compose_fresh_reply_prompt(&mid, &mid_meta, "请按原说明继续");
        assert!(composed.contains(FRESH_REPLY_HEADER));
        assert!(composed.contains("原任务详细规格 ONLY-BRIEF"));
        assert!(!composed.contains("DROPPED-MAP"));
        assert!(!composed.contains("探路交接笔记"));
        assert!(composed.ends_with("请按原说明继续"));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitize_run_slug_strips_dots_and_truncates_chinese_by_chars() {
        assert_eq!(
            sanitize_run_slug("探路-design-infer-major..."),
            "探路-design-infer-major"
        );
        assert_eq!(sanitize_run_slug("foo..bar/baz"), "foo-bar-baz");
        assert_eq!(sanitize_run_slug("..."), "");
        let long_zh = "测试中文超长任务名称一二三四五六七八九十甲乙丙丁戊己庚辛壬癸子丑寅卯辰巳午未申酉戌亥";
        let slug = sanitize_run_slug(long_zh);
        assert_eq!(slug.chars().count(), 40);
        assert!(!slug.contains('.'));
    }

    #[test]
    fn scout_name_preserves_full_writer_name_without_prefix_quota_loss() {
        let name = scout_name_for_write(Some("host-wrapper-english"), "irrelevant brief");
        assert_eq!(name, "探路-host-wrapper-english");
        assert_eq!(run_slug_for_name(&name), "探路-host-wrapper-english");

        // Even when writer name is at the 40-char slug limit, 探路- prefix does not truncate it.
        let writer_40 = "a123456789b123456789c123456789d123456789";
        assert_eq!(writer_40.chars().count(), 40);
        let scout_40 = scout_name_for_write(Some(writer_40), "brief");
        assert_eq!(run_slug_for_name(&scout_40), format!("探路-{writer_40}"));
    }

    #[test]
    fn fail_launch_writes_launch_failed_summary_and_dead_launch_pid_reaps() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-launch-fail-test-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let _state_guard = crate::common::override_test_state_dir(dir.join("state"));
        let run1 = dir.join("20261128-030000-fail-direct");
        fs::create_dir_all(&run1).unwrap();
        write_json(
            run1.join("meta.json"),
            &json!({
                "run": "20261128-030000-fail-direct",
                "name": "fail-direct",
                "mode": "read-only",
                "caller": "sess-launch-unit",
                "startedEpoch": epoch() as i64,
            }),
        )
        .unwrap();
        write(run1.join("supervisor.log"), "line1\nfatal: cannot bind\n").unwrap();
        fail_launch(&run1, "spawn failed").unwrap();
        assert_eq!(crate::runs::state(&run1), "launch_failed");
        let sum = json(run1.join("summary.json"));
        assert_eq!(s(&sum, "state"), "launch_failed");
        assert!(s(&sum, "error").contains("spawn failed"));
        assert!(s(&sum, "error").contains("fatal: cannot bind"));
        assert_eq!(read(run1.join("exit_code")).trim(), "1");

        // Dead launch.pid with recent startedEpoch immediately reports `launch_failed` (no 15s wait).
        let run2 = dir.join("20261128-030001-dead-launcher");
        fs::create_dir_all(&run2).unwrap();
        write_json(
            run2.join("meta.json"),
            &json!({
                "run": "20261128-030001-dead-launcher",
                "name": "dead-launcher",
                "mode": "read-only",
                "caller": "sess-launch-unit",
                "startedEpoch": epoch() as i64,
            }),
        )
        .unwrap();
        let mut child = Command::new("true").spawn().unwrap();
        let dead_pid = child.id();
        let _ = child.wait();
        write(run2.join("launch.pid"), format!("{dead_pid}\n")).unwrap();
        write(run2.join("stderr.log"), "boom before pid\n").unwrap();

        assert_eq!(crate::runs::state(&run2), "launch_failed");
        assert!(reap_dead_launch(&run2));
        let sum2 = json(run2.join("summary.json"));
        assert_eq!(s(&sum2, "state"), "launch_failed");
        assert!(s(&sum2, "error").contains("boom before pid"));
        assert!(!reap_dead_launch(&run2));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn parse_launch_accepts_map_on_start_and_rejects_on_reply() {
        let args: Vec<String> = vec![
            "--worktree".into(),
            "--map".into(),
            "scout-run-1".into(),
            "do work".into(),
        ];
        let o = parse_launch(&args, false, false).expect("start --map");
        assert_eq!(o.map.as_deref(), Some("scout-run-1"));

        let reply_args: Vec<String> = vec![
            "run-1".into(),
            "--map".into(),
            "scout-run-1".into(),
            "follow up".into(),
        ];
        assert!(parse_launch(&reply_args, true, false).is_err());
    }

    #[test]
    fn resolve_reused_map_fail_closed_for_missing_empty_and_dir() {
        let dir = std::env::temp_dir().join(format!(
            "delegate-resolve-map-unit-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();

        assert!(resolve_reused_map("", &dir, None).is_err());
        assert!(resolve_reused_map("nonexistent-map-or-run-xyz", &dir, None).is_err());

        let empty_file = dir.join("empty.md");
        fs::write(&empty_file, "   \n").unwrap();
        assert!(resolve_reused_map(&empty_file.to_string_lossy(), &dir, None).is_err());

        let plain_dir = dir.join("subdir");
        fs::create_dir_all(&plain_dir).unwrap();
        assert!(resolve_reused_map(&plain_dir.to_string_lossy(), &dir, None).is_err());

        let valid_file = dir.join("map.md");
        fs::write(&valid_file, "改 `src/a.rs`\n").unwrap();
        let ReusedMapResolution::Ready(resolved) =
            resolve_reused_map(&valid_file.to_string_lossy(), &dir, None).unwrap()
        else {
            panic!("expected Ready map for local file");
        };
        assert_eq!(resolved.kind, "file");
        assert!(resolved.text.contains("src/a.rs"));
        assert!(resolved.source_roots.is_empty());

        let scout_wt = dir.join("scout-wt");
        let scout_wd = dir.join("scout-wd");
        let scout_run_dir = dir.join("20261129-120000-scout-root-test");
        fs::create_dir_all(&scout_wt).unwrap();
        fs::create_dir_all(&scout_wd).unwrap();
        fs::create_dir_all(&scout_run_dir).unwrap();
        write_json(
            scout_run_dir.join("meta.json"),
            &json!({
                "run": "20261129-120000-scout-root-test",
                "mode": "read-only",
                "workdir": scout_wd,
                "worktree": {"path": scout_wt, "source": dir},
                "base": {"head": "deadbeef"},
            }),
        )
        .unwrap();
        write(scout_run_dir.join("result.md"), "看 [a.rs](file:///tmp/a.rs)\n").unwrap();
        write(scout_run_dir.join("exit_code"), "0\n").unwrap();
        write_json(scout_run_dir.join("summary.json"), &json!({"state": "answered"})).unwrap();
        let ReusedMapResolution::Ready(resolved_run) =
            resolve_reused_map(&scout_run_dir.to_string_lossy(), &dir, None).unwrap()
        else {
            panic!("expected Ready map for finished run");
        };
        assert_eq!(resolved_run.kind, "run");
        assert!(resolved_run
            .source_roots
            .contains(&scout_wt.to_string_lossy().into_owned()));
        assert!(resolved_run
            .source_roots
            .contains(&scout_wd.to_string_lossy().into_owned()));

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_reused_map_accepts_active_same_repo_scout_and_rejects_write_or_other_repo() {
        let base = std::env::temp_dir().join(format!(
            "delegate-resolve-map-active-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let repo = base.join("repo-a");
        let repo_b = base.join("repo-b");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&repo_b).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        git(&repo_b, &["init", "-q"]).unwrap();
        let rk_a = repo_key(&repo);
        let rk_b = repo_key(&repo_b);
        let alive_pid = format!("{}\n", std::process::id());

        // 1. Active running read-only scout in same repo -> Pending
        let running_scout = base.join("20261130-120000-探路-a");
        fs::create_dir_all(&running_scout).unwrap();
        write_json(
            running_scout.join("meta.json"),
            &json!({
                "run": "20261130-120000-探路-a",
                "mode": "read-only",
                "tier": "scout",
                "scoutForWrite": true,
                "repoKey": rk_a,
                "top": repo,
                "workdir": repo,
            }),
        )
        .unwrap();
        write(running_scout.join("supervisor.pid"), &alive_pid).unwrap();
        match resolve_reused_map(&running_scout.to_string_lossy(), &repo, Some(&repo)).unwrap() {
            ReusedMapResolution::Pending(p) => {
                assert_eq!(p.source, "20261130-120000-探路-a");
                assert_eq!(p.run_dir, running_scout);
            }
            ReusedMapResolution::Ready(_) => panic!("expected Pending for running scout"),
        }

        // 2. Active queued (`waiting`) read-only review in same repo -> Pending
        let queued_review = base.join("20261130-120100-review-q");
        fs::create_dir_all(&queued_review).unwrap();
        write_json(
            queued_review.join("meta.json"),
            &json!({
                "run": "20261130-120100-review-q",
                "mode": "read-only",
                "tier": "review",
                "repoKey": rk_a,
                "top": repo,
                "workdir": repo,
            }),
        )
        .unwrap();
        write(queued_review.join("supervisor.pid"), &alive_pid).unwrap();
        touch(queued_review.join(".waiting"));
        assert_eq!(runs::state(&queued_review), "waiting");
        match resolve_reused_map(&queued_review.to_string_lossy(), &repo, Some(&repo)).unwrap() {
            ReusedMapResolution::Pending(p) => assert_eq!(p.source, "20261130-120100-review-q"),
            ReusedMapResolution::Ready(_) => panic!("expected Pending for queued review"),
        }

        // 3. Active write run -> fail-closed Err
        let active_write = base.join("20261130-120200-write-busy");
        fs::create_dir_all(&active_write).unwrap();
        write_json(
            active_write.join("meta.json"),
            &json!({
                "run": "20261130-120200-write-busy",
                "mode": "write",
                "tier": "write",
                "repoKey": rk_a,
                "top": repo,
                "workdir": repo,
            }),
        )
        .unwrap();
        write(active_write.join("supervisor.pid"), &alive_pid).unwrap();
        let write_err =
            resolve_reused_map(&active_write.to_string_lossy(), &repo, Some(&repo)).unwrap_err();
        assert!(write_err.contains("不是只读 scout/review"), "{write_err}");

        // 4. Active scout in DIFFERENT repo -> fail-closed Err
        let other_repo_scout = base.join("20261130-120300-scout-other");
        fs::create_dir_all(&other_repo_scout).unwrap();
        write_json(
            other_repo_scout.join("meta.json"),
            &json!({
                "run": "20261130-120300-scout-other",
                "mode": "read-only",
                "tier": "scout",
                "repoKey": rk_b,
                "top": repo_b,
                "workdir": repo_b,
            }),
        )
        .unwrap();
        write(other_repo_scout.join("supervisor.pid"), &alive_pid).unwrap();
        let repo_err =
            resolve_reused_map(&other_repo_scout.to_string_lossy(), &repo, Some(&repo))
                .unwrap_err();
        assert!(repo_err.contains("其他仓库"), "{repo_err}");

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn resolve_worktree_subdir_detects_ignored_empty_tracked_and_managed_dirs() {
        let dir = env::temp_dir().join(format!(
            "delegate-workdir-fallback-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        git(&dir, &["init", "-q"]).unwrap();
        git(&dir, &["config", "user.email", "test@example.com"]).unwrap();
        git(&dir, &["config", "user.name", "Test"]).unwrap();

        fs::write(dir.join(".gitignore"), ".local/\n").unwrap();
        fs::create_dir_all(dir.join("tracked/sub")).unwrap();
        fs::write(dir.join("tracked/sub/a.txt"), "ok\n").unwrap();
        git(&dir, &["add", ".gitignore", "tracked/sub/a.txt"]).unwrap();
        git(&dir, &["commit", "-q", "-m", "init"]).unwrap();

        let ignored = dir.join(".local/plan/settings-audit");
        fs::create_dir_all(&ignored).unwrap();
        fs::write(ignored.join("notes.md"), "plan\n").unwrap();

        let empty_untracked = dir.join("scratch/empty");
        fs::create_dir_all(&empty_untracked).unwrap();

        let untracked_with_file = dir.join("scratch/with-file");
        fs::create_dir_all(&untracked_with_file).unwrap();
        fs::write(untracked_with_file.join("x.txt"), "hi\n").unwrap();

        let base_tree = json!({
            "source": dir,
            "sourceWorkdir": ignored,
            "config": {"copy": [], "link": []}
        });
        let (rel, fb) = resolve_worktree_subdir(&base_tree, &ignored, &[]);
        assert!(rel.as_os_str().is_empty());
        assert_eq!(fb.as_deref(), Some(".local/plan/settings-audit"));

        let (rel, fb) = resolve_worktree_subdir(&base_tree, &empty_untracked, &[]);
        assert!(rel.as_os_str().is_empty());
        assert_eq!(fb.as_deref(), Some("scratch/empty"));

        let (rel, fb) = resolve_worktree_subdir(&base_tree, &dir.join("tracked/sub"), &[]);
        assert_eq!(rel, PathBuf::from("tracked/sub"));
        assert!(fb.is_none());

        let (rel, fb) = resolve_worktree_subdir(&base_tree, &untracked_with_file, &[]);
        assert_eq!(rel, PathBuf::from("scratch/with-file"));
        assert!(fb.is_none());

        let copied_tree = json!({
            "source": dir,
            "sourceWorkdir": ignored,
            "config": {"copy": [".local"], "link": []}
        });
        let (rel, fb) = resolve_worktree_subdir(&copied_tree, &ignored, &[]);
        assert_eq!(rel, PathBuf::from(".local/plan/settings-audit"));
        assert!(fb.is_none());

        let shared = vec![dir.join(".local").to_string_lossy().into_owned()];
        let (rel, fb) = resolve_worktree_subdir(&base_tree, &ignored, &shared);
        assert_eq!(rel, PathBuf::from(".local/plan/settings-audit"));
        assert!(fb.is_none());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn card_and_no_card_flags_parsing_and_auto_card_policy() {
        let sv = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

        // 1) --card parses title cleanly; --no-card sets flag.
        let mut o_card = parse_launch(&sv(&["--card", "修复登录鉴权", "实现细节"]), false, false).unwrap();
        assert_eq!(o_card.card.as_deref(), Some("修复登录鉴权"));
        assert!(!o_card.no_card);
        choose_tier(&mut o_card).unwrap();
        assert!(should_auto_card(&o_card, &json!({})));
        assert!(should_auto_card(&o_card, &json!({"autoCard": false})));
        assert_eq!(
            auto_card_title(o_card.card.as_deref(), o_card.name.as_deref(), "实现细节"),
            "修复登录鉴权"
        );
        // --card takes precedence over --work and shared prompt prefix for default run name and slug.
        let shared_prompt = "请按归类报告逐项落实本批次改动并补齐测试";
        let name_a = default_run_name(Some("Batch 2: 修复登录鉴权"), None, shared_prompt);
        let name_b = default_run_name(Some("Batch 2: 修复缓存击穿"), None, shared_prompt);
        assert_eq!(name_a, "Batch 2: 修复登录鉴权");
        assert_eq!(name_b, "Batch 2: 修复缓存击穿");
        assert_ne!(run_slug_for_name(&name_a), run_slug_for_name(&name_b));
        assert_eq!(run_slug_for_name(&name_a), "Batch-2-修复登录鉴权");
        assert_eq!(
            scout_name_for_write(card_run_name("Batch 2: 修复登录鉴权").as_deref(), shared_prompt),
            "探路-Batch 2: 修复登录鉴权"
        );
        // --work takes precedence over prompt_name when --card is absent, formatting as `Wxx-<title>`.
        assert_eq!(
            default_run_name(None, Some(("W727", "修复 CLI 去噪")), shared_prompt),
            "W727-修复 CLI 去噪"
        );
        assert_eq!(
            default_run_name(Some("显式卡片"), Some(("W727", "修复 CLI 去噪")), shared_prompt),
            "显式卡片"
        );
        // Without --card or --work (or empty --card), fall back to prompt_name unchanged.
        assert_eq!(default_run_name(None, None, shared_prompt), prompt_name(shared_prompt));
        assert_eq!(default_run_name(Some("   "), None, shared_prompt), prompt_name(shared_prompt));
        // Long --card titles are truncated to <= 40 chars cleanly.
        let long_card = "一二三四五六七八九十一二三四五六七八九十一二三四五六七八九十一二三四五六七八九十超过四十";
        let long_name = default_run_name(Some(long_card), None, shared_prompt);
        assert_eq!(long_name.chars().count(), 40);
        assert!(run_slug_for_name(&long_name).chars().count() <= 40);

        let mut o_no_card = parse_launch(&sv(&["--tier", "write", "--no-card", "修个小错"]), false, false).unwrap();
        assert!(o_no_card.no_card);
        choose_tier(&mut o_no_card).unwrap();
        assert!(!should_auto_card(&o_no_card, &json!({"autoCard": true})));

        // 2) Explicit --tier write auto-cards by default (unless config disables or --work/--no-card).
        let mut o_tier_write = parse_launch(&sv(&["--tier", "write", "完善看板"]), false, false).unwrap();
        choose_tier(&mut o_tier_write).unwrap();
        assert!(!o_tier_write.tier_inferred);
        if std::env::var_os("DELEGATE_AUTO_CARD").is_none() {
            assert!(should_auto_card(&o_tier_write, &json!({})));
            assert!(!should_auto_card(&o_tier_write, &json!({"autoCard": false})));
            assert!(!should_auto_card(&o_tier_write, &json!({"work": {"autoCard": false}})));
        }

        // 3) Inferred write (no --tier) respects explicit autoCard config while keeping legacy default off.
        let mut o_inferred = parse_launch(&sv(&["--worktree", "edit a.txt"]), false, false).unwrap();
        choose_tier(&mut o_inferred).unwrap();
        assert!(o_inferred.tier_inferred);
        if std::env::var_os("DELEGATE_AUTO_CARD").is_none() {
            assert!(!should_auto_card(&o_inferred, &json!({})));
            assert!(should_auto_card(&o_inferred, &json!({"autoCard": true})));
            assert!(should_auto_card(&o_inferred, &json!({"work": {"autoCard": true}})));
        }

        // 4) Read-only & explicit --work never auto-card.
        let mut o_ro = parse_launch(&sv(&["--read-only", "check code"]), false, false).unwrap();
        choose_tier(&mut o_ro).unwrap();
        assert!(!should_auto_card(&o_ro, &json!({"autoCard": true})));

        let mut o_work = parse_launch(&sv(&["--tier", "write", "--work", "W001", "edit"]), false, false).unwrap();
        choose_tier(&mut o_work).unwrap();
        assert!(!should_auto_card(&o_work, &json!({"autoCard": true})));

        // 5) Conflict & validation errors.
        assert!(parse_launch(&sv(&["--card", "   ", "task"]), false, false).is_err());
        let err_prompt = parse_launch(&sv(&["--card", "--prompt", "task"]), false, false)
            .err()
            .expect("--card must reject --prompt as title");
        assert_eq!(
            err_prompt,
            "--card requires a title (got option '--prompt'); pass --card \"<title>\" or omit --card to auto-title"
        );
        let err_prompt_file =
            parse_launch(&sv(&["--card", "--prompt-file", "foo.md"]), false, false)
                .err()
                .expect("--card must reject --prompt-file as title");
        assert_eq!(
            err_prompt_file,
            "--card requires a title (got option '--prompt-file'); pass --card \"<title>\" or omit --card to auto-title"
        );
        let err_worktree =
            parse_launch(&sv(&["--card", "--worktree", "task"]), false, false)
                .err()
                .expect("--card must reject --worktree as title");
        assert!(err_worktree.contains("--card requires a title (got option '--worktree')"));
        assert!(parse_launch(&sv(&["--card", "t", "--work", "W001", "task"]), false, false).is_err());
        assert!(parse_launch(&sv(&["--card", "t", "--no-card", "task"]), false, false).is_err());
        assert!(parse_launch(&sv(&["--card", "t", "--read-only", "task"]), false, false).is_err());
        let mut o_card_scout = parse_launch(&sv(&["--card", "t", "--tier", "scout", "task"]), false, false).unwrap();
        assert!(choose_tier(&mut o_card_scout).is_err());
        // Reply rejects --card and --no-card.
        assert!(parse_launch(&sv(&["run-1", "--card", "t", "more"]), true, false).is_err());
        assert!(parse_launch(&sv(&["run-1", "--no-card", "more"]), true, false).is_err());

        // 6) Auto title extraction skips markdown prefix.
        assert_eq!(
            auto_card_title(None, Some("fallback-name"), "\n## 修复远端 ssh 停表误报\n细节"),
            "修复远端 ssh 停表误报"
        );
        assert_eq!(auto_card_title(None, Some("only-name"), "   "), "only-name");
    }

    #[test]
    fn should_scout_high_cost_review_checks_tier_cost_images_and_in_run() {
        let cfg = json!({
            "models": {
                "neon-med": {"model": "agy/gemini-4-neon", "thinking": "medium", "cost": "main"},
                "carbon": {"model": "agy/gemini-4-carbon", "thinking": "medium", "cost": "high"},
                "cheap": {"model": "p/scout-m", "cost": "low"}
            }
        });

        let mut o = Options::new();
        o.read_only = true;
        o.tier = Some("review".into());
        o.model_name = Some("carbon".into());
        o.model = Some("agy/gemini-4-carbon".into());
        assert!(should_scout_high_cost_review(&o, None, &cfg));

        // --read-only with pinned --model carbon (tier = None) also triggers
        let mut o_pinned = o.clone();
        o_pinned.tier = None;
        assert!(should_scout_high_cost_review(&o_pinned, None, &cfg));

        // Explicit --tier scout does NOT trigger pre-scout
        let mut o_scout = o.clone();
        o_scout.tier = Some("scout".into());
        assert!(!should_scout_high_cost_review(&o_scout, None, &cfg));

        // Main/low cost review does NOT trigger pre-scout
        let mut o_main = o.clone();
        o_main.model_name = Some("neon-med".into());
        o_main.model = Some("agy/gemini-4-neon".into());
        assert!(!should_scout_high_cost_review(&o_main, None, &cfg));

        // Images present -> does NOT trigger pre-scout
        let mut o_img = o.clone();
        o_img.images = vec!["screen.png".into()];
        assert!(!should_scout_high_cost_review(&o_img, None, &cfg));

        // --in RUN present -> does NOT trigger pre-scout
        assert!(!should_scout_high_cost_review(
            &o,
            Some(Path::new("/tmp/upstream-run")),
            &cfg
        ));

        // Write task -> handled by write branch, not high-cost review
        let mut o_write = o.clone();
        o_write.read_only = false;
        assert!(!should_scout_high_cost_review(&o_write, None, &cfg));
    }

    #[test]
    fn multi_work_parsing_comma_and_repeated_and_card_conflict() {
        let sv = |xs: &[&str]| xs.iter().map(|s| (*s).to_string()).collect::<Vec<_>>();

        let o_comma = parse_launch(&sv(&["--work", "W797, W815, W797", "do both"]), false, false).unwrap();
        assert_eq!(o_comma.work, vec!["W797", "W815"]);

        let o_rep = parse_launch(
            &sv(&["--work", "W797", "--work", "W815", "--work", "W816,W797", "do all"]),
            false,
            false,
        )
        .unwrap();
        assert_eq!(o_rep.work, vec!["W797", "W815", "W816"]);

        assert!(parse_launch(&sv(&["--work", " , ", "empty"]), false, false).is_err());
        assert!(
            parse_launch(&sv(&["--card", "title", "--work", "W797,W815", "conflict"]), false, false)
                .is_err()
        );
    }

    #[test]
    fn read_only_isolation_blocks_full_permission_backends_without_snapshot_and_allows_pi() {
        // Codex / Agy without isolated worktree snapshot must be rejected for read-only tasks.
        let codex_ip = check_read_only_isolation("codex/gpt-5.4", true, false, true, true).unwrap_err();
        assert!(codex_ip.contains("--in-place"), "{codex_ip}");
        assert!(codex_ip.contains("codex"), "{codex_ip}");

        let agy_nongit =
            check_read_only_isolation("agy/gemini-4-neon", true, false, false, false).unwrap_err();
        assert!(agy_nongit.contains("git repository") || agy_nongit.contains("Git"), "{agy_nongit}");
        assert!(agy_nongit.contains("agy"), "{agy_nongit}");

        let codex_no_wt = check_read_only_isolation("codex/gpt-5.4", true, false, false, true).unwrap_err();
        assert!(codex_no_wt.contains("codex"), "{codex_no_wt}");

        // With isolated read-only worktree snapshot, both Codex and Agy are allowed.
        assert!(check_read_only_isolation("codex/gpt-5.4", true, true, false, true).is_ok());
        assert!(check_read_only_isolation("agy/gemini-4-neon", true, true, false, true).is_ok());

        // Write tasks are not affected by read-only isolation.
        assert!(check_read_only_isolation("codex/gpt-5.4", false, false, true, false).is_ok());
        assert!(check_read_only_isolation("agy/gemini-4-neon", false, false, false, false).is_ok());

        // Pi has built-in read-only tool limits, so --in-place and non-git stay allowed.
        assert!(check_read_only_isolation("openai/gpt-5.4", true, false, true, true).is_ok());
        assert!(check_read_only_isolation("openai/gpt-5.4", true, false, false, false).is_ok());
    }

    #[test]
    fn reconcile_post_cap_backend_overflow_cross_backend_clears_session_and_preserves_context() {
        let dir = env::temp_dir().join(format!(
            "delegate-overflow-cross-backend-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let repo = dir.join("repo");
        let parent_run = dir.join("20261214-010000-codex-parent");
        let active_codex = dir.join("20261214-010100-codex-busy");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&parent_run).unwrap();
        fs::create_dir_all(&active_codex).unwrap();
        git(&repo, &["init", "-q"]).unwrap();

        write(parent_run.join("raw-brief.md"), "原任务详细规格 CODEX-ROOT-BRIEF").unwrap();
        write(parent_run.join("scout-map.md"), "探路定位：src/launch.rs:4393").unwrap();
        let parent_meta = json!({
            "run": "20261214-010000-codex-parent",
            "dir": parent_run,
            "agent": "codex",
            "agentBin": "/fake/bin/codex",
            "model": "codex/gpt-5.4",
            "mode": "write",
            "top": repo,
            "workdir": repo,
            "worktree": {"source": repo, "path": repo},
        });
        write_json(parent_run.join("meta.json"), &parent_meta).unwrap();
        write_json(
            active_codex.join("meta.json"),
            &json!({"model": "codex/gpt-5.4", "agent": "codex"}),
        )
        .unwrap();

        let listed = vec![models::PiModel {
            name: "openai/gpt-5.4".into(),
            context: "200k".into(),
            thinking: true,
            images: true,
        }];
        let mut o = Options::new();
        o.tier = Some("write".into());
        o.tier_picked = true;
        o.model = Some("codex/gpt-5.4".into());
        o.model_name = Some("astra".into());
        o.agent = "codex".into();

        let mut extra = json!({
            "parent": parent_meta,
            "session": "codex-thread-xyz",
            "standingInherited": true,
            "standing": "stale",
            "agentDeny": [],
            "worktree": {"source": repo, "path": repo},
            "tierConfig": {
                "models": {
                    "astra": {"model": "codex/gpt-5.4", "thinking": "medium"},
                    "pi-write": {"model": "openai/gpt-5.4", "thinking": "medium"}
                },
                "tiers": {
                    "write": [
                        {"model": "astra", "maxActive": 1, "overflow": "next"},
                        {"model": "pi-write"}
                    ],
                    "scout": [{"model": "pi-write"}],
                    "review": [{"model": "pi-write"}],
                    "high": [{"model": "pi-write"}]
                },
                "thinking": {}
            }
        });

        // Capacity overflow switches candidate #0 (codex) -> candidate #1 (pi).
        pick_tier_under_cap(&mut o, &mut extra, &[active_codex], &listed).unwrap();
        assert_eq!(o.model.as_deref(), Some("openai/gpt-5.4"));

        let mut prompt = "继续修第二点".to_string();
        let mut checked_tool = String::new();
        reconcile_post_cap_backend_with(
            &mut o,
            &mut extra,
            &mut prompt,
            &repo,
            "write",
            Some(&parent_run),
            "codex",
            |col| {
                checked_tool = col.to_string();
                Ok(())
            },
            |_, _| Ok(()),
        )
        .unwrap();

        assert_eq!(o.agent, "pi");
        assert_eq!(checked_tool, "pi");
        assert!(o.fresh, "cross-backend overflow must force fresh");
        assert!(extra["session"].is_null(), "cross-backend overflow must clear session");
        assert!(extra.get("standingInherited").is_none());
        assert!(prompt.contains(FRESH_REPLY_HEADER), "{prompt}");
        assert!(prompt.contains("CODEX-ROOT-BRIEF"), "{prompt}");
        assert!(prompt.contains("src/launch.rs:4393"), "{prompt}");
        assert!(prompt.ends_with("继续修第二点"), "{prompt}");

        // Read-only overflow from Pi -> Codex without worktree must be rejected.
        let mut ro_o = Options::new();
        ro_o.read_only = true;
        ro_o.in_place = true;
        ro_o.model = Some("codex/gpt-5.4".into());
        let mut ro_extra = json!({});
        let mut ro_prompt = "inspect".to_string();
        let err = reconcile_post_cap_backend_with(
            &mut ro_o,
            &mut ro_extra,
            &mut ro_prompt,
            &repo,
            "read-only",
            None,
            "pi",
            |_| Ok(()),
            |_, _| Ok(()),
        )
        .unwrap_err();
        assert!(err.contains("--in-place"), "{err}");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn check_reply_continuable_allows_explicit_cross_backend_without_parent_session() {
        let dir = env::temp_dir().join(format!(
            "delegate-cross-backend-cont-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let repo = dir.join("repo");
        let parent = dir.join("20261214-010500-codex-nosess");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&parent).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        write_json(
            repo.join(".delegate.json"),
            &json!({
                "models": {
                    "astra": {"model": "codex/gpt-5.4"},
                    "pi-direct": {"model": "codex/unused"}
                }
            }),
        )
        .unwrap();
        write_json(
            parent.join("meta.json"),
            &json!({
                "run": "20261214-010500-codex-nosess",
                "agent": "codex",
                "model": "codex/gpt-5.4",
                "mode": "write",
                "top": repo,
                "workdir": repo,
            }),
        )
        .unwrap();
        // No saved session in summary.json.
        write_json(parent.join("summary.json"), &json!({"state": "failed"})).unwrap();

        // Same-backend reply without --fresh still rejects missing session.
        let same_o = Options::new();
        let err = check_reply_continuable_inner(&parent, &same_o, false, false).unwrap_err();
        assert!(err.contains("no saved session"), "{err}");

        // Explicit cross-backend reply (--model agy/...) succeeds without parent session.
        let mut cross_o = Options::new();
        cross_o.model = Some("agy/gemini-4-neon".into());
        assert!(check_reply_continuable_inner(&parent, &cross_o, false, false).is_ok());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_prompt_deduplicates_canonical_image_paths() {
        let dir = env::temp_dir().join(format!(
            "delegate-read-prompt-img-{}-{}",
            std::process::id(),
            now_ns()
        ));
        fs::create_dir_all(&dir).unwrap();
        let img = dir.join("shot.png");
        let link = dir.join("alias.png");
        fs::write(&img, b"png").unwrap();
        std::os::unix::fs::symlink(&img, &link).unwrap();

        let mut o = Options::new();
        o.prompt = Some("check".into());
        o.images = vec![
            img.to_string_lossy().into_owned(),
            link.to_string_lossy().into_owned(),
            dir.join(".").join("shot.png").to_string_lossy().into_owned(),
        ];
        let prompt = read_prompt(&mut o).unwrap();
        assert_eq!(prompt, "check");
        assert_eq!(o.images, vec![fs::canonicalize(&img).unwrap().to_string_lossy().into_owned()]);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn apply_tier_model_resolves_class_role_modality_cheapest_and_fail_closed() {
        let cfg = json!({
            "thinking": "medium",
            "models": {
                "text-cheap": {
                    "model": "codex/gpt-5.4-mini",
                    "cost": "low",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text"],
                    "price": { "input": 1.0, "output": 4.0 }
                },
                "vision-expensive": {
                    "model": "agy/gemini-4-neon",
                    "cost": "main",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "price": { "input": 5.0, "output": 20.0 }
                },
                "vision-cheap": {
                    "model": "agy/gemini-4-hydrogen",
                    "cost": "low",
                    "capabilities": ["code", "deep"],
                    "modalities": ["text", "image"],
                    "price": { "input": 2.0, "output": 8.0 }
                },
                "legacy-plain": "agy/gemini-4-neon"
            },
            "roles": {
                "deep-cheapest": {
                    "candidates": ["text-cheap", "vision-expensive", "vision-cheap"],
                    "require": ["deep"],
                    "prefer": "cheapest"
                },
                "impossible": {
                    "candidates": ["text-cheap"],
                    "require": ["nonexistent-cap"]
                }
            },
            "tiers": {
                "scout": "vision-cheap",
                "review": "vision-cheap",
                "write": "vision-expensive"
            },
            "classModels": {
                "hard": { "role": "deep-cheapest" },
                "build": "legacy-plain",
                "design": { "role": "impossible" }
            }
        });

        // 1. `--class hard` without images picks cheapest eligible (`text-cheap`) with `high` default thinking.
        let mut o = Options::new();
        o.class = Some("hard".into());
        o.tier = Some("write".into());
        apply_tier_model(&mut o, &cfg).unwrap();
        assert_eq!(o.model_name.as_deref(), Some("text-cheap"));
        assert_eq!(o.model.as_deref(), Some("codex/gpt-5.4-mini"));
        assert_eq!(o.thinking.as_deref(), Some("high"));
        assert!(o.class_model_picked);
        assert!(!o.tier_picked);
        let summary = o.route_decision.as_ref().expect("route_decision recorded");
        assert_eq!(summary["alias"], "text-cheap");
        assert_eq!(summary["matchedRole"], "deep-cheapest");
        assert_eq!(summary["matchedPolicy"], "class:hard -> role:deep-cheapest");
        assert_eq!(summary["pricingBasis"], route::PRICING_BASIS);
        assert!(summary["estimatedCostUsd"].as_f64().is_some());

        // 2. `--class hard` with `--image` filters out text-only `text-cheap` and picks cheapest image model (`vision-cheap`).
        let mut o_img = Options::new();
        o_img.class = Some("hard".into());
        o_img.tier = Some("write".into());
        o_img.images = vec!["/tmp/fake.png".into()];
        apply_tier_model(&mut o_img, &cfg).unwrap();
        assert_eq!(o_img.model_name.as_deref(), Some("vision-cheap"));
        assert_eq!(o_img.model.as_deref(), Some("agy/gemini-4-hydrogen"));
        assert_eq!(o_img.thinking.as_deref(), Some("high"));

        // 3. String alias `classModels.build` preserves legacy behavior even with `--image` attached.
        let mut o_legacy = Options::new();
        o_legacy.class = Some("build".into());
        o_legacy.tier = Some("write".into());
        o_legacy.images = vec!["/tmp/fake.png".into()];
        apply_tier_model(&mut o_legacy, &cfg).unwrap();
        assert_eq!(o_legacy.model_name.as_deref(), Some("legacy-plain"));
        assert_eq!(o_legacy.model.as_deref(), Some("agy/gemini-4-neon"));
        assert_eq!(o_legacy.thinking.as_deref(), Some("medium"));
        assert_eq!(
            o_legacy.route_decision.as_ref().unwrap()["matchedPolicy"],
            "class:build -> alias:legacy-plain"
        );

        // 4. Explicit `--model` takes precedence over `--class` and never silently reroutes.
        let mut o_pin = Options::new();
        o_pin.agent_pinned = true;
        o_pin.model = Some("agy/vision-expensive".into());
        o_pin.class = Some("hard".into());
        apply_tier_model(&mut o_pin, &cfg).unwrap();
        assert_eq!(o_pin.model_name.as_deref(), Some("vision-expensive"));
        assert_eq!(o_pin.model.as_deref(), Some("agy/gemini-4-neon"));
        assert_eq!(
            o_pin.route_decision.as_ref().unwrap()["matchedPolicy"],
            "explicit-model"
        );

        // 5. Role with no eligible candidate fails closed with structured Chinese diagnostics.
        let mut o_fail = Options::new();
        o_fail.class = Some("design".into());
        o_fail.tier = Some("write".into());
        let err = apply_tier_model(&mut o_fail, &cfg).unwrap_err();
        assert!(err.contains("路由选型失败"), "{err}");
        assert!(err.contains("missing_capability"), "{err}");
        assert!(err.contains("text-cheap"), "{err}");
    }

    #[test]
    fn pick_tier_under_cap_preserves_full_config_digest_and_clears_stale_decision() {
        let dir = env::temp_dir().join(format!(
            "delegate-tier-digest-clear-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let active_run = dir.join("active-primary");
        fs::create_dir_all(&active_run).unwrap();
        write_json(
            active_run.join("meta.json"),
            &json!({ "model": "agy/gemini-4-neon" }),
        )
        .unwrap();

        let full_cfg = json!({
            "thinking": "medium",
            "models": {
                "primary": { "model": "agy/gemini-4-neon", "cost": "main" },
                "backup": { "model": "agy/gemini-4-hydrogen", "cost": "low" }
            },
            "roles": {
                "implement": { "candidates": ["primary", "backup"] }
            },
            "classModels": {
                "build": { "role": "implement" }
            },
            "tiers": {
                "scout": "backup",
                "review": [
                    { "model": "primary", "maxActive": 1, "overflow": "next" },
                    "backup"
                ],
                "write": "primary"
            }
        });
        let expected_digest = route::config_digest(&route::effective_config(&full_cfg));

        let mut o = Options::new();
        o.tier = Some("review".into());
        apply_tier_model(&mut o, &full_cfg).unwrap();
        assert_eq!(o.model.as_deref(), Some("agy/gemini-4-neon"));
        assert_eq!(
            o.route_decision.as_ref().unwrap()["configDigest"],
            expected_digest
        );

        let mut extra = json!({
            "tierConfig": {
                "tiers": full_cfg["tiers"],
                "models": full_cfg["models"],
                "thinking": full_cfg["thinking"],
            }
        });
        // Even though extra["tierConfig"] omits roles/classModels, pick_tier_under_cap
        // preserves the full config digest on overflow to `backup`.
        pick_tier_under_cap(&mut o, &mut extra, &[active_run.clone()], &[]).unwrap();
        assert_eq!(o.model.as_deref(), Some("agy/gemini-4-hydrogen"));
        let dec = o.route_decision.as_ref().expect("backup decision recorded");
        assert_eq!(dec["alias"], "backup");
        assert_eq!(dec["modelId"], "agy/gemini-4-hydrogen");
        assert_eq!(dec["configDigest"], expected_digest);

        // If overflow lands on a legacy non-exact substring alias that `route::resolve`
        // cannot resolve, `o.route_decision` must be cleared instead of keeping stale `primary`.
        let mut o_stale = Options::new();
        o_stale.tier = Some("review".into());
        apply_tier_model(&mut o_stale, &full_cfg).unwrap();
        assert!(o_stale.route_decision.is_some());
        let mut extra_sub = json!({
            "tierConfig": {
                "tiers": {
                    "scout": "backup",
                    "review": [
                        { "model": "primary", "maxActive": 1, "overflow": "next" },
                        "hydro"
                    ],
                    "write": "primary"
                },
                "models": full_cfg["models"],
                "thinking": full_cfg["thinking"],
            }
        });
        pick_tier_under_cap(&mut o_stale, &mut extra_sub, &[active_run], &[]).unwrap();
        assert_eq!(o_stale.model.as_deref(), Some("agy/gemini-4-hydrogen"));
        assert!(
            o_stale.route_decision.is_none(),
            "stale route_decision must be cleared when route::resolve cannot match picked model"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn verify_fixes_cli_flags_and_mutual_exclusions() {
        let s = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        // Valid combinations on start and run
        let o1 = parse_launch(&s(&["--read-only", "--verify-fixes", "prev-run-1", "核验修复"]), false, false).unwrap();
        assert_eq!(o1.verify_fixes.as_deref(), Some("prev-run-1"));
        assert!(o1.read_only);

        let o2 = parse_launch(
            &s(&[
                "--tier", "review",
                "--verify-fixes", "prev-run-1",
                "--in", "writer-run-1",
                "--image", "/tmp/shot.png",
                "--no-scout",
                "--model", "any-alias",
                "--class", "review",
                "跨模型复审",
            ]),
            false,
            true,
        )
        .unwrap();
        assert_eq!(o2.verify_fixes.as_deref(), Some("prev-run-1"));
        assert_eq!(o2.in_run.as_deref(), Some("writer-run-1"));
        assert_eq!(o2.images, vec!["/tmp/shot.png".to_string()]);
        assert!(o2.no_scout);

        // Implies disabling auto scout even for high-cost read-only reviews
        let high_cfg = json!({
            "models": {
                "expensive": { "id": "pi/model-x", "cost": "high" }
            }
        });
        let mut o_high = Options::new();
        o_high.read_only = true;
        o_high.model = Some("pi/model-x".into());
        o_high.model_name = Some("expensive".into());
        assert!(should_scout_high_cost_review(&o_high, None, &high_cfg));
        o_high.verify_fixes = Some("prev-run-1".into());
        assert!(
            !should_scout_high_cost_review(&o_high, None, &high_cfg),
            "--verify-fixes must implicitly disable auto scout"
        );

        // Reject write mode (neither --read-only nor --tier review)
        assert!(parse_launch(&s(&["--verify-fixes", "prev-1", "brief"]), false, false).is_err());
        assert!(parse_launch(&s(&["--tier", "write", "--verify-fixes", "prev-1", "brief"]), false, false).is_err());
        // Reject reply
        assert!(parse_launch(&s(&["run-1", "--verify-fixes", "prev-1", "brief"]), true, false).is_err());
        // Reject --map
        assert!(parse_launch(&s(&["--read-only", "--verify-fixes", "prev-1", "--map", "m1", "brief"]), false, false).is_err());
        // Reject --in-place
        assert!(parse_launch(&s(&["--read-only", "--verify-fixes", "prev-1", "--in-place", "brief"]), false, false).is_err());
        // Reject --tier scout
        assert!(parse_launch(&s(&["--read-only", "--verify-fixes", "prev-1", "--tier", "scout", "brief"]), false, false).is_err());
        // Reject empty run id
        assert!(parse_launch(&s(&["--read-only", "--verify-fixes", "   ", "brief"]), false, false).is_err());
    }

    #[test]
    fn verify_fixes_launch_rollback_deletes_only_its_own_refs() {
        let base = std::env::temp_dir().join(format!("rway-vf-rollback-{}", now_ns()));
        let repo = base.join("repo");
        let run = base.join("review");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(&run).unwrap();
        git(&repo, &["init", "-q"]).unwrap();
        let tree = git_text(&repo, &["write-tree"]).unwrap();
        let meta = json!({
            "run": "review", "repoKey": repo,
            "verifyFixes": {"prevGitCommonDir": repo.canonicalize().unwrap().join(".git")}
        });
        write_json(run.join("meta.json"), &meta).unwrap();
        let guard = LaunchRollback {
            run: run.clone(),
            slot_file: base.join("review.slot"),
            claimed_slot: None,
            armed: true,
        };
        let sibling = "refs/delegate/review-other/base";
        git(&repo, &["update-ref", sibling, &tree]).unwrap();
        for slot in ["verify-from", "base"] {
            crate::refs::pin_slot_verified(&run, &meta, slot, &tree).unwrap();
        }
        drop(guard);
        assert!(!run.exists());
        let refs = git_text(&repo, &["for-each-ref", "--format=%(refname)", "refs/delegate/"]).unwrap();
        assert_eq!(refs, sibling);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn verify_fixes_prev_validation_contract_and_chain_resolution() {
        let base = std::env::temp_dir().join(format!(
            "rway-vf-prev-{}-{}",
            std::process::id(),
            now_ns()
        ));
        let repo_a = base.join("repo-a");
        let repo_b = base.join("repo-b");
        fs::create_dir_all(&repo_a).unwrap();
        fs::create_dir_all(&repo_b).unwrap();
        for repo in [&repo_a, &repo_b] {
            git(repo, &["init", "-q"]).unwrap();
            git(repo, &["config", "user.name", "t"]).unwrap();
            git(repo, &["config", "user.email", "t@t"]).unwrap();
            write(repo.join("lib.rs"), "pub fn v() -> i32 { 1 }\n").unwrap();
            git(repo, &["add", "."]).unwrap();
            git(repo, &["commit", "-q", "-m", "init"]).unwrap();
        }
        let tree_a1 = git_text(&repo_a, &["rev-parse", "HEAD^{tree}"]).unwrap();
        let blob_a1 = git_text(&repo_a, &["rev-parse", "HEAD:lib.rs"]).unwrap();
        let tree_b1 = git_text(&repo_b, &["rev-parse", "HEAD^{tree}"]).unwrap();

        let make_run = |name: &str, meta: Value, summary: Value, result: Option<&str>| -> PathBuf {
            let dir = base.join(name);
            fs::create_dir_all(&dir).unwrap();
            write_json(dir.join("meta.json"), &meta).unwrap();
            write_json(dir.join("summary.json"), &summary).unwrap();
            write(dir.join("exit_code"), "0\n").unwrap();
            if let Some(text) = result {
                write(dir.join("result.md"), text).unwrap();
            }
            dir
        };

        // 1. Cross-repo rejected
        let run_other_repo = make_run(
            "run-other-repo",
            json!({
                "run": "run-other-repo",
                "mode": "read-only",
                "repoKey": repo_b,
                "top": repo_b,
                "workdir": repo_b,
                "worktree": { "source": repo_b, "path": repo_b },
                "base": { "tree": tree_b1 },
            }),
            json!({"state": "answered"}),
            Some("other repo review"),
        );
        let err = resolve_verify_fixes_prev(&run_other_repo.to_string_lossy(), &repo_a).unwrap_err();
        assert!(err.contains("其他 Git 仓库"), "got: {err}");

        // 2. Prev --in-place (worktree: null) rejected
        let run_in_place = make_run(
            "run-in-place",
            json!({
                "run": "run-in-place",
                "mode": "read-only",
                "repoKey": repo_a,
                "top": repo_a,
                "workdir": repo_a,
                "worktree": Value::Null,
                "base": { "tree": tree_a1 },
            }),
            json!({"state": "answered"}),
            Some("in-place review"),
        );
        let err = resolve_verify_fixes_prev(&run_in_place.to_string_lossy(), &repo_a).unwrap_err();
        assert!(err.contains("隔离快照"), "got: {err}");

        // 3. Missing tree / bogus tree / blob OID rejected (never falls back to HEAD or chainBase)
        let run_missing_tree = make_run(
            "run-missing-tree",
            json!({
                "run": "run-missing-tree",
                "mode": "read-only",
                "repoKey": repo_a,
                "top": repo_a,
                "workdir": repo_a,
                "worktree": { "source": repo_a, "path": repo_a },
                "chainBase": tree_a1,
                "base": { "tree": "0000000000000000000000000000000000000000" },
            }),
            json!({"state": "answered"}),
            Some("missing tree review"),
        );
        assert!(resolve_verify_fixes_prev(&run_missing_tree.to_string_lossy(), &repo_a).is_err());

        let run_blob_tree = make_run(
            "run-blob-tree",
            json!({
                "run": "run-blob-tree",
                "mode": "read-only",
                "repoKey": repo_a,
                "top": repo_a,
                "workdir": repo_a,
                "worktree": { "source": repo_a, "path": repo_a },
                "base": { "tree": blob_a1 },
            }),
            json!({"state": "answered"}),
            Some("blob not tree"),
        );
        let err = resolve_verify_fixes_prev(&run_blob_tree.to_string_lossy(), &repo_a).unwrap_err();
        assert!(err.contains("而非 Git tree"), "got: {err}");

        // 4. Write mode / failed state / empty result rejected
        let run_write = make_run(
            "run-write",
            json!({
                "run": "run-write",
                "mode": "write",
                "repoKey": repo_a,
                "worktree": { "source": repo_a, "path": repo_a },
                "base": { "tree": tree_a1 },
            }),
            json!({"state": "answered"}),
            Some("write run"),
        );
        assert!(resolve_verify_fixes_prev(&run_write.to_string_lossy(), &repo_a).is_err());

        let run_failed = make_run(
            "run-failed",
            json!({
                "run": "run-failed",
                "mode": "read-only",
                "repoKey": repo_a,
                "worktree": { "source": repo_a, "path": repo_a },
                "base": { "tree": tree_a1 },
            }),
            json!({"state": "failed"}),
            Some("failed review"),
        );
        assert!(resolve_verify_fixes_prev(&run_failed.to_string_lossy(), &repo_a).is_err());

        let run_empty = make_run(
            "run-empty",
            json!({
                "run": "run-empty",
                "mode": "read-only",
                "repoKey": repo_a,
                "worktree": { "source": repo_a, "path": repo_a },
                "base": { "tree": tree_a1 },
            }),
            json!({"state": "answered"}),
            Some("   \n"),
        );
        assert!(resolve_verify_fixes_prev(&run_empty.to_string_lossy(), &repo_a).is_err());

        // 5. Valid A -> B -> C chain resolution (plus archived/cleaned run with recoverable tree & result)
        let run_a = make_run(
            "review-A",
            json!({
                "run": "review-A",
                "mode": "read-only",
                "repoKey": repo_a,
                "top": repo_a,
                "workdir": repo_a,
                "worktree": { "source": repo_a, "path": repo_a },
                "base": { "tree": tree_a1 },
            }),
            json!({"state": "answered"}),
            Some("A 审查结论：发现 2 项阻塞问题"),
        );
        let vf_b = resolve_verify_fixes_prev(&run_a.to_string_lossy(), &repo_a).unwrap();
        assert_eq!(vf_b.prev_run_id, "review-A");
        assert_eq!(vf_b.root_review_run, "review-A");
        assert_eq!(vf_b.round, 2);
        assert_eq!(vf_b.prev_tree, tree_a1);
        assert!(vf_b.root_result_text.is_none());

        // Shared trees do not authorize --workdir A --in B. Even a stale repoKey
        // pointing to A must not hide the live writer worktree in B.
        assert_eq!(tree_a1, tree_b1);
        let writer = make_run(
            "writer-B",
            json!({
                "run": "writer-B", "mode": "write", "repoKey": repo_a,
                "worktree": { "source": repo_b, "path": repo_b },
            }),
            json!({"state": "answered"}),
            Some("writer result"),
        );
        let args = [
            "--read-only", "--verify-fixes", &run_a.to_string_lossy(),
            "--workdir", &repo_a.to_string_lossy(), "--in", &writer.to_string_lossy(), "核验",
        ].map(str::to_owned);
        let opts = parse_launch(&args, false, false).unwrap();
        let err = resolve_start_snapshot(&opts).err().expect("cross-repo live --in");
        assert!(err.contains("拒绝跨仓"), "{err}");
        let mut archived = json(writer.join("meta.json"));
        archived["repoKey"] = json!(repo_b);
        archived["worktree"]["path"] = json!(base.join("removed-wt"));
        write_json(writer.join("meta.json"), &archived).unwrap();
        let err = resolve_start_snapshot(&opts).err().expect("cross-repo archived --in");
        assert!(err.contains("拒绝跨仓"), "{err}");

        // Commit a change for B's tree
        write(repo_a.join("lib.rs"), "pub fn v() -> i32 { 2 }\n").unwrap();
        git(&repo_a, &["add", "."]).unwrap();
        git(&repo_a, &["commit", "-q", "-m", "fix 1"]).unwrap();
        let tree_a2 = git_text(&repo_a, &["rev-parse", "HEAD^{tree}"]).unwrap();

        let run_b = make_run(
            "review-B",
            json!({
                "run": "review-B",
                "mode": "read-only",
                "repoKey": repo_a,
                "top": repo_a,
                "workdir": repo_a,
                "worktree": { "source": repo_a, "path": repo_a },
                "base": { "tree": tree_a2 },
                "verifyFixes": {
                    "prevRun": "review-A",
                    "rootReviewRun": "review-A",
                    "round": 2,
                    "prevTree": tree_a1,
                    "currentTree": tree_a2,
                }
            }),
            json!({"state": "answered"}),
            Some("B 复审结论：1 项已闭环，1 项仍未闭环"),
        );
        write(run_b.join("verify-prev-result.md"), "A 审查结论：发现 2 项阻塞问题").unwrap();

        // The next review must work using only B's archive after A and B are cleaned.
        let archive = crate::archive::preserve(&run_b).unwrap().unwrap();
        fs::remove_dir_all(&run_a).unwrap();
        fs::remove_dir_all(&run_b).unwrap();
        let run_b = archive.join("record");
        let vf_c = resolve_verify_fixes_prev(&run_b.to_string_lossy(), &repo_a).unwrap();
        assert_eq!(vf_c.prev_run_id, "review-B");
        assert_eq!(vf_c.root_review_run, "review-A");
        assert_eq!(vf_c.round, 3);
        assert_eq!(vf_c.prev_tree, tree_a2);
        assert_eq!(vf_c.prev_result_text, "B 复审结论：1 项已闭环，1 项仍未闭环");
        assert_eq!(
            vf_c.root_result_text.as_deref(),
            Some("A 审查结论：发现 2 项阻塞问题")
        );

        let run_c = make_run(
            "review-C",
            json!({
                "run": "review-C", "mode": "read-only", "repoKey": repo_a,
                "worktree": {"source": repo_a}, "base": {"tree": tree_a2},
                "verifyFixes": {"rootReviewRun": "review-A", "round": 3},
            }),
            json!({"state": "answered"}),
            Some("C 复审结论"),
        );
        write(run_c.join("verify-prev-result.md"), vf_c.prev_result_text).unwrap();
        write(run_c.join("verify-root-result.md"), vf_c.root_result_text.unwrap()).unwrap();
        let archive_c = crate::archive::preserve(&run_c).unwrap().unwrap();
        fs::remove_dir_all(&run_c).unwrap();
        fs::remove_dir_all(archive).unwrap();
        let record = archive_c.join("record");
        let vf_d = resolve_verify_fixes_prev(&record.to_string_lossy(), &repo_a).unwrap();
        assert_eq!(vf_d.round, 4);
        assert_eq!(vf_d.root_result_text.as_deref(), Some("A 审查结论：发现 2 项阻塞问题"));
        fs::remove_dir_all(archive_c).unwrap();

        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn high_cost_bare_scan_stderr_warning_cases() {
        let cfg = json!({
            "models": {
                "advisor-hi": { "model": "vendor/advisor-v1", "cost": "high" },
                "builder-std": { "model": "vendor/builder-v1", "cost": "main" },
                "unknown-x": { "model": "vendor/unknown-v1" }
            }
        });

        let mut base_o = Options::new();
        base_o.read_only = true;
        base_o.tier = Some("review".into());
        base_o.model_name = Some("advisor-hi".into());
        base_o.model = Some("vendor/advisor-v1".into());

        // 1. Explicit --no-scout bare scan triggers warning with actionable next steps
        let mut o_no_scout = base_o.clone();
        o_no_scout.no_scout = true;
        let w = high_cost_bare_scan_warning(&o_no_scout, false, true, &cfg)
            .expect("expected warning for high-cost bare scan with --no-scout");
        assert!(w.contains("成本预警"), "{w}");
        assert!(w.contains("--no-scout"), "{w}");
        assert!(w.contains("--tier scout"), "{w}");
        assert!(w.contains("--map"), "{w}");

        // 2. Config scoutFirst: false bare scan triggers warning
        let w_cfg = high_cost_bare_scan_warning(&base_o, false, false, &cfg)
            .expect("expected warning for high-cost bare scan with scoutFirst: false");
        assert!(w_cfg.contains("scoutFirst: false"), "{w_cfg}");
        assert!(w_cfg.contains("--tier scout"), "{w_cfg}");

        // 3. Enabled scoutFirst without --no-scout -> no bare-scan warning
        assert!(high_cost_bare_scan_warning(&base_o, false, true, &cfg).is_none());

        // 4. Any location material / isolated target suppresses bare-scan warning
        let mut o_map = o_no_scout.clone();
        o_map.map = Some("prev-scout".into());
        assert!(high_cost_bare_scan_warning(&o_map, false, true, &cfg).is_none());

        let mut o_img = o_no_scout.clone();
        o_img.images = vec!["shot.png".into()];
        assert!(high_cost_bare_scan_warning(&o_img, false, true, &cfg).is_none());

        assert!(high_cost_bare_scan_warning(&o_no_scout, true, true, &cfg).is_none());

        let mut o_vf = o_no_scout.clone();
        o_vf.verify_fixes = Some("prev-review".into());
        assert!(high_cost_bare_scan_warning(&o_vf, false, true, &cfg).is_none());

        // 5. Normal cost, unknown cost, write mode, scout tier -> no warning
        let mut o_main = o_no_scout.clone();
        o_main.model_name = Some("builder-std".into());
        o_main.model = Some("vendor/builder-v1".into());
        assert!(high_cost_bare_scan_warning(&o_main, false, true, &cfg).is_none());

        let mut o_unknown = o_no_scout.clone();
        o_unknown.model_name = Some("unknown-x".into());
        o_unknown.model = Some("vendor/unknown-v1".into());
        assert!(high_cost_bare_scan_warning(&o_unknown, false, true, &cfg).is_none());

        let mut o_write = o_no_scout.clone();
        o_write.read_only = false;
        assert!(high_cost_bare_scan_warning(&o_write, false, true, &cfg).is_none());

        let mut o_scout = o_no_scout.clone();
        o_scout.tier = Some("scout".into());
        assert!(high_cost_bare_scan_warning(&o_scout, false, true, &cfg).is_none());
    }

    #[test]
    fn high_cost_minimal_model_costs_excludes_unrelated_models_and_pricing() {
        let mut o = Options::new();
        o.model_name = Some("advisor-hi".into());
        o.model = Some("vendor/advisor-v1".into());
        let extra = json!({
            "tierConfig": {
                "tiers": { "review": ["advisor-hi", "builder-std"] },
                "thinking": "high",
                "models": {
                    "advisor-hi": {
                        "model": "vendor/advisor-v1",
                        "cost": "high",
                        "price": { "input": 15.0, "output": 75.0 }
                    },
                    "builder-std": {
                        "model": "vendor/builder-v1",
                        "cost": "main",
                        "price": { "input": 3.0, "output": 15.0 }
                    },
                    "unrelated-secret": {
                        "model": "vendor/unrelated-v9",
                        "cost": "high",
                        "price": { "input": 99.0, "output": 199.0 }
                    }
                }
            },
            "tierCandidates": [
                { "name": "advisor-hi", "model": "vendor/advisor-v1" },
                { "name": "builder-std", "model": "vendor/builder-v1" },
                { "name": "unknown-x", "model": "vendor/unknown-v1" }
            ]
        });

        let costs = minimal_model_costs(o.model_name.as_deref(), o.model.as_deref(), &extra);
        assert_eq!(costs.get("advisor-hi"), Some(&json!("high")));
        assert_eq!(costs.get("vendor/advisor-v1"), Some(&json!("high")));
        assert_eq!(costs.get("builder-std"), Some(&json!("main")));
        assert_eq!(costs.get("vendor/builder-v1"), Some(&json!("main")));
        assert!(
            !costs.contains_key("unrelated-secret"),
            "unrelated models must not be persisted: {costs:?}"
        );
        assert!(
            !costs.contains_key("vendor/unrelated-v9"),
            "unrelated models must not be persisted: {costs:?}"
        );
        assert!(
            !costs.contains_key("unknown-x"),
            "models without cost must not be fabricated: {costs:?}"
        );
        // Every value is a plain cost string, never pricing or full tierConfig blobs.
        for v in costs.values() {
            assert!(v.is_string(), "expected plain cost string, got {v}");
        }
    }
}
