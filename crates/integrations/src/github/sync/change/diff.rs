//! The text of a change for whoever reviews it.

use similar::{capture_diff_slices, group_diff_ops, Algorithm, ChangeTag};

const CONTEXT: usize = 3;

/// A unified diff of one file.
pub(super) fn unified(path: &str, before: &str, after: &str) -> String {
    let [old, new] = [before, after].map(|text| text.split('\n').collect::<Vec<_>>());
    let mut diff = format!("--- a/{path}\n+++ b/{path}\n");
    for group in group_diff_ops(capture_diff_slices(Algorithm::Myers, &old, &new), CONTEXT) {
        if let (Some(first), Some(last)) = (group.first(), group.last()) {
            let span = |from: usize, to: usize| format!("{},{}", from + 1, to - from);
            let was = span(first.old_range().start, last.old_range().end);
            let is = span(first.new_range().start, last.new_range().end);
            diff += &format!("@@ -{was} +{is} @@\n");
        }
        for change in group.iter().flat_map(|op| op.iter_changes(&old, &new)) {
            let sign = match change.tag() {
                ChangeTag::Equal => ' ',
                ChangeTag::Delete => '-',
                ChangeTag::Insert => '+',
            };
            diff += &format!("{sign}{}\n", change.value().trim_end_matches('\r'));
        }
    }
    diff
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_diff_shows_the_lines_around_a_change() {
        let before: String = (1..=9).map(|n| format!("{n}\n")).collect();
        let after = before.replace("5\n", "five\n");
        let expected = "--- a/x\n+++ b/x\n@@ -2,7 +2,7 @@\n 2\n 3\n 4\n-5\n+five\n 6\n 7\n 8\n";
        assert_eq!(unified("x", &before, &after), expected);
    }
}
