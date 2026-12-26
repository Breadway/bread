//! Canonical dotted-segment glob matcher.
//!
//! This is the single implementation of bread's event-name glob semantics,
//! shared by real event dispatch (`breadd::core::subscriptions`) and the
//! IPC `--filter` path used by `bread events` (`breadd::ipc`). Previously
//! these lived as two independently hand-written copies that could drift
//! out of sync despite the docs claiming identical behavior; this module is
//! now the one place that logic is implemented and tested.
//!
//! Wildcard semantics (see `Documentation.md` / the API reference):
//! - `*` matches within a single dot-delimited segment (never crosses `.`).
//! - `**` matches zero or more segments, at any depth.
//! - `?` matches exactly one character, but never a `.`.

/// Returns true if `event_name` matches the dotted glob `pattern`.
pub fn matches_pattern(pattern: &str, event_name: &str) -> bool {
    if let Some(prefix) = pattern.strip_suffix(".**") {
        if event_name == prefix || event_name.starts_with(&format!("{prefix}.")) {
            return true;
        }
    }

    matches_glob(pattern.as_bytes(), event_name.as_bytes())
}

/// Walks the pattern once, so many wildcards cost no more than few.
fn matches_glob(pattern: &[u8], text: &[u8]) -> bool {
    // `reached[i]` means the pattern so far can match the first `i` bytes.
    let mut reached = vec![false; text.len() + 1];
    reached[0] = true;
    let mut at = 0;
    while at < pattern.len() {
        let mut next = vec![false; text.len() + 1];
        if pattern[at] == b'*' {
            let deep = pattern.get(at + 1) == Some(&b'*');
            at += usize::from(deep);
            next[0] = reached[0];
            for i in 0..text.len() {
                next[i + 1] = reached[i + 1] || (next[i] && (deep || text[i] != b'.'));
            }
        } else {
            for i in 0..text.len() {
                let same = match pattern[at] {
                    b'?' => text[i] != b'.',
                    byte => text[i] == byte,
                };
                next[i + 1] = reached[i] && same;
            }
        }
        reached = next;
        at += 1;
    }
    reached[text.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_match() {
        assert!(matches_pattern(
            "bread.device.dock.connected",
            "bread.device.dock.connected"
        ));
        assert!(!matches_pattern(
            "bread.device.dock.connected",
            "bread.device.dock.disconnected"
        ));
    }

    #[test]
    fn single_segment_wildcard() {
        assert!(matches_pattern("bread.device.*", "bread.device.foo"));
        assert!(!matches_pattern(
            "bread.device.*",
            "bread.device.dock.connected"
        ));
        assert!(!matches_pattern("bread.device.*", "bread.device"));
    }

    #[test]
    fn recursive_wildcard() {
        assert!(matches_pattern(
            "bread.device.**",
            "bread.device.dock.connected"
        ));
        assert!(matches_pattern("bread.**", "bread.device.dock.connected"));
        assert!(matches_pattern("bread.**", "bread"));
    }

    #[test]
    fn single_char_wildcard() {
        assert!(matches_pattern("bread.monitor.?", "bread.monitor.1"));
        assert!(!matches_pattern("bread.monitor.?", "bread.monitor.10"));
        assert!(!matches_pattern("bread.monitor.?", "bread.monitor."));
    }

    #[test]
    fn star_does_not_cross_dot_segments() {
        assert!(matches_pattern(
            "bread.*.connected",
            "bread.device.connected"
        ));
        assert!(!matches_pattern(
            "bread.*.connected",
            "bread.device.dock.connected"
        ));
    }

    #[test]
    fn double_star_matches_zero_or_more_segments() {
        assert!(matches_pattern("bread.**", "bread.a"));
        assert!(matches_pattern("bread.**", "bread.a.b.c.d"));
    }

    #[test]
    fn empty_pattern_matches_only_empty_text() {
        assert!(matches_pattern("", ""));
        assert!(!matches_pattern("", "bread"));
    }

    #[test]
    fn empty_text_only_matches_wildcards() {
        assert!(matches_pattern("**", ""));
        assert!(!matches_pattern("bread.*", ""));
    }

    #[test]
    fn dot_double_star_matches_exact_prefix_with_zero_segments() {
        assert!(matches_pattern("bread.device.**", "bread.device"));
    }

    #[test]
    fn dot_double_star_does_not_match_sibling_prefix() {
        assert!(!matches_pattern("bread.device.**", "bread.devicex"));
        assert!(!matches_pattern(
            "bread.device.**",
            "bread.network.connected"
        ));
    }

    #[test]
    fn mid_pattern_star_does_not_cross_dots() {
        assert!(matches_pattern(
            "bread.*.connected",
            "bread.alpha.connected"
        ));
        assert!(!matches_pattern(
            "bread.*.connected",
            "bread.alpha.beta.connected"
        ));
    }

    #[test]
    fn many_wildcards_do_not_take_for_ever() {
        assert!(!matches_pattern(&"**a".repeat(30), &"a".repeat(29)));
        assert!(matches_pattern(&"**a".repeat(30), &"a".repeat(30)));
    }
}
