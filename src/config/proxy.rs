//! Selective provider-request routing through a local recording proxy.
//!
//! A route replaces only the transport base URL for selected request classes.
//! The configured model entry, provider identity, session pinning, headers,
//! and request body stay unchanged, so a proxied request resumes and reuses a
//! capture exactly like an unproxied one.

use serde::{Deserialize, Serialize};

/// One provider request class a `[proxy]` route can select.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProxyRequestClass {
    /// Normal agent turns in one-shot and served sessions.
    Main,
    /// Automatic compaction checkpoint summary requests.
    Compaction,
    /// Exact captured-request sends from `--reuse-last-request`.
    Reuse,
}

impl ProxyRequestClass {
    /// Every selectable request class, in documentation order.
    pub const ALL: [Self; 3] = [Self::Main, Self::Compaction, Self::Reuse];

    /// Wire vocabulary shared by settings, diagnostics, and logs.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Main => "main",
            Self::Compaction => "compaction",
            Self::Reuse => "reuse",
        }
    }
}

/// TOML-facing `[proxy]` settings.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProxySettings {
    /// Loopback base URL of the recording proxy, in the same shape as a model
    /// `base_url`. Cake appends its API path to this URL.
    #[serde(default)]
    pub url: Option<String>,
    /// Request classes routed through the proxy. Absent routes every class;
    /// an explicit empty list routes none.
    #[serde(default)]
    pub requests: Option<Vec<ProxyRequestClass>>,
}

impl ProxySettings {
    /// Merge present keys from a higher-precedence overlay.
    pub fn merge(&mut self, incoming: Option<Self>) {
        let Some(incoming) = incoming else {
            return;
        };
        if let Some(url) = incoming.url {
            self.url = Some(url);
        }
        if let Some(requests) = incoming.requests {
            self.requests = Some(requests);
        }
    }
}

/// A validated transport route for selected provider request classes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProxyRoute {
    url: String,
    main: bool,
    compaction: bool,
    reuse: bool,
}

impl ProxyRoute {
    /// Validate the merged `[proxy]` section and build its route.
    ///
    /// # Errors
    ///
    /// Returns an error when a configured URL is invalid, non-loopback, or not
    /// plain HTTP, or when `requests` is set without a URL.
    pub fn from_settings(settings: Option<&ProxySettings>) -> anyhow::Result<Option<Self>> {
        let Some(settings) = settings else {
            return Ok(None);
        };
        let Some(raw) = settings.url.as_deref() else {
            anyhow::ensure!(
                settings.requests.is_none(),
                "[proxy] requests requires [proxy] url"
            );
            return Ok(None);
        };
        let url = validate_proxy_url(raw)?;
        let requests = settings.requests.as_deref();
        let routes =
            |class: ProxyRequestClass| requests.is_none_or(|classes| classes.contains(&class));
        Ok(Some(Self {
            url,
            main: routes(ProxyRequestClass::Main),
            compaction: routes(ProxyRequestClass::Compaction),
            reuse: routes(ProxyRequestClass::Reuse),
        }))
    }

    /// Whether `class` is routed through the proxy.
    #[must_use]
    pub const fn routes(&self, class: ProxyRequestClass) -> bool {
        match class {
            ProxyRequestClass::Main => self.main,
            ProxyRequestClass::Compaction => self.compaction,
            ProxyRequestClass::Reuse => self.reuse,
        }
    }

    /// The proxy base URL, without a trailing slash.
    #[must_use]
    pub fn url(&self) -> &str {
        &self.url
    }
}

fn validate_proxy_url(raw: &str) -> anyhow::Result<String> {
    let url = reqwest::Url::parse(raw)
        .map_err(|error| anyhow::anyhow!("[proxy] url is not a valid URL: {error}"))?;
    anyhow::ensure!(
        url.scheme() == "http",
        "[proxy] url must use http, like cake-proxy's loopback listener"
    );
    anyhow::ensure!(
        url.username().is_empty() && url.password().is_none(),
        "[proxy] url must not embed credentials"
    );
    anyhow::ensure!(
        is_loopback(&url),
        "[proxy] url must target a loopback host (127.0.0.1, ::1, or localhost)"
    );
    anyhow::ensure!(
        url.query().is_none() && url.fragment().is_none(),
        "[proxy] url must not include a query or fragment"
    );
    Ok(raw.trim_end_matches('/').to_string())
}

fn is_loopback(url: &reqwest::Url) -> bool {
    url.host_str().is_some_and(|host| {
        host.eq_ignore_ascii_case("localhost")
            || host
                .trim_start_matches('[')
                .trim_end_matches(']')
                .parse::<std::net::IpAddr>()
                .is_ok_and(|address| address.is_loopback())
    })
}
