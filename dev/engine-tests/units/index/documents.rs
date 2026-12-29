//! The tests of `seforim_engine::index::documents`, over the public API.

use seforim_engine::index::documents::*;
use seforim_engine::index::schema::SchemaSpec;
use seforim_engine::*;
use serde_json::json;

const SPEC: &str = r#"{"fields":[
    {"name":"id","type":"u64","indexed":true,"fast":true},
    {"name":"ord","type":"u64","fast":true},
    {"name":"delta","type":"i64","fast":true,"stored":true},
    {"name":"path","type":"text","indexed":true,"fast":true,"stored":true},
    {"name":"tags","type":"text","indexed":true},
    {"name":"seq","type":"text","indexed":true,"positions":true,"tokenizer":"whitespace"},
    {"name":"host","type":"text","indexed":true,"positions":true},
    {"name":"where","type":"facet"}],
    "roles":{"key":"id","sort":"ord"}}"#;

fn index() -> (tempfile::TempDir, DocIndex) {
    let dir = tempfile::tempdir().unwrap();
    let index = DocIndex::create(dir.path(), SchemaSpec::from_json(SPEC).unwrap()).unwrap();
    {
        let mut w = index.writer(20_000_000, 1).unwrap();
        // fed out of sort order on purpose
        w.add(&json!({"id":3,"ord":30,"delta":-5,"path":"c:\\books\\gamma.pdf","tags":["red","blue"],
            "seq":"one two one","where":"/lib/a",
            "host":{"text":"x","tokens":[{"text":"k1"},{"text":"k2","position":5}]}}))
            .unwrap();
        w.add(&json!({"id":1,"ord":10,"path":"c:\\books\\alpha.txt","tags":"red","seq":"two three","where":"/lib/b"}))
            .unwrap();
        w.add(&json!({"id":2,"ord":20,"delta":7,"path":"d:\\x\\beta.txt","tags":"green","seq":"three","where":"/other"}))
            .unwrap();
        w.commit(Some("stamp-1")).unwrap();
    }
    (dir, index)
}

/// A capped / ranked fuzzy query keeps Lucene's best terms over every
/// segment together, and `relative_similarity` drops terms of similarity <= 0.
#[test]
fn ranked_fuzzy_caps_once_over_all_segments() {
    let dir = tempfile::tempdir().unwrap();
    let index = DocIndex::create(dir.path(), SchemaSpec::from_json(SPEC).unwrap()).unwrap();
    let tags = ["abc", "abd", "abcd", "abce", "xbc", "ab", "a", "bac", "zzzz"];
    {
        let mut w = index.writer(20_000_000, 1).unwrap();
        for (i, tag) in tags.iter().enumerate() {
            w.add(&json!({"id": i as u64 + 1, "ord": i as u64, "tags": tag})).unwrap();
            w.commit(None).unwrap(); // one segment per document
        }
    }
    index.reload().unwrap();
    assert!(index.searcher().segment_readers().len() > 1);
    let fuzzy = |extra: serde_json::Value| {
        let mut q = json!({"type":"fuzzy","field":"tags","value":"abc","distance":2,"transposition":true});
        q.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let mut got = ids(&index, q);
        got.sort();
        got
    };
    // plain: every term within 2 edits ("a" too)
    assert_eq!(fuzzy(json!({})), [1, 2, 3, 4, 5, 6, 7, 8]);
    // Lucene's filter alone: "a" (2 edits, 1 char) has similarity < 0
    assert_eq!(fuzzy(json!({"expansion_rank":"relative_similarity"})), [1, 2, 3, 4, 5, 6, 8]);
    // 0 = uncapped
    assert_eq!(fuzzy(json!({"expansion_rank":"relative_similarity","max_expansions":0})), [1, 2, 3, 4, 5, 6, 8]);
    // a delete cannot rank (no searcher view): refused up front
    let ranked: DocQuery = serde_json::from_value(json!({"type":"bool","should":[{"type":"fuzzy","field":"tags",
        "value":"abc","distance":1,"max_expansions":3}]})).unwrap();
    assert!(index.writer(20_000_000, 1).unwrap().delete(&ranked).is_err());
    // a repeated field in a raw document: the last one wins
    let doc: InputDoc = rmp_like_repeated();
    assert_eq!(doc.0.len(), 1);
    assert!(matches!(doc.0[0].1[..], [InputValue::U64(2)]));
    // cap 3: "abc" (1.0), then the 0.667 ties by bytes: "abcd", "abce"
    assert_eq!(fuzzy(json!({"expansion_rank":"relative_similarity","max_expansions":3})), [1, 3, 4]);
    // edits order: "abc", then 1 edit shortest first ("ab"), then by bytes ("abd" < "bac" < "xbc")
    assert_eq!(fuzzy(json!({"max_expansions":3})), [1, 2, 6]);
    assert!(index
        .build_query(&serde_json::from_value(json!({"type":"fuzzy","field":"tags","value":"abc","distance":1,
            "prefix":true,"max_expansions":3})).unwrap())
        .is_err());
}

