//! Runs installed Bash completion hooks with an explicit, inert command-line context.

use std::collections::BTreeMap;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use process_wrap::tokio::{CommandWrap, KillOnDrop, ProcessGroup};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

const SCRIPT: &str = include_str!("bash_completion.sh");
const MAX_OUTPUT_BYTES: u64 = 1024 * 1024;

pub(super) async fn complete(
    cwd: &Path,
    line: &str,
    words: &[&str],
) -> Option<BTreeMap<String, bool>> {
    complete_with_command(cwd, line, words, Command::new("bash")).await
}

async fn complete_with_command(
    cwd: &Path,
    line: &str,
    words: &[&str],
    mut command: Command,
) -> Option<BTreeMap<String, bool>> {
    // Hooks are trusted user/system code, but some interpret shell expansions.
    // Only send literal words. The draft is never used as a shell program.
    if words.len() < 2 || !literal_word(line) {
        return None;
    }

    let (words, word_head) = readline_words(words);
    let (word_head, active_prefix) = word_head.map_or((String::new(), String::new()), |head| {
        let (_, head) = super::read_word(head);
        let (_, suffix) = super::read_word(words.last().copied().unwrap_or(""));
        (head, suffix)
    });

    command
        .args([
            "--noprofile",
            "--norc",
            "-c",
            SCRIPT,
            "vela-completion",
            line,
        ])
        .args(words)
        .env_remove("BASH_ENV")
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());

    let mut wrap = CommandWrap::from(command);
    wrap.wrap(ProcessGroup::leader()).wrap(KillOnDrop);
    let mut child = wrap.spawn().ok()?;
    let stdout = child.stdout().take()?;
    let mut bytes = Vec::new();
    let status = tokio::time::timeout(Duration::from_millis(900), async {
        stdout
            .take(MAX_OUTPUT_BYTES)
            .read_to_end(&mut bytes)
            .await?;
        child.wait().await
    })
    .await
    .ok()?
    .ok()?;
    if !status.success() || bytes.len() as u64 >= MAX_OUTPUT_BYTES {
        return None;
    }

    let bytes = bytes
        .strip_prefix(b"vela-completion\0")?
        .strip_suffix(b"\0")
        .unwrap_or(b"");
    let matches = bytes.split(|&byte| byte == 0).collect::<Vec<_>>();
    Some(
        matches
            .as_chunks::<2>()
            .0
            .iter()
            .filter_map(|pair| {
                let word = std::str::from_utf8(pair[1]).ok()?;
                if word.is_empty() || word.chars().any(char::is_control) {
                    return None;
                }
                let value = if word_head.is_empty() || word.starts_with(&word_head) {
                    word.to_owned()
                } else if word.starts_with(&active_prefix)
                    && !(active_prefix.is_empty() && word.starts_with('-'))
                {
                    format!("{word_head}{word}")
                } else {
                    return None;
                };
                Some((value, pair[0] == b"space"))
            })
            .collect(),
    )
}

fn readline_words<'a>(words: &[&'a str]) -> (Vec<&'a str>, Option<&'a str>) {
    let mut result = Vec::new();
    let mut head = None;
    for (i, word) in words.iter().copied().enumerate() {
        let mut start = 0;
        let mut quoted = None;
        let mut chars = word.char_indices();
        if i > 0 {
            while let Some((byte, ch)) = chars.next() {
                match (quoted, ch) {
                    (Some(quote), ch) if quote == ch => quoted = None,
                    (None, '\'' | '"') => quoted = Some(ch),
                    (None | Some('"'), '\\') => {
                        chars.next();
                    }
                    (None, '=' | ':') => {
                        if byte > start {
                            result.push(&word[start..byte]);
                        }
                        start = byte + 1;
                        result.push(&word[byte..start]);
                    }
                    _ => {}
                }
            }
        }
        let is_current = i + 1 == words.len();
        if start < word.len() || is_current {
            result.push(&word[start..]);
        }
        if is_current && start != 0 {
            head = Some(&word[..start]);
        }
    }
    (result, head)
}

fn literal_word(word: &str) -> bool {
    word.chars()
        .all(|ch| ch.is_alphanumeric() || "_-./@=:+,%~ '\t\"\\".contains(ch))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn invokes_registered_completion_with_option_value_context()
    -> Result<(), Box<dyn std::error::Error>> {
        if Command::new("bash")
            .arg("--version")
            .output()
            .await
            .is_err()
        {
            return Ok(());
        }
        let root = tempfile::tempdir()?;
        let dir = root.path().join("share/bash-completion");
        std::fs::create_dir_all(&dir)?;
        std::fs::write(
            dir.join("bash_completion"),
            r"
_foo() {
    [[ $1 == foo && $2 == au && $3 == '=' && $COMP_CWORD == 4 ]] || return
    [[ $COMP_LINE == 'foo test --color=au' && $COMP_POINT == 19 ]] || return
    COMPREPLY=(auto)
}
complete -F _foo foo
complete -o nospace -W '--color=' options
",
        )?;
        let run = |line, words| {
            let mut cmd = Command::new("bash");
            cmd.env("BASH_COMPLETION_INSTALL_ROOT", root.path());
            complete_with_command(root.path(), line, words, cmd)
        };
        let result = run("foo test --color=au", &["foo", "test", "--color=au"]).await;
        assert_eq!(
            result,
            Some(BTreeMap::from([("--color=auto".to_owned(), true)]))
        );
        let result = run("options --col", &["options", "--col"]).await;
        assert_eq!(
            result,
            Some(BTreeMap::from([("--color=".to_owned(), false)]))
        );
        let result = run("foo $(touch ran)", &["foo", "$(touch ran)"]).await;
        assert!(result.is_none());
        assert!(!root.path().join("ran").exists());
        Ok(())
    }
}
