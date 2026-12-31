//! Provider TLS trust configuration and diagnostics.
//!
//! reqwest verifies provider certificates against the operating-system trust
//! store by default. A private or self-signed provider CA is not there, so a
//! run fails with `invalid peer certificate: UnknownIssuer`. `CAKE_CA_BUNDLE`
//! and the conventional `SSL_CERT_FILE` add PEM roots to the platform store
//! without disabling verification. An interactive text run can also pin one
//! leaf certificate for the configured provider host and save it under the
//! global Cake config directory.

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use reqwest::{Certificate, ClientBuilder};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{WebPkiServerVerifier, verify_server_name};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::server::ParsedCertificate;
use rustls::{CertificateError, DigitallySignedStruct, RootCertStore, SignatureScheme};
use rustls_platform_verifier::Verifier as PlatformVerifier;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::program_status::{BlockedKind, State};

const CA_BUNDLE_ENV: &str = "CAKE_CA_BUNDLE";
const SSL_CERT_FILE_ENV: &str = "SSL_CERT_FILE";
const TRUST_DIR: &str = "tls";
const TRUST_RECORD: &str = "trust.toml";

const UNKNOWN_ISSUER_HINT: &str = "TLS certificate verification failed: the provider's \
certificate does not chain to a trusted root. If the endpoint uses a private or self-signed CA, \
set CAKE_CA_BUNDLE to a PEM bundle containing its root certificate, or install the CA in the \
operating-system trust store. If the server sends only its leaf certificate, include the missing \
intermediate in the bundle or ask the provider to fix its chain. In an interactive text run, \
Cake can pin the exact leaf certificate for this host; the pin still checks the host name, \
validity window, and extended key usage.";

const EXPIRED_HINT: &str = "TLS certificate verification failed: the provider's certificate is \
expired or not yet valid. Check the system clock and ask the provider to renew its certificate.";

const NAME_HINT: &str = "TLS certificate verification failed: the provider's certificate is not \
valid for the host in the configured base_url. Check base_url for a wrong host name.";

const EKU_HINT: &str = "TLS certificate verification failed: the provider's certificate is not \
valid for server authentication. Ask the provider to fix its certificate's extended key usage.";

static EXTRA_ROOTS: OnceLock<Result<ExtraRoots, String>> = OnceLock::new();
static TRUST_PROMPTS: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Default)]
struct ExtraRoots {
    reqwest: Vec<Certificate>,
    rustls: Vec<CertificateDer<'static>>,
}

