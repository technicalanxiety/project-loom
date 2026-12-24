import { render, screen, waitFor, within } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { beforeEach, describe, expect, it, vi } from 'vitest';
import type { SupersessionReview } from '../types';
import { SupersessionsPage } from './SupersessionsPage';

vi.mock('../api/client', () => ({
  getSupersessions: vi.fn(),
  decideSupersession: vi.fn(),
  getEpisode: vi.fn(),
}));

import { decideSupersession, getEpisode, getSupersessions } from '../api/client';

const item = (over: Partial<SupersessionReview>): SupersessionReview => ({
  namespace: 'ns',
  old_fact_id: 'old',
  old_subject: 'Loom',
  old_predicate: 'does_not_support',
  old_object: 'OAuth',
  old_asserted_at: '2026-12-01T00:00:00Z',
  old_episodes: ['e-old'],
  new_fact_id: 'new',
  new_subject: 'Caddy',
  new_predicate: 'handles',
  new_object: 'OAuth',
  new_asserted_at: '2026-12-02T00:00:00Z',
  new_episodes: ['e-new'],
  decision: null,
  ...over,
});

beforeEach(() => vi.resetAllMocks());

describe('SupersessionsPage', () => {
  it('restores a fact and moves it out of the review list', async () => {
    vi.mocked(getSupersessions)
      .mockResolvedValueOnce([item({})])
      .mockResolvedValueOnce([item({ decision: 'restored' })]);
    vi.mocked(decideSupersession).mockImplementation(async (r) => r);
    render(<SupersessionsPage />);

    await userEvent.click(await screen.findByRole('button', { name: 'Restore' }));

    expect(decideSupersession).toHaveBeenCalledWith({
      namespace: 'ns',
      old_fact_id: 'old',
      new_fact_id: 'new',
      decision: 'restored',
    });
    const restored = await screen.findByRole('region', { name: 'Restored' });
    expect(within(restored).getByRole('button', { name: 'Retire again' })).toBeInTheDocument();
    expect(screen.getByText('Nothing to review.')).toBeInTheDocument();
  });

  it('lets a confirmed supersession be restored later', async () => {
    vi.mocked(getSupersessions).mockResolvedValue([item({ decision: 'kept' })]);
    render(<SupersessionsPage />);
    const kept = await screen.findByRole('region', { name: 'Kept retired' });
    expect(within(kept).getByRole('button', { name: 'Restore' })).toBeInTheDocument();
    expect(within(kept).queryByRole('button', { name: 'Keep retired' })).toBeNull();
  });

  it('shows the paragraphs that mention the fact, then the full text', async () => {
    vi.mocked(getSupersessions).mockResolvedValue([item({})]);
    vi.mocked(getEpisode).mockImplementation(async (id) => ({
      id,
      source: 'claude-code',
      occurred_at: '2026-12-01T00:00:00Z',
      content: `Unrelated in ${id}.\n\nLoom and Caddy both met OAuth in ${id}.`,
    }));
    render(<SupersessionsPage />);

    await userEvent.click(await screen.findByRole('button', { name: 'Show source' }));
    const source = await screen.findByRole('region', { name: "Old fact's source" });
    expect(await within(source).findByText(/both met OAuth in e-old/)).toBeInTheDocument();
    expect(within(source).queryByText(/Unrelated/)).toBeNull();
    await userEvent.click(within(source).getByRole('button', { name: 'Show full text' }));
    expect(within(source).getByText(/Unrelated in e-old/)).toBeInTheDocument();
  });

  it('keeps the card and shows the error when saving fails', async () => {
    vi.mocked(getSupersessions).mockResolvedValue([item({})]);
    vi.mocked(decideSupersession).mockRejectedValue(new Error('conflict: reload the page'));
    render(<SupersessionsPage />);
    await userEvent.click(await screen.findByRole('button', { name: 'Keep retired' }));
    await waitFor(() => expect(screen.getByRole('alert')).toHaveTextContent('reload the page'));
    expect(screen.getByRole('button', { name: 'Restore' })).toBeEnabled();
  });
});
