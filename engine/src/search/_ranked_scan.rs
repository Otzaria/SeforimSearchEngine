//! The relevance order's scan: the hits of a search scored as its scorer finds them, clause by
//! clause ([`tantivy::query::PrunedScan`]), one segment after the other.
//!
//! - [`CompleteOrder::first_places`]: the best hits alone. Once so many are found, a hit whose score
//!   can't reach the last of them is passed over, mostly without reading its postings.
//! - [`CompleteOrder::read`]: the complete order, when a reader goes past the first places: the same
//!   scan with a place for every hit.
//!
//! Every hit scored on the way to the first places is kept as long as none was passed over. Where
//! the scores never let one be passed over (a phrase: its BM25 bound is not reached) or the hits are
//! few, the complete order is these; where the scan ended because the last place scores the most a
//! hit can, the complete order goes on from there. Then nothing is read twice.
//!
//! Both read the segments one after the other. A segment's score lists are opened when its scan
//! starts and freed when it ends. The search's lists are opened in every segment by the walks,
//! which come before any score is known: the segment's first scan goes on with their scorer, and is
//! held, read or not, as long as others share its lists. Between the two scans none is held.
//! A segment's columns (position, line, book) are opened once a search, whatever scans, parts and
//! readers take them: opening one reads a line of numbers for every 512 docs of the segment.
//!
//! The complete order holds a hit as its doc and its score, 12 bytes ([`RankedDoc`]): its line, its
//! book and its position are read when a reader takes it ([`OrderedHits::next`]).
//!
//! The order is [`Rank`]'s, then the catalog position, then the doc order. What a clause
//! scores is in [`crate::search::order`]. Every segment sorts its docs by position
//! (`crate::index::schema`): of docs that score the same, a segment's first comes first.

use std::cell::{Cell, OnceCell};
use std::cmp::Reverse;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};

use rayon::prelude::*;
use rustc_hash::{FxHashMap, FxHashSet};
use tantivy::collector::Collector;
use tantivy::fastfield::AliveBitSet;
use tantivy::query::{FirstPlaces, PrunedScan, Scorer, TieredScore, Weight};
use tantivy::{DocId, DocSet, Score, Searcher, SegmentReader, TERMINATED};

use crate::search::_cross_line::InLine;
use crate::search::order::{parallel_order, Rank, ScoreKey, ScoreParts, ScorePlan, ScoreSpecs};
use crate::search::searcher::pool::search_pool;
use crate::search::searcher::streamed_hits::{Batch, CrossRun};
use crate::search::searcher::{
    parts_worth, scan_parts, CancelToken, HitScope, OrderGroups, PlacedCollector, PlacedHit,
    PlacedSegmentCollector, SegmentRanges, WalkedScorer, SCAN_PART_MIN_DOCS,
};
use crate::Result;

/// Inclusive doc ranges, sorted and disjoint.
type DocRanges = Vec<(DocId, DocId)>;

/// A segment's scan for the first places starts on one thread, until it looked at the places so
/// often (every 1,024 docs passed), or read the docs of one part of a scan ([`SCAN_PART_MIN_DOCS`]),
/// or the places are taken and no hit can be passed over. Most end before: once the places are
/// taken, a score many hits share needs no more of them. What is left of the others is read in
/// parts, by what they still have to read then.
const LOOKS_ON_ONE_THREAD: u32 = 16;

/// No hit is passed over before so many times the places were found: a search with few more hits
/// than places is read once ([`Candidates::known`]). (Unless the last place scores the most a hit
/// can: then no later hit takes one, and the scan ends there. What it read is kept, and the complete
/// order goes on from that doc.)
const FOUND_PER_PLACE: usize = 2;

/// A segment with a hit.
struct Segment {
    ord: u32,
    reader: SegmentReader,
    /// The first doc read.
    start: DocId,
    /// The search's first hit in the segment, the docs its scorer reads, and how many of them
    /// building one reads.
    first_hit: DocId,
    cost: u64,
    to_first: u64,
    /// The scorer the walks ran in, until the segment's first scan ([`RankedScan::scan`]).
    walked: Mutex<Option<Box<dyn Scorer>>>,
    /// Its columns, once the first scan opened them ([`RankedScan::filter`]).
    columns: OnceLock<PlacedSegmentCollector>,
}

/// The hits to read of a segment: those of the first group of books, of the others, or all.
struct Section<'a> {
    docs: DocRanges,
    /// Their filter: the books and positions.
    scope: &'a Option<Arc<HitScope>>,
    books: Books<'a>,
}

/// Which of a [`Section`]'s hits are of a base book, where these are a group of their own.
#[derive(Clone, Copy)]
enum Books<'a> {
    /// All of them, or none.
    Alike { base_books: bool },
    /// Those of these books.
    Mixed(&'a FxHashSet<u64>),
}

/// Scored hits in doc order: those of the other books, and those of the base books.
type Known = [Vec<RankedDoc>; 2];

/// What is known of the hits of a segment's base books, or of its others.
struct ReadUpTo {
    /// Every hit before `until`, in doc order.
    hits: Vec<RankedDoc>,
    /// [`TERMINATED`]: the whole segment is read.
    until: DocId,
}

impl ReadUpTo {
    /// Adds every hit from `self.until` to `until`.
    fn add(&mut self, hits: Vec<RankedDoc>, until: DocId) {
        if self.hits.is_empty() {
            self.hits = hits;
        } else {
            self.hits.reserve_exact(hits.len());
            self.hits.extend_from_slice(&hits);
        }
        self.until = until;
    }
}

