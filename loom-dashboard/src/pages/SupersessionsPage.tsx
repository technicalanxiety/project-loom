/**
 * Supersession review.
 *
 * The judge retires facts as soon as an episode is processed; this page is
 * where the user overrules it (Restore) or confirms it (Keep retired). Every
 * decision can be changed later from the lists below the pending ones.
 */
import type React from 'react';
import { useState } from 'react';
import { decideSupersession, getEpisode, getSupersessions } from '../api/client';
import { useApi } from '../hooks/useApi';
import { findExcerpts } from '../lib/excerpts';
import type { EpisodeText, SupersessionDecision, SupersessionReview } from '../types';

const mono = { fontFamily: 'var(--font-mono)', fontSize: 11 } as const;
const day = (iso: string) => iso.slice(0, 10);

type Fact = { subject: string; predicate: string; object: string; at: string; episodes: string[] };

const FactCard: React.FC<{ label: string; fact: Fact }> = ({ label, fact }) => (
  <div className="candidate-card">
    <div className="meta">
      {label} · said {day(fact.at)}
    </div>
    <div className="name">
      {fact.subject} <span className="cell-muted">{fact.predicate.replace(/_/g, ' ')}</span>{' '}
      {fact.object}
    </div>
  </div>
);

// ---------------------------------------------------------------------------
// Source text
// ---------------------------------------------------------------------------

const EpisodeSource: React.FC<{ episode: EpisodeText; fact: Fact }> = ({ episode, fact }) => {
  const [full, setFull] = useState(false);
  const excerpts = findExcerpts(episode.content, fact.subject, fact.object);
  return (
    <div style={{ marginTop: 'var(--space-2)' }}>
      <div className="cell-muted" style={mono}>
        {episode.source} · {day(episode.occurred_at)}
      </div>
      <pre
        style={{
          whiteSpace: 'pre-wrap',
          overflowWrap: 'anywhere',
          maxHeight: 320,
          overflow: 'auto',
          fontSize: 12,
        }}
      >
        {full
          ? episode.content
          : excerpts.join('\n\n…\n\n') || 'Neither name appears in this text as written.'}
      </pre>
      <button type="button" className="btn btn-ghost" onClick={() => setFull(!full)}>
        {full ? 'Show excerpts' : 'Show full text'}
      </button>
    </div>
  );
};

const FactSource: React.FC<{ title: string; fact: Fact; namespace: string }> = ({
  title,
  fact,
  namespace,
}) => {
  const { data, loading, error } = useApi(
    () => Promise.all(fact.episodes.map((id) => getEpisode(id, namespace))),
    [],
  );
  return (
    <section aria-label={title}>
      <h4>{title}</h4>
      {loading && <div className="cell-muted">Loading source…</div>}
      {error && <div className="error">{error}</div>}
      {data?.map((e) => (
        <EpisodeSource key={e.id} episode={e} fact={fact} />
      ))}
    </section>
  );
};

// ---------------------------------------------------------------------------
// Supersession card
// ---------------------------------------------------------------------------

const SupersessionCard: React.FC<{ item: SupersessionReview; onDecided: () => void }> = ({
  item,
  onDecided,
}) => {
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [showSource, setShowSource] = useState(false);

  const oldFact: Fact = {
    subject: item.old_subject,
    predicate: item.old_predicate,
    object: item.old_object,
    at: item.old_asserted_at,
    episodes: item.old_episodes,
  };
  const newFact: Fact = {
    subject: item.new_subject,
    predicate: item.new_predicate,
    object: item.new_object,
    at: item.new_asserted_at,
    episodes: item.new_episodes,
  };

  const decide = async (decision: SupersessionDecision) => {
    setSubmitting(true);
    setError(null);
    try {
      await decideSupersession({
        namespace: item.namespace,
        old_fact_id: item.old_fact_id,
        new_fact_id: item.new_fact_id,
        decision,
      });
      onDecided();
    } catch (err) {
      setError(err instanceof Error ? err.message : 'Could not save the decision');
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <article
      className="conflict-card"
      aria-label={`${item.old_subject} ${item.old_predicate} ${item.old_object}`}
    >
      <div className="cell-muted" style={mono}>
        {item.namespace}
      </div>
      <div className="candidate-pair">
        <FactCard label={item.decision === 'restored' ? 'Restored' : 'Retired'} fact={oldFact} />
        <div className="arrow" aria-hidden="true">
          →
        </div>
        <FactCard label="New fact" fact={newFact} />
      </div>
      <div className="conflict-card-actions">
        {item.decision !== 'restored' && (
          <button
            type="button"
            className="btn btn-primary"
            disabled={submitting}
            onClick={() => decide('restored')}
            title="The old fact is still true: make it current again"
          >
            Restore
          </button>
        )}
        {item.decision !== 'kept' && (
          <button
            type="button"
            className="btn btn-secondary"
            disabled={submitting}
            onClick={() => decide('kept')}
            title="The old fact is no longer true"
          >
            {item.decision === 'restored' ? 'Retire again' : 'Keep retired'}
          </button>
        )}
        <button
          type="button"
          className="btn btn-ghost"
          aria-expanded={showSource}
          onClick={() => setShowSource(!showSource)}
          style={{ marginLeft: 'auto' }}
        >
          {showSource ? 'Hide source' : 'Show source'}
        </button>
      </div>
      {error && (
        <div className="callout callout-error" role="alert" style={{ marginTop: 10 }}>
          <div className="callout-body">{error}</div>
        </div>
      )}
      {showSource && (
        <div style={{ marginTop: 'var(--space-3)' }}>
          <FactSource title="Old fact's source" fact={oldFact} namespace={item.namespace} />
          <FactSource title="New fact's source" fact={newFact} namespace={item.namespace} />
        </div>
      )}
    </article>
  );
};

// ---------------------------------------------------------------------------
// Main page
// ---------------------------------------------------------------------------

export const SupersessionsPage: React.FC = () => {
  const { data, loading, error, refetch } = useApi(() => getSupersessions(), []);

  const sections = data && [
    { title: 'To review', items: data.filter((s) => s.decision === null) },
    { title: 'Restored', items: data.filter((s) => s.decision === 'restored') },
    { title: 'Kept retired', items: data.filter((s) => s.decision === 'kept') },
  ];

  return (
    <>
      <div className="page-header">
        <div className="page-header-titles">
          <div className="page-eyebrow">Operations / Supersessions</div>
          <h2>Superseded facts</h2>
          <p>
            Facts Loom retired because a newer one replaced them. Restore any that are still true;
            Loom won't retire them for the same reason again.
          </p>
        </div>
      </div>

      {loading && !data && <div className="loading">Loading supersessions…</div>}
      {error && <div className="error">{error}</div>}

      {sections?.map(
        ({ title, items }) =>
          (items.length > 0 || title === 'To review') && (
            <section key={title} aria-label={title}>
              <div className="section-head">
                <h3>
                  {title} <span className="count-pill">{items.length}</span>
                </h3>
              </div>
              {items.length === 0 && (
                <div className="empty-state">
                  <h3>Nothing to review.</h3>
                  <p>When a new fact retires an old one, it shows up here.</p>
                </div>
              )}
              {items.map((s) => (
                <SupersessionCard
                  key={`${s.old_fact_id}:${s.new_fact_id}`}
                  item={s}
                  onDecided={refetch}
                />
              ))}
            </section>
          ),
      )}
    </>
  );
};
