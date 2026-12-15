//! Unified pure-function model routing decision engine (Astra §二.2).
//!
//! Pure data in, deterministic decision out: zero hidden filesystem, environment,
//! or wall-clock IO. All runtime state (active counts, cooldowns, quota pool
//! health, capacity blocks, optional clock) is supplied explicitly via
//! [`AvailabilityView`] / [`RouteAvailability`].

use crate::agents::{self, BackendKind};
use crate::models::{self, validate_thinking};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt;

pub use crate::models::{
    CostTier, ModelOrRoleRef, ModelPrice, ModelProfile, RoleMaxPrice, RolePrefer, RoleSpec,
};

/// Reference workload basis for linear cost estimation: 100k input tokens, 10k output tokens, 0 cache.
pub const PRICING_BASIS: &str = "100k_in_10k_out_0_cache";
const REF_INPUT_TOKENS: f64 = 100_000.0;
const REF_OUTPUT_TOKENS: f64 = 10_000.0;
const TOKENS_PER_MILLION: f64 = 1_000_000.0;

/// Compute reference cost in USD for the fixed 100k-in / 10k-out / 0-cache workload.
pub fn estimate_reference_cost_usd(price: &ModelPrice) -> f64 {
    (REF_INPUT_TOKENS * price.input + REF_OUTPUT_TOKENS * price.output) / TOKENS_PER_MILLION
}

/// Deterministic SHA-256 digest (`sha256:<64-hex>`) of a JSON config value,
/// independent of object key insertion order.
pub fn config_digest(config: &Value) -> String {
    let mut bytes = Vec::new();
    write_canonical_json(config, &mut bytes);
    format!("sha256:{}", crate::review::sha256_hex(&bytes))
}

fn write_canonical_json(value: &Value, out: &mut Vec<u8>) {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Number(n) => {
            let _ = serde_json::to_writer(&mut *out, n);
        }
        Value::String(s) => {
            let _ = serde_json::to_writer(&mut *out, s);
        }
        Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&str> = map.keys().map(String::as_str).collect();
            keys.sort_unstable();
            out.push(b'{');
            for (idx, key) in keys.into_iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                let _ = serde_json::to_writer(&mut *out, key);
                out.push(b':');
                write_canonical_json(&map[key], out);
            }
            out.push(b'}');
        }
    }
}

/// Local weekday (1 = Monday ..= 7 = Sunday) and minute since midnight (0..1440)
/// for deterministic evaluation of `tiers.*` `days`/`hours` schedule windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RouteClock {
    pub weekday: u32,
    pub minute: u32,
}

impl From<agents::Clock> for RouteClock {
    fn from(c: agents::Clock) -> Self {
        Self {
            weekday: c.weekday,
            minute: c.minute,
        }
    }
}

impl From<RouteClock> for agents::Clock {
    fn from(c: RouteClock) -> Self {
        Self {
            weekday: c.weekday,
            minute: c.minute,
        }
    }
}

/// High-level purpose of a routing request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RoutePurpose {
    Launch,
    Review,
    HighRiskReview,
    ReworkEscalation,
}

impl RoutePurpose {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Launch => "launch",
            Self::Review => "review",
            Self::HighRiskReview => "high_risk_review",
            Self::ReworkEscalation => "rework_escalation",
        }
    }

    pub fn requires_auto_escalate(&self) -> bool {
        matches!(self, Self::HighRiskReview | Self::ReworkEscalation)
    }
}

/// Target selector for a routing request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RouteTarget {
    ExplicitModel(String),
    Class(String),
    Tier(String),
    ModelOrRole(ModelOrRoleRef),
}

/// Pure input specification for [`resolve`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteRequest {
    pub purpose: RoutePurpose,
    pub target: RouteTarget,
    pub required_modalities: Vec<String>,
    pub required_capabilities: Vec<String>,
    pub min_context_tokens: Option<u64>,
    pub budget_max_cost: Option<CostTier>,
    pub require_auto_escalate: bool,
    pub exclude_aliases: Vec<String>,
    pub candidate_override: Option<String>,
    pub thinking: Option<String>,
}

impl RouteRequest {
    pub fn new(purpose: RoutePurpose, target: RouteTarget) -> Self {
        Self {
            purpose,
            target,
            required_modalities: Vec::new(),
            required_capabilities: Vec::new(),
            min_context_tokens: None,
            budget_max_cost: None,
            require_auto_escalate: purpose.requires_auto_escalate(),
            exclude_aliases: Vec::new(),
            candidate_override: None,
            thinking: None,
        }
    }
}

/// Pure runtime availability view injected by the caller (no hidden IO).
pub trait AvailabilityView {
    /// Active concurrent runs for this candidate (alias or full model ID).
    fn active_count(&self, _alias: &str, _model_id: &str) -> usize {
        0
    }

    /// If this candidate is currently in cooldown, returns a human-readable reason.
    fn cooldown_reason(&self, _alias: &str, _model_id: &str) -> Option<String> {
        None
    }

    /// If the candidate's declared `quotaPool` is unavailable/exhausted, returns a reason.
    fn quota_pool_unavailable_reason(&self, _quota_pool: &str) -> Option<String> {
        None
    }

    /// If the candidate is at capacity and cannot be queued, returns a reason.
    fn capacity_unavailable_reason(&self, _alias: &str, _model_id: &str) -> Option<String> {
        None
    }

    /// Optional clock for evaluating `tiers.*` `days`/`hours` windows.
    fn clock(&self) -> Option<RouteClock> {
        None
    }
}

/// Concrete pure-data [`AvailabilityView`] implementation for callers and tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RouteAvailability {
    pub active_by_alias: BTreeMap<String, usize>,
    pub active_by_model: BTreeMap<String, usize>,
    pub cooldown_by_alias: BTreeMap<String, String>,
    pub cooldown_by_model: BTreeMap<String, String>,
    pub unavailable_quota_pools: BTreeMap<String, String>,
    pub capacity_blocked_by_alias: BTreeMap<String, String>,
    pub capacity_blocked_by_model: BTreeMap<String, String>,
    pub clock: Option<RouteClock>,
}

impl RouteAvailability {
    pub fn with_active_alias(mut self, alias: impl Into<String>, count: usize) -> Self {
        self.active_by_alias.insert(alias.into(), count);
        self
    }

    pub fn with_active_model(mut self, model_id: impl Into<String>, count: usize) -> Self {
        self.active_by_model.insert(model_id.into(), count);
        self
    }

    pub fn with_cooldown_alias(
        mut self,
        alias: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        self.cooldown_by_alias.insert(alias.into(), reason.into());
        self
    }

    pub fn with_cooldown_model(
        mut self,
        model_id: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        self.cooldown_by_model
            .insert(model_id.into(), reason.into());
        self
    }

    pub fn with_unavailable_quota_pool(
        mut self,
        pool: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        self.unavailable_quota_pools
            .insert(pool.into(), reason.into());
        self
    }

    pub fn with_capacity_blocked_alias(
        mut self,
        alias: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        self.capacity_blocked_by_alias
            .insert(alias.into(), reason.into());
        self
    }

    pub fn with_capacity_blocked_model(
        mut self,
        model_id: impl Into<String>,
        reason: impl Into<String>,
    ) -> Self {
        self.capacity_blocked_by_model
            .insert(model_id.into(), reason.into());
        self
    }

    pub fn with_clock(mut self, clock: RouteClock) -> Self {
        self.clock = Some(clock);
        self
    }
}

impl AvailabilityView for RouteAvailability {
    fn active_count(&self, alias: &str, model_id: &str) -> usize {
        let by_alias = self.active_by_alias.get(alias).copied().unwrap_or(0);
        let by_model = self.active_by_model.get(model_id).copied().unwrap_or(0);
        by_alias.max(by_model)
    }

    fn cooldown_reason(&self, alias: &str, model_id: &str) -> Option<String> {
        self.cooldown_by_alias
            .get(alias)
            .or_else(|| self.cooldown_by_model.get(model_id))
            .cloned()
    }

    fn quota_pool_unavailable_reason(&self, quota_pool: &str) -> Option<String> {
        self.unavailable_quota_pools.get(quota_pool).cloned()
    }

    fn capacity_unavailable_reason(&self, alias: &str, model_id: &str) -> Option<String> {
        self.capacity_blocked_by_alias
            .get(alias)
            .or_else(|| self.capacity_blocked_by_model.get(model_id))
            .cloned()
    }

