import { describe, expect, it } from 'vitest';
import { formatElapsed } from './thresholds';

describe('formatElapsed', () => {
  it('shows seconds under a minute', () => {
    expect(formatElapsed(0)).toBe('0s');
    expect(formatElapsed(42_900)).toBe('42s');
  });

  it('shows minutes with zero-padded seconds', () => {
    expect(formatElapsed(187_000)).toBe('3m 07s');
  });

  it('shows hours with zero-padded minutes', () => {
    expect(formatElapsed(3_720_000)).toBe('1h 02m');
  });

  it('clamps negative spans from clock jitter to zero', () => {
    expect(formatElapsed(-500)).toBe('0s');
  });
});
