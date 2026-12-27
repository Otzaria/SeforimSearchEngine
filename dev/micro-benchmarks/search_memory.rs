//! Time and memory of searches that expand words (issue #75), on an existing index.
//!
//! ```text
//! cargo run --release -p micro-benchmarks --example search_memory -- <index-dir> [threads]
//! ```
//!
//! Each query runs in a process of its own: once with nothing opened yet, then twice more. Printed
//! per run: the time to the first page (50 hits), the time and number of all hits, and the heap at
//! its highest above what was held before; per query, the process's private memory at its highest
//! (Windows: the peak commit charge; Linux: the anonymous pages, looked at every 2 ms).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Instant;

use seforim_engine::{
    GroupSpec, LineIndex, ProximitySpec, ResultsOrder, SearchRequest, WalkOptionsSpec,
};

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

/// Avot 1:1-2, its first words: a line of the library holds them all.
const WORDS: &str = "משה קבל תורה מסיני ומסרה ליהושע ויהושע לזקנים וזקנים לנביאים ונביאים מסרוה \
    לאנשי כנסת הגדולה הם אמרו שלשה דברים הוו מתונים בדין והעמידו תלמידים הרבה ועשו סיג לתורה \
    שמעון הצדיק היה משירי כנסת הגדולה הוא היה אומר על שלשה דברים העולם עומד";

const PAGE: usize = 50;

fn queries() -> Vec<(String, SearchRequest)> {
    let words = |n: usize| WORDS.split_whitespace().take(n);
    let near = |word: &str, distance: u8| GroupSpec::Fuzzy {
        word: word.into(),
        distance,
        ignore_quotes: false,
        exact_quotes: false,
    };
    let affixes = |word: &str| GroupSpec::Word {
        word: word.into(),
        options: WalkOptionsSpec {
            advanced_prefixes: true,
            advanced_suffixes: true,
            ..Default::default()
        },
    };
    // one word as a host asks it with its alternatives: several unions of its own
    let combined = |word: &str| {
        let letters: Vec<char> = word.chars().collect();
        let mut alternatives = vec![affixes(word), near(word, 1)];
        // its spellings with a vav or a yod more
        for at in 1..letters.len() {
            for letter in ['ו', 'י'] {
                let mut more = letters.clone();
                more.insert(at, letter);
                alternatives.push(affixes(&more.iter().collect::<String>()));
            }
        }
        GroupSpec::Any { alternatives }
    };
    let exact = |word: &str| GroupSpec::Word {
        word: word.into(),
        options: WalkOptionsSpec::default(),
    };
    let wildcard = |pattern: &str| GroupSpec::Wildcard {
        pattern: pattern.into(),
        ignore_quotes: false,
    };
    let of = |groups: Vec<GroupSpec>| SearchRequest {
        groups,
        ..Default::default()
    };
    let mut all = Vec::new();
    for n in [3, 7, 40] {
        all.push((
            format!("exact, {n} words"),
            of(words(n).map(exact).collect()),
        ));
        all.push((
            format!("fuzzy distance 1, {n} words"),
            of(words(n).map(|word| near(word, 1)).collect()),
        ));
        all.push((
            format!("fuzzy distance 2, {n} words"),
            of(words(n).map(|word| near(word, 2)).collect()),
        ));
        all.push((
            format!("prefixes and suffixes, {n} words"),
            of(words(n).map(affixes).collect()),
        ));
        all.push((
            format!("prefixes, suffixes, spellings and fuzzy distance 1, {n} words"),
            of(words(n).map(combined).collect()),
        ));
    }
    let by_relevance: Vec<_> = all
        .iter()
        .map(|(name, request)| {
            let request = SearchRequest {
                order: ResultsOrder::Relevance,
                ..request.clone()
            };
            (format!("{name}, by relevance"), request)
        })
        .collect();
    all.extend(by_relevance);
    all.push(("wildcard, 1 word".into(), of(vec![wildcard("תור*")])));
    all.push((
        "wildcard, 3 words".into(),
        of(vec![wildcard("מש*"), wildcard("קב*"), wildcard("תור*")]),
    ));
    let ranked = |groups: Vec<GroupSpec>, proximity: Option<ProximitySpec>| SearchRequest {
        order: ResultsOrder::Relevance,
        proximity,
        ..of(groups)
    };
    // few of the common word's lines hold a hit
    all.push((
        "a misspelt word and a common one, fuzzy distance 1, by relevance".into(),
        ranked(vec![near("מתוניים", 1), near("אמר", 1)], None),
    ));
    all.push((
        "a word many lines hold, by relevance".into(),
        ranked(vec![exact("אמר")], None),
    ));
    all.push((
        "two common words side by side, by relevance".into(),
        ranked(
            vec![exact("אמר"), exact("רבי")],
            Some(ProximitySpec::Ordered { gaps: vec![0] }),
        ),
    ));
    // with books of their own place in the order, as Otzaria sends them
    let with_base = |request: SearchRequest| SearchRequest {
        base_books: (1..=300).collect(),
        ..request
    };
    for (name, distance) in [
        ("exact", 0),
        ("fuzzy distance 1", 1),
        ("fuzzy distance 2", 2),
    ] {
        let word = |word| match distance {
            0 => exact(word),
            distance => near(word, distance),
        };
        all.push((
            format!("{name}, 3 words, by relevance, base books"),
            with_base(ranked(words(3).map(word).collect(), None)),
        ));
    }
    all
}

