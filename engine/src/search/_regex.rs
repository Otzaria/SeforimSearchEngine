//! User regex queries `/.../`: Otzaria's `user_regex.rs` (its `parse`,
//! `fold_pattern` and the `Word` / `Sequence` kinds), as FST walks.
//!
//! - Detection (Otzaria's Dart `UserRegexQuery._isWrapped`): the trimmed
//!   query is longer than 2 chars, starts and ends with `/`, and has no inner
//!   slash next to a space (`/a/ /b/` is two words, not a regex).
//! - The inner pattern is folded the way the index folds text: Hebrew marks
//!   (U+0591..U+05C7) dropped, maqaf / paseq a space, geresh and typographic
//!   single quotes `'`, gershayim and typographic double quotes `"`. At most
//!   [`MAX_PATTERN_CHARS`] chars, a safety bound only (a host's own limit,
//!   e.g. Otzaria's 300, is the host's check).
//! - Parsed case-insensitively in the Rust `regex` dialect (classes, `\w`,
//!   `{m,n}`, alternation, Unicode classes; no lookaround, no
//!   backreferences). Word boundaries, empty items and whitespace at the
//!   edges are dropped; a term pattern is whole-term (implicitly `\A...\z`).
//!   An edge `^` / `$` (Otzaria 7.0.0) anchors the LINE: the pattern becomes
//!   a line pattern, `^` also holding past leading numbering such as `(x) `
//!   and `$` before a closing `{x}` (`line_regex`); an anchor on the wrong
//!   edge (`/$a/`, `/a^/`) is invalid.
//! - The top level is split on whitespace separators into words, each
//!   Otzaria's `Word` (a term set). Several words are AND-ed like plain
//!   words (a named difference from Otzaria's `Sequence`, an adjacent ordered
//!   phrase): distance and order come only from the search's distance
//!   options. Each word compiles as Otzaria's `prepare_term_part`:
//!   classes narrowed to its term alphabet, lazy made greedy, long bounded
//!   repeats unbounded, an anchored dense DFA (its `term_automaton`) and a
//!   verifier when relaxing let in more terms. The DFA is walked over the
//!   term dictionary, quote transparent (Otzaria's `QuoteTransparent`),
//!   capped shortest first like every other walk here, with the
//!   matched-terms sink.
//! - Otzaria's third kind, `Line` (a pattern crossing spaces explicitly,
//!   inner anchors / `\b`, or a word made only of wildcards among several),
//!   is matched on each line's TEXT: `parse` reports it as
//!   [`UserRegexError::LineKind`] and [`parse_line`] compiles it (`crate::search::_regex::line`).

use std::sync::{Arc, OnceLock};

use regex::{Regex, RegexBuilder};
use regex_automata::dfa::{dense, Automaton as _, StartKind};
use regex_automata::nfa::thompson::{self, WhichCaptures};
use regex_automata::util::primitives::StateID;
use regex_automata::util::start;
use regex_automata::{Anchored, MatchKind};
use regex_syntax::hir::{Class, ClassUnicode, ClassUnicodeRange, Hir, HirKind, Look, Repetition};
use tantivy::query::{EnableScoring, MatchedTermsSink, Query, SpanTermSource, Weight};
use tantivy::schema::Field;
use tantivy_fst::Automaton;

use crate::search::term_expansion::ignore_quotes::QuoteFree;
use crate::search::term_expansion::options_automaton::DEFAULT_MAX_EXPANDED_TERMS;

/// Otzaria's `MAX_BOUNDED_REPEAT`: a bounded repetition above it is
/// unbounded for the walk (the verifier keeps the bound).
const MAX_BOUNDED_REPEAT: u32 = 7;
/// Otzaria's `TERM_COST_LIMIT` / `REGEX_COST_LIMIT`.
const TERM_COST_LIMIT: u64 = 2_000;
const REGEX_COST_LIMIT: u64 = 20_000;
/// Otzaria's `LINE_REGEX_SIZE_LIMIT` (the verifier's limits).
const VERIFY_SIZE_LIMIT: usize = 8 << 20;
/// Otzaria's `term_automaton` limits.
const NFA_SIZE_LIMIT: usize = 10 << 20;
const DFA_SIZE_LIMIT: usize = 32 << 20;
const DETERMINIZE_SIZE_LIMIT: usize = 64 << 20;

/// The inner pattern's length limit: a safety bound against a host passing
/// a whole text by mistake, far above any typed pattern. The compile's own
/// size limits bound the work a pattern may cause; a host's limit for its
/// users (Otzaria's `MAX_PATTERN_CHARS`, 300) is checked by the host.
pub const MAX_PATTERN_CHARS: usize = 10_000;

/// Why a wrapped query is not a term regex.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UserRegexError {
    /// Longer than [`MAX_PATTERN_CHARS`], empty, a syntax error, only
    /// anchors / spaces, or too complex to compile (Otzaria: kind `Invalid`;
    /// the app then searches the query as plain text).
    Invalid(String),
    /// Otzaria's `Line` kind (`CrossSpace`): matched on the line text, not
    /// on dictionary terms. Compiled by [`parse_line`].
    LineKind,
}

impl std::fmt::Display for UserRegexError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UserRegexError::Invalid(r) => write!(f, "invalid user regex: {r}"),
            UserRegexError::LineKind => write!(
                f,
                "user regex crosses spaces or uses inner anchors (Otzaria's line kind): matched on the line text (parse_line)"
            ),
        }
    }
}

/// True when `query` is a wrapped regex `/.../` (Otzaria's `_isWrapped`):
/// trimmed, longer than 2 (UTF-16) chars, starts and ends with `/`, and no
/// slash next to a space between the outer slashes.
pub fn is_wrapped(query: &str) -> bool {
    let q = query.trim();
    if q.encode_utf16().count() <= 2 || !q.starts_with('/') || !q.ends_with('/') {
        return false;
    }
    let inner: Vec<char> = q[1..q.len() - 1].chars().collect();
    !inner
        .windows(2)
        .any(|w| (w[0].is_whitespace() && w[1] == '/') || (w[0] == '/' && w[1].is_whitespace()))
}

/// What a query is, as Otzaria's `parse_user_regex` reports it: `"none"`
/// (not wrapped in `/.../`), `"invalid"` (searched as plain text),
/// `"word"` (one word), `"words"` (several, each a word walk, AND-ed), or `"line"` (Otzaria's line kind, matched on the line
/// text).
pub fn classify(query: &str) -> &'static str {
    if !is_wrapped(query) {
        return "none";
    }
    match parse(query) {
        Ok(re) if re.words.len() == 1 => "word",
        Ok(_) => "words",
        // a line pattern that cannot compile is invalid (Otzaria's line_plan error)
        Err(UserRegexError::LineKind) if parse_line(query).is_ok() => "line",
        Err(UserRegexError::LineKind) => "invalid",
        Err(UserRegexError::Invalid(_)) => "invalid",
    }
}

/// Folds the pattern as the index folds text (Otzaria's `fold_pattern`):
/// marks dropped (the U+0591..U+05C7 block and every word mark), maqaf and
/// paseq a space, Hebrew and typographic quotes as ASCII, presentation forms
/// decomposed (their marks dropped), invisible chars dropped.
pub fn fold_pattern(raw: &str) -> String {
    use crate::tokenizer::character_classifier::{fold_presentation_form, is_invisible, is_word_mark};
    let dropped_mark =
        |c: char| (matches!(c, '\u{0591}'..='\u{05C7}') && !matches!(c, '\u{05BE}' | '\u{05C0}')) || is_word_mark(c);
    let mut out = String::with_capacity(raw.len());
    for c in raw.chars() {
        if dropped_mark(c) || is_invisible(c) {
            continue;
        }
        match c {
            '\u{05F3}' | '\u{2018}' | '\u{2019}' => out.push('\''),
            '\u{05F4}' | '\u{201C}' | '\u{201D}' => out.push('"'),
            '\u{05BE}' | '\u{05C0}' => out.push(' '),
            _ => match fold_presentation_form(c) {
                Some(folded) => out.extend(folded.chars().filter(|c| !is_word_mark(*c))),
                None => out.push(c),
            },
        }
    }
    out
}

/// A parsed term regex: one whole-term pattern per word, in order.
#[derive(Debug, Clone)]
pub struct UserRegex {
    /// Each word's exact pattern (printed from the parsed, case-folded HIR);
    /// [`HebrewRegexQuery::new`] takes one.
    pub words: Vec<String>,
    /// The same words compiled (once, by [`parse`]): [`HebrewRegexQuery::compiled`]
    /// takes one without compiling it again.
    pub compiled: Vec<RegexWord>,
}

/// One word of a term regex, compiled (Otzaria's `prepare_term_part`): its
/// exact pattern and the walk's automaton. Compiled once per request
/// ([`parse`]) and handed to the query ([`HebrewRegexQuery::compiled`]);
/// nothing keeps it after the request (no process-wide cache).
#[derive(Clone)]
pub struct RegexWord {
    pattern: String,
    part: Arc<TermPart>,
    letters: Letters,
}

impl RegexWord {
    /// Compiles one word pattern of [`UserRegex::words`].
    pub fn compile(pattern: &str) -> Result<RegexWord, UserRegexError> {
        let (part, letters) = build_term_part(pattern)?;
        Ok(RegexWord { pattern: pattern.to_string(), part, letters })
    }

    /// How many letters its terms have.
    pub fn letters(&self) -> Letters {
        self.letters
    }

    /// The word's exact pattern.
    pub fn pattern(&self) -> &str {
        &self.pattern
    }

    /// The automaton its walk runs over the terms (built on mark-free text).
    pub(crate) fn automaton(&self) -> QuoteFree<RegexTermAutomaton> {
        QuoteFree::new(RegexTermAutomaton(self.part.clone()), true)
    }
}

impl std::fmt::Debug for RegexWord {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("RegexWord").field(&self.pattern).finish()
    }
}

/// How many letters the terms of a pattern have, as the FM sidecar counts them
/// ([`FmIndex::rows_by_letters`](crate::index::fm_index::FmIndex::rows_by_letters)): quotes and marks
/// are none.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Letters {
    pub fewest: usize,
    /// None: no bound.
    pub most: Option<usize>,
}

/// From so many letters on, the terms of a pattern open at its beginning are found by their number
/// of letters. (Most of a dictionary's terms are shorter, and a walk goes over all of them.)
const MANY_LETTERS: usize = 8;

/// A pattern that can begin with so many texts of three Hebrew letters (of 19,683) is open at its
/// beginning; the walk of one that cannot goes over a small part of the dictionary.
const OPEN_BEGINNINGS: usize = 512;

impl Letters {
    pub fn of(hir: &Hir) -> Letters {
        use crate::tokenizer::character_classifier::{is_term_mark, is_term_quote, TERM_MARK_RANGES};
        let exactly = |letters: usize| Letters { fewest: letters, most: Some(letters) };
        match hir.kind() {
            HirKind::Empty | HirKind::Look(_) => exactly(0),
            HirKind::Literal(_) => match literal_text(hir) {
                Some(text) => exactly(text.chars().filter(|&c| !is_term_quote(c) && !is_term_mark(c)).count()),
                None => Letters { fewest: 0, most: None },
            },
            HirKind::Class(Class::Unicode(class)) => {
                let has_mark = |r: &ClassUnicodeRange| TERM_MARK_RANGES.iter().any(|&(first, last)| r.start() <= last && first <= r.end());
                let is_letter = !class_contains(class, '"') && !class_contains(class, '\'') && !class.ranges().iter().any(has_mark);
                Letters { fewest: usize::from(is_letter), most: Some(1) }
            }
            HirKind::Class(Class::Bytes(_)) => Letters { fewest: 0, most: Some(1) },
            HirKind::Repetition(rep) => {
                let sub = Letters::of(&rep.sub);
                Letters {
                    fewest: sub.fewest.saturating_mul(rep.min as usize),
                    most: rep.max.and_then(|max| sub.most?.checked_mul(max as usize)),
                }
            }
            HirKind::Capture(capture) => Letters::of(&capture.sub),
            HirKind::Concat(subs) => subs.iter().map(Letters::of).fold(exactly(0), |all, sub| Letters {
                fewest: all.fewest.saturating_add(sub.fewest),
                most: all.most.and_then(|most| most.checked_add(sub.most?)),
            }),
            HirKind::Alternation(subs) => {
                let of = || subs.iter().map(Letters::of);
                Letters {
                    fewest: of().map(|sub| sub.fewest).min().unwrap_or(0),
                    most: of().map(|sub| sub.most).try_fold(0, |all, most| Some(all.max(most?))),
                }
            }
        }
    }

    /// Whether the terms of `automaton`, all of so many letters, are found by that number with less
    /// work than by a walk: it would go over every beginning of a term, most of them of terms too
    /// short.
    pub(crate) fn find_terms<A: Automaton>(self, automaton: &A) -> bool {
        self.fewest >= MANY_LETTERS && opens_widely(automaton)
    }
}

/// See [`OPEN_BEGINNINGS`].
fn opens_widely<A: Automaton>(automaton: &A) -> bool {
    let mut found = 0;
    let mut open = vec![(automaton.start(), 0)];
    while let Some((state, read)) = open.pop() {
        if read == 3 {
            found += 1;
            if found == OPEN_BEGINNINGS {
                return true;
            }
            continue;
        }
        for letter in '\u{05D0}'..='\u{05EA}' {
            let mut bytes = [0; 4];
            let mut bytes = letter.encode_utf8(&mut bytes).bytes();
            let first = bytes.next().map(|byte| automaton.accept(&state, byte));
            let next = first.map(|first| bytes.fold(first, |state, byte| automaton.accept(&state, byte)));
            open.extend(next.filter(|next| automaton.can_match(next)).map(|next| (next, read + 1)));
        }
    }
    false
}

/// Otzaria's `strip_captures` (its `relax` makes lazy quantifiers greedy
/// for the walk: a whole term has one match either way).
fn strip_captures(hir: Hir) -> Hir {
    match hir.into_kind() {
        // a multi-line anchor is a plain one: a searched line has no line break
        HirKind::Look(Look::StartLF | Look::StartCRLF) => Hir::look(Look::Start),
        HirKind::Look(Look::EndLF | Look::EndCRLF) => Hir::look(Look::End),
        HirKind::Capture(capture) => strip_captures(*capture.sub),
        HirKind::Concat(subs) => Hir::concat(subs.into_iter().map(strip_captures).collect()),
        HirKind::Alternation(subs) => Hir::alternation(subs.into_iter().map(strip_captures).collect()),
        HirKind::Repetition(rep) => Hir::repetition(Repetition {
            sub: Box::new(strip_captures(*rep.sub)),
            ..rep
        }),
        kind => rebuild(kind),
    }
}

