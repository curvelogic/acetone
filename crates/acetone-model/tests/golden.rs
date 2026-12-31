//! Golden byte-exact fixtures for the normative spec §3.4 encodings.
//!
//! These vectors are the **format_version 1 and 2 fixtures**. They pin the
//! on-disk byte form of keys and values; every root hash in every acetone
//! repository ultimately depends on them.
//!
//! **Changing any expected byte string here is a format change**: per
//! CLAUDE.md Load-Bearing Invariant 2 and spec §10 it requires a
//! `format_version` bump in the manifest header (and, pre-1.0, an
//! `acetone migrate` history rewrite). Do not "fix" a failing golden test
//! by updating the fixture unless that is a deliberate, ADR-recorded
//! format revision.
//!
//! CBOR fixtures for primitives are cross-checked against RFC 8949
//! Appendix A; temporal and key fixtures were computed independently of
//! the implementation.
//!
//! Each vector is pinned here and nowhere else. The tree nodes are pinned in
//! `acetone-prolly`'s golden suite, and the `conflicts` map, and what a
//! transaction stores for an integer under a float key, in `acetone-graph`'s.

use acetone_model::graph_keys::{
    EdgeKey, IndexEntry, LabelEntry, NodeKey, label_entry_prefix, node_label_prefix,
};
use acetone_model::manifest::{LabelMap, Manifest, MapRoot};
use acetone_model::records::{EdgeRecord, NodeRecord};
use acetone_model::schema::{
    IndexDef, LabelDef, PropertyType, RelTypeDef, SchemaEntry, schema_kind_prefix,
};
use acetone_model::{Date, DateTime, Duration, Time, Value};
use acetone_model::{keys, values};
use acetone_prolly::{ChunkParams, Hash};
use std::collections::BTreeMap;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn unhex(s: &str) -> Vec<u8> {
    assert!(s.len().is_multiple_of(2), "odd hex literal");
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).expect("hex"))
        .collect()
}

#[track_caller]
fn assert_value_golden(value: Value, expected_hex: &str) {
    let encoded = values::encode_value(&value).expect("encode");
    assert_eq!(
        hex(&encoded),
        expected_hex,
        "value encoding changed for {value:?} — this is a format_version bump"
    );
    let decoded = values::decode_value(&unhex(expected_hex)).expect("decode");
    assert_eq!(values::encode_value(&decoded).unwrap(), encoded);
}

#[track_caller]
fn assert_key_golden(tuple: &[Value], expected_hex: &str) {
    let encoded = keys::encode_key(tuple).expect("encode");
    assert_eq!(
        hex(&encoded),
        expected_hex,
        "key encoding changed for {tuple:?} — this is a format_version bump"
    );
    let decoded = keys::decode_key(&unhex(expected_hex)).expect("decode");
    assert_eq!(decoded, tuple);
}

