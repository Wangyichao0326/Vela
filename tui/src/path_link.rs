//! Local file and directory targets shared by the renderer and the host.

use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::contracts::selection::PathLink;
use crate::state::config_sync::working_directory_walk;

/// Only explicit Markdown destinations are URL-decoded. A literal % in a tool
/// report or a code span is part of the file name.
pub(crate) fn markdown(dest: &str) -> Option<Arc<Path>> {
    if dest
        .get(..7)
        .is_some_and(|s| s.eq_ignore_ascii_case("file://"))
    {
        let url = url::Url::parse(dest).ok()?;
        if url.host().is_some() || url.query().is_some() {
            return None;
        }
        let path = url.to_file_path().ok()?;
        return literal(path.to_str()?);
    }
    let raw = dest.split(['#', '?']).next()?;
    let decoded = percent_encoding::percent_decode_str(raw)
        .decode_utf8()
        .ok()?;
    literal(without_location(&decoded))
}

/// Keep ordinary inline code (commands, identifiers and expressions) inert.
pub(crate) fn inline(code: &str) -> Option<Arc<Path>> {
    let name = without_location(code);
    if name.starts_with('-')
        || name.contains(['*', '?', '|', '<', '>', '"', '=', ';', '$'])
        || name.contains(" / ")
        || name.contains("::")
        || name.split_once(' ').is_some_and(|(word, rest)| {
            !word.contains(['/', '\\']) && (rest.contains(['/', '\\']) || rest.starts_with('-'))
        })
    {
        return None;
    }
    looks_like_inline_path(name)
        .then(|| literal(name))
        .flatten()
}

/// One linkable target inside an inline code span, with its byte range in the span.
pub(crate) struct InlinePath {
    pub(crate) bytes: Range<usize>,
    pub(crate) target: Arc<Path>,
}

/// Every linkable target in an inline code span.
///
/// A span may list several paths (`a.sh、b.md、c.md`). Separators are never
/// enumerated: any character a path cannot contain ends a token, so punctuation,
/// spaces, arrows and pipes all behave alike. Either every token is a path on its
/// own, or the whole span is a single path, or nothing is linked — a mixed span
/// such as `cargo run -p x` stays inert.
pub(crate) fn inline_links(code: &str) -> Vec<InlinePath> {
    let tokens = token_ranges(code);
    if tokens.len() > 1 {
        let links: Option<Vec<_>> = tokens
            .into_iter()
            .map(|bytes| {
                let target = inline(&code[bytes.clone()])?;
                Some(InlinePath { bytes, target })
            })
            .collect();
        if let Some(links) = links {
            return links;
        }
    }
    inline(code)
        .map(|target| InlinePath {
            bytes: 0..code.len(),
            target,
        })
        .into_iter()
        .collect()
}

/// Characters that can appear inside a path token; anything else separates tokens.
fn is_token_char(ch: char) -> bool {
    ch.is_alphanumeric()
        || matches!(
            ch,
            '.' | '_' | '-' | '+' | '/' | '\\' | '~' | '@' | ':' | '#'
        )
}

fn token_ranges(code: &str) -> Vec<Range<usize>> {
    let mut ranges = Vec::new();
    let mut start = None;
    for (index, ch) in code.char_indices() {
        if is_token_char(ch) {
            start.get_or_insert(index);
        } else if let Some(from) = start.take() {
            ranges.push(from..index);
        }
    }
    if let Some(from) = start {
        ranges.push(from..code.len());
    }
    ranges
}

fn looks_like_inline_path(name: &str) -> bool {
    let directory = name.ends_with('/') || name.ends_with('\\');
    let explicit_relative = name == "."
        || name == ".."
        || name.starts_with("./")
        || name.starts_with("../")
        || name.starts_with(".\\")
        || name.starts_with("..\\");
    if directory || explicit_relative {
        return true;
    }

    let basename = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let valid_start = basename
        .chars()
        .next()
        .is_some_and(|ch| ch.is_alphanumeric() || matches!(ch, '_' | '.'));
    if !valid_start {
        return false;
    }

    let known_file = KNOWN_FILENAMES.binary_search(&basename).is_ok();
    let has_extension = basename
        .rsplit_once('.')
        .is_some_and(|(stem, ext)| !stem.is_empty() && is_whitelisted_extension(ext));
    known_file || has_extension
}