fn rebuild(kind: HirKind) -> Hir {
    match kind {
        HirKind::Empty => Hir::empty(),
        HirKind::Literal(lit) => Hir::literal(lit.0),
        HirKind::Class(class) => Hir::class(class),
        HirKind::Look(look) => Hir::look(look),
        HirKind::Repetition(rep) => Hir::repetition(rep),
        HirKind::Capture(capture) => Hir::capture(capture),
        HirKind::Concat(subs) => Hir::concat(subs),
        HirKind::Alternation(subs) => Hir::alternation(subs),
    }
}

/// Otzaria's `top_elements`: the top-level concatenation, every literal
/// split into its characters (a merged literal may hold a space).
fn top_elements(hir: Hir) -> Vec<Hir> {
    let subs = match hir.into_kind() {
        HirKind::Concat(subs) => subs,
        kind => vec![rebuild(kind)],
    };
    let mut out = Vec::with_capacity(subs.len());
    for sub in subs {
        match sub.kind() {
            HirKind::Literal(lit) => match std::str::from_utf8(&lit.0) {
                Ok(text) => {
                    for c in text.chars() {
                        let mut buf = [0u8; 4];
                        out.push(Hir::literal(c.encode_utf8(&mut buf).as_bytes().to_vec()));
                    }
                }
                Err(_) => out.push(sub),
            },
            _ => out.push(sub),
        }
    }
    out
}

pub(crate) fn literal_text(hir: &Hir) -> Option<&str> {
    match hir.kind() {
        HirKind::Literal(lit) => std::str::from_utf8(&lit.0).ok(),
        _ => None,
    }
}

/// Whether `pattern`, one word of [`UserRegex::words`], is one text with no choice in it: it matches one word.
pub(crate) fn is_literal(pattern: &str) -> bool {
    let parsed = regex_syntax::Parser::new().parse(pattern);
    parsed.is_ok_and(|hir| literal_text(&strip_captures(hir)).is_some())
}

/// Otzaria's `is_separator`: whitespace and nothing else, at least once.
pub(crate) fn is_separator(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Literal(_) => literal_text(hir).is_some_and(|t| t.chars().all(char::is_whitespace)),
        HirKind::Class(Class::Unicode(class)) => {
            !class.ranges().is_empty()
                && class.ranges().iter().all(|r| (r.start()..=r.end()).all(char::is_whitespace))
        }
        HirKind::Repetition(rep) => rep.min >= 1 && is_separator(&rep.sub),
        _ => false,
    }
}

fn class_contains(class: &ClassUnicode, c: char) -> bool {
    class.ranges().iter().any(|r| r.start() <= c && c <= r.end())
}

/// Otzaria's `has_explicit_whitespace`: a literal space, or a class with a
/// space and no letter (`[ ,]`, `\W`); `.` and `[^x]` have letters too.
fn has_explicit_whitespace(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Literal(_) => literal_text(hir).is_some_and(|t| t.chars().any(char::is_whitespace)),
        HirKind::Class(Class::Unicode(class)) => {
            class_contains(class, ' ') && !class_contains(class, '\u{05D0}') && !class_contains(class, 'a')
        }
        HirKind::Class(Class::Bytes(_)) | HirKind::Empty | HirKind::Look(_) => false,
        HirKind::Repetition(rep) => has_explicit_whitespace(&rep.sub),
        HirKind::Capture(capture) => has_explicit_whitespace(&capture.sub),
        HirKind::Concat(subs) | HirKind::Alternation(subs) => subs.iter().any(has_explicit_whitespace),
    }
}

/// Otzaria's `is_wildcard_word`: a word that names no letter of its own
/// (`.*`, `\S+`).
fn is_wildcard_word(hir: &Hir) -> bool {
    fn literal_free(hir: &Hir) -> bool {
        match hir.kind() {
            HirKind::Literal(_) => false,
            HirKind::Class(Class::Unicode(class)) => class_contains(class, '\u{05D0}'),
            HirKind::Class(Class::Bytes(_)) => true,
            HirKind::Empty | HirKind::Look(_) => true,
            HirKind::Repetition(rep) => literal_free(&rep.sub),
            HirKind::Capture(capture) => literal_free(&capture.sub),
            HirKind::Concat(subs) | HirKind::Alternation(subs) => subs.iter().all(literal_free),
        }
    }
    literal_free(hir)
}

/// Parses a wrapped query (Otzaria's `parse`) into a term regex.
pub fn parse(query: &str) -> Result<UserRegex, UserRegexError> {
    let (_, parts, spans_space) = split(query)?;
    if spans_space {
        return Err(UserRegexError::LineKind);
    }
    let mut words = Vec::with_capacity(parts.len());
    let mut compiled = Vec::with_capacity(parts.len());
    for part in &parts {
        let word = RegexWord::compile(&part.to_string())?;
        words.push(word.pattern.clone());
        compiled.push(word);
    }
    Ok(UserRegex { words, compiled })
}

/// Otzaria's `UserRegexKind` (its `parse_user_regex` API).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UserRegexKind {
    Invalid,
    SingleWord,
    WordSequence,
    CrossSpace,
}

/// Otzaria's `UserRegexPlan`: the kind, the whole folded pattern (an edge `^` / `$`
/// printed as `\A` / `\z`), each word's pattern (none for `CrossSpace`), and why
/// it is `Invalid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UserRegexPlan {
    pub kind: UserRegexKind,
    pub pattern: String,
    pub words: Vec<String>,
    pub reason: Option<String>,
}

/// Otzaria's `parse_user_regex`: [`parse`] / [`parse_line`] as one classification.
pub fn plan(query: &str) -> UserRegexPlan {
    let invalid = |reason: String| UserRegexPlan {
        kind: UserRegexKind::Invalid,
        pattern: String::new(),
        words: Vec::new(),
        reason: Some(reason),
    };
    let reason = |e: UserRegexError| match e {
        UserRegexError::Invalid(r) => r,
        other => other.to_string(),
    };
    let (elements, parts, spans_space) = match split(query) {
        Ok(split) => split,
        Err(e) => return invalid(reason(e)),
    };
    let pattern = Hir::concat(elements.clone()).to_string();
    if spans_space {
        return match crate::search::_regex::line::LinePlan::new(&elements) {
            Ok(_) => UserRegexPlan { kind: UserRegexKind::CrossSpace, pattern, words: Vec::new(), reason: None },
            Err(e) => invalid(e),
        };
    }
    let mut words = Vec::with_capacity(parts.len());
    for part in &parts {
        let word = part.to_string();
        if let Err(e) = build_term_part(&word) {
            return invalid(reason(e));
        }
        words.push(word);
    }
    let kind = if words.len() == 1 { UserRegexKind::SingleWord } else { UserRegexKind::WordSequence };
    UserRegexPlan { kind, pattern, words, reason: None }
}

/// A whole-term matcher of one word pattern of a plan ([`UserRegexPlan::words`]):
/// matches a term only as a whole, case-insensitively (linear time, unlike a
/// backtracking host regex).
#[derive(Debug, Clone)]
pub struct WholeTermRegex(regex::Regex);

impl WholeTermRegex {
    pub fn new(word: &str) -> Result<WholeTermRegex, String> {
        regex::RegexBuilder::new(&format!(r"\A(?:{word})\z"))
            .case_insensitive(true)
            .build()
            .map(WholeTermRegex)
            .map_err(|e| e.to_string())
    }

    /// True when the whole `term` matches.
    pub fn is_match(&self, term: &str) -> bool {
        self.0.is_match(term)
    }
}

/// Parses a wrapped query of Otzaria's `Line` kind into its line plan
/// (Otzaria's `parse` + `line_plan`). `Err(Invalid)` when it is a term regex
/// (a `Word` / `Sequence`) or cannot compile.
pub fn parse_line(query: &str) -> Result<crate::search::_regex::line::LinePlan, UserRegexError> {
    let (elements, _, spans_space) = split(query)?;
    if !spans_space {
        return Err(UserRegexError::Invalid("not a line pattern".into()));
    }
    crate::search::_regex::line::LinePlan::new(&elements).map_err(UserRegexError::Invalid)
}

/// Otzaria's `parse` up to the kind: the top-level elements (edge
/// separators, word boundaries and empty items dropped; an edge `^` / `$`
/// kept, which makes the pattern a line pattern, Otzaria 7.0.0), the words they split into, and whether the
/// pattern spans a space (the `Line` kind).
fn split(query: &str) -> Result<(Vec<Hir>, Vec<Hir>, bool), UserRegexError> {
    let trimmed = query.trim();
    let inner = trimmed
        .strip_prefix('/')
        .and_then(|rest| rest.strip_suffix('/'))
        .ok_or_else(|| UserRegexError::Invalid("not wrapped in /.../".into()))?;
    if inner.chars().count() > MAX_PATTERN_CHARS {
        return Err(UserRegexError::Invalid(format!("longer than {MAX_PATTERN_CHARS} characters")));
    }
    let folded = fold_pattern(inner);
    if folded.trim().is_empty() {
        return Err(UserRegexError::Invalid("empty pattern".into()));
    }
    let hir = regex_syntax::ParserBuilder::new()
        .case_insensitive(true)
        .unicode(true)
        .utf8(true)
        .nest_limit(40)
        .build()
        .parse(&folded)
        .map_err(|e| match e {
            regex_syntax::Error::Parse(e) => UserRegexError::Invalid(format!("syntax: {}", e.kind())),
            regex_syntax::Error::Translate(e) => UserRegexError::Invalid(format!("syntax: {}", e.kind())),
            other => UserRegexError::Invalid(format!("syntax: {other}")),
        })?;
    let mut elements = top_elements(strip_captures(hir));
    // Otzaria 7.0.0: an edge `^` / `$` anchors the line (kept, the pattern
    // becomes a line pattern); one on the wrong edge can never hold.
    let (mut line_start, mut line_end) = (false, false);
    loop {
        let edge = |e: &Hir| matches!(e.kind(), HirKind::Look(_) | HirKind::Empty) || is_separator(e);
        let is_look = |e: &Hir, want: Look| matches!(e.kind(), HirKind::Look(l) if *l == want);
        if elements.first().is_some_and(|e| is_look(e, Look::Start)) {
            line_start = true;
            elements.remove(0);
        } else if elements.last().is_some_and(|e| is_look(e, Look::End)) {
            line_end = true;
            elements.pop();
        } else if elements.first().is_some_and(|e| is_look(e, Look::End))
            || elements.last().is_some_and(|e| is_look(e, Look::Start))
        {
            return Err(UserRegexError::Invalid("anchor on the wrong edge".into()));
        } else if elements.first().is_some_and(edge) {
            elements.remove(0);
        } else if elements.last().is_some_and(edge) {
            elements.pop();
        } else {
            break;
        }
    }
    if elements.is_empty() {
        return Err(UserRegexError::Invalid("matches only anchors or spaces".into()));
    }
    let inner_looks = elements.iter().any(|e| !e.properties().look_set().is_empty());
    let mut parts: Vec<Vec<Hir>> = vec![Vec::new()];
    for element in &elements {
        if is_separator(element) {
            if parts.last().is_some_and(|p| !p.is_empty()) {
                parts.push(Vec::new());
            }
        } else {
            parts.last_mut().expect("one part at least").push(element.clone());
        }
    }
    let parts: Vec<Hir> = parts.into_iter().map(Hir::concat).collect();
    // An edge `^` or `$` is kept: only a line pattern can tell where a line starts or ends.
    if line_start {
        elements.insert(0, Hir::look(Look::Start));
    }
    if line_end {
        elements.push(Hir::look(Look::End));
    }
    let spans_space = line_start
        || line_end
        || inner_looks
        || parts.iter().any(has_explicit_whitespace)
        || (parts.len() > 1 && parts.iter().any(is_wildcard_word));
    Ok((elements, parts, spans_space))
}

/// A line pattern's word atom (letters and letter classes, `pattern`) as
/// a whole-term automaton, quote transparent: any text before it unless
/// `start`, after it unless `end` ([`fragment_automaton`] for a pattern).
pub fn pattern_automaton(pattern: &Hir, start: bool, end: bool) -> Result<QuoteFree<RegexTermAutomaton>, String> {
    let any = || {
        Hir::repetition(Repetition {
            min: 0,
            max: None,
            greedy: true,
            sub: Box::new(Hir::class(Class::Unicode(ClassUnicode::new([ClassUnicodeRange::new('\0', char::MAX)])))),
        })
    };
    let mut parts = Vec::with_capacity(3);
    if !start {
        parts.push(any());
    }
    parts.push(pattern.clone());
    if !end {
        parts.push(any());
    }
    let dfa = build_dfa(&Hir::concat(parts))?;
    Ok(QuoteFree::new(RegexTermAutomaton(Arc::new(TermPart { dfa, verify: None })), true))
}

/// A line pattern's candidate clause as a whole-term automaton, quote
/// transparent (Otzaria's `contains_part` / `glued_part`): the term is
/// `fragment`, with any text before it unless `start` and after it unless
/// `end` (`.*fragment.*` when neither).
pub fn fragment_automaton(fragment: &str, start: bool, end: bool) -> Result<QuoteFree<RegexTermAutomaton>, String> {
    pattern_automaton(&Hir::literal(fragment.as_bytes().to_vec()), start, end)
}

/// Otzaria's `TERM_ALPHABET`: letters, digits and quotes that index terms
/// are made of. Classes are narrowed to it for the walk.
fn term_alphabet() -> &'static ClassUnicode {
    static A: OnceLock<ClassUnicode> = OnceLock::new();
    A.get_or_init(|| {
        ClassUnicode::new([
            ClassUnicodeRange::new('"', '"'),
            ClassUnicodeRange::new('\'', '\''),
            ClassUnicodeRange::new('0', '9'),
            ClassUnicodeRange::new('a', 'z'),
            ClassUnicodeRange::new('\u{05D0}', '\u{05EA}'),
            ClassUnicodeRange::new('\u{05F0}', '\u{05F2}'),
        ])
    })
}

/// Otzaria's `cost`: roughly the automaton states compiling `hir` takes.
pub(crate) fn cost(hir: &Hir) -> u64 {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => 1,
        HirKind::Literal(lit) => lit.0.len() as u64,
        HirKind::Class(Class::Unicode(class)) => 1 + class.ranges().len() as u64,
        HirKind::Class(Class::Bytes(class)) => 1 + class.ranges().len() as u64,
        HirKind::Repetition(rep) => {
            let copies = u64::from(rep.max.unwrap_or(rep.min).max(rep.min)).max(1) + 1;
            cost(&rep.sub).saturating_mul(copies)
        }
        HirKind::Capture(capture) => cost(&capture.sub),
        HirKind::Concat(subs) | HirKind::Alternation(subs) => {
            subs.iter().fold(0u64, |acc, sub| acc.saturating_add(cost(sub)))
        }
    }
}

fn has_bounded_repetition(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Repetition(rep) => rep.max.is_some_and(|max| max > 1) || has_bounded_repetition(&rep.sub),
        HirKind::Capture(capture) => has_bounded_repetition(&capture.sub),
        HirKind::Concat(subs) | HirKind::Alternation(subs) => subs.iter().any(has_bounded_repetition),
        _ => false,
    }
}