#[test]
fn golden_values_scalars() {
    assert_value_golden(Value::Null, "f6");
    assert_value_golden(Value::Bool(false), "f4");
    assert_value_golden(Value::Bool(true), "f5");

    assert_value_golden(Value::Int(0), "00");
    assert_value_golden(Value::Int(1), "01");
    assert_value_golden(Value::Int(10), "0a");
    assert_value_golden(Value::Int(23), "17");
    assert_value_golden(Value::Int(24), "1818");
    assert_value_golden(Value::Int(25), "1819");
    assert_value_golden(Value::Int(42), "182a");
    assert_value_golden(Value::Int(100), "1864");
    assert_value_golden(Value::Int(1000), "1903e8");
    assert_value_golden(Value::Int(1_000_000), "1a000f4240");
    assert_value_golden(Value::Int(1_000_000_000_000), "1b000000e8d4a51000");
    assert_value_golden(Value::Int(-1), "20");
    assert_value_golden(Value::Int(-10), "29");
    assert_value_golden(Value::Int(-42), "3829");
    assert_value_golden(Value::Int(-100), "3863");
    assert_value_golden(Value::Int(-1000), "3903e7");
    assert_value_golden(Value::Int(i64::MAX), "1b7fffffffffffffff");
    assert_value_golden(Value::Int(i64::MIN), "3b7fffffffffffffff");

    assert_value_golden(Value::Float(0.0), "f90000");
    assert_value_golden(Value::Float(-0.0), "f98000");
    assert_value_golden(Value::Float(5.960_464_477_539_063e-8), "f90001");
    assert_value_golden(Value::Float(0.000_061_035_156_25), "f90400");
    assert_value_golden(Value::Float(0.5), "f93800");
    assert_value_golden(Value::Float(1.0), "f93c00");
    assert_value_golden(Value::Float(1.1), "fb3ff199999999999a");
    assert_value_golden(Value::Float(1.5), "f93e00");
    assert_value_golden(Value::Float(-4.0), "f9c400");
    assert_value_golden(Value::Float(-4.1), "fbc010666666666666");
    assert_value_golden(Value::Float(65504.0), "f97bff");
    assert_value_golden(Value::Float(100_000.0), "fa47c35000");
    assert_value_golden(Value::Float(3.402_823_466_385_288_6e38), "fa7f7fffff");
    assert_value_golden(Value::Float(1.0e300), "fb7e37e43c8800759c");
    assert_value_golden(Value::Float(std::f64::consts::PI), "fb400921fb54442d18");
    assert_value_golden(Value::Float(f64::INFINITY), "f97c00");
    assert_value_golden(Value::Float(f64::NEG_INFINITY), "f9fc00");
    assert_value_golden(Value::Float(f64::NAN), "f97e00");

    assert_value_golden(Value::String(String::new()), "60");
    assert_value_golden(Value::String("a".into()), "6161");
    assert_value_golden(Value::String("IETF".into()), "6449455446");
    assert_value_golden(Value::String("\u{fc}".into()), "62c3bc");
    assert_value_golden(Value::String("\u{6c34}".into()), "63e6b0b4");

    assert_value_golden(Value::Bytes(vec![]), "40");
    assert_value_golden(Value::Bytes(vec![1, 2, 3, 4]), "4401020304");
}

#[test]
fn golden_values_temporal() {
    // 2022-01-01 is 18993 days after the epoch.
    assert_value_golden(Value::Date(Date { days: 18993 }), "d864194a31");
    // 1969-12-31.
    assert_value_golden(Value::Date(Date { days: -1 }), "d86420");
    // Noon: 43_200_000_000_000 ns.
    assert_value_golden(
        Value::Time(Time {
            nanos: 43_200_000_000_000,
        }),
        "da000121741b0000274a48a78000",
    );
    assert_value_golden(Value::Time(Time { nanos: 0 }), "da0001217400");
    // 2023-11-14T22:13:20Z as 1_700_000_000_000_000_000 ns, offset +01:00.
    assert_value_golden(
        Value::DateTime(DateTime {
            epoch_nanos: 1_700_000_000_000_000_000,
            offset_minutes: 60,
        }),
        "da00012175821b17979cfe362a0000183c",
    );
    assert_value_golden(
        Value::DateTime(DateTime {
            epoch_nanos: 0,
            offset_minutes: 0,
        }),
        "da00012175820000",
    );
    assert_value_golden(
        Value::Duration(Duration {
            months: 1,
            days: 2,
            nanos: 3,
        }),
        "da0001217683010203",
    );
    assert_value_golden(
        Value::Duration(Duration {
            months: -1,
            days: -2,
            nanos: -3,
        }),
        "da0001217683202122",
    );
}

#[test]
fn golden_values_lists() {
    assert_value_golden(Value::List(vec![]), "80");
    assert_value_golden(
        Value::List(vec![Value::Int(1), Value::Int(2), Value::Int(3)]),
        "83010203",
    );
    assert_value_golden(
        Value::List(vec![
            Value::String("a".into()),
            Value::List(vec![Value::Bool(true), Value::Null]),
        ]),
        "82616182f5f6",
    );
}

