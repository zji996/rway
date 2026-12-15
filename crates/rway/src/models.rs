//! Independent purpose, model identity and thinking selection.
use crate::agents::{self, Clock};
use crate::common::*;
use serde_json::{json, Value};

pub const TIERS: [&str; 3] = ["scout", "review", "write"];
pub const THINKING: [&str; 6] = ["off", "minimal", "low", "medium", "high", "xhigh"];
pub const COSTS: [&str; 3] = ["low", "main", "high"];
pub const MODALITIES: [&str; 2] = ["text", "image"];
pub const ROLE_PREFERS: [&str; 2] = ["ordered", "cheapest"];
pub const MODEL_ALIAS_FIELDS: [&str; 9] = [
    "model",
    "thinking",
    "cost",
    "capabilities",
    "modalities",
    "contextTokens",
    "price",
    "autoEscalate",
    "quotaPool",
];
pub const ROLE_FIELDS: [&str; 7] = [
    "candidates",
    "require",
    "modalities",
    "minContextTokens",
    "maxCost",
    "maxPrice",
    "prefer",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum CostTier {
    Low,
    Main,
    High,
}

#[allow(dead_code)]
impl CostTier {
    pub fn parse(cost: &str) -> Res<Self> {
        match cost {
            "low" => Ok(Self::Low),
            "main" => Ok(Self::Main),
            "high" => Ok(Self::High),
            _ => Err(format!("invalid cost {cost}: use {}", COSTS.join("|"))),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Main => "main",
            Self::High => "high",
        }
    }

    pub fn rank(&self) -> usize {
        match self {
            Self::Low => 0,
            Self::Main => 1,
            Self::High => 2,
        }
    }
}

/// Linear token pricing in USD per 1M tokens. Orthogonal to `cost` (`low|main|high`).
#[derive(Debug, Clone, PartialEq)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    pub cached_input: Option<f64>,
    pub as_of: Option<String>,
}

impl ModelPrice {
    pub fn validate(&self, field: &str) -> Res<()> {
        if !self.input.is_finite() || self.input < 0.0 {
            return Err(format!("{field}.input must be a finite non-negative number"));
        }
        if !self.output.is_finite() || self.output < 0.0 {
            return Err(format!("{field}.output must be a finite non-negative number"));
        }
        if let Some(cached) = self.cached_input {
            if !cached.is_finite() || cached < 0.0 {
                return Err(format!(
                    "{field}.cachedInput must be a finite non-negative number"
                ));
            }
        }
        if let Some(as_of) = &self.as_of {
            if as_of.trim().is_empty() || as_of.contains(['\0', '\n', '\r']) {
                return Err(format!("{field}.asOf must be a non-empty string"));
            }
        }
        Ok(())
    }

    pub fn from_value(value: &Value, field: &str) -> Res<Self> {
        let map = value.as_object().ok_or_else(|| {
            format!("{field} must be an object {{input, output, cachedInput?, asOf?}}")
        })?;
        for k in map.keys() {
            if !["input", "output", "cachedInput", "asOf"].contains(&k.as_str()) {
                return Err(format!("{field}: unknown field '{k}'"));
            }
        }
        let parse_rate = |key: &str| -> Res<f64> {
            let v = map
                .get(key)
                .ok_or_else(|| format!("{field}.{key} is required"))?;
            let n = v
                .as_f64()
                .ok_or_else(|| format!("{field}.{key} must be a finite non-negative number"))?;
            if !n.is_finite() || n < 0.0 {
                return Err(format!(
                    "{field}.{key} must be a finite non-negative number"
                ));
            }
            Ok(n)
        };
        let input = parse_rate("input")?;
        let output = parse_rate("output")?;
        let cached_input = if let Some(v) = map.get("cachedInput") {
            let n = v.as_f64().ok_or_else(|| {
                format!("{field}.cachedInput must be a finite non-negative number")
            })?;
            if !n.is_finite() || n < 0.0 {
                return Err(format!(
                    "{field}.cachedInput must be a finite non-negative number"
                ));
            }
            Some(n)
        } else {
            None
        };
        let as_of = if let Some(v) = map.get("asOf") {
            let s = v
                .as_str()
                .ok_or_else(|| format!("{field}.asOf must be a non-empty string"))?;
            if s.trim().is_empty() || s.contains(['\0', '\n', '\r']) {
                return Err(format!("{field}.asOf must be a non-empty string"));
            }
            Some(s.to_string())
        } else {
            None
        };
        let price = Self {
            input,
            output,
            cached_input,
            as_of,
        };
        price.validate(field)?;
        Ok(price)
    }

    pub fn to_value(&self) -> Value {
        let mut obj = serde_json::Map::new();
        obj.insert("input".into(), json!(self.input));
        obj.insert("output".into(), json!(self.output));
        if let Some(cached) = self.cached_input {
            obj.insert("cachedInput".into(), json!(cached));
        }
        if let Some(ref as_of) = self.as_of {
            obj.insert("asOf".into(), json!(as_of));
        }
        Value::Object(obj)
    }
}

/// Parsed model registry entry (`models.<alias>`).
#[derive(Debug, Clone, PartialEq)]
pub struct ModelProfile {
    pub alias: String,
    pub model: String,
    pub thinking: Option<String>,
    pub cost: Option<CostTier>,
    pub capabilities: Vec<String>,
    pub modalities: Vec<String>,
    pub context_tokens: Option<u64>,
    pub price: Option<ModelPrice>,
    pub auto_escalate: Option<bool>,
    pub quota_pool: Option<String>,
}

#[allow(dead_code)]
impl ModelProfile {
    pub fn from_value(alias: &str, value: &Value) -> Res<Self> {
        if let Some(id) = value.as_str() {
            validate_model(id)?;
            if !id.contains('/') {
                return Err(format!("models.{alias}: expected provider/id"));
            }
            return Ok(Self {
                alias: alias.to_string(),
                model: id.to_string(),
                thinking: None,
                cost: None,
                capabilities: Vec::new(),
                modalities: vec!["text".to_string()],
                context_tokens: None,
                price: None,
                auto_escalate: None,
                quota_pool: None,
            });
        }
        let Some(map) = value.as_object() else {
            return Err("models aliases must map to provider/id strings or {model, thinking?, cost?, capabilities?, modalities?, contextTokens?, price?, autoEscalate?, quotaPool?}".into());
        };
        for k in map.keys() {
            if !MODEL_ALIAS_FIELDS.contains(&k.as_str()) {
                return Err(format!("models.{alias}: unknown alias field '{k}'"));
            }
        }
        let id = map
            .get("model")
            .and_then(Value::as_str)
            .ok_or("models aliases must map to provider/id strings or {model, thinking?, cost?, capabilities?, modalities?, contextTokens?, price?, autoEscalate?, quotaPool?}")?;
        validate_model(id)?;
        if !id.contains('/') {
            return Err(format!("models.{alias}: expected provider/id"));
        }
        let thinking = if let Some(level) = map.get("thinking") {
            let s = level.as_str().ok_or("alias thinking must be a string")?;
            validate_thinking(s)?;
            Some(s.to_string())
        } else {
            None
        };
        let cost = if let Some(cost_val) = map.get("cost") {
            let cost_str = cost_val.as_str().ok_or_else(|| {
                format!("models.{alias}.cost must be a string ({})", COSTS.join("|"))
            })?;
            Some(CostTier::parse(cost_str).map_err(|e| format!("models.{alias}.cost: {e}"))?)
        } else {
            None
        };
        let capabilities = if let Some(caps) = map.get("capabilities") {
            parse_capabilities(caps, &format!("models.{alias}.capabilities"))?
        } else {
            Vec::new()
        };
        let modalities = if let Some(mods) = map.get("modalities") {
            parse_modalities(mods, &format!("models.{alias}.modalities"), true)?
        } else {
            vec!["text".to_string()]
        };
        let context_tokens = if let Some(ctx) = map.get("contextTokens") {
            Some(parse_positive_tokens(
                ctx,
                &format!("models.{alias}.contextTokens"),
            )?)
        } else {
            None
        };
        let price = if let Some(p) = map.get("price") {
            Some(ModelPrice::from_value(p, &format!("models.{alias}.price"))?)
        } else {
            None
        };
        let auto_escalate = if let Some(ae) = map.get("autoEscalate") {
            Some(
                ae.as_bool()
                    .ok_or_else(|| format!("models.{alias}.autoEscalate must be a boolean"))?,
            )
        } else {
            None
        };
        let quota_pool = if let Some(qp) = map.get("quotaPool") {
            let s = qp
                .as_str()
                .ok_or_else(|| format!("models.{alias}.quotaPool must be a non-empty string"))?;
            if s.trim().is_empty() || s.contains(['\0', '\n', '\r']) {
                return Err(format!(
                    "models.{alias}.quotaPool must be a non-empty string"
                ));
            }
            Some(s.to_string())
        } else {
            None
        };
        Ok(Self {
            alias: alias.to_string(),
            model: id.to_string(),
            thinking,
            cost,
            capabilities,
            modalities,
            context_tokens,
            price,
            auto_escalate,
            quota_pool,
        })
    }

