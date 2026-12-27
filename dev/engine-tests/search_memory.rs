//! What a search of words with thousands of forms holds in memory (issue #75).
//!
//! Every thread reads its own part of the lines, so whatever a part holds per word and per form is
//! there once per thread. Each search runs in one child process with one search thread (the lines
//! read in one part) and in another with several, on the same index: the results must be the same,
//! and the heap at its highest may grow per thread by a few numbers per form, not by a decoder. What a
//! cursor holds, and that a search opens each word's lists once, is checked by itself too, on any
//! number of cores.
//!
//! The heap is counted by this program's allocator, so nothing here depends on the system's.

use std::alloc::{GlobalAlloc, Layout, System};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

use seforim_engine::search::searcher::pool::{search_pool, set_search_threads};
use seforim_engine::*;

struct Counted;

static LIVE: AtomicUsize = AtomicUsize::new(0);
static PEAK: AtomicUsize = AtomicUsize::new(0);

fn took(bytes: usize) {
    let live = LIVE.fetch_add(bytes, Ordering::Relaxed) + bytes;
    PEAK.fetch_max(live, Ordering::Relaxed);
}

// SAFETY: every call goes to the system's allocator as it came.
unsafe impl GlobalAlloc for Counted {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        took(layout.size());
        System.alloc(layout)
    }
    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        took(layout.size());
        System.alloc_zeroed(layout)
    }
    unsafe fn dealloc(&self, at: *mut u8, layout: Layout) {
        LIVE.fetch_sub(layout.size(), Ordering::Relaxed);
        System.dealloc(at, layout)
    }
    unsafe fn realloc(&self, at: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        if size > layout.size() {
            took(size - layout.size());
        } else {
            LIVE.fetch_sub(layout.size() - size, Ordering::Relaxed);
        }
        System.realloc(at, layout, size)
    }
}

#[global_allocator]
static HEAP: Counted = Counted;

/// Enough for a search to read them in parts (from 256 * 1024 docs of one segment on, when the word
/// that drives it is in enough of them: `parts_worth`).
const LINES: u64 = 300_000;
/// Forms with a list of more than one block (128 docs), and rare ones. Under the 2,000 terms a
/// word may match.
const LONG_FORMS: u64 = 1_700;
const RARE_FORMS: u64 = 200;
/// Every how many lines the two words stand in the asked order, and hold the third.
const IN_ORDER: u64 = 50;
const THIRD: u64 = 7;

const STEMS: [&str; 3] = [
    "\u{05d1}\u{05d2}\u{05d3}",
    "\u{05d6}\u{05d7}\u{05d8}",
    "\u{05e1}\u{05e2}\u{05e4}",
];

/// Form `n` of a stem.
fn form(stem: usize, mut n: u64) -> String {
    const LETTERS: [char; 8] = [
        '\u{05d1}', '\u{05d2}', '\u{05d3}', '\u{05d6}', '\u{05d7}', '\u{05d8}', '\u{05e1}',
        '\u{05e8}',
    ];
    let mut word = STEMS[stem].to_string();
    for _ in 0..4 {
        word.push(LETTERS[(n % 8) as usize]);
        n /= 8;
    }
    word
}

/// Many words, each asked in many spellings: a line every so many holds one of each word's.
const WORDS: u64 = 20;
const SPELLINGS: u64 = 16;
const HOLDS_ALL: u64 = 100;

/// Spelling `spelling` of word `word`. Each place has letters of its own, so two of these words are
/// one edit apart only when they differ in one place.
fn spelling(word: u64, spelling: u64) -> String {
    const LETTERS: [&[char]; 4] = [
        &['\u{05e7}', '\u{05e9}', '\u{05ea}', '\u{05e4}'],
        &['\u{05d0}', '\u{05d1}', '\u{05d2}', '\u{05d3}', '\u{05d5}'],
        &['\u{05d6}', '\u{05d7}', '\u{05d8}', '\u{05db}'],
        &['\u{05dc}', '\u{05e2}', '\u{05e1}', '\u{05e8}'],
    ];
    let places = [word / 5, word % 5, spelling / 4, spelling % 4];
    let letters = LETTERS.iter().zip(places);
    letters.map(|(letters, at)| letters[at as usize]).collect()
}

