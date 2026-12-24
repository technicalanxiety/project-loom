# ADR-021: The user has the final say on supersessions

## Status

Accepted (2026-12-23). Amends ADR-019, section 3.

## Context

The supersession judge (ADR-019) had retired 66 facts by 2026-12-23. Some
look wrong from the facts alone: "Dockerfile uses rust:1.97-slim" was
retired by "Dockerfile builds_with rust:1.97-slim", the same fact reworded.
Others only the user can settle: whether "is_about Crucible" makes
"does_not_reference Crucible" untrue depends on what happened. There was no
way to undo a call short of forgetting the newer fact, which deletes it.

## Decision

- **Calls apply at once.** The judge's supersessions take effect as before,
  and the user reverses the wrong ones. Waiting for approval would leave
  stale facts current whenever the queue is ignored, which is what happened
  to the predicate candidates: 140 queued, none reviewed (ADR-019).
- **Two decisions.** `restored` makes the old fact current again. `kept`
  confirms the judge. Either can be changed later.
- **A restore binds the judge.** `apply_supersessions` skips a pair the user
  restored. Only that pair: a different new fact can still retire the old
  one, because a fact that was true then can stop being true later.
- **Decisions outlive fact rows.** `loom_supersession_reviews` (migration
  033) references the two facts and is matched by their triples
  (`loom_supersession_decision`). Re-extracts leave the old rows
  soft-deleted and entity merges repoint them, so decisions survive both. No
  fact text is copied, so forgetting needs no extra step.
- **Page.** Operations / Supersessions lists what needs review, then past
  decisions, each with the paragraphs of the source episodes that name the
  fact's subject and object, and the full text on request.
- **API.** `GET /dashboard/api/supersessions`,
  `POST /dashboard/api/supersessions/decide`, and
  `GET /dashboard/api/episodes/{id}?namespace=` for the source text. All
  need the bearer token like the rest of the dashboard API, and the
  decision and episode routes require the namespace to match.

## Consequences

- A wrong call hides a true fact until the user notices. The episode text
  stays searchable meanwhile (ADR-017).
- The match is on exact triples. If a re-extract words either fact
  differently, the decision does not carry over and the pair comes back for
  review.
- Restoring does not bring back summaries the supersession invalidated; the
  next consolidation writes new ones.
- The judge's prompt is unchanged. The decisions are labelled examples for
  improving it.