/// `{"id": 1, "id": 2}` as raw JSON text (a Value would already dedupe).
fn rmp_like_repeated() -> InputDoc {
    serde_json::from_str(r#"{"id": 1, "id": 2}"#).unwrap()
}

#[test]
fn a_cancelled_search_stops() {
    let (_dir, index) = index();
    let token = CancelToken::new();
    let all = DocQuery::All;
    assert_eq!(index.search_cancellable(&all, &MatchRequest::default(), Some(&token)).unwrap().addresses.len(), 3);
    token.cancel();
    assert!(matches!(index.search_cancellable(&all, &MatchRequest::default(), Some(&token)), Err(Error::Cancelled)));
}

fn numbers(m: &Matches, column: usize) -> Vec<Vec<u64>> {
    match &m.columns[column] {
        ColumnValues::Numbers(values) => values.rows(),
        other => panic!("{other:?}"),
    }
}

fn ids(index: &DocIndex, query: serde_json::Value) -> Vec<u64> {
    let query: DocQuery = serde_json::from_value(query).unwrap();
    let request = MatchRequest { fast: vec!["id".into()], ..Default::default() };
    match &index.search(&query, &request).unwrap().columns[0] {
        ColumnValues::Numbers(values) => values.rows().iter().map(|v| v[0]).collect(),
        other => panic!("{other:?}"),
    }
}

/// The same documents added as a compact batch and as wire documents index alike.
#[test]
fn batch_and_wire_documents_index_alike() {
    use batch_encode::{batch, V};
    let wire_dir = tempfile::tempdir().unwrap();
    let wire = DocIndex::create(wire_dir.path(), SchemaSpec::from_json(SPEC).unwrap()).unwrap();
    {
        let mut w = wire.writer(20_000_000, 1).unwrap();
        w.add(&json!({"id":3,"ord":30,"delta":-5,"path":"c:\\books\\gamma.pdf","tags":["red","blue"],
            "seq":"one two one","where":"/lib/a","host":{"text":"x","tokens":[{"text":"k1"},{"text":"k2"},{"text":"k1"}]}}))
            .unwrap();
        w.add(&json!({"id":1,"ord":10,"path":"c:\\books\\alpha.txt","tags":"red","seq":"two three","where":"/lib/b"}))
            .unwrap();
        w.commit(None).unwrap();
    }
    let batch_dir = tempfile::tempdir().unwrap();
    let batched = DocIndex::create(batch_dir.path(), SchemaSpec::from_json(SPEC).unwrap()).unwrap();
    {
        let mut w = batched.writer(20_000_000, 1).unwrap();
        let bytes = batch(&[
            vec![
                ("id", V::U(3)),
                ("ord", V::U(30)),
                ("delta", V::I(-5)),
                ("path", V::S("c:\\books\\gamma.pdf")),
                ("tags", V::S("red")),
                ("tags", V::S("blue")),
                ("seq", V::S("one two one")),
                ("where", V::S("/lib/a")),
                ("host", V::T("x", &["k1", "k2", "k1"])),
            ],
            vec![
                ("id", V::U(1)),
                ("ord", V::U(10)),
                ("path", V::S("c:\\books\\alpha.txt")),
                ("tags", V::S("red")),
                ("seq", V::S("two three")),
                ("where", V::S("/lib/b")),
            ],
        ]);
        assert_eq!(w.add_batch(&bytes).unwrap(), 2);
        w.commit(None).unwrap();
        // a damaged batch is refused and adds nothing (decoded whole before any add)
        assert!(w.add_batch(&bytes[..bytes.len() - 1]).is_err());
        assert!(w.add_batch(b"XXXX").is_err());
        w.commit(None).unwrap();
    }
    assert_eq!(wire.num_docs(), batched.num_docs());
    for q in [
        json!({"type":"all"}),
        json!({"type":"term","field":"tags","value":"blue"}),
        json!({"type":"term","field":"tags","value":"red"}),
        json!({"type":"term","field":"where","value":"/lib"}),
        json!({"type":"range","field":"delta","max":0}),
        json!({"type":"prefix","field":"path","value":"c:\\books\\g"}),
        json!({"type":"term","field":"seq","value":"one"}),
        json!({"type":"term","field":"host","value":"k2"}),
    ] {
        assert_eq!(ids(&wire, q.clone()), ids(&batched, q.clone()), "{q}");
    }
}

#[test]
fn every_query_kind_matches_in_sort_order() {
    let (_dir, index) = index();
    assert_eq!(index.num_docs(), 3);
    assert_eq!(index.committed_payload().unwrap().as_deref(), Some("stamp-1"));
    assert_eq!(ids(&index, json!({"type":"all"})), [1, 2, 3]);
    assert_eq!(ids(&index, json!({"type":"term","field":"tags","value":"red"})), [1, 3]);
    assert_eq!(ids(&index, json!({"type":"term","field":"id","value":2})), [2]);
    assert_eq!(ids(&index, json!({"type":"terms","field":"tags","values":["green","blue"]})), [2, 3]);
    assert_eq!(ids(&index, json!({"type":"prefix","field":"path","value":"c:\\books\\"})), [1, 3]);
    assert_eq!(ids(&index, json!({"type":"wildcard","field":"path","pattern":"*.txt"})), [1, 2]);
    assert_eq!(ids(&index, json!({"type":"wildcard","field":"path","pattern":"?:\\\\books\\\\*a.*"})), [1, 3]);
    assert_eq!(ids(&index, json!({"type":"regex","field":"path","pattern":".*(alpha|beta).*"})), [1, 2]);
    assert_eq!(ids(&index, json!({"type":"fuzzy","field":"tags","value":"gren","distance":1})), [2]);
    assert_eq!(ids(&index, json!({"type":"range","field":"ord","min":15})), [2, 3]);
    assert_eq!(ids(&index, json!({"type":"range","field":"ord","min":10,"max":20})), [1, 2]);
    assert_eq!(ids(&index, json!({"type":"term","field":"where","value":"/lib"})), [1, 3]);
    assert_eq!(ids(&index, json!({"type":"term","field":"host","value":"k2"})), [3]);
    assert_eq!(
        ids(
            &index,
            json!({"type":"bool","must":[{"type":"term","field":"tags","value":"red"}],
                "must_not":[{"type":"term","field":"seq","value":"three"}]})
        ),
        [3]
    );
    assert_eq!(ids(&index, json!({"type":"bool","must_not":[{"type":"term","field":"id","value":1}]})), [2, 3]);
    assert_eq!(
        ids(
            &index,
            json!({"type":"bool","should":[{"type":"term","field":"id","value":1},{"type":"term","field":"id","value":3}]})
        ),
        [1, 3]
    );
}

#[test]
fn matches_carry_columns_positions_scores_and_stored_fields() {
    let (_dir, index) = index();
    let query: DocQuery = serde_json::from_value(json!({"type":"bool","should":[
        {"type":"const","score":2.0,"query":{"type":"term","field":"seq","value":"one"}},
        {"type":"const","score":0.5,"query":{"type":"all"}}]}))
    .unwrap();
    let request: MatchRequest = serde_json::from_value(json!({
        "fast":["id","delta","path"],
        "positions":[{"field":"seq","value":"one"},{"field":"host","value":"k2"},{"field":"tags","value":"red"}],
        "scores":true}))
    .unwrap();
    let m = index.search(&query, &request).unwrap();
    assert_eq!(m.addresses.len(), 3);
    assert_eq!(numbers(&m, 0), [vec![1], vec![2], vec![3]]);
    assert_eq!(numbers(&m, 1), [vec![], vec![7], vec![(-5i64) as u64]]);
    assert_eq!(
        m.columns[2],
        ColumnValues::Strings(vec![
            vec!["c:\\books\\alpha.txt".into()],
            vec!["d:\\x\\beta.txt".into()],
            vec!["c:\\books\\gamma.pdf".into()]
        ])
    );
    assert_eq!(m.positions[0].rows(), [vec![], vec![], vec![0, 2]]);
    assert_eq!(m.positions[1].rows(), [vec![], vec![], vec![5]]);
    assert_eq!(m.positions[2].rows(), [vec![0], vec![], vec![0]]);
    assert_eq!(m.scores, [0.5, 0.5, 2.5]);
    let doc = index.document(&m, m.addresses[2]).unwrap();
    assert_eq!(doc, json!({"delta":[-5],"path":["c:\\books\\gamma.pdf"]}));
}

#[test]
fn terms_are_listed_by_prefix_with_their_document_counts() {
    let (_dir, index) = index();
    assert_eq!(index.terms("seq", "t", 0).unwrap(), [("three".to_string(), 2), ("two".to_string(), 2)]);
    assert_eq!(index.terms("seq", "", 1).unwrap(), [("one".to_string(), 1)]);
    assert!(index.terms("ord", "", 0).is_err());
}

#[test]
fn delete_by_query_and_reopen() {
    let (dir, index) = index();
    {
        let mut w = index.writer(20_000_000, 1).unwrap();
        w.delete(&serde_json::from_value(json!({"type":"prefix","field":"path","value":"c:"})).unwrap()).unwrap();
        w.add(&json!({"id":9,"ord":5,"path":"e:\\new","tags":"red"})).unwrap();
        w.commit(None).unwrap();
    }
    assert_eq!(ids(&index, json!({"type":"all"})).iter().copied().collect::<std::collections::BTreeSet<_>>(), [2, 9].into());
    drop(index);
    let index = DocIndex::open(dir.path()).unwrap();
    assert_eq!(index.num_docs(), 2);
    {
        let mut w = index.writer(20_000_000, 1).unwrap();
        w.delete(&DocQuery::All).unwrap();
        w.commit(None).unwrap();
    }
    assert_eq!(index.num_docs(), 0);
}

/// `all` deletes what was added before it and nothing after it, whatever else the writer did
/// before: other deletes (in this commit or an earlier one) or adds (issue #106 items 8, 9).
#[test]
fn delete_all_applies_to_what_came_before_it() {
    let one = |id: u64| serde_json::from_value::<DocQuery>(json!({"type":"term","field":"id","value":id})).unwrap();
    let doc = |id: u64| json!({"id":id,"ord":id,"path":format!("p{id}")});
    let left = |index: &DocIndex| ids(index, json!({"type":"all"})).into_iter().collect::<std::collections::BTreeSet<_>>();

    // after other deletes of the same commit
    let (_dir, index) = index();
    let mut w = index.writer(20_000_000, 1).unwrap();
    w.delete(&one(1)).unwrap();
    w.delete(&one(2)).unwrap();
    w.delete(&DocQuery::All).unwrap();
    w.add(&doc(2)).unwrap();
    w.commit(None).unwrap();
    assert_eq!(left(&index), [2].into());
    assert_eq!(index.num_docs(), 1);

    // after the deletes of the writer's earlier commit
    w.delete(&one(5)).unwrap();
    w.delete(&one(6)).unwrap();
    w.commit(None).unwrap();
    w.delete(&DocQuery::All).unwrap();
    w.add(&doc(5)).unwrap();
    w.commit(None).unwrap();
    assert_eq!(left(&index), [5].into());

    // after an add of the same commit
    w.add(&doc(7)).unwrap();
    w.delete(&DocQuery::All).unwrap();
    w.add(&doc(8)).unwrap();
    w.commit(None).unwrap();
    assert_eq!(left(&index), [8].into());

    // rolled back: nothing is deleted
    w.delete(&DocQuery::All).unwrap();
    w.rollback().unwrap();
    w.commit(None).unwrap();
    assert_eq!(left(&index), [8].into());
}

#[test]
fn wrong_requests_are_refused() {
    let (_dir, index) = index();
    let q = |v: serde_json::Value| index.build_query(&serde_json::from_value(v).unwrap()).map(|_| ());
    assert!(q(json!({"type":"term","field":"nope","value":1})).is_err());
    assert!(q(json!({"type":"term","field":"ord","value":1})).is_err());
    assert!(q(json!({"type":"term","field":"id","value":"x"})).is_err());
    assert!(q(json!({"type":"prefix","field":"id","value":"1"})).is_err());
    assert!(q(json!({"type":"fuzzy","field":"tags","value":"a","distance":3})).is_err());
    assert!(q(json!({"type":"range","field":"ord"})).is_err());
    let mut w = index.writer(20_000_000, 1).unwrap();
    assert!(w.add(&json!({"id":"x"})).is_err());
    assert!(w.add(&json!({"nope":1})).is_err());
    assert!(w.add(&json!([1])).is_err());
}

/// A `terms` query of few values and of many matches the same way, each match with one score.
#[test]
fn terms_of_few_and_of_many_values() {
    let dir = tempfile::tempdir().unwrap();
    let spec = r#"{"fields":[{"name":"n","type":"u64","indexed":true,"fast":true},
        {"name":"w","type":"text","indexed":true}],"roles":{"key":"n","sort":"n"}}"#;
    let index = DocIndex::create(dir.path(), SchemaSpec::from_json(spec).unwrap()).unwrap();
    let mut w = index.writer(20_000_000, 1).unwrap();
    // word 0 and "all" in every document, the other words in ever fewer
    let holds = |n: u64, word: u64| n % (word * word + 1) == word;
    for n in 0..9000u64 {
        let words = (0..40).filter(|&word| holds(n, word)).map(|word| format!("t{word}"));
        w.add(&json!({"n":n,"w":words.chain(["all".to_string()]).collect::<Vec<_>>()})).unwrap();
    }
    w.commit(None).unwrap();
    drop(w);
    index.reload().unwrap();
    let term = |word: &str| json!({"type":"term","field":"w","value":word});
    for words in [vec![], vec![3], vec![5, 5, 7], (1..17).collect(), (1..18).collect(), (0..40).collect::<Vec<u64>>()] {
        let values: Vec<_> = words.iter().map(|word| format!("t{word}")).collect();
        let terms = json!({"type":"terms","field":"w","values":values});
        let any = |n: &u64| words.iter().any(|&word| holds(*n, word));
        let few = |n: &u64| any(n) && holds(*n, 6);
        let narrowed = json!({"type":"const","score":1.0,"query":{"type":"bool","must":[terms, term("t6")]}});
        let boosted = json!({"type":"boost","query":terms,"boost":2.0});
        let without = json!({"type":"const","score":1.0,"query":{"type":"bool","must":[term("all")],"must_not":[terms]}});
        let every = |is: &dyn Fn(&u64) -> bool| (0..9000u64).filter(is).collect::<Vec<_>>();
        for (query, want, score) in [
            (&terms, every(&any), 1.0),
            (&narrowed, every(&few), 1.0),
            (&boosted, every(&any), 2.0),
            (&without, every(&|n| !any(n)), 1.0),
        ] {
            let request = serde_json::from_value(json!({"fast":["n"],"scores":true})).unwrap();
            let m = index.search(&serde_json::from_value(query.clone()).unwrap(), &request).unwrap();
            let got: Vec<u64> = numbers(&m, 0).into_iter().map(|n| n[0]).collect();
            assert_eq!(got, want, "{query}");
            assert!(m.scores.iter().all(|&s| s == score), "{query}");
        }
    }
}

/// Flag bits equal running each sub-query as its own search, past 64 queries,
/// on several segments, with deleted documents skipped.
#[test]
fn flag_bits_equal_separate_searches() {
    let dir = tempfile::tempdir().unwrap();
    let spec = r#"{"fields":[{"name":"n","type":"u64","indexed":true,"fast":true},
        {"name":"w","type":"text","indexed":true}]}"#;
    let index = DocIndex::create(dir.path(), SchemaSpec::from_json(spec).unwrap()).unwrap();
    let mut w = index.writer(20_000_000, 1).unwrap();
    for seg in 0..3u64 {
        for i in 0..120u64 {
            let n = seg * 1000 + i;
            let words: Vec<String> = (0..12u64).filter(|t| (n + t) % (t + 2) == 0).map(|t| format!("t{t}x")).collect();
            w.add(&json!({"n":n,"w":words})).unwrap();
        }
        w.commit(None).unwrap();
    }
    w.delete(&serde_json::from_value(json!({"type":"term","field":"n","value":2005})).unwrap()).unwrap();
    w.commit(None).unwrap();
    drop(w);
    index.reload().unwrap();
    let mut flags: Vec<serde_json::Value> = Vec::new();
    for t in 0..12 {
        flags.push(json!({"type":"term","field":"w","value":format!("t{t}x")}));
        flags.push(json!({"type":"wildcard","field":"w","pattern":format!("*{t}x")}));
        flags.push(json!({"type":"bool","must":[{"type":"term","field":"w","value":format!("t{t}x")}],
            "must_not":[{"type":"term","field":"w","value":"t1x"}]}));
        flags.push(json!({"type":"range","field":"n","min":t * 100,"max":t * 100 + 1500}));
        flags.push(json!({"type":"prefix","field":"w","value":format!("t{}", t % 3)}));
        flags.push(json!({"type":"bool","should":[{"type":"term","field":"w","value":"t2x"},
            {"type":"term","field":"w","value":format!("t{t}x")}]}));
    }
    assert_eq!(flags.len(), 72);
    let main: DocQuery = serde_json::from_value(json!({"type":"range","field":"n","min":50,"max":2100})).unwrap();
    let request: MatchRequest = serde_json::from_value(json!({"flags": flags})).unwrap();
    let m = index.search(&main, &request).unwrap();
    assert_eq!(m.flag_words, 2);
    assert_eq!(m.flags.len(), m.addresses.len() * 2);
    for (f, q) in flags.iter().enumerate() {
        let alone = index.search(&serde_json::from_value(q.clone()).unwrap(), &MatchRequest::default()).unwrap();
        let set: std::collections::HashSet<u64> = alone.addresses.into_iter().collect();
        for (i, a) in m.addresses.iter().enumerate() {
            let bit = m.flags[i * 2 + f / 64] >> (f % 64) & 1 == 1;
            assert_eq!(bit, set.contains(a), "match {i} flag {f}");
        }
    }
    let none = index.search(&main, &MatchRequest::default()).unwrap();
    assert_eq!((none.flag_words, none.flags.len()), (0, 0));
}

