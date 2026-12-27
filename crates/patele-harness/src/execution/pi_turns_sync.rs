//! Reconcile patele's per-session `turns.jsonl` mirror with the Pi native
//! transcript, so a conversation continued in `pi` / `pi-bolt` (CLI) shows up
//! in the web console after a refresh — and patele's own turns are never
//! imported a second time.
//!
//! patele writes its own rows into `turns.jsonl` (see `turns_mirror`):
//!
//! - a **prompt row** the moment the user submits (`user` text, no assistant),
//! - one or more **answer rows** per assistant message (`assistant` text),
//! - auxiliary rows (status closures, media recovery, interruptions, failures).
//!
//! Adopted Pi sessions additionally get **paired import rows** (user +
//! assistant captured from one transcript turn).
//!
//! The Pi side is append-only. A transcript turn (`PiTranscriptTurn`, parsed
//! from the same `~/.pi/agent/sessions/...` file `pi` / `pi-bolt` write) is
//! therefore already represented in `turns.jsonl` when:
//!
//! - a prompt row carries the same user text (patele handed that exact text to
//!   the vendor, whatever the answer did — so failed / interrupted / still
//!   pending turns stay covered and are never re-imported), or
//! - an existing paired import row carries the same user + assistant text.
//!
//! Everything else in the transcript was appended on the Pi side (a CLI user
//! resumed the session and typed) and is returned as "needs import".
//!
//! The matching is **ordered**: rows and transcript turns are consumed in
//! submission order, so two identical prompts (e.g. "继续" twice) map to their
//! own rows instead of collapsing onto one. Whitespace is compared with all
//! whitespace removed (`compact_text`) because the two sides join multi-block
//! text differently (Pi joins text blocks with `\n`, the translator
//! concatenates them).

use chrono::{DateTime, Utc};

use crate::execution::pi_sessions::PiTranscriptTurn;
use crate::execution::turns_mirror::TurnRecord;

/// Whitespace-insensitive comparison key for turn text. Pi and patele join
/// text blocks with different separators; removing whitespace entirely makes
/// "a b" and "a\nb" and "ab" compare equal.
pub fn compact_text(text: &str) -> String {
    text.split_whitespace().collect()
}

/// A prompt row and its transcript turn can be stamped apart by the time a
/// queued prompt waits behind a long turn; a generous bound still separates
/// two different submissions of the same text long after the first.
const PROMPT_TIMESTAMP_SLACK_SECS: i64 = 6 * 60 * 60;

/// One ordered "turn opener" view of an existing `turns.jsonl` row.
#[derive(Debug, Clone, PartialEq, Eq)]
enum TurnGroup {
    /// A patele-written prompt row (`user` text, empty assistant) plus the
    /// concatenated assistant text of the answer rows that follow it (empty
    /// when the turn is still pending / produced no row).
    Prompt {
        user: String,
        ts: DateTime<Utc>,
        answer: String,
    },
    /// A paired import row (user + assistant captured together from one Pi
    /// transcript turn).
    Paired { user: String, assistant: String },
    /// An assistant-only row with no prompt before it.
    AssistantOnly { assistant: String },
}

/// Group the existing rows into ordered turn openers. Assistant rows fold into
/// the prompt group they answer (until the next prompt/paired row).
fn turn_groups(rows: &[TurnRecord]) -> Vec<TurnGroup> {
    let mut groups: Vec<TurnGroup> = Vec::new();
    for row in rows {
        let user = row.user.trim();
        let assistant = row.assistant.trim();
        if !user.is_empty() {
            if assistant.is_empty() {
                groups.push(TurnGroup::Prompt {
                    user: compact_text(user),
                    ts: row.ts,
                    answer: String::new(),
                });
            } else {
                groups.push(TurnGroup::Paired {
                    user: compact_text(user),
                    assistant: compact_text(assistant),
                });
            }
        } else if !assistant.is_empty() {
            let compact = compact_text(assistant);
            match groups.last_mut() {
                Some(TurnGroup::Prompt { answer, .. }) => answer.push_str(&compact),
                _ => groups.push(TurnGroup::AssistantOnly { assistant: compact }),
            }
        }
    }
    groups
}

