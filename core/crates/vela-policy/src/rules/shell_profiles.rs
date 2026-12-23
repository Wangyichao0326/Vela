//! Classify a single invocation. Boundary and redirection checks are independent.
use std::path::Path;

mod filesystem;
mod git;
mod network;

use super::risk::Risk;
use super::shell::has_remote_target;
use filesystem::{deletion, find};
use git::git;
use network::{download, infrastructure};

pub(super) fn classify(tokens: &[String], cwd: &Path, workspace: &Path) -> Risk {
    let Some((exe, args)) = tokens.split_first() else {
        return Risk::EDIT;
    };
    let base = Path::new(exe)
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or(exe);
    let name = if cfg!(windows) {
        base.to_ascii_lowercase()
    } else {
        base.to_owned()
    };
    let command = if cfg!(windows) {
        name.strip_suffix(".exe").unwrap_or(&name)
    } else {
        &name
    };
    let mut risk = match command {
        "git" => git(args, cwd),
        "rm" | "rmdir" | "remove-item" | "del" => deletion(command, args, cwd, workspace),
        "find" => find(args, cwd, workspace),
        "cargo" | "npm" | "pnpm" | "yarn" | "bun" | "pip" | "pip3" | "uv" | "go" | "dotnet" => {
            package(command, args, cwd)
        }
        "curl" | "wget" | "invoke-webrequest" | "iwr" => download(command, args),
        "sudo" | "su" | "doas" | "apt" | "apt-get" | "dnf" | "yum" | "pacman" | "winget"
        | "choco" => Risk::SYSTEM,
        "brew" | "scoop" | "chmod" | "chown" | "kill" | "pkill" | "dd" => Risk::GLOBAL,
        "ssh" | "scp" | "sftp" | "rsync" | "nc" | "ncat" | "netcat" | "ftp" | "telnet"
        | "invoke-restmethod" | "irm" | "aria2c" | "fetch" => Risk::REMOTE,
        "ping" | "ping6" | "dig" | "host" | "nslookup" | "traceroute" => Risk::DOWNLOAD,
        "kubectl" | "terraform" | "helm" | "docker" | "podman" => infrastructure(args),
        "cp" | "mv" | "mkdir" | "touch" | "tee" | "copy-item" | "move-item" | "set-content" => {
            Risk::EDIT
        }
        "sed" => sed(args),
        "awk" | "xargs" | "eval" | "exec" | "env" | "source" | "." | "iex"
        | "invoke-expression" => script(command, args, cwd),
        _ if is_interpreter(command) => script(command, args, cwd),
        _ => local(command, args),
    };
    if command == "git" && args.iter().any(|s| s.contains('@') && s.contains(':')) {
        risk.include(Risk::REMOTE);
    }
    if exe != base && risk == Risk::READ {
        // A project executable with a familiar basename is still project code.
        risk = Risk::BUILD;
    }
    if tokens.iter().any(|s| has_remote_target(s))
        && !matches!(
            command,
            "echo" | "printf" | "write-output" | "curl" | "wget" | "iwr" | "invoke-webrequest"
        )
        && !(command == "git"
            && risk == Risk::DOWNLOAD
            && !args.iter().any(|s| s.contains(['@', '?', '#'])))
    {
        risk.include(Risk::REMOTE);
    }
    risk
}

fn local(command: &str, args: &[String]) -> Risk {
    match command {
        "rg" if args
            .iter()
            .any(|s| s.starts_with("--pre") && !s.starts_with("--pretty")) =>
        {
            Risk::DYNAMIC
        }
        "ls" | "pwd" | "cd" | "cat" | "head" | "tail" | "wc" | "rg" | "grep" | "du" | "df"
        | "stat" | "which" | "where" | "uname" | "whoami" | "id" | "echo" | "true" | "false"
        | "basename" | "dirname" | "realpath" | "readlink" => Risk::READ,
        "tree" | "sort"
            if !args.iter().any(|a| {
                a.starts_with("-o")
                    || a.starts_with("--output")
                    || a.starts_with("--compress-program")
            }) =>
        {
            Risk::READ
        }
        "printf" if !args.iter().any(|s| s == "-v") => Risk::READ,
        "rustc" | "rustup" | "cmake" | "make" | "ninja" | "java" | "gcc" | "clang"
            if info_only(args) =>
        {
            Risk::READ
        }
        "get-childitem" | "get-content" | "select-string" | "select-object" | "format-table"
        | "write-output" | "set-location" | "get-location" | "sl"
            if cfg!(windows) =>
        {
            Risk::READ
        }
        _ => Risk::BUILD,
    }
}

