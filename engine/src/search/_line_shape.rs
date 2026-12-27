//! A line regex's candidates from the index: the pattern, compiled into the
//! strongest condition on WORD POSITIONS that every matching line meets.
//!
//! The method (Russ Cox's regex-to-index-query, "Regular Expression Matching
//! with a Trigram Index", taken from trigrams to words and their positions):
//! the pattern's syntax tree is walked once into alternatives ([`Shape`]s,
//! an OR), each a chain of word ATOMS in pattern order with the number of
//! word positions allowed between consecutive atoms:
//!
//! - an atom is one word of the line: a fixed word of the pattern, whole or
//!   cut by the pattern on either side (a prefix, suffix or infix of the
//!   line's term, found through the term dictionary or the FM sidecar), or a
//!   word pattern made of letters and letter classes (`[אב]מר`, `\w*ים`),
//!   matched against the term dictionary by an automaton;
//! - between two atoms lies text the pattern matches there; what it can
//!   hold bounds the gap: at least one word apart when it always holds a
//!   separator (a char that ends a word in the index's scanner), at most one
//!   more than the words that can START inside it (unbounded when it
//!   repeats a char that can start a word without limit: `.*`, `\S+`);
//! - `^` / `$`: the first atom is at most [`EDGE_MARKER_WORDS`] (an edge
//!   enumerator such as `(א) `, which Otzaria's `^` skips) plus the words that
//!   can start before it from the line's first position; the last atom at
//!   least that many before the line's last content word (`line_last`, a
//!   per-line fast field the index already holds);
//! - alternation: an OR of the alternatives' chains; a repetition: one copy's
//!   chain, the further copies widen the gap after it; an optional part only
//!   widens the gap; a part too costly to expand (the alternatives multiply
//!   past [`MAX_ALTERNATIVES`]) is kept only as the text it spans.
//!
//! The search side (`line_regex_search`) gives each atom its index terms, at
//! most the request's expansion cap of them. In a search with no cap an atom
//! that names too much to pay is dropped from its chain instead and the gaps
//! around it add up (the condition stays necessary, only weaker). A line is a candidate when some chain's atoms
//! sit at positions that meet every bound (positional postings,
//! [`ShapeQuery`]). The host's text check then only CONFIRMS the candidates:
//! by construction every line the pattern matches is one, unless the cap cut a
//! word list (the result is `truncated`; a property test compares the
//! candidates with a brute-force regex over every line).
//!
//! Soundness rests on the line view of the pattern (`line::LineView`) having
//! the index scanner's word breaks: every view char that can start a word
//! starts one in the scanner unless a word char, quote or transparent char
//! precedes it, and every other char (a separator) ends a word. Paired
//! readings `(X) [Y]` give two words one position: when the pattern can match
//! a bracket, no gap has a lower bound.
//!
//! Lines built of parts (`LineFields::text_parts`): the view keeps each part
//! break (U+001F) as a separator char, and the index moves the next part's
//! words [`crate::LINE_PART_GAP`] positions on, so a stretch that can match
//! the break (`.`, `[^ ]`, `\W`) spans either as many words as in one part, or
//! at least that many positions more ([`Shape::gap_breaks`]).

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use regex_syntax::hir::{Class, Hir, HirKind, Look, Repetition};
use tantivy::postings::{Postings, TermInfo};
use tantivy::DocSet;

use crate::search::_doc_union::{DocUnion, PositionsOf, TermLists};
use crate::search::searcher::CancelToken;
use crate::tokenizer::character_classifier::{is_quote, is_transparent, is_word_char, is_word_mark};
use crate::tokenizer::html_tokenizer::LINE_PART_BREAK;

/// The most alternatives one pattern expands into; a part that would pass
/// it counts only as the text it spans.
pub const MAX_ALTERNATIVES: usize = 32;

/// The words of a line-edge enumerator (`(x)`, `[x]`, `{x}`: at most five
/// marker chars, so at most two words) that `^` / `$` hold past.
pub const EDGE_MARKER_WORDS: u32 = 2;

/// One word of a chain: its term pattern and where the pattern bounds it.
#[derive(Clone, Debug)]
pub struct Atom {
    /// The word as plain text (lowercase, quotes removed) when the pattern
    /// spells it out: its terms may come from the FM sidecar.
    pub text: Option<String>,
    /// The term's pattern (letters and letter classes), for the dictionary walk.
    pub pattern: Hir,
    /// The line's term starts (ends) where the atom does: a separator, or
    /// the line's edge, comes right before (after) it.
    pub start: bool,
    pub end: bool,
}

/// A gap's bounds: the positions from one atom to the next (`lo..=hi`, hi
/// None: unbounded).
pub type Gap = (u32, Option<u32>);

/// One alternative of the condition: atoms in pattern order.
#[derive(Clone, Debug)]
pub struct Shape {
    pub atoms: Vec<Atom>,
    /// `gaps[i]`: from `atoms[i]` to `atoms[i + 1]`.
    pub gaps: Vec<Gap>,
    /// `^`: the first atom's position is at most this.
    pub start_max: Option<u32>,
    /// `$`: the last atom's position is at least the line's last content
    /// word's position minus this.
    pub end_slack: Option<u32>,
    /// `gap_breaks[i]`: the text between `atoms[i]` and `atoms[i + 1]` can
    /// hold a part break (U+001F); `start_break`: the text before the first
    /// atom can. On an index of lines built of parts (`LineFields::text_parts`)
    /// each break moves the next words [`crate::LINE_PART_GAP`] positions on, so
    /// the next atom is within the gap's bounds, or at least its lower one
    /// and one such jump away ([`next_places`], [`first_places`]). `$` needs
    /// nothing: the line's `line_last` is its first part's last content word, so
    /// an atom in a later part always passes, and one in the first part has
    /// every first-part word after it inside the matched tail, which
    /// `end_slack` counts (a superset either way).
    pub gap_breaks: Vec<bool>,
    pub start_break: bool,
}

impl Shape {
    /// The shape on an index of lines that are not built of parts: U+001F is a separator there as
    /// any other.
    pub fn of_whole_lines(&self) -> Shape {
        let mut out = self.clone();
        out.gap_breaks.fill(false);
        out.start_break = false;
        out
    }
}

/// The pattern's top-level elements (as `LinePlan::new` takes them) into
/// its alternatives; empty when the pattern bounds no word (no atom).
pub fn compile(elements: &[Hir]) -> Vec<Shape> {
    let whole = Hir::concat(elements.to_vec());
    let pairs = may_match_bracket(&whole);
    let mut shapes = Vec::new();
    for chain in chains(&whole) {
        let shape = shape_of(merge_pieces(chain), pairs);
        if shape.atoms.is_empty() {
            // an alternative with no word: no word bounds every match
            return Vec::new();
        }
        shapes.push(shape);
    }
    shapes
}

