//! `RUST_LOG` filter construction with restricted-crate clamps.

use tracing::Level;
use tracing_subscriber::EnvFilter;

use super::RESTRICTED_CRATE_TARGETS;

/// Builds an `EnvFilter` that clamps network and TLS crate targets at `warn`.
pub fn build_env_filter(rust_log: Option<&str>) -> EnvFilter {
    let mut kept_parts: Vec<String> = Vec::new();
    let mut exact_restricted_set = [false; RESTRICTED_CRATE_TARGETS.len()];
    let raw = rust_log
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("info");

    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        // Drop span/field directives (`[span]=trace`) so dynamic scopes cannot elevate restricted crates.
        if part.contains('[') {
            continue;
        }
        if let Some((clamped, exact_idx)) = clamp_restricted_directive(part) {
            if let Some(idx) = exact_idx {
                exact_restricted_set[idx] = true;
            }
            kept_parts.push(clamped);
        } else {
            kept_parts.push(part.to_string());
        }
    }

    if kept_parts.is_empty() {
        kept_parts.push(String::from("info"));
    }

    for (idx, target) in RESTRICTED_CRATE_TARGETS.iter().enumerate() {
        if !exact_restricted_set[idx] {
            kept_parts.push(format!("{target}=warn"));
        }
    }

    EnvFilter::try_new(kept_parts.join(",")).unwrap_or_else(|_| {
        let fallback = RESTRICTED_CRATE_TARGETS
            .iter()
            .map(|t| format!("{t}=warn"))
            .collect::<Vec<_>>()
            .join(",");
        EnvFilter::new(format!("info,{fallback}"))
    })
}

fn clamp_restricted_directive(directive: &str) -> Option<(String, Option<usize>)> {
    let (target_part, level_part) = match directive.split_once('=') {
        Some((t, l)) => (t.trim(), Some(l.trim())),
        None => (directive.trim(), None),
    };

    let base_target = target_part.split(':').next().unwrap_or(target_part);
    let target_idx = RESTRICTED_CRATE_TARGETS
        .iter()
        .position(|restricted| base_target == *restricted)?;

    let clamped_level = match level_part {
        Some(raw) if raw.eq_ignore_ascii_case("off") => "off",
        Some(raw) => match raw.parse::<Level>() {
            Ok(level) if level < Level::WARN => raw,
            _ => "warn",
        },
        None => "warn",
    };

    let exact_idx = (target_part == base_target).then_some(target_idx);
    Some((format!("{target_part}={clamped_level}"), exact_idx))
}
