//! Public per-million-token model price catalog and request cost estimator.
//!
//! Reads CodexHost's local pricing catalog (`~/.codexhost/pricing/models-dev.json`) strictly
//! read-only when present, falling back to a built-in table of common Google/Anthropic/OpenAI
//! models so cost estimation remains functional offline and in isolated test environments.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Read as _;
use std::path::{Path, PathBuf};

use serde_json::Value;

/// Maximum `models-dev.json` file size accepted before reading into memory (8 MiB, R-007 P1-3).
const MAX_PRICING_FILE_BYTES: u64 = 8 * 1024 * 1024;

/// Per-million-token USD pricing for one model.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelPrice {
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

/// Normalized usage request record priced by [`ModelPriceCatalog`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct PricedUsageRequest {
    pub model: Option<String>,
    pub provider: Option<String>,
    /// Total input tokens (`uncached + cached_read + cached_write`).
    pub input_tokens: u64,
    pub cached_read_tokens: Option<u64>,
    pub cached_write_tokens: Option<u64>,
    pub output_tokens: u64,
}

/// Itemized cost estimation result in micro-USD (`1_000_000` = `$1.00`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CostEstimate {
    pub total_cost_micros: Option<u64>,
    pub input_cost_micros: Option<u64>,
    pub cache_read_cost_micros: Option<u64>,
    pub cache_write_cost_micros: Option<u64>,
    pub output_cost_micros: Option<u64>,
    pub priced_requests: u32,
    pub unpriced_models: Vec<String>,
    pub table_source: String,
}

#[derive(Debug, Clone)]
struct CatalogEntry {
    price: ModelPrice,
    canonical_is_self: bool,
    canonical_target: Option<String>,
}

#[derive(Debug, Clone)]
struct ModelListing {
    provider: String,
    entry: CatalogEntry,
}

/// Model price catalog supporting CodexHost's compact `models-dev.json` format plus built-in fallback.
#[derive(Debug, Clone)]
pub struct ModelPriceCatalog {
    providers: HashMap<String, HashMap<String, CatalogEntry>>,
    listings: HashMap<String, Vec<ModelListing>>,
    folded_ids: HashMap<String, Vec<String>>,
    vendors: HashSet<String>,
    source_label: String,
}

impl Default for ModelPriceCatalog {
    fn default() -> Self {
        Self::builtin()
    }
}

impl ModelPriceCatalog {
    /// Loads `~/.codexhost/pricing/models-dev.json` read-only if available, layered over built-in
    /// fallback prices; never creates or modifies files under `~/.codexhost`.
    pub fn load_default() -> Self {
        if let Some(path) = default_models_dev_path()
            && let Ok(catalog) = Self::from_models_dev_file(&path)
        {
            return catalog;
        }
        Self::builtin()
    }

    /// Parses a CodexHost compact `models-dev.json` file read-only with a strict pre-read size cap.
    pub fn from_models_dev_file(path: &Path) -> Result<Self, String> {
        let meta = std::fs::metadata(path).map_err(|e| e.to_string())?;
        if meta.len() > MAX_PRICING_FILE_BYTES {
            return Err("models-dev catalog exceeds maximum allowed size".to_string());
        }
        let file = std::fs::File::open(path).map_err(|e| e.to_string())?;
        let mut raw = String::new();
        file.take(MAX_PRICING_FILE_BYTES + 1)
            .read_to_string(&mut raw)
            .map_err(|e| e.to_string())?;
        if (raw.len() as u64) > MAX_PRICING_FILE_BYTES {
            return Err("models-dev catalog exceeds maximum allowed size".to_string());
        }
        Self::from_models_dev_json(&raw, "models-dev.json")
    }

