# ADR-022: Extraction is told who the user is

## Status

Accepted (2026-12-30). Proposed 2026-12-25; deployed and in use.

## Context

Imported claude.ai chats label the user's lines `Human:`; Claude Code
captures label them `User:`. On 2026-12-25, 268 episodes carried one of these
labels and 222 of them never named the user. The extractor may only relate
named entities, so it credits the user's work to whoever is named: "Nate
Jones authored Confidence Engineering", from a chat where the user says "my
existing work" and mentions a transcript by Nate Jones. The fact check
(ADR-020) judges only from the text, so it cannot tell either.

## Decision

- **Setting.** `loom_namespace_config.owner_name` (migration 034), nullable.
  It holds the name of the person who writes the user's lines in that
  namespace. Unset means the prompts are exactly as before.
- **Note.** When it is set and the episode has a line starting with `Human:`
  or `User:`, after an optional `[timestamp]`, `prompts/owner_note.txt` is
  appended to the system prompt. It says that "I" in those lines is the
  owner, that pasted or quoted text has its own author, that discussing
  something does not make the owner its author, and that everything not about
  the owner is extracted and judged as before.
- **Three calls get it:** entity extraction, because facts may only use listed
  entities; fact extraction; and the fact check, which would otherwise reject
  a correct fact about the owner in a chat that says only "Human".
- **Content is untouched.** Episodes keep their labels (ADR-005).
- **Unlabelled text gets no note.** An essay's "I" is not assumed to be the
  owner's.

## Consequences

- One owner per namespace. A namespace whose chats have several human authors
  should leave it unset.
- The name must match the entity the owner already has in that namespace, or
  a second one appears (ADR-015).
- Seeded essays are not covered. "principal authored Confidence Engineering"
  comes from one, and is left to the definitions work.
- Existing facts are unchanged until re-extracted.

## Test

Real chats through the whole pipeline (entities, facts, fact check) on
`qwen3.8-27b-32k`, three rounds per version. Every distinct fact was labelled
good, vague or wrong against its chat, with the version hidden.

**First wording, 12 chats.** Stored facts:

| | Current prompts | First wording |
|---|---|---|
| Wrong | 24 of 365 (6.6%) | 3 of 351 (0.9%) |
| Good | 319 | 333 |
| Good, about the owner | 25 | 141 |

It cost good facts unrelated to the owner in two chats (95 to 37, and 60 to
46). Its last paragraph opened with "Writing a message is not itself a relationship", which
seemed to make the model cautious about everything. The final wording drops
that sentence and limits the note to who "I" is.

**Final wording, five of those chats:** the two that lost facts and three
where attribution mattered. Totals over three rounds:

| | Current prompts | First wording | Final wording |
|---|---|---|---|
| Wrong | 23 | 3 | 3 |
| Good | 198 | 159 | 198 |
| Good, about the owner | 0 | 36 | 48 |
| Good, chat 5098d62b | 95 | 37 | 61 |
| Good, chat 8028c5a1 | 60 | 46 | 65 |
| Good, chat 1c507296 | 16 | 25 | 8 |

**Fact check alone:** 185 facts already labelled good, from 15 labelled chats,
checked twice per version. The current prompts dropped 7 of 370, each wording
dropped 6.

Limits:

- One long drafting chat (5098d62b) still yields about a third fewer good facts
  than the current prompts, and swings between rounds (18, 13, 30).
- 1c507296 yielded fewer facts than with either other version. The counts are
  small, so this may be noise.
- The final wording was not run on the other seven chats. The five were
  picked after seeing the first results, so part of the recovery may be chance.
- The labels are Claude's, and the owner's name in a fact often gives the
  version away.
- One error is new: in two of three rounds of 9e72cd0b, both wordings stored
  that the owner was a surgeon at Children's Mercy. The assistant's reply
  lists "personal history (surgeon, Children's Mercy)" and the model reads it
  literally. The fact check does not catch it.