    fn clock(&self) -> Option<RouteClock> {
        self.clock
    }
}

/// Evaluation outcome for one candidate in a routing decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CandidateOutcome {
    Selected,
    EligibleNotSelected,
    Rejected,
}

impl CandidateOutcome {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Selected => "selected",
            Self::EligibleNotSelected => "eligible_not_selected",
            Self::Rejected => "rejected",
        }
    }
}

/// Machine-readable reason a candidate was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RejectionCode {
    ModelNotFound,
    InvalidModelProfile,
    BackendMismatch,
    ExcludedAlias,
    MissingCapability,
    MissingModality,
    UnknownContextTokens,
    InsufficientContextTokens,
    ExceedsMaxCost,
    UnknownPriceForMaxPrice,
    ExceedsMaxPrice,
    AutoEscalateNotAllowed,
    HighCostEscalateRequiresBudget,
    CooldownActive,
    QuotaPoolUnavailable,
    CapacityFull,
    OutsideScheduleWindow,
    UnknownPriceForCheapest,
}

impl RejectionCode {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::ModelNotFound => "model_not_found",
            Self::InvalidModelProfile => "invalid_model_profile",
            Self::BackendMismatch => "backend_mismatch",
            Self::ExcludedAlias => "excluded_alias",
            Self::MissingCapability => "missing_capability",
            Self::MissingModality => "missing_modality",
            Self::UnknownContextTokens => "unknown_context_tokens",
            Self::InsufficientContextTokens => "insufficient_context_tokens",
            Self::ExceedsMaxCost => "exceeds_max_cost",
            Self::UnknownPriceForMaxPrice => "unknown_price_for_max_price",
            Self::ExceedsMaxPrice => "exceeds_max_price",
            Self::AutoEscalateNotAllowed => "auto_escalate_not_allowed",
            Self::HighCostEscalateRequiresBudget => "high_cost_escalate_requires_budget",
            Self::CooldownActive => "cooldown_active",
            Self::QuotaPoolUnavailable => "quota_pool_unavailable",
            Self::CapacityFull => "capacity_full",
            Self::OutsideScheduleWindow => "outside_schedule_window",
            Self::UnknownPriceForCheapest => "unknown_price_for_cheapest",
        }
    }

    fn is_auto_escalate_rejection(self) -> bool {
        matches!(
            self,
            Self::AutoEscalateNotAllowed | Self::HighCostEscalateRequiresBudget
        )
    }
}

/// One structured rejection reason recorded on a candidate.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CandidateRejection {
    pub code: RejectionCode,
    pub detail: String,
}

impl CandidateRejection {
    pub fn to_value(&self) -> Value {
        json!({
            "code": self.code.as_str(),
            "detail": self.detail,
        })
    }
}

/// Complete audit record for one candidate evaluated by [`resolve`].
#[derive(Debug, Clone, PartialEq)]
pub struct CandidateEvaluation {
    pub alias: String,
    pub model_id: Option<String>,
    pub backend: Option<String>,
    pub cost: Option<CostTier>,
    pub estimated_cost_usd: Option<f64>,
    pub outcome: CandidateOutcome,
    pub reason: String,
    pub rejections: Vec<CandidateRejection>,
}

impl CandidateEvaluation {
    pub fn to_value(&self) -> Value {
        json!({
            "alias": self.alias,
            "modelId": self.model_id,
            "backend": self.backend,
            "cost": self.cost.map(|c| c.as_str()),
            "estimatedCostUsd": self.estimated_cost_usd,
            "outcome": self.outcome.as_str(),
            "reason": self.reason,
            "rejections": self.rejections.iter().map(CandidateRejection::to_value).collect::<Vec<_>>(),
        })
    }
}

/// Successful routing decision returned by [`resolve`].
#[derive(Debug, Clone, PartialEq)]
pub struct RouteDecision {
    pub alias: String,
    pub model_id: String,
    pub backend: String,
    pub thinking: Option<String>,
    pub matched_role: Option<String>,
    pub matched_policy: String,
    pub estimated_cost_usd: Option<f64>,
    pub pricing_basis: &'static str,
    pub config_digest: String,
    pub evaluations: Vec<CandidateEvaluation>,
}

impl RouteDecision {
    pub fn to_value(&self) -> Value {
        json!({
            "alias": self.alias,
            "modelId": self.model_id,
            "backend": self.backend,
            "thinking": self.thinking,
            "matchedRole": self.matched_role,
            "matchedPolicy": self.matched_policy,
            "estimatedCostUsd": self.estimated_cost_usd,
            "pricingBasis": self.pricing_basis,
            "configDigest": self.config_digest,
            "evaluations": self.evaluations.iter().map(CandidateEvaluation::to_value).collect::<Vec<_>>(),
        })
    }
}

/// Fail-closed error returned when no candidate satisfies all routing rules.
#[derive(Debug, Clone, PartialEq)]
pub struct NoEligibleModel {
    pub code: String,
    pub summary: String,
    pub evaluations: Vec<CandidateEvaluation>,
}

impl NoEligibleModel {
    pub fn to_value(&self) -> Value {
        json!({
            "code": self.code,
            "summary": self.summary,
            "evaluations": self.evaluations.iter().map(CandidateEvaluation::to_value).collect::<Vec<_>>(),
        })
    }
}

impl fmt::Display for NoEligibleModel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{}] {}", self.code, self.summary)
    }
}

impl std::error::Error for NoEligibleModel {}

#[derive(Debug, Clone)]
struct CandidateInput {
    raw_ref: String,
    rule_thinking: Option<String>,
    rule_days: Option<String>,
    rule_hours: Option<String>,
    rule_max_active: Option<u64>,
    rule_overflow_next: bool,
}

impl CandidateInput {
    fn plain(raw_ref: impl Into<String>) -> Self {
        Self {
            raw_ref: raw_ref.into(),
            rule_thinking: None,
            rule_days: None,
            rule_hours: None,
            rule_max_active: None,
            rule_overflow_next: false,
        }
    }
}

struct ExpandedPolicy {
    matched_role: Option<String>,
    matched_policy: String,
    role: Option<RoleSpec>,
    class_default_thinking: Option<String>,
    candidates: Vec<CandidateInput>,
}

