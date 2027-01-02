//! Literals of nested ClickHouse values.
//!
//! The driver returns a `Map` and a named `Tuple` as a JSON object, and a `Tuple` without names
//! as an array, so only the column type tells how to write them.

use serde::de::{MapAccess, Visitor};
use serde::Deserializer;
use serde_json::{value::RawValue, Value};

/// ClickHouse emits Map as a JSON object even for repeated keys. Preserve the
/// ordinary object shape unless a repeated key requires an ordered pair list.
pub fn parse_clickhouse_json(text: &str, column_type: &str) -> serde_json::Result<Value> {
    parse_nested_json(text.trim(), column_type, 0)
}

fn parse_nested_json(text: &str, column_type: &str, depth: usize) -> serde_json::Result<Value> {
    if !column_type.contains("Map(") {
        return serde_json::from_str(text);
    }
    // RawValue skips serde_json's usual container depth check.
    if depth >= 128 {
        return Err(serde::de::Error::custom("ClickHouse JSON nesting limit exceeded"));
    }
    let (kind, args) = type_parts(column_type);
    match (text.as_bytes().first(), kind) {
        (Some(b'{'), "Map" | "Tuple") => {
            let mut input = serde_json::Deserializer::from_str(text);
            let value = input.deserialize_map(ObjectVisitor { depth, kind, args })?;
            input.end()?;
            Ok(value)
        }
        (Some(b'['), "Array" | "Tuple") => {
            let fields = (kind == "Tuple").then(|| split_arguments(args));
            serde_json::from_str::<Vec<&RawValue>>(text)?
                .into_iter()
                .enumerate()
                .map(|(index, element)| {
                    let ty = match &fields {
                        Some(fields) => fields.get(index).map_or("", |f| tuple_element(f).1),
                        None => args,
                    };
                    parse_nested_json(element.get(), ty, depth + 1)
                })
                .collect::<serde_json::Result<_>>()
                .map(Value::Array)
        }
        _ => serde_json::from_str(text),
    }
}

struct ObjectVisitor<'a> {
    depth: usize,
    kind: &'a str,
    args: &'a str,
}

impl<'de> Visitor<'de> for ObjectVisitor<'_> {
    type Value = Value;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a ClickHouse JSON object")
    }

    fn visit_map<A: MapAccess<'de>>(self, mut input: A) -> Result<Value, A::Error> {
        let pair = |(key, value)| Value::Array(vec![Value::String(key), value]);
        let fields = split_arguments(self.args);
        let mut object = serde_json::Map::new();
        let mut pairs: Option<Vec<Value>> = None;
        while let Some((key, raw)) = input.next_entry::<String, &RawValue>()? {
            let ty = if self.kind == "Map" {
                fields.get(1).copied().unwrap_or_default()
            } else {
                fields
                    .iter()
                    .map(|field| tuple_element(field))
                    .find(|(name, _)| name.as_deref() == Some(&key))
                    .map_or("", |(_, ty)| ty)
            };
            let value = parse_nested_json(raw.get(), ty, self.depth + 1).map_err(serde::de::Error::custom)?;
            if self.kind == "Map" && pairs.is_none() && object.contains_key(&key) {
                pairs = Some(std::mem::take(&mut object).into_iter().map(pair).collect());
            }
            if let Some(entries) = &mut pairs {
                entries.push(pair((key, value)));
            } else {
                object.insert(key, value);
            }
        }
        Ok(pairs.map(Value::Array).unwrap_or(Value::Object(object)))
    }
}

/// How to write a map. `{'k':1}` is fast in the VALUES of an INSERT and wrong anywhere else.
#[derive(Clone, Copy)]
pub enum ClickHouseMapSyntax {
    InsertValues,
    Expression,
}

/// The literal of an array, map or tuple for its column type. `None` when the type is none of
/// these, or the value has another shape.
pub fn format_clickhouse_nested_sql_literal(
    value: &Value,
    column_type: &str,
    maps: ClickHouseMapSyntax,
) -> Option<String> {
    let (name, _) = type_parts(column_type);
    if !matches!(name, "Array" | "Map" | "Tuple") || !(value.is_array() || value.is_object()) {
        return None;
    }
    literal(value, column_type, maps)
}

