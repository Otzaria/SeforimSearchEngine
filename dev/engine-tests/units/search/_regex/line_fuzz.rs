//! A line regex's word-position candidates (`seforim_engine::search::_line_shape`)
//! never miss a match: random patterns over random libraries, each pattern's
//! candidates compared with a brute-force run of the pattern over every line,
//! on plain lines and on lines built of parts (`text_parts`: a line with its
//! notes joined by U+001F, each part's words 1024 positions on).
//! `SEFORIM_LINE_FUZZ=<patterns>,<lines>` sets the size (CI runs it large).

use seforim_engine::search::_line_shape::{positions_fit, without};
use seforim_engine::search::_regex::line::LineView;
use seforim_engine::search::_regex::parse_line;
use seforim_engine::*;

fn build(dir: &std::path::Path, options: IndexOptions, texts: &[String], segments: usize) -> LineIndex {
    build_on(LineIndex::create_sample(dir, options).unwrap(), texts, segments)
}

/// An index on the sample schema whose text field reads lines built of parts.
fn build_parts(dir: &std::path::Path, keep_marks: bool, texts: &[String], segments: usize) -> LineIndex {
    use seforim_engine::index::schema::{sample_line_spec, Role};
    let mut spec = sample_line_spec(true, keep_marks);
    let text = spec.roles[&Role::Text].clone();
    let field = spec.fields.iter_mut().find(|f| f.name == text).unwrap();
    field.tokenizer = Some(if keep_marks { "hebrew_marked_parts" } else { HEBREW_PARTS_TOKENIZER_NAME }.into());
    let index = LineIndex::create(dir, &spec).unwrap();
    assert!(index.fields().text_parts);
    build_on(index, texts, segments)
}

fn build_on(index: LineIndex, texts: &[String], segments: usize) -> LineIndex {
    let mut w = index.writer(50_000_000, 1).unwrap();
    let per = texts.len().div_ceil(segments.max(1));
    for (i, text) in texts.iter().enumerate() {
        w.add(&LineDoc {
            line_id: 100 + i as u64,
            position: i as u64,
            book_id: 1 + (i / 100) as u64,
            text: text.clone(),
            scope_key: None,
            no_cross: false,
            extra: Vec::new(),
        })
        .unwrap();
        if (i + 1) % per == 0 {
            w.commit(None).unwrap();
        }
    }
    w.commit(None).unwrap();
    index
}

fn regex(q: &str) -> SearchOptions {
    SearchOptions { line_regex: Some(q.into()), ..Default::default() }
}

/// The candidate lines of `pattern` under an expansion cap, and whether it cut a word.
fn candidates(index: &LineIndex, pattern: &str, cap: usize) -> (std::collections::BTreeSet<u64>, bool) {
    let options = SearchOptions { max_expanded_terms: cap, ..regex(pattern) };
    let mut result =
        index.search_options_streaming(&options, None).unwrap_or_else(|e| panic!("{pattern}: the search failed: {e}"));
    result.pull(usize::MAX, None).unwrap_or_else(|e| panic!("{pattern}: {e}"));
    (result.hits.iter().map(|h| h.line_id).collect(), result.truncated())
}

/// Every line `pattern` matches is a candidate, with no expansion cap and under each cap that cut
/// no word; returns (matches, candidates) under the default one,
/// None when the pattern is not a line pattern. A search error fails.
fn check(index: &LineIndex, lines: &[String], pattern: &str, view: &mut LineView) -> Option<(usize, usize)> {
    let plan = parse_line(pattern).ok()?;
    view.set_parts(index.fields().text_parts);
    let mut matching = std::collections::BTreeSet::new();
    for (i, text) in lines.iter().enumerate() {
        view.fill(text, false);
        if plan.is_match(&view.text) {
            matching.insert(100 + i as u64);
        }
    }
    let mut count = 0;
    for cap in [0, 3, DEFAULT_MAX_EXPANDED_TERMS] {
        let (found, truncated) = candidates(index, pattern, cap);
        assert!(cap != 0 || !truncated, "{pattern}: cut without a cap");
        if !truncated {
            for id in matching.difference(&found) {
                panic!("{pattern}, cap {cap}: line {:?} matches but is no candidate", lines[*id as usize - 100]);
            }
        }
        count = found.len();
    }
    Some((matching.len(), count))
}

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
    fn pick<'a>(&mut self, items: &[&'a str]) -> &'a str {
        items[self.below(items.len())]
    }
    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// A random line built of parts: a first part (empty at times), then up to
/// three more (empty at times), each a short random line (so a pattern's
/// bounded stretch reaches across a break often).
fn random_parts_line(r: &mut Rng) -> String {
    let first = if r.chance(12) { String::new() } else { random_line_of(r, 3) };
    let parts: Vec<String> = (0..r.below(4)).map(|_| if r.chance(15) { String::new() } else { random_line_of(r, 3) }).collect();
    join_parts(&first, &parts)
}

const VOCAB: &[&str] = &[
    "אמר", "רבי", "יוחנן", "שמע", "ישראל", "אמרו", "ורבי", "אבא", "בר", "ר'", "ש\"ס", "מר", "רבא", "אמר", "רבי", "12", "Abc",
    "תורה", "ספר", "ץ",
];