/// Resolve a routing request purely from `(request, config, availability)`.
///
/// Strictly fail-closed: never relaxes capabilities, modalities, context window,
/// cost/price ceilings, auto-escalation authorization, exclusion list, or
/// availability constraints.
pub fn resolve(
    request: &RouteRequest,
    config: &Value,
    availability: &dyn AvailabilityView,
) -> Result<RouteDecision, NoEligibleModel> {
    if let Some(level) = request.thinking.as_deref() {
        if let Err(err) = validate_thinking(level) {
            return Err(NoEligibleModel {
                code: "invalid_thinking".to_string(),
                summary: format!("无效的 thinking 参数：{err}"),
                evaluations: Vec::new(),
            });
        }
    }

    let digest = config_digest(config);
    let mut policy = expand_target(request, config)?;

    if let Some(override_ref) = request.candidate_override.as_deref() {
        let matched_rule = policy
            .candidates
            .iter()
            .find(|c| c.raw_ref == override_ref)
            .cloned();
        policy.candidates = vec![matched_rule.unwrap_or_else(|| CandidateInput::plain(override_ref))];
        policy.matched_policy = format!(
            "{} (candidate_override:{override_ref})",
            policy.matched_policy
        );
    }

    let require_auto_escalate =
        request.require_auto_escalate || request.purpose.requires_auto_escalate();
    let required_capabilities = merge_unique(
        policy
            .role
            .as_ref()
            .map(|r| r.require.as_slice())
            .unwrap_or(&[]),
        &request.required_capabilities,
    );
    let required_modalities = merge_unique(
        policy
            .role
            .as_ref()
            .map(|r| r.modalities.as_slice())
            .unwrap_or(&[]),
        &request.required_modalities,
    );
    let effective_min_context = stricter_min_context(
        policy.role.as_ref().and_then(|r| r.min_context_tokens),
        request.min_context_tokens,
    );
    let effective_max_cost = stricter_max_cost(
        policy.role.as_ref().and_then(|r| r.max_cost),
        request.budget_max_cost,
    );
    let effective_max_price = policy.role.as_ref().and_then(|r| r.max_price.as_ref());
    let prefer = policy
        .role
        .as_ref()
        .map(|r| r.prefer)
        .unwrap_or(RolePrefer::Ordered);

    let mut evaluations = Vec::with_capacity(policy.candidates.len());
    let mut parsed_profiles: Vec<Option<(ModelProfile, Option<String>)>> =
        Vec::with_capacity(policy.candidates.len());

    for cand in &policy.candidates {
        let (eval, profile_opt) = evaluate_candidate(
            cand,
            config,
            availability,
            &request.exclude_aliases,
            &required_capabilities,
            &required_modalities,
            effective_min_context,
            effective_max_cost,
            effective_max_price,
            require_auto_escalate,
        );
        evaluations.push(eval);
        parsed_profiles.push(profile_opt);
    }

    let passing_indices: Vec<usize> = evaluations
        .iter()
        .enumerate()
        .filter_map(|(i, e)| e.rejections.is_empty().then_some(i))
        .collect();

    if passing_indices.is_empty() {
        let code = classify_empty_failure_code(&evaluations);
        let summary = format_failure_summary(&policy.matched_policy, &evaluations);
        return Err(NoEligibleModel {
            code,
            summary,
            evaluations,
        });
    }

    let winner_idx = match prefer {
        RolePrefer::Ordered => {
            let winner = passing_indices[0];
            let winner_alias = evaluations[winner].alias.clone();
            evaluations[winner].outcome = CandidateOutcome::Selected;
            evaluations[winner].reason = "按声明顺序首个合格候选".to_string();
            for &idx in passing_indices.iter().skip(1) {
                evaluations[idx].outcome = CandidateOutcome::EligibleNotSelected;
                evaluations[idx].reason =
                    format!("合格，但声明顺序靠后（已选 '{winner_alias}'）");
            }
            winner
        }
        RolePrefer::Cheapest => {
            let mut priced: Vec<(usize, f64)> = Vec::new();
            for &idx in &passing_indices {
                if let Some(cost) = evaluations[idx].estimated_cost_usd {
                    priced.push((idx, cost));
                } else {
                    evaluations[idx].outcome = CandidateOutcome::Rejected;
                    let detail =
                        "prefer=cheapest 要求已知 price，当前模型价格未知，无法参与低价比较"
                            .to_string();
                    evaluations[idx].reason = detail.clone();
                    evaluations[idx].rejections.push(CandidateRejection {
                        code: RejectionCode::UnknownPriceForCheapest,
                        detail,
                    });
                }
            }
            if priced.is_empty() {
                let summary = format!(
                    "策略 '{}' 使用 prefer=cheapest，但所有通过前置过滤的候选均缺少 price（未知价格不可参与低价选型）",
                    policy.matched_policy
                );
                return Err(NoEligibleModel {
                    code: "unknown_price_for_cheapest".to_string(),
                    summary,
                    evaluations,
                });
            }
            let (mut winner, mut best_cost) = priced[0];
            for &(idx, cost) in priced.iter().skip(1) {
                if cost < best_cost {
                    winner = idx;
                    best_cost = cost;
                }
            }
            let winner_alias = evaluations[winner].alias.clone();
            evaluations[winner].outcome = CandidateOutcome::Selected;
            evaluations[winner].reason = format!(
                "按参考工作量最低价入选 (${best_cost:.4}, {PRICING_BASIS})"
            );
            for &(idx, cost) in &priced {
                if idx != winner {
                    evaluations[idx].outcome = CandidateOutcome::EligibleNotSelected;
                    evaluations[idx].reason = format!(
                        "合格，但参考成本 (${cost:.4}) 不低于已选 '{winner_alias}' (${best_cost:.4})"
                    );
                }
            }
            winner
        }
    };

    let (profile, rule_thinking) = parsed_profiles[winner_idx]
        .as_ref()
        .expect("selected candidate must have parsed ModelProfile");
    let backend = BackendKind::from_model(&profile.model).bin().to_string();
    let thinking = resolve_thinking(
        request.thinking.as_deref(),
        rule_thinking.as_deref(),
        policy.class_default_thinking.as_deref(),
        profile.thinking.as_deref(),
        config,
    )?;

    Ok(RouteDecision {
        alias: profile.alias.clone(),
        model_id: profile.model.clone(),
        backend,
        thinking,
        matched_role: policy.matched_role,
        matched_policy: policy.matched_policy,
        estimated_cost_usd: evaluations[winner_idx].estimated_cost_usd,
        pricing_basis: PRICING_BASIS,
        config_digest: digest,
        evaluations,
    })
}

fn expand_target(request: &RouteRequest, config: &Value) -> Result<ExpandedPolicy, NoEligibleModel> {
    match &request.target {
        RouteTarget::ExplicitModel(input) => Ok(ExpandedPolicy {
            matched_role: None,
            matched_policy: "explicit-model".to_string(),
            role: None,
            class_default_thinking: None,
            candidates: vec![CandidateInput::plain(input.as_str())],
        }),
        RouteTarget::ModelOrRole(ModelOrRoleRef::Alias(alias)) => Ok(ExpandedPolicy {
            matched_role: None,
            matched_policy: format!("alias:{alias}"),
            role: None,
            class_default_thinking: None,
            candidates: vec![CandidateInput::plain(alias.as_str())],
        }),
        RouteTarget::ModelOrRole(ModelOrRoleRef::Role(role_name)) => {
            let role = load_role_spec(role_name, config)?;
            let candidates = role
                .candidates
                .iter()
                .map(|c| CandidateInput::plain(c.as_str()))
                .collect();
            Ok(ExpandedPolicy {
                matched_role: Some(role_name.clone()),
                matched_policy: format!("role:{role_name}"),
                role: Some(role),
                class_default_thinking: None,
                candidates,
            })
        }
        RouteTarget::Class(class_name) => {
            let class_val = config
                .get("classModels")
                .and_then(Value::as_object)
                .and_then(|m| m.get(class_name));
            let Some(val) = class_val else {
                return Err(NoEligibleModel {
                    code: "class_not_configured".to_string(),
                    summary: format!("未配置 classModels.{class_name}"),
                    evaluations: Vec::new(),
                });
            };
            let parsed_ref =
                ModelOrRoleRef::from_value(val, &format!("classModels.{class_name}")).map_err(
                    |err| NoEligibleModel {
                        code: "invalid_class_policy".to_string(),
                        summary: format!("classModels.{class_name} 配置非法：{err}"),
                        evaluations: Vec::new(),
                    },
                )?;
            let class_default_thinking = crate::fit::default_thinking(class_name).map(str::to_string);
            match parsed_ref {
                ModelOrRoleRef::Alias(alias) => Ok(ExpandedPolicy {
                    matched_role: None,
                    matched_policy: format!("class:{class_name} -> alias:{alias}"),
                    role: None,
                    class_default_thinking,
                    candidates: vec![CandidateInput::plain(alias)],
                }),
                ModelOrRoleRef::Role(role_name) => {
                    let role = load_role_spec(&role_name, config)?;
                    let candidates = role
                        .candidates
                        .iter()
                        .map(|c| CandidateInput::plain(c.as_str()))
                        .collect();
                    Ok(ExpandedPolicy {
                        matched_role: Some(role_name.clone()),
                        matched_policy: format!("class:{class_name} -> role:{role_name}"),
                        role: Some(role),
                        class_default_thinking,
                        candidates,
                    })
                }
            }
        }
        RouteTarget::Tier(tier_name) => {
            let raw_tier = config
                .get("tiers")
                .and_then(Value::as_object)
                .and_then(|m| m.get(tier_name));
            let rules: Vec<&Value> = match raw_tier {
                Some(Value::String(s)) if !s.is_empty() => vec![raw_tier.unwrap()],
                Some(Value::Array(arr)) if !arr.is_empty() => arr.iter().collect(),
                _ => {
                    return Err(NoEligibleModel {
                        code: "tier_not_configured".to_string(),
                        summary: format!("未配置档位 tiers.{tier_name}"),
                        evaluations: Vec::new(),
                    });
                }
            };
            let mut candidates = Vec::with_capacity(rules.len());
            for rule in rules {
                if let Some(alias) = rule.as_str() {
                    candidates.push(CandidateInput::plain(alias));
                } else if let Some(map) = rule.as_object() {
                    let alias = map
                        .get("model")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    candidates.push(CandidateInput {
                        raw_ref: alias,
                        rule_thinking: map
                            .get("thinking")
                            .and_then(Value::as_str)
                            .map(str::to_string),
                        rule_days: map.get("days").and_then(Value::as_str).map(str::to_string),
                        rule_hours: map.get("hours").and_then(Value::as_str).map(str::to_string),
                        rule_max_active: map.get("maxActive").and_then(Value::as_u64),
                        rule_overflow_next: map.get("overflow").and_then(Value::as_str)
                            == Some("next"),
                    });
                } else {
                    candidates.push(CandidateInput::plain(""));
                }
            }
            Ok(ExpandedPolicy {
                matched_role: None,
                matched_policy: format!("tier:{tier_name}"),
                role: None,
                class_default_thinking: None,
                candidates,
            })
        }
    }
}