#[test]
fn golden_keys_scalars() {
    assert_key_golden(&[Value::Null], "01");
    assert_key_golden(&[Value::Bool(false)], "02");
    assert_key_golden(&[Value::Bool(true)], "03");

    assert_key_golden(&[Value::Int(0)], "048000000000000000");
    assert_key_golden(&[Value::Int(1)], "048000000000000001");
    assert_key_golden(&[Value::Int(42)], "04800000000000002a");
    assert_key_golden(&[Value::Int(-1)], "047fffffffffffffff");
    assert_key_golden(&[Value::Int(i64::MIN)], "040000000000000000");
    assert_key_golden(&[Value::Int(i64::MAX)], "04ffffffffffffffff");

    assert_key_golden(&[Value::Float(0.0)], "058000000000000000");
    // A key has one zero.
    assert_key_golden(&[Value::Float(-0.0)], "058000000000000000");
    assert_key_golden(&[Value::Float(1.0)], "05bff0000000000000");
    assert_key_golden(&[Value::Float(-1.0)], "05400fffffffffffff");
    assert_key_golden(&[Value::Float(std::f64::consts::PI)], "05c00921fb54442d18");
    assert_key_golden(&[Value::Float(-std::f64::consts::PI)], "053ff6de04abbbd2e7");
    assert_key_golden(&[Value::Float(f64::NEG_INFINITY)], "05000fffffffffffff");
    assert_key_golden(&[Value::Float(f64::INFINITY)], "05fff0000000000000");

    assert_key_golden(&[Value::String(String::new())], "060000000000000000f7");
    assert_key_golden(&[Value::String("a".into())], "066100000000000000f8");
    assert_key_golden(&[Value::String("Host".into())], "06486f737400000000fb");
    assert_key_golden(&[Value::String("\u{6c34}".into())], "06e6b0b40000000000fa");
    assert_key_golden(
        &[Value::String("abcdefgh".into())],
        "066162636465666768ff0000000000000000f7",
    );
    assert_key_golden(
        &[Value::String("abcdefghi".into())],
        "066162636465666768ff6900000000000000f8",
    );

    assert_key_golden(&[Value::Bytes(vec![])], "070000000000000000f7");
    assert_key_golden(&[Value::Bytes(vec![0, 0])], "070000000000000000f9");
    assert_key_golden(
        &[Value::Bytes((0..12).collect())],
        "070001020304050607ff08090a0b00000000fb",
    );
}

#[test]
fn golden_keys_temporal() {
    assert_key_golden(&[Value::Date(Date { days: 0 })], "088000000000000000");
    assert_key_golden(&[Value::Date(Date { days: 18993 })], "088000000000004a31");
    assert_key_golden(&[Value::Date(Date { days: -1 })], "087fffffffffffffff");
    assert_key_golden(&[Value::Time(Time { nanos: 0 })], "090000000000000000");
    assert_key_golden(
        &[Value::Time(Time {
            nanos: 43_200_000_000_000,
        })],
        "090000274a48a78000",
    );
    assert_key_golden(
        &[Value::DateTime(DateTime {
            epoch_nanos: 0,
            offset_minutes: 0,
        })],
        "0a80000000000000008000",
    );
    assert_key_golden(
        &[Value::DateTime(DateTime {
            epoch_nanos: 1_700_000_000_000_000_000,
            offset_minutes: 60,
        })],
        "0a97979cfe362a0000803c",
    );
    assert_key_golden(
        &[Value::Duration(Duration {
            months: 1,
            days: 2,
            nanos: 3,
        })],
        "0b800000000000000180000000000000028000000000000003",
    );
    assert_key_golden(
        &[Value::Duration(Duration {
            months: -1,
            days: -2,
            nanos: -3,
        })],
        "0b7fffffffffffffff7ffffffffffffffe7ffffffffffffffd",
    );
}

#[test]
fn golden_keys_tuples_and_lists() {
    // A realistic node key: (label-ish string, int id).
    assert_key_golden(
        &[Value::String("Host".into()), Value::Int(42)],
        "06486f737400000000fb04800000000000002a",
    );
    assert_key_golden(&[Value::List(vec![])], "0c00");
    assert_key_golden(
        &[Value::List(vec![Value::Int(1), Value::String("a".into())])],
        "0c048000000000000001066100000000000000f800",
    );
    assert_key_golden(
        &[Value::List(vec![Value::List(vec![Value::Null])])],
        "0c0c010000",
    );
}

// ---------------------------------------------------------------------------
// Spec §3.3 map layouts (ADR-0008) — format_version 1 and 2 fixtures
// ---------------------------------------------------------------------------

