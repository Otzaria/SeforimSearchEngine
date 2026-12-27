//! The tests of `seforim_engine::search::_book_regex`: a regex word in one book finds what the
//! regex finds in the book's lines, whichever way its words are found, and at the book's cost.

use std::collections::BTreeMap;

use seforim_engine::{
    find_in_texts_request, BookRegex, CancelToken, Error, ExcludeSpec, GroupSpec, Highlighter,
    HybridSearchRequest, IndexOptions, LineDoc, LineIndex, MatchMode, ProximitySpec, ResultsOrder,
    SearchOptions, SearchRequest,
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
                // sections of four lines
                scope_key: Some(i as u64 / 4),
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
        terms: None,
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
        (
            "in one section",
            SearchRequest {
                same_section: true,
                ..of(vec![plain("שלום"), five()])
            },
        ),
        (
            "without a section",
            SearchRequest {
                exclude: Some(ExcludeSpec {
                    groups: vec![regex("של[א-ת]*")],
                    same_section: true,
                    ..Default::default()
                }),
                ..of(vec![five()])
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

/// The lines the step asks for, `max` at a time, with their texts given.
fn read_book(book: &mut BookRegex, texts: &[String], max: usize) -> Vec<u64> {
    let mut asked = Vec::new();
    loop {
        let ids = book.wanted(max).unwrap();
        assert!(ids.len() <= max);
        if ids.is_empty() {
            return asked;
        }
        let lines: Vec<_> = ids
            .iter()
            .map(|&id| (id, Some(texts[id as usize].as_str())))
            .collect();
        book.add_texts(&lines).unwrap();
        asked.extend(ids);
    }
}

/// `request` with its regexes' words found first, and whether the dictionary gave them.
fn with_terms(
    index: &LineIndex,
    texts: &[String],
    request: &SearchRequest,
) -> (SearchRequest, bool) {
    let mut book = index.book_regex(request, None).unwrap().unwrap();
    let asked = read_book(&mut book, texts, 7);
    assert_eq!(asked.is_empty(), book.is_walked());
    (book.request(request).unwrap(), book.is_walked())
}

fn regex_only(pattern: &str) -> SearchRequest {
    in_one_book(&SearchRequest {
        groups: vec![regex(pattern)],
        ..Default::default()
    })
}

const POSITIONS: IndexOptions = IndexOptions {
    positions: true,
    keep_marks: false,
};

/// The same hits, marks and counts as the search with no cap over every book: with the words found
/// first, from the dictionary (a library small enough for the book) or from the book's texts, and
/// with none given (the search walks the dictionary).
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
        let mut from_texts = 0;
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
                ..own.clone()
            };
            // a part that begins and ends inside sections, and that a match over two lines leaves
            let part = SearchRequest {
                position_ranges: Some(vec![(110, 133), (150, 163)]),
                ..own.clone()
            };
            let in_part = found(&index, &texts, &part, &at);
            for (request, expected) in [(own, &expected), (by_place, &expected), (part, &in_part)] {
                let (request, is_walked) = with_terms(&index, &texts, &request);
                from_texts += usize::from(!is_walked && request.position_ranges.is_none());
                assert_eq!(&found(&index, &texts, &request, &at), expected, "{at}");
            }
        }
        assert_eq!(from_texts > 0, lines > 200, "lines {lines}");
    }
}

/// The regex itself, read on the book's lines.
#[test]
fn a_regex_word_in_one_book_is_the_regex_on_its_lines() {
    let dir = tempfile::tempdir().unwrap();
    let (index, texts) = library(dir.path(), POSITIONS, 6000, 2);
    let request = regex_only("[א-י]{2}[א-ת]{3}");
    let matches = |i: &usize| {
        let word: Vec<char> = own_word(*i).chars().collect();
        // (a line of the kind 4 has no such word, one of the kind 5 has a longer one)
        *i % 6 < 4 && word[..2].iter().all(|c| ('א'..='י').contains(c))
    };
    let expected: Vec<u64> = (100..200).filter(matches).map(|i| i as u64).collect();
    assert!(!expected.is_empty());
    let (request, _) = with_terms(&index, &texts, &request);
    let hits = found(&index, &texts, &request, "the regex");
    assert_eq!(hits.into_keys().collect::<Vec<_>>(), expected);
}