impl Segment {
    fn walked(&self) -> Option<Box<dyn Scorer>> {
        let mut walked = self.walked.lock().unwrap_or_else(PoisonError::into_inner);
        walked.take()
    }

    /// The docs to read of `ranges` (None: of all).
    fn docs(&self, ranges: &Option<DocRanges>) -> DocRanges {
        match ranges {
            Some(ranges) => ranges.clone(),
            None => vec![(0, self.reader.max_doc() - 1)],
        }
    }

    /// The doc up to which a scan of `docs` from `from` on reads about `reads` docs of the clause
    /// that drives it.
    fn end_of(&self, docs: &DocRanges, from: DocId, reads: u64) -> DocId {
        let max_doc = self.reader.max_doc();
        let mut left = u64::from(max_doc) * reads / self.cost.clamp(1, u64::from(max_doc));
        for &(first, last) in docs.iter().filter(|&&(_, last)| last >= from) {
            let first = first.max(from);
            let own = u64::from(last - first) + 1;
            if left < own {
                return first + left as DocId;
            }
            left -= own;
        }
        max_doc
    }

    /// `docs` from `from` on in as many parts as `cost`, the docs a scan of the whole segment would
    /// read, is worth.
    fn in_parts(&self, docs: &DocRanges, from: DocId, cost: u64) -> Vec<DocRanges> {
        let max_doc = self.reader.max_doc();
        let left = docs.iter().filter(|&&(_, last)| last >= from);
        let left: u64 = left
            .map(|&(first, last)| u64::from(last - first.max(from)) + 1)
            .sum();
        let threads = search_pool().current_num_threads();
        let parts = parts_worth(cost, self.to_first, left, max_doc, threads);
        scan_parts(from, max_doc, Some(docs.as_slice()), parts)
            .into_iter()
            .filter_map(|(_, _, part)| part)
            .collect()
    }
}

/// A search and its score, over every segment with a hit.
pub(crate) struct RankedScan {
    weight: Arc<dyn Weight>,
    specs: ScoreSpecs,
    collector: PlacedCollector,
    segments: Vec<Segment>,
    /// What the index's searches had read before (for the timing line).
    visited_before: u64,
}

impl RankedScan {
    /// `scorers`: each segment's. Also the words of the
    /// adjacency boost left to the texts ([`ScoreSpecs::new`]).
    #[allow(clippy::type_complexity)]
    pub(crate) fn new(
        weight: Arc<dyn Weight>,
        searcher: &Searcher,
        collector: PlacedCollector,
        scorers: Vec<WalkedScorer>,
        plan: &ScorePlan<'_>,
    ) -> Result<(RankedScan, Option<Vec<Vec<String>>>)> {
        let (specs, text_phrase) = ScoreSpecs::new(searcher, plan)?;
        let mut segments = Vec::with_capacity(scorers.len());
        for (ord, walked) in (0u32..).zip(scorers) {
            let WalkedScorer {
                scorer,
                start,
                to_first,
            } = walked;
            let reader = searcher.segment_reader(ord).clone();
            if scorer.doc() != TERMINATED && start < reader.max_doc() {
                segments.push(Segment {
                    ord,
                    start,
                    first_hit: scorer.doc(),
                    cost: scorer.cost(),
                    to_first,
                    reader,
                    walked: Mutex::new(Some(scorer)),
                    columns: OnceLock::new(),
                });
            }
        }
        let scan = RankedScan {
            weight,
            specs,
            visited_before: collector.visited.load(Ordering::Relaxed),
            collector,
            segments,
        };
        Ok((scan, text_phrase))
    }

    /// A scan of `segment`: the first goes on with the walks' scorer.
    fn scan(&self, segment: &Segment, parts: &ScoreParts) -> Result<PrunedScan> {
        let hits = match segment.walked() {
            Some(scorer) => scorer,
            None => self.weight.scorer(&segment.reader, 1.0)?,
        };
        parts.scan(&segment.reader, hits)
    }

    /// The columns and filters of a segment's hits (`scope`: the books and positions).
    fn filter(
        &self,
        segment: &Segment,
        scope: &Option<Arc<HitScope>>,
    ) -> Result<PlacedSegmentCollector> {
        let opened = match segment.columns.get() {
            Some(opened) => opened,
            None => {
                let opened = self.collector.for_segment(segment.ord, &segment.reader)?;
                segment.columns.get_or_init(|| opened)
            }
        };
        Ok(opened.within(scope))
    }

