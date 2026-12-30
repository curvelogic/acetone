//! The JSON form of a value (ADR-0105).
//!
//! Everything acetone writes as JSON uses [`to_json`], and import reads it
//! back with [`from_json`], so a value written by one part is the same value
//! when another reads it.
//!
//! | value | JSON |
//! |---|---|
//! | null, boolean, string | the same |
//! | integer | a number written without a fraction or exponent |
//! | float | a number written with one, such as `1.0` or `1e+16` |
//! | float that is not a number, or infinite | `{"$type": "float", "value": "NaN"}`, or `"Infinity"`, or `"-Infinity"` |
//! | bytes | `{"$type": "bytes", "hex": "00ff"}` |
//! | date | `{"$type": "date", "days": 20000}` |
//! | time | `{"$type": "time", "nanos": 1}` |
//! | datetime | `{"$type": "datetime", "epoch_nanos": 1, "offset_minutes": 60}` |
//! | duration | `{"$type": "duration", "months": 1, "days": 2, "nanos": 3}` |
//! | list | an array |
//!
//! The members are the fields of the types in this crate. No stored value is
//! an object, so one with `$type` is never anything else.

use std::fmt;

use serde::Deserializer as _;
use serde::de::{MapAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Value as Json, json};
use thiserror::Error;

use crate::coerce::{CoercionError, parse_integer};
use crate::schema::PropertyType;
use crate::values::MAX_DEPTH;
use crate::{Date, DateTime, Duration, MAX_OFFSET_MINUTES, NANOS_PER_DAY, Time, Value};

/// The member that marks an object as a value JSON has no form for.
pub const TYPE_MEMBER: &str = "$type";

/// Why JSON is not a value.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum JsonValueError {
    /// Text that is not one JSON value.
    #[error("{0}")]
    Syntax(String),
    /// An object without `$type`.
    #[error("nested objects are not supported (spec §2)")]
    Object,
    /// Lists nested deeper than a value can be.
    #[error("lists are nested more than {MAX_DEPTH} deep")]
    Depth,
    /// An integer outside the 64-bit range.
    #[error("{0} (quote it to import text, or write an exponent to import a float)")]
    Integer(CoercionError),
    /// A number past the largest float.
    #[error("{0}")]
    Float(CoercionError),
    /// An object whose `$type` is not one acetone writes.
    #[error(
        "{0} is not a type of value; \"$type\" is one of float, bytes, date, time, datetime and duration"
    )]
    UnknownType(String),
    /// An object with a known `$type` and the wrong members.
    #[error("not a {ty}: {reason}")]
    Tagged {
        /// The `$type`.
        ty: &'static str,
        /// What is wrong.
        reason: String,
    },
}

/// `value` as JSON. Every value has a form.
pub fn to_json(value: &Value) -> Json {
    match value {
        Value::Null => Json::Null,
        Value::Bool(b) => Json::Bool(*b),
        Value::Int(i) => Json::from(*i),
        Value::Float(f) => float_to_json(*f),
        Value::String(s) => Json::String(s.clone()),
        Value::Bytes(b) => json!({ TYPE_MEMBER: "bytes", "hex": hex(b) }),
        Value::Date(d) => json!({ TYPE_MEMBER: "date", "days": d.days }),
        Value::Time(t) => json!({ TYPE_MEMBER: "time", "nanos": t.nanos }),
        Value::DateTime(dt) => json!({
            TYPE_MEMBER: "datetime",
            "epoch_nanos": dt.epoch_nanos,
            "offset_minutes": dt.offset_minutes,
        }),
        Value::Duration(d) => json!({
            TYPE_MEMBER: "duration",
            "months": d.months,
            "days": d.days,
            "nanos": d.nanos,
        }),
        Value::List(items) => Json::Array(items.iter().map(to_json).collect()),
    }
}

/// A float as JSON. `serde_json` writes a float with a fraction or an
/// exponent, whatever its value.
pub fn float_to_json(float: f64) -> Json {
    match serde_json::Number::from_f64(float) {
        Some(number) => Json::Number(number),
        None => {
            let name = if float.is_nan() {
                "NaN"
            } else if float > 0.0 {
                "Infinity"
            } else {
                "-Infinity"
            };
            json!({ TYPE_MEMBER: "float", "value": name })
        }
    }
}

/// Read `text`, one whole JSON value, as a [`Value`].
///
/// It takes text, not a parsed value, because a parsed number no longer says
/// whether it was written as an integer: one that is must fit 64 bits, and
/// one with a fraction or an exponent is a float (ADR-0101).
pub fn from_json(text: &str) -> Result<Value, JsonValueError> {
    let raw: &RawValue = serde_json::from_str(text).map_err(syntax)?;
    read(raw.get(), 0)
}

