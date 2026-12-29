//! What the steps of an ordered documents search read: each word set's lists opened once per
//! segment for all of them, when a row first asks and only where rows were found. (The search's own
//! terms are read by tantivy's term queries, which open no `TermLists`.) In a program of its own, one
//! test: the counts are the process's.

use seforim_engine::index::documents::{order, DocIndex, DocQuery};
use seforim_engine::index::schema::SchemaSpec;
use seforim_engine::CancelToken;
use serde_json::json;
use tantivy::query::TermLists;

const SPEC: &str = r#"{"fields":[
    {"name":"id","type":"u64","indexed":true,"fast":true},
    {"name":"seq","type":"text","indexed":true,"positions":true,"tokenizer":"whitespace"}],
    "roles":{"key":"id","sort":"id"}}"#;

#[test]
fn a_search_and_its_order_open_each_step_list_once() {
    let dir = tempfile::tempdir().unwrap();
    let index = DocIndex::create(dir.path(), SchemaSpec::from_json(SPEC).unwrap()).unwrap();
    let mut writer = index.writer(20_000_000, 1).unwrap();
    for segment in 0..2u64 {
        for i in 0..500u64 {
            let text = ["a b c", "b a", "c c a b", "d"][(i % 4) as usize];
            writer
                .add(&json!({"id": segment * 500 + i, "seq": text}))
                .unwrap();
        }
        writer.commit(None).unwrap();
    }
    drop(writer);
    index.reload().unwrap();
    let segments = index.searcher().segment_readers().len();
    let term = |word: &str| json!({"type":"term","field":"seq","value":word});
    let term_step = |word: &str| json!({"by":"first_of","queries":[term(word)]});
    let query: DocQuery =
        serde_json::from_value(json!({"type":"bool","must":[term("a"), term("b")]})).unwrap();
    let opened_with = |query: &DocQuery, request: serde_json::Value, matches: usize| {
        let before = TermLists::opened();
        let request = serde_json::from_value(request).unwrap();
        assert_eq!(
            index.search(query, &request).unwrap().addresses.len(),
            matches
        );
        TermLists::opened() - before
    };
    let opened_by =
        |query: &DocQuery, order, matches| opened_with(query, json!({"order": order}), matches);
    let opened = |order: serde_json::Value| opened_by(&query, order, 750);
    assert_eq!(opened(json!([])), 0);
    // three words, in every step
    let steps = json!([
        {"by":"first_of","queries":[term("a"), {"type":"bool","must":[term("b"), term("c")]}]},
        {"by":"words","field":"seq","sets":[{"values":["a"]},{"values":["c"],"wanted":2}],"when":term("b")},
        {"by":"closeness","field":"seq","words":["a","b","c"]}
    ]);
    assert_eq!(opened(steps.clone()), 3 * segments);
    // and in the rules that leave rows out: the second text has no "b" after its "a"
    let in_order =
        json!({"by":"first_of","queries":[{"type":"in_order","field":"seq","words":["a","b"]}]});
    let words = json!({"by":"words","field":"seq","sets":[{"values":["c"]}]});
    let request = json!({"leave_out":[{"by":[in_order]},{"group":[in_order],"by":[words]}],"order":[words, in_order]});
    assert_eq!(opened_with(&query, request, 500), 3 * segments);
    // a rule for all rows, the order for the kept ones: one opening
    let request = json!({"leave_out":[{"by":[words]}],"order":[term_step("c")]});
    assert_eq!(opened_with(&query, request, 500), segments);
    // no row asks the second query: all match the first
    assert_eq!(
        opened(json!([{"by":"first_of","queries":[term("a"), term("d")]}])),
        segments
    );
    // the words of a set are opened together
    let together =
        json!([{"by":"first_of","queries":[{"type":"terms","field":"seq","values":["c","d"]}]}]);
    assert_eq!(opened(together), segments);
    // an equal prefix in two steps is read as in one
    let prefix = json!({"by":"first_of","queries":[{"type":"prefix","field":"seq","value":"c"}]});
    let one = opened(json!([prefix]));
    assert!(one > 0);
    assert_eq!(
        opened(json!([prefix, term_step("d"), prefix])),
        one + segments
    );
    // in parts too: they share the lists
    order::set_part_rows_for_tests(16);
    assert_eq!(opened(steps), 3 * segments);
    assert_eq!(opened(json!([prefix, term_step("d")])), one + segments);
    // what the order alone asks is not opened for the rule
    let request = json!({"leave_out":[{"by":[term_step("c")]}],"order":[prefix]});
    assert_eq!(opened_with(&query, request, 500), segments + one);
    order::set_part_rows_for_tests(8 * 1024);
    // a query named in the search and in steps
    let named = json!({"type":"named","name":"typed"});
    let request = json!({"queries":[{"name":"typed","query":{"type":"bool","must":[term("a"), term("b")]}}],
        "order":[{"by":"first_of","queries":[named]}, {"by":"column","field":"id","when":named}]});
    let by_name: DocQuery = serde_json::from_value(named.clone()).unwrap();
    assert_eq!(opened_with(&by_name, request, 750), 2 * segments);
    // a rule's answer is handed to the order and the flags: they make no scorer of the prefix again
    let queries = json!([{"name":"typed","query":{"type":"prefix","field":"seq","value":"c"}}]);
    let rule =
        json!({"group":[{"by":"first_of","queries":[named]}],"by":[{"by":"column","field":"id"}]});
    let alone = opened_with(&query, json!({"queries":queries,"leave_out":[rule]}), 2);
    assert!(alone > 0);
    let order = json!([{"by":"column","field":"id","when":named}]);
    let request = json!({"queries":queries,"leave_out":[rule],"order":order,"flags":[named]});
    assert_eq!(opened_with(&query, request, 2), alone);
    // cancelled: no list is opened
    let token = CancelToken::new();
    token.cancel();
    let before = TermLists::opened();
    let request = serde_json::from_value(json!({"order":[term_step("c")]})).unwrap();
    assert!(index.plan_for_tests(&request, &token).is_err());
    assert_eq!(TermLists::opened(), before);
    // one row found: of a step's own word, in half the documents, the block there is read alone
    let one: DocQuery =
        serde_json::from_value(json!({"type":"term","field":"id","value":1})).unwrap();
    let read_by = |order: serde_json::Value| {
        let before = TermLists::postings_read();
        opened_by(&one, order, 1);
        TermLists::postings_read() - before
    };
    let own = read_by(json!([term_step("c")])) - read_by(json!([]));
    assert!((1..=128).contains(&own), "{own}");
    // no match: nothing is opened
    let none: DocQuery = serde_json::from_value(term("none")).unwrap();
    assert_eq!(opened_by(&none, json!([term_step("a"), prefix]), 0), 0);
}
