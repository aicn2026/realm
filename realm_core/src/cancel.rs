//! Hierarchical cancellation token.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::Notify;

const PRUNE_THRESHOLD: usize = 64;

#[derive(Default)]
struct Inner {
    cancelled: AtomicBool,
    notify: Notify,
    children: Mutex<Vec<Weak<Inner>>>,
}

impl Inner {
    fn cancel(&self) {
        if self.cancelled.swap(true, Ordering::AcqRel) {
            return;
        }
        self.notify.notify_waiters();

        let children = std::mem::take(&mut *self.children.lock().unwrap());
        for child in children.iter().filter_map(Weak::upgrade) {
            child.cancel();
        }
    }
}

/// A cancellation token, cancelling it also cancels all of its children.
#[derive(Clone, Default)]
pub struct Token(Arc<Inner>);

impl Token {
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a child token, which is cancelled together with this one.
    pub fn child(&self) -> Self {
        let child = Token::new();

        let mut children = self.0.children.lock().unwrap();
        if self.is_cancelled() {
            drop(children);
            child.cancel();
            return child;
        }

        if children.len() >= PRUNE_THRESHOLD && children.len().is_power_of_two() {
            children.retain(|x| x.strong_count() > 0);
        }
        children.push(Arc::downgrade(&child.0));

        child
    }

    pub fn cancel(&self) {
        self.0.cancel();
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.cancelled.load(Ordering::Acquire)
    }

    /// Wait until cancelled.
    pub async fn cancelled(&self) {
        loop {
            let notified = self.0.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if self.is_cancelled() {
                return;
            }

            notified.await;
        }
    }
}

impl std::fmt::Debug for Token {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Token").field("cancelled", &self.is_cancelled()).finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn cancel_propagates_to_children() {
        let root = Token::new();
        let a = root.child();
        let b = a.child();

        let wait = tokio::spawn({
            let b = b.clone();
            async move { b.cancelled().await }
        });

        tokio::time::sleep(Duration::from_millis(10)).await;
        root.cancel();

        tokio::time::timeout(Duration::from_secs(1), wait).await.unwrap().unwrap();
        assert!(a.is_cancelled() && b.is_cancelled());
    }

    #[tokio::test]
    async fn child_of_cancelled_is_cancelled() {
        let root = Token::new();
        root.cancel();
        assert!(root.child().is_cancelled());
    }

    #[test]
    fn cancel_child_keeps_parent() {
        let root = Token::new();
        let a = root.child();
        a.cancel();
        assert!(!root.is_cancelled());
    }
}
