//! Unified pure-function model routing decision engine.
//!
//! Pure data in, deterministic decision out: zero hidden filesystem, environment,
//! or wall-clock IO. All runtime state (active counts, cooldowns, quota pool
//! health, capacity blocks, optional clock) is supplied explicitly via
//! [`AvailabilityView`] / [`RouteAvailability`].

use crate::agents::{self, BackendKind};
use crate::common::{self, Res};
use crate::models::{self, validate_thinking};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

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

/// Structured cooldown match returned by [`AvailabilityView::cooldown_for_candidate`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CooldownHit {
    pub reason: String,
    pub remaining_seconds: Option<i64>,
    pub until_epoch: Option<i64>,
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

    /// Scoped cooldown check taking backend, model ID, and explicit `quotaPool` into account.
    /// Defaults to delegating to [`Self::cooldown_reason`] for backward compatibility.
    fn cooldown_for_candidate(
        &self,
        alias: &str,
        _backend: &str,
        model_id: &str,
        _quota_pool: Option<&str>,
    ) -> Option<CooldownHit> {
        self.cooldown_reason(alias, model_id)
            .map(|reason| CooldownHit {
                reason,
                remaining_seconds: None,
                until_epoch: None,
            })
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
    pub scoped_cooldowns: Vec<crate::cooldown::ActiveCooldown>,
    pub active_accounts: BTreeMap<String, String>,
    pub active_pool_accounts: BTreeMap<(String, String), String>,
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

    pub fn with_scoped_cooldown(mut self, cooldown: crate::cooldown::ActiveCooldown) -> Self {
        self.scoped_cooldowns.push(cooldown);
        self
    }

    pub fn with_scoped_cooldowns(mut self, cooldowns: Vec<crate::cooldown::ActiveCooldown>) -> Self {
        self.scoped_cooldowns.extend(cooldowns);
        self
    }

    pub fn with_active_account(
        mut self,
        backend: impl Into<String>,
        account: impl Into<String>,
    ) -> Self {
        self.active_accounts
            .insert(backend.into().to_ascii_lowercase(), account.into());
        self
    }

    pub fn with_active_pool_account(
        mut self,
        backend: impl Into<String>,
        quota_pool: impl Into<String>,
        account: impl Into<String>,
    ) -> Self {
        self.active_pool_accounts.insert(
            (
                backend.into().to_ascii_lowercase(),
                quota_pool.into().trim().to_ascii_lowercase(),
            ),
            account.into(),
        );
        self
    }

    /// Populate active scoped cooldowns from `<state_dir>/model-cooldowns.json`, the global active
    /// `agy` account slot, and per-pool `agy` active accounts from `<state_dir>/agy-auto-switch.json`.
    pub fn with_live_cooldowns_in(mut self, state_dir: &Path) -> Self {
        let now = common::epoch() as i64;
        self.scoped_cooldowns = crate::cooldown::load_active_in(state_dir, now);
        if let Some(acct) = crate::agy_accounts::active_account_id() {
            self.active_accounts.insert("agy".to_string(), acct);
        }
        for (pool, acct) in crate::agy_accounts::load_pool_current_in(state_dir) {
            self.active_pool_accounts
                .insert(("agy".to_string(), pool.key().to_string()), acct);
        }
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

    fn cooldown_for_candidate(
        &self,
        alias: &str,
        backend: &str,
        model_id: &str,
        quota_pool: Option<&str>,
    ) -> Option<CooldownHit> {
        if let Some(reason) = self.cooldown_reason(alias, model_id) {
            return Some(CooldownHit {
                reason,
                remaining_seconds: None,
                until_epoch: None,
            });
        }
        let backend_norm = backend.trim().to_ascii_lowercase();
        let account = quota_pool
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .and_then(|pool| {
                let pool_lc = pool.to_ascii_lowercase();
                self.active_pool_accounts
                    .get(&(backend_norm.clone(), pool_lc))
                    .or_else(|| {
                        if backend_norm == crate::agy::BIN {
                            crate::agy_accounts::classify_quota_pool_name(pool).and_then(|qp| {
                                self.active_pool_accounts
                                    .get(&(backend_norm.clone(), qp.key().to_string()))
                            })
                        } else {
                            None
                        }
                    })
            })
            .or_else(|| self.active_accounts.get(&backend_norm))
            .map(String::as_str)
            .unwrap_or(crate::cooldown::DEFAULT_ACCOUNT);
        self.scoped_cooldowns
            .iter()
            .filter(|cd| cd.matches(&backend_norm, account, model_id, quota_pool))
            .max_by_key(|cd| cd.remaining_seconds)
            .map(|cd| CooldownHit {
                reason: cd.format_reason(),
                remaining_seconds: Some(cd.remaining_seconds),
                until_epoch: Some(cd.entry.until_epoch),
            })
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
    pub cooldown_remaining_seconds: Option<i64>,
    pub cooldown_until_epoch: Option<i64>,
}

impl CandidateEvaluation {
    pub fn to_value(&self) -> Value {
        let mut obj = json!({
            "alias": self.alias,
            "modelId": self.model_id,
            "backend": self.backend,
            "cost": self.cost.map(|c| c.as_str()),
            "estimatedCostUsd": self.estimated_cost_usd,
            "outcome": self.outcome.as_str(),
            "reason": self.reason,
            "rejections": self.rejections.iter().map(CandidateRejection::to_value).collect::<Vec<_>>(),
        });
        if let Some(rem) = self.cooldown_remaining_seconds {
            obj["cooldownRemainingSeconds"] = json!(rem);
        }
        if let Some(until) = self.cooldown_until_epoch {
            obj["cooldownUntilEpoch"] = json!(until);
        }
        obj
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

    /// Compact summary recorded into `meta.json["routeDecision"]` for downstream ledgers (M8).
    pub fn summary_value(&self) -> Value {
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
        })
    }
}

/// Fail-closed error returned when no candidate satisfies all routing rules.
#[derive(Debug, Clone, PartialEq)]
pub struct NoEligibleModel {
    pub code: String,
    pub summary: String,
    pub evaluations: Vec<CandidateEvaluation>,
    pub earliest_recovery_seconds: Option<i64>,
    pub earliest_recovery_epoch: Option<i64>,
}

impl NoEligibleModel {
    fn new(
        code: impl Into<String>,
        summary: impl Into<String>,
        evaluations: Vec<CandidateEvaluation>,
    ) -> Self {
        Self {
            code: code.into(),
            summary: summary.into(),
            evaluations,
            earliest_recovery_seconds: None,
            earliest_recovery_epoch: None,
        }
    }

    pub fn to_value(&self) -> Value {
        let mut obj = json!({
            "code": self.code,
            "summary": self.summary,
            "evaluations": self.evaluations.iter().map(CandidateEvaluation::to_value).collect::<Vec<_>>(),
        });
        if let Some(secs) = self.earliest_recovery_seconds {
            obj["earliestRecoverySeconds"] = json!(secs);
        }
        if let Some(ep) = self.earliest_recovery_epoch {
            obj["earliestRecoveryEpoch"] = json!(ep);
        }
        obj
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
            return Err(NoEligibleModel::new(
                "invalid_thinking",
                format!("无效的 thinking 参数：{err}"),
                Vec::new(),
            ));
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
        let (earliest_recovery_seconds, earliest_recovery_epoch) =
            earliest_cooldown_recovery(&evaluations);
        let summary = format_failure_summary(
            &policy.matched_policy,
            &evaluations,
            earliest_recovery_seconds,
        );
        return Err(NoEligibleModel {
            code,
            summary,
            evaluations,
            earliest_recovery_seconds,
            earliest_recovery_epoch,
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
                return Err(NoEligibleModel::new(
                    "unknown_price_for_cheapest",
                    summary,
                    evaluations,
                ));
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
                return Err(NoEligibleModel::new(
                    "class_not_configured",
                    format!("未配置 classModels.{class_name}"),
                    Vec::new(),
                ));
            };
            let parsed_ref =
                ModelOrRoleRef::from_value(val, &format!("classModels.{class_name}")).map_err(
                    |err| {
                        NoEligibleModel::new(
                            "invalid_class_policy",
                            format!("classModels.{class_name} 配置非法：{err}"),
                            Vec::new(),
                        )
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
                    return Err(NoEligibleModel::new(
                        "tier_not_configured",
                        format!("未配置档位 tiers.{tier_name}"),
                        Vec::new(),
                    ));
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
        Ok(None) => Err(NoEligibleModel::new(
            "role_not_found",
            format!("未找到角色 '{role_name}'（roles.{role_name} 未定义）"),
            Vec::new(),
        )),
        Err(err) => Err(NoEligibleModel::new(
            "invalid_role_spec",
            format!("角色 '{role_name}' 定义非法：{err}"),
            Vec::new(),
        )),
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
                    cooldown_remaining_seconds: None,
                    cooldown_until_epoch: None,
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
                    cooldown_remaining_seconds: None,
                    cooldown_until_epoch: None,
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
                    cooldown_remaining_seconds: None,
                    cooldown_until_epoch: None,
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

    let mut cooldown_remaining_seconds = None;
    let mut cooldown_until_epoch = None;
    if let Some(hit) = availability.cooldown_for_candidate(
        &profile.alias,
        &backend,
        &profile.model,
        profile.quota_pool.as_deref(),
    ) {
        cooldown_remaining_seconds = hit.remaining_seconds;
        cooldown_until_epoch = hit.until_epoch;
        rejections.push(CandidateRejection {
            code: RejectionCode::CooldownActive,
            detail: format!("冷却中：{}", hit.reason),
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
        cooldown_remaining_seconds,
        cooldown_until_epoch,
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
        validate_thinking(level).map_err(|err| {
            NoEligibleModel::new(
                "invalid_thinking",
                format!("无效的 thinking 配置：{err}"),
                Vec::new(),
            )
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
    if !evaluations.is_empty()
        && evaluations.iter().all(|e| {
            !e.rejections.is_empty()
                && e.rejections
                    .iter()
                    .all(|r| r.code == RejectionCode::CooldownActive)
        })
    {
        return "all_candidates_in_cooldown".to_string();
    }
    if evaluations.len() == 1
        && evaluations[0].rejections.len() == 1
        && evaluations[0].rejections[0].code == RejectionCode::BackendMismatch
    {
        return "backend_mismatch".to_string();
    }
    "no_eligible_candidate".to_string()
}

/// Compute the earliest recovery time across candidates whose only blocker is active cooldown.
fn earliest_cooldown_recovery(evaluations: &[CandidateEvaluation]) -> (Option<i64>, Option<i64>) {
    let mut best: Option<(i64, Option<i64>)> = None;
    for eval in evaluations {
        let cooldown_only = !eval.rejections.is_empty()
            && eval
                .rejections
                .iter()
                .all(|r| r.code == RejectionCode::CooldownActive);
        if !cooldown_only {
            continue;
        }
        if let Some(rem) = eval.cooldown_remaining_seconds {
            match best {
                None => best = Some((rem, eval.cooldown_until_epoch)),
                Some((cur_rem, _)) if rem < cur_rem => {
                    best = Some((rem, eval.cooldown_until_epoch))
                }
                _ => {}
            }
        }
    }
    match best {
        Some((rem, ep)) => (Some(rem), ep),
        None => (None, None),
    }
}

fn format_failure_summary(
    policy: &str,
    evaluations: &[CandidateEvaluation],
    earliest_recovery_seconds: Option<i64>,
) -> String {
    if evaluations.is_empty() {
        return format!("策略 '{policy}' 无可用候选模型");
    }
    let details = evaluations
        .iter()
        .map(|e| format!("{}: {}", e.alias, e.reason))
        .collect::<Vec<_>>()
        .join(" | ");
    if let Some(secs) = earliest_recovery_seconds {
        return format!(
            "策略 '{policy}' 无合格候选，最早恢复剩余 {secs}s（共 {} 个候选全部被拒：{details}）",
            evaluations.len()
        );
    }
    format!(
        "策略 '{policy}' 无合格候选（共 {} 个候选全部被拒：{details}）",
        evaluations.len()
    )
}

/// Apply `DELEGATE_{SCOUT|REVIEW|WRITE}_MODEL` (or `RWAY_*`) overrides onto a cloned config
/// so both `launch` and `route explain` evaluate the exact same effective policy.
pub fn effective_config(config: &Value) -> Value {
    let mut eff = config.clone();
    for tier in models::TIERS {
        let env_val = common::setting(&format!("{}_MODEL", tier.to_uppercase()), "");
        if !env_val.is_empty() {
            if !eff["tiers"].is_object() {
                eff["tiers"] = json!({});
            }
            eff["tiers"][tier] = json!(env_val);
        }
    }
    eff
}

/// Build a [`RouteAvailability`] snapshot from an already-collected list of active model IDs
/// and a single pre-fetched clock (avoids duplicate `meta.json` reads and clock skew under lock).
pub fn availability_from_models(
    active_models: &[String],
    clock: agents::Clock,
) -> RouteAvailability {
    let mut avail = RouteAvailability::default().with_clock(clock.into());
    for model in active_models {
        if !model.is_empty() {
            *avail.active_by_model.entry(model.clone()).or_insert(0) += 1;
        }
    }
    avail
}

/// Build a pure-data [`RouteAvailability`] snapshot from live active runs, the local clock,
/// and active model cooldowns persisted under `state_dir`.
pub fn live_availability_in(state_dir: &Path, active_runs: &[PathBuf]) -> RouteAvailability {
    let active_models: Vec<String> = active_runs
        .iter()
        .map(|run| common::s(&common::json(run.join("meta.json")), "model").to_string())
        .collect();
    availability_from_models(&active_models, agents::local_clock())
        .with_live_cooldowns_in(state_dir)
}

/// Build a pure-data [`RouteAvailability`] snapshot from live active runs, the local clock,
/// and active model cooldowns persisted under the default state directory.
pub fn live_availability(active_runs: &[PathBuf]) -> RouteAvailability {
    live_availability_in(&common::state_dir(), active_runs)
}

/// Format a [`NoEligibleModel`] failure into a structured, human-readable Chinese error message
/// listing every candidate's rejection code and detail (fail-closed, zero silent fallback).
pub fn format_no_eligible_error(err: &NoEligibleModel) -> String {
    let mut lines = vec![format!("路由选型失败 [{}]：{}", err.code, err.summary)];
    if !err.evaluations.is_empty() {
        lines.push("候选淘汰明细：".to_string());
        for eval in &err.evaluations {
            if eval.rejections.is_empty() {
                lines.push(format!(
                    "  - {} [{}]：{}",
                    eval.alias,
                    eval.outcome.as_str(),
                    eval.reason
                ));
            } else {
                let codes = eval
                    .rejections
                    .iter()
                    .map(|r| format!("[{}] {}", r.code.as_str(), r.detail))
                    .collect::<Vec<_>>()
                    .join("；");
                lines.push(format!("  - {} [rejected]：{codes}", eval.alias));
            }
        }
    }
    lines.join("\n")
}

#[derive(Debug, Clone, Default)]
struct ExplainArgs {
    class: Option<String>,
    tier: Option<String>,
    model: Option<String>,
    role: Option<String>,
    purpose: Option<String>,
    thinking: Option<String>,
    image: bool,
    candidate: Option<String>,
    state_dir: Option<PathBuf>,
    json: bool,
}

fn parse_purpose(raw: &str) -> Res<RoutePurpose> {
    match raw {
        "launch" => Ok(RoutePurpose::Launch),
        "review" => Ok(RoutePurpose::Review),
        "high-risk-review" | "high_risk_review" => Ok(RoutePurpose::HighRiskReview),
        "rework" | "rework-escalation" | "rework_escalation" => Ok(RoutePurpose::ReworkEscalation),
        _ => Err(format!(
            "invalid --purpose {raw:?}: use launch|review|high-risk-review|rework"
        )),
    }
}

fn parse_explain_args(args: &[String]) -> Res<ExplainArgs> {
    let mut out = ExplainArgs::default();
    let mut i = 0;
    while i < args.len() {
        let flag = args[i].as_str();
        let next_val = |idx: &mut usize, name: &str| -> Res<String> {
            *idx += 1;
            args.get(*idx)
                .cloned()
                .ok_or_else(|| format!("{name} requires a value"))
        };
        match flag {
            "--class" => {
                let v = next_val(&mut i, "--class")?;
                crate::fit::validate_class(&v)?;
                out.class = Some(v);
            }
            "--tier" => {
                let v = next_val(&mut i, "--tier")?;
                if !models::TIERS.contains(&v.as_str()) {
                    return Err(format!(
                        "invalid --tier {v:?}: use {}",
                        models::TIERS.join("|")
                    ));
                }
                out.tier = Some(v);
            }
            "--model" => {
                let v = next_val(&mut i, "--model")?;
                models::validate_model(&v)?;
                out.model = Some(v);
            }
            "--role" => {
                let v = next_val(&mut i, "--role")?;
                models::validate_role_name(&v)?;
                out.role = Some(v);
            }
            "--purpose" => {
                let v = next_val(&mut i, "--purpose")?;
                parse_purpose(&v)?;
                out.purpose = Some(v);
            }
            "--thinking" => {
                let v = next_val(&mut i, "--thinking")?;
                validate_thinking(&v)?;
                out.thinking = Some(v);
            }
            "--candidate" => {
                let v = next_val(&mut i, "--candidate")?;
                models::validate_model(&v)?;
                out.candidate = Some(v);
            }
            "--state-dir" => {
                let v = next_val(&mut i, "--state-dir")?;
                if v.trim().is_empty() {
                    return Err("--state-dir requires a non-empty path".into());
                }
                out.state_dir = Some(PathBuf::from(v));
            }
            "--image" => out.image = true,
            "--json" => out.json = true,
            _ => {
                return Err(common::unrecognized_arg(
                    flag,
                    &[
                        "--class",
                        "--tier",
                        "--model",
                        "--role",
                        "--purpose",
                        "--thinking",
                        "--image",
                        "--candidate",
                        "--state-dir",
                        "--json",
                    ],
                    "route explain",
                ));
            }
        }
        i += 1;
    }
    if out.role.is_some() && (out.model.is_some() || out.class.is_some() || out.tier.is_some()) {
        return Err("--role cannot be combined with --model, --class, or --tier".into());
    }
    Ok(out)
}

fn build_explain_request(args: &ExplainArgs, config: &Value) -> Res<RouteRequest> {
    let purpose = match args.purpose.as_deref() {
        Some(raw) => parse_purpose(raw)?,
        None => RoutePurpose::Launch,
    };
    let env_thinking = common::setting("THINKING", "");
    let explicit_thinking = (!env_thinking.is_empty())
        .then_some(env_thinking.as_str())
        .or(args.thinking.as_deref());

    let (target, thinking) = if let Some(model) = &args.model {
        let th = explicit_thinking
            .or_else(|| args.class.as_deref().and_then(crate::fit::default_thinking))
            .map(str::to_string);
        (RouteTarget::ExplicitModel(model.clone()), th)
    } else if let Some(role) = &args.role {
        (
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role(role.clone())),
            explicit_thinking.map(str::to_string),
        )
    } else if let Some(class) = &args.class {
        let has_class_policy = config
            .get("classModels")
            .and_then(Value::as_object)
            .is_some_and(|m| m.contains_key(class));
        if has_class_policy || args.tier.is_none() {
            // Let `route::resolve()` apply `class_default_thinking` after `explicit_thinking`
            // (identical to `launch.rs`: DELEGATE_THINKING > --thinking > --class default > alias > config).
            (
                RouteTarget::Class(class.clone()),
                explicit_thinking.map(str::to_string),
            )
        } else {
            let tier = args.tier.clone().unwrap_or_else(|| "write".to_string());
            let th = explicit_thinking
                .or_else(|| crate::fit::default_thinking(class))
                .map(str::to_string);
            (RouteTarget::Tier(tier), th)
        }
    } else if let Some(tier) = &args.tier {
        (
            RouteTarget::Tier(tier.clone()),
            explicit_thinking.map(str::to_string),
        )
    } else {
        let default_tier = match purpose {
            RoutePurpose::Review | RoutePurpose::HighRiskReview => "review",
            RoutePurpose::Launch | RoutePurpose::ReworkEscalation => "write",
        };
        (
            RouteTarget::Tier(default_tier.to_string()),
            explicit_thinking.map(str::to_string),
        )
    };

    let mut req = RouteRequest::new(purpose, target);
    req.thinking = thinking;
    if args.image {
        req.required_modalities.push("image".to_string());
    }
    Ok(req)
}

fn format_cost_usd(usd: Option<f64>) -> String {
    match usd {
        Some(v) => format!("${v:.4}"),
        None => "unknown".to_string(),
    }
}

fn format_cost_with_basis(usd: Option<f64>) -> String {
    match usd {
        Some(v) => format!("${v:.4}（基准：{PRICING_BASIS}）"),
        None => format!("unknown（未声明 price；基准：{PRICING_BASIS}）"),
    }
}

fn format_eval_line(eval: &CandidateEvaluation) -> String {
    let meta = match (&eval.model_id, &eval.backend) {
        (Some(mid), Some(be)) => {
            format!(" ({mid}, {be}, {})", format_cost_usd(eval.estimated_cost_usd))
        }
        _ => String::new(),
    };
    let detail = if eval.rejections.is_empty() {
        eval.reason.clone()
    } else {
        eval.rejections
            .iter()
            .map(|r| format!("[{}] {}", r.code.as_str(), r.detail))
            .collect::<Vec<_>>()
            .join("；")
    };
    format!("  [{:<21}] {}{} — {}", eval.outcome.as_str(), eval.alias, meta, detail)
}

fn build_explain_json(
    req: &RouteRequest,
    digest: &str,
    production: &Result<RouteDecision, NoEligibleModel>,
    candidate: Option<(&str, &Result<RouteDecision, NoEligibleModel>)>,
) -> Value {
    let mut root = match production {
        Ok(dec) => {
            let mut v = dec.to_value();
            v["ok"] = json!(true);
            v["purpose"] = json!(req.purpose.as_str());
            v
        }
        Err(err) => json!({
            "ok": false,
            "purpose": req.purpose.as_str(),
            "pricingBasis": PRICING_BASIS,
            "configDigest": digest,
            "error": err.to_value(),
            "evaluations": err.evaluations.iter().map(CandidateEvaluation::to_value).collect::<Vec<_>>(),
        }),
    };

    if let Some((cand_name, cand_res)) = candidate {
        let prod_obj = match production {
            Ok(dec) => json!({
                "eligible": true,
                "decision": dec.to_value(),
                "error": Value::Null,
            }),
            Err(err) => json!({
                "eligible": false,
                "decision": Value::Null,
                "error": err.to_value(),
            }),
        };
        let cand_obj = match cand_res {
            Ok(dec) => json!({
                "requested": cand_name,
                "eligible": true,
                "decision": dec.to_value(),
                "error": Value::Null,
                "evaluations": dec.evaluations.iter().map(CandidateEvaluation::to_value).collect::<Vec<_>>(),
            }),
            Err(err) => json!({
                "requested": cand_name,
                "eligible": false,
                "decision": Value::Null,
                "error": err.to_value(),
                "evaluations": err.evaluations.iter().map(CandidateEvaluation::to_value).collect::<Vec<_>>(),
            }),
        };
        let prod_cost = production.as_ref().ok().and_then(|d| d.estimated_cost_usd);
        let cand_cost = cand_res
            .as_ref()
            .ok()
            .and_then(|d| d.estimated_cost_usd)
            .or_else(|| {
                cand_res
                    .as_ref()
                    .err()
                    .and_then(|e| e.evaluations.first())
                    .and_then(|ev| ev.estimated_cost_usd)
            });
        let cost_delta = match (prod_cost, cand_cost) {
            (Some(p), Some(c)) => Some(((c - p) * 1_000_000.0).round() / 1_000_000.0),
            _ => None,
        };
        let cost_ratio = match (prod_cost, cand_cost) {
            (Some(p), Some(c)) if p > 0.0 => Some(((c / p) * 10_000.0).round() / 10_000.0),
            _ => None,
        };
        let cand_alias = cand_res
            .as_ref()
            .ok()
            .map(|d| d.alias.as_str())
            .or_else(|| {
                cand_res
                    .as_ref()
                    .err()
                    .and_then(|e| e.evaluations.first())
                    .map(|ev| ev.alias.as_str())
            })
            .unwrap_or(cand_name);

        root["production"] = prod_obj;
        root["candidate"] = cand_obj;
        root["comparison"] = json!({
            "productionAlias": production.as_ref().ok().map(|d| d.alias.as_str()),
            "candidateAlias": cand_alias,
            "candidateEligible": cand_res.is_ok(),
            "productionEstimatedCostUsd": prod_cost,
            "candidateEstimatedCostUsd": cand_cost,
            "costDeltaUsd": cost_delta,
            "costRatio": cost_ratio,
            "pricingBasis": PRICING_BASIS,
        });
    }
    root
}

fn render_explain_text(
    req: &RouteRequest,
    digest: &str,
    production: &Result<RouteDecision, NoEligibleModel>,
    candidate: Option<(&str, &Result<RouteDecision, NoEligibleModel>)>,
) -> String {
    let mut lines = Vec::new();
    match production {
        Ok(dec) => {
            lines.push(format!("路由决策（purpose={}）", req.purpose.as_str()));
            lines.push(format!(
                "  选中模型：  {} → {} [{}]",
                dec.alias, dec.model_id, dec.backend
            ));
            lines.push(format!(
                "  Thinking：  {}",
                dec.thinking.as_deref().unwrap_or("后端默认")
            ));
            let policy_line = match &dec.matched_role {
                Some(role) => format!("{}（角色：{role}）", dec.matched_policy),
                None => dec.matched_policy.clone(),
            };
            lines.push(format!("  命中策略：  {policy_line}"));
            lines.push(format!(
                "  参考估价：  {}",
                format_cost_with_basis(dec.estimated_cost_usd)
            ));
            lines.push(format!("  配置摘要：  {}", dec.config_digest));
            if !dec.evaluations.is_empty() {
                lines.push(String::new());
                lines.push("候选审计：".to_string());
                for eval in &dec.evaluations {
                    lines.push(format_eval_line(eval));
                }
            }
        }
        Err(err) => {
            lines.push(format!("路由决策失败（purpose={}）", req.purpose.as_str()));
            lines.push(format!("  错误代码：  {}", err.code));
            lines.push(format!("  失败原因：  {}", err.summary));
            if let Some(secs) = err.earliest_recovery_seconds {
                lines.push(format!("  最早恢复：  约 {secs}s 后"));
            }
            lines.push(format!("  参考基准：  {PRICING_BASIS}"));
            lines.push(format!("  配置摘要：  {digest}"));
            if !err.evaluations.is_empty() {
                lines.push(String::new());
                lines.push("候选审计：".to_string());
                for eval in &err.evaluations {
                    lines.push(format_eval_line(eval));
                }
            }
        }
    }

    if let Some((cand_name, cand_res)) = candidate {
        lines.push(String::new());
        lines.push(format!("候选对比（--candidate {cand_name}）："));
        let prod_status = if production.is_ok() {
            "eligible"
        } else {
            "rejected"
        };
        let cand_status = if cand_res.is_ok() {
            "eligible"
        } else {
            "rejected"
        };
        let prod_model = match production {
            Ok(d) => format!("{} ({})", d.alias, d.model_id),
            Err(e) => format!("无（{}）", e.code),
        };
        let cand_model = match cand_res {
            Ok(d) => format!("{} ({})", d.alias, d.model_id),
            Err(e) => match e.evaluations.first() {
                Some(ev) => match &ev.model_id {
                    Some(mid) => format!("{} ({mid})", ev.alias),
                    None => ev.alias.clone(),
                },
                None => cand_name.to_string(),
            },
        };
        let prod_backend = production
            .as_ref()
            .ok()
            .map(|d| d.backend.as_str())
            .unwrap_or("-");
        let cand_backend = cand_res
            .as_ref()
            .ok()
            .map(|d| d.backend.as_str())
            .or_else(|| {
                cand_res
                    .as_ref()
                    .err()
                    .and_then(|e| e.evaluations.first())
                    .and_then(|ev| ev.backend.as_deref())
            })
            .unwrap_or("-");
        let prod_cost = production.as_ref().ok().and_then(|d| d.estimated_cost_usd);
        let cand_cost = cand_res
            .as_ref()
            .ok()
            .and_then(|d| d.estimated_cost_usd)
            .or_else(|| {
                cand_res
                    .as_ref()
                    .err()
                    .and_then(|e| e.evaluations.first())
                    .and_then(|ev| ev.estimated_cost_usd)
            });
        let cost_cmp = match (prod_cost, cand_cost) {
            (Some(p), Some(c)) => {
                let delta = c - p;
                let sign = if delta >= 0.0 { "+" } else { "-" };
                if p > 0.0 {
                    format!(
                        "{}（差额 {sign}${:.4}，{:.2}x；基准：{PRICING_BASIS}）",
                        format_cost_usd(Some(c)),
                        delta.abs(),
                        c / p
                    )
                } else {
                    format!(
                        "{}（差额 {sign}${:.4}；基准：{PRICING_BASIS}）",
                        format_cost_usd(Some(c)),
                        delta.abs()
                    )
                }
            }
            _ => format_cost_with_basis(cand_cost),
        };
        lines.push(format!(
            "  资格：      生产={prod_status}  |  候选={cand_status}"
        ));
        lines.push(format!(
            "  模型：      生产={prod_model}  |  候选={cand_model}"
        ));
        lines.push(format!(
            "  后端：      生产={prod_backend}  |  候选={cand_backend}"
        ));
        lines.push(format!(
            "  参考估价：  生产={}  |  候选={cost_cmp}",
            format_cost_usd(prod_cost)
        ));
        match cand_res {
            Ok(dec) => {
                lines.push(format!(
                    "  候选详情：  通过全部约束（thinking={}，策略={}）",
                    dec.thinking.as_deref().unwrap_or("后端默认"),
                    dec.matched_policy
                ));
            }
            Err(err) => {
                if let Some(ev) = err.evaluations.first() {
                    lines.push(format!("  候选详情：  {}", format_eval_line(ev).trim()));
                } else {
                    lines.push(format!("  候选详情：  [{}] {}", err.code, err.summary));
                }
            }
        }
    }

    lines.join("\n")
}

/// CLI entrypoint for `rway route ...`.
pub fn command(args: &[String]) -> Res<i32> {
    let Some(sub) = args.first().map(String::as_str) else {
        crate::help::print(Some("route"));
        return Ok(0);
    };
    if matches!(sub, "-h" | "--help" | "help") {
        crate::help::print(Some("route"));
        return Ok(0);
    }
    match sub {
        "explain" => {}
        "promote" => return crate::route_ops::cmd_promote(&args[1..]),
        "rollback" => return crate::route_ops::cmd_rollback(&args[1..]),
        _ => {
            return Err(format!(
                "unknown route subcommand {sub:?}: expected `explain`, `promote`, or `rollback`"
            ));
        }
    }
    let rest = &args[1..];
    if rest.iter().any(|a| a == "-h" || a == "--help") {
        crate::help::print(Some("route"));
        return Ok(0);
    }
    let parsed = parse_explain_args(rest)?;
    let cwd = std::env::current_dir().unwrap_or_default();
    let repo = common::git_top_fast(&cwd);
    let loaded = crate::config::load(repo.as_deref())?;
    let eff_cfg = effective_config(&loaded.value);
    let slots = parsed.state_dir.clone().unwrap_or_else(common::state_dir);
    let active_runs = crate::launch::active_machine_readonly(&slots);
    let avail = live_availability_in(&slots, &active_runs);
    let req = build_explain_request(&parsed, &eff_cfg)?;
    let digest = config_digest(&eff_cfg);
    let production = resolve(&req, &eff_cfg, &avail);
    let candidate_res = parsed.candidate.as_deref().map(|cand_alias| {
        let mut cand_req = req.clone();
        cand_req.candidate_override = Some(cand_alias.to_string());
        (cand_alias, resolve(&cand_req, &eff_cfg, &avail))
    });

    if parsed.json || crate::output::json_enabled() {
        let cand_ref = candidate_res.as_ref().map(|(name, res)| (*name, res));
        let payload = build_explain_json(&req, &digest, &production, cand_ref);
        println!(
            "{}",
            serde_json::to_string_pretty(&payload).unwrap_or_else(|_| payload.to_string())
        );
    } else {
        let cand_ref = candidate_res.as_ref().map(|(name, res)| (*name, res));
        println!("{}", render_explain_text(&req, &digest, &production, cand_ref));
    }

    if candidate_res.is_some() || production.is_ok() {
        Ok(0)
    } else {
        Ok(1)
    }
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

    #[test]
    fn explain_args_json_text_and_candidate_comparison() {
        let cfg = sample_config();
        let avail = RouteAvailability::default();
        let digest = config_digest(&cfg);

        // Parse & reject conflicting --role + --class
        let err = parse_explain_args(&[
            "--role".into(),
            "implement".into(),
            "--class".into(),
            "hard".into(),
        ])
        .unwrap_err();
        assert!(err.contains("--role cannot be combined"), "{err}");

        // Valid explain for --class hard --purpose review --candidate fast
        let args = parse_explain_args(&[
            "--class".into(),
            "hard".into(),
            "--purpose".into(),
            "review".into(),
            "--candidate".into(),
            "fast".into(),
            "--json".into(),
        ])
        .unwrap();
        let req = build_explain_request(&args, &cfg).unwrap();
        let prod = resolve(&req, &cfg, &avail);
        assert!(prod.is_ok());
        let mut cand_req = req.clone();
        cand_req.candidate_override = Some("fast".into());
        let cand = resolve(&cand_req, &cfg, &avail);
        assert!(cand.is_err());

        let payload = build_explain_json(&req, &digest, &prod, Some(("fast", &cand)));
        assert_eq!(payload["ok"], true);
        assert_eq!(payload["purpose"], "review");
        assert_eq!(payload["pricingBasis"], PRICING_BASIS);
        assert_eq!(payload["configDigest"], digest);
        assert_eq!(payload["production"]["eligible"], true);
        assert_eq!(payload["candidate"]["requested"], "fast");
        assert_eq!(payload["candidate"]["eligible"], false);
        assert_eq!(payload["comparison"]["candidateEligible"], false);
        assert!(payload["comparison"]["productionEstimatedCostUsd"].is_f64());
        assert!(payload["comparison"]["candidateEstimatedCostUsd"].is_f64());
        assert!(payload["comparison"]["costDeltaUsd"].is_f64());

        let text = render_explain_text(&req, &digest, &prod, Some(("fast", &cand)));
        assert!(text.contains("路由决策"), "{text}");
        assert!(text.contains("候选审计"), "{text}");
        assert!(text.contains("候选对比（--candidate fast）"), "{text}");
        assert!(text.contains(PRICING_BASIS), "{text}");
        assert!(text.contains("missing_capability"), "{text}");

        // Eligible candidate comparison (heavy vs production)
        let mut heavy_req = req.clone();
        heavy_req.candidate_override = Some("heavy".into());
        let heavy = resolve(&heavy_req, &cfg, &avail);
        assert!(heavy.is_ok());
        let payload_heavy = build_explain_json(&req, &digest, &prod, Some(("heavy", &heavy)));
        assert_eq!(payload_heavy["candidate"]["eligible"], true);
        assert_eq!(payload_heavy["comparison"]["candidateAlias"], "heavy");
        assert!(payload_heavy["comparison"]["costRatio"].is_f64());

        // Structured fail-closed error formatter lists candidate codes and details
        let formatted = format_no_eligible_error(cand.as_ref().unwrap_err());
        assert!(formatted.contains("路由选型失败"), "{formatted}");
        assert!(formatted.contains("missing_capability"), "{formatted}");
        assert!(formatted.contains("insufficient_context_tokens"), "{formatted}");
    }

    #[test]
    fn scoped_cooldown_skips_cooled_candidate_and_fails_closed_when_all_cooled() {
        let mut cfg = sample_config();
        cfg["models"]["codex-a"] = json!({
            "model": "codex/gpt-6.3-astra",
            "cost": "main",
            "capabilities": ["code", "deep"],
            "modalities": ["text"],
            "contextTokens": 200000
        });
        cfg["models"]["codex-b"] = json!({
            "model": "codex/gpt-5.3-codex",
            "cost": "main",
            "capabilities": ["code", "deep"],
            "modalities": ["text"],
            "contextTokens": 200000
        });
        cfg["models"]["agy-mystery"] = json!({
            "model": "agy/mystery-v1",
            "cost": "main",
            "capabilities": ["code", "deep"],
            "modalities": ["text"],
            "contextTokens": 200000
        });
        cfg["roles"]["codex-pair"] = json!({
            "candidates": ["codex-a", "codex-b"],
            "require": ["deep"],
            "prefer": "ordered"
        });
        cfg["roles"]["agy-pool-mix"] = json!({
            "candidates": ["main", "agy-mystery"],
            "require": ["code"],
            "prefer": "ordered"
        });

        let state_dir = std::env::temp_dir().join(format!(
            "rway-route-cooldown-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).unwrap();
        let now = 1_765_000_000;

        // 1. Cool down codex-a for 90s -> role switches automatically to codex-b
        crate::cooldown::record_rate_limit_in(
            &state_dir,
            "codex",
            None,
            "codex/gpt-6.3-astra",
            None,
            "HTTP 429 Too Many Requests\nRetry-After: 90",
            now,
        )
        .unwrap();

        let avail = RouteAvailability::default()
            .with_scoped_cooldowns(crate::cooldown::load_active_in(&state_dir, now));
        let req = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("codex-pair".into())),
        );
        let dec = resolve(&req, &cfg, &avail).unwrap();
        assert_eq!(dec.alias, "codex-b");
        assert_eq!(dec.evaluations[0].alias, "codex-a");
        assert_eq!(dec.evaluations[0].outcome, CandidateOutcome::Rejected);
        assert_eq!(
            dec.evaluations[0].rejections[0].code,
            RejectionCode::CooldownActive
        );
        assert_eq!(dec.evaluations[0].cooldown_remaining_seconds, Some(90));
        assert!(dec.evaluations[0].rejections[0].detail.contains("90s"));

        // 2. Also cool down codex-b for 45s -> fail-closed with earliest recovery 45s
        crate::cooldown::record_rate_limit_in(
            &state_dir,
            "codex",
            None,
            "codex/gpt-5.3-codex",
            None,
            "HTTP 429 Too Many Requests\nRetry-After: 45",
            now,
        )
        .unwrap();
        let avail_all = RouteAvailability::default()
            .with_scoped_cooldowns(crate::cooldown::load_active_in(&state_dir, now));
        let err = resolve(&req, &cfg, &avail_all).unwrap_err();
        assert_eq!(err.code, "all_candidates_in_cooldown");
        assert_eq!(err.earliest_recovery_seconds, Some(45));
        assert_eq!(err.earliest_recovery_epoch, Some(now + 45));
        assert!(err.summary.contains("45s"), "{}", err.summary);
        let err_json = err.to_value();
        assert_eq!(err_json["earliestRecoverySeconds"], 45);

        // 3. After 45s, codex-b recovers while codex-a is still cooling (45s left)
        let avail_mid = RouteAvailability::default()
            .with_scoped_cooldowns(crate::cooldown::load_active_in(&state_dir, now + 45));
        let dec_mid = resolve(&req, &cfg, &avail_mid).unwrap();
        assert_eq!(dec_mid.alias, "codex-b");

        // 4. After 90s, codex-a recovers and is selected first again
        let avail_done = RouteAvailability::default()
            .with_scoped_cooldowns(crate::cooldown::load_active_in(&state_dir, now + 90));
        let dec_done = resolve(&req, &cfg, &avail_done).unwrap();
        assert_eq!(dec_done.alias, "codex-a");

        // 5. Cross-account and unknown-pool isolation for `agy`:
        //    Cool down (agy, acct-a, pool:gemini) -> blocks `main` (quotaPool=gemini) on acct-a,
        //    switches to `agy-mystery` (no quotaPool — never guessed into gemini pool!),
        //    and does NOT block `main` on acct-b.
        crate::cooldown::record_rate_limit_in(
            &state_dir,
            "agy",
            Some("acct-a"),
            "agy/gemini-4-neon",
            Some("gemini"),
            "429 RESOURCE_EXHAUSTED Retry-After: 180",
            now,
        )
        .unwrap();
        let agy_req = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("agy-pool-mix".into())),
        );
        let avail_a = RouteAvailability::default()
            .with_scoped_cooldowns(crate::cooldown::load_active_in(&state_dir, now))
            .with_active_account("agy", "acct-a");
        let dec_a = resolve(&agy_req, &cfg, &avail_a).unwrap();
        assert_eq!(dec_a.alias, "agy-mystery");
        assert_eq!(
            dec_a.evaluations[0].rejections[0].code,
            RejectionCode::CooldownActive
        );

        let avail_b = RouteAvailability::default()
            .with_scoped_cooldowns(crate::cooldown::load_active_in(&state_dir, now))
            .with_active_account("agy", "acct-b");
        let dec_b = resolve(&agy_req, &cfg, &avail_b).unwrap();
        assert_eq!(dec_b.alias, "main");

        let _ = std::fs::remove_dir_all(&state_dir);
    }

    #[test]
    fn agy_pool_current_overrides_global_active_account_for_cooldown_matching() {
        let mut cfg = sample_config();
        cfg["models"]["agy-claude"] = json!({
            "model": "agy/claude-sonnet",
            "cost": "main",
            "capabilities": ["code"],
            "modalities": ["text"],
            "contextTokens": 200000,
            "quotaPool": "claude_gpt"
        });
        cfg["models"]["agy-mystery"] = json!({
            "model": "agy/mystery-v1",
            "cost": "main",
            "capabilities": ["code"],
            "modalities": ["text"],
            "contextTokens": 200000
        });
        cfg["roles"]["agy-multi"] = json!({
            "candidates": ["main", "agy-claude", "agy-mystery"],
            "require": ["code"],
            "prefer": "ordered"
        });

        let state_dir = std::env::temp_dir().join(format!(
            "rway-route-pool-current-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&state_dir);
        std::fs::create_dir_all(&state_dir).unwrap();

        // Persist `agy-auto-switch.json` where `gemini` runs on `acct-b`, while `claude_gpt`
        // (and global active fallback) runs on `acct-a`.
        common::write_json(
            state_dir.join("agy-auto-switch.json"),
            &json!({
                "schemaVersion": 1,
                "poolCurrent": {
                    "gemini": "acct-b",
                    "claude_gpt": "acct-a"
                }
            }),
        )
        .unwrap();

        let now = common::epoch() as i64;

        // Case 1: Cooldown on `(agy, acct-b, pool:gemini)` MUST block `main` (poolCurrent=acct-b)
        // even when global active account is `acct-a`, and route to `agy-claude` (acct-a).
        crate::cooldown::record_rate_limit_in(
            &state_dir,
            "agy",
            Some("acct-b"),
            "agy/gemini-4-neon",
            Some("gemini"),
            "429 RESOURCE_EXHAUSTED Retry-After: 180",
            now,
        )
        .unwrap();

        let avail = live_availability_in(&state_dir, &[]).with_active_account("agy", "acct-a");
        let req = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ModelOrRole(ModelOrRoleRef::Role("agy-multi".into())),
        );
        let dec = resolve(&req, &cfg, &avail).unwrap();
        assert_eq!(dec.alias, "agy-claude");
        assert_eq!(dec.evaluations[0].alias, "main");
        assert_eq!(
            dec.evaluations[0].rejections[0].code,
            RejectionCode::CooldownActive
        );

        // Case 2: Clear cooldowns and cool down `(agy, acct-a, pool:gemini)` instead.
        // Because `poolCurrent.gemini` is `acct-b`, `main` MUST remain healthy and be selected!
        let _ = std::fs::remove_file(crate::cooldown::cooldowns_path(&state_dir));
        crate::cooldown::record_rate_limit_in(
            &state_dir,
            "agy",
            Some("acct-a"),
            "agy/gemini-4-neon",
            Some("gemini"),
            "429 RESOURCE_EXHAUSTED Retry-After: 180",
            now,
        )
        .unwrap();

        let avail2 = live_availability_in(&state_dir, &[]).with_active_account("agy", "acct-a");
        let dec2 = resolve(&req, &cfg, &avail2).unwrap();
        assert_eq!(dec2.alias, "main");

        // Case 3: Unknown-pool model (`agy-mystery`) still falls back to global active (`acct-a`)
        // and never guesses `gemini` pool.
        crate::cooldown::record_rate_limit_in(
            &state_dir,
            "agy",
            Some("acct-a"),
            "agy/mystery-v1",
            None,
            "HTTP 429 Too Many Requests Retry-After: 90",
            now,
        )
        .unwrap();
        let avail3 = live_availability_in(&state_dir, &[]).with_active_account("agy", "acct-a");
        let mystery_req = RouteRequest::new(
            RoutePurpose::Launch,
            RouteTarget::ExplicitModel("agy-mystery".into()),
        );
        let err3 = resolve(&mystery_req, &cfg, &avail3).unwrap_err();
        assert_eq!(err3.code, "all_candidates_in_cooldown");

        let _ = std::fs::remove_dir_all(&state_dir);
    }
}