/// What a stretch of the pattern can span, in the scanner's terms.
#[derive(Clone, Copy, Debug)]
pub struct Span {
    min_len: u32,
    max_len: Option<u32>,
    /// Chars that can start a word (an upper bound; None: unbounded).
    word_chars: Option<u32>,
    /// Every match holds a separator.
    must_sep: bool,
    /// Every non-empty match starts (ends) with a separator.
    first_sep: bool,
    last_sep: bool,
    /// No match holds a separator or a quote: whatever its length, the
    /// scanner reads it as part of one word (at most one word starts in it).
    joins: bool,
    /// Some match holds [`LINE_PART_BREAK`] (U+001F, kept as a char in the
    /// line view): on an index of lines built of parts the positions jump
    /// [`crate::LINE_PART_GAP`] there, so no word count bounds the stretch.
    part_break: bool,
}

impl Span {
    fn empty() -> Span {
        Span {
            min_len: 0,
            max_len: Some(0),
            word_chars: Some(0),
            must_sep: false,
            first_sep: true,
            last_sep: true,
            joins: true,
            part_break: false,
        }
    }


    /// The words that can start inside a match: each needs a char that can
    /// start one, and no two start next to each other.
    pub fn max_starts(&self) -> Option<u32> {
        let starts = match (self.word_chars, self.max_len) {
            (Some(w), Some(l)) => Some(w.min(l.div_ceil(2))),
            (Some(w), None) => Some(w),
            (None, Some(l)) => Some(l.div_ceil(2)),
            (None, None) => None,
        };
        if self.joins {
            // one word at most, however long
            return Some(starts.map_or(1, |s| s.min(1)));
        }
        starts
    }

    fn can_be_empty(&self) -> bool {
        self.min_len == 0
    }

    fn always_empty(&self) -> bool {
        self.max_len == Some(0)
    }

    fn then(self, b: Span) -> Span {
        let add = |x: Option<u32>, y: Option<u32>| Some(x?.saturating_add(y?));
        Span {
            min_len: self.min_len.saturating_add(b.min_len),
            max_len: add(self.max_len, b.max_len),
            word_chars: add(self.word_chars, b.word_chars),
            must_sep: self.must_sep || b.must_sep,
            first_sep: if self.always_empty() {
                b.first_sep
            } else if self.can_be_empty() {
                self.first_sep && b.first_sep
            } else {
                self.first_sep
            },
            last_sep: if b.always_empty() {
                self.last_sep
            } else if b.can_be_empty() {
                self.last_sep && b.last_sep
            } else {
                b.last_sep
            },
            joins: self.joins && b.joins,
            part_break: self.part_break || b.part_break,
        }
    }

    fn or(self, b: Span) -> Span {
        let max = |x: Option<u32>, y: Option<u32>| Some(x?.max(y?));
        Span {
            min_len: self.min_len.min(b.min_len),
            max_len: max(self.max_len, b.max_len),
            word_chars: max(self.word_chars, b.word_chars),
            must_sep: self.must_sep && b.must_sep,
            first_sep: (self.always_empty() || self.first_sep) && (b.always_empty() || b.first_sep),
            last_sep: (self.always_empty() || self.last_sep) && (b.always_empty() || b.last_sep),
            joins: self.joins && b.joins,
            part_break: self.part_break || b.part_break,
        }
    }
}

/// A char that can start a word in the scanner (a letter or digit).
fn starts_word(c: char) -> bool {
    is_word_char(c) && !is_word_mark(c)
}

/// A char that ends a word in the scanner (not a word char, quote or
/// transparent char).
fn is_sep(c: char) -> bool {
    !(is_word_char(c) || is_quote(c) || is_transparent(c))
}

fn literal(hir: &Hir) -> Option<&str> {
    match hir.kind() {
        HirKind::Literal(lit) => std::str::from_utf8(&lit.0).ok(),
        _ => None,
    }
}

/// The chars a class can match, as (can start a word, every char a
/// separator, only chars that start words, a separator or quote among them);
/// stops reading as soon as the answers are known.
fn class_kinds(class: &Class) -> (bool, bool, bool, bool) {
    let ranges: Vec<(char, char)> = match class {
        Class::Unicode(c) => c.ranges().iter().map(|r| (r.start(), r.end())).collect(),
        Class::Bytes(c) => c.ranges().iter().map(|r| (char::from(r.start()), char::from(r.end()))).collect(),
    };
    let (mut word, mut all_sep, mut only_word, mut breaks) = (false, true, true, false);
    'outer: for (a, b) in ranges {
        for c in a..=b {
            if starts_word(c) {
                word = true;
                all_sep = false;
            } else {
                if !is_sep(c) {
                    all_sep = false;
                }
                if is_sep(c) || is_quote(c) {
                    breaks = true;
                }
                // a mark is dropped from the view: it never matches there
                if !is_word_mark(c) {
                    only_word = false;
                }
            }
            if word && !all_sep && !only_word && breaks {
                break 'outer;
            }
        }
    }
    (word, all_sep, only_word && word, breaks)
}

/// What `hir` can span ([`Span`]).
pub fn span(hir: &Hir) -> Span {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => Span::empty(),
        HirKind::Literal(_) => {
            let text = literal(hir).unwrap_or_default();
            let chars: Vec<char> = text.chars().collect();
            Span {
                min_len: chars.len() as u32,
                max_len: Some(chars.len() as u32),
                word_chars: Some(chars.iter().filter(|c| starts_word(**c)).count() as u32),
                must_sep: chars.iter().any(|c| is_sep(*c)),
                first_sep: chars.first().is_none_or(|c| is_sep(*c)),
                last_sep: chars.last().is_none_or(|c| is_sep(*c)),
                joins: !chars.iter().any(|c| is_sep(*c) || is_quote(*c)),
                part_break: chars.contains(&LINE_PART_BREAK),
            }
        }
        HirKind::Class(class) => {
            let (word, all_sep, _, breaks) = class_kinds(class);
            Span {
                min_len: 1,
                max_len: Some(1),
                word_chars: Some(u32::from(word)),
                must_sep: all_sep,
                first_sep: all_sep,
                last_sep: all_sep,
                joins: !breaks,
                part_break: class_has(class, LINE_PART_BREAK),
            }
        }
        HirKind::Repetition(rep) => {
            let sub = span(&rep.sub);
            let times = |x: Option<u32>| match (x, rep.max) {
                (Some(0), _) => Some(0),
                (Some(x), Some(m)) => Some(x.saturating_mul(m)),
                _ => None,
            };
            Span {
                min_len: sub.min_len.saturating_mul(rep.min),
                max_len: times(sub.max_len),
                word_chars: times(sub.word_chars),
                must_sep: rep.min >= 1 && sub.must_sep,
                first_sep: sub.first_sep,
                last_sep: sub.last_sep,
                joins: sub.joins,
                part_break: sub.part_break && rep.max != Some(0),
            }
        }
        HirKind::Capture(capture) => span(&capture.sub),
        HirKind::Concat(subs) => subs.iter().fold(Span::empty(), |acc, s| acc.then(span(s))),
        HirKind::Alternation(subs) => {
            let mut it = subs.iter().map(span);
            let first = it.next().unwrap_or_else(Span::empty);
            it.fold(first, Span::or)
        }
    }
}

