#[cfg(feature = "use-rustls-no-provider")]
use tokio_rustls::TlsConnector as RustlsConnector;
#[cfg(feature = "use-rustls-no-provider")]
use tokio_rustls::rustls::{
    self, ClientConfig, ConfigBuilder, RootCertStore, WantsVerifier,
    crypto::CryptoProvider,
    pki_types::{CertificateDer, InvalidDnsNameError, PrivateKeyDer, ServerName, pem::PemObject},
};

#[cfg(feature = "use-rustls-no-provider")]
use std::convert::TryFrom;
#[cfg(feature = "use-rustls-no-provider")]
use std::sync::Arc;

use crate::{AsyncReadWrite, TlsConfiguration};

use std::io;
use std::net::AddrParseError;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    /// Error parsing IP address
    #[error("Addr")]
    Addr(#[from] AddrParseError),
    /// I/O related error
    #[error("I/O: {0}")]
    Io(#[from] io::Error),
    #[cfg(feature = "use-rustls-no-provider")]
    /// Certificate/Name validation error
    #[error("Web Pki: {0}")]
    WebPki(#[from] webpki::Error),
    /// Invalid DNS name
    #[cfg(feature = "use-rustls-no-provider")]
    #[error("DNS name")]
    DNSName(#[from] InvalidDnsNameError),
    #[cfg(feature = "use-rustls-no-provider")]
    /// Error from rustls module
    #[error("TLS error: {0}")]
    TLS(#[from] rustls::Error),
    #[cfg(feature = "use-rustls-no-provider")]
    /// Errors returned while loading platform-native certificates.
    #[error("Native certificate loading failed: {0:?}")]
    NativeCerts(Vec<rustls_native_certs::Error>),
    #[cfg(feature = "use-rustls-no-provider")]
    /// No rustls crypto provider is available for implicit configuration.
    #[error(
        "No rustls CryptoProvider is available; install a process default provider or enable exactly one rustls provider feature"
    )]
    CryptoProviderUnavailable,
    #[cfg(feature = "use-rustls-no-provider")]
    #[error("PEM parsing error: {0}")]
    Pem(#[from] rustls::pki_types::pem::Error),
    #[cfg(feature = "use-rustls-no-provider")]
    /// No valid CA cert found
    #[error("No valid CA certificate provided")]
    NoValidCertInChain,
    #[cfg(feature = "use-rustls-no-provider")]
    /// No valid client cert found
    #[error("No valid certificate for client authentication in chain")]
    NoValidClientCertInChain,
    #[cfg(feature = "use-rustls-no-provider")]
    /// No valid key found
    #[error("No valid key in chain")]
    NoValidKeyInChain,
    /// Unsupported or not-enabled TLS backend for the given configuration
    #[error("TLS configuration is unsupported by the enabled TLS backends")]
    UnsupportedBackendConfiguration,
}

#[cfg(feature = "use-rustls-no-provider")]
/// The CPU lacks instructions required by the Graviola provider.
#[derive(Debug, thiserror::Error)]
#[error("The current CPU lacks instructions required by the Graviola rustls provider")]
pub struct GraviolaUnsupportedCpu;

#[cfg(feature = "use-rustls-no-provider")]
impl GraviolaUnsupportedCpu {
    /// Recognizes this provider error inside the shared Rustls error variant.
    #[must_use]
    pub fn is_cause_of(error: &Error) -> bool {
        matches!(error, Error::TLS(rustls::Error::Other(cause)) if cause.0.is::<Self>())
    }
}

#[cfg(feature = "use-rustls-no-provider")]
impl From<GraviolaUnsupportedCpu> for Error {
    fn from(error: GraviolaUnsupportedCpu) -> Self {
        Self::TLS(rustls::OtherError(Arc::new(error)).into())
    }
}

#[cfg(feature = "use-rustls-no-provider")]
type RustlsClientConfigBuilder = ConfigBuilder<ClientConfig, WantsVerifier>;

#[cfg(feature = "use-rustls-no-provider")]
const RUSTLS_PROVIDER_FEATURES: (bool, bool, bool) = (
    cfg!(feature = "use-rustls-ring"),
    cfg!(feature = "use-rustls-aws-lc"),
    cfg!(feature = "use-rustls-graviola"),
);

#[cfg(feature = "use-rustls-no-provider")]
/// Check the CPU requirements of the feature-selected Rustls provider.
///
/// # Errors
/// Returns an error if the built-in Graviola provider cannot run on this CPU.
#[allow(
    clippy::missing_const_for_fn,
    reason = "Graviola builds must detect runtime CPU features"
)]
pub fn check_rustls_provider_cpu() -> Result<(), Error> {
    #[cfg(all(
        feature = "use-rustls-graviola",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    if RUSTLS_PROVIDER_FEATURES == (false, false, true)
        && CryptoProvider::get_default().is_none()
        && !graviola::util::is_cpu_supported()
    {
        return Err(GraviolaUnsupportedCpu.into());
    }
    Ok(())
}

#[cfg(feature = "use-rustls-no-provider")]
/// Select the installed or feature-selected Rustls crypto provider.
///
/// # Errors
/// Returns an error if no crypto provider is available or the selected Graviola
/// provider cannot run on this CPU.
pub fn rustls_crypto_provider() -> Result<Arc<CryptoProvider>, Error> {
    check_rustls_provider_cpu()?;
    if let Some(provider) = CryptoProvider::get_default() {
        return Ok(Arc::clone(provider));
    }

    match RUSTLS_PROVIDER_FEATURES {
        #[cfg(feature = "use-rustls-ring")]
        (true, false, false) => {
            #[allow(
                deprecated,
                reason = "The explicit Ring feature supports deployments that choose Ring without post-quantum algorithms"
            )]
            let provider = rustls::crypto::ring::default_provider();
            Ok(Arc::new(provider))
        }

        #[cfg(feature = "use-rustls-aws-lc")]
        (false, true, false) => Ok(Arc::new(rustls::crypto::aws_lc_rs::default_provider())),

        #[cfg(all(
            feature = "use-rustls-graviola",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ))]
        (false, false, true) => Ok(Arc::new(rustls_graviola::default_provider())),

        _ => Err(Error::CryptoProviderUnavailable),
    }
}