fn host_web1() -> NodeKey {
    NodeKey::new("Host", vec![Value::String("web1".into())]).expect("valid")
}

fn service_db() -> NodeKey {
    NodeKey::new("Service", vec![Value::String("db".into())]).expect("valid")
}

#[test]
fn golden_node_keys() {
    // List element wrapping String("Host"), String("web1"):
    // 0c · string "Host" (one padded group, marker fb) · string "web1" ·
    // list end 00. Verified by hand against the pinned key primitives.
    let node = host_web1();
    let bytes = node.encode().expect("encode");
    assert_eq!(hex(&bytes), "0c06486f737400000000fb067765623100000000fb00");
    assert_eq!(NodeKey::decode(&bytes).expect("decode"), node);
    // The label prefix is the list opening plus the label element only.
    assert_eq!(hex(&node_label_prefix("Host")), "0c06486f737400000000fb");
}

#[test]
fn golden_edge_keys() {
    let edge = EdgeKey::new(host_web1(), "DEPENDS_ON", service_db(), Value::Null).expect("valid");
    // fwd = src node key ++ string "DEPENDS_ON" ++ dst node key ++ null.
    assert_eq!(
        hex(&edge.encode_fwd().expect("encode")),
        "0c06486f737400000000fb067765623100000000fb00\
         06444550454e44535fff4f4e000000000000f9\
         0c065365727669636500fe066462000000000000f900\
         01"
        .replace(char::is_whitespace, "")
    );
    // rev swaps the endpoints, nothing else.
    assert_eq!(
        hex(&edge.encode_rev().expect("encode")),
        "0c065365727669636500fe066462000000000000f900\
         06444550454e44535fff4f4e000000000000f9\
         0c06486f737400000000fb067765623100000000fb00\
         01"
        .replace(char::is_whitespace, "")
    );
}

/// A key of several values, and a surrogate key, whose one value is a ULID.
#[test]
fn golden_composite_and_surrogate_node_keys() {
    let composite = NodeKey::new(
        "Interface",
        vec![Value::String("web1".into()), Value::Int(42)],
    )
    .expect("valid");
    // The values follow the label inside the one list, in key order.
    let ulid = Value::String("01ARZ3NDEKTSV4RRFFQ69G5FAV".into());
    let surrogate = NodeKey::new("Note", vec![ulid]).expect("valid");
    for (key, expected) in [
        (
            composite,
            "0c 06496e746572666163ff6500000000000000f8 067765623100000000fb \
             04800000000000002a 00",
        ),
        (
            surrogate,
            "0c 064e6f746500000000fb \
             06303141525a334e44ff454b545356345252ff4646513639473546ff4156000000000000f9 00",
        ),
    ] {
        let bytes = key.encode().expect("encode");
        assert_eq!(hex(&bytes), expected.replace(' ', ""));
        assert_eq!(NodeKey::decode(&bytes).expect("decode"), key);
    }
}

/// A parallel edge: the discriminator's value is last in both maps.
#[test]
fn golden_discriminated_edge_keys() {
    let disc = Value::String("primary".into());
    let edge = EdgeKey::new(host_web1(), "DEPENDS_ON", service_db(), disc).expect("valid");
    let fwd = edge.encode_fwd().expect("encode");
    assert_eq!(
        hex(&fwd),
        "0c06486f737400000000fb067765623100000000fb00 \
         06444550454e44535fff4f4e000000000000f9 \
         0c065365727669636500fe066462000000000000f900 \
         067072696d61727900fe"
            .replace(' ', "")
    );
    assert_eq!(EdgeKey::decode_fwd(&fwd).expect("decode"), edge);
    let rev = edge.encode_rev().expect("encode");
    assert_eq!(
        hex(&rev),
        "0c065365727669636500fe066462000000000000f900 \
         06444550454e44535fff4f4e000000000000f9 \
         0c06486f737400000000fb067765623100000000fb00 \
         067072696d61727900fe"
            .replace(' ', "")
    );
    assert_eq!(EdgeKey::decode_rev(&rev).expect("decode"), edge);
}

