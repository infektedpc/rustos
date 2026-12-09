//! Scrollback search: find text in the ring.
//!
//! Pure state — no Wayland, no pty — so it is unit-testable
//! on its own. The client owns one [`Search`] while the user
//! is searching (opened with `/`); the renderer asks it which
//! cells to highlight and what the prompt line says.
//!
//! The document is the scrollback ring followed by the live
//! screen rows, as text (see
//! [`crate::term::Terminal::document_text`]); a document line
//! is numbered 0 for the oldest scrollback line. Matching is
//! a case-insensitive substring search — the font folds
//! lowercase to uppercase on render anyway, so a
//! case-sensitive search would be unfindable for lowercase
//! text — and matches within one line never overlap (a match
//! consumes its span, like `less`).
//!
//! Search runs from an anchor — the document line at the top
//! of the view when `/` was pressed — downward toward newer
//! output. `Enter` steps to the next match after the current
//! one and wraps to the first match at the end of the ring,
//! which the status line reports as `(wrapped)`. While new
//! output appends, [`Search::refresh`] recomputes the matches
//! against the live document and re-anchors the current match
//! to the first match at or after where it was, so the
//! highlight always tracks the actual ring contents (document
//! line numbers are stable across a scroll — a line moving
//! from the screen into the ring keeps its index — except
//! when the ring drops its oldest line at the cap, in which
//! case the anchor is the fallback).

/// One match: a document line and a character span within
/// that line (`end` exclusive, in characters, not bytes).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchMatch {
    pub line: usize,
    pub start: usize,
    pub end: usize,
}

/// Find all matches of `query` in `lines` (one string per
/// document line), in document order. An empty query matches
/// nothing — searching for nothing is not a search.
pub fn find_matches(lines: &[String], query: &str) -> Vec<SearchMatch> {
    if query.is_empty() {
        return Vec::new();
    }
    let needle: Vec<char> = query.chars().flat_map(|c| c.to_lowercase()).collect();
    if needle.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for (line_idx, line) in lines.iter().enumerate() {
        let hay: Vec<char> = line.chars().collect();
        if hay.len() < needle.len() {
            continue;
        }
        let mut start = 0;
        while start + needle.len() <= hay.len() {
            let is_match = hay[start..start + needle.len()]
                .iter()
                .zip(needle.iter())
                .all(|(h, n)| chars_equal_case_insensitive(*h, *n));
            if is_match {
                out.push(SearchMatch {
                    line: line_idx,
                    start,
                    end: start + needle.len(),
                });
                // Non-overlapping: a match consumes its span.
                start += needle.len();
            } else {
                start += 1;
            }
        }
    }
    out
}

/// Two characters are equal ignoring case. Comparing the
/// lowercased forms (rather than lowercasing whole strings)
/// keeps the character indices exact even for characters
/// whose lowercase form is more than one character.
fn chars_equal_case_insensitive(a: char, b: char) -> bool {
    a.to_lowercase().eq(b.to_lowercase())
}

/// The search state: the query, its matches in the current
/// document, which match is current, and whether the last
/// step wrapped around the end of the ring.
pub struct Search {
    query: String,
    matches: Vec<SearchMatch>,
    current: Option<usize>,
    /// The document line the search started from (the top of
    /// the view when `/` was pressed). The first match at or
    /// after the anchor is the first current match.
    anchor: usize,
    wrapped: bool,
}

impl Search {
    /// A fresh search anchored at document line `anchor`, with
    /// an empty query and no matches yet.
    pub fn new(anchor: usize) -> Search {
        Search {
            query: String::new(),
            matches: Vec::new(),
            current: None,
            anchor,
            wrapped: false,
        }
    }

    /// The query as typed.
    pub fn query(&self) -> &str {
        &self.query
    }

    /// The matches in the current document, in document order.
    pub fn matches(&self) -> &[SearchMatch] {
        &self.matches
    }