#[cfg(feature = "use-rustls-no-provider")]
pub fn rustls_client_config_builder() -> Result<RustlsClientConfigBuilder, Error> {
    Ok(
        ClientConfig::builder_with_provider(rustls_crypto_provider()?)
            .with_safe_default_protocol_versions()?,
    )
}

#[cfg(feature = "use-rustls-no-provider")]
/// Load the platform's trusted certificates into a Rustls root store.
///
/// # Errors
/// Returns errors loading native certificates or adding them to the root store.
pub fn rustls_native_root_store() -> Result<RootCertStore, Error> {
    let native = rustls_native_certs::load_native_certs();
    if !native.errors.is_empty() {
        return Err(Error::NativeCerts(native.errors));
    }

    let mut roots = RootCertStore::empty();
    for certificate in native.certs {
        roots.add(certificate)?;
    }
    Ok(roots)
}

#[cfg(feature = "use-rustls-no-provider")]
/// Load trusted certificates from PEM data into a Rustls root store.
///
/// # Errors
/// Returns an error if certificates cannot be parsed or added, or the input is empty.
pub fn rustls_pem_root_store(ca: &[u8]) -> Result<RootCertStore, Error> {
    let certificates = CertificateDer::pem_slice_iter(ca).collect::<Result<Vec<_>, _>>()?;
    if certificates.is_empty() {
        return Err(Error::NoValidCertInChain);
    }

    let mut roots = RootCertStore::empty();
    for certificate in certificates {
        roots.add(certificate)?;
    }
    if roots.is_empty() {
        return Err(Error::NoValidCertInChain);
    }
    Ok(roots)
}

#[cfg(feature = "use-rustls-no-provider")]
pub fn rustls_client_config(
    roots: RootCertStore,
    client_auth: Option<(Vec<u8>, Vec<u8>)>,
) -> Result<Arc<ClientConfig>, Error> {
    finish_rustls_client_config(
        rustls_client_config_builder()?.with_root_certificates(roots),
        client_auth,
    )
}