#[test]
fn golden_index_entry() {
    let entry = IndexEntry::new(
        "Host",
        vec!["os".into()],
        vec![Value::String("linux".into())],
        host_web1(),
    )
    .expect("valid");
    // [label, [property names], [values], node key] — a single-property index
    // is one-element lists (composite indexes, ADR-0024 ratification/ADR-0027).
    assert_eq!(
        hex(&entry.encode().expect("encode")),
        "06486f737400000000fb0c066f73000000000000f9000c066c696e7578000000fc00\
         0c06486f737400000000fb067765623100000000fb00"
            .replace(char::is_whitespace, "")
    );
}

#[test]
fn golden_composite_index_entry() {
    let entry = IndexEntry::new(
        "Host",
        vec!["os".into(), "cores".into()],
        vec![Value::String("linux".into()), Value::Int(8)],
        host_web1(),
    )
    .expect("valid");
    // The names, then the values, each in the order the index declares.
    let bytes = entry.encode().expect("encode");
    assert_eq!(
        hex(&bytes),
        "06486f737400000000fb \
         0c 066f73000000000000f9 06636f726573000000fc 00 \
         0c 066c696e7578000000fc 048000000000000008 00 \
         0c06486f737400000000fb067765623100000000fb00"
            .replace(' ', "")
    );
    assert_eq!(IndexEntry::decode(&bytes).expect("decode"), entry);
}

/// A node that bears "Edge" as a secondary label: the label, then the node's key
/// as in `golden_node_keys`.
#[test]
fn golden_label_entry() {
    let entry = LabelEntry::new("Edge", host_web1());
    let bytes = entry.encode().expect("encode");
    assert_eq!(
        hex(&bytes),
        "064564676500000000fb 0c06486f737400000000fb067765623100000000fb00".replace(' ', "")
    );
    assert_eq!(LabelEntry::decode(&bytes).expect("decode"), entry);
    assert_eq!(hex(&label_entry_prefix("Edge")), "064564676500000000fb");
}

#[test]
fn golden_node_and_edge_records() {
    // [["Edge"], {"os": "linux", "cores": 8}] — property keys in canonical
    // (length-first) order: "os" before "cores".
    let record = NodeRecord::new(
        ["Edge".to_owned()],
        [
            ("os".to_owned(), Value::String("linux".into())),
            ("cores".to_owned(), Value::Int(8)),
        ]
        .into(),
    );
    let bytes = record.encode().expect("encode");
    assert_eq!(
        hex(&bytes),
        "82816445646765a2626f73656c696e757865636f72657308"
    );
    assert_eq!(NodeRecord::decode(&bytes).expect("decode"), record);

    // {"weight": 0.5} — bare properties map, shortest-form float.
    let edge = EdgeRecord::new([("weight".to_owned(), Value::Float(0.5))].into());
    let bytes = edge.encode().expect("encode");
    assert_eq!(hex(&bytes), "a166776569676874f93800");
    assert_eq!(EdgeRecord::decode(&bytes).expect("decode"), edge);
}