fn syntax(error: serde_json::Error) -> JsonValueError {
    JsonValueError::Syntax(error.to_string())
}

/// Read `text`, which the parser has checked and has no space round it, at
/// `depth` lists down.
fn read(text: &str, depth: usize) -> Result<Value, JsonValueError> {
    if text.starts_with('{') {
        return read_tagged(text);
    }
    if text.starts_with('[') {
        if depth >= MAX_DEPTH {
            return Err(JsonValueError::Depth);
        }
        let items: Vec<&RawValue> = serde_json::from_str(text).map_err(syntax)?;
        return items
            .iter()
            .map(|item| read(item.get(), depth + 1))
            .collect::<Result<_, _>>()
            .map(Value::List);
    }
    if let Some(integer) = parse_integer(text) {
        return integer.map(Value::Int).map_err(JsonValueError::Integer);
    }
    // JSON never spells an infinity, so the float rule for text is the rule
    // for this too.
    if text.starts_with(|c: char| c == '-' || c.is_ascii_digit()) {
        return PropertyType::Float
            .coerce(Value::String(text.to_owned()))
            .map_err(JsonValueError::Float);
    }
    match serde_json::from_str(text).map_err(syntax)? {
        Json::Null => Ok(Value::Null),
        Json::Bool(b) => Ok(Value::Bool(b)),
        Json::String(s) => Ok(Value::String(s)),
        _ => Err(JsonValueError::Syntax("expected a plain value".into())),
    }
}

/// Read an object that stands for a value JSON has no form for.
fn read_tagged(text: &str) -> Result<Value, JsonValueError> {
    let members = members(text)?;
    let Some((_, tag)) = members.iter().find(|(name, _)| name == TYPE_MEMBER) else {
        return Err(JsonValueError::Object);
    };
    let unknown = || JsonValueError::UnknownType(crate::coerce::shorten(tag.get()));
    let Ok(tag) = serde_json::from_str::<String>(tag.get()) else {
        return Err(unknown());
    };
    let tagged = |ty, names| Tagged::new(ty, &members, names);
    Ok(match tag.as_str() {
        "float" => {
            let object = tagged("float", &["value"])?;
            Value::Float(match object.string(0)?.as_str() {
                "NaN" => f64::NAN,
                "Infinity" => f64::INFINITY,
                "-Infinity" => f64::NEG_INFINITY,
                _ => {
                    return Err(object.error(
                        "\"value\" is one of \"NaN\", \"Infinity\" and \"-Infinity\"; \
                         write any other float as a number",
                    ));
                }
            })
        }
        "bytes" => {
            let object = tagged("bytes", &["hex"])?;
            Value::Bytes(
                unhex(&object.string(0)?)
                    .ok_or_else(|| object.error("\"hex\" is not pairs of hex digits"))?,
            )
        }
        "date" => {
            let object = tagged("date", &["days"])?;
            Value::Date(Date {
                days: object.integer(0)?,
            })
        }
        "time" => {
            let object = tagged("time", &["nanos"])?;
            let nanos = u64::try_from(object.integer(0)?)
                .ok()
                .filter(|nanos| *nanos < NANOS_PER_DAY)
                .ok_or_else(|| object.error("\"nanos\" is not within one day"))?;
            Value::Time(Time { nanos })
        }
        "datetime" => {
            let object = tagged("datetime", &["epoch_nanos", "offset_minutes"])?;
            let offset_minutes = i16::try_from(object.integer(1)?)
                .ok()
                .filter(|offset| (-MAX_OFFSET_MINUTES..=MAX_OFFSET_MINUTES).contains(offset))
                .ok_or_else(|| object.error("\"offset_minutes\" is more than 18 hours"))?;
            Value::DateTime(DateTime {
                epoch_nanos: object.integer(0)?,
                offset_minutes,
            })
        }
        "duration" => {
            let object = tagged("duration", &["months", "days", "nanos"])?;
            Value::Duration(Duration {
                months: object.integer(0)?,
                days: object.integer(1)?,
                nanos: object.integer(2)?,
            })
        }
        _ => return Err(unknown()),
    })
}

/// The members of an object with a known `$type`, in the order asked for.
struct Tagged<'a> {
    ty: &'static str,
    names: &'static [&'static str],
    members: Vec<&'a RawValue>,
}

