//! A generic documents index over a host-declared schema ([`crate::index::schema`]).
//!
//! The engine knows nothing about what a document is: the host declares the
//! fields, feeds documents as field values, and searches with a query tree
//! that names its fields. A search returns EVERY match (no cap), with the
//! fast-field values, the positions of the terms and the scores the host
//! asked for. The ranking is the host's: it sends the order, the engine
//! carries it out ([`order`]).

use std::collections::BTreeMap;
use std::fs;
use std::ops::Bound;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tantivy::postings::Postings;
use tantivy::query::{
    AllQuery, BooleanQuery, BoostQuery, ConstScoreQuery, EnableScoring, FuzzyTermQuery, Occur, Query, RangeQuery,
    RegexQuery, TermQuery, TermSetQuery, Weight,
};
use tantivy::schema::{Facet, Field, IndexRecordOption, OwnedValue, TantivyDocument};
use tantivy::tokenizer::{PreTokenizedString, Token};
use tantivy::{DocAddress, DocSet, Index, IndexReader, IndexWriter, ReloadPolicy, Term, TERMINATED};

use crate::index::schema::{FieldSpec, FieldType, ResolvedSchema, SchemaSpec};
use crate::search::searcher::CancelToken;
use crate::{Error, Result};

/// A compact binary batch of documents to add (formerly documents/batch.rs).
mod batch {
    // A compact binary batch of documents to add: each distinct string sent once, field names
    // once per batch, numbers as varints. The host writes it straight from its own values (no
    // value tree, no per-word map); the engine decodes it into the same [`InputValue`]s the
    // wire documents become and adds them through the same path, so a document indexes alike
    // either way.
    //
    // Layout (little-endian; `varint` = unsigned LEB128, `zigzag` = signed LEB128 zigzag):
    // ```text
    // "SDB1"
    // varint string_count, then per string: varint byte_length, UTF-8 bytes
    // varint field_count,  then per field:  varint string index of its name
    // varint doc_count,    then per document:
    //     varint value_count, then per value: varint field index, u8 kind, payload
    //         kind 0 u64     varint
    //         kind 1 i64     zigzag
    //         kind 2 f64     8 bytes
    //         kind 3 string  varint string index
    //         kind 4 tokens  varint string index of the stored text, varint token_count,
    //                        then per token a varint string index (position = its index)
    // ```
    // A field given several values in one document adds each (as a wire array does).

    use super::{DocWriter, HostToken, HostTokens, InputValue};
    use crate::{Error, Result};
    use tantivy::schema::TantivyDocument;

    const MAGIC: &[u8; 4] = b"SDB1";
    const KIND_U64: u8 = 0;
    const KIND_I64: u8 = 1;
    const KIND_F64: u8 = 2;
    const KIND_STR: u8 = 3;
    const KIND_TOKENS: u8 = 4;

    struct Reader<'a> {
        bytes: &'a [u8],
        at: usize,
    }

    fn malformed(what: &str) -> Error {
        Error::Unsupported(format!("document batch: {what}"))
    }

    impl<'a> Reader<'a> {
        fn byte(&mut self) -> Result<u8> {
            let b = *self
                .bytes
                .get(self.at)
                .ok_or_else(|| malformed("ends early"))?;
            self.at += 1;
            Ok(b)
        }

        fn varint(&mut self) -> Result<u64> {
            let mut value = 0u64;
            for shift in (0..64).step_by(7) {
                let b = self.byte()?;
                value |= u64::from(b & 0x7f) << shift;
                if b & 0x80 == 0 {
                    return Ok(value);
                }
            }
            Err(malformed("varint too long"))
        }

        fn index(&mut self, len: usize, what: &str) -> Result<usize> {
            let i = self.varint()? as usize;
            if i < len {
                Ok(i)
            } else {
                Err(malformed(&format!("{what} index {i} out of range")))
            }
        }

        fn take(&mut self, n: usize) -> Result<&'a [u8]> {
            let end = self
                .at
                .checked_add(n)
                .filter(|&e| e <= self.bytes.len())
                .ok_or_else(|| malformed("ends early"))?;
            let slice = &self.bytes[self.at..end];
            self.at = end;
            Ok(slice)
        }
    }

    impl DocWriter {
        /// Adds every document of a batch (layout in this module's docs). Returns how many were
        /// added. The whole batch is decoded first, so a malformed batch adds nothing; a writer
        /// error while adding leaves the documents before it added until a rollback.
        pub fn add_batch(&mut self, bytes: &[u8]) -> Result<usize> {
            let mut r = Reader { bytes, at: 0 };
            if r.take(4)? != MAGIC {
                return Err(malformed("not a document batch (magic)"));
            }
            let string_count = r.varint()? as usize;
            let mut strings: Vec<&str> = Vec::with_capacity(string_count.min(bytes.len()));
            for _ in 0..string_count {
                let n = r.varint()? as usize;
                strings.push(
                    std::str::from_utf8(r.take(n)?).map_err(|_| malformed("a string is not UTF-8"))?,
                );
            }
            let field_count = r.varint()? as usize;
            let mut fields = Vec::with_capacity(field_count.min(bytes.len()));
            for _ in 0..field_count {
                let name = strings[r.index(strings.len(), "string")?];
                let (field, spec) = self.index.schema.field(name)?;
                fields.push((field, spec.clone()));
            }
            let doc_count = r.varint()? as usize;
            // Every document is decoded before any is added: a damaged batch adds nothing.
            let mut docs = Vec::with_capacity(doc_count.min(bytes.len()));
            for _ in 0..doc_count {
                let mut out = TantivyDocument::default();
                let value_count = r.varint()? as usize;
                for _ in 0..value_count {
                    let (field, spec) = &fields[r.index(fields.len(), "field")?];
                    let value = match r.byte()? {
                        KIND_U64 => InputValue::U64(r.varint()?),
                        KIND_I64 => {
                            let z = r.varint()?;
                            InputValue::I64(((z >> 1) as i64) ^ -((z & 1) as i64))
                        }
                        KIND_F64 => {
                            let b = r.take(8)?;
                            InputValue::F64(f64::from_le_bytes(b.try_into().expect("8 bytes")))
                        }
                        KIND_STR => {
                            InputValue::Str(strings[r.index(strings.len(), "string")?].to_owned())
                        }
                        KIND_TOKENS => {
                            let text = strings[r.index(strings.len(), "string")?].to_owned();
                            let n = r.varint()? as usize;
                            let mut tokens = Vec::with_capacity(n.min(bytes.len()));
                            for _ in 0..n {
                                let t = strings[r.index(strings.len(), "string")?];
                                tokens.push(HostToken {
                                    text: t.to_owned(),
                                    position: None,
                                });
                            }
                            InputValue::Tokens(HostTokens { text, tokens })
                        }
                        kind => return Err(malformed(&format!("unknown value kind {kind}"))),
                    };
                    self.add_value(&mut out, *field, spec, value)?;
                }
                docs.push(out);
            }
            if r.at != bytes.len() {
                return Err(malformed("trailing bytes"));
            }
            for doc in docs {
                self.writer.add_document(doc)?;
            }
            Ok(doc_count)
        }
    }


}

