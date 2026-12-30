//! The coercion table (ADR-0101): how a value from outside becomes a value
//! of the type its property declares. Import, from CSV and JSON alike, and
//! the plumbing commands all use it, so one input gives one value however it
//! arrives.
//!
//! | declared | takes |
//! |---|---|
//! | none | any value, as it is |
//! | `string` | a string |
//! | `int` | an integer; text of an integer |
//! | `float` | a float; an integer a float holds exactly; text of either |
//! | `bool` | a boolean; the text `true` or `false` |
//! | any other | a value of that type; the text of its JSON form ([`crate::json`]) |
//!
//! Null passes for every type: whether a value must be there is the key's
//! and `REQUIRE`'s business. Spaces round text are ignored, except
//! for a `string`. An integer that its type cannot hold exactly is
//! refused, because rounding would give two different keys the same value. A
//! number written with a fraction or an exponent asks for a float, and is the
//! float nearest to it.

use crate::Value;
use crate::schema::PropertyType;
use thiserror::Error;

/// Why a value could not become a value of the declared type.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[non_exhaustive]
pub enum CoercionError {
    /// Text that does not spell a value of the type.
    #[error("{text} is not a valid {}{}", .to.as_str(), form(.to))]
    Text {
        /// The text, quoted, escaped and shortened for display.
        text: String,
        /// The declared type.
        to: PropertyType,
    },
    /// An integer outside the 64-bit range.
    #[error("{0} does not fit a 64-bit integer")]
    IntegerRange(String),
    /// A number past the largest float.
    #[error("{0} does not fit a 64-bit float")]
    FloatRange(String),
    /// An integer that a float would round.
    #[error("{0} cannot be held exactly as a float")]
    Inexact(String),
    /// A value of a type the table does not convert from.
    #[error("cannot coerce {from} to {}", .to.as_str())]
    Kind {
        /// The type of the value given.
        from: &'static str,
        /// The declared type.
        to: PropertyType,
    },
}

/// For a type whose text is its JSON form (ADR-0105), what that looks like.
fn form(to: &PropertyType) -> &'static str {
    match to {
        PropertyType::Bytes => r#"; write it as {"$type": "bytes", "hex": "00ff"}"#,
        PropertyType::Date => r#"; write it as {"$type": "date", "days": 20000}"#,
        PropertyType::Time => r#"; write it as {"$type": "time", "nanos": 0}"#,
        PropertyType::DateTime => {
            r#"; write it as {"$type": "datetime", "epoch_nanos": 0, "offset_minutes": 0}"#
        }
        PropertyType::Duration => {
            r#"; write it as {"$type": "duration", "months": 0, "days": 0, "nanos": 0}"#
        }
        PropertyType::List => r#"; write it as JSON, such as [1, "two"]"#,
        _ => "",
    }
}

/// Characters of a refused value that a message shows.
const SHOWN: usize = 60;

/// `text`, cut to a length that suits a message.
pub(crate) fn shorten(text: &str) -> String {
    match text.char_indices().nth(SHOWN) {
        Some((cut, _)) => format!("{}…", &text[..cut]),
        None => text.to_owned(),
    }
}

/// Whether `text` is an integer in decimal: digits, with or without a sign.
fn is_integer(text: &str) -> bool {
    let digits = text.strip_prefix(['+', '-']).unwrap_or(text);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit())
}

/// Read `text` as a 64-bit integer: `None` if it is not an integer at all.
///
/// An integer outside the 64-bit range is an error, never a float or a
/// string: this is the one rule for integers in text, whether or not the
/// property declares a type.
pub fn parse_integer(text: &str) -> Option<Result<i64, CoercionError>> {
    is_integer(text).then(|| {
        text.parse()
            .map_err(|_| CoercionError::IntegerRange(shorten(text)))
    })
}