    pub fn has_capability(&self, cap: &str) -> bool {
        self.capabilities.iter().any(|c| c == cap)
    }

    pub fn supports_modality(&self, modality: &str) -> bool {
        self.modalities.iter().any(|m| m == modality)
    }

    pub fn allows_auto_escalate(&self) -> bool {
        self.auto_escalate.unwrap_or(false)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct RoleMaxPrice {
    pub input: Option<f64>,
    pub output: Option<f64>,
}

impl RoleMaxPrice {
    pub fn validate(&self, field: &str) -> Res<()> {
        if self.input.is_none() && self.output.is_none() {
            return Err(format!(
                "{field} must specify at least one of input or output"
            ));
        }
        if let Some(v) = self.input {
            if !v.is_finite() || v < 0.0 {
                return Err(format!(
                    "{field}.input must be a finite non-negative number"
                ));
            }
        }
        if let Some(v) = self.output {
            if !v.is_finite() || v < 0.0 {
                return Err(format!(
                    "{field}.output must be a finite non-negative number"
                ));
            }
        }
        Ok(())
    }

    pub fn from_value(value: &Value, field: &str) -> Res<Self> {
        let map = value
            .as_object()
            .ok_or_else(|| format!("{field} must be an object {{input?, output?}}"))?;
        for k in map.keys() {
            if !["input", "output"].contains(&k.as_str()) {
                return Err(format!("{field}: unknown field '{k}'"));
            }
        }
        let parse_opt = |key: &str| -> Res<Option<f64>> {
            let Some(v) = map.get(key) else {
                return Ok(None);
            };
            let n = v
                .as_f64()
                .ok_or_else(|| format!("{field}.{key} must be a finite non-negative number"))?;
            if !n.is_finite() || n < 0.0 {
                return Err(format!(
                    "{field}.{key} must be a finite non-negative number"
                ));
            }
            Ok(Some(n))
        };
        let spec = Self {
            input: parse_opt("input")?,
            output: parse_opt("output")?,
        };
        spec.validate(field)?;
        Ok(spec)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum RolePrefer {
    #[default]
    Ordered,
    Cheapest,
}

#[allow(dead_code)]
impl RolePrefer {
    pub fn parse(s: &str) -> Res<Self> {
        match s {
            "ordered" => Ok(Self::Ordered),
            "cheapest" => Ok(Self::Cheapest),
            _ => Err(format!(
                "invalid prefer {s:?}: use {}",
                ROLE_PREFERS.join("|")
            )),
        }
    }

    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Ordered => "ordered",
            Self::Cheapest => "cheapest",
        }
    }
}

/// Declarative role specification (`roles.<role_name>`).
#[derive(Debug, Clone, PartialEq)]
pub struct RoleSpec {
    pub name: String,
    pub candidates: Vec<String>,
    pub require: Vec<String>,
    pub modalities: Vec<String>,
    pub min_context_tokens: Option<u64>,
    pub max_cost: Option<CostTier>,
    pub max_price: Option<RoleMaxPrice>,
    pub prefer: RolePrefer,
}

impl RoleSpec {
    pub fn from_value(name: &str, value: &Value) -> Res<Self> {
        validate_role_name(name)?;
        let map = value.as_object().ok_or_else(|| {
            format!("roles.{name} must be an object with required non-empty candidates")
        })?;
        for k in map.keys() {
            if !ROLE_FIELDS.contains(&k.as_str()) {
                return Err(format!("roles.{name}: unknown field '{k}'"));
            }
        }
        let raw_candidates = map
            .get("candidates")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                format!("roles.{name}.candidates must be a non-empty array of model aliases")
            })?;
        if raw_candidates.is_empty() {
            return Err(format!(
                "roles.{name}.candidates must be a non-empty array of model aliases"
            ));
        }
        let mut candidates = Vec::new();
        for (i, item) in raw_candidates.iter().enumerate() {
            let alias = item.as_str().ok_or_else(|| {
                format!("roles.{name}.candidates[{i}] must be a model alias string")
            })?;
            if alias.is_empty() || alias.contains(['/', ':', ' ', '\0', '\n', '\r']) {
                return Err(format!(
                    "roles.{name}.candidates[{i}]: invalid model alias {alias:?}"
                ));
            }
            if !candidates.iter().any(|existing| existing == alias) {
                candidates.push(alias.to_string());
            }
        }
        let require = if let Some(req) = map.get("require") {
            parse_capabilities(req, &format!("roles.{name}.require"))?
        } else {
            Vec::new()
        };
        let modalities = if let Some(mods) = map.get("modalities") {
            parse_modalities(mods, &format!("roles.{name}.modalities"), false)?
        } else {
            Vec::new()
        };
        let min_context_tokens = if let Some(ctx) = map.get("minContextTokens") {
            Some(parse_positive_tokens(
                ctx,
                &format!("roles.{name}.minContextTokens"),
            )?)
        } else {
            None
        };
        let max_cost = if let Some(cost_val) = map.get("maxCost") {
            let cost_str = cost_val.as_str().ok_or_else(|| {
                format!(
                    "roles.{name}.maxCost must be a string ({})",
                    COSTS.join("|")
                )
            })?;
            Some(CostTier::parse(cost_str).map_err(|e| format!("roles.{name}.maxCost: {e}"))?)
        } else {
            None
        };
        let max_price = if let Some(mp) = map.get("maxPrice") {
            Some(RoleMaxPrice::from_value(
                mp,
                &format!("roles.{name}.maxPrice"),
            )?)
        } else {
            None
        };
        let prefer = if let Some(p) = map.get("prefer") {
            let p_str = p.as_str().ok_or_else(|| {
                format!(
                    "roles.{name}.prefer must be a string ({})",
                    ROLE_PREFERS.join("|")
                )
            })?;
            RolePrefer::parse(p_str).map_err(|e| format!("roles.{name}.prefer: {e}"))?
        } else {
            RolePrefer::Ordered
        };
        Ok(Self {
            name: name.to_string(),
            candidates,
            require,
            modalities,
            min_context_tokens,
            max_cost,
            max_price,
            prefer,
        })
    }
}

/// Unified reference used by policy entries (`classModels.*`, `review.highRiskModel`, `review.reworkModel`):
/// either a direct model alias/id string (`"builder"`) or an explicit role object (`{"role": "implement"}`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelOrRoleRef {
    Alias(String),
    Role(String),
}

#[allow(dead_code)]
impl ModelOrRoleRef {
    pub fn from_value(value: &Value, field: &str) -> Res<Self> {
        if let Some(s) = value.as_str() {
            validate_model(s).map_err(|e| format!("{field}: {e}"))?;
            return Ok(Self::Alias(s.to_string()));
        }
        if let Some(map) = value.as_object() {
            if map.len() != 1 || !map.contains_key("role") {
                return Err(format!(
                    "{field}: role reference must be a single-key object {{\"role\": \"<name>\"}}"
                ));
            }
            let role = map
                .get("role")
                .and_then(Value::as_str)
                .ok_or_else(|| format!("{field}.role must be a non-empty string"))?;
            validate_role_name(role).map_err(|e| format!("{field}.role: {e}"))?;
            return Ok(Self::Role(role.to_string()));
        }
        Err(format!(
            "{field} must be a model alias string or {{\"role\": \"<name>\"}}"
        ))
    }

