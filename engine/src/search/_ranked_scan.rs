//! The relevance order's scan: the hits of a search scored as its scorer finds them, clause by
//! clause ([`tantivy::query::PrunedScan`]), one segment after the other.
//!
//! - [`RankedScan::first_places`]: the best hits alone. Once so many are found, a hit whose score
//!   can't reach the last of them is passed over, mostly without reading its postings.
//! - [`RankedScan::every_hit`]: the same scan with a place for every hit, for the complete order
//!   ([`CompleteOrder`]): run once, when a reader goes past the first places.
//!
//! Both read the segments one after the other: a segment's posting lists, the search's and the
//! score's, are opened when its scan starts and freed when it ends. Between the two scans none is
//! held.
//!
//! The order is [`order::rank_key`]'s, then the catalog position, then the doc order. What a clause
//! scores is in [`crate::search::order`]. Every segment sorts its docs by position
//! (`crate::index::schema`): of docs that score the same, a segment's first comes first.

use std::cell::Cell;
use std::collections::BinaryHeap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rayon::prelude::*;
use tantivy::collector::Collector;
use tantivy::fastfield::AliveBitSet;
use tantivy::query::{FirstPlaces, PrunedScan, Scorer, TieredScore, Weight};
use tantivy::{DocId, DocSet, Score, Searcher, SegmentReader, TERMINATED};

use crate::search::order::{self, LazyOrder, RankScore, ScoreParts, ScorePlan, ScoreSpecs};
use crate::search::searcher::pool::search_pool;
use crate::search::searcher::streamed_hits::{Batch, CrossRun, Source};
use crate::search::searcher::{
    parts_worth, read_to_first, scan_parts, CancelToken, HitScope, OrderGroup, OrderGroups,
    PlacedCollector, PlacedHit, PlacedSegmentCollector, SegmentRanges,
};
use crate::Result;

/// Inclusive doc ranges, sorted and disjoint.
type DocRanges = Vec<(DocId, DocId)>;

/// A segment's scan for the first places reads on one thread until it looked at the places so
/// often (every 1,024 docs passed). Most end before: once the places are taken, a score many hits
/// share needs no more of them. What is left of the others is read in parts, by what they still
/// have to read then.
const LOOKS_ON_ONE_THREAD: u32 = 16;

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
    /// The scorer the walks ran in, until the segment's first scan ([`RankedScan::open`]).
    walked: Mutex<Option<Box<dyn Scorer>>>,
}

/// The posting lists of a segment, which its scans share.
struct Opened {
    /// The search's: a scorer that is not read holds them.
    _held: Mutex<Box<dyn Scorer>>,
    /// The score's.
    parts: ScoreParts,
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

/// Hits with their docs (segment, doc) and scores.
#[derive(Default)]
pub(crate) struct RankedHits {
    pub(crate) hits: Vec<PlacedHit>,
    docs: Vec<(u32, DocId)>,
    scores: Vec<RankScore>,
}

impl RankedHits {
    fn push(&mut self, hit: PlacedHit, doc: (u32, DocId), score: RankScore) {
        self.hits.push(hit);
        self.docs.push(doc);
        self.scores.push(score);
    }

    fn in_doc_order(self) -> RankedHits {
        let mut order: Vec<usize> = (0..self.docs.len()).collect();
        order.sort_unstable_by_key(|&at| self.docs[at]);
        let mut sorted = RankedHits::default();
        for at in order {
            sorted.push(self.hits[at], self.docs[at], self.scores[at]);
        }
        sorted
    }

