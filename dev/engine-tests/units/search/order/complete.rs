//! The complete relevance order against a brute-force reference: every hit of the catalog order
//! (another path: no score), scored clause by clause from posting lists read here, in the order the
//! module docs of `search::order` give, then sorted whole. The same hits, order and score bits,
//! however the search is read (all at once, or in pages of 1 or 20), for every shape of score, with
//! and without positions, in one segment and in several (deleted and rewritten lines, a peer index).

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use seforim_engine::search::order::*;
use seforim_engine::tokenizer::character_classifier::is_term_mark;
use seforim_engine::*;
use tantivy::postings::Postings;
use tantivy::query::{Bm25StatisticsProvider, Bm25Weight, PhraseScorer, Scorer};
use tantivy::schema::{Field, IndexRecordOption};
use tantivy::{DocSet, Score, Searcher, Term, TERMINATED};

use crate::search::_term_lists::{Merged, Random};

/// The words asked for: the first is in most lines, the last in few.
const STEMS: [&str; 4] = [
    "\u{05D1}\u{05D2}\u{05D3}\u{05E8}",
    "\u{05D6}\u{05D5}\u{05D8}\u{05D7}",
    "\u{05E1}\u{05D2}\u{05E8}\u{05D8}",
    "\u{05D7}\u{05D8}\u{05D1}\u{05D3}",
];
const OTHERS: [&str; 3] = [
    "\u{05E2}\u{05E6}\u{05DE}\u{05E7}\u{05E2}",
    "\u{05E7}\u{05E6}\u{05E2}\u{05DE}\u{05E6}",
    "\u{05DE}\u{05E2}\u{05E7}",
];
const LETTERS: [char; 8] = [
    '\u{05D1}', '\u{05D2}', '\u{05D3}', '\u{05D6}', '\u{05D7}', '\u{05D8}', '\u{05E1}', '\u{05E8}',
];

/// Books that come first within a tier.
const BASE_BOOKS: [u64; 6] = [2, 9, 503, 10_004, 10_501, 77_777];

// ---------------------------------------------------------------------------
// The lines

/// `stem` as written, or with a prefix, quotes, a mark, a vav more or less, or other letters.
fn form(random: &mut Random, stem: &str) -> String {
    let mut letters: Vec<char> = stem.chars().collect();
    match random.below(20) {
        0..=9 => {}
        10 | 11 => letters.insert(0, '\u{05D4}'),
        12 => letters.insert(0, '\u{05D5}'),
        13 => letters.insert(3, '"'),
        14 => letters.insert(1, '\u{05B7}'),
        15 if letters[1] == '\u{05D5}' => drop(letters.remove(1)),
        15 => letters.insert(1, '\u{05D5}'),
        edits => {
            for _ in 0..1 + edits / 18 {
                let letter = LETTERS[random.below(8) as usize];
                match random.below(5) as usize {
                    4 => letters.push(letter),
                    at => letters[at] = letter,
                }
            }
        }
    }
    letters.into_iter().collect()
}

fn text(random: &mut Random, id: u64) -> String {
    // one word over and over: a score close to the highest its word can give
    if id % 997 == 500 {
        return format!("{} {}", vec![STEMS[0]; 1000].join(" "), STEMS[1]);
    }
    let words = 1 + random.below(if id % 211 == 0 { 60 } else { 9 });
    let words: Vec<String> = (0..words)
        .map(|_| match random.below(100) {
            0..=39 => form(random, STEMS[0]),
            40..=59 => form(random, STEMS[1]),
            60..=67 => form(random, STEMS[2]),
            68 | 69 => form(random, STEMS[3]),
            _ => OTHERS[random.below(3) as usize].to_string(),
        })
        .collect();
    words.join(" ")
}

fn line(random: &mut Random, id: u64) -> LineDoc {
    LineDoc {
        line_id: 100 + id,
        position: id,
        // books in runs, then books whose lines alternate
        book_id: match id / 1200 % 2 {
            0 => 1 + id / 97,
            _ => 500 + id % 7,
        },
        text: text(random, id),
        scope_key: Some(id / 4),
        no_cross: false,
        extra: Vec::new(),
    }
}

fn commit(index: &LineIndex, gone: &[u64], lines: &[&LineDoc]) {
    let mut w = index.writer(50_000_000, 1).unwrap();
    w.no_merges();
    gone.iter().for_each(|&line_id| w.delete(line_id));
    lines.iter().for_each(|l| w.add(l).unwrap());
    w.commit(None).unwrap();
}

/// A term in a line: how often, and where (nothing without positions).
struct Found {
    doc: u32,
    freq: u32,
    places: Vec<u32>,
}

/// An index, and everything the reference reads of it.
struct Library {
    _dirs: Vec<tempfile::TempDir>,
    index: LineIndex,
    options: IndexOptions,
    /// Over the index and its peer.
    searcher: Searcher,
    field: Field,
    /// Each term's lines, per segment.
    terms: BTreeMap<String, Vec<Vec<Found>>>,
    /// The segment and doc of the line on each position.
    docs: HashMap<u64, (usize, u32)>,
    /// The terms each word matched ([`Library::matched`]).
    matched: RefCell<HashMap<String, Vec<String>>>,
}

impl Library {
    /// One segment of so many lines in catalog order.
    fn one_segment(lines: u64, positions: bool) -> Library {
        let options = IndexOptions {
            positions,
            keep_marks: false,
        };
        let mut random = Random(0x9E37_79B9_7F4A_7C15);
        let lines: Vec<LineDoc> = (0..lines).map(|id| line(&mut random, id)).collect();
        let dir = tempfile::tempdir().unwrap();
        let index = LineIndex::create_sample(dir.path(), options).unwrap();
        commit(&index, &[], &lines.iter().collect::<Vec<_>>());
        let library = Library::read(vec![dir], index, options);
        assert_eq!(library.searcher.segment_readers().len(), 1);
        library
    }

