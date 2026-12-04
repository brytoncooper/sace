//! Structural placement of child declarations (methods, associated items, bindings) inside their
//! parent declaration, shared by the Rust, TypeScript and Python adapters.
//!
//! # Design
//!
//! A parent's stored body is its OWN source: the declaration text with every child's byte range
//! cut out. Nothing is left in a child's place (no marker comment, no placeholder statement), so
//! the parent body is plain source an agent can read and edit.
//!
//! Where each child goes back is structural metadata in the child's `order_rank` (a field SACE
//! already versions), relative to the parent's own members as the adapter's parser sees them:
//!
//! - the parent's [`MemberLayout`]: its member region (`{` .. `}` of an `impl` / class body, the
//!   suite of a Python class) and the byte ranges of its OWN members (the members that stay in the
//!   parent body: fields, docstrings, macro calls, ...). They split the region into gaps: before
//!   the first own member, between two own members, after the last one;
//! - the child's slot: which gap it sits in, counted from the END of the region (so editing the
//!   parent's header or appending a field never moves a child), how many line breaks separate it
//!   from the end of that gap, its column on that line (or on the gap's first line when no line
//!   break precedes it in the gap), and a tie-break among children cut at the same byte.
//!
//! [`cut_children`] (import) computes the reduced parent text and one slot rank per child;
//! [`place_children`] (projection) maps the ranks back to byte offsets of the (possibly edited)
//! parent body. For an unedited parent the round trip is byte-exact; for an edited parent every
//! field is clamped to the gap, so a child always lands between two own members, at a line start
//! when its recorded column was 0, in rank order. Ranks are ordered like positions, so sorting a
//! container by `(order_rank, symbol_id)` keeps children in source order, and every rank stays
//! below `2^53` (exact in JSON doubles).
//!
//! A child whose rank is not a slot rank ([`is_slot_rank`] is false: created later, or imported by
//! an adapter version that predates this scheme) has no recorded slot: the adapter appends it at
//! the end of the member region with its language's canonical separator.

use std::ops::Range;

/// Set on every slot rank; ranks without it carry no placement.
pub const SLOT_RANK_FLAG: u64 = 1 << 52;

const TIE_BITS: u32 = 7;
/// Set when a line break inside the gap precedes the slot (the column counts from that line's
/// start); clear when the slot is on the gap's first line (the column counts from the gap start).
const OWN_LINE: u64 = 1 << TIE_BITS;
const COLUMN_BITS: u32 = 14;
const LINE_BITS: u32 = 20;
const GAP_BITS: u32 = 10;
const TIE_MAX: u64 = (1 << TIE_BITS) - 1;
const COLUMN_MAX: u64 = (1 << COLUMN_BITS) - 1;
const LINE_MAX: u64 = (1 << LINE_BITS) - 1;
const GAP_MAX: u64 = (1 << GAP_BITS) - 1;
const COLUMN_SHIFT: u32 = TIE_BITS + 1;
const LINE_SHIFT: u32 = COLUMN_SHIFT + COLUMN_BITS;
const GAP_SHIFT: u32 = LINE_SHIFT + LINE_BITS;

/// The member structure of a parent declaration's text, as its adapter's parser sees it.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MemberLayout {
    /// The member region: children are only ever placed inside it (e.g. just after `{` up to the
    /// closing `}` of a Rust `impl` / TypeScript class body; after the `:` of a Python class
    /// header up to the end of the class text).
    pub region: Range<usize>,
    /// Byte ranges of the parent's own members, ascending, disjoint and inside `region`.
    pub own: Vec<Range<usize>>,
}

impl MemberLayout {
    /// The gaps own members leave in the region, in order (`own.len() + 1` of them).
    pub fn gaps(&self) -> Vec<Range<usize>> {
        let mut gaps = Vec::with_capacity(self.own.len() + 1);
        let mut start = self.region.start;
        for member in &self.own {
            gaps.push(start..member.start.max(start));
            start = member.end.max(start);
        }
        gaps.push(start..self.region.end.max(start));
        gaps
    }

