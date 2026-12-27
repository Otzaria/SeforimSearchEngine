//! The relevance order's scan: the hits of a search scored as its scorer finds them, clause by
//! clause ([`tantivy::query::PrunedScan`]), one segment after the other.
//!
//! - [`RankedScan::first_places`]: the best hits alone. Once so many are found, a hit whose score
//!   can't reach the last of them is passed over, mostly without reading its postings.
//! - [`RankedScan::every_hit`]: the same scan with a place for every hit, for the complete order
//!   ([`CompleteOrder`]): run once, when a reader goes past the first places.
//!
//! Both read the segments one after the other. A segment's score lists are opened when its scan
//! starts and freed when it ends. The search's lists are opened in every segment by the walks,
//! which come before any score is known; each segment's are held until its turn and freed with the
//! others. Between the two scans none is held.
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
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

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
    parts_worth, scan_parts, CancelToken, HitScope, OrderGroup, OrderGroups, PlacedCollector,
    PlacedHit, PlacedSegmentCollector, SegmentRanges, WalkedScorer,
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

/// A search and its score, over every segment with a hit.
pub(crate) struct RankedScan {
    weight: Arc<dyn Weight>,
    specs: ScoreSpecs,
    collector: PlacedCollector,
    segments: Vec<Segment>,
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
    ) -> Result<Vec<Place>> {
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
            Reverse(docs.map(u64::from).sum::<u64>())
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
        let places = board.places.into_inner();
        Ok(places
            .unwrap_or_else(PoisonError::into_inner)
            .into_sorted_vec())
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
        if bar.is_some_and(|bar| ScoreKey::of(bound).rank(base_books) > bar.rank) {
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

    /// `places`, which are every hit, in doc order.
    fn as_docs(&self, places: &[Place]) -> RankedDocs {
        let mut runs = Vec::new();
        for (at, segment) in self.segments.iter().enumerate() {
            for base_book in [false, true] {
                let own = places.iter().filter(|place| {
                    place.ord == segment.ord && place.rank.base_book() == base_book
                });
                let mut docs: Vec<RankedDoc> = own.map(Place::ranked).collect();
                docs.sort_unstable_by_key(|ranked| ranked.doc);
                runs.push(Run::new(at, segment.ord, base_book, docs));
            }
        }
        RankedDocs::of(runs)
    }

    /// Every hit, scored, in doc order. `ranges`: the docs to read of each segment.
    fn every_hit(
        &self,
        ranges: &SegmentRanges,
        base_books: &FxHashSet<u64>,
        cancel: Option<&CancelToken>,
    ) -> Result<RankedDocs> {
        let mut runs = Vec::new();
        for (at, segment) in self.segments.iter().enumerate() {
            CancelToken::check(cancel)?;
            let docs = segment.docs(&ranges[segment.ord as usize]);
            let from = segment.start.max(segment.first_hit);
            if !docs.iter().any(|&(_, last)| last >= from) {
                drop(segment.walked());
                continue;
            }
            let opened = self.open(segment)?;
            let part = |docs: &DocRanges| -> Result<[Vec<RankedDoc>; 2]> {
                let mut every = EveryHit {
                    gate: self.gate(segment, &self.collector.scope, cancel)?,
                    base_books,
                    docs: Default::default(),
                };
                read(&mut self.scan(segment, &opened)?, docs, 0, &mut every);
                CancelToken::check(cancel)?;
                Ok(every.docs)
            };
            let parts = segment.in_parts(&docs, from, segment.cost);
            let read = || parts.par_iter().map(part).collect::<Result<Vec<_>>>();
            let parts = search_pool().install(read)?;
            drop(opened);
            let (others, based) = parts
                .into_iter()
                .map(|[others, based]| (others, based))
                .unzip();
            runs.push(Run::new(at, segment.ord, false, joined(others)));
            runs.push(Run::new(at, segment.ord, true, joined(based)));
        }
        Ok(RankedDocs::of(runs))
    }
}

/// `parts` one after the other; each is freed when it is copied.
fn joined(mut parts: Vec<Vec<RankedDoc>>) -> Vec<RankedDoc> {
    parts.retain(|part| !part.is_empty());
    if parts.len() == 1 {
        return parts.swap_remove(0);
    }
    let mut all = Vec::with_capacity(parts.iter().map(Vec::len).sum());
    for part in parts {
        all.extend_from_slice(&part);
    }
    all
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
    base_books: &'a FxHashSet<u64>,
    /// The hits of the other books, and those of the base books.
    docs: [Vec<RankedDoc>; 2],
}

impl FirstPlaces for EveryHit<'_> {
    fn admits(&self, _: DocId, _: TieredScore) -> bool {
        true
    }

    fn keeps(&mut self, doc: DocId) -> bool {
        self.gate.keeps(doc)
    }

    fn offer(&mut self, doc: DocId, score: TieredScore) -> bool {
        let base_book =
            !self.base_books.is_empty() && self.base_books.contains(&self.gate.filter.book(doc));
        self.docs[usize::from(base_book)].push(RankedDoc {
            score: ScoreKey::of(score),
            doc,
        });
        false
    }

    fn is_stopped(&self) -> bool {
        self.gate.is_cancelled()
    }

    fn is_open(&self) -> bool {
        true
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
    /// The last of them on top.
    places: Mutex<BinaryHeap<Place>>,
}

impl Board {
    fn places(&self) -> MutexGuard<'_, BinaryHeap<Place>> {
        self.places.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The last place, once all are taken: a further hit has to come before it.
    fn bar(&self, places: &BinaryHeap<Place>) -> Option<Place> {
        let last = places.peek().filter(|_| places.len() == self.size);
        last.copied()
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
            rank: ScoreKey::of(score).rank(self.base_book),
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
        let rank = ScoreKey::of(bound).rank(self.base_book);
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
            places.push(place);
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
        in_line: Option<Vec<Place>>,
        first: usize,
        cancel: Option<&CancelToken>,
    ) -> Result<(OrderedHits, bool)> {
        let base_books: FxHashSet<u64> = self.base_books.iter().copied().collect();
        let mut docs = match in_line {
            Some(places) => self.scan.as_docs(&places),
            None => self.scan.every_hit(&self.ranges, &base_books, cancel)?,
        };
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
            cross.sort_by_key(|(hit, _)| !base_books.contains(&hit.book_id));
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
