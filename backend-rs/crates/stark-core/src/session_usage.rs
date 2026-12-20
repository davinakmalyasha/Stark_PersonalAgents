//! Session usage accounting — a port of upstream
//! `packages/core/src/session/usage.ts` (`SessionUsage.record`): billed
//! token breakdown, context-sized stored tokens, provider-reported cost
//! precedence, and context-tiered catalog pricing.
//!
//! Stark's `Usage` stores inclusive `input_tokens` / `output_tokens` from the
//! provider; `billed_tokens` recovers the upstream non-overlapping breakdown.

use std::path::Path;

use stark_config::ModelCostSpec;
use stark_providers::Usage;

/// Non-overlapping token breakdown (upstream `TokenUsage.Info`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TokenCounts {
    /// Fresh input tokens (excludes cache reads and writes).
    pub input: u64,
    /// Visible output tokens (excludes reasoning).
    pub output: u64,
    pub reasoning: u64,
    pub cache_read: u64,
    pub cache_write: u64,
}

impl TokenCounts {
    pub fn prompt(&self) -> u64 {
        self.input
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write)
    }

    pub fn total(&self) -> u64 {
        self.prompt()
            .saturating_add(self.output)
            .saturating_add(self.reasoning)
    }

    pub fn add(&self, other: &Self) -> Self {
        Self {
            input: self.input.saturating_add(other.input),
            output: self.output.saturating_add(other.output),
            reasoning: self.reasoning.saturating_add(other.reasoning),
            cache_read: self.cache_read.saturating_add(other.cache_read),
            cache_write: self.cache_write.saturating_add(other.cache_write),
        }
    }

    /// Upstream `contextSizedTokens`: scale prompt tokens to the provider's
    /// effective final-iteration context size while keeping billed output.
    pub fn context_sized(self, context_tokens: Option<u64>) -> Self {
        let Some(context) = context_tokens else {
            return self;
        };
        let prompt = self.prompt();
        if context == prompt {
            return self;
        }
        if context > prompt {
            return Self {
                input: self.input.saturating_add(context - prompt),
                ..self
            };
        }
        let ratio = context as f64 / prompt as f64;
        let read = js_round(self.cache_read as f64 * ratio).min(context);
        let write = js_round(self.cache_write as f64 * ratio).min(context.saturating_sub(read));
        Self {
            input: context.saturating_sub(read.saturating_add(write)),
            cache_read: read,
            cache_write: write,
            ..self
        }
    }
}

fn js_round(value: f64) -> u64 {
    if !value.is_finite() || value <= 0.0 {
        0
    } else {
        value.round() as u64
    }
}

/// Upstream `SessionUsage.tokens`: the billed, non-overlapping breakdown.
pub fn billed_tokens(usage: &Usage) -> TokenCounts {
    let cache_read = usage.cached_tokens.min(usage.input_tokens);
    let cache_write = usage
        .cache_write_tokens
        .min(usage.input_tokens.saturating_sub(cache_read));
    let input = usage
        .input_tokens
        .saturating_sub(cache_read)
        .saturating_sub(cache_write);
    let reasoning = usage.reasoning_tokens;
    let output = usage.output_tokens.saturating_sub(reasoning);
    TokenCounts {
        input,
        output,
        reasoning,
        cache_read,
        cache_write,
    }
}

/// One catalog cost entry (upstream `Model.Cost`), USD per million tokens.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ModelCost {
    pub input: f64,
    pub output: f64,
    pub cache_read: f64,
    pub cache_write: f64,
    /// Context-size threshold for this entry (`tier: {type: "context"}`).
    pub context_size: Option<u64>,
}

fn live_price(value: f64) -> f64 {
    if value.is_finite() && value >= 0.0 {
        value
    } else {
        0.0
    }
}

impl ModelCost {
    pub fn from_spec(spec: &ModelCostSpec) -> Self {
        let context_size = spec
            .tier
            .as_ref()
            .filter(|tier| tier.kind == "context")
            .map(|tier| tier.size);
        Self {
            input: live_price(spec.input),
            output: live_price(spec.output),
            cache_read: live_price(spec.cache.read),
            cache_write: live_price(spec.cache.write),
            context_size,
        }
    }
}

/// Upstream `SessionUsage.calculateCost`: select the largest eligible content
/// tier (using `contextTokens` when present, else the billed prompt total),
/// falling back to the untiered base entry.
pub fn calculate_cost(
    costs: &[ModelCost],
    usage: &TokenCounts,
    context_tokens: Option<u64>,
) -> f64 {
    let context = context_tokens.unwrap_or_else(|| {
        usage
            .input
            .saturating_add(usage.cache_read)
            .saturating_add(usage.cache_write)
    });
    let tier = costs
        .iter()
        .filter(|cost| cost.context_size.is_some_and(|size| context > size))
        .max_by_key(|cost| cost.context_size.unwrap_or(0));
    let cost = tier.or_else(|| costs.iter().find(|cost| cost.context_size.is_none()));
    let Some(cost) = cost else {
        return 0.0;
    };
    (usage.input as f64 * live_price(cost.input)
        + (usage.output.saturating_add(usage.reasoning)) as f64 * live_price(cost.output)
        + usage.cache_read as f64 * live_price(cost.cache_read)
        + usage.cache_write as f64 * live_price(cost.cache_write))
        / 1_000_000.0
}