/// A verifier for one exact leaf certificate.
///
/// The wrapped webpki verifier is rooted at the pinned leaf. For a
/// non-self-signed leaf it returns `UnknownIssuer` only after checking the
/// leaf's validity, basic constraints, and extended key usage; the host name
/// is checked separately. Handshake signatures are delegated to the platform
/// verifier, so the pin never skips the TLS key proof.
#[derive(Debug)]
struct PinnedLeafVerifier {
    sha256: [u8; 32],
    leaf_verifier: Arc<WebPkiServerVerifier>,
    fallback: Arc<dyn ServerCertVerifier>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TrustStore {
    #[serde(default)]
    hosts: BTreeMap<String, TrustedHost>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TrustedHost {
    certificate: String,
    sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    added: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TrustErrorKind {
    UnknownIssuer,
    Expired,
    Name,
    Eku,
}

/// Enable or disable the interactive trust prompt for this process.
///
/// The caller enables it only for text output with a terminal, so JSON and
/// stream-JSON consumers never receive a prompt on stderr.
pub fn set_interactive_trust(enabled: bool) {
    TRUST_PROMPTS.store(enabled, Ordering::Relaxed);
}

/// Validate every configured extra certificate bundle before a run starts.
///
/// The result is cached, so a malformed bundle fails the command with the
/// path and parse error instead of surfacing later as a connect failure. The
/// per-host trust record is validated on every start because an interactive
/// run can change it.
///
/// # Errors
///
/// Returns an error naming the path when a configured bundle cannot be read,
/// is not valid PEM, or contains no certificates.
pub fn validate_environment() -> anyhow::Result<()> {
    match extra_roots() {
        Ok(_) => {},
        Err(message) => return Err(anyhow::anyhow!("{message}")),
    }
    validate_trust_store().map_err(anyhow::Error::msg)
}

/// Apply configured extra roots and the saved host pin.
///
/// Environment roots apply to every provider. A saved trust record replaces
/// the normal chain verifier only when its host key matches `base_url`; the
/// verifier still checks the leaf host name, validity, extended key usage,
/// and handshake signature. A pin for a development server cannot be used for
/// another provider.
pub fn apply_tls_trust(builder: ClientBuilder, base_url: &str) -> ClientBuilder {
    let builder = add_extra_roots(builder);
    match trusted_host_der(base_url) {
        Ok(Some(der)) => match build_pinned_config(&der) {
            Ok(config) => builder.tls_backend_preconfigured(config),
            Err(message) => {
                eprintln!("warning: {message}; using the saved certificate as a root");
                add_pinned_root(builder, &der)
            },
        },
        Ok(None) => builder,
        Err(message) => {
            eprintln!("warning: {message}; ignoring the saved TLS trust for this run");
            builder
        },
    }
}

fn add_extra_roots(builder: ClientBuilder) -> ClientBuilder {
    match extra_roots() {
        Ok(roots) => roots.reqwest.iter().fold(builder, |builder, certificate| {
            builder.add_root_certificate(certificate.clone())
        }),
        Err(message) => {
            eprintln!("warning: {message}; using the operating-system trust store only");
            builder
        },
    }
}

fn add_pinned_root(builder: ClientBuilder, der: &[u8]) -> ClientBuilder {
    match Certificate::from_der(der) {
        Ok(certificate) => builder.add_root_certificate(certificate),
        Err(error) => {
            eprintln!("warning: failed to reuse the saved TLS certificate as a root: {error}");
            builder
        },
    }
}

fn build_pinned_config(der: &[u8]) -> Result<rustls::ClientConfig, String> {
    let provider = rustls::crypto::CryptoProvider::get_default()
        .cloned()
        .unwrap_or_else(|| Arc::new(rustls::crypto::aws_lc_rs::default_provider()));
    let certificate = CertificateDer::from(der.to_vec());
    let mut roots = RootCertStore::empty();
    roots.add(certificate).map_err(|error| {
        format!("failed to use the saved TLS certificate as a trust anchor: {error}")
    })?;
    let leaf_verifier =
        WebPkiServerVerifier::builder_with_provider(Arc::new(roots), provider.clone())
            .build()
            .map_err(|error| {
                format!("failed to build the saved TLS certificate verifier: {error}")
            })?;
    let extra = extra_root_ders();
    let fallback: Arc<dyn ServerCertVerifier> = if extra.is_empty() {
        Arc::new(PlatformVerifier::new(provider.clone()).map_err(|error| {
            format!("failed to load the platform certificate verifier: {error}")
        })?)
    } else {
        Arc::new(
            PlatformVerifier::new_with_extra_roots(extra.iter().cloned(), provider.clone())
                .map_err(|error| {
                    format!("failed to load the platform certificate verifier: {error}")
                })?,
        )
    };
    let digest = Sha256::digest(der);
    let mut sha256 = [0_u8; 32];
    sha256.copy_from_slice(&digest);
    let verifier = PinnedLeafVerifier {
        sha256,
        leaf_verifier,
        fallback,
    };
    let mut config = rustls::ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(rustls::ALL_VERSIONS)
        .map_err(|error| format!("failed to build the TLS configuration: {error}"))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(verifier))
        .with_no_client_auth();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    Ok(config)
}

fn extra_root_ders() -> &'static [CertificateDer<'static>] {
    match extra_roots() {
        Ok(roots) => &roots.rustls,
        Err(_) => &[],
    }
}

impl ServerCertVerifier for PinnedLeafVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if Sha256::digest(end_entity.as_ref()).as_slice() != self.sha256 {
            return self.fallback.verify_server_cert(
                end_entity,
                intermediates,
                server_name,
                ocsp_response,
                now,
            );
        }

        match self.leaf_verifier.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Ok(verified) => Ok(verified),
            Err(rustls::Error::InvalidCertificate(CertificateError::UnknownIssuer)) => {
                let certificate = ParsedCertificate::try_from(end_entity)?;
                verify_server_name(&certificate, server_name)?;
                Ok(ServerCertVerified::assertion())
            },
            Err(error) => Err(error),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.fallback.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.fallback.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.fallback.supported_verify_schemes()
    }
}

