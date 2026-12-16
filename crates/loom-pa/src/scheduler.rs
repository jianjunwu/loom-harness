use std::collections::HashMap;
use std::time::Duration;

use async_trait::async_trait;
use loom_core::{LoomError, ScheduledTrigger, Scheduler, TriggerEvent, TriggerKind};
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::task::JoinHandle;
use uuid::Uuid;

struct SchedulerState {
    sender: Option<mpsc::UnboundedSender<TriggerEvent>>,
    handles: HashMap<String, JoinHandle<()>>,
}

/// In-process scheduler backed by one tokio task per registered trigger.
///
/// Intended for a single host process (CLI, example, tests); triggers do not
/// survive restart. `shutdown` aborts the timer tasks and drops the sender so
/// `next` resolves after the already-queued backlog is drained.
pub struct InProcessScheduler {
    /// One lock guards sender and handles together so `register` and
    /// `shutdown` cannot race into a leaked task or a lost handle entry.
    state: AsyncMutex<SchedulerState>,
    receiver: AsyncMutex<Option<mpsc::UnboundedReceiver<TriggerEvent>>>,
}

impl Default for InProcessScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl InProcessScheduler {
    pub fn new() -> Self {
        let (sender, receiver) = mpsc::unbounded_channel();
        Self {
            state: AsyncMutex::new(SchedulerState {
                sender: Some(sender),
                handles: HashMap::new(),
            }),
            receiver: AsyncMutex::new(Some(receiver)),
        }
    }

    /// Abort every timer task and close the channel.
    ///
    /// Events already queued by fired triggers stay deliverable so callers can
    /// drain work that was due before shutdown; once the queue is empty `next`
    /// returns `None`. Aborted tasks are awaited so their sender clones are
    /// dropped before this returns, making that close deterministic.
    pub async fn shutdown(&self) {
        let handles: Vec<JoinHandle<()>> = {
            let mut state = self.state.lock().await;
            state.sender = None;
            state.handles.drain().map(|(_, handle)| handle).collect()
        };
        for handle in &handles {
            handle.abort();
        }
        for handle in handles {
            // Aborted or already-finished tasks both resolve here; only the
            // side effect (dropping their sender clone) matters.
            let _ = handle.await;
        }
    }
}

#[async_trait]
impl Scheduler for InProcessScheduler {
    async fn register(&self, trigger: ScheduledTrigger) -> Result<String, LoomError> {
        if let TriggerKind::Interval { seconds } = &trigger.kind
            && *seconds < 1
        {
            // A zero interval would busy-spin a timer task forever.
            return Err(LoomError::config(
                "trigger interval must be at least 1 second",
            ));
        }

        let trigger_id = Uuid::new_v4().simple().to_string();
        let event = TriggerEvent {
            trigger_id: trigger_id.clone(),
            name: trigger.name,
            payload: trigger.payload,
        };
        let kind = trigger.kind;

        let mut state = self.state.lock().await;
        let Some(sender) = state.sender.clone() else {
            return Err(LoomError::tool("scheduler is shut down"));
        };
        let handle = match kind {
            TriggerKind::Interval { seconds } => {
                let interval = Duration::from_secs(seconds);
                tokio::spawn(async move {
                    loop {
                        tokio::time::sleep(interval).await;
                        if sender.send(event.clone()).is_err() {
                            break;
                        }
                    }
                })
            }
            TriggerKind::OneShot { after_seconds } => {
                let delay = Duration::from_secs(after_seconds);
                tokio::spawn(async move {
                    tokio::time::sleep(delay).await;
                    let _ = sender.send(event);
                })
            }
        };
        state.handles.insert(trigger_id.clone(), handle);
        Ok(trigger_id)
    }

    async fn cancel(&self, trigger_id: &str) -> Result<(), LoomError> {
        let handle = self.state.lock().await.handles.remove(trigger_id);
        if let Some(handle) = handle {
            handle.abort();
        }
        Ok(())
    }

