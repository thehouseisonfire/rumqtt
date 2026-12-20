#![cfg(feature = "use-rustls-no-provider")]

use rumqttc_core::TlsError;

#[test]
fn rustls_consumers_can_match_the_existing_tls_error_variants() {
    // Keep this match exhaustive to catch changes to the public enum shape.
    fn category(error: &TlsError) -> &'static str {
        match error {
            TlsError::Addr(_) => "address",
            TlsError::Io(_) => "io",
            TlsError::WebPki(_) => "certificate validation",
            TlsError::DNSName(_) => "server name",
            TlsError::TLS(_) => "rustls",
            TlsError::NativeCerts(_) => "native certificates",
            TlsError::CryptoProviderUnavailable => "provider unavailable",
            TlsError::Pem(_) => "pem",
            TlsError::NoValidCertInChain => "ca certificate",
            TlsError::NoValidClientCertInChain => "client certificate",
            TlsError::NoValidKeyInChain => "client key",
            TlsError::UnsupportedBackendConfiguration => "unsupported backend",
        }
    }

    assert_eq!(
        category(&TlsError::CryptoProviderUnavailable),
        "provider unavailable"
    );
}