/// True when `class` holds `c`.
fn class_has(class: &Class, c: char) -> bool {
    match class {
        Class::Unicode(u) => u.ranges().iter().any(|r| r.start() <= c && c <= r.end()),
        Class::Bytes(b) => u8::try_from(c).is_ok_and(|c| b.ranges().iter().any(|r| r.start() <= c && c <= r.end())),
    }
}

/// True when `hir` can match `(` or `[` (a paired reading can then join two
/// words at one position).
fn may_match_bracket(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Literal(_) => literal(hir).is_some_and(|t| t.contains(['(', '['])),
        HirKind::Class(Class::Unicode(c)) => c.ranges().iter().any(|r| ['(', '['].iter().any(|b| r.start() <= *b && *b <= r.end())),
        HirKind::Class(Class::Bytes(c)) => c.ranges().iter().any(|r| b"([".iter().any(|b| r.start() <= *b && *b <= r.end())),
        HirKind::Repetition(rep) => may_match_bracket(&rep.sub),
        HirKind::Capture(capture) => may_match_bracket(&capture.sub),
        HirKind::Concat(subs) | HirKind::Alternation(subs) => subs.iter().any(may_match_bracket),
        HirKind::Empty | HirKind::Look(_) => false,
    }
}

/// One element of a chain.
#[derive(Clone, Debug)]
enum Elem {
    /// A word spelled out by a literal, whole (quote or transparent chars
    /// inside it: not merged with letter pieces around it).
    Word(String),
    /// Letters, or a class (or repetition) of chars that start words only:
    /// inside one word, merged with the pieces next to it.
    Piece(Hir),
    Gap(Span),
    Start,
    End,
}

/// A class, or a repetition of one, whose chars all start words.
fn is_piece(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Class(class) => class_kinds(class).2,
        HirKind::Repetition(rep) => is_piece(&rep.sub),
        HirKind::Capture(capture) => is_piece(&capture.sub),
        HirKind::Literal(_) => literal(hir).is_some_and(|t| !t.is_empty() && t.chars().all(starts_word)),
        _ => false,
    }
}

fn product(a: Vec<Vec<Elem>>, b: &[Vec<Elem>]) -> Vec<Vec<Elem>> {
    let mut out = Vec::with_capacity(a.len() * b.len());
    for x in &a {
        for y in b {
            let mut z = x.clone();
            z.extend(y.iter().cloned());
            out.push(z);
        }
    }
    out
}

/// The alternatives of `hir`, each a chain of elements.
fn chains(hir: &Hir) -> Vec<Vec<Elem>> {
    match hir.kind() {
        HirKind::Empty => vec![Vec::new()],
        HirKind::Look(Look::Start) => vec![vec![Elem::Start]],
        HirKind::Look(Look::End) => vec![vec![Elem::End]],
        HirKind::Look(_) => vec![Vec::new()],
        HirKind::Literal(_) => vec![literal_elems(literal(hir).unwrap_or_default())],
        HirKind::Class(_) => vec![vec![if is_piece(hir) { Elem::Piece(hir.clone()) } else { Elem::Gap(span(hir)) }]],
        HirKind::Capture(capture) => chains(&capture.sub),
        HirKind::Repetition(rep) => {
            if is_piece(hir) {
                return vec![vec![Elem::Piece(hir.clone())]];
            }
            if rep.min == 0 {
                return vec![vec![Elem::Gap(span(hir))]];
            }
            let one = chains(&rep.sub);
            if rep.max == Some(1) {
                return one;
            }
            // one copy holds the words; the further ones widen the gap after it
            let rest = Hir::repetition(Repetition { min: 0, max: rep.max.map(|m| m - 1), greedy: rep.greedy, sub: rep.sub.clone() });
            product(one, &[vec![Elem::Gap(span(&rest))]])
        }
        HirKind::Concat(subs) => {
            // adjacent literals as one text (a word may run across them)
            let mut merged: Vec<Hir> = Vec::with_capacity(subs.len());
            let mut text = String::new();
            for sub in subs {
                if let Some(t) = literal(sub) {
                    text.push_str(t);
                    continue;
                }
                if !text.is_empty() {
                    merged.push(Hir::literal(std::mem::take(&mut text).into_bytes()));
                }
                merged.push(sub.clone());
            }
            if !text.is_empty() {
                merged.push(Hir::literal(text.into_bytes()));
            }
            let mut out = vec![Vec::new()];
            for sub in &merged {
                let alts = chains(sub);
                out = if out.len() * alts.len() > MAX_ALTERNATIVES {
                    // too many to expand: this part is only the text it spans
                    product(out, &[vec![Elem::Gap(span(sub))]])
                } else {
                    product(out, &alts)
                };
            }
            out
        }
        HirKind::Alternation(subs) => {
            let mut out = Vec::new();
            for sub in subs {
                out.extend(chains(sub));
                if out.len() > MAX_ALTERNATIVES {
                    return vec![vec![Elem::Gap(span(hir))]];
                }
            }
            out
        }
    }
}

