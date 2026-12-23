//! Register built-in tools and share argument parsing and path resolution.

mod descriptors;
mod discover_tools;
pub(crate) mod filesystem;
pub(crate) mod shell;
pub(crate) mod skill_read;
pub(crate) mod web_search;

use std::path::{Path, PathBuf};

use schemars::JsonSchema as SchemarsJsonSchema;
use serde::de::DeserializeOwned;
use vela_protocol::contracts::tool::ToolDescriptorSummary;
use vela_protocol::{JsonSchema, JsonValue, ModelFacingError};

use crate::registry::{ExtensionCatalog, ModeAToolRegistration};

/// Executable built-in Mode A tools entering the `Tool` registry.
pub(crate) fn registrations(
    catalog: ExtensionCatalog,
    shell_jobs: shell::ShellJobs,
) -> impl Iterator<Item = ModeAToolRegistration> {
    [
        shell::registration(shell_jobs),
        discover_tools::registration(catalog),
    ]
    .into_iter()
}

/// Non-Mode-A built-in descriptors owned by `Tool` for `Context` and `Policy`.
pub(crate) fn descriptor_registrations() -> Vec<ToolDescriptorSummary> {
    descriptors::registrations()
}

fn schema_for<T: SchemarsJsonSchema>() -> JsonSchema {
    let root = schemars::schema_for!(T);
    let value = serde_json::to_value(root)
        .unwrap_or_else(|_| JsonValue::Object(serde_json::Map::default()));
    JsonSchema::new(value)
}

fn parse_args<T: DeserializeOwned>(
    tool_name: &str,
    args: JsonValue,
) -> Result<T, ModelFacingError> {
    serde_json::from_value::<T>(args).map_err(|err| {
        ModelFacingError::invalid_tool_args(format!("invalid arguments for `{tool_name}`: {err}"))
    })
}

fn resolve_path(working_directory: &Path, raw_path: &str) -> Result<PathBuf, ModelFacingError> {
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(ModelFacingError::tool_exec_failed(
            "path must not be empty",
            false,
        ));
    }
    if trimmed.contains('\0') {
        return Err(ModelFacingError::tool_exec_failed(
            "path must not contain NUL bytes",
            false,
        ));
    }
    let candidate = Path::new(trimmed);
    let full = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        working_directory.join(candidate)
    };
    Ok(with_native_separators(full))
}

/// Tool messages echo the resolved path, so a relative `path` typed with the other platform's
/// separator (`dir/file` on Windows) is rewritten to keep the echo consistent with the rest of the
/// output. This cannot change meaning: Windows treats `/` as a separator of its own.
#[cfg(windows)]
fn with_native_separators(path: PathBuf) -> PathBuf {
    match path.to_str() {
        Some(text) => PathBuf::from(text.replace('/', "\\")),
        None => path,
    }
}

#[cfg(not(windows))]
fn with_native_separators(path: PathBuf) -> PathBuf {
    path
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use super::*;

    #[test]
    fn built_in_registrations_separate_executable_and_descriptor_channels() {
        let names: Vec<_> = registrations(ExtensionCatalog::default(), shell::ShellJobs::default())
            .map(|entry| entry.schema.name)
            .collect();
        assert_eq!(names, ["shell", "discover_tools"]);
        let descriptors: Vec<_> = descriptor_registrations()
            .into_iter()
            .map(|entry| entry.schema.name)
            .collect();
        assert!(descriptors.contains(&"delegate_task".to_owned()));
        assert!(descriptors.contains(&"activate_skill".to_owned()));
        assert!(descriptors.contains(&"discover_skills".to_owned()));
        assert!(descriptors.contains(&"read_skill_page".to_owned()));
        assert_eq!(
            descriptors.contains(&"files".to_owned()),
            vela_protocol::contracts::filesystem::FILESYSTEM_SUPPORTED
        );
        assert_eq!(
            descriptors.contains(&"edit".to_owned()),
            vela_protocol::contracts::filesystem::FILESYSTEM_SUPPORTED
        );
    }

    #[test]
    fn resolve_path_anchors_relative_paths_at_the_working_directory() -> Result<(), Box<dyn Error>>
    {
        let root = Path::new("workspace");
        let resolved = resolve_path(root, " a/b.txt ")?;
        assert_eq!(resolved, root.join("a").join("b.txt"));
        Ok(())
    }

    /// Windows accepts `/` inside a path, so the echo should read back as a plain Windows path
    /// instead of mixing separators halfway through.
    #[cfg(windows)]
    #[test]
    fn resolve_path_echoes_slash_separators_natively() -> Result<(), Box<dyn Error>> {
        let resolved = resolve_path(Path::new(r"C:\ws"), "a/b/c.txt")?;
        assert_eq!(resolved.display().to_string(), r"C:\ws\a\b\c.txt");
        Ok(())
    }
}
