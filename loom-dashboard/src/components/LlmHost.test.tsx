import { render, screen } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import type { LlmHost, LlmHostSample } from '../types';
import { LlmHostSection, ModelStatus } from './LlmHost';

const NOW = 1_800_000_000_000;

const sample: LlmHostSample = {
  name: 'mini',
  chip: 'Apple M6',
  cpu_pct: 11,
  mem_used_mib: 30720,
  mem_total_mib: 32768,
  mem_pressure: 'normal',
  swap_used_mib: 84,
  gpu_pct: 98,
  gpu_mem_mib: 18432,
  gpu_cores: 12,
};

const host = (over: Partial<LlmHost> = {}): LlmHost => ({
  latest: sample,
  sampled_at: NOW - 2_000,
  sparkline_gpu: [],
  sparkline_mem: [],
  sparkline_cpu: [],
  ...over,
});

describe('LlmHostSection', () => {
  it('shows current readings, colouring memory by pressure rather than use', () => {
    const { container } = render(<LlmHostSection host={host()} now={NOW} />);
    expect(screen.getByText('live')).toBeInTheDocument();
    expect(screen.getByText('98%')).toBeInTheDocument();
    expect(screen.getByText('94%')).toBeInTheDocument();
    expect(container.querySelector('.tone-warn, .tone-crit')).toBeNull();
  });

  it('warns when macOS reports memory pressure', () => {
    const { container } = render(
      <LlmHostSection host={host({ latest: { ...sample, mem_pressure: 'critical' } })} now={NOW} />,
    );
    expect(container.querySelectorAll('.tone-crit')).toHaveLength(1);
  });

  it('hides old readings instead of presenting them as live', () => {
    render(<LlmHostSection host={host({ sampled_at: NOW - 65_000 })} now={NOW} />);
    expect(screen.getByText('not reporting · 1m 05s')).toBeInTheDocument();
    expect(screen.queryByText('98%')).toBeNull();
  });

  it('says so when no reading has ever arrived', () => {
    render(<LlmHostSection host={host({ latest: null, sampled_at: null })} now={NOW} />);
    expect(screen.getByText('no readings yet')).toBeInTheDocument();
  });
});

describe('ModelStatus', () => {
  const qwen = { name: 'qwen', on_gpu: true, vram_mib: 20480 };
  const nomic = { name: 'nomic', on_gpu: true, vram_mib: 320 };

  it('lists every loaded model', () => {
    render(<ModelStatus status="ok" models={[qwen, nomic]} />);
    expect(screen.getByText('qwen')).toBeInTheDocument();
    expect(screen.getByText('GPU · 20.0 GiB')).toBeInTheDocument();
    expect(screen.getByText('nomic')).toBeInTheDocument();
  });

  it('reports no model only when Ollama said so', () => {
    const { rerender } = render(<ModelStatus status="ok" models={[]} />);
    expect(screen.getByText('no model loaded')).toBeInTheDocument();
    for (const status of ['busy', 'unreachable', 'unknown'] as const) {
      rerender(<ModelStatus status={status} models={[]} />);
      expect(screen.queryByText('no model loaded')).toBeNull();
    }
  });

  it('marks the list as old while Ollama is busy', () => {
    render(<ModelStatus status="busy" models={[qwen]} />);
    expect(screen.getByText(/probably loading a model · last known list/)).toBeInTheDocument();
  });
});
