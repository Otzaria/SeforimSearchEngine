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
/// The words of the search and of its steps are read from the same lists: the distinct terms of
/// all of them are split into groups no query tells apart, and each group's postings are opened
/// once per segment (tantivy's `TermLists`), read by the search through one cursor and by the
/// steps through another (`DocUnion`). Any other query (a prefix, a pattern, a fuzzy word, a range)
/// has one weight, however often it is asked.
pub mod order {
    use std::collections::BTreeMap;
    use std::sync::{Arc, OnceLock};

    use serde::{Deserialize, Serialize};
    use tantivy::columnar::{Cardinality, Column, ColumnType, MonotonicallyMappableToU64};
    use tantivy::postings::Postings;
    use tantivy::query::{
        BooleanQuery, ConstScorer, DocUnion, EmptyScorer, EnableScoring, Explanation, Query, Scorer, SharedTermLists,
        TermLists, Weight,
    };
    use tantivy::schema::{Field, IndexRecordOption};
    use tantivy::{DocId, DocSet, Score, SegmentReader, Term};

    use super::{bad, batch_terms, DocIndex, DocQuery};
    use crate::index::schema::{FieldSpec, FieldType};
    use crate::search::order::smallest_range;
    use crate::search::searcher::CancelToken;
    use crate::{Error, Result};

    /// One step of an order. Rows a step leaves equal go by the next one, at last by index order.
    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub struct OrderStep {
        #[serde(flatten)]
        pub by: OrderBy,
        /// Only the rows this query matches are told apart by the step; every other row is in it as
        /// a row with nothing to show (none of the queries, no value, none of the words): last.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub when: Option<DocQuery>,
    }

    #[derive(Clone, Debug, Serialize, Deserialize)]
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

    /// Words that count as one: `wanted` occurrences of any of them count, no more.
    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub struct WordSet {
        pub values: Vec<String>,
        #[serde(default = "one")]
        pub wanted: u32,
    }

    fn one() -> u32 {
        1
    }