    /// Several segments whose positions alternate, with deleted and rewritten lines, and a peer
    /// index; marks kept in the terms.
    fn several_segments(positions: bool) -> Library {
        let options = IndexOptions {
            positions,
            keep_marks: true,
        };
        let mut random = Random(0xD1B5_4A32_D192_ED03);
        let mut lines: Vec<LineDoc> = (0..6_000).map(|id| line(&mut random, id)).collect();
        // blocks of 100 lines go to four parts in turn, the last one the peer's
        let part = |id: u64| (id / 100 % 4) as usize;
        lines
            .iter_mut()
            .filter(|l| part(l.position) == 3)
            .for_each(|l| l.book_id += 10_000);
        let of_part =
            |p| -> Vec<&LineDoc> { lines.iter().filter(|l| part(l.position) == p).collect() };
        let dirs: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
        let [index, peer] =
            [0, 1].map(|i| LineIndex::create_sample(dirs[i].path(), options).unwrap());
        (0..3).for_each(|p| commit(&index, &[], &of_part(p)));
        commit(&peer, &[], &of_part(3));

        let mut gone: Vec<u64> = (0..200).map(|_| random.below(6_000)).collect();
        gone.sort_unstable();
        gone.dedup();
        let (rewritten, dropped): (Vec<u64>, Vec<u64>) = gone.iter().partition(|&&id| id % 3 == 0);
        let rewritten: Vec<LineDoc> = rewritten
            .into_iter()
            .map(|id| LineDoc {
                text: text(&mut random, id),
                ..lines[id as usize].clone()
            })
            .collect();
        for (index, is_peer) in [(&index, false), (&peer, true)] {
            let own = |id: u64| (part(id) == 3) == is_peer;
            let new: Vec<&LineDoc> = rewritten.iter().filter(|l| own(l.position)).collect();
            let old: Vec<u64> = dropped
                .iter()
                .copied()
                .filter(|&id| own(id))
                .map(|id| 100 + id)
                .chain(new.iter().map(|l| l.line_id))
                .collect();
            commit(index, &old, &new);
        }
        index.attach_peers(vec![Arc::new(peer)]).unwrap();
        let library = Library::read(dirs, index, options);
        assert!(library.searcher.segment_readers().len() > 4);
        library
    }

    fn read(dirs: Vec<tempfile::TempDir>, index: LineIndex, options: IndexOptions) -> Library {
        let parts: Vec<Searcher> = std::iter::once(index.searcher())
            .chain(index.peers().iter().map(|peer| peer.searcher()))
            .collect();
        let searcher = Searcher::union(&parts).unwrap();
        let fields = index.fields();
        let position = searcher.schema().get_field_name(fields.position);
        let option = match options.positions {
            true => IndexRecordOption::WithFreqsAndPositions,
            false => IndexRecordOption::Basic,
        };
        let segments = searcher.segment_readers();
        let mut terms: BTreeMap<String, Vec<Vec<Found>>> = BTreeMap::new();
        let mut docs = HashMap::new();
        for (at, segment) in segments.iter().enumerate() {
            let inverted = segment.inverted_index(fields.text).unwrap();
            let mut stream = inverted.terms().stream().unwrap();
            while stream.advance() {
                let term = std::str::from_utf8(stream.key()).unwrap().to_string();
                let mut postings = inverted
                    .read_postings_from_terminfo(stream.value(), option)
                    .unwrap();
                let lists = terms
                    .entry(term)
                    .or_insert_with(|| segments.iter().map(|_| Vec::new()).collect());
                while postings.doc() != TERMINATED {
                    let mut places = Vec::new();
                    if options.positions {
                        postings.append_positions_with_offset(0, &mut places);
                    }
                    lists[at].push(Found {
                        doc: postings.doc(),
                        freq: postings.term_freq(),
                        places,
                    });
                    postings.advance();
                }
            }
            let positions = segment.fast_fields().u64(position).unwrap();
            for doc in segment.doc_ids_alive() {
                let taken = docs.insert(positions.first(doc).unwrap(), (at, doc));
                assert!(taken.is_none(), "two lines on one position");
            }
        }
        Library {
            _dirs: dirs,
            index,
            options,
            searcher,
            field: fields.text,
            terms,
            docs,
            matched: RefCell::default(),
        }
    }

    /// The index terms `group` matches: what a search of that word alone reports.
    fn matched(&self, group: &GroupSpec) -> Vec<String> {
        let key = format!("{group:?}");
        if let Some(terms) = self.matched.borrow().get(&key) {
            return terms.clone();
        }
        let request = SearchRequest {
            groups: vec![group.clone()],
            ..Default::default()
        };
        let result = self.index.search(&request).unwrap();
        assert!(!result.truncated());
        let terms: Vec<String> = result.session.group_terms()[0]
            .iter()
            .map(|term| term.to_string())
            .collect();
        self.matched.borrow_mut().insert(key, terms.clone());
        terms
    }

    /// `word`, and the index terms that are `word` but for quotes (when it has none) and marks.
    fn spellings(&self, word: &str) -> Vec<String> {
        let plain = |term: &str| -> String {
            term.chars()
                .filter(|&c| word.contains('"') || c != '"')
                .filter(|&c| !is_term_mark(c))
                .collect()
        };
        let others = self
            .terms
            .keys()
            .filter(|&term| term != word && plain(term) == word);
        let mut spellings = vec![word.to_string()];
        spellings.extend(others.cloned());
        spellings
    }