/// Return an actionable hint for a provider TLS verification failure.
pub fn trust_hint(error: &anyhow::Error) -> Option<&'static str> {
    match classify_trust_error(error) {
        Some(TrustErrorKind::UnknownIssuer) => Some(UNKNOWN_ISSUER_HINT),
        Some(TrustErrorKind::Expired) => Some(EXPIRED_HINT),
        Some(TrustErrorKind::Name) => Some(NAME_HINT),
        Some(TrustErrorKind::Eku) => Some(EKU_HINT),
        None => None,
    }
}

/// Whether `error` is the untrusted-issuer case the prompt can fix.
pub fn is_untrusted_error(error: &anyhow::Error) -> bool {
    classify_trust_error(error) == Some(TrustErrorKind::UnknownIssuer)
}

/// Whether `error` is any certificate verification failure.
pub fn is_verification_error(error: &anyhow::Error) -> bool {
    classify_trust_error(error).is_some()
}

/// Offer to pin the leaf certificate for the configured provider host.
///
/// Returns `true` only when the user approved and Cake saved the certificate.
/// The caller must rebuild its HTTP client before retrying. This function
/// never prompts without a terminal, never sends provider credentials, and
/// never weakens the retry's host-name, expiry, or key-usage checks.
///
/// # Errors
///
/// Returns an error when the trust record cannot be read or written.
pub async fn offer_trust(base_url: &str) -> anyhow::Result<bool> {
    if !TRUST_PROMPTS.load(Ordering::Relaxed) {
        return Ok(false);
    }
    let Some(host) = host_key(base_url) else {
        return Ok(false);
    };
    let der = match capture_leaf_certificate(base_url).await {
        Ok(der) => der,
        Err(error) => {
            eprintln!("warning: could not read the TLS certificate for {host}: {error}");
            return Ok(false);
        },
    };
    let actual = fingerprint(&der);
    let store = load_trust_store().map_err(anyhow::Error::msg)?;
    let existing = store.hosts.get(&host).cloned();

    if existing
        .as_ref()
        .is_some_and(|entry| entry.sha256.eq_ignore_ascii_case(&actual))
    {
        eprintln!(
            "The saved TLS certificate for {host} matches this server, but the connection still failed verification."
        );
        return Ok(false);
    }

    eprintln!();
    eprintln!("The TLS certificate for {host} is not trusted by the operating system.");
    eprintln!("SHA-256 fingerprint: {actual}");
    if let Some(entry) = &existing {
        eprintln!(
            "The saved certificate for {host} has changed. Stored fingerprint: {}",
            entry.sha256
        );
    }
    eprintln!(
        "Cake can pin this exact leaf certificate for {host} only. \
         Host name, validity window, and extended key usage are still checked; \
         a rotated certificate will fail."
    );
    eprintln!(
        "Verify this fingerprint with the server operator over a separate channel before approving."
    );
    let question = format!("Trust this certificate for {host}?");
    crate::program_status::report(State::Blocked(BlockedKind::Permission), Some(&question));
    let answer = tokio::task::spawn_blocking(move || confirm(&question)).await;
    crate::program_status::report(State::Working, None);
    let accepted = answer?;
    if !accepted {
        eprintln!("TLS trust not saved for {host}.");
        return Ok(false);
    }

    let path = save_trusted_host(&host, &der).map_err(anyhow::Error::msg)?;
    eprintln!("Saved TLS trust for {host} to {}.", path.display());
    Ok(true)
}

fn classify_trust_error(error: &anyhow::Error) -> Option<TrustErrorKind> {
    let text = error
        .chain()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join("\n")
        .to_ascii_lowercase();
    if is_unknown_issuer(&text) {
        Some(TrustErrorKind::UnknownIssuer)
    } else if is_expired(&text) {
        Some(TrustErrorKind::Expired)
    } else if is_name_error(&text) {
        Some(TrustErrorKind::Name)
    } else if is_eku_error(&text) {
        Some(TrustErrorKind::Eku)
    } else {
        None
    }
}