impl<'a> Tagged<'a> {
    /// Checks that `members` are `$type` and `names`, each once.
    fn new(
        ty: &'static str,
        members: &[(String, &'a RawValue)],
        names: &'static [&'static str],
    ) -> Result<Self, JsonValueError> {
        let mut object = Tagged {
            ty,
            names,
            members: Vec::new(),
        };
        for name in names {
            match members.iter().find(|(member, _)| member == name) {
                Some((_, value)) => object.members.push(value),
                None => return Err(object.error(&format!("{name:?} is missing"))),
            }
        }
        if members.len() > names.len() + 1 {
            let expected: Vec<String> = names.iter().map(|name| format!("{name:?}")).collect();
            return Err(object.error(&format!(
                "it has more members than \"$type\" and {}, or one of them twice",
                expected.join(", ")
            )));
        }
        Ok(object)
    }

    fn error(&self, reason: &str) -> JsonValueError {
        JsonValueError::Tagged {
            ty: self.ty,
            reason: reason.to_owned(),
        }
    }

    fn integer(&self, at: usize) -> Result<i64, JsonValueError> {
        match parse_integer(self.members[at].get()) {
            Some(Ok(integer)) => Ok(integer),
            Some(Err(e)) => Err(self.error(&format!("{:?}: {e}", self.names[at]))),
            None => Err(self.error(&format!("{:?} is not an integer", self.names[at]))),
        }
    }

    fn string(&self, at: usize) -> Result<String, JsonValueError> {
        serde_json::from_str(self.members[at].get())
            .map_err(|_| self.error(&format!("{:?} is not a string", self.names[at])))
    }
}

/// The members of a JSON object, in order, a repeated name repeated, so that
/// the caller can refuse it.
pub fn members(text: &str) -> Result<Vec<(String, &RawValue)>, JsonValueError> {
    struct Members;
    impl<'de> Visitor<'de> for Members {
        type Value = Vec<(String, &'de RawValue)>;

        fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("an object")
        }

        fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
            let mut members = Vec::new();
            while let Some(member) = map.next_entry()? {
                members.push(member);
            }
            Ok(members)
        }
    }
    let mut json = serde_json::Deserializer::from_str(text);
    let members = json.deserialize_map(Members).map_err(syntax)?;
    json.end().map_err(syntax)?;
    Ok(members)
}

