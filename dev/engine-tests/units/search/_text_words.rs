//! The tests of `seforim_engine::search::_text_words`: a regex word in one book finds what the
//! regex finds in the book's lines, whichever way its words are found.

use std::collections::BTreeMap;

use seforim_engine::search::_text_words::NOTICE_BOOK_REGEX_CATALOG;
use seforim_engine::{
    ExcludeSpec, GroupSpec, Highlighter, IndexOptions, LineDoc, LineIndex, MatchMode,
    ProximitySpec, ResultsOrder, SearchRequest,
};

const BOOK: usize = 100;

/// A word of its own for each `i`.
fn own_word(i: usize) -> String {
    let letters: Vec<char> = "אבגדהוזחטיכלמנסעפצקרשת".chars().collect();
    (0..5).map(|k| letters[(i / 22usize.pow(k)) % 22]).collect()
}

fn line(i: usize) -> String {
    let word = own_word(i);
    match i % 6 {
        0 => format!("אמר רבי {word}"),
        1 => format!("{word} אמר משה רבי"),
        2 => format!("שלום {word}"),
        3 => format!("רבי <b>{word}</b>, אמר"),
        4 => "אמר".to_string(),
        _ => format!("א\"{word} רבי"),
    }
}

fn library(
    dir: &std::path::Path,
    options: IndexOptions,
    lines: usize,
    segments: usize,
) -> (LineIndex, Vec<String>) {
    let texts: Vec<String> = (0..lines).map(line).collect();
    let index = LineIndex::create_sample(dir, options).unwrap();
    let mut writer = index.writer(50_000_000, 1).unwrap();
    for (i, text) in texts.iter().enumerate() {
        writer
            .add(&LineDoc {
                line_id: i as u64,
                position: i as u64,
                book_id: 1 + (i / BOOK) as u64,
                text: text.clone(),
                scope_key: None,
                no_cross: false,
                extra: Vec::new(),
            })
            .unwrap();
        // (book 2 is in two of them)
        if segments > 1 && (i == 150 || i % (lines / segments) == lines / segments / 2) {
            writer.commit(None).unwrap();
        }
    }
    writer.commit(None).unwrap();
    if segments == 1 {
        writer.merge_all().unwrap();
    } else {
        drop(writer);
    }
    index.reload().unwrap();
    (index, texts)
}

fn regex(pattern: &str) -> GroupSpec {
    GroupSpec::Regex {
        pattern: pattern.into(),
        compiled: None,
    }
}

fn plain(word: &str) -> GroupSpec {
    GroupSpec::Word {
        word: word.into(),
        options: Default::default(),
    }
}

/// Every regex here matches more words than the cap of [`in_one_book`].
fn requests() -> Vec<(&'static str, SearchRequest)> {
    let of = |groups: Vec<GroupSpec>| SearchRequest {
        groups,
        ..Default::default()
    };
    let five = || regex("[א-ת]{5}");
    vec![
        ("one regex", of(vec![five()])),
        ("a regex that starts with letters", of(vec![regex("א.*")])),
        ("two regexes", of(vec![five(), regex("[א-ת]{3}")])),
        ("a word and a regex", of(vec![plain("רבי"), five()])),
        (
            "a word or a regex",
            of(vec![
                GroupSpec::Any {
                    alternatives: vec![plain("שלום"), five()],
                },
                plain("רבי"),
            ]),
        ),
        (
            "side by side",
            SearchRequest {
                proximity: Some(ProximitySpec::Ordered { gaps: vec![0] }),
                ..of(vec![plain("רבי"), five()])
            },
        ),
        (
            "near, any order",
            SearchRequest {
                proximity: Some(ProximitySpec::AnyOrder { distance: 0 }),
                ..of(vec![plain("אמר"), five()])
            },
        ),
        (
            "within a distance, in order",
            SearchRequest {
                max_word_distance: Some(1),
                require_ordered: true,
                ..of(vec![five(), plain("אמר")])
            },
        ),
        (
            "one word of two",
            SearchRequest {
                min_groups: Some(1),
                ..of(vec![plain("משה"), regex("ש[א-ת]*")])
            },
        ),
        (
            "or a phrase",
            SearchRequest {
                phrase_alternatives: vec![vec![five(), plain("אמר")]],
                ..of(vec![plain("משה")])
            },
        ),
        (
            "without a regex",
            SearchRequest {
                exclude: Some(ExcludeSpec {
                    groups: vec![five()],
                    ..Default::default()
                }),
                ..of(vec![plain("אמר")])
            },
        ),
        (
            "without a phrase",
            SearchRequest {
                exclude: Some(ExcludeSpec {
                    groups: vec![plain("רבי"), five()],
                    max_word_distance: Some(0),
                    require_ordered: true,
                    ..Default::default()
                }),
                ..of(vec![regex("[א-ת]{3,5}")])
            },
        ),
        (
            "with a phrase",
            SearchRequest {
                required_phrases: vec![vec![plain("רבי"), five()]],
                ..of(vec![plain("אמר")])
            },
        ),
        (
            "over two lines",
            SearchRequest {
                cross_line: true,
                proximity: Some(ProximitySpec::Ordered { gaps: vec![0] }),
                ..of(vec![five(), plain("רבי")])
            },
        ),
        (
            "over two lines, anywhere",
            SearchRequest {
                cross_line: true,
                ..of(vec![plain("שלום"), five(), plain("רבי")])
            },
        ),
    ]
}

