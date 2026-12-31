//! Human-readable rendering of values, labels and node keys for error
//! messages and CLI output.
//!
//! Graph data is attacker-writable and otherwise reaches the terminal
//! verbatim, so string rendering here escapes control characters and ANSI
//! sequences (via `{:?}`) rather than emitting them raw. This is the single
//! canonical renderer: the CLI's human output and every layer's error
//! messages share it, so a node key never leaks Rust `Debug` internals
//! (`[String("web-01")]`) to a user.

use std::collections::BTreeMap;

use crate::Value;
use crate::graph_keys::{EdgeKey, NodeKey};
use crate::schema::{LabelDef, PropertyType};

/// Render a value for human-readable output.
///
/// [`Value::String`] is escaped with `{:?}` so control characters and ANSI
/// escapes from a hostile clone are neutralised, never reaching the terminal
/// raw. Every variant is handled so a record written by another client can
/// never panic the display path.
pub fn format_value(value: &Value) -> String {
    match value {
        Value::Null => "null".to_owned(),
        Value::Bool(b) => b.to_string(),
        Value::Int(i) => i.to_string(),
        Value::Float(f) => format_float(*f),
        Value::String(s) => format!("{s:?}"),
        Value::Bytes(b) => format!("bytes({} B)", b.len()),
        Value::Date(d) => format!("date({})", d.days),
        Value::Time(t) => format!("time({})", t.nanos),
        Value::DateTime(dt) => format!("datetime({}, {})", dt.epoch_nanos, dt.offset_minutes),
        Value::Duration(d) => format!("duration({}mo {}d {}ns)", d.months, d.days, d.nanos),
        Value::List(items) => {
            let parts: Vec<String> = items.iter().map(format_value).collect();
            format!("[{}]", parts.join(", "))
        }
    }
}

/// Render a float so that it never reads as an integer: a whole one has a
/// fraction or an exponent. `1` and `1.0` can be the keys of two nodes.
pub fn format_float(x: f64) -> String {
    if x.is_nan() {
        "NaN".into()
    } else if x.is_infinite() {
        if x > 0.0 {
            "Infinity".into()
        } else {
            "-Infinity".into()
        }
    } else if x == x.trunc() && x.abs() < 1e15 {
        format!("{x:.1}")
    } else if x == x.trunc() {
        // With an exponent where that is shorter, never as an integer.
        format!("{x:?}")
    } else {
        format!("{x}")
    }
}

/// Render a label, relationship type or other identifier-shaped string,
/// escaping it the same way [`format_value`] escapes [`Value::String`] so
/// attacker-writable identifiers cannot inject terminal control sequences.
pub fn format_label(s: &str) -> String {
    format!("{s:?}")
}

/// Render an argument of a suggested command so that a shell reads back exactly
/// `s`. [`format_label`] is for display only: a shell expands `$` and backticks
/// inside double quotes.
///
/// A plain word is left bare, and anything else goes in single quotes. A string
/// that holds a character unfit for a terminal uses `$'…'` (POSIX.1-2024; bash,
/// zsh and ksh have long had it) with those characters as octal bytes. `None`
/// if `s` holds a NUL, which no argument can.
pub fn format_shell_word(s: &str) -> Option<String> {
    if s.contains('\0') {
        return None;
    }
    let plain = |c: char| c.is_ascii_alphanumeric() || "_-./:@%+,".contains(c);
    if !s.is_empty() && s.chars().all(plain) {
        return Some(s.to_owned());
    }
    // What `{:?}` escapes, but for the quotes and the backslash.
    let unfit = |c: char| !matches!(c, '\'' | '"' | '\\') && c.escape_debug().len() > 1;
    if !s.chars().any(unfit) {
        return Some(format!("'{}'", s.replace('\'', r"'\''")));
    }
    let mut out = String::from("$'");
    for c in s.chars() {
        match c {
            '\'' | '\\' => out.extend(['\\', c]),
            c if unfit(c) => {
                for byte in c.encode_utf8(&mut [0; 4]).bytes() {
                    out.push_str(&format!("\\{byte:03o}"));
                }
            }
            c => out.push(c),
        }
    }
    out.push('\'');
    Some(out)
}

/// The command that declares the relationship type `name`, ready to paste.
pub fn format_declare_rel_type(name: &str) -> String {
    declare_command("declare-rel-type", name, "", "<type>")
}

/// The command that declares the label `name`, with its key left to fill in.
pub fn format_declare_label(name: &str) -> String {
    let key = " --key <property> --type <property>:<type>";
    declare_command("declare-label", name, key, "<label>")
}

