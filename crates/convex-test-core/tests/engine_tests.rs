use std::cmp::Ordering;
use std::collections::BTreeMap;

use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use base64::Engine as _;
use convex_test_core::auth::{simple_hash, synthesize_identity};
use convex_test_core::value::{
    compare_numbers, compare_values, from_convex_json, get_convex_size, get_document_size,
    table_name_from_id, to_convex_json, ConvexObject, ConvexValue, MAX_COMMIT_TS,
};
use convex_test_core::{destroy_tls, dispatch_tls, ConvexRegistry};
use serde_json::{json, Value as JsonValue};

fn call_ok(reg: &mut ConvexRegistry, op: &str, payload: JsonValue) -> JsonValue {
    let raw = reg.dispatch(op, &payload.to_string());
    let parsed: JsonValue = serde_json::from_str(&raw).expect("valid envelope json");
    assert_eq!(
        parsed["ok"],
        json!(true),
        "op {op} failed unexpectedly: {parsed}"
    );
    parsed["value"].clone()
}

fn call_err(reg: &mut ConvexRegistry, op: &str, payload: JsonValue) -> String {
    let raw = reg.dispatch(op, &payload.to_string());
    let parsed: JsonValue = serde_json::from_str(&raw).expect("valid envelope json");
    assert_eq!(
        parsed["ok"],
        json!(false),
        "op {op} succeeded unexpectedly: {parsed}"
    );
    parsed["error"]["message"]
        .as_str()
        .expect("error message")
        .to_string()
}

fn messages_schema() -> JsonValue {
    json!({
        "schemaValidation": true,
        "tables": {
            "messages": {
                "indexes": [
                    { "indexDescriptor": "author", "fields": ["author"] },
                    { "indexDescriptor": "author_body", "fields": ["author", "body"] },
                    { "indexDescriptor": "author_score", "fields": ["author", "score"] }
                ],
                "vectorIndexes": [
                    {
                        "indexDescriptor": "embedding",
                        "vectorField": "embedding",
                        "dimensions": 3,
                        "filterFields": ["author"]
                    }
                ],
                "documentType": {
                    "type": "object",
                    "value": {
                        "author": { "fieldType": { "type": "string" }, "optional": false },
                        "body": { "fieldType": { "type": "string" }, "optional": false },
                        "score": { "fieldType": { "type": "number" }, "optional": true },
                        "embedding": {
                            "fieldType": { "type": "array", "value": { "type": "number" } },
                            "optional": true
                        },
                        "ts": { "fieldType": { "type": "commitTs" }, "optional": true }
                    }
                }
            }
        }
    })
}

#[test]
fn test_convex_value_wire_roundtrip_all_types() {
    let values = vec![
        ConvexValue::Null,
        ConvexValue::Int64(i64::MIN),
        ConvexValue::Int64(-1),
        ConvexValue::Int64(0),
        ConvexValue::Int64(i64::MAX),
        ConvexValue::CommitTsPlaceholder,
        ConvexValue::Float64(f64::NEG_INFINITY),
        ConvexValue::Float64(-123.5),
        ConvexValue::Float64(-0.0),
        ConvexValue::Float64(0.0),
        ConvexValue::Float64(42.0),
        ConvexValue::Float64(f64::INFINITY),
        ConvexValue::Float64(f64::NAN),
        ConvexValue::Boolean(false),
        ConvexValue::Boolean(true),
        ConvexValue::String("hello 🦊 world".to_string()),
        ConvexValue::Bytes(vec![0, 1, 127, 128, 255]),
        ConvexValue::Array(vec![
            ConvexValue::Int64(99),
            ConvexValue::String("nested".to_string()),
        ]),
        ConvexValue::Object(BTreeMap::from([
            ("a".to_string(), ConvexValue::Boolean(true)),
            ("b".to_string(), ConvexValue::Bytes(vec![12, 0])),
        ])),
    ];

    for val in values {
        let wire = to_convex_json(&val);
        let decoded = from_convex_json(&wire, false).expect("roundtrip decode");
        assert_eq!(
            compare_values(&val, &decoded),
            Ordering::Equal,
            "mismatch for {val:?} -> {wire} -> {decoded:?}"
        );
    }

    // Verify wire encodings for special values.
    assert!(to_convex_json(&ConvexValue::Float64(-0.0))
        .get("$float")
        .is_some());
    assert!(to_convex_json(&ConvexValue::Float64(f64::NAN))
        .get("$float")
        .is_some());
    assert!(to_convex_json(&ConvexValue::Float64(f64::INFINITY))
        .get("$float")
        .is_some());
    assert!(to_convex_json(&ConvexValue::Int64(1))
        .get("$integer")
        .is_some());
    assert!(to_convex_json(&ConvexValue::Bytes(vec![1]))
        .get("$bytes")
        .is_some());
    assert_eq!(
        to_convex_json(&ConvexValue::CommitTsPlaceholder),
        json!({"$commitTs": null})
    );
}

