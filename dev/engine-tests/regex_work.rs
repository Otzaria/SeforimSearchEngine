//! What a regex search reads, counted (terms walked, postings read), on two libraries of which one
//! has four times the lines: the work follows what the search can find, not the library. In a
//! program of its own, one test: the counts are the process's.

use std::collections::BTreeMap;

use seforim_engine::search::_line_shape::{SegmentInfos, ShapeQuery, Terms};
use seforim_engine::search::_regex::parse_line;
use seforim_engine::*;
use tantivy::query::{EnableScoring, MatchedTermsSink, Query, Scorer, TermLists};
use tantivy::TERMINATED;

/// The words of an open pattern (`[א-י]..`): so many, one of them in most lines.
const FORMS: usize = 80;
const PER_LINE: usize = 10;
/// The first book's lines.
const BOOK: usize = 400;

fn letter(n: usize) -> char {
    const LETTERS: [char; 10] = ['א', 'ב', 'ג', 'ד', 'ה', 'ו', 'ז', 'ח', 'ט', 'י'];
    LETTERS[n % 10]
}

fn form(n: usize) -> String {
    [letter(n), letter(n / 10), 'ש'].iter().collect()
}

/// The words that begin with רבי: ten one letter longer, one before a quote, and every other line
/// has one of its own.
fn beginning(i: usize) -> String {
    match i % 20 {
        n @ 0..=9 => format!("רבי{}", letter(n)),
        10 => "רבי\"תת".to_string(),
        _ => {
            let own: String = (0..5).map(|k| letter(i / 10usize.pow(k))).collect();
            format!("רבי{own}")
        }
    }
}

fn text(i: usize, lines: usize) -> String {
    let forms: Vec<String> = (0..PER_LINE)
        .map(|k| form((i * 7 + k * 11 + i / 80) % FORMS))
        .collect();
    let mut text = format!("{} תני {}", forms.join(" "), beginning(i));
    if i % 50 == 0 {
        text.push_str(" פרק ת");
    }
    if i < BOOK || i % 10 == 0 {
        text.push_str(&format!(" {} אמר", form(i % FORMS)));
    }
    // four lines, however many there are
    if i % (lines / 4) == lines / 8 {
        text.push_str(&format!(" רמב\"ם פרק {}", form(i % FORMS)));
    }
    text
}

fn library(dir: &std::path::Path, lines: usize) -> LineIndex {
    let options = IndexOptions {
        positions: true,
        keep_marks: false,
    };
    let index = LineIndex::create_sample(dir, options).unwrap();
    let mut writer = index.writer(100_000_000, 1).unwrap();
    for i in 0..lines {
        writer
            .add(&LineDoc {
                line_id: i as u64,
                position: i as u64,
                book_id: 1 + (i / BOOK) as u64,
                text: text(i, lines),
                scope_key: None,
                no_cross: false,
                extra: Vec::new(),
            })
            .unwrap();
    }
    writer.commit(None).unwrap();
    writer.merge_all().unwrap();
    index.reload().unwrap();
    index
}

/// The hits of `search`, and the terms its walks came to and the postings it read.
fn counted(search: impl FnOnce() -> SearchResult) -> (Vec<u64>, u64, u64) {
    let before = (MatchedTermsSink::terms_walked(), TermLists::postings_read());
    let result = search();
    let hits = result.hits.iter().map(|hit| hit.line_id).collect();
    drop(result);
    // (the search's thread adds what its cursors read when it lets them go)
    std::thread::sleep(std::time::Duration::from_millis(200));
    let walked = MatchedTermsSink::terms_walked() - before.0;
    (hits, walked, TermLists::postings_read() - before.1)
}

fn line_regex(index: &LineIndex, pattern: &str, cap: usize) -> (Vec<u64>, u64, u64) {
    let options = SearchOptions {
        line_regex: Some(pattern.into()),
        max_expanded_terms: cap,
        ..Default::default()
    };
    counted(|| index.search_options(&options).unwrap())
}