    pub fn to_value(&self) -> Value {
        match self {
            Self::Alias(s) => json!(s),
            Self::Role(r) => json!({ "role": r }),
        }
    }

    pub fn alias_name(&self) -> Option<&str> {
        match self {
            Self::Alias(s) => Some(s.as_str()),
            Self::Role(_) => None,
        }
    }

    pub fn role_name(&self) -> Option<&str> {
        match self {
            Self::Role(r) => Some(r.as_str()),
            Self::Alias(_) => None,
        }
    }

    /// Safe M1 transition helper: returns the alias directly, or the first candidate alias
    /// from `config["roles"][role]["candidates"]`. Full role resolution lands in M2/M3/M4.
    pub fn resolve_first_candidate_alias<'a>(&'a self, config: &'a Value) -> Option<&'a str> {
        match self {
            Self::Alias(s) => (!s.is_empty()).then_some(s.as_str()),
            Self::Role(role) => config
                .get("roles")
                .and_then(|r| r.get(role))
                .and_then(|spec| spec.get("candidates"))
                .and_then(Value::as_array)
                .and_then(|arr| arr.first())
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty()),
        }
    }
}

/// Safe M1 transition helper on raw JSON config fields (`classModels.*`, `review.highRiskModel`, etc.).
pub fn resolve_ref_first_alias<'a>(value: &'a Value, config: &'a Value) -> Option<&'a str> {
    if let Some(s) = value.as_str() {
        return (!s.is_empty()).then_some(s);
    }
    let role = value
        .as_object()
        .filter(|m| m.len() == 1)
        .and_then(|m| m.get("role"))
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())?;
    config
        .get("roles")
        .and_then(|r| r.get(role))
        .and_then(|spec| spec.get("candidates"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.first())
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
}

pub fn validate_modality(modality: &str) -> Res<()> {
    if MODALITIES.contains(&modality) {
        Ok(())
    } else {
        Err(format!(
            "invalid modality {modality:?}: use {}",
            MODALITIES.join("|")
        ))
    }
}

pub fn validate_role_name(name: &str) -> Res<()> {
    if name.is_empty()
        || name.contains(['/', ':', '\0'])
        || name.chars().any(|c| c.is_whitespace() || c.is_control())
    {
        return Err(format!("invalid role name {name:?}"));
    }
    Ok(())
}

pub fn validate_capability_tag(tag: &str, field: &str) -> Res<()> {
    if tag.is_empty() || tag.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(format!(
            "{field}: capability tag must be a non-empty short token without whitespace"
        ));
    }
    Ok(())
}

pub fn parse_capabilities(value: &Value, field: &str) -> Res<Vec<String>> {
    let arr = value
        .as_array()
        .ok_or_else(|| format!("{field} must be an array of non-empty capability strings"))?;
    let mut out = Vec::new();
    for item in arr {
        let tag = item
            .as_str()
            .ok_or_else(|| format!("{field} must contain only non-empty strings"))?;
        validate_capability_tag(tag, field)?;
        if !out.iter().any(|existing| existing == tag) {
            out.push(tag.to_string());
        }
    }
    Ok(out)
}

pub fn parse_modalities(value: &Value, field: &str, require_non_empty: bool) -> Res<Vec<String>> {
    let arr = value.as_array().ok_or_else(|| {
        format!(
            "{field} must be an array of modalities ({})",
            MODALITIES.join("|")
        )
    })?;
    if require_non_empty && arr.is_empty() {
        return Err(format!(
            "{field} must be a non-empty array of modalities ({})",
            MODALITIES.join("|")
        ));
    }
    let mut out = Vec::new();
    for item in arr {
        let m = item.as_str().ok_or_else(|| {
            format!(
                "{field} must contain only modality strings ({})",
                MODALITIES.join("|")
            )
        })?;
        validate_modality(m).map_err(|e| format!("{field}: {e}"))?;
        if !out.iter().any(|existing| existing == m) {
            out.push(m.to_string());
        }
    }
    Ok(out)
}

pub fn parse_positive_tokens(value: &Value, field: &str) -> Res<u64> {
    value
        .as_u64()
        .filter(|&n| n > 0)
        .ok_or_else(|| format!("{field} must be a positive integer (> 0)"))
}

#[allow(dead_code)]
pub fn model_profile(alias: &str, config: &Value) -> Res<Option<ModelProfile>> {
    let Some(val) = config
        .get("models")
        .and_then(Value::as_object)
        .and_then(|m| m.get(alias))
    else {
        return Ok(None);
    };
    ModelProfile::from_value(alias, val).map(Some)
}

/// Capture the active `models.<alias>.price` snapshot from `config` at dispatch/review time.
pub fn price_snapshot_for_alias(alias: &str, config: &Value) -> Option<ModelPrice> {
    let trimmed = alias.trim();
    if trimmed.is_empty() {
        return None;
    }
    let normalized = selected_alias(trimmed, config);
    model_profile(normalized, config)
        .ok()
        .flatten()
        .and_then(|p| p.price)
}

#[allow(dead_code)]
pub fn model_profiles(config: &Value) -> Res<std::collections::BTreeMap<String, ModelProfile>> {
    let mut out = std::collections::BTreeMap::new();
    if let Some(map) = config.get("models").and_then(Value::as_object) {
        for (alias, val) in map {
            out.insert(alias.clone(), ModelProfile::from_value(alias, val)?);
        }
    }
    Ok(out)
}

#[allow(dead_code)]
pub fn role_spec(name: &str, config: &Value) -> Res<Option<RoleSpec>> {
    let Some(val) = config
        .get("roles")
        .and_then(Value::as_object)
        .and_then(|m| m.get(name))
    else {
        return Ok(None);
    };
    RoleSpec::from_value(name, val).map(Some)
}

#[allow(dead_code)]
pub fn role_specs(config: &Value) -> Res<std::collections::BTreeMap<String, RoleSpec>> {
    let mut out = std::collections::BTreeMap::new();
    if let Some(map) = config.get("roles").and_then(Value::as_object) {
        for (name, val) in map {
            out.insert(name.clone(), RoleSpec::from_value(name, val)?);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct PiModel {
    pub name: String,
    pub context: String,
    pub thinking: bool,
    pub images: bool,
}

pub fn parse_pi_models(table: &str) -> Vec<PiModel> {
    table
        .lines()
        .skip_while(|l| !l.trim_start().starts_with("provider"))
        .skip(1)
        .filter_map(|line| {
            let c: Vec<_> = line.split_whitespace().collect();
            (c.len() >= 6 && ["yes", "no"].contains(&c[5])).then(|| PiModel {
                name: format!("{}/{}", c[0], c[1]),
                context: c[2].into(),
                thinking: c[4] == "yes",
                images: c[5] == "yes",
            })
        })
        .collect()
}

pub fn validate_model(model: &str) -> Res<()> {
    if model
        .rsplit_once(':')
        .is_some_and(|(_, suffix)| THINKING.contains(&suffix) || suffix == "max")
    {
        return Err(format!("{model}: model names cannot contain :thinking; use the thinking field (CLI: --thinking)"));
    }
    if model.is_empty() || model.contains(['\0', ' ', '\n']) {
        return Err("model must be a non-empty alias or provider/id".into());
    }
    if let Some((provider, id)) = model.split_once('/') {
        if provider.trim().is_empty() || id.trim().is_empty() {
            return Err(format!("{model}: model must have non-empty provider/id"));
        }
    }
    Ok(())
}
pub fn validate_thinking(level: &str) -> Res<()> {
    if THINKING.contains(&level) {
        Ok(())
    } else {
        Err(format!(
            "invalid thinking {level}: use {}",
            THINKING.join("|")
        ))
    }
}

#[allow(dead_code)]
pub fn validate_cost(cost: &str) -> Res<()> {
    CostTier::parse(cost).map(|_| ())
}

pub fn cost_rank(cost: &str) -> Option<usize> {
    COSTS.iter().position(|&c| c == cost)
}

/// The configured alias table is the whole selectable universe. Pi contributes
/// validation and capability metadata only, never unregistered candidates.
pub fn alias_model(value: &Value) -> Option<&str> {
    value.as_str().or_else(|| value["model"].as_str())
}

pub fn alias_cost(value: &Value) -> Option<&str> {
    value
        .as_object()
        .and_then(|m| m.get("cost"))
        .and_then(Value::as_str)
}

pub fn model_cost<'a>(alias_or_model: &str, config: &'a Value) -> Option<&'a str> {
    let alias = selected_alias(alias_or_model, config);
    config["models"].get(alias).and_then(alias_cost)
}

/// Parse `<backend>/<alias>` display syntax (e.g. `agy/builder`, `codex/advisor`, or `pi/scout`).
/// Matches ONLY when `<backend>` is `agy`, `codex`, or `pi` AND `<alias>` exists in `config["models"]`.
/// Enforces strict backend consistency; conflicts return `Some(Err(...))` without silent fallback.
fn parse_backend_alias<'a>(
    input: &str,
    config: &'a Value,
) -> Option<Res<(&'a str, &'a str)>> {
    let (backend_raw, alias_raw) = input.split_once('/')?;
    let backend = backend_raw.to_ascii_lowercase();
    let requested = crate::agents::BackendKind::from_agent(&backend)?;
    let aliases = config["models"].as_object()?;
    let (alias_name, val) = aliases
        .get_key_value(alias_raw)
        .or_else(|| {
            aliases
                .iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(alias_raw))
        })?;
    let id = alias_model(val)?;
    let actual = crate::agents::BackendKind::from_model(id);
    if requested != actual {
        return Some(Err(format!(
            "--model {input}: backend mismatch ('{}' requested, but alias '{alias_name}' maps to {} model '{id}')",
            requested.bin(),
            actual.bin(),
        )));
    }
    Some(Ok((alias_name.as_str(), id)))
}