#[test]
fn test_convex_value_total_ordering() {
    let neg_nan = f64::from_bits(0xfff8_0000_0000_0000);
    let pos_nan = f64::from_bits(0x7ff8_0000_0000_0000);

    let ordered = vec![
        ConvexValue::Undefined,
        ConvexValue::Null,
        ConvexValue::Int64(i64::MIN),
        ConvexValue::Int64(0),
        ConvexValue::Int64(i64::MAX - 1),
        ConvexValue::CommitTsPlaceholder, // equals i64::MAX
        ConvexValue::Float64(neg_nan),
        ConvexValue::Float64(f64::NEG_INFINITY),
        ConvexValue::Float64(-1.0),
        ConvexValue::Float64(-0.0),
        ConvexValue::Float64(0.0),
        ConvexValue::Float64(1.0),
        ConvexValue::Float64(f64::INFINITY),
        ConvexValue::Float64(pos_nan),
        ConvexValue::Boolean(false),
        ConvexValue::Boolean(true),
        ConvexValue::String("".to_string()),
        ConvexValue::String("a".to_string()),
        ConvexValue::String("b".to_string()),
        ConvexValue::String("🦊".to_string()),
        ConvexValue::Bytes(vec![]),
        ConvexValue::Bytes(vec![0]),
        ConvexValue::Bytes(vec![0, 1]),
        ConvexValue::Bytes(vec![1]),
        ConvexValue::Array(vec![]),
        ConvexValue::Array(vec![ConvexValue::Float64(1.0)]),
        ConvexValue::Array(vec![ConvexValue::Float64(1.0), ConvexValue::Float64(2.0)]),
        ConvexValue::Object(BTreeMap::new()),
        ConvexValue::Object(BTreeMap::from([(
            "a".to_string(),
            ConvexValue::Float64(1.0),
        )])),
        ConvexValue::Object(BTreeMap::from([(
            "a".to_string(),
            ConvexValue::Float64(2.0),
        )])),
        ConvexValue::Object(BTreeMap::from([(
            "b".to_string(),
            ConvexValue::Float64(1.0),
        )])),
    ];

    for i in 0..ordered.len() {
        assert_eq!(compare_values(&ordered[i], &ordered[i]), Ordering::Equal);
        for j in (i + 1)..ordered.len() {
            assert_eq!(
                compare_values(&ordered[i], &ordered[j]),
                Ordering::Less,
                "expected {:?} < {:?}",
                ordered[i],
                ordered[j]
            );
            assert_eq!(
                compare_values(&ordered[j], &ordered[i]),
                Ordering::Greater,
                "expected {:?} > {:?}",
                ordered[j],
                ordered[i]
            );
        }
    }

    assert_eq!(
        compare_values(
            &ConvexValue::CommitTsPlaceholder,
            &ConvexValue::Int64(MAX_COMMIT_TS)
        ),
        Ordering::Equal
    );
    assert_eq!(compare_numbers(-0.0, 0.0), Ordering::Less);
    assert_eq!(compare_numbers(-0.0, -0.0), Ordering::Equal);
    assert_eq!(compare_numbers(-0.0, -5.0), Ordering::Greater);
    assert_eq!(compare_numbers(-0.0, 5.0), Ordering::Less);
}

#[test]
fn test_convex_size_and_document_size() {
    assert_eq!(get_convex_size(&ConvexValue::Undefined), 0);
    assert_eq!(get_convex_size(&ConvexValue::Null), 1);
    assert_eq!(get_convex_size(&ConvexValue::Boolean(true)), 1);
    assert_eq!(get_convex_size(&ConvexValue::Int64(123)), 9);
    assert_eq!(get_convex_size(&ConvexValue::CommitTsPlaceholder), 9);
    assert_eq!(get_convex_size(&ConvexValue::Float64(1.5)), 9);
    assert_eq!(get_convex_size(&ConvexValue::String("🦊".to_string())), 6); // 2 + 4 UTF-8 bytes
    assert_eq!(get_convex_size(&ConvexValue::Bytes(vec![1, 2, 3])), 5);

    let mut doc = ConvexObject::new();
    doc.insert("a".to_string(), ConvexValue::String("hi".to_string()));
    // 2 (obj) + 1 ("a") + 1 + 4 ("hi") + 38 (missing _id) + 23 (missing _creationTime)
    assert_eq!(get_document_size(&doc), 2 + 6 + 38 + 23);

    doc.insert(
        "_id".to_string(),
        ConvexValue::String("0000000000000000000000010000test".to_string()),
    );
    doc.insert("_creationTime".to_string(), ConvexValue::Float64(1000.0));
    // 2 + (1+1+4) + (3+1+34) + (13+1+9) = 2 + 6 + 38 + 23 = 69
    assert_eq!(get_document_size(&doc), 69);
}