fn info_only(args: &[String]) -> bool {
    matches!(args, [opt] if matches!(opt.as_str(), "--version" | "-V" | "--help"))
}

fn short_flag(arg: &str, flag: char) -> bool {
    arg.starts_with('-') && !arg.starts_with("--") && arg.contains(flag)
}

fn package(command: &str, args: &[String], cwd: &Path) -> Risk {
    let has = |names: &[&str]| args.iter().any(|s| names.contains(&s.as_str()));
    if has(&["publish", "unpublish", "yank", "deploy"]) {
        return Risk::PUBLISH;
    }
    if has(&["--global", "-g", "--system", "--user", "--prefix", "--root"])
        || args
            .iter()
            .any(|s| s.starts_with("--prefix=") || s.starts_with("--root="))
    {
        return Risk::GLOBAL;
    }
    if has(&["login", "logout", "owner", "audit"]) {
        return Risk::REMOTE;
    }
    let first = args.first().map_or("", String::as_str);
    match (command, first) {
        (_, _) if info_only(args) => Risk::READ,
        ("cargo", "fmt") if has(&["--check"]) => Risk::READ,
        ("cargo", "install" | "uninstall") | ("go", "install") => Risk::GLOBAL,
        ("pip" | "pip3", "install" | "uninstall") if !in_venv(cwd) => Risk::GLOBAL,
        ("npm" | "pnpm" | "yarn", "ls" | "list" | "view" | "info" | "search")
        | ("pip" | "pip3", "list" | "show" | "freeze")
        | ("cargo", "search" | "info")
        | ("go", "version") => Risk::READ,
        (_, "install" | "add" | "i" | "ci" | "fetch" | "restore" | "get" | "sync" | "mod") => {
            Risk::DOWNLOAD
        }
        _ => Risk::BUILD,
    }
}

fn in_venv(cwd: &Path) -> bool {
    std::env::var_os("VIRTUAL_ENV").is_some_and(|root| {
        Path::new(&root).starts_with(cwd) && Path::new(&root).join("pyvenv.cfg").is_file()
    })
}

pub(super) fn is_interpreter(command: &str) -> bool {
    matches!(
        command,
        "sh" | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "ksh"
            | "cmd"
            | "pwsh"
            | "powershell"
            | "python"
            | "python3"
            | "py"
            | "node"
            | "ruby"
            | "perl"
            | "php"
    )
}

fn sed(args: &[String]) -> Risk {
    let [flag, expression, files @ ..] = args else {
        return Risk::DYNAMIC;
    };
    if files.iter().any(|file| file.starts_with('-')) {
        return Risk::DYNAMIC;
    }
    match flag.as_str() {
        "-n" if expression.ends_with('p')
            && expression.chars().all(|c| "0123456789,$p".contains(c)) =>
        {
            Risk::READ
        }
        "-i" if expression.starts_with("s/")
            && expression.matches('/').count() == 3
            && expression
                .rsplit('/')
                .next()
                .is_some_and(|flags| flags.chars().all(|c| "giIp".contains(c)))
            && !expression.contains([';', '\n']) =>
        {
            Risk::EDIT
        }
        _ => Risk::DYNAMIC,
    }
}

fn script(command: &str, args: &[String], cwd: &Path) -> Risk {
    if is_interpreter(command) && info_only(args) {
        return Risk::READ;
    }
    match (command, args) {
        ("awk", [expr, files @ ..])
            if files.iter().all(|file| !file.starts_with('-'))
                && expr.starts_with("{print ")
                && expr.ends_with('}')
                && expr
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "{} $, ".contains(c)) =>
        {
            return Risk::READ;
        }
        ("python" | "python3", [flag, module, rest @ ..]) if flag == "-m" && module == "pip" => {
            return package("pip", rest, cwd);
        }
        _ => {}
    }
    if is_interpreter(command)
        && args
            .first()
            .is_some_and(|s| !s.starts_with(['-', '/']) && s.contains('.'))
    {
        return Risk::BUILD;
    }
    Risk::DYNAMIC
}
