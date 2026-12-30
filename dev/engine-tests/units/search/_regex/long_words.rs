//! Open regexes of many letters, whose terms are found by their number of letters through the FM
//! sidecar: the hits, the words kept and the cut are those of the walk, and of every line checked.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicUsize, Ordering};

use seforim_engine::index::fm_index::expansion::expand_by_letters;
use seforim_engine::search::_regex::line::LineView;
use seforim_engine::search::_regex::{parse_line, HebrewRegexQuery, Letters};
use seforim_engine::*;

const LETTERS: [char; 22] = [
    'א', 'ב', 'ג', 'ד', 'ה', 'ו', 'ז', 'ח', 'ט', 'י', 'כ', 'ל', 'מ', 'נ', 'ס', 'ע', 'פ', 'צ', 'ק',
    'ר', 'ש', 'ת',
];

/// Word `i`: 5 to 17 letters, some with a quote before the last, some with nikud.
fn word(i: usize) -> String {
    let letters = 5 + i % 13;
    let mut word = String::new();
    let mut n = i.wrapping_mul(2_654_435_761) >> 3;
    for k in 0..letters {
        if k == letters - 1 && i % 5 == 0 {
            word.push('"');
        }
        word.push(LETTERS[n % 22]);
        n = n / 22 + i * (k + 1);
        if k == 1 && i % 7 == 0 {
            word.push('\u{05B8}');
        }
    }
    word
}

fn index_of(dir: &std::path::Path, keep_marks: bool, texts: &[String]) -> LineIndex {
    let index = LineIndex::create_sample(
        dir,
        IndexOptions {
            positions: true,
            keep_marks,
        },
    )
    .unwrap();
    let mut w = index.writer(50_000_000, 1).unwrap();
    for (i, text) in texts.iter().enumerate() {
        w.add(&LineDoc {
            line_id: i as u64,
            position: i as u64,
            book_id: 1 + (i / 300) as u64,
            text: text.clone(),
            scope_key: None,
            no_cross: false,
            extra: Vec::new(),
        })
        .unwrap();
    }
    w.commit(None).unwrap();
    w.merge_all().unwrap();
    assert!(index.build_fm_sidecar().unwrap());
    index
}

/// Some words are in several lines, so a cut inside a length is decided by the lines too.
fn texts() -> Vec<String> {
    (0..2600)
        .map(|i| format!("{} אמר {} רבי", word(i), word(i % 97 * 14)))
        .collect()
}

fn on_path<T>(index: &LineIndex, fm_sidecar: bool, search: impl FnOnce() -> T) -> T {
    index.set_search_paths(SearchPaths {
        fm_sidecar,
        ..Default::default()
    });
    search()
}

/// Catches a term lost or added by the lookup by length (a quoted or vocalized one, one at an end of
/// the range), another choice under the cap, a wrong `truncated`, and a scope not looked at.
#[test]
fn regex_words_of_many_letters_equal_every_word_checked_and_the_walk() {
    let texts = texts();
    let patterns = [
        "[א-ת]{15,}",
        "[א-ת]{9}",
        "[א-ת]{8,10}",
        "[א-ת]{8,}ש",
        "(?:[א-ת]{12}|[א-ת]{16,})",
        "[א-ת]{7}[\"א-ת]{3,}",
        "[אבגדהו][א-ת]{9,}",
        "ש[א-ת]{9,}",
        "\\w{14,}",
        ".{12,}",
    ];
    for keep_marks in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let index = index_of(dir.path(), keep_marks, &texts);
        for pattern in patterns {
            let automaton = HebrewRegexQuery::new(index.fields().text, pattern)
                .unwrap()
                .automaton();
            let accepts = |word: &str| {
                let bare: String = word.chars().filter(|&c| c != '\u{05B8}').collect();
                let end = bare.bytes().fold(automaton.start(), |state, byte| {
                    automaton.accept(&state, byte)
                });
                automaton.is_match(&end)
            };
            let every: Vec<u64> = (0u64..)
                .zip(&texts)
                .filter(|(_, text)| text.split(' ').any(accepts))
                .map(|(i, _)| i)
                .collect();
            for (books, cap_in_scope) in [
                (None, false),
                (Some(vec![2, 5]), true),
                (Some(vec![2, 5]), false),
            ] {
                for cap in [0, 1, 40, 300, 5000] {
                    let request = SearchRequest {
                        groups: vec![GroupSpec::Regex {
                            pattern: pattern.into(),
                            compiled: None,
                            terms: None,
                        }],
                        max_expanded_terms: cap,
                        books: books.clone(),
                        cap_in_scope,
                        ..Default::default()
                    };
                    let found = |fm_sidecar| {
                        on_path(&index, fm_sidecar, || {
                            let found = index.search(&request).unwrap();
                            (
                                found.hits.iter().map(|hit| hit.line_id).collect::<Vec<_>>(),
                                found.truncated(),
                            )
                        })
                    };
                    let (by_length, walked) = (found(true), found(false));
                    let what = format!("{pattern}, marks {keep_marks}, books {books:?}, in scope {cap_in_scope}, cap {cap}");
                    assert_eq!(by_length, walked, "{what}");
                    let (hits, truncated) = by_length;
                    if !truncated {
                        let in_books = |i: &u64| {
                            books
                                .as_ref()
                                .is_none_or(|books| books.contains(&(1 + i / 300)))
                        };
                        assert_eq!(
                            hits,
                            every.iter().copied().filter(in_books).collect::<Vec<_>>(),
                            "{what}"
                        );
                    }
                }
            }
        }
    }
}

