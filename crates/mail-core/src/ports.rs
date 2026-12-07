//! Outbound OS integration ports injected by the UI after boot.

use std::fmt;
use std::sync::{Arc, RwLock};

use crate::domain::{REDACTED, ThreadId};

/// Minimal new-mail payload: thread id, sender display name, and subject only.
#[derive(Clone, PartialEq, Eq)]
pub struct NewMailToast {
    pub thread_id: ThreadId,
    pub sender_display_name: String,
    pub subject: String,
}

impl fmt::Debug for NewMailToast {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            thread_id,
            sender_display_name: _,
            subject: _,
        } = self;
        f.debug_struct("NewMailToast")
            .field("thread_id", thread_id)
            .field("sender_display_name", &REDACTED)
            .field("subject", &REDACTED)
            .finish()
    }
}

/// Object-safe notification port owned by `mail-core` and implemented by the UI platform layer.
pub trait Notifier: Send + Sync {
    fn notify(&self, toast: &NewMailToast);
}

/// Default no-op notifier used until the UI installs a platform adapter.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoopNotifier;

impl Notifier for NoopNotifier {
    fn notify(&self, _toast: &NewMailToast) {}
}

/// Shared install-once slot so workers always read the currently installed notifier.
pub struct NotifierSlot {
    inner: RwLock<Arc<dyn Notifier>>,
}

impl Default for NotifierSlot {
    fn default() -> Self {
        Self {
            inner: RwLock::new(Arc::new(NoopNotifier)),
        }
    }
}

impl NotifierSlot {
    pub fn new() -> Self {
        Self::default()
    }

    /// Replaces the active notifier; later sync cycles observe the new adapter immediately.
    pub fn install(&self, notifier: Arc<dyn Notifier>) {
        let mut guard = self.inner.write().unwrap_or_else(|e| e.into_inner());
        *guard = notifier;
    }

    /// Delivers one toast to the installed notifier (silent no-op by default).
    pub fn notify(&self, toast: &NewMailToast) {
        let notifier = {
            let guard = self.inner.read().unwrap_or_else(|e| e.into_inner());
            Arc::clone(&guard)
        };
        notifier.notify(toast);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::{NewMailToast, NoopNotifier, Notifier, NotifierSlot};
    use crate::domain::ThreadId;

    struct RecordingNotifier(Mutex<Vec<NewMailToast>>);

    impl Notifier for RecordingNotifier {
        fn notify(&self, toast: &NewMailToast) {
            self.0.lock().expect("lock").push(toast.clone());
        }
    }

    fn sample_toast() -> NewMailToast {
        NewMailToast {
            thread_id: ThreadId::new_v7(),
            sender_display_name: String::from("Alice"),
            subject: String::from("Hello"),
        }
    }

    #[test]
    fn installed_notifier_receives_and_default_noop_is_silent() {
        let slot = NotifierSlot::new();
        slot.notify(&sample_toast());

        let recorder = std::sync::Arc::new(RecordingNotifier(Mutex::new(Vec::new())));
        slot.install(recorder.clone());
        let toast = sample_toast();
        slot.notify(&toast);
        assert_eq!(recorder.0.lock().expect("lock").as_slice(), &[toast]);

        let noop: std::sync::Arc<dyn Notifier> = std::sync::Arc::new(NoopNotifier);
        noop.notify(&sample_toast());
    }
}