    /// The hits as they are, for a reader.
    pub(crate) fn batch(self) -> Batch {
        Batch {
            docs: line_docs(&self.hits, &self.docs),
            scores: Some(self.scores.iter().map(|score| score.total()).collect()),
            hits: self.hits,
            windows: None,
        }
    }
}

fn line_docs(hits: &[PlacedHit], docs: &[(u32, DocId)]) -> Vec<(u64, u32, DocId)> {
    let docs = hits.iter().zip(docs);
    docs.map(|(hit, &(ord, doc))| (hit.line_id, ord, doc))
        .collect()
}

/// A search and its score, over every segment with a hit.
pub(crate) struct RankedScan {
    weight: Arc<dyn Weight>,
    specs: ScoreSpecs,
    collector: PlacedCollector,
    segments: Vec<Segment>,
}

impl RankedScan {
    /// `scorers`: each segment's, just built, and the first doc read there. Also the words of the
    /// adjacency boost left to the texts ([`ScoreSpecs::new`]).
    #[allow(clippy::type_complexity)]
    pub(crate) fn new(
        weight: Arc<dyn Weight>,
        searcher: &Searcher,
        collector: PlacedCollector,
        scorers: Vec<(Box<dyn Scorer>, DocId)>,
        plan: &ScorePlan<'_>,
    ) -> Result<(RankedScan, Option<Vec<Vec<String>>>)> {
        let (specs, text_phrase) = ScoreSpecs::new(searcher, plan)?;
        let mut segments = Vec::with_capacity(scorers.len());
        for (ord, (scorer, start)) in (0u32..).zip(scorers) {
            let reader = searcher.segment_reader(ord).clone();
            if scorer.doc() != TERMINATED && start < reader.max_doc() {
                segments.push(Segment {
                    ord,
                    start,
                    first_hit: scorer.doc(),
                    cost: scorer.cost(),
                    to_first: read_to_first(scorer.as_ref(), reader.max_doc()),
                    reader,
                    walked: Mutex::new(Some(scorer)),
                });
            }
        }
        let scan = RankedScan {
            weight,
            specs,
            collector,
            segments,
        };
        Ok((scan, text_phrase))
    }

    /// The posting lists of `segment`, the walks' scorer's where it is still there.
    fn open(&self, segment: &Segment) -> Result<Opened> {
        let held = match segment.walked() {
            Some(scorer) => scorer,
            None => search_pool().install(|| self.weight.scorer(&segment.reader, 1.0))?,
        };
        Ok(Opened {
            _held: Mutex::new(held),
            parts: self.specs.open(&segment.reader)?,
        })
    }

    fn scan(&self, segment: &Segment, opened: &Opened) -> Result<PrunedScan> {
        let hits = self.weight.scorer(&segment.reader, 1.0)?;
        opened.parts.scan(&segment.reader, hits)
    }