fn load_role_spec(role_name: &str, config: &Value) -> Result<RoleSpec, NoEligibleModel> {
    match models::role_spec(role_name, config) {
        Ok(Some(spec)) => Ok(spec),
        Ok(None) => Err(NoEligibleModel {
            code: "role_not_found".to_string(),
            summary: format!("未找到角色 '{role_name}'（roles.{role_name} 未定义）"),
            evaluations: Vec::new(),
        }),
        Err(err) => Err(NoEligibleModel {
            code: "invalid_role_spec".to_string(),
            summary: format!("角色 '{role_name}' 定义非法：{err}"),
            evaluations: Vec::new(),
        }),
    }
}

enum ResolvedAliasLookup<'a> {
    Found { alias: String, value: &'a Value },
    BackendMismatch(String),
    NotFound,
}

fn lookup_registered_alias<'a>(raw: &str, config: &'a Value) -> ResolvedAliasLookup<'a> {
    let Some(models_map) = config.get("models").and_then(Value::as_object) else {
        return ResolvedAliasLookup::NotFound;
    };
    if let Some(val) = models_map.get(raw) {
        return ResolvedAliasLookup::Found {
            alias: raw.to_string(),
            value: val,
        };
    }
    if let Some((alias, val)) = models_map
        .iter()
        .find(|(_, v)| models::alias_model(v) == Some(raw))
    {
        return ResolvedAliasLookup::Found {
            alias: alias.clone(),
            value: val,
        };
    }
    if let Some((backend_raw, alias_raw)) = raw.split_once('/') {
        let backend_lc = backend_raw.to_ascii_lowercase();
        if let Some(requested_backend) = BackendKind::from_agent(&backend_lc) {
            if let Some((alias_name, val)) = models_map.get_key_value(alias_raw).or_else(|| {
                models_map
                    .iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(alias_raw))
            }) {
                if let Some(id) = models::alias_model(val) {
                    let actual_backend = BackendKind::from_model(id);
                    if requested_backend != actual_backend {
                        return ResolvedAliasLookup::BackendMismatch(format!(
                            "候选 '{raw}' 后端冲突：请求 '{}'，但别名 '{alias_name}' 属于 '{}'（{id}）",
                            requested_backend.bin(),
                            actual_backend.bin()
                        ));
                    }
                }
                return ResolvedAliasLookup::Found {
                    alias: alias_name.clone(),
                    value: val,
                };
            }
        }
    }
    ResolvedAliasLookup::NotFound
}

#[allow(clippy::too_many_arguments)]
fn evaluate_candidate(
    cand: &CandidateInput,
    config: &Value,
    availability: &dyn AvailabilityView,
    exclude_aliases: &[String],
    required_capabilities: &[String],
    required_modalities: &[String],
    effective_min_context: Option<u64>,
    effective_max_cost: Option<CostTier>,
    effective_max_price: Option<&RoleMaxPrice>,
    require_auto_escalate: bool,
) -> (CandidateEvaluation, Option<(ModelProfile, Option<String>)>) {
    let mut rejections = Vec::new();

    // 1. Model exists in `models` and parses validly.
    let (resolved_alias, raw_val) = match lookup_registered_alias(&cand.raw_ref, config) {
        ResolvedAliasLookup::Found { alias, value } => (alias, value),
        ResolvedAliasLookup::BackendMismatch(msg) => {
            rejections.push(CandidateRejection {
                code: RejectionCode::BackendMismatch,
                detail: msg.clone(),
            });
            return (
                CandidateEvaluation {
                    alias: cand.raw_ref.clone(),
                    model_id: None,
                    backend: None,
                    cost: None,
                    estimated_cost_usd: None,
                    outcome: CandidateOutcome::Rejected,
                    reason: msg,
                    rejections,
                },
                None,
            );
        }
        ResolvedAliasLookup::NotFound => {
            let detail = format!("模型 '{}' 未在 models 中注册", cand.raw_ref);
            rejections.push(CandidateRejection {
                code: RejectionCode::ModelNotFound,
                detail: detail.clone(),
            });
            return (
                CandidateEvaluation {
                    alias: cand.raw_ref.clone(),
                    model_id: None,
                    backend: None,
                    cost: None,
                    estimated_cost_usd: None,
                    outcome: CandidateOutcome::Rejected,
                    reason: detail,
                    rejections,
                },
                None,
            );
        }
    };

    let profile = match ModelProfile::from_value(&resolved_alias, raw_val) {
        Ok(p) => p,
        Err(err) => {
            let detail = format!("模型 '{resolved_alias}' 配置解析失败：{err}");
            rejections.push(CandidateRejection {
                code: RejectionCode::InvalidModelProfile,
                detail: detail.clone(),
            });
            return (
                CandidateEvaluation {
                    alias: resolved_alias,
                    model_id: None,
                    backend: None,
                    cost: None,
                    estimated_cost_usd: None,
                    outcome: CandidateOutcome::Rejected,
                    reason: detail,
                    rejections,
                },
                None,
            );
        }
    };

    let backend = BackendKind::from_model(&profile.model).bin().to_string();
    let estimated_cost_usd = profile.price.as_ref().map(estimate_reference_cost_usd);

    // 2. Not in `exclude_aliases` (prevents no-op rework escalation to the same alias).
    if exclude_aliases
        .iter()
        .any(|ex| ex == &profile.alias || ex == &cand.raw_ref)
    {
        rejections.push(CandidateRejection {
            code: RejectionCode::ExcludedAlias,
            detail: format!("候选 '{}' 在排除列表中（禁止重复选回同一目标）", profile.alias),
        });
    }

    // 3. Capabilities: must satisfy all `role.require` + `request.required_capabilities`.
    for cap in required_capabilities {
        if !profile.has_capability(cap) {
            rejections.push(CandidateRejection {
                code: RejectionCode::MissingCapability,
                detail: format!("缺少必需能力标签 '{cap}'"),
            });
        }
    }

    // 4. Modalities: must satisfy all `role.modalities` + `request.required_modalities`.
    for modality in required_modalities {
        if !profile.supports_modality(modality) {
            rejections.push(CandidateRejection {
                code: RejectionCode::MissingModality,
                detail: format!(
                    "不支持所需模态 '{modality}'（已声明：[{}]）",
                    profile.modalities.join(", ")
                ),
            });
        }
    }

    // 5. Context window: unknown (`None`) cannot pass when `min_context_tokens` is active.
    if let Some(min_ctx) = effective_min_context {
        match profile.context_tokens {
            None => rejections.push(CandidateRejection {
                code: RejectionCode::UnknownContextTokens,
                detail: format!(
                    "要求上下文窗口 >= {min_ctx}，但模型未声明 contextTokens（未知值不能通过）"
                ),
            }),
            Some(ctx) if ctx < min_ctx => rejections.push(CandidateRejection {
                code: RejectionCode::InsufficientContextTokens,
                detail: format!("上下文窗口 {ctx} 小于要求的 {min_ctx}"),
            }),
            Some(_) => {}
        }
    }

    // 6. Coarse-grained budget `maxCost`: stricter of role and request (`low < main < high`).
    if let Some(max_cost) = effective_max_cost {
        match profile.cost {
            None => rejections.push(CandidateRejection {
                code: RejectionCode::ExceedsMaxCost,
                detail: format!(
                    "预算上限 maxCost={}，但模型未声明 cost（未知成本档位不能通过）",
                    max_cost.as_str()
                ),
            }),
            Some(cost) if cost > max_cost => rejections.push(CandidateRejection {
                code: RejectionCode::ExceedsMaxCost,
                detail: format!(
                    "成本档位 cost={} 超出预算上限 maxCost={}",
                    cost.as_str(),
                    max_cost.as_str()
                ),
            }),
            Some(_) => {}
        }
    }

    // 7. Price ceiling `maxPrice`: unknown price (`None`) cannot pass.
    if let Some(max_price) = effective_max_price {
        match &profile.price {
            None => rejections.push(CandidateRejection {
                code: RejectionCode::UnknownPriceForMaxPrice,
                detail: "设置了价格上限 maxPrice，但模型未声明 price（未知价格不能通过）"
                    .to_string(),
            }),
            Some(price) => {
                if let Some(max_in) = max_price.input {
                    if price.input > max_in {
                        rejections.push(CandidateRejection {
                            code: RejectionCode::ExceedsMaxPrice,
                            detail: format!(
                                "输入单价 ${:.4}/1M 超过上限 maxPrice.input=${max_in:.4}/1M",
                                price.input
                            ),
                        });
                    }
                }
                if let Some(max_out) = max_price.output {
                    if price.output > max_out {
                        rejections.push(CandidateRejection {
                            code: RejectionCode::ExceedsMaxPrice,
                            detail: format!(
                                "输出单价 ${:.4}/1M 超过上限 maxPrice.output=${max_out:.4}/1M",
                                price.output
                            ),
                        });
                    }
                }
            }
        }
    }

    // 8. Auto-escalation authorization:
    //    - Must explicitly set `autoEscalate == Some(true)` (`None` / `Some(false)` rejected).
    //    - If `cost == High`, must also have an explicit budget ceiling allowing `High`.
    if require_auto_escalate {
        if profile.auto_escalate != Some(true) {
            let state = match profile.auto_escalate {
                Some(false) => "false",
                None => "未声明",
                Some(true) => "true",
            };
            rejections.push(CandidateRejection {
                code: RejectionCode::AutoEscalateNotAllowed,
                detail: format!(
                    "自动升档/高危升审要求显式声明 autoEscalate=true（当前：{state}）"
                ),
            });
        }
        if profile.cost == Some(CostTier::High) && effective_max_cost != Some(CostTier::High) {
            rejections.push(CandidateRejection {
                code: RejectionCode::HighCostEscalateRequiresBudget,
                detail: "高成本模型（cost=high）用于自动升档/高危升审时，必须存在显式允许 high 的预算上限（maxCost=high）".to_string(),
            });
        }
    }

    // 9. Runtime availability (schedule window, cooldown, quota pool, capacity).
    if (cand.rule_days.is_some() || cand.rule_hours.is_some()) && availability.clock().is_some() {
        let now: agents::Clock = availability.clock().unwrap().into();
        let mut window_rule = serde_json::Map::new();
        if let Some(days) = &cand.rule_days {
            window_rule.insert("days".into(), json!(days));
        }
        if let Some(hours) = &cand.rule_hours {
            window_rule.insert("hours".into(), json!(hours));
        }
        if !agents::rule_matches(&Value::Object(window_rule), now, &|_| 0) {
            rejections.push(CandidateRejection {
                code: RejectionCode::OutsideScheduleWindow,
                detail: "当前时间不在该档位规则的 days/hours 窗口内".to_string(),
            });
        }
    }

    if let Some(reason) = availability.cooldown_reason(&profile.alias, &profile.model) {
        rejections.push(CandidateRejection {
            code: RejectionCode::CooldownActive,
            detail: format!("冷却中：{reason}"),
        });
    }

    if let Some(pool) = profile.quota_pool.as_deref() {
        if let Some(reason) = availability.quota_pool_unavailable_reason(pool) {
            rejections.push(CandidateRejection {
                code: RejectionCode::QuotaPoolUnavailable,
                detail: format!("配额池 '{pool}' 不可用：{reason}"),
            });
        }
    }

    if let Some(max_active) = cand.rule_max_active {
        if cand.rule_overflow_next {
            let active = availability.active_count(&profile.alias, &profile.model) as u64;
            if active >= max_active {
                rejections.push(CandidateRejection {
                    code: RejectionCode::CapacityFull,
                    detail: format!(
                        "并发已满（active={active} >= maxActive={max_active}，overflow=next）"
                    ),
                });
            }
        }
    }

    if let Some(reason) = availability.capacity_unavailable_reason(&profile.alias, &profile.model) {
        rejections.push(CandidateRejection {
            code: RejectionCode::CapacityFull,
            detail: format!("容量受限不可排队：{reason}"),
        });
    }

    let (outcome, reason) = if rejections.is_empty() {
        (CandidateOutcome::EligibleNotSelected, "通过全部过滤检查".to_string())
    } else {
        let joined = rejections
            .iter()
            .map(|r| r.detail.as_str())
            .collect::<Vec<_>>()
            .join("；");
        (CandidateOutcome::Rejected, joined)
    };

    let eval = CandidateEvaluation {
        alias: profile.alias.clone(),
        model_id: Some(profile.model.clone()),
        backend: Some(backend),
        cost: profile.cost,
        estimated_cost_usd,
        outcome,
        reason,
        rejections,
    };
    (eval, Some((profile, cand.rule_thinking.clone())))
}