/// Normalize `<backend>/<alias>` display syntax (e.g. `agy/builder` -> `builder`)
/// for storing in `meta["modelName"]`, while preserving explicit `provider/id` inputs.
pub fn normalize_model_name<'a>(input: &'a str, config: &'a Value) -> &'a str {
    if config["models"]
        .as_object()
        .is_some_and(|aliases| aliases.values().any(|v| alias_model(v) == Some(input)))
    {
        return input;
    }
    if let Some(Ok((alias, _))) = parse_backend_alias(input, config) {
        return alias;
    }
    input
}

/// Preserve exact aliases (including distinct defaults for the same model),
/// otherwise map the resolved identity back to a registered alias.
pub fn selected_alias<'a>(input: &'a str, config: &'a Value) -> &'a str {
    let Some(aliases) = config["models"].as_object() else {
        return input;
    };
    if aliases.contains_key(input) {
        return input;
    }
    if let Some((name, _)) = aliases
        .iter()
        .find(|(name, _)| name.eq_ignore_ascii_case(input))
    {
        return name;
    }
    if let Some((name, _)) = aliases
        .iter()
        .find(|(_, v)| alias_model(v) == Some(input))
    {
        return name;
    }
    if let Some(Ok((name, _))) = parse_backend_alias(input, config) {
        return name;
    }
    let Ok(id) = resolve_model(input, config, &[]) else {
        return input;
    };
    aliases
        .iter()
        .find(|(_, v)| alias_model(v) == Some(id.as_str()))
        .map_or(input, |(name, _)| name)
}

pub fn resolve_model(input: &str, config: &Value, listed: &[PiModel]) -> Res<String> {
    validate_model(input)?;
    let aliases = config["models"].as_object();
    if let Some(id) = aliases.and_then(|a| a.get(input)).and_then(alias_model) {
        return check_full(id, listed);
    }
    let entries = aliases
        .into_iter()
        .flatten()
        .filter_map(|(name, id)| alias_model(id).map(|id| (name.as_str(), id)))
        .collect::<Vec<_>>();
    if entries.iter().any(|(_, id)| *id == input) {
        return check_full(input, listed);
    }
    if let Some(res) = parse_backend_alias(input, config) {
        let (_, id) = res?;
        return check_full(id, listed);
    }
    let needle = input.to_lowercase();
    let mut matches = entries
        .iter()
        .filter(|(alias, id)| {
            alias.to_lowercase().contains(&needle) || id.to_lowercase().contains(&needle)
        })
        .map(|(_, id)| id.to_string())
        .collect::<Vec<_>>();
    matches.sort();
    matches.dedup();
    if matches.len() == 1 {
        return check_full(&matches[0], listed);
    }
    let choices = if matches.is_empty() {
        entries
            .iter()
            .map(|(a, id)| format!("{a} → {id}"))
            .collect::<Vec<_>>()
    } else {
        matches.clone()
    };
    Err(format!("--model {input}: {}\ncandidates:\n  {}\nregister a model with: {cli} tiers --alias name=provider/id",
        if matches.is_empty() { "model not registered" } else { "ambiguous model" }, choices.join("\n  "), cli = crate::common::cli_name()))
}

pub fn unregistered_count(config: &Value, listed: &[PiModel]) -> usize {
    listed
        .iter()
        .filter(|m| {
            !config["models"]
                .as_object()
                .into_iter()
                .flatten()
                .any(|(_, id)| alias_model(id) == Some(&m.name))
        })
        .count()
}

fn check_full(id: &str, listed: &[PiModel]) -> Res<String> {
    validate_model(id)?;
    if !id.contains('/') {
        return Err(format!("{id}: alias must map to provider/id"));
    }
    // agy and codex models are not in Pi's table; each backend refuses an unknown one itself.
    if crate::agents::BackendKind::from_model(id) == crate::agents::BackendKind::Pi
        && !listed.is_empty()
        && !listed.iter().any(|m| m.name == id)
    {
        return Err(format!(
            "{id} is not among Pi's models (pi --offline --list-models)"
        ));
    }
    Ok(id.into())
}

