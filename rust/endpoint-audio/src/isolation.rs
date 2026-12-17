//! Station-local isolation of queued PCM.
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

/// Station-local PCM cut shared with prepared peer rings and retained egress.
#[derive(Debug, Default)]
pub struct MediaIsolation {
    // Only call owners mutate claims, on the control plane. Audio reads epoch once.
    claims: std::sync::Mutex<usize>,
    epoch: AtomicU64,
}

impl MediaIsolation {
    /// Capture the station media epoch. An odd tag suppresses public programme.
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    // The claims mutex serializes writers; readers never take that mutex.
    fn publish(&self, active: bool) {
        let old = self.epoch.load(Ordering::Relaxed);
        self.epoch.store(
            (old.wrapping_add(2) & !1) | u64::from(active),
            Ordering::Release,
        );
    }

    /// Own one suppression claim independently of other pending or live calls.
    /// Acquire and release claims on the control plane, never in an audio callback.
    pub fn hold(self: &Arc<Self>) -> Option<MediaIsolationClaim> {
        let mut claims = self.claims.lock().unwrap();
        *claims = claims.checked_add(1)?;
        self.publish(true);
        Some(MediaIsolationClaim(Arc::clone(self)))
    }
}

/// Release only the suppression acquired by this one call, on its control owner.
pub struct MediaIsolationClaim(Arc<MediaIsolation>);

impl Drop for MediaIsolationClaim {
    fn drop(&mut self) {
        let mut claims = self.0.claims.lock().unwrap();
        *claims -= 1;
        self.0.publish(*claims != 0);
    }
}