/// Presence bits equal the positions' "holds the term" answer, past 64 terms,
/// on several segments, with deleted documents skipped.
#[test]
fn presence_bits_equal_positions() {
    let dir = tempfile::tempdir().unwrap();
    let spec = r#"{"fields":[{"name":"n","type":"u64","indexed":true,"fast":true},
        {"name":"w","type":"text","indexed":true},
        {"name":"p","type":"text","indexed":true,"positions":true,"tokenizer":"whitespace"}]}"#;
    let index = DocIndex::create(dir.path(), SchemaSpec::from_json(spec).unwrap()).unwrap();
    let mut w = index.writer(20_000_000, 1).unwrap();
    for seg in 0..3u64 {
        for i in 0..150u64 {
            let n = seg * 1000 + i;
            let words: Vec<String> = (0..70u64).filter(|t| (n + t) % (t % 5 + 2) == 0).map(|t| format!("t{t}")).collect();
            w.add(&json!({"n":n,"w":words,"p":words.join(" ")})).unwrap();
        }
        w.commit(None).unwrap();
    }
    w.delete(&serde_json::from_value(json!({"type":"term","field":"n","value":1003})).unwrap()).unwrap();
    w.commit(None).unwrap();
    drop(w);
    index.reload().unwrap();
    let terms: Vec<serde_json::Value> = (0..70)
        .map(|t| json!({"field": if t % 2 == 0 { "w" } else { "p" }, "value": format!("t{t}")}))
        .chain([json!({"field":"w","value":"absent"})])
        .collect();
    let request: MatchRequest = serde_json::from_value(json!({"positions": terms, "presence": terms})).unwrap();
    let m = index.search(&DocQuery::All, &request).unwrap();
    assert_eq!(m.addresses.len(), 449);
    assert_eq!(m.presence_words, 2);
    assert_eq!(m.presence.len(), 449 * 2);
    for i in 0..m.addresses.len() {
        for (t, per_match) in m.positions.iter().enumerate() {
            let bit = m.presence[i * 2 + t / 64] >> (t % 64) & 1 == 1;
            assert_eq!(bit, per_match.counts[i] > 0, "match {i} term {t}");
        }
    }
    // none asked: nothing returned
    let none = index.search(&DocQuery::All, &MatchRequest::default()).unwrap();
    assert_eq!((none.presence_words, none.presence.len()), (0, 0));
}

/// The batched dictionary decode of text and bytes columns gives what a lookup
/// per ordinal gives, on several segments, with many values per document and
/// values shared between documents and segments.
#[test]
fn text_and_bytes_columns_equal_lookups_per_ordinal() {
    let dir = tempfile::tempdir().unwrap();
    let spec = r#"{"fields":[{"name":"n","type":"u64","indexed":true,"fast":true},
        {"name":"k","type":"text","indexed":true,"fast":true},
        {"name":"b","type":"bytes","fast":true}]}"#;
    let index = DocIndex::create(dir.path(), SchemaSpec::from_json(spec).unwrap()).unwrap();
    let mut w = index.writer(20_000_000, 1).unwrap();
    let b64 = |s: &str| seforim_engine::base64::encode(s.as_bytes());
    for seg in 0..3u64 {
        for i in 0..400u64 {
            let n = seg * 1000 + i;
            let mut k = vec![format!("c:\\shared\\{}", i % 7), format!("own {n}")];
            if i % 3 == 0 {
                k.push(format!("c:\\shared\\{}", (i + 1) % 7));
            }
            let doc = if i % 11 == 0 {
                json!({"n":n}) // no column values at all
            } else {
                json!({"n":n,"k":k,"b":[b64(&format!("x{}", i % 5)), b64(&format!("y{n}"))]})
            };
            w.add(&doc).unwrap();
        }
        w.commit(None).unwrap(); // one segment per round
    }
    drop(w);
    index.reload().unwrap();
    let searcher = index.searcher();
    assert_eq!(searcher.segment_readers().len(), 3);
    let request: MatchRequest = serde_json::from_value(json!({"fast":["k","b"]})).unwrap();
    let matches = index.search(&DocQuery::All, &request).unwrap();
    let (ColumnValues::Strings(strings), ColumnValues::Bytes(bytes)) =
        (&matches.columns[0], &matches.columns[1])
    else {
        panic!("column kinds");
    };
    assert_eq!(strings.len(), 1200);
    for (i, &address) in matches.addresses.iter().enumerate() {
        let segment = &searcher.segment_readers()[(address >> 32) as usize];
        let doc = address as u32;
        let str_col = segment.fast_fields().str("k").unwrap().unwrap();
        let want: Vec<String> = str_col
            .term_ords(doc)
            .map(|o| {
                let mut s = String::new();
                str_col.ord_to_str(o, &mut s).unwrap();
                s
            })
            .collect();
        assert_eq!(strings[i], want, "text column, match {i}");
        let bytes_col = segment.fast_fields().bytes("b").unwrap().unwrap();
        let want: Vec<Vec<u8>> = bytes_col
            .term_ords(doc)
            .map(|o| {
                let mut b = Vec::new();
                bytes_col.ord_to_bytes(o, &mut b).unwrap();
                b
            })
            .collect();
        assert_eq!(bytes[i], want, "bytes column, match {i}");
    }
    assert!(strings.iter().any(|v| v.len() == 3) && strings.iter().any(|v| v.is_empty()));
}

#[test]
fn odd_characters_newlines_many_values_and_unordered_tokens() {
    let dir = tempfile::tempdir().unwrap();
    let spec = r#"{"fields":[{"name":"n","type":"u64","fast":true},
        {"name":"k","type":"text","indexed":true,"fast":true},
        {"name":"t","type":"text","indexed":true,"positions":true}]}"#;
    let index = DocIndex::create(dir.path(), SchemaSpec::from_json(spec).unwrap()).unwrap();
    let mut w = index.writer(20_000_000, 1).unwrap();
    w.add(&json!({"n":[4,9],"k":["a<b\u{5be}c","x\ny"],
        "t":{"tokens":[{"text":"zz","position":7},{"text":"aa","position":2},{"text":"zz","position":2}]}}))
        .unwrap();
    assert!(w.add(&json!({"k":{"tokens":[{"text":"a"}]}})).is_err());
    w.commit(None).unwrap();
    w.merge_all().unwrap();
    drop(w);
    let run = |q: serde_json::Value| {
        let request: MatchRequest =
            serde_json::from_value(json!({"fast":["n","k"],"positions":[{"field":"t","value":"zz"}]})).unwrap();
        index.search(&serde_json::from_value(q).unwrap(), &request).unwrap()
    };
    for q in [
        json!({"type":"prefix","field":"k","value":"a<b\u{5be}"}),
        json!({"type":"wildcard","field":"k","pattern":"*<b\u{5be}?"}),
        json!({"type":"wildcard","field":"k","pattern":"x*y"}),
        json!({"type":"prefix","field":"k","value":"x"}),
    ] {
        assert_eq!(run(q.clone()).addresses.len(), 1, "{q}");
    }
    let m = run(json!({"type":"all"}));
    assert_eq!(numbers(&m, 0), [vec![4, 9]]);
    assert_eq!(m.columns[1], ColumnValues::Strings(vec![vec!["a<b\u{5be}c".into(), "x\ny".into()]]));
    assert_eq!(m.positions[0].rows(), [vec![2, 7]]);
    assert!(DocIndex::create(
        dir.path(),
        SchemaSpec::from_json(r#"{"fields":[{"name":"k","type":"text","indexed":true,"tokenizer":"nope"}]}"#).unwrap()
    )
    .is_err());
    assert_eq!(DocIndex::open(dir.path()).unwrap().num_docs(), 1);
}

/// A writer of the compact batch layout `DocWriter::add_batch` reads (the hosts
/// have their own).
mod batch_encode {
    use std::collections::HashMap;