/// A literal's elements: its separators as gaps, its words as pieces (plain
/// letters) or whole words (quotes or transparent chars inside, read by the
/// scanner itself: a quote run can split them).
fn literal_elems(text: &str) -> Vec<Elem> {
    let mut out = Vec::new();
    let mut run = String::new();
    let mut seps = String::new();
    let flush_run = |run: &mut String, out: &mut Vec<Elem>| {
        if run.is_empty() {
            return;
        }
        if run.chars().all(starts_word) {
            out.push(Elem::Piece(Hir::literal(run.to_lowercase().into_bytes())));
        } else {
            let mut words: Vec<(String, usize, bool)> = Vec::new();
            crate::tokenizer::html_tokenizer::scan_with(run, false, |w, s| {
                words.push((w.chars().filter(|c| !is_quote(*c)).collect(), s.position, s.byte_start == 0 && s.byte_end == run.len()));
            });
            // a run of only quotes / transparent chars: no word, the text it spans
            if words.is_empty() {
                out.push(Elem::Gap(span(&Hir::literal(run.as_bytes().to_vec()))));
            }
            let mut last: Option<usize> = None;
            for (w, position, _) in words {
                if let Some(p) = last {
                    // the quote run between: no start inside, maybe the same position
                    if position > p {
                        out.push(Elem::Gap(Span {
                            min_len: 1,
                            max_len: None,
                            word_chars: Some(0),
                            must_sep: false,
                            first_sep: false,
                            last_sep: false,
                            joins: false,
                            part_break: false,
                        }));
                    } else {
                        continue;
                    }
                }
                last = Some(position);
                out.push(Elem::Word(w));
            }
        }
        run.clear();
    };
    for c in text.chars() {
        if is_sep(c) {
            flush_run(&mut run, &mut out);
            seps.push(c);
        } else {
            if !seps.is_empty() {
                out.push(Elem::Gap(span(&Hir::literal(std::mem::take(&mut seps).into_bytes()))));
            }
            run.push(c);
        }
    }
    flush_run(&mut run, &mut out);
    if !seps.is_empty() {
        out.push(Elem::Gap(span(&Hir::literal(seps.into_bytes()))));
    }
    out
}

/// Adjacent pieces as one word; a piece next to a whole word stays text
/// (the scanner's own reading of the whole word decides there).
#[derive(Debug)]
enum Item {
    Atom { text: Option<String>, pattern: Hir },
    Gap(Span),
    Start,
    End,
}

fn merge_pieces(chain: Vec<Elem>) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::new();
    let mut pieces: Vec<Hir> = Vec::new();
    let flush = |pieces: &mut Vec<Hir>, out: &mut Vec<Item>| {
        if pieces.is_empty() {
            return;
        }
        let text: Option<String> = pieces.iter().map(|p| literal(p).map(str::to_string)).collect();
        let pattern = Hir::concat(std::mem::take(pieces));
        // letters that may be absent are no word the line must hold: only
        // the text they span
        let spanned = span(&pattern);
        if spanned.can_be_empty() {
            out.push(Item::Gap(spanned));
            return;
        }
        out.push(Item::Atom { text, pattern });
    };
    for (i, e) in chain.iter().enumerate() {
        match e {
            Elem::Piece(h) => {
                let glued_to_word = |j: Option<&Elem>| matches!(j, Some(Elem::Word(_)));
                if glued_to_word(i.checked_sub(1).and_then(|j| chain.get(j))) || glued_to_word(chain.get(i + 1)) {
                    flush(&mut pieces, &mut out);
                    out.push(Item::Gap(span(h)));
                } else {
                    pieces.push(h.clone());
                }
            }
            Elem::Word(w) => {
                flush(&mut pieces, &mut out);
                let text = w.to_lowercase();
                out.push(Item::Atom { pattern: Hir::literal(text.clone().into_bytes()), text: Some(text) });
            }
            Elem::Gap(s) => {
                flush(&mut pieces, &mut out);
                out.push(Item::Gap(*s));
            }
            Elem::Start => {
                flush(&mut pieces, &mut out);
                out.push(Item::Start);
            }
            Elem::End => {
                flush(&mut pieces, &mut out);
                out.push(Item::End);
            }
        }
    }
    flush(&mut pieces, &mut out);
    out
}

/// A chain's atoms and their bounds.
fn shape_of(items: Vec<Item>, pairs: bool) -> Shape {
    let mut shape = Shape {
        atoms: Vec::new(),
        gaps: Vec::new(),
        start_max: None,
        end_slack: None,
        gap_breaks: Vec::new(),
        start_break: false,
    };
    // the text since the last atom (or the chain's start)
    let mut acc = Span::empty();
    // before the first atom: a `^` with only `acc` since
    let mut anchored = false;
    // after the last atom: a `$` seen, with the text between
    let mut ended: Option<Span> = None;
    let bounded_after = |acc: &Span, edge: bool| {
        if acc.always_empty() {
            edge
        } else if acc.can_be_empty() {
            edge && acc.first_sep
        } else {
            acc.first_sep
        }
    };
    let bounded_before = |acc: &Span, edge: bool| {
        if acc.always_empty() {
            edge
        } else if acc.can_be_empty() {
            edge && acc.last_sep
        } else {
            acc.last_sep
        }
    };
    for item in items {
        match item {
            Item::Gap(s) => {
                if ended.is_none() {
                    acc = acc.then(s);
                }
            }
            Item::Start => {
                // `^` holds only at the text's start: nothing matched before it
                if shape.atoms.is_empty() {
                    anchored = true;
                    acc = Span::empty();
                }
            }
            Item::End => {
                if !shape.atoms.is_empty() && ended.is_none() {
                    ended = Some(acc);
                }
            }
            Item::Atom { text, pattern } => {
                if ended.is_some() {
                    // a word after `$`: never matches; drop the end bound
                    ended = None;
                }
                let start = bounded_before(&acc, shape.atoms.is_empty() && anchored);
                if let Some(prev) = shape.atoms.last_mut() {
                    prev.end = bounded_after(&acc, false);
                    let lo = u32::from(!pairs && acc.must_sep);
                    shape.gaps.push((lo, acc.max_starts().map(|m| m + 1)));
                    shape.gap_breaks.push(acc.part_break);
                } else if anchored {
                    shape.start_max = acc.max_starts().map(|m| m + EDGE_MARKER_WORDS);
                    shape.start_break = acc.part_break;
                }
                shape.atoms.push(Atom { text, pattern, start, end: false });
                acc = Span::empty();
            }
        }
    }
    if let Some(last) = shape.atoms.last_mut() {
        if let Some(tail) = ended {
            last.end = bounded_after(&tail, true);
            shape.end_slack = tail.max_starts().map(|m| m + EDGE_MARKER_WORDS);
        } else {
            last.end = false;
        }
    }
    shape
}

