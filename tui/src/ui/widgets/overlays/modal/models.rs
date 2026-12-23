//! Model choices keep their input indices. Provider headings only occupy screen rows.

use std::borrow::Cow;

use ratatui::buffer::Buffer;
use ratatui::layout::{Position, Rect};
use ratatui::style::Style;
use ratatui::text::{Line, Span};
use unicode_width::UnicodeWidthStr;
use vela_protocol::contracts::model::ModelDescriptor;

use crate::i18n;
use crate::state::store::model_menu::{ModelEffort, model_effort, supports_effort};
use crate::state::store::{ConfigSlice, PickerState};
use crate::ui::theme::ThemePalette;

use super::{
    column_width, list_content_area, list_label, list_rail, paint_line, paint_list_row,
    paint_list_search, paint_model_tabs, paint_model_text, paint_summary, truncate_with_ellipsis,
};

pub(super) struct ModelPanel<'a> {
    config: &'a ConfigSlice,
    query: &'a str,
    models: Vec<&'a ModelDescriptor>,
    selected: usize,
}

impl<'a> ModelPanel<'a> {
    pub(super) fn new(config: &'a ConfigSlice, picker: &'a PickerState) -> Self {
        // Config already supplies models in provider order. Filtering preserves that order.
        let models: Vec<_> = config.matching_models(&picker.query).collect();
        let selected = picker.selected.min(models.len().saturating_sub(1));
        Self {
            config,
            query: &picker.query,
            models,
            selected,
        }
    }

    pub(super) fn height(&self) -> u16 {
        let headings = self
            .models
            .chunk_by(|a, b| a.provider == b.provider)
            .count();
        // Tabs, search and keyboard hints frame the list or its empty message.
        u16::try_from(3 + headings + self.models.len().max(1)).unwrap_or(u16::MAX)
    }

    pub(super) fn render(&self, buf: &mut Buffer, area: Rect, palette: &ThemePalette) -> Position {
        let lang = self.config.language();
        let inner = list_content_area(area);
        paint_model_tabs(buf, inner, false, lang, palette);
        let placeholder = i18n::text(lang, "model-search-models");
        let cursor = paint_list_search(buf, inner, self.query, &placeholder, palette);
        let footer = area.bottom() - u16::from(area.height >= 4);
        let body = Rect::new(
            area.x,
            area.y + 2,
            area.width,
            footer.saturating_sub(area.y + 2),
        );
        let shown = self.paint_list(buf, body, palette);
        if footer < area.bottom() {
            let hint = i18n::text(lang, self.hint());
            paint_model_text(buf, inner, footer, &hint, palette.text_muted());
            if shown < self.models.len() {
                let position = format!("{}/{}", self.selected + 1, self.models.len());
                let row = Rect::new(inner.x, footer, inner.width, 1);
                paint_summary(buf, row, hint.width(), &position, palette);
            }
        }
        cursor
    }