    fn gate<'a>(
        &'a self,
        segment: &'a Segment,
        scope: &Option<Arc<HitScope>>,
        cancel: Option<&'a CancelToken>,
    ) -> Result<HitGate<'a>> {
        Ok(HitGate {
            alive: segment.reader.alive_bitset(),
            filter: self.filter(segment, scope)?,
            cancel,
            visited: 0,
            all_visited: &self.collector.visited,
        })
    }

    /// The columns of every segment's hits.
    fn columns(&self) -> Result<Vec<PlacedSegmentCollector>> {
        let segments = self.segments.iter();
        segments
            .map(|segment| self.filter(segment, &None))
            .collect()
    }

    /// The hits of `places`, for a reader.
    pub(crate) fn batch(&self, places: &[Place]) -> Result<Batch> {
        let taken: Vec<(u32, RankedDoc)> = places
            .iter()
            .map(|place| (self.segment_of(place), place.ranked()))
            .collect();
        let lines = Lines {
            columns: self.columns()?,
            ords: self.ords(),
            next: FxHashMap::default(),
        };
        self.count_read(taken.len());
        Ok(lines.batch(&taken))
    }

    fn ords(&self) -> Vec<u32> {
        self.segments.iter().map(|segment| segment.ord).collect()
    }

    fn segment_of(&self, place: &Place) -> u32 {
        self.segments
            .partition_point(|segment| segment.ord < place.ord) as u32
    }

    fn count_read(&self, hits: usize) {
        self.collector
            .read
            .fetch_add(hits as u64, Ordering::Relaxed);
    }
}

/// Reads the hits of one segment, section by section.
struct SegmentReading<'a> {
    scan: &'a RankedScan,
    segment: &'a Segment,
    /// None: every hit is read.
    board: Option<&'a Board>,
    cancel: Option<&'a CancelToken>,
    /// The score's posting lists, once a section may have a hit for the board.
    parts: Option<ScoreParts>,
    /// The last scan and the first doc it did not read ([`TERMINATED`]: its section's end). It goes
    /// on with a section from there on. The search's lists are shared by the scans that are there at
    /// the same time: until the next one is built, it holds them.
    last: Option<(PrunedScan, DocId)>,
}

/// How far a section was read.
struct SectionRead {
    /// Every hit before `until`: where the first was passed over, or the scan ended.
    known: Known,
    until: DocId,
    /// The first doc not read, or [`TERMINATED`].
    left: DocId,
}

impl<'a> SegmentReading<'a> {
    fn new(
        scan: &'a RankedScan,
        segment: &'a Segment,
        board: Option<&'a Board>,
        cancel: Option<&'a CancelToken>,
    ) -> SegmentReading<'a> {
        SegmentReading {
            scan,
            segment,
            board,
            cancel,
            parts: None,
            last: None,
        }
    }

    fn has_bar(&self) -> bool {
        self.board
            .is_some_and(|board| board.bar(&board.taken()).is_some())
    }

    /// Reads the hits of `section` from `from` on. A section of [`Books::Mixed`] is read up to about
    /// where the places are taken: from there on the base books are to be read before the others.
    fn read(&mut self, section: &Section<'a>, from: DocId) -> Result<SectionRead> {
        let (scan, segment, cancel) = (self.scan, self.segment, self.cancel);
        CancelToken::check(cancel)?;
        let Some(first) = section.docs.iter().find(|&&(_, last)| last >= from) else {
            return Ok(SectionRead {
                known: Known::default(),
                until: TERMINATED,
                left: TERMINATED,
            });
        };
        let passed_over = SectionRead {
            known: Known::default(),
            until: from,
            left: TERMINATED,
        };
        let start = from;
        let from = first.0.max(from);
        // the best its hits could score: the columns are not opened for less than the last place
        let bound = scan.specs.bound();
        if let (Some(board), Books::Alike { base_books }) = (self.board, section.books) {
            let bar = board.bar(&board.taken());
            if bar.is_some_and(|bar| ScoreKey::of(bound).rank(base_books) > bar.rank) {
                return Ok(passed_over);
            }
        }
        let skipped = AtomicBool::new(false);
        let board = self.board;
        let candidates = || -> Result<Candidates<'_>> {
            let candidates = Candidates {
                board,
                bar: Cell::new(None),
                books: section.books,
                ord: segment.ord,
                max_doc: segment.reader.max_doc(),
                gate: scan.gate(segment, section.scope, cancel)?,
                known: Some(Known::default()),
                ended: None,
                skipped: &skipped,
                looks: Cell::new(None),
            };
            candidates.look();
            Ok(candidates)
        };
        let mut places = candidates()?;
        // (the same score, but a later position)
        if !places.admits(from, bound) {
            return Ok(passed_over);
        }
        if self.parts.is_none() {
            self.parts = Some(scan.specs.open(&segment.reader)?);
        }
        let Some(parts) = self.parts.as_ref() else {
            return Ok(passed_over);
        };
        let mut hits = match self.last.take_if(|(_, unread)| *unread <= from) {
            Some((last, _)) => last,
            // (the last one is still there)
            None => search_pool().install(|| scan.scan(segment, parts))?,
        };
        let docs = &section.docs;
        let mut left = from;
        if board.is_some() {
            places.looks.set(Some(LOOKS_ON_ONE_THREAD));
            let end = segment.end_of(docs, from, SCAN_PART_MIN_DOCS);
            left = read(&mut hits, docs, from, end, &mut places);
            CancelToken::check(cancel)?;
            places.looks.set(None);
            if let Some(board) = board.filter(|_| crate::engine_timing()) {
                eprintln!(
                    "  [timing] ranked scan, one thread: docs {from}..{left} of {}, {} hits read, {} places at the best score",
                    segment.reader.max_doc(),
                    places.gate.visited,
                    board.at_best()
                );
            }
        }
        let is_known = places.known.is_some();
        let (before, until) = places.take_known(start, left);
        if left == TERMINATED || (places.is_mixed() && self.has_bar()) {
            self.last = Some((hits, left));
            return Ok(SectionRead {
                known: before,
                until,
                left,
            });
        }
        // (what follows is known up to where it was passed over only if this is)
        places.known = is_known.then(Known::default);
        let ranges = segment.in_parts(docs, left, hits.cost(left, &places));
        let mut read_parts: Vec<(Known, DocId)> = Vec::new();
        if let Some((first, others)) = ranges.split_first() {
            // the scan so far goes on with the first part
            let mut first_part = || {
                read(&mut hits, first, left, TERMINATED, &mut places);
            };
            if others.is_empty() {
                first_part();
            } else {
                let part = |docs: &DocRanges| -> Result<(Known, DocId)> {
                    let mut places = candidates()?;
                    let mut hits = scan.scan(segment, parts)?;
                    read(&mut hits, docs, 0, TERMINATED, &mut places);
                    let start = docs.first().map_or(TERMINATED, |&(first, _)| first);
                    Ok(places.take_known(start, TERMINATED))
                };
                let others = || others.par_iter().map(part).collect::<Result<Vec<_>>>();
                read_parts = search_pool()
                    .install(|| rayon::join(first_part, others))
                    .1?;
            }
        }
        CancelToken::check(cancel)?;
        if crate::engine_timing() {
            eprintln!(
                "  [timing] ranked scan: {} parts started, {} hits read by this one, {} by all the search's scans that ended",
                ranges.len(),
                places.gate.visited,
                places.gate.all_visited.load(Ordering::Relaxed) - scan.visited_before
            );
        }
        self.last = Some((hits, TERMINATED));
        read_parts.insert(0, places.take_known(left, TERMINATED));
        // the parts one after the other, as far as nothing is missing between them
        let (mut known, mut until) = (vec![before], until);
        if is_known {
            for (part, end) in read_parts {
                known.push(part);
                until = end;
                if end != TERMINATED {
                    break;
                }
            }
        }
        Ok(SectionRead {
            known: joined(known),
            until,
            left: TERMINATED,
        })
    }
}