fn literal(value: &Value, column_type: &str, maps: ClickHouseMapSyntax) -> Option<String> {
    if value.is_null() {
        return Some("NULL".to_string());
    }
    let (name, arguments) = type_parts(column_type);
    match name {
        "Array" => {
            let values = value.as_array()?.iter().map(|value| literal(value, arguments, maps));
            Some(format!("[{}]", values.collect::<Option<Vec<_>>>()?.join(",")))
        }
        "Map" => {
            let [key_type, value_type] = split_arguments(arguments)[..] else { return None };
            let entry = |key: &str, value: &Value| {
                let separator = if matches!(maps, ClickHouseMapSyntax::InsertValues) { ':' } else { ',' };
                let key = scalar(&Value::String(key.to_owned()), key_type)?;
                Some(format!("{key}{separator}{}", literal(value, value_type, maps)?))
            };
            let entries = match value {
                Value::Object(object) => object.iter().map(|(k, v)| entry(k, v)).collect::<Option<Vec<_>>>()?,
                Value::Array(pairs) => pairs
                    .iter()
                    .map(|pair| {
                        let [key, value] = pair.as_array()?.as_slice() else { return None };
                        entry(key.as_str()?, value)
                    })
                    .collect::<Option<Vec<_>>>()?,
                _ => return None,
            }
            .join(",");
            Some(match maps {
                ClickHouseMapSyntax::InsertValues => format!("{{{entries}}}"),
                ClickHouseMapSyntax::Expression => format!("map({entries})"),
            })
        }
        "Tuple" => {
            let elements = split_arguments(arguments);
            let size = value.as_array().map(Vec::len).or_else(|| value.as_object().map(serde_json::Map::len))?;
            if size != elements.len() {
                return None;
            }
            let values = elements.iter().enumerate().map(|(index, element)| {
                let (name, element_type) = tuple_element(element);
                let value = if value.is_array() { value.get(index) } else { value.get(name.as_deref()?) };
                literal(value?, element_type, maps)
            });
            let values = values.collect::<Option<Vec<_>>>()?.join(",");
            // The typed VALUES reader requires parentheses, even inside maps.
            // Only the expression parser treats (3) as a scalar.
            Some(if size == 1 && matches!(maps, ClickHouseMapSyntax::Expression) {
                format!("tuple({values})")
            } else {
                format!("({values})")
            })
        }
        _ => scalar(value, column_type),
    }
}

fn scalar(value: &Value, column_type: &str) -> Option<String> {
    let (name, _) = type_parts(column_type);
    let text = match value {
        Value::String(text) => text.clone(),
        Value::Array(_) => return None,
        // A column of type JSON.
        Value::Object(_) => value.to_string(),
        other => return Some(other.to_string()),
    };
    let is_number = ["Int", "UInt", "Float", "Decimal"].iter().any(|prefix| name.starts_with(prefix))
        && text.parse::<f64>().is_ok();
    Some(if is_number || (name == "Bool" && matches!(text.as_str(), "true" | "false")) {
        text
    } else {
        string_literal(&text)
    })
}

/// Control characters would change the layout of a script, or end it early in some tools.
fn string_literal(text: &str) -> String {
    let mut literal = String::from("'");
    for character in text.chars() {
        match character {
            '\\' => literal.push_str("\\\\"),
            '\'' => literal.push_str("''"),
            '\0' => literal.push_str("\\0"),
            '\n' => literal.push_str("\\n"),
            '\r' => literal.push_str("\\r"),
            '\t' => literal.push_str("\\t"),
            '\x08' => literal.push_str("\\b"),
            '\x0c' => literal.push_str("\\f"),
            '\x1a' => literal.push_str("\\x1a"),
            _ => literal.push(character),
        }
    }
    literal.push('\'');
    literal
}

/// `Map(String, Int32)` as `Map` and `String, Int32`, without `Nullable` and `LowCardinality`.
fn type_parts(column_type: &str) -> (&str, &str) {
    let column_type = column_type.trim();
    let (name, arguments) = match column_type.strip_suffix(')').and_then(|text| text.split_once('(')) {
        Some((name, arguments)) => (name.trim(), arguments),
        None => (column_type, ""),
    };
    if matches!(name, "Nullable" | "LowCardinality") {
        type_parts(arguments)
    } else {
        (name, arguments)
    }
}

/// Splits at the commas outside of parentheses and quotes.
fn split_arguments(arguments: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    scan(arguments, |index, character| {
        if character == ',' {
            parts.push(arguments[start..index].trim());
            start = index + 1;
        }
        true
    });
    parts.push(arguments[start..].trim());
    parts
}

/// The name and the type of `a Int32`, `` `odd name` Int32 `` or `Int32`.
fn tuple_element(element: &str) -> (Option<String>, &str) {
    let mut space = None;
    scan(element, |index, character| {
        space = character.is_whitespace().then_some(index);
        space.is_none()
    });
    let Some(space) = space else { return (None, element) };
    let (name, column_type) = (&element[..space], element[space..].trim());
    let name = match name.strip_prefix('`').and_then(|name| name.strip_suffix('`')) {
        Some(quoted) => unescape(quoted),
        None => name.to_string(),
    };
    (Some(name), column_type)
}

fn unescape(quoted: &str) -> String {
    let mut text = String::with_capacity(quoted.len());
    let mut characters = quoted.chars();
    while let Some(character) = characters.next() {
        text.push(if character == '\\' { characters.next().unwrap_or(character) } else { character });
    }
    text
}