    /// How many matches the query has in the current document.
    pub fn match_count(&self) -> usize {
        self.matches.len()
    }

    /// The index of the current match into [`Self::matches`],
    /// if there is one.
    pub fn current_index(&self) -> Option<usize> {
        self.current
    }

    /// The current match, if there is one.
    pub fn current_match(&self) -> Option<SearchMatch> {
        self.current.map(|i| self.matches[i])
    }

    /// The current match number, 1-based, for the status line.
    pub fn current_number(&self) -> Option<usize> {
        self.current.map(|i| i + 1)
    }

    /// True when the last step wrapped around the end of the
    /// ring back to the first match. Cleared by the next
    /// non-wrapping step or by any query change.
    pub fn wrapped(&self) -> bool {
        self.wrapped
    }

    /// The status text for the prompt line: `N of M`, `N of M
    /// (wrapped)`, `no match`, or empty while the query is
    /// empty (the prompt is just `/` then).
    pub fn status(&self) -> String {
        if self.query.is_empty() {
            return String::new();
        }
        if self.matches.is_empty() {
            return "no match".to_string();
        }
        let n = self.current_number().unwrap_or(0);
        if self.wrapped {
            format!("{n} of {} (wrapped)", self.matches.len())
        } else {
            format!("{n} of {}", self.matches.len())
        }
    }

    /// Replace the query and recompute the matches against
    /// `lines`. The current match becomes the first match at
    /// or after the anchor; when there is none, the first
    /// match overall, and that is a wrap.
    pub fn set_query(&mut self, query: String, lines: &[String]) {
        self.query = query;
        self.recompute(lines, (self.anchor, 0), (self.anchor, 0));
    }

    /// Append one typed character to the query and recompute.
    pub fn push_char(&mut self, c: char, lines: &[String]) {
        self.query.push(c);
        self.recompute(lines, (self.anchor, 0), (self.anchor, 0));
    }

    /// Delete the last query character and recompute. An empty
    /// query has no matches (and no current match).
    pub fn pop_char(&mut self, lines: &[String]) {
        self.query.pop();
        self.recompute(lines, (self.anchor, 0), (self.anchor, 0));
    }

    /// Step to the next match after the current one, downward
    /// toward newer output. At the last match this wraps to
    /// the first and sets [`Self::wrapped`]; a step that does
    /// not wrap clears it. With no matches this is a no-op.
    pub fn next(&mut self) {
        if self.matches.is_empty() {
            self.current = None;
            self.wrapped = false;
            return;
        }
        match self.current {
            None => {
                self.current = Some(0);
                self.wrapped = false;
            }
            Some(i) if i + 1 < self.matches.len() => {
                self.current = Some(i + 1);
                self.wrapped = false;
            }
            Some(_) => {
                self.current = Some(0);
                self.wrapped = true;
            }
        }
    }

    /// Recompute the matches against the document as it is
    /// now (new output appended while searching). The current
    /// match is re-anchored to the first match at or after
    /// where it was; when that match is gone (its line dropped
    /// off the ring at the cap), the first match at or after
    /// the original anchor, and failing that the first match
    /// overall. The view is never moved here — only the
    /// matches are refreshed, so a wrap is not reported.
    pub fn refresh(&mut self, lines: &[String]) {
        let old = self.current_match().map(|m| (m.line, m.start));
        let anchor = self.anchor;
        self.recompute(lines, old.unwrap_or((anchor, 0)), (anchor, 0));
        self.wrapped = false;
    }

    /// Recompute the matches for the current query against
    /// `lines`, picking the current match as the first match at
    /// or after `first`, else the first match at or after
    /// `fallback`, else the first match overall (a wrap).
    fn recompute(&mut self, lines: &[String], first: (usize, usize), fallback: (usize, usize)) {
        self.matches = find_matches(lines, &self.query);
        self.wrapped = false;
        self.current = self
            .first_match_at_or_after(first)
            .or_else(|| self.first_match_at_or_after(fallback))
            .or_else(|| {
                if self.matches.is_empty() {
                    None
                } else {
                    // Nothing at or after the anchor: the first
                    // match overall, which is a wrap.
                    self.wrapped = true;
                    Some(0)
                }
            });
    }