    pub enum V<'a> {
        U(u64),
        I(i64),
        S(&'a str),
        T(&'a str, &'a [&'a str]),
    }

    pub fn batch(docs: &[Vec<(&str, V)>]) -> Vec<u8> {
        let mut strings: Vec<String> = Vec::new();
        let mut ids: HashMap<String, u64> = HashMap::new();
        let mut sid = |s: &str, strings: &mut Vec<String>| -> u64 {
            *ids.entry(s.to_owned()).or_insert_with(|| {
                strings.push(s.to_owned());
                strings.len() as u64 - 1
            })
        };
        let mut fields: Vec<u64> = Vec::new();
        let mut field_ids: HashMap<String, u64> = HashMap::new();
        let mut body = Vec::new();
        for doc in docs {
            varint(&mut body, doc.len() as u64);
            for (name, value) in doc {
                let f = match field_ids.get(*name) {
                    Some(&f) => f,
                    None => {
                        let s = sid(name, &mut strings);
                        fields.push(s);
                        field_ids.insert(name.to_string(), fields.len() as u64 - 1);
                        fields.len() as u64 - 1
                    }
                };
                varint(&mut body, f);
                match value {
                    V::U(v) => {
                        body.push(0);
                        varint(&mut body, *v);
                    }
                    V::I(v) => {
                        body.push(1);
                        varint(&mut body, ((*v << 1) ^ (*v >> 63)) as u64);
                    }
                    V::S(s) => {
                        body.push(3);
                        let id = sid(s, &mut strings);
                        varint(&mut body, id);
                    }
                    V::T(text, tokens) => {
                        body.push(4);
                        let id = sid(text, &mut strings);
                        varint(&mut body, id);
                        varint(&mut body, tokens.len() as u64);
                        for t in tokens.iter() {
                            let id = sid(t, &mut strings);
                            varint(&mut body, id);
                        }
                    }
                }
            }
        }
        let mut out = b"SDB1".to_vec();
        varint(&mut out, strings.len() as u64);
        for s in &strings {
            varint(&mut out, s.len() as u64);
            out.extend_from_slice(s.as_bytes());
        }
        varint(&mut out, fields.len() as u64);
        for f in &fields {
            varint(&mut out, *f);
        }
        varint(&mut out, docs.len() as u64);
        out.extend_from_slice(&body);
        out
    }

    fn varint(out: &mut Vec<u8>, mut v: u64) {
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }
}

/// Multi-byte varints and negative (zigzag) values in a batch decode to the
/// values a wire document gives; a batch cut inside a varint is refused.
#[test]
fn batch_varints_and_zigzag_values_decode() {
    use batch_encode::{batch, V};
    let dir = tempfile::tempdir().unwrap();
    let index = DocIndex::create(dir.path(), SchemaSpec::from_json(SPEC).unwrap()).unwrap();
    {
        let mut w = index.writer(20_000_000, 1).unwrap();
        let bytes = batch(&[vec![("id", V::U(300)), ("ord", V::U(70_000)), ("delta", V::I(-2))]]);
        assert_eq!(w.add_batch(&bytes).unwrap(), 1);
        w.add(&json!({"id":5,"ord":1,"delta":2})).unwrap();
        w.commit(None).unwrap();
        assert!(w.add_batch(&[0x80]).is_err());
    }
    index.reload().unwrap();
    assert_eq!(ids(&index, json!({"type":"term","field":"id","value":300})), [300]);
    assert_eq!(ids(&index, json!({"type":"range","field":"ord","min":70_000,"max":70_000})), [300]);
    assert_eq!(ids(&index, json!({"type":"range","field":"delta","min":-2,"max":-2})), [300]);
    assert_eq!(ids(&index, json!({"type":"range","field":"delta","min":0})), [5]);
}

/// The order of a search, against the same rules worked out from the documents themselves.
mod ordered {
    use super::*;
    use std::collections::BTreeSet;

    const SPEC: &str = r#"{"fields":[
        {"name":"id","type":"u64","indexed":true,"fast":true},
        {"name":"ord","type":"u64","fast":true},
        {"name":"level","type":"u64","fast":true},
        {"name":"delta","type":"i64","fast":true},
        {"name":"ratio","type":"f64","fast":true},
        {"name":"marks","type":"u64","fast":true},
        {"name":"name","type":"text","indexed":true,"fast":true},
        {"name":"key","type":"bytes","fast":true},
        {"name":"own","type":"u64","fast":true},
        {"name":"tags","type":"text","indexed":true},
        {"name":"seq","type":"text","indexed":true,"positions":true,"tokenizer":"whitespace"}],
        "roles":{"key":"id","sort":"ord"}}"#;

    const WORDS: [&str; 6] = ["a", "b", "c", "d", "e", "f"];

    struct Random(u64);

    impl Random {
        fn below(&mut self, n: u64) -> u64 {
            self.0 = self.0.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
            (self.0 >> 33) % n
        }

        /// `least` to `most` numbers below `of`.
        fn some(&mut self, least: u64, most: u64, of: usize) -> Vec<usize> {
            (0..least + self.below(most - least + 1)).map(|_| self.below(of as u64) as usize).collect()
        }
    }

    struct Doc {
        level: u64,
        delta: Option<i64>,
        ratio: f64,
        marks: Vec<u64>,
        name: Option<String>,
        key: Vec<u8>,
        words: Vec<&'static str>,
    }

    impl Doc {
        fn holds(&self, word: &str) -> bool {
            self.words.contains(&word)
        }

        fn different(&self) -> BTreeSet<&str> {
            self.words.iter().copied().collect()
        }

        /// (words found, in order, span), every stretch of the text tried.
        fn closeness(&self, words: &[&str]) -> (usize, bool, usize) {
            let mut different: Vec<&str> = Vec::new();
            for w in words.iter().filter(|w| self.holds(w)) {
                if !different.contains(w) {
                    different.push(w);
                }
            }
            let mut from = 0;
            let in_order = words.iter().filter(|w| self.holds(w)).all(|w| {
                match self.words[from..].iter().position(|x| x == w) {
                    Some(at) => {
                        from += at + 1;
                        true
                    }
                    None => false,
                }
            });
            let mut span = usize::MAX;
            for first in 0..self.words.len() {
                for last in first..self.words.len() {
                    if different.iter().all(|w| self.words[first..=last].contains(w)) {
                        span = span.min(last - first);
                    }
                }
            }
            (different.len(), in_order, span)
        }
    }

    /// Documents in `commits` segments, one in nine deleted.
    fn documents(seed: u64, count: u64, commits: u64) -> (tempfile::TempDir, DocIndex, Vec<Doc>) {
        let mut random = Random(seed);
        let dir = tempfile::tempdir().unwrap();
        let index = DocIndex::create(dir.path(), SchemaSpec::from_json(SPEC).unwrap()).unwrap();
        let mut docs = Vec::new();
        let mut writer = index.writer(20_000_000, 1).unwrap();
        for id in 0..count {
            let doc = Doc {
                level: random.below(4),
                delta: (random.below(5) > 0).then(|| random.below(7) as i64 - 3),
                ratio: random.below(5) as f64 - 2.5,
                marks: (0..random.below(3)).map(|_| random.below(5)).collect(),
                name: (random.below(6) > 0).then(|| format!("n{}", random.below(9))),
                key: vec![random.below(3) as u8 * 100, random.below(3) as u8],
                words: (0..random.below(7)).map(|_| WORDS[random.below(6) as usize]).collect(),
            };
            let mut fields = json!({"id": id, "ord": random.below(1000), "level": doc.level, "ratio": doc.ratio,
                "marks": doc.marks, "key": seforim_engine::base64::encode(&doc.key), "own": doc.different().len(),
                "tags": doc.words, "seq": doc.words.join(" ")});
            if let Some(delta) = doc.delta {
                fields["delta"] = json!(delta);
            }
            if let Some(name) = &doc.name {
                fields["name"] = json!(name);
            }
            writer.add(&fields).unwrap();
            docs.push(doc);
            if (id + 1) % count.div_ceil(commits) == 0 {
                writer.commit(None).unwrap();
            }
        }
        writer.commit(None).unwrap();
        for id in (0..count).step_by(9) {
            writer.delete(&serde_json::from_value(json!({"type":"term","field":"id","value":id})).unwrap()).unwrap();
        }
        writer.commit(None).unwrap();
        drop(writer);
        index.reload().unwrap();
        (dir, index, docs)
    }

    fn found(index: &DocIndex, query: &serde_json::Value, order: Option<&serde_json::Value>) -> Vec<u64> {
        let mut request = json!({"fast": ["id"]});
        if let Some(order) = order {
            request["order"] = order.clone();
        }
        let query = serde_json::from_value(query.clone()).unwrap();
        let matches = index.search(&query, &serde_json::from_value(request).unwrap()).unwrap();
        numbers(&matches, 0).into_iter().map(|v| v[0]).collect()
    }

    fn term(field: &str, value: impl Into<serde_json::Value>) -> serde_json::Value {
        json!({"type": "term", "field": field, "value": value.into()})
    }

    /// Smaller = first.
    type Rule = Box<dyn Fn(&Doc) -> Vec<i64>>;

    fn rule(rule: impl Fn(&Doc) -> Vec<i64> + 'static) -> Rule {
        Box::new(rule)
    }

    fn flag(held: bool) -> i64 {
        i64::from(!held)
    }

    /// (found, in order, span), smaller = first; none found: as a row the step does not tell apart.
    fn closest((found, in_order, span): (usize, bool, usize)) -> Vec<i64> {
        match found {
            0 => vec![0],
            _ => vec![-(found as i64), flag(in_order), span as i64],
        }
    }

    fn close(d: &Doc, words: &[&str]) -> Vec<i64> {
        closest(d.closeness(words))
    }

    fn in_order(d: &Doc) -> bool {
        d.closeness(if d.level == 1 { &["a", "b"] } else { &["c", "b", "c"] }).1
    }

    fn compound() -> serde_json::Value {
        json!({"type":"bool","should":[{"type":"bool","must":[term("seq", "a"), term("seq", "b")]}, term("tags", "f")]})
    }

    fn is_compound(d: &Doc) -> bool {
        (d.holds("a") && d.holds("b")) || d.holds("f")
    }