/// The command that declares the label `name` as `def` does, ready to paste but
/// for what no argument can hold. A key property that `def` gives no type has
/// the one from `key_types`, or `<type>` to fill in.
///
/// `declare-label` cannot declare a surrogate key, so this is not for one.
pub fn format_declare_label_as(
    name: &str,
    def: &LabelDef,
    key_types: &BTreeMap<String, PropertyType>,
) -> String {
    let mut options = String::from(if def.is_keyless() { " --no-key" } else { "" });
    let mut option = |flag: &str, value: &str| {
        // A value that starts with `-` would be read as an option of its own.
        let gap = if value.starts_with('-') { '=' } else { ' ' };
        let word = format_shell_word(value).unwrap_or_else(|| "<property>".to_owned());
        options.push_str(&format!(" --{flag}{gap}{word}"));
    };
    for property in def.key() {
        option("key", property);
    }
    for property in def.untyped_key() {
        match key_types.get(property) {
            Some(ty) => option("type", &format!("{property}:{}", ty.as_str())),
            None => option("type", &format!("{property}:<type>")),
        }
    }
    for (property, ty) in def.types() {
        option("type", &format!("{property}:{}", ty.as_str()));
    }
    for property in def.exists() {
        option("require", property);
    }
    for property in def.unique() {
        option("unique", property);
    }
    declare_command("declare-label", name, &options, "<label>")
}

/// `acetone COMMAND NAME OPTIONS`. A name that starts with `-` goes last, after
/// `--`, or it would be read as an option. One that no argument can hold is
/// left as `placeholder`.
fn declare_command(command: &str, name: &str, options: &str, placeholder: &str) -> String {
    let word = format_shell_word(name).unwrap_or_else(|| placeholder.to_owned());
    if name.starts_with('-') {
        format!("acetone {command}{options} -- {word}")
    } else {
        format!("acetone {command} {word}{options}")
    }
}

/// Render a list of labels as `["A", "B"]`, each escaped like [`format_label`]
/// so attacker-writable labels cannot inject terminal control sequences.
pub fn format_labels(labels: &[String]) -> String {
    let parts: Vec<String> = labels.iter().map(|l| format_label(l)).collect();
    format!("[{}]", parts.join(", "))
}

/// Render a key tuple as `[a, b]`, each element via [`format_value`].
pub fn format_key_tuple(key: &[Value]) -> String {
    let parts: Vec<String> = key.iter().map(format_value).collect();
    format!("[{}]", parts.join(", "))
}

/// Render a full node identity — label plus key tuple — as `"Label" [a, b]`.
pub fn format_node_key(key: &NodeKey) -> String {
    format_node_identity(key.label(), key.key())
}

/// Render a node identity from a label and key tuple held separately (error
/// sites that carry the two apart rather than a whole [`NodeKey`]).
pub fn format_node_identity(label: &str, key: &[Value]) -> String {
    format!("{} {}", format_label(label), format_key_tuple(key))
}

