pub use rumqttc_core::TlsError as Error;
pub use rumqttc_core::tls_connect_with_deadline;

#[cfg(all(test, not(feature = "use-rustls-no-provider")))]
pub(crate) fn test_tls_config() -> rumqttc_core::TlsConfiguration {
    use rumqttc_core::{DynAsyncReadWrite, TlsConfiguration, TlsHandshakeConnector};
    use std::{future::Future, io, pin::Pin, sync::Arc, time::Instant};

    #[derive(Debug)]
    struct UnusedConnector;

    impl TlsHandshakeConnector for UnusedConnector {
        fn connect(
            &self,
            _server_name: String,
            _port: u16,
            _deadline: Option<Instant>,
            _stream: DynAsyncReadWrite,
        ) -> Pin<Box<dyn Future<Output = io::Result<DynAsyncReadWrite>> + Send>> {
            unreachable!("redirect configuration tests do not open TLS connections")
        }
    }

    TlsConfiguration::Connector(Arc::new(UnusedConnector))
}
