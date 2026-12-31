//! Keys sort as a query sorts: the bytes of two encoded keys (spec §3.4)
//! compare as `ORDER BY` compares the values. Range lookups depend on it.
//!
//! It holds only between values of one type. A key puts null first and every
//! integer before every float; a query puts null last and mixes the numbers.

use acetone_cypher::exec::Value;
use acetone_model::Value as Stored;
use acetone_model::keys::encode_key;
use proptest::prelude::*;

type Pair = (Stored, Stored);

/// Two values of one type, often the same one or nearly.
fn scalars() -> impl Strategy<Value = Pair> {
    // NUL, as the framing pads with it; and U+FFFF, which UTF-16 puts after
    // the emoji.
    let text = |most| {
        let chars = prop::sample::select(vec!['\0', 'a', 'b', '\u{7f}', 'é', '\u{ffff}', '😀']);
        prop::collection::vec(chars, 0..=most).prop_map(String::from_iter)
    };
    // The framing is in groups of eight bytes, and the start they share is up
    // to several groups long.
    let strings = (text(12), text(3), text(3)).prop_map(|(start, a, b)| {
        let whole = |end| Stored::String(format!("{start}{end}"));
        (whole(a), whole(b))
    });
    let ints = (any::<i64>(), any::<i64>(), -2i64..=2).prop_flat_map(|(a, b, step)| {
        let near = a.wrapping_add(step);
        prop_oneof![Just((a, b)), Just((a, near)), Just((step, -step))]
    });
    let float = || {
        prop_oneof![
            any::<f64>().prop_filter("a key cannot be NaN", |x| !x.is_nan()),
            prop::sample::select(vec![
                0.0,
                -0.0,
                1.0,
                -1.0,
                f64::MIN_POSITIVE,
                f64::from_bits(1),
                f64::MAX,
                f64::INFINITY,
                f64::NEG_INFINITY,
            ]),
        ]
    };
    prop_oneof![
        3 => strings,
        2 => ints.prop_map(|(a, b)| (Stored::Int(a), Stored::Int(b))),
        2 => (float(), float()).prop_map(|(a, b)| (Stored::Float(a), Stored::Float(b))),
        1 => any::<(bool, bool)>().prop_map(|(a, b)| (Stored::Bool(a), Stored::Bool(b))),
    ]
}

/// Two tuples with the same types in the same places, which begin alike and
/// may be of different lengths.
fn tuples(element: BoxedStrategy<Pair>) -> impl Strategy<Value = (Vec<Stored>, Vec<Stored>)> {
    let columns = prop::collection::vec(element, 0..5);
    (columns, 0usize..5, 0usize..5, 0usize..5).prop_map(|(columns, alike, m, n)| {
        let (a, mut b): (Vec<_>, Vec<_>) = columns.into_iter().unzip();
        let alike = alike.min(a.len());
        b[..alike].clone_from_slice(&a[..alike]);
        let cut = |mut side: Vec<Stored>, by: usize| {
            side.truncate(side.len().saturating_sub(by.saturating_sub(3)));
            side
        };
        (cut(a, m), cut(b, n))
    })
}

fn values() -> BoxedStrategy<Pair> {
    let list = tuples(scalars().boxed()).prop_map(|(a, b)| (Stored::List(a), Stored::List(b)));
    prop_oneof![4 => scalars(), 1 => list].boxed()
}

fn in_a_query(value: &Stored) -> Value {
    match value {
        Stored::Bool(b) => Value::Bool(*b),
        Stored::Int(n) => Value::Int(*n),
        Stored::Float(x) => Value::Float(*x),
        Stored::String(s) => Value::String(s.clone()),
        Stored::List(items) => Value::List(items.iter().map(in_a_query).collect()),
        other => panic!("not generated: {other:?}"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(2000))]
    #[test]
    fn encoded_keys_sort_as_a_query_does((a, b) in tuples(values())) {
        let encoded = encode_key(&a).expect("encode").cmp(&encode_key(&b).expect("encode"));
        let query = |key: &[Stored]| Value::List(key.iter().map(in_a_query).collect());
        prop_assert_eq!(encoded, query(&a).global_cmp(&query(&b)));
    }
}
