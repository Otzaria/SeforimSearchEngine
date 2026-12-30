//! Segment files that neither `meta.json` nor `.managed.json` lists (issue #108): they go when a
//! writer opens or a merge ends, and nothing else in the folder does.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use seforim_engine::index::documents::{DocIndex, DocQuery, DocWriter};
use seforim_engine::index::schema::SchemaSpec;
use seforim_engine::{IndexOptions, LineDoc, LineIndex, OpenFlags};
use serde_json::json;

const LEFT: &str = "0123456789abcdef0123456789abcdef";
const PARTS: [&str; 8] = [
    "idx",
    "pos",
    "term",
    "store",
    "store.temp",
    "fast",
    "fieldnorm",
    "12.del",
];

fn line(id: u64, text: String) -> LineDoc {
    LineDoc {
        line_id: id,
        position: id,
        book_id: 1,
        text,
        scope_key: None,
        no_cross: false,
        extra: Vec::new(),
    }
}

/// Three segments of ten lines, closed.
fn build(dir: &Path) {
    let index = LineIndex::create_sample(
        dir,
        IndexOptions {
            positions: true,
            keep_marks: false,
        },
    )
    .unwrap();
    let mut w = index.writer(30_000_000, 1).unwrap();
    w.no_merges();
    for i in 0..30 {
        w.add(&line(i, format!("alpha w{i}"))).unwrap();
        if i % 10 == 9 {
            w.commit(None).unwrap();
        }
    }
    w.close_wait().unwrap();
    index.close_wait();
}

/// Opened with nothing running on its own (no merge, no warming).
fn open(dir: &Path) -> LineIndex {
    LineIndex::open_ex(
        dir,
        OpenFlags {
            read_only: false,
            no_merge: true,
            warm: false,
        },
    )
    .unwrap()
}

fn hits(index: &LineIndex, q: &str) -> Vec<u64> {
    let found = index
        .search_options(&ftslib_query_syntax::opts_plain(q))
        .unwrap();
    found.hits.iter().map(|h| h.line_id).collect()
}

/// Makes `path` a minute old.
fn age(path: &Path) {
    let f = std::fs::OpenOptions::new().write(true).open(path).unwrap();
    f.set_modified(SystemTime::now() - Duration::from_secs(60))
        .unwrap();
}

fn plant(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, vec![7u8; 5000]).unwrap();
    age(&path);
    path
}

/// The files of `dir` named after a segment, with their sizes.
fn segment_files(dir: &Path) -> BTreeMap<String, u64> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .map(|e| (e.file_name().into_string().unwrap(), e))
        // before any size is read: the temp files of tantivy's atomic writes come and go
        .filter(|(name, _)| name.len() > 32 && name.bytes().take(32).all(|b| b.is_ascii_hexdigit()))
        .map(|(name, e)| (name, e.metadata().unwrap().len()))
        .collect()
}

fn segments_on_disk(dir: &Path) -> BTreeSet<String> {
    segment_files(dir)
        .into_keys()
        .map(|n| n[..32].to_string())
        .collect()
}

fn managed(dir: &Path) -> Vec<String> {
    serde_json::from_slice(&std::fs::read(dir.join(".managed.json")).unwrap()).unwrap()
}

fn set_managed(dir: &Path, files: &[String]) {
    std::fs::write(
        dir.join(".managed.json"),
        serde_json::to_vec(files).unwrap(),
    )
    .unwrap();
}

/// The files go when a writer opens, those of the same segment that `.managed.json` lists (and
/// tantivy collects) with them; the index keeps its files and hits.
#[test]
fn leftover_files_go_when_a_writer_opens() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    build(dir);
    let before = segment_files(dir);
    for part in PARTS {
        plant(dir, &format!("{LEFT}.{part}"));
    }
    let mut files = managed(dir);
    files.push(format!("{LEFT}.idx"));
    set_managed(dir, &files);
    let index = open(dir);
    let found = hits(&index, "alpha");
    assert_eq!(found.len(), 30);
    assert_eq!(
        segment_files(dir).len(),
        before.len() + PARTS.len(),
        "opening an index deletes nothing"
    );
    let w = index.writer(30_000_000, 1).unwrap();
    assert_eq!(segment_files(dir), before);
    drop(w);
    assert_eq!(hits(&index, "alpha"), found);
    drop(index);
    assert_eq!(hits(&open(dir), "alpha"), found);
}

