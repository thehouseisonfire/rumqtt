use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use rumqttc::{
    AsyncAuthChallenge, AsyncAuthContext, AsyncAuthenticator, AuthAction, AuthContext, AuthError,
    AuthFuture, AuthProperties, Authenticator,
};

#[derive(Debug, Default)]
pub struct Authority {
    pub successes: AtomicUsize,
    pub failures: Mutex<Vec<AuthError>>,
}

impl AsyncAuthenticator for Authority {
    fn respond(&self, _: AsyncAuthContext, challenge: AsyncAuthChallenge) -> AuthFuture {
        if matches!(challenge, AsyncAuthChallenge::Success { .. }) {
            self.successes.fetch_add(1, Ordering::Relaxed);
        }
        Box::pin(async { Ok(AuthAction::Complete) })
    }

    fn failure(&self, _: AsyncAuthContext, error: AuthError) {
        self.failures.lock().unwrap().push(error);
    }
}

impl Authenticator for Authority {
    fn start(&mut self, _: AuthContext<'_>) -> Result<Option<AuthProperties>, AuthError> {
        Ok(None)
    }

    fn continue_auth(
        &mut self,
        _: AuthContext<'_>,
        _: Option<AuthProperties>,
    ) -> Result<AuthAction, AuthError> {
        panic!("no continuation in this exchange")
    }

    fn success(&mut self, _: AuthContext<'_>, _: Option<AuthProperties>) -> Result<(), AuthError> {
        self.successes.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    fn failure(&mut self, _: AuthContext<'_>, error: AuthError) {
        self.failures.lock().unwrap().push(error);
    }
}