/// The work follows the book: a small library's dictionary gives the words and no text is wanted;
/// in larger ones the texts of the book's lines are, the same number however large the library,
/// and only of those with the request's plain words. More books keep the cap.
#[test]
fn a_regex_word_in_one_book_costs_what_the_book_does() {
    for (lines, is_walked) in [(200, true), (6000, false), (12000, false)] {
        let dir = tempfile::tempdir().unwrap();
        let (index, texts) = library(dir.path(), POSITIONS, lines, 1);
        let request = regex_only("[א-ת]{5}");
        let mut book = index.book_regex(&request, None).unwrap().unwrap();
        assert_eq!(book.is_walked(), is_walked, "{lines} lines");
        let asked = read_book(&mut book, &texts, 30);
        let of_book: Vec<u64> = if is_walked {
            Vec::new()
        } else {
            (100..200).collect()
        };
        assert_eq!(asked, of_book, "{lines} lines");

        let before = index.docs_visited();
        let mut result = index
            .search_streaming(&book.request(&request).unwrap(), None)
            .unwrap();
        result.pull(usize::MAX, None).unwrap();
        assert!(!result.session.count_needs_text(), "{lines} lines");
        assert!(
            index.docs_visited() - before <= BOOK as u64,
            "{lines} lines"
        );

        let with_word = SearchRequest {
            groups: vec![plain("שלום"), regex("[א-ת]{5}")],
            ..request.clone()
        };
        let mut book = index.book_regex(&with_word, None).unwrap().unwrap();
        let asked = read_book(&mut book, &texts, 30);
        let greetings = of_book.iter().copied().filter(|i| i % 6 == 2);
        assert_eq!(asked, greetings.collect::<Vec<_>>(), "{lines} lines");

        let wider = SearchRequest {
            books: Some(vec![1, 2]),
            decline_over_cap: false,
            ..request
        };
        assert!(index.book_regex(&wider, None).unwrap().is_none());
        let mut wider = index.search_streaming(&wider, None).unwrap();
        wider.pull(usize::MAX, None).unwrap();
        assert!(wider.truncated(), "{lines} lines");
    }
}

/// A regex word that is one text is a plain word: only its lines' texts are asked for, whichever
/// word comes first; and a walk that ends without its words took few steps, however large the
/// library is.
#[test]
fn a_regex_word_of_one_text_names_the_lines() {
    for lines in [6000, 12000] {
        let dir = tempfile::tempdir().unwrap();
        let (index, texts) = library(dir.path(), POSITIONS, lines, 1);
        for groups in [
            vec![regex("[א-ת]{5}"), regex("שלום")],
            vec![regex("שלום"), regex("[א-ת]{5}")],
        ] {
            let request = in_one_book(&SearchRequest {
                groups,
                ..Default::default()
            });
            let mut book = index.book_regex(&request, None).unwrap().unwrap();
            assert!(!book.is_walked(), "{lines} lines");
            assert!(book.steps() <= 8192, "{lines} lines: {}", book.steps());
            let asked = read_book(&mut book, &texts, 30);
            let greetings: Vec<u64> = (100..200).filter(|i| i % 6 == 2).collect();
            assert_eq!(asked, greetings, "{lines} lines");
            // the words are taken for those of the request, and find what the regexes find
            let given = book.request(&request).unwrap();
            assert!(index.book_regex(&given, None).unwrap().is_none());
            assert_eq!(ids(&index, &given), greetings, "{lines} lines");
            assert_eq!(ids(&index, &request), greetings, "{lines} lines");
        }
    }
}