    /// A step as the host sends it, and the same rule on a document.
    fn steps() -> Vec<(serde_json::Value, Rule)> {
        let sets = [vec!["a", "b"], vec!["c"], vec!["b", "d"]];
        let words = |d: &Doc| -> i64 {
            let often = |set: &[&str], wanted: usize| d.words.iter().filter(|w| set.contains(w)).count().min(wanted) as i64;
            -(often(&["a", "b"], 1) + often(&["c"], 2) + often(&["b", "d"], 3))
        };
        let covered = |d: &Doc| !d.words.is_empty() && d.different().iter().all(|w| ["a", "c", "e"].contains(w));
        let name = |d: &Doc| d.name.as_ref().map(|n| n[1..].parse::<i64>().unwrap());
        vec![
            (json!({"by":"first_of","queries":[term("seq", "a")]}), rule(move |d| vec![flag(d.holds("a"))])),
            (
                json!({"by":"first_of","queries":[
                    {"type":"bool","must":[term("level", 0), term("tags", "b")]},
                    term("level", 0),
                    {"type":"bool","must":[{"type":"range","field":"level","min":2}],"must_not":[term("seq", "c")]},
                    {"type":"range","field":"delta","min":-1,"max":1},
                    {"type":"prefix","field":"name","value":"n1"}]}),
                rule(|d| {
                    vec![if d.level == 0 && d.holds("b") {
                        0
                    } else if d.level == 0 {
                        1
                    } else if d.level >= 2 && !d.holds("c") {
                        2
                    } else if d.delta.is_some_and(|v| (-1..=1).contains(&v)) {
                        3
                    } else if d.name.as_deref() == Some("n1") {
                        4
                    } else {
                        5
                    }]
                }),
            ),
            (
                json!({"by":"first_of","queries":[{"type":"terms","field":"marks","values":[4, 1]},
                    {"type":"bool","must_not":[term("seq", "d")]}, {"type":"all"}]}),
                rule(|d| {
                    let marked = d.marks.iter().any(|m| [4, 1].contains(m));
                    vec![if marked { 0 } else { 1 + i64::from(d.holds("d")) }]
                }),
            ),
            (
                json!({"by":"first_of","queries":[{"type":"covered","field":"tags","values":["a","c","e","c"],"count":"own"}]}),
                rule(move |d| vec![flag(covered(d))]),
            ),
            (json!({"by":"column","field":"level"}), rule(|d| vec![d.level as i64])),
            (json!({"by":"column","field":"level","descending":true}), rule(|d| vec![-(d.level as i64)])),
            (json!({"by":"column","field":"delta"}), rule(move |d| vec![flag(d.delta.is_some()), d.delta.unwrap_or(0)])),
            (
                json!({"by":"column","field":"delta","descending":true}),
                rule(move |d| vec![flag(d.delta.is_some()), -d.delta.unwrap_or(0)]),
            ),
            (json!({"by":"column","field":"ratio"}), rule(|d| vec![(d.ratio * 2.0) as i64])),
            (json!({"by":"column","field":"name"}), rule(move |d| vec![flag(d.name.is_some()), name(d).unwrap_or(0)])),
            (
                json!({"by":"column","field":"name","descending":true}),
                rule(move |d| vec![flag(d.name.is_some()), -name(d).unwrap_or(0)]),
            ),
            (json!({"by":"column","field":"key"}), rule(|d| d.key.iter().map(|&b| i64::from(b)).collect())),
            (
                json!({"by":"words","field":"seq","sets":[{"values":sets[0]}, {"values":sets[1],"wanted":2},
                    {"values":sets[2],"wanted":3}]}),
                rule(move |d| vec![words(d)]),
            ),
            (json!({"by":"closeness","field":"seq","words":["b","a","c"]}), rule(move |d| close(d, &["b", "a", "c"]))),
            (json!({"by":"closeness","field":"seq","words":["d","e","d"]}), rule(move |d| close(d, &["d", "e", "d"]))),
            // one word: its positions are not read
            (json!({"by":"closeness","field":"seq","words":["c"]}), rule(move |d| close(d, &["c"]))),
            (
                json!({"by":"first_of","queries":[{"type":"in_order","field":"seq","words":["a"]}],"when":term("seq", "b")}),
                rule(|d| vec![flag(d.holds("b"))]),
            ),
            (
                json!({"by":"column","field":"delta","when":term("seq", "a")}),
                rule(move |d| match (d.holds("a"), d.delta) {
                    (true, Some(delta)) => vec![0, delta],
                    _ => vec![1, 0],
                }),
            ),
            (
                json!({"by":"closeness","field":"seq","words":["b","c"],"when":term("level", 1)}),
                rule(move |d| match d.level {
                    1 => close(d, &["b", "c"]),
                    _ => vec![0],
                }),
            ),
            // the words in order, each of two readings by its own
            (
                json!({"by":"first_of","queries":[{"type":"bool","should":[
                    {"type":"bool","must":[term("level", 1), {"type":"in_order","field":"seq","words":["a","b"]}]},
                    {"type":"bool","must":[{"type":"in_order","field":"seq","words":["c","b","c"]}],
                        "must_not":[term("level", 1)]}]}]}),
                rule(|d| vec![flag(in_order(d))]),
            ),
            // two readings of different length in one step: the words a row lacks in its own
            (
                json!({"by":"words","field":"seq","sets":[{"values":["a"],"wanted":2,"when":term("level", 1)},
                    {"values":["b"],"when":term("level", 1)},
                    {"values":["c","d"],"when":{"type":"bool","must_not":[term("level", 1)]}}]}),
                rule(|d| {
                    let often = d.words.iter().filter(|w| **w == "a").count().min(2) as i64;
                    vec![match d.level {
                        1 => 3 - often - i64::from(d.holds("b")),
                        _ => 1 - i64::from(d.holds("c") || d.holds("d")),
                    }]
                }),
            ),
            // one compound query in several steps
            (json!({"by":"first_of","queries":[compound()]}), rule(|d| vec![flag(is_compound(d))])),
            (
                json!({"by":"words","field":"seq","sets":[{"values":["c"],"when":compound()},
                    {"values":["d"],"when":{"type":"bool","must_not":[compound()]}}],"when":{"type":"all"}}),
                rule(|d| vec![-i64::from(!is_compound(d) || d.holds("c")) - i64::from(is_compound(d) || d.holds("d"))]),
            ),
            (
                json!({"by":"column","field":"level","when":compound()}),
                rule(|d| if is_compound(d) { vec![0, d.level as i64] } else { vec![1, 0] }),
            ),
            // rows inside `when` with nothing to show are as those outside
            (
                json!({"by":"words","field":"seq","sets":[{"values":["a"]},{"values":["b"]}],"when":term("level", 2)}),
                rule(|d| vec![if d.level == 2 { -i64::from(d.holds("a")) - i64::from(d.holds("b")) } else { 0 }]),
            ),
            (
                json!({"by":"first_of","queries":[term("seq", "a"), {"type":"prefix","field":"name","value":"n1"}],
                    "when":{"type":"prefix","field":"name","value":"n"}}),
                rule(|d| {
                    vec![match d.name.as_deref() {
                        Some(_) if d.holds("a") => 0,
                        Some("n1") => 1,
                        _ => 2,
                    }]
                }),
            ),
            (json!({"by":"column","field":"ratio","descending":true}), rule(|d| vec![-(d.ratio * 2.0) as i64])),
            (json!({"by":"column","field":"key","descending":true}), rule(|d| d.key.iter().map(|&b| -i64::from(b)).collect())),
        ]
    }

    fn queries() -> Vec<serde_json::Value> {
        vec![
            json!({"type":"all"}),
            term("seq", "a"),
            json!({"type":"bool","must":[{"type":"terms","field":"seq","values":["a","b"]},
                {"type":"bool","should":[term("tags", "c"), term("tags", "d"), term("seq", "none")]}],
                "must_not":[term("seq", "f")]}),
            json!({"type":"bool","should":[term("seq", "b"), {"type":"prefix","field":"name","value":"n2"}]}),
            term("seq", "none"),
            json!({"type":"terms","field":"seq","values":[]}),
        ]
    }

    #[test]
    fn every_step_orders_as_the_documents_say() {
        for (seed, count, commits) in [(1, 60, 1), (2, 200, 4), (3, 9000, 2)] {
            let (_dir, index, docs) = documents(seed, count, commits);
            let steps = steps();
            let mut random = Random(seed);
            // each step alone, then chains of steps
            let mut orders: Vec<Vec<usize>> = (0..steps.len()).map(|s| vec![s]).collect();
            orders.push(Vec::new());
            orders.push((0..steps.len()).collect());
            orders.extend((0..12).map(|_| (0..4).map(|_| random.below(steps.len() as u64) as usize).collect()));
            for query in queries() {
                let plain = found(&index, &query, None);
                for order in &orders {
                    let sent = json!(order.iter().map(|&s| &steps[s].0).collect::<Vec<_>>());
                    let key = |id: &u64| -> Vec<Vec<i64>> { order.iter().map(|&s| (steps[s].1)(&docs[*id as usize])).collect() };
                    let mut want = plain.clone();
                    want.sort_by_key(key); // (stable: equal rows stay in index order)
                    assert_eq!(found(&index, &query, Some(&sent)), want, "seed {seed}, {query}, {sent}");
                }
            }
        }
    }

    type Step = (serde_json::Value, Rule);
    type Condition = (serde_json::Value, fn(&Doc) -> bool);

    /// A rule that leaves rows out, by places in [`steps`] and [`conditions`].
    #[derive(Clone, Default)]
    struct Out {
        group: Vec<usize>,
        by: Vec<usize>,
        against: Option<usize>,
        unless: Option<usize>,
    }

    fn conditions() -> [Condition; 9] {
        [
            (term("level", 0), |d| d.level == 0),
            (term("seq", "a"), |d| d.holds("a")),
            (json!({"type":"prefix","field":"name","value":"n1"}), |d| d.name.as_deref() == Some("n1")),
            (json!({"type":"bool","must":[term("seq", "a"), term("level", 0)]}), |d| d.holds("a") && d.level == 0),
            (json!({"type":"bool","should":[term("seq", "a"), term("seq", "f")]}), |d| d.holds("a") || d.holds("f")),
            (json!({"type":"in_order","field":"seq","words":["b","a","c"]}), |d| d.closeness(&["b", "a", "c"]).1),
            (compound(), is_compound),
            (json!({"type":"bool","must":[compound(), term("level", 0)]}), |d| is_compound(d) && d.level == 0),
            (json!({"type":"all"}), |_| true),
        ]
    }

    /// `least` to three rules.
    fn random_rules(random: &mut Random, least: u64, steps: &[Step], conditions: &[Condition]) -> Vec<Out> {
        let count = random.some(least, 3, 1).len();
        let rule = |_| Out {
            group: random.some(0, 2, steps.len()),
            by: random.some(1, 3, steps.len()),
            against: random.some(0, 1, conditions.len()).pop(),
            unless: random.some(0, 1, conditions.len()).pop(),
        };
        (0..count).map(rule).collect()
    }

    fn sent(rules: &[Out], steps: &[Step], conditions: &[Condition]) -> serde_json::Value {
        let of = |places: &[usize]| places.iter().map(|&s| steps[s].0.clone()).collect::<Vec<_>>();
        let rules = rules.iter().map(|rule| {
            let mut sent = json!({"group": of(&rule.group), "by": of(&rule.by)});
            for (name, query) in [("against", rule.against), ("unless", rule.unless)] {
                if let Some(query) = query {
                    sent[name] = conditions[query].0.clone();
                }
            }
            sent
        });
        json!(rules.collect::<Vec<_>>())
    }

    /// The rows of `plain` the rules keep, each held against all others.
    fn kept(mut plain: Vec<u64>, docs: &[Doc], rules: &[Out], steps: &[Step], conditions: &[Condition]) -> Vec<u64> {
        for rule in rules {
            let key = |id: u64, places: &[usize]| -> Vec<Vec<i64>> {
                places.iter().map(|&s| (steps[s].1)(&docs[id as usize])).collect()
            };
            let is = |id: u64, query: usize| (conditions[query].1)(&docs[id as usize]);
            let rows: Vec<_> = plain.iter().map(|&id| (key(id, &rule.group), key(id, &rule.by))).collect();
            let others: Vec<_> = plain.iter().zip(&rows).filter(|(&id, _)| rule.against.is_none_or(|q| is(id, q))).collect();
            let stays = |(&id, row): &(&u64, &(Vec<Vec<i64>>, Vec<Vec<i64>>))| {
                rule.unless.is_some_and(|q| is(id, q)) || !others.iter().any(|(_, o)| o.0 == row.0 && o.1 < row.1)
            };
            plain = plain.iter().zip(&rows).filter(stays).map(|(&id, _)| id).collect();
        }
        plain
    }

