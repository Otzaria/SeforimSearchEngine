//! Words that expand into very many index terms, most of them rare: every kind of search finds the
//! lines the texts say, whichever way a term's posting list is held (`TermLists`: rare ones decoded
//! and shared, longer ones read a block at a time).

use std::collections::{BTreeMap, HashMap, HashSet};

use seforim_engine::*;
use tantivy::postings::Postings;
use tantivy::query::{Bm25Weight, PhraseScorer, Scorer};
use tantivy::schema::IndexRecordOption;
use tantivy::{DocSet, Term, TERMINATED};

/// Three stems; no word of the tests holds another letter than `LETTERS`.
const STEMS: [&str; 3] = [
    "\u{05d1}\u{05d2}\u{05d3}",
    "\u{05d6}\u{05d7}\u{05d8}",
    "\u{05e1}\u{05e2}\u{05e4}",
];
const LETTERS: [char; 8] = [
    '\u{05d1}', '\u{05d2}', '\u{05d3}', '\u{05d6}', '\u{05d7}', '\u{05d8}', '\u{05e1}', '\u{05e8}',
];

pub(super) struct Random(pub(super) u64);

impl Random {
    pub(super) fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 >> 16) % n
    }

    /// A form of a stem: a few forms are in many lines, most in one or two.
    fn form(&mut self) -> String {
        let forms = [2, 8, 64, 512][self.below(4) as usize];
        let mut n = self.below(forms);
        let mut word = STEMS[self.below(3) as usize].to_string();
        while n > 0 {
            word.push(LETTERS[(n % 8) as usize]);
            n /= 8;
        }
        word
    }

    fn text(&mut self) -> String {
        let words = 1 + self.below(7);
        let words: Vec<String> = (0..words).map(|_| self.form()).collect();
        words.join(" ")
    }
}

fn line(id: u64, text: String) -> LineDoc {
    LineDoc {
        line_id: id,
        position: id,
        book_id: 1 + id / 500,
        text,
        scope_key: Some(id / 3),
        no_cross: false,
        extra: Vec::new(),
    }
}

/// Deletes `gone` and adds `lines` in one commit: a segment of its own.
fn edit(index: &LineIndex, gone: &[u64], lines: &[LineDoc]) {
    let mut w = index.writer(50_000_000, 1).unwrap();
    w.no_merges();
    gone.iter().for_each(|&id| w.delete(id));
    lines.iter().for_each(|l| w.add(l).unwrap());
    w.commit(None).unwrap();
}

fn edit_distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut before = row[0];
        row[0] = i + 1;
        for (j, y) in b.iter().enumerate() {
            let replaced = before + usize::from(x != *y);
            before = row[j + 1];
            row[j + 1] = replaced.min(before + 1).min(row[j] + 1);
        }
    }
    row[b.len()]
}

/// One word of a query.
#[derive(Clone, Debug)]
enum Asked {
    Exact(String),
    /// Every form of a stem.
    Forms(String),
    Near(String, u8),
    /// Any of these.
    Either(Vec<Asked>),
}

impl Asked {
    fn group(&self) -> GroupSpec {
        match self {
            Asked::Exact(word) => GroupSpec::Word {
                word: word.clone(),
                options: WalkOptionsSpec::default(),
            },
            Asked::Forms(stem) => GroupSpec::Wildcard {
                pattern: format!("{stem}*"),
                ignore_quotes: false,
            },
            Asked::Near(word, distance) => GroupSpec::Fuzzy {
                word: word.clone(),
                distance: *distance,
                ignore_quotes: false,
                exact_quotes: false,
            },
            Asked::Either(words) => GroupSpec::Any {
                alternatives: words.iter().map(Asked::group).collect(),
            },
        }
    }

    /// The word as typed, by which a phrase's score weighs it.
    fn typed(&self) -> String {
        match self {
            Asked::Exact(word) | Asked::Near(word, _) => word.clone(),
            Asked::Forms(stem) => format!("{stem}*"),
            Asked::Either(words) => words[0].typed(),
        }
    }

    fn takes(&self, word: &str) -> bool {
        match self {
            Asked::Exact(asked) => word == asked,
            Asked::Forms(stem) => word.starts_with(stem.as_str()),
            Asked::Near(asked, distance) => edit_distance(asked, word) <= usize::from(*distance),
            Asked::Either(words) => words.iter().any(|asked| asked.takes(word)),
        }
    }

    fn places(&self, text: &str) -> Vec<usize> {
        let words = text.split(' ').enumerate();
        words
            .filter(|(_, word)| self.takes(word))
            .map(|(at, _)| at)
            .collect()
    }
}