/// Upstream `SessionUsage.Recorded`: context-sized stored tokens plus
/// billed-accurate cost (provider-reported cost, including zero, wins).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Recorded {
    pub tokens: TokenCounts,
    pub cost: f64,
}

pub fn record(usage: &Usage, costs: &[ModelCost]) -> Recorded {
    let billed = billed_tokens(usage);
    let context_tokens = usage.context_tokens;
    let cost = if usage.cost_from_provider {
        live_price(usage.cost)
    } else {
        calculate_cost(costs, &billed, context_tokens)
    };
    Recorded {
        tokens: billed.context_sized(context_tokens),
        cost,
    }
}

pub fn add(left: &Recorded, right: &Recorded) -> Recorded {
    Recorded {
        tokens: left.tokens.add(&right.tokens),
        cost: left.cost + right.cost,
    }
}

fn costs_from_info(info: &crate::plugins::ModelInfoLite) -> Vec<ModelCost> {
    info.cost
        .iter()
        .map(ModelCost::from_spec)
        .collect::<Vec<_>>()
}

fn env_costs(model: &str) -> Vec<ModelCost> {
    let pricing = stark_providers::pricing_for(model);
    vec![ModelCost {
        input: pricing.input,
        output: pricing.output,
        cache_read: pricing.cached_input,
        cache_write: pricing.cache_write_input,
        context_size: None,
    }]
}

/// Resolve catalog pricing for a `provider/model#variant` or bare model id,
/// falling back to the `STARK_PRICING_*` overrides.
pub fn resolve_model_costs(
    harness_root: &Path,
    model: &str,
    fallback_provider: &str,
) -> Vec<ModelCost> {
    let info = crate::plugins::resolve_model_info_for(harness_root, model, fallback_provider);
    let costs = costs_from_info(&info);
    if costs.is_empty() {
        env_costs(model)
    } else {
        costs
    }
}