fn is_unknown_issuer(text: &str) -> bool {
    text.contains("unknownissuer")
        || text.contains("unknown issuer")
        || (text.contains("certificate") && text.contains("not trusted"))
}

fn is_expired(text: &str) -> bool {
    text.contains("certificate") && text.contains("expired")
}

fn is_name_error(text: &str) -> bool {
    text.contains("notvalidforname") || text.contains("not valid for name")
}

fn is_eku_error(text: &str) -> bool {
    text.contains("ekuerror")
        || text.contains("invalidpurpose")
        || text.contains("extended key usage")
}

fn extra_roots() -> &'static Result<ExtraRoots, String> {
    EXTRA_ROOTS.get_or_init(load_extra_roots)
}

fn load_extra_roots() -> Result<ExtraRoots, String> {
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

    let mut roots = ExtraRoots::default();
    for path in paths {
        let bytes = std::fs::read(&path).map_err(|error| {
            format!(
                "failed to read the TLS certificate bundle {}: {error}",
                path.display()
            )
        })?;
        let parsed = CertificateDer::pem_slice_iter(&bytes)
            .collect::<Result<Vec<_>, _>>()
            .map_err(|error| {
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
        for certificate in parsed {
            let reqwest_certificate =
                Certificate::from_der(certificate.as_ref()).map_err(|error| {
                    format!(
                        "failed to use the TLS certificate bundle {}: {error}",
                        path.display()
                    )
                })?;
            roots.reqwest.push(reqwest_certificate);
            roots.rustls.push(certificate);
        }
    }
    Ok(roots)
}

async fn capture_leaf_certificate(base_url: &str) -> anyhow::Result<Vec<u8>> {
    let client = reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .tls_danger_accept_invalid_certs(true)
        .tls_info(true)
        .build()
        .map_err(|error| anyhow::anyhow!("failed to build the TLS probe client: {error}"))?;
    let response = client
        .get(base_url)
        .send()
        .await
        .map_err(|error| anyhow::anyhow!("the TLS probe request failed: {error}"))?;
    let info = response
        .extensions()
        .get::<reqwest::tls::TlsInfo>()
        .ok_or_else(|| anyhow::anyhow!("the TLS probe response carried no certificate"))?;
    info.peer_certificate()
        .map(ToOwned::to_owned)
        .ok_or_else(|| anyhow::anyhow!("the TLS probe response carried no peer certificate"))
}

fn host_key(base_url: &str) -> Option<String> {
    let url = reqwest::Url::parse(base_url).ok()?;
    if url.scheme() != "https" {
        return None;
    }
    let host = url
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']');
    let port = url.port_or_known_default()?;
    if host.contains(':') {
        Some(format!("[{host}]:{port}"))
    } else {
        Some(format!("{host}:{port}"))
    }
}

fn trust_dir() -> PathBuf {
    crate::config::config_dir().join("cake").join(TRUST_DIR)
}

fn trust_record_path() -> PathBuf {
    trust_dir().join(TRUST_RECORD)
}

fn trusted_host_der(base_url: &str) -> Result<Option<Vec<u8>>, String> {
    let Some(host) = host_key(base_url) else {
        return Ok(None);
    };
    let store = load_trust_store()?;
    let Some(entry) = store.hosts.get(&host) else {
        return Ok(None);
    };
    read_trusted_der(entry).map(Some)
}

fn load_trust_store() -> Result<TrustStore, String> {
    let path = trust_record_path();
    match std::fs::read_to_string(&path) {
        Ok(text) => toml::from_str(&text).map_err(|error| {
            format!(
                "failed to parse the TLS trust record {}: {error}",
                path.display()
            )
        }),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(TrustStore::default()),
        Err(error) => Err(format!(
            "failed to read the TLS trust record {}: {error}",
            path.display()
        )),
    }
}

fn validate_trust_store() -> Result<(), String> {
    let store = load_trust_store()?;
    for (host, entry) in &store.hosts {
        read_trusted_der(entry)
            .map_err(|error| format!("the saved TLS certificate for {host} is invalid: {error}"))?;
    }
    Ok(())
}

fn read_trusted_der(entry: &TrustedHost) -> Result<Vec<u8>, String> {
    let path = trust_dir().join(&entry.certificate);
    let bytes = std::fs::read(&path)
        .map_err(|error| format!("failed to read {}: {error}", path.display()))?;
    let der = first_pem_der(&bytes)?;
    let actual = fingerprint(&der);
    if !entry.sha256.eq_ignore_ascii_case(&actual) {
        return Err(format!(
            "{} does not match its recorded fingerprint",
            path.display()
        ));
    }
    Ok(der)
}

fn save_trusted_host(host: &str, der: &[u8]) -> Result<PathBuf, String> {
    let dir = trust_dir();
    ensure_private_dir(&dir)?;
    let mut store = load_trust_store()?;
    let filename = certificate_filename(host, der);
    let cert_path = dir.join(&filename);
    write_private_file(&cert_path, encode_pem(der).as_bytes())?;
    store.hosts.insert(
        host.to_owned(),
        TrustedHost {
            certificate: filename,
            sha256: fingerprint(der),
            added: Some(
                crate::types::Timestamp::now()
                    .to_zoned_datetime(jiff::tz::TimeZone::UTC)
                    .date()
                    .to_string(),
            ),
        },
    );
    let text = toml::to_string_pretty(&store)
        .map_err(|error| format!("failed to encode the TLS trust record: {error}"))?;
    write_private_file(&trust_record_path(), text.as_bytes())?;
    Ok(cert_path)
}

fn certificate_filename(host: &str, der: &[u8]) -> String {
    let safe = host
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '.' | '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .take(160)
        .collect::<String>();
    let digest = Sha256::digest(der);
    format!("{safe}-{}.pem", hex::encode(&digest[..8]))
}

fn encode_pem(der: &[u8]) -> String {
    let encoded = STANDARD.encode(der);
    let mut pem = String::from("-----BEGIN CERTIFICATE-----\n");
    for chunk in encoded.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(chunk).unwrap_or_default());
        pem.push('\n');
    }
    pem.push_str("-----END CERTIFICATE-----\n");
    pem
}