#[test]
fn test_crud_nested_transactions_and_rollback() {
    let mut reg = ConvexRegistry::new();
    let handle = call_ok(
        &mut reg,
        "createInstance",
        json!({ "schema": messages_schema() }),
    )["handleId"]
        .as_u64()
        .unwrap();

    // Outer transaction inserts doc1
    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 1000.0 }),
    );
    let id1 = call_ok(
        &mut reg,
        "dbInsert",
        json!({
            "handleId": handle,
            "componentPath": "",
            "table": "messages",
            "value": { "author": "alice", "body": "outer" },
            "nowMs": 1000.0
        }),
    )["_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Nested transaction inserts doc2 and patches doc1, then rolls back!
    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": true, "nowMs": 1000.0 }),
    );
    let id2 = call_ok(
        &mut reg,
        "dbInsert",
        json!({
            "handleId": handle,
            "componentPath": "",
            "table": "messages",
            "value": { "author": "bob", "body": "inner" },
            "nowMs": 1000.0
        }),
    )["_id"]
        .as_str()
        .unwrap()
        .to_string();
    call_ok(
        &mut reg,
        "dbPatch",
        json!({
            "handleId": handle,
            "componentPath": "",
            "table": "messages",
            "id": id1,
            "value": { "body": "modified" }
        }),
    );
    assert_eq!(
        call_ok(
            &mut reg,
            "dbGet",
            json!({ "handleId": handle, "componentPath": "", "table": "messages", "id": id1 })
        )["body"],
        json!("modified")
    );

    // Rollback nested
    call_ok(
        &mut reg,
        "rollbackTransaction",
        json!({ "handleId": handle, "isNested": true }),
    );

    // doc1 reverted to "outer", doc2 gone!
    assert_eq!(
        call_ok(
            &mut reg,
            "dbGet",
            json!({ "handleId": handle, "componentPath": "", "table": "messages", "id": id1 })
        )["body"],
        json!("outer")
    );
    assert_eq!(
        call_ok(
            &mut reg,
            "dbGet",
            json!({ "handleId": handle, "componentPath": "", "table": "messages", "id": id2 })
        ),
        JsonValue::Null
    );

    // Snapshot stash hides pending outer writes, then restore brings them back
    call_ok(&mut reg, "stashWrites", json!({ "handleId": handle }));
    assert_eq!(
        call_ok(
            &mut reg,
            "dbGet",
            json!({ "handleId": handle, "componentPath": "", "table": "messages", "id": id1 })
        ),
        JsonValue::Null
    );
    call_ok(&mut reg, "restoreWrites", json!({ "handleId": handle }));
    assert_eq!(
        call_ok(
            &mut reg,
            "dbGet",
            json!({ "handleId": handle, "componentPath": "", "table": "messages", "id": id1 })
        )["body"],
        json!("outer")
    );

    // Commit outer
    let commit_res = call_ok(
        &mut reg,
        "commitTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 1005.0 }),
    );
    assert!(commit_res["commitTs"]["$integer"].is_string());

    // Patch undefined field deletes optional field
    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 1010.0 }),
    );
    call_ok(
        &mut reg,
        "dbPatch",
        json!({
            "handleId": handle,
            "componentPath": "",
            "table": "messages",
            "id": id1,
            "value": { "score": 99 }
        }),
    );
    assert_eq!(
        call_ok(
            &mut reg,
            "dbGet",
            json!({ "handleId": handle, "componentPath": "", "table": "messages", "id": id1 })
        )["score"],
        json!(99)
    );
    call_ok(
        &mut reg,
        "dbPatch",
        json!({
            "handleId": handle,
            "componentPath": "",
            "table": "messages",
            "id": id1,
            "value": { "score": { "$undefined": null } }
        }),
    );
    let doc = call_ok(
        &mut reg,
        "dbGet",
        json!({ "handleId": handle, "componentPath": "", "table": "messages", "id": id1 }),
    );
    assert!(doc.get("score").is_none());

    // Replace and Delete
    call_ok(
        &mut reg,
        "dbReplace",
        json!({
            "handleId": handle,
            "componentPath": "",
            "table": "messages",
            "id": id1,
            "value": { "author": "carol", "body": "replaced" }
        }),
    );
    assert_eq!(
        call_ok(
            &mut reg,
            "dbGet",
            json!({ "handleId": handle, "componentPath": "", "table": "messages", "id": id1 })
        )["author"],
        json!("carol")
    );
    call_ok(
        &mut reg,
        "dbDelete",
        json!({ "handleId": handle, "componentPath": "", "table": "messages", "id": id1 }),
    );
    assert_eq!(
        call_ok(
            &mut reg,
            "dbGet",
            json!({ "handleId": handle, "componentPath": "", "table": "messages", "id": id1 })
        ),
        JsonValue::Null
    );
    call_ok(
        &mut reg,
        "commitTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 1015.0 }),
    );
}