fn queries() -> Vec<Vec<Asked>> {
    let forms = |stem: usize| Asked::Forms(STEMS[stem].into());
    let near = |stem: usize, letters: &str, distance| {
        Asked::Near(format!("{}{letters}", STEMS[stem]), distance)
    };
    let exact = |stem: usize| Asked::Exact(STEMS[stem].into());
    vec![
        vec![exact(0)],
        vec![forms(0)],
        vec![near(1, "\u{05d1}\u{05d2}", 1)],
        vec![near(1, "\u{05d1}\u{05d2}", 2)],
        vec![forms(0), forms(1)],
        // alternatives that share terms
        vec![Asked::Either(vec![exact(0), forms(0), exact(2)]), forms(1)],
        vec![near(0, "\u{05d1}", 2), exact(1)],
        vec![forms(2), near(0, "\u{05d2}\u{05d3}", 2), forms(1)],
        vec![
            near(0, "\u{05d1}", 2),
            near(1, "\u{05d1}", 2),
            near(2, "\u{05d1}", 2),
        ],
    ]
}

/// One word's postings, its terms' put together: the reference for a phrase's score. The size hint is
/// the doc count of the most frequent term, by which a phrase orders its words.
pub(super) struct Merged {
    pub(super) docs: Vec<(u32, Vec<u32>)>,
    pub(super) at: usize,
    pub(super) size_hint: u32,
}

impl DocSet for Merged {
    fn advance(&mut self) -> u32 {
        self.at += 1;
        self.doc()
    }
    fn doc(&self) -> u32 {
        self.docs.get(self.at).map_or(TERMINATED, |(doc, _)| *doc)
    }
    fn size_hint(&self) -> u32 {
        self.size_hint
    }
}

impl Postings for Merged {
    fn term_freq(&self) -> u32 {
        self.docs[self.at].1.len() as u32
    }
    fn append_positions_with_offset(&mut self, offset: u32, output: &mut Vec<u32>) {
        output.extend(
            self.docs[self.at]
                .1
                .iter()
                .map(|position| position + offset),
        );
    }
}

/// The score of each line holding `query` as a phrase of this slop, by line id.
fn phrase_scores(index: &LineIndex, query: &[Asked], slop: u32) -> HashMap<u64, f32> {
    let (searcher, fields) = (index.searcher(), index.fields());
    let typed: Vec<Term> = query
        .iter()
        .map(|word| Term::from_field_text(fields.text, &word.typed()))
        .collect();
    let bm25 = Bm25Weight::for_terms(&searcher, &typed).unwrap();
    let position = searcher.schema().get_field_name(fields.position);
    let mut scores = HashMap::new();
    for segment in searcher.segment_readers() {
        let inverted = segment.inverted_index(fields.text).unwrap();
        let word = |asked: &Asked| {
            let mut docs: BTreeMap<u32, Vec<u32>> = BTreeMap::new();
            let mut size_hint = 0;
            let mut terms = inverted.terms().stream().unwrap();
            while terms.advance() {
                if !asked.takes(std::str::from_utf8(terms.key()).unwrap()) {
                    continue;
                }
                size_hint = size_hint.max(terms.value().doc_freq);
                let mut postings = inverted
                    .read_postings_from_terminfo(
                        terms.value(),
                        IndexRecordOption::WithFreqsAndPositions,
                    )
                    .unwrap();
                while postings.doc() != TERMINATED {
                    let places = docs.entry(postings.doc()).or_default();
                    postings.append_positions_with_offset(0, places);
                    places.sort_unstable();
                    postings.advance();
                }
            }
            Merged {
                docs: docs.into_iter().collect(),
                at: 0,
                size_hint,
            }
        };
        let words: Vec<(usize, Merged)> = query.iter().map(word).enumerate().collect();
        if words.iter().any(|(_, word)| word.docs.is_empty()) {
            continue;
        }
        let norms = segment.get_fieldnorms_reader(fields.text).unwrap();
        // (a line's id is its position in these tests)
        let ids = segment.fast_fields().u64(position).unwrap();
        let mut phrase = PhraseScorer::new(words, Some(bm25.clone()), norms, slop);
        while phrase.doc() != TERMINATED {
            let doc = phrase.doc();
            if segment
                .alive_bitset()
                .is_none_or(|alive| alive.is_alive(doc))
            {
                scores.insert(ids.first(doc).unwrap(), phrase.score());
            }
            phrase.advance();
        }
    }
    scores
}

