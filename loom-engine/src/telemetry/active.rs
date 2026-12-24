//! Registry of episodes the worker is processing right now.
//!
//! The processor registers an episode when it claims it and gets back an
//! [`EpisodeProgress`] guard. The pipeline reports stage transitions and
//! running counts through the guard, and dropping it removes the entry, so
//! success, failure, the claim deadline and a panicking task all clean up
//! the same way. The SSE handler copies the map into every telemetry frame.
//!
//! This is separate from [`super::state::TelemetryState`], which only the
//! sampler writes. A `std::sync::Mutex` rather than tokio's lock because the
//! guard must remove its entry in `Drop`, which cannot await, and no critical
//! section here spans an await point.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use uuid::Uuid;

/// Pipeline stage an in-flight episode is in, in execution order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// Embedding the episode content.
    EmbedEpisode,
    /// LLM call extracting entities.
    ExtractEntities,
    /// Embedding pending entities and running 3-pass resolution.
    ResolveEntities,
    /// LLM call extracting facts.
    ExtractFacts,
    /// LLM call checking the facts against the episode text.
    CheckFacts,
    /// Inserting facts.
    WriteFacts,
    /// LLM call judging which existing facts the new ones supersede.
    Supersede,
    /// Serving state, reinforcement, fact embeddings.
    ServingState,
    /// Flagging candidate procedures.
    Procedures,
    /// Computing metrics and marking the episode completed.
    Finalize,
}

/// One in-flight episode as the dashboard sees it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct ActiveEpisode {
    pub episode_id: Uuid,
    pub namespace: String,
    pub source: String,
    pub attempt: i32,
    pub started_at: i64, // unix_ms
    pub stage: Stage,
    pub stage_started_at: i64, // unix_ms
    pub entities_extracted: Option<usize>,
    pub facts_extracted: Option<usize>,
}

/// Shared handle — cloned into `AppState` and the processor.
#[derive(Debug, Clone, Default)]
pub struct ActiveEpisodes(Arc<Mutex<HashMap<Uuid, ActiveEpisode>>>);

impl ActiveEpisodes {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a freshly claimed episode. The entry lives as long as the
    /// returned guard.
    pub fn begin(
        &self,
        episode_id: Uuid,
        namespace: &str,
        source: &str,
        attempt: i32,
    ) -> EpisodeProgress {
        let now = now_ms();
        self.lock().insert(
            episode_id,
            ActiveEpisode {
                episode_id,
                namespace: namespace.to_string(),
                source: source.to_string(),
                attempt,
                started_at: now,
                stage: Stage::EmbedEpisode,
                stage_started_at: now,
                entities_extracted: None,
                facts_extracted: None,
            },
        );
        EpisodeProgress {
            registry: self.clone(),
            episode_id,
        }
    }

    /// Copy of every in-flight episode, oldest first.
    pub fn snapshot(&self) -> Vec<ActiveEpisode> {
        let mut episodes: Vec<ActiveEpisode> = self.lock().values().cloned().collect();
        episodes.sort_by_key(|e| e.started_at);
        episodes
    }

    // A panic can't happen while the lock is held, but recovering from poison
    // keeps a guard dropped during unwinding from turning into an abort.
    fn lock(&self) -> MutexGuard<'_, HashMap<Uuid, ActiveEpisode>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn update(&self, episode_id: Uuid, f: impl FnOnce(&mut ActiveEpisode)) {
        if let Some(entry) = self.lock().get_mut(&episode_id) {
            f(entry);
        }
    }
}

/// Progress reporter for one claimed episode. Dropping it unregisters the
/// episode.
#[derive(Debug)]
pub struct EpisodeProgress {
    registry: ActiveEpisodes,
    episode_id: Uuid,
}

impl EpisodeProgress {
    pub fn stage(&self, stage: Stage) {
        self.registry.update(self.episode_id, |e| {
            e.stage = stage;
            e.stage_started_at = now_ms();
        });
    }

    pub fn entities_extracted(&self, count: usize) {
        self.registry
            .update(self.episode_id, |e| e.entities_extracted = Some(count));
    }

    pub fn facts_extracted(&self, count: usize) {
        self.registry
            .update(self.episode_id, |e| e.facts_extracted = Some(count));
    }
}

impl Drop for EpisodeProgress {
    fn drop(&mut self) {
        self.registry.lock().remove(&self.episode_id);
    }
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn begin_registers_and_drop_removes() {
        let active = ActiveEpisodes::new();
        let id = Uuid::new_v4();
        let progress = active.begin(id, "ns", "claude-code", 1);

        let snap = active.snapshot();
        assert_eq!(snap.len(), 1);
        assert_eq!(snap[0].episode_id, id);
        assert_eq!(snap[0].stage, Stage::EmbedEpisode);
        assert_eq!(snap[0].attempt, 1);

        drop(progress);
        assert!(active.snapshot().is_empty());
    }

    #[test]
    fn stage_and_counts_update_entry() {
        let active = ActiveEpisodes::new();
        let id = Uuid::new_v4();
        let progress = active.begin(id, "ns", "src", 2);

        progress.stage(Stage::ExtractFacts);
        progress.entities_extracted(7);
        progress.facts_extracted(12);

        let e = &active.snapshot()[0];
        assert_eq!(e.stage, Stage::ExtractFacts);
        assert_eq!(e.entities_extracted, Some(7));
        assert_eq!(e.facts_extracted, Some(12));
        assert!(e.stage_started_at >= e.started_at);
    }

    #[test]
    fn snapshot_orders_oldest_first() {
        let active = ActiveEpisodes::new();
        let first = active.begin(Uuid::new_v4(), "ns", "src", 1);
        std::thread::sleep(std::time::Duration::from_millis(2));
        let second = active.begin(Uuid::new_v4(), "ns", "src", 1);

        let snap = active.snapshot();
        assert_eq!(snap[0].episode_id, first.episode_id);
        assert_eq!(snap[1].episode_id, second.episode_id);
    }

    #[test]
    fn drop_during_panic_unregisters() {
        let active = ActiveEpisodes::new();
        let id = Uuid::new_v4();
        let registry = active.clone();
        let result = std::panic::catch_unwind(move || {
            let _progress = registry.begin(id, "ns", "src", 1);
            panic!("pipeline blew up");
        });
        assert!(result.is_err());
        assert!(active.snapshot().is_empty());
    }

    #[test]
    fn stage_serializes_snake_case() {
        let json = serde_json::to_string(&Stage::ResolveEntities).unwrap();
        assert_eq!(json, "\"resolve_entities\"");
    }
}