#[test]
fn test_queries_indexes_filters_search_and_pagination() {
    let mut reg = ConvexRegistry::new();
    let handle = call_ok(
        &mut reg,
        "createInstance",
        json!({ "schema": messages_schema() }),
    )["handleId"]
        .as_u64()
        .unwrap();

    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 2000.0 }),
    );
    let rows = [
        ("sarah", "hello convex", Some(10)),
        ("michal", "hello next", Some(20)),
        ("sarah", "hello base", None),
        ("sarah", "goodbye world", Some(42)),
    ];
    for (author, body, score) in rows {
        let mut val = json!({ "author": author, "body": body });
        if let Some(s) = score {
            val["score"] = json!(s);
        }
        call_ok(
            &mut reg,
            "dbInsert",
            json!({
                "handleId": handle,
                "componentPath": "",
                "table": "messages",
                "value": val,
                "nowMs": 2000.0
            }),
        );
    }
    call_ok(
        &mut reg,
        "commitTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 2005.0 }),
    );

    // Index query with eq + undefined sorting first
    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 2010.0 }),
    );
    let qid = call_ok(
        &mut reg,
        "queryStart",
        json!({
            "handleId": handle,
            "componentPath": "",
            "query": {
                "source": {
                    "type": "IndexRange",
                    "indexName": "messages.author_score",
                    "range": [{ "type": "Eq", "fieldPath": "author", "value": "sarah" }],
                    "order": "asc"
                },
                "operators": []
            }
        }),
    )["queryId"]
        .as_u64()
        .unwrap();

    let mut bodies = Vec::new();
    loop {
        let step = call_ok(
            &mut reg,
            "queryNext",
            json!({ "handleId": handle, "componentPath": "", "queryId": qid }),
        );
        if step["done"] == json!(true) {
            break;
        }
        bodies.push(step["value"]["body"].as_str().unwrap().to_string());
    }
    // score undefined sorts before 10 before 42!
    assert_eq!(bodies, vec!["hello base", "hello convex", "goodbye world"]);

    // Filter with math & negation operators
    let qid2 = call_ok(
        &mut reg,
        "queryStart",
        json!({
            "handleId": handle,
            "componentPath": "",
            "query": {
                "source": { "type": "FullTableScan", "tableName": "messages", "order": "asc" },
                "operators": [
                    {
                        "filter": {
                            "$and": [
                                { "$gt": [{ "$field": "score" }, { "$literal": 41 }] },
                                { "$eq": [{ "$neg": { "$field": "score" } }, { "$literal": -42 }] },
                                { "$eq": [{ "$mod": [{ "$field": "score" }, { "$literal": 2 }] }, { "$literal": 0 }] }
                            ]
                        }
                    }
                ]
            }
        }),
    )["queryId"]
        .as_u64()
        .unwrap();
    let hit = call_ok(
        &mut reg,
        "queryNext",
        json!({ "handleId": handle, "componentPath": "", "queryId": qid2 }),
    );
    assert_eq!(hit["value"]["body"], json!("goodbye world"));
    let end = call_ok(
        &mut reg,
        "queryNext",
        json!({ "handleId": handle, "componentPath": "", "queryId": qid2 }),
    );
    assert_eq!(end["done"], json!(true));

    // Search index query (prefix + eq filter)
    let qid3 = call_ok(
        &mut reg,
        "queryStart",
        json!({
            "handleId": handle,
            "componentPath": "",
            "query": {
                "source": {
                    "type": "Search",
                    "indexName": "messages.body",
                    "filters": [
                        { "type": "Search", "fieldPath": "body", "value": "CON" },
                        { "type": "Eq", "fieldPath": "author", "value": "sarah" }
                    ]
                },
                "operators": []
            }
        }),
    )["queryId"]
        .as_u64()
        .unwrap();
    let hit = call_ok(
        &mut reg,
        "queryNext",
        json!({ "handleId": handle, "componentPath": "", "queryId": qid3 }),
    );
    assert_eq!(hit["value"]["body"], json!("hello convex"));

    // Paginate with pageSize=2 then continue
    let p1 = call_ok(
        &mut reg,
        "queryPaginate",
        json!({
            "handleId": handle,
            "componentPath": "",
            "query": {
                "source": { "type": "FullTableScan", "tableName": "messages", "order": "asc" },
                "operators": []
            },
            "cursor": null,
            "pageSize": 2,
            "trackMetrics": true
        }),
    );
    assert_eq!(p1["page"].as_array().unwrap().len(), 2);
    assert_eq!(p1["isDone"], json!(false));

    let p2 = call_ok(
        &mut reg,
        "queryPaginate",
        json!({
            "handleId": handle,
            "componentPath": "",
            "query": {
                "source": { "type": "FullTableScan", "tableName": "messages", "order": "asc" },
                "operators": []
            },
            "cursor": p1["continueCursor"],
            "pageSize": 5,
            "trackMetrics": true
        }),
    );
    assert_eq!(p2["page"].as_array().unwrap().len(), 2);
    assert_eq!(p2["isDone"], json!(true));

    // Invalid index range error
    let err = call_err(
        &mut reg,
        "queryStart",
        json!({
            "handleId": handle,
            "componentPath": "",
            "query": {
                "source": {
                    "type": "IndexRange",
                    "indexName": "messages.author",
                    "range": [
                        { "type": "Gt", "fieldPath": "author", "value": "a" },
                        { "type": "Lt", "fieldPath": "author", "value": "z" },
                        { "type": "Gt", "fieldPath": "author", "value": "m" }
                    ],
                    "order": "asc"
                },
                "operators": []
            }
        }),
    );
    assert!(
        err.contains("cannot chain more operators after both `.gt` and `.lt` were already used")
    );

    call_ok(
        &mut reg,
        "rollbackTransaction",
        json!({ "handleId": handle, "isNested": false }),
    );
}