/// A word of more than 128 UTF-8 bytes: no term, it only takes a position.
fn long_word() -> String {
    "אב".repeat(40)
}

/// A random line: words with punctuation, markup, entities, nikud,
/// presentation forms, invisible chars, a maqaf, a sof pasuq, `|`, paired
/// readings, edge enumerators (spaced or glued) and over-long words.
fn random_line(r: &mut Rng) -> String {
    random_line_of(r, 10)
}

/// [`random_line`] of at most `max_words` words.
fn random_line_of(r: &mut Rng, max_words: usize) -> String {
    let mut out = String::new();
    if r.chance(20) {
        out.push_str(r.pick(&["(א) ", "[ב] ", "(12) ", "{ג} ", "(א'''ב) ", "(*) ", "(א)", "[ב]"]));
    }
    let n = 1 + r.below(max_words);
    for i in 0..n {
        if i > 0 {
            out.push_str(r.pick(&[
                " ", " ", " ", ", ", " - ", "־", "&nbsp;", " : ", "  ", ". ", "|", "׃ ", "&amp;", "<br>", ",,", "\u{200D}", "'''",
            ]));
        }
        let w = r.pick(VOCAB);
        match r.below(16) {
            0 => out.push_str(&format!("<b>{w}</b>")),
            1 => out.push_str(&format!("({w}) [{}]", r.pick(VOCAB))),
            2 if w.starts_with('א') => out.push_str(&w.replacen('א', "אָ", 1)),
            3 => out.push_str(&format!("{w}{}", r.pick(VOCAB))),
            4 => out.push_str(&long_word()),
            5 if w.starts_with('ש') => out.push_str(&w.replacen('ש', "\u{FB2A}", 1)),
            6 => out.push_str(&format!("{w}\u{200B}")),
            _ => out.push_str(w),
        }
    }
    if r.chance(15) {
        out.push_str(r.pick(&[" (מט)", " {ד}", ".", ":", "{ה}"]));
    }
    out
}

/// A random line pattern: word atoms (whole, cut, letter classes, optional
/// letters, alternation, an empty alternative), gaps of every kind,
/// optional groups, more alternatives than the compiler expands, and anchors.
fn random_pattern(r: &mut Rng) -> String {
    let atom = |r: &mut Rng| -> String {
        let w = r.pick(VOCAB).to_string();
        match r.below(14) {
            0 => w.chars().skip(1).collect(),
            1 => w.chars().take(2).collect(),
            2 => format!("[אבר]{}", w.chars().skip(1).collect::<String>()),
            3 => format!("{w}\\w*"),
            4 => format!("({w}|{})", r.pick(VOCAB)),
            5 => format!("({w}|)"),
            6 => r.pick(&["[א-ת]?", "[א-ת]*", "ץ*", "[א-ת]{0,2}"]).to_string(),
            7 => format!("{w}[א-ת]{{0,2}}"),
            8 => long_word(),
            9 => {
                // more alternatives than the compiler expands
                let alts: Vec<String> = (0..40).map(|i| format!("{}{i}", VOCAB[i % VOCAB.len()])).collect();
                format!("({}|{w})", alts.join("|"))
            }
            _ => w,
        }
    };
    let gaps = [
        " ", " ", "\\s+", ".*", ".{0,6}", "\\s+\\S+\\s+", "(\\S+\\s){1,2}", "[ ,]+", " (רבי )?", "\\W+", ", ", ".", " .* ",
        " [א-ת.]+ ", "[א-ת]*\\s", " [^\\s,]+ ", ",[א-ת]?,", ",[א-ת]*,", ",ץ*,", "(\\s|,)+", ",,",
    ];
    if r.chance(8) {
        // no word at all, the whole line: only its length bounds it
        return r
            .pick(&["/^.{3} .{3}$/", "/^.{1,4}( .{1,4})?$/", "/^\\S+$/", "/^[^ ]{2,5}\\s\\S{1,3}$/", "/^(.{2}|.{9}) .$/", "/^.{0,12}$/", "/^\\W*\\w{2}\\W*$/"])
            .to_string();
    }
    let mut out = String::new();
    if r.chance(35) {
        out.push('^');
    }
    let parts = 1 + r.below(3);
    for i in 0..parts {
        if i > 0 {
            out.push_str(r.pick(&gaps));
        }
        out.push_str(&atom(r));
    }
    if parts == 1 {
        out.push_str(r.pick(&[" ", "\\s", " \\S+", ",[א-ת]?,רבי"]));
    }
    if r.chance(35) {
        out.push('$');
    }
    format!("/{out}/")
}