fn first_pem_der(bytes: &[u8]) -> Result<Vec<u8>, String> {
    let text = std::str::from_utf8(bytes)
        .map_err(|error| format!("the saved TLS certificate is not UTF-8 PEM: {error}"))?;
    let mut body = String::new();
    let mut inside = false;
    for line in text.lines() {
        let line = line.trim();
        if line == "-----BEGIN CERTIFICATE-----" {
            inside = true;
            body.clear();
        } else if line == "-----END CERTIFICATE-----" && inside {
            return STANDARD
                .decode(body.as_bytes())
                .map_err(|error| format!("failed to decode the saved TLS certificate: {error}"));
        } else if inside {
            body.push_str(line);
        }
    }
    Err("the saved TLS certificate file contains no certificate block".to_string())
}

fn fingerprint(der: &[u8]) -> String {
    Sha256::digest(der)
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn ensure_private_dir(path: &Path) -> Result<(), String> {
    std::fs::create_dir_all(path)
        .map_err(|error| format!("failed to create {}: {error}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|error| format!("failed to secure {}: {error}", path.display()))?;
    }
    Ok(())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<(), String> {
    let parent = path
        .parent()
        .ok_or_else(|| format!("{} has no parent directory", path.display()))?;
    let mut file = tempfile::NamedTempFile::new_in(parent).map_err(|error| {
        format!(
            "failed to create a temporary file in {}: {error}",
            parent.display()
        )
    })?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.as_file()
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|error| format!("failed to secure {}: {error}", path.display()))?;
    }
    file.write_all(bytes)
        .and_then(|()| file.flush())
        .map_err(|error| format!("failed to write {}: {error}", path.display()))?;
    file.persist(path)
        .map_err(|error| format!("failed to replace {}: {}", path.display(), error.error))?;
    Ok(())
}

#[cfg(unix)]
fn confirm(question: &str) -> bool {
    let Ok(mut tty) = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
    else {
        return false;
    };
    if write!(tty, "{question} [y/N] ").is_err() || tty.flush().is_err() {
        return false;
    }
    let Ok(reader_file) = tty.try_clone() else {
        return false;
    };
    let mut reader = BufReader::new(reader_file);
    let mut line = String::new();
    if reader.read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes")
}

#[cfg(not(unix))]
fn confirm(_question: &str) -> bool {
    false
}
