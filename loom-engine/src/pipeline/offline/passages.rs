//! Verbatim passages of episodes for retrieval (ADR-017).
//!
//! An episode is cut into passages of at most [`TARGET_CHARS`] characters,
//! each an exact substring of the episode content. Passages are packed from
//! paragraphs; a paragraph longer than the target falls back to lines, then
//! to whitespace-separated words, then to a hard cut (base64 blobs and long
//! tool output have no whitespace). Neighbouring passages share their
//! boundary paragraph when it is short, so an answer that straddles a cut
//! still appears whole in one of them.
//!
//! Passages are built outside episode processing: a periodic job finds live
//! episodes with none, embeds every passage, and writes them all in one
//! transaction. An episode whose embedding call fails stays passage-less and
//! is tried again on the next pass; this never touches `processing_status`.

use std::ops::Range;

use sqlx::PgPool;

use crate::config::LlmConfig;
use crate::db::passages::{self, NewPassage};
use crate::llm::client::LlmClient;
use crate::llm::embeddings::{self, EmbeddingRole};

/// Upper bound on a passage's length in characters.
pub const TARGET_CHARS: usize = 1_600;

/// A boundary unit no longer than this is repeated at the start of the next
/// passage.
const OVERLAP_MAX_CHARS: usize = 400;

/// Episodes handled per pass of the passage job.
const EPISODES_PER_PASS: i64 = 20;

/// A passage cut from an episode. Offsets are character offsets into the
/// episode content, matching Postgres `substr`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Passage {
    pub seq: i32,
    pub char_start: usize,
    pub char_end: usize,
    pub text: String,
}

/// Cut `content` into passages.
pub fn chunk(content: &str) -> Vec<Passage> {
    let units = atomic_units(content);
    let mut passages = Vec::new();
    let mut i = 0;
    while i < units.len() {
        let mut j = i;
        while j + 1 < units.len()
            && char_len(content, units[i].start..units[j + 1].end) <= TARGET_CHARS
        {
            j += 1;
        }
        let range = units[i].start..units[j].end;
        passages.push(Passage {
            seq: passages.len() as i32,
            char_start: content[..range.start].chars().count(),
            char_end: content[..range.end].chars().count(),
            text: content[range].to_string(),
        });
        let more_follow = j + 1 < units.len();
        i = if more_follow && j > i && char_len(content, units[j].clone()) <= OVERLAP_MAX_CHARS {
            j
        } else {
            j + 1
        };
    }
    passages
}

/// Split `content` into trimmed, non-empty byte ranges of at most
/// [`TARGET_CHARS`] characters, in order.
fn atomic_units(content: &str) -> Vec<Range<usize>> {
    let mut out = Vec::new();
    for para in split_trimmed(content, 0..content.len(), is_paragraph_break) {
        if char_len(content, para.clone()) <= TARGET_CHARS {
            out.push(para);
            continue;
        }
        for line in split_trimmed(content, para, |s, i| s.as_bytes()[i] == b'\n') {
            if char_len(content, line.clone()) <= TARGET_CHARS {
                out.push(line);
            } else {
                out.extend(pack_words(content, line));
            }
        }
    }
    out
}

/// A paragraph break is a newline followed, after optional spaces or tabs,
/// by another newline.
fn is_paragraph_break(s: &str, i: usize) -> bool {
    let b = s.as_bytes();
    if b[i] != b'\n' {
        return false;
    }
    b[i + 1..]
        .iter()
        .take_while(|c| **c == b' ' || **c == b'\t' || **c == b'\r' || **c == b'\n')
        .any(|c| *c == b'\n')
}

/// Split `range` of `s` at every byte where `is_break` holds, and trim
/// whitespace from each piece. Empty pieces are dropped.
fn split_trimmed(
    s: &str,
    range: Range<usize>,
    is_break: impl Fn(&str, usize) -> bool,
) -> Vec<Range<usize>> {
    let mut pieces = Vec::new();
    let mut start = range.start;
    for i in range.clone() {
        if is_break(s, i) {
            pieces.push(start..i);
            start = i + 1;
        }
    }
    pieces.push(start..range.end);
    pieces.into_iter().filter_map(|r| trim(s, r)).collect()
}

fn trim(s: &str, r: Range<usize>) -> Option<Range<usize>> {
    let piece = &s[r.clone()];
    let lead = piece.len() - piece.trim_start().len();
    let trail = piece.len() - piece.trim_end().len();
    (lead < piece.len()).then(|| r.start + lead..r.end - trail)
}

/// Pack whitespace-separated words of an over-long line into pieces of at
/// most [`TARGET_CHARS`] characters. A single word longer than that is cut
/// at character boundaries.
fn pack_words(s: &str, line: Range<usize>) -> Vec<Range<usize>> {
    let mut words: Vec<Range<usize>> = Vec::new();
    let mut word_start: Option<usize> = None;
    for (off, ch) in s[line.clone()].char_indices() {
        let i = line.start + off;
        match (ch.is_whitespace(), word_start) {
            (true, Some(ws)) => {
                words.extend(hard_cut(s, ws..i));
                word_start = None;
            }
            (false, None) => word_start = Some(i),
            _ => {}
        }
    }
    if let Some(ws) = word_start {
        words.extend(hard_cut(s, ws..line.end));
    }

    let mut pieces = Vec::new();
    let mut i = 0;
    while i < words.len() {
        let mut j = i;
        while j + 1 < words.len() && char_len(s, words[i].start..words[j + 1].end) <= TARGET_CHARS {
            j += 1;
        }
        pieces.push(words[i].start..words[j].end);
        i = j + 1;
    }
    pieces
}