/// A pattern around a part break of a random line of `texts`: the words
/// next to the break (Hebrew letters only) with a stretch between them that
/// takes the break (`\W`, `.`, `[^ ]`), or `^` with a stretch before a later
/// part's word. None when the line picked has no such break.
fn break_pattern(r: &mut Rng, texts: &[String], view: &mut LineView) -> Option<String> {
    let text = &texts[r.below(texts.len())];
    view.set_parts(true);
    view.fill(text, false);
    let parts: Vec<&str> = view.text.split('\u{1F}').collect();
    if parts.len() < 2 {
        return None;
    }
    let k = 1 + r.below(parts.len() - 1);
    let hebrew = |w: &&str| !w.is_empty() && w.chars().all(|c| ('\u{05D0}'..='\u{05EA}').contains(&c));
    let after = parts[k].split(' ').next().filter(hebrew)?;
    let before = parts[k - 1].rsplit(' ').next().filter(hebrew);
    let lead = parts[..k].iter().map(|p| p.chars().count() + 1).sum::<usize>();
    Some(match (before, r.below(5)) {
        (Some(b), 0) => format!("/{b}\\W{{1,3}}{after}/"),
        (Some(b), 1) => format!("/^.*{b}.{{1,2}}{after}/"),
        (Some(b), 2) => format!("/{b}[^ ,]{{1,3}}{after}$/"),
        (Some(b), 3) => format!("/{b}\\W+{after}(\\s|$)/"),
        _ => format!("/^.{{0,{}}}{after}/", lead + r.below(3)),
    })
}

fn sizes() -> (usize, usize) {
    std::env::var("SEFORIM_LINE_FUZZ")
        .ok()
        .and_then(|v| {
            let (p, l) = v.split_once(',')?;
            Some((p.trim().parse().ok()?, l.trim().parse().ok()?))
        })
        .unwrap_or((300, 400))
}

/// One flavour: a random library, `patterns` random patterns.
fn fuzz(seed: u64, options: IndexOptions, segments: usize, fm: bool, patterns: usize, lines: usize) {
    fuzz_on(seed, options, false, segments, fm, patterns, lines);
}

/// [`fuzz`] on lines built of parts when `parts` (an index of `text_parts`).
fn fuzz_on(seed: u64, options: IndexOptions, parts: bool, segments: usize, fm: bool, patterns: usize, lines: usize) {
    let mut r = Rng(seed);
    let texts: Vec<String> =
        (0..lines).map(|_| if parts { random_parts_line(&mut r) } else { random_line(&mut r) }).collect();
    let dir = tempfile::tempdir().unwrap();
    let index = if parts {
        assert!(options.positions);
        build_parts(dir.path(), options.keep_marks, &texts, segments)
    } else {
        build(dir.path(), options, &texts, segments)
    };
    if fm {
        assert!(index.build_fm_sidecar().unwrap());
    }
    let mut view = LineView::default();
    let (mut ran, mut matches, mut candidates) = (0usize, 0usize, 0usize);
    for _ in 0..patterns {
        let pattern = match parts && r.chance(50) {
            true => break_pattern(&mut r, &texts, &mut view).unwrap_or_else(|| random_pattern(&mut r)),
            false => random_pattern(&mut r),
        };
        if let Some((m, c)) = check(&index, &texts, &pattern, &mut view) {
            ran += 1;
            matches += m;
            candidates += c;
        }
    }
    assert!(ran * 2 > patterns, "{ran} of {patterns} patterns were line patterns");
    eprintln!("{options:?} parts {parts} segments {segments} fm {fm}: {ran} patterns, {matches} matches, {candidates} candidates of {} lines", ran * lines);
}

#[test]
fn line_regex_candidates_hold_every_match() {
    let (patterns, lines) = sizes();
    fuzz(0x9E37_79B9_7F4A_7C15, IndexOptions { positions: true, keep_marks: false }, 1, true, patterns, lines);
    fuzz(0x1234_5678_9ABC_DEF1, IndexOptions { positions: true, keep_marks: true }, 3, false, patterns, lines);
    fuzz(0x0F0F_F0F0_1357_9BDF, IndexOptions { positions: true, keep_marks: false }, 2, false, patterns, lines);
}

/// The same on lines built of parts: `.` / negated classes across a break,
/// an empty first part, trailing enumerators, matches only in a later part.
#[test]
fn line_regex_candidates_hold_every_match_on_lines_of_parts() {
    let (patterns, lines) = sizes();
    fuzz_on(0x2468_ACE0_1357_9BDF, IndexOptions { positions: true, keep_marks: false }, true, 1, true, patterns, lines);
    fuzz_on(0x1357_9BDF_2468_ACE0, IndexOptions { positions: true, keep_marks: true }, true, 2, false, patterns, lines);
}