/// Calls `visit` for each character outside of parentheses and quotes, until it returns false.
fn scan(text: &str, mut visit: impl FnMut(usize, char) -> bool) {
    let mut depth = 0;
    let mut quote = None;
    let mut escaped = false;
    for (index, character) in text.char_indices() {
        if let Some(open) = quote {
            if escaped {
                escaped = false;
            } else if character == '\\' {
                escaped = true;
            } else if character == open {
                quote = None;
            }
            continue;
        }
        match character {
            '\'' | '`' => quote = Some(character),
            '(' => depth += 1,
            ')' => depth -= 1,
            _ if depth == 0 && !visit(index, character) => return,
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn nested_values_follow_their_column_type() {
        for (column_type, value, expected) in [
            ("Map(String, Int32)", json!({"k": 1, "o'c\\x": 2}), r"{'k':1,'o''c\\x':2}"),
            ("Map(String, Int32)", json!({}), "{}"),
            ("Map(UInt8, Date)", json!({"1": "2026-01-02"}), "{1:'2026-01-02'}"),
            ("Tuple(a Int32, b String)", json!({"b": "x", "a": 1}), "(1,'x')"),
            ("Tuple(Int32, String)", json!([1, "x"]), "(1,'x')"),
            ("Tuple(Int32)", json!([3]), "(3)"),
            ("Map(String, Tuple(Int32))", json!({"k": [3]}), "{'k':(3)}"),
            ("Map(String, String)", json!({"a\n": "\0\u{1a}\t"}), r"{'a\n':'\0\x1a\t'}"),
            ("Tuple(`odd name` UUID, n Nullable(Int64))", json!({"odd name": "a0ee", "n": null}), "('a0ee',NULL)"),
            ("Tuple(e Enum8('a' = 1, 'b, c)' = 2), f Bool)", json!({"e": "b, c)", "f": true}), "('b, c)',true)"),
            (
                "Array(Map(String, UInt64))",
                json!([{"a": "18446744073709551615"}, {}]),
                "[{'a':18446744073709551615},{}]",
            ),
            (
                "Map(LowCardinality(String), Tuple(x Float64, y Array(Nullable(String))))",
                json!({"p": {"x": 1.5, "y": ["1", null]}}),
                "{'p':(1.5,['1',NULL])}",
            ),
            ("Array(Int64)", json!(["9223372036854775807"]), "[9223372036854775807]"),
            ("Array(String)", json!([]), "[]"),
        ] {
            assert_eq!(
                format_clickhouse_nested_sql_literal(&value, column_type, ClickHouseMapSyntax::InsertValues).as_deref(),
                Some(expected),
                "{column_type}"
            );
        }
    }

    #[test]
    fn clickhouse_nested_maps_keep_repeated_keys_and_numeric_precision() {
        let kind = "Array(Map(String, UInt128))";
        let value = parse_clickhouse_json(r#"[{"k":1,"j":2,"k":123456789012345678901,"k":4},{"a":5}]"#, kind).unwrap();
        assert_eq!(value[1], json!({"a":5}));
        let named = parse_clickhouse_json(
            r#"{"m":{"a":1,"a":2},"doc":{"x":1,"x":2}}"#,
            "Tuple(m Map(String, UInt8), doc JSON)",
        )
        .unwrap();
        assert_eq!(named, json!({"m":[["a",1],["a",2]],"doc":{"x":2}}));
        assert_eq!(
            format_clickhouse_nested_sql_literal(&value, kind, ClickHouseMapSyntax::InsertValues).unwrap(),
            "[{'k':1,'j':2,'k':123456789012345678901,'k':4},{'a':5}]"
        );
        assert_eq!(
            format_clickhouse_nested_sql_literal(&json!([3]), "Tuple(Int32)", ClickHouseMapSyntax::Expression).unwrap(),
            "tuple(3)"
        );
    }

    #[test]
    fn maps_in_expressions_use_the_function() {
        let literal = |value, column_type| {
            format_clickhouse_nested_sql_literal(&value, column_type, ClickHouseMapSyntax::Expression).unwrap()
        };
        assert_eq!(literal(json!({"k": {"a": 1}}), "Map(String, Map(String, Int32))"), "map('k',map('a',1))");
        assert_eq!(literal(json!({}), "Map(String, Int32)"), "map()");
    }

    #[test]
    fn other_types_and_shapes_are_left_alone() {
        for (column_type, value) in [
            ("String", json!("{}")),
            ("JSON", json!({"a": 1})),
            ("Map(String, Int32)", json!("{'k':1}")),
            ("Tuple(a Int32, b String)", json!({"a": 1})),
            ("Tuple(a Int32)", json!({"b": 1})),
            ("text", json!([1])),
        ] {
            assert_eq!(
                format_clickhouse_nested_sql_literal(&value, column_type, ClickHouseMapSyntax::InsertValues),
                None,
                "{column_type}"
            );
        }
    }
}