    /// Parses a CodexHost compact `models-dev.json` JSON string and merges built-in fallback prices
    /// for any missing models without overwriting catalog entries.
    pub fn from_models_dev_json(raw: &str, source_label: &str) -> Result<Self, String> {
        let root: Value = serde_json::from_str(raw).map_err(|e| e.to_string())?;
        let providers_obj = root
            .get("providers")
            .and_then(Value::as_object)
            .ok_or_else(|| "models-dev catalog missing providers object".to_string())?;

        let mut providers: HashMap<String, HashMap<String, CatalogEntry>> = HashMap::new();
        for (provider_id, models_val) in providers_obj {
            let Some(models_obj) = models_val.as_object() else {
                continue;
            };
            let provider_map = providers.entry(provider_id.clone()).or_default();
            for (model_id, entry_val) in models_obj {
                if let Some(entry) = parse_compact_entry(entry_val) {
                    provider_map.insert(model_id.clone(), entry);
                }
            }
        }
        if providers.is_empty() {
            return Err("models-dev catalog contained zero priced models".to_string());
        }
        // Fill any missing built-in fallback models without overriding live models-dev entries.
        for (provider, model, entry) in builtin_entries() {
            providers
                .entry(provider.to_string())
                .or_default()
                .entry(model.to_string())
                .or_insert(entry);
        }
        Ok(Self::build_indexes(providers, source_label.to_string()))
    }

    /// Creates a self-contained fallback catalog for offline/test environments.
    pub fn builtin() -> Self {
        let mut providers: HashMap<String, HashMap<String, CatalogEntry>> = HashMap::new();
        for (provider, model, entry) in builtin_entries() {
            providers
                .entry(provider.to_string())
                .or_default()
                .insert(model.to_string(), entry);
        }
        Self::build_indexes(providers, "内置定价表".to_string())
    }

    pub fn source_label(&self) -> &str {
        &self.source_label
    }

    fn build_indexes(
        providers: HashMap<String, HashMap<String, CatalogEntry>>,
        source_label: String,
    ) -> Self {
        let mut listings: HashMap<String, Vec<ModelListing>> = HashMap::new();
        let mut folded_ids: HashMap<String, Vec<String>> = HashMap::new();
        let mut vendors: HashSet<String> = HashSet::new();

        for (provider, models) in &providers {
            for (model_id, entry) in models {
                if entry.canonical_is_self {
                    vendors.insert(provider.clone());
                } else if let Some(ref target) = entry.canonical_target
                    && let Some((vendor, _)) = target.split_once('/')
                {
                    vendors.insert(vendor.to_string());
                }
                listings
                    .entry(model_id.clone())
                    .or_default()
                    .push(ModelListing {
                        provider: provider.clone(),
                        entry: entry.clone(),
                    });
                let folded = model_id.to_ascii_lowercase();
                let ids = folded_ids.entry(folded).or_default();
                if !ids.contains(model_id) {
                    ids.push(model_id.clone());
                }
            }
        }

        Self {
            providers,
            listings,
            folded_ids,
            vendors,
            source_label,
        }
    }

    /// Resolves the price of `raw_model` (optionally scoped to `provider`).
    ///
    /// Lookup precedence (R-007 P1-6):
    /// 1. Exact full model ID match FIRST (preserving genuine model names like `qwen-max`),
    ///    scoped to explicit/inferred provider then unscoped.
    /// 2. Only when exact full ID misses, strip effort/thinking/date suffixes and try version
    ///    dot/dash spellings (`4.6` <-> `4-6`).
    pub fn find(&self, raw_model: &str, provider: Option<&str>) -> Option<ModelPrice> {
        let trimmed = raw_model.trim();
        if trimmed.is_empty() {
            return None;
        }
        let (explicit_provider, raw_model_part) = match trimmed.split_once('/') {
            Some((prov, rest)) if !prov.trim().is_empty() && !rest.trim().is_empty() => {
                (Some(prov.trim().to_ascii_lowercase()), rest.trim())
            }
            _ => (None, trimmed),
        };
        let (norm_model, inferred_provider) = normalize_usage_model(trimmed);
        let effective_provider = provider
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or(explicit_provider.as_deref())
            .or(inferred_provider.as_deref());

        // 1. Exact full model ID match first (before stripping `-max` / effort / date suffixes).
        if let Some(price) = self.find_spelled(raw_model_part, effective_provider) {
            return Some(price);
        }
        if effective_provider.is_some()
            && let Some(price) = self.find_spelled(raw_model_part, None)
        {
            return Some(price);
        }

        // 2. Normalized & suffix-stripped fallback candidates.
        let candidates = price_name_candidates(&norm_model);
        for name in &candidates {
            if let Some(price) = self.find_spelled(name, effective_provider) {
                return Some(price);
            }
        }
        if effective_provider.is_some() {
            for name in &candidates {
                if let Some(price) = self.find_spelled(name, None) {
                    return Some(price);
                }
            }
        }
        None
    }