    fn is_well_formed(&self, len: usize) -> bool {
        let mut cursor = self.region.start;
        self.region.start <= self.region.end
            && self.region.end <= len
            && self.own.iter().all(|member| {
                let ok = cursor <= member.start && member.start <= member.end;
                cursor = member.end;
                ok
            })
            && cursor <= self.region.end
    }
}

/// A parent text with its children cut out: [`cut_children`]'s result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cut {
    /// The parent's own text (the stored parent body).
    pub reduced: String,
    /// One slot rank per child, in the order the children were given (ascending).
    pub ranks: Vec<u64>,
}

/// Whether `rank` carries a slot recorded by [`cut_children`].
pub fn is_slot_rank(rank: u64) -> bool {
    rank & SLOT_RANK_FLAG != 0 && rank < SLOT_RANK_FLAG << 1
}

/// Cut `children` (ascending, disjoint byte ranges of `text`) out of `text`, whose own members
/// are `layout` (in `text`'s coordinates, children excluded). `None` when a child is not inside a
/// single gap of the layout, a range is not on a char boundary, or a slot overflows its rank field
/// (more than 1023 own members after it, a million lines, a 16 KiB column or 127 children cut at
/// one byte): the caller then keeps those children inside the parent.
pub fn cut_children(text: &str, layout: &MemberLayout, children: &[Range<usize>]) -> Option<Cut> {
    if !layout.is_well_formed(text.len()) {
        return None;
    }
    let gaps = layout.gaps();
    let mut reduced = String::with_capacity(text.len());
    let mut cursor = 0;
    // (offset in `reduced`, gap index) per child.
    let mut slots = Vec::with_capacity(children.len());
    for child in children {
        if child.start < cursor || child.end < child.start {
            return None;
        }
        let gap = gaps
            .iter()
            .position(|gap| gap.start <= child.start && child.end <= gap.end)?;
        reduced.push_str(text.get(cursor..child.start)?);
        text.get(child.clone())?;
        slots.push((reduced.len(), gap));
        cursor = child.end;
    }
    reduced.push_str(text.get(cursor..)?);
    // Gap ends in `reduced` coordinates: every child cut before a gap end shifts it.
    let shifted = |offset: usize| -> usize {
        offset
            - children
                .iter()
                .filter(|child| child.end <= offset)
                .map(|child| child.end - child.start)
                .sum::<usize>()
    };
    let reduced_gaps: Vec<Range<usize>> = gaps
        .iter()
        .map(|gap| shifted(gap.start)..shifted(gap.end))
        .collect();
    let last_gap = gaps.len() - 1;
    let mut ranks = Vec::with_capacity(slots.len());
    let mut previous: Option<(usize, u64)> = None;
    for &(offset, gap) in &slots {
        let range = reduced_gaps.get(gap)?;
        let from_end = u64::try_from(last_gap - gap).ok()?;
        let lines = reduced.get(offset..range.end)?.matches('\n').count();
        let newline = reduced.get(range.start..offset)?.rfind('\n');
        let line_start = newline.map_or(range.start, |newline| range.start + newline + 1);
        let column = u64::try_from(offset - line_start).ok()?;
        let tie = match previous {
            Some((at, tie)) if at == offset => tie + 1,
            _ => 0,
        };
        previous = Some((offset, tie));
        let lines = u64::try_from(lines).ok()?;
        if from_end > GAP_MAX || lines > LINE_MAX || column > COLUMN_MAX || tie > TIE_MAX {
            return None;
        }
        ranks.push(
            SLOT_RANK_FLAG
                | ((GAP_MAX - from_end) << GAP_SHIFT)
                | ((LINE_MAX - lines) << LINE_SHIFT)
                | (column << COLUMN_SHIFT)
                | if newline.is_some() { OWN_LINE } else { 0 }
                | tie,
        );
    }
    Some(Cut { reduced, ranks })
}