/// Otzaria's `narrow`: every class narrowed to the term alphabet.
fn narrow(hir: &Hir) -> Hir {
    match hir.kind() {
        HirKind::Class(Class::Unicode(class)) => {
            let mut narrowed = class.clone();
            narrowed.intersect(term_alphabet());
            Hir::class(Class::Unicode(narrowed))
        }
        HirKind::Repetition(rep) => Hir::repetition(Repetition { sub: Box::new(narrow(&rep.sub)), ..rep.clone() }),
        HirKind::Capture(capture) => narrow(&capture.sub),
        HirKind::Concat(subs) => Hir::concat(subs.iter().map(narrow).collect()),
        HirKind::Alternation(subs) => Hir::alternation(subs.iter().map(narrow).collect()),
        _ => hir.clone(),
    }
}

/// Otzaria's `relax`: classes narrowed, lazy made greedy, long (or, when
/// `aggressive`, every) bounded repetitions unbounded. The flag says the
/// result accepts terms the pattern does not (the verifier then decides).
fn relax(hir: &Hir, aggressive: bool) -> (Hir, bool) {
    match hir.kind() {
        HirKind::Class(Class::Unicode(class)) => {
            let mut narrowed = class.clone();
            narrowed.intersect(term_alphabet());
            (Hir::class(Class::Unicode(narrowed)), false)
        }
        HirKind::Repetition(rep) => {
            let (sub, changed) = relax(&rep.sub, aggressive);
            let limit = if aggressive { 1 } else { MAX_BOUNDED_REPEAT };
            // A bounded count of bounded counts multiplies the DFA's states.
            let nested = rep.max.is_some_and(|max| max > 1) && has_bounded_repetition(&sub);
            let long = nested || rep.min > limit || rep.max.is_some_and(|max| max > limit);
            let (min, max) = if long { (rep.min.min(limit), None) } else { (rep.min, rep.max) };
            (Hir::repetition(Repetition { min, max, greedy: true, sub: Box::new(sub) }), changed || long)
        }
        HirKind::Capture(capture) => relax(&capture.sub, aggressive),
        HirKind::Concat(subs) | HirKind::Alternation(subs) => {
            let mut changed = false;
            let relaxed: Vec<Hir> = subs
                .iter()
                .map(|sub| {
                    let (r, c) = relax(sub, aggressive);
                    changed |= c;
                    r
                })
                .collect();
            let hir = if matches!(hir.kind(), HirKind::Concat(_)) {
                Hir::concat(relaxed)
            } else {
                Hir::alternation(relaxed)
            };
            (hir, changed)
        }
        _ => (hir.clone(), false),
    }
}

/// Otzaria's `term_automaton::TermDfa`: one anchored dense DFA (a match is
/// decided on the end-of-input transition: whole-term).
#[derive(Debug)]
struct TermDfa {
    dfa: dense::DFA<Vec<u32>>,
    start: StateID,
}

/// Otzaria's `build_dfa` (+ its `check_supported`, which `relax` satisfies).
fn build_dfa(hir: &Hir) -> Result<TermDfa, String> {
    let nfa = thompson::Compiler::new()
        .configure(thompson::Config::new().nfa_size_limit(Some(NFA_SIZE_LIMIT)).which_captures(WhichCaptures::None))
        .build_from_hir(hir)
        .map_err(|e| format!("regex too large: {e}"))?;
    let dfa = dense::Builder::new()
        .configure(
            dense::Config::new()
                .match_kind(MatchKind::All)
                .start_kind(StartKind::Anchored)
                .minimize(false)
                .dfa_size_limit(Some(DFA_SIZE_LIMIT))
                .determinize_size_limit(Some(DETERMINIZE_SIZE_LIMIT)),
        )
        .build_from_nfa(&nfa)
        .map_err(|e| format!("regex DFA too large: {e}"))?;
    let start = dfa
        .start_state(&start::Config::new().anchored(Anchored::Yes))
        .map_err(|e| format!("DFA start state: {e}"))?;
    Ok(TermDfa { dfa, start })
}

/// One compiled regex word: the walk's DFA over the relaxed pattern, and the
/// verifier when relaxing let in terms the pattern rejects.
#[derive(Debug)]
struct TermPart {
    dfa: TermDfa,
    verify: Option<Regex>,
}

type Compiled = Result<(Arc<TermPart>, Letters), UserRegexError>;

/// Otzaria's `term_automaton::check_supported`, after `relax`: a byte class
/// (`(?-u:...)`) is not a term regex (Otzaria: invalid, searched as text).
fn check_supported(hir: &Hir) -> Result<(), String> {
    match hir.kind() {
        HirKind::Look(_) => Err("empty-width assertions are not supported in term regexes".into()),
        HirKind::Class(Class::Bytes(_)) => Err("byte classes are not supported in term regexes".into()),
        HirKind::Repetition(rep) => check_supported(&rep.sub),
        HirKind::Capture(cap) => check_supported(&cap.sub),
        HirKind::Concat(subs) | HirKind::Alternation(subs) => subs.iter().try_for_each(check_supported),
        HirKind::Empty | HirKind::Literal(_) | HirKind::Class(_) => Ok(()),
    }
}

/// Otzaria's `prepare_term_part` (Otzaria also keeps its DFAs in a
/// process-wide cache; here a request compiles each word once and keeps it
/// only while it runs: [`RegexWord`]).
fn build_term_part(pattern: &str) -> Compiled {
    let exact = regex_syntax::Parser::new()
        .parse(pattern)
        .map_err(|e| UserRegexError::Invalid(format!("syntax: {e}")))?;
    // (terms are made of the narrowed alphabet)
    let narrowed = narrow(&exact);
    let mut last_error = String::from("too large");
    for aggressive in [false, true] {
        let (relaxed, changed) = relax(&exact, aggressive);
        if cost(&relaxed) > TERM_COST_LIMIT {
            continue;
        }
        match check_supported(&relaxed).and_then(|()| build_dfa(&relaxed)) {
            Ok(dfa) => {
                let verify = if changed {
                    // Terms are made of the narrowed alphabet: the narrowed
                    // exact pattern decides them alike, and compiles smaller.
                    if cost(&narrowed) > REGEX_COST_LIMIT {
                        return Err(UserRegexError::Invalid("too complex: bounded repetitions too large".into()));
                    }
                    Some(
                        RegexBuilder::new(&format!(r"\A(?:{narrowed})\z"))
                            .case_insensitive(true)
                            .size_limit(VERIFY_SIZE_LIMIT)
                            .dfa_size_limit(VERIFY_SIZE_LIMIT)
                            .build()
                            .map_err(|e| UserRegexError::Invalid(format!("too complex: {e}")))?,
                    )
                } else {
                    None
                };
                return Ok((Arc::new(TermPart { dfa, verify }), Letters::of(&narrowed)));
            }
            Err(e) => last_error = e,
        }
    }
    Err(UserRegexError::Invalid(format!("too complex: {last_error}")))
}

/// The walk's automaton for one regex word. With a verifier the state also
/// carries the bytes read, and a match must pass it (Otzaria verifies each
/// collected term the same way; inside [`QuoteFree`] the quote-free run
/// reads the term without its quotes, as Otzaria's `verifies`).
#[derive(Debug, Clone)]
pub struct RegexTermAutomaton(Arc<TermPart>);

impl Automaton for RegexTermAutomaton {
    type State = (StateID, Option<ReadBytes>);

    fn start(&self) -> Self::State {
        (self.0.dfa.start, self.0.verify.as_ref().map(|_| ReadBytes::default()))
    }

    fn is_match(&self, state: &Self::State) -> bool {
        let dfa = &self.0.dfa.dfa;
        dfa.is_match_state(dfa.next_eoi_state(state.0))
            && match (&self.0.verify, &state.1) {
                (Some(v), Some(bytes)) => std::str::from_utf8(&bytes.to_vec()).is_ok_and(|t| v.is_match(t)),
                _ => true,
            }
    }

    fn can_match(&self, state: &Self::State) -> bool {
        !self.0.dfa.dfa.is_dead_state(state.0)
    }

    fn accept(&self, state: &Self::State, byte: u8) -> Self::State {
        let next = self.0.dfa.dfa.next_state(state.0, byte);
        (next, state.1.as_ref().map(|b| b.push(byte)))
    }
}

/// The term bytes a verifier reads, kept while the walk steps: a shared
/// list, newest byte first, so a step adds one link and copies nothing
/// (a copied buffer made a term's walk quadratic in its length, issue #55
/// item 65); the bytes are put in order only when a state is tested.
#[derive(Debug, Clone, Default)]
pub struct ReadBytes(Option<Arc<ReadLink>>);

#[derive(Debug)]
struct ReadLink {
    byte: u8,
    len: usize,
    prev: Option<Arc<ReadLink>>,
}

impl ReadBytes {
    fn push(&self, byte: u8) -> ReadBytes {
        let len = self.0.as_ref().map_or(0, |l| l.len) + 1;
        ReadBytes(Some(Arc::new(ReadLink { byte, len, prev: self.0.clone() })))
    }

    fn to_vec(&self) -> Vec<u8> {
        let mut out = vec![0u8; self.0.as_ref().map_or(0, |l| l.len)];
        let mut at = self.0.as_deref();
        let mut i = out.len();
        while let Some(link) = at {
            i -= 1;
            out[i] = link.byte;
            at = link.prev.as_deref();
        }
        out
    }
}

/// One regex word as a walk over the term dictionary: whole-term, quote
/// transparent, capped at [`DEFAULT_MAX_EXPANDED_TERMS`] across all segments,
/// shortest first.
#[derive(Debug, Clone)]
pub struct HebrewRegexQuery {
    field: Field,
    automaton: RegexTermAutomaton,
    matched_terms_sink: Option<MatchedTermsSink>,
    max_expansions: usize,
    /// The search's cancel flag: a cancelled search ends the dictionary walk.
    cancel: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    /// The scope the cap counts terms in (see [`Self::set_term_scope`]).
    term_scope: Option<tantivy::query::TermScope>,
    /// The index keeps marks in its terms: they are read as zero width.
    marked_terms: bool,
}

impl HebrewRegexQuery {
    /// `pattern` is one word of [`UserRegex::words`] (compiled here).
    pub fn new(field: Field, pattern: &str) -> Result<HebrewRegexQuery, UserRegexError> {
        Ok(HebrewRegexQuery::compiled(field, &RegexWord::compile(pattern)?))
    }

    /// The query of a word compiled already ([`UserRegex::compiled`]).
    pub fn compiled(field: Field, word: &RegexWord) -> HebrewRegexQuery {
        HebrewRegexQuery {
            field,
            automaton: RegexTermAutomaton(word.part.clone()),
            matched_terms_sink: None,
            max_expansions: DEFAULT_MAX_EXPANDED_TERMS,
            cancel: None,
            term_scope: None,
            marked_terms: false,
        }
    }

    /// The index keeps marks in its terms (`keep_marks`): the folded pattern
    /// (marks dropped) then reads them as zero width
    /// ([`crate::search::term_expansion::ignore_nikud::MarkFree`]), matching what it matches on the
    /// mark-stripped index.
    pub fn set_marked_terms(&mut self, marked_terms: bool) {
        self.marked_terms = marked_terms;
    }

    /// Collects the matched forms into `sink` during the search.
    pub fn set_matched_terms_sink(&mut self, sink: MatchedTermsSink) {
        self.matched_terms_sink = Some(sink);
    }

    /// Overrides the expansion cap.
    pub fn set_max_expansions(&mut self, cap: usize) {
        self.max_expansions = cap;
    }

    /// Ends the dictionary walk once `cancel` is cancelled (the search then
    /// reports [`crate::Error::Cancelled`]); None = not cancellable.
    pub fn set_cancel(&mut self, cancel: Option<&crate::CancelToken>) {
        self.cancel = cancel.map(|t| t.flag());
    }

    /// Under the cap, only the terms with a document in `scope` are kept and
    /// counted (the cap and truncation of a filtered search, NE-013).
    pub fn set_term_scope(&mut self, scope: tantivy::query::TermScope) {
        self.term_scope = Some(scope);
    }

    /// The automaton the walk runs.
    pub fn automaton(&self) -> QuoteFree<RegexTermAutomaton> {
        QuoteFree::new(self.automaton.clone(), true)
    }

    fn plan<'s>(&'s self, segments: Option<&'s [tantivy::SegmentReader]>) -> crate::search::term_expansion::ignore_nikud::WeightPlan<'s> {
        crate::search::term_expansion::ignore_nikud::WeightPlan {
            field: self.field,
            cancel: self.cancel.clone(),
            sink: self.matched_terms_sink.as_ref(),
            cap: Some(self.max_expansions),
            scope: self.term_scope.clone(),
            segments,
            pinned: Vec::new(),
            marked_terms: self.marked_terms,
            mark_free: self.marked_terms,
            rank: None,
            class: None,
        }
    }

    /// This word as a span slot, capped across all segments.
    pub fn span_slot(&self, searcher: &tantivy::Searcher) -> tantivy::Result<Arc<dyn SpanTermSource>> {
        Ok(self.plan(Some(searcher.segment_readers())).span(self.automaton()))
    }
}

impl Query for HebrewRegexQuery {
    fn weight(&self, enable_scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        Ok(self.plan(enable_scoring.searcher().map(|s| s.segment_readers())).boxed(self.automaton()))
    }
}