/// Index of the first transcript turn (in `turns`) NOT yet represented in
/// `rows`, plus all subsequent unrepresented ones — in transcript order.
///
/// Two passes:
/// 1. **strong** — a patele prompt whose following answer rows spell the same
///    assistant text, or an imported paired row with the same user + assistant.
///    Strong matches resolve repeated prompt text by which answer follows it,
///    independent of timestamps.
/// 2. **weak** — for the turns still uncovered: a patele prompt with the same
///    user text stamped around the same submission time (failed / interrupted
///    / pending turns whose answer rows differ or are missing), the
///    assistant text of a paired row when only the user text matches, or an
///    assistant-only row for a turn with no user text.
///
/// Anything left is a turn appended on the Pi side (`pi` / `pi-bolt` CLI) and
/// must be imported into the mirror.
pub fn unrepresented_pi_turns(rows: &[TurnRecord], turns: &[PiTranscriptTurn]) -> Vec<usize> {
    let groups = turn_groups(rows);
    let mut prompt_used = vec![false; groups.len()];
    let mut paired_used = vec![false; groups.len()];
    let mut assistant_used = vec![false; groups.len()];
    let mut covered = vec![false; turns.len()];

    // Pass 1: strong matches (user + assistant text agree).
    for (index, turn) in turns.iter().enumerate() {
        let user = compact_text(&turn.user);
        let assistant = compact_text(&turn.assistant);
        for (position, group) in groups.iter().enumerate() {
            if covered[index] {
                break;
            }
            match group {
                TurnGroup::Prompt {
                    user: sig_user,
                    answer,
                    ..
                } if !user.is_empty()
                    && !assistant.is_empty()
                    && !answer.is_empty()
                    && !prompt_used[position]
                    && *sig_user == user
                    && *answer == assistant =>
                {
                    prompt_used[position] = true;
                    covered[index] = true;
                }
                TurnGroup::Paired {
                    user: sig_user,
                    assistant: sig_assistant,
                } if !paired_used[position]
                    && !user.is_empty()
                    && !sig_user.is_empty()
                    && *sig_user == user
                    && *sig_assistant == assistant =>
                {
                    paired_used[position] = true;
                    covered[index] = true;
                }
                TurnGroup::AssistantOnly {
                    assistant: sig_assistant,
                } if !assistant_used[position]
                    && user.is_empty()
                    && !assistant.is_empty()
                    && *sig_assistant == assistant =>
                {
                    assistant_used[position] = true;
                    covered[index] = true;
                }
                _ => {}
            }
        }
    }

    // Pass 2: weak matches for the turns still uncovered.
    let mut prompt_cursor = 0usize;
    let mut paired_cursor = 0usize;
    let mut assistant_cursor = 0usize;
    let mut missing = Vec::new();
    for (index, turn) in turns.iter().enumerate() {
        if covered[index] {
            continue;
        }
        let user = compact_text(&turn.user);
        let assistant = compact_text(&turn.assistant);
        if !user.is_empty() {
            // Same prompt text, submitted around the same time (queued prompts
            // may wait behind a long turn; a generous bound still separates two
            // different submissions of the same text long after the first).
            let mut matched = false;
            for (position, group) in groups.iter().enumerate().skip(prompt_cursor) {
                if let TurnGroup::Prompt {
                    user: sig_user, ts, ..
                } = group
                {
                    if !prompt_used[position]
                        && *sig_user == user
                        && (ts.timestamp() - turn.ts.timestamp()).abs()
                            <= PROMPT_TIMESTAMP_SLACK_SECS
                    {
                        prompt_used[position] = true;
                        prompt_cursor = position + 1;
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                continue;
            }
            // A paired import row with the same user text (the assistant text
            // may have been edited / differ in whitespace).
            for (position, group) in groups.iter().enumerate().skip(paired_cursor) {
                if let TurnGroup::Paired { user: sig_user, .. } = group {
                    if !paired_used[position] && *sig_user == user {
                        paired_used[position] = true;
                        paired_cursor = position + 1;
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                continue;
            }
        } else if !assistant.is_empty() {
            let mut matched = false;
            for (position, group) in groups.iter().enumerate().skip(paired_cursor) {
                if let TurnGroup::Paired {
                    assistant: sig_assistant,
                    ..
                } = group
                {
                    if !paired_used[position] && *sig_assistant == assistant {
                        paired_used[position] = true;
                        paired_cursor = position + 1;
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                continue;
            }
            for (position, group) in groups.iter().enumerate().skip(assistant_cursor) {
                if let TurnGroup::AssistantOnly {
                    assistant: sig_assistant,
                } = group
                {
                    if !assistant_used[position] && *sig_assistant == assistant {
                        assistant_used[position] = true;
                        assistant_cursor = position + 1;
                        matched = true;
                        break;
                    }
                }
            }
            if matched {
                continue;
            }
        }
        missing.push(index);
    }
    missing
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::execution::pi_sessions::PiTranscriptAttachment;
    use serde_json::Value;

    fn ts(rfc3339: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(rfc3339)
            .unwrap()
            .with_timezone(&Utc)
    }

    fn row(id: &str, at: &str, user: &str, assistant: &str) -> TurnRecord {
        TurnRecord {
            turn_id: id.to_string(),
            exec_turn_id: None,
            continues_exec_turn: None,
            ts: ts(at),
            vendor: "pi".to_string(),
            role: String::new(),
            user: user.to_string(),
            assistant: assistant.to_string(),
            conclusion: None,
            usage: Value::Null,
            status: None,
            tool_calls: Vec::new(),
            attachments: Vec::new(),
            outcome: None,
            error_kind: None,
            error: None,
        }
    }

    fn turn(at: &str, user: &str, assistant: &str) -> PiTranscriptTurn {
        PiTranscriptTurn {
            user: user.to_string(),
            assistant: assistant.to_string(),
            ts: ts(at),
            attachments: Vec::<PiTranscriptAttachment>::new(),
        }
    }

    /// patele writes a prompt row + separate answer row(s); the transcript has
    /// one turn per user message. All such turns are covered, even when the
    /// answer is split across rows or still pending.
    #[test]
    fn patele_prompt_rows_cover_their_transcript_turns() {
        let rows = vec![
            // turn 1: prompt row + answer row
            row("input-1", "2026-01-01T00:00:01Z", "hello there", ""),
            row("s1-1", "2026-01-01T00:00:03Z", "", "general kenobi"),
            // turn 2: prompt row only (answer pending / failed)
            row("input-2", "2026-01-01T00:01:00Z", "next task", ""),
        ];
        let turns = vec![
            turn("2026-01-01T00:00:01Z", "hello there", "general kenobi"),
            turn("2026-01-01T00:01:00Z", "next task", "partial reply"),
        ];
        assert_eq!(unrepresented_pi_turns(&rows, &turns), Vec::<usize>::new());
    }

    /// A turn appended on the Pi side (CLI resume) has no matching patele row
    /// and is returned for import; existing turns stay covered.
    #[test]
    fn pi_side_appended_turns_are_unrepresented() {
        let rows = vec![
            row("input-1", "2026-01-01T00:00:01Z", "hello", ""),
            row("s1-1", "2026-01-01T00:00:03Z", "", "hi"),
        ];
        let turns = vec![
            turn("2026-01-01T00:00:01Z", "hello", "hi"),
            turn("2026-01-02T00:00:00Z", "continued from CLI", "sure"),
        ];
        assert_eq!(unrepresented_pi_turns(&rows, &turns), vec![1]);
    }

    /// Imported paired rows (legacy adoption or an earlier sync) cover their
    /// turns, so repeated syncs are idempotent.
    #[test]
    fn paired_import_rows_cover_their_turns_and_are_idempotent() {
        let turns = vec![
            turn("2026-01-01T00:00:00Z", "adopted question", "adopted answer"),
            turn("2026-01-02T00:00:00Z", "later CLI question", "later answer"),
        ];
        let rows = vec![
            row(
                "s1-pi-import-0",
                "2026-01-01T00:00:00Z",
                "adopted question",
                "adopted answer",
            ),
            row(
                "s1-pi-import-1",
                "2026-01-02T00:00:00Z",
                "later CLI question",
                "later answer",
            ),
        ];
        assert_eq!(unrepresented_pi_turns(&rows, &turns), Vec::<usize>::new());
    }

    /// Identical prompt text repeated: ordered consumption maps each transcript
    /// turn to its own row, so a CLI-appended repeat is still detected.
    #[test]
    fn repeated_prompt_text_matches_in_submission_order() {
        let rows = vec![
            row("input-1", "2026-01-01T00:00:01Z", "继续", ""),
            row("s1-1", "2026-01-01T00:00:02Z", "", "好的1"),
            row("input-2", "2026-01-01T00:10:01Z", "继续", ""),
            row("s1-2", "2026-01-01T00:10:02Z", "", "好的2"),
        ];
        let turns = vec![
            turn("2026-01-01T00:00:01Z", "继续", "好的1"),
            turn("2026-01-01T00:10:01Z", "继续", "好的2"),
            // Same text appended from the CLI much later.
            turn("2026-01-03T00:00:00Z", "继续", "好的3"),
        ];
        assert_eq!(unrepresented_pi_turns(&rows, &turns), vec![2]);
    }

    /// A CLI turn appended *before* a patele prompt with identical text does
    /// not steal that prompt's row: the timestamp separates them.
    #[test]
    fn cli_turn_with_identical_text_is_not_covered_by_a_later_patele_prompt() {
        let rows = vec![
            row("input-1", "2026-01-02T00:00:01Z", "hi", ""),
            row("s1-1", "2026-01-02T00:00:02Z", "", "web answer"),
        ];
        let turns = vec![
            turn("2026-01-01T00:00:00Z", "hi", "cli answer"),
            turn("2026-01-02T00:00:01Z", "hi", "web answer"),
        ];
        assert_eq!(unrepresented_pi_turns(&rows, &turns), vec![0]);
    }

    /// Whitespace/joining differences between patele rows and transcript turns
    /// (multi-block text, `\n` vs concatenation) must not hide coverage.
    #[test]
    fn whitespace_and_block_join_differences_still_match() {
        let rows = vec![row(
            "input-1",
            "2026-01-01T00:00:01Z",
            "  fix   the bug\nplease ",
            "",
        )];
        let turns = vec![turn("2026-01-01T00:00:01Z", "fix the bug please", "ok")];
        assert_eq!(unrepresented_pi_turns(&rows, &turns), Vec::<usize>::new());
    }

    /// Auxiliary rows (empty user + assistant, media recovery rows) never
    /// break the alignment of later turns.
    #[test]
    fn auxiliary_rows_are_ignored() {
        let rows = vec![
            row("input-1", "2026-01-01T00:00:01Z", "q1", ""),
            row("s1-1", "2026-01-01T00:00:02Z", "", "a1"),
            row("s1-media-0", "2026-01-01T00:00:03Z", "", ""),
            row("s1-2", "2026-01-01T00:00:04Z", "", ""),
            row("input-2", "2026-01-01T00:05:00Z", "q2", ""),
        ];
        let turns = vec![
            turn("2026-01-01T00:00:01Z", "q1", "a1"),
            turn("2026-01-01T00:05:00Z", "q2", "a2"),
            turn("2026-01-01T00:09:00Z", "q3", "a3"),
        ];
        assert_eq!(unrepresented_pi_turns(&rows, &turns), vec![2]);
    }

    /// Interleaved imported paired rows and patele prompt rows (a CLI turn
    /// appended between two web turns) keep their own ordered cursors.
    #[test]
    fn interleaved_paired_and_prompt_rows_align_by_kind() {
        let rows = vec![
            row("input-1", "2026-01-01T00:00:01Z", "web one", ""),
            row("input-2", "2026-01-01T00:10:01Z", "web two", ""),
            row(
                "s1-pi-import-1",
                "2026-01-01T00:05:00Z",
                "cli one",
                "cli reply",
            ),
        ];
        let turns = vec![
            turn("2026-01-01T00:00:01Z", "web one", "reply one"),
            turn("2026-01-01T00:05:00Z", "cli one", "cli reply"),
            turn("2026-01-01T00:10:01Z", "web two", "reply two"),
        ];
        assert_eq!(unrepresented_pi_turns(&rows, &turns), Vec::<usize>::new());
    }

    /// A transcript turn with no user text (assistant-only) matches an
    /// assistant row; otherwise it is unrepresented.
    #[test]
    fn assistant_only_turns_match_assistant_rows() {
        let rows = vec![row("s1-1", "2026-01-01T00:00:02Z", "", "standalone")];
        let turns = vec![
            turn("2026-01-01T00:00:02Z", "", "standalone"),
            turn("2026-01-01T00:05:00Z", "", "fresh"),
        ];
        assert_eq!(unrepresented_pi_turns(&rows, &turns), vec![1]);
    }
}