/// `/[א-ת]+ש אמר/` in the first book, its words found first.
fn in_the_first_book(index: &LineIndex) -> (Vec<u64>, u64, u64) {
    let request = SearchRequest {
        groups: vec![
            GroupSpec::Regex {
                pattern: "[א-ת]+ש".into(),
                compiled: None,
                terms: None,
            },
            GroupSpec::Word {
                word: "אמר".into(),
                options: Default::default(),
            },
        ],
        proximity: Some(ProximitySpec::Ordered { gaps: vec![0] }),
        books: Some(vec![1]),
        ..Default::default()
    };
    let mut book = index.book_regex(&request, None).unwrap().unwrap();
    loop {
        let wanted = book.wanted(1000).unwrap();
        if wanted.is_empty() {
            break;
        }
        // (a line's text does not depend on the library's size but for the four)
        let texts: Vec<(u64, String)> = wanted
            .iter()
            .map(|&id| (id, text(id as usize, usize::MAX)))
            .collect();
        let texts: Vec<(u64, Option<&str>)> = texts
            .iter()
            .map(|(id, text)| (*id, Some(text.as_str())))
            .collect();
        book.add_texts(&texts).unwrap();
    }
    let request = book.request(&request).unwrap();
    counted(|| index.search(&request).unwrap())
}

/// The positions query of `first` and then one of the forms, a word between them at most as
/// `pattern` says.
fn before_a_form(
    index: &LineIndex,
    pattern: &str,
    first: &str,
    cancel: &CancelToken,
) -> ShapeQuery {
    let [shape] = &parse_line(pattern).unwrap().shapes[..] else {
        panic!("{pattern}: one chain");
    };
    assert_eq!(shape.atoms.len(), 2, "{pattern}");
    let searcher = index.searcher();
    let terms_of = |terms: Vec<Vec<u8>>| -> Terms {
        let mut found: BTreeMap<Vec<u8>, SegmentInfos> = BTreeMap::new();
        for segment in searcher.segment_readers() {
            let inverted = segment.inverted_index(index.fields().text).unwrap();
            for term in &terms {
                if let Some(info) = inverted.terms().get(term).unwrap() {
                    let infos = found.entry(term.clone()).or_default();
                    infos.push((segment.segment_id(), info));
                }
            }
        }
        Terms::new(found)
    };
    let forms = (0..FORMS).map(|n| form(n).into_bytes()).collect();
    let terms = vec![terms_of(vec![first.as_bytes().to_vec()]), terms_of(forms)];
    ShapeQuery {
        field: index.fields().text,
        line_last: None,
        shape: shape.clone(),
        terms,
        scope: None,
        cancel: Some(cancel.clone()),
    }
}

/// The postings `read` reads of the first segment with a scorer of `query`.
fn postings_of(index: &LineIndex, query: &ShapeQuery, read: impl FnOnce(&mut dyn Scorer)) -> u64 {
    let searcher = index.searcher();
    let before = TermLists::postings_read();
    let scoring = EnableScoring::disabled_from_searcher(&searcher);
    let weight = query.weight(scoring).unwrap();
    let mut scorer = weight.scorer(searcher.segment_reader(0), 1.0).unwrap();
    read(scorer.as_mut());
    drop(scorer);
    TermLists::postings_read() - before
}