/// Lines built of parts, the cases by hand: every case's pattern matches a
/// line, every matching line is a candidate, and the positions still
/// narrow inside one part.
#[test]
fn line_regex_on_lines_of_parts_cases() {
    let lines: Vec<String> = [
        join_parts("אב גד", &["אמר רבי"]),
        join_parts("", &["אמר רבי"]),
        join_parts("אמר לו {א}", &["שמע"]),
        join_parts("אמר", &["לו", ""]),
        join_parts("אמר", &["", "לו"]),
        join_parts("x אמר <b", &["c> לו"]),
        join_parts("שמע אמר", &["לו"]),
        "אמר אב גד הו זח לו".to_string(),
        join_parts("אמר לו", &["שמע"]),
        join_parts("שמע", &["אמר לו"]),
        join_parts("אמר", &["לו"]),
        join_parts("אמר רבי", &["שמע"]),
    ]
    .to_vec();
    for keep_marks in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let index = build_parts(dir.path(), keep_marks, &lines, 1);
        let mut view = LineView::default();
        for pattern in [
            // `^` past an empty first part: `.` takes the break
            "/^.אמר רבי/",
            "/^.{0,6}אמר/",
            // across a break: `.`, a negated class, `\W`, a bounded gap
            "/^אב גד.אמר/",
            "/אמר[^ ,]לו$/",
            "/אמר\\W+לו$/",
            "/אמר.{1,3}לו$/",
            // `$` in the last part only; a trailing enumerator in the first part
            "/רבי$/",
            "/שמע$/",
            "/אמר לו$/",
            "/אמר[ ,]לו/",
            // a tag is judged within its part (the view reads the line as the scanner)
            "/<b.c> לו$/",
            "/^אמר רבי/",
        ] {
            let (matches, _) = check(&index, &lines, pattern, &mut view).unwrap_or_else(|| panic!("{pattern}: not a line pattern"));
            assert!(matches > 0, "{pattern}: the case matches a line");
        }
        // inside one part the positions still narrow: the words far apart
        // in one part (line 107) are no candidate of an adjacent pair
        let mut r = index.search_options_streaming(&regex("/אמר לו$/"), None).unwrap();
        r.pull(usize::MAX, None).unwrap();
        let ids: Vec<u64> = r.hits.iter().map(|h| h.line_id).collect();
        assert!(!ids.contains(&107), "keep_marks {keep_marks}: {ids:?}");
        assert!(ids.contains(&109), "keep_marks {keep_marks}: {ids:?}");
    }
}

/// The dropped-word paths of a search with no expansion cap: with bounds this low most words name
/// "too much", so chains lose atoms and their gaps add up. Process-wide bounds: alone in
/// a process of its own.
#[test]
fn line_regex_candidates_hold_every_match_with_words_dropped() {
    const CHILD: &str = "SEFORIM_TEST_ALONE";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["search::_regex::line_fuzz::line_regex_candidates_hold_every_match_with_words_dropped", "--exact", "--test-threads=1"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "the check in its own process failed");
        return;
    }
    let (patterns, lines) = sizes();
    seforim_engine::search::_regex::line::library::set_word_bounds_for_tests(3, 40);
    fuzz(0x5555_AAAA_3333_CCCC, IndexOptions { positions: true, keep_marks: false }, 1, true, patterns, lines);
    fuzz(0x7777_1111_9999_EEEE, IndexOptions { positions: true, keep_marks: false }, 2, false, patterns, lines);
    fuzz_on(0x3333_BBBB_7777_DDDD, IndexOptions { positions: true, keep_marks: false }, true, 1, true, patterns, lines);
}

/// The words of many terms asked for their positions in the lines the rare words leave
/// (`BroadScorer`): with bounds this low nearly every pattern of two words has one. Process-wide
/// bounds: alone in a process of its own.
#[test]
fn line_regex_candidates_hold_every_match_with_broad_words() {
    const CHILD: &str = "SEFORIM_TEST_ALONE";
    if std::env::var_os(CHILD).is_none() {
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["search::_regex::line_fuzz::line_regex_candidates_hold_every_match_with_broad_words", "--exact", "--test-threads=1"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "the check in its own process failed");
        return;
    }
    // the same candidates as with every word read as it comes
    let mut r = Rng(0x2468_ACE0_1357_9BDF);
    let texts: Vec<String> = (0..400).map(|_| random_line(&mut r)).collect();
    let dir = tempfile::tempdir().unwrap();
    let index = build(dir.path(), IndexOptions { positions: true, keep_marks: false }, &texts, 2);
    for _ in 0..300 {
        let pattern = random_pattern(&mut r);
        if index.search_options(&regex(&pattern)).is_err() {
            continue;
        }
        seforim_engine::search::_line_shape::set_broad_bounds_for_tests(u64::MAX, usize::MAX);
        let plain = candidates(&index, &pattern, 2000);
        seforim_engine::search::_line_shape::set_broad_bounds_for_tests(1, 0);
        // the broad words' lists read on one thread, and one by one on the search pool
        for from in [usize::MAX, 0] {
            tantivy::query::PositionsOf::set_parts_for_tests(from, 1);
            assert_eq!(candidates(&index, &pattern, 2000), plain, "{pattern}, in parts from {from}");
        }
    }
    let (patterns, lines) = sizes();
    fuzz(0x1111_2222_3333_4444, IndexOptions { positions: true, keep_marks: false }, 1, true, patterns, lines);
    fuzz(0x5555_6666_7777_8888, IndexOptions { positions: true, keep_marks: true }, 3, false, patterns, lines);
    fuzz_on(0x9999_AAAA_BBBB_CCCC, IndexOptions { positions: true, keep_marks: false }, true, 2, false, patterns, lines);
}

