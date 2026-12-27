//! The words a user regex means in one book, found before the book is searched.
//!
//! A regex word in one book has no expansion cap: it finds what it finds when it runs on the
//! book's lines. The index does not list a book's words, and a walk of the whole dictionary costs
//! what the library's size is, not the book's. So this is done in two steps. [`LineIndex::book_regex`]
//! walks the dictionary as far as that is worth it for a book of that size
//! (`LineIndex::walk_for_book`); a regex whose walk ends there has its terms. For the others the
//! host reads the book's texts ([`BookRegex::wanted`], [`BookRegex::add_texts`]) and the regexes
//! run on their words, cut as the index cuts them. The request with those terms
//! ([`BookRegex::request`]) is then searched as any other: positions, sections, scores and the
//! combined search know every word, and nothing is looked up a second time.

use std::collections::{BTreeSet, HashSet};
use std::hash::{Hash, Hasher};
use std::time::{Duration, Instant};

use rustc_hash::{FxHashSet, FxHasher};
use tantivy::columnar::Column;
use tantivy::query::{EnableScoring, Query};
use tantivy::{DocId, Searcher};

use crate::index::lines::fast_u64;
use crate::search::_regex::line::library::{BookWalk, FEW_LINES};
use crate::search::_same_section::{self as same_section, DocRanges};
use crate::search::options::RegexTerms;
use crate::search::searcher::pool::{parallel, search_pool, PARALLEL_MIN_BYTES};
use crate::search::searcher::{plain_words, CancelToken, HitScope, ScopeDocs};
use crate::search::term_expansion::options_automaton::run;
use crate::tokenizer::character_classifier::is_indexable_len;
use crate::tokenizer::html_tokenizer::scan_parts;
use crate::{Error, GroupSpec, LineIndex, RegexWord, Result, SearchOptions, SearchRequest};

/// See the module docs. It reads the index as it was when it was made.
pub struct BookRegex {
    /// Each pattern once.
    words: Vec<RegexWord>,
    /// Their terms. Of the first [`Self::walked`] words the dictionary's, whole; of the others
    /// those of the texts so far.
    terms: Vec<BTreeSet<String>>,
    walked: usize,
    /// The bytes of terms the walks looked at.
    steps: u64,
    /// What the terms are of ([`terms_stamp`]).
    stamp: String,
    /// The lines still to hand out; None: there is none, or none is needed.
    lines: Option<BookLines>,
    /// Those handed out whose texts are not in.
    open: HashSet<u64>,
    keep_marks: bool,
    parts: bool,
    cancel: Option<CancelToken>,
    /// For the timing line.
    read: TextsRead,
}

/// The texts read so far.
#[derive(Default)]
struct TextsRead {
    wanted: usize,
    bytes: usize,
    time: Duration,
}

/// `SearchRequest::regex_terms_stamp` of `request` on the index in the state `index` (its order
/// stamp): of all that decides which lines' words are read, so that terms found for one scope are
/// not used in another.
pub(crate) fn terms_stamp(index: &str, request: &SearchRequest) -> String {
    let mut books = request.books.clone();
    if let Some(books) = &mut books {
        books.sort_unstable();
        books.dedup();
    }
    let has_sections =
        request.same_section || request.exclude.as_ref().is_some_and(|e| e.same_section);
    // (whatever terms a regex among them was given already: they are what this stamps)
    let plain = plain_words(request);
    let plain: Vec<GroupSpec> = plain
        .into_iter()
        .map(GroupSpec::without_regex_terms)
        .collect();
    // (what the plain words expand to also decides the lines)
    let cap = (!plain.is_empty()).then_some((request.max_expanded_terms, request.cap_in_scope));
    let lines = (
        books,
        &request.position_ranges,
        &request.book_ranges,
        (request.one_book, request.cross_line, has_sections),
        plain,
        cap,
    );
    let lines = serde_json::to_string(&lines).expect("a request can be written");
    let mut hash = FxHasher::default();
    lines.hash(&mut hash);
    format!("{index}/{:016x}", hash.finish())
}