#[test]
fn test_validators_and_schema_errors() {
    let mut reg = ConvexRegistry::new();

    // Invalid table name
    let err = call_err(
        &mut reg,
        "createInstance",
        json!({
            "schema": {
                "schemaValidation": true,
                "tables": {
                    "bad-name": {
                        "indexes": [],
                        "vectorIndexes": [],
                        "documentType": { "type": "object", "value": {} }
                    }
                }
            }
        }),
    );
    assert!(err.contains("Table names must be valid identifiers"));

    // Record with string literal keys rejected
    let err = call_err(
        &mut reg,
        "validateValidatorDefinition",
        json!({
            "validator": {
                "type": "record",
                "keys": { "type": "literal", "value": "ada" },
                "values": { "fieldType": { "type": "number" }, "optional": false }
            }
        }),
    );
    assert!(err.contains("Records cannot have string literal keys"));

    // Literal -0 vs 0 distinction
    let neg_zero = to_convex_json(&ConvexValue::Float64(-0.0));
    call_ok(
        &mut reg,
        "validateValue",
        json!({
            "validator": { "type": "literal", "value": neg_zero },
            "value": neg_zero
        }),
    );
    let err = call_err(
        &mut reg,
        "validateValue",
        json!({
            "validator": { "type": "literal", "value": neg_zero },
            "value": 0
        }),
    );
    assert_eq!(err, "Validator error: Expected `-0`, got `0`");

    // NaN literal matches NaN
    let nan_val = to_convex_json(&ConvexValue::Float64(f64::NAN));
    call_ok(
        &mut reg,
        "validateValue",
        json!({
            "validator": { "type": "literal", "value": nan_val },
            "value": nan_val
        }),
    );
}

#[test]
fn test_storage_sha256_rollback_and_limits() {
    let mut reg = ConvexRegistry::new();
    let handle = call_ok(
        &mut reg,
        "createInstance",
        json!({
            "schema": messages_schema(),
            "limitsConfig": { "filesWritten": 1 }
        }),
    )["handleId"]
        .as_u64()
        .unwrap();

    // Known test vector from convex-test/convex/storage.test.ts: [0b00001100, 0b00000000]
    let blob_b64 = BASE64_STANDARD.encode([0b0000_1100_u8, 0b0000_0000_u8]);
    let expected_sha = "v2DkNJys5rzg1VLo14NCjbZtDWSb2eQwo2J+LuFKyDk=";

    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 5000.0 }),
    );

    // Mismatched sha256 fails without consuming write budget
    let err = call_err(
        &mut reg,
        "storageStore",
        json!({
            "handleId": handle,
            "componentPath": "",
            "blobBase64": blob_b64,
            "expectedSha256": "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=",
            "nowMs": 5000.0,
            "trackMetrics": true
        }),
    );
    assert!(err.contains("Sha256 mismatch"));

    let storage_id = call_ok(
        &mut reg,
        "storageStore",
        json!({
            "handleId": handle,
            "componentPath": "",
            "blobBase64": blob_b64,
            "contentType": "image/png",
            "expectedSha256": expected_sha,
            "nowMs": 5000.0,
            "trackMetrics": true
        }),
    )["storageId"]
        .as_str()
        .unwrap()
        .to_string();

    // Second store exceeds filesWritten: 1 limit
    let limit_err = call_err(
        &mut reg,
        "storageStore",
        json!({
            "handleId": handle,
            "componentPath": "",
            "blobBase64": blob_b64,
            "nowMs": 5000.0,
            "trackMetrics": true
        }),
    );
    assert!(limit_err.contains("Too many files stored by this mutation (limit: 1)"));

    // Deleting the pending file returns the write budget!
    call_ok(
        &mut reg,
        "storageDelete",
        json!({
            "handleId": handle,
            "componentPath": "",
            "storageId": storage_id,
            "trackMetrics": true
        }),
    );
    let storage_id2 = call_ok(
        &mut reg,
        "storageStore",
        json!({
            "handleId": handle,
            "componentPath": "",
            "blobBase64": blob_b64,
            "contentType": "text/plain",
            "nowMs": 5000.0,
            "trackMetrics": true
        }),
    )["storageId"]
        .as_str()
        .unwrap()
        .to_string();

    call_ok(
        &mut reg,
        "commitTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 5005.0 }),
    );

    // Get URL & blob after commit
    let url = call_ok(
        &mut reg,
        "storageGetUrl",
        json!({ "handleId": handle, "componentPath": "", "storageId": storage_id2 }),
    );
    assert_eq!(
        url,
        json!(format!(
            "https://some-deployment.convex.cloud/api/storage/{expected_sha}"
        ))
    );
    let got = call_ok(
        &mut reg,
        "storageGet",
        json!({ "handleId": handle, "componentPath": "", "storageId": storage_id2 }),
    );
    assert_eq!(got["blob"], json!(blob_b64));
    assert_eq!(got["contentType"], json!("text/plain"));
}