    #[test]
    fn rules_leave_out_what_the_documents_say() {
        let (steps, conditions) = (steps(), conditions());
        let place = |sent: serde_json::Value| steps.iter().position(|(step, _)| *step == sent).unwrap();
        let level = place(json!({"by":"column","field":"level"}));
        let name = place(json!({"by":"column","field":"name"}));
        let typed = place(json!({"by":"first_of","queries":[term("seq", "a")]}));
        let words = place(json!({"by":"words","field":"seq","sets":[{"values":["a"]},{"values":["b"]}],"when":term("level", 2)}));
        let in_order = steps.iter().position(|(step, _)| step.to_string().contains(r#"["c","b","c"]"#)).unwrap();
        // the shapes a catalog asks: words in order, then the fewest words missing, by reading and book
        let catalog = vec![
            Out { group: vec![typed, level, name], by: vec![in_order], ..Out::default() },
            Out { group: vec![level, name], by: vec![in_order], against: Some(1), unless: Some(1) },
            Out { group: vec![typed, name], by: vec![words, level], against: Some(0), unless: Some(2) },
            Out { group: vec![name], by: vec![words, level], against: Some(3), unless: Some(4) },
        ];
        // the same compound query in every place of a rule
        let with_compound = |found: &str| {
            let compound = compound().to_string();
            let has = |step: &serde_json::Value| step["by"] == found && step.to_string().contains(&compound);
            steps.iter().position(|(step, _)| has(step)).unwrap()
        };
        let same = Out {
            group: vec![with_compound("first_of"), name],
            by: vec![with_compound("words"), with_compound("column")],
            against: Some(6),
            unless: Some(7),
        };
        for (seed, count, commits) in [(11, 60, 1), (12, 400, 4), (13, 5000, 1)] {
            let (_dir, index, docs) = documents(seed, count, commits);
            let mut random = Random(seed);
            let mut chains: Vec<Vec<Out>> = catalog.iter().map(|rule| vec![rule.clone()]).collect();
            chains.push(catalog.clone());
            chains.push(vec![same.clone()]);
            // no row can go; alone, and between rules that leave rows out
            let none = Out { group: vec![name], by: vec![level], against: None, unless: Some(8) };
            chains.push(vec![none.clone()]);
            chains.push(vec![catalog[0].clone(), none, catalog[2].clone()]);
            // groups in runs (few levels) and groups whose rows stand apart
            chains.push(vec![Out { group: vec![level], by: vec![words], against: Some(1), unless: Some(3) }]);
            chains.push(vec![Out { group: vec![name, level], by: vec![in_order, words], ..Out::default() }]);
            chains.push(vec![Out { by: vec![level], ..Out::default() }]);
            chains.push(vec![Out { group: vec![level], ..Out::default() }]);
            let (more, asked) = if count > 1000 { (3, 1) } else { (40, queries().len()) };
            for _ in 0..more {
                chains.push(random_rules(&mut random, 1, &steps, &conditions));
            }
            for query in queries().iter().take(asked) {
                let plain = found(&index, query, None);
                for rules in &chains {
                    let leave_out = sent(rules, &steps, &conditions);
                    let mut want = kept(plain.clone(), &docs, rules, &steps, &conditions);
                    let ids = |request: serde_json::Value| -> Vec<u64> {
                        let query = serde_json::from_value(query.clone()).unwrap();
                        let matches = index.search(&query, &serde_json::from_value(request).unwrap()).unwrap();
                        numbers(&matches, 0).into_iter().map(|v| v[0]).collect()
                    };
                    let got = ids(json!({"fast": ["id"], "leave_out": leave_out}));
                    assert_eq!(got, want, "seed {seed}, {query}, {leave_out}");
                    // with an order, of steps the rules ask too and others
                    let order = [random.some(0, 2, steps.len()), rules[0].by.clone(), vec![name]].concat();
                    let of = |id: &u64| -> Vec<Vec<i64>> { order.iter().map(|&s| (steps[s].1)(&docs[*id as usize])).collect() };
                    want.sort_by_key(of);
                    let order = json!(order.iter().map(|&s| &steps[s].0).collect::<Vec<_>>());
                    let got = ids(json!({"fast": ["id"], "leave_out": leave_out, "order": order}));
                    assert_eq!(got, want, "seed {seed}, {query}, {leave_out}, {order}");
                }
            }
        }
    }

    /// Some of the queries in `value` replaced by names; they join `queries`, equal ones once.
    fn name_some(value: &mut serde_json::Value, queries: &mut Vec<serde_json::Value>, random: &mut Random) {
        match value {
            serde_json::Value::Array(values) => values.iter_mut().for_each(|v| name_some(v, queries, random)),
            serde_json::Value::Object(fields) => {
                fields.values_mut().for_each(|v| name_some(v, queries, random));
                if fields.contains_key("type") && random.below(2) == 0 {
                    let query = value.take();
                    let place = queries.iter().position(|q| q["query"] == query).unwrap_or(queries.len());
                    let name = format!("q{place}");
                    if place == queries.len() {
                        queries.push(json!({"name": name, "query": query}));
                    }
                    *value = json!({"type": "named", "name": name});
                }
            }
            _ => {}
        }
    }

    /// With names in the search's query, flags, steps, sets, rules and in each other, a request gives
    /// what it gives written out in full.
    #[test]
    fn named_queries_are_as_written_out() {
        let (steps, conditions) = (steps(), conditions());
        let (_dir, index, _) = documents(21, 300, 3);
        let search = |sent: &serde_json::Value| {
            let query = serde_json::from_value(sent["query"].clone()).unwrap();
            let matches = index.search(&query, &serde_json::from_value(sent["request"].clone()).unwrap()).unwrap();
            (matches.addresses, matches.flags, matches.scores)
        };
        let mut random = Random(21);
        let mut nested = 0;
        for round in 0..400 {
            let mut query = queries().swap_remove(random.below(6) as usize);
            if random.below(3) == 0 {
                let boosted = json!({"type":"boost","query":query,"boost":2.0});
                query = json!({"type":"bool","must":[query],"should":[boosted, compound()]});
            }
            let flags = json!([compound(), queries()[random.below(6) as usize], {"type":"const","query":compound(),"score":1.0}]);
            let mut request = json!({"flags": flags, "scores": true});
            if round % 4 > 0 {
                let order: Vec<_> = random.some(0, 3, steps.len()).into_iter().map(|s| &steps[s].0).collect();
                let rules = random_rules(&mut random, 0, &steps, &conditions);
                request = json!({"flags": flags, "order": order, "leave_out": sent(&rules, &steps, &conditions)});
            }
            let written = json!({"query": query, "request": request});
            let (mut short, mut named) = (written.clone(), Vec::new());
            name_some(&mut short, &mut named, &mut random);
            nested += usize::from(named.iter().any(|q| q["query"].to_string().contains("named")));
            short["request"]["queries"] = json!(named);
            assert_eq!(search(&short), search(&written), "{short}");
        }
        assert!(nested > 200, "{nested}");
    }

    /// Flags read with an order and rules are those read without, whoever else asks their queries.
    #[test]
    fn flags_with_a_plan_are_those_without() {
        let (steps, conditions) = (steps(), conditions());
        let (_dir, index, docs) = documents(23, 300, 3);
        let flagged = |request: &serde_json::Value| -> std::collections::BTreeMap<u64, Vec<u64>> {
            let query = serde_json::from_value(json!({"type":"all"})).unwrap();
            let m = index.search(&query, &serde_json::from_value(request.clone()).unwrap()).unwrap();
            assert_eq!(m.flags.len(), m.addresses.len() * m.flag_words);
            let ids = numbers(&m, 0).into_iter().map(|id| id[0]);
            ids.zip(m.flags.chunks(m.flag_words)).map(|(id, flags)| (id, flags.to_vec())).collect()
        };
        // (without a plan there is no `in_order`, and no term of a field that is not indexed)
        let is_plain = |query: &serde_json::Value| !["in_order", "level"].iter().any(|no| query.to_string().contains(no));
        let asked = conditions.iter().map(|(query, _)| query.clone()).filter(is_plain);
        let asked: Vec<_> = asked.chain(queries()).collect();
        let named = |i: usize| json!({"type":"named","name":format!("q{i}")});
        let list: Vec<_> = asked.iter().enumerate().map(|(i, q)| json!({"name":format!("q{i}"),"query":q})).collect();
        let flags: Vec<_> = (0..70).map(|i| if i % 3 == 0 { asked[i % asked.len()].clone() } else { named(i % asked.len()) }).collect();
        let plain = flagged(&json!({"fast":["id"], "queries":list, "flags":flags}));
        let mut random = Random(23);
        for round in 0..200 {
            let query = named(round % asked.len());
            let mut order: Vec<_> = random.some(0, 2, steps.len()).into_iter().map(|s| steps[s].0.clone()).collect();
            order.push(json!({"by":"column","field":"level","when":query}));
            let mut rules = sent(&random_rules(&mut random, 0, &steps, &conditions), &steps, &conditions);
            if round % 2 == 0 {
                let group = json!([{"by":"first_of","queries":[query]}, {"by":"column","field":"name"}]);
                rules.as_array_mut().unwrap().push(json!({"group":group,"by":[{"by":"column","field":"level"}]}));
            }
            let mut request = json!({"fast":["id"], "queries":list, "flags":flags, "leave_out":rules});
            if round % 5 > 0 {
                request["order"] = json!(order);
            }
            let kept = flagged(&request);
            assert!(!kept.is_empty());
            for (id, flags) in &kept {
                assert_eq!(flags, &plain[id], "{id}, {request}");
            }
        }
        let in_order = &conditions[5];
        let request = json!({"fast":["id"], "flags":[in_order.0], "order":[]});
        for (id, flags) in flagged(&request) {
            assert_eq!(flags, [u64::from((in_order.1)(&docs[id as usize]))]);
        }
        let all = serde_json::from_value(json!({"type":"all"})).unwrap();
        assert!(index.search(&all, &serde_json::from_value(json!({"flags":[in_order.0]})).unwrap()).is_err());
    }

    #[test]
    fn wrong_names_are_refused() {
        let (_dir, index, _) = documents(22, 30, 1);
        let named = |name: &str| json!({"type":"named","name":name});
        let entry = |name: &str, query: serde_json::Value| json!({"name":name,"query":query});
        let search = |query: serde_json::Value, queries: serde_json::Value, mut request: serde_json::Value| {
            request["queries"] = queries;
            let query = serde_json::from_value(query).unwrap();
            index.search(&query, &serde_json::from_value(request).unwrap()).map(|matches| matches.addresses.len())
        };
        let all = || json!({"type":"all"});
        let one = json!([entry("a", term("seq", "a"))]);
        assert!(search(named("a"), one.clone(), json!({})).unwrap() > 0);
        let refused = |query, queries, request| {
            let error = search(query, queries, request).unwrap_err().to_string();
            assert!(error.contains("named"), "{error}");
        };
        refused(named("b"), one.clone(), json!({}));
        refused(json!({"type":"bool","must_not":[named("b")]}), one.clone(), json!({"order": []}));
        let set = json!({"values":["a"],"when":named("b")});
        for request in [
            json!({"flags": [named("a"), named("b")]}),
            json!({"order": [{"by":"first_of","queries":[named("a"), named("b")]}]}),
            json!({"order": [{"by":"column","field":"level","when":named("b")}]}),
            json!({"order": [{"by":"words","field":"seq","sets":[set]}]}),
            json!({"leave_out": [{"by":[], "against":named("b")}]}),
            json!({"leave_out": [{"by":[], "unless":named("b")}]}),
        ] {
            refused(all(), one.clone(), request);
        }
        // a name given twice, and in the list itself one no earlier entry has, asked or not
        let inside = |name: &str| json!({"type":"bool","should":[{"type":"boost","query":named(name),"boost":2.0}]});
        refused(all(), json!([entry("a", all()), entry("a", all())]), json!({}));
        refused(all(), json!([entry("a", inside("nowhere"))]), json!({}));
        refused(all(), json!([entry("a", inside("a"))]), json!({}));
        refused(all(), json!([entry("a", inside("b")), entry("b", all())]), json!({}));
        assert!(search(inside("b"), json!([entry("a", all()), entry("b", inside("a"))]), json!({})).unwrap() > 0);
        // nothing gives a name outside a search
        let name: DocQuery = serde_json::from_value(inside("a")).unwrap();
        let error = index.build_query(&name).map(drop).unwrap_err().to_string();
        assert!(error.contains("no query is named 'a'"), "{error}");
        let error = index.writer(20_000_000, 1).unwrap().delete(&name).unwrap_err().to_string();
        assert!(error.contains("no query is named 'a'"), "{error}");
    }

    /// Held by a test that changes the sizes of parts and windows, which all tests share.
    static SIZES: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Rows read, held against the rules and sorted in many parts, in one part, and worked out from
    /// the documents. (A search pool of one thread does not split: there all are one part.)
    #[test]
    fn many_parts_are_as_one() {
        let _alone = SIZES.lock();
        let (steps, conditions) = (steps(), conditions());
        let (_dir, index, docs) = documents(31, 1200, 3);
        let query = json!({"type":"all"});
        let plain = found(&index, &query, None);
        let mut random = Random(31);
        let flags = json!([compound(), term("seq", "a"), {"type":"prefix","field":"name","value":"n"}]);
        for _ in 0..60 {
            let order = random.some(0, 3, steps.len());
            let rules = random_rules(&mut random, 0, &steps, &conditions);
            let mut want = kept(plain.clone(), &docs, &rules, &steps, &conditions);
            want.sort_by_key(|id| -> Vec<Vec<i64>> { order.iter().map(|&s| (steps[s].1)(&docs[*id as usize])).collect() });
            let order: Vec<_> = order.iter().map(|&s| &steps[s].0).collect();
            let leave_out = sent(&rules, &steps, &conditions);
            let request = json!({"fast":["id"], "order":order, "leave_out":leave_out, "flags":flags});
            let request: MatchRequest = serde_json::from_value(request).unwrap();
            let read = |part_rows: usize| {
                order::set_part_rows_for_tests(part_rows);
                let matches = index.search(&serde_json::from_value(query.clone()).unwrap(), &request).unwrap();
                let ids: Vec<u64> = numbers(&matches, 0).into_iter().map(|id| id[0]).collect();
                (ids, matches.flags)
            };
            let one = read(usize::MAX);
            assert_eq!(one.0, want, "{request:?}");
            for part_rows in [1, 7, 150, 500] {
                assert_eq!(read(part_rows), one, "{part_rows}, {request:?}");
            }
            // every window as bits, and none
            for (window_rows, part_rows) in [(1, usize::MAX), (1, 150), (usize::MAX, usize::MAX)] {
                order::set_window_rows_for_tests(window_rows);
                assert_eq!(read(part_rows), one, "{window_rows}, {part_rows}, {request:?}");
            }
            order::set_window_rows_for_tests(16);
        }
        order::set_part_rows_for_tests(10);
        let token = CancelToken::new();
        let request = json!({"order":[steps[0].0], "leave_out":[{"group":[steps[1].0],"by":[steps[4].0]}]});
        let request: MatchRequest = serde_json::from_value(request).unwrap();
        assert!(index.plan_for_tests(&request, &token).is_ok());
        token.cancel();
        assert!(matches!(index.plan_for_tests(&request, &token), Err(Error::Cancelled)));
        order::set_part_rows_for_tests(8 * 1024);
    }

    /// Full windows beside scattered rows in one segment, read as bits, one by one and mixed, in one
    /// part and in parts that begin inside a window.
    #[test]
    fn windows_are_as_rows() {
        let _alone = SIZES.lock();
        let (steps, conditions) = (steps(), conditions());
        let (_dir, index, _) = documents(47, 9000, 1);
        // (by its place: whole windows, every 90th row, whole windows again)
        let taken = |place: usize| (1500..4200).contains(&place) || place >= 7000 || place % 90 == 0;
        let stored = found(&index, &json!({"type":"all"}), None).into_iter().enumerate();
        let ids: Vec<u64> = stored.filter(|&(place, _)| taken(place)).map(|(_, id)| id).collect();
        let query = json!({"type":"terms","field":"id","values":ids});
        assert_eq!(found(&index, &query, None), ids);
        let named = json!([{"name":"q","query":compound()}, {"name":"w","query":term("seq", "a")}]);
        let q = json!({"type":"named","name":"q"});
        let mut random = Random(47);
        for round in 0..12 {
            let order = random.some(1, 3, steps.len());
            let rules = random_rules(&mut random, 0, &steps, &conditions);
            let order: Vec<_> = order.iter().map(|&s| steps[s].0.clone()).collect();
            let mut leave_out = sent(&rules, &steps, &conditions);
            if round % 2 == 0 {
                // a rule that has the named query as its step, asked again by the order and a flag
                let rule = json!({"group":[{"by":"first_of","queries":[q]}, {"by":"column","field":"ord"}],"by":[order[0]]});
                leave_out.as_array_mut().unwrap().push(rule);
            }
            let mut asked = vec![json!({"by":"first_of","queries":[{"type":"bool","must":[q],"must_not":[{"type":"named","name":"w"}]}]})];
            asked.extend(order);
            let request = json!({"fast":["id"], "queries":named, "order":asked, "leave_out":leave_out, "flags":[q]});
            let request: MatchRequest = serde_json::from_value(request).unwrap();
            let read = |window_rows: usize, part_rows: usize| {
                order::set_window_rows_for_tests(window_rows);
                order::set_part_rows_for_tests(part_rows);
                let matches = index.search(&serde_json::from_value(query.clone()).unwrap(), &request).unwrap();
                let ids: Vec<u64> = numbers(&matches, 0).into_iter().map(|id| id[0]).collect();
                (ids, matches.flags)
            };
            let one_by_one = read(usize::MAX, usize::MAX);
            for (window_rows, part_rows) in [(1, usize::MAX), (16, usize::MAX), (16, 700), (1, 333)] {
                assert_eq!(read(window_rows, part_rows), one_by_one, "{window_rows}, {part_rows}, {request:?}");
            }
        }
        order::set_window_rows_for_tests(16);
        order::set_part_rows_for_tests(8 * 1024);
    }

    /// Rows that stand in runs of every kind come out as a plain sort has them.
    #[test]
    fn runs_are_ordered_as_rows() {
        let spec = r#"{"fields":[{"name":"id","type":"u64","indexed":true,"fast":true},
            {"name":"a","type":"u64","fast":true},{"name":"b","type":"u64","fast":true}],
            "roles":{"key":"id","sort":"id"}}"#;
        let mut random = Random(5);
        let kinds: Vec<(&str, Vec<(u64, u64)>)> = vec![
            ("none", vec![]),
            ("one run", (0..600).map(|i| (1, i)).collect()),
            ("runs apart", (0..600).map(|i| (i / 50 % 3, (11 - i / 50) * 1000 + i % 50)).collect()),
            ("runs that overlap", (0..600).map(|i| (0, (i / 50) * 30 + i % 50)).collect()),
            ("some overlap", (0..600).map(|i| (0, if i < 100 { i % 50 * 2 } else { 9000 - i / 50 * 100 + i % 50 })).collect()),
            ("a run inside another", (0..600).map(|i| (0, if i < 200 { i * 10 } else { 5000 * (i / 50) + i % 50 })).collect()),
            ("equal keys", (0..600).map(|i| (i / 100 % 2, i / 25 % 4)).collect()),
            ("runs of four", (0..600).map(|i| (0, (i / 4 * 7919 % 600) * 10 + i % 4)).collect()),
            ("runs of three", (0..600).map(|i| (0, (i / 3 * 7919 % 600) * 10 + i % 3)).collect()),
            ("falling", (0..600).map(|i| (0, 600 - i)).collect()),
            ("random", (0..600).map(|_| (random.below(3), random.below(40))).collect()),
        ];
        for (kind, rows) in kinds {
            let dir = tempfile::tempdir().unwrap();
            let index = DocIndex::create(dir.path(), SchemaSpec::from_json(spec).unwrap()).unwrap();
            let mut writer = index.writer(20_000_000, 1).unwrap();
            for (id, (a, b)) in rows.iter().enumerate() {
                writer.add(&json!({"id": id, "a": a, "b": b})).unwrap();
            }
            writer.commit(None).unwrap();
            index.reload().unwrap();
            let column = |field: &str| json!({"by":"column","field":field});
            // (many steps: a key of several words)
            let wide: Vec<_> = (0..70).map(|i| json!({"by":"column","field":(["a", "b"][i % 2]),"when":{"type":"range","field":"a","min":i}})).collect();
            for steps in [vec![column("a"), column("b")], vec![column("b")], [vec![column("a")], wide, vec![column("b")]].concat()] {
                let one = steps.len() == 1;
                let mut want: Vec<u64> = (0..rows.len() as u64).collect();
                if steps.len() < 3 {
                    want.sort_by_key(|&id| (if one { 0 } else { rows[id as usize].0 }, rows[id as usize].1));
                } else {
                    want.sort_by_key(|&id| {
                        let (a, b) = rows[id as usize];
                        // rows a step's `when` leaves out are last in it
                        let wide = (0..70u64).map(|i| if a < i { u64::MAX } else { [a, b][i as usize % 2] });
                        [vec![a], wide.collect(), vec![b]].concat()
                    });
                }
                let got = found(&index, &json!({"type":"all"}), Some(&json!(steps)));
                assert_eq!(got, want, "{kind}, {} steps", steps.len());
            }
        }
    }