/// `shape` without the atoms `keep` leaves out (they named too much to
/// narrow): the gaps around a dropped atom add up, and an edge bound moves
/// past it. None when no atom is left (the shape bounds nothing).
pub fn without(shape: &Shape, keep: &[bool]) -> Option<Shape> {
    let add = |a: Gap, b: Gap| -> Gap { (a.0 + b.0, a.1.zip(b.1).map(|(x, y)| x + y)) };
    let mut out = Shape {
        atoms: Vec::new(),
        gaps: Vec::new(),
        start_max: shape.start_max,
        end_slack: shape.end_slack,
        gap_breaks: Vec::new(),
        start_break: shape.start_break,
    };
    // from the last kept atom (or the line's start) to here, and whether a part break can be in it
    let mut pending: Option<(Gap, bool)> = None;
    for (i, atom) in shape.atoms.iter().enumerate() {
        if i > 0 {
            let g = (shape.gaps[i - 1], shape.gap_breaks.get(i - 1).copied().unwrap_or(false));
            pending = Some(pending.map_or(g, |p| (add(p.0, g.0), p.1 || g.1)));
        }
        if keep[i] {
            if out.atoms.is_empty() {
                // dropped atoms before it: the start bound moves by their gaps
                if let Some((p, crosses)) = pending {
                    out.start_max = out.start_max.zip(p.1).map(|(m, h)| m + h);
                    out.start_break |= crosses;
                }
            } else {
                let (gap, crosses) = pending.expect("a gap after an atom");
                out.gaps.push(gap);
                out.gap_breaks.push(crosses);
            }
            out.atoms.push(atom.clone());
            pending = Some(((0, Some(0)), false));
        }
    }
    if out.atoms.is_empty() {
        return None;
    }
    // dropped atoms after the last kept one: the end bound moves by their gaps
    let last_kept = keep.iter().rposition(|k| *k).expect("one kept");
    if last_kept + 1 < shape.atoms.len() {
        let mut tail: Gap = (0, Some(0));
        for g in &shape.gaps[last_kept..] {
            tail = add(tail, *g);
        }
        out.end_slack = out.end_slack.zip(tail.1).map(|(s, h)| s + h);
    }
    Some(out)
}

/// The positions a part break moves the next part's words on.
const PART_JUMP: u32 = crate::LINE_PART_GAP as u32;

/// The first atom's `positions` that `^` allows.
fn first_places(shape: &Shape, positions: &[u32]) -> Vec<u32> {
    let Some(most) = shape.start_max else {
        return positions.to_vec();
    };
    let allowed = |p: &u32| *p <= most || (shape.start_break && *p >= PART_JUMP);
    positions.iter().copied().filter(allowed).collect()
}

/// The `positions` of atom `i + 1` that one of `from`, places of atom `i`, reaches over the gap
/// between them.
fn next_places(shape: &Shape, i: usize, from: &[u32], positions: &[u32]) -> Vec<u32> {
    let Some(&first) = from.first() else {
        return Vec::new();
    };
    let (lo, hi) = shape.gaps[i];
    let breaks = shape.gap_breaks[i];
    let mut next = Vec::new();
    let mut j = 0;
    for &p in positions {
        // some q in `from` with lo <= p - q <= hi
        let min_q = hi.map_or(0, |h| p.saturating_sub(h));
        while j < from.len() && from[j] < min_q {
            j += 1;
        }
        // the smallest such q is the best: the farthest from p
        let in_part = j < from.len() && from[j].saturating_add(lo) <= p;
        // or a part break between them, or several: the farthest of all
        if in_part || (breaks && first.saturating_add(PART_JUMP + lo) <= p) {
            next.push(p);
        }
    }
    next
}

/// The positions check of one shape: `positions[i]` = the sorted positions
/// of `atoms[i]`'s terms in the line; `line_last` = the line's last content
/// word's position + 1 (0: none, or unknown).
pub fn positions_fit(shape: &Shape, positions: &[Vec<u32>], line_last: u64) -> bool {
    let mut cur = first_places(shape, &positions[0]);
    for i in 0..shape.gaps.len() {
        cur = next_places(shape, i, &cur, &positions[i + 1]);
    }
    cur.last().is_some_and(|&last| end_fits(shape, last, line_last))
}

/// Whether `$` allows the last atom's place `last` in a line of `line_last` ([`positions_fit`]).
fn end_fits(shape: &Shape, last: u32, line_last: u64) -> bool {
    match shape.end_slack {
        Some(slack) if line_last > 0 => u64::from(last) + u64::from(slack) + 1 >= line_last,
        _ => true,
    }
}

/// The lines where one [`Shape`]'s atoms sit as it bounds them: each atom's
/// terms (index term bytes) read with positions, the docs holding every atom
/// intersected (rarest first), then their positions checked
/// ([`positions_fit`]). `line_last`: the per-line fast field `$` reads.
#[derive(Clone, Debug)]
pub struct ShapeQuery {
    pub field: tantivy::schema::Field,
    pub line_last: Option<String>,
    pub shape: Shape,
    /// Each atom's terms.
    pub terms: Vec<Terms>,
    /// Only these docs are asked for (the search's scope): the lists are read there alone.
    pub scope: Option<tantivy::query::TermScope>,
    /// Once cancelled a scorer ends where it is. Who reads one asks the token when it ends: that
    /// is then not the end of the hits.
    pub cancel: Option<CancelToken>,
}

/// Index terms (their bytes), each with its info in every segment that has it, as the walk that found
/// them read it: they are not looked up again. Shared by the conditions that name the same ones.
pub type Terms = std::sync::Arc<std::collections::BTreeMap<Vec<u8>, SegmentInfos>>;

/// A term's info in each segment that has it.
pub type SegmentInfos = Vec<(tantivy::index::SegmentId, TermInfo)>;

/// Those of `terms` that `searcher`'s segments have, looked up in their dictionaries.
#[doc(hidden)]
pub fn look_up(
    searcher: &tantivy::Searcher,
    field: tantivy::schema::Field,
    terms: impl IntoIterator<Item = Vec<u8>>,
) -> tantivy::Result<std::collections::BTreeMap<Vec<u8>, SegmentInfos>> {
    let mut segments = Vec::new();
    for segment in searcher.segment_readers() {
        segments.push((segment.segment_id(), segment.inverted_index(field)?));
    }
    let mut found = std::collections::BTreeMap::new();
    let mut looked_up = 0;
    for term in terms {
        let mut infos = Vec::new();
        for (id, inverted) in &segments {
            looked_up += 1;
            infos.extend(inverted.terms().get(&term)?.map(|info| (*id, info)));
        }
        if !infos.is_empty() {
            found.insert(term, infos);
        }
    }
    LOOKED_UP.fetch_add(looked_up, Ordering::Relaxed);
    Ok(found)
}

static LOOKED_UP: AtomicU64 = AtomicU64::new(0);

/// The dictionary lookups of line regexes' terms so far in this process ([`look_up`]), for tests and
/// timing.
#[doc(hidden)]
pub fn terms_looked_up() -> u64 {
    LOOKED_UP.load(Ordering::Relaxed)
}