    async fn next(&self) -> Option<TriggerEvent> {
        let mut guard = self.receiver.lock().await;
        let receiver = guard.as_mut()?;
        let event = receiver.recv().await;
        if event.is_none() {
            // The channel is closed for good: all senders are gone.
            *guard = None;
        }
        event
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use loom_core::TriggerKind;
    use std::sync::Arc;
    use std::sync::Mutex as StdMutex;
    use tokio::time::advance;

    /// Let timer and consumer tasks make progress under paused time.
    async fn settle() {
        for _ in 0..8 {
            tokio::task::yield_now().await;
        }
    }

    fn one_shot(name: &str, after_seconds: u64) -> ScheduledTrigger {
        ScheduledTrigger::new(name, TriggerKind::OneShot { after_seconds })
    }

    fn collector(
        scheduler: &Arc<InProcessScheduler>,
    ) -> (Arc<StdMutex<Vec<TriggerEvent>>>, JoinHandle<()>) {
        let events = Arc::new(StdMutex::new(Vec::new()));
        let collected = events.clone();
        let scheduler = scheduler.clone();
        let handle = tokio::spawn(async move {
            while let Some(event) = scheduler.next().await {
                collected
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .push(event);
            }
        });
        (events, handle)
    }

    fn snapshot(events: &Arc<StdMutex<Vec<TriggerEvent>>>) -> Vec<TriggerEvent> {
        events.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    #[tokio::test(start_paused = true)]
    async fn interval_fires_after_each_period_with_stable_identity() {
        let scheduler = Arc::new(InProcessScheduler::new());
        let (events, consumer) = collector(&scheduler);
        let id = scheduler
            .register(
                ScheduledTrigger::new("tick", TriggerKind::Interval { seconds: 5 })
                    .with_payload(serde_json::json!({"channel": "ops"})),
            )
            .await
            .unwrap();
        // Let the spawned timer task take its first poll so its sleep starts
        // at the current instant under paused time.
        settle().await;

        advance(Duration::from_secs(4)).await;
        settle().await;
        assert!(snapshot(&events).is_empty());

        advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(snapshot(&events).len(), 1);

        advance(Duration::from_secs(5)).await;
        settle().await;
        let fired = snapshot(&events);
        assert_eq!(fired.len(), 2);
        for event in &fired {
            assert_eq!(event.trigger_id, id);
            assert_eq!(event.name, "tick");
            assert_eq!(event.payload, serde_json::json!({"channel": "ops"}));
        }

        scheduler.shutdown().await;
        consumer.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn one_shot_fires_once_after_delay() {
        let scheduler = Arc::new(InProcessScheduler::new());
        let (events, consumer) = collector(&scheduler);
        let id = scheduler.register(one_shot("wake", 10)).await.unwrap();
        settle().await;

        advance(Duration::from_secs(9)).await;
        settle().await;
        assert!(snapshot(&events).is_empty());

        advance(Duration::from_secs(1)).await;
        settle().await;
        let fired = snapshot(&events);
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].trigger_id, id);
        assert_eq!(fired[0].name, "wake");
        assert_eq!(fired[0].payload, serde_json::Value::Null);

        advance(Duration::from_secs(60)).await;
        settle().await;
        assert_eq!(snapshot(&events).len(), 1);

        scheduler.shutdown().await;
        consumer.await.unwrap();
    }

    #[tokio::test(start_paused = true)]
    async fn one_shot_with_zero_delay_fires() {
        let scheduler = InProcessScheduler::new();
        let id = scheduler.register(one_shot("now", 0)).await.unwrap();
        settle().await;
        let event = scheduler.next().await.expect("one-shot should be queued");
        assert_eq!(event.trigger_id, id);
        assert_eq!(event.name, "now");
        scheduler.shutdown().await;
    }

    #[tokio::test(start_paused = true)]
    async fn cancel_stops_future_events_and_unknown_ids_are_ok() {
        let scheduler = Arc::new(InProcessScheduler::new());
        let (events, consumer) = collector(&scheduler);
        let id = scheduler
            .register(ScheduledTrigger::new(
                "tick",
                TriggerKind::Interval { seconds: 1 },
            ))
            .await
            .unwrap();
        settle().await;

        advance(Duration::from_secs(1)).await;
        settle().await;
        assert_eq!(snapshot(&events).len(), 1);

        scheduler.cancel(&id).await.unwrap();
        advance(Duration::from_secs(10)).await;
        settle().await;
        assert_eq!(snapshot(&events).len(), 1);

        scheduler.cancel(&id).await.unwrap();
        scheduler.cancel("does-not-exist").await.unwrap();

        scheduler.shutdown().await;
        consumer.await.unwrap();
    }

    #[tokio::test]
    async fn zero_interval_is_rejected_as_config_error() {
        let scheduler = InProcessScheduler::new();
        let err = scheduler
            .register(ScheduledTrigger::new(
                "bad",
                TriggerKind::Interval { seconds: 0 },
            ))
            .await
            .unwrap_err();
        assert!(
            matches!(&err, LoomError { kind: loom_core::ErrorKind::Config, message: msg, .. } if msg == "trigger interval must be at least 1 second"),
            "unexpected error: {err:?}"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_drains_queued_events_then_returns_none() {
        let scheduler = InProcessScheduler::new();
        scheduler.register(one_shot("queued", 0)).await.unwrap();
        settle().await;
        let interval = scheduler
            .register(ScheduledTrigger::new(
                "later",
                TriggerKind::Interval { seconds: 60 },
            ))
            .await
            .unwrap();
        scheduler.shutdown().await;

        let event = scheduler
            .next()
            .await
            .expect("event queued before shutdown stays deliverable");
        assert_eq!(event.name, "queued");
        assert!(scheduler.next().await.is_none());
        assert!(scheduler.next().await.is_none());

        let err = scheduler.register(one_shot("after", 0)).await.unwrap_err();
        assert!(
            matches!(&err, LoomError { kind: loom_core::ErrorKind::ToolError, message: msg, .. } if msg == "scheduler is shut down"),
            "unexpected error: {err:?}"
        );
        // The aborted interval must never fire.
        advance(Duration::from_secs(600)).await;
        settle().await;
        assert!(scheduler.next().await.is_none());
        let _ = interval;
    }
}
