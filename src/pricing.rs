//! API token pricing estimator (USD per 1M tokens) for API-key-billed workers.
//!
//! - `cli-bridge` workers use the user's own CLI subscription -> $0.00 API key spend.
//! - `local` workers (Ollama, LM Studio, llama.cpp, vLLM) run locally -> $0.00.
//! - If an upstream provider (such as OpenRouter) returns an exact `usage.cost` in USD, that
//!   figure is used directly (`estimated = false`); otherwise we estimate from public list prices.

#[derive(Debug, Clone, Copy)]
pub struct ModelPrice {
    pub input_per_mtok: f64,
    pub output_per_mtok: f64,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct CostEstimate {
    pub usd: f64,
    /// Estimated USD saved on this call thanks to prompt caching (compared to full uncached input).
    pub saved_usd: f64,
    #[allow(dead_code)]
    pub estimated: bool,
    #[allow(dead_code)]
    pub known_model: bool,
}

/// Normalize a model name such as `anthropic/claude-sonnet-4-6:beta` -> `claude-sonnet-4-6`.
fn normalize_model(raw: &str) -> String {
    let trimmed = raw.trim().to_ascii_lowercase();
    let no_provider = trimmed.rsplit('/').next().unwrap_or(&trimmed);
    let no_tag = no_provider.split(':').next().unwrap_or(no_provider);
    no_tag.to_string()
}

/// Look up published list pricing (USD / 1M input & output tokens) for common API models.
pub fn lookup_price(model: &str) -> Option<ModelPrice> {
    let m = normalize_model(model);
    if m.is_empty() {
        return None;
    }

    // Order matters: more specific variants before broader prefixes.
    const TABLE: &[(&str, f64, f64)] = &[
        // Anthropic Claude
        ("claude-opus-4-6", 5.0, 25.0),
        ("claude-opus-4-5", 5.0, 25.0),
        ("claude-opus-4-1", 15.0, 75.0),
        ("claude-opus-4", 15.0, 75.0),
        ("claude-3-opus", 15.0, 75.0),
        ("claude-sonnet-4", 3.0, 15.0),
        ("claude-3-7-sonnet", 3.0, 15.0),
        ("claude-3-5-sonnet", 3.0, 15.0),
        ("claude-3.5-sonnet", 3.0, 15.0),
        ("claude-haiku-4-5", 1.0, 5.0),
        ("claude-haiku-4", 1.0, 5.0),
        ("claude-3-5-haiku", 0.80, 4.0),
        ("claude-3.5-haiku", 0.80, 4.0),
        ("claude-3-haiku", 0.25, 1.25),
        // OpenAI GPT-5 & reasoning
        ("gpt-5-pro", 15.0, 120.0),
        ("gpt-5-nano", 0.05, 0.40),
        ("gpt-5-mini", 0.25, 2.0),
        ("gpt-5", 1.25, 10.0),
        ("gpt-4.1-nano", 0.10, 0.40),
        ("gpt-4.1-mini", 0.40, 1.60),
        ("gpt-4.1", 2.0, 8.0),
        ("gpt-4o-mini", 0.15, 0.60),
        ("gpt-4o", 2.50, 10.0),
        ("o4-mini", 1.10, 4.40),
        ("o3-mini", 1.10, 4.40),
        ("o3-pro", 20.0, 80.0),
        ("o3", 2.0, 8.0),
        ("o1-mini", 1.10, 4.40),
        ("o1", 15.0, 60.0),
        // Google Gemini
        ("gemini-2.5-pro", 1.25, 10.0),
        ("gemini-2.5-flash-lite", 0.10, 0.40),
        ("gemini-2.5-flash", 0.30, 2.50),
        ("gemini-2.0-flash-lite", 0.075, 0.30),
        ("gemini-2.0-flash", 0.10, 0.40),
        ("gemini-1.5-pro", 1.25, 5.0),
        ("gemini-1.5-flash", 0.075, 0.30),
        // DeepSeek
        ("deepseek-reasoner", 0.55, 2.19),
        ("deepseek-r1", 0.55, 2.19),
        ("deepseek-chat", 0.27, 1.10),
        ("deepseek-v3", 0.27, 1.10),
        // xAI Grok
        ("grok-4-fast", 0.20, 0.50),
        ("grok-4", 3.0, 15.0),
        ("grok-3-mini", 0.30, 0.50),
        ("grok-3", 3.0, 15.0),
        // Hosted open-weight models (Groq / OpenRouter / Together averages)
        ("llama-3.3-70b", 0.59, 0.79),
        ("llama-3.1-70b", 0.59, 0.79),
        ("llama-3.1-8b", 0.05, 0.08),
        ("qwen-2.5-coder-32b", 0.20, 0.60),
        ("qwen2.5-coder", 0.20, 0.60),
        ("qwen3-coder", 0.30, 1.20),
        ("mistral-large", 2.0, 6.0),
        ("codestral", 0.30, 0.90),
    ];

    for (needle, inp, out) in TABLE {
        if m.starts_with(needle) || m.contains(needle) {
            return Some(ModelPrice {
                input_per_mtok: *inp,
                output_per_mtok: *out,
            });
        }
    }
    None
}

/// Compute USD spend for a single worker call (without cache breakdown).
/// Returns `$0.00` for `cli-bridge` (subscription) and `local` (Ollama/LM Studio) workers.
pub fn compute_cost(
    worker_type: &str,
    model: &str,
    prompt_tokens: u64,
    completion_tokens: u64,
    provider_reported_usd: Option<f64>,
) -> CostEstimate {
    compute_cost_with_cache(
        worker_type,
        model,
        prompt_tokens,
        0,
        0,
        completion_tokens,
        provider_reported_usd,
    )
}

/// Compute USD spend and estimated cache savings for a single worker call.
/// `prompt_tokens` is total input tokens (including cached reads and cache writes).
pub fn compute_cost_with_cache(
    worker_type: &str,
    model: &str,
    prompt_tokens: u64,
    cache_read_tokens: u64,
    cache_write_tokens: u64,
    completion_tokens: u64,
    provider_reported_usd: Option<f64>,
) -> CostEstimate {
    if worker_type == "cli-bridge" || worker_type == "local" {
        return CostEstimate {
            usd: 0.0,
            saved_usd: 0.0,
            estimated: false,
            known_model: true,
        };
    }
    let price = lookup_price(model);
    let m = normalize_model(model);
    // Anthropic & Gemini charge ~0.10x for cache reads and ~1.25x for 5m cache creation writes;
    // OpenAI charges ~0.25x–0.50x for cached prompt tokens (0x write surcharge).
    let (read_mult, write_mult) = if m.starts_with("gpt-") || m.starts_with("o1") || m.starts_with("o3") || m.starts_with("o4") {
        (0.25, 1.0)
    } else {
        (0.10, 1.25)
    };
    let saved_usd = price
        .map(|p| {
            let saved_read = (cache_read_tokens as f64 / 1_000_000.0) * p.input_per_mtok * (1.0 - read_mult);
            let write_extra = (cache_write_tokens as f64 / 1_000_000.0) * p.input_per_mtok * (write_mult - 1.0);
            (saved_read - write_extra).max(0.0)
        })
        .unwrap_or(0.0);

    if let Some(exact) = provider_reported_usd.filter(|v| v.is_finite() && *v >= 0.0) {
        return CostEstimate {
            usd: exact,
            saved_usd,
            estimated: false,
            known_model: true,
        };
    }
    if prompt_tokens == 0 && completion_tokens == 0 {
        return CostEstimate::default();
    }
    match price {
        Some(p) => {
            let cached_total = cache_read_tokens.saturating_add(cache_write_tokens);
            let uncached_input = prompt_tokens.saturating_sub(cached_total);
            let usd = (uncached_input as f64 / 1_000_000.0) * p.input_per_mtok
                + (cache_read_tokens as f64 / 1_000_000.0) * p.input_per_mtok * read_mult
                + (cache_write_tokens as f64 / 1_000_000.0) * p.input_per_mtok * write_mult
                + (completion_tokens as f64 / 1_000_000.0) * p.output_per_mtok;
            CostEstimate {
                usd,
                saved_usd,
                estimated: true,
                known_model: true,
            }
        }
        None => CostEstimate {
            usd: 0.0,
            saved_usd: 0.0,
            estimated: true,
            known_model: false,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pricing_estimates_major_api_models_and_zeroes_cli_local() {
        let sonnet = compute_cost("api", "anthropic/claude-sonnet-4-6", 100_000, 10_000, None);
        assert!(sonnet.known_model && sonnet.estimated);
        // 0.1M * $3 + 0.01M * $15 = $0.30 + $0.15 = $0.45
        assert!((sonnet.usd - 0.45).abs() < 1e-6, "got {}", sonnet.usd);

        let exact = compute_cost("api", "unknown/model", 500, 500, Some(0.0123));
        assert!(!exact.estimated && (exact.usd - 0.0123).abs() < 1e-9);

        let cli = compute_cost("cli-bridge", "claude", 50_000, 5_000, None);
        assert_eq!(cli.usd, 0.0);

        let local = compute_cost("local", "qwen2.5-coder:14b", 50_000, 5_000, None);
        assert_eq!(local.usd, 0.0);

        // Prompt caching discount: 100k total input where 90k are cache reads on Claude Sonnet ($3/M input)
        // Uncached: 10k * $3/M = $0.03; Cache read: 90k * $0.30/M = $0.027 -> total input = $0.057, saved = $0.243
        let cached = compute_cost_with_cache("api", "claude-sonnet-4-6", 100_000, 90_000, 0, 0, None);
        assert!((cached.usd - 0.057).abs() < 1e-6, "got {}", cached.usd);
        assert!((cached.saved_usd - 0.243).abs() < 1e-6, "got {}", cached.saved_usd);
    }
}