const KNOWN_FILENAMES: &[&str] = &[
    ".babelrc",
    ".bashrc",
    ".browserslistrc",
    ".clang-format",
    ".clang-tidy",
    ".dockerignore",
    ".editorconfig",
    ".env",
    ".eslintignore",
    ".eslintrc",
    ".gitattributes",
    ".gitignore",
    ".gitmodules",
    ".htaccess",
    ".mailmap",
    ".npmignore",
    ".prettierignore",
    ".prettierrc",
    ".profile",
    ".stylelintrc",
    ".zshrc",
    "AUTHORS",
    "BUILD",
    "BUILD.bazel",
    "Brewfile",
    "CHANGELOG",
    "CONTRIBUTING",
    "COPYING",
    "Dockerfile",
    "Gemfile",
    "Jenkinsfile",
    "Justfile",
    "LICENSE",
    "MODULE.bazel",
    "Makefile",
    "NOTICE",
    "Procfile",
    "README",
    "Rakefile",
    "Vagrantfile",
    "WORKSPACE",
    "gradlew",
    "mvnw",
];

// Sorted lowercase ASCII file extensions across common engineering and content domains.
const WHITELISTED_EXTENSIONS: &[&str] = &[
    "3ds",
    "7z",
    "a",
    "aab",
    "aac",
    "accdb",
    "adb",
    "adoc",
    "ads",
    "ai",
    "aif",
    "aiff",
    "apk",
    "app",
    "appimage",
    "applescript",
    "arb",
    "arrow",
    "arw",
    "asc",
    "asciidoc",
    "asm",
    "ass",
    "astro",
    "avi",
    "avif",
    "avro",
    "avsc",
    "awk",
    "axf",
    "azw3",
    "bak",
    "bam",
    "bash",
    "bat",
    "bazel",
    "bed",
    "bib",
    "bin",
    "bit",
    "blend",
    "bmp",
    "brd",
    "bst",
    "bz2",
    "bzl",
    "c",
    "c++",
    "cabal",
    "capnp",
    "cbl",
    "cc",
    "cer",
    "cfg",
    "chm",
    "cif",
    "cjs",
    "clj",
    "cljc",
    "cljs",
    "cls",
    "cmake",
    "cmd",
    "cob",
    "comp",
    "conf",
    "config",
    "cpp",
    "cpuprofile",
    "cql",
    "cr2",
    "crate",
    "crt",
    "cs",
    "csh",
    "csproj",
    "csr",
    "css",
    "csv",
    "csx",
    "cts",
    "cue",
    "cxx",
    "cypher",
    "d",
    "dae",
    "dart",
    "dat",
    "db",
    "dbf",
    "ddl",
    "deb",
    "def",
    "der",
    "dhall",
    "di",
    "diff",
    "djvu",
    "dll",
    "dmg",
    "dml",
    "dng",
    "doc",
    "dockerfile",
    "docx",
    "dtd",
    "dwg",
    "dxf",
    "dylib",
    "ear",
    "edn",
    "egg",
    "ejs",
    "el",
    "elf",
    "elm",
    "entitlements",
    "env",
    "eot",
    "eps",
    "epub",
    "erb",
    "erl",
    "err",
    "ex",
    "exe",
    "exp",
    "exr",
    "exs",
    "f",
    "f03",
    "f08",
    "f77",
    "f90",
    "f95",
    "fa",
    "fasta",
    "fastq",
    "fbs",
    "fbx",
    "feather",
    "fish",
    "fits",
    "flac",
    "flatpak",
    "flv",
    "for",
    "fq",
    "frag",
    "fs",
    "fsi",
    "fsproj",
    "fsx",
    "gbr",
    "gem",
    "gemspec",
    "geojson",
    "geom",
    "ger",
    "gff",
    "gguf",
    "gif",
    "glb",
    "glsl",
    "gltf",
    "go",
    "gpg",
    "gpx",
    "gql",
    "gradle",
    "graphql",
    "groovy",
    "gtf",
    "gvy",
    "gz",
    "h",
    "h++",
    "h5",
    "haml",
    "handlebars",
    "hbs",
    "hcl",
    "hdf5",
    "hdr",
    "heapprofile",
    "heic",
    "heif",
    "hex",
    "hh",
    "hlsl",
    "hpp",
    "hrl",
    "hs",
    "htm",
    "html",
    "hxx",
    "icns",
    "ico",
    "iges",
    "igs",
    "img",
    "ini",
    "inl",
    "ino",
    "ipa",
    "ipp",
    "ipynb",
    "iso",
    "jade",
    "jar",
    "java",
    "jks",
    "jl",
    "jpeg",
    "jpg",
    "js",
    "json",
    "json5",
    "jsonc",
    "jsonl",
    "jsonnet",
    "jsx",
    "key",
    "keystore",
    "kicad_pcb",
    "kicad_pro",
    "kicad_sch",
    "kml",
    "kmz",
    "ko",
    "ksh",
    "kt",
    "kts",
    "ld",
    "lds",
    "less",
    "lhs",
    "lib",
    "libsonnet",
    "liquid",
    "lisp",
    "lnk",
    "lock",
    "log",
    "lsp",
    "ltx",
    "lua",
    "lz4",
    "m",
    "m3u8",
    "m4a",
    "m4v",
    "mak",
    "man",
    "map",
    "markdown",
    "mat",
    "md",
    "md5",
    "mdb",
    "mdx",
    "meson",
    "metal",
    "mid",
    "midi",
    "mk",
    "mkv",
    "ml",
    "mli",
    "mlx",
    "mm",
    "mobi",
    "mod",
    "mol",
    "mov",
    "mp3",
    "mp4",
    "mpeg",
    "mpg",
    "msi",
    "mts",
    "mustache",
    "nasm",
    "nc",
    "ndjson",
    "nef",
    "nim",
    "nims",
    "ninja",
    "nix",
    "njk",
    "npy",
    "npz",
    "nu",
    "numbers",
    "nupkg",
    "o",
    "obj",
    "odin",
    "odp",
    "ods",
    "odt",
    "oga",
    "ogg",
    "onnx",
    "opus",
    "orc",
    "org",
    "orig",
    "otf",
    "out",
    "p12",
    "pages",
    "parquet",
    "pas",
    "patch",
    "pbm",
    "pbxproj",
    "pcf",
    "pcss",
    "pdb",
    "pde",
    "pdf",
    "pem",
    "pfx",
    "pgm",
    "pgp",
    "phar",
    "php",
    "phtml",
    "pickle",
    "pid",
    "pkg",
    "pkl",
    "pl",
    "plist",
    "ply",
    "pm",
    "png",
    "pod",
    "podspec",
    "postcss",
    "pp",
    "ppm",
    "ppt",
    "pptx",
    "prisma",
    "prof",
    "properties",
    "props",
    "proto",
    "ps1",
    "psd",
    "psd1",
    "psm1",
    "psv",
    "pt",
    "pth",
    "pub",
    "pug",
    "purs",
    "pxd",
    "pxi",
    "py",
    "pyi",
    "pyw",
    "pyx",
    "qcow2",
    "qmd",
    "r",
    "rake",
    "raku",
    "rakumod",
    "rar",
    "raw",
    "rb",
    "rc",
    "rej",
    "resx",
    "rkt",
    "rlib",
    "rmd",
    "rockspec",
    "rpm",
    "rs",
    "rst",
    "rtf",
    "ru",
    "s",
    "safetensors",
    "sam",
    "sass",
    "sc",
    "scad",
    "scala",
    "sch",
    "scm",
    "scss",
    "sdc",
    "sdf",
    "sed",
    "sh",
    "sha256",
    "sha512",
    "shp",
    "sig",
    "slim",
    "sln",
    "slnx",
    "snap",
    "so",
    "sock",
    "sql",
    "sqlite",
    "sqlite3",
    "srt",
    "ss",
    "step",
    "stl",
    "storyboard",
    "stp",
    "sty",
    "styl",
    "sub",
    "sum",
    "sv",
    "svelte",
    "svg",
    "svh",
    "swift",
    "t",
    "tar",
    "targets",
    "tbz2",
    "tcl",
    "tcsh",
    "tesc",
    "tese",
    "tex",
    "text",
    "tf",
    "tfstate",
    "tfvars",
    "tga",
    "tgz",
    "thrift",
    "tif",
    "tiff",
    "tmp",
    "toml",
    "tpp",
    "trace",
    "ts",
    "tsv",
    "tsx",
    "ttf",
    "twig",
    "txt",
    "txz",
    "typ",
    "tzst",
    "ucf",
    "uf2",
    "usd",
    "usda",
    "usdc",
    "usdz",
    "v",
    "vb",
    "vbproj",
    "vcf",
    "vdi",
    "vert",
    "vh",
    "vhd",
    "vhdl",
    "vmdk",
    "vsix",
    "vtt",
    "vue",
    "war",
    "wasm",
    "wat",
    "wav",
    "webm",
    "webmanifest",
    "webp",
    "wgsl",
    "whl",
    "wiki",
    "wma",
    "wmv",
    "woff",
    "woff2",
    "work",
    "xaml",
    "xcconfig",
    "xcf",
    "xcodeproj",
    "xcworkspace",
    "xdc",
    "xhtml",
    "xib",
    "xls",
    "xlsx",
    "xml",
    "xsd",
    "xsl",
    "xslt",
    "xyz",
    "xz",
    "yaml",
    "yml",
    "zig",
    "zip",
    "zon",
    "zsh",
    "zst",
];