/// A cancel ends a broad line regex where it is, and never passes for the end of the hits.
fn a_cancel_ends_it(index: &LineIndex, lines: usize) {
    let to_the_end = |scorer: &mut dyn Scorer| while scorer.advance() != TERMINATED {};
    // no line has a form after אמר: the first hit is looked for to the segment's end
    let nothing = "/אמר[ ,]+[א-י][א-י]ש/";
    let running = CancelToken::new();
    let query = before_a_form(index, nothing, "אמר", &running);
    let whole = postings_of(index, &query, |scorer| assert_eq!(scorer.doc(), TERMINATED));
    let cancelled = CancelToken::new();
    cancelled.cancel();
    let query = before_a_form(index, nothing, "אמר", &cancelled);
    let ended = postings_of(index, &query, |scorer| assert_eq!(scorer.doc(), TERMINATED));
    println!("matches nothing: {whole} postings read, {ended} when cancelled");
    assert!(ended * 4 < whole, "{ended} of {whole}");

    // cancelled after the first hit
    let four = "/פרק[ ,]+[א-י][א-י]ש/";
    let query = before_a_form(index, four, "פרק", &running);
    let whole = postings_of(index, &query, to_the_end);
    let token = CancelToken::new();
    let query = before_a_form(index, four, "פרק", &token);
    let ended = postings_of(index, &query, |scorer| {
        assert_eq!(scorer.doc() as usize, lines / 8);
        token.cancel();
        assert_eq!(scorer.advance(), TERMINATED);
    });
    println!("four hits: {whole} postings read, {ended} when cancelled at the first");
    assert!(ended * 2 < whole, "{ended} of {whole}");

    // the whole search: every hit, or an error, whenever the cancel comes
    let options = SearchOptions {
        line_regex: Some("/רמב\"ם פרק [א-י]/".into()),
        ..Default::default()
    };
    for wait in 0..40 {
        let token = CancelToken::new();
        let canceller = token.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_micros(wait * 150));
            canceller.cancel();
        });
        let found = index
            .search_options_streaming(&options, Some(token))
            .and_then(|mut result| {
                while !result.is_complete() {
                    result.pull(1, None)?;
                }
                Ok(result.hits.len())
            });
        thread.join().unwrap();
        match found {
            Ok(hits) => assert_eq!(hits, 4, "cancelled after {wait}"),
            Err(error) => assert!(matches!(error, Error::Cancelled), "{error}"),
        }
    }
}

/// The groups of books of a generation order read on from the segment's first hit: each does not
/// look for it again.
fn groups_look_for_the_first_hit_once(index: &LineIndex, lines: usize) {
    let books = lines.div_ceil(BOOK) as u64;
    let search = |order: ResultsOrder| {
        let request = SearchRequest {
            line_regex: Some("/אמר[ ,]+[א-י][א-י]ש/".into()),
            order,
            book_generations: (1..=books).map(|book| (book, book as u32)).collect(),
            ..Default::default()
        };
        counted(|| index.search(&request).unwrap())
    };
    let (none, _, catalog) = search(ResultsOrder::Catalog);
    let (also_none, _, generations) = search(ResultsOrder::Generation);
    assert!(none.is_empty() && also_none.is_empty());
    println!("a group of books after the other: {generations} postings read, {catalog} in one");
    assert!(generations <= catalog * 11 / 10);
}

