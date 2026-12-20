#![cfg(all(
    feature = "rustls-platform-verifier",
    not(target_os = "android"),
    any(
        feature = "use-rustls-aws-lc",
        feature = "use-rustls-ring",
        feature = "use-rustls-graviola"
    )
))]

use rumqttc_core::{TlsConfiguration, TlsError};

#[test]
fn platform_verifier_config_validates_client_identity() {
    #[cfg(all(unix, not(target_vendor = "apple"), not(target_arch = "wasm32")))]
    {
        const CHILD: &str = "RUMQTTC_TEST_PLATFORM_VERIFIER_CHILD";
        // The Unix verifier reads roots from the environment. Override them
        // in a child process so other tests retain their own trust settings.
        if std::env::var_os(CHILD).is_none() {
            let output = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "platform_verifier_config_validates_client_identity",
                ])
                .env(CHILD, "1")
                .env(
                    "SSL_CERT_FILE",
                    concat!(
                        env!("CARGO_MANIFEST_DIR"),
                        "/tests/fixtures/platform-verifier-ca.crt"
                    ),
                )
                .env_remove("SSL_CERT_DIR")
                .output()
                .expect("run the platform verifier test with the fixture CA");
            assert!(
                output.status.success(),
                "platform verifier subprocess failed\n{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return;
        }
    }

    let configuration = TlsConfiguration::try_rustls_with_platform_verifier(None)
        .expect("build a platform verifier configuration");
    assert!(matches!(configuration, TlsConfiguration::Rustls(_)));
    assert!(matches!(
        TlsConfiguration::try_rustls_with_platform_verifier(Some((Vec::new(), Vec::new()))),
        Err(TlsError::NoValidClientCertInChain)
    ));
}