#[test]
fn test_scheduler_state_transitions_and_auth_and_isolation() {
    // Test TLS multi-instance isolation
    let h1: JsonValue = serde_json::from_str(&dispatch_tls(
        "createInstance",
        &json!({ "schema": messages_schema() }).to_string(),
    ))
    .unwrap();
    let h2: JsonValue = serde_json::from_str(&dispatch_tls(
        "createInstance",
        &json!({ "schema": messages_schema() }).to_string(),
    ))
    .unwrap();
    let id1 = h1["value"]["handleId"].as_u64().unwrap();
    let id2 = h2["value"]["handleId"].as_u64().unwrap();
    assert_ne!(id1, id2);

    // Insert in instance 1, verify instance 2 doesn't see it
    dispatch_tls(
        "beginTransaction",
        &json!({ "handleId": id1, "isNested": false, "nowMs": 100.0 }).to_string(),
    );
    let job_resp: JsonValue = serde_json::from_str(&dispatch_tls(
        "scheduleJob",
        &json!({
            "handleId": id1,
            "componentPath": "",
            "udfPath": "tasks:send",
            "args": { "to": "alice" },
            "tsInSecs": 10.0,
            "nowMs": 100.0,
            "trackMetrics": true
        })
        .to_string(),
    ))
    .unwrap();
    let job_id = job_resp["value"]["jobId"].as_str().unwrap();
    assert_eq!(table_name_from_id(job_id), Some("_scheduled_functions"));
    dispatch_tls(
        "commitTransaction",
        &json!({ "handleId": id1, "isNested": false, "nowMs": 105.0 }).to_string(),
    );

    let count2: JsonValue = serde_json::from_str(&dispatch_tls(
        "dbCount",
        &json!({ "handleId": id2, "componentPath": "", "table": "_scheduled_functions" })
            .to_string(),
    ))
    .unwrap();
    assert_eq!(count2["value"], json!(0));

    // Start & complete scheduled job in instance 1
    dispatch_tls(
        "beginTransaction",
        &json!({ "handleId": id1, "isNested": false, "nowMs": 110.0 }).to_string(),
    );
    let started: JsonValue = serde_json::from_str(&dispatch_tls(
        "schedulerJobStart",
        &json!({ "handleId": id1, "componentPath": "", "jobId": job_id }).to_string(),
    ))
    .unwrap();
    assert_eq!(started["value"]["canceled"], json!(false));
    dispatch_tls(
        "schedulerJobComplete",
        &json!({ "handleId": id1, "componentPath": "", "jobId": job_id, "succeeded": true, "nowMs": 115.0 }).to_string(),
    );
    dispatch_tls(
        "commitTransaction",
        &json!({ "handleId": id1, "isNested": false, "nowMs": 115.0 }).to_string(),
    );

    let doc: JsonValue = serde_json::from_str(&dispatch_tls(
        "dbGet",
        &json!({ "handleId": id1, "componentPath": "", "table": "_scheduled_functions", "id": job_id }).to_string(),
    ))
    .unwrap();
    assert_eq!(doc["value"]["state"]["kind"], json!("success"));

    destroy_tls(id1);
    destroy_tls(id2);

    // Auth identity synthesis
    let mut partial = serde_json::Map::new();
    partial.insert("name".to_string(), json!("Sarah"));
    let synth = synthesize_identity(&partial);
    assert_eq!(synth.identity["name"], json!("Sarah"));
    assert_eq!(synth.identity["issuer"], json!("https://convex.test"));
    let expected_sub = simple_hash(r#"{"name":"Sarah"}"#).to_string();
    assert_eq!(synth.identity["subject"], json!(expected_sub));
    assert_eq!(
        synth.identity["tokenIdentifier"],
        json!(format!("https://convex.test|{expected_sub}"))
    );
    assert!(synth.token.ends_with('.'));
    assert_eq!(synth.token.split('.').count(), 3);
}

#[test]
fn test_vector_search() {
    let mut reg = ConvexRegistry::new();
    let handle = call_ok(
        &mut reg,
        "createInstance",
        json!({ "schema": messages_schema() }),
    )["handleId"]
        .as_u64()
        .unwrap();
    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 100.0 }),
    );
    let id_best = call_ok(
        &mut reg,
        "dbInsert",
        json!({
            "handleId": handle,
            "componentPath": "",
            "table": "messages",
            "value": { "author": "sarah", "body": "best", "embedding": [1.0, 1.0, 1.0] },
            "nowMs": 100.0
        }),
    )["_id"]
        .as_str()
        .unwrap()
        .to_string();
    call_ok(
        &mut reg,
        "dbInsert",
        json!({
            "handleId": handle,
            "componentPath": "",
            "table": "messages",
            "value": { "author": "michal", "body": "zero", "embedding": [0.0, 0.0, 0.0] },
            "nowMs": 100.0
        }),
    );
    let id_mid = call_ok(
        &mut reg,
        "dbInsert",
        json!({
            "handleId": handle,
            "componentPath": "",
            "table": "messages",
            "value": { "author": "sarah", "body": "mid", "embedding": [1.0, 1.0, 0.0] },
            "nowMs": 100.0
        }),
    )["_id"]
        .as_str()
        .unwrap()
        .to_string();
    call_ok(
        &mut reg,
        "commitTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 105.0 }),
    );

    let res = call_ok(
        &mut reg,
        "vectorSearch",
        json!({
            "handleId": handle,
            "componentPath": "",
            "indexName": "messages.embedding",
            "vector": [1.0, 1.0, 1.0],
            "expressions": [{ "$eq": [{ "$field": "author" }, { "$literal": "sarah" }] }],
            "limit": 2
        }),
    );
    let hits = res["results"].as_array().unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0]["_id"], json!(id_best));
    assert_eq!(hits[1]["_id"], json!(id_mid));
}