/// The infos of `terms` in `segment`.
pub(crate) fn infos_in(terms: &Terms, segment: &tantivy::SegmentReader) -> Vec<TermInfo> {
    let id = segment.segment_id();
    terms.values().flatten().filter(|(own, _)| *own == id).map(|(_, info)| info.clone()).collect()
}

impl tantivy::query::Query for ShapeQuery {
    fn weight(&self, _: tantivy::query::EnableScoring<'_>) -> tantivy::Result<Box<dyn tantivy::query::Weight>> {
        Ok(Box::new(ShapeWeight { query: self.clone(), lists: Default::default(), first: Default::default() }))
    }
}

struct ShapeWeight {
    query: ShapeQuery,
    /// Those of [`ShapeQuery::own_terms`], shared by a segment's scorers (one per doc range).
    lists: tantivy::query::SharedTermLists,
    /// Each segment's first hit (TERMINATED: none), once a scorer found it: the segment's other
    /// scorers (one per doc range and per group of books) start there and do not look for it again.
    first: std::sync::Mutex<std::collections::HashMap<tantivy::index::SegmentId, tantivy::DocId>>,
}

impl ShapeQuery {
    /// The atoms whose terms no atom before them has: atoms of the same terms read the same lists.
    fn own_terms(&self) -> Vec<usize> {
        (0..self.terms.len()).filter(|&i| self.first_with(i) == i).collect()
    }

    /// The first atom with the terms of atom `i`.
    fn first_with(&self, i: usize) -> usize {
        let same = |terms: &Terms| std::sync::Arc::ptr_eq(terms, &self.terms[i]);
        self.terms.iter().position(same).unwrap_or(i)
    }

    /// The posting lists of the atoms of [`own_terms`](Self::own_terms) in one segment. None: an
    /// atom has no term there. Of a broad atom only what [`BroadScorer`] reads.
    fn open_lists(&self, reader: &tantivy::SegmentReader) -> tantivy::Result<Option<Vec<TermLists>>> {
        let inverted = reader.inverted_index(self.field)?;
        let docs = tantivy::query::TermScope::docs_of(self.scope.as_ref(), reader)?;
        let own = self.own_terms();
        let mut words = Vec::with_capacity(own.len());
        for terms in own.into_iter().map(|i| &self.terms[i]) {
            let infos = infos_in(terms, reader);
            if infos.is_empty() {
                return Ok(None);
            }
            words.push(infos);
        }
        let postings = |infos: &[TermInfo]| infos.iter().map(|info| u64::from(info.doc_freq)).sum::<u64>();
        let rarest = words.iter().map(|infos| postings(infos)).min().unwrap_or(0);
        let mut atoms = Vec::with_capacity(words.len());
        for infos in &words {
            let own = postings(infos);
            let is_broad = own > rarest
                && own >= rarest.saturating_mul(BROAD_FROM.load(Ordering::Relaxed))
                && infos.len() > LISTS_FROM.load(Ordering::Relaxed);
            atoms.push(if is_broad {
                TermLists::open_places(&inverted, infos, reader.max_doc(), docs.clone())?
            } else {
                let option = tantivy::schema::IndexRecordOption::WithFreqsAndPositions;
                TermLists::open_within(&inverted, infos, option, reader.max_doc(), docs.clone())?
            });
        }
        Ok(Some(atoms))
    }
}

/// An atom of so many times the docs of the rarest one, in more than [`FEW_LISTS`] lists, is not
/// intersected with the others: its positions are read in the lines they leave ([`BroadScorer`]).
const BROAD: u64 = 16;
/// Lists so few are read as they come, however many docs they have.
const FEW_LISTS: usize = 64;

static BROAD_FROM: AtomicU64 = AtomicU64::new(BROAD);
static LISTS_FROM: AtomicUsize = AtomicUsize::new(FEW_LISTS);

/// Tests only (process-wide): lower [`BROAD`] and [`FEW_LISTS`], so that a small library has broad
/// atoms. No candidate depends on them.
#[doc(hidden)]
pub fn set_broad_bounds_for_tests(times: u64, lists: usize) {
    BROAD_FROM.store(times, Ordering::Relaxed);
    LISTS_FROM.store(lists, Ordering::Relaxed);
}

impl tantivy::query::Weight for ShapeWeight {
    fn scorer(&self, reader: &tantivy::SegmentReader, _boost: tantivy::Score) -> tantivy::Result<Box<dyn tantivy::query::Scorer>> {
        let query = &self.query;
        let known = || self.first.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        let first = known().get(&reader.segment_id()).copied();
        if first == Some(tantivy::TERMINATED) {
            return Ok(Box::new(tantivy::query::EmptyScorer));
        }
        let Some(lists) = self.lists.get_or_open(reader.segment_id(), || query.open_lists(reader))? else {
            return Ok(Box::new(tantivy::query::EmptyScorer));
        };
        let own = query.own_terms();
        // each atom's lists
        let of: Vec<usize> = (0..query.terms.len())
            .map(|i| own.iter().position(|&o| o == query.first_with(i)).expect("the first atom with these terms has the lists"))
            .collect();
        let line_last = match &query.line_last {
            Some(name) if query.shape.end_slack.is_some() => reader.fast_fields().u64(name).ok(),
            _ => None,
        };
        let broad: Vec<bool> = lists.iter().map(|lists| lists.is_places_alone()).collect();
        let cancel = &query.cancel;
        let keep_first = |doc: tantivy::DocId| {
            // (a cancelled scorer's end says nothing)
            if first.is_none() && !cancel.as_ref().is_some_and(CancelToken::is_cancelled) {
                known().insert(reader.segment_id(), doc);
            }
        };
        if !broad.contains(&true) {
            let scorer = ShapeScorer::new(query.shape.clone(), &of, &lists, line_last, false, first, cancel.clone());
            keep_first(scorer.doc());
            return Ok(Box::new(scorer));
        }
        let keep: Vec<bool> = of.iter().map(|&own| !broad[own]).collect();
        let shape = without(&query.shape, &keep).expect("the rarest atom is kept");
        let kept: Vec<usize> = of.iter().copied().filter(|&own| !broad[own]).collect();
        let narrow = ShapeScorer::new(shape, &kept, &lists, line_last.clone(), true, first, cancel.clone());
        let scorer = BroadScorer::new(narrow, query.shape.clone(), &of, &broad, &lists, line_last, first);
        keep_first(scorer.doc());
        Ok(Box::new(scorer))
    }