    /// The weight of `terms` counted as one.
    fn as_one(&self, terms: &[String]) -> Bm25Weight {
        let term = |t: &String| Term::from_field_text(self.field, t);
        let docs: u64 = terms
            .iter()
            .map(|t| self.searcher.doc_freq(&term(t)).unwrap())
            .sum();
        let all = self.searcher.total_num_docs().unwrap();
        let summed = Summed(&self.searcher, docs.min(all));
        Bm25Weight::for_terms(&summed, &[term(&terms[0])]).unwrap()
    }

    /// A phrase's weight, by its words as typed.
    fn of_phrase(&self, slots: &[Slot]) -> Bm25Weight {
        let typed: Vec<Term> = slots
            .iter()
            .map(|slot| Term::from_field_text(self.field, &slot.typed()[0]))
            .collect();
        Bm25Weight::for_terms(&self.searcher, &typed).unwrap()
    }

    /// The lines of any of `terms` in a segment, and the most lines one of them has there.
    fn lines_of(&self, terms: &[String], segment: usize) -> (Vec<Found>, u32) {
        let mut lines: BTreeMap<u32, (u32, Vec<u32>)> = BTreeMap::new();
        let mut most = 0;
        for lists in terms.iter().filter_map(|term| self.terms.get(term)) {
            most = most.max(lists[segment].len() as u32);
            for found in &lists[segment] {
                let (freq, places) = lines.entry(found.doc).or_default();
                *freq += found.freq;
                places.extend(&found.places);
            }
        }
        let lines = lines
            .into_iter()
            .map(|(doc, (freq, mut places))| {
                places.sort_unstable();
                places.dedup();
                Found { doc, freq, places }
            })
            .collect();
        (lines, most)
    }
}

/// The statistics of the whole, but for the doc count of the one word asked for.
struct Summed<'a>(&'a Searcher, u64);

impl Bm25StatisticsProvider for Summed<'_> {
    fn total_num_tokens(&self, field: Field) -> tantivy::Result<u64> {
        self.0.total_num_tokens(field)
    }
    fn total_num_docs(&self) -> tantivy::Result<u64> {
        self.0.total_num_docs()
    }
    fn doc_freq(&self, _: &Term) -> tantivy::Result<u64> {
        Ok(self.1)
    }
}

// ---------------------------------------------------------------------------
// The queries

/// One word of a query.
#[derive(Clone, Debug)]
enum Slot {
    Word(String),
    /// With grammar prefixes.
    Prefixed(String),
    /// With ktiv male and haser.
    Ktiv(String),
    Pattern(String),
    Either(Vec<String>),
    /// A fuzzy word at this distance, with its dictionary forms.
    Fuzzy(String, u8, Vec<String>),
}

impl Slot {
    fn group(&self) -> GroupSpec {
        let word = |word: &String, options| GroupSpec::Word {
            word: word.clone(),
            options,
        };
        let plain = WalkOptionsSpec::default;
        match self {
            Slot::Word(w) => word(w, plain()),
            Slot::Prefixed(w) => word(
                w,
                WalkOptionsSpec {
                    grammar_prefixes: true,
                    ..plain()
                },
            ),
            Slot::Ktiv(w) => word(
                w,
                WalkOptionsSpec {
                    ktiv_male_haser: true,
                    ..plain()
                },
            ),
            Slot::Pattern(pattern) => GroupSpec::Wildcard {
                pattern: pattern.clone(),
                ignore_quotes: false,
            },
            Slot::Either(words) => GroupSpec::Any {
                alternatives: words.iter().map(|w| word(w, plain())).collect(),
            },
            Slot::Fuzzy(w, distance, forms) => {
                let fuzzy = GroupSpec::Fuzzy {
                    word: w.clone(),
                    distance: *distance,
                    ignore_quotes: false,
                    exact_quotes: false,
                };
                if forms.is_empty() {
                    return fuzzy;
                }
                let forms = forms.iter().map(|form| GroupSpec::Lexical {
                    group: Box::new(word(form, plain())),
                });
                GroupSpec::Any {
                    alternatives: std::iter::once(fuzzy).chain(forms).collect(),
                }
            }
        }
    }

    /// Its words as typed.
    fn typed(&self) -> Vec<String> {
        match self {
            Slot::Either(words) => words.clone(),
            Slot::Word(word)
            | Slot::Prefixed(word)
            | Slot::Ktiv(word)
            | Slot::Pattern(word)
            | Slot::Fuzzy(word, ..) => vec![word.clone()],
        }
    }

    fn is_fuzzy(&self) -> bool {
        matches!(self, Slot::Fuzzy(..))
    }
}

#[derive(Clone, Default)]
struct Case {
    name: &'static str,
    slots: Vec<Slot>,
    alternatives: Vec<Vec<Slot>>,
    required: Vec<Vec<Slot>>,
    /// The rest of the request.
    rest: SearchRequest,
}

impl Case {
    fn request(&self) -> SearchRequest {
        let groups = |slots: &Vec<Slot>| slots.iter().map(Slot::group).collect::<Vec<_>>();
        SearchRequest {
            groups: groups(&self.slots),
            phrase_alternatives: self.alternatives.iter().map(groups).collect(),
            required_phrases: self.required.iter().map(groups).collect(),
            ..self.rest.clone()
        }
    }
}