#[test]
fn golden_schema_entries() {
    let label = SchemaEntry::Label {
        name: "Host".into(),
        def: LabelDef::new(
            vec!["name".into()],
            [("os".to_owned(), PropertyType::String)].into(),
            ["os".to_owned()],
            ["serial".to_owned()],
        )
        .expect("valid"),
    };
    assert_eq!(
        hex(&label.map_key()),
        "066c6162656c000000fc06486f737400000000fb"
    );
    // {"key": ["name"], "types": {"os": "string"}, "exists": ["os"],
    //  "unique": ["serial"], "surrogate": false} in canonical field order.
    assert_eq!(
        hex(&label.encode_value()),
        "a5636b657981646e616d65657479706573a1626f7366737472696e67\
         6665786973747381626f7366756e69717565816673657269616c\
         69737572726f67617465f4"
            .replace(char::is_whitespace, "")
    );

    // A label with no key (version 2 only, ADR-0133): {"key": [], "types": {},
    // "exists": ["os"], "unique": [], "keyless": true, "surrogate": false}.
    let keyless = SchemaEntry::Label {
        name: "Audited".into(),
        def: LabelDef::keyless(BTreeMap::new(), ["os".to_owned()], []).expect("valid"),
    };
    assert_eq!(
        hex(&keyless.encode_value()),
        "a6636b657980657479706573a0\
         6665786973747381626f7366756e6971756580\
         676b65796c657373f569737572726f67617465f4"
            .replace(char::is_whitespace, "")
    );

    let rtype = SchemaEntry::RelType {
        name: "DEPENDS_ON".into(),
        def: RelTypeDef::new(Some("port".into()), BTreeMap::new(), []).expect("valid"),
    };
    assert_eq!(
        hex(&rtype.map_key()),
        "067274797065000000fc06444550454e44535fff4f4e000000000000f9"
    );
    // {"disc": "port", "types": {}, "exists": []}.
    assert_eq!(
        hex(&rtype.encode_value()),
        "a3646469736364706f7274657479706573a06665786973747380"
    );

    let index = SchemaEntry::Index {
        name: "host_os".into(),
        def: IndexDef::new("Host", vec!["os".into()]).expect("valid"),
    };
    assert_eq!(
        hex(&index.map_key()),
        "06696e646578000000fc06686f73745f6f7300fe"
    );
    // {"label": "Host", "properties": ["os"]}.
    assert_eq!(
        hex(&index.encode_value()),
        "a2656c6162656c64486f73746a70726f7065727469657381626f73"
    );

    assert_eq!(hex(&schema_kind_prefix("label")), "066c6162656c000000fc");

    // All decode back exactly.
    for entry in [label, keyless, rtype, index] {
        assert_eq!(
            SchemaEntry::decode(&entry.map_key(), &entry.encode_value()).expect("decode"),
            entry
        );
    }
}

/// The schema entries of a surrogate label, a composite key and a composite
/// index.
#[test]
fn golden_surrogate_and_composite_schema_entries() {
    let surrogate = SchemaEntry::Label {
        name: "Note".into(),
        def: LabelDef::surrogate(BTreeMap::new(), [], []).expect("valid"),
    };
    let composite_key = SchemaEntry::Label {
        name: "Interface".into(),
        def: LabelDef::new(
            vec!["host".into(), "unit".into()],
            [("unit".to_owned(), PropertyType::Int)].into(),
            [],
            [],
        )
        .expect("valid"),
    };
    let composite_index = SchemaEntry::Index {
        name: "host_os_cores".into(),
        def: IndexDef::new("Host", vec!["os".into(), "cores".into()]).expect("valid"),
    };
    for (entry, key, value) in [
        (
            // {"key": ["_id"], "types": {"_id": "string"}, "exists": [],
            //  "unique": [], "surrogate": true}
            surrogate,
            "066c6162656c000000fc 064e6f746500000000fb",
            "a5 636b6579 81635f6964 657479706573 a1635f696466737472696e67 \
             66657869737473 80 \
             66756e69717565 80 69737572726f67617465 f5",
        ),
        (
            // {"key": ["host", "unit"], "types": {"unit": "int"},
            //  "exists": [], "unique": [], "surrogate": false}
            composite_key,
            "066c6162656c000000fc 06496e746572666163ff6500000000000000f8",
            "a5 636b6579 8264686f737464756e6974 657479706573 a164756e697463696e74 \
             66657869737473 80 66756e69717565 80 69737572726f67617465 f4",
        ),
        (
            // {"label": "Host", "properties": ["os", "cores"]}
            composite_index,
            "06696e646578000000fc 06686f73745f6f735fff636f726573000000fc",
            "a2 656c6162656c 64486f7374 6a70726f70657274696573 82626f7365636f726573",
        ),
    ] {
        assert_eq!(hex(&entry.map_key()), key.replace(' ', ""));
        assert_eq!(hex(&entry.encode_value()), value.replace(' ', ""));
        assert_eq!(
            SchemaEntry::decode(&entry.map_key(), &entry.encode_value()).expect("decode"),
            entry
        );
    }
}

