//! Provider TLS trust configuration and diagnostics.
//!
//! reqwest verifies provider certificates against the operating-system trust
//! store by default. A private or self-signed provider CA is not there, so a
//! run fails with `invalid peer certificate: UnknownIssuer`. `CAKE_CA_BUNDLE`
//! and the conventional `SSL_CERT_FILE` add PEM roots to the platform store
//! without disabling verification.

use std::path::PathBuf;
use std::sync::OnceLock;

use reqwest::{Certificate, ClientBuilder};

const CA_BUNDLE_ENV: &str = "CAKE_CA_BUNDLE";
const SSL_CERT_FILE_ENV: &str = "SSL_CERT_FILE";

const UNKNOWN_ISSUER_HINT: &str = "TLS certificate verification failed: the provider's \
certificate does not chain to a trusted root. If the endpoint uses a private or self-signed CA, \
set CAKE_CA_BUNDLE to a PEM bundle containing its root certificate, or install the CA in the \
operating-system trust store. If the server sends only its leaf certificate, include the missing \
intermediate in the bundle or ask the provider to fix its chain.";

const EXPIRED_HINT: &str = "TLS certificate verification failed: the provider's certificate is \
expired or not yet valid. Check the system clock and ask the provider to renew its certificate.";

const NAME_HINT: &str = "TLS certificate verification failed: the provider's certificate is not \
valid for the host in the configured base_url. Check base_url for a wrong host name.";

const EKU_HINT: &str = "TLS certificate verification failed: the provider's certificate is not \
valid for server authentication. Ask the provider to fix its certificate's extended key usage.";

static EXTRA_ROOTS: OnceLock<Result<Vec<Certificate>, String>> = OnceLock::new();

/// Validate every configured extra certificate bundle before a run starts.
///
/// The result is cached, so a malformed bundle fails the command with the
/// path and parse error instead of surfacing later as a connect failure.
///
/// # Errors
///
/// Returns an error naming the path when a configured bundle cannot be read,
/// is not valid PEM, or contains no certificates.
pub fn validate_environment() -> anyhow::Result<()> {
    match extra_roots() {
        Ok(_) => Ok(()),
        Err(message) => Err(anyhow::anyhow!("{message}")),
    }
}

/// Add configured extra roots while keeping full certificate verification.
pub fn apply_root_certificates(builder: ClientBuilder) -> ClientBuilder {
    match extra_roots() {
        Ok(certificates) => certificates.iter().fold(builder, |builder, certificate| {
            builder.add_root_certificate(certificate.clone())
        }),
        Err(message) => {
            eprintln!("warning: {message}; using the operating-system trust store only");
            builder
        },
    }
}

/// Return an actionable hint for a provider TLS verification failure.
pub fn trust_hint(error: &anyhow::Error) -> Option<&'static str> {
    let text = error
        .chain()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    if text.contains("unknownissuer")
        || text.contains("unknown issuer")
        || (text.contains("certificate") && text.contains("not trusted"))
    {
        return Some(UNKNOWN_ISSUER_HINT);
    }
    if text.contains("certificate") && text.contains("expired") {
        return Some(EXPIRED_HINT);
    }
    if text.contains("notvalidforname") || text.contains("not valid for name") {
        return Some(NAME_HINT);
    }
    if text.contains("ekuerror") {
        return Some(EKU_HINT);
    }
    None
}

fn extra_roots() -> &'static Result<Vec<Certificate>, String> {
    EXTRA_ROOTS.get_or_init(load_extra_roots)
}

fn load_extra_roots() -> Result<Vec<Certificate>, String> {
    let mut paths = Vec::new();
    for variable in [CA_BUNDLE_ENV, SSL_CERT_FILE_ENV] {
        let Some(value) = std::env::var_os(variable).filter(|value| !value.is_empty()) else {
            continue;
        };
        let path = crate::config::expand_home(PathBuf::from(value));
        if !paths.contains(&path) {
            paths.push(path);
        }
    }

    let mut certificates = Vec::new();
    for path in paths {
        let bytes = std::fs::read(&path).map_err(|error| {
            format!(
                "failed to read the TLS certificate bundle {}: {error}",
                path.display()
            )
        })?;
        let parsed = Certificate::from_pem_bundle(&bytes).map_err(|error| {
            format!(
                "failed to parse the TLS certificate bundle {} as PEM: {error}",
                path.display()
            )
        })?;
        if parsed.is_empty() {
            return Err(format!(
                "the TLS certificate bundle {} contains no PEM certificates",
                path.display()
            ));
        }
        certificates.extend(parsed);
    }
    Ok(certificates)
}
