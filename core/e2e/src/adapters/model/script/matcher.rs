//! Match only the request fields selected by the scenario.

use std::fmt;
use std::sync::Arc;

use serde_json::Value;

use crate::FieldDifference;

type Predicate = dyn Fn(&Value) -> Result<(), FieldDifference> + Send + Sync;

/// A condition on one message in a model conversation.
#[derive(Clone)]
pub struct MessageMatcher {
    role: String,
    text: String,
}

impl fmt::Debug for MessageMatcher {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MessageMatcher")
            .finish_non_exhaustive()
    }
}

impl MessageMatcher {
    /// Matches the given message role and exact text.
    #[must_use]
    pub fn new(role: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            text: text.into(),
        }
    }

    /// Matches a user message with the given text.
    #[must_use]
    pub fn user_text(text: impl Into<String>) -> Self {
        Self::new("user", text)
    }

    /// Matches an assistant message with the given text.
    #[must_use]
    pub fn assistant_text(text: impl Into<String>) -> Self {
        Self::new("assistant", text)
    }
}

/// A typed or custom condition on a model request's JSON body.
#[derive(Clone)]
pub struct RequestMatcher {
    name: String,
    predicate: Arc<Predicate>,
}

impl fmt::Debug for RequestMatcher {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("RequestMatcher")
            .finish_non_exhaustive()
    }
}

impl RequestMatcher {
    /// Requires a user message with exactly the given text.
    #[must_use]
    pub fn user_text(text: impl Into<String>) -> Self {
        Self::messages_include_all([MessageMatcher::user_text(text)])
    }

    /// Requires the indicated messages as an ordered subsequence.
    #[must_use]
    pub fn messages_include_all(items: impl IntoIterator<Item = MessageMatcher>) -> Self {
        let expected: Vec<_> = items.into_iter().collect();
        Self::json("message history", move |body| {
            check_messages(body, &expected)
        })
    }

    /// Requires a tool result with the given call ID and expected provider text.
    #[must_use]
    pub fn tool_result(call_id: impl Into<String>, text: impl Into<String>) -> Self {
        let (call_id, text) = (call_id.into(), text.into());
        Self::json("tool result", move |body| {
            check_tool_result(body, &call_id, &text)
        })
    }

    /// Requires a named function in the advertised tools.
    #[must_use]
    pub fn tool_available(name: impl Into<String>) -> Self {
        let name = name.into();
        Self::json("available tool", move |body| {
            let tools = array(body, "tools")?;
            let names: Vec<_> = tools
                .iter()
                .filter_map(|tool| tool.pointer("/function/name").and_then(Value::as_str))
                .collect();
            if names.contains(&name.as_str()) {
                return Ok(());
            }
            Err(difference(
                "$.tools[].function.name",
                name.clone(),
                names.join(", "),
            ))
        })
    }

    /// Adds a named synchronous JSON condition.
    ///
    /// The condition runs during ordered request matching. Inspect the supplied JSON and return
    /// a field difference when it fails. Keep it short and free of I/O.
    #[must_use]
    pub fn json(
        name: impl Into<String>,
        predicate: impl Fn(&Value) -> Result<(), FieldDifference> + Send + Sync + 'static,
    ) -> Self {
        Self {
            name: name.into(),
            predicate: Arc::new(predicate),
        }
    }

    pub(in crate::adapters::model) fn check(&self, body: &Value) -> Result<(), FieldDifference> {
        (self.predicate)(body).map_err(|mut difference| {
            difference.expected = format!("{}: {}", self.name, difference.expected);
            difference
        })
    }
}

fn check_messages(body: &Value, expected: &[MessageMatcher]) -> Result<(), FieldDifference> {
    let messages = array(body, "messages")?;
    let mut available = messages.iter().enumerate();
    for expected in expected {
        let mut related = None;
        let found = available.by_ref().any(|(index, message)| {
            if field(message, "role") != Some(&expected.role) {
                return false;
            }
            related = Some((index, field(message, "content")));
            field(message, "content") == Some(&expected.text)
        });
        if !found {
            let (path, actual) = related.map_or_else(
                || {
                    (
                        "$.messages".to_owned(),
                        "no later message with the expected role".to_owned(),
                    )
                },
                |(index, content)| {
                    (
                        format!("$.messages[{index}].content"),
                        content.unwrap_or("<missing or non-text>").to_owned(),
                    )
                },
            );
            return Err(difference(
                path,
                format!("{} message {:?}", expected.role, expected.text),
                actual,
            ));
        }
    }
    Ok(())
}

fn check_tool_result(body: &Value, call_id: &str, text: &str) -> Result<(), FieldDifference> {
    let messages = array(body, "messages")?;
    let entry = messages.iter().enumerate().find(|(_, message)| {
        field(message, "role") == Some("tool") && field(message, "tool_call_id") == Some(call_id)
    });
    let Some((index, entry)) = entry else {
        return Err(difference(
            "$.messages[].tool_call_id",
            call_id,
            "no tool result with this id",
        ));
    };
    let content = field(entry, "content");
    if content == Some(text) {
        return Ok(());
    }
    Err(difference(
        format!("$.messages[{index}].content"),
        text,
        content.unwrap_or("<missing or non-text>"),
    ))
}

fn array<'a>(body: &'a Value, key: &str) -> Result<&'a [Value], FieldDifference> {
    body.get(key)
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .ok_or_else(|| difference(format!("$.{key}"), "an array", "missing or non-array value"))
}

fn field<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn difference(
    path: impl Into<String>,
    expected: impl Into<String>,
    actual: impl Into<String>,
) -> FieldDifference {
    FieldDifference {
        path: path.into(),
        expected: expected.into(),
        actual: actual.into(),
    }
}