/// `bytes` in lower-case hex.
fn hex(bytes: &[u8]) -> String {
    use fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

fn unhex(text: &str) -> Option<Vec<u8>> {
    let digit = |b: u8| (b as char).to_digit(16).map(|d| d as u8);
    let (pairs, rest) = text.as_bytes().as_chunks::<2>();
    if !rest.is_empty() {
        return None;
    }
    pairs
        .iter()
        .map(|[high, low]| Some(digit(*high)? << 4 | digit(*low)?))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::values::encode_value;
    use proptest::prelude::*;

    fn any_value() -> impl Strategy<Value = Value> {
        let scalar = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(Value::Int),
            any::<u64>().prop_map(|bits| Value::Float(f64::from_bits(bits))),
            // Whole floats, which read as integers if written without care.
            any::<i64>().prop_map(|i| Value::Float(i as f64)),
            any::<String>().prop_map(Value::String),
            any::<Vec<u8>>().prop_map(Value::Bytes),
            any::<i64>().prop_map(|days| Value::Date(Date { days })),
            (0..NANOS_PER_DAY).prop_map(|nanos| Value::Time(Time { nanos })),
            (any::<i64>(), -MAX_OFFSET_MINUTES..=MAX_OFFSET_MINUTES).prop_map(
                |(epoch_nanos, offset_minutes)| Value::DateTime(DateTime {
                    epoch_nanos,
                    offset_minutes
                })
            ),
            any::<(i64, i64, i64)>().prop_map(|(months, days, nanos)| Value::Duration(Duration {
                months,
                days,
                nanos
            })),
        ];
        scalar.prop_recursive(4, 32, 6, |inner| {
            prop::collection::vec(inner, 0..6).prop_map(Value::List)
        })
    }

    /// What is stored for a value: it tells `0.0` from `-0.0` and an integer
    /// from a float, and has one NaN.
    fn stored(value: &Value) -> Vec<u8> {
        encode_value(value).expect("storable")
    }

    proptest! {
        #[test]
        fn every_value_reads_back_as_what_is_stored(value in any_value()) {
            let json = to_json(&value);
            for text in [json.to_string(), format!("{json:#}")] {
                let read = from_json(&text).expect("reads back");
                prop_assert_eq!(stored(&read), stored(&value), "{}", text);
            }
        }

        #[test]
        fn a_declared_type_reads_the_text_of_its_json(value in any_value()) {
            let Some(ty) = PropertyType::of(&value) else { return Ok(()) };
            // Text for a string is the string, and for a float a number.
            if matches!(ty, PropertyType::String | PropertyType::Float) {
                return Ok(());
            }
            let text = to_json(&value).to_string();
            let read = ty.coerce(Value::String(text)).expect("reads back");
            prop_assert_eq!(stored(&read), stored(&value));
        }

        #[test]
        fn text_from_outside_never_panics(text in "[\\[{}\\]\",:$typehxdas0-9.eE+ -]{0,40}") {
            let _ = from_json(&text);
        }
    }

    #[test]
    fn a_float_has_a_fraction_or_an_exponent() {
        for (float, text) in [
            (1.0, "1.0"),
            (-0.0, "-0.0"),
            (1e15, "1000000000000000.0"),
            (1e16, "1e+16"),
            (1.5, "1.5"),
        ] {
            assert_eq!(to_json(&Value::Float(float)).to_string(), text);
        }
    }

    #[test]
    fn the_tagged_forms_are_pinned() {
        for (value, text) in [
            (
                Value::Bytes(vec![0, 255]),
                r#"{"$type":"bytes","hex":"00ff"}"#,
            ),
            (
                Value::Date(Date { days: -1 }),
                r#"{"$type":"date","days":-1}"#,
            ),
            (
                Value::Time(Time { nanos: 7 }),
                r#"{"$type":"time","nanos":7}"#,
            ),
            (
                Value::DateTime(DateTime {
                    epoch_nanos: 5,
                    offset_minutes: -60,
                }),
                r#"{"$type":"datetime","epoch_nanos":5,"offset_minutes":-60}"#,
            ),
            (
                Value::Duration(Duration {
                    months: 1,
                    days: 2,
                    nanos: 3,
                }),
                r#"{"$type":"duration","days":2,"months":1,"nanos":3}"#,
            ),
            (
                Value::Float(f64::NEG_INFINITY),
                r#"{"$type":"float","value":"-Infinity"}"#,
            ),
        ] {
            assert_eq!(to_json(&value).to_string(), text);
            assert_eq!(from_json(text), Ok(value));
        }
        assert_eq!(
            to_json(&Value::Float(f64::NAN)).to_string(),
            r#"{"$type":"float","value":"NaN"}"#
        );
    }

    #[test]
    fn what_is_not_a_value_is_refused() {
        for (text, says) in [
            ("", "EOF"),
            ("1 2", "trailing"),
            ("{}", "nested objects are not supported"),
            (r#"{"a":1}"#, "nested objects are not supported"),
            (r#"[{"a":1}]"#, "nested objects are not supported"),
            (r#"{"$type":"map"}"#, "\"map\" is not a type of value"),
            (r#"{"$type":3}"#, "3 is not a type of value"),
            (r#"{"$type":"date"}"#, "not a date: \"days\" is missing"),
            (
                r#"{"$type":"date","days":1.0}"#,
                "\"days\" is not an integer",
            ),
            (
                r#"{"$type":"date","days":"1"}"#,
                "\"days\" is not an integer",
            ),
            (
                r#"{"$type":"date","days":9223372036854775808}"#,
                "does not fit a 64-bit integer",
            ),
            (r#"{"$type":"date","days":1,"days":2}"#, "one of them twice"),
            (r#"{"$type":"date","days":1,"x":2}"#, "more members"),
            (
                r#"{"$type":"date","$type":"date","days":1}"#,
                "one of them twice",
            ),
            (r#"{"$type":"time","nanos":-1}"#, "within one day"),
            (
                r#"{"$type":"time","nanos":86400000000000}"#,
                "within one day",
            ),
            (
                r#"{"$type":"datetime","epoch_nanos":0,"offset_minutes":1081}"#,
                "more than 18 hours",
            ),
            (r#"{"$type":"bytes","hex":"0"}"#, "pairs of hex digits"),
            (r#"{"$type":"bytes","hex":"0é"}"#, "pairs of hex digits"),
            (r#"{"$type":"bytes","hex":1}"#, "\"hex\" is not a string"),
            (r#"{"$type":"float","value":"1.5"}"#, "as a number"),
            ("10000000000000000000", "quote it to import text"),
            ("1e999", "does not fit a 64-bit float"),
        ] {
            let error = from_json(text).expect_err(text).to_string();
            assert!(error.contains(says), "{text}: {error}");
        }
    }

    #[test]
    fn lists_nest_as_deep_as_a_stored_value_and_no_deeper() {
        let nested = |depth: usize| "[".repeat(depth) + &"]".repeat(depth);
        let deepest = from_json(&nested(MAX_DEPTH)).expect("at the limit");
        assert_eq!(to_json(&deepest).to_string(), nested(MAX_DEPTH));
        assert_eq!(
            from_json(&nested(MAX_DEPTH + 1)),
            Err(JsonValueError::Depth)
        );
        assert_eq!(from_json(&nested(100_000)), Err(JsonValueError::Depth));
    }
}