#[test]
fn test_commit_ts_placeholder_resolution_and_snapshot_ts() {
    let mut reg = ConvexRegistry::new();
    let handle = call_ok(
        &mut reg,
        "createInstance",
        json!({ "schema": messages_schema() }),
    )["handleId"]
        .as_u64()
        .unwrap();

    // Outside transaction, getSnapshotTs errors
    let err = call_err(&mut reg, "getSnapshotTs", json!({ "handleId": handle }));
    assert!(err.contains("getSnapshotTs() can only be called from a query or mutation"));

    // Transaction 1: insert doc with $commitTs placeholder
    let begin1 = call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 1_750_000_000_000.0 }),
    );
    assert_eq!(begin1["udfTime"], json!(1_750_000_000_000.0));
    let snap0 = from_convex_json(
        &call_ok(&mut reg, "getSnapshotTs", json!({ "handleId": handle })),
        false,
    )
    .unwrap();
    assert_eq!(snap0, ConvexValue::Int64(0));

    let id = call_ok(
        &mut reg,
        "dbInsert",
        json!({
            "handleId": handle,
            "componentPath": "",
            "table": "messages",
            "value": { "author": "alice", "body": "ts", "ts": { "$commitTs": null } },
            "nowMs": 1_750_000_000_000.0
        }),
    )["_id"]
        .as_str()
        .unwrap()
        .to_string();

    // Pre-commit read returns placeholder
    let pending_doc = call_ok(
        &mut reg,
        "dbGet",
        json!({ "handleId": handle, "componentPath": "", "table": "messages", "id": id }),
    );
    assert_eq!(pending_doc["ts"], json!({ "$commitTs": null }));

    // Commit resolves placeholder to commitTs (Unix nanos)
    let commit1 = call_ok(
        &mut reg,
        "commitTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 1_750_000_000_000.0 }),
    );
    let ts1 = from_convex_json(&commit1["commitTs"], false).unwrap();
    assert_eq!(ts1, ConvexValue::Int64(1_750_000_000_000_i64 * 1_000_000));

    // Transaction 2 at same frozen clock bumps commitTs by +1ns
    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 1_750_000_000_000.0 }),
    );
    let committed_doc = call_ok(
        &mut reg,
        "dbGet",
        json!({ "handleId": handle, "componentPath": "", "table": "messages", "id": id }),
    );
    assert_eq!(committed_doc["ts"], commit1["commitTs"]);
    let commit2 = call_ok(
        &mut reg,
        "commitTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 1_750_000_000_000.0 }),
    );
    let ts2 = from_convex_json(&commit2["commitTs"], false).unwrap();
    assert_eq!(
        ts2,
        ConvexValue::Int64(1_750_000_000_000_i64 * 1_000_000 + 1)
    );

    // Transaction 3 sees udfTime rounded up by +1ms because of +1ns skew
    let begin3 = call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 1_750_000_000_000.0 }),
    );
    assert_eq!(begin3["udfTime"], json!(1_750_000_000_001.0));
    call_ok(
        &mut reg,
        "rollbackTransaction",
        json!({ "handleId": handle, "isNested": false }),
    );
}

#[test]
fn test_document_size_limit_1mib() {
    let mut reg = ConvexRegistry::new();
    let handle = call_ok(
        &mut reg,
        "createInstance",
        json!({ "schema": messages_schema() }),
    )["handleId"]
        .as_u64()
        .unwrap();

    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 100.0 }),
    );
    // 1 MiB of 4-byte emoji + overhead exceeds 1 MiB
    let oversized = "🦊".repeat((1 << 20) / 4);
    let err = call_err(
        &mut reg,
        "dbInsert",
        json!({
            "handleId": handle,
            "componentPath": "",
            "table": "messages",
            "value": { "author": "sarah", "body": oversized },
            "nowMs": 100.0
        }),
    );
    assert!(err.contains("Value is too large"));
    assert_eq!(
        call_ok(
            &mut reg,
            "dbCount",
            json!({ "handleId": handle, "componentPath": "", "table": "messages" })
        ),
        json!(0)
    );
    call_ok(
        &mut reg,
        "rollbackTransaction",
        json!({ "handleId": handle, "isNested": false }),
    );
}

#[test]
fn test_search_candidate_limit_1024_stream_and_paginate() {
    let mut reg = ConvexRegistry::new();
    let handle = call_ok(
        &mut reg,
        "createInstance",
        json!({ "schema": messages_schema() }),
    )["handleId"]
        .as_u64()
        .unwrap();

    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 100.0 }),
    );
    for _ in 0..1024 {
        call_ok(
            &mut reg,
            "dbInsert",
            json!({
                "handleId": handle,
                "componentPath": "",
                "table": "messages",
                "value": { "author": "alice", "body": "hello" },
                "nowMs": 100.0
            }),
        );
    }
    call_ok(
        &mut reg,
        "commitTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 105.0 }),
    );

    let search_query = json!({
        "source": {
            "type": "Search",
            "indexName": "messages.body",
            "filters": [{ "type": "Search", "fieldPath": "body", "value": "hello" }]
        },
        "operators": []
    });

    // Taking exactly 1024 succeeds, 1025th call hits limit
    let qid = call_ok(
        &mut reg,
        "queryStart",
        json!({ "handleId": handle, "componentPath": "", "query": search_query }),
    )["queryId"]
        .as_u64()
        .unwrap();
    for _ in 0..1024 {
        let step = call_ok(
            &mut reg,
            "queryNext",
            json!({ "handleId": handle, "componentPath": "", "queryId": qid }),
        );
        assert_eq!(step["done"], json!(false));
    }
    let err = call_err(
        &mut reg,
        "queryNext",
        json!({ "handleId": handle, "componentPath": "", "queryId": qid }),
    );
    assert!(err.contains("Search query scanned too many documents (fetched 1024)"));

    // Paginate with pageSize=1025 hits limit on exhaustion check
    let err2 = call_err(
        &mut reg,
        "queryPaginate",
        json!({
            "handleId": handle,
            "componentPath": "",
            "query": search_query,
            "cursor": null,
            "pageSize": 1025
        }),
    );
    assert!(err2.contains("Search query scanned too many documents (fetched 1024)"));
}