/// Line id -> the next line's id and the marks (start, length, word), of the hits the texts of book
/// 2 pass.
type Found = BTreeMap<u64, (Option<u64>, Vec<(u32, u32, String)>)>;

fn found(index: &LineIndex, texts: &[String], request: &SearchRequest, at: &str) -> Found {
    let mut result = index.search_streaming(request, None).unwrap();
    result.pull(usize::MAX, None).unwrap();
    assert!(!result.truncated() && !result.declined(), "{at}");
    let hits: Vec<_> = result
        .hits
        .iter()
        .copied()
        .filter(|hit| hit.book_id == 2)
        .collect();
    let text = |id: u64| texts[id as usize].as_str();
    let rows: Vec<_> = hits
        .iter()
        .map(|hit| (text(hit.line_id), hit.next_line_id.map(text)))
        .collect();
    let snippets = result.session.try_locate_pairs(&rows).unwrap();
    let terms = result.session.all_terms().to_vec();
    if request.books.is_some() {
        // the counts, the saved matcher and the slots' words say the same
        let passing = snippets.iter().filter(|snippet| snippet.is_some()).count() as u64;
        assert_eq!(
            result.hits.len(),
            hits.len(),
            "{at}: a line of another book"
        );
        if result.session.count_needs_text() {
            result.count_batch_pairs(&rows).unwrap();
        }
        let counts = result.counts();
        assert_eq!((counts.total, counts.exact), (passing, true), "{at}");
        let saved = result.session.save_matcher().unwrap();
        let mut opened = Highlighter::open(
            &saved,
            result.session.context_words(),
            MatchMode::BestWindow,
        )
        .unwrap();
        assert_eq!(
            opened.highlight(&rows).unwrap(),
            snippets,
            "{at}: the saved matcher"
        );
    }
    let marks = |marks: &[u32]| -> Vec<(u32, u32, String)> {
        marks
            .chunks_exact(3)
            .map(|m| (m[0], m[1], terms[m[2] as usize].to_string()))
            .collect()
    };
    hits.iter()
        .zip(snippets)
        .filter_map(|(hit, snippet)| {
            let snippet = snippet?;
            let next = snippet.break_at.and(hit.next_line_id);
            Some((hit.line_id, (next, marks(&snippet.marks))))
        })
        .collect()
}

/// `request` limited to book 2, asking for what a wider search would cut.
fn in_one_book(request: &SearchRequest) -> SearchRequest {
    SearchRequest {
        books: Some(vec![2]),
        max_expanded_terms: 3,
        decline_over_cap: true,
        ..request.clone()
    }
}

