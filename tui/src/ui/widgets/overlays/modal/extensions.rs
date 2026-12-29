//! Extensions, skills, and MCP picker modal rendering.

use std::borrow::Cow;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use unicode_width::UnicodeWidthStr;

use crate::config::UiLanguage;
use crate::i18n;
use crate::state::store::extensions::{Entry, Section};
use crate::state::store::{AppStore, PickerState};
use crate::ui::theme::ThemePalette;

use super::{
    COMMAND_PREFIX_WIDTH, column_width, list_content_area, paint_list_search, paint_model_text,
    paint_picker_columns, truncate_with_ellipsis,
};

pub(super) struct ExtensionPicker<'a> {
    header: String,
    placeholder: Cow<'static, str>,
    query: &'a str,
    rows: Vec<(String, &'a str, String)>,
    focused: usize,
    message: Option<Cow<'static, str>>,
}

impl<'a> ExtensionPicker<'a> {
    pub(super) fn new(
        store: &'a AppStore,
        section: Section,
        picker: &'a PickerState,
        height: u16,
    ) -> Self {
        let lang = store.config.language();
        let matches: Vec<_> = store
            .config
            .extensions
            .matches(section, &picker.query)
            .collect();
        let (title, empty) = extension_title(section);
        let message = if matches.is_empty() {
            Some(if picker.query.is_empty() {
                empty
            } else {
                "completion-empty"
            })
        } else if height >= 4 {
            Some(match section {
                Section::Health => "mcp-health-hint",
                Section::Prompts => "mcp-prompts-hint",
                Section::Diagnostics | Section::SkillInfo => "skills-doctor-hint",
                Section::Servers => "mcp-tools-title",
                _ => "extension-insert",
            })
        } else {
            None
        };
        let visible = usize::from(height.saturating_sub(2 + u16::from(message.is_some())));
        let focused = picker.selected.min(matches.len().saturating_sub(1));
        let first = (focused + 1).saturating_sub(visible);
        Self {
            header: format!("{}  {}", i18n::text(lang, title), matches.len()),
            placeholder: i18n::text(lang, "extension-filter"),
            query: &picker.query,
            rows: matches
                .into_iter()
                .skip(first)
                .take(visible)
                .map(|row| extension_labels(row, section, lang))
                .collect(),
            focused: focused.saturating_sub(first),
            message: message.map(|key| i18n::text(lang, key)),
        }
    }

    // Mirror the two spaces before the rail, or the entire gutter when there is no rail.
    fn right_padding(&self) -> u16 {
        if self.rows.is_empty() { 4 } else { 2 }
    }

    pub(super) fn size(&self, max_width: u16) -> (u16, u16) {
        let search = if self.query.is_empty() {
            2 + self.placeholder.width()
        } else {
            3 + self.query.width() // prompt and cursor
        };
        let mut width = self.header.width().max(search);
        if let Some(message) = &self.message {
            width = width.max(message.width());
        }
        for (name, detail, status) in &self.rows {
            width = width.max(name.width() + column_width(detail) + column_width(status));
        }
        let padded = COMMAND_PREFIX_WIDTH + width + usize::from(self.right_padding());
        let height = 2 + self.rows.len() + usize::from(self.message.is_some());
        (
            u16::try_from(padded)
                .unwrap_or(max_width)
                .max(16)
                .min(max_width),
            u16::try_from(height).unwrap_or(u16::MAX),
        )
    }

    pub(super) fn render(
        self,
        buf: &mut Buffer,
        mut area: Rect,
        palette: &ThemePalette,
    ) -> Position {
        area.width = area.width.saturating_sub(self.right_padding());
        let inner = list_content_area(area);
        paint_model_text(
            buf,
            inner,
            inner.y,
            &self.header,
            palette.text_primary().add_modifier(Modifier::BOLD),
        );
        let cursor = paint_list_search(buf, inner, self.query, &self.placeholder, palette);
        let width = usize::from(inner.width);
        for (i, (name, detail, status)) in self.rows.into_iter().enumerate() {
            let y = inner.y + 2 + u16::try_from(i).unwrap_or(0);
            let remaining = width.saturating_sub(name.width() + 2);
            let status = truncate_with_ellipsis(&status, remaining.max(width / 2));
            let detail =
                truncate_with_ellipsis(detail, remaining.saturating_sub(column_width(&status)));
            paint_picker_columns(
                buf,
                Rect::new(area.x, y, area.width, 1),
                (&name, detail, status),
                i == self.focused,
                palette,
            );
        }
        if let Some(message) = self.message {
            paint_model_text(
                buf,
                inner,
                inner.bottom() - 1,
                &message,
                palette.text_muted(),
            );
        }
        cursor
    }
}

fn extension_title(section: Section) -> (&'static str, &'static str) {
    match section {
        Section::Skills => ("skills-title", "skills-empty"),
        Section::SkillInfo => ("skills-info-title", "skills-empty"),
        Section::Diagnostics => ("skills-doctor-title", "skills-doctor-empty"),
        Section::Servers => ("mcp-title", "mcp-empty"),
        Section::Tools => ("mcp-tools-title", "mcp-tools-empty"),
        Section::Health => ("mcp-health-title", "mcp-empty"),
        Section::Prompts => ("mcp-prompts-title", "mcp-prompts-empty"),
        Section::Resources => ("mcp-resources-title", "mcp-resources-empty"),
        Section::Rendering => ("mcp-prompts-title", "mcp-rendering"),
    }
}

fn extension_labels(row: &Entry, section: Section, lang: UiLanguage) -> (String, &str, String) {
    use vela_core::McpServerState;
    let status = match row.status {
        Some(McpServerState::Online) => {
            format!("{} · {}", i18n::text(lang, "mcp-online"), row.description)
        }
        Some(McpServerState::Offline) => i18n::text(lang, "mcp-offline").to_string(),
        Some(McpServerState::Connecting) => i18n::text(lang, "mcp-connecting").to_string(),
        Some(McpServerState::Disabled) => i18n::text(lang, "mcp-disabled").to_string(),
        None => String::new(),
    };
    if section == Section::Health {
        let label = if row.status == Some(McpServerState::Online) {
            i18n::text(lang, "mcp-online").to_string()
        } else {
            status
        };
        return (
            format!("{} · {label}", row.name),
            &row.description,
            String::new(),
        );
    }
    if matches!(section, Section::Diagnostics | Section::SkillInfo) {
        let path = std::path::Path::new(&row.name);
        let name = path
            .parent()
            .and_then(|parent| parent.file_name())
            .and_then(|s| s.to_str())
            .unwrap_or(&row.name);
        return (format!("{name} · {}", row.description), &row.name, status);
    }
    let label = if section == Section::Skills {
        format!("${}", row.name)
    } else {
        row.name.clone()
    };
    let desc = if row.status.is_some() {
        ""
    } else {
        &row.description
    };
    (label, desc, status)
}