    /// The columns and filters of a segment's hits (`scope`: the books and positions).
    fn filter(
        &self,
        segment: &Segment,
        scope: &Option<Arc<HitScope>>,
    ) -> Result<PlacedSegmentCollector> {
        let collector = PlacedCollector {
            scope: scope.clone(),
            ..self.collector.clone()
        };
        Ok(collector.for_segment(segment.ord, &segment.reader)?)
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

    /// The first `size` places, in order (fewer: every hit). `groups`: the base books, then the
    /// others.
    ///
    /// Reads the docs of the clauses that can still bring a hit to a place: every hit until the
    /// places are taken, and as long as one score is as good as another.
    pub(crate) fn first_places(
        &self,
        groups: &OrderGroups,
        size: usize,
        cancel: Option<&CancelToken>,
    ) -> Result<RankedHits> {
        let board = Board {
            size,
            places: Mutex::default(),
        };
        // the segments with the most docs of base books first: once these take the places, the rest
        // is passed over
        let mut segments: Vec<&Segment> = self.segments.iter().collect();
        segments.sort_by_cached_key(|segment| {
            let docs = groups
                .front()
                .map(|group| segment.docs(&group.ranges[segment.ord as usize]));
            let docs = docs.iter().flatten().map(|&(first, last)| last - first);
            std::cmp::Reverse(docs.map(u64::from).sum::<u64>())
        });
        for segment in segments {
            let mut opened = None;
            for (at, group) in groups.iter().enumerate() {
                CancelToken::check(cancel)?;
                self.first_of_group(&board, segment, group, at == 0, &mut opened, cancel)?;
            }
            // (never opened: no hit of it takes a place)
            drop(segment.walked());
        }
        self.placed(board)
    }

    /// Offers `board` the hits of `group` in `segment`, whose posting lists are `opened` for the
    /// first group with a hit that may take a place.
    fn first_of_group(
        &self,
        board: &Board,
        segment: &Segment,
        group: &OrderGroup,
        base_books: bool,
        opened: &mut Option<Opened>,
        cancel: Option<&CancelToken>,
    ) -> Result<()> {
        let docs = segment.docs(&group.ranges[segment.ord as usize]);
        let from = segment.start.max(segment.first_hit);
        let Some(first) = docs.iter().find(|&&(_, last)| last >= from) else {
            return Ok(());
        };
        let from = first.0.max(from);
        // the best its hits could score: the columns are not opened for less than the last place
        // (a group's place among them stands for its base books: it is the same for its hits)
        let bound = self.specs.bound();
        let bar = board.bar(&board.places());
        if bar.is_some_and(|bar| order::rank_key(in_line(bound), base_books) > bar.rank) {
            return Ok(());
        }
        let candidates = |looks: Option<u32>| -> Result<Candidates<'_>> {
            let candidates = Candidates {
                board,
                bar: Cell::new(None),
                base_book: base_books,
                ord: segment.ord,
                max_doc: segment.reader.max_doc(),
                gate: self.gate(segment, &group.scan, cancel)?,
                looks: Cell::new(looks),
            };
            candidates.look();
            Ok(candidates)
        };
        let mut places = candidates(Some(LOOKS_ON_ONE_THREAD))?;
        // (the same score, but a later position)
        if !places.admits(from, bound) {
            return Ok(());
        }
        if opened.is_none() {
            *opened = Some(self.open(segment)?);
        }
        let Some(opened) = opened.as_ref() else {
            return Ok(());
        };
        let mut scan = search_pool().install(|| self.scan(segment, opened))?;
        let left = read(&mut scan, &docs, from, &mut places);
        CancelToken::check(cancel)?;
        if left == TERMINATED {
            return Ok(());
        }
        places.looks.set(None);
        let cost = scan.cost(left, &places);
        let parts = segment.in_parts(&docs, left, cost);
        // the scan so far goes on with the first part
        let Some((first, others)) = parts.split_first() else {
            return Ok(());
        };
        let mut go_on = || {
            read(&mut scan, first, left, &mut places);
        };
        if others.is_empty() {
            go_on();
        } else {
            let part = |docs: &DocRanges| -> Result<()> {
                let mut places = candidates(None)?;
                read(&mut self.scan(segment, opened)?, docs, 0, &mut places);
                Ok(())
            };
            let others = || others.par_iter().try_for_each(part);
            search_pool().install(|| rayon::join(go_on, others)).1?;
        }
        CancelToken::check(cancel)
    }

    /// The hits of the places on `board`.
    fn placed(&self, board: Board) -> Result<RankedHits> {
        let places = board
            .places
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        let mut columns: Vec<Option<PlacedSegmentCollector>> =
            self.segments.iter().map(|_| None).collect();
        let mut ranked = RankedHits::default();
        for (Place { ord, doc, .. }, score) in places.into_sorted_vec() {
            let at = self.segments.partition_point(|segment| segment.ord < ord);
            if columns[at].is_none() {
                columns[at] = Some(self.filter(&self.segments[at], &None)?);
            }
            if let Some(columns) = &columns[at] {
                ranked.push(columns.hit(doc), (ord, doc), score.score());
            }
        }
        let read = ranked.hits.len() as u64;
        self.collector.read.fetch_add(read, Ordering::Relaxed);
        Ok(ranked)
    }

