#![cfg(all(
    feature = "use-rustls-no-provider",
    not(any(feature = "use-rustls-ring", feature = "use-rustls-aws-lc"))
))]

mod support;

use bytes::Bytes;
#[cfg(feature = "graviola-provider-proof")]
use rumqttc_core::GraviolaUnsupportedCpu;
use rumqttc_wrapper_core::{ClientConfig, ErrorKind, TlsConfig, TlsRootPolicy, TransportConfig};
#[cfg(feature = "graviola-provider-proof")]
use rumqttc_wrapper_core::{Error, NativeFailureCode, NativeFailureDomain};
use std::time::Duration;

#[cfg(not(feature = "graviola-provider-proof"))]
#[test]
fn providerless_rustls_requires_a_process_default_provider() {
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    let configs = tls_configs();
    for config in &configs {
        assert_eq!(
            support::start(config.clone()).unwrap_err().kind(),
            ErrorKind::Tls
        );
    }
    start_with_process_default(configs);
}

#[cfg(feature = "graviola-provider-proof")]
#[test]
fn co_linked_graviola_is_used_until_a_process_default_is_installed() {
    assert!(rustls::crypto::CryptoProvider::get_default().is_none());
    let configs = tls_configs();
    match rumqttc_core::rustls_crypto_provider() {
        Ok(_) => {
            for config in &configs {
                start_and_close(config.clone());
            }
        }
        Err(error) => {
            assert!(GraviolaUnsupportedCpu::is_cause_of(&error));
            for config in &configs {
                assert_unsupported_graviola_cpu(&support::start(config.clone()).unwrap_err());
            }
        }
    }
    start_with_process_default(configs);
}

fn tls_configs() -> [ClientConfig; 2] {
    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])
        .unwrap()
        .cert
        .pem();

    [
        ClientConfig::v4("provider-test", "localhost", 8883),
        ClientConfig::v5("provider-test", "localhost", 8883),
    ]
    .map(|mut config| {
        config.common.transport = TransportConfig::Tls(TlsConfig {
            roots: TlsRootPolicy::Pem(Bytes::from(certificate.clone())),
            ..TlsConfig::default()
        });
        config
    })
}

fn start_with_process_default(configs: [ClientConfig; 2]) {
    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .unwrap_or_else(|_| panic!("failed to install process default provider"));
    for config in configs {
        start_and_close(config);
    }
}

fn start_and_close(config: ClientConfig) {
    let client = support::start(config).unwrap();
    client.closer().close_now(Duration::from_secs(5)).unwrap();
    client.join(Duration::from_secs(5)).unwrap();
}

#[cfg(feature = "graviola-provider-proof")]
#[track_caller]
fn assert_unsupported_graviola_cpu(error: &Error) {
    assert_eq!(error.kind(), ErrorKind::Configuration);
    assert!(!error.retryable());
    let details = error.native_failure().unwrap();
    assert_eq!(
        (details.domain, details.code),
        (NativeFailureDomain::Tls, NativeFailureCode::Configuration)
    );
}

#[cfg(all(
    feature = "graviola-provider-proof",
    debug_assertions,
    any(target_arch = "x86_64", target_arch = "aarch64")
))]
#[test]
fn unsupported_graviola_cpu_is_classified_during_tls_configuration() {
    use rumqttc_wrapper_core::{
        TlsCallbackReason, TlsExternalIdentity, TlsExternalIdentityConfig, TlsIdentityProvider,
        TlsIdentityRequest, TlsSigningRequest,
    };
    use std::sync::Arc;

    struct UnusedIdentityProvider;
    impl TlsIdentityProvider for UnusedIdentityProvider {
        fn select(&self, _: &TlsIdentityRequest<'_>) -> Result<Option<usize>, TlsCallbackReason> {
            panic!("identity validation invoked the selection callback");
        }

        fn sign(&self, _: &TlsSigningRequest<'_>) -> Result<Vec<u8>, TlsCallbackReason> {
            panic!("identity validation invoked the signing callback");
        }
    }

    const CHILD: &str = "RUMQTTC_TEST_GRAVIOLA_CPU_CHILD";
    if std::env::var_os(CHILD).is_none() {
        let output = support::process_output(
            std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "unsupported_graviola_cpu_is_classified_during_tls_configuration",
                ])
                .env(CHILD, "1")
                .env("GRAVIOLA_CPU_DISABLE_aes", "1"),
        );
        assert!(
            output.status.success(),
            "Graviola CPU subprocess failed\n{}\n{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return;
    }

    let error = rumqttc_core::rustls_crypto_provider().unwrap_err();
    assert!(GraviolaUnsupportedCpu::is_cause_of(&error));
    for mut config in [
        ClientConfig::v4("graviola-test", "localhost", 8883),
        ClientConfig::v5("graviola-test", "localhost", 8883),
    ] {
        config.common.transport = TransportConfig::Tls(TlsConfig::default());
        assert_unsupported_graviola_cpu(&support::start(config).unwrap_err());
    }

    let certificate = rcgen::generate_simple_self_signed(vec!["localhost".into()])
        .unwrap()
        .cert
        .pem();
    let identity = TlsExternalIdentity {
        certificate_pem: certificate.into(),
        key_id: Bytes::from_static(b"host-key"),
        signature_schemes: vec![0x0403],
    };
    let error = TlsExternalIdentityConfig::new(vec![identity], Arc::new(UnusedIdentityProvider))
        .unwrap_err();
    assert_unsupported_graviola_cpu(&error);
}