    /// Words standing at one position, and more than sixteen different words.
    #[test]
    fn closeness_of_words_sharing_positions() {
        let mut random = Random(7);
        let dir = tempfile::tempdir().unwrap();
        let index = DocIndex::create(dir.path(), SchemaSpec::from_json(SPEC).unwrap()).unwrap();
        let mut writer = index.writer(20_000_000, 1).unwrap();
        let mut docs: Vec<Vec<(u64, u64)>> = Vec::new(); // (position, word)
        for id in 0..400u64 {
            let words = if id % 4 == 0 { 24 } else { 5 };
            let mut tokens: Vec<_> = (0..random.below(40)).map(|_| (random.below(15), random.below(words))).collect();
            tokens.sort_unstable();
            tokens.dedup();
            let sent: Vec<_> = tokens.iter().map(|(at, w)| json!({"text": format!("w{w}"), "position": at})).collect();
            writer.add(&json!({"id": id, "ord": id, "seq": {"text": "", "tokens": sent}})).unwrap();
            docs.push(tokens);
        }
        writer.commit(None).unwrap();
        index.reload().unwrap();
        let all = json!({"type":"all"});
        let plain = found(&index, &all, None);
        for asked in [vec![0, 1], vec![2, 0, 1, 0], (0..24).collect::<Vec<u64>>()] {
            let words: Vec<String> = asked.iter().map(|w| format!("w{w}")).collect();
            let rule = |id: &u64| {
                let doc = &docs[*id as usize];
                let held: Vec<u64> = asked.iter().copied().filter(|w| doc.iter().any(|t| t.1 == *w)).collect();
                let different: BTreeSet<u64> = held.iter().copied().collect();
                let mut from = 0;
                let in_order = held.iter().all(|w| match doc.iter().find(|t| t.1 == *w && t.0 >= from) {
                    Some(token) => {
                        from = token.0 + 1;
                        true
                    }
                    None => false,
                });
                let all_within = |first: u64, last: u64| {
                    different.iter().all(|w| doc.iter().any(|t| t.1 == *w && (first..=last).contains(&t.0)))
                };
                let spans = (0..15).flat_map(|first| (first..15).map(move |last| (first, last)));
                let span = spans.filter(|&(first, last)| all_within(first, last)).map(|(first, last)| last - first).min();
                closest((different.len(), in_order, span.unwrap() as usize))
            };
            let mut want = plain.clone();
            want.sort_by_key(rule);
            let order = json!([{"by":"closeness","field":"seq","words":words}]);
            assert_eq!(found(&index, &all, Some(&order)), want, "{words:?}");
        }
    }

