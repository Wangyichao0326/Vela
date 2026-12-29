//! Configured providers and the independent preset directory share one keyboard selection.

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Modifier;
use ratatui::text::Span;
use unicode_width::UnicodeWidthStr;

use crate::i18n;
use crate::state::store::model_menu::{ProviderRows, Row, manage_rows, preset_rows_grouped};
use crate::state::store::{ConfigSlice, PickerState};
use crate::ui::theme::ThemePalette;

use super::{
    COMMAND_PREFIX_WIDTH, list_content_area, paint_list_row, paint_list_search, paint_model_tabs,
    paint_model_text, paint_picker_row, paint_summary, wrap_plain_text,
};

enum ProviderLine {
    Action(usize),
    Empty,
    Gap,
    Catalog,
    Warning(String),
}

pub(super) struct ProviderPanel<'a> {
    config: &'a ConfigSlice,
    picker: &'a PickerState,
    items: ProviderRows,
    lines: Vec<ProviderLine>,
}

impl<'a> ProviderPanel<'a> {
    pub(super) fn new(
        config: &'a ConfigSlice,
        picker: &'a PickerState,
        width: u16,
        height: u16,
    ) -> Self {
        let items = manage_rows(config, &picker.query);
        let mut lines = Vec::new();
        if items.matched == 0 {
            lines.push(ProviderLine::Empty);
        }
        let catalog_start = items.matched + 1;
        lines.extend((0..catalog_start).map(ProviderLine::Action));
        if catalog_start < items.rows.len() {
            let status = &config.preset_status;
            let heading = lines.len();
            lines.push(ProviderLine::Catalog);
            if !status.refreshing
                && let Some(error) = &status.last_error
            {
                let warning = i18n::format(
                    config.language(),
                    "model-catalog-error",
                    &[("error", &error.to_string())],
                );
                let width = usize::from(width).saturating_sub(COMMAND_PREFIX_WIDTH);
                lines.extend(
                    wrap_plain_text(&warning, width)
                        .into_iter()
                        .map(ProviderLine::Warning),
                );
            }
            lines.extend((catalog_start..items.rows.len()).map(ProviderLine::Action));
            if lines.len() + 3 < usize::from(height) {
                lines.insert(heading, ProviderLine::Gap);
            }
        }
        Self {
            config,
            picker,
            items,
            lines,
        }
    }

    pub(super) fn height(&self) -> u16 {
        // Tabs, search and keyboard hints are outside the scrolling list.
        u16::try_from(self.lines.len() + 3).unwrap_or(u16::MAX)
    }

    pub(super) fn render(&self, buf: &mut Buffer, area: Rect, palette: &ThemePalette) -> Position {
        let lang = self.config.language();
        let inner = list_content_area(area);
        paint_model_tabs(buf, inner, true, lang, palette);
        let placeholder = i18n::text(lang, "model-search-providers");
        let cursor = paint_list_search(buf, inner, &self.picker.query, &placeholder, palette);
        if self.picker.query.is_empty() && self.items.matched > 0 {
            let count = i18n::format(
                lang,
                "model-providers-configured",
                &[("count", &self.items.matched.to_string())],
            );
            let search = Rect::new(inner.x, inner.y + 1, inner.width, 1);
            paint_summary(buf, search, placeholder.width() + 2, &count, palette);
        }

        let selected = self
            .picker
            .selected
            .min(self.items.rows.len().saturating_sub(1));
        let focused = self
            .lines
            .iter()
            .position(|line| matches!(line, ProviderLine::Action(i) if *i == selected))
            .unwrap_or_default();
        let visible = usize::from(area.height.saturating_sub(2 + u16::from(area.height >= 4)));
        let start = (focused + 1).saturating_sub(visible);
        for (offset, line) in self.lines.iter().skip(start).take(visible).enumerate() {
            let y = area.y + 2 + u16::try_from(offset).unwrap_or(0);
            let row = Rect::new(area.x, y, area.width, 1);
            self.paint_line(buf, row, (line, start + offset == focused), palette);
        }
        if area.height >= 4 {
            let hint = if self.items.rows[selected].action.is_none() {
                "model-providers-busy-help"
            } else if selected < self.items.matched {
                "model-providers-help"
            } else {
                "picker-help"
            };
            paint_model_text(
                buf,
                inner,
                inner.bottom() - 1,
                &i18n::text(lang, hint),
                palette.text_muted(),
            );
        }
        cursor
    }

