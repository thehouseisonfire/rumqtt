#[cfg(feature = "custom-tls")]
use rumqttc_core::TlsConfiguration;
#[cfg(feature = "use-rustls-no-provider")]
use rumqttc_core::TlsError;

/// Transport methods. Defaults to TCP.
#[derive(Clone)]
pub enum Transport {
    Tcp,
    #[cfg(feature = "custom-tls")]
    Tls(TlsConfiguration),
    #[cfg(unix)]
    Unix,
    #[cfg(feature = "websocket")]
    #[cfg_attr(docsrs, doc(cfg(feature = "websocket")))]
    Ws,
    #[cfg(all(feature = "custom-tls", feature = "websocket"))]
    #[cfg_attr(docsrs, doc(cfg(all(feature = "custom-tls", feature = "websocket"))))]
    Wss(TlsConfiguration),
}

impl Default for Transport {
    fn default() -> Self {
        Self::tcp()
    }
}

impl Transport {
    pub(crate) const fn redirect_identity(&self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            #[cfg(feature = "custom-tls")]
            Self::Tls(_) => "tls",
            #[cfg(unix)]
            Self::Unix => "unix",
            #[cfg(feature = "websocket")]
            Self::Ws => "ws",
            #[cfg(all(feature = "custom-tls", feature = "websocket"))]
            Self::Wss(_) => "wss",
        }
    }

    #[allow(
        clippy::unnecessary_wraps,
        reason = "other targets and feature sets include transports without a default port"
    )]
    pub(crate) const fn redirect_default_port(&self) -> Option<u16> {
        match self {
            Self::Tcp => Some(1883),
            #[cfg(feature = "custom-tls")]
            Self::Tls(_) => Some(8883),
            #[cfg(unix)]
            Self::Unix => None,
            #[cfg(feature = "websocket")]
            Self::Ws => None,
            #[cfg(all(feature = "custom-tls", feature = "websocket"))]
            Self::Wss(_) => None,
        }
    }

    /// Use regular tcp as transport (default)
    #[must_use]
    pub const fn tcp() -> Self {
        Self::Tcp
    }

    #[cfg(feature = "use-rustls-no-provider")]
    #[must_use]
    ///
    /// # Panics
    ///
    /// Panics if the default TLS configuration cannot be built. Use
    /// [`Self::try_tls_with_default_config`] to handle that error explicitly.
    pub fn tls_with_default_config() -> Self {
        Self::try_tls_with_default_config()
            .expect("could not build default TLS transport configuration")
    }

    #[cfg(feature = "use-rustls-no-provider")]
    /// Try to use secure tcp with the default TLS configuration as transport.
    ///
    /// # Errors
    ///
    /// Returns [`TlsError`] if the default TLS configuration cannot be built.
    pub fn try_tls_with_default_config() -> Result<Self, TlsError> {
        Ok(Self::tls_with_config(
            TlsConfiguration::try_default_rustls()?
        ))
    }

    /// Use secure tcp with tls as transport
    #[cfg(feature = "use-rustls-no-provider")]
    #[must_use]
    pub const fn tls(
        ca: Vec<u8>,
        client_auth: Option<(Vec<u8>, Vec<u8>)>,
        alpn: Option<Vec<Vec<u8>>>,
    ) -> Self {
        let config = TlsConfiguration::Simple {
            ca,
            alpn,
            client_auth,
        };

        Self::tls_with_config(config)
    }

    #[cfg(feature = "custom-tls")]
    #[must_use]
    pub const fn tls_with_config(tls_config: TlsConfiguration) -> Self {
        Self::Tls(tls_config)
    }

    #[cfg(unix)]
    #[must_use]
    pub const fn unix() -> Self {
        Self::Unix
    }

    /// Use websockets as transport
    #[cfg(feature = "websocket")]
    #[cfg_attr(docsrs, doc(cfg(feature = "websocket")))]
    #[must_use]
    pub const fn ws() -> Self {
        Self::Ws
    }

    /// Use secure websockets with tls as transport
    #[cfg(all(feature = "use-rustls-no-provider", feature = "websocket"))]
    #[cfg_attr(
        docsrs,
        doc(cfg(all(feature = "use-rustls-no-provider", feature = "websocket")))
    )]
    #[must_use]
    pub const fn wss(
        ca: Vec<u8>,
        client_auth: Option<(Vec<u8>, Vec<u8>)>,
        alpn: Option<Vec<Vec<u8>>>,
    ) -> Self {
        let config = TlsConfiguration::Simple {
            ca,
            client_auth,
            alpn,
        };

        Self::wss_with_config(config)
    }

    #[cfg(all(feature = "custom-tls", feature = "websocket"))]
    #[cfg_attr(docsrs, doc(cfg(all(feature = "custom-tls", feature = "websocket"))))]
    #[must_use]
    pub const fn wss_with_config(tls_config: TlsConfiguration) -> Self {
        Self::Wss(tls_config)
    }

    #[cfg(all(feature = "use-rustls-no-provider", feature = "websocket"))]
    #[cfg_attr(
        docsrs,
        doc(cfg(all(feature = "use-rustls-no-provider", feature = "websocket")))
    )]
    ///
    /// # Panics
    ///
    /// Panics if the default TLS configuration cannot be built. Use
    /// [`Self::try_wss_with_default_config`] to handle that error explicitly.
    #[must_use]
    pub fn wss_with_default_config() -> Self {
        Self::try_wss_with_default_config()
            .expect("could not build default WSS transport configuration")
    }

    #[cfg(all(feature = "use-rustls-no-provider", feature = "websocket"))]
    #[cfg_attr(
        docsrs,
        doc(cfg(all(feature = "use-rustls-no-provider", feature = "websocket")))
    )]
    /// Try to use secure websockets with the default TLS configuration as transport.
    ///
    /// # Errors
    ///
    /// Returns [`TlsError`] if the default TLS configuration cannot be built.
    pub fn try_wss_with_default_config() -> Result<Self, TlsError> {
        Ok(Self::Wss(TlsConfiguration::try_default_rustls()?))
    }
}