pub mod line {
//! Otzaria's `Line` kind of user regex (`user_regex.rs`: `line_plan`,
//! `required_clauses`, `LineView`, `LinePlan::is_match` / `find`), ported
//! as Otzaria does it: a pattern that spans a space explicitly (an explicit
//! space class such as `[ ,]`, inner anchors or `\b`, a wildcard-only word in
//! a sequence) is matched on each line's TEXT, not on dictionary terms.
//!
//! - [`LinePlan`]: the regex with a word boundary implied on each edge that
//!   can be a word character, a prefilter without word-boundary assertions
//!   (the regex crate runs it as a DFA; a Unicode `\b` forces its slow
//!   engines), and the pattern's required fixed words as AND-ed clauses (an
//!   OR of fragments each). The engine turns the selective clauses into
//!   candidate lines from the index; the host supplies their texts.
//! - [`LineView`]: a line as the pattern sees it (Otzaria's app
//!   `cleanLineForSearch` plus the index foldings), with a map from every
//!   view byte to the UTF-16 range of the source it came from, so matches
//!   come back as UTF-16 ranges into the host's text (for highlighting).
//! - Line anchors (Otzaria 7.0.0): a pattern that asserts `^` (`\A`) or `$`
//!   (`\z`) also runs on the line without its leading (trailing) numbering
//!   (`crate::search::_cross_line::edges::content_range`: `(x) ` / `[x] ` at the start, `{x}`
//!   at the end), so `^` holds past an enumerator and `$` before a closing
//!   one; a `[x]` glued to the word is part of it and is not skipped. One
//!   match per anchor: where the pattern holds past the enumerator, the match
//!   that needs the anchor at the raw edge is dropped (Otzaria's `find`).

use regex::{Regex, RegexBuilder};
use regex_automata::{meta::Regex as LineRegex, Input};
use regex_syntax::hir::{Class, Hir, HirKind, Look, Repetition};

use crate::tokenizer::character_classifier::{fold_presentation_form, is_indexable_len, is_invisible, is_quote, is_transparent, is_word_mark};
use crate::tokenizer::html_tokenizer::tag_breaks_word;
use crate::tokenizer::html_tokenizer::skip_entity;
use crate::tokenizer::html_tokenizer::LINE_PART_BREAK;
use crate::search::_regex::{cost, literal_text};

/// Otzaria's `LINE_REGEX_SIZE_LIMIT`.
const LINE_REGEX_SIZE_LIMIT: usize = 8 << 20;
/// Otzaria's `REGEX_COST_LIMIT`.
const REGEX_COST_LIMIT: u64 = 20_000;

/// Otzaria's `BREAKING_TAG_NAMES` (`hebrew_query.rs`): tags the line view
/// turns into a space; every other tag vanishes.
const BREAKING_TAG_NAMES: &[&str] = &[
    "address", "article", "aside", "blockquote", "br", "caption", "center", "dd", "div", "dl", "dt",
    "figcaption", "figure", "footer", "h1", "h2", "h3", "h4", "h5", "h6", "header", "hr", "li", "main",
    "nav", "ol", "p", "pre", "section", "table", "tbody", "td", "tfoot", "th", "thead", "tr", "ul",
];

/// A fixed word every match of a line pattern contains, as the index's
/// scanner makes it a term (Otzaria's `Fragment`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fragment {
    /// The term as indexed (lowercase, marks stripped), quotes removed.
    pub text: String,
    /// The line's term starts with `text` (a separator right before it);
    /// otherwise more letters may come first.
    pub start: bool,
    /// The line's term ends with `text`; otherwise more letters may follow.
    pub end: bool,
}

/// A compiled line pattern (Otzaria's `LinePlan`).
#[derive(Debug, Clone)]
pub struct LinePlan {
    regex: LineRegex,
    prefilter: Regex,
    /// Fixed words: every clause (an OR of fragments) holds in every matching line.
    pub clauses: Vec<Vec<Fragment>>,
    /// The pattern as word positions ([`crate::search::_line_shape`]): an OR
    /// of chains, one of which every matching line meets; empty when none
    /// bounds a word.
    pub shapes: Vec<crate::search::_line_shape::Shape>,
    /// Every match spans the whole line (`^...$` on every path) and holds
    /// at most this many words: the line's `line_last` is at most this (its
    /// leading enumerator words, which `^` may skip, counted in).
    pub max_words: Option<u32>,
    /// The pattern asserts `\A` (`\z`) somewhere: it also holds after a
    /// leading (before a trailing) enumerator such as `(x) `.
    starts_line: bool,
    ends_line: bool,
    /// Every matching path requires this anchor: no dependency search is needed.
    requires_start: bool,
    requires_end: bool,
}

impl LinePlan {
    /// Otzaria's `line_plan`, from the parsed top-level elements.
    pub fn new(elements: &[Hir]) -> Result<LinePlan, String> {
        let whole = Hir::concat(elements.to_vec());
        if cost(&whole) > REGEX_COST_LIMIT {
            return Err("too complex: bounded repetitions too large".to_string());
        }
        let pattern = whole.to_string();
        let (first_word, _) = edge_chars(&whole, true);
        let (last_word, _) = edge_chars(&whole, false);
        let source = format!(
            "{}(?:{pattern}){}",
            if first_word { r"\b{start-half}" } else { "" },
            if last_word { r"\b{end-half}" } else { "" },
        );
        // `elements` come from the case-insensitive parse: their classes are
        // folded already, so folding again (`.`: every Unicode char, a large
        // part of a query's setup) changes nothing
        let build = |source: &str| {
            RegexBuilder::new(source)
                .case_insensitive(false)
                .size_limit(LINE_REGEX_SIZE_LIMIT)
                .dfa_size_limit(LINE_REGEX_SIZE_LIMIT)
                .build()
                .map_err(|e| format!("too complex: {e}"))
        };
        let looks = whole.properties().look_set();
        let requires_start = whole.properties().look_set_prefix().contains(Look::Start);
        let requires_end = whole.properties().look_set_suffix().contains(Look::End);
        let max_words = if requires_start && requires_end {
            crate::search::_line_shape::span(&whole)
                .max_starts()
                .map(|n| n.saturating_add(crate::search::_line_shape::EDGE_MARKER_WORDS))
        } else {
            None
        };
        Ok(LinePlan {
            max_words,
            regex: build_line_regex(&source)?,
            prefilter: build(&without_word_looks(&whole).to_string())?,
            clauses: required_clauses(elements),
            shapes: crate::search::_line_shape::compile(elements),
            starts_line: looks.contains(Look::Start),
            ends_line: looks.contains(Look::End),
            requires_start,
            requires_end,
        })
    }

    /// Otzaria's `LinePlan::edges`: `[0, content start, len, content end]`
    /// of `view`; the content edges stay at the line's edges unless the
    /// pattern is anchored there.
    fn edges(&self, view: &str) -> [usize; 4] {
        let mut edges = [0, 0, view.len(), view.len()];
        if self.starts_line || self.ends_line {
            let content = crate::search::_cross_line::edges::content_range(view);
            // The index keeps `[x]` glued to a word inside that word's term: skip it only spaced.
            let (lead, tail) = (&view[..content.start], &view[content.end..]);
            if self.starts_line && !lead.ends_with(']') {
                edges[1] = content.start;
            }
            if self.ends_line && !tail.starts_with('[') {
                edges[3] = content.end;
            }
        }
        edges
    }

    /// Otzaria's `LinePlan::windows`: the parts of `view` the pattern runs
    /// on: the whole line, and for an anchored pattern also the line without
    /// its edge enumerators, so `\A` and `\z` hold at either edge.
    fn windows(edges: [usize; 4]) -> impl Iterator<Item = std::ops::Range<usize>> {
        [(0, 2), (1, 2), (0, 3), (1, 3)].into_iter().filter_map(move |(s, e)| {
            let fresh = (s == 0 || edges[1] != edges[0]) && (e == 2 || edges[3] != edges[2]);
            (fresh && edges[s] < edges[e]).then(|| edges[s]..edges[e])
        })
    }

    /// True when the line view holds a non-empty match.
    pub fn is_match(&self, view: &str) -> bool {
        Self::windows(self.edges(view)).any(|w| {
            let part = &view[w];
            self.prefilter.is_match(part) && self.regex.find_iter(part).any(|m| !m.is_empty())
        })
    }

    /// Byte ranges of the non-empty matches in `view`, without overlaps
    /// (Otzaria's `LinePlan::find`).
    pub fn find(&self, view: &str) -> Vec<std::ops::Range<usize>> {
        use std::ops::Range;
        let edges = self.edges(view);
        if edges[0] == edges[1] && edges[2] == edges[3] {
            return self.regex.find_iter(view).filter(|m| !m.is_empty()).map(|m| m.range()).collect();
        }
        // Each match keeps its window, so each anchor can be tested on its
        // own without changing the text a consuming alternative sees.
        let mut found: Vec<(Range<usize>, Range<usize>)> = Self::windows(edges)
            .flat_map(|w| {
                self.regex
                    .find_iter(&view[w.clone()])
                    .filter(|m| !m.is_empty())
                    .map(move |m| (w.start + m.start()..w.start + m.end(), w.clone()))
            })
            .collect();
        let padded = format!("\n{view}\n");
        // True when the match `r` found in window `w` needs the anchor on
        // that side: the same search with only that absolute anchor disabled
        // (a sentinel line break past the window edge; the span keeps the
        // match inside the window) does not find it.
        let depends_on = |r: &Range<usize>, w: &Range<usize>, start: bool| {
            if (start && self.requires_start) || (!start && self.requires_end) {
                return true;
            }
            let m = if start {
                self.regex
                    .find(Input::new(&padded[..w.end + 1]).span(r.start + 1..w.end + 1))
                    .map(|m| m.start() - 1..m.end() - 1)
            } else {
                self.regex
                    .find(Input::new(&padded[w.start + 1..]).span(r.start - w.start..w.end - w.start))
                    .map(|m| w.start + m.start()..w.start + m.end())
            };
            m.as_ref() != Some(r)
        };
        // Prefer the content edge only over matches depending on the SAME anchor.
        if edges[1] > 0 && found.iter().any(|(r, w)| r.start == edges[1] && depends_on(r, w, true)) {
            found.retain(|(r, w)| r.start >= edges[1] || !depends_on(r, w, true));
        }
        if edges[3] < edges[2] && found.iter().any(|(r, w)| r.end == edges[3] && depends_on(r, w, false)) {
            found.retain(|(r, w)| r.end <= edges[3] || !depends_on(r, w, false));
        }
        // The windows overlap: keep the leftmost, longest match of each place.
        found.sort_by_key(|(r, _)| (r.start, std::cmp::Reverse(r.end)));
        let mut end = 0;
        found.retain(|(r, _)| {
            let keep = r.start >= end;
            if keep {
                end = r.end;
            }
            keep
        });
        found.into_iter().map(|(range, _)| range).collect()
    }

    /// The matches of `source` (a line's text, markup included) as UTF-16
    /// `(start, end)` ranges into it; empty when the line does not match.
    /// `view` is scratch space, reused across lines.
    pub fn match_ranges(&self, source: &str, view: &mut LineView) -> Vec<(u32, u32)> {
        view.fill(source, false);
        if !self.is_match(&view.text) {
            return Vec::new();
        }
        view.fill(source, true);
        self.find(&view.text).iter().map(|r| view.source_range(r)).collect()
    }
}

/// Otzaria's `build_line_regex`: the same meta engine and limits as
/// `regex::RegexBuilder`, with bounded search inputs exposed so disabling an
/// anchor cannot let a consuming alternative eat the sentinel.
fn build_line_regex(source: &str) -> Result<LineRegex, String> {
    LineRegex::builder()
        .configure(
            LineRegex::config()
                .match_kind(regex_automata::MatchKind::LeftmostFirst)
                .utf8_empty(true)
                .nfa_size_limit(Some(LINE_REGEX_SIZE_LIMIT))
                .hybrid_cache_capacity(LINE_REGEX_SIZE_LIMIT),
        )
        // the source is a printed folded Hir ([`LinePlan::new`]): no second fold
        .syntax(regex_automata::util::syntax::Config::new().case_insensitive(false).utf8(true))
        .build(source)
        .map_err(|e| format!("too complex: {e}"))
}

fn without_word_looks(hir: &Hir) -> Hir {
    match hir.kind() {
        HirKind::Look(look) if !matches!(look, Look::Start | Look::End) => Hir::empty(),
        HirKind::Repetition(rep) => {
            Hir::repetition(Repetition { sub: Box::new(without_word_looks(&rep.sub)), ..rep.clone() })
        }
        HirKind::Capture(capture) => without_word_looks(&capture.sub),
        HirKind::Concat(subs) => Hir::concat(subs.iter().map(without_word_looks).collect()),
        HirKind::Alternation(subs) => Hir::alternation(subs.iter().map(without_word_looks).collect()),
        _ => hir.clone(),
    }
}

/// Otzaria's `WORD_CLASS` (`\w`).
fn word_class() -> &'static regex_syntax::hir::ClassUnicode {
    static W: std::sync::OnceLock<regex_syntax::hir::ClassUnicode> = std::sync::OnceLock::new();
    W.get_or_init(|| match regex_syntax::parse(r"\w").map(Hir::into_kind) {
        Ok(HirKind::Class(Class::Unicode(class))) => class,
        _ => regex_syntax::hir::ClassUnicode::empty(),
    })
}

/// Otzaria's `edge_chars`: whether the first (or last) character of a match
/// can be a word character, and whether a match can be empty there.
fn edge_chars(hir: &Hir, first: bool) -> (bool, bool) {
    match hir.kind() {
        HirKind::Empty | HirKind::Look(_) => (false, true),
        HirKind::Literal(_) => {
            let text = literal_text(hir).unwrap_or_default();
            let c = if first { text.chars().next() } else { text.chars().next_back() };
            (c.is_some_and(is_word_char), false)
        }
        HirKind::Class(Class::Unicode(class)) => {
            let mut word = class.clone();
            word.intersect(word_class());
            (!word.ranges().is_empty(), false)
        }
        HirKind::Class(Class::Bytes(_)) => (true, false),
        HirKind::Repetition(rep) => {
            let (word, empty) = edge_chars(&rep.sub, first);
            (word, empty || rep.min == 0)
        }
        HirKind::Capture(capture) => edge_chars(&capture.sub, first),
        HirKind::Alternation(subs) => subs.iter().fold((false, false), |acc, sub| {
            let (w, e) = edge_chars(sub, first);
            (acc.0 || w, acc.1 || e)
        }),
        HirKind::Concat(subs) => {
            let mut word = false;
            let ordered: Box<dyn Iterator<Item = &Hir>> =
                if first { Box::new(subs.iter()) } else { Box::new(subs.iter().rev()) };
            for sub in ordered {
                let (w, e) = edge_chars(sub, first);
                word |= w;
                if !e {
                    return (word, false);
                }
            }
            (word, true)
        }
    }
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || is_word_mark(c)
}

/// A view char that continues a term in the scanner: a word char, a quote
/// (inside a term or around it) or a transparent char (dropped inside a
/// term, `.` in `a.b`). Every other view char comes from the same source
/// char, or is the space of a separator, so the scanner ends a word there.
fn continues_term(c: char) -> bool {
    crate::tokenizer::character_classifier::is_word_char(c) || is_quote(c) || is_transparent(c)
}

/// True when every char `hir` can match in the view ends a term in the
/// scanner (a separator the pattern names, such as ` `, `,` or `[ ,]`), at
/// least once: the line has a word boundary there in the index too.
fn ends_terms(hir: &Hir) -> bool {
    match hir.kind() {
        HirKind::Literal(_) => literal_text(hir).is_some_and(|t| !t.is_empty() && !t.chars().any(continues_term)),
        HirKind::Class(Class::Unicode(class)) => {
            !class.ranges().is_empty() && class.ranges().iter().all(|r| !(r.start()..=r.end()).any(continues_term))
        }
        HirKind::Repetition(rep) => rep.min >= 1 && ends_terms(&rep.sub),
        HirKind::Capture(capture) => ends_terms(&capture.sub),
        HirKind::Alternation(subs) => subs.iter().all(ends_terms),
        _ => false,
    }
}

