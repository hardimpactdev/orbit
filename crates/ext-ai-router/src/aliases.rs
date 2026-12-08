use crate::snapshot::Provider;

// CLIProxyAPI advertises these names alongside the tiered Antigravity model IDs.
const ANTIGRAVITY: [(&str, &str); 10] = [
    ("gemini-4-argon-high", "gemini-4-argon"),
    ("gemini-4-argon-high", "gemini-3.1-pro"),
    ("gemini-4-argon-high", "gemini-3.1-pro-preview"),
    ("gemini-3.8-flash-high", "gemini-3.8-flash"),
    ("gemini-3.8-flash-high", "gemini-3.7-flash"),
    ("gemini-3.8-flash-high", "gemini-3.6-flash"),
    ("gemini-3.8-flash-high", "gemini-3.1-flash-lite-preview"),
    ("gemini-4-carbon-high", "gemini-4-carbon"),
    ("gemini-4-hydrogen-xhigh", "gemini-4-hydrogen"),
    ("gemini-4-neon-xhigh", "gemini-4-neon"),
];

pub(crate) fn provider(name: &str) -> Option<Provider> {
    match name.trim().to_ascii_lowercase().as_str() {
        "antigravity" => Some(Provider::Antigravity),
        "anthropic" | "claude" => Some(Provider::Claude),
        "openai" | "codex" => Some(Provider::Codex),
        "xai" | "x-ai" | "grok" => Some(Provider::Grok),
        "moonshot" | "kimi" => Some(Provider::Kimi),
        _ => None,
    }
}

pub(crate) fn canonical_model(pool: Option<Provider>, id: &str) -> Option<&'static str> {
    if pool != Some(Provider::Antigravity) {
        return None;
    }
    ANTIGRAVITY
        .iter()
        .find_map(|&(canonical, alias)| (alias == id).then_some(canonical))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_provider_and_pool_specific_model_aliases() {
        assert_eq!(provider(" OpenAI "), Some(Provider::Codex));
        assert_eq!(provider("xAI"), Some(Provider::Grok));
        assert_eq!(provider("custom"), None);
        assert_eq!(
            canonical_model(Some(Provider::Antigravity), "gemini-3.1-pro"),
            Some("gemini-4-argon-high")
        );
        assert_eq!(
            canonical_model(Some(Provider::Codex), "gemini-3.1-pro"),
            None
        );
        assert_eq!(
            canonical_model(Some(Provider::Antigravity), "gemini-4-argon-high"),
            None
        );
    }
}