/// The same of a line pattern's open words: every line the pattern matches is a candidate, and the
/// candidates and the cut are the walk's. (Catches the bound of a word the pattern leaves open at an
/// end taken for the whole word's.)
#[test]
fn line_patterns_of_many_letters_equal_every_line_checked_and_the_walk() {
    let texts = texts();
    let patterns = [
        "/^[א-ת]{15,} אמר/",
        "/[א-ת]{9} רבי$/",
        "/[א-ת]{8,10}[ ,]אמר/",
        "/אמר [א-ת]{8,}[ ,]רבי/",
        "/[א-ת]{12}[ ,][א-ת]+/",
    ];
    for keep_marks in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let index = index_of(dir.path(), keep_marks, &texts);
        let mut view = LineView::default();
        for pattern in patterns {
            let plan = parse_line(pattern).unwrap();
            let matching: BTreeSet<u64> = (0u64..)
                .zip(&texts)
                .filter(|(_, text)| {
                    view.fill(text, false);
                    plan.is_match(&view.text)
                })
                .map(|(i, _)| i)
                .collect();
            assert!(!matching.is_empty(), "{pattern}");
            for cap in [3, 60, 5000] {
                let options = SearchOptions {
                    line_regex: Some(pattern.into()),
                    max_expanded_terms: cap,
                    ..Default::default()
                };
                let found = |fm_sidecar| {
                    on_path(&index, fm_sidecar, || {
                        let found = index.search_options(&options).unwrap();
                        (
                            found
                                .hits
                                .iter()
                                .map(|hit| hit.line_id)
                                .collect::<BTreeSet<_>>(),
                            found.truncated(),
                        )
                    })
                };
                let (by_length, walked) = (found(true), found(false));
                assert_eq!(
                    by_length, walked,
                    "{pattern}, marks {keep_marks}, cap {cap}"
                );
                let (hits, truncated) = by_length;
                assert!(
                    truncated || matching.is_subset(&hits),
                    "{pattern}, marks {keep_marks}, cap {cap}"
                );
            }
        }
    }
}

/// Only terms of as many letters are read, and under a cap only up to the length where it is passed,
/// over one index and two. (Catches reading the terms too short, or every longer one.)
#[test]
fn only_terms_of_as_many_letters_are_read() {
    let texts = texts();
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let indexes = [
        index_of(dirs[0].path(), false, &texts[..1600]),
        index_of(dirs[1].path(), false, &texts[1200..]),
    ];
    let fms: Vec<_> = indexes
        .iter()
        .map(|index| index.fm_sidecar().unwrap())
        .collect();
    let inverted: Vec<_> = indexes
        .iter()
        .map(|index| {
            index.searcher().segment_readers()[0]
                .inverted_index(index.fields().text)
                .unwrap()
        })
        .collect();
    let all: Vec<_> = fms
        .iter()
        .zip(&inverted)
        .map(|(fm, inverted)| (&**fm, &**inverted))
        .collect();
    let of_letters =
        |parts: &[(&FmIndex, &tantivy::InvertedIndexReader)], from: usize, to: usize| -> usize {
            let mut terms = 0;
            for (_, inverted) in parts {
                let mut stream = inverted.terms().stream().unwrap();
                while stream.advance() {
                    let term = std::str::from_utf8(stream.key()).unwrap();
                    terms += usize::from(
                        (from..=to).contains(&term.chars().filter(|&c| c != '"').count()),
                    );
                }
            }
            terms
        };
    for parts in [&all[..1], &all[..]] {
        for (letters, cap, last) in [
            (
                Letters {
                    fewest: 15,
                    most: None,
                },
                usize::MAX,
                17,
            ),
            (
                Letters {
                    fewest: 9,
                    most: Some(9),
                },
                usize::MAX,
                9,
            ),
            // more than ten terms of eight letters: the longer ones are not read
            (
                Letters {
                    fewest: 8,
                    most: None,
                },
                10,
                8,
            ),
        ] {
            let read = AtomicUsize::new(0);
            let accepts = |_: &[u8]| {
                read.fetch_add(1, Ordering::Relaxed);
                true
            };
            let (terms, truncated) =
                expand_by_letters(parts, &accepts, letters, cap, false, None, None).unwrap();
            assert_eq!(truncated, cap == 10);
            assert!(!terms.is_empty());
            assert_eq!(
                read.into_inner(),
                of_letters(parts, letters.fewest, last),
                "{letters:?}, {} parts",
                parts.len()
            );
        }
    }
}

/// Catches a bound that leaves a term out: what can match a quote or a mark is no letter for sure,
/// and an end left open has no most.
#[test]
fn letters_of_a_pattern() {
    let of = |pattern: &str| {
        let letters = RegexWord::compile(pattern).unwrap().letters();
        (letters.fewest, letters.most)
    };
    assert_eq!(of("[א-ת]{15,}"), (15, None));
    assert_eq!(of("ש[א-ת]{2,4}ם?"), (3, Some(6)));
    assert_eq!(of("(?:אב|[א-ת]{5})"), (2, Some(5)));
    assert_eq!(of("רמב\"ם"), (4, Some(4)));
    assert_eq!(of(".{15,}"), (0, None));
    assert_eq!(of("[\"א-ת]{3}"), (0, Some(3)));
    assert_eq!(of("(?:א|ב+)"), (1, None));
}