fn cases(options: IndexOptions) -> Vec<Case> {
    let [a, b, c, d] = STEMS;
    let word = |w: &str| Slot::Word(w.into());
    let prefixed = |w: &str| Slot::Prefixed(w.into());
    let ktiv = |w: &str| Slot::Ktiv(w.into());
    let near = |w: &str, distance| Slot::Fuzzy(w.into(), distance, Vec::new());
    let lexical =
        |w: &str, distance, form: &str| Slot::Fuzzy(w.into(), distance, vec![form.into()]);
    let either = |words: &[&str]| Slot::Either(words.iter().map(|w| w.to_string()).collect());
    let quoted = {
        let mut letters: Vec<char> = a.chars().collect();
        letters.insert(3, '"');
        letters.into_iter().collect::<String>()
    };
    let none = SearchRequest::default;
    let ordered = |gaps: &[u32]| SearchRequest {
        proximity: Some(ProximitySpec::Ordered {
            gaps: gaps.to_vec(),
        }),
        ..none()
    };
    let any_order = |distance| SearchRequest {
        proximity: Some(ProximitySpec::AnyOrder { distance }),
        ..none()
    };
    let params = |relevance_params| SearchRequest {
        relevance_params,
        ..none()
    };
    let case = |name, slots: Vec<Slot>, rest| Case {
        name,
        slots,
        rest,
        ..Default::default()
    };
    // a score can go down with a word more, and a tier's order can turn
    let odd_params = RelevanceParams {
        tier_boosts: Some([3.0, -2.0, 50.0, 0.0]),
        fuzzy_exact: Some(2.5),
        fuzzy_exact_bm25: Some(-4.0),
        fuzzy_lexical: Some(0.0),
        fuzzy_edit: Some(-1.0),
        fuzzy_phrase: Some(0.5),
        typed_phrase: Some(-3.0),
    };
    let typed_phrase = RelevanceParams {
        typed_phrase: Some(7.0),
        ..Default::default()
    };
    let mut cases = vec![
        // one word
        case("a word", vec![word(a)], none()),
        case("a rare word", vec![word(d)], none()),
        case("prefixes", vec![prefixed(a)], none()),
        case("ktiv", vec![ktiv(b)], none()),
        case("a pattern", vec![Slot::Pattern(format!("{a}*"))], none()),
        case("either word", vec![either(&[c, a, d])], none()),
        case("fuzzy 0", vec![near(a, 0)], none()),
        case("fuzzy 0, quoted", vec![near(&quoted, 0)], none()),
        case("fuzzy 1", vec![near(a, 1)], none()),
        case("fuzzy 2", vec![near(a, 2)], none()),
        case("fuzzy 1, quoted", vec![near(&quoted, 1)], none()),
        case("fuzzy 0 with a form", vec![lexical(a, 0, c)], none()),
        case("fuzzy 1 with a form", vec![lexical(a, 1, c)], none()),
        case("odd tiers", vec![ktiv(a)], params(odd_params)),
        case("odd fuzzy", vec![near(a, 2)], params(odd_params)),
        // words anywhere
        case("words", vec![word(a), word(b)], none()),
        case("one word twice", vec![word(a), word(a)], none()),
        case("words with a rare one", vec![word(a), word(d)], none()),
        case("fuzzy words", vec![near(a, 2), near(b, 2)], none()),
        case(
            "three fuzzy words",
            vec![near(a, 2), near(b, 2), near(c, 2)],
            none(),
        ),
        case("fuzzy and exact", vec![near(a, 1), word(b)], none()),
        case(
            "odd fuzzy words",
            vec![near(a, 2), near(b, 1)],
            params(odd_params),
        ),
        case(
            "words, typed phrase",
            vec![prefixed(a), word(b)],
            params(typed_phrase),
        ),
        case(
            "words, odd typed phrase",
            vec![word(a), word(b)],
            params(odd_params),
        ),
        // some of the words
        case(
            "two of three",
            vec![word(a), word(b), word(c)],
            SearchRequest {
                min_groups: Some(2),
                ..none()
            },
        ),
        case(
            "any of the fuzzy words",
            vec![near(a, 1), near(c, 2), near(d, 1)],
            SearchRequest {
                min_groups: Some(1),
                ..none()
            },
        ),
        case(
            "one section",
            vec![word(c), word(b)],
            SearchRequest {
                same_section: true,
                ..none()
            },
        ),
        // in order
        case("a phrase", vec![word(a), word(b)], ordered(&[0])),
        case(
            "expanded phrase",
            vec![prefixed(a), ktiv(b)],
            SearchRequest {
                relevance_params: typed_phrase,
                ..ordered(&[0])
            },
        ),
        case("a spaced phrase", vec![prefixed(b), ktiv(a)], ordered(&[2])),
        case(
            "a phrase of three",
            vec![near(a, 1), word(b), either(&[a, c])],
            ordered(&[1, 2]),
        ),
        case(
            "a phrase of one word",
            vec![word(a), word(a)],
            ordered(&[0]),
        ),
        case(
            "lexical phrase",
            vec![lexical(a, 1, c), near(b, 1)],
            SearchRequest {
                lexical_fuzzy: true,
                ..ordered(&[1])
            },
        ),
        // in any order
        case("any order", vec![word(a), word(b)], any_order(3)),
        case(
            "any order of three",
            vec![ktiv(a), prefixed(b), near(c, 2)],
            any_order(6),
        ),
        case("any order, twice", vec![word(a), prefixed(a)], any_order(1)),
        // the lexical fuzzy query, and with a quoted phrase inside
        case(
            "lexical words",
            vec![lexical(a, 0, c), lexical(b, 1, d)],
            SearchRequest {
                lexical_fuzzy: true,
                ..none()
            },
        ),
        Case {
            required: vec![vec![near(a, 0), near(b, 0)]],
            ..case(
                "lexical words with a phrase",
                vec![near(a, 0), near(b, 0), near(c, 2)],
                SearchRequest {
                    lexical_fuzzy: true,
                    ..none()
                },
            )
        },
        // or a phrase
        Case {
            alternatives: vec![vec![word(b), word(a)], vec![word(d)]],
            ..case("a word or a phrase", vec![prefixed(c)], none())
        },
        Case {
            alternatives: vec![vec![ktiv(b), prefixed(a)], vec![word(d), word(a)]],
            ..case("words or a phrase", vec![near(a, 1), near(c, 1)], none())
        },
        Case {
            alternatives: vec![vec![word(b), word(a)], vec![word(c)]],
            ..case(
                "a phrase or a phrase",
                vec![word(a), word(b)],
                ordered(&[0]),
            )
        },
        // across lines
        case(
            "words across lines",
            vec![word(c), word(b)],
            SearchRequest {
                cross_line: true,
                ..none()
            },
        ),
        case(
            "fuzzy words across lines",
            vec![near(c, 1), near(b, 1)],
            SearchRequest {
                cross_line: true,
                ..none()
            },
        ),
        case(
            "a phrase across lines",
            vec![prefixed(a), word(b)],
            SearchRequest {
                cross_line: true,
                ..ordered(&[1])
            },
        ),
        // some of the lines
        case(
            "books",
            vec![near(a, 2), near(b, 2)],
            SearchRequest {
                books: Some((0..12_000).filter(|book| book % 3 != 0).collect()),
                ..none()
            },
        ),
        case(
            "position ranges",
            vec![word(a), word(b)],
            SearchRequest {
                position_ranges: Some(vec![(900, 2_900), (3_333, 3_350), (4_000, 5_800)]),
                ..none()
            },
        ),
        case(
            "after a position",
            vec![near(a, 1)],
            SearchRequest {
                after_position: Some(1_111),
                ..none()
            },
        ),
        case(
            "without a word",
            vec![near(a, 1), near(b, 1)],
            SearchRequest {
                exclude: Some(ExcludeSpec {
                    groups: vec![word(c).group()],
                    ..Default::default()
                }),
                ..none()
            },
        ),
    ];
    if options.positions {
        // (gaps are refused without positions)
        let gaps = SearchRequest {
            gaps: Some(vec![2]),
            ..none()
        };
        cases.push(case("unordered gaps", vec![word(a), word(b)], gaps));
    }
    if options.keep_marks {
        let vocalized = || SearchRequest {
            vocalized: true,
            ..none()
        };
        cases.push(case("a vocalized word", vec![prefixed(a)], vocalized()));
        cases.push(case(
            "vocalized fuzzy words",
            vec![near(a, 1), near(b, 1)],
            vocalized(),
        ));
    }
    cases
}

