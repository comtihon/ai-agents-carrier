//! Three-way merges of text, line by line, as git does them.

use std::ops::Range;

use similar::{capture_diff_slices, Algorithm, DiffOp};

/// Lines both sides changed: before, ours, theirs.
pub(super) type Region<'a> = [&'a [&'a str]; 3];

struct Change {
    base: Range<usize>,
    side: Range<usize>,
}

fn changes(base: &[&str], side: &[&str]) -> Vec<Change> {
    let ops = capture_diff_slices(Algorithm::Myers, base, side);
    let changed = ops.into_iter().filter(|op| !matches!(op, DiffOp::Equal { .. }));
    changed.map(|op| Change { base: op.old_range(), side: op.new_range() }).collect()
}

/// The side's lines for `region` of the base; `used` are its changes there.
fn lines_of<'a>(side: &'a [&'a str], region: &Range<usize>, used: &[Change]) -> &'a [&'a str] {
    let (Some(first), Some(last)) = (used.first(), used.last()) else { return &[] };
    let start = first.side.start - (first.base.start - region.start);
    let end = last.side.end + (region.end - last.base.end);
    &side[start..end]
}

/// Merge what `ours` and `theirs` made of `base`. Changes that overlap or
/// touch go to `settle`; `None` when it cannot settle one.
pub(super) fn merge(
    [base, ours, theirs]: [&str; 3],
    settle: &dyn Fn(Region<'_>) -> Option<Vec<String>>,
) -> Option<String> {
    let [base, ours, theirs] = [base, ours, theirs].map(|text| text.split_inclusive('\n').collect::<Vec<_>>());
    let (our_changes, their_changes) = (changes(&base, &ours), changes(&base, &theirs));
    let (mut i, mut j, mut copied) = (0, 0, 0);
    let mut merged: Vec<String> = Vec::new();
    let copy = |lines: &[&str]| lines.iter().map(|line| (*line).to_owned()).collect::<Vec<_>>();
    loop {
        let next = [our_changes.get(i), their_changes.get(j)];
        let Some(first) = next.into_iter().flatten().min_by_key(|change| change.base.start) else { break };
        let mut region = first.base.clone();
        let (first_i, first_j) = (i, j);
        loop {
            if let Some(change) = our_changes.get(i).filter(|c| c.base.start <= region.end) {
                region.end = region.end.max(change.base.end);
                i += 1;
            } else if let Some(change) = their_changes.get(j).filter(|c| c.base.start <= region.end) {
                region.end = region.end.max(change.base.end);
                j += 1;
            } else {
                break;
            }
        }
        merged.extend(copy(&base[copied..region.start]));
        copied = region.end;
        let (used_ours, used_theirs) = (&our_changes[first_i..i], &their_changes[first_j..j]);
        let our_lines = lines_of(&ours, &region, used_ours);
        let their_lines = lines_of(&theirs, &region, used_theirs);
        merged.extend(if used_theirs.is_empty() {
            copy(our_lines)
        } else if used_ours.is_empty() || our_lines == their_lines {
            copy(their_lines)
        } else {
            settle([&base[region], our_lines, their_lines])?
        });
    }
    merged.extend(copy(&base[copied..]));
    // Two last lines without a line end would become one line.
    let (_, before_last) = merged.split_last()?;
    before_last.iter().all(|line| line.ends_with('\n')).then(|| merged.concat())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn plain(texts: [&str; 3]) -> Option<String> {
        merge(texts, &|_| None)
    }

    #[test]
    fn changes_apart_are_combined_and_touching_ones_are_not() {
        let base = "a\nb\nc\nd\ne\n";
        assert_eq!(plain([base, "A\nb\nc\nd\ne\n", "a\nb\nc\nd\ne\nf\n"]).as_deref(), Some("A\nb\nc\nd\ne\nf\n"));
        assert_eq!(plain([base, "a\nc\nd\ne\n", "a\nb\nc\nD\ne\n"]).as_deref(), Some("a\nc\nD\ne\n"));
        assert_eq!(plain([base, "a\nB\nc\nd\ne\n", "a\nb\nC\nd\ne\n"]), None);
        assert_eq!(plain([base, "a\nB\nc\nd\ne\n", "a\nX\nc\nd\ne\n"]), None);
        // The same change twice is one change.
        assert_eq!(plain([base, "a\nB\nc\nd\ne\n", "a\nB\nc\nd\nE\n"]).as_deref(), Some("a\nB\nc\nd\nE\n"));
    }

    #[test]
    fn the_settler_sees_the_whole_region() {
        let settle = |[base, ours, theirs]: Region<'_>| {
            assert_eq!((base, ours, theirs), (&["b\n", "c\n"][..], &["B\n", "c\n"][..], &["b\n", "C\n"][..]));
            Some(vec!["B\n".to_owned(), "C\n".to_owned()])
        };
        let merged = merge(["a\nb\nc\nd\n", "a\nB\nc\nd\n", "a\nb\nC\nd\n"], &settle);
        assert_eq!(merged.as_deref(), Some("a\nB\nC\nd\n"));
    }

    #[test]
    fn a_missing_line_end_does_not_join_lines() {
        assert_eq!(plain(["a\nb\nc", "a\nb\nc\nd", "A\nb\nc"]).as_deref(), Some("A\nb\nc\nd"));
    }
}