    /// The index of the first match at or after document
    /// position `(line, col)`, if there is one. Matches are in
    /// document order, so this is a linear scan from the
    /// first match on or after the line.
    fn first_match_at_or_after(&self, pos: (usize, usize)) -> Option<usize> {
        let (line, col) = pos;
        self.matches
            .iter()
            .position(|m| m.line > line || (m.line == line && m.start >= col))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(text: &[&str]) -> Vec<String> {
        text.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn find_matches_is_case_insensitive_and_ordered() {
        let doc = lines(&["hello world", "HELLO again", "nope"]);
        let m = find_matches(&doc, "hello");
        assert_eq!(
            m,
            vec![
                SearchMatch {
                    line: 0,
                    start: 0,
                    end: 5
                },
                SearchMatch {
                    line: 1,
                    start: 0,
                    end: 5
                },
            ]
        );
        // A lowercase query finds an uppercase line, and the
        // span is in characters of the original line.
        let m = find_matches(&doc, "WORLD");
        assert_eq!(
            m,
            vec![SearchMatch {
                line: 0,
                start: 6,
                end: 11
            }]
        );
    }

    #[test]
    fn find_matches_do_not_overlap_within_a_line() {
        let doc = lines(&["aaaa"]);
        let m = find_matches(&doc, "aa");
        assert_eq!(
            m,
            vec![
                SearchMatch {
                    line: 0,
                    start: 0,
                    end: 2
                },
                SearchMatch {
                    line: 0,
                    start: 2,
                    end: 4
                },
            ]
        );
        // "aaa" in "aaaa" matches once (0..3); the leftover
        // "a" is too short for a second match.
        let m = find_matches(&doc, "aaa");
        assert_eq!(
            m,
            vec![SearchMatch {
                line: 0,
                start: 0,
                end: 3
            }]
        );
    }

    #[test]
    fn find_matches_empty_query_and_no_match() {
        let doc = lines(&["hello", "world"]);
        assert!(find_matches(&doc, "").is_empty());
        assert!(find_matches(&doc, "zzz").is_empty());
        assert!(find_matches(&[], "hello").is_empty());
        // A query longer than any line matches nothing.
        assert!(find_matches(&doc, "hello world hello").is_empty());
    }

    #[test]
    fn search_anchors_at_the_view_and_wraps() {
        let doc = lines(&["hit one", "miss", "hit two", "hit three"]);
        // Anchored at line 2: the first match at or after it
        // is "hit two", not the earlier "hit one" — the
        // current match is the second of three.
        let mut s = Search::new(2);
        s.set_query("hit".to_string(), &doc);
        assert_eq!(s.match_count(), 3);
        assert_eq!(
            s.current_match(),
            Some(SearchMatch {
                line: 2,
                start: 0,
                end: 3
            })
        );
        assert!(!s.wrapped());
        assert_eq!(s.status(), "2 of 3");
        // Step down through the rest, then wrap to the first.
        s.next();
        assert_eq!(s.current_match().unwrap().line, 3);
        assert_eq!(s.status(), "3 of 3");
        s.next();
        assert_eq!(s.current_match().unwrap().line, 0);
        assert!(s.wrapped());
        assert_eq!(s.status(), "1 of 3 (wrapped)");
        // The next step does not wrap, so the flag clears.
        s.next();
        assert_eq!(s.current_match().unwrap().line, 2);
        assert!(!s.wrapped());
        assert_eq!(s.status(), "2 of 3");
    }

    #[test]
    fn search_wraps_when_nothing_is_at_or_after_the_anchor() {
        let doc = lines(&["hit one", "miss", "miss"]);
        let mut s = Search::new(2);
        s.set_query("hit".to_string(), &doc);
        // The only match is before the anchor: the first match
        // overall, and that is a wrap.
        assert_eq!(s.current_match().unwrap().line, 0);
        assert!(s.wrapped());
        assert_eq!(s.status(), "1 of 1 (wrapped)");
    }

    #[test]
    fn search_status_strings() {
        let doc = lines(&["hello"]);
        let mut s = Search::new(0);
        assert_eq!(s.status(), "");
        s.set_query("zzz".to_string(), &doc);
        assert_eq!(s.status(), "no match");
        assert_eq!(s.current_match(), None);
        s.set_query("hello".to_string(), &doc);
        assert_eq!(s.status(), "1 of 1");
        // Stepping with one match wraps immediately.
        s.next();
        assert_eq!(s.status(), "1 of 1 (wrapped)");
    }

    #[test]
    fn search_push_and_pop_narrow_and_widen() {
        let doc = lines(&["LINE5", "LINE50", "LINE51", "LINE6"]);
        let mut s = Search::new(0);
        s.push_char('l', &doc);
        assert_eq!(s.match_count(), 4);
        s.push_char('i', &doc);
        s.push_char('n', &doc);
        s.push_char('e', &doc);
        assert_eq!(s.match_count(), 4);
        s.push_char('5', &doc);
        assert_eq!(s.match_count(), 3);
        assert_eq!(s.current_match().unwrap().line, 0);
        s.pop_char(&doc);
        assert_eq!(s.match_count(), 4);
        assert_eq!(s.query(), "line");
        // Popping back to an empty query clears the matches.
        for _ in 0..4 {
            s.pop_char(&doc);
        }
        assert_eq!(s.query(), "");
        assert_eq!(s.match_count(), 0);
        assert_eq!(s.current_match(), None);
        assert_eq!(s.status(), "");
    }

    #[test]
    fn search_refresh_keeps_the_current_match_as_output_appends() {
        // Three lines, searching for ERR, current on line 1.
        let doc = lines(&["ok", "ERR here", "ok"]);
        let mut s = Search::new(0);
        s.set_query("ERR".to_string(), &doc);
        assert_eq!(s.current_match().unwrap().line, 1);
        // A new line arrives: the top line scrolls into the
        // ring, so the document grows by one line at the end
        // and every existing line keeps its document index
        // (the scrolled line lands at the index it already
        // had). Refresh finds the same match at the same
        // index.
        let doc2 = lines(&["ok", "ERR here", "ok", "later"]);
        s.refresh(&doc2);
        assert_eq!(
            s.current_match(),
            Some(SearchMatch {
                line: 1,
                start: 0,
                end: 3
            })
        );
        assert!(!s.wrapped());
        // A second match appearing later in the document does
        // not steal the current match.
        let doc3 = lines(&["ok", "ERR here", "ok", "ERR later"]);
        s.refresh(&doc3);
        assert_eq!(s.current_match().unwrap().line, 1);
        assert_eq!(s.match_count(), 2);
    }

    #[test]
    fn search_refresh_falls_back_when_the_matched_line_drops() {
        // The matched line is the oldest and drops off the
        // ring at the cap; the next match becomes current.
        let doc = lines(&["ERR old", "ok", "ERR new"]);
        let mut s = Search::new(0);
        s.set_query("ERR".to_string(), &doc);
        assert_eq!(s.current_match().unwrap().line, 0);
        let doc2 = lines(&["ok", "ERR new", "ok"]);
        s.refresh(&doc2);
        assert_eq!(s.current_match().unwrap().line, 1);
        assert!(!s.wrapped());
    }

    #[test]
    fn search_next_with_no_matches_is_a_no_op() {
        let doc = lines(&["hello"]);
        let mut s = Search::new(0);
        s.set_query("zzz".to_string(), &doc);
        s.next();
        assert_eq!(s.current_match(), None);
        assert_eq!(s.status(), "no match");
    }
}