/// The relevance order of the hits is the uncapped search's, and so are the combined search's
/// lines: the words are known before the search.
#[test]
fn a_regex_word_in_one_book_is_ranked_and_combined() {
    let dir = tempfile::tempdir().unwrap();
    let (index, texts) = library(dir.path(), POSITIONS, 6000, 2);
    let ranked = SearchRequest {
        order: ResultsOrder::Relevance,
        ..regex_only("[א-ת]{5}")
    };
    let (own, is_walked) = with_terms(&index, &texts, &ranked);
    assert!(!is_walked);
    let order = |request: &SearchRequest| -> Vec<u64> {
        let result = index.search(request).unwrap();
        assert!(!result.truncated() && result.notices().is_empty());
        result.hits.iter().map(|hit| hit.line_id).collect()
    };
    let everywhere = SearchRequest {
        books: None,
        max_expanded_terms: 0,
        ..ranked.clone()
    };
    let mut expected = order(&everywhere);
    expected.retain(|id| (100..200).contains(id));
    assert!(!expected.is_empty());
    assert_eq!(order(&own), expected);
    assert_eq!(order(&ranked), expected);

    let lines = |request: &SearchRequest| -> Vec<u64> {
        let hybrid: HybridSearchRequest = serde_json::from_value(serde_json::json!({
            "full_text_request": request,
            "semantic": {"query": "אמר", "k": 200},
        }))
        .unwrap();
        let found = index.hybrid_search(&hybrid, None, None).unwrap();
        let mut ids: Vec<u64> = found.hits.iter().map(|hit| hit.line_id.unwrap()).collect();
        ids.sort_unstable();
        ids
    };
    let near = in_one_book(&SearchRequest {
        groups: vec![plain("רבי"), regex("[א-ת]{5}")],
        proximity: Some(ProximitySpec::Ordered { gaps: vec![0] }),
        ..Default::default()
    });
    for request in [regex_only("[א-ת]{5}"), near] {
        let (own, _) = with_terms(&index, &texts, &request);
        let expected: Vec<u64> = found(&index, &texts, &own, "combined")
            .into_keys()
            .collect();
        assert_eq!(lines(&own), expected);
        assert_eq!(lines(&request), expected);
    }
}

/// The words are of one state of the index: after a change the search finds the new ones too.
#[test]
fn a_changed_index_is_searched_for_its_new_words() {
    let dir = tempfile::tempdir().unwrap();
    let (index, mut texts) = library(dir.path(), POSITIONS, 6000, 1);
    let request = regex_only("[א-ת]{5}");
    let (own, is_walked) = with_terms(&index, &texts, &request);
    assert!(!is_walked);
    let mut writer = index.writer(50_000_000, 1).unwrap();
    let new = texts.len() as u64;
    texts.push("תתתתת".into());
    writer
        .add(&LineDoc {
            line_id: new,
            position: new,
            book_id: 2,
            text: texts[new as usize].clone(),
            scope_key: None,
            no_cross: false,
            extra: Vec::new(),
        })
        .unwrap();
    writer.commit(None).unwrap();
    index.reload().unwrap();
    let after = found(&index, &texts, &own, "after a change");
    assert!(after.contains_key(&new));
    assert_eq!(after, found(&index, &texts, &request, "after a change"));
    // the step again: the old words are not taken for known
    let (again, _) = with_terms(&index, &texts, &own);
    assert_eq!(found(&index, &texts, &again, "found again"), after);
    // terms with no state named are searched as given
    let as_given = SearchRequest {
        regex_terms_stamp: None,
        ..own
    };
    let given = found(&index, &texts, &as_given, "as given");
    assert!(!given.contains_key(&new) && !given.is_empty());
}