    fn hint(&self) -> &'static str {
        if self.config.models.is_empty() && self.query.trim().is_empty() {
            "model-picker-empty-help"
        } else if self.models.is_empty() {
            "model-picker-close-help"
        } else if supports_effort(self.models[self.selected]) {
            "model-picker-effort-help"
        } else {
            "model-picker-help"
        }
    }

    // Count backwards from the focused model, reserving a heading even mid-group.
    fn first_visible(&self, height: u16) -> usize {
        let mut first = self.selected;
        let mut remaining = height.saturating_sub(2);
        while first > 0 {
            let new_group = self.models[first - 1].provider != self.models[first].provider;
            let cost = 1 + u16::from(new_group);
            if cost > remaining {
                break;
            }
            remaining -= cost;
            first -= 1;
        }
        first
    }

    fn paint_list(&self, buf: &mut Buffer, area: Rect, palette: &ThemePalette) -> usize {
        if area.is_empty() {
            return 0;
        }
        if self.models.is_empty() {
            let key = if self.config.models.is_empty() {
                "model-empty"
            } else {
                "model-no-matches"
            };
            let message = i18n::text(self.config.language(), key);
            paint_list_row(
                buf,
                area,
                Span::styled(message, palette.text_muted()),
                false,
                palette,
            );
            return 0;
        }

        let first = self.first_visible(area.height);
        let mut shown = 0;
        let mut y = area.y;
        let mut provider = None;
        for (index, model) in self.models.iter().enumerate().skip(first) {
            if y == area.bottom() {
                break;
            }
            if area.height > 1 && provider != Some(&model.provider) {
                // Never leave a heading alone at the bottom of the viewport.
                if area.bottom() - y < 2 {
                    break;
                }
                provider = Some(&model.provider);
                paint_model_text(
                    buf,
                    list_content_area(area),
                    y,
                    &model.provider,
                    palette.text_muted(),
                );
                y += 1;
            }
            self.paint_model(buf, area, (index, y), palette);
            shown += 1;
            y += 1;
        }
        shown
    }

    fn status(&self, index: usize, inline_provider: bool, spare: usize) -> Cow<'_, str> {
        let model = self.models[index];
        let lang = self.config.language();
        if self
            .config
            .model_deprecated(&model.provider, &model.model_id)
        {
            return i18n::text(lang, "model-catalog-deprecated");
        }
        if inline_provider {
            return Cow::Borrowed(&model.provider);
        }
        if !supports_effort(model) {
            return Cow::Borrowed("");
        }
        let effort = model_effort(self.config, model).unwrap_or(ModelEffort::Default);
        if effort != ModelEffort::Default {
            return i18n::text(lang, effort.key());
        }
        // The optional default label must not shorten the name when the cursor moves.
        if index == self.selected {
            let label = i18n::text(lang, effort.key());
            if column_width(&label) <= spare {
                return label;
            }
        }
        Cow::Borrowed("")
    }

    fn paint_model(
        &self,
        buf: &mut Buffer,
        area: Rect,
        (index, y): (usize, u16),
        palette: &ThemePalette,
    ) {
        let model = self.models[index];
        let focused = index == self.selected;
        let current = self
            .config
            .active_override
            .selected_model
            .as_ref()
            .is_some_and(|active| active.matches(model));
        let name = model
            .display_name
            .as_deref()
            .filter(|s| !s.is_empty())
            .unwrap_or(&model.model_id);
        let inner = list_content_area(Rect::new(area.x, y, area.width, 1));
        let width = usize::from(inner.width.saturating_sub(2));
        let spare = width.saturating_sub(name.width());
        let status = self.status(index, area.height == 1, spare);
        let status = truncate_with_ellipsis(&status, (width / 2).max(spare.saturating_sub(2)));
        let name = truncate_with_ellipsis(name, width.saturating_sub(column_width(&status)));
        let mut spans = list_rail(focused, palette);
        spans.push(if current {
            Span::styled("✓ ", Style::new().fg(palette.accent_success))
        } else {
            Span::raw("  ")
        });
        spans.push(Span::styled(&name, list_label(focused, palette)));
        paint_line(buf, area.x, y, area.width, &Line::from(spans));
        paint_summary(buf, inner, name.width() + 2, &status, palette);
    }
}

#[cfg(test)]
mod tests {
    use super::super::render_picker_rows;
    use super::*;
    use crate::config::UiLanguage;
    use crate::state::store::{ActiveOverlay, AppStore, SelectedModel};
    use vela_protocol::ThinkingEffort;

    fn models() -> AppStore {
        let mut store = AppStore::default();
        for (provider, id) in [
            ("alpha", "flash"),
            ("beta", "flash"),
            ("beta", "pro"),
            ("beta", "mini"),
            ("beta", "lite"),
            ("gamma", "basic"),
        ] {
            let mut capabilities = vela_protocol::ModelCapabilities::default();
            capabilities.thinking.supported = true;
            capabilities.thinking.supported_efforts =
                vec![ThinkingEffort::Off, ThinkingEffort::High];
            store.config.models.push(ModelDescriptor {
                provider: provider.into(),
                model_id: id.into(),
                display_name: None,
                capabilities,
            });
        }
        store.config.active_override.selected_model = Some(SelectedModel {
            provider: "beta".into(),
            model_id: "flash".into(),
            thinking_effort: Some(ThinkingEffort::Off),
            context_window: None,
        });
        store
    }

    fn render(store: &AppStore, picker: &PickerState, width: u16, height: u16) -> Vec<String> {
        let overlay = ActiveOverlay::ModelPicker {
            picker: picker.clone(),
        };
        render_picker_rows(store, &overlay, width, height)
    }