#[cfg(test)]
mod tests {
    #[cfg(all(
        feature = "use-rustls-no-provider",
        any(
            feature = "use-rustls-aws-lc",
            feature = "use-rustls-ring",
            feature = "use-rustls-graviola"
        )
    ))]
    #[test]
    fn tls_default_config_uses_rustls() {
        match super::Transport::tls_with_default_config() {
            super::Transport::Tls(rumqttc_core::TlsConfiguration::Rustls(_)) => {}
            _ => panic!("expected rustls default tls configuration"),
        }
    }

    #[cfg(all(
        feature = "use-rustls-no-provider",
        any(
            feature = "use-rustls-aws-lc",
            feature = "use-rustls-ring",
            feature = "use-rustls-graviola"
        )
    ))]
    #[test]
    fn try_tls_default_config_uses_rustls() {
        match super::Transport::try_tls_with_default_config() {
            Ok(super::Transport::Tls(rumqttc_core::TlsConfiguration::Rustls(_))) => {}
            _ => panic!("expected rustls default tls configuration"),
        }
    }

    #[cfg(all(
        feature = "websocket",
        feature = "use-rustls-no-provider",
        any(
            feature = "use-rustls-aws-lc",
            feature = "use-rustls-ring",
            feature = "use-rustls-graviola"
        )
    ))]
    #[test]
    fn wss_default_config_uses_rustls() {
        match super::Transport::wss_with_default_config() {
            super::Transport::Wss(rumqttc_core::TlsConfiguration::Rustls(_)) => {}
            _ => panic!("expected rustls default wss configuration"),
        }
    }

    #[cfg(all(
        feature = "websocket",
        feature = "use-rustls-no-provider",
        any(
            feature = "use-rustls-aws-lc",
            feature = "use-rustls-ring",
            feature = "use-rustls-graviola"
        )
    ))]
    #[test]
    fn try_wss_default_config_uses_rustls() {
        match super::Transport::try_wss_with_default_config() {
            Ok(super::Transport::Wss(rumqttc_core::TlsConfiguration::Rustls(_))) => {}
            _ => panic!("expected rustls default wss configuration"),
        }
    }
}
