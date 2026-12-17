use super::NetworkError;
use std::future::Future;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

/// Host-owned stop conditions, independent of guest clocks. A healthy
/// handover does not signal cancellation or give the next dispatch a token
/// for work already in flight.
#[derive(Clone, Default)]
pub struct NetworkLifetime {
    cancel: Option<CancellationToken>,
    deadline: Option<Instant>,
}

impl NetworkLifetime {
    pub fn dispatch(cancel: CancellationToken) -> Self {
        Self {
            cancel: Some(cancel),
            deadline: None,
        }
    }

    pub fn initialization(cancel: CancellationToken, deadline: Instant) -> Self {
        Self {
            cancel: Some(cancel),
            deadline: Some(deadline),
        }
    }

    async fn stopped(&self) -> NetworkError {
        let cancelled = async {
            match &self.cancel {
                Some(token) => token.cancelled().await,
                None => std::future::pending().await,
            }
        };
        let expired = async {
            match self.deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            biased;
            ()=cancelled => NetworkError::Cancelled,
            ()=expired => NetworkError::Timeout,
        }
    }

    /// Check before polling each phase, including an already-ready result.
    /// Dropping a losing future cancels its child work and releases permits.
    pub(in crate::wasm_sandbox) async fn guard<T>(
        &self,
        work: impl Future<Output = T>,
    ) -> Result<T, NetworkError> {
        if self
            .cancel
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
        {
            return Err(NetworkError::Cancelled);
        }
        if self.deadline.is_some_and(|at| Instant::now() >= at) {
            return Err(NetworkError::Timeout);
        }
        tokio::select! {
            biased;
            cause = self.stopped() => Err(cause),
            result=work=>Ok(result),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::time::Duration;

    #[tokio::test(start_paused = true)]
    async fn deadline_drops_the_wait_and_never_starts_the_next_phase() {
        let cancel = CancellationToken::new();
        let until = Instant::now() + Duration::from_secs(1);
        let scope = NetworkLifetime::initialization(cancel.clone(), until);
        let (sent, received) = tokio::sync::oneshot::channel::<()>();
        assert!(matches!(
            scope.guard(received).await,
            Err(NetworkError::Timeout)
        ));
        assert!(sent.is_closed());
        let mut polled = false;
        assert!(matches!(
            scope
                .guard(async {
                    polled = true;
                })
                .await,
            Err(NetworkError::Timeout)
        ));
        assert!(!polled);
        cancel.cancel();
        assert!(matches!(
            scope
                .guard(async {
                    polled = true;
                })
                .await,
            Err(NetworkError::Cancelled)
        ));
        assert!(!polled);
    }
}