/// The automatic writer (a full build's) cleans too.
#[test]
fn leftover_files_go_when_an_automatic_writer_opens() {
    let tmp = tempfile::tempdir().unwrap();
    build(tmp.path());
    let before = segment_files(tmp.path());
    plant(tmp.path(), &format!("{LEFT}.store"));
    let index = open(tmp.path());
    let w = index.writer_auto().unwrap();
    assert_eq!(segment_files(tmp.path()), before);
    drop(w);
    assert_eq!(hits(&index, "alpha").len(), 30);
}

/// Only exact names of segment files, directly in the folder.
#[test]
fn other_files_and_folders_stay() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    build(dir);
    let names = [
        "notes.store".to_string(),
        "books.fast".to_string(),
        "host.db".to_string(),
        LEFT.to_string(),
        format!("{LEFT}."),
        format!("{LEFT}.zip"),
        format!("{LEFT}.store.bak"),
        format!("{LEFT}.temp"),
        format!("{LEFT}.del"),
        format!("{LEFT}..del"),
        format!("{LEFT}.x1.del"),
        format!("{LEFT}.+1.del"),
        format!("{LEFT}.1.2.del"),
        format!("{LEFT}.STORE"),
        format!("x{LEFT}.store"),
        format!("{LEFT}0.store"),
        format!("{}.store", &LEFT[1..]),
        format!("{}.fast", LEFT.to_uppercase()),
        format!("{}g.fast", &LEFT[1..]),
        "01234567-89ab-cdef-0123-456789abcdef.store".to_string(),
    ];
    let mut kept: Vec<PathBuf> = names
        .iter()
        // Windows drops a name's last dot
        .filter(|n| !(cfg!(windows) && n.ends_with('.')))
        .map(|n| plant(dir, n))
        .collect();
    let sub = dir.join("backup");
    std::fs::create_dir(&sub).unwrap();
    kept.push(plant(&sub, &format!("{LEFT}.store")));
    // a folder named as a segment file
    let folder = dir.join(format!("{LEFT}.term"));
    std::fs::create_dir(&folder).unwrap();
    kept.push(plant(&folder, "inside"));
    // another id: `STORE` and `store` are one file on Windows
    let gone = plant(dir, &format!("{}.store", "e".repeat(32)));

    let index = open(dir);
    index.writer(30_000_000, 1).unwrap().merge_all().unwrap();
    assert!(!gone.exists(), "the cleanup ran");
    for path in kept {
        assert!(path.exists(), "{} was deleted", path.display());
    }
}

/// One file written just now keeps every file of its segment: a merge may still be writing it.
#[test]
fn a_young_file_keeps_its_whole_segment() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    build(dir);
    let old = plant(dir, &format!("{LEFT}.fast"));
    let young = dir.join(format!("{LEFT}.store"));
    std::fs::write(&young, b"being written").unwrap();
    // a time in the future tells nothing: kept
    let other = "f".repeat(32);
    let future = plant(dir, &format!("{other}.store"));
    let f = std::fs::OpenOptions::new()
        .write(true)
        .open(&future)
        .unwrap();
    f.set_modified(SystemTime::now() + Duration::from_secs(3600))
        .unwrap();
    drop(f);
    let index = open(dir);
    drop(index.writer(30_000_000, 1).unwrap());
    assert!(old.exists() && young.exists() && future.exists());
    age(&young);
    drop(index.writer(30_000_000, 1).unwrap());
    assert!(
        !old.exists() && !young.exists(),
        "the next writer deletes them"
    );
    assert!(future.exists());
}

/// On Windows a file some program has open stays, however old it looks.
#[cfg(windows)]
#[test]
fn an_open_file_keeps_its_whole_segment() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    build(dir);
    let closed = plant(dir, &format!("{LEFT}.fast"));
    let path = plant(dir, &format!("{LEFT}.store"));
    let held = std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap();
    let index = open(dir);
    drop(index.writer(30_000_000, 1).unwrap());
    assert!(closed.exists() && path.exists());
    drop(held);
    drop(index.writer(30_000_000, 1).unwrap());
    assert!(!closed.exists() && !path.exists());
}

/// A live segment missing from `.managed.json` stays; once a merge replaced it, it goes.
#[test]
fn a_live_segment_in_no_managed_list_stays_until_it_is_merged() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    build(dir);
    let before = segment_files(dir);
    for name in before.keys() {
        age(&dir.join(name));
    }
    set_managed(dir, &[]);
    let index = open(dir);
    let found = hits(&index, "alpha");
    let w = index.writer(30_000_000, 1).unwrap();
    assert_eq!(segment_files(dir), before);
    w.merge_all().unwrap();
    assert_eq!(segments_on_disk(dir).len(), 1);
    assert_eq!(hits(&index, "alpha"), found);
    drop(index);
    assert_eq!(hits(&open(dir), "alpha"), found);
}

