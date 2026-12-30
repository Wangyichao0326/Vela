//! State and read-only row projections for the nested model menus.

mod forms;
mod model_rows;
mod oauth_rows;
mod provider_rows;
mod rows;

use std::collections::BTreeSet;
use std::fmt;

use vela_protocol::contracts::model::ModelDescriptor;

use crate::i18n::UiText;

use super::{PickerState, TextBuffer};

pub(crate) use forms::{
    Auth, FormField, ModelForm, OAuthLoginState, OAuthStage, ProviderForm, effort_key, presets,
};
pub(crate) use model_rows::{model_presets, selectable_preset_ids};
pub(crate) use provider_rows::{ProviderRows, manage_rows, preset_rows_grouped};
pub(crate) use rows::{Action, ModelEffort, RoleChoice, Row, model_effort, supports_effort};

/// Nested pages within the centered model picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelMenu {
    pub(crate) root: Option<PickerState>,
    pub(crate) pages: Vec<Frame>,
    pub(crate) pending: Option<Pending>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Frame {
    pub(crate) page: Page,
    pub(crate) picker: PickerState,
    pub(crate) status: Vec<UiText>,
    pub(crate) dirty: bool,
}

impl Frame {
    pub(crate) fn new(page: Page) -> Self {
        Self {
            page,
            picker: PickerState::default(),
            status: Vec::new(),
            dirty: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Page {
    Manage,
    Presets,
    Provider(String),
    ProviderForm(ProviderForm),
    OAuthLogin(OAuthLoginState),
    Models {
        provider: String,
        selected: BTreeSet<String>,
    },
    ModelForm(ModelForm),
    Role(ModelDescriptor),
    Thinking(ModelDescriptor),
    TestModels(String),
    Test(ModelDescriptor),
    Remove {
        provider: String,
        replacement: Option<ModelDescriptor>,
        require_replacement: bool,
    },
    Replacements(String),
    Saved(Saved),
    Discard,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Saved {
    Provider(String),
    Models { provider: String, ids: Vec<String> },
    Removed,
    SelectAdded { provider: String, ids: Vec<String> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum AfterSave {
    Provider { name: String, add_models: bool },
    Models { provider: String, ids: Vec<String> },
    Role { manager: Option<ModelDescriptor> },
    Thinking(ModelDescriptor),
    Removed { select: Option<ModelDescriptor> },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Pending {
    Save { id: u64, after: Box<AfterSave> },
    Test(u64),
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct Field {
    pub(crate) buffer: TextBuffer,
    pub(super) masked: bool,
}

impl fmt::Debug for Field {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Field")
            .field("masked", &self.masked)
            .finish_non_exhaustive()
    }
}

impl Field {
    pub(super) fn new(text: &str) -> Self {
        let mut buffer = TextBuffer::new();
        buffer.set_text(text.to_owned(), false);
        Self {
            buffer,
            masked: false,
        }
    }

    pub(super) fn display(&self) -> (String, usize) {
        let text = self.buffer.as_str();
        let cursor = self.buffer.cursor_byte();
        if self.masked {
            let prefix = "•".repeat(text[..cursor].chars().count());
            let index = prefix.len();
            return (prefix + &"•".repeat(text[cursor..].chars().count()), index);
        }
        (text.to_owned(), cursor)
    }
}

#[cfg(test)]
mod tests {
    use super::Field;

    #[test]
    fn masked_field_hides_key_and_keeps_cursor_position() {
        let mut field = Field {
            masked: true,
            ..Field::default()
        };
        field.buffer.set_text("key密".to_owned(), false);
        field.buffer.move_left();

        let (display, cursor) = field.display();
        assert_eq!(display, "••••");
        assert_eq!(cursor, "•••".len());
        assert!(!format!("{field:?}").contains("key密"));
    }
}
