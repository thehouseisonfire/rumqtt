use std::panic::AssertUnwindSafe;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use futures_util::FutureExt;

use crate::transport::{HostFuture, OwnedStream, discard_panic_payload};
use crate::{
    CommonConfig, NetworkConfig, NetworkHandling, ProtocolVersion, TransportConnectorConfig,
    TransportFailure, TransportMode, TransportRequest,
};

pub fn io_error(kind: std::io::ErrorKind, failure: TransportFailure) -> std::io::Error {
    let error = std::io::Error::new(kind, failure);
    if failure.retryable() {
        error
    } else {
        rumqttc_v5::TerminalTransportError::new(error).into_io()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("transport error source limit reached")]
pub struct TruncatedSource;

impl TruncatedSource {
    pub fn into_io(self, kind: std::io::ErrorKind) -> std::io::Error {
        rumqttc_v5::TerminalTransportError::new(std::io::Error::new(kind, self)).into_io()
    }
}

pub fn io_failure(mut error: &std::io::Error) -> Result<Option<TransportFailure>, TruncatedSource> {
    // Host errors can block or panic in source(). Only unwrap known containers.
    for _ in 0..super::native_failure::SOURCE_BUDGET {
        let Some(inner) = error.get_ref() else {
            return Ok(None);
        };
        if let Some(terminal) = inner.downcast_ref::<rumqttc_v5::TerminalTransportError>() {
            error = terminal.get_ref();
        } else if inner.is::<TruncatedSource>() {
            return Err(TruncatedSource);
        } else {
            return Ok(inner.downcast_ref::<TransportFailure>().copied());
        }
    }
    // Preserve the terminal marker without inventing a specific callback failure.
    Err(TruncatedSource)
}

#[cfg_attr(
    not(any(target_os = "android", target_os = "fuchsia", target_os = "linux")),
    allow(
        clippy::missing_const_for_fn,
        reason = "The bind-device implementation allocates on Linux, Android, and Fuchsia"
    )
)]
fn network(options: &rumqttc_v4::NetworkOptions) -> NetworkConfig {
    NetworkConfig {
        tcp_send_buffer_size: options.tcp_send_buffer_size(),
        tcp_receive_buffer_size: options.tcp_recv_buffer_size(),
        tcp_nodelay: options.tcp_nodelay(),
        local_address: options.bind_addr(),
        #[cfg(any(target_os = "android", target_os = "fuchsia", target_os = "linux"))]
        bind_device: options.bind_device().map(str::to_owned),
        #[cfg(not(any(target_os = "android", target_os = "fuchsia", target_os = "linux")))]
        bind_device: None,
        #[cfg(target_os = "linux")]
        mptcp: options.mptcp(),
        #[cfg(not(target_os = "linux"))]
        mptcp: false,
    }
}

async fn connect(
    config: TransportConnectorConfig,
    request: TransportRequest,
) -> std::io::Result<OwnedStream> {
    if std::time::Instant::now() >= request.deadline {
        return Err(TransportFailure::Timeout.into_io());
    }
    let deadline = tokio::time::Instant::from_std(request.deadline);
    let mode = request.mode;
    let network = request.network.clone();
    let work = async {
        let future = crate::runtime::with_host_callback(|| config.connector.connect(request));
        HostFuture::new(future, std::convert::identity).await
    };
    let result = tokio::time::timeout_at(deadline, AssertUnwindSafe(work).catch_unwind()).await;
    let connection = match result {
        Err(_) => return Err(TransportFailure::Timeout.into_io()),
        Ok(Err(payload)) => {
            discard_panic_payload(payload);
            return Err(TransportFailure::Panic.into_io());
        }
        Ok(Ok(result)) => result.map_err(TransportFailure::into_io)?,
    };
    // A host can return Ready after spending the budget inside its callback.
    // Tokio's timeout polls ready work first, so check the boundary explicitly.
    if tokio::time::Instant::now() >= deadline {
        return Err(TransportFailure::Timeout.into_io());
    }
    if connection.mode != mode {
        return Err(TransportFailure::Composition.into_io());
    }
    if connection.network_handling == NetworkHandling::NotApplicable
        && network != NetworkConfig::default()
    {
        return Err(TransportFailure::NetworkOptions.into_io());
    }
    Ok(OwnedStream::new(connection.io))
}