impl LineIndex {
    /// The words the user regexes of `request` mean, when it is limited to one book (by its book
    /// filter, by catalog positions of one book, or by its word: `one_book`). None when there is
    /// nothing to find out: no regex word without terms, or a wider scope, where the expansion cap
    /// holds.
    pub fn book_regex(
        &self,
        request: &SearchRequest,
        cancel: Option<CancelToken>,
    ) -> Result<Option<BookRegex>> {
        let start = Instant::now();
        let plan = self.plan(request)?;
        let index = plan.lead.as_deref().unwrap_or(self);
        let request = &plan.request;
        // (the pins hold the snapshot the stamp names while it is read)
        let (stamp, _pins) = index.order_stamp_for(&plan.peers)?;
        let stamp = terms_stamp(&stamp, request);
        let is_stale = request
            .regex_terms_stamp
            .as_ref()
            .is_some_and(|of| *of != stamp);
        let mut words: Vec<RegexWord> = Vec::new();
        for regex in request.regexes() {
            let GroupSpec::Regex {
                pattern,
                compiled,
                terms,
            } = regex
            else {
                continue;
            };
            let is_known = terms.is_some() && !is_stale;
            if is_known || words.iter().any(|word| word.pattern() == pattern) {
                continue;
            }
            words.push(match compiled {
                Some(word) => word.clone(),
                None => {
                    RegexWord::compile(pattern).map_err(|e| Error::Unsupported(e.to_string()))?
                }
            });
        }
        if words.is_empty() {
            return Ok(None);
        }
        let scope = HitScope::of(request).filter(|scope| scope.may_be_one_book(request));
        let searcher = index.request_searcher(&plan.peers)?;
        let Some(scope) = index.docs_in_scope(&searcher, scope)? else {
            return Ok(None);
        };
        let Some(book_lines) = index.one_book(&searcher, request, Some(&scope))? else {
            return Ok(None);
        };
        let ranges = index.regex_ranges(&searcher, request, &scope)?;
        let walk = |words: &[RegexWord], lines: u64, before: Option<&BookWalk>| {
            index.walk_for_book(words, &searcher, lines, &ranges, before, cancel.as_ref())
        };
        // the lines whose texts tell the words: the book's, or those of its plain words, which are
        // looked for only when a short walk is not enough
        let mut plain = None;
        let has_plain = !plain_words(request).is_empty();
        let opened = start.elapsed();
        let few = if has_plain { FEW_LINES } else { book_lines };
        let mut first = walk(&words, few, None)?;
        let mut found = std::mem::take(&mut first.terms);
        let (first_end, mut plain_end) = (start.elapsed(), start.elapsed());
        let (mut steps, mut lines) = (first.steps, few);
        if has_plain && found.len() < words.len() {
            let query = index.plain_word_lines(
                request,
                &plan.peers,
                &searcher,
                Some(&scope),
                cancel.as_ref(),
            )?;
            plain = query
                .map(|query| docs_of(query.as_ref(), &searcher, &ranges, cancel.as_ref()))
                .transpose()?;
            lines = plain.as_ref().map_or(book_lines, |docs| {
                docs.iter().map(|docs| docs.len() as u64).sum()
            });
            plain_end = start.elapsed();
            if lines > FEW_LINES {
                let next = walk(&words[found.len()..], lines, Some(&first))?;
                steps = next.steps;
                found.extend(next.terms);
            }
        }
        let walked = found.len();
        if crate::engine_timing() {
            let ms = |time: Duration| time.as_secs_f64() * 1000.0;
            eprintln!(
                "  [timing] book regex: opened {:.1} ms, first walk {:.1} ms, plain words {:.1} ms, second walk {:.1} ms; {steps} steps, {walked} of {} words walked, {} terms, {lines} lines of the book's {book_lines}",
                ms(opened),
                ms(first_end - opened),
                ms(plain_end - first_end),
                ms(start.elapsed() - plain_end),
                words.len(),
                found.iter().map(BTreeSet::len).sum::<usize>()
            );
        }
        let mut terms: Vec<BTreeSet<String>> = Vec::with_capacity(words.len());
        for found in found {
            let found = found.into_iter().map(String::from_utf8);
            let whole = found.collect::<std::result::Result<_, _>>();
            terms.push(whole.map_err(|_| Error::Unsupported("a term is not UTF-8".into()))?);
        }
        terms.resize(words.len(), BTreeSet::new());
        let lines = if walked < words.len() {
            Some(BookLines {
                ranges,
                index: (index.fields.book_id, index.fields.line_id),
                searcher,
                books: scope.scope.books().cloned(),
                plain,
                segment: 0,
                open: None,
            })
        } else {
            None
        };
        CancelToken::check(cancel.as_ref())?;
        Ok(Some(BookRegex {
            words,
            terms,
            walked,
            steps,
            stamp,
            lines,
            open: HashSet::new(),
            keep_marks: index.options.keep_marks,
            parts: index.fields.text_parts,
            cancel,
            read: TextsRead::default(),
        }))
    }