    fn find_spelled(&self, model: &str, provider: Option<&str>) -> Option<ModelPrice> {
        if let Some(exact) = self.find_exact(model, provider) {
            return Some(exact);
        }
        let mut found: Option<ModelPrice> = None;
        if let Some(ids) = self.folded_ids.get(&model.to_ascii_lowercase()) {
            for catalog_id in ids {
                if catalog_id == model {
                    continue;
                }
                let Some(candidate) = self.find_exact(catalog_id, provider) else {
                    continue;
                };
                if let Some(prev) = found
                    && !same_price(prev, candidate)
                {
                    return None;
                }
                found = Some(candidate);
            }
        }
        found
    }

    fn find_exact(&self, model: &str, provider: Option<&str>) -> Option<ModelPrice> {
        if let Some(prov) = provider
            && let Some(entry) = self.providers.get(prov).and_then(|m| m.get(model))
        {
            return Some(self.resolve_entry_price(entry));
        }

        let listings = self.listings.get(model)?;
        if listings.len() == 1 && listings[0].entry.canonical_target.is_none() {
            return Some(listings[0].entry.price);
        }

        let mut officials: HashMap<String, Option<ModelPrice>> = HashMap::new();
        for listing in listings {
            if listing.entry.canonical_is_self {
                officials.insert(
                    format!("{}/{}", listing.provider, model),
                    Some(listing.entry.price),
                );
            } else if let Some(ref target) = listing.entry.canonical_target {
                let resolved = self.resolve_canonical_target(target);
                officials.insert(resolved.0, resolved.1);
            }
        }

        let vendor_names: HashSet<&str> = officials
            .keys()
            .filter_map(|id| id.split_once('/').map(|(v, _)| v))
            .collect();
        if vendor_names.len() == 1
            && let Some(&vendor) = vendor_names.iter().next()
            && let Some(listing) = listings.iter().find(|l| l.provider == vendor)
        {
            return Some(listing.entry.price);
        }

        if officials.is_empty() {
            return self.vendor_price(listings);
        }
        if officials.len() != 1 {
            return None;
        }
        let (official_id, official_price) = officials.into_iter().next()?;
        if let Some(price) = official_price {
            return Some(price);
        }
        let (official_provider, _) = official_id.split_once('/')?;
        listings
            .iter()
            .find(|l| l.provider == official_provider)
            .map(|l| l.entry.price)
    }

    fn resolve_entry_price(&self, entry: &CatalogEntry) -> ModelPrice {
        if entry.price.input == 0.0
            && entry.price.output == 0.0
            && let Some(ref target) = entry.canonical_target
            && let (_, Some(target_price)) = self.resolve_canonical_target(target)
        {
            return target_price;
        }
        entry.price
    }

    fn resolve_canonical_target(&self, start: &str) -> (String, Option<ModelPrice>) {
        let mut seen = HashSet::new();
        let mut current = start.to_string();
        while seen.insert(current.clone()) {
            let Some((prov, model)) = current.split_once('/') else {
                return (current, None);
            };
            let Some(entry) = self.providers.get(prov).and_then(|m| m.get(model)) else {
                return (current, None);
            };
            if entry.canonical_is_self {
                return (current, Some(entry.price));
            }
            if let Some(ref next) = entry.canonical_target {
                if next == &current {
                    return (current, Some(entry.price));
                }
                current = next.clone();
                continue;
            }
            return (current, Some(entry.price));
        }
        (current, None)
    }

    fn vendor_price(&self, listings: &[ModelListing]) -> Option<ModelPrice> {
        let mut found: Option<ModelPrice> = None;
        for listing in listings {
            if !self.vendors.contains(&listing.provider) {
                continue;
            }
            if let Some(prev) = found
                && !same_price(prev, listing.entry.price)
            {
                return None;
            }
            found = Some(listing.entry.price);
        }
        found
    }