/// With a word between allowed, how often a line holds a phrase is counted from the word whose most
/// frequent form is in the fewest lines: 100 here (the other word: 150), though all its forms are in
/// 190. So "a a b b" holds "a b" once, as "a b" does, and the two lines keep the catalog order;
/// counted from the other word it would hold it twice and come first.
#[test]
fn a_phrase_counts_from_the_word_of_the_rarest_forms() {
    let [a, b, other] = STEMS;
    let forms = [LETTERS[0], LETTERS[1]].map(|letter| format!("{a}{letter}"));
    let first = &forms[0];
    let mut texts = vec![
        format!("{first} {b} {other} {other}"),
        format!("{first} {first} {b} {b}"),
    ];
    texts.extend(vec![format!("{first} {other} {other} {other}"); 98]);
    texts.extend(vec![format!("{} {other} {other} {other}", forms[1]); 90]);
    texts.extend(vec![format!("{b} {other} {other} {other}"); 148]);
    let lines: Vec<LineDoc> = (0..).zip(texts).map(|(id, text)| line(id, text)).collect();
    let dir = tempfile::tempdir().unwrap();
    let options = IndexOptions {
        positions: true,
        keep_marks: false,
    };
    let index = LineIndex::create_sample(dir.path(), options).unwrap();
    edit(&index, &[], &lines);
    let query = [Asked::Forms(a.into()), Asked::Exact(b.into())];
    let result = index
        .search(&SearchRequest {
            groups: query.iter().map(Asked::group).collect(),
            proximity: Some(ProximitySpec::Ordered { gaps: vec![1] }),
            order: ResultsOrder::Relevance,
            ..Default::default()
        })
        .unwrap();
    assert_eq!(ids(&result), [0, 1]);
    let scores = result.scores().unwrap();
    assert!(scores[0] > 0.0);
    assert_eq!(scores[0], scores[1]);
    let reference = phrase_scores(&index, &query, 1);
    assert_eq!(scores, [reference[&0], reference[&1]]);
}

fn ids(result: &SearchResult) -> Vec<u64> {
    result.hits.iter().map(|h| h.line_id).collect()
}

