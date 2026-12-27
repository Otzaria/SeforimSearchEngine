//! What a regex search reads, counted (terms walked, postings read), on two libraries of which one
//! has four times the lines: the work follows what the search can find, not the library. In a
//! program of its own, one test: the counts are the process's.

use seforim_engine::*;
use tantivy::query::{MatchedTermsSink, TermLists};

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

    // A regex word in one book: the book's part of its lists.
    let read: Vec<u64> = libraries
        .iter()
        .map(|index| {
            let (hits, _, read) = in_the_first_book(index);
            assert_eq!(hits, (0..BOOK as u64).collect::<Vec<_>>());
            read
        })
        .collect();
    println!("a regex word in one book: {read:?} postings read");
    assert!(read[1] <= read[0] * 3 / 2, "{read:?}");
}