/// A cap that counts the words of two small books: the library's words that match are many, but
/// those of the books never fill the cap. The walk does not go on to every word's end with all their
/// beginnings: once these are many, the words are streamed once.
fn a_small_scope_ends_the_wide_walk() {
    // the words' beginnings of up to six letters, all there can be: from so many on (over 16,384)
    // the walk asks
    let most: u64 = (0..=6).map(|length| 6u64.pow(length)).sum();
    for words in [60_000, 180_000] {
        let dir = tempfile::tempdir().unwrap();
        let options = IndexOptions {
            positions: true,
            keep_marks: false,
        };
        let index = LineIndex::create_sample(dir.path(), options).unwrap();
        let mut writer = index.writer(100_000_000, 1).unwrap();
        let mut seed = 7u64;
        let mut next = |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        const LETTERS: [char; 6] = ['א', 'ב', 'ג', 'ד', 'ז', 'ח'];
        let mut want = Vec::new();
        for i in 0..words / 10 {
            let mut word = || -> String {
                (0..3 + next(10))
                    .map(|_| LETTERS[next(6) as usize])
                    .collect()
            };
            let line: Vec<String> = (0..10).map(|_| word()).collect();
            if i < 20 && line.iter().any(|word| word.ends_with('ח')) {
                want.push(i);
            }
            writer
                .add(&LineDoc {
                    line_id: i,
                    position: i,
                    book_id: 1 + i / 10,
                    text: line.join(" "),
                    scope_key: None,
                    no_cross: false,
                    extra: Vec::new(),
                })
                .unwrap();
        }
        writer.commit(None).unwrap();
        writer.merge_all().unwrap();
        index.reload().unwrap();
        let request = SearchRequest {
            groups: vec![GroupSpec::Regex {
                pattern: "[א-ת]+ח".into(),
                compiled: None,
                terms: None,
            }],
            books: Some(vec![1, 2]),
            cap_in_scope: true,
            max_expanded_terms: 2000,
            ..Default::default()
        };
        let before = MatchedTermsSink::nodes_walked();
        let (hits, _, _) = counted(|| index.search(&request).unwrap());
        let nodes = MatchedTermsSink::nodes_walked() - before;
        println!("two books' words of {words}: {nodes} beginnings of terms walked");
        assert_eq!(hits, want);
        assert!(nodes > 16_384 && nodes <= most, "{nodes} of {most}");
    }
}

/// An open regex of many letters goes over no beginning of a term where the index has a sidecar, as
/// a word and in a line pattern. (Catches the walk of the whole dictionary coming back, issue #106
/// item 26.)
fn words_of_many_letters_are_not_walked_to() {
    let dir = tempfile::tempdir().unwrap();
    let options = IndexOptions {
        positions: true,
        keep_marks: false,
    };
    let index = LineIndex::create_sample(dir.path(), options).unwrap();
    let mut writer = index.writer(100_000_000, 1).unwrap();
    for i in 0..3_000usize {
        let own: String = (0..4).map(|k| letter(i / 10usize.pow(k))).collect();
        let long = if i % 500 == 7 {
            format!(" {own}{own}{own}{own}")
        } else {
            String::new()
        };
        writer
            .add(&LineDoc {
                line_id: i as u64,
                position: i as u64,
                book_id: 1,
                text: format!("{own} {own}תשרק{long} אמר"),
                scope_key: None,
                no_cross: false,
                extra: Vec::new(),
            })
            .unwrap();
    }
    writer.commit(None).unwrap();
    writer.merge_all().unwrap();
    index.reload().unwrap();
    assert!(index.build_fm_sidecar().unwrap());
    let want: Vec<u64> = (0..6).map(|n| n * 500 + 7).collect();
    let word = SearchRequest {
        groups: vec![GroupSpec::Regex {
            pattern: "[א-ת]{15,}".into(),
            compiled: None,
            terms: None,
        }],
        max_expanded_terms: 2000,
        ..Default::default()
    };
    for fm_sidecar in [true, false] {
        index.set_search_paths(SearchPaths {
            fm_sidecar,
            ..Default::default()
        });
        let before = MatchedTermsSink::nodes_walked();
        assert_eq!(counted(|| index.search(&word).unwrap()).0, want);
        let as_word = MatchedTermsSink::nodes_walked() - before;
        assert_eq!(line_regex(&index, "/[א-ת]{15,} [א-ת]+$/", 2000).0, want);
        // (the line's last word is walked to)
        println!("15 letters or more, sidecar {fm_sidecar}: {as_word} beginnings of terms walked");
        assert_eq!(as_word == 0, fm_sidecar);
    }
}