fn text(id: u64) -> String {
    // the two words' forms pass at different steps, so a form of one meets many of the other's
    let (first, second) = (form(0, id % LONG_FORMS), form(1, (id / 3) % LONG_FORMS));
    let mut words = if id % IN_ORDER == 0 {
        vec![first, second]
    } else {
        vec![second, first]
    };
    if id % THIRD == 0 {
        words.push(form(2, (id / THIRD) % 250));
    }
    if id % 100 == 1 {
        // (never the first word right before the second)
        let rare = LONG_FORMS + (id / 100) % RARE_FORMS;
        if id / 100 % 2 == 0 {
            words.push(form(0, rare));
        } else {
            words.insert(0, form(1, rare));
        }
    }
    if id % HOLDS_ALL == 2 {
        // (after the other words: bare, with a prefix or with a suffix)
        let at = id / HOLDS_ALL;
        words.extend((0..WORDS).map(|word| {
            let text = spelling(word, (at + word) % SPELLINGS);
            match (at / SPELLINGS + word) % 3 {
                0 => text,
                1 => format!("\u{05d4}{text}"),
                _ => format!("{text}\u{05d4}"),
            }
        }));
    }
    words.join(" ")
}

fn build(dir: &std::path::Path) {
    let index = LineIndex::create_sample(
        dir,
        IndexOptions {
            positions: true,
            keep_marks: false,
        },
    )
    .unwrap();
    let mut writer = index.writer(200_000_000, 1).unwrap();
    for id in 0..LINES {
        let line = LineDoc {
            line_id: id,
            position: id,
            book_id: 1 + id / 10_000,
            text: text(id),
            scope_key: Some(id / 4),
            no_cross: false,
            extra: Vec::new(),
        };
        writer.add(&line).unwrap();
    }
    writer.commit(None).unwrap();
    writer.merge_all().unwrap();
    assert_eq!(
        LineIndex::open(dir)
            .unwrap()
            .searcher()
            .segment_readers()
            .len(),
        1
    );
}

/// The searches, each with its number of words, whether these must stand in an order (their places
/// in the line are read), and its number of hits.
fn searches() -> Vec<(&'static str, SearchRequest, usize, bool, usize)> {
    let forms = |stems: &[usize]| -> Vec<GroupSpec> {
        let pattern = |&stem: &usize| format!("{}*", STEMS[stem]);
        stems
            .iter()
            .map(|stem| GroupSpec::Wildcard {
                pattern: pattern(stem),
                ignore_quotes: false,
            })
            .collect()
    };
    let of = |stems: &[usize]| SearchRequest {
        groups: forms(stems),
        ..Default::default()
    };
    let side_by_side = Some(ProximitySpec::Ordered { gaps: vec![0] });
    let affixes = WalkOptionsSpec {
        advanced_prefixes: true,
        advanced_suffixes: true,
        ..Default::default()
    };
    let spellings = |word: u64| GroupSpec::Any {
        alternatives: (0..SPELLINGS)
            .map(|n| GroupSpec::Word {
                word: spelling(word, n),
                options: affixes,
            })
            .collect(),
    };
    // each word by its first spelling, one letter off (a prefix, a suffix, another spelling)
    let near = |word: u64| GroupSpec::Fuzzy {
        word: spelling(word, 0),
        distance: 1,
        ignore_quotes: false,
        exact_quotes: false,
    };
    let in_order = (LINES / IN_ORDER) as usize;
    let third = LINES.div_ceil(THIRD) as usize;
    vec![
        (
            "side by side",
            SearchRequest {
                proximity: side_by_side,
                ..of(&[0, 1])
            },
            2,
            true,
            in_order,
        ),
        ("in one line", of(&[0, 1, 2]), 3, false, third),
        (
            "by relevance",
            SearchRequest {
                order: ResultsOrder::Relevance,
                ..of(&[0, 1, 2])
            },
            3,
            false,
            third,
        ),
        (
            MANY_SPELLINGS,
            SearchRequest {
                groups: (0..WORDS).map(spellings).collect(),
                ..Default::default()
            },
            WORDS as usize,
            false,
            (LINES / HOLDS_ALL) as usize,
        ),
        (
            "one letter off",
            SearchRequest {
                groups: (0..3).map(near).collect(),
                ..Default::default()
            },
            3,
            false,
            one_letter_off(),
        ),
    ]
}

