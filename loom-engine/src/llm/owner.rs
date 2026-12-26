//! Telling the model who the human in a chat is (ADR-022).
//!
//! Imported and captured chats label the user's lines "Human:" or "User:" and
//! rarely name them, so the model credits their work to whoever is named. The
//! note goes in the system prompt; episode content is never changed (ADR-005).

const OWNER_NOTE: &str = include_str!("../../prompts/owner_note.txt");

/// Whether any line starts with a user's speaker label, optionally after the
/// `[timestamp] ` that session captures put in front.
fn has_speaker_label(content: &str) -> bool {
    content.lines().any(|line| {
        let line = match line.strip_prefix('[') {
            Some(rest) => rest.split_once("] ").map_or(line, |(_, after)| after),
            None => line,
        };
        line.starts_with("Human:") || line.starts_with("User:")
    })
}

/// The note for one episode, or `None` if the namespace has no owner or the
/// episode is not a labelled chat.
pub fn owner_note(owner_name: Option<&str>, content: &str) -> Option<String> {
    owner_name
        .filter(|_| has_speaker_label(content))
        .map(|name| OWNER_NOTE.replace("{{OWNER_NAME}}", name))
}

/// `prompt` with the note after it, or unchanged without one.
pub fn with_owner_note(prompt: &str, note: Option<&str>) -> String {
    match note {
        Some(note) => format!("{prompt}\n\n{note}"),
        None => prompt.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labelled_chats_get_a_note_with_the_name() {
        for chat in [
            "Human: hello\n\nClaude: hi",
            "Claude: hi\n\nUser: hello",
            "[2026-12-16T12:44:22.284Z] User:\nis it down?",
        ] {
            let note = owner_note(Some("Ada Lovelace"), chat).expect(chat);
            assert!(note.contains("were written by Ada Lovelace"));
            assert!(!note.contains("{{"));
        }
    }

    #[test]
    fn unlabelled_text_and_unset_owner_get_none() {
        for text in [
            "I wrote this essay.",
            "The User: field is required",
            "[link] and [User: x]",
            "[2026-12-16T12:44:22.284Z] Claude:\nhi",
        ] {
            assert_eq!(owner_note(Some("Ada Lovelace"), text), None, "{text}");
        }
        assert_eq!(owner_note(None, "Human: hello"), None);
    }

    #[test]
    fn prompt_is_unchanged_without_a_note() {
        assert_eq!(with_owner_note("prompt", None), "prompt");
        assert_eq!(with_owner_note("prompt", Some("note")), "prompt\n\nnote");
    }
}