// ---------------------------------------------------------------------------
// The reference

/// One part of a score: `(tier, rest)` in each line it holds for.
enum Clause {
    Constant(Vec<String>, Score),
    /// The floor, and the factor of the BM25 with the word's frequency.
    Exact(Vec<String>, Score, Score),
    /// BM25, the word counted once.
    Once(Vec<String>),
    /// BM25 of the phrase, or a constant.
    Phrase(
        Vec<Vec<String>>,
        u32,
        std::result::Result<Bm25Weight, Score>,
    ),
    /// One per word where the line has all.
    All(Vec<Vec<String>>),
    /// The same and the closeness of the words.
    Close(Vec<Vec<String>>),
}

/// The parts the main query scores with, in the order they are added up.
fn main_clauses(library: &Library, case: &Case, request: &SearchRequest) -> Vec<Clause> {
    let boosts = request.relevance_params.resolve();
    let slots = &case.slots;
    let several = slots.len() > 1;
    let partial = request.same_section || request.min_groups.is_some_and(|min| min < slots.len());
    let ranked = !request.vocalized;
    let all_fuzzy = slots.iter().all(Slot::is_fuzzy);
    let matched = |slot: &Slot| library.matched(&slot.group());
    let matched_all = |slots: &[Slot]| slots.iter().map(matched).collect::<Vec<_>>();
    let typed_all = |slots: &[Slot]| -> Vec<Vec<String>> {
        let typed = slots.iter().map(|slot| slot.typed().remove(0));
        typed.map(|word| library.spellings(&word)).collect()
    };

    let mut clauses = Vec::new();
    let fuzzy = |slot: &Slot, clauses: &mut Vec<Clause>| {
        let Slot::Fuzzy(word, distance, forms) = slot else {
            unreachable!()
        };
        let quoteless = word.contains('"').then(|| word.replace('"', ""));
        let ranked = *distance > 0 || request.lexical_fuzzy;
        if !ranked && !forms.is_empty() {
            clauses.push(Clause::Constant(matched(slot), 1.0));
            return;
        }
        if ranked {
            for word in std::iter::once(word).chain(&quoteless) {
                let words = library.spellings(word);
                let (floor, factor) = (boosts.fuzzy_exact, boosts.fuzzy_exact_bm25);
                clauses.push(Clause::Exact(words, floor, factor));
            }
        }
        if *distance > 0 || !ranked {
            let alone = Slot::Fuzzy(word.clone(), *distance, Vec::new());
            clauses.push(Clause::Constant(matched(&alone), boosts.fuzzy_edit));
        }
        let mut words: Vec<String> = forms.iter().flat_map(|f| library.spellings(f)).collect();
        words.sort_unstable();
        words.dedup();
        clauses.push(Clause::Constant(words, boosts.fuzzy_lexical));
        if let (false, Some(word)) = (ranked, quoteless) {
            clauses.push(Clause::Once(library.spellings(&word)));
        }
    };
    let in_order = match (&request.proximity, &request.gaps) {
        _ if partial || !several => None,
        (Some(ProximitySpec::Ordered { gaps }), _) => Some(gaps.iter().sum::<u32>()),
        (Some(_), _) | (None, Some(_)) => {
            clauses.push(Clause::Close(matched_all(slots)));
            return with_typed_phrase(library, case, request, clauses, None, false);
        }
        (None, None) => None,
    };
    if let Some(slop) = in_order {
        let bm25 = library.of_phrase(slots);
        let lexical = request.lexical_fuzzy && all_fuzzy;
        if lexical {
            let boost = boosts.fuzzy_phrase;
            clauses.push(Clause::All(matched_all(slots)));
            clauses.push(Clause::Phrase(typed_all(slots), 1, Ok(bm25)));
            clauses.push(Clause::Phrase(typed_all(slots), 1, Err(boost)));
        } else {
            clauses.push(Clause::Phrase(matched_all(slots), slop, Ok(bm25)));
        }
        return with_typed_phrase(library, case, request, clauses, Some(slop), lexical);
    }
    if !several {
        let slot = &slots[0];
        if !ranked {
            clauses.push(Clause::Constant(matched(slot), 1.0));
        } else if slot.is_fuzzy() {
            fuzzy(slot, &mut clauses);
        } else if request.bm25_relevance && matches!(slot, Slot::Word(_)) {
            clauses.push(Clause::Once(library.spellings(&slot.typed()[0])));
        } else {
            let mut tiers: [Vec<String>; 4] = Default::default();
            for term in matched(slot) {
                tiers[usize::from(match_tier(&term, &slot.typed()))].push(term);
            }
            let tiers = tiers.into_iter().zip(boosts.tiers);
            clauses.extend(tiers.map(|(terms, boost)| Clause::Constant(terms, boost)));
        }
        return clauses;
    }
    // words anywhere, all or some
    let quoted: Vec<Vec<String>> = case.required.iter().flatten().map(Slot::typed).collect();
    for slot in slots {
        if !partial && request.lexical_fuzzy && quoted.contains(&slot.typed()) {
            continue; // its phrase scores it
        }
        match ranked && slot.is_fuzzy() {
            true => fuzzy(slot, &mut clauses),
            false => clauses.push(Clause::Constant(matched(slot), 1.0)),
        }
    }
    if request.lexical_fuzzy {
        for phrase in &case.required {
            clauses.push(Clause::All(matched_all(phrase)));
            let bm25 = library.of_phrase(phrase);
            clauses.push(Clause::Phrase(typed_all(phrase), 1, Ok(bm25)));
        }
    }
    let adjacent = ranked && !partial && all_fuzzy;
    if adjacent {
        let boost = boosts.fuzzy_phrase;
        clauses.push(Clause::Phrase(typed_all(slots), 1, Err(boost)));
    }
    with_typed_phrase(library, case, request, clauses, None, adjacent)
}

