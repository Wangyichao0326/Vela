//! Recognizes commands that need the terminal while an inline shell is running.

use std::path::Path;

use super::completion::read_word;

/// Returns whether a shell command needs to run in the foreground terminal for sudo.
pub(crate) fn needs_terminal(script: &str) -> bool {
    sudo_positions(script).next().is_some()
}

#[cfg(unix)]
pub(crate) fn askpass_command(script: &str) -> Option<String> {
    // Here-doc bodies are literal data. Keep the original shell path for those scripts.
    if script.contains("<<") {
        return None;
    }
    let mut result = String::new();
    let mut copied = 0;
    for end in sudo_positions(script) {
        if uses_explicit_password_mode(&script[end..]) {
            return None;
        }
        result.push_str(&script[copied..end]);
        result.push_str(" -A");
        copied = end;
    }
    if copied == 0 {
        return None;
    }
    result.push_str(&script[copied..]);
    Some(result)
}

#[cfg(unix)]
fn uses_explicit_password_mode(mut args: &str) -> bool {
    loop {
        args = args.trim_start_matches([' ', '\t']);
        let (len, arg) = read_word(args);
        args = &args[len..];
        if !arg.starts_with('-') || matches!(arg.as_str(), "-" | "--") {
            return false;
        }
        if arg.starts_with("--") {
            let (name, value) = arg
                .split_once('=')
                .map_or((arg.as_str(), None), |(name, value)| (name, Some(value)));
            match name {
                "--stdin" | "--askpass" | "--non-interactive" => return true,
                "--chdir" | "--chroot" | "--close-from" | "--group" | "--host" | "--other-user"
                | "--prompt" | "--role" | "--type" | "--user" | "--command-timeout"
                    if value.is_none() =>
                {
                    args = args.trim_start_matches([' ', '\t']);
                    let (len, _) = read_word(args);
                    args = &args[len..];
                }
                _ => {}
            }
        } else {
            for (i, flag) in arg[1..].char_indices() {
                match flag {
                    'S' | 'A' | 'n' => return true,
                    'C' | 'D' | 'g' | 'h' | 'p' | 'R' | 'r' | 'T' | 't' | 'U' | 'u' => {
                        if i + 2 == arg.len() {
                            args = args.trim_start_matches([' ', '\t']);
                            let (len, _) = read_word(args);
                            args = &args[len..];
                        }
                        break;
                    }
                    _ => {}
                }
            }
        }
    }
}

fn sudo_positions(full_script: &str) -> impl Iterator<Item = usize> + '_ {
    let mut script = full_script;
    let mut at_command = true;
    std::iter::from_fn(move || {
        while !script.is_empty() {
            script = script.trim_start_matches([' ', '\t', '\r']);
            let Some(ch) = script.chars().next() else {
                break;
            };
            match ch {
                '#' => {
                    script = script.find('\n').map_or("", |end| &script[end..]);
                }
                '|' | '&' | ';' | '(' | ')' | '\n' => {
                    at_command = true;
                    script = &script[1..];
                }
                _ => {
                    let (len, word) = read_word(script);
                    if len == 0 {
                        script = &script[ch.len_utf8()..];
                        continue;
                    }
                    script = &script[len..];
                    if at_command {
                        let program = Path::new(&word).file_name().and_then(|s| s.to_str());
                        if program == Some("sudo")
                            || (cfg!(windows)
                                && program.is_some_and(|s| {
                                    s.eq_ignore_ascii_case("sudo")
                                        || s.eq_ignore_ascii_case("sudo.exe")
                                }))
                        {
                            at_command = false;
                            return Some(full_script.len() - script.len());
                        }
                        at_command = matches!(
                            word.as_str(),
                            "command"
                                | "exec"
                                | "env"
                                | "if"
                                | "then"
                                | "elif"
                                | "else"
                                | "do"
                                | "!"
                                | "{"
                                | "--"
                        ) || is_shell_assignment(&word);
                    }
                }
            }
        }
        None
    })
}

fn is_shell_assignment(word: &str) -> bool {
    let Some((name, _)) = word.split_once('=') else {
        return false;
    };
    let mut chars = name.bytes();
    chars
        .next()
        .is_some_and(|ch| ch.is_ascii_alphabetic() || ch == b'_')
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == b'_')
}

#[cfg(test)]
mod tests {
    use super::needs_terminal;

    #[cfg(unix)]
    #[test]
    fn inserts_askpass_at_shell_command_positions() {
        use super::askpass_command;

        assert_eq!(
            askpass_command("echo sudo && /usr/bin/sudo -p 'Password:' apt update | sudo tee out")
                .as_deref(),
            Some("echo sudo && /usr/bin/sudo -A -p 'Password:' apt update | sudo -A tee out"),
        );
        for command in [
            "sudo -S id",
            "sudo -p 'Password:' -S id",
            "sudo --non-interactive id",
            "sudo -A id",
            "sudo tee <<EOF",
        ] {
            assert!(askpass_command(command).is_none(), "{command}");
        }
    }

    #[test]
    fn sudo_commands_request_a_terminal() {
        for command in [
            "sudo -v",
            "/usr/bin/sudo id",
            "echo ready && sudo id",
            "env FOO=bar sudo id",
            "command sudo id",
        ] {
            assert!(needs_terminal(command), "{command}");
        }
        for command in [
            "echo sudo",
            "echo 'sudo id'",
            "# sudo id",
            "sudoer id",
            "cd sudo",
        ] {
            assert!(!needs_terminal(command), "{command}");
        }
    }
}