    /// What one search and its steps ask for, gathered while their queries are built: term sets
    /// ("any of these terms"), and the other queries, equal ones once.
    pub(super) struct Asked<'a> {
        index: &'a DocIndex,
        searcher: &'a tantivy::Searcher,
        sets: Vec<(Vec<Term>, IndexRecordOption)>,
        lists: Arc<OnceLock<Lists>>,
        others: Vec<(DocQuery, Arc<dyn Weight>)>,
    }

    impl<'a> Asked<'a> {
        pub(super) fn new(index: &'a DocIndex, searcher: &'a tantivy::Searcher) -> Asked<'a> {
            Asked { index, searcher, sets: Vec::new(), lists: Arc::default(), others: Vec::new() }
        }

        /// The place of a query that is no term set in `others`.
        fn other(&mut self, query: &DocQuery) -> Result<usize> {
            if let Some(place) = self.others.iter().position(|(q, _)| q == query) {
                return Ok(place);
            }
            let weight = self.index.build_query(query)?.weight(EnableScoring::disabled_from_searcher(self.searcher))?;
            self.others.push((query.clone(), weight.into()));
            Ok(self.others.len() - 1)
        }

        /// Such a query, on the weight its equals share.
        pub(super) fn other_query(&mut self, query: &DocQuery) -> Result<Box<dyn Query>> {
            let place = self.other(query)?;
            Ok(Box::new(SharedQuery(self.others[place].1.clone())))
        }

        fn add(&mut self, terms: Vec<Term>, option: IndexRecordOption) -> usize {
            self.sets.push((terms, option));
            self.sets.len() - 1
        }

        /// The query of the documents holding any of `terms`.
        pub(super) fn query(&mut self, terms: Vec<Term>) -> Box<dyn Query> {
            let set = self.add(terms, IndexRecordOption::Basic);
            Box::new(ListsQuery { lists: self.lists.clone(), of: Of::Set(set) })
        }

        /// Groups the terms that are in the same sets. No set is added after.
        fn group(&self) {
            let mut sets_of: BTreeMap<&Term, Vec<usize>> = BTreeMap::new();
            for (set, (terms, _)) in self.sets.iter().enumerate() {
                for term in terms {
                    let sets = sets_of.entry(term).or_default();
                    if sets.last() != Some(&set) {
                        sets.push(set);
                    }
                }
            }
            let mut together: BTreeMap<(Field, Vec<usize>), Vec<Term>> = BTreeMap::new();
            for (term, sets) in sets_of {
                together.entry((term.field(), sets)).or_default().push(term.clone());
            }
            let mut groups_of = vec![Vec::new(); self.sets.len()];
            let groups = together.into_iter().enumerate().map(|(group, ((field, sets), terms))| {
                sets.iter().for_each(|&set| groups_of[set].push(group));
                let option = sets.iter().map(|&set| self.sets[set].1).max().unwrap_or_default();
                Group { field, terms, option, shared: SharedTermLists::default() }
            });
            let groups = groups.collect();
            let _ = self.lists.set(Lists { groups, groups_of });
        }
    }

    /// Terms of one field that are in the same sets.
    struct Group {
        field: Field,
        terms: Vec<Term>,
        option: IndexRecordOption,
        shared: SharedTermLists,
    }

    impl Group {
        /// Its lists in the segment: those still held, else opened.
        fn open(&self, segment: &SegmentReader) -> tantivy::Result<Arc<TermLists>> {
            let opened = self.shared.get_or_open(segment.segment_id(), || -> tantivy::Result<_> {
                let inverted = segment.inverted_index(self.field)?;
                let mut infos = Vec::with_capacity(self.terms.len());
                for term in &self.terms {
                    infos.extend(inverted.get_term_info(term)?);
                }
                Ok(Some(vec![TermLists::open(&inverted, &infos, self.option, segment.max_doc())?]))
            })?;
            Ok(opened.into_iter().flatten().next().expect("one group's lists"))
        }
    }

    struct Lists {
        groups: Vec<Group>,
        /// Per term set, the groups it is made of.
        groups_of: Vec<Vec<usize>>,
    }

    /// A query on a weight made already.
    #[derive(Clone)]
    struct SharedQuery(Arc<dyn Weight>);

    impl std::fmt::Debug for SharedQuery {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("SharedQuery")
        }
    }

    impl Query for SharedQuery {
        fn weight(&self, _: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
            Ok(Box::new(self.clone()))
        }
    }

    impl Weight for SharedQuery {
        fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
            self.0.scorer(segment, boost)
        }

        fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
            self.0.explain(segment, doc)
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Of {
        Set(usize),
        Group(usize),
    }

    /// The documents holding a term of a set, read from the search's lists.
    #[derive(Clone)]
    struct ListsQuery {
        lists: Arc<OnceLock<Lists>>,
        of: Of,
    }

    impl std::fmt::Debug for ListsQuery {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ListsQuery").field("of", &self.of).finish_non_exhaustive()
        }
    }

    fn lists_of(lists: &OnceLock<Lists>) -> &Lists {
        lists.get().expect("the term sets are grouped before the search")
    }

    impl Query for ListsQuery {
        fn weight(&self, scoring: EnableScoring<'_>) -> tantivy::Result<Box<dyn Weight>> {
            let group = match self.of {
                Of::Group(group) => group,
                Of::Set(set) => match lists_of(&self.lists).groups_of[set][..] {
                    [group] => group,
                    ref groups => {
                        let of = |&group: &usize| -> Box<dyn Query> {
                            Box::new(ListsQuery { lists: self.lists.clone(), of: Of::Group(group) })
                        };
                        return BooleanQuery::union(groups.iter().map(of).collect()).weight(scoring);
                    }
                },
            };
            Ok(Box::new(ListsWeight { lists: self.lists.clone(), group }))
        }
    }

    struct ListsWeight {
        lists: Arc<OnceLock<Lists>>,
        group: usize,
    }

    impl Weight for ListsWeight {
        fn scorer(&self, segment: &SegmentReader, boost: Score) -> tantivy::Result<Box<dyn Scorer>> {
            let lists = lists_of(&self.lists).groups[self.group].open(segment)?;
            if lists.docs() == 0 {
                return Ok(Box::new(EmptyScorer));
            }
            Ok(Box::new(ConstScorer::new(DocUnion::scanning(lists), boost)))
        }

        fn explain(&self, segment: &SegmentReader, doc: DocId) -> tantivy::Result<Explanation> {
            let found = self.scorer(segment, 1.0)?.seek(doc) == doc;
            Ok(Explanation::new("ListsQuery", f32::from(u8::from(found))))
        }
    }

    /// A query asked of one row at a time, answered with as little reading as it takes: the words
    /// from the search's lists, a fast number field from its column. (tantivy's own boolean scorer
    /// looks for its next match, and holds a cursor per clause; a step asks only of the rows
    /// found, and one cursor per group serves all steps.)
    enum Test {
        All,
        /// It holds a term of the set.
        Words(usize),
        Column { column: usize, values: Values },
        Covered { sets: Vec<usize>, count: usize },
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

    struct Step {
        when: Option<Test>,
        by: By,
    }

    enum By {
        FirstOf(Vec<Test>),
        Number { column: usize, descending: bool },
        Text { column: usize, descending: bool },
        /// (term set, wanted)
        Words(Vec<(usize, u32)>),
        /// `sets`: each different word's term set; `words`: the words as given, by their place there.
        Closeness { sets: Vec<usize>, words: Vec<usize> },
    }

    /// The bits that hold the numbers up to `max`.
    fn bits(max: u64) -> u32 {
        u64::BITS - max.leading_zeros()
    }

    /// The bits of a span in a key.
    const SPAN_BITS: u32 = 32;

    /// An order made ready for one search.
    pub(super) struct Plan {
        steps: Vec<Step>,
        lists: Arc<OnceLock<Lists>>,
        numbers: Vec<(String, ColumnType)>,
        texts: Vec<(String, ColumnType)>,
        others: Vec<(DocQuery, Arc<dyn Weight>)>,
    }

    struct Planner<'a> {
        index: &'a DocIndex,
        asked: Asked<'a>,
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

    impl Planner<'_> {
        /// The place of a fast number field's column (None: not such a field).
        fn number(&mut self, name: &str) -> Result<Option<(usize, FieldType)>> {
            let (_, spec) = self.index.schema.field(name)?;
            let column_type = number_type(spec).filter(|_| spec.fast);
            Ok(column_type.map(|t| (place_of(&mut self.numbers, name, t), spec.field_type)))
        }

        fn words(&mut self, name: &str, words: &[String], option: IndexRecordOption) -> Result<usize> {
            let field = self.index.text(name)?;
            if option != IndexRecordOption::Basic && !self.index.schema.field(name)?.1.positions {
                return bad(format!("field '{name}' has no positions"));
            }
            Ok(self.asked.add(words.iter().map(|w| Term::from_field_text(field, w)).collect(), option))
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
                Ok(Test::Words(this.asked.add(terms, IndexRecordOption::Basic)))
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
                    None => Test::Other(self.asked.other(query)?),
                },
                DocQuery::Covered { field, values, count } => {
                    let Some((count, FieldType::U64)) = self.number(count)? else {
                        return bad(format!("field '{count}' is not a fast u64 field"));
                    };
                    let mut values = values.clone();
                    values.sort_unstable();
                    values.dedup();
                    let sets = values.iter().map(|w| self.words(field, std::slice::from_ref(w), IndexRecordOption::Basic));
                    Test::Covered { sets: sets.collect::<Result<_>>()?, count }
                }
                DocQuery::Bool { must, should, must_not } => {
                    Test::Bool { must: self.tests(must)?, should: self.tests(should)?, must_not: self.tests(must_not)? }
                }
                DocQuery::Const { query, .. } | DocQuery::Boost { query, .. } => self.test(query)?,
                _ => Test::Other(self.asked.other(query)?),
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
                    for WordSet { values, wanted } in sets {
                        let option = match wanted {
                            0 | 1 => IndexRecordOption::Basic,
                            _ => IndexRecordOption::WithFreqs,
                        };
                        counted.push((self.words(field, values, option)?, *wanted));
                    }
                    By::Words(counted)
                }
                OrderBy::Closeness { field, words } => {
                    let mut different: Vec<&String> = Vec::new();
                    let mut places = Vec::with_capacity(words.len());
                    for word in words {
                        places.push(different.iter().position(|w| *w == word).unwrap_or_else(|| {
                            different.push(word);
                            different.len() - 1
                        }));
                    }
                    let option = IndexRecordOption::WithFreqsAndPositions;
                    let sets = different.into_iter().map(|w| self.words(field, std::slice::from_ref(w), option));
                    By::Closeness { sets: sets.collect::<Result<_>>()?, words: places }
                }
            };
            Ok(Step { when, by })
        }
    }

    impl Plan {
        /// `asked`: what the search's own query asks, already built.
        pub(super) fn new(asked: Asked<'_>, steps: &[OrderStep]) -> Result<Plan> {
            let mut planner = Planner { index: asked.index, asked, numbers: Vec::new(), texts: Vec::new() };
            let steps = steps.iter().map(|step| planner.step(step)).collect::<Result<_>>()?;
            let Planner { asked, numbers, texts, .. } = planner;
            asked.group();
            Ok(Plan { steps, lists: asked.lists, numbers, texts, others: asked.others })
        }

        /// The lists the search has open in the segment, to hold until the rows are ordered: the
        /// steps read the same ones. Opens none.
        pub(super) fn open_lists(&self, segment: &SegmentReader) -> Result<Vec<Arc<TermLists>>> {
            let mut open = Vec::new();
            for group in &lists_of(&self.lists).groups {
                let held = group.shared.get_or_open(segment.segment_id(), || Ok::<_, Error>(None))?;
                open.extend(held.into_iter().flatten());
            }
            Ok(open)
        }

        /// The rows `found` (per segment, ascending) in the asked order, each by its number in
        /// index order.
        pub(super) fn ordered(
            &self,
            segments: &[SegmentReader],
            found: &[Vec<DocId>],
            cancel: Option<&CancelToken>,
        ) -> Result<Vec<usize>> {
            let numbers = |segment: &SegmentReader| -> Result<Vec<Option<Column<u64>>>> {
                let open = |(name, column_type): &(String, ColumnType)| {
                    let column = segment.fast_fields().u64_lenient_for_type(Some(&[*column_type]), name)?;
                    Ok(column.map(|(column, _)| column))
                };
                self.numbers.iter().map(open).collect()
            };
            let numbers = segments.iter().map(numbers).collect::<Result<Vec<_>>>()?;
            let texts = self.texts.iter().map(|text| ranks(text, segments, found, cancel)).collect::<Result<Vec<_>>>()?;
            let number_bounds: Vec<(u64, u64)> = (0..self.numbers.len())
                .map(|column| {
                    let columns = numbers.iter().filter_map(|segment| segment[column].as_ref());
                    let bounds = columns.map(|c| (c.min_value(), c.max_value()));
                    bounds.reduce(|a, b| (a.0.min(b.0), a.1.max(b.1))).unwrap_or((0, 0))
                })
                .collect();
            let bounds = |by: &By| match by {
                By::Number { column, .. } => number_bounds[*column],
                By::Text { column, .. } => (0, texts[*column].last),
                _ => (0, 0),
            };
            let steps: Vec<(&Step, (u64, u64))> = self.steps.iter().map(|step| (step, bounds(&step.by))).collect();
            let width = |(step, (min, max)): &(&Step, (u64, u64))| match &step.by {
                By::FirstOf(tests) => bits(tests.len() as u64),
                By::Number { .. } | By::Text { .. } => 1 + bits(max.saturating_sub(*min)),
                By::Words(sets) => bits(sets.iter().map(|(_, wanted)| u64::from(*wanted)).sum()),
                By::Closeness { sets, .. } => bits(sets.len() as u64) + 1 + SPAN_BITS,
            };
            let rows = Rows { plan: self, steps: &steps, numbers: &numbers, texts: &texts };
            match steps.iter().map(width).sum::<u32>().div_ceil(64) {
                0 | 1 => rows.ordered::<1>(segments, found, cancel),
                2 => rows.ordered::<2>(segments, found, cancel),
                3 | 4 => rows.ordered::<4>(segments, found, cancel),
                5..=8 => rows.ordered::<8>(segments, found, cancel),
                9..=32 => rows.ordered::<32>(segments, found, cancel),
                _ => bad("an order's steps take more than 2048 bits a row"),
            }
        }
    }

    /// A text or bytes column's values as numbers in the values' order.
    struct Ranks {
        /// Per segment, per row found.
        of: Vec<Vec<Option<u64>>>,
        /// No rank is above it.
        last: u64,
    }

    /// In one segment a value's place in its dictionary; over several, its place among the
    /// different values of the rows found (only those are read).
    fn ranks(
        (name, kind): &(String, ColumnType),
        segments: &[SegmentReader],
        found: &[Vec<DocId>],
        cancel: Option<&CancelToken>,
    ) -> Result<Ranks> {
        let mut of = Vec::with_capacity(segments.len());
        let mut columns = Vec::with_capacity(segments.len());
        for (segment, docs) in segments.iter().zip(found) {
            CancelToken::check(cancel)?;
            let fast = segment.fast_fields();
            let column: Option<tantivy::columnar::BytesColumn> = match kind {
                ColumnType::Str => fast.str(name)?.map(Into::into),
                _ => fast.bytes(name)?,
            };
            let mut ords = vec![None; docs.len()];
            if let Some(column) = &column {
                column.ords().first_vals(docs, &mut ords);
            }
            of.push(ords);
            columns.push(column);
        }
        if let [column] = &columns[..] {
            return Ok(Ranks { of, last: column.as_ref().map_or(0, |c| c.num_terms() as u64) });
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
        Ok(Ranks { of, last: all.len() as u64 })
    }

    /// Rows whose columns are read at a time (and between two looks at the cancel token).
    const BLOCK: usize = 4096;

    struct Rows<'a> {
        plan: &'a Plan,
        /// Each with the least and greatest value of its column.
        steps: &'a [(&'a Step, (u64, u64))],
        numbers: &'a [Vec<Option<Column<u64>>>],
        texts: &'a [Ranks],
    }

    impl Rows<'_> {
        /// By keys of `N` words.
        fn ordered<const N: usize>(
            &self,
            segments: &[SegmentReader],
            found: &[Vec<DocId>],
            cancel: Option<&CancelToken>,
        ) -> Result<Vec<usize>> {
            let mut rows: Vec<([u64; N], usize)> = Vec::with_capacity(found.iter().map(Vec::len).sum());
            for (ord, (segment, docs)) in segments.iter().zip(found).enumerate() {
                if docs.is_empty() {
                    continue;
                }
                let mut reader = RowReader::new(self, ord, segment)?;
                for (block, docs) in docs.chunks(BLOCK).enumerate() {
                    CancelToken::check(cancel)?;
                    reader.read_columns(docs);
                    for (at, &doc) in docs.iter().enumerate() {
                        reader.doc = doc;
                        reader.at = at;
                        let text = |column: usize| self.texts[column].of[ord][block * BLOCK + at];
                        rows.push((reader.key(self.steps, text), rows.len()));
                    }
                    if let Some(error) = reader.error.take() {
                        return Err(error.into());
                    }
                }
            }
            CancelToken::check(cancel)?;
            rows.sort_unstable();
            Ok(rows.into_iter().map(|(_, row)| row).collect())
        }
    }

    /// Reads what the steps ask of a segment's rows, in ascending order.
    struct RowReader<'a> {
        segment: &'a SegmentReader,
        lists: &'a Lists,
        others: &'a [(DocQuery, Arc<dyn Weight>)],
        opened: Vec<Arc<TermLists>>,
        /// Per group, made by the first row that asks it.
        cursors: Vec<Option<DocUnion>>,
        /// Per other query, the same.
        scorers: Vec<Option<Box<dyn Scorer>>>,
        /// A scorer that could not be made: the search ends with it after the block.
        error: Option<tantivy::TantivyError>,
        numbers: &'a [Option<Column<u64>>],
        /// Per column, the first value of each row of the block.
        values: Vec<Vec<Option<u64>>>,
        /// Each word's positions in the row.
        positions: Vec<Vec<u32>>,
        places: Vec<usize>,
        doc: DocId,
        /// Its place in the block.
        at: usize,
    }

    impl<'a> RowReader<'a> {
        fn new(rows: &Rows<'a>, ord: usize, segment: &'a SegmentReader) -> Result<RowReader<'a>> {
            let lists = lists_of(&rows.plan.lists);
            let others = &rows.plan.others[..];
            Ok(RowReader {
                segment,
                lists,
                others,
                opened: lists.groups.iter().map(|group| group.open(segment)).collect::<tantivy::Result<_>>()?,
                cursors: std::iter::repeat_with(|| None).take(lists.groups.len()).collect(),
                scorers: std::iter::repeat_with(|| None).take(others.len()).collect(),
                error: None,
                numbers: &rows.numbers[ord],
                values: vec![Vec::new(); rows.numbers[ord].len()],
                positions: Vec::new(),
                places: Vec::new(),
                doc: 0,
                at: 0,
            })
        }

        fn read_columns(&mut self, docs: &[DocId]) {
            for (column, values) in self.numbers.iter().zip(&mut self.values) {
                values.clear();
                values.resize(docs.len(), None);
                if let Some(column) = column {
                    column.first_vals(docs, values);
                }
            }
        }

        /// The group's cursor, when it holds the row.
        fn holding(&mut self, group: usize) -> Option<&mut DocUnion> {
            let cursor = self.cursors[group].get_or_insert_with(|| DocUnion::new(self.opened[group].clone()));
            cursor.holds(self.doc).then_some(cursor)
        }

        /// How often the set's terms are in the row, as far as `wanted`.
        fn count(&mut self, set: usize, wanted: u32) -> u32 {
            let mut count = 0;
            let lists = self.lists;
            for &group in &lists.groups_of[set] {
                if count >= wanted {
                    break;
                }
                if let Some(cursor) = self.holding(group) {
                    count += if wanted == 1 { 1 } else { cursor.term_freq() };
                }
            }
            count.min(wanted)
        }

        fn matches(&mut self, test: &Test) -> bool {
            match test {
                Test::All => true,
                Test::Words(set) => self.count(*set, 1) == 1,
                Test::Column { column, values } => match &self.numbers[*column] {
                    Some(numbers) if numbers.get_cardinality() == Cardinality::Multivalued => {
                        numbers.values_for_doc(self.doc).any(|v| values.holds(v))
                    }
                    _ => self.values[*column][self.at].is_some_and(|v| values.holds(v)),
                },
                Test::Covered { sets, count } => {
                    let own = self.values[*count][self.at].unwrap_or(0);
                    if own == 0 || own > sets.len() as u64 {
                        return false;
                    }
                    let mut held = 0;
                    sets.iter().any(|&set| {
                        held += u64::from(self.count(set, 1));
                        held == own
                    })
                }
                Test::Other(other) => {
                    let scorer = self.scorers[*other].get_or_insert_with(|| {
                        self.others[*other].1.scorer(self.segment, 1.0).unwrap_or_else(|error| {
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

        /// How many of the words are in the row, whether in the order given, and the smallest distance
        /// from the first to the last of them (words may stand at one position). None: no word is.
        fn closeness(&mut self, sets: &[usize], words: &[usize]) -> Option<(u64, bool, u32)> {
            let mut positions = std::mem::take(&mut self.positions);
            positions.resize_with(sets.len().max(positions.len()), Vec::new);
            let lists = self.lists;
            for (positions, &set) in positions.iter_mut().zip(sets) {
                positions.clear();
                for &group in &lists.groups_of[set] {
                    if let Some(cursor) = self.holding(group) {
                        cursor.append_positions_with_offset(0, positions);
                    }
                }
            }
            let mut from = 0;
            let in_order = words.iter().map(|&word| &positions[word]).filter(|p| !p.is_empty()).all(|positions| {
                let next = positions.get(positions.partition_point(|&p| p < from));
                from = next.map_or(from, |p| p + 1);
                next.is_some()
            });
            let of_words = &mut positions[..sets.len()];
            of_words.sort_by_key(Vec::is_empty);
            let found = of_words.partition_point(|p| !p.is_empty());
            self.places.clear();
            self.places.resize(found, 0);
            let span = (found > 0).then(|| smallest_range(&of_words[..found], &mut self.places));
            self.positions = positions;
            span.map(|span| (found as u64, in_order, span))
        }

        /// The row's key: the smaller, the earlier.
        fn key<const N: usize>(
            &mut self,
            steps: &[(&Step, (u64, u64))],
            text: impl Fn(usize) -> Option<u64>,
        ) -> [u64; N] {
            let mut key = Key { words: [0; N], end: 0 };
            for (step, (min, max)) in steps {
                let applies = step.when.as_ref().is_none_or(|when| self.matches(when));
                match &step.by {
                    By::FirstOf(tests) => {
                        let first = if applies { tests.iter().position(|t| self.matches(t)) } else { None };
                        key.put(bits(tests.len() as u64), first.map_or(0, |at| (tests.len() - at) as u64));
                    }
                    By::Number { column, descending } | By::Text { column, descending } => {
                        let value = match (&step.by, applies) {
                            (_, false) => None,
                            (By::Text { .. }, _) => text(*column),
                            _ => self.values[*column][self.at],
                        };
                        key.put(1, u64::from(value.is_some()));
                        let from_last = |v: u64| if *descending { v - min } else { max - v };
                        key.put(bits(max.saturating_sub(*min)), value.map_or(0, from_last));
                    }
                    By::Words(sets) => {
                        let most: u64 = sets.iter().map(|(_, wanted)| u64::from(*wanted)).sum();
                        let held: u64 = match applies {
                            true => sets.iter().map(|&(set, wanted)| u64::from(self.count(set, wanted))).sum(),
                            false => 0,
                        };
                        key.put(bits(most), held);
                    }
                    By::Closeness { sets, words } => {
                        let close = if applies { self.closeness(sets, words) } else { None };
                        let (found, in_order, span) = close.unwrap_or((0, false, u32::MAX));
                        key.put(bits(sets.len() as u64), found);
                        key.put(1, u64::from(in_order));
                        key.put(SPAN_BITS, u64::from(u32::MAX - span));
                    }
                }
            }
            key.words.map(|word| !word)
        }
    }

    /// A row's numbers, one after the other from the highest bit down.
    struct Key<const N: usize> {
        words: [u64; N],
        end: u32,
    }

    impl<const N: usize> Key<N> {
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
    /// In a step of an order alone: `field` holds none but `values`. `count` = the fast u64 field
    /// of how many different words the document has there (none, or 0: it does not match).
    Covered {
        field: String,
        values: Vec<String>,
        count: String,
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
    /// what several searches would tell apart, from one search on one view.
    #[serde(default)]
    pub flags: Vec<DocQuery>,
    #[serde(default)]
    pub scores: bool,
    /// The order the matches (and everything read for them) come in, its most important step
    /// first; None = index order. Not with `scores`: an ordered search computes none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order: Option<Vec<order::OrderStep>>,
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
    fn reordered(&self, order: &[usize]) -> Self {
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
        for &row in order {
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

/// Whether `query` holds a fuzzy node with a cap or a rank.
fn has_ranked_fuzzy(query: &DocQuery) -> bool {
    match query {
        DocQuery::Fuzzy { max_expansions, expansion_rank, .. } => max_expansions.is_some() || expansion_rank.is_some(),
        DocQuery::Bool { must, should, must_not } => must.iter().chain(should).chain(must_not).any(has_ranked_fuzzy),
        DocQuery::Const { query, .. } | DocQuery::Boost { query, .. } => has_ranked_fuzzy(query),
        _ => false,
    }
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
    fn reorder(&mut self, order: &[usize]) {
        self.addresses = order.iter().map(|&row| self.addresses[row]).collect();
        for column in &mut self.columns {
            match column {
                ColumnValues::Numbers(values) => *values = values.reordered(order),
                ColumnValues::Strings(values) => *values = order.iter().map(|&r| std::mem::take(&mut values[r])).collect(),
                ColumnValues::Bytes(values) => *values = order.iter().map(|&r| std::mem::take(&mut values[r])).collect(),
            }
        }
        for positions in &mut self.positions {
            *positions = positions.reordered(order);
        }
        for (bits, words) in [(&mut self.presence, self.presence_words), (&mut self.flags, self.flag_words)] {
            *bits = order.iter().flat_map(|&row| &bits[row * words..(row + 1) * words]).copied().collect();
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

    /// The tantivy query a tree stands for.
    pub fn build_query(&self, query: &DocQuery) -> Result<Box<dyn Query>> {
        self.build(query, None)
    }

    /// [`DocIndex::build_query`]; with `asked`, of an ordered search: its terms are read from the
    /// lists, and its other queries by the weights, that it shares with its steps.
    fn build(&self, query: &DocQuery, mut asked: Option<&mut order::Asked<'_>>) -> Result<Box<dyn Query>> {
        if let Some(asked) = asked.as_deref_mut() {
            use DocQuery::{Fuzzy, Prefix, Range, Regex, Wildcard};
            if matches!(query, Prefix { .. } | Wildcard { .. } | Regex { .. } | Fuzzy { .. } | Range { .. }) {
                return asked.other_query(query);
            }
        }
        Ok(match query {
            DocQuery::All => Box::new(AllQuery),
            DocQuery::Term { field, value } => {
                let (f, spec) = self.searchable(field)?;
                let term = self.term(f, spec, value)?;
                match asked {
                    Some(asked) => asked.query(vec![term]),
                    None => Box::new(TermQuery::new(term, IndexRecordOption::WithFreqs)),
                }
            }
            DocQuery::Terms { field, values } => {
                let (f, spec) = self.searchable(field)?;
                let terms = values.iter().map(|v| self.term(f, spec, v)).collect::<Result<Vec<_>>>()?;
                match asked {
                    Some(asked) => asked.query(terms),
                    None => Box::new(TermSetQuery::new(terms)),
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
                        clauses.push((occur, self.build(q, asked.as_deref_mut())?));
                    }
                }
                if must.is_empty() && should.is_empty() && !must_not.is_empty() {
                    // only exclusions: everything but them
                    clauses.push((Occur::Must, Box::new(AllQuery)));
                }
                Box::new(BooleanQuery::new(clauses))
            }
            DocQuery::Covered { .. } => return bad("a 'covered' query stands in a step of an order alone"),
            DocQuery::Const { query, score } => Box::new(ConstScoreQuery::new(self.build(query, asked)?, *score)),
            DocQuery::Boost { query, boost } => Box::new(BoostQuery::new(self.build(query, asked)?, *boost)),
        })
    }

    /// Every match of `query`, with what `request` asks for.
    pub fn search(&self, query: &DocQuery, request: &MatchRequest) -> Result<Matches> {
        self.search_cancellable(query, request, None)
    }

    /// As [`DocIndex::search`]; stops with [`Error::Cancelled`] soon after
    /// `cancel` is cancelled (checked per segment and every 4096 docs).
    pub fn search_cancellable(&self, query: &DocQuery, request: &MatchRequest, cancel: Option<&CancelToken>) -> Result<Matches> {
        CancelToken::check(cancel)?;
        if request.scores && request.order.is_some() {
            return bad("an ordered search computes no scores");
        }
        let searcher = self.reader.searcher();
        let (query, plan) = match &request.order {
            None => (self.build_query(query)?, None),
            Some(steps) => {
                let mut asked = order::Asked::new(self, &searcher);
                let query = self.build(query, Some(&mut asked))?;
                (query, Some(order::Plan::new(asked, steps)?))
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
        let flag_weights = request
            .flags
            .iter()
            .map(|q| Ok(self.build_query(q)?.weight(EnableScoring::disabled_from_searcher(&searcher))?))
            .collect::<Result<Vec<_>>>()?;
        let flag_words = flag_weights.len().div_ceil(64);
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
        // for the order: each segment's matches, and the lists the search opened
        let (mut found, mut held) = (Vec::new(), Vec::new());
        for (ord, segment) in searcher.segment_readers().iter().enumerate() {
            CancelToken::check(cancel)?;
            let mut docs = Vec::new();
            let mut scorer = weight.scorer(segment, 1.0)?;
            if let Some(plan) = &plan {
                held.extend(plan.open_lists(segment)?);
            }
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
            CancelToken::check(cancel)?;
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
            if flag_words > 0 {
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
            if plan.is_some() {
                found.push(docs);
            }
        }
        if let Some(plan) = plan {
            out.reorder(&plan.ordered(searcher.segment_readers(), &found, cancel)?);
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

    /// Deletes every document matching `query` (as of this call). A `fuzzy`
    /// node with `max_expansions` / `expansion_rank` is refused: its terms
    /// depend on a searcher's view, which a delete does not have.
    pub fn delete(&mut self, query: &DocQuery) -> Result<()> {
        if has_ranked_fuzzy(query) {
            return bad("a delete query takes no fuzzy max_expansions / expansion_rank");
        }
        self.writer.delete_query(self.index.build_query(query)?)?;
        Ok(())
    }

    pub fn delete_all(&mut self) -> Result<()> {
        self.writer.delete_all_documents()?;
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
        merged?;
        reloaded?;
        Ok(())
    }
}