    /// [`Self::book_regex`] of `options`.
    pub fn book_regex_options(
        &self,
        options: &SearchOptions,
        cancel: Option<CancelToken>,
    ) -> Result<Option<BookRegex>> {
        self.book_regex(&self.request_of(options)?, cancel)
    }

    /// The docs, per segment, a search of `request` (limited to one book) reads words in: its
    /// scope's, with the rest of the sections it cuts when a section decides, and the line after
    /// when a match may run into it. `scope`: the request's.
    fn regex_ranges(
        &self,
        searcher: &Searcher,
        request: &SearchRequest,
        scope: &ScopeDocs,
    ) -> Result<Vec<DocRanges>> {
        let with_next = if request.cross_line {
            self.docs_in_scope(searcher, Some(scope.scope.with_next_lines().into()))?
        } else {
            None
        };
        let scope = with_next.as_ref().unwrap_or(scope);
        let has_sections =
            request.same_section || request.exclude.as_ref().is_some_and(|e| e.same_section);
        if has_sections {
            same_section::require(self)?;
            return self.section_ranges(searcher, Some(scope));
        }
        Ok(scope.by_segment(searcher))
    }
}

/// The docs of `query` in `ranges`, per segment.
fn docs_of(
    query: &dyn Query,
    searcher: &Searcher,
    ranges: &[DocRanges],
    cancel: Option<&CancelToken>,
) -> Result<Vec<Vec<DocId>>> {
    let weight = query.weight(EnableScoring::disabled_from_searcher(searcher))?;
    let mut found = Vec::with_capacity(ranges.len());
    for (segment, ranges) in searcher.segment_readers().iter().zip(ranges) {
        CancelToken::check(cancel)?;
        let mut docs = Vec::new();
        if !ranges.is_empty() {
            let mut scorer = search_pool().install(|| weight.scorer(segment, 1.0))?;
            for &(first, last) in ranges {
                if scorer.doc() < first {
                    scorer.seek(first);
                }
                while scorer.doc() <= last {
                    docs.push(scorer.doc());
                    if docs.len() % 4096 == 0 {
                        CancelToken::check(cancel)?;
                    }
                    scorer.advance();
                }
            }
        }
        found.push(docs);
    }
    // (a cancelled scorer ends early)
    CancelToken::check(cancel)?;
    Ok(found)
}

/// The live lines of the scope, read as they are asked for.
struct BookLines {
    searcher: Searcher,
    /// The book's id and the line's.
    index: (tantivy::schema::Field, tantivy::schema::Field),
    /// Only their lines (None: the ranges alone say which).
    books: Option<HashSet<u64>>,
    /// Per segment, ascending and apart.
    ranges: Vec<DocRanges>,
    /// Only these docs, per segment: the lines that hold the plain words.
    plain: Option<Vec<Vec<DocId>>>,
    /// The segment read now.
    segment: usize,
    open: Option<OpenSegment>,
}

