import { TONE_CLASS, type Tone } from '../lib/thresholds';
import type { DataPoint } from '../types';

// ── Inline SVG sparkline ─────────────────────────────────────────────────────

export function Sparkline({
  data,
  color = 'var(--indigo-500)',
  domain,
}: {
  data: DataPoint[];
  color?: string;
  /** Fixed y-axis range; without it the line is scaled to its own min and max. */
  domain?: [number, number];
}) {
  if (data.length < 2) {
    return <svg viewBox="0 0 240 40" preserveAspectRatio="none" aria-hidden="true" />;
  }

  const values = data.map((d) => d.v);
  const [min, max] = domain ?? [Math.min(...values), Math.max(...values)];
  const range = max - min || 1;

  const width = 240;
  const height = 40;
  const xStep = width / (data.length - 1);
  const yScale = (v: number) => height - ((v - min) / range) * (height - 4) - 2;

  const points = data.map((d, i) => `${i * xStep},${yScale(d.v)}`).join(' ');
  const areaPoints = `0,${height} ${points} ${(data.length - 1) * xStep},${height}`;

  return (
    <svg viewBox={`0 0 ${width} ${height}`} preserveAspectRatio="none" aria-hidden="true">
      <polygon points={areaPoints} fill={color} fillOpacity={0.15} />
      <polyline
        points={points}
        fill="none"
        stroke={color}
        strokeWidth={1.5}
        strokeLinejoin="round"
      />
    </svg>
  );
}

// ── Bar gauge (CPU / memory) ─────────────────────────────────────────────────

export function Gauge({
  value,
  label,
  tone,
  foot,
}: {
  value: number;
  label: string;
  tone: Tone;
  foot?: string;
}) {
  const pct = Math.min(value, 100);
  const className = tone === 'ok' ? 'gauge' : `gauge ${TONE_CLASS[tone]}`;
  return (
    <div className={className}>
      <div className="gauge-head">
        <span className="gauge-label">{label}</span>
        <span className="gauge-value">{value.toFixed(0)}%</span>
      </div>
      <div className="gauge-track">
        <div className="gauge-fill" style={{ width: `${pct}%` }} />
      </div>
      {foot && <div className="gauge-foot">{foot}</div>}
    </div>
  );
}