/// Resolve catalog pricing for separate provider/model/variant ids.
pub fn resolve_model_costs_for(
    harness_root: &Path,
    provider_id: &str,
    model_id: &str,
    variant: Option<&str>,
) -> Vec<ModelCost> {
    let parts = crate::plugins::ModelRefParts {
        provider_id: provider_id.to_string(),
        id: model_id.to_string(),
        variant: variant.map(str::to_string),
    };
    let info = crate::plugins::resolve_model_info(harness_root, &parts);
    let costs = costs_from_info(&info);
    if costs.is_empty() {
        env_costs(&format!("{provider_id}/{model_id}"))
    } else {
        costs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tiered_costs() -> Vec<ModelCost> {
        vec![
            ModelCost {
                input: 3.0,
                output: 15.0,
                cache_read: 0.3,
                cache_write: 3.75,
                context_size: None,
            },
            ModelCost {
                input: 6.0,
                output: 22.5,
                cache_read: 0.6,
                cache_write: 7.5,
                context_size: Some(200_000),
            },
        ]
    }

    #[test]
    fn prices_tokens_from_catalog_and_keeps_provider_zero() {
        let costs = vec![ModelCost {
            input: 1.0,
            output: 2.0,
            cache_read: 0.0,
            cache_write: 0.0,
            context_size: None,
        }];
        let catalog = record(
            &Usage {
                input_tokens: 1_000_000,
                ..Default::default()
            },
            &costs,
        );
        assert_eq!(catalog.tokens.input, 1_000_000);
        assert!((catalog.cost - 1.0).abs() < 1e-12);

        let covered = record(
            &Usage {
                input_tokens: 1_000_000,
                cost: 0.0,
                cost_from_provider: true,
                ..Default::default()
            },
            &costs,
        );
        assert_eq!(covered.tokens.input, 1_000_000);
        assert_eq!(covered.cost, 0.0);
    }

    #[test]
    fn context_sized_tokens_keep_billed_cost_and_select_tiers() {
        let costs = tiered_costs();
        // Anthropic server-side fallback: two 120k iterations sum to 240k billed
        // input, while contextTokens is 120k.
        let fallback = record(
            &Usage {
                input_tokens: 240_000,
                cached_tokens: 200_000,
                output_tokens: 1_000,
                context_tokens: Some(120_000),
                ..Default::default()
            },
            &costs,
        );
        assert_eq!(
            fallback.tokens,
            TokenCounts {
                input: 20_000,
                output: 1_000,
                reasoning: 0,
                cache_read: 100_000,
                cache_write: 0,
            }
        );
        assert!((fallback.cost - 0.195).abs() < 1e-10, "{}", fallback.cost);

        // Google Interactions raw_prompt_token: contextTokens exceeds billed
        // prompt tokens; input is adjusted, tier selected by contextTokens.
        let google = record(
            &Usage {
                input_tokens: 60_000,
                cached_tokens: 50_000,
                output_tokens: 1_000,
                context_tokens: Some(250_000),
                ..Default::default()
            },
            &costs,
        );
        assert_eq!(
            google.tokens,
            TokenCounts {
                input: 200_000,
                output: 1_000,
                reasoning: 0,
                cache_read: 50_000,
                cache_write: 0,
            }
        );
        assert!((google.cost - 0.1125).abs() < 1e-10, "{}", google.cost);

        let long_context = record(
            &Usage {
                input_tokens: 240_000,
                cached_tokens: 200_000,
                output_tokens: 1_000,
                ..Default::default()
            },
            &costs,
        );
        assert_eq!(long_context.tokens.input, 40_000);
        assert_eq!(long_context.tokens.cache_read, 200_000);
        assert!((long_context.cost - 0.3825).abs() < 1e-10);
    }

    #[test]
    fn step_usage_scales_cache_read_and_write_proportionally() {
        let costs = vec![
            ModelCost {
                input: 1.0,
                output: 2.0,
                cache_read: 0.1,
                cache_write: 0.5,
                context_size: None,
            },
            ModelCost {
                input: 3.0,
                output: 4.0,
                cache_read: 0.2,
                cache_write: 0.6,
                context_size: Some(200_000),
            },
        ];
        let recorded = record(
            &Usage {
                input_tokens: 180_650,
                cached_tokens: 180_000,
                cache_write_tokens: 500,
                output_tokens: 220,
                context_tokens: Some(90_050),
                ..Default::default()
            },
            &costs,
        );
        assert_eq!(
            recorded.tokens,
            TokenCounts {
                input: 75,
                output: 220,
                reasoning: 0,
                cache_read: 89_726,
                cache_write: 249,
            }
        );
        // Billed at the standard tier from the full billed breakdown.
        assert!((recorded.cost - 0.01884).abs() < 1e-10, "{}", recorded.cost);
    }

    #[test]
    fn malformed_cost_fields_are_zero_and_ineligible_tier_has_no_cost() {
        let malformed = [ModelCost {
            input: f64::NAN,
            output: 15.0,
            cache_read: 0.0,
            cache_write: 0.0,
            context_size: None,
        }];
        let usage = TokenCounts {
            input: 1_000_000,
            output: 100_000,
            ..Default::default()
        };
        assert!((calculate_cost(&malformed, &usage, None) - 1.5).abs() < 1e-12);

        let tier_only = [ModelCost {
            input: 3.0,
            output: 4.0,
            cache_read: 0.2,
            cache_write: 0.6,
            context_size: Some(100),
        }];
        let small = TokenCounts {
            input: 80,
            output: 10,
            reasoning: 2,
            cache_read: 20,
            cache_write: 0,
        };
        assert_eq!(calculate_cost(&tier_only, &small, None), 0.0);
    }

    #[test]
    fn resolves_configured_and_env_costs() {
        let dir = tempfile::tempdir().unwrap();
        let config_dir = dir.path().join(".deep_agents/config");
        std::fs::create_dir_all(&config_dir).unwrap();
        stark_config::ConfigStore::open(dir.path())
            .write_providers(&stark_config::ProvidersFile::builtin())
            .unwrap();
        let mut providers: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".deep_agents/config/providers.json"))
                .unwrap(),
        )
        .unwrap();
        providers["providers"]["opencode"]["models"]["flash"]["cost"] = serde_json::json!({
            "input": 1.25,
            "output": 5.0,
            "cache": {"read": 0.1, "write": 1.0}
        });
        std::fs::write(
            config_dir.join("providers.json"),
            serde_json::to_string_pretty(&providers).unwrap(),
        )
        .unwrap();
        let file = stark_config::ConfigStore::open(dir.path()).providers();
        assert_eq!(file.providers["opencode"].models["flash"].cost.len(), 1);
        let costs = resolve_model_costs(dir.path(), "opencode/deepseek-v4.1-flash", "opencode");
        assert_eq!(costs.len(), 1);
        assert_eq!(costs[0].input, 1.25);
        assert_eq!(costs[0].cache_write, 1.0);
        assert_eq!(costs[0].context_size, None);

        let fallback = resolve_model_costs(dir.path(), "unknown-model", "missing");
        assert_eq!(fallback.len(), 1);
        assert_eq!(fallback[0].context_size, None);
    }
}
