//! Polls the load reporter (`ollama/host-metrics.py`) on the machine that runs
//! Ollama and writes its readings into `TelemetryState::llm_host`.
//!
//! This is a separate task from the main sampler, so an unreachable LLM host
//! cannot slow down the readings for this one. A failed poll leaves the last
//! reading and its `sampled_at` in place; the dashboard decides when it is too
//! old to present as live.

use std::time::Duration;

use tokio_util::sync::CancellationToken;

use crate::telemetry::state::{LlmHostSample, LlmHostState, SharedTelemetry, TelemetryState};

const POLL_EVERY: Duration = Duration::from_millis(2_500);
const TIMEOUT: Duration = Duration::from_secs(2);

/// Every second reading goes on the sparklines, so `RING_DEPTH` (60) points
/// cover 5 minutes. Below 5 s to allow for timer jitter.
const SPARKLINE_EVERY_MS: i64 = 4_500;

/// Poll `url` until `cancel` is triggered.
pub async fn run_llm_host_sampler(
    telemetry: SharedTelemetry,
    url: String,
    cancel: CancellationToken,
) {
    telemetry.write().await.llm_host = Some(LlmHostState::default());

    let http = reqwest::Client::new();
    let mut interval = tokio::time::interval(POLL_EVERY);
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut healthy = true;

    loop {
        tokio::select! {
            _ = cancel.cancelled() => break,
            _ = interval.tick() => {}
        }

        match poll(&http, &url).await {
            Ok(sample) => {
                if !healthy {
                    tracing::info!("telemetry: LLM host reporter reachable again");
                    healthy = true;
                }
                let now_ms = chrono::Utc::now().timestamp_millis();
                let mut state = telemetry.write().await;
                record(state.llm_host.get_or_insert_default(), sample, now_ms);
            }
            Err(e) => {
                if healthy {
                    tracing::warn!(error = %e, "telemetry: LLM host reporter poll failed");
                    healthy = false;
                }
            }
        }
    }
}

async fn poll(http: &reqwest::Client, url: &str) -> Result<LlmHostSample, reqwest::Error> {
    http.get(url)
        .timeout(TIMEOUT)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await
}

fn record(host: &mut LlmHostState, sample: LlmHostSample, now_ms: i64) {
    let due = host
        .sparkline_cpu
        .back()
        .is_none_or(|p| now_ms - p.ts >= SPARKLINE_EVERY_MS);
    if due {
        let mem_pct = 100.0 * sample.mem_used_mib as f64 / sample.mem_total_mib as f64;
        TelemetryState::push_sparkline(&mut host.sparkline_cpu, now_ms, sample.cpu_pct);
        TelemetryState::push_sparkline(&mut host.sparkline_mem, now_ms, mem_pct);
        if let Some(gpu) = sample.gpu_pct {
            TelemetryState::push_sparkline(&mut host.sparkline_gpu, now_ms, gpu);
        }
    }
    host.latest = Some(sample);
    host.sampled_at = Some(now_ms);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::state::{new_shared, MemPressure};
    use serde_json::json;
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn reading() -> serde_json::Value {
        json!({
            "name": "mini", "chip": "Apple M6", "cpu_pct": 10.6,
            "mem_used_mib": 21176, "mem_total_mib": 32768,
            "mem_pressure": "warning", "swap_used_mib": 84,
            "gpu_pct": 98, "gpu_mem_mib": 18705, "gpu_cores": 12
        })
    }

    #[tokio::test]
    async fn reading_is_recorded_and_survives_a_reporter_failure() {
        crate::crypto::ensure_crypto_provider();
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/metrics"))
            .respond_with(ResponseTemplate::new(200).set_body_json(reading()))
            .up_to_n_times(1)
            .mount(&server)
            .await;
        // Every later poll gets wiremock's 404.

        let telemetry = new_shared();
        let cancel = CancellationToken::new();
        let task = tokio::spawn(run_llm_host_sampler(
            telemetry.clone(),
            format!("{}/metrics", server.uri()),
            cancel.clone(),
        ));
        while server.received_requests().await.unwrap().len() < 2 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        cancel.cancel();
        task.await.unwrap();

        let state = telemetry.read().await;
        let host = state.llm_host.as_ref().expect("configured");
        let latest = host.latest.as_ref().expect("reading kept");
        assert_eq!(latest.mem_pressure, MemPressure::Warning);
        assert_eq!(latest.gpu_pct, Some(98.0));
        assert!(host.sampled_at.is_some());
        assert_eq!(host.sparkline_gpu.len(), 1);
    }

    #[test]
    fn sparklines_get_one_point_per_interval() {
        let mut host = LlmHostState::default();
        for i in 0..6 {
            let sample = serde_json::from_value(reading()).unwrap();
            record(&mut host, sample, i * 2_500);
        }
        // Readings at 0–12.5 s: points at 0, 5 and 10 s.
        assert_eq!(host.sparkline_cpu.len(), 3);
        assert_eq!(host.sampled_at, Some(12_500));
    }
}