/// The order a host asks for its matches in ([`MatchRequest::order`]): the host names the steps,
/// the fields and the words; the engine carries them out on the rows the search found.
///
/// Every step gives a row a number (larger = first), and a row's numbers are packed, most
/// important step first, into one key the rows are sorted by.
///
/// The search runs as without an order. Its steps ask only the rows it found, each segment's in
/// ascending order: a word set's postings (tantivy's `TermLists`) are opened when a row first asks
/// it (of a segment read in parts, before the parts start), from the segment's first found row to its
/// last, once for all steps. A prefix, a pattern, a
/// fuzzy word or a range has one weight for the search and the steps, however often it is asked. A
/// named query ([`NamedQuery`]) is planned once, and tested once per row or window.
///
/// Rows can be left out first ([`LeaveOut`]). All steps, of the rules and of the order, have their
/// place in the one key: those the rules ask are read for every row found, the others for the rows
/// kept, and none twice. A request's flags are steps of one query each, outside the order.
///
/// Where rows stand close together the steps are answered for a window of them at once, as bits
/// ([`Window`]); scattered rows are asked one by one.
///
/// Many rows are read and sorted in parts on the search pool ([`part_rows`]); no result depends on
/// the parts.
pub mod order {
    use std::borrow::Cow;
    use std::ops::Range;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, OnceLock};

    use rayon::prelude::*;
    use rustc_hash::FxHashMap;
    use serde::{Deserialize, Serialize};
    use tantivy::columnar::{Cardinality, Column, ColumnType, MonotonicallyMappableToU64};
    use tantivy::postings::Postings;
    use tantivy::query::{DocUnion, EmptyScorer, EnableScoring, Explanation, Query, Scorer, TermLists, Weight};
    use tantivy::schema::{Field, IndexRecordOption};
    use tantivy::{DocId, DocSet, Score, Searcher, SegmentReader, Term, TinySet};
    use tantivy::{BLOCK_NUM_TINYBITSETS, BLOCK_WINDOW, TERMINATED};

    use super::{bad, batch_terms, place_named, DocIndex, DocQuery, NamedQuery};
    use crate::index::schema::{FieldSpec, FieldType};
    use crate::search::order::smallest_range;
    use crate::search::searcher::pool::search_pool;
    use crate::search::searcher::CancelToken;
    use crate::Result;

    /// A rule that leaves rows out: a row goes when another of its group comes strictly before it.
    /// Rules apply one after the other, each to the rows kept so far.
    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub struct LeaveOut {
        /// Rows equal in all these steps are a group (none: all rows are one).
        #[serde(default)]
        pub group: Vec<OrderStep>,
        /// The order within the group.
        pub by: Vec<OrderStep>,
        /// Only rows this query matches put others out.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub against: Option<DocQuery>,
        /// Rows this query matches are never left out (they do put others out).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub unless: Option<DocQuery>,
    }

    /// One step of an order. Rows a step leaves equal go by the next one, at last by index order.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct OrderStep {
        #[serde(flatten)]
        pub by: OrderBy,
        /// Only the rows this query matches are told apart by the step; every other row is in it as
        /// a row with nothing to show (none of the queries, no value, none of the words): last.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub when: Option<DocQuery>,
    }

    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    #[serde(tag = "by", rename_all = "snake_case")]
    pub enum OrderBy {
        /// By the first of the queries a row matches; rows matching none last.
        FirstOf { queries: Vec<DocQuery> },
        /// By a fast field's (first) value; rows without one last, either way.
        Column {
            field: String,
            #[serde(default)]
            descending: bool,
        },
        /// Rows holding more of the word sets in `field` first.
        Words { field: String, sets: Vec<WordSet> },
        /// By how the words stand in `field`: more of the different words found, then the found
        /// ones in the order given (a word given twice stands there twice), then the smallest
        /// distance from the first to the last of them, each once.
        Closeness { field: String, words: Vec<String> },
    }

    /// Words that count as one: `wanted` occurrences of any of them count, no more. With `when`, only
    /// for the rows that query matches; every other row counts as holding all `wanted`.
    #[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
    pub struct WordSet {
        pub values: Vec<String>,
        #[serde(default = "one")]
        pub wanted: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub when: Option<DocQuery>,
    }

    fn one() -> u32 {
        1
    }

    /// The queries of a search and its steps that are no terms (a prefix, a pattern, a fuzzy word, a
    /// range), equal ones once: a weight walks the dictionary once per segment for all who ask.
    pub(super) struct Others<'a> {
        index: &'a DocIndex,
        queries: Vec<(DocQuery, SharedQuery)>,
    }

    impl<'a> Others<'a> {
        pub(super) fn new(index: &'a DocIndex) -> Others<'a> {
            Others { index, queries: Vec::new() }
        }

        fn place(&mut self, query: &DocQuery) -> Result<usize> {
            if let Some(place) = self.queries.iter().position(|(q, _)| q == query) {
                return Ok(place);
            }
            let shared = SharedQuery { query: self.index.build_query(query)?.into(), weight: Arc::default() };
            self.queries.push((query.clone(), shared));
            Ok(self.queries.len() - 1)
        }

        /// The query on the weight its equals share.
        pub(super) fn query(&mut self, query: &DocQuery) -> Result<Box<dyn Query>> {
            let place = self.place(query)?;
            Ok(Box::new(self.queries[place].1.clone()))
        }
    }

    /// Terms of one field, any of which will do (sorted, each once).
    struct TermSet {
        field: Field,
        terms: Vec<Term>,
        option: IndexRecordOption,
    }

    impl TermSet {
        /// Its lists in the segment, for a reader of `docs` alone.
        fn open(&self, segment: &SegmentReader, docs: Range<DocId>) -> tantivy::Result<TermLists> {
            let inverted = segment.inverted_index(self.field)?;
            let mut infos = Vec::with_capacity(self.terms.len());
            for term in &self.terms {
                infos.extend(inverted.get_term_info(term)?);
            }
            Ok(TermLists::open_within(&inverted, &infos, self.option, segment.max_doc(), docs)?)
        }
    }

    /// A query whose weight is made once, by the first who asks (a capped fuzzy query's walks the
    /// dictionary for it), or before rows are read in parts.
    #[derive(Clone)]
    struct SharedQuery {
        query: Arc<dyn Query>,
        weight: Arc<OnceLock<SharedWeight>>,
    }

    #[derive(Clone)]
    struct SharedWeight(Arc<dyn Weight>);

    impl std::fmt::Debug for SharedQuery {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            std::fmt::Debug::fmt(&self.query, f)
        }
    }

    impl Query for SharedQuery {
        fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
            if self.weight.get().is_none() {
                let _ = self.weight.set(SharedWeight(self.query.weight(scoring)?.into()));
            }
            Ok(Box::new(self.weight.get().expect("set above").clone()))
        }
    }

    impl Weight for SharedWeight {
        fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
            self.0.scorer(segment, boost)
        }

        fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
            self.0.explain(segment, doc)
        }
    }

    /// A query asked of one row at a time, or of a window of rows at once ([`Test::is_bits`]), answered
    /// with as little reading as it takes: the words
    /// from their lists, a fast number field from its column. (tantivy's own boolean scorer looks for
    /// its next match, and holds a cursor per clause; a step asks only of the rows found, and one
    /// cursor per word set serves all steps.)
    enum Test {
        All,
        /// It holds a term of the set.
        Words(usize),
        Column { column: usize, values: Values },
        Covered { sets: Vec<usize>, count: usize },
        InOrder(PlacedWords),
        /// One of [`Plan::named`], asked once per row and read.
        Named(usize),
        /// Any other query: tantivy's scorer.
        Other(usize),
        Bool { must: Vec<Test>, should: Vec<Test>, must_not: Vec<Test> },
    }

    enum Values {
        Within(u64, u64),
        /// (sorted)
        OneOf(Vec<u64>),
    }

    impl Values {
        fn holds(&self, value: u64) -> bool {
            match self {
                Values::Within(min, max) => (*min..=*max).contains(&value),
                Values::OneOf(values) => values.binary_search(&value).is_ok(),
            }
        }
    }

    /// `sets`: each different word's term set; `words`: the words as given, by their place there.
    struct PlacedWords {
        sets: Vec<usize>,
        words: Vec<usize>,
    }

    /// A [`WordSet`], by its term set.
    struct CountedSet {
        set: usize,
        wanted: u32,
        when: Option<Test>,
    }

    /// The most a row can hold of the sets.
    fn all_wanted(sets: &[CountedSet]) -> u64 {
        sets.iter().map(|set| u64::from(set.wanted)).sum()
    }

    struct Step {
        when: Option<Test>,
        by: By,
        /// A rule asks it: it is read for every row found.
        ruled: bool,
    }

    /// A [`LeaveOut`], by the places of its steps in [`Plan::steps`]. `against` and `unless` are
    /// steps of one query.
    struct Rule {
        group: Vec<usize>,
        by: Vec<usize>,
        against: Option<usize>,
        unless: Option<usize>,
    }

    impl Test {
        /// Whether bits answer it for a window of rows: it needs no word's positions, and no scorer.
        fn is_bits(&self, plan: &Plan) -> bool {
            match self {
                Test::All | Test::Words(_) | Test::Column { .. } | Test::Covered { .. } => true,
                Test::InOrder(_) | Test::Other(_) => false,
                Test::Named(place) => plan.named[*place].as_ref().is_some_and(|test| test.is_bits(plan)),
                Test::Bool { must, should, must_not } => {
                    must.iter().chain(should).chain(must_not).all(|test| test.is_bits(plan))
                }
            }
        }
    }

    impl Step {
        /// Whether a window of rows is read for it at once ([`RowReader::put_window`]).
        fn is_bits(&self, plan: &Plan) -> bool {
            self.when.as_ref().is_none_or(|when| when.is_bits(plan))
                && match &self.by {
                    By::FirstOf(tests) => tests.iter().all(|test| test.is_bits(plan)),
                    By::Number { .. } => true,
                    By::Text { .. } => false,
                    By::Words(sets) => {
                        sets.iter().all(|s| s.wanted == 1 && s.when.as_ref().is_none_or(|when| when.is_bits(plan)))
                    }
                    By::Closeness(words) => words.words.len() == 1,
                }
        }
    }

    enum By {
        FirstOf(Vec<Test>),
        Number { column: usize, descending: bool },
        Text { column: usize, descending: bool },
        Words(Vec<CountedSet>),
        Closeness(PlacedWords),
    }

    /// The bits that hold the numbers up to `max`.
    fn bits(max: u64) -> u32 {
        u64::BITS - max.leading_zeros()
    }

    /// The bits of a span in a key.
    const SPAN_BITS: u32 = 32;

    /// An order made ready for one search.
    pub(super) struct Plan {
        /// The order's, then those the rules and the flags alone ask; equal ones once.
        steps: Vec<Step>,
        /// How many are the order's.
        ordering: usize,
        rules: Vec<Rule>,
        /// Each of the request's flags, as a step of one query.
        flags: Vec<usize>,
        /// The request's named queries, by their place there (None: no step asks it).
        named: Vec<Option<Test>>,
        sets: Vec<TermSet>,
        numbers: Vec<(String, ColumnType)>,
        texts: Vec<(String, ColumnType)>,
        others: Vec<SharedQuery>,
    }

    struct Planner<'a> {
        index: &'a DocIndex,
        others: Others<'a>,
        /// The term sets, equal ones once: each one's place, and the most that is asked of it.
        sets: FxHashMap<(Field, Vec<Term>), (usize, IndexRecordOption)>,
        steps: Vec<(Cow<'a, OrderStep>, Step)>,
        queries: &'a [NamedQuery],
        /// The tests of `queries`, made when they are first asked.
        named: Vec<Option<Test>>,
        numbers: Vec<(String, ColumnType)>,
        texts: Vec<(String, ColumnType)>,
    }

    /// The column type of a number field (None: no number field).
    fn number_type(spec: &FieldSpec) -> Option<ColumnType> {
        match spec.field_type {
            FieldType::U64 => Some(ColumnType::U64),
            FieldType::I64 => Some(ColumnType::I64),
            FieldType::F64 => Some(ColumnType::F64),
            _ => None,
        }
    }

    /// The place of `(name, column_type)` in `columns`, added when it is not there.
    fn place_of(columns: &mut Vec<(String, ColumnType)>, name: &str, column_type: ColumnType) -> usize {
        columns.iter().position(|(n, _)| n == name).unwrap_or_else(|| {
            columns.push((name.to_string(), column_type));
            columns.len() - 1
        })
    }

    impl<'a> Planner<'a> {
        /// The place of a fast number field's column (None: not such a field).
        fn number(&mut self, name: &str) -> Result<Option<(usize, FieldType)>> {
            let (_, spec) = self.index.schema.field(name)?;
            let column_type = number_type(spec).filter(|_| spec.fast);
            Ok(column_type.map(|t| (place_of(&mut self.numbers, name, t), spec.field_type)))
        }

        /// The text field `name`, for reading its words with `option`.
        fn text(&self, name: &str, option: IndexRecordOption) -> Result<Field> {
            let field = self.index.text(name)?;
            if option != IndexRecordOption::Basic && !self.index.schema.field(name)?.1.positions {
                return bad(format!("field '{name}' has no positions"));
            }
            Ok(field)
        }

        /// The place of a term set.
        fn set(&mut self, field: Field, mut terms: Vec<Term>, option: IndexRecordOption) -> usize {
            terms.sort_unstable();
            terms.dedup();
            let next = self.sets.len();
            let (place, most) = self.sets.entry((field, terms)).or_insert((next, option));
            *most = option.max(*most);
            *place
        }

        fn word(&mut self, field: Field, word: &str, option: IndexRecordOption) -> usize {
            self.set(field, vec![Term::from_field_text(field, word)], option)
        }

        /// A value as its column holds it, in the values' order.
        fn value(name: &str, field_type: FieldType, value: &serde_json::Value) -> Result<u64> {
            let mapped = match field_type {
                FieldType::I64 => value.as_i64().map(MonotonicallyMappableToU64::to_u64),
                FieldType::F64 => value.as_f64().map(MonotonicallyMappableToU64::to_u64),
                _ => value.as_u64(),
            };
            match mapped {
                Some(mapped) => Ok(mapped),
                None => bad(format!("field '{name}': the value {value} does not fit its type")),
            }
        }

        fn tests(&mut self, queries: &[DocQuery]) -> Result<Vec<Test>> {
            queries.iter().map(|q| self.test(q)).collect()
        }

        fn test(&mut self, query: &DocQuery) -> Result<Test> {
            let any_of = |this: &mut Self, name: &str, values: &[serde_json::Value]| -> Result<Test> {
                if let Some((column, field_type)) = this.number(name)? {
                    let values = values.iter().map(|v| Self::value(name, field_type, v));
                    let mut values = values.collect::<Result<Vec<_>>>()?;
                    values.sort_unstable();
                    return Ok(Test::Column { column, values: Values::OneOf(values) });
                }
                let (field, spec) = this.index.searchable(name)?;
                let terms = values.iter().map(|v| this.index.term(field, spec, v)).collect::<Result<Vec<_>>>()?;
                Ok(Test::Words(this.set(field, terms, IndexRecordOption::Basic)))
            };
            Ok(match query {
                DocQuery::All => Test::All,
                DocQuery::Term { field, value } => any_of(self, field, std::slice::from_ref(value))?,
                DocQuery::Terms { field, values } => any_of(self, field, values)?,
                DocQuery::Range { field, min, max } if min.is_some() || max.is_some() => match self.number(field)? {
                    Some((column, field_type)) => {
                        let bound = |bound: &Option<serde_json::Value>, open: u64| match bound {
                            Some(value) => Self::value(field, field_type, value),
                            None => Ok(open),
                        };
                        Test::Column { column, values: Values::Within(bound(min, 0)?, bound(max, u64::MAX)?) }
                    }
                    None => Test::Other(self.others.place(query)?),
                },
                DocQuery::Covered { field, values, count } => {
                    let Some((count, FieldType::U64)) = self.number(count)? else {
                        return bad(format!("field '{count}' is not a fast u64 field"));
                    };
                    let field = self.text(field, IndexRecordOption::Basic)?;
                    let mut values: Vec<&String> = values.iter().collect();
                    values.sort_unstable();
                    values.dedup();
                    let sets = values.into_iter().map(|w| self.word(field, w, IndexRecordOption::Basic));
                    Test::Covered { sets: sets.collect(), count }
                }
                DocQuery::InOrder { field, words } if words.len() < 2 => {
                    self.text(field, IndexRecordOption::WithFreqsAndPositions)?;
                    Test::All
                }
                DocQuery::InOrder { field, words } => Test::InOrder(self.placed_words(field, words)?),
                DocQuery::Bool { must, should, must_not } => {
                    Test::Bool { must: self.tests(must)?, should: self.tests(should)?, must_not: self.tests(must_not)? }
                }
                DocQuery::Const { query, .. } | DocQuery::Boost { query, .. } => self.test(query)?,
                DocQuery::Named { name } => {
                    let queries = self.queries;
                    let place = place_named(queries, name)?;
                    if self.named[place].is_none() {
                        self.named[place] = Some(self.test(&queries[place].query)?);
                    }
                    Test::Named(place)
                }
                _ => Test::Other(self.others.place(query)?),
            })
        }

        fn step(&mut self, step: &OrderStep) -> Result<Step> {
            let when = step.when.as_ref().map(|q| self.test(q)).transpose()?;
            let by = match &step.by {
                OrderBy::FirstOf { queries } => By::FirstOf(self.tests(queries)?),
                OrderBy::Column { field, descending } => {
                    let descending = *descending;
                    let (_, spec) = self.index.schema.field(field)?;
                    match (self.number(field)?, spec.field_type) {
                        (Some((column, _)), _) => By::Number { column, descending },
                        (None, FieldType::Text) if spec.fast => {
                            By::Text { column: place_of(&mut self.texts, field, ColumnType::Str), descending }
                        }
                        (None, FieldType::Bytes) if spec.fast => {
                            By::Text { column: place_of(&mut self.texts, field, ColumnType::Bytes), descending }
                        }
                        _ => return bad(format!("field '{field}' is not a fast field an order can go by")),
                    }
                }
                OrderBy::Words { field, sets } => {
                    let mut counted = Vec::with_capacity(sets.len());
                    for WordSet { values, wanted, when } in sets {
                        let option = match wanted {
                            0 | 1 => IndexRecordOption::Basic,
                            _ => IndexRecordOption::WithFreqs,
                        };
                        let when = when.as_ref().map(|q| self.test(q)).transpose()?;
                        let field = self.text(field, option)?;
                        let terms = values.iter().map(|w| Term::from_field_text(field, w)).collect();
                        counted.push(CountedSet { set: self.set(field, terms, option), wanted: *wanted, when });
                    }
                    By::Words(counted)
                }
                OrderBy::Closeness { field, words } => By::Closeness(self.placed_words(field, words)?),
            };
            Ok(Step { when, by, ruled: false })
        }

        fn placed_words(&mut self, field: &str, words: &[String]) -> Result<PlacedWords> {
            let mut different: Vec<&String> = Vec::new();
            let mut places = Vec::with_capacity(words.len());
            for word in words {
                places.push(different.iter().position(|w| *w == word).unwrap_or_else(|| {
                    different.push(word);
                    different.len() - 1
                }));
            }
            let positions = IndexRecordOption::WithFreqsAndPositions;
            let field = self.text(field, positions)?;
            // (how one word stands is known without its positions)
            let option = if words.len() > 1 { positions } else { IndexRecordOption::Basic };
            let sets = different.into_iter().map(|w| self.word(field, w, option));
            Ok(PlacedWords { sets: sets.collect(), words: places })
        }

        /// The place of a step in `steps`, added when no equal one is there.
        fn place(&mut self, asked: Cow<'a, OrderStep>) -> Result<usize> {
            if let Some(place) = self.steps.iter().position(|(step, _)| *step == asked) {
                return Ok(place);
            }
            let step = self.step(&asked)?;
            self.steps.push((asked, step));
            Ok(self.steps.len() - 1)
        }

        /// The place of a step a rule asks.
        fn ruled(&mut self, asked: Cow<'a, OrderStep>) -> Result<usize> {
            let place = self.place(asked)?;
            self.steps[place].1.ruled = true;
            Ok(place)
        }

        /// The step that tells the rows matching `query` from the others, by one bit.
        fn step_of(query: &DocQuery) -> Cow<'a, OrderStep> {
            Cow::Owned(OrderStep { by: OrderBy::FirstOf { queries: vec![query.clone()] }, when: None })
        }

        fn rule(&mut self, rule: &'a LeaveOut) -> Result<Rule> {
            let mut query = |query: &Option<DocQuery>| -> Result<Option<usize>> {
                query.as_ref().map(|q| self.ruled(Self::step_of(q))).transpose()
            };
            let (against, unless) = (query(&rule.against)?, query(&rule.unless)?);
            let group = rule.group.iter().map(|step| self.ruled(Cow::Borrowed(step))).collect::<Result<_>>()?;
            let by = rule.by.iter().map(|step| self.ruled(Cow::Borrowed(step))).collect::<Result<_>>()?;
            Ok(Rule { group, by, against, unless })
        }
    }

    impl Plan {
        /// Checks and places what the steps ask; nothing is read from the index for it. `others`: with
        /// those of the search's own query. `queries`: the request's.
        pub(super) fn new<'a>(
            others: Others<'a>,
            queries: &'a [NamedQuery],
            order: &'a [OrderStep],
            rules: &'a [LeaveOut],
            flags: &[DocQuery],
        ) -> Result<Plan> {
            let (steps, numbers, texts) = (Vec::new(), Vec::new(), Vec::new());
            let named = queries.iter().map(|_| None).collect();
            let sets = FxHashMap::default();
            let mut planner = Planner { index: others.index, others, sets, steps, queries, named, numbers, texts };
            for step in order {
                planner.place(Cow::Borrowed(step))?;
            }
            let ordering = planner.steps.len();
            let rules = rules.iter().map(|rule| planner.rule(rule)).collect::<Result<_>>()?;
            let flags = flags.iter().map(|q| planner.place(Planner::step_of(q))).collect::<Result<_>>()?;
            let Planner { others, sets, steps, named, numbers, texts, .. } = planner;
            let steps = steps.into_iter().map(|(_, step)| step).collect();
            let mut sets: Vec<_> = sets.into_iter().collect();
            sets.sort_unstable_by_key(|(_, (place, _))| *place);
            let sets = sets.into_iter().map(|((field, terms), (_, option))| TermSet { field, terms, option }).collect();
            let others = others.queries.into_iter().map(|(_, query)| query).collect();
            Ok(Plan { steps, ordering, rules, flags, named, sets, numbers, texts, others })
        }

        /// Takes the rows the rules leave out from those `found` (per segment, ascending), and
        /// gives the others in the asked order, each by its number in index order; and their flags,
        /// in index order, as [`Matches::flags`].
        pub(super) fn ordered(
            &self,
            searcher: &Searcher,
            found: &mut [Vec<DocId>],
            cancel: Option<&CancelToken>,
        ) -> Result<(Vec<u32>, Vec<u64>)> {
            let segments = searcher.segment_readers();
            let numbers = |segment: &SegmentReader| -> Result<Vec<Option<Column<u64>>>> {
                let open = |(name, column_type): &(String, ColumnType)| {
                    let column = segment.fast_fields().u64_lenient_for_type(Some(&[*column_type]), name)?;
                    Ok(column.map(|(column, _)| column))
                };
                self.numbers.iter().map(open).collect()
            };
            let numbers = segments.iter().map(numbers).collect::<Result<Vec<_>>>()?;
            // no rank is above its column's
            let last_ranks = self.texts.iter().map(|text| match segments {
                [segment] => Ok(text_column(text, segment)?.map_or(0, |column| column.num_terms() as u64)),
                _ => Ok(found.iter().map(|docs| docs.len() as u64).sum()),
            });
            let last_ranks = last_ranks.collect::<Result<Vec<u64>>>()?;
            let number_bounds: Vec<(u64, u64)> = (0..self.numbers.len())
                .map(|column| {
                    let columns = numbers.iter().filter_map(|segment| segment[column].as_ref());
                    let bounds = columns.map(|c| (c.min_value(), c.max_value()));
                    bounds.reduce(|a, b| (a.0.min(b.0), a.1.max(b.1))).unwrap_or((0, 0))
                })
                .collect();
            let bounds = |by: &By| match by {
                By::Number { column, .. } => number_bounds[*column],
                By::Text { column, .. } => (0, last_ranks[*column]),
                _ => (0, 0),
            };
            let mut steps = Vec::with_capacity(self.steps.len());
            let mut end = 0;
            for step in &self.steps {
                let (min, max) = bounds(&step.by);
                let start = end;
                end += match &step.by {
                    By::FirstOf(tests) => bits(tests.len() as u64),
                    By::Number { .. } | By::Text { .. } => 1 + bits(max.saturating_sub(min)),
                    By::Words(sets) => bits(all_wanted(sets)),
                    By::Closeness(words) => bits(words.sets.len() as u64) + 1 + SPAN_BITS,
                };
                steps.push(PlacedStep { step, min, max, bits: start..end });
            }
            let unopened = |_: &SegmentReader| self.sets.iter().map(|_| OnceLock::new()).collect();
            let opened = segments.iter().map(unopened).collect();
            let texts = vec![Ranks::new(); self.texts.len()];
            let rows = Rows { plan: self, searcher, steps, numbers, texts, opened };
            match end.div_ceil(64) {
                0 | 1 => rows.ordered::<1>(segments, found, cancel),
                2 => rows.ordered::<2>(segments, found, cancel),
                3 | 4 => rows.ordered::<4>(segments, found, cancel),
                5..=8 => rows.ordered::<8>(segments, found, cancel),
                9..=16 => rows.ordered::<16>(segments, found, cancel),
                17..=32 => rows.ordered::<32>(segments, found, cancel),
                _ => bad("the steps of an order, its rules and the flags take more than 2048 bits a row"),
            }
        }
    }

    /// A text or bytes column's values as numbers in the values' order, per segment, per row.
    type Ranks = Vec<Vec<Option<u64>>>;

    fn text_column(
        (name, kind): &(String, ColumnType),
        segment: &SegmentReader,
    ) -> Result<Option<tantivy::columnar::BytesColumn>> {
        let fast = segment.fast_fields();
        Ok(match kind {
            ColumnType::Str => fast.str(name)?.map(Into::into),
            _ => fast.bytes(name)?,
        })
    }

    /// In one segment a value's place in its dictionary; over several, its place among the
    /// different values of the rows found (only those are read).
    fn ranks(
        text: &(String, ColumnType),
        segments: &[SegmentReader],
        found: &[Vec<DocId>],
        cancel: Option<&CancelToken>,
    ) -> Result<Ranks> {
        let mut of = Vec::with_capacity(segments.len());
        let mut columns = Vec::with_capacity(segments.len());
        for (segment, docs) in segments.iter().zip(found) {
            CancelToken::check(cancel)?;
            let column = text_column(text, segment)?;
            let mut ords = vec![None; docs.len()];
            if let Some(column) = &column {
                column.ords().first_vals(docs, &mut ords);
            }
            of.push(ords);
            columns.push(column);
        }
        if segments.len() == 1 {
            return Ok(of);
        }
        let mut read: Vec<(Vec<u64>, Vec<Vec<u8>>)> = Vec::with_capacity(columns.len());
        for (ords, column) in of.iter().zip(&columns) {
            CancelToken::check(cancel)?;
            let mut different: Vec<u64> = ords.iter().flatten().copied().collect();
            different.sort_unstable();
            different.dedup();
            let values = match column {
                Some(column) => batch_terms(std::slice::from_ref(&different), |sorted, each| {
                    column.dictionary().sorted_ords_to_term_cb(sorted, each)
                })?
                .swap_remove(0),
                None => Vec::new(),
            };
            read.push((different, values));
        }
        let mut all: Vec<&[u8]> = read.iter().flat_map(|(_, values)| values.iter().map(Vec::as_slice)).collect();
        all.sort_unstable();
        all.dedup();
        for (ords, (different, values)) in of.iter_mut().zip(&read) {
            let rank_of = |value: &Vec<u8>| all.partition_point(|v| *v < value.as_slice()) as u64;
            let ranks: Vec<u64> = values.iter().map(rank_of).collect();
            for ord in ords.iter_mut().flatten() {
                *ord = ranks[different.partition_point(|o| *o < *ord)];
            }
        }
        Ok(of)
    }

    /// Rows whose columns are read at a time (and between two looks at the cancel token).
    const BLOCK: usize = 4096;

    /// A part has at least so many rows: it has a cursor of its own for every word (as a range of scored
    /// hits, `SCORE_RANGE_MIN`). In a search of 344,045 rows one took about 0.6 us, so a part some 5 ms;
    /// splitting work over the pool costs about 0.1 ms (`PARALLEL_MIN_BYTES`).
    static PART_ROWS: AtomicUsize = AtomicUsize::new(8 * 1024);

    /// Tests only (process-wide): rows of so many are read in parts. No result depends on it.
    #[doc(hidden)]
    pub fn set_part_rows_for_tests(rows: usize) {
        PART_ROWS.store(rows, Ordering::Relaxed);
    }

    /// A window of so many rows found is read as bits. (Timed on one core over 464 searches, most of
    /// few rows: 16 and 64 did as well as each other, and neither slowed the small ones.)
    static WINDOW_ROWS: AtomicUsize = AtomicUsize::new(16);

    /// Tests only (process-wide): from how many rows a window is read as bits. No result depends on it.
    #[doc(hidden)]
    pub fn set_window_rows_for_tests(rows: usize) {
        WINDOW_ROWS.store(rows, Ordering::Relaxed);
    }

    /// The rows of each part `rows` rows are worth working on in: at most two parts a thread of the
    /// search pool; all of them for few rows (the pool is not asked) or a pool of one thread.
    fn part_rows(rows: usize) -> usize {
        let parts = rows / PART_ROWS.load(Ordering::Relaxed);
        if parts < 2 {
            return rows.max(1);
        }
        match search_pool().current_num_threads() {
            1 => rows,
            threads => rows.div_ceil(parts.min(threads * 2)),
        }
    }

    /// A step, with the least and greatest value of its column and its bits in a row's key.
    struct PlacedStep<'a> {
        step: &'a Step,
        min: u64,
        max: u64,
        bits: Range<u32>,
    }

    struct Rows<'a> {
        plan: &'a Plan,
        searcher: &'a Searcher,
        steps: Vec<PlacedStep<'a>>,
        /// Per segment, per column.
        numbers: Vec<Vec<Option<Column<u64>>>>,
        /// Per text column; empty until a step read asks it.
        texts: Vec<Ranks>,
        /// Per segment, each term set's lists, opened by the first row that asks them, or by
        /// [`Rows::open_shared`].
        opened: Vec<Vec<OnceLock<Arc<TermLists>>>>,
    }

        /// Which of the plan's word sets and other queries some steps may ask, through their named queries
    /// too.
    struct Asked {
        sets: Vec<bool>,
        others: Vec<bool>,
        named: Vec<bool>,
    }

    impl Asked {
        /// `answered`: the named queries whose answers are known, not asked again.
        fn of<'a>(plan: &Plan, steps: impl Iterator<Item = &'a Step>, answered: &[(usize, u32)]) -> Asked {
            let none = |count: usize| vec![false; count];
            let (sets, others, named) = (none(plan.sets.len()), none(plan.others.len()), none(plan.named.len()));
            let mut asked = Asked { sets, others, named };
            answered.iter().for_each(|&(named, _)| asked.named[named] = true);
            for step in steps {
                asked.tests(plan, &step.when);
                match &step.by {
                    By::FirstOf(tests) => asked.tests(plan, tests),
                    By::Number { .. } | By::Text { .. } => {}
                    By::Words(sets) => {
                        for set in sets {
                            asked.sets[set.set] = true;
                            asked.tests(plan, &set.when);
                        }
                    }
                    By::Closeness(words) => asked.sets(&words.sets),
                }
            }
            asked
        }

        fn sets(&mut self, sets: &[usize]) {
            sets.iter().for_each(|&set| self.sets[set] = true);
        }

        fn tests<'a>(&mut self, plan: &Plan, tests: impl IntoIterator<Item = &'a Test>) {
            tests.into_iter().for_each(|test| self.test(plan, test));
        }

        fn test(&mut self, plan: &Plan, test: &Test) {
            match test {
                Test::All | Test::Column { .. } => {}
                Test::Words(set) => self.sets[*set] = true,
                Test::Covered { sets, .. } => self.sets(sets),
                Test::InOrder(words) => self.sets(&words.sets),
                Test::Named(place) => {
                    if !std::mem::replace(&mut self.named[*place], true) {
                        self.tests(plan, &plan.named[*place]);
                    }
                }
                Test::Other(other) => self.others[*other] = true,
                Test::Bool { must, should, must_not } => {
                    self.tests(plan, must);
                    self.tests(plan, should);
                    self.tests(plan, must_not);
                }
            }
        }
    }

    /// How many of `docs` are read next, and whether as a window: the rows of the first one's window
    /// when they are enough ([`WINDOW_ROWS`]), else those up to the next such window.
    fn next_block(docs: &[DocId]) -> (usize, bool) {
        let enough = WINDOW_ROWS.load(Ordering::Relaxed);
        let window = |docs: &[DocId]| {
            let end = docs[0] - docs[0] % BLOCK_WINDOW + BLOCK_WINDOW;
            docs[..docs.len().min(BLOCK_WINDOW as usize)].partition_point(|&doc| doc < end)
        };
        let mut rows = window(docs);
        if rows >= enough {
            return (rows, true);
        }
        while rows < BLOCK.min(docs.len()) {
            match window(&docs[rows..]) {
                more if more >= enough => break,
                more => rows += more,
            }
        }
        (rows, false)
    }

    /// The rows in the order of their keys, those with one key as they stand; `last` are the bits of
    /// the last step. None: they are better sorted one by one (short runs, or most reach into others).
    ///
    /// Rows added together mostly stand in order already. Such a run, alike in every step before the
    /// last, moves as one; runs that reach into each other are sorted together.
    fn ordered_by_runs<const N: usize>(rows: &[[u64; N]], last: &[u64; N]) -> Option<Vec<u32>> {
        let key = |row: u32| (&rows[row as usize], row);
        let goes_on = |row: usize| {
            let (before, after) = (&rows[row - 1], &rows[row]);
            before <= after && (0..N).all(|word| (before[word] ^ after[word]) & !last[word] == 0)
        };
        let mut runs: Vec<Range<u32>> = Vec::new();
        let mut start = 0;
        for end in 1..=rows.len() {
            if end == rows.len() || !goes_on(end) {
                if runs.len() > rows.len() / 4 {
                    return None;
                }
                runs.push(start as u32..end as u32);
                start = end;
            }
        }
        runs.sort_unstable_by(|a, b| key(a.start).cmp(&key(b.start)));
        let mut order: Vec<u32> = Vec::with_capacity(rows.len());
        // Where the runs that reach into each other start in `order`, whether there are two, and
        // the last of their rows.
        let (mut from, mut mixed, mut end) = (0, false, 0);
        for run in runs {
            let (first, last) = (run.start, run.end - 1);
            if order.is_empty() || key(first) > key(end) {
                if mixed {
                    if order.len() - from > rows.len() / 2 {
                        return None;
                    }
                    order[from..].sort_unstable_by(|&a, &b| key(a).cmp(&key(b)));
                }
                (from, mixed, end) = (order.len(), false, last);
            } else {
                mixed = true;
                end = if key(last) > key(end) { last } else { end };
            }
            order.extend(first..=last);
        }
        if mixed {
            if order.len() - from > rows.len() / 2 {
                return None;
            }
            order[from..].sort_unstable_by(|&a, &b| key(a).cmp(&key(b)));
        }
        Some(order)
    }

    /// Takes the rows not `kept` out.
    fn retain<T>(rows: &mut Vec<T>, kept: &[bool]) {
        let mut kept = kept.iter();
        rows.retain(|_| kept.next() == Some(&true));
    }

    /// Whether `bit` of a row's key is set.
    fn is_set<const N: usize>(key: &[u64; N], bit: u32) -> bool {
        key[(bit / 64) as usize] >> (63 - bit % 64) & 1 == 1
    }

    impl Rows<'_> {
        /// By keys of `N` words.
        fn ordered<const N: usize>(
            mut self,
            segments: &[SegmentReader],
            found: &mut [Vec<DocId>],
            cancel: Option<&CancelToken>,
        ) -> Result<(Vec<u32>, Vec<u64>)> {
            // (each row's key: the larger, the earlier)
            let mut rows = vec![[0u64; N]; found.iter().map(Vec::len).sum()];
            if !self.plan.rules.is_empty() {
                self.read(true, segments, found, &mut rows, cancel)?;
                let kept = self.kept(&rows, cancel)?;
                if kept.contains(&false) {
                    retain(&mut rows, &kept);
                    let mut rest = &kept[..];
                    for (ord, docs) in found.iter_mut().enumerate() {
                        let (kept, after) = rest.split_at(docs.len());
                        rest = after;
                        retain(docs, kept);
                        let read = self.texts.iter_mut().filter(|text| !text.is_empty());
                        read.for_each(|text| retain(&mut text[ord], kept));
                    }
                }
            }
            self.read(false, segments, found, &mut rows, cancel)?;
            let words = self.plan.flags.len().div_ceil(64);
            let mut flags = vec![0u64; rows.len() * words];
            for (row, key) in rows.iter().enumerate() {
                for (flag, &step) in self.plan.flags.iter().enumerate() {
                    let bit = is_set(key, self.steps[step].bits.start);
                    flags[row * words + flag / 64] |= u64::from(bit) << (flag % 64);
                }
            }
            let order: [u64; N] = self.mask(0..self.plan.ordering);
            for key in &mut rows {
                *key = std::array::from_fn(|word| !key[word] & order[word]);
            }
            CancelToken::check(cancel)?;
            let last = self.mask(self.plan.ordering.checked_sub(1));
            if let Some(ordered) = ordered_by_runs(&rows, &last) {
                return Ok((ordered, flags));
            }
            let mut ordered: Vec<u32> = (0..rows.len() as u32).collect();
            let by_key = |&a: &u32, &b: &u32| (&rows[a as usize], a).cmp(&(&rows[b as usize], b));
            if part_rows(rows.len()) < rows.len() {
                search_pool().install(|| ordered.par_sort_unstable_by(by_key));
            } else {
                ordered.sort_unstable_by(by_key);
            }
            Ok((ordered, flags))
        }

        /// The named queries a step of the rules is made of alone, each with its bit in a row's key:
        /// the answer.
        fn answered(&self) -> Vec<(usize, u32)> {
            let ruled = self.steps.iter().filter(|s| s.step.ruled && s.step.when.is_none());
            let named = ruled.filter_map(|s| match &s.step.by {
                By::FirstOf(tests) => match tests[..] {
                    [Test::Named(place)] => Some((place, s.bits.start)),
                    _ => None,
                },
                _ => None,
            });
            named.collect()
        }

        /// Puts the steps the rules ask (`ruled`), or, after them, the others, in the rows' keys.
        fn read<const N: usize>(
            &mut self,
            ruled: bool,
            segments: &[SegmentReader],
            found: &[Vec<DocId>],
            rows: &mut [[u64; N]],
            cancel: Option<&CancelToken>,
        ) -> Result<()> {
            let steps: Vec<&PlacedStep<'_>> = self.steps.iter().filter(|s| s.step.ruled == ruled).collect();
            if steps.is_empty() {
                return Ok(());
            }
            for step in &steps {
                if let By::Text { column, .. } = step.step.by {
                    if self.texts[column].is_empty() {
                        self.texts[column] = ranks(&self.plan.texts[column], segments, found, cancel)?;
                    }
                }
            }
            let answered = if ruled { Vec::new() } else { self.answered() };
            let this = &*self;
            let (at_once, one_by_one): (Vec<_>, Vec<_>) = steps.iter().copied().partition(|s| s.step.is_bits(this.plan));
            let apart = Asked::of(this.plan, one_by_one.iter().map(|step| step.step), &answered).sets;
            let (all, size) = (rows.len(), part_rows(rows.len()));
            // (segment, the first row's place in it, docs, keys)
            let mut parts = Vec::new();
            let mut rest = rows;
            for (ord, docs) in found.iter().enumerate() {
                let (own, after) = std::mem::take(&mut rest).split_at_mut(docs.len());
                rest = after;
                let own = docs.chunks(size).zip(own.chunks_mut(size)).enumerate();
                parts.extend(own.map(|(part, (docs, rows))| (ord, part * size, docs, rows)));
            }
            let read = |(ord, start, docs, rows): (usize, usize, &[DocId], &mut [[u64; N]])| -> Result<()> {
                let own = docs[0]..docs[docs.len() - 1] + 1;
                let mut reader = RowReader::new(this, ord, &segments[ord], own, &apart);
                let mut from = 0;
                while from < docs.len() {
                    CancelToken::check(cancel)?;
                    let (rows_read, in_window) = next_block(&docs[from..]);
                    let block = from..from + rows_read;
                    let (docs, rows) = (&docs[block.clone()], &mut rows[block]);
                    if in_window {
                        reader.start_window(docs);
                        for &(named, bit) in &answered {
                            let held = reader.window.filter(&reader.window.found, |row| is_set(&rows[row], bit));
                            reader.window.named[named] = Some(held);
                        }
                        at_once.iter().for_each(|step| reader.put_window(step, rows));
                    } else {
                        reader.start_block(docs);
                    }
                    let steps = if in_window { &one_by_one } else { &steps };
                    let rows = if steps.is_empty() { &mut [] } else { rows };
                    for (at, (&doc, key)) in docs.iter().zip(rows).enumerate() {
                        reader.doc = doc;
                        reader.at = at;
                        for &(named, bit) in &answered {
                            reader.answers[named] = (doc, is_set(key, bit));
                        }
                        let text = |column: usize| this.texts[column][ord][start + from + at];
                        for step in steps {
                            reader.put(step, text, &mut Key { words: &mut *key, end: step.bits.start });
                        }
                    }
                    if let Some(error) = reader.error.take() {
                        return Err(error.into());
                    }
                    from += rows_read;
                }
                Ok(())
            };
            if size >= all {
                return parts.into_iter().try_for_each(read);
            }
            let asked = Asked::of(this.plan, steps.iter().map(|step| step.step), &answered);
            // (a weight is made here: parts that came to it together would each make it)
            for (query, _) in this.plan.others.iter().zip(&asked.others).filter(|(_, asked)| **asked) {
                query.weight(EnableScoring::disabled_from_searcher(this.searcher))?;
            }
            search_pool().install(|| {
                let mut held = Vec::new();
                for (ord, (segment, docs)) in segments.iter().zip(found).enumerate() {
                    CancelToken::check(cancel)?;
                    if docs.len() > size {
                        held.push(this.open_shared(ord, segment, docs, &asked)?);
                    }
                }
                parts.into_par_iter().try_for_each(read)
            })
        }

        /// Opens what the parts of a segment share before they start, so that each list is opened
        /// once: the lists of the word sets `asked`, and a scorer of each other query, to hold and not
        /// to read (a query's scorers share its lists as long as one is held).
        fn open_shared(
            &self,
            ord: usize,
            segment: &SegmentReader,
            docs: &[DocId],
            asked: &Asked,
        ) -> tantivy::Result<Vec<Box<dyn Scorer>>> {
            let sets = self.plan.sets.par_iter().zip(&self.opened[ord]).zip(&asked.sets);
            sets.try_for_each(|((set, opened), asked)| -> tantivy::Result<()> {
                if *asked && opened.get().is_none() {
                    let _ = opened.set(Arc::new(set.open(segment, docs[0]..docs[docs.len() - 1] + 1)?));
                }
                Ok(())
            })?;
            let others = self.plan.others.par_iter().zip(&asked.others).filter(|(_, asked)| **asked);
            let scorer = |(query, _): (&SharedQuery, &bool)| {
                query.weight(EnableScoring::disabled_from_searcher(self.searcher))?.scorer(segment, 1.0)
            };
            others.map(scorer).collect()
        }

        /// The bits of the steps at `places`.
        fn mask<const N: usize>(&self, places: impl IntoIterator<Item = usize>) -> [u64; N] {
            let mut mask = [0; N];
            for bit in places.into_iter().flat_map(|place| self.steps[place].bits.clone()) {
                mask[(bit / 64) as usize] |= 1 << (63 - bit % 64);
            }
            mask
        }

        /// The bits of the steps at `places`: each word of a key they are in, and which of its bits.
        fn words<const N: usize>(&self, places: impl IntoIterator<Item = usize>) -> Vec<(usize, u64)> {
            let mask: [u64; N] = self.mask(places);
            mask.into_iter().enumerate().filter(|&(_, bits)| bits != 0).collect()
        }

        /// Which rows the rules keep. Each rule finds the groups of the rows that can go, then the
        /// first row of each, and holds the rows that can go against it.
        fn kept<const N: usize>(&self, rows: &[[u64; N]], cancel: Option<&CancelToken>) -> Result<Vec<bool>> {
            const NONE: u32 = u32::MAX;
            let mut kept = vec![true; rows.len()];
            for rule in &self.plan.rules {
                CancelToken::check(cancel)?;
                let group = self.words::<N>(rule.group.iter().copied());
                let by: Vec<_> = rule.by.iter().flat_map(|&step| self.words::<N>([step])).collect();
                let against = self.words::<N>(rule.against);
                let unless = rule.unless.map(|step| self.words::<N>([step]));
                let holds = |row: usize, bits: &[(usize, u64)]| bits.iter().all(|&(at, bits)| rows[row][at] & bits == bits);
                let can_go = |row: usize| kept[row] && !unless.as_ref().is_some_and(|unless| holds(row, unless));
                let Some(from) = (0..rows.len()).find(|&row| can_go(row)) else {
                    continue;
                };
                let is_before = |row: usize, other: usize| {
                    let mut both = by.iter().map(|&(at, bits)| (rows[row][at] & bits, rows[other][at] & bits));
                    both.find(|(a, b)| a != b).is_some_and(|(a, b)| a > b)
                };
                // The rows of a group mostly stand together: only the first of a run is looked up.
                let is_same_group = |row: usize, other: usize| {
                    group.iter().all(|&(at, bits)| (rows[row][at] ^ rows[other][at]) & bits == 0)
                };
                let key_of = |row: usize| {
                    let mut key = [0; N];
                    group.iter().for_each(|&(at, bits)| key[at] = rows[row][at] & bits);
                    key
                };
                // the groups of the rows that can go, by their place in `firsts`
                let mut places: FxHashMap<[u64; N], u32> = FxHashMap::default();
                let mut place_of = vec![NONE; rows.len()];
                let mut last = None;
                for row in from..rows.len() {
                    if row % BLOCK == 0 {
                        CancelToken::check(cancel)?;
                    }
                    if can_go(row) {
                        let next = places.len() as u32;
                        let place = match last {
                            Some((other, place)) if is_same_group(row, other) => place,
                            _ => *places.entry(key_of(row)).or_insert(next),
                        };
                        place_of[row] = place;
                        last = Some((row, place));
                    }
                }
                let mut firsts: Vec<Option<usize>> = vec![None; places.len()];
                let mut last = None;
                for row in 0..rows.len() {
                    if row % BLOCK == 0 {
                        CancelToken::check(cancel)?;
                    }
                    if !kept[row] || !holds(row, &against) {
                        continue;
                    }
                    let place = match (place_of[row], last) {
                        (NONE, Some((other, place))) if is_same_group(row, other) => place,
                        (NONE, _) => places.get(&key_of(row)).copied().unwrap_or(NONE),
                        (place, _) => place,
                    };
                    last = Some((row, place));
                    // (NONE: no row of its group can go)
                    if let Some(first) = firsts.get_mut(place as usize) {
                        if first.is_none_or(|first| is_before(row, first)) {
                            *first = Some(row);
                        }
                    }
                }
                for (row, &place) in place_of.iter().enumerate().skip(from) {
                    let first = firsts.get(place as usize).copied().flatten();
                    if first.is_some_and(|first| is_before(first, row)) {
                        kept[row] = false;
                    }
                }
            }
            Ok(kept)
        }
    }

    /// Some of the docs of a window, a bit each.
    type Bits = [u64; BLOCK_NUM_TINYBITSETS];

    const NO_BITS: Bits = [0; BLOCK_NUM_TINYBITSETS];

    fn both(a: &Bits, b: &Bits) -> Bits {
        std::array::from_fn(|word| a[word] & b[word])
    }

    fn without(a: &Bits, b: &Bits) -> Bits {
        std::array::from_fn(|word| a[word] & !b[word])
    }

    /// The rows found among [`BLOCK_WINDOW`] docs, and what was asked of them: a word set or a named
    /// query is asked once, whatever the steps that need it.
    struct Window {
        /// The docs start here; none: rows are asked one by one.
        start: Option<DocId>,
        found: Bits,
        /// The rows found before each word of bits.
        before: [usize; BLOCK_NUM_TINYBITSETS],
        /// The word sets rows of a window are asked one by one too: windows have a cursor of their
        /// own for these (every other set has one cursor for all, past each window it filled).
        apart: Vec<bool>,
        unions: Vec<Option<DocUnion>>,
        /// Per word set, its answer.
        sets: Vec<Option<Bits>>,
        named: Vec<Option<Bits>>,
        /// Per row, how many word sets of a step it holds.
        counts: Vec<u64>,
    }

    impl Window {
        /// Calls `row` with the place among the rows found of each of `bits`, some of them.
        fn each(&self, bits: &Bits, mut row: impl FnMut(usize)) {
            for (word, &found) in self.found.iter().enumerate() {
                let (mut rest, before) = (bits[word], self.before[word]);
                if rest == found {
                    (before..before + found.count_ones() as usize).for_each(&mut row);
                    continue;
                }
                while rest != 0 {
                    let bit = rest & rest.wrapping_neg();
                    row(before + (found & (bit - 1)).count_ones() as usize);
                    rest ^= bit;
                }
            }
        }

        /// Those of `bits` whose row (its place among the rows found) `holds`.
        fn filter(&self, bits: &Bits, mut holds: impl FnMut(usize) -> bool) -> Bits {
            let mut held = NO_BITS;
            for (word, &found) in self.found.iter().enumerate() {
                let mut rest = bits[word];
                while rest != 0 {
                    let bit = rest & rest.wrapping_neg();
                    if holds(self.before[word] + (found & (bit - 1)).count_ones() as usize) {
                        held[word] |= bit;
                    }
                    rest ^= bit;
                }
            }
            held
        }
    }

    /// Reads what the steps ask of a segment's rows, in ascending order.
    struct RowReader<'a> {
        searcher: &'a Searcher,
        segment: &'a SegmentReader,
        /// From the first row to the last.
        docs: Range<DocId>,
        sets: &'a [TermSet],
        others: &'a [SharedQuery],
        named: &'a [Option<Test>],
        /// Per named query, the last row it was asked of and the answer.
        answers: Vec<(DocId, bool)>,
        opened: &'a [OnceLock<Arc<TermLists>>],
        /// Per term set, made by the first row that asks it.
        cursors: Vec<Option<DocUnion>>,
        /// Per other query, the same.
        scorers: Vec<Option<Box<dyn Scorer>>>,
        /// A scorer or lists that could not be opened: the search ends with it after the block.
        error: Option<tantivy::TantivyError>,
        numbers: &'a [Option<Column<u64>>],
        /// The rows read together.
        block: &'a [DocId],
        /// Per column, the first value of each row of the block; empty until one is asked.
        values: Vec<Vec<Option<u64>>>,
        /// Each word's positions in the row.
        positions: Vec<Vec<u32>>,
        places: Vec<usize>,
        doc: DocId,
        /// Its place in the block.
        at: usize,
        window: Window,
    }

    impl<'a> RowReader<'a> {
        /// `apart`: the word sets asked one by one in a window.
        fn new(
            rows: &'a Rows<'_>,
            ord: usize,
            segment: &'a SegmentReader,
            docs: Range<DocId>,
            apart: &[bool],
        ) -> RowReader<'a> {
            let sets = &rows.plan.sets[..];
            let others = &rows.plan.others[..];
            RowReader {
                searcher: rows.searcher,
                segment,
                docs,
                sets,
                others,
                named: &rows.plan.named,
                answers: vec![(TERMINATED, false); rows.plan.named.len()],
                opened: &rows.opened[ord],
                cursors: std::iter::repeat_with(|| None).take(sets.len()).collect(),
                scorers: std::iter::repeat_with(|| None).take(others.len()).collect(),
                error: None,
                numbers: &rows.numbers[ord],
                block: &[],
                values: vec![Vec::new(); rows.numbers[ord].len()],
                positions: Vec::new(),
                places: Vec::new(),
                doc: 0,
                at: 0,
                window: Window {
                    start: None,
                    found: NO_BITS,
                    before: [0; BLOCK_NUM_TINYBITSETS],
                    apart: apart.to_vec(),
                    unions: std::iter::repeat_with(|| None).take(sets.len()).collect(),
                    sets: vec![None; sets.len()],
                    named: vec![None; rows.plan.named.len()],
                    counts: Vec::new(),
                },
            }
        }

        /// The rows read next, one by one.
        fn start_block(&mut self, docs: &'a [DocId]) {
            self.block = docs;
            self.values.iter_mut().for_each(Vec::clear);
            self.window.start = None;
        }

        /// The rows read next: all those found of the window of the first.
        fn start_window(&mut self, docs: &'a [DocId]) {
            self.start_block(docs);
            let window = &mut self.window;
            let start = docs[0] - docs[0] % BLOCK_WINDOW;
            window.start = Some(start);
            window.found = NO_BITS;
            for doc in docs {
                let at = doc - start;
                window.found[(at / 64) as usize] |= 1 << (at % 64);
            }
            let mut before = 0;
            for (word, found) in window.found.iter().enumerate() {
                window.before[word] = before;
                before += found.count_ones() as usize;
            }
            window.sets.fill(None);
            window.named.fill(None);
        }

        /// The term set's lists, opened by the first who asks (None: they could not be).
        fn lists(&mut self, set: usize) -> Option<Arc<TermLists>> {
            let opened = &self.opened[set];
            if opened.get().is_none() {
                match self.sets[set].open(self.segment, self.docs.clone()) {
                    Ok(lists) => drop(opened.set(Arc::new(lists))),
                    Err(error) => self.error = Some(error),
                }
            }
            opened.get().cloned()
        }

        /// The window's rows a term of the set is in.
        fn set_bits(&mut self, set: usize) -> Bits {
            if let Some(bits) = self.window.sets[set] {
                return bits;
            }
            let apart = self.window.apart[set];
            let made = if apart { &self.window.unions[set] } else { &self.cursors[set] };
            if made.is_none() {
                let made = self.lists(set).map(DocUnion::new);
                *(if apart { &mut self.window.unions[set] } else { &mut self.cursors[set] }) = made;
            }
            let window = &mut self.window;
            let union = if apart { &mut window.unions[set] } else { &mut self.cursors[set] };
            let mut docs = [TinySet::empty(); BLOCK_NUM_TINYBITSETS];
            if let (Some(union), Some(start)) = (union, window.start) {
                union.fill_bitset_block(start, &mut docs);
            }
            let bits = both(&docs.map(|docs| u64::from_le_bytes(docs.into_bytes())), &window.found);
            window.sets[set] = Some(bits);
            bits
        }

        /// Those of `within`, some of the window's rows, that match ([`Test::is_bits`]).
        fn bits(&mut self, test: &Test, within: &Bits) -> Bits {
            if *within == NO_BITS {
                return NO_BITS;
            }
            match test {
                Test::All => *within,
                Test::Words(set) => both(&self.set_bits(*set), within),
                Test::Column { column, values } => match &self.numbers[*column] {
                    Some(numbers) if numbers.get_cardinality() == Cardinality::Multivalued => {
                        let holds = |row: usize| numbers.values_for_doc(self.block[row]).any(|v| values.holds(v));
                        self.window.filter(within, holds)
                    }
                    _ => {
                        self.read_numbers(*column);
                        let read = &self.values[*column];
                        self.window.filter(within, |row| read[row].is_some_and(|v| values.holds(v)))
                    }
                },
                Test::Covered { sets, count } => {
                    let mut held = std::mem::take(&mut self.window.counts);
                    held.clear();
                    held.resize(self.block.len(), 0);
                    for &set in sets {
                        let holding = both(&self.set_bits(set), within);
                        self.window.each(&holding, |row| held[row] += 1);
                    }
                    self.read_numbers(*count);
                    let own = &self.values[*count];
                    let covered = self.window.filter(within, |row| own[row].is_some_and(|n| n != 0 && held[row] >= n));
                    self.window.counts = held;
                    covered
                }
                Test::Named(place) => {
                    if self.window.named[*place].is_none() {
                        let (named, found) = (self.named, self.window.found);
                        let test = named[*place].as_ref().expect("planned where it is asked");
                        self.window.named[*place] = Some(self.bits(test, &found));
                    }
                    both(&self.window.named[*place].expect("set above"), within)
                }
                Test::Bool { must, should, must_not } => {
                    let mut bits = if !must.is_empty() {
                        must.iter().fold(*within, |bits, test| self.bits(test, &bits))
                    } else if !should.is_empty() {
                        let none = should.iter().fold(*within, |rest, test| without(&rest, &self.bits(test, &rest)));
                        without(within, &none)
                    } else if !must_not.is_empty() {
                        *within
                    } else {
                        NO_BITS
                    };
                    for test in must_not {
                        bits = without(&bits, &self.bits(test, &bits));
                    }
                    bits
                }
                Test::InOrder(_) | Test::Other(_) => unreachable!("asked one by one"),
            }
        }

        /// [`put`](Self::put) for all the window's rows, whose keys these are ([`Step::is_bits`]).
        fn put_window<const N: usize>(
            &mut self,
            PlacedStep { step, min, max, bits: place }: &PlacedStep<'_>,
            keys: &mut [[u64; N]],
        ) {
            let found = self.window.found;
            let within = step.when.as_ref().map_or(found, |when| self.bits(when, &found));
            let mut put = |row: usize, values: &[(u32, u64)]| {
                let mut key = Key { words: &mut keys[row], end: place.start };
                values.iter().for_each(|&(width, value)| key.put(width, value));
            };
            match &step.by {
                By::FirstOf(tests) => {
                    let width = bits(tests.len() as u64);
                    let mut rest = within;
                    for (at, test) in tests.iter().enumerate() {
                        let first = self.bits(test, &rest);
                        rest = without(&rest, &first);
                        self.window.each(&first, |row| put(row, &[(width, (tests.len() - at) as u64)]));
                    }
                }
                By::Number { column, descending } => {
                    self.read_numbers(*column);
                    let (values, width) = (&self.values[*column], bits(max.saturating_sub(*min)));
                    self.window.each(&within, |row| {
                        if let Some(v) = values[row] {
                            put(row, &[(1, 1), (width, if *descending { v - min } else { max - v })]);
                        }
                    });
                }
                By::Words(sets) => {
                    let mut held = std::mem::take(&mut self.window.counts);
                    held.clear();
                    held.resize(self.block.len(), 0);
                    // (a named query of a `when` can count in `Window::counts` too: it has its own meanwhile)
                    for CountedSet { set, when, .. } in sets {
                        let applies = when.as_ref().map_or(within, |when| self.bits(when, &within));
                        let holding = if applies == NO_BITS { NO_BITS } else { both(&self.set_bits(*set), &applies) };
                        let lacking = without(&applies, &holding);
                        self.window.each(&without(&within, &lacking), |row| held[row] += 1);
                    }
                    let width = bits(all_wanted(sets));
                    self.window.each(&within, |row| put(row, &[(width, held[row])]));
                    self.window.counts = held;
                }
                By::Closeness(words) => {
                    let held = both(&self.set_bits(words.sets[0]), &within);
                    self.window.each(&held, |row| put(row, &[(bits(1), 1), (1, 1), (SPAN_BITS, u64::from(u32::MAX))]));
                }
                By::Text { .. } => unreachable!("asked one by one"),
            }
        }

        /// The row's first value in a number column.
        fn number(&mut self, column: usize) -> Option<u64> {
            self.read_numbers(column);
            self.values[column][self.at]
        }

        /// Reads a number column for the block.
        fn read_numbers(&mut self, column: usize) {
            let values = &mut self.values[column];
            if values.is_empty() {
                values.resize(self.block.len(), None);
                if let Some(column) = &self.numbers[column] {
                    column.first_vals(self.block, values);
                }
            }
        }

        /// The term set's cursor, when a term of it is in the row.
        fn holding(&mut self, set: usize) -> Option<&mut DocUnion> {
            if self.cursors[set].is_none() {
                self.cursors[set] = self.lists(set).map(DocUnion::new);
            }
            let cursor = self.cursors[set].as_mut()?;
            cursor.holds(self.doc).then_some(cursor)
        }

        /// How often the set's terms are in the row, as far as `wanted`.
        fn count(&mut self, set: usize, wanted: u32) -> u32 {
            match self.holding(set) {
                Some(_) if wanted == 1 => 1,
                Some(cursor) => cursor.term_freq().min(wanted),
                None => 0,
            }
        }

        fn matches(&mut self, test: &Test) -> bool {
            match test {
                Test::All => true,
                Test::Words(set) => self.count(*set, 1) == 1,
                Test::Column { column, values } => match &self.numbers[*column] {
                    Some(numbers) if numbers.get_cardinality() == Cardinality::Multivalued => {
                        numbers.values_for_doc(self.doc).any(|v| values.holds(v))
                    }
                    _ => self.number(*column).is_some_and(|v| values.holds(v)),
                },
                Test::Covered { sets, count } => {
                    let own = self.number(*count).unwrap_or(0);
                    if own == 0 || own > sets.len() as u64 {
                        return false;
                    }
                    let mut held = 0;
                    sets.iter().any(|&set| {
                        held += u64::from(self.count(set, 1));
                        held == own
                    })
                }
                Test::Named(place) => {
                    let (asked, answer) = self.answers[*place];
                    if asked == self.doc {
                        return answer;
                    }
                    if let (Some(start), Some(bits)) = (self.window.start, &self.window.named[*place]) {
                        let at = self.doc - start;
                        return bits[(at / 64) as usize] >> (at % 64) & 1 == 1;
                    }
                    let named = self.named;
                    let answer = self.matches(named[*place].as_ref().expect("planned where it is asked"));
                    self.answers[*place] = (self.doc, answer);
                    answer
                }
                Test::InOrder(words) => {
                    self.read_positions(words);
                    self.in_order(words)
                }
                Test::Other(other) => {
                    let scorer = self.scorers[*other].get_or_insert_with(|| {
                        let weight = self.others[*other].weight(EnableScoring::disabled_from_searcher(self.searcher));
                        weight.and_then(|weight| weight.scorer(self.segment, 1.0)).unwrap_or_else(|error| {
                            self.error = Some(error);
                            Box::new(EmptyScorer)
                        })
                    });
                    if scorer.doc() < self.doc {
                        scorer.seek(self.doc);
                    }
                    scorer.doc() == self.doc
                }
                Test::Bool { must, should, must_not } => {
                    let wanted = if !must.is_empty() {
                        must.iter().all(|t| self.matches(t))
                    } else if !should.is_empty() {
                        should.iter().any(|t| self.matches(t))
                    } else {
                        !must_not.is_empty()
                    };
                    wanted && !must_not.iter().any(|t| self.matches(t))
                }
            }
        }

        /// Reads each word's positions in the row.
        fn read_positions(&mut self, words: &PlacedWords) {
            let mut positions = std::mem::take(&mut self.positions);
            positions.resize_with(words.sets.len().max(positions.len()), Vec::new);
            for (positions, &set) in positions.iter_mut().zip(&words.sets) {
                positions.clear();
                if let Some(cursor) = self.holding(set) {
                    cursor.append_positions_with_offset(0, positions);
                }
            }
            self.positions = positions;
        }

        /// Whether the words in the row, their positions read, stand in the order given.
        fn in_order(&self, words: &PlacedWords) -> bool {
            let mut from = 0;
            let mut held = words.words.iter().map(|&word| &self.positions[word]).filter(|p| !p.is_empty());
            held.all(|positions| {
                let next = positions.get(positions.partition_point(|&p| p < from));
                from = next.map_or(from, |p| p + 1);
                next.is_some()
            })
        }

        /// How many of the words are in the row, whether in the order given, and the smallest distance
        /// from the first to the last of them (words may stand at one position). None: no word is.
        fn closeness(&mut self, words: &PlacedWords) -> Option<(u64, bool, u32)> {
            if words.words.len() == 1 {
                return self.holding(words.sets[0]).map(|_| (1, true, 0));
            }
            self.read_positions(words);
            let in_order = self.in_order(words);
            let of_words = &mut self.positions[..words.sets.len()];
            of_words.sort_by_key(Vec::is_empty);
            let found = of_words.partition_point(|p| !p.is_empty());
            self.places.clear();
            self.places.resize(found, 0);
            (found > 0).then(|| (found as u64, in_order, smallest_range(&of_words[..found], &mut self.places)))
        }

        /// Puts the row's number in a step in its key: the larger, the earlier.
        fn put<const N: usize>(
            &mut self,
            PlacedStep { step, min, max, .. }: &PlacedStep<'_>,
            text: impl Fn(usize) -> Option<u64>,
            key: &mut Key<'_, N>,
        ) {
            if !step.when.as_ref().is_none_or(|when| self.matches(when)) {
                return; // (0: as a row with nothing to show)
            }
            match &step.by {
                By::FirstOf(tests) => {
                    let first = tests.iter().position(|t| self.matches(t));
                    key.put(bits(tests.len() as u64), first.map_or(0, |at| (tests.len() - at) as u64));
                }
                By::Number { column, descending } | By::Text { column, descending } => {
                    let value = match &step.by {
                        By::Text { .. } => text(*column),
                        _ => self.number(*column),
                    };
                    key.put(1, u64::from(value.is_some()));
                    let from_last = |v: u64| if *descending { v - min } else { max - v };
                    key.put(bits(max.saturating_sub(*min)), value.map_or(0, from_last));
                }
                By::Words(sets) => {
                    let held = sets.iter().map(|CountedSet { set, wanted, when }| {
                        let applies = when.as_ref().is_none_or(|when| self.matches(when));
                        u64::from(if applies { self.count(*set, *wanted) } else { *wanted })
                    });
                    key.put(bits(all_wanted(sets)), held.sum());
                }
                By::Closeness(words) => {
                    if let Some((found, in_order, span)) = self.closeness(words) {
                        key.put(bits(words.sets.len() as u64), found);
                        key.put(1, u64::from(in_order));
                        key.put(SPAN_BITS, u64::from(u32::MAX - span));
                    }
                }
            }
        }
    }

    /// A row's numbers, one after the other from the highest bit down.
    struct Key<'a, const N: usize> {
        words: &'a mut [u64; N],
        end: u32,
    }

    impl<const N: usize> Key<'_, N> {
        /// `value` in the next `width` bits (at most 64).
        fn put(&mut self, width: u32, value: u64) {
            self.end += width;
            if value == 0 {
                return;
            }
            let last = self.end - 1;
            let (word, shift) = ((last / 64) as usize, 63 - last % 64);
            self.words[word] |= value << shift;
            let above = value.checked_shr(64 - shift).unwrap_or(0);
            if above != 0 {
                self.words[word - 1] |= above;
            }
        }
    }
}