/// Read `text`, already trimmed, as a float.
fn parse_float(text: &str) -> Result<f64, CoercionError> {
    let float: f64 = text.parse().map_err(|_| CoercionError::Text {
        text: format!("{:?}", shorten(text)),
        to: PropertyType::Float,
    })?;
    // `1e999` is a number, and infinity is not that number. The words `inf`
    // and `NaN` ask for what they give.
    if float.is_infinite() && text.bytes().any(|b| b.is_ascii_digit()) {
        return Err(CoercionError::FloatRange(shorten(text)));
    }
    if is_integer(text) {
        // `{:.0}` writes every digit of a whole float, so it is the integer
        // itself exactly when nothing was rounded.
        let digits = |s: &str| {
            let s = s.trim_start_matches(['+', '-']).trim_start_matches('0');
            s.to_owned()
        };
        if digits(&format!("{float:.0}")) != digits(text) {
            return Err(CoercionError::Inexact(shorten(text)));
        }
        // An integer has one zero.
        if float == 0.0 {
            return Ok(0.0);
        }
    }
    Ok(float)
}

impl PropertyType {
    /// `value` as a value of this type, by the table in ADR-0101.
    ///
    /// A value this returns always satisfies [`PropertyType::matches`].
    pub fn coerce(self, value: Value) -> Result<Value, CoercionError> {
        let bad_text = |text: &str| CoercionError::Text {
            text: format!("{:?}", shorten(text)),
            to: self,
        };
        Ok(match (self, value) {
            (PropertyType::Int, Value::String(s)) => match parse_integer(s.trim()) {
                Some(read) => Value::Int(read?),
                None => return Err(bad_text(&s)),
            },
            (PropertyType::Float, Value::Int(i)) => Value::Float(parse_float(&i.to_string())?),
            (PropertyType::Float, Value::String(s)) => Value::Float(parse_float(s.trim())?),
            (PropertyType::Bool, Value::String(s)) => match s.trim() {
                "true" => Value::Bool(true),
                "false" => Value::Bool(false),
                _ => return Err(bad_text(&s)),
            },
            (_, value) if self.matches(&value) => value,
            (_, Value::String(s)) => match crate::json::from_json(&s) {
                Ok(value) if value != Value::Null && self.matches(&value) => value,
                _ => return Err(bad_text(&s)),
            },
            (_, value) => {
                return Err(CoercionError::Kind {
                    from: PropertyType::of(&value).map_or("null", PropertyType::as_str),
                    to: self,
                });
            }
        })
    }
}

impl PropertyType {
    /// `value` as it is stored under this declared type (ADR-0116): for
    /// `float`, an integer becomes the float equal to it, or is refused if no
    /// float is. Any other value is returned as it is, whether or not it
    /// [`matches`](PropertyType::matches).
    pub fn stored_form(self, value: Value) -> Result<Value, CoercionError> {
        match (self, &value) {
            (PropertyType::Float, Value::Int(i)) => {
                equal_number(&value).ok_or_else(|| CoercionError::Inexact(i.to_string()))
            }
            _ => Ok(value),
        }
    }
}