    fn paint_line(
        &self,
        buf: &mut Buffer,
        row: Rect,
        (line, focused): (&ProviderLine, bool),
        palette: &ThemePalette,
    ) {
        let lang = self.config.language();
        let inner = list_content_area(row);
        match line {
            ProviderLine::Gap => {}
            ProviderLine::Empty => {
                let key = if self.picker.query.trim().is_empty() {
                    "model-providers-empty"
                } else {
                    "model-providers-no-matches"
                };
                paint_model_text(
                    buf,
                    inner,
                    row.y,
                    &i18n::text(lang, key),
                    palette.text_muted(),
                );
            }
            ProviderLine::Catalog => {
                let title = i18n::text(lang, "model-catalog-title");
                paint_model_text(
                    buf,
                    inner,
                    row.y,
                    &title,
                    palette.text_secondary().add_modifier(Modifier::BOLD),
                );
                let status = &self.config.preset_status;
                if status.revision == 0 {
                    return;
                }
                let counts = i18n::format(
                    lang,
                    "model-catalog-counts",
                    &[
                        ("providers", &status.providers.to_string()),
                        ("models", &status.models.to_string()),
                    ],
                );
                paint_summary(buf, inner, title.width(), &counts, palette);
            }
            ProviderLine::Warning(text) => {
                paint_model_text(
                    buf,
                    inner,
                    row.y,
                    text,
                    palette.text_secondary().fg(palette.accent_approval),
                );
            }
            ProviderLine::Action(i) => self.paint_action(buf, row, (*i, focused), palette),
        }
    }

    fn paint_action(
        &self,
        buf: &mut Buffer,
        row: Rect,
        (index, focused): (usize, bool),
        palette: &ThemePalette,
    ) {
        let lang = self.config.language();
        let item = &self.items.rows[index];
        let title = item.title.display(lang);
        let detail = item
            .detail
            .as_ref()
            .map_or_default(|text| text.display(lang));
        if item.action.is_none() {
            paint_list_row(
                buf,
                row,
                Span::styled(title, palette.text_muted()),
                focused,
                palette,
            );
        } else if index < self.items.matched {
            let current = self
                .config
                .active_override
                .selected_model
                .as_ref()
                .is_some_and(|model| model.provider == title);
            let marker = if current {
                i18n::text(lang, "picker-current")
            } else {
                std::borrow::Cow::Borrowed("")
            };
            paint_picker_row(buf, row, (&title, &marker, &detail), focused, palette);
        } else {
            paint_picker_row(buf, row, (&title, "", ""), focused, palette);
            paint_summary(buf, list_content_area(row), title.width(), &detail, palette);
        }
    }
}

enum PresetLine {
    Heading(&'static str),
    Gap,
    Action(usize),
}

pub(super) struct PresetPanel<'a> {
    config: &'a ConfigSlice,
    picker: &'a PickerState,
    rows: Vec<Row>,
    lines: Vec<PresetLine>,
}

impl<'a> PresetPanel<'a> {
    pub(super) fn new(config: &'a ConfigSlice, picker: &'a PickerState) -> Self {
        let (rows, oauth_count) = preset_rows_grouped(config, &picker.query);
        let mut lines = Vec::new();
        if oauth_count > 0 {
            lines.push(PresetLine::Heading("model-presets-oauth-section"));
            lines.extend((0..oauth_count).map(PresetLine::Action));
            if oauth_count < rows.len() {
                lines.push(PresetLine::Gap);
                lines.push(PresetLine::Heading("model-presets-api-section"));
                lines.extend((oauth_count..rows.len()).map(PresetLine::Action));
            }
        } else {
            lines.extend((0..rows.len()).map(PresetLine::Action));
        }
        Self {
            config,
            picker,
            rows,
            lines,
        }
    }

    pub(super) fn height(&self) -> u16 {
        // Title, search, and keyboard help sit outside the scrollable body.
        u16::try_from(self.lines.len() + 3).unwrap_or(u16::MAX)
    }