/// `clauses`, and the bonus of plain words that stand as typed. `fuzzy_phrase`: they have fuzzy
/// mode's own.
fn with_typed_phrase(
    library: &Library,
    case: &Case,
    request: &SearchRequest,
    mut clauses: Vec<Clause>,
    slop: Option<u32>,
    fuzzy_phrase: bool,
) -> Vec<Clause> {
    let Some(boost) = request.relevance_params.typed_phrase else {
        return clauses;
    };
    let slots = &case.slots;
    // an adjacent phrase of plain words: every hit has it
    let every_hit = slop == Some(0) && slots.iter().all(|slot| matches!(slot, Slot::Word(_)));
    let plain = !fuzzy_phrase && !slots.iter().all(Slot::is_fuzzy);
    if library.options.positions && !request.vocalized && plain && !every_hit {
        let typed = slots.iter().map(|slot| slot.typed().remove(0));
        let words = typed.map(|word| library.spellings(&word)).collect();
        clauses.push(Clause::Phrase(words, 0, Err(boost)));
    }
    clauses
}

fn alternative_clauses(library: &Library, case: &Case, request: &SearchRequest) -> Vec<Clause> {
    let partial = request.min_groups.is_some_and(|min| min < case.slots.len());
    let anywhere = case.slots.len() > 1
        && !partial
        && !request.same_section
        && request.proximity.is_none()
        && request.gaps.is_none();
    case.alternatives
        .iter()
        .map(|slots| {
            let words = slots.iter().map(|slot| library.matched(&slot.group()));
            let words = words.collect();
            match slots.len() < 2 || anywhere {
                true => Clause::All(words),
                false => Clause::Phrase(words, 0, Ok(library.of_phrase(slots))),
            }
        })
        .collect()
}

/// The least distance between the first and the last of the words, each at a place of its own.
fn closest(words: &[&[u32]], taken: &mut Vec<u32>) -> Option<u32> {
    let Some((places, rest)) = words.split_first() else {
        return Some(taken.iter().max()? - taken.iter().min()?);
    };
    let mut best: Option<u32> = None;
    for &place in *places {
        if !taken.contains(&place) {
            taken.push(place);
            let span = closest(rest, taken);
            best = best.into_iter().chain(span).min();
            taken.pop();
        }
    }
    best
}

impl Clause {
    fn needs_positions(&self) -> bool {
        matches!(self, Clause::Phrase(..) | Clause::Close(_))
    }