    #[test]
    fn headings_separate_matching_routes_without_repeating_defaults() {
        let store = models();
        let mut picker = PickerState {
            selected: 2,
            ..PickerState::default()
        };
        let rows = render(&store, &picker, 68, 24);
        assert_eq!(rows.len(), 12);
        assert_eq!(rows[2], "    alpha");
        assert_eq!(rows[3], "  │   flash");
        assert_eq!(rows[4], "    beta");
        assert!(rows[5].starts_with("  │ ✓ flash") && rows[5].ends_with("Off"));
        assert!(rows[6].starts_with("  ┃   pro") && rows[6].ends_with("Default"));
        assert_eq!(rows[7], "  │   mini");
        assert_eq!(rows[9], "    gamma");
        assert_eq!(rows.join("").matches("Default").count(), 1);
        assert!(!rows[11].contains("3/6"));

        picker.query = "BETA".into();
        picker.selected = 0;
        let rows = render(&store, &picker, 68, 24);
        assert_eq!(rows.len(), 8);
        assert_eq!(rows[2], "    beta");
        assert!(rows[3].starts_with("  ┃ ✓ flash") && rows[3].ends_with("Off"));
        assert!(!rows.join("").contains("Default"));
    }

    #[test]
    fn filtered_navigation_and_confirmation_skip_headings() -> Result<(), &'static str> {
        use crate::contracts::{InputEvent, OverlayEvent};
        use crate::state::{StateEffect, StateEvent, StateHandler};
        use std::time::Instant;
        use vela_protocol::contracts::config::ModelConfigEdit;

        let mut store = models();
        store.config.core_config_revision = Some(1);
        store.ui_view.overlay = Some(ActiveOverlay::ModelPicker {
            picker: PickerState {
                query: "flash".into(),
                selected: 0,
            },
        });
        let handler = StateHandler::new();
        let send = |store: &mut AppStore, event| {
            handler.handle_at(
                store,
                StateEvent::Input(InputEvent::Overlay(event)),
                Instant::now(),
            )
        };
        for (event, provider) in [
            (OverlayEvent::SelectNext, "beta"),
            (OverlayEvent::ScrollLines(-1), "alpha"),
        ] {
            let _ = send(&mut store, event);
            let overlay = store
                .ui_view
                .overlay
                .as_ref()
                .ok_or("missing model picker")?;
            let rows = render_picker_rows(&store, overlay, 68, 5);
            assert_eq!(rows[2].trim(), provider);
            assert!(rows[3].contains('┃') && rows[3].contains("flash"));
        }
        let effects = send(&mut store, OverlayEvent::Confirm);
        assert!(effects.iter().any(|effect| matches!(effect,
            StateEffect::EditModelConfig { request, .. }
                if matches!(&request.edit, ModelConfigEdit::SetDefaultModel { provider, model }
                    if provider == "alpha" && model == "flash")
        )));
        Ok(())
    }

    #[test]
    fn short_lists_keep_the_focused_model_and_its_provider_together() {
        let store = models();
        for (selected, model) in store.config.models.iter().enumerate() {
            let picker = PickerState {
                selected,
                ..PickerState::default()
            };
            for height in 3..12 {
                let rows = render(&store, &picker, 68, height);
                let focus = rows
                    .iter()
                    .filter(|line| line.contains('┃'))
                    .collect::<Vec<_>>();
                assert_eq!(focus.len(), 1, "{rows:?}");
                assert!(focus[0].contains(&model.model_id), "{rows:?}");
                assert!(
                    rows.iter().any(|line| line.ends_with(&model.provider)),
                    "{rows:?}"
                );
                if height >= 4 {
                    assert!(rows[rows.len() - 1].ends_with(&format!("{}/6", selected + 1)));
                }
                if height >= 5 {
                    let last = rows[rows.len() - 2].trim();
                    assert!(last.is_empty() || last.starts_with(['│', '┃']), "{rows:?}");
                }
            }
        }
    }

    #[test]
    fn narrow_search_preserves_wide_names_before_optional_labels() {
        let mut store = models();
        store.config.language_override = Some(UiLanguage::Chinese);
        store.config.models[2].display_name = Some("轻量模型测试".into());
        let mut picker = PickerState {
            query: "轻量".into(),
            selected: 0,
        };
        let narrow = render(&store, &picker, 18, 5);
        assert_eq!(narrow[3], "  ┃   轻量模型测试");
        let wide = render(&store, &picker, 68, 5);
        assert!(wide[3].ends_with("默认"));
        picker.query = "missing".into();
        let rows = render(&store, &picker, 68, 5);
        assert_eq!(rows.len(), 4);
        assert!(rows[2].contains("暂无匹配模型"));
    }
}
