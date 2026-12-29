//! Embedded English and Simplified Chinese message catalogs.

use std::borrow::Cow;
use std::sync::LazyLock;

use fluent_bundle::concurrent::FluentBundle;
use fluent_bundle::{FluentArgs, FluentResource};

use crate::config::UiLanguage;

macro_rules! resources {
    ($lang:literal) => {
        [
            include_str!(concat!("../../locales/", $lang, "/interface.ftl")),
            include_str!(concat!("../../locales/", $lang, "/commands.ftl")),
            include_str!(concat!("../../locales/", $lang, "/notifications.ftl")),
            include_str!(concat!("../../locales/", $lang, "/cli.ftl")),
        ]
    };
}

const EN_RESOURCES: [&str; 4] = resources!("en");
const ZH_RESOURCES: [&str; 4] = resources!("zh");
type Bundle = FluentBundle<FluentResource>;
static EN: LazyLock<Bundle> = LazyLock::new(|| load(UiLanguage::English, EN_RESOURCES));
static ZH: LazyLock<Bundle> = LazyLock::new(|| load(UiLanguage::Chinese, ZH_RESOURCES));

fn load(language: UiLanguage, files: [&str; 4]) -> Bundle {
    let mut bundle = Bundle::new_concurrent(vec![language.code().parse().unwrap_or_default()]);
    // Vela currently renders left-to-right text. Avoid invisible isolation markers in cells.
    bundle.set_use_isolating(false);
    for file in files {
        let resource = match FluentResource::try_new(file.to_owned()) {
            Ok(resource) => resource,
            Err((resource, errors)) => {
                tracing::error!(?language, ?errors, "invalid embedded translation resource");
                resource
            }
        };
        if let Err(errors) = bundle.add_resource(resource) {
            tracing::error!(?language, ?errors, "duplicate embedded translation IDs");
        }
    }
    bundle
}

/// Looks up a message without parameters, with English as the fallback.
#[must_use]
pub fn text(language: UiLanguage, id: &'static str) -> Cow<'static, str> {
    format(language, id, &[])
}

/// Formats a message with literal user, model, or diagnostic values.
#[must_use]
pub fn format(
    language: UiLanguage,
    id: &'static str,
    values: &[(&str, &str)],
) -> Cow<'static, str> {
    let mut args = FluentArgs::with_capacity(values.len());
    for &(key, value) in values {
        args.set(key, value);
    }
    let bundle = match language {
        UiLanguage::English => &EN,
        UiLanguage::Chinese => &ZH,
    };
    if let Some(message) = render(bundle, id, &args) {
        return message;
    }
    if language != UiLanguage::English
        && let Some(message) = render(&EN, id, &args)
    {
        return message;
    }
    tracing::error!(?language, id, "no formatted translation available");
    Cow::Borrowed(id)
}

fn render(bundle: &'static Bundle, id: &str, args: &FluentArgs<'_>) -> Option<Cow<'static, str>> {
    let pattern = bundle.get_message(id)?.value()?;
    let mut errors = Vec::new();
    let result = bundle.format_pattern(pattern, Some(args), &mut errors);
    if !errors.is_empty() {
        tracing::error!(id, ?errors, "could not format localized message");
        return None;
    }
    Some(result)
}

/// A message retained in UI state and formatted in the active language at paint time.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum UiText {
    /// Product message identified by a Fluent key and named parameters.
    Message {
        /// Fluent message ID.
        id: &'static str,
        /// Values inserted verbatim into the message.
        args: Vec<(&'static str, String)>,
    },
    /// Verbatim text, such as tool output or a shell command.
    Literal(String),
}

impl UiText {
    /// Stores a message without parameters.
    #[must_use]
    pub const fn key(id: &'static str) -> Self {
        Self::Message {
            id,
            args: Vec::new(),
        }
    }

    /// Stores a message and owns its parameters for later rendering.
    #[must_use]
    pub fn with_args(
        id: &'static str,
        args: impl IntoIterator<Item = (&'static str, impl Into<String>)>,
    ) -> Self {
        Self::Message {
            id,
            args: args
                .into_iter()
                .map(|(key, value)| (key, value.into()))
                .collect(),
        }
    }

    /// Returns the Fluent message ID when this value is a localized message.
    #[must_use]
    pub const fn message_id(&self) -> Option<&'static str> {
        match self {
            Self::Message { id, .. } => Some(id),
            Self::Literal(_) => None,
        }
    }

    /// Formats this value using the active UI language.
    #[must_use]
    pub fn display(&self, language: UiLanguage) -> Cow<'_, str> {
        match self {
            Self::Literal(value) => Cow::Borrowed(value),
            Self::Message { id, args } => {
                let values: Vec<_> = args
                    .iter()
                    .map(|(key, value)| (*key, value.as_str()))
                    .collect();
                format(language, id, &values)
            }
        }
    }
}

impl From<String> for UiText {
    fn from(value: String) -> Self {
        Self::Literal(value)
    }
}

impl From<&str> for UiText {
    fn from(value: &str) -> Self {
        value.to_owned().into()
    }
}

#[cfg(test)]
mod tests;