/// The misses QA found (a letter class that may be absent read as a word
/// the line must hold): fixed cases.
#[test]
fn line_regex_optional_letters_are_no_word() {
    let lines: Vec<String> = [
        "אמר,,רבי",
        "רבי שמע",
        "ץ ספר",
        "(*) מר|אמר,,ש\"סיוחנן'''Abc",
        "(*) אבא|שמע&nbsp;ABC<br>ספר",
        "אבא",
        "שמע",
        "x מרים",
        "(א) אבא בר",
        "אבא בר (ב)",
        "אב,גד הו",
        "<b>אבג</b> דהו",
        "ab&amp;cd ef",
        "ABC אבא בר",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let dir = tempfile::tempdir().unwrap();
    let index = build(dir.path(), IndexOptions { positions: true, keep_marks: false }, &lines, 1);
    let mut view = LineView::default();
    for pattern in [
        "/^אמר,[א-ת]?,רבי/",
        "/^אמר,[א-ת]*,רבי/",
        "/^אמר,ץ*,רבי/",
        "/[א-ת]* אבא[א-ת]{0,2}/",
        "/[א-ת]? (רבי )?(שמע|מר)/",
        "/[א-ת]*[ ,]+מר\\w*/",
        "/^(רבי|) שמע/",
        "/^.{3} .{3}$/",
        "/^.{1,5} .{1,3}$/",
        "/^.{2},.{2} .{2}$/",
        "/^\\w+ \\w+$/",
        // case-insensitive (the plan's classes come folded from the parse)
        "/^abc אבא/",
        "/^a[b]C.{1,5}בר/",
    ] {
        let (matches, _) = check(&index, &lines, pattern, &mut view).unwrap_or_else(|| panic!("{pattern}: not a line pattern"));
        assert!(matches > 0, "{pattern}: the case matches a line");
    }
}

/// [`without`] and [`positions_fit`] on a known chain:
/// `^אמר רבי .{0,4} משום$` = three atoms, `^` within 2 of the start, one
/// word apart, then 1..=4 apart, `$` within 2 of the last content word.
#[test]
fn a_chain_without_a_word_and_its_positions() {
    let plan = parse_line("/^אמר רבי [א-ת ]{0,4} משום$/").unwrap();
    let [shape] = plan.shapes.as_slice() else { panic!("one chain: {:?}", plan.shapes) };
    assert_eq!(shape.atoms.len(), 3);
    assert_eq!(shape.gaps, vec![(1, Some(1)), (1, Some(4))]);
    assert_eq!((shape.start_max, shape.end_slack), (Some(2), Some(2)));
    // the middle word dropped: the gaps add up
    let kept = without(shape, &[true, false, true]).unwrap();
    assert_eq!(kept.gaps, vec![(2, Some(5))]);
    assert_eq!((kept.start_max, kept.end_slack), (Some(2), Some(2)));
    assert!(positions_fit(&kept, &[vec![0], vec![3]], 4));
    assert!(!positions_fit(&kept, &[vec![0], vec![8]], 9), "too far apart");
    assert!(!positions_fit(&kept, &[vec![3], vec![5]], 6), "not at the start");
    assert!(!positions_fit(&kept, &[vec![0], vec![3]], 10), "not at the end");
    // the first word dropped: the start bound moves past its gap
    let kept = without(shape, &[false, true, true]).unwrap();
    assert_eq!((kept.start_max, kept.gaps.clone()), (Some(3), vec![(1, Some(4))]));
    // the last word dropped: the end bound moves past its gap
    let kept = without(shape, &[true, true, false]).unwrap();
    assert_eq!(kept.end_slack, Some(6));
    assert!(without(shape, &[false, false, false]).is_none());
}

/// The line view without a map (what the search's text check reads, with
/// its run-of-letters fast path) is the view with one, on random lines and
/// lines built of parts.
#[test]
fn the_line_view_is_the_same_with_and_without_a_map() {
    let mut r = Rng(0x0DDB_A11C_0FFE_E123);
    let (mut plain, mut mapped) = (LineView::default(), LineView::default());
    for i in 0..4000 {
        let parts = i % 2 == 1;
        let text = if parts { random_parts_line(&mut r) } else { random_line(&mut r) };
        plain.set_parts(parts);
        mapped.set_parts(parts);
        plain.fill(&text, false);
        mapped.fill(&text, true);
        assert_eq!(plain.text, mapped.text, "{text:?}");
    }
}

/// Issue #55 item 6: with no expansion cap a word of many terms is still read when it has fewer
/// postings than there are lines, so the candidates are never every line where such a
/// word narrows. Process-wide bounds: alone in a process of its own.
#[test]
fn line_regex_without_a_cap_reads_a_rare_word_of_many_terms() {
    const CHILD: &str = "SEFORIM_TEST_ALONE";
    let letters: Vec<char> = "אבגדהוזחטיכלמנסעפצקרשת".chars().collect();
    // 100 lines of two 3-letter words; 10 lines of a distinct 8-letter word and a 3-letter one
    let mut lines: Vec<String> = (0..100).map(|i| format!("{}{}{} {}{}{}", letters[i % 22], letters[(i / 3) % 22], letters[(i / 7) % 22], letters[(i + 5) % 22], letters[(i / 2) % 22], letters[(i / 5) % 22])).collect();
    for i in 0..10 {
        let long: String = (0..8).map(|k| letters[(i * 3 + k) % 22]).collect();
        lines.push(format!("{long} {}{}{}", letters[i], letters[i + 1], letters[i + 2]));
    }
    let pattern = "/[א-ת]{8} [א-ת]{3}/";
    let dir = tempfile::tempdir().unwrap();
    let index = build(dir.path(), IndexOptions { positions: true, keep_marks: false }, &lines, 1);
    let mut view = LineView::default();
    if std::env::var_os(CHILD).is_none() {
        let (matches, candidates) = check(&index, &lines, pattern, &mut view).expect("a line pattern");
        assert_eq!((matches, candidates), (10, 10));
        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["search::_regex::line_fuzz::line_regex_without_a_cap_reads_a_rare_word_of_many_terms", "--exact", "--test-threads=1"])
            .env(CHILD, "1")
            .status()
            .unwrap();
        assert!(status.success(), "the check in its own process failed");
        return;
    }
    seforim_engine::search::_regex::line::library::set_word_bounds_for_tests(3, 40);
    let (found, truncated) = candidates(&index, pattern, 0);
    assert_eq!((found.len(), truncated), (10, false));
}