#[test]
fn golden_manifest() {
    let root = |seed: u8, height: u32| MapRoot {
        hash: Hash::from_bytes(&[seed; 20]).expect("SHA-1 width"),
        height,
    };
    let manifest = Manifest {
        chunk_params: ChunkParams::new(1024, 12, 65536).expect("valid"),
        schema: root(0x11, 1),
        nodes: root(0x22, 2),
        edges_fwd: root(0x33, 1),
        edges_rev: root(0x44, 1),
        indexes: [("host_os".to_owned(), root(0x55, 1))].into(),
        conflicts: None,
        mistyped_labels: Default::default(),
        secondary_labels: LabelMap::Empty,
    };
    // [2, {"nodes": …, "schema": …, "indexes": {…}, "edges_fwd": …,
    //      "edges_rev": …, "chunk_params": [1024, 12, 65536]}]
    let expected = "8202a6\
        656e6f6465738254222222222222222222222222222222222222222202\
        66736368656d618254111111111111111111111111111111111111111101\
        67696e6465786573a167686f73745f6f738254555555555555555555555555555555555555555501\
        6965646765735f667764825433333333333333333333333333333333333333330\
        16965646765735f726576825444444444444444444444444444444444444444440\
        16c6368756e6b5f706172616d73831904000c1a00010000"
        .replace(char::is_whitespace, "");
    let bytes = manifest.encode();
    assert_eq!(
        hex(&bytes),
        expected,
        "manifest encoding changed — this is a format_version bump"
    );
    assert_eq!(Manifest::decode(&bytes).expect("decode"), manifest);
    let as_version_1 = |manifest: &Manifest| Manifest {
        secondary_labels: LabelMap::Unrecorded,
        ..manifest.clone()
    };
    let version_1 = expected.replacen("8202", "8201", 1);
    assert_eq!(
        Manifest::decode(&unhex(&version_1)).expect("decode version 1"),
        as_version_1(&manifest),
        "a manifest that 0.7.0 or earlier wrote must stay readable"
    );
    assert_eq!(hex(&as_version_1(&manifest).encode()), version_1);

    // With the map of secondary labels, which comes last.
    let labelled = Manifest {
        secondary_labels: LabelMap::Stored(root(0x77, 2)),
        ..manifest.clone()
    };
    let expected_labelled = expected.replacen("8202a6", "8202a7", 1)
        + "707365636f6e646172795f6c6162656c73\
           8254777777777777777777777777777777777777777702"
            .replace(char::is_whitespace, "")
            .as_str();
    let bytes = labelled.encode();
    assert_eq!(hex(&bytes), expected_labelled);
    assert_eq!(Manifest::decode(&bytes).expect("decode"), labelled);

    // With labels that a node contradicts, which come before that map, a shorter
    // name first.
    let mistyped = Manifest {
        mistyped_labels: ["Host", "Rack", "Pdu"].map(str::to_owned).into(),
        ..labelled.clone()
    };
    let list = "6f 6d697374797065645f6c6162656c73 83 63506475 64486f7374 645261636b";
    let expected_mistyped = expected_labelled.replacen("8202a7", "8202a8", 1).replacen(
        "70736563",
        &(list.replace(' ', "") + "70736563"),
        1,
    );
    let bytes = mistyped.encode();
    assert_eq!(hex(&bytes), expected_mistyped);
    assert_eq!(Manifest::decode(&bytes).expect("decode"), mistyped);

    // Mid-merge variant carries a "conflicts" root between "indexes" and
    // "edges_fwd" (canonical key order).
    let merging = Manifest {
        conflicts: Some(root(0x66, 1)),
        ..manifest
    };
    let expected_merging = "8202a7\
        656e6f6465738254222222222222222222222222222222222222222202\
        66736368656d618254111111111111111111111111111111111111111101\
        67696e6465786573a167686f73745f6f738254555555555555555555555555555555555555555501\
        69636f6e666c69637473825466666666666666666666666666666666666666660\
        16965646765735f667764825433333333333333333333333333333333333333330\
        16965646765735f726576825444444444444444444444444444444444444444440\
        16c6368756e6b5f706172616d73831904000c1a00010000"
        .replace(char::is_whitespace, "");
    let bytes = merging.encode();
    assert_eq!(hex(&bytes), expected_merging);
    assert_eq!(Manifest::decode(&bytes).expect("decode"), merging);
    let version_1 = expected_merging.replacen("8202", "8201", 1);
    assert_eq!(
        Manifest::decode(&unhex(&version_1)).expect("decode version 1"),
        as_version_1(&merging)
    );
}
