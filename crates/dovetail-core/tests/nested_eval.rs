//! The nested scorer over the orders fixture: unpicking's own proposals,
//! scored against the fixture's hand-written key, come out exactly right.

use std::path::Path;

use dovetail_core::evidence::Session;
use dovetail_core::finetype_ext::TypingRequest;
use dovetail_core::nested_eval::score_nested;
use dovetail_core::nested_key::load_nested_key;
use dovetail_core::role_key::load_answer_key;
use dovetail_core::roles::run_session;
use dovetail_core::unpick_run::{apply, UnpickOptions};

#[test]
fn the_orders_fixture_scores_exactly() {
    let dir = tempfile::tempdir().unwrap();
    let fixtures =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/role-fixtures/nested-orders");
    let build = std::fs::read_to_string(fixtures.join("build.sql")).unwrap();
    let db = dir.path().join("orders.duckdb");
    duckdb::Connection::open(&db)
        .unwrap()
        .execute_batch(&build)
        .unwrap();
    let mut s = Session::attach_unpicked(&db, TypingRequest::Floor).unwrap();
    let run = apply(&mut s, &UnpickOptions::default()).unwrap();
    let model = run_session(&s).unwrap();

    let key_path = fixtures.join("answer-key.json");
    let key = load_nested_key(&key_path).unwrap();
    let roles = load_answer_key(&key_path).unwrap();
    let r = score_nested(&run, &model, &key, &roles);

    assert_eq!(r.set, "nested-orders");
    assert_eq!(
        (r.tables.true_pos, r.tables.false_pos, r.tables.false_neg),
        (2, 0, 0)
    );
    assert!((r.tables_f - 1.0).abs() < 1e-12);
    assert_eq!(r.kept_retained, (2, 2));
    assert_eq!(r.simplified_right, (3, 3));
    assert_eq!(r.keys_right, (2, 2));
    assert_eq!(r.pointers_right, (4, 4));
    assert_eq!(r.roles_right, (2, 2));
    assert!(r.extra_tables.is_empty(), "{:?}", r.extra_tables);
    assert!(r.missed_tables.is_empty(), "{:?}", r.missed_tables);
    assert!(r.over_split.is_empty(), "{:?}", r.over_split);
}