/// `parts` one after the other; each is freed when it is copied.
fn joined(parts: Vec<Known>) -> Known {
    let (others, based): (Vec<_>, Vec<_>) = parts
        .into_iter()
        .map(|[others, based]| (others, based))
        .unzip();
    [others, based].map(|mut parts| {
        parts.retain(|part| !part.is_empty());
        if parts.len() == 1 {
            return parts.swap_remove(0);
        }
        let mut all = Vec::with_capacity(parts.iter().map(Vec::len).sum());
        for part in parts {
            all.extend_from_slice(&part);
        }
        all
    })
}

/// Offers `places` the docs of `ranges` in `[from, end)`. Returns the doc it was stopped at, or the
/// first not read, or [`TERMINATED`] when none is left.
fn read(
    scan: &mut PrunedScan,
    ranges: &DocRanges,
    from: DocId,
    end: DocId,
    places: &mut dyn FirstPlaces,
) -> DocId {
    let mut doc = from;
    for &(first, last) in ranges {
        if last < doc {
            continue;
        }
        doc = doc.max(first);
        if doc >= end {
            return doc;
        }
        doc = scan.run(doc..(last + 1).min(end), places);
        if doc <= last {
            return doc;
        }
    }
    TERMINATED
}

/// What every scan asks of a doc the search finds, whatever its score.
struct HitGate<'a> {
    alive: Option<&'a AliveBitSet>,
    filter: PlacedSegmentCollector,
    cancel: Option<&'a CancelToken>,
    visited: u64,
    /// `visited` of all scans.
    all_visited: &'a AtomicU64,
}

impl HitGate<'_> {
    fn keeps(&mut self, doc: DocId) -> bool {
        self.visited += 1;
        self.alive.is_none_or(|alive| alive.is_alive(doc)) && self.filter.admits(doc)
    }

    fn is_cancelled(&self) -> bool {
        self.cancel.is_some_and(CancelToken::is_cancelled)
    }
}

impl Drop for HitGate<'_> {
    fn drop(&mut self) {
        self.all_visited.fetch_add(self.visited, Ordering::Relaxed);
    }
}

/// A hit of a segment, by its doc and its score alone. The better, the less; of hits that score the
/// same, the segment's first.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct RankedDoc {
    score: ScoreKey,
    doc: DocId,
}

/// A hit's place in the order: the better, the less.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Place {
    rank: Rank,
    position: u64,
    ord: u32,
    doc: DocId,
}

impl Place {
    fn ranked(&self) -> RankedDoc {
        RankedDoc {
            score: self.rank.score(),
            doc: self.doc,
        }
    }
}

/// The first places of a search, filled by all its scans.
struct Board {
    size: usize,
    /// The most a hit can score.
    best: ScoreKey,
    taken: Mutex<Taken>,
}

#[derive(Default)]
struct Taken {
    /// The last of them on top.
    places: BinaryHeap<Place>,
    /// The hits found, with those that did not keep a place (not those of a scan that knew the bar).
    found: usize,
}

impl Board {
    fn taken(&self) -> MutexGuard<'_, Taken> {
        self.taken.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The last place, once all are taken and enough hits found, or it scores the most there is
    /// ([`FOUND_PER_PLACE`]): a further hit has to come before it.
    fn bar(&self, taken: &Taken) -> Option<Place> {
        if taken.places.len() < self.size {
            return None;
        }
        let last = taken.places.peek()?;
        let is_enough =
            taken.found >= self.size * FOUND_PER_PLACE || last.rank.score() == self.best;
        is_enough.then_some(*last)
    }

