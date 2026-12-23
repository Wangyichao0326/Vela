//! Filters sensitive values before serializing a journal line.

use serde_json::{Map, Value};

use crate::{BatchEvent, FieldDifference};

const REDACTED: &str = "[redacted]";

pub(super) fn encode(
    event: &BatchEvent,
    protected_values: &[String],
) -> Result<Vec<u8>, serde_json::Error> {
    let mut value = serde_json::to_value(event)?;
    if let Some(data) = value.get_mut("data") {
        redact(data, protected_values);
    }
    serde_json::to_vec(&value)
}

pub(super) fn summary(mut text: String, protected_values: &[String]) -> String {
    redact_text(&mut text, protected_values);
    text
}

pub(super) fn difference(difference: &mut FieldDifference, protected_values: &[String]) {
    if difference
        .path
        .split(is_label_boundary)
        .any(is_sensitive_label)
    {
        REDACTED.clone_into(&mut difference.expected);
        REDACTED.clone_into(&mut difference.actual);
    }
    redact_text(&mut difference.path, protected_values);
    redact_text(&mut difference.expected, protected_values);
    redact_text(&mut difference.actual, protected_values);
}

fn redact(value: &mut Value, protected_values: &[String]) {
    match value {
        Value::String(text) => redact_text(text, protected_values),
        Value::Array(items) => {
            for item in items {
                redact(item, protected_values);
            }
        }
        Value::Object(fields) => redact_fields(fields, protected_values),
        _ => {}
    }
}

fn redact_fields(fields: &mut Map<String, Value>, protected_values: &[String]) {
    let sensitive_context = ["path", "name", "source"].iter().any(|field| {
        fields
            .get(*field)
            .and_then(Value::as_str)
            .is_some_and(|text| text.split(is_label_boundary).any(is_sensitive_label))
    });
    for (name, value) in fields {
        match name.as_str() {
            // These fields are serialized from closed enums, not producer text.
            "kind" | "phase" | "status" => {}
            "expected" | "actual" | "message" | "outcome" if sensitive_context => {
                if let Value::String(text) = value {
                    REDACTED.clone_into(text);
                }
            }
            _ => redact(value, protected_values),
        }
    }
}

fn redact_text(text: &mut String, protected_values: &[String]) {
    if protected_values.iter().any(|value| text.contains(value))
        || text
            .split(is_label_boundary)
            .any(|word| word.eq_ignore_ascii_case("bearer"))
        || text
            .match_indices([':', '='])
            .any(|(offset, separator)| sensitive_assignment(&text[..offset], separator))
    {
        REDACTED.clone_into(text);
    }
}

fn sensitive_assignment(prefix: &str, separator: &str) -> bool {
    let prefix = prefix.trim_end();
    let quoted = prefix.ends_with(['"', '\'']);
    let label = prefix
        .trim_end_matches(['"', '\''])
        .trim_end()
        .rsplit(is_label_boundary)
        .next()
        .unwrap_or_default();
    is_sensitive_label(label) || ((separator == "=" || quoted) && is_environment_name(label))
}

fn is_label_boundary(character: char) -> bool {
    !(character.is_ascii_alphanumeric() || matches!(character, '-' | '_'))
}

fn is_sensitive_label(label: &str) -> bool {
    let label: String = label
        .bytes()
        .filter(u8::is_ascii_alphanumeric)
        .map(|byte| char::from(byte.to_ascii_lowercase()))
        .collect();
    label.ends_with("apikey")
        || matches!(
            label.as_str(),
            "authorization"
                | "proxyauthorization"
                | "headers"
                | "key"
                | "env"
                | "envvars"
                | "environ"
                | "envvariables"
                | "processenv"
                | "environment"
                | "environmentvariables"
                | "token"
                | "accesstoken"
                | "bearertoken"
                | "password"
                | "secret"
                | "clientsecret"
                | "cookie"
                | "setcookie"
        )
}

fn is_environment_name(label: &str) -> bool {
    label.as_bytes().first().is_some_and(u8::is_ascii_uppercase)
        && label
            .bytes()
            .all(|byte| byte.is_ascii_uppercase() || byte.is_ascii_digit() || byte == b'_')
}