/// A distinct word of nine letters for each `i`.
fn nine_letters(i: usize) -> String {
    let letters: Vec<char> = "אבגדהוזחטיכלמנסעפצקרשת".chars().collect();
    (0..9).map(|k| letters[(i / 22usize.pow(k)) % 22]).collect()
}

/// Issue #72 item 3: a pattern of letter classes alone is held to all its words, the distances
/// between them and `$`: a line with the words too far apart, or not at its end, is no candidate.
#[test]
fn line_regex_of_letter_classes_keeps_its_positions() {
    let lines: Vec<String> = (0..240)
        .map(|i| {
            let (first, last) = (nine_letters(2 * i), nine_letters(2 * i + 1));
            match i % 3 {
                0 => format!("שמע אב {first} גד {last}"),
                1 => format!("שמע אב {first} גד {last} שמע ישראל אמר רבי יוחנן שמע ישראל"),
                _ => format!("שמע אב {first} שמע ישראל אמר רבי יוחנן גד {last}"),
            }
        })
        .collect();
    let pattern = "/[א-ת]{2} +[א-ת]{9}\\s+[א-ת]{2}\\s+[א-ת]{9}$/";
    for (keep_marks, segments) in [(false, 1), (false, 3), (true, 2)] {
        let dir = tempfile::tempdir().unwrap();
        let index = build(dir.path(), IndexOptions { positions: true, keep_marks }, &lines, segments);
        for cap in [DEFAULT_MAX_EXPANDED_TERMS, 0] {
            let (found, truncated) = candidates(&index, pattern, cap);
            let expected: std::collections::BTreeSet<u64> = (0..240).step_by(3).map(|i| 100 + i).collect();
            assert_eq!((found, truncated), (expected, false), "keep_marks {keep_marks}, segments {segments}, cap {cap}");
        }
    }
}

/// A word of a line regex expands to the request's cap of terms, as a wildcard: the shortest first,
/// then those with the most lines, one cap over all segments, and the result says that it was cut.
#[test]
fn line_regex_words_take_the_expansion_cap() {
    // the lines (from 100 on) end with: three words of two letters, one of three letters in three
    // lines, two rarer ones, one of four letters in six lines
    let last = ["אב", "עפצק", "מנס", "זחט", "עפצק", "גד", "יכל", "עפצק", "זחט", "עפצק", "יכל", "הו", "עפצק", "זחט", "עפצק"];
    let lines: Vec<String> = last.iter().map(|word| format!("אמר {word}")).collect();
    let pattern = "/אמר [א-ת]{2,4}$/";
    for segments in [1, 3] {
        let dir = tempfile::tempdir().unwrap();
        let index = build(dir.path(), IndexOptions { positions: true, keep_marks: false }, &lines, segments);
        // the five best: אב גד הו, then אמר (every line has it) and זחט
        let (found, truncated) = candidates(&index, pattern, 5);
        assert_eq!((found, truncated), ([100, 103, 105, 108, 111, 113].into(), true), "segments {segments}");
        let declining = SearchOptions { max_expanded_terms: 5, decline_over_cap: true, ..regex(pattern) };
        let declined = index.search_options(&declining).unwrap();
        assert!(declined.declined() && declined.hits.is_empty(), "segments {segments}");
        for cap in [0, DEFAULT_MAX_EXPANDED_TERMS] {
            let (found, truncated) = candidates(&index, pattern, cap);
            assert_eq!((found.len(), truncated), (lines.len(), false), "segments {segments}, cap {cap}");
        }
    }
}

/// A fixed part of a word whose terms the cap cuts says nothing of the hits when the whole words
/// where the pattern puts them, none of them cut, already limit them: the result is not cut.
#[test]
fn a_cut_part_of_a_word_that_limits_nothing_does_not_cut_the_result() {
    let lines: Vec<String> =
        ["ואמר משה", "לאמר משה", "אמר משה", "שנאמר משה", "כשנאמר משה"].iter().map(|s| s.to_string()).collect();
    let dir = tempfile::tempdir().unwrap();
    let index = build(dir.path(), IndexOptions { positions: true, keep_marks: false }, &lines, 1);
    assert_eq!(candidates(&index, "/[ול]אמר[ ,]/", 3), ([100, 101].into(), false));
}