/// The same hits, marks and counts as the search with no cap over every book, on a library whose
/// dictionary is worth walking for the book and on one where the texts decide.
#[test]
fn a_regex_word_in_one_book_is_never_capped() {
    for (positions, keep_marks, segments, lines) in [
        (true, false, 1, 200),
        (true, false, 1, 6000),
        (true, false, 3, 6000),
        (true, true, 1, 6000),
        (false, false, 3, 6000),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let options = IndexOptions {
            positions,
            keep_marks,
        };
        let (index, texts) = library(dir.path(), options, lines, segments);
        for (name, request) in requests() {
            let at = format!("{name}, positions {positions}, marks {keep_marks}, segments {segments}, lines {lines}");
            let everywhere = SearchRequest {
                max_expanded_terms: 0,
                ..request.clone()
            };
            let expected = found(&index, &texts, &everywhere, &at);
            assert!(
                !expected.is_empty() && expected.len() < BOOK,
                "{at}: {}",
                expected.len()
            );
            let own = in_one_book(&request);
            assert_eq!(found(&index, &texts, &own, &at), expected, "{at}");
            let by_place = SearchRequest {
                books: None,
                position_ranges: Some(vec![(100, 199)]),
                ..own
            };
            assert_eq!(
                found(&index, &texts, &by_place, &at),
                expected,
                "{at}: by places"
            );
        }
    }
}

/// The regex itself, read on the book's lines.
#[test]
fn a_regex_word_in_one_book_is_the_regex_on_its_lines() {
    let dir = tempfile::tempdir().unwrap();
    let options = IndexOptions {
        positions: true,
        keep_marks: false,
    };
    let (index, texts) = library(dir.path(), options, 6000, 2);
    let request = in_one_book(&SearchRequest {
        groups: vec![regex("[א-י]{2}[א-ת]{3}")],
        ..Default::default()
    });
    let matches = |i: &usize| {
        let word: Vec<char> = own_word(*i).chars().collect();
        // (a line of the kind 4 has no such word, one of the kind 5 has a longer one)
        *i % 6 < 4 && word[..2].iter().all(|c| ('א'..='י').contains(c))
    };
    let expected: Vec<u64> = (100..200).filter(matches).map(|i| i as u64).collect();
    assert!(!expected.is_empty());
    let hits = found(&index, &texts, &request, "the regex");
    assert_eq!(hits.into_keys().collect::<Vec<_>>(), expected);
}

/// The work follows the book: in a large library the texts of the book's lines decide, and no more
/// lines than those are looked at; a small library's dictionary is walked. More books keep the cap.
#[test]
fn a_regex_word_in_one_book_costs_what_the_book_does() {
    let request = SearchRequest {
        groups: vec![regex("[א-ת]{5}")],
        ..Default::default()
    };
    for (lines, in_texts) in [(200, false), (6000, true)] {
        let dir = tempfile::tempdir().unwrap();
        let options = IndexOptions {
            positions: true,
            keep_marks: false,
        };
        let (index, _) = library(dir.path(), options, lines, 1);
        let before = index.docs_visited();
        let mut result = index
            .search_streaming(&in_one_book(&request), None)
            .unwrap();
        result.pull(usize::MAX, None).unwrap();
        assert_eq!(result.session.count_needs_text(), in_texts, "{lines} lines");
        assert!(
            index.docs_visited() - before <= BOOK as u64,
            "{lines} lines"
        );

        let ranked = SearchRequest {
            order: ResultsOrder::Relevance,
            ..in_one_book(&request)
        };
        let ranked = index.search_streaming(&ranked, None).unwrap();
        let has_notice = ranked
            .notices()
            .iter()
            .any(|n| n == NOTICE_BOOK_REGEX_CATALOG);
        assert_eq!(has_notice, in_texts, "{lines} lines");

        let wider = SearchRequest {
            books: Some(vec![1, 2]),
            decline_over_cap: false,
            ..in_one_book(&request)
        };
        let mut wider = index.search_streaming(&wider, None).unwrap();
        wider.pull(usize::MAX, None).unwrap();
        assert!(wider.truncated(), "{lines} lines");
    }
}