fn bad<T>(message: impl Into<String>) -> Result<T> {
    Err(Error::Unsupported(message.into()))
}

/// An open documents index (a cheap handle: clones share the index).
#[derive(Clone)]
pub struct DocIndex {
    index: Index,
    schema: ResolvedSchema,
    reader: IndexReader,
    dir: PathBuf,
    /// Opened read-only ([`DocIndex::open_read_only`]).
    read_only: bool,
    /// Set by [`DocIndex::create`] when it kept the existing index to
    /// replace it in place: the first writer deletes every document.
    replace: std::sync::Arc<std::sync::atomic::AtomicBool>,
    /// This handle's shared open lock (clones share it).
    _open_lock: Option<std::sync::Arc<crate::index::locks::open::OpenLock>>,
}

/// The tokenizers a field may name.
fn tokenizers() -> tantivy::tokenizer::TokenizerManager {
    let manager = tantivy::tokenizer::TokenizerManager::default();
    crate::register_hebrew_tokenizer(&manager);
    manager
}

fn check_tokenizers(spec: &SchemaSpec, manager: &tantivy::tokenizer::TokenizerManager) -> Result<()> {
    for f in &spec.fields {
        if let Some(name) = &f.tokenizer {
            if manager.get(name).is_none() {
                return bad(format!("field '{}': unknown tokenizer '{name}'", f.name));
            }
        }
    }
    Ok(())
}