fn is_whitelisted_extension(ext: &str) -> bool {
    if ext.is_empty() || ext.len() > 16 || !ext.is_ascii() {
        return false;
    }
    let mut buf = [0u8; 16];
    for (dst, &src) in buf.iter_mut().zip(ext.as_bytes()) {
        *dst = src.to_ascii_lowercase();
    }
    let lower = std::str::from_utf8(&buf[..ext.len()]).unwrap_or("");
    WHITELISTED_EXTENSIONS.binary_search(&lower).is_ok()
}

fn without_location(mut path: &str) -> &str {
    path = path.trim_end_matches(|ch| {
        matches!(
            ch,
            ',' | '，' | '、' | '。' | ';' | '；' | ')' | '）' | ']' | '】' | '}'
        )
    });
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let location = |s: &str| {
        digits(s)
            || s.split_once('-')
                .is_some_and(|(start, end)| digits(start) && digits(end))
    };
    if let Some((base, line)) = path.rsplit_once("#L")
        && digits(line)
    {
        return base;
    }
    for _ in 0..2 {
        if let Some((base, n)) = path.rsplit_once(':')
            && location(n)
        {
            path = base;
        } else {
            break;
        }
    }
    path
}

/// Never interpret URI schemes, network shares or device paths as local files.
pub(crate) fn literal(name: &str) -> Option<Arc<Path>> {
    let path = Path::new(name);
    let drive = cfg!(windows) && path.is_absolute() && name.as_bytes().get(1) == Some(&b':');
    if name.is_empty()
        || name.trim() != name
        || name.chars().any(char::is_control)
        || name.starts_with("//")
        || name.starts_with("/\\")
        || name.starts_with('\\')
        || (path.has_root() && !path.is_absolute())
        || name[if drive { 2 } else { 0 }..].contains(':')
        || name.starts_with("~/")
    {
        return None;
    }
    Some(Arc::from(path))
}