/// A file another process registered after this index was opened (its list is the one on disk) stays.
#[test]
fn a_file_registered_on_disk_stays() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    build(dir);
    let index = open(dir);
    let listed = plant(dir, &format!("{LEFT}.store"));
    let same_segment = plant(dir, &format!("{LEFT}.fast"));
    let mut files = managed(dir);
    files.push(format!("{LEFT}.store"));
    set_managed(dir, &files);
    drop(index.writer(30_000_000, 1).unwrap());
    assert!(listed.exists() && same_segment.exists());
    // a list that cannot be read: nothing is deleted
    std::fs::write(dir.join(".managed.json"), b"half a li").unwrap();
    drop(index.writer(30_000_000, 1).unwrap());
    assert!(listed.exists() && same_segment.exists());
}

/// The files of a write not committed yet stay, however old: another handle's writer is refused
/// before it could clean, and the writer's own merge keeps them.
#[test]
fn the_files_of_an_uncommitted_write_stay() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    build(dir);
    let committed = segments_on_disk(dir);
    let index = open(dir);
    let mut w = index.writer(15_000_000, 1).unwrap();
    // until the indexing thread has a segment's files on disk
    let mut id = 1000u64;
    while segments_on_disk(dir) == committed {
        assert!(id < 500_000, "no segment was begun");
        let words: Vec<String> = (0..40).map(|k| format!("x{}", id * 40 + k)).collect();
        w.add(&line(id, format!("beta {}", words.join(" "))))
            .unwrap();
        id += 1;
    }
    for name in segment_files(dir).keys() {
        age(&dir.join(name));
    }
    let written = segments_on_disk(dir);
    assert!(open(dir).writer(15_000_000, 1).is_err());
    assert!(segments_on_disk(dir).is_superset(&written));
    w.merge_all().unwrap();
    assert_eq!(hits(&index, "beta").len() as u64, id - 1000);
    assert_eq!(hits(&index, "alpha").len(), 30);
    assert_eq!(segments_on_disk(dir).len(), 1);
}

/// The documents index has the same cleanup.
#[test]
fn a_documents_index_is_cleaned_too() {
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path();
    let spec = r#"{"fields":[{"name":"id","type":"u64","indexed":true,"fast":true},
        {"name":"ord","type":"u64","fast":true},{"name":"tags","type":"text","indexed":true}],
        "roles":{"key":"id","sort":"ord"}}"#;
    let add = |w: &mut DocWriter, id: u64| {
        w.add(&json!({"id": id, "ord": id, "tags": "red"})).unwrap();
        w.commit(None).unwrap();
    };
    {
        let index = DocIndex::create(dir, SchemaSpec::from_json(spec).unwrap()).unwrap();
        let mut w = index.writer(20_000_000, 1).unwrap();
        add(&mut w, 1);
        add(&mut w, 2);
    }
    let before = segment_files(dir);
    for part in PARTS {
        plant(dir, &format!("{LEFT}.{part}"));
    }
    let mut files = managed(dir);
    files.push(format!("{LEFT}.idx"));
    set_managed(dir, &files);
    let other = plant(dir, "notes.store");
    let index = DocIndex::open(dir).unwrap();
    let w = index.writer(20_000_000, 1).unwrap();
    assert_eq!(segment_files(dir), before);
    drop(w);
    assert_eq!(index.num_docs(), 2);
    drop(index);

    // live segments in no managed list: kept, then replaced by the merge
    for name in before.keys() {
        age(&dir.join(name));
    }
    set_managed(dir, &[]);
    let index = DocIndex::open(dir).unwrap();
    let mut w = index.writer(20_000_000, 1).unwrap();
    assert_eq!(segment_files(dir), before);
    w.merge_all().unwrap();
    assert_eq!(segments_on_disk(dir).len(), 1);
    // the writer works on: a delete and a commit
    let red: DocQuery =
        serde_json::from_value(json!({"type":"term","field":"id","value":1})).unwrap();
    w.delete(&red).unwrap();
    w.commit(None).unwrap();
    assert_eq!(index.num_docs(), 1);
    assert!(other.exists());
}