fn run(dir: &str, threads: usize, query: usize) {
    seforim_engine::search::searcher::pool::set_search_threads(threads);
    let index = LineIndex::open(std::path::Path::new(dir)).expect("open the index");
    let (_, request) = queries().swap_remove(query);
    let private = private_memory::Watch::start();
    for round in 1..=3 {
        let before = LIVE.load(Ordering::Relaxed);
        PEAK.store(before, Ordering::Relaxed);
        let start = Instant::now();
        let mut result = index.search_streaming(&request, None).expect("search");
        result.pull(PAGE, None).expect("the first page");
        let page = start.elapsed();
        result.pull(usize::MAX, None).expect("the other hits");
        let all = start.elapsed();
        let peak = PEAK.load(Ordering::Relaxed) - before;
        println!(
            "  run {round}: first page {:.1} ms, all {:.1} ms, {} hits, heap peak {:.1} MB",
            page.as_secs_f64() * 1e3,
            all.as_secs_f64() * 1e3,
            result.hits.len(),
            peak as f64 / 1e6
        );
    }
    println!(
        "  private memory peak {:.1} MB",
        private.peak() as f64 / 1e6
    );
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let threads = args.get(1).map_or(0, |n| n.parse().expect("threads"));
    match args.len() {
        3 => run(&args[0], threads, args[2].parse().expect("query")),
        1 | 2 => {
            let program = std::env::current_exe().expect("this program");
            for (query, (name, _)) in queries().iter().enumerate() {
                println!("{name}");
                let status = std::process::Command::new(&program)
                    .args([&args[0], &threads.to_string(), &query.to_string()])
                    .status()
                    .expect("run a query");
                assert!(status.success(), "{name}: {status}");
            }
        }
        _ => {
            eprintln!("usage: search_memory <index-dir> [threads]");
            std::process::exit(2);
        }
    }
}

#[cfg(windows)]
mod private_memory {
    use std::ffi::c_void;

    /// PROCESS_MEMORY_COUNTERS.
    #[repr(C)]
    #[derive(Default)]
    struct Counters {
        size: u32,
        page_faults: u32,
        peak_working_set: usize,
        working_set: usize,
        quota_peak_paged: usize,
        quota_paged: usize,
        quota_peak_non_paged: usize,
        quota_non_paged: usize,
        pagefile: usize,
        peak_pagefile: usize,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetCurrentProcess() -> *mut c_void;
        fn K32GetProcessMemoryInfo(process: *mut c_void, counters: *mut Counters, size: u32)
            -> i32;
    }

    /// The system keeps the peak.
    pub struct Watch;

    impl Watch {
        pub fn start() -> Watch {
            Watch
        }

        pub fn peak(self) -> usize {
            let size = std::mem::size_of::<Counters>() as u32;
            let mut counters = Counters {
                size,
                ..Default::default()
            };
            let read = unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, size) };
            assert!(read != 0, "the process's memory cannot be read");
            counters.peak_pagefile
        }
    }
}

#[cfg(not(windows))]
mod private_memory {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;
    use std::thread::JoinHandle;
    use std::time::Duration;

    /// The anonymous pages held now (0 where the system has no /proc).
    fn anonymous() -> usize {
        let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
        let line = status.lines().find_map(|l| l.strip_prefix("RssAnon:"));
        let kb = line.and_then(|l| l.trim().trim_end_matches(" kB").parse::<usize>().ok());
        kb.unwrap_or(0) * 1024
    }

    /// A thread that keeps the highest value it saw.
    pub struct Watch {
        done: Arc<AtomicBool>,
        thread: JoinHandle<usize>,
    }

    impl Watch {
        pub fn start() -> Watch {
            let done = Arc::new(AtomicBool::new(false));
            let stop = done.clone();
            let thread = std::thread::spawn(move || {
                let mut peak = anonymous();
                while !stop.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(2));
                    peak = peak.max(anonymous());
                }
                peak
            });
            Watch { done, thread }
        }

        pub fn peak(self) -> usize {
            self.done.store(true, Ordering::Relaxed);
            self.thread.join().expect("the memory watch")
        }
    }
}
