//! Runtime telemetry — in-process sampling and SSE-streamed snapshots.
//!
//! The sampler task runs every second, reads host resources (CPU / memory)
//! via `sysinfo`, polls Ollama `/api/ps` every 5 seconds for model state, and
//! queries `loom_audit_log` + `loom_episodes` every 5 seconds for pipeline
//! counters and stage-latency percentiles. A second task, `llm_host`, polls the
//! load reporter on the machine that runs Ollama, when that is a separate one.
//! Results are written to a shared
//! `TelemetryState` which the SSE handler in `api::dashboard` serializes once
//! per second. In-flight episodes are tracked separately in `active`, written
//! by the processor as it works rather than sampled.
//!
//! See `docs/adr/010-streaming-telemetry.md` for the design rationale.

pub mod active;
pub mod llm_host;
pub mod sampler;
pub mod state;

pub use active::ActiveEpisodes;
pub use state::{new_shared, SharedTelemetry};