    fn explain(&self, _reader: &tantivy::SegmentReader, _doc: tantivy::DocId) -> tantivy::Result<tantivy::query::Explanation> {
        Ok(tantivy::query::Explanation::new("ShapeQuery", 1.0))
    }
}

type LineLast = Option<tantivy::columnar::Column<u64>>;

/// The position after the last content word of the line `doc` (0: none, or unknown).
fn last_of(column: &LineLast, doc: tantivy::DocId) -> u64 {
    column.as_ref().map_or(0, |column| match column.index {
        // a column every line holds: its value by doc, no row lookup
        tantivy::columnar::ColumnIndex::Full => column.values.get_val(doc),
        _ => column.first(doc).unwrap_or(0),
    })
}

struct ShapeScorer {
    /// One for all atoms of the same terms.
    unions: Vec<DocUnion>,
    /// Each atom's union.
    of: Vec<usize>,
    lead: Vec<usize>,
    shape: Shape,
    line_last: LineLast,
    /// Each union's in the doc looked at, where `read` says so.
    positions: Vec<Vec<u32>>,
    read: Vec<bool>,
    doc: tantivy::DocId,
    /// Positions are still read: off once the check is seen to keep nearly
    /// every line holding the atoms ([`CHECK_SAMPLE`], [`CHECK_KEEPS`]):
    /// there it saves the host few texts and costs more than it saves, so
    /// the rest of the segment's lines are named as the word clauses name
    /// them (never more than without positions).
    checking: bool,
    /// ... but not here: who reads the scorer needs the positions of each line.
    always: bool,
    /// Lines holding every atom the check decided, and those it kept.
    seen: u32,
    kept: u32,
    /// See [`ShapeQuery::cancel`]; asked at every [`CANCEL_LOOKS`]-th line looked at.
    cancel: Option<CancelToken>,
    looks: u32,
}

const CANCEL_LOOKS: u32 = 1024;

/// Lines decided before the check may be turned off.
const CHECK_SAMPLE: u32 = 1024;
/// The share of lines kept (in sixteenths) at which it is turned off: a
/// line the check drops saves the host a text and a regex run, ~10x the
/// check's cost per line (typespeed runs), so it pays while it drops more
/// than ~1 line in 16.
const CHECK_KEEPS: u32 = 15;

impl ShapeScorer {
    /// `of`: each atom's lists among `lists`. `always`: see the field. `first`: a line that fits and
    /// has no hit of the search before it, where the scorer starts (None: its first one is looked for).
    fn new(
        shape: Shape,
        of: &[usize],
        lists: &[std::sync::Arc<TermLists>],
        line_last: LineLast,
        always: bool,
        first: Option<tantivy::DocId>,
        cancel: Option<CancelToken>,
    ) -> ShapeScorer {
        let mut own: Vec<usize> = Vec::new();
        let of = of.iter().map(|lists| {
            own.iter().position(|o| o == lists).unwrap_or_else(|| {
                own.push(*lists);
                own.len() - 1
            })
        });
        let of: Vec<usize> = of.collect();
        let unions: Vec<DocUnion> = own.iter().map(|&at| DocUnion::new(lists[at].clone())).collect();
        // the rarest atom leads the intersection
        let mut lead: Vec<usize> = (0..unions.len()).collect();
        lead.sort_by_key(|&i| unions[i].docs());
        let mut scorer = ShapeScorer {
            positions: vec![Vec::new(); unions.len()],
            read: vec![false; unions.len()],
            unions,
            of,
            lead,
            shape,
            line_last,
            doc: 0,
            checking: true,
            always,
            seen: 0,
            kept: 0,
            cancel,
            looks: 0,
        };
        scorer.doc = first.unwrap_or_else(|| {
            let first = scorer.unions[scorer.lead[0]].doc();
            scorer.settle(first)
        });
        scorer
    }

    /// Reads the positions of `union` in the doc looked at, once.
    fn read_positions(&mut self, union: usize) {
        if !self.read[union] {
            self.read[union] = true;
            self.positions[union].clear();
            self.unions[union].positions(&mut self.positions[union]);
        }
    }

    /// The first doc at or after `target` where every atom is and the
    /// positions fit (TERMINATED: none, or the search is cancelled).
    fn settle(&mut self, mut target: tantivy::DocId) -> tantivy::DocId {
        let last_union = *self.of.last().expect("one atom at least");
        loop {
            if target == tantivy::TERMINATED {
                return target;
            }
            self.looks = self.looks.wrapping_add(1);
            if self.looks % CANCEL_LOOKS == 0 && self.is_cancelled() {
                return tantivy::TERMINATED;
            }
            // leapfrog: every union on one doc; `$` is checked as soon as the
            // last atom is there (its positions against `line_last`), before
            // the unions after it in the order move: a line ruled out there
            // costs no other atom's seek or positions
            self.read.fill(false);
            let mut agreed = true;
            let mut last = 0;
            for k in 0..self.lead.len() {
                let i = self.lead[k];
                let u = &mut self.unions[i];
                let d = if u.doc() < target { u.seek(target) } else { u.doc() };
                if d != target {
                    target = d;
                    agreed = false;
                    break;
                }
                if i != last_union || !self.checking {
                    continue;
                }
                let Some(slack) = self.shape.end_slack else { continue };
                last = last_of(&self.line_last, target);
                if last > 0 {
                    self.read_positions(i);
                    if self.positions[i].last().is_none_or(|p| u64::from(*p) + u64::from(slack) + 1 < last) {
                        self.seen += 1;
                        agreed = false;
                        // this doc is out: on from the next
                        target += 1;
                        break;
                    }
                }
            }
            if !agreed {
                continue;
            }
            if !self.checking {
                return target;
            }
            self.seen += 1;
            if self.chain_fits(last) {
                self.kept += 1;
                if !self.always && self.seen >= CHECK_SAMPLE && self.kept * 16 >= self.seen * CHECK_KEEPS {
                    self.checking = false;
                }
                return target;
            }
            let u = &mut self.unions[self.lead[0]];
            target = u.advance();
        }
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.as_ref().is_some_and(CancelToken::is_cancelled)
    }

    /// [`positions_fit`] reading each atom's positions only when the chain
    /// gets to it: a line ruled out at an early atom reads no later one's.
    fn chain_fits(&mut self, line_last: u64) -> bool {
        self.read_positions(self.of[0]);
        let mut cur = first_places(&self.shape, &self.positions[self.of[0]]);
        for i in 0..self.shape.gaps.len() {
            if cur.is_empty() {
                return false;
            }
            let next = self.of[i + 1];
            self.read_positions(next);
            cur = next_places(&self.shape, i, &cur, &self.positions[next]);
        }
        cur.last().is_some_and(|&last| end_fits(&self.shape, last, line_last))
    }
}