#[test]
fn test_nested_metrics_limits_and_rollback_read_folding() {
    let mut reg = ConvexRegistry::new();
    let handle = call_ok(
        &mut reg,
        "createInstance",
        json!({
            "schema": messages_schema(),
            "limitsConfig": { "documentsWritten": 5 }
        }),
    )["handleId"]
        .as_u64()
        .unwrap();

    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 100.0 }),
    );
    // Nested writes 4 docs then rolls back — writes don't consume budget!
    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": true, "nowMs": 100.0 }),
    );
    for i in 0..4 {
        let id = call_ok(
            &mut reg,
            "dbInsert",
            json!({
                "handleId": handle,
                "componentPath": "",
                "table": "messages",
                "value": { "author": "a", "body": format!("m{i}") },
                "nowMs": 100.0,
                "trackMetrics": true
            }),
        )["_id"]
            .as_str()
            .unwrap()
            .to_string();
        // Also read it so reads fold into parent on rollback
        call_ok(
            &mut reg,
            "dbGet",
            json!({
                "handleId": handle,
                "componentPath": "",
                "table": "messages",
                "id": id,
                "trackMetrics": true
            }),
        );
    }
    call_ok(
        &mut reg,
        "rollbackTransaction",
        json!({ "handleId": handle, "isNested": true }),
    );

    let metrics = call_ok(
        &mut reg,
        "getTransactionMetrics",
        json!({ "handleId": handle }),
    );
    assert_eq!(metrics["documentsWritten"]["used"], json!(0));
    assert_eq!(metrics["documentsRead"]["used"], json!(4));

    // Parent can still write 4 docs without exceeding limit of 5
    for i in 0..4 {
        call_ok(
            &mut reg,
            "dbInsert",
            json!({
                "handleId": handle,
                "componentPath": "",
                "table": "messages",
                "value": { "author": "b", "body": format!("p{i}") },
                "nowMs": 100.0,
                "trackMetrics": true
            }),
        );
    }
    call_ok(
        &mut reg,
        "commitTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 105.0 }),
    );
    assert_eq!(
        call_ok(
            &mut reg,
            "dbCount",
            json!({ "handleId": handle, "componentPath": "", "table": "messages" })
        ),
        json!(4)
    );
}

#[test]
fn test_multi_component_transactions_and_normalize_id() {
    let mut reg = ConvexRegistry::new();
    let handle = call_ok(
        &mut reg,
        "createInstance",
        json!({ "schema": messages_schema() }),
    )["handleId"]
        .as_u64()
        .unwrap();

    call_ok(
        &mut reg,
        "registerComponent",
        json!({
            "handleId": handle,
            "componentPath": "counter",
            "schema": {
                "schemaValidation": true,
                "tables": {
                    "counts": {
                        "indexes": [],
                        "vectorIndexes": [],
                        "documentType": {
                            "type": "object",
                            "value": {
                                "n": { "fieldType": { "type": "number" }, "optional": false }
                            }
                        }
                    }
                }
            }
        }),
    );

    call_ok(
        &mut reg,
        "beginTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 100.0 }),
    );
    let msg_id = call_ok(
        &mut reg,
        "dbInsert",
        json!({
            "handleId": handle,
            "componentPath": "",
            "table": "messages",
            "value": { "author": "a", "body": "b" },
            "nowMs": 100.0
        }),
    )["_id"]
        .as_str()
        .unwrap()
        .to_string();
    let cnt_id = call_ok(
        &mut reg,
        "dbInsert",
        json!({
            "handleId": handle,
            "componentPath": "counter",
            "table": "counts",
            "value": { "n": 7 },
            "nowMs": 100.0
        }),
    )["_id"]
        .as_str()
        .unwrap()
        .to_string();
    call_ok(
        &mut reg,
        "commitTransaction",
        json!({ "handleId": handle, "isNested": false, "nowMs": 105.0 }),
    );

    // normalizeId checks table name
    assert_eq!(
        call_ok(
            &mut reg,
            "dbNormalizeId",
            json!({ "table": "messages", "idString": msg_id })
        )["id"],
        json!(msg_id)
    );
    assert_eq!(
        call_ok(
            &mut reg,
            "dbNormalizeId",
            json!({ "table": "counts", "idString": msg_id })
        )["id"],
        JsonValue::Null
    );

    // Wrong table ID in dbGet errors with exact message
    let err = call_err(
        &mut reg,
        "dbGet",
        json!({
            "handleId": handle,
            "componentPath": "counter",
            "table": "counts",
            "id": msg_id
        }),
    );
    assert_eq!(
        err,
        "Invalid argument `id`, expected ID in table 'counts' but got ID in table 'messages'"
    );

    // Component doc is accessible in component, not in root
    assert_eq!(
        call_ok(
            &mut reg,
            "dbGet",
            json!({ "handleId": handle, "componentPath": "counter", "table": "counts", "id": cnt_id })
        )["n"],
        json!(7)
    );
    assert_eq!(
        call_ok(
            &mut reg,
            "dbGet",
            json!({ "handleId": handle, "componentPath": "", "table": "counts", "id": cnt_id })
        ),
        JsonValue::Null
    );
}