    pub(super) fn render(&self, buf: &mut Buffer, area: Rect, palette: &ThemePalette) -> Position {
        let lang = self.config.language();
        let inner = list_content_area(area);
        let title = i18n::text(lang, "model-provider-title");
        paint_model_text(
            buf,
            inner,
            inner.y,
            &title,
            palette.text_primary().add_modifier(Modifier::BOLD),
        );
        let placeholder = i18n::text(lang, "model-search-providers");
        let cursor = paint_list_search(buf, inner, &self.picker.query, &placeholder, palette);

        let selected = self.picker.selected.min(self.rows.len().saturating_sub(1));
        let focused = self
            .lines
            .iter()
            .position(|line| matches!(line, PresetLine::Action(i) if *i == selected))
            .unwrap_or_default();
        let visible = usize::from(area.height.saturating_sub(2 + u16::from(area.height >= 4)));
        if self.rows.len() > visible && !self.rows.is_empty() {
            let position = format!("{} / {}", selected + 1, self.rows.len());
            paint_summary(buf, inner, title.width(), &position, palette);
        }
        let start = (focused + 1).saturating_sub(visible);
        // Keep the section heading directly above the first visible item when scrolling up.
        let start = if visible >= 2
            && start > 0
            && focused.saturating_sub(start) + 1 < visible
            && matches!(self.lines.get(start - 1), Some(PresetLine::Heading(_)))
        {
            start - 1
        } else {
            start
        };
        for (offset, line) in self.lines.iter().skip(start).take(visible).enumerate() {
            let y = area.y + 2 + u16::try_from(offset).unwrap_or(0);
            let row = Rect::new(area.x, y, area.width, 1);
            match line {
                PresetLine::Gap => {}
                PresetLine::Heading(key) => {
                    paint_model_text(
                        buf,
                        list_content_area(row),
                        row.y,
                        &i18n::text(lang, key),
                        palette.text_secondary().add_modifier(Modifier::BOLD),
                    );
                }
                PresetLine::Action(i) => {
                    let item = &self.rows[*i];
                    let is_focused = start + offset == focused;
                    let mut text = item.title.display(lang).into_owned();
                    if let Some(detail) = &item.detail {
                        text.push_str("  ·  ");
                        text.push_str(&detail.display(lang));
                    }
                    let style = if item.action.is_some() {
                        super::list_label(is_focused, palette)
                    } else {
                        palette.text_muted()
                    };
                    paint_list_row(buf, row, Span::styled(text, style), is_focused, palette);
                }
            }
        }
        if area.height >= 4 {
            paint_model_text(
                buf,
                inner,
                inner.bottom() - 1,
                &i18n::text(lang, "picker-help"),
                palette.text_muted(),
            );
        }
        cursor
    }
}

#[cfg(test)]
mod tests {
    use super::super::render_picker_rows;
    use super::*;
    use crate::config::UiLanguage;
    use crate::state::store::model_menu::{Frame, ModelMenu, Page};
    use crate::state::store::{ActiveOverlay, AppStore, SelectedModel};
    use std::time::{Duration, SystemTime};
    use vela_protocol::contracts::config::PresetError;
    use vela_protocol::contracts::model::ModelDescriptor;

    fn provider() -> vela_protocol::contracts::config::ProviderSummary {
        use vela_protocol::contracts::config::{ModelProtocol, ProviderProtocols, ProviderSummary};
        ProviderSummary {
            template_protocols: std::collections::BTreeMap::new(),
            preset_id: None,
            protocols: ProviderProtocols::single(ModelProtocol::ChatCompletions),
        }
    }

    fn render(store: &AppStore, picker: PickerState, width: u16, height: u16) -> Vec<String> {
        let mut frame = Frame::new(Page::Manage);
        frame.picker = picker;
        let overlay = ActiveOverlay::ModelManager(Box::new(ModelMenu {
            root: None,
            pages: vec![frame],
            pending: None,
        }));
        render_picker_rows(store, &overlay, width, height)
    }

    #[test]
    fn long_preset_picker_tracks_visible_choices_and_keeps_custom_last() {
        use vela_protocol::contracts::config::{ModelPresets, ProviderPreset};

        let mut store = AppStore::default();
        let providers = (1..=30)
            .map(|i| ProviderPreset {
                id: format!("service-{i}"),
                name: format!("Provider {i}"),
                available: true,
                protocols: provider().protocols,
                base_url: "https://example.org/v1".into(),
                api_key_env: None,
                models: Vec::new(),
            })
            .collect();
        store.config.presets = Some(std::sync::Arc::new(ModelPresets {
            providers,
            ..Default::default()
        }));
        let render = |query: &str, selected| {
            let mut frame = Frame::new(Page::Presets);
            frame.picker.query = query.into();
            frame.picker.selected = selected;
            let overlay = ActiveOverlay::ModelManager(Box::new(ModelMenu {
                root: None,
                pages: vec![frame],
                pending: None,
            }));
            render_picker_rows(&store, &overlay, 68, 7)
        };
        let end = render("", 30);
        assert!(end[0].ends_with("31 / 31"));
        assert!(end[1].contains("Search providers"));
        assert!(end[5].contains("┃ Custom provider"));
        let filtered = render("SERVICE-2", 10);
        assert!(filtered[0].ends_with("11 / 12"));
        assert!(filtered[5].contains("┃ Provider 29"));
        let exact = render("Provider 30", 0);
        assert!(!exact[0].ends_with("1 / 2"));
        assert!(exact[2].contains("┃ Provider 30"));
        assert!(exact[3].contains("Custom provider"));
    }

