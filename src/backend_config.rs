use std::time::Duration;
use tokio::sync::{Mutex, MutexGuard};
use tokio::time::{sleep_until, Instant};

pub(crate) const WEB_INTERVAL: Duration = Duration::from_secs(20);
pub(crate) const API_INTERVAL: Duration = Duration::from_secs(600);

// Each backend owns its client and cooldown. Waiting for one must not
// block another backend or any cache access.
pub(crate) struct Backend<T> {
    state: Mutex<(T, Instant)>,
    interval: Duration,
}

impl<T> Backend<T> {
    pub(crate) fn new(client: T, interval: Duration) -> Self {
        Self {
            state: Mutex::new((client, Instant::now())),
            interval,
        }
    }

    pub(crate) async fn acquire(&self) -> Lease<'_, T> {
        let state = self.state.lock().await;
        if state.1 > Instant::now() {
            sleep_until(state.1).await;
        }
        Lease {
            state,
            interval: self.interval,
        }
    }
}

pub(crate) struct Lease<'a, T> {
    state: MutexGuard<'a, (T, Instant)>,
    interval: Duration,
}

impl<T> Lease<'_, T> {
    pub(crate) fn client(&mut self) -> &mut T {
        &mut self.state.0
    }
}

impl<T> Drop for Lease<'_, T> {
    fn drop(&mut self) {
        // Count even cancelled or timed-out attempts. Losing a select! while
        // waiting for a slot never constructs a lease and costs no request.
        self.state.1 = Instant::now() + self.interval;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn busy_api_does_not_block_web_or_reset_its_cooldown() {
        let api = Backend::new((), API_INTERVAL);
        let web = Backend::new((), WEB_INTERVAL);
        let busy = api.acquire().await;
        tokio::select! {
            biased;
            _ = api.acquire()=>panic!("double lease"),
            _ = web.acquire()=>{},
        }
        drop(busy);
        assert!(
            tokio::time::timeout(Duration::from_millis(10), web.acquire())
                .await
                .is_err()
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(10), api.acquire())
                .await
                .is_err()
        );
    }
}