pub(crate) fn is_ssh() -> bool {
    ["SSH_CLIENT", "SSH_CONNECTION", "SSH_TTY"]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
}

/// Failure reported after a user explicitly activates a local path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PathOpenError {
    /// No accessible target was found.
    Unavailable,
    /// The target is not eligible for a desktop launch.
    Restricted,
    /// The desktop could not open the validated path.
    Launcher,
}

fn restricted_file(extension: &str) -> bool {
    const BLOCKED: &[&str] = &[
        "exe",
        "com",
        "cmd",
        "bat",
        "msi",
        "msp",
        "mst",
        "scr",
        "cpl",
        "dll",
        "lnk",
        "url",
        "pif",
        "hta",
        "vbs",
        "vbe",
        "wsf",
        "wsh",
        "jse",
        "ps1",
        "psm1",
        "reg",
        "msc",
        "scf",
        "application",
        "gadget",
        "jar",
        "command",
        "scpt",
        "applescript",
        "desktop",
        "sh",
        "bash",
        "zsh",
        "fish",
        "appimage",
        "pkg",
        "dmg",
    ];
    BLOCKED.contains(&extension)
        || (cfg!(windows) && matches!(extension, "js" | "py" | "pyw" | "pl" | "rb" | "ahk"))
}

/// Resolve and check the actual target just before handing it to the desktop.
/// In particular a symlink named like a document must not launch a program.
fn checked_target(path: &Path) -> Result<PathBuf, PathOpenError> {
    use PathOpenError::{Restricted, Unavailable};
    // The session directory supplied to `vela -w` can itself be relative.
    // Always hand the resulting absolute path to the desktop.
    let target = dunce::canonicalize(path).map_err(|_| Unavailable)?;
    literal(target.to_str().ok_or(Restricted)?).ok_or(Restricted)?;
    let meta = target.metadata().map_err(|_| Unavailable)?;
    let extension = target
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    if matches!(
        extension.as_str(),
        "app" | "workflow" | "action" | "service" | "prefpane" | "bundle"
    ) {
        return Err(Restricted);
    }
    if meta.is_dir() {
        return Ok(target);
    }
    if !meta.is_file() || restricted_file(&extension) {
        return Err(Restricted);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o111 != 0 {
            return Err(Restricted);
        }
    }
    Ok(target)
}

