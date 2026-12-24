// SPDX-License-Identifier: MIT
// Copyright (c) 2026 eunomia-bpf org.

//! Process-wide shutdown request shared by the collector and capture runners.
//!
//! A signal can arrive before any waiter starts (for example while a probe is
//! still scanning a binary for attach offsets). The flag and the notifier are
//! checked together so an early request is never lost and a later waiter
//! observes it immediately.

use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::Notify;

struct Shutdown {
    requested: AtomicBool,
    notify: Notify,
}

impl Shutdown {
    fn new() -> Self {
        Self {
            requested: AtomicBool::new(false),
            notify: Notify::new(),
        }
    }

    fn request(&self) {
        self.requested.store(true, Ordering::SeqCst);
        self.notify.notify_waiters();
    }

    fn requested(&self) -> bool {
        self.requested.load(Ordering::SeqCst)
    }

    async fn wait(&self) {
        if self.requested() {
            return;
        }
        let notified = self.notify.notified();
        tokio::pin!(notified);
        // Register before the second flag check: either the request happened
        // before registration (and the flag is visible below), or it happens
        // after registration (and notify_waiters wakes this future).
        notified.as_mut().enable();
        if self.requested() {
            return;
        }
        notified.await;
    }
}

static SHUTDOWN: OnceLock<Shutdown> = OnceLock::new();

fn state() -> &'static Shutdown {
    SHUTDOWN.get_or_init(Shutdown::new)
}

/// Record that shutdown was requested and wake any current waiters.
pub fn request() {
    state().request();
}

/// Whether shutdown was requested at any point in this process.
pub fn requested() -> bool {
    state().requested()
}

/// Wait until shutdown is requested, returning immediately if it already was.
pub async fn wait() {
    state().wait().await;
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn request_before_wait_is_not_lost() {
        let shutdown = Shutdown::new();
        shutdown.request();
        tokio::time::timeout(Duration::from_millis(100), shutdown.wait())
            .await
            .expect("an early request must complete wait() immediately");
    }

    #[tokio::test]
    async fn waiter_registered_before_request_is_woken() {
        let shutdown = Arc::new(Shutdown::new());
        let waiter = Arc::clone(&shutdown);
        let task = tokio::spawn(async move { waiter.wait().await });
        tokio::task::yield_now().await;
        shutdown.request();
        tokio::time::timeout(Duration::from_millis(100), task)
            .await
            .expect("waiter must be woken")
            .expect("waiter task must not panic");
    }
}