/// No request before every wanted text is in; a line that is gone counts as given; a cancelled
/// token ends every call.
#[test]
fn the_texts_are_all_needed() {
    let dir = tempfile::tempdir().unwrap();
    let (index, texts) = library(dir.path(), POSITIONS, 6000, 1);
    let request = regex_only("[א-ת]{5}");
    let mut book = index.book_regex(&request, None).unwrap().unwrap();
    assert!(book.request(&request).is_err(), "nothing was asked for");
    let first = book.wanted(60).unwrap();
    let rest = book.wanted(60).unwrap();
    assert_eq!((first.len(), rest.len()), (60, 40));
    assert!(book.wanted(60).unwrap().is_empty());
    let given = |ids: &[u64]| -> Vec<(u64, Option<String>)> {
        ids.iter()
            .map(|&id| (id, Some(texts[id as usize].clone())))
            .collect()
    };
    let mut give = |lines: Vec<(u64, Option<String>)>| {
        let lines: Vec<_> = lines
            .iter()
            .map(|(id, text)| (*id, text.as_deref()))
            .collect();
        book.add_texts(&lines).unwrap();
        book.request(&request).is_ok()
    };
    assert!(!give(given(&rest)));
    assert!(!give(given(&first[1..])));
    assert!(give(vec![(first[0], None)]));

    let token = CancelToken::new();
    let mut book = index
        .book_regex(&request, Some(token.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(book.wanted(10).unwrap().len(), 10);
    token.cancel();
    // (never an empty list, which would say that these were all)
    for _ in 0..2 {
        assert!(matches!(book.wanted(10), Err(Error::Cancelled)));
    }
    assert!(book.request(&request).is_err());
    assert!(matches!(
        book.add_texts(&[(100, Some("אמר"))]),
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        index.book_regex(&request, Some(token)),
        Err(Error::Cancelled)
    ));
}

/// The ids `request` finds, nothing cut.
fn ids(index: &LineIndex, request: &SearchRequest) -> Vec<u64> {
    let result = index.search(request).unwrap();
    assert!(!result.truncated() && !result.declined());
    result.hits.iter().map(|hit| hit.line_id).collect()
}

/// `request` in books 2 and 5 given as one (a book and its notes book).
fn in_a_pair(request: &SearchRequest) -> SearchRequest {
    SearchRequest {
        books: Some(vec![2, 5]),
        one_book: true,
        ..in_one_book(request)
    }
}

/// What the search with no cap over every book finds in books 2 and 5.
fn of_the_pair(index: &LineIndex, request: &SearchRequest) -> Vec<u64> {
    let everywhere = SearchRequest {
        books: None,
        one_book: false,
        max_expanded_terms: 0,
        ..request.clone()
    };
    let mut found = ids(index, &everywhere);
    found.retain(|id| (100..200).contains(id) || (400..500).contains(id));
    assert!(!found.is_empty());
    found
}

/// A book and its notes book given as one: never capped, its lines' texts asked for in one go, the
/// same number however large the library; and still whole when the index changes between the steps.
#[test]
fn a_book_with_its_notes_book_is_one_book() {
    let pair: Vec<u64> = (100..200).chain(400..500).collect();
    for lines in [18_000, 36_000] {
        let dir = tempfile::tempdir().unwrap();
        let (index, texts) = library(dir.path(), POSITIONS, lines, 1);
        let request = in_a_pair(&regex_only("[א-ת]{5}"));
        let expected = of_the_pair(&index, &request);
        let mut book = index.book_regex(&request, None).unwrap().unwrap();
        assert_eq!(read_book(&mut book, &texts, 64), pair, "{lines} lines");
        let own = book.request(&request).unwrap();
        let before = index.docs_visited();
        assert_eq!(ids(&index, &own), expected, "{lines} lines");
        assert!(index.docs_visited() - before <= 200, "{lines} lines");
        assert_eq!(ids(&index, &request), expected, "{lines} lines");

        let mut writer = index.writer(50_000_000, 1).unwrap();
        writer
            .add(&LineDoc {
                line_id: lines as u64,
                position: lines as u64,
                book_id: 5,
                text: "תתתתת".into(),
                scope_key: None,
                no_cross: false,
                extra: Vec::new(),
            })
            .unwrap();
        writer.commit(None).unwrap();
        index.reload().unwrap();
        let after: Vec<u64> = expected.into_iter().chain([lines as u64]).collect();
        assert_eq!(ids(&index, &own), after, "{lines} lines");
    }
}

/// The scope given as one book may be line ranges, with or without a book filter.
#[test]
fn line_ranges_of_a_pair_are_one_book() {
    let dir = tempfile::tempdir().unwrap();
    let (index, texts) = library(dir.path(), POSITIONS, 18_000, 2);
    let five = "[א-ת]{5}";
    let pair = SearchOptions {
        terms: serde_json::from_value(serde_json::json!([{"text": five, "regex": five}])).unwrap(),
        line_ranges: Some(vec![(2, 10, 59), (5, 0, 49)]),
        one_book: true,
        max_expanded_terms: 3,
        decline_over_cap: true,
        ..Default::default()
    };
    let of_ranges: Vec<u64> = (110..160).chain(400..450).collect();
    let mut expected = of_the_pair(&index, &regex_only(five));
    expected.retain(|id| of_ranges.contains(id));
    for books in [None, Some(vec![1, 2, 5, 7])] {
        let options = SearchOptions {
            books,
            ..pair.clone()
        };
        let mut book = index.book_regex_options(&options, None).unwrap().unwrap();
        let mut asked = read_book(&mut book, &texts, 64);
        asked.sort_unstable();
        assert_eq!(asked, of_ranges);
        for options in [&book.options(&options).unwrap(), &options] {
            let result = index.search_options(options).unwrap();
            assert!(!result.truncated() && !result.declined());
            let found: Vec<u64> = result.hits.iter().map(|hit| hit.line_id).collect();
            assert_eq!(found, expected);
        }
    }
}

/// Terms found for one scope, or for the lines of one plain word, are not taken for another's.
#[test]
fn the_words_of_another_scope_are_not_used() {
    let dir = tempfile::tempdir().unwrap();
    let (index, texts) = library(dir.path(), POSITIONS, 6000, 1);
    let request = in_one_book(&SearchRequest {
        groups: vec![plain("שלום"), regex("[א-ת]{5}")],
        ..Default::default()
    });
    let (own, is_walked) = with_terms(&index, &texts, &request);
    assert!(!is_walked);
    let change = |change: &dyn Fn(&mut SearchRequest)| {
        let (mut given, mut plainly) = (own.clone(), request.clone());
        change(&mut given);
        change(&mut plainly);
        let found = ids(&index, &given);
        assert!(!found.is_empty());
        assert_eq!(found, ids(&index, &plainly));
    };
    change(&|request| request.books = Some(vec![3]));
    change(&|request| request.position_ranges = Some(vec![(150, 170)]));
    change(&|request| {
        request.books = None;
        request.position_ranges = Some(vec![(300, 399)]);
    });
    change(&|request| {
        request.books = Some(vec![2, 5]);
        request.one_book = true;
    });
    change(&|request| request.groups[0] = plain("רבי"));
}

/// The form the hosts send: the words of a regex wherever one stands, through the wire and back;
/// nothing to do with no regex, or with a line regex.
#[test]
fn the_options_form_carries_the_words() {
    let dir = tempfile::tempdir().unwrap();
    let (index, texts) = library(dir.path(), POSITIONS, 6000, 1);
    let options = |terms: serde_json::Value| -> SearchOptions {
        let json = serde_json::json!({"terms": terms, "books": [2], "max_expanded_terms": 3});
        serde_json::from_value(json).unwrap()
    };
    let five = "[א-ת]{5}";
    for terms in [
        serde_json::json!([{"text": five, "regex": five}, {"text": "רבי"}]),
        serde_json::json!([{"text": "שלום", "alternatives": [{"text": five, "regex": five}]}]),
        serde_json::json!([{"text": "אמר"}, {"text": five, "regex": five, "exclude": true}]),
    ] {
        let options = options(terms);
        let mut book = index.book_regex_options(&options, None).unwrap().unwrap();
        assert!(!read_book(&mut book, &texts, 1000).is_empty());
        let own = book.options(&options).unwrap();
        let wire = serde_json::to_string(&own).unwrap();
        assert!(wire.contains("regex_terms\"") && wire.contains("regex_terms_stamp"));
        let own: SearchOptions = serde_json::from_str(&wire).unwrap();
        // (nothing is left to find out)
        assert!(index.book_regex_options(&own, None).unwrap().is_none());
        let ids = |options: &SearchOptions| -> Vec<u64> {
            let result = index.search_options(options).unwrap();
            assert!(!result.truncated());
            result.hits.iter().map(|hit| hit.line_id).collect()
        };
        assert!(!ids(&own).is_empty());
        assert_eq!(ids(&own), ids(&options));
    }
    let without = options(serde_json::json!([{"text": "רבי"}]));
    assert!(index.book_regex_options(&without, None).unwrap().is_none());
    let line_regex = SearchOptions {
        line_regex: Some("/^רבי[ ,]/".into()),
        books: Some(vec![2]),
        ..Default::default()
    };
    assert!(index
        .book_regex_options(&line_regex, None)
        .unwrap()
        .is_none());
}

/// On texts of their own the words are the texts', whatever a book's search was given.
#[test]
fn a_find_in_texts_does_not_take_the_words_of_a_book() {
    let dir = tempfile::tempdir().unwrap();
    let (index, texts) = library(dir.path(), POSITIONS, 6000, 1);
    let request = regex_only("[א-ת]{5}");
    let (own, _) = with_terms(&index, &texts, &request);
    let other = ["תתתתת", "אמר"];
    let found = find_in_texts_request(&own, &other, None).unwrap();
    assert_eq!(found.matches.len(), 1);
    assert_eq!(
        found,
        find_in_texts_request(&request, &other, None).unwrap()
    );
}