#[derive(Debug, PartialEq, Eq)]
enum Resolution {
    Target(PathBuf),
    Choose(FileChoices),
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct FileChoices {
    pub root: PathBuf,
    pub paths: Vec<String>,
}

fn resolve(link: &PathLink) -> Result<Resolution, PathOpenError> {
    // A broken symlink, permission error or restricted target must not redirect
    // a click to a different file with the same name.
    if let PathLink::WorkspaceFile(path) = link
        && let Err(error) = path.symlink_metadata()
        && error.kind() == std::io::ErrorKind::NotFound
    {
        return workspace_files(path);
    }
    checked_target(link.path()).map(Resolution::Target)
}

fn workspace_files(path: &Path) -> Result<Resolution, PathOpenError> {
    use PathOpenError::{Restricted, Unavailable};
    let root = dunce::canonicalize(path.parent().ok_or(Unavailable)?).map_err(|_| Unavailable)?;
    let name = path.file_name().ok_or(Unavailable)?;
    // The @ index may be stale or truncated. Keep only exact filename matches.
    let mut paths = Vec::new();
    for entry in working_directory_walk(&root).flatten() {
        if !entry.file_type().is_some_and(|ty| ty.is_file())
            || !(entry.file_name() == name
                || (cfg!(windows) && entry.file_name().eq_ignore_ascii_case(name)))
        {
            continue;
        }
        let relative = entry.path().strip_prefix(&root).map_err(|_| Restricted)?;
        let relative = relative.to_str().ok_or(Restricted)?;
        if relative.chars().any(char::is_control) {
            return Err(Restricted);
        }
        paths.push(relative.replace(std::path::MAIN_SEPARATOR, "/"));
    }
    let relative = match paths.as_slice() {
        [] => return Err(Unavailable),
        [only] => only,
        _ => {
            paths.sort_unstable();
            return Ok(Resolution::Choose(FileChoices { root, paths }));
        }
    };
    let target = checked_target(&root.join(relative))?;
    if !target.starts_with(&root) || !target.is_file() {
        return Err(Restricted);
    }
    Ok(Resolution::Target(target))
}

pub(crate) fn open(link: &PathLink) -> Result<Option<FileChoices>, PathOpenError> {
    match resolve(link)? {
        Resolution::Choose(choices) => Ok(Some(choices)),
        Resolution::Target(target) => {
            launch_desktop_target(&target)?;
            Ok(None)
        }
    }
}

fn launch_desktop_target(target: &Path) -> Result<(), PathOpenError> {
    #[cfg(all(unix, not(target_os = "macos")))]
    if !is_wsl()
        && let Ok(handle) = tokio::runtime::Handle::try_current()
    {
        match spawn_detached_xdg_open(target, &handle) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return Err(PathOpenError::Launcher),
        }
    }
    opener::open(target).map_err(|_| PathOpenError::Launcher)
}