/// The cap keeps the same terms of a fixed part of a word through the FM sidecar as in the walk:
/// the part itself as a word, then the shortest, then the ones with the most lines.
#[test]
fn line_regex_caps_a_part_of_a_word_alike_with_the_sidecar() {
    let lines: Vec<String> =
        ["חמר לו", "אמר לו", "אבגמר לו", "אמר לו", "מר לו", "גמר לו"].iter().map(|s| s.to_string()).collect();
    for segments in [1, 2] {
        let dir = tempfile::tempdir().unwrap();
        let index = build(dir.path(), IndexOptions { positions: true, keep_marks: false }, &lines, segments);
        // (only an index of one segment can have a sidecar)
        if segments == 1 {
            index.build_fm_sidecar().unwrap();
            assert!(index.has_fm_sidecar());
        }
        for fm_sidecar in [segments == 1, false] {
            index.set_search_paths(SearchPaths { fm_sidecar, ..Default::default() });
            let expected = ([101, 103, 104].into(), true);
            assert_eq!(candidates(&index, "/מר[ ,]לו/", 2), expected, "segments {segments}, sidecar {fm_sidecar}");
        }
    }
}

/// Under a low cap the whole word is never cut, nor the word whose first letter is in brackets
/// (`[ו]אמר` is the term ואמר, and the pattern matches in it): the shortest words come first.
#[test]
fn line_regex_cap_keeps_the_whole_word_and_the_bracketed_letter() {
    let mut lines: Vec<String> = (0..40).map(|i| format!("{}אמר לו", &nine_letters(i)[..8])).collect();
    lines.extend(["אמר לו".to_string(), "[ו]אמר לו".to_string()]);
    for segments in [1, 3] {
        let dir = tempfile::tempdir().unwrap();
        let index = build(dir.path(), IndexOptions { positions: true, keep_marks: false }, &lines, segments);
        for cap in [2, 5] {
            let (found, truncated) = candidates(&index, "/אמר לו$/", cap);
            assert!(truncated && found.contains(&140) && found.contains(&141), "segments {segments}, cap {cap}: {found:?}");
        }
        let (found, _) = candidates(&index, "/אמר לו$/", 1);
        assert!(found.contains(&140), "segments {segments}: the whole word");
    }
}

/// A fixed text at the start of a word: under the cap the words where it stands before a quote come
/// before shorter ones, since the pattern's text can end there.
#[test]
fn line_regex_cap_prefers_the_text_beside_a_quote() {
    let mut lines: Vec<String> = "בגדהוזחטי".chars().map(|c| format!("זה אמר{c} לו")).collect();
    lines.push("זה אמר\"נסעפצ לו".into());
    for segments in [1, 3] {
        let dir = tempfile::tempdir().unwrap();
        let index = build(dir.path(), IndexOptions { positions: true, keep_marks: false }, &lines, segments);
        let (found, truncated) = candidates(&index, "/[ ,]אמר\\S* לו/", 2);
        assert!(truncated && found.len() == 2 && found.contains(&109), "segments {segments}: {found:?}");
    }
}

/// On lines built of parts a gap (and the text after `^`) that can hold a part break keeps its bound
/// inside one part: words far apart there are no candidate, words across a break are.
#[test]
fn line_regex_gaps_that_can_cross_parts_stay_bounded() {
    let far = ["שמע"; 15].join(" ");
    let lines = vec![
        join_parts(&format!("אמר {far} רבי"), &["ספר"]),
        join_parts("ספר אמר", &["רבי"]),
        join_parts("אמר", &["", "רבי"]),
        join_parts("ספר", &[&format!("אמר {far} רבי")]),
        join_parts("אמר רבי", &["ספר"]),
        join_parts(&format!("{far} אמר"), &["ספר"]),
        join_parts("אב", &["אמר"]),
    ];
    let dir = tempfile::tempdir().unwrap();
    let index = build_parts(dir.path(), false, &lines, 1);
    let mut view = LineView::default();
    for (pattern, expected) in [("/אמר\\W.{0,6}רבי/", vec![101, 102, 104]), ("/^.{0,6}אמר/", vec![100, 101, 102, 103, 104, 106])] {
        check(&index, &lines, pattern, &mut view).unwrap_or_else(|| panic!("{pattern}: not a line pattern"));
        let (found, _) = candidates(&index, pattern, DEFAULT_MAX_EXPANDED_TERMS);
        assert_eq!(found.into_iter().collect::<Vec<_>>(), expected, "{pattern}");
    }
}