    #[test]
    fn configured_providers_and_catalog_have_separate_counts() {
        let mut store = AppStore::default();
        store.config.providers.insert("deepseek".into(), provider());
        store.config.models.push(ModelDescriptor {
            provider: "deepseek".into(),
            model_id: "chat".into(),
            display_name: None,
            capabilities: vela_protocol::ModelCapabilities::default(),
        });
        store.config.active_override.selected_model = Some(SelectedModel {
            provider: "deepseek".into(),
            model_id: "chat".into(),
            thinking_effort: None,
            context_window: None,
        });
        store.config.preset_status.revision = 1;
        store.config.preset_status.providers = 13;
        store.config.preset_status.models = 560;
        store.config.preset_status.checked_at = Some(SystemTime::now() - Duration::from_secs(120));
        let rows = render(&store, PickerState::default(), 68, 24);
        assert_eq!(rows.len(), 8);
        assert!(rows[1].ends_with("1 configured"));
        assert!(rows[2].contains("┃ deepseek  Current") && rows[2].ends_with("1 model"));
        assert!(rows[3].contains("│ + Add provider"));
        assert_eq!(rows[4], "");
        assert!(
            rows[5].contains("Preset catalog") && rows[5].ends_with("13 providers · 560 models")
        );
        assert!(rows[6].contains("Update presets") && rows[6].ends_with("Checked 2 min ago"));
        assert!(rows[7].contains("Del Remove"));
        assert_eq!(rows[2].width(), rows[5].width());
    }

    #[test]
    fn chinese_providers_panel_localizes_counts_and_remove_hint() {
        let mut store = AppStore::default();
        store.config.providers.insert("deepseek".into(), provider());
        store.config.models.push(ModelDescriptor {
            provider: "deepseek".into(),
            model_id: "chat".into(),
            display_name: None,
            capabilities: vela_protocol::ModelCapabilities::default(),
        });
        store.config.preset_status.revision = 1;
        store.config.preset_status.providers = 13;
        store.config.preset_status.models = 560;
        store.config.language_override = Some(UiLanguage::Chinese);
        let rows = render(&store, PickerState::default(), 68, 24);
        assert!(rows[1].ends_with("已配置 1 家"));
        assert!(rows[2].ends_with("1 个模型"));
        assert!(!rows[3].contains("移除供应商"));
        assert!(rows[5].ends_with("13 家供应商 · 560 个模型"));
        assert!(rows[7].contains("Del 移除"));
        assert_eq!(rows[2].width(), rows[5].width());
    }

    #[test]
    fn empty_and_filtered_lists_keep_add_available() {
        let mut store = AppStore::default();
        let rows = render(&store, PickerState::default(), 68, 24);
        assert!(rows[2].contains("No providers configured"));
        assert!(rows[3].contains("┃ + Add provider"));

        store.config.providers = [("alpha".into(), provider()), ("beta".into(), provider())].into();
        for (query, expected) in [("AL", "┃ alpha"), ("x", "No matching providers")] {
            let picker = PickerState {
                query: query.into(),
                selected: 0,
            };
            let rows = render(&store, picker, 68, 24);
            assert_eq!(rows.len(), 5);
            assert!(rows[2].contains(expected));
            assert!(rows[3].contains("+ Add provider"));
            assert!(!rows.join("\n").contains("catalog"));
        }
    }

    #[test]
    fn catalog_state_and_clipping_preserve_the_selected_action() {
        let mut store = AppStore::default();
        store
            .config
            .providers
            .insert("long-provider-name".into(), provider());
        store.config.preset_status.last_error = Some(PresetError("offline".into()));
        let mut picker = PickerState {
            selected: 2,
            ..PickerState::default()
        };
        let rows = render(&store, picker.clone(), 68, 24);
        assert!(rows.iter().any(|line| line.contains("offline")));
        assert!(rows.iter().any(|line| line.contains("┃ Update presets")));
        store.config.preset_status.refreshing = true;
        let rows = render(&store, picker.clone(), 68, 24).join("\n");
        assert!(!rows.contains("offline"));
        assert_eq!(rows.matches("Checking for preset updates").count(), 1);
        assert!(rows.contains("┃ Checking for preset updates"));
        assert!(!rows.contains("Confirm"));
        store.config.preset_status.refreshing = false;
        for (i, label) in ["long-provi", "+ Add provider", "Update presets"]
            .iter()
            .enumerate()
        {
            picker.selected = i;
            let rows = render(&store, picker.clone(), 28, 3);
            assert_eq!(rows.len(), 3);
            assert!(rows[2].contains(&format!("┃ {label}")), "{rows:?}");
        }
    }
}