    /// Every hit in doc order, scored. `ranges`: the docs to read of each segment.
    pub(crate) fn every_hit(
        &self,
        ranges: &SegmentRanges,
        cancel: Option<&CancelToken>,
    ) -> Result<RankedHits> {
        let mut all = RankedHits::default();
        for segment in &self.segments {
            CancelToken::check(cancel)?;
            let docs = segment.docs(&ranges[segment.ord as usize]);
            let from = segment.start.max(segment.first_hit);
            let opened = self.open(segment)?;
            let part = |docs: &DocRanges| -> Result<(Vec<PlacedHit>, Vec<DocId>, Vec<RankScore>)> {
                let mut every = EveryHit {
                    gate: self.gate(segment, &self.collector.scope, cancel)?,
                    scores: Vec::new(),
                };
                read(&mut self.scan(segment, &opened)?, docs, 0, &mut every);
                CancelToken::check(cancel)?;
                let (hits, docs) = every.gate.filter.drain();
                Ok((hits, docs, every.scores))
            };
            let parts = segment.in_parts(&docs, from, segment.cost);
            let read = || parts.par_iter().map(part).collect::<Result<Vec<_>>>();
            let parts = search_pool().install(read)?;
            for (hits, docs, scores) in parts {
                all.hits.extend(hits);
                all.docs
                    .extend(docs.into_iter().map(|doc| (segment.ord, doc)));
                all.scores.extend(scores);
            }
        }
        Ok(all)
    }
}

/// Offers `places` the docs of `ranges` from `from` on. Returns the doc it was stopped at, or
/// [`TERMINATED`] at the end.
fn read(
    scan: &mut PrunedScan,
    ranges: &DocRanges,
    from: DocId,
    places: &mut dyn FirstPlaces,
) -> DocId {
    let mut doc = from;
    for &(first, last) in ranges {
        if last < doc {
            continue;
        }
        doc = scan.run(doc.max(first)..last + 1, places);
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

/// A place for every hit.
struct EveryHit<'a> {
    gate: HitGate<'a>,
    scores: Vec<RankScore>,
}

impl FirstPlaces for EveryHit<'_> {
    fn admits(&self, _: DocId, _: TieredScore) -> bool {
        true
    }

    fn keeps(&mut self, doc: DocId) -> bool {
        self.gate.keeps(doc)
    }

    fn offer(&mut self, doc: DocId, score: TieredScore) -> bool {
        self.gate.filter.keep(doc);
        self.scores.push(in_line(score));
        false
    }

    fn is_stopped(&self) -> bool {
        self.gate.is_cancelled()
    }

    fn is_open(&self) -> bool {
        true
    }
}

/// The score of a hit a scan finds.
fn in_line(TieredScore { tier, rest }: TieredScore) -> RankScore {
    RankScore {
        tier,
        rest,
        cross_line: false,
    }
}

/// A hit's place in the order: the better, the less.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct Place {
    rank: (u64, u64),
    position: u64,
    ord: u32,
    doc: DocId,
}

/// The bits of a hit's score (its place is in its key).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct ScoreBits(u32, u32);

impl ScoreBits {
    fn of(score: TieredScore) -> ScoreBits {
        ScoreBits(score.tier.to_bits(), score.rest.to_bits())
    }

    fn score(self) -> RankScore {
        in_line(TieredScore {
            tier: Score::from_bits(self.0),
            rest: Score::from_bits(self.1),
        })
    }
}

/// The first places of a search, filled by all its scans.
struct Board {
    size: usize,
    /// The last of them on top.
    places: Mutex<BinaryHeap<(Place, ScoreBits)>>,
}

impl Board {
    fn places(&self) -> MutexGuard<'_, BinaryHeap<(Place, ScoreBits)>> {
        self.places.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The last place, once all are taken: a further hit has to come before it.
    fn bar(&self, places: &BinaryHeap<(Place, ScoreBits)>) -> Option<Place> {
        let last = places.peek().filter(|_| places.len() == self.size);
        last.map(|&(place, _)| place)
    }
}

/// One scan's hits for a [`Board`].
struct Candidates<'a> {
    board: &'a Board,
    /// The board's when this scan last looked: other scans may have raised it since.
    bar: Cell<Option<Place>>,
    base_book: bool,
    ord: u32,
    max_doc: DocId,
    gate: HitGate<'a>,
    /// The scan stops after so many looks.
    looks: Cell<Option<u32>>,
}

impl Candidates<'_> {
    fn look(&self) {
        self.bar.set(self.board.bar(&self.board.places()));
    }

    fn place(&self, doc: DocId, score: TieredScore) -> Place {
        Place {
            rank: order::rank_key(in_line(score), self.base_book),
            position: self.gate.filter.position(doc),
            ord: self.ord,
            doc,
        }
    }
}