    /// Hands `add` what each line of a segment scores.
    fn score(&self, library: &Library, segment: usize, add: &mut dyn FnMut(u32, Score, Score)) {
        let reader = &library.searcher.segment_readers()[segment];
        let norms = reader.get_fieldnorms_reader(library.field).unwrap();
        // the lines with all of the words
        let together = |words: &[Vec<String>]| -> Vec<Vec<Found>> {
            let mut lines: BTreeMap<u32, Vec<Found>> = BTreeMap::new();
            for word in words {
                for found in library.lines_of(word, segment).0 {
                    lines.entry(found.doc).or_default().push(found);
                }
            }
            lines
                .into_values()
                .filter(|l| l.len() == words.len())
                .collect()
        };
        match self {
            Clause::Constant(terms, boost) => {
                let lines = library.lines_of(terms, segment).0;
                lines.iter().for_each(|l| add(l.doc, *boost, 0.0));
            }
            Clause::Exact(terms, floor, factor) => {
                let bm25 = library.as_one(terms);
                for l in library.lines_of(terms, segment).0 {
                    let score = bm25.score(norms.fieldnorm_id(l.doc), l.freq);
                    add(l.doc, *floor, *factor * score);
                }
            }
            Clause::Once(terms) => {
                let bm25 = library.as_one(terms);
                for l in library.lines_of(terms, segment).0 {
                    add(l.doc, 0.0, bm25.score(norms.fieldnorm_id(l.doc), 1));
                }
            }
            Clause::Phrase(words, slop, score) => {
                let words = words.iter().map(|word| library.lines_of(word, segment));
                let words: Vec<(usize, Merged)> = words
                    .map(|(lines, most)| Merged {
                        docs: lines.into_iter().map(|l| (l.doc, l.places)).collect(),
                        at: 0,
                        size_hint: most,
                    })
                    .enumerate()
                    .collect();
                if words.iter().any(|(_, word)| word.docs.is_empty()) {
                    return;
                }
                let bm25 = score.as_ref().ok().cloned();
                let mut phrase = PhraseScorer::new(words, bm25, norms, *slop);
                while phrase.doc() != TERMINATED {
                    match score {
                        Ok(_) => add(phrase.doc(), 0.0, phrase.score()),
                        Err(boost) => add(phrase.doc(), *boost, 0.0),
                    }
                    phrase.advance();
                }
            }
            Clause::All(words) => {
                let lines = together(words);
                lines
                    .iter()
                    .for_each(|l| add(l[0].doc, words.len() as Score, 0.0));
            }
            Clause::Close(words) => {
                for l in together(words) {
                    let places: Vec<&[u32]> = l.iter().map(|found| &found.places[..]).collect();
                    if let Some(span) = closest(&places, &mut Vec::new()) {
                        add(l[0].doc, words.len() as Score, 1.0 / (1.0 + span as Score));
                    }
                }
            }
        }
    }
}

/// The hits of `case` in catalog order.
fn catalog(library: &Library, case: &Case, request: &SearchRequest) -> Vec<PlacedHit> {
    let request = SearchRequest {
        order: ResultsOrder::Catalog,
        ..request.clone()
    };
    let result = library.index.search(&request).unwrap();
    assert!(!result.truncated(), "{}", case.name);
    let sorted = result.hits.is_sorted_by_key(|hit| hit.position);
    assert!(sorted, "{}: catalog order", case.name);
    result.hits
}

/// The hits of `case` in relevance order and their scores (None: the index lacks the positions they
/// need, and the order is the catalog's). `hits`: in catalog order.
fn expected(
    library: &Library,
    case: &Case,
    request: &SearchRequest,
    hits: &[PlacedHit],
) -> (Vec<PlacedHit>, Option<Vec<Score>>) {
    let main = main_clauses(library, case, request);
    let alternatives = alternative_clauses(library, case, request);
    let mut clauses = main.iter().chain(&alternatives);
    if !library.options.positions && clauses.any(Clause::needs_positions) {
        return (hits.to_vec(), None);
    }

    // the lines the main query finds, when others find more
    let of_main: Option<HashSet<(usize, u32)>> = (!case.alternatives.is_empty()).then(|| {
        let alone = SearchRequest {
            phrase_alternatives: Vec::new(),
            ..request.clone()
        };
        let hits = catalog(library, case, &alone);
        hits.iter().map(|hit| library.docs[&hit.position]).collect()
    });
    // the lines found in themselves, not with the next line
    let in_line: Option<HashSet<u64>> = request.cross_line.then(|| {
        let alone = SearchRequest {
            cross_line: false,
            ..request.clone()
        };
        let hits = catalog(library, case, &alone);
        hits.iter().map(|hit| hit.line_id).collect()
    });

    let segments = library.searcher.segment_readers();
    let mut scores: Vec<Vec<(Score, Score)>> = segments
        .iter()
        .map(|segment| vec![(0.0, 0.0); segment.max_doc() as usize])
        .collect();
    for (at, scores) in scores.iter_mut().enumerate() {
        let mut add = |clauses: &[Clause], of: Option<&HashSet<(usize, u32)>>| {
            for clause in clauses {
                clause.score(library, at, &mut |doc, tier, rest| {
                    if of.is_none_or(|of| of.contains(&(at, doc))) {
                        let score = &mut scores[doc as usize];
                        score.0 += tier;
                        score.1 += rest;
                    }
                });
            }
        };
        add(&main, of_main.as_ref());
        add(&alternatives, None);
    }

    struct Ranked {
        hit: PlacedHit,
        across: bool,
        base: bool,
        tier: Score,
        rest: Score,
    }
    let mut ranked: Vec<Ranked> = hits
        .iter()
        .map(|&hit| {
            let (segment, doc) = library.docs[&hit.position];
            let across = in_line.as_ref().is_some_and(|l| !l.contains(&hit.line_id));
            let (tier, rest) = match across {
                true => (0.0, 0.0),
                false => scores[segment][doc as usize],
            };
            Ranked {
                hit,
                across,
                base: !request.bm25_relevance && request.base_books.contains(&hit.book_id),
                tier,
                rest,
            }
        })
        .collect();
    // (stable, from the catalog order)
    ranked.sort_by(|x, y| {
        x.across
            .cmp(&y.across)
            .then(y.tier.total_cmp(&x.tier))
            .then(y.base.cmp(&x.base))
            .then(y.rest.total_cmp(&x.rest))
    });
    let scores = ranked.iter().map(|r| r.tier + r.rest).collect();
    (ranked.iter().map(|r| r.hit).collect(), Some(scores))
}