    /// The places taken by hits that score the most there is (for the timing line).
    fn at_best(&self) -> usize {
        let taken = self.taken();
        let places = taken.places.iter();
        places
            .filter(|place| place.rank.score() == self.best)
            .count()
    }

    /// Takes `place` if it is one of the first. Returns the bar.
    fn offer(&self, place: Place) -> Option<Place> {
        let mut taken = self.taken();
        taken.found += 1;
        if taken.places.len() < self.size {
            taken.places.push(place);
        } else if let Some(mut last) = taken.places.peek_mut() {
            if place < *last {
                *last = place;
            }
        }
        self.bar(&taken)
    }
}

/// One scan's hits: for a [`Board`], and all of them as long as none was passed over.
struct Candidates<'a> {
    /// None: every hit is read.
    board: Option<&'a Board>,
    /// The board's when this scan last looked: other scans may have raised it since.
    bar: Cell<Option<Place>>,
    books: Books<'a>,
    ord: u32,
    max_doc: DocId,
    gate: HitGate<'a>,
    /// Every hit so far, until a scan of the section passes one over.
    known: Option<Known>,
    /// The doc from which on none can take a place: the scan ended there.
    ended: Option<DocId>,
    /// Whether one did.
    skipped: &'a AtomicBool,
    /// The scan stops after so many looks, or when the bar is there ([`LOOKS_ON_ONE_THREAD`]).
    looks: Cell<Option<u32>>,
}

impl Candidates<'_> {
    fn look(&self) {
        if let Some(board) = self.board {
            self.bar.set(board.bar(&board.taken()));
        }
    }

    fn place(&self, doc: DocId, score: TieredScore, base_book: bool) -> Place {
        Place {
            rank: ScoreKey::of(score).rank(base_book),
            position: self.gate.filter.position(doc),
            ord: self.ord,
            doc,
        }
    }

    /// Every hit known and the doc they go up to: those of the docs from `start` to `end`, less when
    /// the scan ended before, none when it passed some over.
    fn take_known(&mut self, start: DocId, end: DocId) -> (Known, DocId) {
        match self.known.take() {
            Some(known) => (known, self.ended.unwrap_or(end)),
            None => (Known::default(), start),
        }
    }

    /// Whether the hits are read as one group although the base books come first.
    fn is_mixed(&self) -> bool {
        matches!(self.books, Books::Mixed(_))
    }
}

impl FirstPlaces for Candidates<'_> {
    fn admits(&self, doc: DocId, bound: TieredScore) -> bool {
        let Some(bar) = self.bar.get() else {
            return true;
        };
        // (one of a base book may follow)
        let base_book = match self.books {
            Books::Alike { base_books } => base_books,
            Books::Mixed(_) => true,
        };
        let rank = ScoreKey::of(bound).rank(base_book);
        // (the segment's docs after `doc` are on its position or later ones)
        rank < bar.rank
            || (rank == bar.rank && doc < self.max_doc && self.place(doc, bound, base_book) < bar)
    }

    fn keeps(&mut self, doc: DocId) -> bool {
        self.gate.keeps(doc)
    }

    fn offer(&mut self, doc: DocId, score: TieredScore) -> bool {
        let base_book = match self.books {
            Books::Alike { base_books } => base_books,
            Books::Mixed(base_books) => base_books.contains(&self.gate.filter.book(doc)),
        };
        if self.known.is_some() && self.skipped.load(Ordering::Relaxed) {
            self.known = None;
        }
        if let Some(known) = &mut self.known {
            known[usize::from(base_book)].push(RankedDoc {
                score: ScoreKey::of(score),
                doc,
            });
        }
        let Some(board) = self.board else {
            return false;
        };
        let place = self.place(doc, score, base_book);
        let before = self.bar.get();
        if before.is_some_and(|bar| place > bar) {
            return false;
        }
        let bar = board.offer(place);
        self.bar.set(bar);
        bar != before
    }

    fn skips(&mut self) {
        self.known = None;
        self.skipped.store(true, Ordering::Relaxed);
    }

    fn ends(&mut self, doc: DocId) {
        self.ended.get_or_insert(doc);
    }

    fn is_stopped(&self) -> bool {
        self.look();
        if let Some(looks) = self.looks.get() {
            // (the base books are read before the others then, or nothing can be passed over)
            let is_full = self.bar.get().is_some();
            if looks == 0 || (is_full && (self.is_mixed() || self.known.is_some())) {
                return true;
            }
            self.looks.set(Some(looks - 1));
        }
        self.gate.is_cancelled()
    }

    fn is_open(&self) -> bool {
        self.bar.get().is_none()
    }
}

/// Nothing of `segment` is read.
fn unread(segment: &Segment) -> [ReadUpTo; 2] {
    [(); 2].map(|()| ReadUpTo {
        hits: Vec::new(),
        until: segment.start.max(segment.first_hit),
    })
}

/// Opens the search's cross-line pass.
pub(crate) type OpenCross = Box<dyn FnOnce() -> Result<CrossRun> + Send>;

/// Every hit of a search in relevance order.
pub(crate) struct CompleteOrder {
    pub(crate) scan: RankedScan,
    /// The base books, then the others (one group: there are not both).
    groups: OrderGroups,
    /// The docs to read of each segment, for all of them.
    ranges: SegmentRanges,
    base_books: FxHashSet<u64>,
    cross: Option<OpenCross>,
    /// Only hits after this position.
    after: Option<u64>,
    /// Per segment with a hit: the hits of the other books and those of the base books that
    /// [`first_places`](Self::first_places) read.
    known: Vec<[ReadUpTo; 2]>,
}