/// The float equal to an integer, or the integer equal to a float: `1.0` for
/// `1`, and `1` for `1.0`. `None` if there is none, or if `value` is no number.
pub fn equal_number(value: &Value) -> Option<Value> {
    /// The first float past the largest integer.
    const LIMIT: f64 = 9_223_372_036_854_775_808.0;
    match value {
        Value::Int(i) => {
            let float = *i as f64;
            // `as` would give `i64::MAX` for the limit, which is not equal.
            (float < LIMIT && float as i64 == *i).then_some(Value::Float(float))
        }
        Value::Float(f) if f.fract() == 0.0 && (-LIMIT..LIMIT).contains(f) => {
            Some(Value::Int(*f as i64))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn text(s: &str) -> Value {
        Value::String(s.to_owned())
    }

    fn refused(ty: PropertyType, value: Value) -> String {
        ty.coerce(value).expect_err("refused").to_string()
    }

    #[test]
    fn a_refusal_shows_a_form_that_is_taken() {
        use PropertyType::*;
        for ty in [Bytes, Date, Time, DateTime, Duration, List] {
            let message = refused(ty, text("2020-01-01"));
            let example = &message[message.find(['{', '[']).expect("an example")..];
            let value = ty.coerce(text(example)).expect("the example is taken");
            assert!(ty.matches(&value), "{message}");
        }
    }

    #[test]
    fn an_integer_is_stored_as_the_equal_float_or_refused() {
        use PropertyType::*;
        let past = (1i64 << 53) + 1;
        assert_eq!(Float.stored_form(Value::Int(-3)), Ok(Value::Float(-3.0)));
        for refused in [past, i64::MAX] {
            assert_eq!(
                Float.stored_form(Value::Int(refused)),
                Err(CoercionError::Inexact(refused.to_string()))
            );
        }
        // Nothing else changes, not even a value of the wrong type.
        for (ty, value) in [
            (Float, text("1")),
            (Int, Value::Int(past)),
            (Int, Value::Float(1.0)),
        ] {
            assert_eq!(ty.stored_form(value.clone()), Ok(value));
        }
    }

    #[test]
    fn a_number_has_at_most_one_equal_of_the_other_kind() {
        for (int, float) in [(0, 0.0), (-7, -7.0), (i64::MIN, -(2f64.powi(63)))] {
            assert_eq!(equal_number(&Value::Int(int)), Some(Value::Float(float)));
            assert_eq!(equal_number(&Value::Float(float)), Some(Value::Int(int)));
        }
        for none in [
            2f64.powi(63),
            0.5,
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
        ] {
            assert_eq!(equal_number(&Value::Float(none)), None, "{none}");
        }
        assert_eq!(equal_number(&Value::Bool(true)), None);
    }

    #[test]
    fn integers_at_the_64_bit_limits() {
        use PropertyType::Int;
        assert_eq!(
            Int.coerce(text("9223372036854775807")),
            Ok(Value::Int(i64::MAX))
        );
        assert_eq!(
            Int.coerce(text(" -9223372036854775808 ")),
            Ok(Value::Int(i64::MIN))
        );
        for over in ["9223372036854775808", "-9223372036854775809"] {
            assert_eq!(
                refused(Int, text(over)),
                format!("{over} does not fit a 64-bit integer")
            );
            assert!(parse_integer(over).expect("an integer").is_err());
        }
        assert_eq!(refused(Int, text("x")), "\"x\" is not a valid int");
        for not in ["", "-", "1.0", "1e3", "٣"] {
            assert!(parse_integer(not).is_none(), "{not:?}");
            assert!(Int.coerce(text(not)).is_err(), "{not:?}");
        }
    }

    #[test]
    fn a_float_takes_only_the_integers_it_holds_exactly() {
        use PropertyType::Float;
        let limit = 1i64 << 53;
        assert_eq!(
            Float.coerce(Value::Int(limit)),
            Ok(Value::Float(limit as f64))
        );
        assert_eq!(
            Float.coerce(Value::Int(i64::MIN)),
            Ok(Value::Float(i64::MIN as f64))
        );
        for over in [limit + 1, -limit - 1, i64::MAX] {
            for value in [Value::Int(over), text(&over.to_string())] {
                assert_eq!(
                    refused(Float, value),
                    format!("{over} cannot be held exactly as a float")
                );
            }
        }
        assert_eq!(Float.coerce(text("+007")), Ok(Value::Float(7.0)));
        // `==` does not tell the zeros apart, and what is stored does.
        for (zero, bits) in [("0", 0.0f64), ("-0", 0.0), ("-0.0", -0.0)] {
            let Ok(Value::Float(read)) = Float.coerce(text(zero)) else {
                panic!("{zero} is a float");
            };
            assert_eq!(read.to_bits(), bits.to_bits(), "{zero}");
        }
    }

    #[test]
    fn a_number_past_the_largest_float_is_refused_and_a_named_infinity_is_not() {
        use PropertyType::Float;
        assert_eq!(
            Float.coerce(text("1.7976931348623157e308")),
            Ok(Value::Float(f64::MAX))
        );
        for over in ["1e999", "-1e999", "1.8e308"] {
            assert_eq!(
                refused(Float, text(over)),
                format!("{over} does not fit a 64-bit float")
            );
        }
        let huge = "9".repeat(400);
        assert!(refused(Float, text(&huge)).chars().count() < 120);
        assert_eq!(Float.coerce(text("inf")), Ok(Value::Float(f64::INFINITY)));
        assert_eq!(refused(Float, text("")), "\"\" is not a valid float");
    }

    #[test]
    fn a_long_value_is_cut_in_the_message() {
        let message = refused(PropertyType::Bool, text(&"é".repeat(1000)));
        assert!(message.chars().count() < 120, "{message}");
    }

    fn coerce_ok(value: Value, ty: PropertyType) -> Value {
        ty.coerce(value).expect("coercion should succeed")
    }

    fn coerce_err(value: Value, ty: PropertyType) {
        assert!(ty.coerce(value).is_err(), "coercion should have failed");
    }

    #[test]
    fn strings_parse_to_scalar_targets() {
        assert_eq!(
            coerce_ok(Value::String("42".into()), PropertyType::Int),
            Value::Int(42)
        );
        assert_eq!(
            coerce_ok(Value::String("  -7 ".into()), PropertyType::Int),
            Value::Int(-7)
        );
        assert_eq!(
            coerce_ok(Value::String("3.5".into()), PropertyType::Float),
            Value::Float(3.5)
        );
        assert_eq!(
            coerce_ok(Value::String("true".into()), PropertyType::Bool),
            Value::Bool(true)
        );
        assert_eq!(
            coerce_ok(Value::String("false".into()), PropertyType::Bool),
            Value::Bool(false)
        );
    }

    #[test]
    fn already_typed_values_are_kept() {
        assert_eq!(coerce_ok(Value::Int(9), PropertyType::Int), Value::Int(9));
        assert_eq!(
            coerce_ok(Value::String("s".into()), PropertyType::String),
            Value::String("s".into())
        );
    }

    #[test]
    fn int_widens_to_float_but_not_the_reverse() {
        assert_eq!(
            coerce_ok(Value::Int(4), PropertyType::Float),
            Value::Float(4.0)
        );
        // A float is not silently narrowed to an int.
        coerce_err(Value::Float(4.0), PropertyType::Int);
    }

    #[test]
    fn unparseable_scalars_and_type_mismatches_error() {
        coerce_err(Value::String("notanint".into()), PropertyType::Int);
        coerce_err(Value::String("maybe".into()), PropertyType::Bool);
        // A number where a string is declared is a mismatch, not a stringify.
        coerce_err(Value::Int(3), PropertyType::String);
        // The other types take their JSON form, not another spelling.
        coerce_err(Value::String("2020-01-01".into()), PropertyType::Date);
        for text in ["null", "[1]", r#"{"$type":"time","nanos":1}"#] {
            coerce_err(Value::String(text.into()), PropertyType::Date);
        }
    }

    #[test]
    fn null_passes_through_for_any_declared_type() {
        // Null is left for the key/existence checks to reject with a clearer
        // message than coercion would give.
        assert_eq!(coerce_ok(Value::Null, PropertyType::Int), Value::Null);
        assert_eq!(coerce_ok(Value::Null, PropertyType::String), Value::Null);
    }

    proptest! {
        /// Two different integers never become one value, and what comes out
        /// has the declared type.
        #[test]
        fn coercion_never_merges_integers(a: i64, near in -3i64..=3, float: bool) {
            let ty = if float { PropertyType::Float } else { PropertyType::Int };
            let b = a.saturating_add(near);
            let read = |i: i64| ty.coerce(Value::String(i.to_string()));
            if let (Ok(x), Ok(y)) = (read(a), read(b)) {
                prop_assert!(ty.matches(&x));
                prop_assert_eq!(x == y, a == b);
            }
            // The text and the number of one integer agree.
            prop_assert_eq!(read(a), ty.coerce(Value::Int(a)));
        }
    }
}