    /// Typed: "a a b"; the other reading: "x". Compared by the words lacking, not by those held.
    #[test]
    fn readings_of_different_length_by_the_words_lacking() {
        let dir = tempfile::tempdir().unwrap();
        let index = DocIndex::create(dir.path(), SchemaSpec::from_json(SPEC).unwrap()).unwrap();
        let mut writer = index.writer(20_000_000, 1).unwrap();
        let texts = [("t", "a"), ("t", "a b"), ("o", "x"), ("o", "y"), ("t", "y"), ("t", "a a b")];
        for (id, (reading, text)) in texts.iter().enumerate() {
            writer.add(&json!({"id": id, "ord": id, "tags": reading, "seq": text})).unwrap();
        }
        writer.commit(None).unwrap();
        index.reload().unwrap();
        let typed = term("tags", "t");
        let other = json!({"type":"bool","must_not":[typed]});
        let order = json!([{"by":"words","field":"seq","sets":[{"values":["a"],"wanted":2,"when":typed},
            {"values":["b"],"when":typed}, {"values":["x"],"when":other}]}]);
        // lacking: 2 and 5 none, 1 and 3 one, 0 two, 4 three
        assert_eq!(found(&index, &json!({"type":"all"}), Some(&order)), [2, 5, 1, 3, 0, 4]);
    }

    #[test]
    fn columns_from_the_least_to_the_greatest_number() {
        let dir = tempfile::tempdir().unwrap();
        let index = DocIndex::create(dir.path(), SchemaSpec::from_json(SPEC).unwrap()).unwrap();
        let mut writer = index.writer(20_000_000, 1).unwrap();
        for (id, level, delta) in [(0, 5, -1), (1, u64::MAX, i64::MAX), (2, 0, i64::MIN), (3, u64::MAX - 1, 0)] {
            writer.add(&json!({"id": id, "ord": id, "level": level, "delta": delta})).unwrap();
        }
        writer.add(&json!({"id": 4, "ord": 4})).unwrap();
        writer.commit(None).unwrap();
        index.reload().unwrap();
        for (field, up) in [("level", [2, 0, 3, 1]), ("delta", [2, 0, 3, 1])] {
            for descending in [false, true] {
                let mut want = up.to_vec();
                if descending {
                    want.reverse();
                }
                want.push(4); // no value: last, either way
                // (a step before it: the number crosses from one word of the key into the next)
                let order = json!([{"by":"first_of","queries":[{"type":"all"}]},
                    {"by":"column","field":field,"descending":descending}]);
                assert_eq!(found(&index, &json!({"type":"all"}), Some(&order)), want, "{field} {descending}");
            }
        }
    }

    /// What is read for the matches comes in their order.
    #[test]
    fn everything_read_follows_the_order() {
        let (_dir, index, _) = documents(5, 300, 3);
        let query: DocQuery = serde_json::from_value(term("seq", "a")).unwrap();
        let mut request = json!({"fast":["id","marks","name","key"],"positions":[{"field":"seq","value":"a"}],
            "presence":[{"field":"seq","value":"b"}],"flags":[{"type":"range","field":"level","min":1,"max":1}, {"type":"all"}]});
        let plain = index.search(&query, &serde_json::from_value(request.clone()).unwrap()).unwrap();
        request["order"] = json!([{"by":"column","field":"id","descending":true}]);
        let ordered = index.search(&query, &serde_json::from_value(request.clone()).unwrap()).unwrap();
        let rows = |m: &Matches| {
            let strings = |column: usize| match &m.columns[column] {
                ColumnValues::Strings(v) => v.iter().map(|v| v.iter().map(|s| s.clone().into_bytes()).collect()).collect(),
                ColumnValues::Bytes(v) => v.clone(),
                other => panic!("{other:?}"),
            };
            let (ids, marks, positions) = (numbers(m, 0), numbers(m, 1), m.positions[0].rows());
            let (names, keys): (Vec<Vec<Vec<u8>>>, Vec<Vec<Vec<u8>>>) = (strings(2), strings(3));
            (0..m.addresses.len())
                .map(|i| {
                    let bits = (m.presence[i], m.flags[i]);
                    (ids[i][0], m.addresses[i], marks[i].clone(), positions[i].clone(), names[i].clone(), keys[i].clone(), bits)
                })
                .collect::<Vec<_>>()
        };
        let mut want = rows(&plain);
        want.sort_by_key(|row| std::cmp::Reverse(row.0));
        assert!(want.len() > 50);
        assert_eq!(rows(&ordered), want);
        // and of the matches kept alone
        request["leave_out"] = json!([{"group":[{"by":"column","field":"level"}],"by":[{"by":"column","field":"name"}]}]);
        for is_ordered in [true, false] {
            if !is_ordered {
                request["order"] = json!(null);
                want = rows(&plain);
            }
            let few = rows(&index.search(&query, &serde_json::from_value(request.clone()).unwrap()).unwrap());
            assert!(!few.is_empty() && few.len() < want.len());
            let ids: BTreeSet<u64> = few.iter().map(|row| row.0).collect();
            want.retain(|row| ids.contains(&row.0));
            assert_eq!(few, want);
        }
    }

    #[test]
    fn a_wrong_order_is_refused_and_a_cancelled_one_stops() {
        let (_dir, index, _) = documents(6, 30, 1);
        let search = |query: serde_json::Value, request: serde_json::Value, cancel: Option<&CancelToken>| {
            let query = serde_json::from_value(query).unwrap();
            index.search_cancellable(&query, &serde_json::from_value(request).unwrap(), cancel)
        };
        let all = || json!({"type":"all"});
        let covered = json!({"type":"covered","field":"tags","values":["a"],"count":"own"});
        for order in [
            json!([{"by":"column","field":"seq"}]),
            json!([{"by":"column","field":"nowhere"}]),
            json!([{"by":"closeness","field":"tags","words":["a","b"]}]),
            json!([{"by":"words","field":"tags","sets":[{"values":["a"],"wanted":2}]}]),
            json!([{"by":"words","field":"level","sets":[{"values":["a"]}]}]),
            json!([{"by":"first_of","queries":[term("level", "a")]}]),
            json!([{"by":"first_of","queries":[{"type":"covered","field":"tags","values":["a"],"count":"delta"}]}]),
        ] {
            assert!(search(all(), json!({"order": order}), None).is_err(), "{order}");
            // (also when nothing is found)
            assert!(search(term("seq", "none"), json!({"order": order}), None).is_err(), "{order}");
        }
        assert!(search(all(), json!({"scores": true, "order": []}), None).is_err());
        // a row's key has room for 2048 bits; a closeness step takes over 32
        let close = |word: u64| json!({"by":"closeness","field":"seq","words":[format!("w{word}")]});
        let steps = |count: u64| json!({"order": (0..count).map(close).collect::<Vec<_>>()});
        assert!(search(all(), steps(40), None).is_ok());
        assert!(search(all(), steps(70), None).is_err());
        assert!(search(covered, json!({}), None).is_err());
        assert!(search(json!({"type":"in_order","field":"seq","words":["a"]}), json!({}), None).is_err());
        let rule = json!([{"by":[{"by":"column","field":"level"}]}]);
        assert!(search(all(), json!({"scores": true, "leave_out": rule}), None).is_err());
        assert!(serde_json::from_value::<MatchRequest>(json!({"leave_out": [{"group": []}]})).is_err());
        let unplaced = json!({"type":"in_order","field":"tags","words":["a","b"]});
        assert!(search(all(), json!({"leave_out": [{"by": [], "unless": unplaced}]}), None).is_err());
        assert!(search(term("level", 1), json!({}), None).is_err()); // (a search reads terms, not columns)
        let token = CancelToken::new();
        token.cancel();
        let order = json!({"order":[{"by":"column","field":"level"}]});
        assert!(matches!(search(all(), order, Some(&token)), Err(Error::Cancelled)));
        assert!(matches!(search(all(), json!({"leave_out": rule}), Some(&token)), Err(Error::Cancelled)));
        // the search is done, its rows are read and sorted
        for request in [
            json!({"order": []}),
            json!({"order": [{"by":"column","field":"name"}]}),
            json!({"order": [{"by":"first_of","queries":[term("seq", "a")]}]}),
            json!({"leave_out": rule}),
        ] {
            let request: MatchRequest = serde_json::from_value(request).unwrap();
            assert!(!index.plan_for_tests(&request, &CancelToken::new()).unwrap().is_empty());
            assert!(matches!(index.plan_for_tests(&request, &token), Err(Error::Cancelled)));
        }
    }

    #[test]
    fn an_empty_index_gives_no_rows() {
        let dir = tempfile::tempdir().unwrap();
        let index = DocIndex::create(dir.path(), SchemaSpec::from_json(SPEC).unwrap()).unwrap();
        let order = json!(steps().iter().map(|(step, _)| step).collect::<Vec<_>>());
        assert_eq!(found(&index, &json!({"type":"all"}), Some(&order)), Vec::<u64>::new());
    }
}
