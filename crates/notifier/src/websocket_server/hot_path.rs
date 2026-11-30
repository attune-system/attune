//! Opt-in timing for the notification delivery path.
use super::{Notification, TokenType, WebSocketAuthContext};
use std::{future::Future, time::Instant};

pub(super) fn start() -> Option<Instant> {
    tracing::enabled!(target: "attune_notifier::hot_path", tracing::Level::DEBUG).then(Instant::now)
}

pub(super) fn elapsed_us(start: Option<Instant>) -> Option<u64> {
    start.map(|instant| instant.elapsed().as_micros() as u64)
}

pub(super) struct HotPath<'a> {
    notification: Option<&'a Notification>,
    credential: &'static str,
}

impl<'a> HotPath<'a> {
    pub(super) fn new(notification: Option<&'a Notification>, auth: &WebSocketAuthContext) -> Self {
        let credential = if auth.recorded.is_some() {
            "recorded_execution"
        } else {
            match auth.token_type {
                TokenType::Access => "access",
                TokenType::Execution => "execution",
                TokenType::Sensor => "sensor",
                _ => "other",
            }
        };
        Self {
            notification,
            credential,
        }
    }

    pub(super) fn record(&self, stage: &'static str, start: Option<Instant>) {
        self.record_elapsed(stage, elapsed_us(start));
    }

    pub(super) fn record_elapsed(&self, stage: &'static str, elapsed: Option<u64>) {
        if let (Some(notification), Some(elapsed_us)) = (self.notification, elapsed) {
            tracing::debug!(
                target: "attune_notifier::hot_path",
                stage,
                notification_type = %notification.notification_type,
                entity_type = %notification.entity_type,
                credential = self.credential,
                elapsed_us,
                "Notifier hot path"
            );
        }
    }

    pub(super) async fn measure<F: Future>(&self, stage: &'static str, future: F) -> F::Output {
        let start = self.notification.and_then(|_| start());
        let output = future.await;
        self.record(stage, start);
        output
    }

    pub(super) fn measure_sync<T>(&self, stage: &'static str, operation: impl FnOnce() -> T) -> T {
        let start = self.notification.and_then(|_| start());
        let output = operation();
        self.record(stage, start);
        output
    }
}
