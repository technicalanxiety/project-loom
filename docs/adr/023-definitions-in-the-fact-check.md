# ADR-023: Approved definitions inform the fact check

## Status

Built, off by default (2026-12-30). Proposed 2026-12-26 and tested 2026-12-29,
when it did not meet the pass criteria. No definition is approved, so it has no
effect; approve one only after a test shows it helps.

## Context

Loom knows a name, a type and aliases for each entity, but not what the thing
is or who made it. The fact check (ADR-020) judges only from the text, so it
passes facts the user knows to be wrong: "<someone else> authored Confidence Engineering", "Borg is_part_of Loom". The owner setting (ADR-022) settles who
"I" is in labelled chats. It cannot help with essays, or with who made a
thing when the text is loose about it.

## Decision

- **Table.** `loom_definitions` (migration 035), per namespace: name, entity
  type, definition, origin (who created it), aliases, source, and a status of
  `draft` or `approved`. One row per name, ignoring case.
- **Only approved rows have any effect.** An ignored draft changes nothing,
  unlike an ignored supersession, which leaves a stale fact current. That is
  why drafts here wait for the user while supersessions apply at once
  (ADR-021).
- **Only the fact check reads them.** The extractor never sees a definition,
  because it would use it as filler. Entity resolution does not read this
  table either; it uses the names and aliases on the entities themselves.
- **What is sent.** The definitions whose name or alias is the subject or
  object of a fact in the batch, ignoring case. They go after the episode
  text, so later batches still reuse the server's prompt cache.
- **Exception to "judge only from the text".** `prompts/definitions_note.txt`
  is appended to the system prompt when an episode's facts name anything
  defined. A definition may make a fact unsupported, never supported. When
  nothing matches, both prompts are exactly as before.
- **Origin is judged by the model.** Matching authorship predicates in code
  would need a vocabulary, which ADR-019 rules out.

Definitions are written by the user. Model-drafted ones are out of scope, and
would stay `draft` until approved if added.

## Consequences

- A wrong approved definition skews every later check about that thing, more
  than one wrong fact does.
- Definitions are the user's knowledge, not episode content, so ADR-005 does
  not apply to them. They are never served in recall.
- Duplicate entities stay separate. They need `loom_merge_entities`; an alias
  here does not merge anything.
- Rows are added and approved by SQL. There is no API or dashboard page.
- Existing facts are not rechecked until re-extracted.

## Test

Run on 2026-12-29 with the live extraction model: neither setting, owner note
only, definitions only, both. It passes if the target errors drop clearly and
no more than 1 of 71 known good facts is lost.

**Whole pipeline.** 21 chats, 3 runs each, entity names shuffled. Definitions
act only on the fact check, so each extraction was checked with and without
them. Facts were labelled blind to the version.

| Version | Stored | Good | Vague | Wrong | Good facts cut | Wrong facts cut |
|---|---|---|---|---|---|---|
| Neither | 714 | 652 | 36 | 26 | 11 | 39 |
| Owner only | 789 | 744 | 40 | 5 | 12 | 2 |
| Definitions only | 715 | 654 | 35 | 26 | 9 | 39 |
| Both | 781 | 740 | 36 | 5 | 16 | 2 |

Definitions changed 23 of 1,231 verdicts and left the number of wrong facts
stored unchanged. Without the owner note they caught two wrong facts and let
two through, one of them "<someone else> authored Confidence Engineering", the
example this ADR started from. With it they caught no wrong facts, cut four
vague ones and cost four more good ones, net. The three project-loom chats had
no wrong facts in any version.

**Stored errors, checked alone.** Of 11 known wrong facts, checked 3 times
each, 27 of 33 were rejected without either setting and 26 with definitions.
In the 9 that come from labelled chats: neither 22 of 27, definitions 21,
owner 22, both 23.

**Known good facts, checked alone.** Of 652 checks (326 facts, twice), good
facts rejected: neither 106, owner 37, definitions 33, both 26. Most of the
gap without the owner note is facts naming the owner, which the text alone
cannot support.

**Reading.** The error drop fails; the loss limit holds. The owner note does
the work: a fifth of the wrong facts and 14% more good ones.

**Limits.** 51 of the 117 extractions were reused from the ADR-022 test, with
the same model, prompts and schemas but possibly an earlier Ollama version.
One person's chats, one labeller.