/// A query tree. Every leaf names its field; a text value is ONE term as it
/// is in the dictionary (the host tokenizes its query itself).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum DocQuery {
    All,
    Term {
        field: String,
        value: Value,
    },
    /// Any of the values.
    Terms {
        field: String,
        values: Vec<Value>,
    },
    Prefix {
        field: String,
        value: String,
    },
    /// `*` = any run, `?` = one character, `\` escapes the next character.
    Wildcard {
        field: String,
        pattern: String,
    },
    /// A regular expression over a whole term.
    Regex {
        field: String,
        pattern: String,
    },
    Fuzzy {
        field: String,
        value: String,
        distance: u8,
        /// A swap of two adjacent characters counts as one edit.
        #[serde(default)]
        transposition: bool,
        /// Matches terms that START within the distance of the value.
        #[serde(default)]
        prefix: bool,
        /// At most this many matched terms, ONE cap over the whole index (all
        /// segments together), the best by `expansion_rank` kept. None or 0 = all.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_expansions: Option<usize>,
        /// The order the cap keeps terms by (and, for `relative_similarity`,
        /// which terms match at all). None = `edits`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        expansion_rank: Option<ExpansionRank>,
    },
    /// An inclusive range; a missing bound is open.
    Range {
        field: String,
        #[serde(default)]
        min: Option<Value>,
        #[serde(default)]
        max: Option<Value>,
    },
    Bool {
        #[serde(default)]
        must: Vec<DocQuery>,
        #[serde(default)]
        should: Vec<DocQuery>,
        #[serde(default)]
        must_not: Vec<DocQuery>,
    },
    /// In a step of an order or a rule, or a flag beside them, alone: `field` holds none but `values`. `count` = the fast u64 field
    /// of how many different words the document has there (none, or 0: it does not match).
    Covered {
        field: String,
        values: Vec<String>,
        count: String,
    },
    /// There alone, too: those of `words` the document has in `field` stand there in the order
    /// given (a word given twice must stand there twice). A document with none of them matches.
    InOrder {
        field: String,
        words: Vec<String>,
    },
    /// Every match of `query` scores `score`.
    Const {
        query: Box<DocQuery>,
        score: f32,
    },
    Boost {
        query: Box<DocQuery>,
        boost: f32,
    },
    /// The query of that name in [`MatchRequest::queries`].
    Named {
        name: String,
    },
}