impl CompleteOrder {
    pub(crate) fn new(
        scan: RankedScan,
        groups: OrderGroups,
        ranges: SegmentRanges,
        base_books: &[u64],
        cross: Option<OpenCross>,
        after: Option<u64>,
    ) -> CompleteOrder {
        CompleteOrder {
            known: scan.segments.iter().map(unread).collect(),
            scan,
            groups,
            ranges,
            base_books: base_books.iter().copied().collect(),
            cross,
            after,
        }
    }

    /// All hits of `segment`.
    fn whole(&self, segment: &Segment) -> Section<'_> {
        Section {
            docs: segment.docs(&self.ranges[segment.ord as usize]),
            scope: &self.scan.collector.scope,
            books: if self.groups.len() > 1 {
                Books::Mixed(&self.base_books)
            } else {
                Books::Alike { base_books: false }
            },
        }
    }

    /// The hits of the base books in `segment`, or of the others, where these are two groups.
    fn group(&self, segment: &Segment, base_books: bool) -> Section<'_> {
        let group = &self.groups[usize::from(!base_books)];
        Section {
            docs: segment.docs(&group.ranges[segment.ord as usize]),
            scope: &group.scan,
            books: Books::Alike { base_books },
        }
    }

    /// The first `size` places, in order (fewer: every hit).
    ///
    /// Reads the docs of the clauses that can still bring a hit to a place: every hit until the
    /// places are taken, and as long as one score is as good as another.
    pub(crate) fn first_places(
        &mut self,
        size: usize,
        cancel: Option<&CancelToken>,
    ) -> Result<Vec<Place>> {
        let board = Board {
            size,
            best: ScoreKey::of(self.scan.specs.bound()),
            taken: Mutex::default(),
        };
        // the segments with the most docs of base books first: once these take the places, the rest
        // is passed over
        let mut order: Vec<usize> = (0..self.scan.segments.len()).collect();
        order.sort_by_cached_key(|&at| {
            let segment = &self.scan.segments[at];
            let group = self.groups.front();
            let docs = group.map(|group| segment.docs(&group.ranges[segment.ord as usize]));
            let docs = docs.iter().flatten().map(|&(first, last)| last - first);
            Reverse(docs.map(u64::from).sum::<u64>())
        });
        for at in order {
            self.known[at] = self.first_of_segment(&board, &self.scan.segments[at], cancel)?;
        }
        let taken = board.taken.into_inner();
        Ok(taken
            .unwrap_or_else(PoisonError::into_inner)
            .places
            .into_sorted_vec())
    }

    /// Offers `board` the hits of `segment`. Returns those of the other books and those of the base
    /// books up to where one was passed over.
    fn first_of_segment(
        &self,
        board: &Board,
        segment: &Segment,
        cancel: Option<&CancelToken>,
    ) -> Result<[ReadUpTo; 2]> {
        let mut reading = SegmentReading::new(&self.scan, segment, Some(board), cancel);
        let has_groups = self.groups.len() > 1;
        let mut known = unread(segment);
        let mut left = known[0].until;
        // the base books and the others in one scan until the places are taken
        if !has_groups || !reading.has_bar() {
            let read = reading.read(&self.whole(segment), left)?;
            left = read.left;
            for (known, hits) in known.iter_mut().zip(read.known) {
                known.add(hits, read.until);
            }
        }
        if has_groups && left != TERMINATED {
            for base_books in [true, false] {
                // (that scan goes on with the first of them)
                let mut read = reading.read(&self.group(segment, base_books), left)?;
                let known = &mut known[usize::from(base_books)];
                // (else some before were passed over)
                if known.until == left {
                    let own = std::mem::take(&mut read.known[usize::from(base_books)]);
                    known.add(own, read.until);
                }
            }
        }
        // (never read: no hit of it takes a place)
        drop(segment.walked());
        Ok(known)
    }

    /// Every hit, scored, in doc order: those not known yet are read.
    fn every_hit(&mut self, cancel: Option<&CancelToken>) -> Result<RankedDocs> {
        let mut runs = Vec::new();
        let mut all_known = std::mem::take(&mut self.known);
        for (at, segment) in self.scan.segments.iter().enumerate() {
            let mut known = std::mem::replace(&mut all_known[at], unread(segment));
            let mut reading = SegmentReading::new(&self.scan, segment, None, cancel);
            // (nothing is passed over without a board)
            if known[0].until == known[1].until {
                if known[0].until != TERMINATED {
                    let read = reading.read(&self.whole(segment), known[0].until)?;
                    for (known, hits) in known.iter_mut().zip(read.known) {
                        known.add(hits, TERMINATED);
                    }
                }
            } else {
                for (base_books, known) in [false, true].into_iter().zip(&mut known) {
                    let section = self.group(segment, base_books);
                    let mut read = reading.read(&section, known.until)?;
                    let own = std::mem::take(&mut read.known[usize::from(base_books)]);
                    known.add(own, TERMINATED);
                }
            }
            drop(segment.walked());
            let [others, based] = known;
            runs.push(Run::new(at, segment.ord, false, others.hits));
            runs.push(Run::new(at, segment.ord, true, based.hits));
        }
        Ok(RankedDocs::of(runs))
    }

    /// Scores every hit, but those the first places' scans did, and then reads the cross-line hits,
    /// which come after them. `first`: the places put in order at once (0: all). Also whether the
    /// texts have to decide some of the cross-line hits.
    pub(crate) fn read(
        mut self,
        first: usize,
        cancel: Option<&CancelToken>,
    ) -> Result<(OrderedHits, bool)> {
        let mut docs = self.every_hit(cancel)?;
        let mut lines = Lines {
            columns: self.scan.columns()?,
            ords: self.scan.ords(),
            next: FxHashMap::default(),
        };
        let read = self.scan.collector.read.clone();
        // (what its walks found is not needed any more)
        drop(self.scan);
        let (mut cross, mut needs_text) = (Vec::new(), false);
        if let Some(open) = self.cross {
            let pairs = open()?.find(None, InLine::Docs(&docs), cancel)?;
            needs_text = pairs.needs_text;
            let next = pairs.inline_next.iter();
            lines.next = next.map(|hit| (hit.doc, hit.next_line_id)).collect();
            cross = pairs.hits;
            cross.retain(|(hit, _)| self.after.is_none_or(|after| hit.position > after));
            // (they come by position: so they stay within the base books, and within the others)
            cross.sort_by_key(|(hit, _)| !self.base_books.contains(&hit.book_id));
        }
        CancelToken::check(cancel)?;
        docs.sort(first);
        let ordered = OrderedHits {
            docs,
            lines,
            cross: cross.into_iter(),
            read,
        };
        Ok((ordered, needs_text))
    }
}