    /// Estimates itemized USD cost (in micro-USD) across `requests`.
    ///
    /// Matches CodexHost's honest accounting:
    /// - A request with missing model or unpriced model (or non-zero cache tokens lacking cache
    ///   price) is skipped and its model name recorded in `unpriced_models`.
    /// - If zero requests could be priced, `total_cost_micros` stays `None`.
    pub fn estimate_requests(&self, requests: &[PricedUsageRequest]) -> CostEstimate {
        let mut input_usd = 0.0_f64;
        let mut cache_read_usd = 0.0_f64;
        let mut cache_write_usd = 0.0_f64;
        let mut output_usd = 0.0_f64;
        let mut priced_requests = 0u32;
        let mut unpriced_models = BTreeSet::new();

        for req in requests {
            let Some(raw_model) = req.model.as_deref().map(str::trim).filter(|s| !s.is_empty())
            else {
                continue;
            };
            let cache_read = req.cached_read_tokens.unwrap_or(0);
            let cache_write = req.cached_write_tokens.unwrap_or(0);
            let Some(price) = self.find(raw_model, req.provider.as_deref()) else {
                unpriced_models.insert(raw_model.to_string());
                continue;
            };
            if (cache_read > 0 && price.cache_read.is_none())
                || (cache_write > 0 && price.cache_write.is_none())
            {
                unpriced_models.insert(raw_model.to_string());
                continue;
            }

            let uncached_input = req
                .input_tokens
                .saturating_sub(cache_read.saturating_add(cache_write));
            input_usd += (uncached_input as f64 * price.input) / 1_000_000.0;
            cache_read_usd += (cache_read as f64 * price.cache_read.unwrap_or(0.0)) / 1_000_000.0;
            cache_write_usd +=
                (cache_write as f64 * price.cache_write.unwrap_or(0.0)) / 1_000_000.0;
            output_usd += (req.output_tokens as f64 * price.output) / 1_000_000.0;
            priced_requests = priced_requests.saturating_add(1);
        }

        if priced_requests == 0 {
            return CostEstimate {
                total_cost_micros: None,
                input_cost_micros: None,
                cache_read_cost_micros: None,
                cache_write_cost_micros: None,
                output_cost_micros: None,
                priced_requests: 0,
                unpriced_models: unpriced_models.into_iter().collect(),
                table_source: self.source_label.clone(),
            };
        }

        let input_m = usd_to_micros(input_usd);
        let cache_read_m = usd_to_micros(cache_read_usd);
        let cache_write_m = usd_to_micros(cache_write_usd);
        let output_m = usd_to_micros(output_usd);
        let total_m = usd_to_micros(input_usd + cache_read_usd + cache_write_usd + output_usd);

        CostEstimate {
            total_cost_micros: Some(total_m),
            input_cost_micros: Some(input_m),
            cache_read_cost_micros: Some(cache_read_m),
            cache_write_cost_micros: Some(cache_write_m),
            output_cost_micros: Some(output_m),
            priced_requests,
            unpriced_models: unpriced_models.into_iter().collect(),
            table_source: self.source_label.clone(),
        }
    }
}

fn usd_to_micros(usd: f64) -> u64 {
    if !usd.is_finite() || usd <= 0.0 {
        0
    } else {
        (usd * 1_000_000.0).round().clamp(0.0, u64::MAX as f64) as u64
    }
}

fn same_price(left: ModelPrice, right: ModelPrice) -> bool {
    left.input == right.input
        && left.output == right.output
        && left.cache_read == right.cache_read
        && left.cache_write == right.cache_write
}

fn non_neg_f64(val: Option<&Value>) -> Option<f64> {
    let n = val?.as_f64()?;
    (n.is_finite() && n >= 0.0).then_some(n)
}