impl DocQuery {
    /// Whether `is` says so of the query or of one inside it.
    fn any(&self, is: &mut dyn FnMut(&DocQuery) -> bool) -> bool {
        is(self)
            || match self {
                DocQuery::Bool { must, should, must_not } => {
                    must.iter().chain(should).chain(must_not).any(|query| query.any(is))
                }
                DocQuery::Const { query, .. } | DocQuery::Boost { query, .. } => query.any(is),
                _ => false,
            }
    }
}

/// A query that others of the request name instead of holding it ([`DocQuery::Named`]).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct NamedQuery {
    pub name: String,
    pub query: DocQuery,
}

/// The place in `queries` of the one named `name`.
fn place_named(queries: &[NamedQuery], name: &str) -> Result<usize> {
    match queries.iter().position(|query| query.name == name) {
        Some(place) => Ok(place),
        None => bad(format!("no query is named '{name}' here (a search request's 'queries' give the names, each before its use)")),
    }
}

/// Refuses a name given twice, and one used in `queries` that no earlier entry has: so no query
/// holds itself.
fn check_names(queries: &[NamedQuery]) -> Result<()> {
    for (place, NamedQuery { name, query }) in queries.iter().enumerate() {
        let earlier = &queries[..place];
        if earlier.iter().any(|query| query.name == *name) {
            return bad(format!("two queries are named '{name}'"));
        }
        let mut names: Result<()> = Ok(());
        query.any(&mut |query| {
            if let DocQuery::Named { name } = query {
                names = place_named(earlier, name).map(drop);
            }
            names.is_err()
        });
        names?;
    }
    Ok(())
}