/// The hits of one segment, of its base books or of the others: with that and their scores alone
/// each has its place among them.
struct Run {
    /// The segment, among those with a hit and in the searcher.
    segment: usize,
    ord: u32,
    base_book: bool,
    /// In doc order; once [`RankedDocs::sort`] ran, the first `sorted` are the best, in order.
    docs: Vec<RankedDoc>,
    sorted: usize,
    /// Those before were taken.
    at: usize,
}

/// A run lets the hits already taken go once these are half of it and at least so many: a result
/// read whole does not hold them twice, here and as lines.
const RELEASE_MIN_HITS: usize = 64 * 1024;

fn sort_docs(docs: &mut [RankedDoc]) {
    if parallel_order(docs.len()) {
        search_pool().install(|| docs.par_sort_unstable());
    } else {
        docs.sort_unstable();
    }
}

impl Run {
    fn new(segment: usize, ord: u32, base_book: bool, docs: Vec<RankedDoc>) -> Run {
        Run {
            segment,
            ord,
            base_book,
            docs,
            sorted: 0,
            at: 0,
        }
    }

    /// The best hit left. Sorts the rest when the first ones are taken.
    fn head(&mut self) -> Option<RankedDoc> {
        if self.at == self.sorted && self.sorted < self.docs.len() {
            sort_docs(&mut self.docs[self.sorted..]);
            self.sorted = self.docs.len();
        }
        self.docs.get(self.at).copied()
    }

    fn release(&mut self) {
        if self.at >= RELEASE_MIN_HITS && self.at * 2 >= self.docs.len() {
            self.docs = self.docs.split_off(self.at);
            self.sorted -= self.at;
            self.at = 0;
        }
    }
}

/// Every in-line hit of a search, in [`Run`]s.
pub(crate) struct RankedDocs {
    runs: Vec<Run>,
}

impl RankedDocs {
    fn of(mut runs: Vec<Run>) -> RankedDocs {
        runs.retain(|run| !run.docs.is_empty());
        RankedDocs { runs }
    }

    /// Whether (segment, doc) is one of them. Before [`sort`](Self::sort).
    pub(crate) fn holds(&self, (ord, doc): (u32, DocId)) -> bool {
        self.runs.iter().filter(|run| run.ord == ord).any(|run| {
            let found = run.docs.binary_search_by_key(&doc, |ranked| ranked.doc);
            found.is_ok()
        })
    }

    /// Puts the hits in order: the first `first` places now (0: all), the others when a reader
    /// takes them.
    fn sort(&mut self, first: usize) {
        for run in &mut self.runs {
            if first == 0 || first >= run.docs.len() {
                sort_docs(&mut run.docs);
                run.sorted = run.docs.len();
            } else {
                run.docs.select_nth_unstable(first - 1);
                run.docs[..first].sort_unstable();
                run.sorted = first;
            }
        }
    }

    /// The next `most` hits in order, each with its segment (among those with a hit).
    fn take(&mut self, most: usize, lines: &Lines) -> Vec<(u32, RankedDoc)> {
        let mut taken = Vec::with_capacity(most.min(self.left()));
        let runs = self.runs.iter_mut().enumerate();
        let heads = runs.filter_map(|(at, run)| Head::of(at, run, lines).map(Reverse));
        let mut heads: BinaryHeap<Reverse<Head<'_>>> = heads.collect();
        while taken.len() < most {
            // the run with the best hit gives its hits up to the next one's
            let Some(Reverse(mut head)) = heads.pop() else {
                break;
            };
            let next = heads.peek();
            let run = &mut self.runs[head.run];
            loop {
                taken.push((run.segment as u32, head.ranked));
                run.at += 1;
                // (before the next head: it may be the first of those not sorted yet)
                if taken.len() == most {
                    break;
                }
                match Head::of(head.run, run, lines) {
                    Some(following) => head = following,
                    None => break,
                }
                if next.is_some_and(|Reverse(next)| head > *next) {
                    heads.push(Reverse(head));
                    break;
                }
            }
        }
        self.runs.iter_mut().for_each(Run::release);
        taken
    }