#[cfg(feature = "rustls-platform-verifier")]
pub fn rustls_platform_client_config(
    client_auth: Option<(Vec<u8>, Vec<u8>)>,
) -> Result<Arc<ClientConfig>, Error> {
    use rustls_platform_verifier::BuilderVerifierExt;

    finish_rustls_client_config(
        rustls_client_config_builder()?.with_platform_verifier()?,
        client_auth,
    )
}

#[cfg(feature = "use-rustls-no-provider")]
fn finish_rustls_client_config(
    builder: ConfigBuilder<ClientConfig, rustls::client::WantsClientCert>,
    client_auth: Option<(Vec<u8>, Vec<u8>)>,
) -> Result<Arc<ClientConfig>, Error> {
    let config = if let Some((certificate, key)) = client_auth {
        let certificates =
            CertificateDer::pem_slice_iter(&certificate).collect::<Result<Vec<_>, _>>()?;
        if certificates.is_empty() {
            return Err(Error::NoValidClientCertInChain);
        }
        let key = match PrivateKeyDer::from_pem_slice(&key) {
            Ok(key) => key,
            Err(rustls::pki_types::pem::Error::NoItemsFound) => {
                return Err(Error::NoValidKeyInChain);
            }
            Err(error) => return Err(Error::Pem(error)),
        };
        builder.with_client_auth_cert(certificates, key)?
    } else {
        builder.with_no_client_auth()
    };
    Ok(Arc::new(config))
}

#[cfg(feature = "use-rustls-no-provider")]
// The number of unsupported configuration variants depends on the enabled backends.
#[allow(clippy::match_wildcard_for_single_variants)]
pub fn rustls_connector(tls_config: &TlsConfiguration) -> Result<RustlsConnector, Error> {
    let config = match tls_config {
        TlsConfiguration::Simple {
            ca,
            alpn,
            client_auth,
        } => {
            let roots = rustls_pem_root_store(ca)?;
            let mut config =
                Arc::unwrap_or_clone(rustls_client_config(roots, client_auth.clone())?);

            // Set ALPN
            if let Some(alpn) = alpn.as_ref() {
                config.alpn_protocols.extend_from_slice(alpn);
            }

            Arc::new(config)
        }
        TlsConfiguration::Rustls(tls_client_config) => Arc::clone(tls_client_config),
        TlsConfiguration::Connector(_) => return Err(Error::UnsupportedBackendConfiguration),
    };

    Ok(RustlsConnector::from(config))
}

/// Builds a Rustls connector from a built-in TLS configuration.
///
/// # Errors
///
/// Returns an error if the TLS configuration is invalid or supplied by a custom connector.
#[cfg(all(feature = "websocket", feature = "use-rustls-no-provider"))]
pub fn websocket_tls_connector(tls_config: &TlsConfiguration) -> Result<RustlsConnector, Error> {
    rustls_connector(tls_config)
}

/// Establishes a TLS stream on top of an already connected transport.
///
/// # Errors
///
/// Returns any TLS configuration, server-name validation, or handshake error
/// produced by the selected backend.
///
pub async fn tls_connect(
    addr: &str,
    port: u16,
    tls_config: &TlsConfiguration,
    tcp: Box<dyn AsyncReadWrite>,
) -> Result<Box<dyn AsyncReadWrite>, Error> {
    tls_connect_with_deadline(addr, port, tls_config, tcp, None).await
}

/// Establish TLS with the original connection attempt's absolute deadline.
///
/// # Errors
/// Returns configuration, handshake, authentication or deadline errors.
pub async fn tls_connect_with_deadline(
    addr: &str,
    port: u16,
    tls_config: &TlsConfiguration,
    tcp: Box<dyn AsyncReadWrite>,
    deadline: Option<std::time::Instant>,
) -> Result<Box<dyn AsyncReadWrite>, Error> {
    let tls: Box<dyn AsyncReadWrite> = match tls_config {
        TlsConfiguration::Connector(connector) => {
            connector
                .connect(addr.to_owned(), port, deadline, tcp)
                .await?
        }
        #[cfg(feature = "use-rustls-no-provider")]
        TlsConfiguration::Simple { .. } | TlsConfiguration::Rustls(_) => {
            let connector = rustls_connector(tls_config)?;
            let domain = ServerName::try_from(addr)?.to_owned();
            Box::new(connector.connect(domain, tcp).await?)
        }
    };
    Ok(tls)
}