/// A term whose positions a search reads for every match.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TermRef {
    pub field: String,
    pub value: Value,
}

/// What a search returns beside the matches themselves.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct MatchRequest {
    /// Queries that stand once here and are named wherever a query stands: in the search's own, in
    /// `flags`, `order` and `leave_out`, and in a later entry of this list. The steps ask one once per
    /// row; the search's own query is built with a copy at every use, so names within names multiply.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub queries: Vec<NamedQuery>,
    /// Fast fields to read for every match.
    #[serde(default)]
    pub fast: Vec<String>,
    /// Terms whose positions (or presence, on a field without positions) are
    /// read for every match.
    #[serde(default)]
    pub positions: Vec<TermRef>,
    /// Terms whose PRESENCE is read for every match, as one bit set per match
    /// (term `i` = bit `i % 64` of the match's word `i / 64`): cheaper than
    /// `positions` when only whether a match holds each term matters.
    #[serde(default)]
    pub presence: Vec<TermRef>,
    /// Sub-queries whose MATCH is read for every match, as one bit set per
    /// match laid out like `presence` (query `i` = bit `i % 64` of word `i / 64`):
    /// what several searches would tell apart, from one search on one view. With `order` or
    /// `leave_out` a flag may be any query a step may ask, and one they ask too is read once.
    #[serde(default)]
    pub flags: Vec<DocQuery>,
    #[serde(default)]
    pub scores: bool,
    /// The order the matches (and everything read for them) come in, its most important step
    /// first; None = index order. Not with `scores`: an ordered search computes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Vec<order::OrderStep>>,
    /// Rules that leave matches out before anything is read for them. Not with `scores`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub leave_out: Vec<order::LeaveOut>,
}

/// Values per match, flat: `counts[i]` values of match `i`, then match `i + 1`'s,
/// in `values` (one allocation for all matches, not one per match).
#[derive(Clone, Debug, PartialEq)]
pub struct Ragged<T> {
    pub counts: Vec<u32>,
    pub values: Vec<T>,
}

impl<T> Default for Ragged<T> {
    fn default() -> Self {
        Ragged { counts: Vec::new(), values: Vec::new() }
    }
}

impl<T: Clone> Ragged<T> {
    /// Appends one match's values.
    pub fn push_row(&mut self, row: impl IntoIterator<Item = T>) {
        let before = self.values.len();
        self.values.extend(row);
        self.counts.push((self.values.len() - before) as u32);
    }

    /// The matches in `order` (their numbers).
    fn reordered(&self, order: &[u32]) -> Self {
        let mut end = 0;
        let starts: Vec<usize> = self
            .counts
            .iter()
            .map(|&n| {
                end += n as usize;
                end - n as usize
            })
            .collect();
        let mut out = Ragged {
            counts: Vec::with_capacity(self.counts.len()),
            values: Vec::with_capacity(self.values.len()),
        };
        for row in order.iter().map(|&row| row as usize) {
            let count = self.counts[row];
            out.counts.push(count);
            out.values.extend_from_slice(&self.values[starts[row]..starts[row] + count as usize]);
        }
        out
    }

    /// Every match's values, one `Vec` per match.
    pub fn rows(&self) -> Vec<Vec<T>> {
        let mut at = 0;
        self.counts
            .iter()
            .map(|&n| {
                let row = self.values[at..at + n as usize].to_vec();
                at += n as usize;
                row
            })
            .collect()
    }
}

/// The order a capped fuzzy expansion keeps its terms by.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpansionRank {
    /// Fewest edits, then fewest characters, then term bytes.
    Edits,
    /// Lucene's fuzzy order: similarity `1 - edits / min(term chars, value
    /// chars)` (f32) highest first, then term bytes; a term whose similarity
    /// is not above 0 (more edits than either side's length allows) does not
    /// match, capped or not.
    RelativeSimilarity,
}

/// A fuzzy term query whose expansion is ranked and capped once over every
/// segment of the searcher it runs on, then searched as a term set.
#[derive(Clone, Debug)]
struct RankedFuzzyQuery {
    fuzzy: FuzzyTermQuery,
    field: Field,
    value: String,
    transposition: bool,
    cap: Option<usize>,
    rank: ExpansionRank,
}

impl RankedFuzzyQuery {
    /// The kept terms, best first.
    fn terms(&self, searcher: &tantivy::Searcher) -> tantivy::Result<Vec<String>> {
        let dfa = self.fuzzy.automaton()?;
        let mut found = std::collections::BTreeSet::new();
        for segment in searcher.segment_readers() {
            let inverted = segment.inverted_index(self.field)?;
            let mut stream = inverted.terms().search(&dfa).into_stream()?;
            while stream.advance() {
                if let Ok(term) = std::str::from_utf8(stream.key()) {
                    found.insert(term.to_owned());
                }
            }
        }
        let value: Vec<char> = self.value.chars().collect();
        let mut ranked: Vec<(f32, u32, String)> = Vec::with_capacity(found.len());
        for term in found {
            let chars: Vec<char> = term.chars().collect();
            let edits = osa_distance(&value, &chars, self.transposition);
            let shortest = chars.len().min(value.len());
            let similarity = if edits == 0 { 1.0 } else { 1.0f32 - edits as f32 / shortest as f32 };
            if self.rank == ExpansionRank::RelativeSimilarity && edits > 0 && similarity <= 0.0 {
                continue;
            }
            let key = match self.rank {
                ExpansionRank::Edits => edits as f32 * 1e6 + chars.len() as f32,
                ExpansionRank::RelativeSimilarity => -similarity,
            };
            ranked.push((key, edits, term));
        }
        // BTreeSet order = term bytes, kept by the stable sort for ties
        ranked.sort_by(|a, b| a.0.total_cmp(&b.0));
        if let Some(cap) = self.cap {
            ranked.truncate(cap);
        }
        Ok(ranked.into_iter().map(|(_, _, t)| t).collect())
    }
}

impl Query for RankedFuzzyQuery {
    fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
        let Some(searcher) = scoring.searcher() else {
            return Err(tantivy::TantivyError::InvalidArgument(
                "a capped or ranked fuzzy query needs a searcher".into(),
            ));
        };
        let terms = self.terms(searcher)?.iter().map(|t| Term::from_field_text(self.field, t)).collect::<Vec<_>>();
        TermSetQuery::new(terms).weight(scoring)
    }
}

/// So many values of a `terms` query at most are a union of term queries, more a `TermSetQuery`.
/// The term set decodes its shorter lists whole and its long ones in windows of 65536 docs or more
/// (tantivy's `TermLists`, `DocUnion::scanning`); the union reads on in windows of 4096
/// (`BufferedUnionScorer`), so an intersection passes over most of long lists. But each of its
/// windows asks every list again: in 65536 docs so many lists are asked at most 256 times, about two
/// blocks' worth of docs.
const FEW_TERMS: usize = 16;

/// Whether `query` holds a fuzzy node with a cap or a rank.
fn has_ranked_fuzzy(query: &DocQuery) -> bool {
    query.any(&mut |query| match query {
        DocQuery::Fuzzy { max_expansions, expansion_rank, .. } => max_expansions.is_some() || expansion_rank.is_some(),
        _ => false,
    })
}

/// Edit distance in characters; with `transposition` a swap of two adjacent
/// characters is one edit (optimal string alignment, as the Levenshtein DFA).
fn osa_distance(a: &[char], b: &[char], transposition: bool) -> u32 {
    let w = b.len() + 1;
    let mut d = vec![0u32; (a.len() + 1) * w];
    for i in 0..=a.len() {
        d[i * w] = i as u32;
    }
    for j in 0..=b.len() {
        d[j] = j as u32;
    }
    for i in 1..=a.len() {
        for j in 1..=b.len() {
            let cost = u32::from(a[i - 1] != b[j - 1]);
            let mut best = (d[(i - 1) * w + j] + 1).min(d[i * w + j - 1] + 1).min(d[(i - 1) * w + j - 1] + cost);
            if transposition && i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(d[(i - 2) * w + j - 2] + 1);
            }
            d[i * w + j] = best;
        }
    }
    d[a.len() * w + b.len()]
}

/// One fast field's values, one per match.
#[derive(Clone, Debug, PartialEq)]
pub enum ColumnValues {
    /// Each match's values: u64 as is, i64 as its two's complement bits, f64
    /// as its bits.
    Numbers(Ragged<u64>),
    /// Each match's values of a text field (as fed, whole).
    Strings(Vec<Vec<String>>),
    /// Each match's values of a bytes field.
    Bytes(Vec<Vec<Vec<u8>>>),
}

/// Every match of a search, in index order (segment, then document: the sort
/// key's order inside a segment) or in the request's `order`.
#[derive(Clone, Default)]
pub struct Matches {
    /// The view of the index the search ran on; [`Matches::document`] reads from it.
    searcher: Option<tantivy::Searcher>,
    /// Each match's address, for [`Matches::document`]: segment << 32 | doc.
    pub addresses: Vec<u64>,
    /// Per requested fast field.
    pub columns: Vec<ColumnValues>,
    /// Per requested term, per match: the term's positions in the document
    /// (ascending). On a field without positions: one `0` when the document
    /// holds the term. Empty when it does not.
    pub positions: Vec<Ragged<u32>>,
    /// Per match, when asked for.
    pub scores: Vec<f32>,
    /// The `presence` terms' bit sets: [`Matches::presence_words`] u64 per
    /// match, in match order (term `i` = bit `i % 64` of word `i / 64`).
    pub presence: Vec<u64>,
    /// u64 words per match in [`Matches::presence`]: ceil(presence terms / 64).
    pub presence_words: usize,
    /// The `flags` sub-queries' bit sets: [`Matches::flag_words`] u64 per match,
    /// in match order (query `i` = bit `i % 64` of word `i / 64`).
    pub flags: Vec<u64>,
    /// u64 words per match in [`Matches::flags`]: ceil(flag queries / 64).
    pub flag_words: usize,
}

impl Matches {
    /// Puts the matches in `order` (their numbers), with everything read for them.
    fn reorder(&mut self, order: &[u32]) {
        self.addresses = order.iter().map(|&row| self.addresses[row as usize]).collect();
        for column in &mut self.columns {
            match column {
                ColumnValues::Numbers(values) => *values = values.reordered(order),
                ColumnValues::Strings(values) => *values = order.iter().map(|&r| std::mem::take(&mut values[r as usize])).collect(),
                ColumnValues::Bytes(values) => *values = order.iter().map(|&r| std::mem::take(&mut values[r as usize])).collect(),
            }
        }
        for positions in &mut self.positions {
            *positions = positions.reordered(order);
        }
        for (bits, words) in [(&mut self.presence, self.presence_words), (&mut self.flags, self.flag_words)] {
            *bits = order.iter().map(|&row| row as usize).flat_map(|row| &bits[row * words..(row + 1) * words]).copied().collect();
        }
    }
}

impl DocIndex {
    /// Creates a fresh index in `dir`, wiping whatever it held.
    ///
    /// When another handle or process has the index open it cannot be
    /// wiped: with the same schema the existing index is kept and the first
    /// writer deletes every document (uncommitted), so its commit replaces
    /// the index at once while readers keep their snapshot until then; with
    /// another schema [`Error::Busy`] (retry when it is closed). Another
    /// process's update: [`Error::Busy`].
    pub fn create(dir: &Path, spec: SchemaSpec) -> Result<DocIndex> {
        use crate::index::locks::{open, update};
        let (schema, settings) = spec.build()?;
        check_tokenizers(&spec, &tokenizers())?;
        fs::create_dir_all(dir)?;
        let _update = update::take(dir, update::Phase::Writing, None)?;
        let Some(exclusive) = open::exclusive(dir)? else {
            if SchemaSpec::load(dir)?.as_ref() == Some(&spec) && dir.join("meta.json").exists() {
                let index = Self::open_with(dir, false)?;
                index.replace.store(true, std::sync::atomic::Ordering::Release);
                return Ok(index);
            }
            return Err(Error::Busy(format!(
                "{}the index in {} is open in another handle or process and its schema differs: retry when it is closed",
                crate::index::locks::BUSY_PREFIX,
                dir.display()
            )));
        };
        crate::index::locks::wipe_contents(dir)?;
        let index = Index::create(crate::throttle::ram_cleanup::open(dir)?, schema, settings)?;
        spec.save(dir)?;
        drop(exclusive);
        let open_lock = open::shared(dir, true)?;
        Self::wrap(index, spec, dir, false, open_lock)
    }

    /// Opens an existing index with the schema it was created with.
    pub fn open(dir: &Path) -> Result<DocIndex> {
        Self::open_with(dir, false)
    }

    /// Opens an existing index READ-ONLY (a directory that belongs to
    /// another program): no writer, no lock file created.
    pub fn open_read_only(dir: &Path) -> Result<DocIndex> {
        Self::open_with(dir, true)
    }

    fn open_with(dir: &Path, read_only: bool) -> Result<DocIndex> {
        let open_lock = crate::index::locks::open::shared(dir, !read_only)?;
        let Some(spec) = SchemaSpec::load(dir)? else {
            return bad("the index has no schema spec");
        };
        let index = Index::open(crate::throttle::ram_cleanup::open(dir)?)?;
        Self::wrap(index, spec, dir, read_only, open_lock)
    }

    fn wrap(
        index: Index,
        spec: SchemaSpec,
        dir: &Path,
        read_only: bool,
        open_lock: Option<crate::index::locks::open::OpenLock>,
    ) -> Result<DocIndex> {
        crate::register_hebrew_tokenizer(index.tokenizers());
        check_tokenizers(&spec, index.tokenizers())?;
        let schema = ResolvedSchema::new(spec, &index.schema())?;
        let reader = index.reader_builder().reload_policy(ReloadPolicy::Manual).try_into()?;
        Ok(DocIndex {
            index,
            schema,
            reader,
            dir: dir.to_path_buf(),
            read_only,
            replace: Default::default(),
            _open_lock: open_lock.map(std::sync::Arc::new),
        })
    }

