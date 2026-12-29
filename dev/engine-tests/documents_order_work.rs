//! How often an ordered documents search opens its words' lists: each group of words once per
//! segment, for finding and ordering together. In a program of its own, one test: the count is the
//! process's.

use seforim_engine::index::documents::{DocIndex, DocQuery};
use seforim_engine::index::schema::SchemaSpec;
use serde_json::json;
use tantivy::query::TermLists;

const SPEC: &str = r#"{"fields":[
    {"name":"id","type":"u64","indexed":true,"fast":true},
    {"name":"seq","type":"text","indexed":true,"positions":true,"tokenizer":"whitespace"}],
    "roles":{"key":"id","sort":"id"}}"#;

#[test]
fn a_search_and_its_order_open_each_list_once() {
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
    let opened_by = |query: &DocQuery, order: serde_json::Value, matches: usize| {
        let before = TermLists::opened();
        let request = serde_json::from_value(json!({"order": order})).unwrap();
        assert_eq!(
            index.search(query, &request).unwrap().addresses.len(),
            matches
        );
        TermLists::opened() - before
    };
    let opened = |order: serde_json::Value| opened_by(&query, order, 750);
    // the search's own two words
    assert_eq!(opened(json!([])), 2 * segments);
    // the same words again in every step, and one more
    let steps = json!([
        {"by":"first_of","queries":[term("a"), {"type":"bool","must":[term("b"), term("c")]}]},
        {"by":"words","field":"seq","sets":[{"values":["a"]},{"values":["c"],"wanted":2}],"when":term("b")},
        {"by":"closeness","field":"seq","words":["a","b","c"]}
    ]);
    assert_eq!(opened(steps), 3 * segments);
    // words no query tells apart are one group
    let together =
        json!([{"by":"first_of","queries":[{"type":"terms","field":"seq","values":["c","d"]}]}]);
    assert_eq!(opened(together), 3 * segments);
    // an equal prefix in two steps is read as in one
    let prefix = json!({"by":"first_of","queries":[{"type":"prefix","field":"seq","value":"c"}]});
    let one = opened(json!([prefix]));
    assert!(one > 2 * segments);
    assert_eq!(
        opened(json!([prefix, term_step("d"), prefix])),
        one + segments
    );
    // no match: a step's own words are not opened
    let none: DocQuery = serde_json::from_value(term("none")).unwrap();
    assert_eq!(
        opened_by(&none, json!([term_step("a"), prefix]), 0),
        segments
    );
}
