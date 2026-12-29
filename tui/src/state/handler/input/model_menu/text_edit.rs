//! Text editing helpers for model manager form fields, search queries, and callback paste.

use crate::state::store::TextBuffer;
use crate::state::store::model_menu::{Action, Auth, FormField, Frame, ModelMenu, Page, Row};

pub(super) enum TextEdit {
    Char(char),
    Paste(String),
    Backspace,
    Cursor(bool),
    Edge(bool),
    Delete,
    Clear,
}

pub(super) fn edit_text(menu: &mut ModelMenu, rows: Vec<Row>, edit: TextEdit) {
    let Some(frame) = menu.pages.last_mut() else {
        return;
    };
    let action = rows
        .into_iter()
        .nth(frame.picker.selected)
        .and_then(|row| row.action);
    if let Some(Action::Field(field)) = action {
        let Some(buffer) = field_buffer(&mut frame.page, field) else {
            return;
        };
        let changed = match edit {
            TextEdit::Char(ch) => {
                buffer.insert_char(ch);
                true
            }
            TextEdit::Paste(text) => {
                let clean: String = text.chars().filter(|ch| !ch.is_control()).collect();
                buffer.insert_paste(&clean);
                !clean.is_empty()
            }
            TextEdit::Backspace => buffer.backspace(),
            TextEdit::Delete => buffer.delete(),
            TextEdit::Clear => {
                let changed = !buffer.is_empty();
                buffer.clear();
                changed
            }
            TextEdit::Cursor(true) => {
                buffer.move_left();
                false
            }
            TextEdit::Cursor(false) => {
                buffer.move_right();
                false
            }
            TextEdit::Edge(true) => {
                buffer.move_line_start();
                false
            }
            TextEdit::Edge(false) => {
                buffer.move_line_end();
                false
            }
        };
        if changed {
            if let Page::ProviderForm(form) = &mut frame.page {
                match field {
                    FormField::OAuthAccount => {
                        form.oauth_ready = false;
                        form.oauth_label = None;
                    }
                    FormField::ApiKey if form.auth == Auth::Inline => {
                        form.provisioned_openrouter_key = false;
                    }
                    _ => {}
                }
            }
            frame.dirty = true;
            frame.status.clear();
        }
    } else if frame.search() {
        match edit {
            TextEdit::Char(ch) => frame.picker.query.push(ch),
            TextEdit::Paste(text) => frame
                .picker
                .query
                .extend(text.chars().filter(|ch| !ch.is_control())),
            TextEdit::Backspace => {
                frame.picker.query.pop();
            }
            TextEdit::Clear => frame.picker.query.clear(),
            _ => return,
        }
        frame.picker.selected = 0;
        frame.status.clear();
    }
}

fn field_buffer(page: &mut Page, field: FormField) -> Option<&mut TextBuffer> {
    match (page, field) {
        (Page::ProviderForm(form), FormField::ProviderName) => Some(&mut form.name.buffer),
        (Page::ProviderForm(form), FormField::Url) => Some(&mut form.url.buffer),
        (Page::ProviderForm(form), FormField::ApiKey) => match form.auth {
            Auth::Environment => Some(&mut form.key_env.buffer),
            Auth::Inline => Some(&mut form.key.buffer),
            Auth::None | Auth::OAuth => None,
        },
        (Page::ProviderForm(form), FormField::OAuthAccount) => Some(&mut form.oauth_account.buffer),
        (Page::OAuthLogin(login), FormField::OAuthCallback) => Some(&mut login.callback.buffer),
        (Page::ModelForm(form), FormField::ModelId) => Some(&mut form.id.buffer),
        (Page::ModelForm(form), FormField::ModelName) => Some(&mut form.name.buffer),
        (Page::ModelForm(form), FormField::Context) => Some(&mut form.context.buffer),
        _ => None,
    }
}

pub(super) fn paste_oauth_callback(menu: &mut ModelMenu, raw: &str) {
    let clean: String = raw.chars().filter(|ch| !ch.is_control()).collect();
    if clean.trim().is_empty() {
        return;
    }
    if let Some(Frame {
        page: Page::OAuthLogin(login),
        picker,
        status,
        ..
    }) = menu.pages.last_mut()
    {
        login.manual = true;
        login.callback.buffer.set_text(clean, false);
        picker.selected = 0;
        status.clear();
    }
}