    /// True when the handle was opened with [`Self::open_read_only`].
    pub fn is_read_only(&self) -> bool {
        self.read_only
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn spec(&self) -> &SchemaSpec {
        &self.schema.spec
    }

    /// The current snapshot, as searches see it now.
    pub fn searcher(&self) -> tantivy::Searcher {
        self.reader.searcher()
    }

    /// Live documents in the view searches use.
    pub fn num_docs(&self) -> u64 {
        self.reader.searcher().num_docs()
    }

    /// Shows the latest commit to the searches that start after it.
    pub fn reload(&self) -> Result<()> {
        Ok(self.reader.reload()?)
    }

    /// True when the last commit on disk is not this handle's snapshot
    /// (cheap: meta.json's segments and delete stamps; see
    /// [`crate::LineIndex::changed`]).
    pub fn changed(&self) -> Result<bool> {
        crate::index::lines::snapshot_differs(&self.index, &self.reader.searcher())
    }

    /// Reloads when [`Self::changed`]; true when it did.
    pub fn reload_if_changed(&self) -> Result<bool> {
        if !self.changed()? {
            return Ok(false);
        }
        self.reload()?;
        Ok(true)
    }

    /// The payload of the latest commit.
    pub fn committed_payload(&self) -> Result<Option<String>> {
        Ok(self.index.load_metas()?.payload)
    }

    ///
    /// The writer holds the directory's update lock while it lives
    /// ([`crate::index::locks::update`]): [`Error::Busy`] while another
    /// process updates it.
    pub fn writer(&self, heap_bytes: usize, num_threads: usize) -> Result<DocWriter> {
        if self.read_only {
            return bad("the index was opened read-only");
        }
        let update = crate::index::locks::update::take(&self.dir, crate::index::locks::update::Phase::Writing, None)?;
        let writer = if num_threads == 0 {
            self.index.writer(heap_bytes)?
        } else {
            self.index.writer_with_num_threads(num_threads, heap_bytes)?
        };
        let mut replacing = None;
        if self.replace.swap(false, std::sync::atomic::Ordering::AcqRel) {
            if let Err(e) = writer.delete_all_documents() {
                self.replace.store(true, std::sync::atomic::Ordering::Release);
                return Err(e.into());
            }
            replacing = Some(self.replace.clone());
        }
        // what earlier writers left goes now, as at a LineWriter's open
        let _ = writer.garbage_collect_files().wait();
        crate::index::lines::remove_leftover_segments(&writer, &self.searcher(), &self.dir);
        Ok(DocWriter { index: self.clone(), writer, replacing: crate::index::lines::ReplaceHold(replacing), _update: update })
    }

    fn term(&self, field: Field, spec: &FieldSpec, value: &Value) -> Result<Term> {
        let wrong = || Error::Unsupported(format!("field '{}': the value {value} does not fit its type", spec.name));
        Ok(match spec.field_type {
            FieldType::U64 => Term::from_field_u64(field, value.as_u64().ok_or_else(wrong)?),
            FieldType::I64 => Term::from_field_i64(field, value.as_i64().ok_or_else(wrong)?),
            FieldType::F64 => Term::from_field_f64(field, value.as_f64().ok_or_else(wrong)?),
            FieldType::Text => Term::from_field_text(field, value.as_str().ok_or_else(wrong)?),
            FieldType::Facet => {
                Term::from_facet(field, &Facet::from_text(value.as_str().ok_or_else(wrong)?).map_err(|_| wrong())?)
            }
            FieldType::Bytes => {
                let bytes = crate::base64::decode(value.as_str().ok_or_else(wrong)?).map_err(|_| wrong())?;
                Term::from_field_bytes(field, &bytes)
            }
        })
    }

    fn searchable(&self, name: &str) -> Result<(Field, &FieldSpec)> {
        let (field, spec) = self.schema.field(name)?;
        if !spec.indexed && spec.field_type != FieldType::Facet {
            return bad(format!("field '{name}' is not indexed"));
        }
        Ok((field, spec))
    }

    fn text(&self, name: &str) -> Result<Field> {
        let (field, spec) = self.searchable(name)?;
        if spec.field_type != FieldType::Text {
            return bad(format!("field '{name}' is not a text field"));
        }
        Ok(field)
    }

    /// The tantivy query a tree stands for. A `named` query is refused: no request gives it.
    pub fn build_query(&self, query: &DocQuery) -> Result<Box<dyn Query>> {
        self.build(query, &[], None)
    }

    /// [`DocIndex::build_query`], with the request's named `queries`; with `others`, of an ordered
    /// search: its queries that are no terms run on the weights it shares with its steps.
    fn build(
        &self,
        query: &DocQuery,
        queries: &[NamedQuery],
        mut others: Option<&mut order::Others<'_>>,
    ) -> Result<Box<dyn Query>> {
        if let Some(others) = others.as_deref_mut() {
            use DocQuery::{Fuzzy, Prefix, Range, Regex, Wildcard};
            if matches!(query, Prefix { .. } | Wildcard { .. } | Regex { .. } | Fuzzy { .. } | Range { .. }) {
                return others.query(query);
            }
        }
        Ok(match query {
            DocQuery::All => Box::new(AllQuery),
            DocQuery::Term { field, value } => {
                let (f, spec) = self.searchable(field)?;
                let term = self.term(f, spec, value)?;
                Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs))
            }
            DocQuery::Terms { field, values } => {
                let (f, spec) = self.searchable(field)?;
                let terms = values.iter().map(|v| self.term(f, spec, v)).collect::<Result<Vec<_>>>()?;
                if terms.len() > FEW_TERMS {
                    Box::new(TermSetQuery::new(terms))
                } else {
                    let term = |term| -> Box<dyn Query> { Box::new(TermQuery::new(term, IndexRecordOption::Basic)) };
                    let any = BooleanQuery::union(terms.into_iter().map(term).collect());
                    Box::new(ConstScoreQuery::new(Box::new(any), 1.0)) // (a term set's score)
                }
            }
            DocQuery::Prefix { field, value } => {
                Box::new(RegexQuery::from_pattern(&format!("(?s){}.*", regex_literal(value)), self.text(field)?)?)
            }
            DocQuery::Wildcard { field, pattern } => {
                Box::new(RegexQuery::from_pattern(&wildcard_regex(pattern), self.text(field)?)?)
            }
            DocQuery::Regex { field, pattern } => Box::new(RegexQuery::from_pattern(pattern, self.text(field)?)?),
            DocQuery::Fuzzy { field, value, distance, transposition, prefix, max_expansions, expansion_rank } => {
                let f = self.text(field)?;
                let term = Term::from_field_text(f, value);
                if *distance > 2 {
                    return bad("a fuzzy distance is at most 2");
                }
                let fuzzy = if *prefix {
                    FuzzyTermQuery::new_prefix(term, *distance, *transposition)
                } else {
                    FuzzyTermQuery::new(term, *distance, *transposition)
                };
                if max_expansions.is_none() && expansion_rank.is_none() {
                    Box::new(fuzzy)
                } else {
                    if *prefix {
                        return bad("a prefix fuzzy query takes no max_expansions / expansion_rank");
                    }
                    Box::new(RankedFuzzyQuery {
                        fuzzy,
                        field: f,
                        value: value.clone(),
                        transposition: *transposition,
                        cap: max_expansions.filter(|&n| n > 0),
                        rank: expansion_rank.unwrap_or(ExpansionRank::Edits),
                    })
                }
            }
            DocQuery::Range { field, min, max } => {
                let (f, spec) = self.schema.field(field)?;
                if !spec.indexed && !spec.fast {
                    return bad(format!("field '{field}' is neither indexed nor fast"));
                }
                if min.is_none() && max.is_none() {
                    return bad("a range needs at least one bound");
                }
                let bound = |v: &Option<Value>| -> Result<Bound<Term>> {
                    Ok(match v {
                        Some(v) => Bound::Included(self.term(f, spec, v)?),
                        None => Bound::Unbounded,
                    })
                };
                Box::new(RangeQuery::new(bound(min)?, bound(max)?))
            }
            DocQuery::Bool { must, should, must_not } => {
                let mut clauses = Vec::with_capacity(must.len() + should.len() + must_not.len());
                for (occur, list) in [(Occur::Must, must), (Occur::Should, should), (Occur::MustNot, must_not)] {
                    for q in list {
                        clauses.push((occur, self.build(q, queries, others.as_deref_mut())?));
                    }
                }
                if must.is_empty() && should.is_empty() && !must_not.is_empty() {
                    // only exclusions: everything but them
                    clauses.push((Occur::Must, Box::new(AllQuery)));
                }
                Box::new(BooleanQuery::new(clauses))
            }
            DocQuery::Covered { .. } | DocQuery::InOrder { .. } => {
                return bad("a 'covered' or 'in_order' query stands in a step of an order or a rule, or in a flag beside them, alone")
            }
            DocQuery::Const { query, score } => Box::new(ConstScoreQuery::new(self.build(query, queries, others)?, *score)),
            DocQuery::Boost { query, boost } => Box::new(BoostQuery::new(self.build(query, queries, others)?, *boost)),
            DocQuery::Named { name } => self.build(&queries[place_named(queries, name)?].query, queries, others)?,
        })
    }

    /// Every match of `query`, with what `request` asks for.
    pub fn search(&self, query: &DocQuery, request: &MatchRequest) -> Result<Matches> {
        self.search_cancellable(query, request, None)
    }

    /// Tests only: the plan of `request` carried out on every document, with `cancel`.
    #[doc(hidden)]
    pub fn plan_for_tests(&self, request: &MatchRequest, cancel: &CancelToken) -> Result<Vec<u32>> {
        let (searcher, others) = (self.reader.searcher(), order::Others::new(self));
        let order = request.order.as_deref().unwrap_or_default();
        let plan = order::Plan::new(others, &request.queries, order, &request.leave_out, &request.flags)?;
        let mut found: Vec<Vec<_>> = searcher.segment_readers().iter().map(|s| (0..s.max_doc()).collect()).collect();
        Ok(plan.ordered(&searcher, &mut found, Some(cancel))?.0)
    }

    /// As [`DocIndex::search`]; stops with [`Error::Cancelled`] soon after
    /// `cancel` is cancelled (checked per segment and every 4096 docs).
    pub fn search_cancellable(&self, query: &DocQuery, request: &MatchRequest, cancel: Option<&CancelToken>) -> Result<Matches> {
        CancelToken::check(cancel)?;
        let has_plan = request.order.is_some() || !request.leave_out.is_empty();
        if request.scores && has_plan {
            return bad("a search with an order or leave_out rules computes no scores");
        }
        let queries = &request.queries[..];
        check_names(queries)?;
        let searcher = self.reader.searcher();
        let (query, plan) = match has_plan {
            false => (self.build(query, queries, None)?, None),
            true => {
                let mut others = order::Others::new(self);
                let query = self.build(query, queries, Some(&mut others))?;
                let order = request.order.as_deref().unwrap_or_default();
                (query, Some(order::Plan::new(others, queries, order, &request.leave_out, &request.flags)?))
            }
        };
        let scoring = if request.scores {
            EnableScoring::enabled_from_searcher(&searcher)
        } else {
            EnableScoring::disabled_from_searcher(&searcher)
        };
        let weight = query.weight(scoring)?;
        let fast = request.fast.iter().map(|name| self.schema.field(name).map(|(_, s)| s)).collect::<Result<Vec<_>>>()?;
        for f in &fast {
            if !f.fast {
                return bad(format!("field '{}' is not a fast field", f.name));
            }
        }
        let terms = request
            .positions
            .iter()
            .map(|t| {
                let (field, spec) = self.searchable(&t.field)?;
                Ok((self.term(field, spec, &t.value)?, spec.positions))
            })
            .collect::<Result<Vec<_>>>()?;
        let presence = request
            .presence
            .iter()
            .map(|t| {
                let (field, spec) = self.searchable(&t.field)?;
                self.term(field, spec, &t.value)
            })
            .collect::<Result<Vec<_>>>()?;
        let presence_words = presence.len().div_ceil(64);
        let flag_words = request.flags.len().div_ceil(64);
        // (a plan reads the flags with its steps)
        let flags: &[DocQuery] = if plan.is_some() { &[] } else { &request.flags[..] };
        let flag_weights = flags
            .iter()
            .map(|q| Ok(self.build(q, queries, None)?.weight(EnableScoring::disabled_from_searcher(&searcher))?))
            .collect::<Result<Vec<_>>>()?;
        let mut out = Matches {
            columns: fast
                .iter()
                .map(|f| match f.field_type {
                    FieldType::Text => ColumnValues::Strings(Vec::new()),
                    FieldType::Bytes => ColumnValues::Bytes(Vec::new()),
                    _ => ColumnValues::Numbers(Ragged::default()),
                })
                .collect(),
            positions: vec![Ragged::default(); terms.len()],
            searcher: Some(searcher.clone()),
            presence_words,
            flag_words,
            ..Default::default()
        };
        // each segment's matches
        let mut found = Vec::new();
        let segments = searcher.segment_readers();
        for segment in segments {
            CancelToken::check(cancel)?;
            let mut docs = Vec::new();
            let mut scorer = weight.scorer(segment, 1.0)?;
            let alive = segment.alive_bitset();
            let mut doc = scorer.doc();
            let mut seen = 0u32;
            while doc != TERMINATED {
                if alive.is_none_or(|a| a.is_alive(doc)) {
                    docs.push(doc);
                    if request.scores {
                        out.scores.push(scorer.score());
                    }
                }
                seen = seen.wrapping_add(1);
                if seen % 4096 == 0 {
                    CancelToken::check(cancel)?;
                }
                doc = scorer.advance();
            }
            found.push(docs);
        }
        let order = match plan {
            Some(plan) if found.iter().any(|docs| !docs.is_empty()) => {
                let (order, flags) = plan.ordered(&searcher, &mut found, cancel)?;
                out.flags = flags;
                Some(order)
            }
            _ => None,
        };
        // what is asked for the matches, read in index order
        for (ord, (segment, docs)) in segments.iter().zip(found).enumerate() {
            CancelToken::check(cancel)?;
            if docs.is_empty() {
                continue;
            }
            out.addresses.extend(docs.iter().map(|&d| (ord as u64) << 32 | d as u64));
            let columns = segment.fast_fields();
            for (f, column) in fast.iter().zip(out.columns.iter_mut()) {
                match column {
                    ColumnValues::Numbers(values) => match f.field_type {
                        FieldType::I64 => {
                            let col = columns.i64(&f.name)?;
                            for &d in &docs {
                                values.push_row(col.values_for_doc(d).map(|v| v as u64));
                            }
                        }
                        FieldType::F64 => {
                            let col = columns.f64(&f.name)?;
                            for &d in &docs {
                                values.push_row(col.values_for_doc(d).map(f64::to_bits));
                            }
                        }
                        _ => {
                            let col = columns.u64(&f.name)?;
                            for &d in &docs {
                                values.push_row(col.values_for_doc(d));
                            }
                        }
                    },
                    ColumnValues::Strings(values) => match columns.str(&f.name)? {
                        Some(col) => {
                            let ords: Vec<Vec<u64>> =
                                docs.iter().map(|&d| col.term_ords(d).collect()).collect();
                            let terms = batch_terms(&ords, |sorted, cb| {
                                col.dictionary().sorted_ords_to_term_cb(sorted, cb)
                            })?;
                            values.extend(terms.into_iter().map(|all| {
                                // as ord_to_str: a term that is not UTF-8 reads as empty
                                all.into_iter()
                                    .map(|b| String::from_utf8(b).unwrap_or_default())
                                    .collect()
                            }));
                        }
                        None => values.extend(docs.iter().map(|_| Vec::new())),
                    },
                    ColumnValues::Bytes(values) => match columns.bytes(&f.name)? {
                        Some(col) => {
                            let ords: Vec<Vec<u64>> =
                                docs.iter().map(|&d| col.term_ords(d).collect()).collect();
                            values.extend(batch_terms(&ords, |sorted, cb| {
                                col.dictionary().sorted_ords_to_term_cb(sorted, cb)
                            })?);
                        }
                        None => values.extend(docs.iter().map(|_| Vec::new())),
                    },
                }
            }
            if presence_words > 0 {
                // One doc-ordered walk of each term's postings over the segment's matches.
                let first = out.presence.len();
                out.presence.resize(first + docs.len() * presence_words, 0);
                let bits = &mut out.presence[first..];
                for (i, term) in presence.iter().enumerate() {
                    let Some(mut p) = segment.inverted_index(term.field())?.read_postings(term, IndexRecordOption::Basic)?
                    else {
                        continue;
                    };
                    let (word, bit) = (i / 64, 1u64 << (i % 64));
                    for (m, &d) in docs.iter().enumerate() {
                        if p.doc() < d {
                            p.seek(d);
                        }
                        if p.doc() == TERMINATED {
                            break;
                        }
                        if p.doc() == d {
                            bits[m * presence_words + word] |= bit;
                        }
                    }
                }
            }
            if !flag_weights.is_empty() {
                // One doc-ordered pass of each sub-query's scorer over the segment's matches.
                let first = out.flags.len();
                out.flags.resize(first + docs.len() * flag_words, 0);
                let bits = &mut out.flags[first..];
                for (i, weight) in flag_weights.iter().enumerate() {
                    let mut scorer = weight.scorer(segment, 1.0)?;
                    let (word, bit) = (i / 64, 1u64 << (i % 64));
                    for (m, &d) in docs.iter().enumerate() {
                        if scorer.doc() < d {
                            scorer.seek(d);
                        }
                        if scorer.doc() == TERMINATED {
                            break;
                        }
                        if scorer.doc() == d {
                            bits[m * flag_words + word] |= bit;
                        }
                    }
                }
            }
            CancelToken::check(cancel)?;
            for ((term, with_positions), per_match) in terms.iter().zip(out.positions.iter_mut()) {
                CancelToken::check(cancel)?;
                let record = if *with_positions { IndexRecordOption::WithFreqsAndPositions } else { IndexRecordOption::Basic };
                let mut postings = segment.inverted_index(term.field())?.read_postings(term, record)?;
                let mut found = Vec::new();
                for &d in &docs {
                    found.clear();
                    if let Some(p) = postings.as_mut() {
                        if p.doc() < d {
                            p.seek(d);
                        }
                        if p.doc() == d {
                            if *with_positions {
                                p.positions(&mut found);
                            } else {
                                found.push(0);
                            }
                        }
                    }
                    per_match.push_row(found.iter().copied());
                }
            }
        }
        if let (Some(order), Some(_)) = (order, &request.order) {
            out.reorder(&order);
        }
        Ok(out)
    }

    /// The stored fields of the document at `address` (one of `matches`'
    /// addresses; read from the view that search ran on), as `{field: [values]}`.
    pub fn document(&self, matches: &Matches, address: u64) -> Result<Value> {
        let Some(searcher) = &matches.searcher else {
            return bad("no such document");
        };
        let address = DocAddress::new((address >> 32) as u32, address as u32);
        if address.segment_ord as usize >= searcher.segment_readers().len() {
            return bad("no such document");
        }
        let doc: TantivyDocument = searcher.doc(address)?;
        let mut out: BTreeMap<String, Vec<Value>> = BTreeMap::new();
        for (field, value) in doc.field_values() {
            let name = self.index.schema().get_field_name(field).to_string();
            let value = match OwnedValue::from(value) {
                OwnedValue::Str(s) => Value::from(s),
                OwnedValue::PreTokStr(p) => Value::from(p.text),
                OwnedValue::U64(n) => Value::from(n),
                OwnedValue::I64(n) => Value::from(n),
                OwnedValue::F64(n) => Value::from(n),
                OwnedValue::Facet(f) => Value::from(f.to_path_string()),
                OwnedValue::Bytes(b) => Value::from(crate::base64::encode(&b)),
                _ => Value::Null,
            };
            out.entry(name).or_default().push(value);
        }
        Ok(serde_json::to_value(out).expect("a document serializes"))
    }

    /// The text field's terms that start with `prefix`, in dictionary order,
    /// each with the number of documents holding it (summed over segments;
    /// deleted documents still count until a merge). `limit` 0 = all.
    pub fn terms(&self, field: &str, prefix: &str, limit: usize) -> Result<Vec<(String, u64)>> {
        let field = self.text(field)?;
        let searcher = self.reader.searcher();
        let mut all: BTreeMap<Vec<u8>, u64> = BTreeMap::new();
        for segment in searcher.segment_readers() {
            let index = segment.inverted_index(field)?;
            let mut stream = index.terms().range().ge(prefix.as_bytes()).into_stream()?;
            let mut read = 0usize;
            while stream.advance() {
                if !stream.key().starts_with(prefix.as_bytes()) {
                    break;
                }
                *all.entry(stream.key().to_vec()).or_default() += u64::from(stream.value().doc_freq);
                read += 1;
                // each segment's own first `limit` terms are enough for the
                // merged first `limit` and their sums (issue #55 item 95): a
                // term among the merged first `limit` has fewer than `limit`
                // smaller terms in any segment
                if limit != 0 && read >= limit {
                    break;
                }
            }
        }
        let take = if limit == 0 { usize::MAX } else { limit };
        Ok(all.into_iter().take(take).map(|(k, n)| (String::from_utf8_lossy(&k).into_owned(), n)).collect())
    }
}