/// Byte offsets in `reduced` (a parent body whose own members are `layout`) where the children
/// with slot `ranks` go, one per rank in the given (ascending) order; `None` for a rank that is
/// not a slot rank. Offsets never decrease along `ranks`, always lie inside the member region and
/// on char boundaries.
pub fn place_children(reduced: &str, layout: &MemberLayout, ranks: &[u64]) -> Vec<Option<usize>> {
    let layout = if layout.is_well_formed(reduced.len()) {
        layout.clone()
    } else {
        MemberLayout {
            region: 0..reduced.len(),
            own: Vec::new(),
        }
    };
    let gaps = layout.gaps();
    let mut floor = layout.region.start;
    ranks
        .iter()
        .map(|&rank| {
            if !is_slot_rank(rank) {
                return None;
            }
            let from_end = GAP_MAX - ((rank >> GAP_SHIFT) & GAP_MAX);
            let lines = LINE_MAX - ((rank >> LINE_SHIFT) & LINE_MAX);
            let column = (rank >> COLUMN_SHIFT) & COLUMN_MAX;
            let index = usize::try_from(from_end)
                .ok()
                .and_then(|from_end| (gaps.len() - 1).checked_sub(from_end))
                .unwrap_or(0);
            let gap = gaps.get(index).cloned().unwrap_or(layout.region.clone());
            let own_line = rank & OWN_LINE != 0;
            let offset = slot_offset(reduced, &gap, own_line.then_some(lines), column).max(floor);
            let offset = floor_char_boundary(reduced, offset.min(layout.region.end.max(floor)));
            floor = offset;
            Some(offset)
        })
        .collect()
}

/// The slot at `column` of the line that `lines` line breaks precede the end of `gap` (clamped
/// to that line), or of the gap's first line when `lines` is `None` (the slot had no line break
/// before it in its gap).
fn slot_offset(text: &str, gap: &Range<usize>, lines: Option<u64>, column: u64) -> usize {
    let body = text.get(gap.clone()).unwrap_or_default();
    let newlines: Vec<usize> = body.match_indices('\n').map(|(at, _)| at).collect();
    let line_start = match lines {
        None => 0,
        Some(lines) => usize::try_from(lines)
            .ok()
            .and_then(|lines| lines.checked_add(1))
            .and_then(|nth| newlines.len().checked_sub(nth))
            .map_or_else(
                // The gap lost lines since import: its earliest line start (never its first,
                // partial line), else its start.
                || newlines.first().map_or(0, |at| at + 1),
                |index| newlines[index] + 1,
            ),
    };
    let line_end = body
        .get(line_start..)
        .and_then(|rest| rest.find('\n'))
        .map_or(body.len(), |at| line_start + at);
    let column = usize::try_from(column).unwrap_or(usize::MAX);
    gap.start + line_start.saturating_add(column).min(line_end)
}

fn floor_char_boundary(text: &str, mut offset: usize) -> usize {
    offset = offset.min(text.len());
    while !text.is_char_boundary(offset) {
        offset -= 1;
    }
    offset
}

#[cfg(test)]
mod tests {
    use super::{MemberLayout, SLOT_RANK_FLAG, cut_children, is_slot_rank, place_children};
    use std::ops::Range;

    fn range_of(text: &str, needle: &str) -> Range<usize> {
        let start = text.find(needle).unwrap_or(usize::MAX);
        start..start + needle.len()
    }

    /// Cut, then re-insert every child at its placed offset.
    fn round_trip(text: &str, layout: &MemberLayout, children: &[Range<usize>]) -> String {
        let cut = cut_children(text, layout, children).unwrap_or_else(|| panic!("cut {text:?}"));
        let reduced_layout = reduce(layout, children);
        let offsets = place_children(&cut.reduced, &reduced_layout, &cut.ranks);
        let mut out = String::new();
        let mut cursor = 0;
        for (child, offset) in children.iter().zip(offsets) {
            let offset = offset.unwrap_or(usize::MAX);
            out.push_str(&cut.reduced[cursor..offset]);
            out.push_str(&text[child.clone()]);
            cursor = offset;
        }
        out.push_str(&cut.reduced[cursor..]);
        out
    }