/// The fixed words of the top level (Otzaria's `required_clauses`, with the
/// superset fix of Otzaria PR 66): AND-ed clauses whose candidate terms are
/// guaranteed to name every line the pattern matches. A run of literal
/// chars that continue a term is cut into terms by the index's own scanner;
/// a term is anchored at an edge only where the pattern puts a separator
/// ([`ends_terms`]) right there. A pattern edge or a wildcard leaves the edge
/// open: the line may glue more letters there (`x.ab`, `x"ab`, `\u{00B2}ab`).
/// A top-level group whose every branch is a fixed word contributes their OR.
fn required_clauses(elements: &[Hir]) -> Vec<Vec<Fragment>> {
    fn flush(run: &mut String, left: bool, right: bool, clauses: &mut Vec<Vec<Fragment>>) {
        for fragment in fragments(run, left, right) {
            if !clauses.iter().any(|c| c.len() == 1 && c[0] == fragment) {
                clauses.push(vec![fragment]);
            }
        }
        run.clear();
    }
    let mut clauses: Vec<Vec<Fragment>> = Vec::new();
    let mut run = String::new();
    let mut left_bounded = false;
    for element in elements {
        if let Some(text) = literal_text(element) {
            for c in text.chars() {
                if continues_term(c) {
                    run.push(c);
                } else {
                    flush(&mut run, left_bounded, true, &mut clauses);
                    left_bounded = true;
                }
            }
            continue;
        }
        // a line anchor is a scanner boundary too (Otzaria 7.0.0)
        let bounding = ends_terms(element) || matches!(element.kind(), HirKind::Look(Look::Start | Look::End));
        flush(&mut run, left_bounded, bounding, &mut clauses);
        left_bounded = bounding;
        if !bounding {
            if let Some(any) = alternatives(element) {
                clauses.push(any);
            }
        }
    }
    flush(&mut run, left_bounded, false, &mut clauses);
    clauses
}

/// Otzaria's `alternatives`: the literal branches of a group required at
/// least once, each its longest term, open on both edges.
fn alternatives(hir: &Hir) -> Option<Vec<Fragment>> {
    match hir.kind() {
        HirKind::Repetition(rep) if rep.min >= 1 => alternatives(&rep.sub),
        HirKind::Capture(capture) => alternatives(&capture.sub),
        HirKind::Alternation(subs) => subs
            .iter()
            .map(|sub| {
                let text: String = literal_text(sub)?.chars().map(|c| if continues_term(c) { c } else { ' ' }).collect();
                fragments(&text, false, false).into_iter().max_by_key(|f| f.text.chars().count())
            })
            .collect(),
        _ => None,
    }
}

/// The terms the index makes of `run` (the scanner itself: quotes, `''`,
/// transparent chars, case and marks as in the index), quotes removed (the
/// walk reads quotes zero-width). `left` / `right`: the run is bounded there
/// by a separator; inside the run the scanner's own cuts bound the terms. A
/// term of fewer than two letters narrows nothing; one too long to be
/// indexed is no term at all (its lines come from the long-word flag).
fn fragments(run: &str, left: bool, right: bool) -> Vec<Fragment> {
    let mut words: Vec<(String, bool)> = Vec::new();
    crate::tokenizer::html_tokenizer::scan_with(run, false, |word, span| {
        words.push((word.chars().filter(|c| !is_quote(*c)).collect(), is_indexable_len(span.term_bytes)));
    });
    let last = words.len().saturating_sub(1);
    words
        .into_iter()
        .enumerate()
        .filter(|(_, (text, indexed))| *indexed && text.chars().count() >= 2)
        .map(|(i, (text, _))| Fragment { text, start: left || i > 0, end: right || i < last })
        .collect()
}

/// What the view deletes: the marks the scanner keeps inside a word and
/// strips from its term (nikud, cantillation, combining accents). Maqaf,
/// paseq, sof pasuq and nun hafukha end a word in the scanner, so the view
/// turns them into a space (`cleanLineForSearch` deletes sof pasuq, which
/// would glue two words the index keeps apart).
fn is_dropped_mark(c: char) -> bool {
    is_word_mark(c)
}

/// Otzaria's `is_breaking_tag_name` on the text between `<` and `>`.
pub(crate) fn is_breaking_tag_name(body: &str) -> bool {
    let body = body.strip_prefix('/').unwrap_or(body);
    let len = body.bytes().take_while(u8::is_ascii_alphanumeric).count();
    (1..=10).contains(&len) && BREAKING_TAG_NAMES.iter().any(|name| name.eq_ignore_ascii_case(&body[..len]))
}

/// A line as a line pattern sees it (Otzaria's `LineView`, with the word
/// breaks of the index's scanner, so the candidate terms always name every
/// matching line): markup removed (a tag that ends a word in the scanner and
/// every entity become a space, other tags vanish), nikud and cantillation
/// removed, maqaf, paseq, sof pasuq, nun hafukha and `|` as a space,
/// whitespace collapsed and trimmed, quotes as ASCII, presentation forms
/// decomposed, invisible characters dropped, lowercase. With a map, every
/// byte of `text` knows the UTF-16 range of the source it came from.
/// A part break (U+001F) stays in the view as a char (a separator); with
/// [`Self::set_parts`] (a line of an index of lines built of parts) no tag
/// runs across it, as the index's scanner reads such a line (`scan_parts`).
#[derive(Default, Debug)]
pub struct LineView {
    pub text: String,
    starts: Vec<u32>,
    ends: Vec<u32>,
    parts: bool,
}

impl LineView {
    pub fn of(source: &str, map: bool) -> Self {
        let mut view = LineView::default();
        view.fill(source, map);
        view
    }

    /// The lines filled next are built of parts (`LineFields::text_parts`):
    /// a tag ends at its part's end, as in the index's scanner.
    pub fn set_parts(&mut self, parts: bool) {
        self.parts = parts;
    }

    pub fn fill(&mut self, source: &str, map: bool) {
        self.text.clear();
        self.starts.clear();
        self.ends.clear();
        let bytes = source.as_bytes();
        let mut pending: Option<(u32, u32)> = None;
        let mut has_tag_end = true;
        let mut sup_transparent = false;
        let mut byte = 0usize;
        let mut utf16 = 0u32;
        let units = |text: &str| if map { text.encode_utf16().count() as u32 } else { 0 };
        while byte < bytes.len() {
            let b = bytes[byte];
            if b == b'<' && has_tag_end {
                let rest = &source[byte..];
                // a text of parts: a tag ends within its part (read up to the first of the two
                // alone: a long line has many tags)
                let ends = |b: &u8| *b == b'>' || (self.parts && char::from(*b) == LINE_PART_BREAK);
                let end = rest.as_bytes().iter().position(ends);
                if let Some(close) = end.filter(|&at| rest.as_bytes()[at] == b'>') {
                    let end16 = utf16 + units(&rest[..=close]);
                    if tag_breaks_word(source, byte, byte + close, &mut sup_transparent) {
                        pending = Some(pending.map_or((utf16, end16), |(s, _)| (s, end16)));
                    }
                    byte += close + 1;
                    utf16 = end16;
                    continue;
                }
                has_tag_end = false;
            } else if b == b'&' {
                // As the scanner: an entity (a name of at most 10 units, then
                // `;`) or a bare `&` is a separator, here a space.
                let (mut end, mut unused) = (byte, 0usize);
                skip_entity(bytes, &mut end, &mut unused);
                let end16 = utf16 + units(&source[byte..=end]);
                pending = Some(pending.map_or((utf16, end16), |(s, _)| (s, end16)));
                byte = end + 1;
                utf16 = end16;
                continue;
            }
            if b < 0x80 {
                byte += 1;
                if self.parts && char::from(b) == LINE_PART_BREAK {
                    // a part break: the next part's tags are its own (the
                    // scanner's `scan_parts`); the break stays a char
                    has_tag_end = true;
                    sup_transparent = false;
                }
                if matches!(b, b' ' | b'\t' | b'\n' | b'\r' | 0x0B | 0x0C | b'|') {
                    pending = Some(pending.map_or((utf16, utf16 + 1), |(s, _)| (s, utf16 + 1)));
                } else {
                    self.flush_space(&mut pending, map);
                    self.push(char::from(b.to_ascii_lowercase()), utf16, utf16 + 1, map);
                }
                utf16 += 1;
                continue;
            }
            if !map && b == 0xD7 && bytes.get(byte + 1).is_some_and(|x| (0x90..=0xAA).contains(x)) {
                // a run of Hebrew letters (the bulk of a line): copied as it
                // is, as the char-by-char path below would push each
                self.flush_space(&mut pending, map);
                let mut end = byte + 2;
                while end + 1 < bytes.len() && bytes[end] == 0xD7 && (0x90..=0xAA).contains(&bytes[end + 1]) {
                    end += 2;
                }
                self.text.push_str(&source[byte..end]);
                byte = end;
                continue;
            }
            let c = source[byte..].chars().next().expect("not at the end");
            byte += c.len_utf8();
            let next16 = utf16 + c.len_utf16() as u32;
            if ('\u{05D0}'..='\u{05EA}').contains(&c) {
                self.flush_space(&mut pending, map);
                self.push(c, utf16, next16, map);
            } else if is_dropped_mark(c) {
                // A mark is painted with the letter it sits on.
                if map && pending.is_none() {
                    if let Some(last) = self.text.chars().next_back() {
                        let n = self.ends.len();
                        self.ends[n - last.len_utf8()..].fill(next16);
                    }
                }
            } else if c.is_whitespace() || matches!(c, '\u{05BE}' | '\u{05C0}' | '\u{05C3}' | '\u{05C6}') {
                pending = Some(pending.map_or((utf16, next16), |(s, _)| (s, next16)));
            } else if !is_invisible(c) {
                self.flush_space(&mut pending, map);
                match c {
                    '\u{05F3}' | '\u{2018}' | '\u{2019}' => self.push('\'', utf16, next16, map),
                    '\u{05F4}' | '\u{201C}' | '\u{201D}' => self.push('"', utf16, next16, map),
                    _ => match fold_presentation_form(c) {
                        Some(folded) => {
                            for f in folded.chars().filter(|f| !is_word_mark(*f)) {
                                self.push(f, utf16, next16, map);
                            }
                        }
                        None if c.is_uppercase() => {
                            for l in c.to_lowercase() {
                                self.push(l, utf16, next16, map);
                            }
                        }
                        None => self.push(c, utf16, next16, map),
                    },
                }
            }
            utf16 = next16;
        }
    }

    /// Emits a pending whitespace run as one space, unless the view is still empty.
    fn flush_space(&mut self, pending: &mut Option<(u32, u32)>, map: bool) {
        if let Some((s, e)) = pending.take() {
            if !self.text.is_empty() {
                self.push(' ', s, e, map);
            }
        }
    }

    fn push(&mut self, c: char, start: u32, end: u32, map: bool) {
        self.text.push(c);
        if map {
            self.starts.extend(std::iter::repeat_n(start, c.len_utf8()));
            self.ends.extend(std::iter::repeat_n(end, c.len_utf8()));
        }
    }

    /// The UTF-16 source range of the view's byte range (non-empty; the
    /// view must have been filled with a map).
    pub fn source_range(&self, range: &std::ops::Range<usize>) -> (u32, u32) {
        (self.starts[range.start], self.ends[range.end - 1])
    }
}

/// A line pattern over the whole library (Otzaria's `run_line_search`, as
/// candidates the host's texts decide): see [`LineIndex::line_regex_search`].
pub mod library {
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;

use tantivy::postings::TermInfo;
use tantivy::query::{AllQuery, BooleanQuery, EnableScoring, MatchedTermsSink, Occur, Query, TermScope};
use tantivy::{DocId, Searcher};

use regex_syntax::hir::{Hir, HirKind};

use super::{Fragment, LinePlan};
use crate::index::fm_index::expansion::{expand_by_letters, expand_cores_numbered, NumberedTerm, FM_CORE_MIN_CHARS};
use crate::index::fm_index::FmIndex;
use crate::index::lines::{LineIndex, LINE_FLAG_LONG_WORD};
use crate::search::_line_shape::{infos_in, Atom, SegmentInfos, Terms};
use crate::search::_regex::Letters;
use crate::search::_same_section::{DocRanges, DocSetQuery};
use crate::search::searcher::pool::search_pool;
use crate::search::searcher::{AnyQuery, CancelToken, HitScope, PlacedCollector, SearchResult};
use crate::search::snippets::session::{LineSearch, SnippetSession};
use crate::search::term_expansion::ignore_nikud;
use crate::tokenizer::character_classifier::{is_term_mark, is_term_quote};
use crate::{Error, Result, ResultsOrder, SearchRequest};

/// Otzaria's `FEW_CANDIDATES` rule: once a clause names this few lines, the
/// clauses that walk the whole dictionary are skipped (fewer clauses give
/// more candidates, never fewer matches).
const FEW_POSTINGS: u64 = 10_000;

/// A search with no expansion cap reads a word's terms however common they are up to this many: a
/// term costs memory (its place in the lists), a posting of a long list only its turn.
const TERMS_IN_FULL: usize = 50_000;

/// ... and only while they have at most so many postings for each line the pattern's rarest word
/// names: they are read in a few ns each, a line spared costs the host about 30 us (its text read
/// and matched; issue #72 item 3: 21 s for 649,000 lines).
const POSTINGS_PER_LINE: u64 = 1024;

/// Terms so few are read beside any word: only the blocks at its lines are decoded.
const FEW_TERMS: usize = 8;

/// In one book the dictionary walks of a line pattern take at most so many steps (bytes of terms
/// looked at) for each line of the book, together: a step takes about 80 ns, so all of them about
/// 10 us a line, a third of what a line spared costs the host (the 30 us above). So a small book's
/// search never walks the library's dictionary, and a large book's may.
const STEPS_PER_LINE: u64 = 128;

/// The same for the regex words of a book (`crate::search::_book_regex`), where the lines' texts
/// give the words when the walks do not: such a line is only cut into words, 2.6 us of the engine
/// and about 2 us of the host's read (190,453 lines, measured on Windows). A walk that ends without
/// its words is lost work: this one costs at most 0.3 us a line.
const STEPS_PER_TEXT: u64 = 4;

/// The words of a regex in a book are looked up as for a book of at least so many lines: the 8,192
/// steps take under 1 ms.
pub(crate) const FEW_LINES: u64 = 2048;

/// A term read through the FM sidecar counts as so many steps: its letters, and finding it.
const STEPS_PER_TERM: u64 = 16;

static MOST_TERMS: AtomicUsize = AtomicUsize::new(TERMS_IN_FULL);
static MOST_POSTINGS: AtomicU64 = AtomicU64::new(u64::MAX);

/// Tests only (process-wide): lower what a search with no expansion cap reads of a word in full
/// ([`Bounds`]), so words are left out on a small library.
#[doc(hidden)]
pub fn set_word_bounds_for_tests(terms: usize, postings: u64) {
    MOST_TERMS.store(terms, Ordering::Relaxed);
    MOST_POSTINGS.store(postings, Ordering::Relaxed);
}

/// Which words a search with no expansion cap reads. One past them is left out of the condition
/// (never a part of its terms), so every match stays a candidate.
struct Bounds {
    terms: usize,
    /// The library's lines: a word of fewer postings names fewer lines, whatever its terms.
    lines: u64,
    /// The postings of the pattern's rarest word so far.
    least: Option<u64>,
    /// In one book: the most postings read for its lines ([`POSTINGS_PER_LINE`] of each); else no
    /// bound.
    most: u64,
}

impl Bounds {
    /// Whether a word of so many terms and postings is read. (Once it is not, it is not with more.)
    fn allow(&self, terms: usize, postings: u64) -> bool {
        let is_readable = terms <= self.terms || postings <= self.lines;
        let pays = |least: u64| postings <= least.saturating_mul(POSTINGS_PER_LINE);
        is_readable && (terms <= FEW_TERMS || (postings <= self.most && self.least.is_none_or(pays)))
    }
}

/// The steps the dictionary walks of a search may still take.
struct Steps(AtomicU64);

impl Steps {
    /// `book_lines`: the lines of the one book searched, each worth `per_line` steps; None: no limit.
    fn new(book_lines: Option<u64>, per_line: u64) -> Steps {
        Steps(AtomicU64::new(book_lines.map_or(u64::MAX, |lines| lines.saturating_mul(per_line))))
    }