/// The lines holding a word at most one letter off, for each of the first three words.
fn one_letter_off() -> usize {
    let near = |a: &str, b: &str| {
        let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
        let same = |(x, y): &(&char, &char)| x == y;
        let start = a.iter().zip(&b).take_while(same).count();
        let end = a.iter().rev().zip(b.iter().rev()).take_while(same).count();
        a.len().abs_diff(b.len()) <= 1 && start + end + 1 >= a.len().max(b.len())
    };
    let asked: Vec<String> = (0..3).map(|word| spelling(word, 0)).collect();
    let holds = |id: &u64| {
        let text = text(*id);
        asked
            .iter()
            .all(|asked| text.split(' ').any(|word| near(asked, word)))
    };
    let found = (0..LINES).filter(holds).count();
    assert!(found > 0);
    found
}

const MANY_SPELLINGS: &str = "many words of many spellings";

const CHILD: &str = "SEFORIM_SEARCH_MEMORY_CHILD";

/// Runs the searches with `threads` search threads: per search, a hash of what it found and the
/// heap it took at most.
fn child(dir: &str, threads: usize) {
    assert!(set_search_threads(threads));
    assert_eq!(search_pool().current_num_threads(), threads);
    let index = LineIndex::open(std::path::Path::new(dir)).unwrap();
    for (name, request, _, _, hits) in searches() {
        let mut lowest = usize::MAX;
        let mut found = 0;
        // the first round also pays what the index keeps open from then on
        for _ in 0..3 {
            let before = LIVE.load(Ordering::Relaxed);
            PEAK.store(before, Ordering::Relaxed);
            let result = index.search(&request).unwrap();
            let took = PEAK.load(Ordering::Relaxed) - before;
            assert_eq!(result.hits.len(), hits, "{name}");
            assert!(!result.truncated(), "{name}");
            let mut hash = DefaultHasher::new();
            for hit in &result.hits {
                (hit.line_id, hit.position, hit.book_id, hit.next_line_id).hash(&mut hash);
            }
            drop(result);
            let count = index.count(&request, None).unwrap();
            assert_eq!(count.total, hits as u64, "{name}");
            (count.total, count.books, count.exact).hash(&mut hash);
            lowest = lowest.min(took);
            found = hash.finish();
        }
        println!("\nmeasured {found} {lowest}");
    }
}

fn run_child(dir: &std::path::Path, threads: usize) -> Vec<(u64, usize)> {
    let output = Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "the_heap_does_not_grow_with_threads_times_forms",
            "--nocapture",
        ])
        .env(CHILD, format!("{threads} {}", dir.display()))
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&output.stdout);
    assert!(
        output.status.success(),
        "{text}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let measured = text
        .lines()
        .filter_map(|line| line.strip_prefix("measured "));
    measured
        .map(|line| {
            let (found, took) = line.split_once(' ').unwrap();
            (found.parse().unwrap(), took.parse().unwrap())
        })
        .collect()
}

/// What a cursor over a word's docs may hold, whatever its forms: a window and the buffers.
/// (at most 32 KB) and one decoded block for each of 33 lists (17 KB).
const DOCS_CURSOR: usize = 52 * 1024;
/// What one that is asked for the word's places too may hold: per form of more than one block its
/// places in the list (56 bytes) and 16 postings of 16 bytes read ahead, with a quarter to spare.
const PLACES_CURSOR: usize = LONG_FORMS as usize * (56 + 16 * 16 * 5 / 4) + 128 * 1024;