    fn left(&self) -> usize {
        self.runs.iter().map(|run| run.docs.len() - run.at).sum()
    }
}

/// The best hit left of a run. The better, the less.
struct Head<'a> {
    rank: Rank,
    /// Read when the scores leave it to the positions, once.
    position: OnceCell<u64>,
    segment: usize,
    run: usize,
    ranked: RankedDoc,
    lines: &'a Lines,
}

impl<'a> Head<'a> {
    fn of(at: usize, run: &mut Run, lines: &'a Lines) -> Option<Head<'a>> {
        let ranked = run.head()?;
        Some(Head {
            rank: ranked.score.rank(run.base_book),
            position: OnceCell::new(),
            segment: run.segment,
            run: at,
            ranked,
            lines,
        })
    }

    fn position(&self) -> u64 {
        let columns = &self.lines.columns[self.segment];
        *self
            .position
            .get_or_init(|| columns.position(self.ranked.doc))
    }
}

impl Ord for Head<'_> {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        // (two runs of one segment never have the same rank)
        self.rank
            .cmp(&other.rank)
            .then_with(|| self.position().cmp(&other.position()))
            .then(self.segment.cmp(&other.segment))
    }
}

impl PartialOrd for Head<'_> {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl PartialEq for Head<'_> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other).is_eq()
    }
}

impl Eq for Head<'_> {}

/// Fewer hits than this are read on one thread.
const PARALLEL_LINES_MIN: usize = 16 * 1024;

/// Where the lines of the hits are read.
struct Lines {
    /// Per segment with a hit: its columns, and its place in the searcher.
    columns: Vec<PlacedSegmentCollector>,
    ords: Vec<u32>,
    /// The next line's id of the hits (segment in the searcher, doc) that may go on in it.
    next: FxHashMap<(u32, DocId), u64>,
}

impl Lines {
    fn batch(&self, taken: &[(u32, RankedDoc)]) -> Batch {
        let ord = |segment: u32| self.ords[segment as usize];
        let line = |&(segment, ranked): &(u32, RankedDoc)| {
            let mut hit = self.columns[segment as usize].hit(ranked.doc);
            if !self.next.is_empty() {
                hit.next_line_id = self.next.get(&(ord(segment), ranked.doc)).copied();
            }
            hit
        };
        let hits: Vec<PlacedHit> = if taken.len() >= PARALLEL_LINES_MIN {
            let read = || taken.par_iter().with_min_len(4096).map(line).collect();
            search_pool().install(read)
        } else {
            taken.iter().map(line).collect()
        };
        let docs = hits.iter().zip(taken);
        Batch {
            docs: docs
                .map(|(hit, &(segment, ranked))| (hit.line_id, ord(segment), ranked.doc))
                .collect(),
            scores: Some(
                taken
                    .iter()
                    .map(|(_, ranked)| ranked.score.total())
                    .collect(),
            ),
            hits,
            windows: None,
        }
    }
}

/// Every hit in order: the in-line ones, then the cross-line ones, the base books' first, each by
/// position. These are held as lines: each has its next line, and there is no score.
pub(crate) struct OrderedHits {
    docs: RankedDocs,
    lines: Lines,
    cross: std::vec::IntoIter<(PlacedHit, (u32, DocId))>,
    /// Counts the hits whose lines were read.
    read: Arc<AtomicU64>,
}

impl OrderedHits {
    /// Passes over the next `places`.
    pub(crate) fn skip(&mut self, places: usize) {
        let passed = self.docs.take(places, &self.lines).len();
        self.cross.by_ref().take(places - passed).for_each(drop);
    }

    /// The next `most` hits, and whether they are the last.
    pub(crate) fn next(&mut self, most: usize) -> (Batch, bool) {
        let taken = self.docs.take(most, &self.lines);
        self.read.fetch_add(taken.len() as u64, Ordering::Relaxed);
        let mut batch = self.lines.batch(&taken);
        for (hit, (ord, doc)) in self.cross.by_ref().take(most - taken.len()) {
            batch.hits.push(hit);
            batch.docs.push((hit.line_id, ord, doc));
            batch.scores.get_or_insert_default().push(0.0);
        }
        (batch, self.left() == 0)
    }

    fn left(&self) -> usize {
        self.docs.left() + self.cross.len()
    }

    /// All of them at once, with their docs (segment, doc) and their scores.
    #[allow(clippy::type_complexity)]
    pub(crate) fn all(mut self) -> (Vec<PlacedHit>, Vec<(u32, DocId)>, Vec<Score>) {
        let left = self.left();
        let mut hits = Vec::with_capacity(left);
        let mut docs = Vec::with_capacity(left);
        let mut scores = Vec::with_capacity(left);
        loop {
            let (batch, done) = self.next(RELEASE_MIN_HITS);
            hits.extend(batch.hits);
            docs.extend(batch.docs.into_iter().map(|(_, ord, doc)| (ord, doc)));
            scores.extend(batch.scores.into_iter().flatten());
            if done {
                return (hits, docs, scores);
            }
        }
    }
}