fn resolve_thinking(
    request_thinking: Option<&str>,
    rule_thinking: Option<&str>,
    class_default_thinking: Option<&str>,
    alias_thinking: Option<&str>,
    config: &Value,
) -> Result<Option<String>, NoEligibleModel> {
    let config_thinking = config.get("thinking").and_then(Value::as_str);
    let chosen = request_thinking
        .or(rule_thinking)
        .or(class_default_thinking)
        .or(alias_thinking)
        .or(config_thinking);
    if let Some(level) = chosen {
        validate_thinking(level).map_err(|err| NoEligibleModel {
            code: "invalid_thinking".to_string(),
            summary: format!("无效的 thinking 配置：{err}"),
            evaluations: Vec::new(),
        })?;
    }
    Ok(chosen.map(str::to_string))
}

fn merge_unique(first: &[String], second: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(first.len() + second.len());
    for item in first.iter().chain(second.iter()) {
        if !out.iter().any(|existing| existing == item) {
            out.push(item.clone());
        }
    }
    out
}

fn stricter_min_context(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.max(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn stricter_max_cost(a: Option<CostTier>, b: Option<CostTier>) -> Option<CostTier> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

fn classify_empty_failure_code(evaluations: &[CandidateEvaluation]) -> String {
    if !evaluations.is_empty()
        && evaluations.iter().all(|e| {
            !e.rejections.is_empty()
                && e.rejections
                    .iter()
                    .all(|r| r.code.is_auto_escalate_rejection())
        })
    {
        return "auto_escalate_denied".to_string();
    }
    if evaluations.len() == 1
        && evaluations[0].rejections.len() == 1
        && evaluations[0].rejections[0].code == RejectionCode::BackendMismatch
    {
        return "backend_mismatch".to_string();
    }
    "no_eligible_candidate".to_string()
}

fn format_failure_summary(policy: &str, evaluations: &[CandidateEvaluation]) -> String {
    if evaluations.is_empty() {
        return format!("策略 '{policy}' 无可用候选模型");
    }
    let details = evaluations
        .iter()
        .map(|e| format!("{}: {}", e.alias, e.reason))
        .collect::<Vec<_>>()
        .join(" | ");
    format!(
        "策略 '{policy}' 无合格候选（共 {} 个候选全部被拒：{details}）",
        evaluations.len()
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_config() -> Value {
        json!({
            "thinking": "medium",
            "models": {
                "fast": {
                    "model": "agy/gemini-4-hydrogen",
                    "thinking": "low",
                    "cost": "low",
                    "capabilities": ["fast", "code"],
                    "modalities": ["text", "image"],
                    "contextTokens": 128000,
                    "price": { "input": 0.5, "output": 2.0 },
                    "autoEscalate": false,
                    "quotaPool": "gemini"
                },
                "main": {
                    "model": "agy/gemini-4-neon",
                    "thinking": "medium",
                    "cost": "main",
                    "capabilities": ["code", "review", "reasoning"],
                    "modalities": ["text", "image"],
                    "contextTokens": 200000,
                    "price": { "input": 2.0, "output": 10.0 },
                    "autoEscalate": true,
                    "quotaPool": "gemini"
                },
                "codex-main": {
                    "model": "codex/gpt-6.3-astra",
                    "thinking": "high",
                    "cost": "main",
                    "capabilities": ["code", "review", "reasoning", "hard"],
                    "modalities": ["text"],
                    "contextTokens": 400000,
                    "price": { "input": 1.5, "output": 6.0 },
                    "autoEscalate": true,
                    "quotaPool": "openai"
                },
                "heavy": {
                    "model": "agy/gemini-4-carbon",
                    "thinking": "high",
                    "cost": "high",
                    "capabilities": ["code", "review", "reasoning", "hard", "vision"],
                    "modalities": ["text", "image"],
                    "contextTokens": 1000000,
                    "price": { "input": 10.0, "output": 40.0 },
                    "autoEscalate": true,
                    "quotaPool": "gemini-pro"
                },
                "heavy-no-flag": {
                    "model": "pi/claude-opus-5",
                    "cost": "high",
                    "capabilities": ["code", "review", "reasoning", "hard"],
                    "modalities": ["text"],
                    "contextTokens": 200000,
                    "price": { "input": 15.0, "output": 75.0 }
                },
                "unpriced": {
                    "model": "pi/deepseek-r2",
                    "cost": "low",
                    "capabilities": ["code", "review"],
                    "modalities": ["text"],
                    "autoEscalate": true
                },
                "unpriced-no-cost": "pi/minimal-text"
            },
            "roles": {
                "implement": {
                    "candidates": ["main", "codex-main", "fast"],
                    "require": ["code"],
                    "maxCost": "main",
                    "prefer": "ordered"
                },
                "cheapest-review": {
                    "candidates": ["main", "codex-main", "unpriced"],
                    "require": ["review"],
                    "prefer": "cheapest"
                },
                "unpriced-cheapest": {
                    "candidates": ["unpriced", "unpriced-no-cost"],
                    "prefer": "cheapest"
                },
                "critical-review": {
                    "candidates": ["main", "codex-main", "heavy"],
                    "require": ["review", "reasoning"],
                    "minContextTokens": 200000,
                    "maxCost": "high",
                    "prefer": "ordered"
                },
                "budget-capped": {
                    "candidates": ["heavy", "main", "codex-main", "unpriced"],
                    "maxPrice": { "input": 2.0, "output": 8.0 },
                    "prefer": "ordered"
                },
                "vision-review": {
                    "candidates": ["codex-main", "main", "heavy"],
                    "require": ["review"],
                    "modalities": ["text", "image"],
                    "prefer": "ordered"
                }
            },
            "classModels": {
                "build": { "role": "implement" },
                "hard": { "role": "critical-review" },
                "review": "main",
                "design": "heavy"
            },
            "tiers": {
                "scout": "fast",
                "review": [
                    { "model": "main", "thinking": "low", "days": "mon-fri", "hours": "09:00-18:00", "maxActive": 2, "overflow": "next" },
                    "codex-main"
                ],
                "write": [
                    { "model": "main", "maxActive": 1, "overflow": "queue" },
                    "codex-main"
                ]
            }
        })
    }

    #[test]
    fn explicit_model_normalization_and_reference_cost() {
        let cfg = sample_config();
        let avail = RouteAvailability::default();

        struct Case<'a> {
            input: &'a str,
            want_alias: &'a str,
            want_model: &'a str,
            want_backend: &'a str,
            want_cost: Option<f64>,
        }
        let cases = [
            Case {
                input: "main",
                want_alias: "main",
                want_model: "agy/gemini-4-neon",
                want_backend: "agy",
                want_cost: Some(0.30), // 100k*2/1e6 + 10k*10/1e6 = 0.2 + 0.1
            },
            Case {
                input: "agy/main",
                want_alias: "main",
                want_model: "agy/gemini-4-neon",
                want_backend: "agy",
                want_cost: Some(0.30),
            },
            Case {
                input: "codex/gpt-6.3-astra",
                want_alias: "codex-main",
                want_model: "codex/gpt-6.3-astra",
                want_backend: "codex",
                want_cost: Some(0.21), // 0.15 + 0.06
            },
            Case {
                input: "unpriced",
                want_alias: "unpriced",
                want_model: "pi/deepseek-r2",
                want_backend: "pi",
                want_cost: None, // NEVER 0.0!
            },
        ];

        for c in cases {
            let req = RouteRequest::new(
                RoutePurpose::Launch,
                RouteTarget::ExplicitModel(c.input.to_string()),
            );
            let decision = resolve(&req, &cfg, &avail).expect("should resolve");
            assert_eq!(decision.alias, c.want_alias);
            assert_eq!(decision.model_id, c.want_model);
            assert_eq!(decision.backend, c.want_backend);
            assert_eq!(decision.pricing_basis, PRICING_BASIS);
            assert_eq!(decision.matched_policy, "explicit-model");
            assert_eq!(decision.matched_role, None);
            match (decision.estimated_cost_usd, c.want_cost) {
                (Some(got), Some(want)) => assert!((got - want).abs() < 1e-9, "{got} != {want}"),
                (None, None) => {}
                (got, want) => panic!("cost mismatch for {}: got={got:?}, want={want:?}", c.input),
            }
            assert_eq!(decision.evaluations.len(), 1);
            assert_eq!(decision.evaluations[0].outcome, CandidateOutcome::Selected);
        }

        // Backend mismatch fails closed
        let bad = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ExplicitModel("codex/main".into()),
        );
        let err = resolve(&bad, &cfg, &avail).unwrap_err();
        assert_eq!(err.code, "backend_mismatch");
        assert_eq!(err.evaluations[0].rejections[0].code, RejectionCode::BackendMismatch);

        // Missing model fails closed
        let missing = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ExplicitModel("ghost".into()),
        );
        let err = resolve(&missing, &cfg, &avail).unwrap_err();
        assert_eq!(err.code, "no_eligible_candidate");
        assert_eq!(err.evaluations[0].rejections[0].code, RejectionCode::ModelNotFound);
    }

    #[test]
    fn role_and_class_resolution_with_capabilities_and_modalities() {
        let cfg = sample_config();
        let avail = RouteAvailability::default();

        // Class -> Role ("class:build -> role:implement")
        let req = RouteRequest::new(RoutePurpose::Launch, RouteTarget::Class("build".into()));
        let dec = resolve(&req, &cfg, &avail).unwrap();
        assert_eq!(dec.alias, "main");
        assert_eq!(dec.matched_role.as_deref(), Some("implement"));
        assert_eq!(dec.matched_policy, "class:build -> role:implement");
        assert_eq!(dec.thinking.as_deref(), Some("medium"));
        assert_eq!(dec.evaluations[0].outcome, CandidateOutcome::Selected);
        assert_eq!(dec.evaluations[1].outcome, CandidateOutcome::EligibleNotSelected);
        assert_eq!(dec.evaluations[2].outcome, CandidateOutcome::EligibleNotSelected);

        // Role requiring image modality skips text-only codex-main and selects main
        let req_vis = RouteRequest::new(
            RoutePurpose::Review,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("vision-review".into())),
        );
        let dec_vis = resolve(&req_vis, &cfg, &avail).unwrap();
        assert_eq!(dec_vis.alias, "main");
        assert_eq!(dec_vis.evaluations[0].alias, "codex-main");
        assert_eq!(dec_vis.evaluations[0].outcome, CandidateOutcome::Rejected);
        assert_eq!(
            dec_vis.evaluations[0].rejections[0].code,
            RejectionCode::MissingModality
        );

        // Request-level image modality + capability filter
        let mut req_img = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("implement".into())),
        );
        req_img.required_modalities = vec!["image".into()];
        req_img.required_capabilities = vec!["hard".into()];
        let err = resolve(&req_img, &cfg, &avail).unwrap_err();
        assert_eq!(err.code, "no_eligible_candidate");
        // codex-main has "hard" but lacks "image"; main/fast have "image" but lack "hard"
        assert_eq!(err.evaluations.len(), 3);
        assert!(err.evaluations[0]
            .rejections
            .iter()
            .any(|r| r.code == RejectionCode::MissingCapability));
        assert!(err.evaluations[1]
            .rejections
            .iter()
            .any(|r| r.code == RejectionCode::MissingModality));

        // Unknown role fails closed
        let missing_role = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("nonexistent".into())),
        );
        let err = resolve(&missing_role, &cfg, &avail).unwrap_err();
        assert_eq!(err.code, "role_not_found");
    }

    #[test]
    fn context_window_max_cost_and_max_price_fail_closed_on_unknowns() {
        let cfg = sample_config();
        let avail = RouteAvailability::default();

        // Unknown contextTokens cannot pass min_context_tokens
        let mut req_ctx = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ExplicitModel("unpriced".into()),
        );
        req_ctx.min_context_tokens = Some(100_000);
        let err = resolve(&req_ctx, &cfg, &avail).unwrap_err();
        assert_eq!(
            err.evaluations[0].rejections[0].code,
            RejectionCode::UnknownContextTokens
        );

        // Insufficient contextTokens rejected; stricter of role & request wins
        let mut req_large_ctx = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("critical-review".into())),
        );
        req_large_ctx.min_context_tokens = Some(500_000);
        let dec = resolve(&req_large_ctx, &cfg, &avail).unwrap();
        assert_eq!(dec.alias, "heavy");
        assert_eq!(
            dec.evaluations[0].rejections[0].code,
            RejectionCode::InsufficientContextTokens
        );
        assert_eq!(
            dec.evaluations[1].rejections[0].code,
            RejectionCode::InsufficientContextTokens
        );

        // maxCost: stricter of role (main) and request (low) -> only fast passes
        let mut req_low = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("implement".into())),
        );
        req_low.budget_max_cost = Some(CostTier::Low);
        let dec_low = resolve(&req_low, &cfg, &avail).unwrap();
        assert_eq!(dec_low.alias, "fast");
        assert_eq!(dec_low.evaluations[0].rejections[0].code, RejectionCode::ExceedsMaxCost);
        assert_eq!(dec_low.evaluations[1].rejections[0].code, RejectionCode::ExceedsMaxCost);

        // Unknown cost cannot pass when maxCost is active
        let mut req_unknown_cost = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ExplicitModel("unpriced-no-cost".into()),
        );
        req_unknown_cost.budget_max_cost = Some(CostTier::Main);
        let err = resolve(&req_unknown_cost, &cfg, &avail).unwrap_err();
        assert_eq!(err.evaluations[0].rejections[0].code, RejectionCode::ExceedsMaxCost);

        // maxPrice: heavy (10/40) exceeds both, main (2/10) exceeds output (8),
        // codex-main (1.5/6) passes, unpriced (None) fails UnknownPriceForMaxPrice
        let req_price = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("budget-capped".into())),
        );
        let dec_price = resolve(&req_price, &cfg, &avail).unwrap();
        assert_eq!(dec_price.alias, "codex-main");
        assert_eq!(
            dec_price.evaluations[0].rejections[0].code,
            RejectionCode::ExceedsMaxPrice
        );
        assert_eq!(
            dec_price.evaluations[1].rejections[0].code,
            RejectionCode::ExceedsMaxPrice
        );
        assert_eq!(dec_price.evaluations[2].outcome, CandidateOutcome::Selected);
        assert_eq!(
            dec_price.evaluations[3].rejections[0].code,
            RejectionCode::UnknownPriceForMaxPrice
        );
    }

    #[test]
    fn auto_escalate_authorization_and_high_cost_budget_guard() {
        let cfg = sample_config();
        let avail = RouteAvailability::default();

        struct Case<'a> {
            name: &'a str,
            alias: &'a str,
            budget: Option<CostTier>,
            want_ok: bool,
            want_code: Option<RejectionCode>,
        }
        let cases = [
            Case {
                name: "autoEscalate=false rejected",
                alias: "fast",
                budget: Some(CostTier::Main),
                want_ok: false,
                want_code: Some(RejectionCode::AutoEscalateNotAllowed),
            },
            Case {
                name: "autoEscalate=None rejected",
                alias: "heavy-no-flag",
                budget: Some(CostTier::High),
                want_ok: false,
                want_code: Some(RejectionCode::AutoEscalateNotAllowed),
            },
            Case {
                name: "autoEscalate=true + cost=main allowed without budget",
                alias: "main",
                budget: None,
                want_ok: true,
                want_code: None,
            },
            Case {
                name: "autoEscalate=true + cost=high WITHOUT explicit high budget rejected",
                alias: "heavy",
                budget: None,
                want_ok: false,
                want_code: Some(RejectionCode::HighCostEscalateRequiresBudget),
            },
            Case {
                name: "autoEscalate=true + cost=high WITH budget=main rejected",
                alias: "heavy",
                budget: Some(CostTier::Main),
                want_ok: false,
                want_code: Some(RejectionCode::ExceedsMaxCost),
            },
            Case {
                name: "autoEscalate=true + cost=high WITH explicit budget=high allowed",
                alias: "heavy",
                budget: Some(CostTier::High),
                want_ok: true,
                want_code: None,
            },
        ];

        for c in cases {
            let mut req = RouteRequest::new(
                RoutePurpose::ReworkEscalation,
                RouteTarget::ExplicitModel(c.alias.into()),
            );
            req.budget_max_cost = c.budget;
            let res = resolve(&req, &cfg, &avail);
            if c.want_ok {
                let dec = res.unwrap_or_else(|e| panic!("{}: unexpected err {e}", c.name));
                assert_eq!(dec.alias, c.alias, "{}", c.name);
            } else {
                let err = res.expect_err(c.name);
                if c.want_code != Some(RejectionCode::ExceedsMaxCost) {
                    assert_eq!(err.code, "auto_escalate_denied", "{}", c.name);
                }
                assert!(
                    err.evaluations[0]
                        .rejections
                        .iter()
                        .any(|r| Some(r.code) == c.want_code),
                    "{}: got {:?}",
                    c.name,
                    err.evaluations[0].rejections
                );
            }
        }

        // HighRiskReview with role.max_cost=High allows heavy, unless request.budget_max_cost=Main tightens it
        let mut req_hr = RouteRequest::new(
            RoutePurpose::HighRiskReview,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("critical-review".into())),
        );
        req_hr.exclude_aliases = vec!["main".into(), "codex-main".into()];
        let dec = resolve(&req_hr, &cfg, &avail).unwrap();
        assert_eq!(dec.alias, "heavy");

        req_hr.budget_max_cost = Some(CostTier::Main);
        let err = resolve(&req_hr, &cfg, &avail).unwrap_err();
        assert!(err.evaluations[2]
            .rejections
            .iter()
            .any(|r| r.code == RejectionCode::HighCostEscalateRequiresBudget));
    }

    #[test]
    fn exclude_aliases_prevents_noop_rework_escalation() {
        let cfg = sample_config();
        let avail = RouteAvailability::default();

        let mut req = RouteRequest::new(
            RoutePurpose::ReworkEscalation,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("critical-review".into())),
        );
        req.exclude_aliases = vec!["main".into()];
        let dec = resolve(&req, &cfg, &avail).unwrap();
        assert_eq!(dec.alias, "codex-main");
        assert_eq!(dec.evaluations[0].alias, "main");
        assert_eq!(dec.evaluations[0].rejections[0].code, RejectionCode::ExcludedAlias);
    }

    #[test]
    fn prefer_cheapest_ranks_by_reference_workload_and_rejects_unknown_price() {
        let cfg = sample_config();
        let avail = RouteAvailability::default();

        // main = $0.30, codex-main = $0.21, unpriced = None (rejected for cheapest)
        let req = RouteRequest::new(
            RoutePurpose::Review,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("cheapest-review".into())),
        );
        let dec = resolve(&req, &cfg, &avail).unwrap();
        assert_eq!(dec.alias, "codex-main");
        assert!((dec.estimated_cost_usd.unwrap() - 0.21).abs() < 1e-9);
        assert_eq!(dec.evaluations[0].outcome, CandidateOutcome::EligibleNotSelected);
        assert_eq!(dec.evaluations[1].outcome, CandidateOutcome::Selected);
        assert_eq!(dec.evaluations[2].outcome, CandidateOutcome::Rejected);
        assert_eq!(
            dec.evaluations[2].rejections[0].code,
            RejectionCode::UnknownPriceForCheapest
        );

        // All passing candidates lack price -> explicit unknown_price_for_cheapest error
        let req_all_unpriced = RouteRequest::new(
            RoutePurpose::Review,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("unpriced-cheapest".into())),
        );
        let err = resolve(&req_all_unpriced, &cfg, &avail).unwrap_err();
        assert_eq!(err.code, "unknown_price_for_cheapest");
        assert_eq!(err.evaluations.len(), 2);
        assert!(err
            .evaluations
            .iter()
            .all(|e| e.rejections[0].code == RejectionCode::UnknownPriceForCheapest));
    }

    #[test]
    fn runtime_availability_cooldown_quota_capacity_and_tier_windows() {
        let cfg = sample_config();

        // Cooldown + quota pool unavailable skip main and codex-main, pick fast
        let avail = RouteAvailability::default()
            .with_cooldown_alias("main", "429 冷却剩余 12m")
            .with_unavailable_quota_pool("openai", "weekly quota 0%");
        let req = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("implement".into())),
        );
        let dec = resolve(&req, &cfg, &avail).unwrap();
        assert_eq!(dec.alias, "fast");
        assert_eq!(dec.evaluations[0].rejections[0].code, RejectionCode::CooldownActive);
        assert_eq!(
            dec.evaluations[1].rejections[0].code,
            RejectionCode::QuotaPoolUnavailable
        );

        // Tier review: weekday 10:00 + active=2 with overflow=next -> falls through to codex-main
        let avail_full = RouteAvailability::default()
            .with_clock(RouteClock {
                weekday: 2,
                minute: 600,
            })
            .with_active_model("agy/gemini-4-neon", 2);
        let req_tier = RouteRequest::new(RoutePurpose::Review, RouteTarget::Tier("review".into()));
        let dec_tier = resolve(&req_tier, &cfg, &avail_full).unwrap();
        assert_eq!(dec_tier.alias, "codex-main");
        assert_eq!(dec_tier.evaluations[0].rejections[0].code, RejectionCode::CapacityFull);

        // Tier review: Sunday -> outside mon-fri schedule window
        let avail_sun = RouteAvailability::default().with_clock(RouteClock {
            weekday: 7,
            minute: 600,
        });
        let dec_sun = resolve(&req_tier, &cfg, &avail_sun).unwrap();
        assert_eq!(dec_sun.alias, "codex-main");
        assert_eq!(
            dec_sun.evaluations[0].rejections[0].code,
            RejectionCode::OutsideScheduleWindow
        );

        // Tier write: overflow=queue keeps main even when active >= maxActive
        let avail_queue = RouteAvailability::default().with_active_alias("main", 5);
        let req_write = RouteRequest::new(RoutePurpose::Launch, RouteTarget::Tier("write".into()));
        let dec_write = resolve(&req_write, &cfg, &avail_queue).unwrap();
        assert_eq!(dec_write.alias, "main");

        // Explicit non-queueable capacity block rejects main
        let avail_blocked =
            RouteAvailability::default().with_capacity_blocked_alias("main", "slot exhausted");
        let dec_blocked = resolve(&req_write, &cfg, &avail_blocked).unwrap();
        assert_eq!(dec_blocked.alias, "codex-main");
        assert_eq!(
            dec_blocked.evaluations[0].rejections[0].code,
            RejectionCode::CapacityFull
        );
    }

    #[test]
    fn candidate_override_evaluates_against_role_policy_and_digest_is_stable() {
        let cfg = sample_config();
        let avail = RouteAvailability::default();

        // Override critical-review with fast: fails require(review/reasoning) + minContextTokens(200k)
        let mut req = RouteRequest::new(
            RoutePurpose::Review,
            RouteTarget::Class("hard".into()),
        );
        req.candidate_override = Some("fast".into());
        let err = resolve(&req, &cfg, &avail).unwrap_err();
        assert_eq!(err.evaluations.len(), 1);
        assert_eq!(err.evaluations[0].alias, "fast");
        assert!(err.evaluations[0]
            .rejections
            .iter()
            .any(|r| r.code == RejectionCode::MissingCapability));
        assert!(err.evaluations[0]
            .rejections
            .iter()
            .any(|r| r.code == RejectionCode::InsufficientContextTokens));

        // Override critical-review with heavy: passes and estimates cost
        req.candidate_override = Some("heavy".into());
        let dec = resolve(&req, &cfg, &avail).unwrap();
        assert_eq!(dec.alias, "heavy");
        assert_eq!(dec.matched_role.as_deref(), Some("critical-review"));
        assert!(dec.matched_policy.contains("candidate_override:heavy"));
        assert!((dec.estimated_cost_usd.unwrap() - 1.40).abs() < 1e-9);

        // config_digest is deterministic regardless of JSON key order and changes on mutation
        let cfg_a = json!({"b": 1, "a": {"y": true, "x": [1, 2]}});
        let cfg_b = json!({"a": {"x": [1, 2], "y": true}, "b": 1});
        let cfg_c = json!({"a": {"x": [1, 3], "y": true}, "b": 1});
        let da = config_digest(&cfg_a);
        let db = config_digest(&cfg_b);
        let dc = config_digest(&cfg_c);
        assert!(da.starts_with("sha256:"));
        assert_eq!(da.len(), "sha256:".len() + 64);
        assert_eq!(da, db);
        assert_ne!(da, dc);
    }

    #[test]
    fn cheapest_tie_break_invalid_profile_and_thinking_precedence() {
        let mut cfg = sample_config();
        cfg["models"]["tie-a"] = json!({
            "model": "pi/model-a",
            "cost": "low",
            "price": { "input": 1.0, "output": 5.0 }
        });
        cfg["models"]["tie-b"] = json!({
            "model": "pi/model-b",
            "cost": "low",
            "price": { "input": 1.0, "output": 5.0 }
        });
        cfg["models"]["broken"] = json!({ "model": "missing-provider-slash" });
        cfg["roles"]["tie-role"] = json!({
            "candidates": ["broken", "tie-a", "tie-b"],
            "prefer": "cheapest"
        });

        let avail = RouteAvailability::default();
        let req = RouteRequest::new(
            RoutePurpose::Review,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("tie-role".into())),
        );
        let dec = resolve(&req, &cfg, &avail).unwrap();
        assert_eq!(dec.alias, "tie-a");
        assert_eq!(
            dec.evaluations[0].rejections[0].code,
            RejectionCode::InvalidModelProfile
        );
        assert_eq!(dec.evaluations[1].outcome, CandidateOutcome::Selected);
        assert_eq!(
            dec.evaluations[2].outcome,
            CandidateOutcome::EligibleNotSelected
        );
        // JSON projection includes pricingBasis & configDigest
        let dec_json = dec.to_value();
        assert_eq!(dec_json["pricingBasis"], PRICING_BASIS);
        assert_eq!(dec_json["configDigest"], dec.config_digest);

        // Thinking precedence: request > tier rule > class default > alias > top-level config
        let avail_wk = RouteAvailability::default().with_clock(RouteClock {
            weekday: 1,
            minute: 600,
        });
        let mut req_tier = RouteRequest::new(RoutePurpose::Review, RouteTarget::Tier("review".into()));
        assert_eq!(
            resolve(&req_tier, &cfg, &avail_wk).unwrap().thinking.as_deref(),
            Some("low") // from tier rule
        );
        req_tier.thinking = Some("xhigh".into());
        assert_eq!(
            resolve(&req_tier, &cfg, &avail_wk).unwrap().thinking.as_deref(),
            Some("xhigh") // request overrides tier rule
        );

        // HighRiskReview enforces auto_escalate even if require_auto_escalate field is manually false
        let mut manual_hr = RouteRequest::new(
            RoutePurpose::HighRiskReview,
            RouteTarget::ExplicitModel("fast".into()),
        );
        manual_hr.require_auto_escalate = false;
        let err = resolve(&manual_hr, &cfg, &avail).unwrap_err();
        assert_eq!(err.code, "auto_escalate_denied");
        assert_eq!(err.to_value()["code"], "auto_escalate_denied");

        // Unconfigured class / tier / invalid thinking fail closed
        let err_cls = resolve(
            &RouteRequest::new(RoutePurpose::Launch, RouteTarget::Class("unknown".into())),
            &cfg,
            &avail,
        )
        .unwrap_err();
        assert_eq!(err_cls.code, "class_not_configured");

        let err_tier = resolve(
            &RouteRequest::new(RoutePurpose::Launch, RouteTarget::Tier("unknown".into())),
            &cfg,
            &avail,
        )
        .unwrap_err();
        assert_eq!(err_tier.code, "tier_not_configured");

        let mut bad_think = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ExplicitModel("main".into()),
        );
        bad_think.thinking = Some("turbo".into());
        let err_think = resolve(&bad_think, &cfg, &avail).unwrap_err();
        assert_eq!(err_think.code, "invalid_thinking");
    }
}