/// An environment override replaces this tier's entire rule list.
pub fn tier_rules(config: &Value, tier: &str) -> Vec<Value> {
    let env = setting(&format!("{}_MODEL", tier.to_uppercase()), "");
    let value = if env.is_empty() {
        config["tiers"][tier].clone()
    } else {
        json!(env)
    };
    match value {
        Value::String(m) if !m.is_empty() => vec![json!(m)],
        Value::Array(rules) => rules,
        _ => vec![],
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Pick {
    pub index: usize,
    pub name: String,
    pub model: String,
    pub thinking: Option<String>,
}
impl Pick {
    pub fn value(&self) -> Value {
        json!({"index":self.index,"name":self.name,"model":self.model,"thinking":self.thinking})
    }
}

/// Environment > command line > rule > alias default > config > Pi's default.
pub fn thinking(cli: Option<&str>, rule: &Value, config: &Value) -> Res<Option<String>> {
    let env = setting("THINKING", "");
    let alias = selected_alias(rule.as_str().unwrap_or_else(|| s(rule, "model")), config);
    let value = (!env.is_empty())
        .then_some(env.as_str())
        .or(cli)
        .or_else(|| rule["thinking"].as_str())
        .or_else(|| config["models"][alias]["thinking"].as_str())
        .or_else(|| config["thinking"].as_str());
    if let Some(level) = value {
        validate_thinking(level)?;
    }
    Ok(value.map(str::to_string))
}

pub fn thinking_source(cli: Option<&str>, rule: &Value, config: &Value) -> &'static str {
    let alias = selected_alias(rule.as_str().unwrap_or_else(|| s(rule, "model")), config);
    if !setting("THINKING", "").is_empty() {
        "环境"
    } else if cli.is_some() {
        "CLI"
    } else if rule["thinking"].is_string() {
        "档位规则"
    } else if config["models"][alias]["thinking"].is_string() {
        "别名"
    } else if config["thinking"].is_string() {
        "配置"
    } else {
        "后端默认"
    }
}

pub fn candidate(rule: &Value, config: &Value, cli: Option<&str>, listed: &[PiModel]) -> Res<Pick> {
    let name = rule.as_str().unwrap_or_else(|| s(rule, "model"));
    Ok(Pick {
        index: 0,
        name: name.into(),
        model: resolve_model(name, config, listed)?,
        thinking: thinking(cli, rule, config)?,
    })
}

pub fn candidates(
    config: &Value,
    tier: &str,
    cli: Option<&str>,
    listed: &[PiModel],
) -> Res<Vec<Pick>> {
    tier_rules(config, tier)
        .iter()
        .enumerate()
        .map(|(index, r)| {
            candidate(r, config, cli, listed).map(|mut p| {
                p.index = index;
                p
            })
        })
        .collect()
}

/// Resolve time/capacity rules only; image attachments never change the model.
pub fn pick(
    config: &Value,
    tier: &str,
    cli: Option<&str>,
    listed: &[PiModel],
    now: Clock,
    running: &dyn Fn(&str) -> usize,
) -> Res<Pick> {
    let rules = tier_rules(config, tier);
    let all = candidates(config, tier, cli, listed)?;
    let index = rules
        .iter()
        .enumerate()
        .find(|(i, rule)| {
            rule.is_string()
                || agents::rule_matches(rule, now, &|_| {
                    if s(rule, "overflow") == "next" {
                        running(&all[*i].model)
                    } else {
                        0
                    }
                })
        })
        .map(|(i, _)| i)
        .ok_or_else(|| format!("tier {tier} has no model"))?;
    Ok(all[index].clone())
}

/// A resolved model has one machine-wide ceiling, including pinned starts and replies.
/// If several tiers declare it, the strictest cap wins; aliases cannot bypass it.
pub fn model_cap(config: &Value, model: &str) -> Res<Value> {
    let mut found = Value::Null;
    for tier in TIERS {
        for rule in config["tiers"][tier].as_array().into_iter().flatten() {
            if let Some(cap) = rule["maxActive"].as_u64() {
                let name = s(rule, "model");
                if resolve_model(name, config, &[])? == model
                    && found["limit"].as_u64().is_none_or(|n| cap < n)
                {
                    found = json!({"name":name,"limit":cap});
                }
            }
        }
    }
    Ok(found)
}

/// Guard only explicitly unsupported images for Pi models; no fallback, and no Pi list means no check.
pub fn guard_images(model: &str, listed: &[PiModel]) -> Res<()> {
    if crate::agents::BackendKind::from_model(model) != crate::agents::BackendKind::Pi {
        return Ok(());
    }
    if listed.iter().any(|m| m.name == model && !m.images) {
        return Err(format!("{model}: Pi reports images=no; add image to this model's input in Pi models.json, or use --model to choose an image-capable model"));
    }
    Ok(())
}

pub fn infer(read_only: bool) -> &'static str {
    if read_only {
        "review"
    } else {
        "write"
    }
}
pub fn inference_notice(tier: &str, name: &str, model: &str, thinking: Option<&str>) -> String {
    format!("{cli}: 未指定 --tier，按{}推断为 {tier} 档 → {name}（{model}，thinking {}）；明确用途请写 --tier scout|review|write 或 --model <别名>",
        if tier == "write" { "写入" } else { "只读" }, thinking.unwrap_or("后端默认"), cli = crate::common::cli_name())
}