    fn left(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }

    fn is_spent(&self) -> bool {
        self.left() == 0
    }

    /// (One search's walks run one after the other.)
    fn take(&self, steps: u64) {
        self.0.store(self.left().saturating_sub(steps), Ordering::Relaxed);
    }
}

/// A walk's automaton that counts its steps and matches nothing more once they are spent, so the
/// walk ends.
struct Metered<'a, A> {
    inner: &'a A,
    steps: &'a Steps,
}

impl<A: tantivy_fst::Automaton> tantivy_fst::Automaton for Metered<'_, A> {
    type State = A::State;

    fn start(&self) -> A::State {
        self.inner.start()
    }

    fn is_match(&self, state: &A::State) -> bool {
        self.inner.is_match(state)
    }

    fn can_match(&self, state: &A::State) -> bool {
        !self.steps.is_spent() && self.inner.can_match(state)
    }

    fn will_always_match(&self, state: &A::State) -> bool {
        self.inner.will_always_match(state)
    }

    fn accept(&self, state: &A::State, byte: u8) -> A::State {
        self.steps.take(1);
        self.inner.accept(state, byte)
    }
}

/// The terms of one word of the pattern.
#[derive(Clone)]
struct Words {
    /// (Shared: a clause, an atom and a chain read one set, never a copy of it, issue #55 item 64.)
    terms: Terms,
    /// Their summed doc counts.
    postings: u64,
    /// The expansion cap left some out.
    truncated: bool,
}

/// A walk of the dictionary with no expansion cap.
enum Walked {
    All(BTreeMap<Vec<u8>, SegmentInfos>, u64),
    /// Stopped at so many terms and postings: past the [`Bounds`] (the most there are: out of
    /// [`Steps`]).
    Past(usize, u64),
}

/// A walk that ran out of [`Steps`].
const OUT_OF_STEPS: Walked = Walked::Past(usize::MAX, u64::MAX);

/// A word walked already.
enum Known {
    Read(Words),
    Past(usize, u64),
}

pub(crate) type WordAutomaton = crate::search::term_expansion::ignore_quotes::QuoteFree<super::super::RegexTermAutomaton>;

/// Reads the pattern's words from the dictionary, each once per search.
struct WordReader<'a> {
    index: &'a LineIndex,
    searcher: &'a Searcher,
    sidecars: Option<&'a [Arc<FmIndex>]>,
    cancel: Option<&'a CancelToken>,
    /// The request's expansion cap (0: none).
    cap: usize,
    /// Where the cap counts terms (`SearchRequest::cap_in_scope`).
    scope: Option<TermScope>,
    /// See [`Bounds::most`].
    most: u64,
    steps: Steps,
    /// By (fragment or pattern, start, end).
    known: std::collections::HashMap<(String, bool, bool), Known>,
}

impl WordReader<'_> {
    /// The terms of the words read so far.
    fn terms_kept(&self) -> usize {
        let of = |known: &Known| match known {
            Known::Read(words) => words.terms.len(),
            Known::Past(..) => 0,
        };
        self.known.values().map(of).sum()
    }

    /// `fragment`'s terms. With a cap the best of them, as a wildcard's; without one all, or None
    /// where they are not worth reading beside a word of `least` postings ([`Bounds`]).
    fn fragment(&mut self, fragment: &Fragment, least: Option<u64>) -> Result<Option<Words>> {
        let key = (format!("text {}", fragment.text), fragment.start, fragment.end);
        let automaton = || super::super::fragment_automaton(&fragment.text, fragment.start, fragment.end);
        self.words(key, automaton, WordShape::Text(fragment), least)
    }

    /// The terms of a chain's word, as [`fragment`](Self::fragment).
    fn atom(&mut self, atom: &Atom, least: Option<u64>) -> Result<Option<Words>> {
        if let Some(text) = &atom.text {
            // the word clauses may have read the same fragment
            return self.fragment(&Fragment { text: text.clone(), start: atom.start, end: atom.end }, least);
        }
        let key = (format!("pattern {:?}", atom.pattern), atom.start, atom.end);
        let automaton = || super::super::pattern_automaton(&atom.pattern, atom.start, atom.end);
        let is_whole = atom.start && atom.end;
        let letters = Letters::of(&atom.pattern);
        let shape = WordShape::Pattern {
            letters: Letters { most: letters.most.filter(|_| is_whole), ..letters },
            is_one_length: is_whole && length_of(&atom.pattern).is_some(),
        };
        self.words(key, automaton, shape, least)
    }

    fn words(
        &mut self,
        key: (String, bool, bool),
        automaton: impl Fn() -> std::result::Result<WordAutomaton, String>,
        shape: WordShape<'_>,
        least: Option<u64>,
    ) -> Result<Option<Words>> {
        let bounds = Bounds {
            terms: MOST_TERMS.load(Ordering::Relaxed),
            lines: self.searcher.num_docs().min(MOST_POSTINGS.load(Ordering::Relaxed)),
            least,
            most: self.most,
        };
        let is_capped = self.cap > 0;
        match self.known.get(&key) {
            Some(Known::Read(words)) => {
                let is_read = is_capped || bounds.allow(words.terms.len(), words.postings);
                return Ok(is_read.then(|| words.clone()));
            }
            Some(&Known::Past(terms, postings)) if !bounds.allow(terms, postings) => return Ok(None),
            _ => {}
        }
        let automaton = automaton().map_err(Error::Unsupported)?;
        let found = if is_capped {
            Known::Read(self.best(automaton, shape)?)
        } else {
            let walked = match (shape, self.sidecars) {
                (WordShape::Text(fragment), Some(fms)) if !fragment.start => {
                    self.index.sidecar_terms(&automaton, fragment, self.searcher, fms, self.cancel, &bounds, &self.steps)?
                }
                _ => self.index.walk_terms(&automaton, self.searcher, self.cancel, &bounds, &self.steps)?,
            };
            match walked {
                Walked::All(terms, postings) => Known::Read(Words { terms: Arc::new(terms), postings, truncated: false }),
                Walked::Past(terms, postings) => Known::Past(terms, postings),
            }
        };
        let words = match &found {
            Known::Read(words) => Some(words.clone()),
            Known::Past(..) => None,
        };
        self.known.insert(key, found);
        Ok(words)
    }

    /// The best terms of `automaton` within the cap, one cap over all segments: the wildcard
    /// walk's order (shortest first, then the most lines; the word typed always kept: no
    /// other term that holds it is as short), or the same through the sidecars for a text open at
    /// its start. For a text at a term's start the text alone comes first, then the terms where a
    /// quote follows it, a word edge of the text too, then those where a letter does
    /// ([`after_text`]), in the same walk. The terms of a pattern of many letters are found by their
    /// number of letters, through the sidecars too.
    fn best(&self, automaton: WordAutomaton, shape: WordShape<'_>) -> Result<Words> {
        let text = match shape {
            WordShape::Text(text) => Some(text),
            WordShape::Pattern { .. } => None,
        };
        let pinned = text.map_or_else(Vec::new, |text| ignore_nikud::exact_forms(&text.text));
        let mut found = None;
        // (the sidecar path does not look at the scope)
        if let (Some(fms), None) = (self.sidecars, &self.scope) {
            found = self.best_of_sidecars(&automaton, shape, fms, &pinned)?;
        }
        let (terms, truncated) = match found {
            Some(found) => found,
            None => {
                let by_quote = text.filter(|text| text.start && !text.end && text.text.chars().count() >= FM_CORE_MIN_CHARS);
                let class = by_quote.map(|text| after_text(&text.text));
                // (the text alone comes first in any case)
                let pinned = if class.is_some() { Vec::new() } else { pinned };
                // every match is as long as the others, so shortest first cannot stop before it has
                // seen them all, and has every beginning of them in memory: read in dictionary order,
                // in parts, the order of the best is the same
                let in_order = matches!(shape, WordShape::Pattern { is_one_length: true, .. });
                self.walk_best(automaton, pinned, class, in_order)?
            }
        };
        let postings = terms.values().flatten().map(|(_, info)| u64::from(info.doc_freq)).sum();
        Ok(Words { terms: Arc::new(terms), postings, truncated })
    }

    /// The best terms of a text open at its start, or of an open pattern of many letters, through
    /// the FM sidecars (None: the walk reads the word), and whether there are more.
    fn best_of_sidecars(
        &self,
        automaton: &WordAutomaton,
        shape: WordShape<'_>,
        fms: &[Arc<FmIndex>],
        pinned: &[Vec<u8>],
    ) -> Result<Option<(BTreeMap<Vec<u8>, SegmentInfos>, bool)>> {
        let is_read = match shape {
            WordShape::Text(fragment) => !fragment.start,
            WordShape::Pattern { letters, .. } => letters.find_terms(automaton),
        };
        if !is_read {
            return Ok(None);
        }
        let field = self.index.fields.text;
        let segments = self.searcher.segment_readers();
        let mut inverted = Vec::with_capacity(fms.len());
        for segment in segments {
            inverted.push(segment.inverted_index(field)?);
        }
        let parts: Vec<(&FmIndex, &tantivy::InvertedIndexReader)> =
            fms.iter().zip(&inverted).map(|(fm, inverted)| (&**fm, &**inverted)).collect();
        let accepts = |term: &[u8]| self.index.accepts(automaton, term);
        let marked_terms = self.index.options.keep_marks;
        let found: Option<(Vec<NumberedTerm>, bool)> = match shape {
            WordShape::Text(fragment) => {
                let cores = [fragment.text.clone()];
                expand_cores_numbered(&parts, &accepts, &cores, fragment.end, self.cap, marked_terms, pinned, None, self.cancel, None)?
            }
            WordShape::Pattern { letters, .. } => {
                Some(expand_by_letters(&parts, &accepts, letters, self.cap, marked_terms, self.cancel, None)?)
            }
        };
        let Some((terms, truncated)) = found else {
            return Ok(None);
        };
        let mut read = BTreeMap::new();
        for (term, numbers) in terms {
            let mut infos = SegmentInfos::with_capacity(numbers.len());
            for (part, ord) in numbers {
                let info = inverted[part].terms().term_info_from_ord(ord)?;
                infos.extend(info.map(|info| (segments[part].segment_id(), info)));
            }
            read.insert(term, infos);
        }
        Ok(Some((read, truncated)))
    }

    /// The best terms of `automaton` within the cap in the wildcard walk's order (`class` before
    /// it), `pinned` among them, and whether there are more. `in_order`: the dictionary read in its
    /// order, not shortest first.
    fn walk_best(
        &self,
        automaton: WordAutomaton,
        pinned: Vec<Vec<u8>>,
        class: Option<tantivy::query::ExpansionClass>,
        in_order: bool,
    ) -> Result<(BTreeMap<Vec<u8>, SegmentInfos>, bool)> {
        let marked_terms = self.index.options.keep_marks;
        let segments = self.searcher.segment_readers();
        let plan = ignore_nikud::WeightPlan {
            field: self.index.fields.text,
            sink: None,
            cap: Some(self.cap),
            segments: Some(segments),
            pinned,
            marked_terms,
            mark_free: marked_terms,
            // (a walk with a rank is in dictionary order; one rank for all leaves the order alone)
            rank: in_order.then(|| Arc::new(|_: &[u8]| 0u32) as tantivy::query::ExpansionRank),
            class,
            cancel: self.cancel.map(|cancel| cancel.flag()),
            scope: self.scope.clone(),
        };
        let (found, truncated) = search_pool().install(|| plan.terms(automaton, segments))?;
        CancelToken::check(self.cancel)?;
        let mut terms: BTreeMap<Vec<u8>, SegmentInfos> = BTreeMap::new();
        for (segment, found) in segments.iter().zip(found) {
            for (term, info) in found {
                terms.entry(term).or_default().push((segment.segment_id(), info));
            }
        }
        Ok((terms, truncated))
    }
}

/// What is known of a word's terms before they are read.
#[derive(Clone, Copy)]
enum WordShape<'a> {
    /// They hold this text.
    Text(&'a Fragment),
    /// They have so many letters; `is_one_length`: all of them as many.
    Pattern { letters: Letters, is_one_length: bool },
}

/// The letters of every match of `pattern`, when that is one number.
fn length_of(pattern: &Hir) -> Option<usize> {
    match pattern.kind() {
        HirKind::Empty | HirKind::Look(_) => Some(0),
        HirKind::Literal(text) => std::str::from_utf8(&text.0).ok().map(|text| text.chars().count()),
        HirKind::Class(_) => Some(1),
        HirKind::Repetition(repeated) if repeated.max == Some(repeated.min) => {
            Some(length_of(&repeated.sub)?.saturating_mul(repeated.min as usize))
        }
        HirKind::Repetition(_) => None,
        HirKind::Capture(capture) => length_of(&capture.sub),
        HirKind::Concat(parts) => parts.iter().map(length_of).sum(),
        HirKind::Alternation(parts) => {
            let mut lengths = parts.iter().map(length_of);
            let first = lengths.next()??;
            lengths.all(|length| length == Some(first)).then_some(first)
        }
    }
}

/// The class of a term by what stands right after `text` in it: 0 for the text alone, 1 for a quote
/// and then a letter, 2 for a letter, and for what is not the text. Marks, and quotes inside the text
/// or at the term's end, count as nothing.
fn after_text(text: &str) -> tantivy::query::ExpansionClass {
    let letters: Vec<char> = text.chars().filter(|&c| !is_term_quote(c)).collect();
    Arc::new(move |term: &[u8]| {
        let Ok(term) = std::str::from_utf8(term) else {
            return (2, true);
        };
        let mut left = letters.iter();
        let mut is_after_quote = false;
        for c in term.chars().filter(|&c| !is_term_mark(c)) {
            if is_term_quote(c) {
                is_after_quote = left.as_slice().is_empty();
                continue;
            }
            match left.next() {
                Some(&letter) if letter == c => {}
                None if is_after_quote => return (1, true),
                _ => return (2, true),
            }
        }
        // (a longer term may still be of another class)
        (if left.as_slice().is_empty() { 0 } else { 2 }, false)
    })
}

