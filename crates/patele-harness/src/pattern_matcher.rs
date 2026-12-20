//! Vendor-neutral output-line pattern matching for pane subscribers.
//!
//! A [`PatternMatcher`] is a compiled set of `(regex_id, Regex)` pairs
//! that a subscribe-side translator consults per completed output
//! line. Pi drives its sessions through the typed RPC channel, so the
//! matcher starts empty and patterns are registered dynamically (the
//! [`crate::ProcessBackend::register_pattern`] contract); the engine
//! itself carries no vendor tables.

use regex::Regex;

/// One registered pattern entry.
///
/// `id` is the stable `regex_id` surfaced on
/// [`crate::MuxEvent::PatternMatched`]; `regex` is the uncompiled
/// pattern source.
#[derive(Debug, Clone, Copy)]
pub struct PatternEntry {
    pub id: &'static str,
    pub regex: &'static str,
}

/// A compiled set of `(regex_id, Regex)` pairs that a subscribe-side
/// translator consults per completed output line.
///
/// Cheap to clone via `Arc` at the backend layer; the matcher itself
/// holds owned compiled regexes. Insertion order is preserved so the
/// `regex_id`s fire in a deterministic sequence for a line that hits
/// multiple patterns.
#[derive(Debug, Clone, Default)]
pub struct PatternMatcher {
    patterns: Vec<(String, Regex)>,
}

impl PatternMatcher {
    /// Empty matcher — patterns added via [`Self::register`].
    pub fn new() -> Self {
        Self {
            patterns: Vec::new(),
        }
    }

    /// Compile `regex` and store it under `regex_id`. Idempotent —
    /// re-registering the same `regex_id` replaces the prior pattern
    /// (mirrors the [`crate::ProcessBackend::register_pattern`] contract).
    pub fn register(&mut self, regex_id: String, regex: &str) -> Result<(), regex::Error> {
        let compiled = Regex::new(regex)?;
        if let Some(slot) = self.patterns.iter_mut().find(|(id, _)| id == &regex_id) {
            slot.1 = compiled;
        } else {
            self.patterns.push((regex_id, compiled));
        }
        Ok(())
    }

    /// Run every registered pattern against `line`.
    ///
    /// Returns `(regex_id, captured)` for each hit, in registration
    /// order. `captured` is the first capture group when the pattern
    /// has one, else the whole match. A pattern that does not match
    /// contributes nothing.
    pub fn match_line(&self, line: &str) -> Vec<(String, String)> {
        let mut hits = Vec::new();
        for (id, re) in &self.patterns {
            if let Some(caps) = re.captures(line) {
                // Prefer the first explicit capture group; fall back to
                // the whole match (group 0 always exists when captures
                // is Some).
                let captured = caps
                    .get(1)
                    .or_else(|| caps.get(0))
                    .map(|m| m.as_str().to_string())
                    .unwrap_or_default();
                hits.push((id.clone(), captured));
            }
        }
        hits
    }

    /// Number of registered patterns. Test/observability helper.
    pub fn len(&self) -> usize {
        self.patterns.len()
    }

    /// Whether no patterns are registered.
    pub fn is_empty(&self) -> bool {
        self.patterns.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn register_then_match_returns_id_and_first_capture() {
        let mut m = PatternMatcher::new();
        m.register(
            "tool_call_started".into(),
            r"● (?P<tool>\w+)\((?P<arg>.*)\)",
        )
        .unwrap();
        let hits = m.match_line("● Read(/foo)");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "tool_call_started");
        assert_eq!(hits[0].1, "Read");
    }

    #[test]
    fn whole_match_when_no_capture_group() {
        let mut m = PatternMatcher::new();
        m.register("marker".into(), "DONE").unwrap();
        let hits = m.match_line("prefix DONE suffix");
        assert_eq!(hits, vec![("marker".to_string(), "DONE".to_string())]);
    }

    #[test]
    fn re_register_replaces_in_place() {
        let mut m = PatternMatcher::new();
        m.register("x".into(), "a").unwrap();
        m.register("x".into(), "b").unwrap();
        assert_eq!(m.len(), 1);
        let hits = m.match_line("b");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0, "x");
    }

    #[test]
    fn registration_order_is_preserved() {
        let mut m = PatternMatcher::new();
        m.register("second".into(), "b").unwrap();
        m.register("first".into(), "a").unwrap();
        let ids: Vec<String> = m.match_line("ab").into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec!["second".to_string(), "first".to_string()]);
    }

    #[test]
    fn invalid_regex_is_rejected() {
        let mut m = PatternMatcher::new();
        assert!(m.register("bad".into(), "(unclosed").is_err());
        assert!(m.is_empty());
    }
}