/// Escalation advances within the captured tier list, never to another purpose.
pub fn next_candidate(current: &str, candidates: &[Value], index: usize) -> Option<Value> {
    let start = index.checked_add(1)?;
    if start > candidates.len() {
        return None;
    }
    candidates[start..]
        .iter()
        .find(|p| s(p, "model") != current)
        .cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    static ENV: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn config() -> Value {
        json!({"models":{"sol":"provider/gpt-sol","ds":"provider/deepseek","spot":"spot/deepseek"},
            "thinking":"high", "tiers":{"scout":"ds","review":[{"model":"sol","maxActive":2,"thinking":"low"},"ds"],"write":"sol"}})
    }
    fn listed() -> Vec<PiModel> {
        parse_pi_models("provider model context max-out thinking images\nprovider gpt-sol 1M 32k yes yes\nprovider deepseek 64k 8k yes no\nspot deepseek 64k 8k no yes\nopenai builtin-no-key 128k 8k yes yes\n")
    }
    #[test]
    fn registry_exact_substring_unique_and_ambiguous() {
        let _guard = ENV.lock().unwrap();
        let c = config();
        let pi = listed();
        assert_eq!(resolve_model("sol", &c, &pi).unwrap(), "provider/gpt-sol");
        assert_eq!(
            resolve_model("provider/gpt-sol", &c, &pi).unwrap(),
            "provider/gpt-sol"
        );
        assert_eq!(resolve_model("SOL", &c, &pi).unwrap(), "provider/gpt-sol");
        assert_eq!(resolve_model("gpt-", &c, &pi).unwrap(), "provider/gpt-sol");
        let err = resolve_model("deepseek", &c, &pi).unwrap_err();
        for text in ["ambiguous model", "provider/deepseek", "spot/deepseek"] {
            assert!(err.contains(text), "{err}");
        }
        for input in ["openai/builtin-no-key", "builtin-no-key", "missing"] {
            let err = resolve_model(input, &c, &pi).unwrap_err();
            assert!(err.contains("not registered"));
            assert!(err.contains("--alias name=provider/id"));
        }
        assert_eq!(unregistered_count(&c, &pi), 1);
        assert_eq!(resolve_model("ds", &c, &[]).unwrap(), "provider/deepseek");
        assert!(resolve_model("sol", &c, &pi[1..])
            .unwrap_err()
            .contains("not among Pi"));
    }
    #[test]
    fn thinking_precedence_env_cli_rule_config_pi_default_and_suffix_errors() {
        let _guard = ENV.lock().unwrap();
        std::env::remove_var("DELEGATE_THINKING");
        let c = config();
        let rule = json!({"thinking":"low"});
        assert_eq!(thinking(None, &Value::Null, &json!({})).unwrap(), None);
        assert_eq!(
            thinking(None, &Value::Null, &c).unwrap().as_deref(),
            Some("high")
        );
        assert_eq!(thinking(None, &rule, &c).unwrap().as_deref(), Some("low"));
        assert_eq!(
            thinking(Some("medium"), &rule, &c).unwrap().as_deref(),
            Some("medium")
        );
        std::env::set_var("DELEGATE_THINKING", "off");
        assert_eq!(
            thinking(Some("medium"), &rule, &c).unwrap().as_deref(),
            Some("off")
        );
        std::env::remove_var("DELEGATE_THINKING");
        for model in ["sol:high", "provider/gpt-sol:low", "ds:max"] {
            assert!(resolve_model(model, &c, &listed())
                .unwrap_err()
                .contains("--thinking"));
        }
        assert!(validate_thinking("max").is_err());
        assert!(validate_model("provider/model:7b").is_ok());
    }
    #[test]
    fn rules_resolve_aliases_count_full_models_and_images_never_reroute() {
        let _guard = ENV.lock().unwrap();
        let mut c = config();
        c["tiers"]["review"][0]["overflow"] = json!("next");
        let pi = listed();
        let now = Clock {
            weekday: 1,
            minute: 600,
        };
        let pick = pick(&c, "review", None, &pi, now, &|_| 0).unwrap();
        assert_eq!(
            (&*pick.model, pick.thinking.as_deref()),
            ("provider/gpt-sol", Some("low"))
        );
        let pick = super::pick(&c, "review", None, &pi, now, &|id| {
            if id == "provider/gpt-sol" {
                2
            } else {
                0
            }
        })
        .unwrap();
        assert_eq!(pick.model, "provider/deepseek");
        assert_eq!(pi[0].context, "1M");
        assert!(pi[0].images);
        assert!(!pi[1].images);
        let error = guard_images(&pick.model, &pi).unwrap_err();
        for text in [
            "provider/deepseek",
            "images=no",
            "models.json",
            "input",
            "image",
            "--model",
        ] {
            assert!(error.contains(text));
        }
        assert!(guard_images(&pick.model, &[]).is_ok());
        assert!(guard_images("provider/gpt-sol", &pi).is_ok());
        // Other modules resolve the review tier in parallel without taking ENV.
        // Exercise the same rule override using a test-only tier name.
        c["tiers"]["test_review"] = c["tiers"]["review"].clone();
        std::env::set_var("DELEGATE_TEST_REVIEW_MODEL", "spot");
        let overridden = super::pick(&c, "test_review", None, &pi, now, &|_| 0);
        std::env::remove_var("DELEGATE_TEST_REVIEW_MODEL");
        assert_eq!(overridden.unwrap().model, "spot/deepseek");
    }
    #[test]
    fn alias_object_validation_and_resolution() {
        let _guard = ENV.lock().unwrap();
        let c = json!({"models":{
            "cheap-a":"provider/deepseek",
            "main":{"model":"provider/gpt-sol","thinking":"medium","cost":"main"},
            "advisor":{"model":"spot/deepseek","cost":"high"}
        }});
        crate::config::validate(&c, std::path::Path::new("config.json"), false).unwrap();
        assert_eq!(
            resolve_model("main", &c, &listed()).unwrap(),
            "provider/gpt-sol"
        );
        assert_eq!(
            resolve_model("gpt-", &c, &listed()).unwrap(),
            "provider/gpt-sol"
        );
        assert_eq!(model_cost("cheap-a", &c), None);
        assert_eq!(model_cost("main", &c), Some("main"));
        assert_eq!(model_cost("provider/gpt-sol", &c), Some("main"));
        assert_eq!(model_cost("advisor", &c), Some("high"));
        assert_eq!(unregistered_count(&c, &listed()), 1);

        let bad_val = json!({"models":{"cheap-a":{"model":"provider/deepseek","cost":"cheap"}}});
        let err = crate::config::validate(&bad_val, std::path::Path::new("config.json"), false)
            .unwrap_err();
        assert!(err.contains("models.cheap-a.cost"), "{err}");
        assert!(err.contains("low|main|high"), "{err}");

        let bad_type = json!({"models":{"cheap-a":{"model":"provider/deepseek","cost":1}}});
        let err = crate::config::validate(&bad_type, std::path::Path::new("config.json"), false)
            .unwrap_err();
        assert!(err.contains("models.cheap-a.cost"), "{err}");

        let unknown = json!({"models":{"cheap-a":{"model":"provider/deepseek","price":"low"}}});
        let err = crate::config::validate(&unknown, std::path::Path::new("config.json"), false)
            .unwrap_err();
        assert!(err.contains("models.cheap-a"), "{err}");
    }
    #[test]
    fn alias_default_precedence() {
        let _guard = ENV.lock().unwrap();
        std::env::remove_var("DELEGATE_THINKING");
        let c = json!({"models":{"sol":{"model":"provider/gpt-sol","thinking":"medium"}},"thinking":"high"});
        let rule = json!("sol");
        assert_eq!(
            thinking(None, &rule, &c).unwrap().as_deref(),
            Some("medium")
        );
        assert_eq!(thinking_source(None, &rule, &c), "别名");
        assert_eq!(
            thinking(Some("low"), &rule, &c).unwrap().as_deref(),
            Some("low")
        );
        let rule = json!({"model":"sol","thinking":"off"});
        assert_eq!(thinking(None, &rule, &c).unwrap().as_deref(), Some("off"));
    }
    #[test]
    fn inference_notice_and_same_tier_next_candidate() {
        assert_eq!(infer(true), "review");
        assert_eq!(infer(false), "write");
        let notice = inference_notice("review", "sol", "provider/gpt-sol", Some("high"));
        assert!(notice.contains("按只读推断为 review 档 → sol（provider/gpt-sol，thinking high）"));
        assert!(notice.contains("--tier scout|review|write 或 --model"));
        let candidates = vec![
            json!({"model":"p/a","thinking":"low"}),
            json!({"model":"p/a"}),
            json!({"model":"p/b","thinking":"high"}),
        ];
        let next = next_candidate("p/a", &candidates, 0).unwrap();
        assert_eq!(s(&next, "model"), "p/b");
        assert_eq!(s(&next, "thinking"), "high");
        assert!(next_candidate("p/b", &candidates, 2).is_none());
        let repeated = vec![
            json!({"model":"p/a"}),
            json!({"model":"p/b"}),
            json!({"model":"p/a"}),
            json!({"model":"p/c"}),
        ];
        assert_eq!(
            s(&next_candidate("p/a", &repeated, 2).unwrap(), "model"),
            "p/c"
        );
    }
    #[test]
    fn backend_prefixed_alias_resolution_thinking_and_strict_backend_check() {
        let _guard = ENV.lock().unwrap();
        std::env::remove_var("DELEGATE_THINKING");
        let c = json!({
            "models": {
                "neon": {"model": "agy/gemini-4-neon", "thinking": "high"},
                "neon-med": {"model": "agy/gemini-4-neon", "thinking": "medium"},
                "sol": {"model": "provider/gpt-sol", "thinking": "high"},
                "sol-low": {"model": "provider/gpt-sol", "thinking": "low"}
            },
            "thinking": "high"
        });
        let pi = listed();

        // agy/<alias> resolves to underlying agy model and preserves exact alias + thinking
        assert_eq!(
            resolve_model("agy/neon-med", &c, &pi).unwrap(),
            "agy/gemini-4-neon"
        );
        assert_eq!(selected_alias("agy/neon-med", &c), "neon-med");
        assert_eq!(
            thinking(None, &json!("agy/neon-med"), &c).unwrap().as_deref(),
            Some("medium")
        );
        assert_eq!(selected_alias("agy/NEON-MED", &c), "neon-med");
        assert_eq!(
            thinking(None, &json!("agy/neon"), &c).unwrap().as_deref(),
            Some("high")
        );

        // pi/<alias> resolves to underlying pi model and preserves exact alias + thinking
        assert_eq!(
            resolve_model("pi/sol-low", &c, &pi).unwrap(),
            "provider/gpt-sol"
        );
        assert_eq!(selected_alias("pi/sol-low", &c), "sol-low");
        assert_eq!(
            thinking(None, &json!("pi/sol-low"), &c).unwrap().as_deref(),
            Some("low")
        );

        // Backend conflicts fail closed (never silently downgrade)
        let err_pi_on_agy = resolve_model("pi/neon-med", &c, &pi).unwrap_err();
        assert!(err_pi_on_agy.contains("backend mismatch"), "{err_pi_on_agy}");
        let err_agy_on_pi = resolve_model("agy/sol", &c, &pi).unwrap_err();
        assert!(err_agy_on_pi.contains("backend mismatch"), "{err_agy_on_pi}");

        // Direct full agy model ID still works as before
        assert_eq!(
            resolve_model("agy/gemini-4-neon", &c, &pi).unwrap(),
            "agy/gemini-4-neon"
        );
        // normalize_model_name strips <backend>/ for registered aliases but preserves explicit provider/id
        assert_eq!(normalize_model_name("agy/neon-med", &c), "neon-med");
        assert_eq!(normalize_model_name("pi/sol-low", &c), "sol-low");
        assert_eq!(
            normalize_model_name("provider/gpt-sol", &c),
            "provider/gpt-sol"
        );

        // codex/<alias> resolves cleanly, skips Pi model table, and enforces 3-way mismatch.
        let c_codex = json!({
            "models": {
                "astra": {"model": "codex/gpt-6.3-astra", "thinking": "high"},
                "neon": {"model": "agy/gemini-4-neon", "thinking": "high"},
                "sol": {"model": "provider/gpt-sol", "thinking": "low"},
            }
        });
        assert_eq!(
            resolve_model("codex/astra", &c_codex, &pi).unwrap(),
            "codex/gpt-6.3-astra"
        );
        assert_eq!(
            resolve_model("codex/gpt-6.3-astra", &c_codex, &pi).unwrap(),
            "codex/gpt-6.3-astra"
        );
        assert_eq!(selected_alias("codex/astra", &c_codex), "astra");
        assert_eq!(normalize_model_name("codex/astra", &c_codex), "astra");
        for bad in [
            "codex/neon",
            "codex/sol",
            "agy/astra",
            "pi/astra",
        ] {
            let err = resolve_model(bad, &c_codex, &pi).unwrap_err();
            assert!(err.contains("backend mismatch"), "{bad}: {err}");
        }
    }

    #[test]
    fn registered_full_id_beats_same_named_alias_empty_id_rejected_and_guard_images_pi_only() {
        let _guard = ENV.lock().unwrap();
        let c = json!({
            "models": {
                "main": "codex/foo",
                "foo": "agy/bar",
                "main2": "codex/baz",
                "baz": "codex/other",
            }
        });
        let pi = listed();

        // 1. Registered full ID wins over `<backend>/<alias>` parsing (no mismatch, no silent swap).
        assert_eq!(resolve_model("codex/foo", &c, &pi).unwrap(), "codex/foo");
        assert_eq!(resolve_model("codex/baz", &c, &pi).unwrap(), "codex/baz");
        assert_eq!(selected_alias("codex/foo", &c), "main");
        assert_eq!(selected_alias("codex/baz", &c), "main2");
        assert_eq!(normalize_model_name("codex/foo", &c), "codex/foo");
        assert_eq!(normalize_model_name("codex/baz", &c), "codex/baz");

        // 2. Empty model id (or empty provider) is rejected by validate_model and check_full.
        for bad in ["codex/", "agy/", "provider/", "/foo", "codex/\t"] {
            assert!(
                validate_model(bad).is_err(),
                "validate_model must reject {bad:?}"
            );
            assert!(
                check_full(bad, &pi).is_err(),
                "check_full must reject {bad:?}"
            );
        }
        let bad_cfg = json!({"models": {"empty": "codex/"}});
        assert!(resolve_model("empty", &bad_cfg, &pi).is_err());

        // 3. guard_images applies only to BackendKind::Pi; non-Pi models always pass.
        let mut pi_with_non_pi = pi;
        pi_with_non_pi.push(PiModel {
            name: "codex/foo".into(),
            context: "128k".into(),
            thinking: true,
            images: false,
        });
        pi_with_non_pi.push(PiModel {
            name: "agy/bar".into(),
            context: "128k".into(),
            thinking: true,
            images: false,
        });
        assert!(guard_images("codex/foo", &pi_with_non_pi).is_ok());
        assert!(guard_images("agy/bar", &pi_with_non_pi).is_ok());
        assert!(guard_images("provider/deepseek", &pi_with_non_pi).is_err());
    }

    #[test]
    fn model_profile_extended_fields_defaults_and_orthogonality() {
        let cfg = json!({
            "models": {
                "plain": "provider/deepseek",
                "full": {
                    "model": "agy/gemini-4-neon",
                    "thinking": "medium",
                    "cost": "main",
                    "capabilities": ["frontend", "tool-stable", "frontend"],
                    "modalities": ["text", "image", "text"],
                    "contextTokens": 1000000,
                    "price": {
                        "input": 1.25,
                        "output": 10.0,
                        "cachedInput": 0.31,
                        "asOf": "2026-12-01"
                    },
                    "autoEscalate": true,
                    "quotaPool": "gemini"
                },
                "priced-no-cost": {
                    "model": "codex/gpt-6.3-astra",
                    "price": {"input": 5.0, "output": 15.0}
                }
            }
        });
        crate::config::validate(&cfg, std::path::Path::new("config.json"), false).unwrap();

        let plain = model_profile("plain", &cfg).unwrap().unwrap();
        assert_eq!(plain.alias, "plain");
        assert_eq!(plain.model, "provider/deepseek");
        assert_eq!(plain.thinking, None);
        assert_eq!(plain.cost, None);
        assert!(plain.capabilities.is_empty());
        assert_eq!(plain.modalities, vec!["text".to_string()]);
        assert_eq!(plain.context_tokens, None);
        assert_eq!(plain.price, None);
        assert_eq!(plain.auto_escalate, None);
        assert!(!plain.allows_auto_escalate());
        assert_eq!(plain.quota_pool, None);
        assert!(plain.supports_modality("text"));
        assert!(!plain.supports_modality("image"));

        let full = model_profile("full", &cfg).unwrap().unwrap();
        assert_eq!(full.cost, Some(CostTier::Main));
        assert_eq!(full.cost.unwrap().as_str(), "main");
        assert_eq!(full.cost.unwrap().rank(), 1);
        assert_eq!(full.capabilities, vec!["frontend", "tool-stable"]);
        assert!(full.has_capability("frontend"));
        assert!(!full.has_capability("math"));
        assert_eq!(full.modalities, vec!["text", "image"]);
        assert!(full.supports_modality("image"));
        assert_eq!(full.context_tokens, Some(1_000_000));
        let price = full.price.as_ref().unwrap();
        assert_eq!(price.input, 1.25);
        assert_eq!(price.output, 10.0);
        assert_eq!(price.cached_input, Some(0.31));
        assert_eq!(price.as_of.as_deref(), Some("2026-12-01"));
        assert_eq!(full.auto_escalate, Some(true));
        assert!(full.allows_auto_escalate());
        assert_eq!(full.quota_pool.as_deref(), Some("gemini"));

        // `price` and `cost` are orthogonal and never derived from each other.
        let priced_no_cost = model_profile("priced-no-cost", &cfg).unwrap().unwrap();
        assert_eq!(priced_no_cost.cost, None);
        assert!(priced_no_cost.price.is_some());

        let all = model_profiles(&cfg).unwrap();
        assert_eq!(all.len(), 3);
        assert!(model_profile("missing", &cfg).unwrap().is_none());
    }

    #[test]
    fn model_profile_rejects_invalid_new_fields_and_non_finite_rates() {
        let p = std::path::Path::new("config.json");
        for bad in [
            json!({"models": {"a": {"model": "agy/x", "unknownField": 1}}}),
            json!({"models": {"a": {"model": "agy/x", "capabilities": "frontend"}}}),
            json!({"models": {"a": {"model": "agy/x", "capabilities": [""]}}}),
            json!({"models": {"a": {"model": "agy/x", "capabilities": ["bad cap"]}}}),
            json!({"models": {"a": {"model": "agy/x", "capabilities": [123]}}}),
            json!({"models": {"a": {"model": "agy/x", "modalities": "text"}}}),
            json!({"models": {"a": {"model": "agy/x", "modalities": []}}}),
            json!({"models": {"a": {"model": "agy/x", "modalities": ["video"]}}}),
            json!({"models": {"a": {"model": "agy/x", "modalities": [1]}}}),
            json!({"models": {"a": {"model": "agy/x", "contextTokens": 0}}}),
            json!({"models": {"a": {"model": "agy/x", "contextTokens": -100}}}),
            json!({"models": {"a": {"model": "agy/x", "contextTokens": 128000.5}}}),
            json!({"models": {"a": {"model": "agy/x", "contextTokens": "128k"}}}),
            json!({"models": {"a": {"model": "agy/x", "price": "cheap"}}}),
            json!({"models": {"a": {"model": "agy/x", "price": {"input": 1.0}}}}),
            json!({"models": {"a": {"model": "agy/x", "price": {"output": 2.0}}}}),
            json!({"models": {"a": {"model": "agy/x", "price": {"input": -0.1, "output": 2.0}}}}),
            json!({"models": {"a": {"model": "agy/x", "price": {"input": 1.0, "output": -2.0}}}}),
            json!({"models": {"a": {"model": "agy/x", "price": {"input": 1.0, "output": 2.0, "cachedInput": -0.5}}}}),
            json!({"models": {"a": {"model": "agy/x", "price": {"input": "NaN", "output": 2.0}}}}),
            json!({"models": {"a": {"model": "agy/x", "price": {"input": 1.0, "output": 2.0, "asOf": ""}}}}),
            json!({"models": {"a": {"model": "agy/x", "price": {"input": 1.0, "output": 2.0, "extra": 3}}}}),
            json!({"models": {"a": {"model": "agy/x", "autoEscalate": "yes"}}}),
            json!({"models": {"a": {"model": "agy/x", "quotaPool": ""}}}),
            json!({"models": {"a": {"model": "agy/x", "quotaPool": "   "}}}),
            json!({"models": {"a": {"model": "agy/x", "quotaPool": 42}}}),
        ] {
            let err = crate::config::validate(&bad, p, false).unwrap_err();
            assert!(err.contains("models.a"), "expected models.a error for {bad}, got {err}");
        }

        // Direct Rust-level NaN / Inf / negative checks on ModelPrice and RoleMaxPrice.
        for bad_price in [
            ModelPrice { input: f64::NAN, output: 1.0, cached_input: None, as_of: None },
            ModelPrice { input: f64::INFINITY, output: 1.0, cached_input: None, as_of: None },
            ModelPrice { input: 1.0, output: f64::NEG_INFINITY, cached_input: None, as_of: None },
            ModelPrice { input: 1.0, output: 2.0, cached_input: Some(f64::NAN), as_of: None },
            ModelPrice { input: -1.0, output: 2.0, cached_input: None, as_of: None },
        ] {
            assert!(bad_price.validate("models.a.price").is_err());
        }
        for bad_max in [
            RoleMaxPrice { input: None, output: None },
            RoleMaxPrice { input: Some(f64::NAN), output: None },
            RoleMaxPrice { input: Some(f64::INFINITY), output: None },
            RoleMaxPrice { input: None, output: Some(-0.01) },
        ] {
            assert!(bad_max.validate("roles.r.maxPrice").is_err());
        }
    }

    #[test]
    fn roles_and_model_or_role_ref_parsing_validation_and_transition_helpers() {
        let p = std::path::Path::new("config.json");
        let cfg = json!({
            "models": {
                "neon-med": {"model": "agy/gemini-4-neon", "thinking": "medium", "cost": "main"},
                "astra": {"model": "codex/gpt-6.3-astra", "thinking": "high", "cost": "high"}
            },
            "roles": {
                "implement": {
                    "candidates": ["neon-med", "astra"],
                    "require": ["tool-stable"],
                    "modalities": ["text", "image"],
                    "minContextTokens": 128000,
                    "maxCost": "main",
                    "maxPrice": {"input": 5.0, "output": 20.0},
                    "prefer": "cheapest"
                },
                "minimal": {
                    "candidates": ["astra"]
                }
            },
            "classModels": {
                "build": {"role": "implement"},
                "hard": "astra",
                "review": "neon-med",
                "design": {"role": "minimal"}
            },
            "review": {
                "enabled": true,
                "highRiskModel": {"role": "minimal"},
                "reworkModel": {"role": "implement"}
            }
        });
        crate::config::validate(&cfg, p, false).unwrap();

        let impl_role = role_spec("implement", &cfg).unwrap().unwrap();
        assert_eq!(impl_role.candidates, vec!["neon-med", "astra"]);
        assert_eq!(impl_role.require, vec!["tool-stable"]);
        assert_eq!(impl_role.modalities, vec!["text", "image"]);
        assert_eq!(impl_role.min_context_tokens, Some(128_000));
        assert_eq!(impl_role.max_cost, Some(CostTier::Main));
        assert_eq!(
            impl_role.max_price,
            Some(RoleMaxPrice {
                input: Some(5.0),
                output: Some(20.0)
            })
        );
        assert_eq!(impl_role.prefer, RolePrefer::Cheapest);
        assert_eq!(impl_role.prefer.as_str(), "cheapest");

        let min_role = role_spec("minimal", &cfg).unwrap().unwrap();
        assert_eq!(min_role.prefer, RolePrefer::Ordered);
        assert_eq!(min_role.prefer.as_str(), "ordered");
        assert!(min_role.require.is_empty());
        assert!(min_role.modalities.is_empty());
        assert_eq!(min_role.min_context_tokens, None);
        assert_eq!(min_role.max_cost, None);
        assert_eq!(min_role.max_price, None);
        assert_eq!(role_specs(&cfg).unwrap().len(), 2);

        // ModelOrRoleRef round-trip and transition helpers
        let r_role = ModelOrRoleRef::from_value(&cfg["classModels"]["build"], "classModels.build").unwrap();
        assert_eq!(r_role, ModelOrRoleRef::Role("implement".into()));
        assert_eq!(r_role.role_name(), Some("implement"));
        assert_eq!(r_role.alias_name(), None);
        assert_eq!(r_role.to_value(), json!({"role": "implement"}));
        assert_eq!(r_role.resolve_first_candidate_alias(&cfg), Some("neon-med"));
        assert_eq!(
            resolve_ref_first_alias(&cfg["classModels"]["build"], &cfg),
            Some("neon-med")
        );

        let r_alias = ModelOrRoleRef::from_value(&cfg["classModels"]["hard"], "classModels.hard").unwrap();
        assert_eq!(r_alias, ModelOrRoleRef::Alias("astra".into()));
        assert_eq!(r_alias.alias_name(), Some("astra"));
        assert_eq!(r_alias.role_name(), None);
        assert_eq!(r_alias.to_value(), json!("astra"));
        assert_eq!(r_alias.resolve_first_candidate_alias(&cfg), Some("astra"));
        assert_eq!(
            resolve_ref_first_alias(&cfg["classModels"]["hard"], &cfg),
            Some("astra")
        );
    }

    #[test]
    fn roles_and_policy_refs_reject_invalid_configs() {
        let p = std::path::Path::new("config.json");
        let base_models = json!({"a": "agy/a", "b": "codex/b"});

        for (label, bad) in [
            ("empty candidates", json!({"models": base_models, "roles": {"r": {"candidates": []}}})),
            ("missing candidates", json!({"models": base_models, "roles": {"r": {}}})),
            ("unknown alias in candidates", json!({"models": base_models, "roles": {"r": {"candidates": ["nope"]}}})),
            (
                "nested role reference",
                json!({
                    "models": base_models,
                    "roles": {
                        "base": {"candidates": ["a"]},
                        "child": {"candidates": ["base"]}
                    }
                }),
            ),
            ("empty role name", json!({"models": base_models, "roles": {"": {"candidates": ["a"]}}})),
            ("unknown role field", json!({"models": base_models, "roles": {"r": {"candidates": ["a"], "extra": 1}}})),
            ("empty maxPrice", json!({"models": base_models, "roles": {"r": {"candidates": ["a"], "maxPrice": {}}}})),
            ("negative maxPrice", json!({"models": base_models, "roles": {"r": {"candidates": ["a"], "maxPrice": {"input": -1}}}})),
            ("unknown maxPrice field", json!({"models": base_models, "roles": {"r": {"candidates": ["a"], "maxPrice": {"input": 1, "extra": 2}}}})),
            ("invalid prefer", json!({"models": base_models, "roles": {"r": {"candidates": ["a"], "prefer": "fastest"}}})),
            ("zero minContextTokens", json!({"models": base_models, "roles": {"r": {"candidates": ["a"], "minContextTokens": 0}}})),
            ("invalid maxCost", json!({"models": base_models, "roles": {"r": {"candidates": ["a"], "maxCost": "ultra"}}})),
            ("invalid role modality", json!({"models": base_models, "roles": {"r": {"candidates": ["a"], "modalities": ["audio"]}}})),
            ("invalid role require", json!({"models": base_models, "roles": {"r": {"candidates": ["a"], "require": [""]}}})),
            ("classModels unknown role", json!({"models": base_models, "roles": {"r": {"candidates": ["a"]}}, "classModels": {"build": {"role": "missing"}}})),
            ("classModels extra key in role ref", json!({"models": base_models, "roles": {"r": {"candidates": ["a"]}}, "classModels": {"build": {"role": "r", "extra": 1}}})),
            ("classModels empty role ref", json!({"models": base_models, "roles": {"r": {"candidates": ["a"]}}, "classModels": {"build": {"role": ""}}})),
            ("review.highRiskModel unknown role", json!({"models": base_models, "roles": {"r": {"candidates": ["a"]}}, "review": {"highRiskModel": {"role": "missing"}}})),
            ("review.reworkModel unknown role", json!({"models": base_models, "roles": {"r": {"candidates": ["a"]}}, "review": {"reworkModel": {"role": "missing"}}})),
            ("review.reworkModel bad object", json!({"models": base_models, "review": {"reworkModel": {"model": "a"}}})),
        ] {
            let res = crate::config::validate(&bad, p, false);
            assert!(res.is_err(), "expected error for case '{label}', got Ok");
        }
    }
}