#[test]
fn words_of_many_rare_forms_find_what_the_texts_say() {
    let mut random = Random(0x9E37_79B9_7F4A_7C15);
    let mut live: BTreeMap<u64, LineDoc> =
        (0..4000).map(|id| (id, line(id, random.text()))).collect();
    let all: Vec<LineDoc> = live.values().cloned().collect();
    let gone: Vec<u64> = (0..200).map(|_| random.below(4000)).collect();
    gone.iter().for_each(|id| drop(live.remove(id)));
    let rewritten: Vec<LineDoc> = (0..100).map(|i| line(i * 37, random.text())).collect();
    live.extend(rewritten.iter().map(|l| (l.line_id, l.clone())));

    for positions in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let index = LineIndex::create_sample(
            dir.path(),
            IndexOptions {
                positions,
                keep_marks: false,
            },
        )
        .unwrap();
        edit(&index, &[], &all[..2500]);
        edit(&index, &[], &all[2500..]);
        let old: Vec<u64> = gone
            .iter()
            .copied()
            .chain(rewritten.iter().map(|l| l.line_id))
            .collect();
        edit(&index, &old, &rewritten);

        for query in queries() {
            let case = format!("positions {positions}, {query:?}");
            let lines = |found: &dyn Fn(&[Vec<usize>]) -> bool| -> Vec<u64> {
                let places =
                    |l: &LineDoc| query.iter().map(|w| w.places(&l.text)).collect::<Vec<_>>();
                live.values()
                    .filter(|l| found(&places(l)))
                    .map(|l| l.line_id)
                    .collect()
            };
            let request = SearchRequest {
                groups: query.iter().map(Asked::group).collect(),
                ..Default::default()
            };
            let every_word = lines(&|places| places.iter().all(|p| !p.is_empty()));
            assert!(!every_word.is_empty(), "{case}: nothing to find");
            let result = index.search(&request).unwrap();
            assert!(!result.truncated(), "{case}");
            assert_eq!(ids(&result), every_word, "{case}");

            // the count, in all and per book
            let count = index.count(&request, None).unwrap();
            let mut books: BTreeMap<u64, u64> = BTreeMap::new();
            every_word
                .iter()
                .for_each(|id| *books.entry(live[id].book_id).or_default() += 1);
            assert_eq!(
                (count.total, count.exact),
                (every_word.len() as u64, true),
                "{case}"
            );
            assert_eq!(count.books, books.into_iter().collect::<Vec<_>>(), "{case}");

            // by relevance: the same lines
            let relevance = SearchRequest {
                order: ResultsOrder::Relevance,
                ..request.clone()
            };
            let mut by_relevance = ids(&index.search(&relevance).unwrap());
            if query.len() == 1 || query.iter().any(|w| matches!(w, Asked::Near(..))) {
                by_relevance.sort_unstable();
            } // else every line scores 1 per word: the catalog order
            assert_eq!(by_relevance, every_word, "{case}: relevance");

            // the sections holding every word: their lines holding one
            let mut held: HashMap<u64, HashSet<usize>> = HashMap::new();
            for l in live.values() {
                let words = (0..query.len()).filter(|&w| !query[w].places(&l.text).is_empty());
                held.entry(l.scope_key.unwrap()).or_default().extend(words);
            }
            let in_sections: Vec<u64> = live
                .values()
                .filter(|l| held[&l.scope_key.unwrap()].len() == query.len())
                .filter(|l| query.iter().any(|w| !w.places(&l.text).is_empty()))
                .map(|l| l.line_id)
                .collect();
            let section = SearchRequest {
                same_section: true,
                ..request.clone()
            };
            assert_eq!(
                ids(&index.search(&section).unwrap()),
                in_sections,
                "{case}: same section"
            );

            if !positions || query.len() == 1 {
                continue;
            }
            // one word after the other, side by side and with a word between
            for gap in [0u32, 1] {
                let in_order = lines(&|places| {
                    let mut ends = places[0].clone();
                    for next in &places[1..] {
                        let near = |at: &&usize| {
                            ends.iter()
                                .any(|&e| e < **at && **at - e - 1 <= gap as usize)
                        };
                        ends = next.iter().filter(near).copied().collect();
                    }
                    !ends.is_empty()
                });
                let gaps = vec![gap; query.len() - 1];
                let ordered = SearchRequest {
                    proximity: Some(ProximitySpec::Ordered { gaps }),
                    ..request.clone()
                };
                assert_eq!(
                    ids(&index.search(&ordered).unwrap()),
                    in_order,
                    "{case}: gap {gap}"
                );
                let relevance = SearchRequest {
                    order: ResultsOrder::Relevance,
                    ..ordered
                };
                let result = index.search(&relevance).unwrap();
                let scores = result.scores().unwrap().iter().copied();
                let by_relevance: Vec<(u64, f32)> = ids(&result).into_iter().zip(scores).collect();
                let reference = phrase_scores(&index, &query, gap * (query.len() as u32 - 1));
                let mut want: Vec<(u64, f32)> = in_order
                    .iter()
                    .map(|id| (*id, reference.get(id).copied().unwrap_or(0.0)))
                    .collect();
                want.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
                assert_eq!(by_relevance, want, "{case}: gap {gap}, relevance");
            }
        }
    }
}

/// A word's score grows with its forms' occurrences in the line, and with nothing else among lines
/// of one length: the frequencies of rare and common forms are added up.
#[test]
fn a_words_score_counts_every_form() {
    let mut random = Random(0x2545_F491_4F6C_DD1D);
    let lines: Vec<LineDoc> = (0..4000).map(|id| line(id, random.text())).collect();
    let dir = tempfile::tempdir().unwrap();
    let index = LineIndex::create_sample(
        dir.path(),
        IndexOptions {
            positions: true,
            keep_marks: false,
        },
    )
    .unwrap();
    edit(&index, &[], &lines[..1500]);
    edit(&index, &[], &lines[1500..]);
    let asked = Asked::Forms(STEMS[0].into());
    let result = index
        .search(&SearchRequest {
            groups: vec![asked.group()],
            with_scores: true,
            ..Default::default()
        })
        .unwrap();
    // words in the line -> occurrences -> the score
    let mut scores: BTreeMap<usize, BTreeMap<usize, f32>> = BTreeMap::new();
    for (hit, &score) in result.hits.iter().zip(result.scores().unwrap()) {
        let text = &lines[hit.line_id as usize].text;
        let of_length = scores.entry(text.split(' ').count()).or_default();
        let first = *of_length.entry(asked.places(text).len()).or_insert(score);
        assert_eq!(first, score, "{text}");
    }
    assert!(scores.values().any(|of_length| of_length.len() > 3));
    for of_length in scores.values() {
        let by_occurrences: Vec<f32> = of_length.values().copied().collect();
        assert!(
            by_occurrences.windows(2).all(|pair| pair[0] < pair[1]),
            "{by_occurrences:?}"
        );
    }
}