impl DocSet for ShapeScorer {
    fn advance(&mut self) -> tantivy::DocId {
        if self.doc == tantivy::TERMINATED {
            return self.doc;
        }
        let lead = &mut self.unions[self.lead[0]];
        // (a scorer that started at a known line: the unions are still before it)
        let next = if lead.doc() < self.doc { lead.seek(self.doc + 1) } else { lead.advance() };
        self.doc = self.settle(next);
        self.doc
    }

    fn seek(&mut self, target: tantivy::DocId) -> tantivy::DocId {
        if self.doc >= target {
            return self.doc;
        }
        self.doc = self.settle(target);
        self.doc
    }

    fn doc(&self) -> tantivy::DocId {
        self.doc
    }

    fn size_hint(&self) -> u32 {
        self.unions[self.lead[0]].docs()
    }
}

impl tantivy::query::Scorer for ShapeScorer {
    fn score(&mut self) -> tantivy::Score {
        1.0
    }
}

/// Lines given to the broad atoms at a time, at first: the first hits come soon.
const FIRST_BATCH: usize = 128;
/// ... and at most, however many lists they have: a batch passes over every list once.
const MOST_BATCH: usize = 16 * 1024;

/// The lines of a shape some of whose atoms are in thousands of lists with postings in most lines
/// (an open word: `[א-ת]*`). The other atoms, the rarest first, choose the lines, their distances
/// checked too; the broad atoms' positions are read in these alone, a batch at a time.
struct BroadScorer {
    narrow: ShapeScorer,
    /// With every atom.
    shape: Shape,
    /// Where each atom's positions are: in `narrow` or in `broad`.
    of: Vec<Source>,
    broad: Vec<PositionsOf>,
    line_last: LineLast,
    batch: usize,
    most: usize,
    /// The hits of the last batch, and the one it is on.
    found: Vec<tantivy::DocId>,
    at: usize,
}

#[derive(Clone, Copy)]
enum Source {
    Narrow(usize),
    Broad(usize),
}

impl BroadScorer {
    /// `of`: each atom's lists among `lists`; `broad`: which of those are. `first`: the first hit, where
    /// `narrow` stands too (None: it is looked for).
    fn new(
        narrow: ShapeScorer,
        shape: Shape,
        of: &[usize],
        broad: &[bool],
        lists: &[std::sync::Arc<TermLists>],
        line_last: LineLast,
        first: Option<tantivy::DocId>,
    ) -> BroadScorer {
        let mut narrow_of = narrow.of.iter();
        let source = |&own: &usize| match broad[own] {
            true => Source::Broad(broad[..own].iter().filter(|&&is_broad| is_broad).count()),
            false => Source::Narrow(*narrow_of.next().expect("every atom that is not broad")),
        };
        let of = of.iter().map(source).collect();
        let broad: Vec<_> = lists.iter().zip(broad).filter(|(_, &is_broad)| is_broad).map(|(lists, _)| lists).collect();
        let passed = broad.iter().map(|lists| lists.long_lists()).max().unwrap_or(0);
        let mut scorer = BroadScorer {
            narrow,
            shape,
            of,
            broad: broad.into_iter().map(|lists| PositionsOf::new(lists.clone())).collect(),
            line_last,
            batch: FIRST_BATCH,
            most: passed.clamp(FIRST_BATCH, MOST_BATCH),
            found: first.into_iter().collect(),
            at: 0,
        };
        if first.is_none() {
            scorer.find();
        }
        scorer
    }

    /// Reads batches until one has a hit, or there is no line left, or the search is cancelled.
    fn find(&mut self) {
        // (a first hit that was known: `narrow` still stands on it)
        if let Some(&last) = self.found.last().filter(|&&last| self.narrow.doc() <= last) {
            self.narrow.seek(last + 1);
        }
        self.at = 0;
        self.found.clear();
        let mut docs = Vec::new();
        // the narrow atoms' positions in `docs`, one after the other, and where each ends
        let (mut places, mut ends) = (Vec::new(), Vec::new());
        let mut positions: Vec<Vec<u32>> = vec![Vec::new(); self.shape.atoms.len()];
        while self.found.is_empty() && self.narrow.doc() != tantivy::TERMINATED && !self.narrow.is_cancelled() {
            docs.clear();
            places.clear();
            ends.clear();
            while docs.len() < self.batch && self.narrow.doc() != tantivy::TERMINATED {
                docs.push(self.narrow.doc());
                for union in &self.narrow.positions {
                    places.extend_from_slice(union);
                    ends.push(places.len());
                }
                self.narrow.advance();
            }
            self.batch = (self.batch * 2).min(self.most);
            self.broad.iter_mut().for_each(|broad| broad.read(&docs));
            let unions = self.narrow.positions.len();
            let mut broad: Vec<Vec<u32>> = vec![Vec::new(); self.broad.len()];
            for (n, &doc) in docs.iter().enumerate() {
                for (reader, positions) in self.broad.iter_mut().zip(&mut broad) {
                    reader.positions(doc, positions);
                }
                if broad.iter().any(Vec::is_empty) {
                    continue;
                }
                for (source, positions) in self.of.iter().zip(&mut positions) {
                    positions.clear();
                    positions.extend_from_slice(match *source {
                        Source::Broad(at) => &broad[at],
                        Source::Narrow(union) => {
                            let at = n * unions + union;
                            let start = if at == 0 { 0 } else { ends[at - 1] };
                            &places[start..ends[at]]
                        }
                    });
                }
                if positions_fit(&self.shape, &positions, last_of(&self.line_last, doc)) {
                    self.found.push(doc);
                }
            }
        }
    }
}

impl DocSet for BroadScorer {
    fn advance(&mut self) -> tantivy::DocId {
        self.at += 1;
        if self.at >= self.found.len() {
            self.find();
        }
        self.doc()
    }

    fn seek(&mut self, target: tantivy::DocId) -> tantivy::DocId {
        self.at += self.found[self.at.min(self.found.len())..].partition_point(|&doc| doc < target);
        if self.at >= self.found.len() {
            self.narrow.seek(target);
            self.find();
        }
        self.doc()
    }

    fn doc(&self) -> tantivy::DocId {
        self.found.get(self.at).copied().unwrap_or(tantivy::TERMINATED)
    }

    fn size_hint(&self) -> u32 {
        self.narrow.size_hint()
    }
}

impl tantivy::query::Scorer for BroadScorer {
    fn score(&mut self) -> tantivy::Score {
        1.0
    }
}