fn parse_compact_entry(val: &Value) -> Option<CatalogEntry> {
    let arr = val.as_array()?;
    if arr.len() < 2 || arr.len() > 5 {
        return None;
    }
    let input = non_neg_f64(arr.first())?;
    let output = non_neg_f64(arr.get(1))?;
    let cache_read = match arr.get(2) {
        None | Some(Value::Null) => None,
        other => Some(non_neg_f64(other)?),
    };
    let cache_write = match arr.get(3) {
        None | Some(Value::Null) => None,
        other => Some(non_neg_f64(other)?),
    };
    let (canonical_is_self, canonical_target) = match arr.get(4) {
        Some(Value::Bool(true)) => (true, None),
        Some(Value::String(s)) if !s.trim().is_empty() => (false, Some(s.trim().to_string())),
        _ => (false, None),
    };
    Some(CatalogEntry {
        price: ModelPrice {
            input,
            output,
            cache_read,
            cache_write,
        },
        canonical_is_self,
        canonical_target,
    })
}

/// Normalizes an agy/Codex/Pi raw model identifier into `(normalized_model_id, inferred_provider)`,
/// matching CodexHost `normalizeAntigravityUsageModel`.
pub fn normalize_usage_model(raw: &str) -> (String, Option<String>) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return (String::new(), None);
    }
    let (explicit_provider, model_part) = match trimmed.split_once('/') {
        Some((prov, rest)) if !prov.trim().is_empty() && !rest.trim().is_empty() => {
            (Some(prov.trim().to_ascii_lowercase()), rest.trim())
        }
        _ => (None, trimmed),
    };

    let lower = model_part.to_ascii_lowercase();
    if lower.starts_with("claude-") {
        let stripped = strip_effort_suffix(model_part);
        let stripped = stripped
            .strip_suffix("-thinking")
            .unwrap_or(stripped)
            .to_string();
        return (
            stripped,
            explicit_provider.or_else(|| Some("anthropic".to_string())),
        );
    }
    if lower.starts_with("gemini-") {
        let stripped = strip_effort_suffix(model_part).to_string();
        return (
            stripped,
            explicit_provider.or_else(|| Some("google".to_string())),
        );
    }
    if lower.starts_with("gpt-") {
        let stripped = strip_effort_suffix(model_part).to_string();
        let inferred = if lower.starts_with("gpt-oss-") {
            None
        } else {
            Some("openai".to_string())
        };
        return (stripped, explicit_provider.or(inferred));
    }
    if lower.starts_with("o1") || lower.starts_with("o3") || lower.starts_with("o4") {
        let stripped = strip_effort_suffix(model_part).to_string();
        return (
            stripped,
            explicit_provider.or_else(|| Some("openai".to_string())),
        );
    }
    (model_part.to_string(), explicit_provider)
}

/// Returns `true` when `provider`/`model` uses implicit zero cache-write billing (Google Gemini & GPT).
pub fn has_implicit_zero_cache_write(model: Option<&str>, provider: Option<&str>) -> bool {
    if provider == Some("google") {
        return true;
    }
    model.is_some_and(|m| {
        let lower = m.to_ascii_lowercase();
        lower.starts_with("gemini-") || lower.starts_with("gpt-")
    })
}

fn strip_effort_suffix(s: &str) -> &str {
    for suffix in ["-minimal", "-low", "-medium", "-high", "-xhigh", "-max"] {
        if let Some(rest) = s.strip_suffix(suffix)
            && !rest.is_empty()
        {
            return rest;
        }
    }
    s
}

fn strip_date_suffix(s: &str) -> &str {
    let bytes = s.as_bytes();
    // `-YYYYMMDD` (9 bytes)
    if bytes.len() > 9
        && bytes[bytes.len() - 9] == b'-'
        && bytes[bytes.len() - 8..].iter().all(u8::is_ascii_digit)
    {
        return &s[..bytes.len() - 9];
    }
    // `-YYYY-MM-DD` (11 bytes)
    if bytes.len() > 11
        && bytes[bytes.len() - 11] == b'-'
        && bytes[bytes.len() - 10..bytes.len() - 6]
            .iter()
            .all(u8::is_ascii_digit)
        && bytes[bytes.len() - 6] == b'-'
        && bytes[bytes.len() - 5..bytes.len() - 3]
            .iter()
            .all(u8::is_ascii_digit)
        && bytes[bytes.len() - 3] == b'-'
        && bytes[bytes.len() - 2..].iter().all(u8::is_ascii_digit)
    {
        return &s[..bytes.len() - 11];
    }
    s
}

