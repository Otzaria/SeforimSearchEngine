//! Issue #106 item 26: the time of open regexes of many letters (`/[א-ת]{15,}/`), with the FM
//! sidecar (the terms found by their number of letters) and as a walk of the dictionary.
//!
//! ```text
//! cargo run --release -p micro-benchmarks --example long_word_regex -- [index dir]
//! ```
//!
//! Without an index: a generated one of about two million different words in the lengths of Hebrew
//! texts (an estimate, not measured on the library). The letters are drawn one by one, so its words
//! share fewer endings than a real library's.

use std::time::Instant;

use seforim_engine::*;
use tantivy::query::MatchedTermsSink;

/// Words of each number of letters from 2 on, of 10,000.
const LENGTHS: [u64; 16] = [
    30, 250, 1000, 1900, 2250, 2000, 1300, 700, 330, 140, 60, 25, 9, 4, 1, 1,
];
/// The common letters more often.
const LETTERS: &str = "אאאבבבגדדהההווווווזחטייייייככללללממממנננסעעפפצקררררששששתתתת";
const LINES: u64 = 230_000;
const RUNS: usize = 7;

fn generated(dir: &std::path::Path) -> LineIndex {
    let letters: Vec<char> = LETTERS.chars().collect();
    let mut state = 0x9E37_79B9_7F4A_7C15u64;
    let mut below = |n: u64| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state >> 11) % n
    };
    let index = LineIndex::create_sample(dir, IndexOptions::default()).expect("create");
    let mut writer = index.writer(400_000_000, 1).expect("writer");
    for i in 0..LINES {
        let mut text = String::new();
        for _ in 0..11 {
            let mut at = below(LENGTHS.iter().sum());
            let mut length = 2;
            for words in LENGTHS {
                if at < words {
                    break;
                }
                at -= words;
                length += 1;
            }
            for _ in 0..length {
                text.push(letters[below(letters.len() as u64) as usize]);
            }
            text.push(' ');
        }
        let line = LineDoc {
            line_id: i,
            position: i,
            book_id: 1 + i / 1000,
            text,
            scope_key: None,
            no_cross: false,
            extra: Vec::new(),
        };
        writer.add(&line).expect("add");
    }
    writer.commit(None).expect("commit");
    writer.merge_all().expect("merge");
    index.reload().expect("reload");
    index
}

fn main() {
    let made;
    let index = match std::env::args().nth(1) {
        Some(dir) => LineIndex::open(std::path::Path::new(&dir)).expect("open"),
        None => {
            made = tempfile::tempdir().expect("temp dir");
            let index = generated(made.path());
            index.build_fm_sidecar().expect("sidecar");
            index
        }
    };
    assert!(index.has_fm_sidecar(), "the index has no FM sidecar");
    let terms: usize = index
        .searcher()
        .segment_readers()
        .iter()
        .map(|segment| {
            segment
                .inverted_index(index.text_field())
                .expect("terms")
                .terms()
                .num_terms()
        })
        .sum();
    println!("{terms} terms; median of {RUNS}, ms");
    for pattern in [
        "[א-ת]{15,}",
        "[א-ת]{12,}",
        "[א-ת]{10,}",
        "[א-ת]{8,}",
        "[א-ת]{8}",
        "[א-ת]{12,}ות",
        "ו[א-ת]{14,}",
        "[ושה][א-ת]{14,}",
    ] {
        let request = SearchRequest {
            groups: vec![GroupSpec::Regex {
                pattern: pattern.into(),
                compiled: None,
                terms: None,
            }],
            max_expanded_terms: 2000,
            ..Default::default()
        };
        let mut told = Vec::new();
        let mut hits = Vec::new();
        for fm_sidecar in [true, false] {
            index.set_search_paths(SearchPaths {
                fm_sidecar,
                ..Default::default()
            });
            let nodes = MatchedTermsSink::nodes_walked();
            let mut times: Vec<f64> = (0..RUNS)
                .map(|_| {
                    let start = Instant::now();
                    let found = index.search(&request).expect("search");
                    let ms = start.elapsed().as_secs_f64() * 1000.0;
                    hits.push((found.hits.len(), found.truncated()));
                    ms
                })
                .collect();
            times.sort_by(f64::total_cmp);
            let nodes = (MatchedTermsSink::nodes_walked() - nodes) / RUNS as u64;
            told.push(format!("{:.1} ({nodes} nodes)", times[RUNS / 2]));
        }
        assert!(
            hits.iter().all(|found| *found == hits[0]),
            "{pattern}: {hits:?}"
        );
        println!(
            "/{pattern}/: sidecar {}, walk {}, {} lines, cut {}",
            told[0], told[1], hits[0].0, hits[0].1
        );
    }
}