// ---------------------------------------------------------------------------
// The comparison

/// The hits so far are the first of `want`, with their scores to the bit.
fn compare(got: &SearchResult, want: &(Vec<PlacedHit>, Option<Vec<Score>>), what: &str) {
    let n = got.hits.len();
    assert!(n <= want.0.len(), "{what}: {n} hits of {}", want.0.len());
    let scores = match (got.scores(), &want.1) {
        (Some(got), Some(want)) => Some((got, &want[..n])),
        (None, None) => None,
        // no hit, no score
        _ if want.0.is_empty() => None,
        (got, want) => panic!("{what}: scores {} {}", got.is_some(), want.is_some()),
    };
    if let Some((got, _)) = scores {
        assert_eq!(got.len(), n, "{what}: scores");
    }
    for at in 0..n {
        let bits = scores.map(|(got, want)| (got[at].to_bits(), want[at].to_bits()));
        if got.hits[at] != want.0[at] || bits.is_some_and(|(got, want)| got != want) {
            let scores = scores.map(|(got, want)| (got[at], want[at]));
            panic!(
                "{what}: place {at} of {}: {:?}, not {:?}; scores {scores:?}",
                want.0.len(),
                got.hits[at],
                want.0[at]
            );
        }
    }
}

/// `cases` on `library`, with no base book, with some, and by plain BM25. Returns how many orders
/// were by score.
fn check(library: &Library, cases: Vec<Case>) -> usize {
    let mut scored = 0;
    for case in cases {
        let plain = SearchRequest {
            order: ResultsOrder::Relevance,
            ..case.request()
        };
        let hits = catalog(library, &case, &plain);
        assert!(!hits.is_empty(), "{}: nothing to order", case.name);
        let with_base = SearchRequest {
            base_books: BASE_BOOKS.to_vec(),
            ..plain.clone()
        };
        let by_bm25 = SearchRequest {
            bm25_relevance: true,
            ..with_base.clone()
        };
        let variants = [
            ("no base book", plain, 1),
            ("base books", with_base, 20),
            ("bm25", by_bm25, 20),
        ];
        for (variant, request, page) in variants {
            let what = format!("{}, {variant}, {:?}", case.name, library.options);
            let want = expected(library, &case, &request, &hits);
            scored += usize::from(want.1.is_some());

            let whole = library.index.search(&request).unwrap();
            assert_eq!(whole.hits.len(), want.0.len(), "{what}");
            compare(&whole, &want, &what);
            let notice = whole
                .notices()
                .iter()
                .any(|n| n == NOTICE_RELEVANCE_NEEDS_POSITIONS);
            assert_eq!(notice, want.1.is_none(), "{what}: notice");

            // a page after the other, past the places found first, then all the rest
            let what = format!("{what}, pages of {page}");
            let mut paged = library.index.search_streaming(&request, None).unwrap();
            compare(&paged, &want, &what);
            let few = (1..=30).map(|n| n * page);
            let past_the_first = (1020..1030).chain([1100, 3000]);
            for upto in few.chain(past_the_first) {
                paged.pull(upto, None).unwrap();
                assert!(paged.hits.len() >= upto.min(want.0.len()), "{what}: {upto}");
                compare(&paged, &want, &what);
            }
            assert!(paged.pull(usize::MAX, None).unwrap());
            assert_eq!(paged.hits.len(), want.0.len(), "{what}");
            compare(&paged, &want, &what);
        }
    }
    scored
}

fn check_all(library: &Library) {
    let scored = check(library, cases(library.options));
    assert!(scored > 50, "{scored} orders by score");
}

#[test]
fn one_segment_with_positions() {
    check_all(&Library::one_segment(12_000, true));
}

#[test]
fn one_segment_without_positions() {
    check_all(&Library::one_segment(12_000, false));
}

#[test]
fn several_segments_with_positions() {
    check_all(&Library::several_segments(true));
}

#[test]
fn several_segments_without_positions() {
    check_all(&Library::several_segments(false));
}

/// So many hits that the scans split a segment between threads, which fill the same first places.
#[test]
fn a_segment_read_on_several_threads() {
    let library = Library::one_segment(150_000, true);
    let names = [
        "a word",
        "ktiv",
        "fuzzy 2",
        "fuzzy 1 with a form",
        "odd fuzzy",
        "words",
        "fuzzy words",
        "words, odd typed phrase",
        "two of three",
        "a phrase",
        "any order",
        "words or a phrase",
        "fuzzy words across lines",
        "books",
        "after a position",
    ];
    let mut chosen = cases(library.options);
    chosen.retain(|case| names.contains(&case.name));
    assert_eq!(chosen.len(), names.len());
    assert_eq!(check(&library, chosen), 3 * names.len());
}
