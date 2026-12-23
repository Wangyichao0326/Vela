//! System prompt file path-boundary enforcement and text assembly.

use std::path::{Component, Path, PathBuf};

use vela_protocol::contracts::config::ConfigReloadError;

use super::merge::{MergedProfile, PromptFileOrigin, reload_err};

pub(crate) fn resolve_system_prompt(
    name: &str,
    raw: &MergedProfile,
    working_directory: Option<&Path>,
) -> Result<(String, Option<PathBuf>), ConfigReloadError> {
    let file_part = match raw.system_prompt_file.as_ref() {
        Some(origin) => Some(read_prompt_file(name, origin, working_directory)?),
        None => None,
    };

    let combined = match (file_part.as_ref(), raw.system_prompt.as_deref()) {
        (Some((_, file_text)), Some(inline)) => format!("{file_text}\n\n{inline}"),
        (Some((_, file_text)), None) => file_text.clone(),
        (None, Some(inline)) => inline.to_owned(),
        (None, None) => String::new(),
    };
    Ok((combined, file_part.map(|(path, _)| path)))
}

fn read_prompt_file(
    profile_name: &str,
    origin: &PromptFileOrigin,
    working_directory: Option<&Path>,
) -> Result<(PathBuf, String), ConfigReloadError> {
    let location = format!("profiles.{profile_name}.system_prompt_file");
    let resolved = if origin.path.is_relative() {
        let Some(base) = origin.base_dir.as_ref() else {
            return Err(reload_err(
                &location,
                "relative system_prompt_file requires a base config directory",
            ));
        };
        if contains_parent_escape(&origin.path) && !origin.is_project {
            return Err(reload_err(
                &location,
                "relative system_prompt_file cannot traverse outside config directory",
            ));
        }
        base.join(&origin.path)
    } else {
        origin.path.clone()
    };

    let canon_file = std::fs::canonicalize(&resolved).map_err(|err| {
        reload_err(
            &location,
            format!("failed to access `{}`: {err}", resolved.display()),
        )
    })?;

    if origin.is_project {
        let ws = working_directory.ok_or_else(|| {
            reload_err(&location, "project prompt file requires working_directory")
        })?;
        let canon_ws = std::fs::canonicalize(ws)
            .map_err(|err| reload_err(&location, format!("invalid working_directory: {err}")))?;
        if !canon_file.starts_with(&canon_ws) {
            return Err(reload_err(
                &location,
                "project system_prompt_file must not escape workspace root",
            ));
        }
    } else if origin.path.is_relative()
        && let Some(base) = origin.base_dir.as_ref()
    {
        let canon_base = std::fs::canonicalize(base)
            .map_err(|err| reload_err(&location, format!("invalid config directory: {err}")))?;
        if !canon_file.starts_with(&canon_base) {
            return Err(reload_err(
                &location,
                "relative system_prompt_file escaped config directory",
            ));
        }
    }

    let text = std::fs::read_to_string(&canon_file).map_err(|err| {
        reload_err(
            &location,
            format!(
                "failed to read UTF-8 prompt file `{}`: {err}",
                canon_file.display()
            ),
        )
    })?;
    Ok((canon_file, text))
}

fn contains_parent_escape(path: &Path) -> bool {
    let mut depth: i32 = 0;
    for comp in path.components() {
        match comp {
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return true;
                }
            }
            Component::Normal(_) => depth += 1,
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    false
}