    /// `layout` in reduced coordinates (what a re-parse of the reduced parent gives).
    fn reduce(layout: &MemberLayout, children: &[Range<usize>]) -> MemberLayout {
        let shift = |offset: usize| {
            offset
                - children
                    .iter()
                    .filter(|child| child.end <= offset)
                    .map(|child| child.end - child.start)
                    .sum::<usize>()
        };
        MemberLayout {
            region: shift(layout.region.start)..shift(layout.region.end),
            own: layout
                .own
                .iter()
                .map(|member| shift(member.start)..shift(member.end))
                .collect(),
        }
    }

    const IMPL: &str = "impl A {\n    const X: u32 = 1;\n\n    fn a() {}\n\n    // between\n    fn b() {\n        x\n    }\n    fn c() {}fn d() {}\n}";

    fn impl_layout() -> (MemberLayout, Vec<Range<usize>>) {
        let open = IMPL.find('{').unwrap_or_default() + 1;
        let close = IMPL.rfind('}').unwrap_or_default();
        let layout = MemberLayout {
            region: open..close,
            own: vec![range_of(IMPL, "const X: u32 = 1;")],
        };
        let children = vec![
            range_of(IMPL, "fn a() {}"),
            range_of(IMPL, "fn b() {\n        x\n    }"),
            range_of(IMPL, "fn c() {}"),
            range_of(IMPL, "fn d() {}"),
        ];
        (layout, children)
    }

