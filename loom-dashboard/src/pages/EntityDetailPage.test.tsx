/**
 * Unit tests for the Entity Detail page's forget actions.
 */
import { render, screen, waitFor } from '@testing-library/react';
import userEvent from '@testing-library/user-event';
import { MemoryRouter, Route, Routes } from 'react-router-dom';
import { afterEach, describe, expect, it, vi } from 'vitest';
import type { EntityDetail, ForgetReport } from '../types';
import { EntityDetailPage } from './EntityDetailPage';

vi.mock('../api/client', () => ({
  getEntityDetail: vi.fn(),
  getEntityGraph: vi.fn(),
  forgetFact: vi.fn(),
  forgetEpisode: vi.fn(),
}));

import { forgetEpisode, forgetFact, getEntityDetail, getEntityGraph } from '../api/client';

const entity: EntityDetail = {
  id: 'e1',
  name: 'Loom',
  entity_type: 'project',
  namespace: 'personal',
  aliases: [],
  tier: 'warm',
  salience_score: null,
  properties: {},
  source_episodes: ['ep-1'],
  created_at: '2026-12-01T00:00:00Z',
  facts: [
    {
      id: 'f1',
      subject_name: 'Loom',
      predicate: 'uses',
      object_name: 'PostgreSQL',
      namespace: 'personal',
      evidence_status: 'extracted',
      valid_from: '2026-12-01T00:00:00Z',
      valid_until: null,
      tier: 'warm',
    },
  ],
};

const report: ForgetReport = {
  episodes_purged: 0,
  facts_deleted: 1,
  facts_detached: 0,
  facts_restored: 0,
  summaries_invalidated: 0,
  procedures_deleted: 0,
  passages_deleted: 0,
  entities_deleted: 0,
  snapshots_scrubbed: 0,
  audit_queries_cleared: 0,
};

function renderPage() {
  vi.mocked(getEntityDetail).mockResolvedValue(entity);
  vi.mocked(getEntityGraph).mockResolvedValue({ root_entity_id: 'e1', nodes: [], edges: [] });
  return render(
    <MemoryRouter initialEntries={['/entities/e1']}>
      <Routes>
        <Route path="/entities/:id" element={<EntityDetailPage />} />
      </Routes>
    </MemoryRouter>,
  );
}

describe('EntityDetailPage forget actions', () => {
  afterEach(() => {
    vi.restoreAllMocks();
  });

  it('forgets a fact in its namespace after confirmation', async () => {
    vi.spyOn(window, 'confirm').mockReturnValue(true);
    vi.mocked(forgetFact).mockResolvedValue(report);
    renderPage();

    await userEvent.click(
      await screen.findByRole('button', { name: 'Forget fact Loom uses PostgreSQL' }),
    );

    expect(forgetFact).toHaveBeenCalledWith('f1', 'personal');
    expect(await screen.findByRole('status')).toHaveTextContent('1 fact(s) deleted');
  });

  it('does nothing when the fact confirmation is cancelled', async () => {
    vi.spyOn(window, 'confirm').mockReturnValue(false);
    vi.mocked(forgetFact).mockClear();
    renderPage();

    await userEvent.click(
      await screen.findByRole('button', { name: 'Forget fact Loom uses PostgreSQL' }),
    );

    expect(forgetFact).not.toHaveBeenCalled();
  });

  it('forgets a source episode with the given reason', async () => {
    vi.spyOn(window, 'prompt').mockReturnValue('private');
    vi.mocked(forgetEpisode).mockResolvedValue({ ...report, episodes_purged: 1 });
    renderPage();

    await userEvent.click(await screen.findByRole('button', { name: 'Forget episode ep-1' }));

    await waitFor(() => expect(forgetEpisode).toHaveBeenCalledWith('ep-1', 'personal', 'private'));
  });
});