struct OpenSegment {
    book_ids: Column<u64>,
    line_ids: Column<u64>,
    /// The first doc not looked at.
    next: DocId,
}

impl BookLines {
    /// The ids of the next `max` lines; fewer when these are the last.
    fn next(&mut self, max: usize, cancel: Option<&CancelToken>) -> Result<Vec<u64>> {
        let mut ids = Vec::new();
        let mut read = 0u32;
        while self.segment < self.ranges.len() {
            let reader = &self.searcher.segment_readers()[self.segment];
            let segment = match &mut self.open {
                Some(segment) => segment,
                closed => {
                    CancelToken::check(cancel)?;
                    closed.insert(OpenSegment {
                        book_ids: fast_u64(reader, self.index.0)?,
                        line_ids: fast_u64(reader, self.index.1)?,
                        next: 0,
                    })
                }
            };
            let plain = self.plain.as_ref().map(|plain| &plain[self.segment][..]);
            while let Some(doc) = segment.next_in(&self.ranges[self.segment], plain) {
                if ids.len() == max {
                    return Ok(ids);
                }
                segment.next = doc + 1;
                read += 1;
                if read % 4096 == 0 {
                    CancelToken::check(cancel)?;
                }
                let is_of_books = self.books.as_ref().is_none_or(|books| {
                    let book = segment.book_ids.first(doc);
                    book.is_some_and(|book| books.contains(&book))
                });
                if is_of_books && !reader.is_deleted(doc) {
                    ids.extend(segment.line_ids.first(doc));
                }
            }
            self.open = None;
            self.segment += 1;
        }
        Ok(ids)
    }
}

impl OpenSegment {
    /// The next doc in `ranges`, of those of `plain`, which are in them.
    fn next_in(&self, ranges: &[(DocId, DocId)], plain: Option<&[DocId]>) -> Option<DocId> {
        if let Some(plain) = plain {
            let next = plain.partition_point(|&doc| doc < self.next);
            return plain.get(next).copied();
        }
        let range = ranges.partition_point(|&(_, last)| last < self.next);
        Some(self.next.max(ranges.get(range)?.0))
    }
}

impl BookRegex {
    /// The ids of the next lines (at most `max`) whose texts are to be given to
    /// [`Self::add_texts`]; none when every line was handed out, and at once when the dictionary
    /// answered. Only the lines the hits can depend on: the request's scope in the book, and of
    /// these the ones that hold its plain words, where a match needs them all in one line.
    pub fn wanted(&mut self, max: usize) -> Result<Vec<u64>> {
        let max = max.max(1);
        let Some(lines) = &mut self.lines else {
            return Ok(Vec::new());
        };
        let ids = lines.next(max, self.cancel.as_ref())?;
        CancelToken::check(self.cancel.as_ref())?;
        if ids.len() < max {
            self.lines = None;
        }
        self.read.wanted += ids.len();
        self.open.extend(&ids);
        Ok(ids)
    }

    /// The texts of wanted lines by line id, in any order and any portions, as the locate calls
    /// take them (None: the host has no such line any more).
    pub fn add_texts(&mut self, lines: &[(u64, Option<&str>)]) -> Result<()> {
        let start = Instant::now();
        let texts: Vec<&str> = lines.iter().filter_map(|&(_, text)| text).collect();
        for (word, term) in self.accepted(&texts)? {
            self.terms[word].insert(term);
        }
        for (id, _) in lines {
            self.open.remove(id);
        }
        self.read.bytes += texts.iter().map(|text| text.len()).sum::<usize>();
        self.read.time += start.elapsed();
        Ok(())
    }