/// The terms of a line pattern's word, read by the walk that found them.
struct KnownTerms(Terms);

impl tantivy::query::SpanTermSource for KnownTerms {
    fn match_term_infos(&self, reader: &tantivy::SegmentReader) -> tantivy::Result<Vec<TermInfo>> {
        Ok(infos_in(&self.0, reader))
    }

    fn report_terms(&self, reader: &tantivy::SegmentReader) -> tantivy::Result<bool> {
        let id = reader.segment_id();
        Ok(self.0.values().flatten().any(|(own, _)| *own == id))
    }
}

/// Whether `terms` has every term of `some`.
fn has_all(terms: &Terms, some: &Terms) -> bool {
    some.len() <= terms.len() && some.keys().all(|term| terms.contains_key(term))
}

/// What the index says of a pattern ([`LineIndex::line_candidates`]).
struct Narrowed {
    /// None: every line is a candidate.
    query: Option<Box<dyn Query>>,
    /// The expansion cap left out terms the query would name.
    truncated: bool,
    /// The terms read for the pattern's words (for the timing line).
    kept: usize,
}

/// What this process did for terms so far (for the timing line; other searches count too).
struct TermWork {
    nodes: u64,
    settled: u64,
    postings: u64,
}

impl TermWork {
    fn so_far() -> TermWork {
        TermWork {
            nodes: MatchedTermsSink::nodes_walked(),
            settled: MatchedTermsSink::groups_settled(),
            postings: MatchedTermsSink::settling_postings(),
        }
    }
}

impl LineIndex {
    /// Otzaria's line kind of user regex over the library (its
    /// `run_line_search`). How the candidates are chosen: the pattern's
    /// selective fixed words ([`LinePlan::clauses`]) must all be in the line,
    /// and on an index with positions the words must also sit where the
    /// pattern puts them ([`LinePlan::shapes`], `crate::search::_line_shape`:
    /// the pattern compiled into word atoms with bounded position gaps, `^` /
    /// `$` near the line's edges, alternation as an OR). Every line the
    /// pattern matches meets that condition, so the candidates are a superset
    /// of the matches that the index narrows as far as it can (no
    /// word: every line in scope); the host's text check only CONFIRMS them.
    ///
    /// Each word expands as a wildcard does: to the request's
    /// `max_expanded_terms` best terms, and the result is `truncated` when that cut
    /// one. With 0 (no cap) every match is a candidate: a word whose terms are
    /// not worth reading ([`Bounds`]) is left out of the condition, more lines are
    /// left to the host's texts, and nothing is cut.
    ///
    /// A request limited to one book ([`LineIndex::one_book`]) has no cap, whatever it asks
    /// (`max_hits` does not cut it either), and its cost follows the book: words are left out as with 0, and past the [`Steps`] the book's
    /// lines are worth too. With no word left every line of the book is a candidate, as if the
    /// pattern ran on the book's text.
    /// The hits stream in catalog or generation order as CANDIDATES that the host's
    /// texts decide, as an index without positions streams its hits
    /// (`count_needs_text`): the session's locate gives the line's matches or
    /// None, `count_batch` counts the matching lines exactly. Book filters,
    /// position ranges, skip positions, resume and sources apply; the word
    /// options, distance, negative words and phrase alternatives do not (the
    /// whole query is the regex, as Otzaria).
    pub(crate) fn line_regex_search(
        &self,
        pattern: &str,
        request: &SearchRequest,
        peers: &[Arc<LineIndex>],
        cancel: Option<CancelToken>,
    ) -> Result<SearchResult> {
        let plan = Arc::new(crate::search::_regex::parse_line(pattern).map_err(|e| Error::Unsupported(e.to_string()))?);
        let timing = crate::engine_timing();
        let t = std::time::Instant::now();
        let work = timing.then(TermWork::so_far);
        // one snapshot per part, taken once: the search's searcher is these
        // (or their union) and each part's FM sidecar is its own snapshot's
        // (a reload in between must not pair a sidecar with another segment)
        let parts: Vec<(&LineIndex, Searcher)> =
            std::iter::once(self).chain(peers.iter().map(|p| p.as_ref())).map(|i| (i, i.reader.searcher())).collect();
        let searcher = match parts.as_slice() {
            [(_, one)] => one.clone(),
            _ => Searcher::union(&parts.iter().map(|(_, s)| s.clone()).collect::<Vec<_>>())?,
        };
        let scope = self.docs_in_scope(&searcher, HitScope::of(request))?;
        let book_lines = self.one_book(&searcher, request, scope.as_ref())?;
        let docs = scope.as_ref().map(|scope| &scope.docs);
        let Narrowed { query, truncated, kept } =
            self.line_candidates(&plan, request, &searcher, &parts, book_lines, docs, cancel.as_ref())?;
        if timing {
            eprintln!(
                "  [timing] line regex candidates ({}): {:.1} ms",
                if query.is_some() { "narrowed" } else { "every line" },
                t.elapsed().as_secs_f64() * 1000.0
            );
        }
        if let Some(before) = work {
            let now = TermWork::so_far();
            eprintln!(
                "  [timing] line regex words: {kept} terms kept, {} beginnings of terms walked, {} cut groups settled, {} postings read",
                now.nodes - before.nodes,
                now.settled - before.settled,
                now.postings - before.postings
            );
        }
        CancelToken::check(cancel.as_ref())?;
        let query: Box<dyn Query> = query.unwrap_or_else(|| Box::new(AllQuery));
        let collector = PlacedCollector {
            fields: self.fields,
            scope: scope.as_ref().map(|scope| scope.scope.clone()),
            drop_sections: None,
            keep_docs: false,
            after: request.after_position,
            read: self.hits_read.clone(),
            visited: self.docs_visited.clone(),
        };
        let mut session = SnippetSession::for_line_regex(
            LineSearch { plan, term: pattern.trim().into(), parts: self.fields.text_parts },
            request.context_words,
            self.options.keep_marks,
            cancel.clone(),
        );
        session.count_needs_text = true;
        if truncated && request.decline_over_cap {
            return Ok(SearchResult::declined_with(session, Vec::new()));
        }
        let weight: Arc<dyn tantivy::query::Weight> = Arc::from(query.weight(EnableScoring::disabled_from_searcher(&searcher))?);
        // catalog order (Otzaria sorts its line hits by catalogue) or generation
        // order, streamed as a word search's
        let source = self.order_scan(&weight, &searcher, &collector, request, scope.as_ref(), cancel.as_ref())?;
        let notices = if request.order == ResultsOrder::Relevance {
            vec![NOTICE_LINE_REGEX_CATALOG.to_string()]
        } else {
            Vec::new()
        };
        let result = SearchResult::streamed_with(&self.threads, session, source, None, false, true)?;
        Ok(result.with_notices(notices).with_truncated(truncated).keeping_every_hit(book_lines.is_some()))
    }

    /// Otzaria's `candidate_query`: the lines holding every selective clause
    /// (rarest first), plus the lines with a word too long to be a term (no
    /// clause can name it); every line when no clause narrows the search, or
    /// the index has no line flags (a too-long word's lines are unknown).
    /// `book_lines`: [`LineIndex::one_book`] of `request`; `scope`: its docs ([`LineIndex::docs_in_scope`]).
    #[allow(clippy::too_many_arguments)]
    fn line_candidates(
        &self,
        plan: &LinePlan,
        request: &SearchRequest,
        searcher: &Searcher,
        parts: &[(&LineIndex, Searcher)],
        book_lines: Option<u64>,
        scope: Option<&TermScope>,
        cancel: Option<&CancelToken>,
    ) -> Result<Narrowed> {
        // a fragment open at its start reads the FM sidecar (any place in a
        // term) when every part of the search has one; else it walks
        let sidecars = line_sidecars(searcher, parts, cancel)?;
        let mut reader = WordReader {
            index: self,
            searcher,
            sidecars: sidecars.as_deref(),
            cancel,
            cap: if book_lines.is_some() { 0 } else { request.max_expanded_terms },
            scope: scope.filter(|_| request.cap_in_scope).cloned(),
            most: most_postings(book_lines),
            steps: Steps::new(book_lines, STEPS_PER_LINE),
            known: Default::default(),
        };
        let mut truncated = false;
        // prefix walks (a fragment anchored at the term's start) first:
        // once one clause names few lines the costly ones are skipped
        let mut order: Vec<&Vec<Fragment>> = plan.clauses.iter().collect();
        order.sort_by_key(|clause| !clause.iter().all(|f| f.start));
        // each clause's summed doc counts, its terms (none: a fixed word no
        // line holds) and whether the expansion cap cut them
        let mut clauses: Vec<(u64, Terms, bool)> = Vec::new();
        'clauses: for clause in order {
            let cheap = clause.iter().all(|f| f.start);
            let least = clauses.iter().map(|(postings, ..)| *postings).min();
            if !cheap && least.is_some_and(|least| least <= FEW_POSTINGS) {
                break;
            }
            let mut terms = Terms::default();
            let mut postings = 0u64;
            let mut is_cut = false;
            for fragment in clause {
                let Some(found) = reader.fragment(fragment, least)? else {
                    continue 'clauses;
                };
                postings += found.postings;
                is_cut |= found.truncated;
                if terms.is_empty() {
                    terms = found.terms;
                } else {
                    Arc::make_mut(&mut terms).extend(found.terms.iter().map(|(term, infos)| (term.clone(), infos.clone())));
                }
            }
            clauses.push((if terms.is_empty() { 0 } else { postings }, terms, is_cut));
        }
        clauses.sort_by_key(|(postings, ..)| *postings);
        // the words where the pattern puts them (index with positions): an
        // atom open at its start is walked here even when a clause above
        // named few lines and skipped its clause, since the positions need
        // its terms to narrow (`/אמר לו$/`: the words far apart in a line are
        // no candidate); the walk is shared (issue #55 item 63)
        let least = clauses.first().map(|(postings, ..)| *postings);
        let shapes = self.shape_query(plan, &mut reader, least, scope)?;
        let kept = reader.terms_kept();
        let mut must: Vec<(Occur, Box<dyn Query>)> = Vec::new();
        for (_, terms, is_cut) in clauses {
            if terms.is_empty() {
                truncated |= is_cut;
                // a fixed word no line holds: no line matches (save the long words)
                must.push((Occur::Must, Box::new(tantivy::query::EmptyQuery)));
                continue;
            }
            // a clause the positions condition implies (every chain has an
            // atom whose terms are all the clause's: a line the chain names
            // holds one of them) names no line fewer: left out, its postings
            // are not read a second time
            if shapes.as_ref().is_some_and(|shapes| shapes.chains.iter().all(|atoms| atoms.iter().any(|a| has_all(&terms, a)))) {
                continue;
            }
            // (only a clause that limits the hits can have cut any)
            truncated |= is_cut;
            must.push((Occur::Must, self.any_of(terms, scope)));
        }
        if let Some(shapes) = shapes {
            truncated |= shapes.truncated;
            must.push((Occur::Must, shapes.query));
        }
        // a whole-line pattern of few words: lines of at most that many
        // (a fast-field range; long words take a position too)
        let short = match (plan.max_words, self.fields.line_last) {
            (Some(n), Some(field)) => {
                use std::ops::Bound;
                let bound = |v: u64| Bound::Included(tantivy::Term::from_field_u64(field, v));
                Some(Box::new(tantivy::query::RangeQuery::new(bound(0), bound(u64::from(n)))) as Box<dyn Query>)
            }
            _ => None,
        };
        if must.is_empty() {
            return Ok(Narrowed { query: short, truncated: false, kept });
        }
        let narrowed: Box<dyn Query> = Box::new(BooleanQuery::new(must));
        let with_short = |q: Box<dyn Query>| -> Box<dyn Query> {
            match &short {
                Some(range) => Box::new(BooleanQuery::new(vec![(Occur::Must, q), (Occur::Must, range.box_clone())])),
                None => q,
            }
        };
        let query = match long_word_lines(searcher, self.fields.line_flags, &self.long_word_docs)? {
            LongWords::Lines(long) => {
                Some(with_short(Box::new(BooleanQuery::new(vec![(Occur::Should, narrowed), (Occur::Should, Box::new(long))]))))
            }
            LongWords::NoLine => Some(with_short(narrowed)),
            // no flags column: a line's too-long word is unknown, so the
            // fixed words cannot narrow (every line a candidate, or the short ones)
            LongWords::Unknown => return Ok(Narrowed { query: short, truncated: false, kept }),
        };
        Ok(Narrowed { query, truncated, kept })
    }

    /// The pattern's word-position condition ([`LinePlan::shapes`]) as a
    /// query: an OR of [`ShapeQuery`]s, each chain with the terms `reader` gives its atoms and the
    /// gaps, `^` and `$` around them (an atom it gives none is dropped, the gaps around it add
    /// up). None when the index has no positions or some chain keeps
    /// no atom (it bounds nothing); an empty query when no chain can match.
    /// `least`: the postings of the rarest clause. `scope`: the docs asked for (None: all).
    fn shape_query(
        &self,
        plan: &LinePlan,
        reader: &mut WordReader<'_>,
        least: Option<u64>,
        scope: Option<&TermScope>,
    ) -> Result<Option<Shapes>> {
        use crate::search::_line_shape::{without, ShapeQuery};
        if !self.options.positions || plan.shapes.is_empty() {
            return Ok(None);
        }
        let line_last = self.fields.line_last.map(|f| reader.searcher.schema().get_field_name(f).to_string());
        let mut alternatives: Vec<Box<dyn Query>> = Vec::new();
        // the terms of the chains that are one word, wherever it is
        let mut lone = BTreeMap::new();
        let mut chains: Vec<Vec<Terms>> = Vec::new();
        let mut truncated = false;
        for shape in &plan.shapes {
            let whole_lines;
            let shape = if self.fields.text_parts {
                shape
            } else {
                whole_lines = shape.of_whole_lines();
                &whole_lines
            };
            // the words spelled out first (a short walk): the others are read by the rarest so far
            let mut order: Vec<usize> = (0..shape.atoms.len()).collect();
            order.sort_by_key(|&i| (shape.atoms[i].text.is_none(), !shape.atoms[i].start));
            let mut least = least;
            let mut atoms: Vec<Option<Words>> = vec![None; shape.atoms.len()];
            for &i in &order {
                atoms[i] = reader.atom(&shape.atoms[i], least)?;
                if let Some(words) = &atoms[i] {
                    least = Some(least.map_or(words.postings, |least| least.min(words.postings)));
                }
            }
            // (those read before the rarest was known)
            for &i in &order {
                atoms[i] = reader.atom(&shape.atoms[i], least)?;
            }
            if atoms.iter().flatten().any(|words| words.terms.is_empty()) {
                // a word no line holds: this chain matches no line
                continue;
            }
            let keep: Vec<bool> = atoms.iter().map(Option::is_some).collect();
            let Some(kept) = without(shape, &keep) else {
                return Ok(None);
            };
            truncated |= atoms.iter().flatten().any(|words| words.truncated);
            let terms: Vec<Terms> = atoms.into_iter().flatten().map(|words| words.terms).collect();
            if kept.atoms.len() == 1 && kept.start_max.is_none() && kept.end_slack.is_none() {
                // no position to check
                lone.extend(terms[0].iter().map(|(term, infos)| (term.clone(), infos.clone())));
            } else {
                let shape = ShapeQuery {
                    field: self.fields.text,
                    line_last: line_last.clone(),
                    shape: kept,
                    terms: terms.clone(),
                    scope: scope.cloned(),
                    cancel: reader.cancel.cloned(),
                };
                alternatives.push(Box::new(shape));
            }
            chains.push(terms);
        }
        if !lone.is_empty() {
            alternatives.push(self.any_of(Arc::new(lone), scope));
        }
        let query: Box<dyn Query> = match alternatives.len() {
            0 => Box::new(tantivy::query::EmptyQuery),
            1 => alternatives.pop().expect("one"),
            _ => Box::new(BooleanQuery::new(alternatives.into_iter().map(|q| (Occur::Should, q)).collect())),
        };
        Ok(Some(Shapes { query, chains, truncated }))
    }

    /// The lines in `scope` that hold one of `terms`.
    fn any_of(&self, terms: Terms, scope: Option<&TermScope>) -> Box<dyn Query> {
        Box::new(AnyQuery { field: self.fields.text, source: Arc::new(KnownTerms(terms)), scope: scope.cloned() })
    }

    /// Whether `automaton` accepts `term` (marks zero width on an index that keeps them).
    pub(crate) fn accepts(&self, automaton: &WordAutomaton, term: &[u8]) -> bool {
        use crate::search::term_expansion::options_automaton::run;
        if self.options.keep_marks {
            run(&crate::MarkFree::new(automaton), term)
        } else {
            run(automaton, term)
        }
    }

    /// The index terms `automaton` accepts (marks zero width on an index
    /// that keeps them), walking the dictionary, and their summed doc
    /// counts, as far as `bounds` and `steps` go.
    fn walk_terms(
        &self,
        automaton: &WordAutomaton,
        searcher: &Searcher,
        cancel: Option<&CancelToken>,
        bounds: &Bounds,
        steps: &Steps,
    ) -> Result<Walked> {
        let mut found: BTreeMap<Vec<u8>, SegmentInfos> = BTreeMap::new();
        let mut postings = 0u64;
        let mut seen = 0u64;
        for segment in searcher.segment_readers() {
            let inverted = segment.inverted_index(self.fields.text)?;
            let dict = inverted.terms();
            macro_rules! walk {
                ($a:expr) => {{
                    let mut stream = dict.search($a).into_stream()?;
                    while stream.advance() {
                        seen += 1;
                        if seen % 4096 == 0 {
                            CancelToken::check(cancel)?;
                        }
                        // summed over the segments (a term in several counts in each)
                        postings += u64::from(stream.value().doc_freq);
                        let info = (segment.segment_id(), stream.value().clone());
                        match found.get_mut(stream.key()) {
                            Some(infos) => infos.push(info),
                            None => {
                                found.insert(stream.key().to_vec(), vec![info]);
                            }
                        }
                        if !bounds.allow(found.len(), postings) {
                            return Ok(Walked::Past(found.len(), postings));
                        }
                    }
                }};
            }
            if self.options.keep_marks {
                let automaton = crate::MarkFree::new(automaton);
                walk!(Metered { inner: &automaton, steps });
            } else {
                walk!(Metered { inner: automaton, steps });
            }
            if steps.is_spent() {
                return Ok(OUT_OF_STEPS);
            }
        }
        Ok(Walked::All(found, postings))
    }

    /// [`walk_terms`](Self::walk_terms) of `fragment`'s automaton through the FM sidecars, one a
    /// segment: only the terms that hold its text are looked at.
    #[allow(clippy::too_many_arguments)]
    fn sidecar_terms(
        &self,
        automaton: &WordAutomaton,
        fragment: &Fragment,
        searcher: &Searcher,
        sidecars: &[Arc<FmIndex>],
        cancel: Option<&CancelToken>,
        bounds: &Bounds,
        steps: &Steps,
    ) -> Result<Walked> {
        let core = crate::index::fm_index::file::text_form(&fragment.text);
        let mut found: BTreeMap<Vec<u8>, SegmentInfos> = BTreeMap::new();
        let mut postings = 0u64;
        let mut seen = 0u64;
        let mut term = Vec::new();
        for (segment, fm) in searcher.segment_readers().iter().zip(sidecars) {
            let inverted = segment.inverted_index(self.fields.text)?;
            let dict = inverted.terms();
            steps.take(fm.occurrences(&core, fragment.end).saturating_mul(STEPS_PER_TERM));
            if steps.is_spent() {
                return Ok(OUT_OF_STEPS);
            }
            for rowid in fm.find_row_ids(&core, fragment.end) {
                seen += 1;
                if seen % 4096 == 0 {
                    CancelToken::check(cancel)?;
                }
                term.clear();
                let ord = u64::from(rowid) - 1;
                if !dict.ord_to_term(ord, &mut term)? || !self.accepts(automaton, &term) {
                    continue;
                }
                let Some(info) = dict.term_info_from_ord(ord)? else {
                    continue;
                };
                postings += u64::from(info.doc_freq);
                let info = (segment.segment_id(), info);
                match found.get_mut(&term) {
                    Some(infos) => infos.push(info),
                    None => {
                        found.insert(term.clone(), vec![info]);
                    }
                }
                if !bounds.allow(found.len(), postings) {
                    return Ok(Walked::Past(found.len(), postings));
                }
            }
        }
        Ok(Walked::All(found, postings))
    }
}