    #[test]
    fn cut_and_place_round_trip_byte_exact() {
        let (layout, children) = impl_layout();
        let cut = cut_children(IMPL, &layout, &children).unwrap_or_else(|| panic!("cut"));
        assert_eq!(
            cut.reduced,
            "impl A {\n    const X: u32 = 1;\n\n    \n\n    // between\n    \n    \n}"
        );
        assert!(cut.ranks.iter().all(|rank| is_slot_rank(*rank)));
        assert!(cut.ranks.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(cut.ranks.iter().all(|rank| *rank < 1 << 53));
        assert_eq!(round_trip(IMPL, &layout, &children), IMPL);
    }

    #[test]
    fn a_child_on_the_gap_first_line_stays_on_it() {
        // Regression: exactly `lines` breaks follow the slot (it shares the region's first line).
        let text = "class A { m() {}\n  x = 1;\n}";
        let layout = MemberLayout {
            region: 9..text.len() - 1,
            own: vec![range_of(text, "x = 1;")],
        };
        let children = vec![range_of(text, "m() {}")];
        assert_eq!(round_trip(text, &layout, &children), text);
        let text = "const first = side(),\r\n  second = 2;";
        let layout = MemberLayout {
            region: 0..text.len(),
            own: Vec::new(),
        };
        let children = vec![
            range_of(text, "first = side()"),
            range_of(text, "second = 2"),
        ];
        assert_eq!(round_trip(text, &layout, &children), text);
    }

    #[test]
    fn edits_before_a_child_never_move_it() {
        let (layout, children) = impl_layout();
        let cut = cut_children(IMPL, &layout, &children).unwrap_or_else(|| panic!("cut"));
        // The agent renames the type and adds a second own member at the top.
        let edited = cut.reduced.replace(
            "impl A {\n    const X: u32 = 1;\n",
            "impl Renamed {\n    const W: u32 = 0;\n    const X: u32 = 1;\n",
        );
        let layout = MemberLayout {
            region: edited.find('{').unwrap_or_default() + 1..edited.rfind('}').unwrap_or_default(),
            own: vec![
                range_of(&edited, "const W: u32 = 0;"),
                range_of(&edited, "const X: u32 = 1;"),
            ],
        };
        let offsets: Vec<usize> = place_children(&edited, &layout, &cut.ranks)
            .into_iter()
            .map(|offset| offset.unwrap_or(usize::MAX))
            .collect();
        let mut out = String::new();
        let mut cursor = 0;
        for (child, offset) in children.iter().zip(offsets) {
            out.push_str(&edited[cursor..offset]);
            out.push_str(&IMPL[child.clone()]);
            cursor = offset;
        }
        out.push_str(&edited[cursor..]);
        assert_eq!(
            out,
            IMPL.replace(
                "impl A {\n    const X: u32 = 1;\n",
                "impl Renamed {\n    const W: u32 = 0;\n    const X: u32 = 1;\n"
            )
        );
    }

    #[test]
    fn a_gap_that_lost_lines_clamps_to_its_first_line_start() {
        let text = "class P:\n    key: str\n\n    def label(self):\n        return 1\n\n\n";
        let layout = MemberLayout {
            region: text.find(':').unwrap_or_default() + 1..text.len(),
            own: vec![range_of(text, "key: str")],
        };
        let child =
            text.find("    def").unwrap_or_default()..text.find("return 1").unwrap_or(0) + 8;
        let cut = cut_children(text, &layout, std::slice::from_ref(&child))
            .unwrap_or_else(|| panic!("cut"));
        assert_eq!(cut.reduced, "class P:\n    key: str\n\n\n\n\n");
        // The agent appends a field and drops the trailing blank lines.
        let edited = "class P:\n    key: str\n    extra: int\n";
        let layout = MemberLayout {
            region: edited.find(':').unwrap_or_default() + 1..edited.len(),
            own: vec![range_of(edited, "key: str"), range_of(edited, "extra: int")],
        };
        let placed = place_children(edited, &layout, &cut.ranks);
        // After the last own member's line, never inside or before it.
        assert_eq!(placed, vec![Some(edited.len())]);

        // A slot that started a line keeps starting one when the gap lost that line break: it
        // goes to the gap's first line start, never onto the header's partial first line.
        let text = "class V:\n    def read(self):\n        return 1\n    tag = 8\n";
        let layout = MemberLayout {
            region: text.find(':').unwrap_or_default()..text.len(),
            own: vec![range_of(text, "tag = 8")],
        };
        let child =
            text.find("    def").unwrap_or_default()..text.find("return 1").unwrap_or(0) + 8;
        let cut = cut_children(text, &layout, std::slice::from_ref(&child))
            .unwrap_or_else(|| panic!("cut"));
        assert_eq!(cut.reduced, "class V:\n\n    tag = 8\n");
        let edited = "class V:\n    tag = 8\n";
        let layout = MemberLayout {
            region: edited.find(':').unwrap_or_default()..edited.len(),
            own: vec![range_of(edited, "tag = 8")],
        };
        assert_eq!(place_children(edited, &layout, &cut.ranks), vec![Some(9)]);
    }

    #[test]
    #[allow(
        clippy::single_range_in_vec_init,
        reason = "one-range child / own-member lists are the cases under test"
    )]
    fn non_slot_ranks_and_bad_layouts() {
        assert!(!is_slot_rank(0));
        assert!(!is_slot_rank(1024));
        assert!(is_slot_rank(SLOT_RANK_FLAG));
        assert!(!is_slot_rank(SLOT_RANK_FLAG << 1));
        let layout = MemberLayout {
            region: 0..3,
            own: Vec::new(),
        };
        assert_eq!(place_children("abc", &layout, &[7]), vec![None]);
        // A child straddling an own member, or overlapping another child, is not cut.
        let text = "{ a b }";
        let layout = MemberLayout {
            region: 1..6,
            own: vec![2..3],
        };
        assert_eq!(cut_children(text, &layout, &[1..4]), None);
        assert_eq!(cut_children(text, &layout, &[3..5, 4..6]), None);
        // An out-of-range layout places inside the whole text.
        let wild = MemberLayout {
            region: 0..99,
            own: Vec::new(),
        };
        let cut = cut_children(
            "{ x }",
            &MemberLayout {
                region: 1..4,
                own: Vec::new(),
            },
            &[2..3],
        )
        .unwrap_or_else(|| panic!("cut"));
        // Column 1 of the (single-line) gap, now measured from the text start.
        assert_eq!(
            place_children(&cut.reduced, &wild, &cut.ranks),
            vec![Some(1)]
        );
    }
}
