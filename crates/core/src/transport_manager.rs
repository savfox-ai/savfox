use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::time::Instant;

const COOLDOWN: Duration = Duration::from_secs(300);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Fallback {
    #[default]
    Ready,
    Until(Instant),
    Probing(Instant),
    Disabled,
}

#[derive(Clone, Debug, Default)]
pub struct TransportManager {
    fallback: Arc<Mutex<Fallback>>,
}

impl TransportManager {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn state(&self) -> std::sync::MutexGuard<'_, Fallback> {
        self.fallback.lock().unwrap_or_else(|err| err.into_inner())
    }

    #[must_use]
    pub fn disable_websockets(&self) -> bool {
        *self.state() != Fallback::Ready
    }

    #[must_use]
    pub fn activate_http_fallback(&self, websocket_enabled: bool) -> bool {
        websocket_enabled && self.record_failure(None, None)
    }

    pub(crate) fn record_failure(
        &self,
        status: Option<u16>,
        retry_after: Option<Duration>,
    ) -> bool {
        let mut state = self.state();
        let was_ready = *state == Fallback::Ready;
        let until = Instant::now().checked_add(COOLDOWN.max(retry_after.unwrap_or_default()));
        *state = match (*state, status, until) {
            (Fallback::Disabled, ..) | (_, Some(426), _) | (_, _, None) => Fallback::Disabled,
            (Fallback::Until(previous) | Fallback::Probing(previous), _, Some(next)) => {
                Fallback::Until(previous.max(next))
            }
            (_, _, Some(next)) => Fallback::Until(next),
        };
        was_ready
    }

    // Reserve a single probe. If its future is dropped, the lease expires on its own.
    pub(crate) fn start_probe(&self) -> Option<Instant> {
        let mut state = self.state();
        if let Fallback::Until(deadline) | Fallback::Probing(deadline) = *state
            && Instant::now() >= deadline
        {
            let lease = Instant::now() + COOLDOWN;
            *state = Fallback::Probing(lease);
            return Some(lease);
        }
        None
    }

    pub(crate) fn probe_connected(&self, lease: Instant) {
        let mut state = self.state();
        if *state == Fallback::Probing(lease) {
            *state = Fallback::Ready;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test(start_paused = true)]
    async fn transport_manager_reserves_one_probe_after_server_delay() {
        let shared = TransportManager::new();
        assert!(shared.record_failure(Some(503), Some(COOLDOWN * 2)));
        tokio::time::advance(COOLDOWN).await;
        assert!(shared.start_probe().is_none());
        tokio::time::advance(COOLDOWN).await;
        let lease = shared.start_probe().unwrap();
        assert!(shared.clone().start_probe().is_none());
        shared.probe_connected(lease);
        assert!(!shared.disable_websockets());
    }

    #[tokio::test(start_paused = true)]
    async fn transport_manager_stale_probe_cannot_clear_a_concurrent_failure() {
        let manager = TransportManager::new();
        assert!(manager.activate_http_fallback(true));
        tokio::time::advance(COOLDOWN).await;
        let stale = manager.start_probe().unwrap();
        // Same clock tick and deadline, but the late failure invalidates the probe.
        manager.record_failure(Some(503), None);
        manager.probe_connected(stale);
        assert!(manager.disable_websockets());
        tokio::time::advance(COOLDOWN).await;
        assert!(manager.start_probe().is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn transport_manager_upgrade_required_ignores_stale_success() {
        let shared = TransportManager::new();
        assert!(shared.activate_http_fallback(true));
        assert!(shared.start_probe().is_none());
        tokio::time::advance(COOLDOWN).await;
        let lease = shared.start_probe().unwrap();
        shared.record_failure(Some(426), None);
        shared.probe_connected(lease);
        tokio::time::advance(COOLDOWN * 2).await;
        assert!(shared.disable_websockets());
        assert!(shared.start_probe().is_none());
    }
}