    /// The words of `texts` the regexes the walk left accept, each with its regex.
    fn accepted(&self, texts: &[&str]) -> Result<Vec<(usize, String)>> {
        let left = self.words.iter().enumerate().skip(self.walked);
        let automata: Vec<_> = left.map(|(i, word)| (i, word.automaton())).collect();
        if automata.is_empty() {
            CancelToken::check(self.cancel.as_ref())?;
            return Ok(Vec::new());
        }
        let (keep_marks, parts, cancel) = (self.keep_marks, self.parts, self.cancel.as_ref());
        let read = |texts: &[&str]| -> Result<Vec<(usize, String)>> {
            CancelToken::check(cancel)?;
            let mut seen: FxHashSet<String> = FxHashSet::default();
            let mut accepted = Vec::new();
            for text in texts {
                scan_parts(text, keep_marks, parts, |word, span| {
                    if !is_indexable_len(span.term_bytes) || seen.contains(word) {
                        return;
                    }
                    seen.insert(word.to_string());
                    for (i, automaton) in &automata {
                        let is_match = match keep_marks {
                            true => run(&crate::MarkFree::new(automaton), word.as_bytes()),
                            false => run(automaton, word.as_bytes()),
                        };
                        if is_match {
                            accepted.push((*i, word.to_string()));
                        }
                    }
                });
            }
            Ok(accepted)
        };
        let bytes = texts.iter().map(|text| text.len()).sum();
        if texts.len() < 2 || !parallel(bytes, PARALLEL_MIN_BYTES) {
            return read(texts);
        }
        use rayon::prelude::*;
        let pool = search_pool();
        let chunk = texts.len().div_ceil(pool.current_num_threads()).max(1);
        let chunks: Result<Vec<_>> = pool.install(|| texts.par_chunks(chunk).map(&read).collect());
        Ok(chunks?.into_iter().flatten().collect())
    }

    /// Fails while a line is still wanted: its words would be missing.
    fn check_whole(&self) -> Result<()> {
        if self.lines.is_none() && self.open.is_empty() {
            if crate::engine_timing() {
                let read = &self.read;
                eprintln!(
                    "  [timing] book regex: {} lines wanted, {} bytes of text read in {:.1} ms, {} terms",
                    read.wanted,
                    read.bytes,
                    read.time.as_secs_f64() * 1000.0,
                    self.terms.iter().map(BTreeSet::len).sum::<usize>()
                );
            }
            return Ok(());
        }
        Err(Error::Unsupported(format!(
            "the texts of the book's lines are not all in: {} handed out wait for theirs{}",
            self.open.len(),
            match self.lines {
                Some(_) => ", and more lines are wanted",
                None => "",
            }
        )))
    }

    /// Each word's terms, by its pattern.
    fn found(&self) -> impl Fn(&str) -> Option<RegexTerms> {
        let words = self.words.iter().zip(&self.terms);
        let found: std::collections::HashMap<String, RegexTerms> = words
            .map(|(word, terms)| {
                let terms = RegexTerms(std::sync::Arc::new(terms.iter().cloned().collect()));
                (word.pattern().to_string(), terms)
            })
            .collect();
        move |pattern| found.get(pattern).cloned()
    }

    /// `request` (the one this was made of) with its regexes' terms, to be searched. Its paging and
    /// view may be changed, its words and its scope may not: the terms are of these lines. If the
    /// index or the scope is another when it is searched, the search finds the terms itself
    /// (`SearchRequest::regex_terms_stamp`).
    pub fn request(&self, request: &SearchRequest) -> Result<SearchRequest> {
        self.check_whole()?;
        let mut request = request.clone();
        request.give_regex_terms(&self.stamp, &self.found());
        Ok(request)
    }

    /// [`Self::request`] on the options the request was made of.
    pub fn options(&self, options: &SearchOptions) -> Result<SearchOptions> {
        self.check_whole()?;
        let mut options = options.clone();
        options.give_regex_terms(&self.stamp, &self.found());
        Ok(options)
    }

    /// Whether the dictionary answered for every regex (no text is wanted).
    pub fn is_walked(&self) -> bool {
        self.walked == self.words.len()
    }

    /// The bytes of the dictionary's terms its walks looked at (for tests).
    #[doc(hidden)]
    pub fn steps(&self) -> u64 {
        self.steps
    }
}
