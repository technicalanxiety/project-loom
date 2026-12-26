import { cpuTone, formatElapsed, PRESSURE_TONE, type Tone } from '../lib/thresholds';
import type { DataPoint, LlmHost, LoadedModel, OllamaStatus } from '../types';
import { Gauge, Sparkline } from './Meters';

/** Readings arrive every 2.5 s, so this allows for a few missed ones. */
const STALE_AFTER_MS = 10_000;

const STATUS_NOTE: Record<Exclude<OllamaStatus, 'ok'>, string> = {
  unknown: 'waiting for Ollama',
  busy: 'Ollama is busy, probably loading a model',
  unreachable: 'Ollama is not responding',
};

const gib = (mib: number) => (mib / 1024).toFixed(1);

export function ModelStatus({ status, models }: { status: OllamaStatus; models: LoadedModel[] }) {
  // An empty list is only a finding when Ollama itself just reported it.
  const known = status === 'ok' || models.length > 0;
  return (
    <>
      {models.map((m) => (
        <div key={m.name} style={{ marginBottom: 4 }}>
          <div
            className="kpi-value model"
            style={{
              overflowWrap: 'anywhere',
              color: status === 'ok' ? undefined : 'var(--fg-3)',
            }}
          >
            {m.name}
          </div>
          <div className="kpi-sub" style={{ marginTop: 0 }}>
            {m.on_gpu ? 'GPU' : 'CPU'}
            {m.vram_mib !== null && ` · ${gib(m.vram_mib)} GiB`}
          </div>
        </div>
      ))}
      {known && models.length === 0 && (
        <div className="kpi-value model" style={{ color: 'var(--fg-disabled)' }}>
          no model loaded
        </div>
      )}
      {status !== 'ok' && (
        <div
          className="kpi-sub"
          style={{ color: status === 'unreachable' ? 'var(--signal-error)' : undefined }}
        >
          {STATUS_NOTE[status]}
          {models.length > 0 && ' · last known list'}
        </div>
      )}
    </>
  );
}

function LoadPanel({
  title,
  meta,
  value,
  label,
  tone,
  foot,
  history,
}: {
  title: string;
  meta: string;
  value: number;
  label: string;
  tone: Tone;
  foot?: string;
  history: DataPoint[];
}) {
  return (
    <section className="panel">
      <h3>{title}</h3>
      <p className="panel-meta">{meta}</p>
      <Gauge value={value} label={label} tone={tone} foot={foot} />
      <div className="spark">
        <Sparkline data={history} domain={[0, 100]} />
        <div className="spark-meta">0–100% · 5 min</div>
      </div>
    </section>
  );
}

export function LlmHostSection({ host, now }: { host: LlmHost; now: number }) {
  const { latest, sampled_at } = host;
  const age = sampled_at === null ? null : now - sampled_at;
  const live = age !== null && age <= STALE_AFTER_MS;

  return (
    <>
      <div className="section-head">
        <h3>
          LLM host{latest && ` · ${latest.name}`}{' '}
          {live ? (
            <span className="count-pill">live</span>
          ) : (
            <span className="pill pill-error">
              <span className="dot" />
              {age === null ? 'no readings yet' : `not reporting · ${formatElapsed(age)}`}
            </span>
          )}
        </h3>
      </div>
      {latest && live ? (
        <div className="panel-grid thirds">
          {latest.gpu_pct !== null && (
            // A busy GPU is this machine doing its job, so it never warns.
            <LoadPanel
              title="GPU"
              meta={`${latest.chip}${latest.gpu_cores !== null ? `, ${latest.gpu_cores} cores` : ''}`}
              value={latest.gpu_pct}
              label="usage"
              tone="ok"
              foot={
                latest.gpu_mem_mib !== null
                  ? `${gib(latest.gpu_mem_mib)} GiB of memory in use by the GPU`
                  : undefined
              }
              history={host.sparkline_gpu}
            />
          )}
          <LoadPanel
            title="Memory"
            meta={`pressure ${latest.mem_pressure} · swap ${latest.swap_used_mib.toLocaleString()} MiB`}
            value={(latest.mem_used_mib / latest.mem_total_mib) * 100}
            label="used"
            tone={PRESSURE_TONE[latest.mem_pressure]}
            foot={`${gib(latest.mem_used_mib)} / ${gib(latest.mem_total_mib)} GiB, shared with the GPU`}
            history={host.sparkline_mem}
          />
          <LoadPanel
            title="CPU"
            meta="all cores"
            value={latest.cpu_pct}
            label="usage"
            tone={cpuTone(latest.cpu_pct)}
            history={host.sparkline_cpu}
          />
        </div>
      ) : (
        <p style={{ color: 'var(--fg-3)', fontSize: 'var(--text-sm)', margin: '4px 0 16px' }}>
          No current readings. Check that the reporter is running on the LLM host and that the
          tunnel to it is up.
        </p>
      )}
    </>
  );
}
