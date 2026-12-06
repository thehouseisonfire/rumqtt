#[cfg(feature = "use-native-tls")]
#[path = "native_tls_io.rs"]
mod native_tls_io;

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

#[cfg(feature = "use-native-tls")]
use tokio_native_tls::TlsConnector as NativeTlsConnector;

#[cfg(feature = "use-native-tls")]
use tokio_native_tls::native_tls::{Error as NativeTlsError, Identity};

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
    #[cfg(feature = "use-native-tls")]
    #[error("Native TLS error {0}")]
    NativeTls(#[from] NativeTlsError),
    /// Unsupported or not-enabled TLS backend for the given configuration
    #[error("TLS configuration is unsupported by the enabled TLS backends")]
    UnsupportedBackendConfiguration,
}

#[cfg(feature = "use-rustls-no-provider")]
type RustlsClientConfigBuilder = ConfigBuilder<ClientConfig, WantsVerifier>;

#[cfg(feature = "use-rustls-no-provider")]
/// Select the installed or feature-selected Rustls crypto provider.
///
/// # Errors
/// Returns an error if no crypto provider is available.
pub fn rustls_crypto_provider() -> Result<Arc<CryptoProvider>, Error> {
    if let Some(provider) = CryptoProvider::get_default() {
        return Ok(Arc::clone(provider));
    }

    let provider: Option<CryptoProvider> = {
        #[cfg(all(feature = "use-rustls-ring", not(feature = "use-rustls-aws-lc")))]
        {
            #[allow(
                deprecated,
                reason = "The explicit Ring feature supports deployments that choose Ring without post-quantum algorithms"
            )]
            let provider = rustls::crypto::ring::default_provider();
            Some(provider)
        }

        #[cfg(all(feature = "use-rustls-aws-lc", not(feature = "use-rustls-ring")))]
        {
            Some(rustls::crypto::aws_lc_rs::default_provider())
        }

        #[cfg(not(any(
            all(feature = "use-rustls-ring", not(feature = "use-rustls-aws-lc")),
            all(feature = "use-rustls-aws-lc", not(feature = "use-rustls-ring"))
        )))]
        {
            None
        }
    };

    provider
        .map(Arc::new)
        .ok_or(Error::CryptoProviderUnavailable)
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
    let builder = rustls_client_config_builder()?.with_root_certificates(roots);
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
        #[allow(unreachable_patterns)]
        _ => return Err(Error::UnsupportedBackendConfiguration),
    };

    Ok(RustlsConnector::from(config))
}

#[cfg(feature = "use-native-tls")]
// The number of unsupported configuration variants depends on the enabled backends.
#[allow(clippy::match_wildcard_for_single_variants)]
pub fn native_tls_connector(tls_config: &TlsConfiguration) -> Result<NativeTlsConnector, Error> {
    let connector = match tls_config {
        TlsConfiguration::SimpleNative { ca, client_auth } => {
            let cert = native_tls::Certificate::from_pem(ca)?;

            let mut connector_builder = native_tls::TlsConnector::builder();
            connector_builder.add_root_certificate(cert);

            if let Some((der, password)) = client_auth {
                let identity = Identity::from_pkcs12(der, password)?;
                connector_builder.identity(identity);
            }

            connector_builder.build()?
        }
        TlsConfiguration::Native => native_tls::TlsConnector::new()?,
        TlsConfiguration::NativeConnector(connector) => connector.to_owned(),
        #[allow(unreachable_patterns)]
        _ => return Err(Error::UnsupportedBackendConfiguration),
    };

    Ok(connector.into())
}

/// Returns the appropriate TLS connector for websocket connections based on the
/// TLS configuration.
#[cfg(all(
    feature = "websocket",
    feature = "use-native-tls",
    not(feature = "use-rustls-no-provider")
))]
/// Builds the native-TLS connector used by secure WebSocket transports.
///
/// # Errors
///
/// Returns [`Error::NativeTls`] if certificates, identities, or the platform
/// connector cannot be built, and [`Error::UnsupportedBackendConfiguration`]
/// for a non-native TLS configuration.
pub fn websocket_tls_connector(
    tls_config: &TlsConfiguration,
) -> Result<tokio_native_tls::TlsConnector, Error> {
    match tls_config {
        TlsConfiguration::Native
        | TlsConfiguration::NativeConnector(_)
        | TlsConfiguration::SimpleNative { .. } => {
            // For native-tls, we need to use the sync connector for websockets
            let connector = match tls_config {
                TlsConfiguration::SimpleNative { ca, client_auth } => {
                    let cert = native_tls::Certificate::from_pem(ca)?;
                    let mut connector_builder = native_tls::TlsConnector::builder();
                    connector_builder.add_root_certificate(cert);

                    if let Some((der, password)) = client_auth {
                        let identity = Identity::from_pkcs12(der, password)?;
                        connector_builder.identity(identity);
                    }

                    connector_builder.build()?
                }
                TlsConfiguration::Native => native_tls::TlsConnector::new()?,
                TlsConfiguration::NativeConnector(connector) => connector.to_owned(),
                _ => return Err(Error::UnsupportedBackendConfiguration),
            };
            Ok(connector.into())
        }
        #[allow(unreachable_patterns)]
        _ => Err(Error::UnsupportedBackendConfiguration),
    }
}

/// Returns the appropriate TLS connector for websocket connections based on the
/// TLS configuration.
#[cfg(all(
    feature = "websocket",
    feature = "use-rustls-no-provider",
    not(feature = "use-native-tls")
))]
/// Builds the rustls connector used by secure WebSocket transports.
///
/// # Errors
///
/// Returns an error if the rustls configuration is invalid, its certificates
/// or private key cannot be parsed, no crypto provider is available, or the
/// selected TLS configuration is unsupported.
pub fn websocket_tls_connector(
    tls_config: &TlsConfiguration,
) -> Result<tokio_rustls::TlsConnector, Error> {
    match tls_config {
        TlsConfiguration::Simple { .. } | TlsConfiguration::Rustls(_) => {
            let connector = rustls_connector(tls_config)?;
            Ok(connector)
        }
        #[allow(unreachable_patterns)]
        _ => Err(Error::UnsupportedBackendConfiguration),
    }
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
        #[cfg(feature = "use-native-tls")]
        TlsConfiguration::Native
        | TlsConfiguration::NativeConnector(_)
        | TlsConfiguration::SimpleNative { .. } => {
            let connector = native_tls_connector(tls_config)?;
            Box::new(native_tls_io::connect(&connector, addr, tcp).await?)
        }
        #[allow(unreachable_patterns)]
        _ => return Err(Error::UnsupportedBackendConfiguration),
    };
    Ok(tls)
}

#[cfg(all(test, feature = "use-rustls-no-provider", feature = "use-native-tls"))]
mod tests {
    use super::{Error, native_tls_connector, rustls_connector};
    use crate::TlsConfiguration;

    #[test]
    fn rustls_connector_rejects_native_tls_configuration() {
        assert!(matches!(
            rustls_connector(&TlsConfiguration::Native),
            Err(Error::UnsupportedBackendConfiguration)
        ));
    }

    #[test]
    fn native_tls_connector_rejects_rustls_configuration() {
        let configuration = TlsConfiguration::Simple {
            ca: Vec::new(),
            alpn: None,
            client_auth: None,
        };

        assert!(matches!(
            native_tls_connector(&configuration),
            Err(Error::UnsupportedBackendConfiguration)
        ));
    }
}