impl FirstPlaces for Candidates<'_> {
    fn admits(&self, doc: DocId, bound: TieredScore) -> bool {
        let Some(bar) = self.bar.get() else {
            return true;
        };
        let rank = order::rank_key(in_line(bound), self.base_book);
        // (the segment's docs after `doc` are on its position or later ones)
        rank < bar.rank || (rank == bar.rank && doc < self.max_doc && self.place(doc, bound) < bar)
    }

    fn keeps(&mut self, doc: DocId) -> bool {
        self.gate.keeps(doc)
    }

    fn offer(&mut self, doc: DocId, score: TieredScore) -> bool {
        let place = self.place(doc, score);
        let before = self.bar.get();
        if before.is_some_and(|bar| place > bar) {
            return false;
        }
        let mut places = self.board.places();
        if self.board.bar(&places).is_none_or(|bar| place < bar) {
            if places.len() == self.board.size {
                places.pop();
            }
            places.push((place, ScoreBits::of(score)));
        }
        let bar = self.board.bar(&places);
        self.bar.set(bar);
        bar != before
    }

    fn is_stopped(&self) -> bool {
        self.look();
        if let Some(looks) = self.looks.get() {
            if looks == 0 {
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

/// Opens the search's cross-line pass.
pub(crate) type OpenCross = Box<dyn FnOnce() -> Result<CrossRun> + Send>;

/// Every hit of a search in relevance order, not read yet.
pub(crate) struct CompleteOrder {
    pub(crate) scan: RankedScan,
    /// The docs to read of each segment.
    pub(crate) ranges: SegmentRanges,
    pub(crate) cross: Option<OpenCross>,
    /// Only hits after this position.
    pub(crate) after: Option<u64>,
    pub(crate) base_books: Vec<u64>,
}

impl CompleteOrder {
    /// Reads and scores every hit, once, and then the cross-line hits, which come after them.
    /// `in_line`: the hits in themselves when all are known already. `first`: the places put in
    /// order at once (0: all). Also whether the texts have to decide some of the cross-line hits.
    pub(crate) fn read(
        self,
        in_line: Option<RankedHits>,
        first: usize,
        cancel: Option<&CancelToken>,
    ) -> Result<(OrderedHits, bool)> {
        let mut all = match in_line {
            Some(hits) => hits.in_doc_order(),
            None => self.scan.every_hit(&self.ranges, cancel)?,
        };
        // (what its walks found is not needed any more)
        drop(self.scan);
        let mut needs_text = false;
        if let Some(open) = self.cross {
            let pairs = open()?.pairs(None, &mut all.hits, cancel)?;
            needs_text = pairs.needs_text;
            for (hit, doc) in pairs.hits {
                if self.after.is_none_or(|after| hit.position > after) {
                    let score = RankScore {
                        cross_line: true,
                        ..Default::default()
                    };
                    all.push(hit, doc, score);
                }
            }
        }
        CancelToken::check(cancel)?;
        let keys = order::rank_keys(&all.hits, &all.scores, &self.base_books);
        let ordered = OrderedHits {
            order: LazyOrder::new(keys, first),
            all,
        };
        Ok((ordered, needs_text))
    }
}

/// Every hit, and their order.
pub(crate) struct OrderedHits {
    all: RankedHits,
    order: LazyOrder,
}

impl OrderedHits {
    /// A source of the places from `at` on.
    pub(crate) fn source(self, at: usize) -> Source {
        let Batch {
            hits, docs, scores, ..
        } = self.all.batch();
        Source::Hits {
            hits,
            docs,
            scores,
            at,
            order: Some(self.order),
        }
    }

    /// The hits, their docs and their scores in order (which was made whole).
    #[allow(clippy::type_complexity)]
    pub(crate) fn sorted(self) -> (Vec<PlacedHit>, Vec<(u32, DocId)>, Vec<Score>) {
        let places = self.order.into_first_places();
        let places = || places.iter().map(|&at| at as usize);
        (
            places().map(|at| self.all.hits[at]).collect(),
            places().map(|at| self.all.docs[at]).collect(),
            places().map(|at| self.all.scores[at].total()).collect(),
        )
    }
}