/// Render a full edge identity as `src -RTYPE-> dst`, each part escaped, with
/// the discriminator appended when set (so two parallel edges render
/// distinctly). The one canonical edge renderer, mirroring
/// [`format_node_key`]; the CLI, the query layer and error messages share it.
pub fn format_edge_key(key: &EdgeKey) -> String {
    let base = format!(
        "{} -{}-> {}",
        format_node_key(key.src()),
        format_label(key.rtype()),
        format_node_key(key.dst()),
    );
    match key.disc() {
        Value::Null => base,
        disc => format!("{base} [{}]", format_value(disc)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graph_keys::NodeKey;

    #[test]
    fn strings_are_escaped_not_leaked() {
        // The core defect this renderer exists to prevent: no Debug wrapper.
        assert_eq!(format_value(&Value::String("web-01".into())), "\"web-01\"");
        assert_eq!(format_value(&Value::Int(42)), "42");
        assert_eq!(format_value(&Value::Bool(true)), "true");
        assert_eq!(format_value(&Value::Null), "null");
    }

    #[test]
    fn a_shell_word_is_quoted_only_when_it_must_be() {
        for (name, word) in [
            ("OLD", "OLD"),
            ("", "''"),
            ("a b", "'a b'"),
            ("$x`y`\"!", "'$x`y`\"!'"),
            ("it's", r"'it'\''s'"),
            ("~", "'~'"),
            ("a\\b", r"'a\b'"),
            ("\n1", r"$'\0121'"),
            ("'\\\u{1b}", r"$'\'\\\033'"),
            ("\u{202e}", r"$'\342\200\256'"),
        ] {
            assert_eq!(format_shell_word(name).as_deref(), Some(word), "{name:?}");
        }
        assert_eq!(format_shell_word("a\0b"), None);
    }

    #[test]
    fn a_declare_command_names_what_it_can() {
        assert_eq!(format_declare_rel_type("R"), "acetone declare-rel-type R");
        assert_eq!(
            format_declare_label("L"),
            "acetone declare-label L --key <property> --type <property>:<type>"
        );
        assert_eq!(
            format_declare_label("--x"),
            "acetone declare-label --key <property> --type <property>:<type> -- --x"
        );
        // No argument holds a NUL, so the name is left to the reader.
        assert_eq!(
            format_declare_rel_type("a\0"),
            "acetone declare-rel-type <type>"
        );
    }

    #[test]
    fn a_declaration_is_repeated_whole_with_the_types_its_key_lacks() {
        let def = LabelDef::new(
            vec!["b c".into(), "-a".into(), "d".into()],
            [
                ("d".to_owned(), PropertyType::Date),
                ("os".to_owned(), PropertyType::String),
            ]
            .into(),
            ["os".to_owned()],
            ["ip".to_owned()],
        )
        .expect("label");
        let known = [("b c".to_owned(), PropertyType::Int)].into();
        assert_eq!(
            format_declare_label_as("L", &def, &known),
            "acetone declare-label L --key 'b c' --key=-a --key d --type 'b c:int' \
             --type='-a:<type>' --type d:date --type os:string --require os --unique ip"
        );
        let keyless = LabelDef::keyless(BTreeMap::new(), [], []).expect("label");
        assert_eq!(
            format_declare_label_as("-L", &keyless, &BTreeMap::new()),
            "acetone declare-label --no-key -- -L"
        );
    }

    #[test]
    fn a_whole_float_never_reads_as_an_integer() {
        for (float, text) in [
            (1.0, "1.0"),
            (-0.0, "-0.0"),
            (1.5, "1.5"),
            (1e15, "1000000000000000.0"),
            (1e300, "1e300"),
            (f64::NAN, "NaN"),
            (f64::NEG_INFINITY, "-Infinity"),
        ] {
            assert_eq!(format_value(&Value::Float(float)), text);
        }
        let nested = Value::List(vec![Value::Int(1), Value::Float(1.0)]);
        assert_eq!(format_key_tuple(&[nested]), "[[1, 1.0]]");
    }

    #[test]
    fn control_characters_and_ansi_are_neutralised() {
        // A hostile string value must never reach the terminal raw.
        let rendered = format_value(&Value::String("a\x1b[31mb\nc".into()));
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\n'));
        assert_eq!(rendered, "\"a\\u{1b}[31mb\\nc\"");
        let label = format_label("evil\x1b[8m");
        assert!(!label.contains('\x1b'));
    }

    #[test]
    fn key_tuple_renders_without_debug_internals() {
        let key = [Value::String("web-01".into()), Value::Int(3)];
        assert_eq!(format_key_tuple(&key), "[\"web-01\", 3]");
        assert_eq!(format_key_tuple(&[]), "[]");
    }

    #[test]
    fn labels_render_escaped_and_bracketed() {
        assert_eq!(
            format_labels(&["Topic".to_string(), "Draft".to_string()]),
            "[\"Topic\", \"Draft\"]"
        );
        assert_eq!(format_labels(&[]), "[]");
        assert_eq!(format_labels(&["Solo".to_string()]), "[\"Solo\"]");
        // A control-char label must be escaped, never reaching the terminal raw.
        let rendered = format_labels(&["evil\x1b[8m".to_string()]);
        assert!(!rendered.contains('\x1b'));
        assert_eq!(rendered, "[\"evil\\u{1b}[8m\"]");
    }

    #[test]
    fn node_identity_pairs_label_and_key() {
        assert_eq!(
            format_node_identity("Host", &[Value::String("web-01".into())]),
            "\"Host\" [\"web-01\"]"
        );
    }

    #[test]
    fn node_key_renders_via_identity() {
        let nk = NodeKey::new("Host", vec![Value::String("web-01".into())]).unwrap();
        assert_eq!(format_node_key(&nk), "\"Host\" [\"web-01\"]");
    }

    #[test]
    fn edge_key_renders_endpoints_type_and_discriminator() {
        use crate::graph_keys::EdgeKey;
        let src = NodeKey::new("Host", vec![Value::String("web-01".into())]).unwrap();
        let dst = NodeKey::new("Rack", vec![Value::Int(3)]).unwrap();
        let plain = EdgeKey::new(src.clone(), "IN", dst.clone(), Value::Null).unwrap();
        assert_eq!(
            format_edge_key(&plain),
            "\"Host\" [\"web-01\"] -\"IN\"-> \"Rack\" [3]"
        );
        let disc = EdgeKey::new(src, "IN", dst, Value::Int(2)).unwrap();
        assert_eq!(
            format_edge_key(&disc),
            "\"Host\" [\"web-01\"] -\"IN\"-> \"Rack\" [3] [2]"
        );
    }

    #[test]
    fn every_value_variant_renders_without_panic() {
        // A record written by another client must never panic the display.
        for v in [
            Value::Null,
            Value::Bool(false),
            Value::Int(-1),
            Value::Float(1.5),
            Value::String("x".into()),
            Value::Bytes(vec![1, 2, 3]),
            Value::List(vec![Value::Int(1), Value::String("y".into())]),
        ] {
            let _ = format_value(&v);
        }
    }
}