fn swap_version_dot_to_dash(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    for i in 0..bytes.len() {
        if bytes[i] == b'.'
            && i > 0
            && i + 1 < bytes.len()
            && bytes[i - 1].is_ascii_digit()
            && bytes[i + 1].is_ascii_digit()
        {
            out.push('-');
        } else {
            out.push(bytes[i] as char);
        }
    }
    out
}

fn swap_version_dash_to_dot(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = String::with_capacity(s.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'-' && i > 0 && i + 1 < bytes.len() {
            // Check 1-2 digits before and 1-2 digits after, not preceded/followed by another digit
            let mut left_digits = 0;
            while left_digits < i && bytes[i - 1 - left_digits].is_ascii_digit() {
                left_digits += 1;
            }
            let mut right_digits = 0;
            while i + 1 + right_digits < bytes.len()
                && bytes[i + 1 + right_digits].is_ascii_digit()
            {
                right_digits += 1;
            }
            if (1..=2).contains(&left_digits) && (1..=2).contains(&right_digits) {
                out.push('.');
                i += 1;
                continue;
            }
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

fn price_name_candidates(model: &str) -> Vec<String> {
    let mut seen = Vec::new();
    fn push_unique(seen: &mut Vec<String>, s: String) {
        if !s.is_empty() && !seen.contains(&s) {
            seen.push(s);
        }
    }
    push_unique(&mut seen, model.to_string());
    let no_effort = strip_effort_suffix(model);
    push_unique(&mut seen, no_effort.to_string());
    push_unique(&mut seen, strip_date_suffix(no_effort).to_string());
    let no_date = strip_date_suffix(model);
    push_unique(&mut seen, no_date.to_string());
    push_unique(&mut seen, strip_effort_suffix(no_date).to_string());

    let snapshot = seen.clone();
    for name in snapshot {
        push_unique(&mut seen, swap_version_dot_to_dash(&name));
        if strip_date_suffix(&name) == name {
            push_unique(&mut seen, swap_version_dash_to_dot(&name));
        }
    }
    seen
}

fn default_models_dev_path() -> Option<PathBuf> {
    #[cfg(windows)]
    let home = std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
        .or_else(|| {
            std::env::var_os("HOME")
                .map(PathBuf::from)
                .filter(|p| !p.as_os_str().is_empty() && p.is_absolute())
        })?;
    #[cfg(not(windows))]
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .filter(|p| !p.as_os_str().is_empty())?;
    let path = home
        .join(".codexhost")
        .join("pricing")
        .join("models-dev.json");
    path.is_file().then_some(path)
}

fn builtin_entry(
    input: f64,
    output: f64,
    cache_read: Option<f64>,
    cache_write: Option<f64>,
) -> CatalogEntry {
    CatalogEntry {
        price: ModelPrice {
            input,
            output,
            cache_read,
            cache_write,
        },
        canonical_is_self: true,
        canonical_target: None,
    }
}

fn builtin_entries() -> Vec<(&'static str, &'static str, CatalogEntry)> {
    vec![
        // Google Gemini (official rates verified from models-dev.json)
        (
            "google",
            "gemini-4-neon",
            builtin_entry(3.0, 15.0, Some(0.15), None),
        ),
        (
            "google",
            "gemini-4-carbon",
            builtin_entry(4.0, 20.0, Some(0.20), None),
        ),
        (
            "google",
            "gemini-4-hydrogen",
            builtin_entry(1.5, 7.5, Some(0.075), None),
        ),
        (
            "google",
            "gemini-helium",
            builtin_entry(1.5, 7.5, Some(0.075), None),
        ),
        (
            "google",
            "gemini-2.5-pro",
            builtin_entry(0.75, 3.75, Some(0.075), None),
        ),
        (
            "google",
            "gemini-2.5-flash",
            builtin_entry(0.30, 2.50, Some(0.03), None),
        ),
        (
            "google",
            "gemini-2.5-flash-lite",
            builtin_entry(0.10, 0.40, Some(0.01), None),
        ),
        (
            "google",
            "gemini-3.7-flash",
            builtin_entry(0.75, 3.75, Some(0.075), None),
        ),
        // Anthropic Claude
        (
            "anthropic",
            "claude-opus-5-5",
            builtin_entry(4.0, 20.0, Some(0.20), Some(5.0)),
        ),
        (
            "anthropic",
            "claude-sonnet-5-5",
            builtin_entry(2.0, 10.0, Some(0.10), Some(2.5)),
        ),
        (
            "anthropic",
            "claude-opus-4-6",
            builtin_entry(5.0, 25.0, Some(0.50), Some(6.25)),
        ),
        (
            "anthropic",
            "claude-sonnet-4-6",
            builtin_entry(3.0, 15.0, Some(0.30), Some(3.75)),
        ),
        (
            "anthropic",
            "claude-opus-4-5",
            builtin_entry(5.0, 25.0, Some(0.50), Some(6.25)),
        ),
        (
            "anthropic",
            "claude-sonnet-4-5",
            builtin_entry(3.0, 15.0, Some(0.30), Some(3.75)),
        ),
        (
            "anthropic",
            "claude-haiku-4-5",
            builtin_entry(1.0, 5.0, Some(0.10), Some(1.25)),
        ),
        // OpenAI / Codex
        (
            "openai",
            "gpt-5.3-codex",
            builtin_entry(1.75, 14.0, Some(0.175), None),
        ),
        (
            "openai",
            "gpt-5.4",
            builtin_entry(2.5, 15.0, Some(0.25), None),
        ),
        (
            "openai",
            "gpt-5.4-mini",
            builtin_entry(0.75, 4.5, Some(0.075), None),
        ),
        (
            "openai",
            "gpt-6.1-sol",
            builtin_entry(2.0, 10.0, Some(0.10), Some(2.5)),
        ),
        (
            "openai",
            "gpt-6.1-terra",
            builtin_entry(1.0, 5.0, Some(0.05), Some(1.25)),
        ),
        (
            "openai",
            "gpt-5.2",
            builtin_entry(1.75, 14.0, Some(0.175), None),
        ),
        (
            "openai",
            "gpt-4o",
            builtin_entry(2.5, 10.0, Some(1.25), None),
        ),
        (
            "openai",
            "gpt-4o-mini",
            builtin_entry(0.15, 0.60, Some(0.075), None),
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_effort_and_thinking_suffixes_and_infers_provider() {
        assert_eq!(
            normalize_usage_model("gemini-4-neon-high"),
            ("gemini-4-neon".into(), Some("google".into()))
        );
        assert_eq!(
            normalize_usage_model("claude-opus-5-5-thinking-high"),
            ("claude-opus-5-5".into(), Some("anthropic".into()))
        );
        assert_eq!(
            normalize_usage_model("gpt-5.3-codex-xhigh"),
            ("gpt-5.3-codex".into(), Some("openai".into()))
        );
    }

    #[test]
    fn estimates_itemized_cost_with_cache_read_and_write() {
        let catalog = ModelPriceCatalog::builtin();
        let reqs = vec![
            // Gemini 4 Neon: input=$3/M, output=$15/M, cache_read=$0.15/M
            // Total input = 100_000 (80_000 cached read + 20_000 uncached), output = 10_000
            // Input: 20k * 3 / 1M = $0.060 (60_000 micros)
            // Cache read: 80k * 0.15 / 1M = $0.012 (12_000 micros)
            // Output: 10k * 15 / 1M = $0.150 (150_000 micros)
            // Total: $0.222 (222_000 micros)
            PricedUsageRequest {
                model: Some("gemini-4-neon-high".into()),
                provider: None,
                input_tokens: 100_000,
                cached_read_tokens: Some(80_000),
                cached_write_tokens: Some(0),
                output_tokens: 10_000,
            },
            // Claude Sonnet 5.5: input=$2/M, output=$10/M, cache_read=$0.1/M, cache_write=$2.5/M
            // Total input = 50_000 (10k uncached, 20k read, 20k write), output = 5_000
            // Input: 10k * 2 / 1M = $0.020
            // Read: 20k * 0.1 / 1M = $0.002
            // Write: 20k * 2.5 / 1M = $0.050
            // Output: 5k * 10 / 1M = $0.050
            // Subtotal: $0.122 (122_000 micros)
            PricedUsageRequest {
                model: Some("claude-sonnet-5.5-thinking-medium".into()),
                provider: Some("anthropic".into()),
                input_tokens: 50_000,
                cached_read_tokens: Some(20_000),
                cached_write_tokens: Some(20_000),
                output_tokens: 5_000,
            },
        ];

        let est = catalog.estimate_requests(&reqs);
        assert_eq!(est.priced_requests, 2);
        assert!(est.unpriced_models.is_empty());
        assert_eq!(est.input_cost_micros, Some(80_000));
        assert_eq!(est.cache_read_cost_micros, Some(14_000));
        assert_eq!(est.cache_write_cost_micros, Some(50_000));
        assert_eq!(est.output_cost_micros, Some(200_000));
        assert_eq!(est.total_cost_micros, Some(344_000));
    }

    #[test]
    fn handles_unpriced_models_honestly_without_fabricating_zero() {
        let catalog = ModelPriceCatalog::builtin();
        let est_only_unknown = catalog.estimate_requests(&[PricedUsageRequest {
            model: Some("mystery-model-99".into()),
            provider: None,
            input_tokens: 10_000,
            cached_read_tokens: Some(0),
            cached_write_tokens: Some(0),
            output_tokens: 1_000,
        }]);
        assert_eq!(est_only_unknown.total_cost_micros, None);
        assert_eq!(est_only_unknown.unpriced_models, vec!["mystery-model-99"]);

        let est_mixed = catalog.estimate_requests(&[
            PricedUsageRequest {
                model: Some("gemini-4-neon".into()),
                provider: Some("google".into()),
                input_tokens: 10_000,
                cached_read_tokens: Some(0),
                cached_write_tokens: Some(0),
                output_tokens: 1_000,
            },
            PricedUsageRequest {
                model: Some("mystery-model-99".into()),
                provider: None,
                input_tokens: 5_000,
                cached_read_tokens: Some(0),
                cached_write_tokens: Some(0),
                output_tokens: 500,
            },
        ]);
        assert_eq!(est_mixed.priced_requests, 1);
        assert_eq!(est_mixed.total_cost_micros, Some(45_000));
        assert_eq!(est_mixed.unpriced_models, vec!["mystery-model-99"]);
    }

    #[test]
    fn parses_compact_models_dev_json_and_canonical_aliases() {
        let json = r#"{
            "fetchedAtMs": 1797661156400,
            "providers": {
                "google": {
                    "gemini-test-model": [2.0, 10.0, 0.2, null, true]
                },
                "reseller": {
                    "test-alias": [0, 0, null, null, "google/gemini-test-model"]
                }
            }
        }"#;
        let catalog = ModelPriceCatalog::from_models_dev_json(json, "test.json").expect("parse");
        let p = catalog.find("gemini-test-model-high", None).expect("found");
        assert_eq!(p.input, 2.0);
        assert_eq!(p.output, 10.0);
        assert_eq!(p.cache_read, Some(0.2));

        let alias = catalog.find("test-alias", Some("reseller")).expect("alias");
        assert_eq!(alias.input, 2.0);
        assert_eq!(alias.output, 10.0);
    }

    #[test]
    fn exact_full_model_id_takes_precedence_over_effort_suffix_stripping() {
        let json = r#"{
            "fetchedAtMs": 1797661156400,
            "providers": {
                "qwen": {
                    "qwen": [0.5, 1.5, null, null, true],
                    "qwen-max": [4.0, 12.0, null, null, true]
                }
            }
        }"#;
        let catalog = ModelPriceCatalog::from_models_dev_json(json, "test.json").expect("parse");
        let max_price = catalog.find("qwen-max", Some("qwen")).expect("qwen-max");
        assert_eq!(max_price.input, 4.0);
        assert_eq!(max_price.output, 12.0);

        let base_price = catalog.find("qwen", Some("qwen")).expect("qwen");
        assert_eq!(base_price.input, 0.5);
    }
}