/// In one book a line regex is the pattern run over the book's lines: no cap, whatever the request
/// asks. Its words narrow the book's lines where the library's dictionary is small beside the book,
/// else every line of the book is a candidate, and none of another. More books keep the cap.
#[test]
fn line_regex_in_one_book_is_never_capped() {
    // every line a word of its own
    let texts = |count: usize, parts: bool| -> Vec<String> {
        let line = |i: usize| match i % 4 {
            0 if parts => join_parts("שמע ישראל", &[&format!("אמר {}", nine_letters(i))]),
            3 => format!("{} אמר", nine_letters(i)),
            _ => format!("(א) אמר, {}", nine_letters(i)),
        };
        (0..count).map(line).collect()
    };
    let pattern = "/אמר[ ,]+[א-ת]{9}$/";
    let plan = parse_line(pattern).unwrap();
    for (positions, parts, segments, count) in
        [(true, false, 1, 200), (true, false, 4, 200), (false, false, 4, 200), (true, true, 4, 200), (true, false, 4, 3000)]
    {
        let at = format!("positions {positions}, parts {parts}, segments {segments}, lines {count}");
        let texts = texts(count, parts);
        let dir = tempfile::tempdir().unwrap();
        let index = if parts {
            build_parts(dir.path(), false, &texts, segments)
        } else {
            build(dir.path(), IndexOptions { positions, keep_marks: false }, &texts, segments)
        };
        let mut view = LineView::default();
        view.set_parts(parts);
        // (book 2: the lines 100..200)
        let mut expected = Vec::new();
        for i in 100..200 {
            view.fill(&texts[i], false);
            if plan.is_match(&view.text) {
                expected.push(100 + i as u64);
            }
        }
        assert!(expected.len() > 50, "{at}");
        let capped = SearchOptions { max_expanded_terms: 5, ..regex(pattern) };
        let by_filter = SearchOptions { books: Some(vec![2]), ..capped.clone() };
        let by_places = SearchOptions { position_ranges: Some(vec![(100, 199)]), ..capped.clone() };
        for scope in [by_filter, by_places] {
            let options = SearchOptions { decline_over_cap: true, ..scope };
            let before = index.docs_visited();
            let mut found = index.search_options_streaming(&options, None).unwrap();
            found.pull(usize::MAX, None).unwrap();
            assert!(!found.declined() && !found.truncated(), "{at}");
            assert!(index.docs_visited() - before <= 100, "{at}: lines of other books were looked at");
            // (counted from the hits: a search streamed from its scorers visits no doc by that counter)
            let candidates = found.hits.len();
            assert!(candidates <= 100, "{at}: {candidates} candidates");
            assert_eq!(candidates < 100, positions && count == 200, "{at}: {candidates} candidates");
            let lines: Vec<&str> = found.hits.iter().map(|hit| texts[hit.line_id as usize - 100].as_str()).collect();
            let located = found.session.try_locate_many(&lines).unwrap();
            let hits = found.hits.iter().zip(&located).filter(|(_, snippet)| snippet.is_some());
            assert_eq!(hits.map(|(hit, _)| hit.line_id).collect::<Vec<_>>(), expected, "{at}");
        }
        for wider in [
            SearchOptions { books: Some(vec![1, 2]), ..capped.clone() },
            SearchOptions { position_ranges: Some(vec![(99, 199)]), ..capped.clone() },
            capped,
        ] {
            let mut found = index.search_options_streaming(&wider, None).unwrap();
            found.pull(usize::MAX, None).unwrap();
            // (with no positions only the fixed word is looked up, one term)
            assert_eq!(found.truncated(), positions, "{at}: more than a book is capped");
        }
    }
}

/// In one book `max_hits` cuts no line of a line regex either, however the book is given; a book
/// with its notes book (`one_book`) is one too, and its candidates are its own lines alone in
/// libraries of any size.
#[test]
fn line_regex_in_one_book_keeps_every_line() {
    let pattern = "/אמר[ ,]+[א-ת]{9}$/";
    for count in [3000, 6000] {
        let texts: Vec<String> = (0..count).map(|i| format!("(א) אמר, {}", nine_letters(i))).collect();
        let dir = tempfile::tempdir().unwrap();
        let index = build(dir.path(), IndexOptions { positions: true, keep_marks: false }, &texts, 2);
        // (book 2: the positions 100..200, their lines' ids 100 more)
        let book: Vec<u64> = (200..300).collect();
        let pair: Vec<u64> = (200..300).chain(500..600).collect();
        let few = SearchOptions { max_expanded_terms: 5, max_hits: Some(10), ..regex(pattern) };
        let two = SearchOptions { one_book: true, ..few.clone() };
        for (options, expected) in [
            (SearchOptions { books: Some(vec![2]), ..few.clone() }, &book),
            (SearchOptions { position_ranges: Some(vec![(100, 199)]), ..few.clone() }, &book),
            (SearchOptions { line_ranges: Some(vec![(2, 0, 99)]), ..few.clone() }, &book),
            (SearchOptions { books: Some(vec![2, 5]), ..two.clone() }, &pair),
            (SearchOptions { position_ranges: Some(vec![(100, 199), (400, 499)]), ..two.clone() }, &pair),
            (SearchOptions { line_ranges: Some(vec![(2, 0, 99), (5, 0, 99)]), ..two.clone() }, &pair),
        ] {
            let before = index.docs_visited();
            let mut found = index.search_options_streaming(&options, None).unwrap();
            found.pull(usize::MAX, None).unwrap();
            assert!(index.docs_visited() - before <= expected.len() as u64, "{count} lines");
            let ids: Vec<u64> = found.hits.iter().map(|hit| hit.line_id).collect();
            assert_eq!(&ids, expected, "{count} lines");
            let lines: Vec<&str> = ids.iter().map(|&id| texts[id as usize - 100].as_str()).collect();
            found.count_batch(&lines).unwrap();
            assert_eq!((found.counts().total, found.truncated()), (expected.len() as u64, false), "{count} lines");
        }
        // more books, or the flag with no scope: cut as asked
        for options in [SearchOptions { books: Some(vec![2, 5]), ..few.clone() }, two] {
            let options = SearchOptions { max_expanded_terms: 0, ..options };
            let mut found = index.search_options_streaming(&options, None).unwrap();
            found.pull(50, None).unwrap();
            let lines: Vec<&str> = found.hits.iter().map(|hit| texts[hit.line_id as usize - 100].as_str()).collect();
            found.count_batch(&lines).unwrap();
            assert_eq!((found.counts().total, found.truncated()), (10, true), "{count} lines");
        }
    }
}
