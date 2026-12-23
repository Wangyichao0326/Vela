//! Resolve the exact test executable from Cargo's structured build output.

use std::env;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use crate::RunResult;

pub(super) fn compile(workspace: &Path) -> RunResult<PathBuf> {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    // Keep Cargo from replacing the running supervisor on Windows when dev features differ.
    let build_directory = workspace.join("target/core-e2e-build");
    let result = Command::new(cargo)
        .current_dir(workspace)
        .arg("test")
        .arg("--target-dir")
        .arg(build_directory)
        .args([
            "-p",
            "core-e2e",
            "--test",
            "e2e",
            "--no-run",
            "--message-format=json",
        ])
        .output()?;
    let json = String::from_utf8(result.stdout)?;
    let mut diagnostics = io::stderr().lock();
    diagnostics.write_all(&result.stderr)?;
    for message in messages(&json) {
        if message["reason"] == "compiler-message"
            && let Some(rendered) = message["message"]["rendered"].as_str()
        {
            diagnostics.write_all(rendered.as_bytes())?;
        }
    }
    if !result.status.success() {
        return Err(format!("cannot build the e2e test executable ({})", result.status).into());
    }
    executable(&json)
}

fn messages(json: &str) -> impl Iterator<Item = Value> + '_ {
    json.lines()
        .filter_map(|line| serde_json::from_str(line).ok())
}

fn executable(json: &str) -> RunResult<PathBuf> {
    let mut paths: Vec<_> = messages(json)
        .filter_map(|message| {
            let is_test = message["reason"] == "compiler-artifact"
                && message["target"]["name"] == "e2e"
                && message["target"]["kind"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind == "test"));
            is_test
                .then(|| message["executable"].as_str().map(PathBuf::from))
                .flatten()
        })
        .collect();
    paths.sort_unstable();
    paths.dedup();
    match paths.as_slice() {
        [path] => Ok(path.clone()),
        [] => Err("Cargo reported no executable for the e2e test target".into()),
        _ => Err("Cargo reported multiple executables for the e2e test target".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_only_the_e2e_test_artifact() -> RunResult<()> {
        let input = r#"
{"reason":"compiler-artifact","target":{"name":"e2e","kind":["bin"]},"executable":"wrong"}
{"reason":"compiler-artifact","target":{"name":"e2e","kind":["test"]},"executable":"target/debug/deps/e2e-1.exe"}
{"reason":"compiler-artifact","target":{"name":"another","kind":["test"]},"executable":"another"}
"#;
        assert_eq!(
            executable(input)?,
            PathBuf::from("target/debug/deps/e2e-1.exe")
        );
        assert!(executable("").is_err());
        Ok(())
    }
}