#[cfg(all(unix, not(target_os = "macos")))]
fn is_wsl() -> bool {
    std::env::var_os("WSL_DISTRO_NAME").is_some() || std::env::var_os("WSL_INTEROP").is_some()
}

/// Launch `xdg-open` in its own session so terminal-based desktop handlers
/// cannot inherit or hijack Vela's controlling `/dev/tty`.
#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_detached_xdg_open(target: &Path, handle: &tokio::runtime::Handle) -> std::io::Result<()> {
    spawn_detached_command(
        std::ffi::OsStr::new("xdg-open"),
        &[target.as_os_str()],
        handle,
    )
}

#[cfg(all(unix, not(target_os = "macos")))]
fn spawn_detached_command(
    program: &std::ffi::OsStr,
    args: &[&std::ffi::OsStr],
    handle: &tokio::runtime::Handle,
) -> std::io::Result<()> {
    use process_wrap::tokio::{CommandWrap, ProcessSession};
    use std::process::Stdio;

    let _guard = handle.enter();
    let mut wrap = CommandWrap::with_new(program, |command| {
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
    });
    wrap.wrap(ProcessSession);
    let mut child = wrap.spawn()?;
    handle.spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn link_destinations_are_local_and_code_paths_are_literal() {
        for target in [
            "https://example.org/src/lib.rs",
            "javascript:alert(1)",
            "ssh:user@example.org",
            "file://server/share/report.pdf",
            "//server/share",
            r"\\server\share",
            r"\\?\C:\tmp",
            "file%3Aevil",
            "%2F%2Fserver/share",
            "name%00.txt",
            "#anchor",
            "",
        ] {
            assert_eq!(markdown(target), None, "{target}");
        }
        for code in [
            "x + y",
            "cargo test",
            "foo::bar",
            "git diff src/lib.rs",
            "1.23",
            "https://example.org",
        ] {
            assert_eq!(inline(code), None, "{code}");
        }
        assert_eq!(
            markdown("docs/%E6%96%87%20a.pdf#page=2").as_deref(),
            Some(Path::new("docs/文 a.pdf"))
        );
        for (code, expected) in [
            ("docs/", "docs/"),
            ("src/main.rs:12:7", "src/main.rs"),
            ("src/lib.rs#L15", "src/lib.rs"),
            ("README.md", "README.md"),
            ("a%20b.md", "a%20b.md"),
            ("docs/文 件.md", "docs/文 件.md"),
        ] {
            assert_eq!(inline(code).as_deref(), Some(Path::new(expected)));
        }
    }

    #[test]
    fn inline_paths_reject_status_slugs_and_accept_explicit_shapes() {
        for code in [
            "reject/send_fail/timeout/mismatch/cycle_timeout/worker_fail",
            "a/b/c",
            "worker_fail",
            "!pulse.within_budget",
            "signal.timing.utc",
            "signal.timing.tick_10ms",
            "self.config.timeout",
            "foo.bar.baz",
            ".rs",
            ".json",
        ] {
            assert_eq!(inline(code), None, "{code}");
        }

        for code in [
            "src/Makefile",
            "src/worker.rs",
            "./worker",
            "../worker",
            "docs/",
            r"src\worker.rs",
            "clock/src/service.cpp:461-489、",
            ".gitignore",
            "README.MD",
            "design.kicad_pcb",
            "model.safetensors",
            "shader.wgsl",
            "infra.tf",
            "archive.tar.gz",
            "report.pdf",
            "image.PNG",
        ] {
            assert!(inline(code).is_some(), "{code}");
        }

        assert_eq!(
            inline("clock/src/service.cpp:461-489、").as_deref(),
            Some(Path::new("clock/src/service.cpp"))
        );
    }

    fn inline_targets(code: &str) -> Vec<(&str, String)> {
        inline_links(code)
            .into_iter()
            .map(|link| {
                (
                    &code[link.bytes],
                    link.target.to_string_lossy().into_owned(),
                )
            })
            .collect()
    }

    #[test]
    fn inline_code_lists_link_each_path() {
        assert_eq!(
            inline_targets("scripts/install.sh、README.md、README.zh.md"),
            [
                ("scripts/install.sh", "scripts/install.sh".to_owned()),
                ("README.md", "README.md".to_owned()),
                ("README.zh.md", "README.zh.md".to_owned()),
            ]
        );
        assert_eq!(
            inline_targets("scripts/install.sh README.md"),
            [
                ("scripts/install.sh", "scripts/install.sh".to_owned()),
                ("README.md", "README.md".to_owned()),
            ]
        );
        assert_eq!(
            inline_targets("a/b.md|c/d.rs → e/f.toml"),
            [
                ("a/b.md", "a/b.md".to_owned()),
                ("c/d.rs", "c/d.rs".to_owned()),
                ("e/f.toml", "e/f.toml".to_owned()),
            ]
        );
        assert_eq!(
            inline_targets("src/main.rs:12, src/lib.rs:3-5"),
            [
                ("src/main.rs:12", "src/main.rs".to_owned()),
                ("src/lib.rs:3-5", "src/lib.rs".to_owned()),
            ]
        );
    }

    #[test]
    fn inline_code_links_a_whole_path_or_nothing() {
        for code in [
            "cargo run -p vela-tui",
            "a/b.md --verbose",
            "scripts/install.sh、待办",
            "foo=bar baz.md",
            "!pulse.md",
            "worker_fail",
        ] {
            assert!(inline_links(code).is_empty(), "{code}");
        }
        // 文件名里带空格或尾部标点时，整段仍是单个路径。
        assert_eq!(
            inline_targets("docs/文 件.md"),
            [("docs/文 件.md", "docs/文 件.md".to_owned())]
        );
        assert_eq!(
            inline_targets("clock/src/service.cpp:461-489、"),
            [(
                "clock/src/service.cpp:461-489、",
                "clock/src/service.cpp".to_owned()
            )]
        );
    }

    #[test]
    fn extension_and_filename_whitelists_are_sorted_and_normalized() {
        assert!(KNOWN_FILENAMES.windows(2).all(|w| w[0] < w[1]));
        assert!(WHITELISTED_EXTENSIONS.windows(2).all(|w| w[0] < w[1]));
        for ext in WHITELISTED_EXTENSIONS {
            assert!(!ext.is_empty() && ext.len() <= 16, "{ext}");
            assert!(
                ext.bytes().all(|b| b.is_ascii() && !b.is_ascii_uppercase()),
                "{ext}"
            );
        }
    }

    #[test]
    fn bare_names_resolve_only_unique_workspace_files_and_prefer_the_root() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dunce::canonicalize(dir.path())?;
        let direct = root.join("models.toml");
        let link = PathLink::WorkspaceFile(direct.clone());
        fs::write(root.join(".gitignore"), "ignored/\n")?;
        for sub in ["ignored", ".git"] {
            fs::create_dir(root.join(sub))?;
            fs::write(root.join(sub).join("models.toml"), "")?;
        }
        fs::create_dir_all(root.join("docs/models.toml"))?;
        fs::write(root.join("docs/example-models.toml"), "")?;
        assert_eq!(resolve(&link), Err(PathOpenError::Unavailable));

        let presets = root.join("core/crates/vela-config/presets");
        fs::create_dir_all(&presets)?;
        let nested = presets.join("models.toml");
        fs::write(&nested, "")?;
        assert_eq!(resolve(&link), Ok(Resolution::Target(nested)));
        assert_eq!(
            resolve(&PathLink::Exact(direct.clone())),
            Err(PathOpenError::Unavailable)
        );
        fs::write(root.join("core/models.toml"), "")?;
        assert_eq!(
            resolve(&link),
            Ok(Resolution::Choose(FileChoices {
                root: root.clone(),
                paths: vec![
                    "core/crates/vela-config/presets/models.toml".into(),
                    "core/models.toml".into(),
                ],
            }))
        );
        fs::write(&direct, "")?;
        assert_eq!(resolve(&link), Ok(Resolution::Target(direct)));
        Ok(())
    }

    #[test]
    fn workspace_matches_still_pass_through_launch_restrictions() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir(root.join("scripts"))?;
        fs::write(root.join("scripts/start.cmd"), "")?;
        let link = PathLink::WorkspaceFile(root.join("start.cmd"));
        assert_eq!(resolve(&link), Err(PathOpenError::Restricted));
        Ok(())
    }

    #[test]
    fn accepts_native_paths_and_file_urls_without_a_desktop() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dunce::canonicalize(dir.path())?;
        let file = root.join("测试 & 100%.txt");
        std::fs::write(&file, "example")?;
        let url =
            url::Url::from_file_path(&file).map_err(|()| std::io::Error::other("file URL"))?;
        assert_eq!(markdown(url.as_str()).as_deref(), Some(file.as_path()));
        assert_eq!(
            inline(&format!("{}:11", file.display())).as_deref(),
            Some(file.as_path())
        );
        assert_eq!(checked_target(&root), Ok(root.clone()));
        assert_eq!(checked_target(&file), Ok(file));
        assert_eq!(
            checked_target(&root.join("gone.txt")),
            Err(PathOpenError::Unavailable)
        );
        assert!(checked_target(Path::new("Cargo.toml")).is_ok_and(|path| path.is_absolute()));
        for name in [
            "file.txt.EXE",
            "start.cmd",
            "open.LNK",
            "script.sh",
            "open.desktop",
        ] {
            let unsafe_file = root.join(name);
            std::fs::write(&unsafe_file, "")?;
            assert_eq!(
                checked_target(&unsafe_file),
                Err(PathOpenError::Restricted),
                "{name}"
            );
        }
        let app = root.join("Program.app");
        std::fs::create_dir(&app)?;
        assert_eq!(checked_target(&app), Err(PathOpenError::Restricted));
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rejects_executable_files_and_symlinks_to_programs() -> std::io::Result<()> {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let dir = tempfile::tempdir()?;
        let script = dir.path().join("script");
        std::fs::write(&script, "")?;
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))?;
        let link = dir.path().join("report.txt");
        symlink(&script, &link)?;
        assert_eq!(checked_target(&link), Err(PathOpenError::Restricted));
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    #[tokio::test]
    async fn detached_launcher_has_no_controlling_tty() -> std::io::Result<()> {
        use std::ffi::OsStr;
        use std::time::Duration;

        let dir = tempfile::tempdir()?;
        let marker = dir.path().join("tty-check");
        // In a new session without a controlling terminal, opening /dev/tty must fail.
        let script = format!(
            "if (: < /dev/tty) 2>/dev/null; then echo has_tty > \"{}\"; else echo no_tty > \"{}\"; fi",
            marker.display(),
            marker.display()
        );
        spawn_detached_command(
            OsStr::new("sh"),
            &[OsStr::new("-c"), OsStr::new(&script)],
            &tokio::runtime::Handle::current(),
        )?;

        for _ in 0..100 {
            if let Ok(content) = std::fs::read_to_string(&marker) {
                assert_eq!(content.trim(), "no_tty");
                return Ok(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "detached child did not write marker",
        ))
    }
}