#[allow(
    deprecated,
    reason = "Atomic fetch_update is available at the workspace MSRV"
)]
fn request(
    client_id: &str,
    mode: TransportMode,
    protocol: ProtocolVersion,
    target: String,
    options: &rumqttc_v4::NetworkOptions,
    generation: &AtomicU64,
) -> std::io::Result<TransportRequest> {
    let generation = generation
        .fetch_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_add(1))
        .map_err(|_| TransportFailure::ResourceLimit.into_io())?
        + 1;
    Ok(TransportRequest {
        protocol,
        client_id: client_id.to_owned(),
        target,
        generation,
        deadline: options
            .connection_deadline()
            .ok_or_else(|| TransportFailure::InvalidResult.into_io())?,
        network: network(options),
        mode,
    })
}

pub(super) fn configure_v4(options: &mut rumqttc_v4::MqttOptions, common: &CommonConfig) {
    let Some(config) = common.connector.clone() else {
        return;
    };
    let client_id = common.client_id.clone();
    let generation = Arc::new(AtomicU64::new(0));
    options.set_socket_connector(move |target, options| {
        let config = config.clone();
        let request = request(
            &client_id,
            config.mode,
            ProtocolVersion::V4,
            target,
            &options,
            &generation,
        );
        async move { connect(config, request?).await }
    });
}