/// Each match's terms of a dictionary-encoded column, from its term ordinals:
/// the segment's distinct ordinals are decoded in ONE ordered pass over the
/// dictionary (a lookup per ordinal re-reads a dictionary block each time), then
/// handed back per match in the match's own order.
fn batch_terms(
    per_match: &[Vec<u64>],
    decode_sorted: impl FnOnce(&[u64], &mut dyn FnMut(&[u8])) -> std::io::Result<bool>,
) -> Result<Vec<Vec<Vec<u8>>>> {
    let mut sorted: Vec<u64> = per_match.iter().flatten().copied().collect();
    sorted.sort_unstable();
    sorted.dedup();
    let mut terms: Vec<Vec<u8>> = Vec::with_capacity(sorted.len());
    let all_found = decode_sorted(&sorted, &mut |term| terms.push(term.to_vec()))?;
    if !all_found || terms.len() != sorted.len() {
        return bad("a column's term ordinal is missing from its dictionary");
    }
    Ok(per_match
        .iter()
        .map(|ords| {
            ords.iter()
                .map(|ord| {
                    terms[sorted
                        .binary_search(ord)
                        .expect("every ordinal was decoded")]
                    .clone()
                })
                .collect()
        })
        .collect())
}

/// A literal as a regular expression: every character that is not a letter
/// or digit goes into a one-character class, so no escape sequence is formed.
fn regex_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len() + 8);
    for c in text.chars() {
        if c.is_alphanumeric() {
            out.push(c);
        } else {
            out.push('[');
            if matches!(c, '\\' | ']' | '^' | '-' | '[') {
                out.push('\\');
            }
            out.push(c);
            out.push(']');
        }
    }
    out
}

/// A `*` / `?` pattern as a regular expression (`(?s)`: both cross a newline).
fn wildcard_regex(pattern: &str) -> String {
    let mut out = String::from("(?s)");
    let mut chars = pattern.chars();
    while let Some(c) = chars.next() {
        match c {
            '*' => out.push_str(".*"),
            '?' => out.push('.'),
            '\\' => out.push_str(&regex_literal(&chars.next().unwrap_or('\\').to_string())),
            c => out.push_str(&regex_literal(&c.to_string())),
        }
    }
    out
}

/// The one writer of a [`DocIndex`].
pub struct DocWriter {
    index: DocIndex,
    writer: IndexWriter,
    /// The index's replace-in-place flag when this writer took it: its
    /// delete of every old document is queued again by a rollback and handed
    /// back to the index by a close without a commit.
    replacing: crate::index::lines::ReplaceHold,
    /// The directory's update lock (dropped after the tantivy writer).
    _update: crate::index::locks::update::UpdateLock,
}

/// A text value the host tokenized itself.
#[derive(Debug, Deserialize)]
pub struct HostTokens {
    #[serde(default)]
    text: String,
    tokens: Vec<HostToken>,
}

#[derive(Debug, Deserialize)]
struct HostToken {
    text: String,
    /// The word position; default = the token's index.
    #[serde(default)]
    position: Option<usize>,
}

/// One field value of a document to add, decoded straight from the wire (no
/// value tree in between): a number, a string, or host tokens.
#[derive(Debug)]
pub enum InputValue {
    U64(u64),
    I64(i64),
    F64(f64),
    Str(String),
    Tokens(HostTokens),
}

impl InputValue {
    fn as_u64(&self) -> Option<u64> {
        match *self {
            InputValue::U64(v) => Some(v),
            InputValue::I64(v) => u64::try_from(v).ok(),
            _ => None,
        }
    }

    fn as_i64(&self) -> Option<i64> {
        match *self {
            InputValue::U64(v) => i64::try_from(v).ok(),
            InputValue::I64(v) => Some(v),
            _ => None,
        }
    }

    fn as_f64(&self) -> Option<f64> {
        match *self {
            InputValue::U64(v) => Some(v as f64),
            InputValue::I64(v) => Some(v as f64),
            InputValue::F64(v) => Some(v),
            _ => None,
        }
    }

    fn as_str(&self) -> Option<&str> {
        match self {
            InputValue::Str(s) => Some(s),
            _ => None,
        }
    }
}

/// A document to add: `{field: value | [values]}`, in the order given.
#[derive(Debug, Default)]
pub struct InputDoc(pub Vec<(String, Vec<InputValue>)>);

struct InputValueVisitor;

impl<'de> serde::de::Visitor<'de> for InputValueVisitor {
    type Value = InputValue;

    fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.write_str("a number, a string or {\"text\", \"tokens\"}")
    }
    fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<InputValue, E> {
        Ok(InputValue::U64(v))
    }
    fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<InputValue, E> {
        Ok(if v >= 0 { InputValue::U64(v as u64) } else { InputValue::I64(v) })
    }
    fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<InputValue, E> {
        Ok(InputValue::F64(v))
    }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<InputValue, E> {
        Ok(InputValue::Str(v.to_owned()))
    }
    fn visit_string<E: serde::de::Error>(self, v: String) -> std::result::Result<InputValue, E> {
        Ok(InputValue::Str(v))
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> std::result::Result<InputValue, A::Error> {
        HostTokens::deserialize(serde::de::value::MapAccessDeserializer::new(map)).map(InputValue::Tokens)
    }
}

impl<'de> Deserialize<'de> for InputValue {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        d.deserialize_any(InputValueVisitor)
    }
}

/// One value or an array of them.
struct InputValues(Vec<InputValue>);

impl<'de> Deserialize<'de> for InputValues {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = InputValues;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a field value or an array of them")
            }
            fn visit_u64<E: serde::de::Error>(self, v: u64) -> std::result::Result<InputValues, E> {
                InputValueVisitor.visit_u64(v).map(|v| InputValues(vec![v]))
            }
            fn visit_i64<E: serde::de::Error>(self, v: i64) -> std::result::Result<InputValues, E> {
                InputValueVisitor.visit_i64(v).map(|v| InputValues(vec![v]))
            }
            fn visit_f64<E: serde::de::Error>(self, v: f64) -> std::result::Result<InputValues, E> {
                InputValueVisitor.visit_f64(v).map(|v| InputValues(vec![v]))
            }
            fn visit_str<E: serde::de::Error>(self, v: &str) -> std::result::Result<InputValues, E> {
                InputValueVisitor.visit_str(v).map(|v| InputValues(vec![v]))
            }
            fn visit_string<E: serde::de::Error>(self, v: String) -> std::result::Result<InputValues, E> {
                InputValueVisitor.visit_string(v).map(|v| InputValues(vec![v]))
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, map: A) -> std::result::Result<InputValues, A::Error> {
                InputValueVisitor.visit_map(map).map(|v| InputValues(vec![v]))
            }
            fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> std::result::Result<InputValues, A::Error> {
                let mut out = Vec::with_capacity(seq.size_hint().unwrap_or(0));
                while let Some(v) = seq.next_element::<InputValue>()? {
                    out.push(v);
                }
                Ok(InputValues(out))
            }
        }
        d.deserialize_any(V)
    }
}

impl<'de> Deserialize<'de> for InputDoc {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> std::result::Result<Self, D::Error> {
        struct V;
        impl<'de> serde::de::Visitor<'de> for V {
            type Value = InputDoc;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a document: an object of field values")
            }
            fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> std::result::Result<InputDoc, A::Error> {
                let mut out = Vec::with_capacity(map.size_hint().unwrap_or(0));
                while let Some((name, values)) = map.next_entry::<String, InputValues>()? {
                    // a repeated field: the last one wins (as a JSON object)
                    out.retain(|(n, _): &(String, Vec<InputValue>)| *n != name);
                    out.push((name, values.0));
                }
                Ok(InputDoc(out))
            }
        }
        d.deserialize_map(V)
    }
}

impl DocWriter {
    /// Adds a document given as `{field: value}` or `{field: [values]}`.
    /// Text: a string (tokenized by the field's tokenizer) or
    /// `{"text": ..., "tokens": [{"text": ..., "position": n}]}` (tokenized by
    /// the host). Bytes: base64. Facet: `/a/b`.
    pub fn add(&mut self, doc: &Value) -> Result<()> {
        let doc = InputDoc::deserialize(doc)
            .map_err(|e| Error::Unsupported(format!("a document is an object of field values: {e}")))?;
        self.add_input(doc)
    }

    /// As [`DocWriter::add`], the document already decoded (e.g. straight from
    /// the wire as a `Vec<InputDoc>`).
    pub fn add_input(&mut self, doc: InputDoc) -> Result<()> {
        let mut out = TantivyDocument::default();
        for (name, values) in doc.0 {
            let (field, spec) = self.index.schema.field(&name)?;
            for v in values {
                self.add_value(&mut out, field, spec, v)?;
            }
        }
        self.writer.add_document(out)?;
        Ok(())
    }

    fn add_value(&self, out: &mut TantivyDocument, field: Field, spec: &FieldSpec, v: InputValue) -> Result<()> {
        let wrong = || Error::Unsupported(format!("field '{}': the value {v:?} does not fit its type", spec.name));
        match spec.field_type {
            FieldType::U64 => out.add_u64(field, v.as_u64().ok_or_else(wrong)?),
            FieldType::I64 => out.add_i64(field, v.as_i64().ok_or_else(wrong)?),
            FieldType::F64 => out.add_f64(field, v.as_f64().ok_or_else(wrong)?),
            FieldType::Facet => out.add_facet(field, Facet::from_text(v.as_str().ok_or_else(wrong)?).map_err(|_| wrong())?),
            FieldType::Bytes => {
                out.add_bytes(field, &crate::base64::decode(v.as_str().ok_or_else(wrong)?).map_err(|_| wrong())?)
            }
            FieldType::Text => match v {
                InputValue::Str(s) => out.add_text(field, s),
                InputValue::Tokens(host) => {
                    if spec.fast {
                        return bad(format!("field '{}': a fast text field takes plain strings only", spec.name));
                    }
                    let mut tokens: Vec<Token> = host
                        .tokens
                        .into_iter()
                        .enumerate()
                        .map(|(i, t)| Token { position: t.position.unwrap_or(i), text: t.text, ..Default::default() })
                        .collect();
                    // the postings writer needs ascending positions
                    tokens.sort_by_key(|t| t.position);
                    out.add_pre_tokenized_text(field, PreTokenizedString { text: host.text, tokens });
                }
                _ => return Err(wrong()),
            },
        }
        Ok(())
    }

    /// Deletes every document matching `query` (as of this call: documents
    /// added later stay; [`DocQuery::All`] deletes everything). A `fuzzy`
    /// node with `max_expansions` / `expansion_rank` is refused: its terms
    /// depend on a searcher's view, which a delete does not have.
    pub fn delete(&mut self, query: &DocQuery) -> Result<()> {
        if has_ranked_fuzzy(query) {
            return bad("a delete query takes no fuzzy max_expansions / expansion_rank");
        }
        self.writer.delete_query(self.index.build_query(query)?)?;
        Ok(())
    }

    /// Commits, with an optional payload stored atomically with the commit,
    /// and shows the commit to new searches. Ok means the commit is durable;
    /// an error means nothing was committed (issue #55 item 94). If the
    /// reload after the commit fails, the commit still returns Ok and
    /// searches keep the previous snapshot until the next
    /// [`DocIndex::reload`] / [`DocIndex::reload_if_changed`].
    pub fn commit(&mut self, payload: Option<&str>) -> Result<()> {
        let mut prepared = self.writer.prepare_commit()?;
        if let Some(p) = payload {
            prepared.set_payload(p);
        }
        prepared.commit()?;
        // the replace is in this commit
        self.replacing.0 = None;
        let _ = self.index.reload();
        Ok(())
    }

    /// Drops everything queued since the last commit. The writer keeps its
    /// merge policy, and a replace in place it took stays queued.
    pub fn rollback(&mut self) -> Result<()> {
        // tantivy's rollback builds a new writer with the default merge policy
        let policy = self.writer.get_merge_policy();
        self.writer.rollback()?;
        self.writer.set_merge_policy(Box::new(crate::index::lines::SharedPolicy(policy)));
        if self.replacing.0.is_some() {
            self.writer.delete_all_documents()?;
        }
        Ok(())
    }

    /// Merges every segment into one (purging deleted documents).
    pub fn merge_all(&mut self) -> Result<()> {
        // no background merge may take a segment away between the listing and
        // the merge; the writer's own policy is set back after it
        let policy = self.writer.get_merge_policy();
        self.writer.set_merge_policy(Box::new(tantivy::merge_policy::NoMergePolicy));
        let merged = crate::index::lines::merge_to_one(&mut self.writer, &Default::default(), false);
        self.writer.set_merge_policy(Box::new(crate::index::lines::SharedPolicy(policy)));
        let reloaded = self.index.reload();
        // the merged-away files (about the index size), or a failed merge's
        // partial ones, go now, as LineWriter's
        let _ = self.writer.garbage_collect_files().wait();
        crate::index::lines::remove_leftover_segments(&self.writer, &self.index.searcher(), &self.index.dir);
        merged?;
        reloaded?;
        Ok(())
    }
}