/// A slot of several alternatives is their words' lines together, whatever the alternatives are:
/// each keeps its own cap (the shortest forms) and one cut by it marks the search truncated.
#[test]
fn alternatives_keep_their_own_caps() {
    let form = |stem: usize, letters: usize| {
        let letter = LETTERS[stem].to_string();
        format!("{}{}", STEMS[stem], letter.repeat(letters))
    };
    // ten forms of the first stem, three of the second, and lines with none
    let forms: Vec<String> = (1..=10)
        .map(|n| form(0, n))
        .chain((1..=3).map(|n| form(1, n)))
        .collect();
    let lines: Vec<LineDoc> = (0..60)
        .map(|id| match forms.get(id * 7 % 20) {
            Some(form) => line(id as u64, format!("{} {form}", STEMS[2])),
            None => line(id as u64, STEMS[2].to_string()),
        })
        .collect();
    let of = |stem: usize| Asked::Forms(STEMS[stem].into()).group();
    let any = |alternatives: Vec<GroupSpec>| GroupSpec::Any { alternatives };
    let capped = |group: GroupSpec, cap| GroupSpec::Capped {
        group: Box::new(group),
        cap,
    };
    let within = any(vec![of(0), Asked::Exact(form(1, 2)).group()]);
    // the slot, the search's cap, how many forms of each stem are kept, and whether some are not
    let cases = [
        ("none over", any(vec![of(0), of(1)]), 2000, (10, 3), false),
        ("first over", any(vec![of(0), of(1)]), 5, (5, 3), true),
        ("last over", any(vec![of(1), of(0)]), 5, (5, 3), true),
        ("nested", any(vec![within, of(1)]), 5, (5, 3), true),
        (
            "capped",
            any(vec![capped(of(0), 3), of(1)]),
            2000,
            (3, 3),
            true,
        ),
        (
            "other capped",
            any(vec![of(0), capped(of(1), 2)]),
            2000,
            (10, 2),
            true,
        ),
        (
            "all capped",
            capped(any(vec![of(0), of(1)]), 4),
            2000,
            (4, 3),
            true,
        ),
    ];
    for positions in [true, false] {
        let dir = tempfile::tempdir().unwrap();
        let options = IndexOptions {
            positions,
            keep_marks: false,
        };
        let index = LineIndex::create_sample(dir.path(), options).unwrap();
        // two segments: a cap is one over both
        edit(&index, &[], &lines[..25]);
        edit(&index, &[], &lines[25..]);
        for (name, slot, cap, (first, second), truncated) in &cases {
            let case = format!("{name}, positions {positions}");
            let mut kept: Vec<String> = (1..=*first)
                .map(|n| form(0, n))
                .chain((1..=*second).map(|n| form(1, n)))
                .collect();
            kept.sort_unstable();
            let holds = |l: &&LineDoc| l.text.split(' ').any(|word| kept.iter().any(|k| k == word));
            let holding: Vec<u64> = lines.iter().filter(holds).map(|l| l.line_id).collect();
            let request = SearchRequest {
                groups: vec![slot.clone()],
                max_expanded_terms: *cap,
                ..Default::default()
            };
            let result = index.search(&request).unwrap();
            assert_eq!(ids(&result), holding, "{case}");
            assert_eq!(result.truncated(), *truncated, "{case}");
            let terms = result.session.group_terms();
            let mut matched: Vec<String> = terms
                .iter()
                .flat_map(|slot| slot.iter())
                .map(|term| term.to_string())
                .collect();
            matched.sort_unstable();
            assert_eq!(matched, kept, "{case}");
            assert_eq!(
                index.count(&request, None).unwrap().total,
                holding.len() as u64,
                "{case}"
            );

            // excluded: the other lines, or those of the sections holding none
            let sections: HashSet<u64> = lines
                .iter()
                .filter(holds)
                .map(|l| l.scope_key.unwrap())
                .collect();
            for same_section in [false, true] {
                let without = SearchRequest {
                    groups: vec![Asked::Exact(STEMS[2].into()).group()],
                    exclude: Some(ExcludeSpec {
                        groups: vec![slot.clone()],
                        same_section,
                        ..Default::default()
                    }),
                    max_expanded_terms: *cap,
                    ..Default::default()
                };
                let others: Vec<u64> = lines
                    .iter()
                    .filter(|l| match same_section {
                        true => !sections.contains(&l.scope_key.unwrap()),
                        false => !holding.contains(&l.line_id),
                    })
                    .map(|l| l.line_id)
                    .collect();
                let case = format!("{case}, excluded, sections {same_section}");
                let result = index.search(&without).unwrap();
                assert_eq!(ids(&result), others, "{case}");
                assert_eq!(result.truncated(), *truncated, "{case}");
            }
        }
    }
}