/// What [`LineIndex::walk_for_book`] found.
pub(crate) struct BookWalk {
    /// The terms of the first words, whole.
    pub(crate) terms: Vec<BTreeSet<Vec<u8>>>,
    /// The steps taken, those of the walk before it too.
    pub(crate) steps: u64,
    /// Why the next word has no terms.
    stopped: Option<Stopped>,
}

/// Where a word's walk ended before its last term.
enum Stopped {
    /// Out of [`Steps`], after so many on this word.
    Steps(u64),
    /// Past the [`Bounds`] at so many terms and postings.
    Bounds(usize, u64),
}

/// See [`Bounds::most`].
fn most_postings(book_lines: Option<u64>) -> u64 {
    book_lines.map_or(u64::MAX, |lines| lines.saturating_mul(POSTINGS_PER_LINE))
}

impl LineIndex {
    /// The terms of `words`, one after the other, as far as looking them up in the whole dictionary
    /// is worth it where the texts of `lines` lines tell them too (within the [`Bounds`] of a line
    /// pattern's words in a book of so many, and [`STEPS_PER_TEXT`]): each answer is whole, and the words
    /// past them have none. Of the terms only those in `docs` (per segment, of the book) are kept:
    /// the others can give no hit, and the search has nothing to read for them.
    ///
    /// `before`: the walk for fewer lines that stopped at the first of `words`. Its steps count too,
    /// and nothing is walked where it is known that this one would stop at that word again.
    pub(crate) fn walk_for_book(
        &self,
        words: &[crate::RegexWord],
        searcher: &Searcher,
        lines: u64,
        docs: &[DocRanges],
        before: Option<&BookWalk>,
        cancel: Option<&CancelToken>,
    ) -> Result<BookWalk> {
        let lines = lines.max(FEW_LINES);
        let bounds = Bounds {
            terms: MOST_TERMS.load(Ordering::Relaxed),
            lines: searcher.num_docs(),
            least: None,
            most: most_postings(Some(lines)),
        };
        let steps = Steps::new(Some(lines), STEPS_PER_TEXT);
        let budget = steps.left();
        steps.take(before.map_or(0, |before| before.steps));
        let mut walk = BookWalk { terms: Vec::new(), steps: 0, stopped: None };
        let stops_again = |stopped: &Stopped| match *stopped {
            Stopped::Steps(taken) => steps.left() <= taken,
            Stopped::Bounds(terms, postings) => !bounds.allow(terms, postings),
        };
        if before.and_then(|before| before.stopped.as_ref()).is_some_and(stops_again) {
            walk.steps = budget - steps.left();
            return Ok(walk);
        }
        for word in words {
            let left = steps.left();
            match self.walk_terms(&word.automaton(), searcher, cancel, &bounds, &steps)? {
                Walked::All(terms, _) => walk.terms.push(self.terms_in(terms, searcher, docs, cancel)?),
                Walked::Past(..) if steps.is_spent() => {
                    walk.stopped = Some(Stopped::Steps(left));
                    break;
                }
                Walked::Past(terms, postings) => {
                    walk.stopped = Some(Stopped::Bounds(terms, postings));
                    break;
                }
            }
        }
        walk.steps = budget - steps.left();
        Ok(walk)
    }

    /// Those of `terms` with a doc in `docs` (per segment): of each one's postings, the block there.
    fn terms_in(
        &self,
        terms: BTreeMap<Vec<u8>, SegmentInfos>,
        searcher: &Searcher,
        docs: &[DocRanges],
        cancel: Option<&CancelToken>,
    ) -> Result<BTreeSet<Vec<u8>>> {
        use rayon::prelude::*;
        let segments = searcher.segment_readers().iter().zip(docs).filter(|(_, docs)| !docs.is_empty());
        let segments: Vec<_> =
            segments.map(|(segment, docs)| Ok((segment.segment_id(), segment.inverted_index(self.fields.text)?, docs))).collect::<Result<_>>()?;
        let is_in = |infos: &SegmentInfos| -> Result<bool> {
            for (id, info) in infos {
                if let Some((_, inverted, docs)) = segments.iter().find(|(own, ..)| own == id) {
                    if tantivy::query::term_in_doc_ranges(inverted, info, docs)? {
                        return Ok(true);
                    }
                }
            }
            Ok(false)
        };
        let terms: Vec<(Vec<u8>, SegmentInfos)> = terms.into_iter().collect();
        let kept = |terms: &[(Vec<u8>, SegmentInfos)]| -> Result<Vec<Vec<u8>>> {
            CancelToken::check(cancel)?;
            let mut kept = Vec::new();
            for (term, infos) in terms {
                if is_in(infos)? {
                    kept.push(term.clone());
                }
            }
            Ok(kept)
        };
        let kept: Vec<Vec<Vec<u8>>> = search_pool().install(|| terms.par_chunks(1024).map(kept).collect::<Result<_>>())?;
        Ok(kept.into_iter().flatten().collect())
    }
}

/// Every searched segment's FM sidecar, aligned with the searcher's
/// segments (each part's from that part's own snapshot, its segment the
/// searcher's segment of the same id); None when a part has more than one
/// segment or no sidecar (the fragments then walk).
fn line_sidecars(searcher: &Searcher, parts: &[(&LineIndex, Searcher)], cancel: Option<&CancelToken>) -> Result<Option<Vec<Arc<FmIndex>>>> {
    let segments = searcher.segment_readers();
    if segments.len() != parts.len() {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(parts.len());
    for ((index, own), segment) in parts.iter().zip(segments) {
        let [mine] = own.segment_readers() else { return Ok(None) };
        if mine.segment_id() != segment.segment_id() {
            return Ok(None);
        }
        let (Some(fm), _) = index.fm_sidecar_for(own, cancel) else { return Ok(None) };
        CancelToken::check(cancel)?;
        out.push(fm);
    }
    Ok(Some(out))
}

/// Notice: a line regex is in catalog order (relevance asked).
pub const NOTICE_LINE_REGEX_CATALOG: &str = "line_regex_catalog_order";

/// The word-position condition of a pattern ([`LineIndex::shape_query`]).
struct Shapes {
    query: Box<dyn Query>,
    /// Each chain's kept atoms' terms (the chains that can match: a line the query names holds, for
    /// every chain it meets, one term of each of that chain's atoms).
    chains: Vec<Vec<Terms>>,
    /// The expansion cap cut an atom's terms.
    truncated: bool,
}

/// The lines with a word too long to be a term ([`long_word_lines`]).
enum LongWords {
    /// None in any segment.
    NoLine,
    /// These, live, per segment.
    Lines(DocSetQuery),
    /// A segment has no flags column: which lines hold one is unknown.
    Unknown,
}

/// A segment's lines flagged as holding a word too long to be a term, by
/// segment: kept on the index that searched them (`LineIndex::long_word_docs`).
pub(crate) type LongWordDocs = std::collections::HashMap<tantivy::index::SegmentId, Arc<Vec<DocId>>>;

/// The docs below `max_doc` whose flags hold the bit `flag`, ascending. Read in blocks: a
/// value with the bit is at least `flag`, so the column names the few docs from there up,
/// whatever higher bits exist, and only their bit is checked one by one. (Public for the tests.)
#[doc(hidden)]
pub fn docs_with_flag(column: &tantivy::columnar::Column<u64>, max_doc: DocId, flag: u64) -> Vec<DocId> {
    const BLOCK: DocId = 16 * 1024;
    let mut found = Vec::new();
    if column.max_value() < flag {
        return found;
    }
    let mut block = Vec::new();
    for start in (0..max_doc).step_by(BLOCK as usize) {
        block.clear();
        column.get_docids_for_value_range(flag..=u64::MAX, start..max_doc.min(start + BLOCK), &mut block);
        found.extend(block.iter().copied().filter(|&doc| column.first(doc).is_some_and(|f| f & flag != 0)));
    }
    found
}

/// The lines with a word too long to be a term (`LINE_FLAG_LONG_WORD`),
/// live, per segment. A segment's flags never change: its flagged docs
/// are read once and kept in `cache` (a few docs per segment; the leading
/// index's, so they go with it); deletes are applied per search.
fn long_word_lines(
    searcher: &Searcher,
    flags: Option<tantivy::schema::Field>,
    cache: &std::sync::Mutex<LongWordDocs>,
) -> Result<LongWords> {
    let mut docs: Vec<Vec<DocId>> = Vec::with_capacity(searcher.segment_readers().len());
    let mut any = false;
    for segment in searcher.segment_readers() {
        let known = cache.lock().unwrap_or_else(|e| e.into_inner()).get(&segment.segment_id()).cloned();
        let flagged = match known {
            Some(flagged) => flagged,
            None => {
                let Ok(column) = crate::index::lines::fast_u64_opt(segment, flags) else {
                    return Ok(LongWords::Unknown);
                };
                let flagged = Arc::new(docs_with_flag(&column, segment.max_doc(), LINE_FLAG_LONG_WORD));
                let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
                if map.len() >= 64 {
                    map.clear(); // segments come and go: keep the map small
                }
                map.insert(segment.segment_id(), flagged.clone());
                flagged
            }
        };
        let alive = segment.alive_bitset();
        let found: Vec<DocId> = flagged.iter().copied().filter(|&doc| alive.is_none_or(|a| a.is_alive(doc))).collect();
        any |= !found.is_empty();
        docs.push(found);
    }
    Ok(if any { LongWords::Lines(DocSetQuery::new(searcher, docs)) } else { LongWords::NoLine })
}
}
}