/// A relevance order opens the segment's columns once: for the first places, where the base books
/// are read after a scan of all, for the page's lines, and for the complete order.
fn a_relevance_order_opens_the_columns_once(index: &LineIndex) {
    use seforim_engine::search::searcher::columns_opened;
    let word = |word: &str| GroupSpec::Word {
        word: word.into(),
        options: Default::default(),
    };
    let request = SearchRequest {
        groups: vec![word("תני"), word(&form(3))],
        proximity: Some(ProximitySpec::AnyOrder { distance: 30 }),
        order: ResultsOrder::Relevance,
        base_books: vec![20, 21, 22, 23, 24, 25],
        ..Default::default()
    };
    let before = columns_opened();
    let mut result = index.search_streaming(&request, None).unwrap();
    result.pull(50, None).unwrap();
    let first = columns_opened() - before;
    assert!(!result.is_complete(), "{} hits", result.hits.len());
    while !result.pull(usize::MAX, None).unwrap() {}
    let all = columns_opened() - before;
    println!("relevance: columns opened {first} times for the first page, {all} in all");
    assert_eq!((first, all), (1, 1));
}

#[test]
fn a_regex_reads_what_it_can_find() {
    let sizes = [8_000usize, 32_000];
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let libraries: Vec<LineIndex> = dirs
        .iter()
        .zip(sizes)
        .map(|(dir, lines)| library(dir.path(), lines))
        .collect();

    // An open word beside rare ones: its positions are read in the lines these leave alone, in each
    // of its lists at most the block of every such line. (The lists: the forms', and אמר.)
    for (index, lines) in libraries.iter().zip(sizes) {
        let (hits, _, read) = line_regex(index, "/רמב\"ם פרק [א-י]/", 2000);
        let four: Vec<u64> = (0..4)
            .map(|n| (lines / 8 + n * (lines / 4)) as u64)
            .collect();
        assert_eq!(hits, four, "{lines} lines");
        let rare = lines as u64 / 50;
        let lists = FORMS as u64 + 1;
        let most = 4 * lists * (128 + 1) + lists * 128 + 8 * (rare + 128);
        println!("open word, {lines} lines: {read} postings of {most}");
        assert!(read <= most, "{lines} lines: {read} postings read");
    }

    // A text at the start of a word under a cap: the walk stops at the cap, however many longer
    // words begin with it. The word before a quote comes first.
    let walked: Vec<u64> = libraries
        .iter()
        .map(|index| {
            let (hits, walked, _) = line_regex(index, "/^.*תני רבי/", 5);
            assert!(hits.contains(&10), "the word before a quote");
            walked
        })
        .collect();
    println!("text at a word's start: {walked:?} terms walked");
    assert_eq!(walked[0], walked[1]);
    assert!(walked[0] <= 60, "{walked:?}");
    // One walk for the three edges: the longer beginnings are not visited.
    let nodes: Vec<u64> = libraries
        .iter()
        .map(|index| {
            let before = MatchedTermsSink::nodes_walked();
            line_regex(index, "/^תני רבי/", 5);
            MatchedTermsSink::nodes_walked() - before
        })
        .collect();
    println!("beginnings of terms walked: {nodes:?}");
    assert_eq!(nodes[0], nodes[1]);
    assert!(nodes[0] <= 200, "{nodes:?}");
    a_small_scope_ends_the_wide_walk();
    words_of_many_letters_are_not_walked_to();
    a_relevance_order_opens_the_columns_once(&libraries[1]);

    // A regex word in one book: the book's part of its lists.
    let read: Vec<u64> = libraries
        .iter()
        .map(|index| {
            let (hits, _, read) = in_the_first_book(index);
            assert_eq!(hits, (0..BOOK as u64).collect::<Vec<_>>());
            read
        })
        .collect();
    for (index, lines) in libraries.iter().zip(sizes) {
        groups_look_for_the_first_hit_once(index, lines);
    }
    a_cancel_ends_it(&libraries[1], sizes[1]);
    println!("a regex word in one book: {read:?} postings read");
    assert!(read[1] <= read[0] * 3 / 2, "{read:?}");
}