/// Cursors open side by side on one word, as the threads of a search have them, on any machine: how
/// much the heap grows with each.
fn a_cursor_holds_no_decoder_per_form(dir: &std::path::Path) {
    use tantivy::postings::Postings;
    use tantivy::query::{DocUnion, EnableScoring, Query, RegexQuery, TermLists};
    use tantivy::DocSet;

    let index = LineIndex::open(dir).unwrap();
    let (searcher, field) = (index.searcher(), index.fields().text);
    let segment = searcher.segment_reader(0);
    const CURSORS: u32 = 8;
    let start = |cursor: u32| cursor * (LINES as u32 / CURSORS);
    let grown = |before: usize| LIVE.load(Ordering::Relaxed).saturating_sub(before);

    let walk = RegexQuery::from_pattern(&format!("{}.*", STEMS[0]), field).unwrap();
    let weight = walk
        .weight(EnableScoring::enabled_from_searcher(&searcher))
        .unwrap();
    let mut open = vec![weight.scorer(segment, 1.0).unwrap()];
    for cursor in 1..CURSORS {
        let before = LIVE.load(Ordering::Relaxed);
        let mut scorer = weight.scorer(segment, 1.0).unwrap();
        scorer.seek(start(cursor));
        (0..2000).for_each(|_| {
            scorer.advance();
        });
        let grown = grown(before);
        println!("scorer {cursor}: {} KB", grown / 1024);
        assert!(grown <= DOCS_CURSOR, "a walk's scorer holds {grown} bytes");
        open.push(scorer);
    }

    let forms: Vec<String> = (0..LONG_FORMS + RARE_FORMS).map(|n| form(0, n)).collect();
    let option = tantivy::schema::IndexRecordOption::WithFreqsAndPositions;
    let lists = TermLists::of_terms(segment, field, &forms, option).unwrap();
    let lists = std::sync::Arc::new(lists.unwrap());
    let mut places = Vec::with_capacity(1024);
    let mut open = Vec::with_capacity(CURSORS as usize);
    for cursor in 0..CURSORS {
        let before = LIVE.load(Ordering::Relaxed);
        let mut union = DocUnion::new(lists.clone());
        union.seek(start(cursor));
        for _ in 0..2000 {
            union.positions(&mut places);
            assert!(!places.is_empty());
            union.advance();
        }
        let grown = grown(before);
        println!("places' cursor {cursor}: {} KB", grown / 1024);
        assert!(grown <= PLACES_CURSOR, "a cursor holds {grown} bytes");
        open.push(union);
    }
}

/// However many groups of books and doc ranges a search reads the segment in, one after the other
/// or side by side, a word's posting lists are opened once. By relevance the score reads those of the
/// words' places the search has: it opens lists of its own only for other terms (fuzzy mode's typed
/// words), and all are opened again where the first places passed hits over and the rest is asked.
fn a_search_opens_each_words_lists_once(dir: &std::path::Path) {
    use tantivy::query::TermLists;

    let index = LineIndex::open(dir).unwrap();
    let opened = |request: &SearchRequest| {
        let before = TermLists::opened();
        let mut result = index.search_streaming(request, None).unwrap();
        result.pull(usize::MAX, None).unwrap();
        (TermLists::opened() - before, result.hits.len())
    };
    let books = 1 + (LINES - 1) / 10_000;
    // by relevance, per search: the lists of its first places, with (or without) its other hits'
    let by_relevance = [
        // (the places are taken in the middle of the segment: what was read before is dropped, and
        // the other hits' scan reads the segment again)
        ("side by side", 2 * 2),
        ("in one line", 2 * 3),
        ("by relevance", 2 * 3),
        (MANY_SPELLINGS, 2 * WORDS as usize),
        // (fewer hits than places. For each word its typed form alone, and that again in the phrase)
        ("one letter off", 3 + 3 + 3),
    ];
    let mut opened_by_relevance = Vec::new();
    for (name, request, words, _, hits) in searches() {
        let relevance = request.order == ResultsOrder::Relevance;
        if !relevance {
            assert_eq!(opened(&request), (words, hits), "{name}");
            let before = TermLists::opened();
            index.count(&request, None).unwrap();
            assert_eq!(TermLists::opened() - before, words, "{name}: count");
            // a group of books after the other
            let by_generation = SearchRequest {
                order: ResultsOrder::Generation,
                book_generations: (1..=books).map(|book| (book, book as u32)).collect(),
                ..request.clone()
            };
            assert_eq!(opened(&by_generation), (words, hits), "{name}: generations");
        }
        if !relevance && request.proximity.is_none() {
            let in_sections = SearchRequest {
                same_section: true,
                ..request.clone()
            };
            assert_eq!(opened(&in_sections).0, words, "{name}: sections");
        }
        // by relevance the scores open lists too: no more with base books, a group of their own
        let plain = SearchRequest {
            order: ResultsOrder::Relevance,
            ..request.clone()
        };
        let based = SearchRequest {
            base_books: vec![1],
            ..plain.clone()
        };
        // (fewer where one scan of both groups was the complete order)
        let (plain, based) = (opened(&plain), opened(&based));
        assert_eq!(based.1, plain.1, "{name}: base books");
        opened_by_relevance.push((name, plain.0));
        assert!(
            based.0 <= plain.0,
            "{name}: base books opened {} lists, {} without",
            based.0,
            plain.0
        );
    }
    assert_eq!(opened_by_relevance, by_relevance);
    // one word: its hits all score alike, or each group's in turn
    let one_word = |base_books: Vec<u64>| SearchRequest {
        groups: vec![GroupSpec::Wildcard {
            pattern: format!("{}*", STEMS[0]),
            ignore_quotes: false,
        }],
        order: ResultsOrder::Relevance,
        base_books,
        ..Default::default()
    };
    let (plain, based) = (opened(&one_word(Vec::new())), opened(&one_word(vec![1])));
    assert_eq!(plain.1 as u64, LINES);
    assert_eq!(based, plain, "one word: base books");
}