fn hard_cut(s: &str, word: Range<usize>) -> Vec<Range<usize>> {
    let mut pieces = Vec::new();
    let mut start = word.start;
    let mut count = 0;
    for (off, _) in s[word.clone()].char_indices() {
        if count == TARGET_CHARS {
            pieces.push(start..word.start + off);
            start = word.start + off;
            count = 0;
        }
        count += 1;
    }
    pieces.push(start..word.end);
    pieces
}

fn char_len(s: &str, r: Range<usize>) -> usize {
    s[r].chars().count()
}

/// Build passages for live episodes that have none, a batch at a time,
/// until none are left or an embedding call fails.
///
/// Returns the number of episodes given passages.
pub async fn build_pending_passages(
    pool: &PgPool,
    client: &LlmClient,
    config: &LlmConfig,
) -> Result<usize, sqlx::Error> {
    let mut built = 0;
    loop {
        let pending = passages::episodes_without_passages(pool, EPISODES_PER_PASS).await?;
        if pending.is_empty() {
            return Ok(built);
        }
        let batch = pending.len();
        for episode in pending {
            let mut rows = Vec::new();
            for p in chunk(&episode.content) {
                match embeddings::generate_embedding(
                    client,
                    config,
                    EmbeddingRole::Document,
                    &p.text,
                )
                .await
                {
                    Ok(embedding) => rows.push(NewPassage {
                        seq: p.seq,
                        char_start: p.char_start as i32,
                        char_end: p.char_end as i32,
                        content: p.text,
                        embedding: pgvector::Vector::from(embedding),
                    }),
                    Err(e) => {
                        // The embedder is down or refusing: stop the pass, so
                        // the remaining episodes don't each fail the same way.
                        tracing::warn!(
                            episode_id = %episode.id,
                            error = %e,
                            "passage embedding failed, leaving episode for the next pass"
                        );
                        return Ok(built);
                    }
                }
            }
            passages::replace_passages(pool, episode.id, &episode.namespace, &rows).await?;
            built += 1;
        }
        tracing::info!(episodes = batch, total = built, "passage batch built");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn assert_exact(content: &str, passages: &[Passage]) {
        let chars: Vec<char> = content.chars().collect();
        for p in passages {
            let slice: String = chars[p.char_start..p.char_end].iter().collect();
            assert_eq!(slice, p.text, "passage {} is not an exact slice", p.seq);
            assert!(
                p.text.chars().count() <= TARGET_CHARS,
                "passage {} too long",
                p.seq
            );
            assert!(!p.text.trim().is_empty());
        }
    }

    #[test]
    fn empty_and_blank_content_have_no_passages() {
        assert!(chunk("").is_empty());
        assert!(chunk(" \n\n \t\n").is_empty());
    }

    #[test]
    fn short_content_is_one_passage() {
        let p = chunk("  Human: hi\n\nClaude: hello  ");
        assert_eq!(p.len(), 1);
        assert_eq!(p[0].text, "Human: hi\n\nClaude: hello");
        assert_eq!(p[0].char_start, 2);
    }

    #[test]
    fn paragraphs_pack_up_to_target_with_short_overlap() {
        let para = "word ".repeat(70); // 350 chars
        let content = [para.trim(); 12].join("\n\n");
        let p = chunk(&content);
        assert_exact(&content, &p);
        assert!(p.len() > 1);
        // The last paragraph of one passage opens the next.
        assert!(p[1].char_start < p[0].char_end);
    }

    #[test]
    fn long_paragraph_without_breaks_is_split() {
        let content = "lorem ipsum ".repeat(1_000);
        let p = chunk(&content);
        assert_exact(&content, &p);
        assert!(p.len() >= 7);
    }

    #[test]
    fn unbroken_blob_is_hard_cut() {
        let content = "A".repeat(5_000);
        let p = chunk(&content);
        assert_exact(&content, &p);
        assert_eq!(p.len(), 4);
    }

    #[test]
    fn multibyte_offsets_are_characters() {
        let content = format!("{}\n\n{}", "é".repeat(1_000), "→ answer ".repeat(200));
        let p = chunk(&content);
        assert_exact(&content, &p);
    }

    proptest! {
        #[test]
        fn passages_are_exact_bounded_and_cover_every_word(
            content in "([a-zé→ ]{0,40}(\n|\n\n)?){0,200}"
        ) {
            let p = chunk(&content);
            assert_exact(&content, &p);
            let covered: String = p.iter().map(|x| x.text.as_str()).collect::<Vec<_>>().join(" ");
            for word in content.split_whitespace() {
                prop_assert!(covered.contains(word));
            }
            for w in p.windows(2) {
                prop_assert!(w[0].char_start < w[1].char_start);
                prop_assert!(w[0].char_end < w[1].char_end);
            }
        }
    }
}
