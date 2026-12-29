//! OAuth login rows, contextual instructions, and callback URL helpers.

use crate::i18n::UiText;

use super::forms::{FormField, OAuthLoginState, OAuthStage, ProviderForm};
use super::rows::{Action, Row};

pub(super) fn oauth_form_context(form: &ProviderForm) -> Vec<UiText> {
    let Some(spec) = form.oauth_spec() else {
        return Vec::new();
    };
    let mut lines = Vec::new();
    if spec.unofficial {
        lines.push(UiText::key("model-oauth-unofficial-notice"));
    }
    lines.push(UiText::key(spec.storage_key));
    if let Some(env_name) = spec.client_id_env {
        lines.push(UiText::with_args(
            "model-oauth-client-id-env",
            [("env", env_name)],
        ));
    }
    lines
}

pub(super) fn oauth_rows(login: &OAuthLoginState) -> Vec<Row> {
    match &login.stage {
        OAuthStage::Starting => vec![Row::key("model-oauth-cancel", Action::Back)],
        OAuthStage::Waiting { .. } if !login.manual => vec![
            Row::key("model-oauth-open-browser", Action::OpenOAuthUrl),
            Row::key("model-oauth-copy-url", Action::CopyOAuthUrl),
            Row::key("model-oauth-manual-mode", Action::ToggleOAuthManual),
            Row::key("model-oauth-cancel", Action::Back),
        ],
        OAuthStage::Waiting { .. } => vec![
            Row::field(
                "model-oauth-callback",
                FormField::OAuthCallback,
                &login.callback,
            ),
            Row::key("model-oauth-submit-callback", Action::SubmitOAuthCallback),
            Row::key("model-oauth-copy-url", Action::CopyOAuthUrl),
            Row::key("model-oauth-open-browser", Action::OpenOAuthUrl),
            Row::key("model-oauth-cancel", Action::Back),
        ],
        OAuthStage::DeviceCode { .. } => vec![
            Row::key("model-oauth-open-browser", Action::OpenOAuthUrl),
            Row::key("model-oauth-copy-code", Action::CopyOAuthCode),
            Row::key("model-oauth-copy-url", Action::CopyOAuthUrl),
            Row::key("model-oauth-cancel", Action::Back),
        ],
        OAuthStage::Failed(_) => vec![
            Row::key("model-retry", Action::RetryOAuth),
            Row::key("model-back", Action::Back),
        ],
    }
}

pub(super) fn oauth_context(login: &OAuthLoginState) -> Vec<UiText> {
    let mut lines = Vec::new();
    if let Some(spec) = login.target.spec()
        && spec.unofficial
    {
        lines.push(UiText::key("model-oauth-unofficial-notice"));
    }
    match &login.stage {
        OAuthStage::Starting => lines.push(UiText::key("model-oauth-starting")),
        OAuthStage::Waiting {
            auth_url,
            browser_opened,
        } => {
            if login.manual {
                lines.push(UiText::key("model-oauth-waiting-manual"));
                if !*browser_opened {
                    lines.push(UiText::from(auth_url.as_str()));
                } else if let Some(uri) = extract_redirect_uri(auth_url) {
                    lines.push(UiText::with_args("model-oauth-listening", [("uri", uri)]));
                }
                if let Some(hint) = callback_input_hint(login.callback.buffer.as_str()) {
                    lines.push(UiText::key(hint));
                }
            } else {
                lines.push(UiText::key("model-oauth-waiting-browser"));
                if let Some(uri) = extract_redirect_uri(auth_url) {
                    lines.push(UiText::with_args("model-oauth-listening", [("uri", uri)]));
                }
                lines.push(UiText::key("model-oauth-waiting-tip"));
            }
        }
        OAuthStage::DeviceCode {
            verification_uri,
            user_code,
            browser_opened,
            expires_in_secs,
        } => {
            lines.push(UiText::key(if *browser_opened {
                "model-oauth-device-opened"
            } else {
                "model-oauth-device-manual"
            }));
            lines.push(UiText::with_args(
                "model-oauth-device-code",
                [("code", user_code.clone())],
            ));
            lines.push(UiText::with_args(
                "model-oauth-device-url",
                [("url", verification_uri.clone())],
            ));
            let minutes = expires_in_secs.div_ceil(60);
            lines.push(UiText::with_args(
                "model-oauth-device-waiting",
                [("minutes", minutes.to_string())],
            ));
        }
        OAuthStage::Failed(error) => lines.push(UiText::with_args(
            "model-oauth-failed",
            [("error", error.clone())],
        )),
    }
    lines
}

fn extract_redirect_uri(auth_url: &str) -> Option<String> {
    let parsed = url::Url::parse(auth_url).ok()?;
    parsed
        .query_pairs()
        .find(|(k, _)| k == "redirect_uri" || k == "callback_url")
        .map(|(_, v)| v.into_owned())
        .filter(|v| !v.is_empty())
}

fn callback_input_hint(raw: &str) -> Option<&'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(trimmed).ok()?;
    let mut has_code = false;
    let mut has_error = false;
    for (k, v) in parsed.query_pairs() {
        if v.is_empty() {
            continue;
        }
        match k.as_ref() {
            "code" => has_code = true,
            "error" => has_error = true,
            _ => {}
        }
    }
    if has_error {
        Some("model-oauth-callback-error-detected")
    } else if has_code {
        Some("model-oauth-callback-detected")
    } else {
        None
    }
}