pub(super) fn configure_v5(options: &mut rumqttc_v5::MqttOptions, common: &CommonConfig) {
    let Some(config) = common.connector.clone() else {
        return;
    };
    let client_id = common.client_id.clone();
    let generation = Arc::new(AtomicU64::new(0));
    options.set_socket_connector(move |target, options| {
        let config = config.clone();
        let request = request(
            &client_id,
            config.mode,
            ProtocolVersion::V5,
            target,
            &options,
            &generation,
        );
        async move { connect(config, request?).await }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        TransportConnection, TransportFuture, TransportIo, TransportIoFuture, TransportMode,
    };
    use bytes::Bytes;
    use std::sync::atomic::AtomicUsize;
    use std::time::{Duration, Instant};

    #[test]
    fn deeply_nested_terminal_markers_survive_sanitization_without_a_guessed_cause() {
        let mut source = TransportFailure::Timeout.into_io();
        for _ in 0..super::super::native_failure::SOURCE_BUDGET {
            source = rumqttc_v5::TerminalTransportError::new(source).into_io();
        }
        let truncated = io_failure(&source).unwrap_err();
        let saved = truncated.into_io(source.kind());
        assert_eq!(io_failure(&saved), Err(TruncatedSource));
        let error = super::super::v5::map_connection_error(&saved.into());
        assert!(error.source_truncated());
        assert!(!error.retryable());
        assert_eq!(error.transport_failure(), None);
        assert_eq!(
            error.native_failure().unwrap().io_kind,
            Some(crate::NativeIoKind::TimedOut)
        );
    }

    struct Io;
    impl TransportIo for Io {
        fn read(&self, _: usize) -> TransportIoFuture<Bytes> {
            Box::pin(async { Ok(Bytes::new()) })
        }
        fn write(&self, bytes: Bytes) -> TransportIoFuture<usize> {
            Box::pin(async move { Ok(bytes.len()) })
        }
        fn flush(&self) -> TransportIoFuture<()> {
            Box::pin(async { Ok(()) })
        }
        fn shutdown(&self) -> TransportIoFuture<()> {
            self.flush()
        }
    }
    struct Host {
        calls: Arc<AtomicUsize>,
        blocking: bool,
    }
    impl crate::TransportConnector for Host {
        fn connect(&self, _: TransportRequest) -> TransportFuture {
            self.calls.fetch_add(1, Ordering::SeqCst);
            if self.blocking {
                std::thread::sleep(Duration::from_millis(30));
            }
            Box::pin(async {
                Ok(TransportConnection {
                    io: Arc::new(Io),
                    mode: TransportMode::Base,
                    network_handling: NetworkHandling::NotApplicable,
                })
            })
        }
    }
    #[test]
    fn socket_connectors_do_not_retain_startup_password_owners() {
        struct PasswordOwner {
            bytes: Vec<u8>,
            _lifetime: Arc<()>,
        }
        impl AsRef<[u8]> for PasswordOwner {
            fn as_ref(&self) -> &[u8] {
                &self.bytes
            }
        }

        for mqtt5 in [false, true] {
            let lifetime = Arc::new(());
            let retired = Arc::downgrade(&lifetime);
            let mut common = CommonConfig::new("ownership", "localhost", 1883);
            common.password = Some(Bytes::from_owner(PasswordOwner {
                bytes: b"startup-password".to_vec(),
                _lifetime: lifetime,
            }));
            common.connector = Some(TransportConnectorConfig {
                connector: Arc::new(Host {
                    calls: Arc::new(AtomicUsize::new(0)),
                    blocking: false,
                }),
                mode: TransportMode::Base,
            });
            let mut v4 = rumqttc_v4::MqttOptions::new("ownership", ("localhost", 1883));
            let mut v5 = rumqttc_v5::MqttOptions::new("ownership", ("localhost", 1883));
            if mqtt5 {
                configure_v5(&mut v5, &common);
            } else {
                configure_v4(&mut v4, &common);
            }
            drop(common);
            assert!(retired.upgrade().is_none());
            // Native options and their connector closures remain alive until here.
            drop((v4, v5));
        }
    }

    #[tokio::test]
    async fn synchronous_connector_panics_are_contained() {
        struct PanickingConnector;
        impl crate::TransportConnector for PanickingConnector {
            fn connect(&self, _: TransportRequest) -> TransportFuture {
                std::panic::panic_any(String::from("host connector failed"));
            }
        }
        let result = connect(
            TransportConnectorConfig {
                connector: Arc::new(PanickingConnector),
                mode: TransportMode::Base,
            },
            TransportRequest {
                protocol: ProtocolVersion::V4,
                client_id: "panic".into(),
                target: "memory:1883".into(),
                generation: 1,
                deadline: Instant::now() + Duration::from_secs(5),
                network: NetworkConfig::default(),
                mode: TransportMode::Base,
            },
        )
        .await;
        let Err(error) = result else {
            panic!("connector panic must fail the attempt");
        };
        assert_eq!(io_failure(&error), Ok(Some(TransportFailure::Panic)));
    }

    #[tokio::test]
    async fn expired_attempts_do_not_invoke_hosts_or_accept_immediately_ready_late_results() {
        for blocking in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let request = TransportRequest {
                protocol: ProtocolVersion::V4,
                client_id: "deadline".into(),
                target: "memory:1883".into(),
                generation: 1,
                deadline: if blocking {
                    Instant::now() + Duration::from_millis(10)
                } else {
                    Instant::now()
                },
                network: NetworkConfig::default(),
                mode: TransportMode::Base,
            };
            let result = connect(
                TransportConnectorConfig {
                    connector: Arc::new(Host {
                        calls: calls.clone(),
                        blocking,
                    }),
                    mode: TransportMode::Base,
                },
                request,
            )
            .await;
            let Err(error) = result else {
                panic!("late connection accepted")
            };
            assert_eq!(io_failure(&error), Ok(Some(TransportFailure::Timeout)));
            assert_eq!(calls.load(Ordering::SeqCst), usize::from(blocking));
        }
    }
}
