//! Where a lowered source's positions differ from the source it was lowered from.
//!
//! A host that rewrites a program's text before compiling it (`psychoscript-std`'s module lowering) keeps every line
//! of the source where it was, so a position's line is right as compiled, but a replacement longer or shorter than
//! what it replaces moves the columns after it on its line, and code the host adds in a prologue has no position in
//! the source at all. A [`PositionMap`] records both once, when the text is rewritten, and every position the run
//! reports (a diagnostic's location, a `stack` line, a host call's location) is turned back through it into the line
//! and column of the text as written.

use std::ops::Range;

/// The replacements a lowered source was made with, and where the code it added stands for, for reporting its
/// positions in the source as written. Built with [`PositionMap::new`] and handed to the compiler with
/// [`CompileOptions::positions`](crate::CompileOptions::positions).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PositionMap {
    /// Replacements that move columns, in source order.
    shifts: Box<[Shift]>,
    /// Added code reported at another position of the lowered text, in order.
    anchors: Box<[Anchor]>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shift {
    /// The replacement's byte range in the lowered text.
    start: u32,
    end: u32,
    /// The 1-based line of the lowered text it ends on.
    end_line: u32,
    /// How many UTF-16 units further right its end line's columns after it are than they were written.
    delta: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Anchor {
    /// The added code's byte range in the lowered text.
    start: u32,
    end: u32,
    /// The byte offset in the lowered text it is reported at.
    to: u32,
}

impl PositionMap {
    /// The map of `lowered`, made by replacing, for each of `edits`, the written text `original` with what `lowered`
    /// holds at `range`, and by adding, for each of `anchors`, the code at `range` that is reported where `to` is
    /// (both byte offsets into `lowered`). Edits are in source order, don't overlap, and keep the number of newlines
    /// they replace; only those that change a line's length are kept. Anchors are in order and don't overlap, and
    /// `to` is outside every anchor.
    pub fn new<'s>(
        lowered: &str,
        edits: impl IntoIterator<Item = (Range<u32>, &'s str)>,
        anchors: impl IntoIterator<Item = (Range<u32>, u32)>,
    ) -> Self {
        let tail = |text: &str| -> i64 {
            let last = text.rfind('\n').map_or(0, |i| i + 1);
            text[last..].encode_utf16().count() as i64
        };
        let mut shifts = Vec::new();
        let (mut line, mut scanned) = (1u32, 0usize);
        for (range, original) in edits {
            let (start, end) = (range.start as usize, range.end as usize);
            let (Some(before), Some(replaced)) =
                (lowered.get(scanned..end), lowered.get(start..end))
            else {
                continue;
            };
            line += before.matches('\n').count() as u32;
            scanned = end;
            let delta = tail(replaced) - tail(original);
            if delta != 0 {
                shifts.push(Shift {
                    start: range.start,
                    end: range.end,
                    end_line: line,
                    delta: delta.clamp(i32::MIN as i64, i32::MAX as i64) as i32,
                });
            }
        }
        let anchors = anchors
            .into_iter()
            .map(|(range, to)| Anchor {
                start: range.start,
                end: range.end,
                to,
            })
            .collect();
        Self {
            shifts: shifts.into(),
            anchors,
        }
    }

    /// Whether the map changes no position.
    pub fn is_empty(&self) -> bool {
        self.shifts.is_empty() && self.anchors.is_empty()
    }

    /// The 1-based line and UTF-16 column, as written, of byte `offset` of the lowered `code`. A position inside a
    /// replacement is its start's, the start of the text it replaced; one inside added code is its anchor's.
    pub(crate) fn line_col(&self, code: &str, offset: u32) -> (u32, u32) {
        let mut at = offset;
        let anchored = self.anchors.partition_point(|a| a.end <= at);
        if let Some(a) = self.anchors.get(anchored)
            && a.start <= at
        {
            at = a.to;
        }
        let mut before = self.shifts.partition_point(|s| s.end <= at);
        if let Some(s) = self.shifts.get(before)
            && s.start <= at
        {
            at = s.start;
            before = self.shifts.partition_point(|s| s.end <= at);
        }
        let (line, column) = crate::run::line_col(code, at);
        let moved: i64 = self.shifts[..before]
            .iter()
            .rev()
            .take_while(|s| s.end_line == line)
            .map(|s| s.delta as i64)
            .sum();
        (line, (column as i64 - moved).max(1) as u32)
    }

    /// The map as plain numbers, for a snapshot or module bytes: `[start, end, end_line, delta]` per replacement and
    /// `[start, end, to]` per anchor.
    pub(crate) fn to_parts(&self) -> (Vec<[i64; 4]>, Vec<[i64; 3]>) {
        (
            self.shifts
                .iter()
                .map(|s| {
                    [
                        s.start as i64,
                        s.end as i64,
                        s.end_line as i64,
                        s.delta as i64,
                    ]
                })
                .collect(),
            self.anchors
                .iter()
                .map(|a| [a.start as i64, a.end as i64, a.to as i64])
                .collect(),
        )
    }

    /// [`to_parts`](Self::to_parts) read back: `None` unless every entry is in range and in order, and the map
    /// changes a position.
    pub(crate) fn from_parts(shifts: &[[i64; 4]], anchors: &[[i64; 3]]) -> Option<Self> {
        let offset = |n: i64| u32::try_from(n).ok();
        let mut read_shifts = Vec::with_capacity(shifts.len());
        let mut previous_end = 0u32;
        for &[start, end, end_line, delta] in shifts {
            let (start, end, end_line) = (offset(start)?, offset(end)?, offset(end_line)?);
            let delta = i32::try_from(delta).ok()?;
            if start > end || start < previous_end || end_line == 0 || delta == 0 {
                return None;
            }
            previous_end = end;
            read_shifts.push(Shift {
                start,
                end,
                end_line,
                delta,
            });
        }
        let mut read_anchors = Vec::with_capacity(anchors.len());
        let mut previous_end = 0u32;
        for &[start, end, to] in anchors {
            let (start, end, to) = (offset(start)?, offset(end)?, offset(to)?);
            if start >= end || start < previous_end {
                return None;
            }
            previous_end = end;
            read_anchors.push(Anchor { start, end, to });
        }
        if read_anchors
            .iter()
            .any(|a| read_anchors.iter().any(|b| b.start <= a.to && a.to < b.end))
        {
            return None;
        }
        let map = Self {
            shifts: read_shifts.into(),
            anchors: read_anchors.into(),
        };
        (!map.is_empty()).then_some(map)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NONE: [(Range<u32>, u32); 0] = [];

    #[test]
    fn columns_after_a_replacement_are_those_written() {
        // Written: `x = a(1) + null.x`.
        let lowered = "x = (0,ns.a)(1) + null.x";
        let map = PositionMap::new(lowered, [(4..12, "a")], NONE);
        // `null` is at 12 as written.
        assert_eq!(
            map.line_col(lowered, lowered.find("null").unwrap() as u32),
            (1, 12)
        );
        // Inside the replacement: the start of what it replaced.
        assert_eq!(map.line_col(lowered, 7), (1, 5));
        // Before it, and on another line, nothing moves.
        assert_eq!(map.line_col(lowered, 0), (1, 1));
        let two = "x = (0,ns.a)(1)\nnull.x";
        let map = PositionMap::new(two, [(4..12, "a")], NONE);
        assert_eq!(map.line_col(two, two.find("null").unwrap() as u32), (2, 1));
    }

    #[test]
    fn a_replacement_over_lines_moves_only_its_last_line() {
        // An erased declaration over two lines keeps only its newline; what follows it is at its written column.
        let written = "import {\n  a } from 'm'; null.x";
        let lowered = "\n; null.x";
        let erased_end = written.find("; null").unwrap();
        let map = PositionMap::new(lowered, [(0..1, &written[..erased_end])], NONE);
        assert_eq!(
            map.line_col(lowered, lowered.find("null").unwrap() as u32),
            (2, 17)
        );
    }

    #[test]
    fn added_code_is_reported_at_its_anchor() {
        // A prologue line loads what a declaration on the second line imports; the declaration is blanked, after a
        // replacement on its line.
        let lowered = "load('m');\nx = (0,ns.a)(1);             ";
        let declaration = lowered.rfind(' ').unwrap() as u32 - 12;
        let map = PositionMap::new(lowered, [(15..23, "a")], [(0..10, declaration)]);
        // Written: `x = a(1); import 'm'` on the line after the prologue, the declaration at 10.
        assert_eq!(map.line_col(lowered, 5), (2, 10));
        assert_eq!(map.line_col(lowered, declaration), (2, 10));
    }

    #[test]
    fn parts_round_trip_and_bad_parts_are_refused() {
        let lowered = "load('m');\nx = (0,ns.a)(1) + (0,ns.b)()";
        let map = PositionMap::new(lowered, [(15..23, "a"), (29..37, "b")], [(0..10, 11)]);
        let (shifts, anchors) = map.to_parts();
        assert_eq!(PositionMap::from_parts(&shifts, &anchors), Some(map));
        assert_eq!(PositionMap::from_parts(&[[5, 4, 1, 1]], &[]), None);
        assert_eq!(
            PositionMap::from_parts(&[[0, 4, 1, 1], [2, 6, 1, 1]], &[]),
            None
        );
        assert_eq!(PositionMap::from_parts(&[[0, 4, 0, 1]], &[]), None);
        assert_eq!(PositionMap::from_parts(&[], &[[0, 10, 5]]), None);
        assert_eq!(PositionMap::from_parts(&[], &[[4, 4, 11]]), None);
        assert_eq!(PositionMap::from_parts(&[], &[]), None);
    }
}
