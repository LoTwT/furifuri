//! Outbound proxy resolution shared by HTTP and WebSocket transports.
//!
//! Priority order:
//! `force_direct` > `config.proxy_url` > `HTTPS_PROXY`/`https_proxy`/`ALL_PROXY`/`all_proxy` >
//! system proxy > direct. Always upgrades `socks5://` to remote-DNS `socks5h://`.

use furifuri_core::ProviderConfig;

/// Origin of an explicit proxy URL selected for an outbound client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProxySource {
    Config,
    Env,
}

/// Resolved proxy policy for a [`ProviderConfig`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProxyDecision {
    Direct,
    Explicit { url: String, source: ProxySource },
    SystemOrDirect,
}

impl ProxyDecision {
    pub fn used_explicit_proxy(&self) -> bool {
        matches!(self, Self::Explicit { .. })
    }
}

/// Normalizes a proxy URL, upgrading `socks5://` to remote-DNS `socks5h://`.
pub fn normalize_proxy_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed
        .as_bytes()
        .get(..9)
        .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"socks5://"))
    {
        return Some(format!("socks5h://{}", &trimmed[9..]));
    }
    Some(trimmed.to_owned())
}

/// Resolves proxy priority:
/// `force_direct` > `config.proxy_url` > `HTTPS_PROXY`/`ALL_PROXY` > system proxy > direct.
pub fn resolve_proxy_decision_with_env<F>(config: &ProviderConfig, env_lookup: F) -> ProxyDecision
where
    F: Fn(&str) -> Option<String>,
{
    if config.force_direct {
        return ProxyDecision::Direct;
    }
    if let Some(url) = config.proxy_url.as_deref().and_then(normalize_proxy_url) {
        return ProxyDecision::Explicit {
            url,
            source: ProxySource::Config,
        };
    }
    for var in ["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy"] {
        if let Some(raw) = env_lookup(var)
            && let Some(url) = normalize_proxy_url(&raw)
        {
            return ProxyDecision::Explicit {
                url,
                source: ProxySource::Env,
            };
        }
    }
    ProxyDecision::SystemOrDirect
}

/// Resolves proxy policy using the current process environment.
pub fn resolve_proxy_decision(config: &ProviderConfig) -> ProxyDecision {
    resolve_proxy_decision_with_env(config, |key| std::env::var(key).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_priority_and_socks5_upgrade_to_socks5h() {
        let mut cfg = ProviderConfig {
            force_direct: true,
            proxy_url: Some("socks5://127.0.0.1:1080".into()),
            ..ProviderConfig::default()
        };
        assert_eq!(
            resolve_proxy_decision_with_env(&cfg, |_| Some("http://env:8080".into())),
            ProxyDecision::Direct
        );

        cfg.force_direct = false;
        assert_eq!(
            resolve_proxy_decision_with_env(&cfg, |_| Some("http://env:8080".into())),
            ProxyDecision::Explicit {
                url: "socks5h://127.0.0.1:1080".into(),
                source: ProxySource::Config,
            }
        );

        cfg.proxy_url = None;
        assert_eq!(
            resolve_proxy_decision_with_env(&cfg, |k| match k {
                "HTTPS_PROXY" => Some("SOCKS5://proxy.local:1081".into()),
                "ALL_PROXY" => Some("http://fallback:8080".into()),
                _ => None,
            }),
            ProxyDecision::Explicit {
                url: "socks5h://proxy.local:1081".into(),
                source: ProxySource::Env,
            }
        );

        assert_eq!(
            resolve_proxy_decision_with_env(&cfg, |k| match k {
                "ALL_PROXY" => Some("socks5://127.0.0.1:7890".into()),
                _ => None,
            }),
            ProxyDecision::Explicit {
                url: "socks5h://127.0.0.1:7890".into(),
                source: ProxySource::Env,
            }
        );

        assert_eq!(
            resolve_proxy_decision_with_env(&cfg, |_| None),
            ProxyDecision::SystemOrDirect
        );
    }
}