#[test]
fn the_heap_does_not_grow_with_threads_times_forms() {
    if let Ok(asked) = std::env::var(CHILD) {
        let (threads, dir) = asked.split_once(' ').unwrap();
        return child(dir, threads.parse().unwrap());
    }
    let dir = tempfile::tempdir().unwrap();
    build(dir.path());
    a_cursor_holds_no_decoder_per_form(dir.path());
    a_search_opens_each_words_lists_once(dir.path());

    let threads = std::thread::available_parallelism()
        .map_or(1, |n| n.get())
        .min(8);
    if threads < 2 {
        eprintln!("one core: no search in several threads");
        return;
    }
    let (one, many) = (run_child(dir.path(), 1), run_child(dir.path(), threads));
    let searches = searches();
    assert_eq!((one.len(), many.len()), (searches.len(), searches.len()));

    // What one more thread may hold: per word its windows and decode buffers, per word whose places
    // are read what `a_cursor_holds_no_decoder_per_form` allows, its hits' buffers. (A decoder per
    // form, as it was, is 2 MB per word, 3 MB more with places.)
    let per_thread = 128 * 1024;
    let mut failed = Vec::new();
    for (((name, _, words, in_order, hits), one), many) in searches.iter().zip(&one).zip(&many) {
        assert_eq!(
            one.0, many.0,
            "{name}: other hits or counts with {threads} threads than with one"
        );
        let per_word = if *in_order {
            PLACES_CURSOR
        } else {
            DOCS_CURSOR
        };
        // the threads' hits, each part a list that grew by doubling
        let parts = hits * std::mem::size_of::<PlacedHit>();
        let grew = many.1.saturating_sub(one.1);
        let allowed = threads * (words * per_word + per_thread) + parts;
        println!(
            "{name}: {} KB with 1 thread, {} KB with {threads}; grew {} KB, allowed {} KB",
            one.1 / 1024,
            many.1 / 1024,
            grew / 1024,
            allowed / 1024
        );
        if grew > allowed {
            failed.push(*name);
        }
        // with one thread already: not a bit per line of the index for each spelling
        if *name == MANY_SPELLINGS && one.1 > (WORDS * SPELLINGS * LINES / 8 / 2) as usize {
            failed.push("many spellings, one thread");
        }
    }
    assert!(
        failed.is_empty(),
        "the heap grew too much with the threads: {failed:?}"
    );
}
