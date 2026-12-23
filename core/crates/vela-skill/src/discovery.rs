//! Scan only bounded frontmatter. Markdown and resources require a separate approved read.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde::Deserialize;
use vela_protocol::contracts::skill::{SkillCatalog, SkillDiagnostic, SkillMetadata, SkillSummary};

#[derive(Deserialize)]
#[serde(rename_all = "kebab-case")]
struct Header {
    name: String,
    description: String,
    license: Option<String>,
    compatibility: Option<String>,
    #[serde(default)]
    metadata: BTreeMap<String, String>,
    allowed_tools: Option<String>,
}

pub(crate) struct Roots {
    pub home: Option<PathBuf>,
    pub workspace: PathBuf,
}

pub(crate) fn scan(roots: &Roots, extra: &[PathBuf]) -> SkillCatalog {
    let mut catalog = SkillCatalog::default();
    let mut found = BTreeMap::<String, SkillSummary>::new();
    let mut visited = BTreeSet::new();
    let standard = |base: &Path| (base.join(".agents/skills"), Some(base.to_owned()));
    let dirs = roots
        .home
        .as_deref()
        .map(standard)
        .into_iter()
        .chain(extra.iter().cloned().map(|dir| (dir, None)))
        .map(|source| (source, false))
        .chain([(standard(&roots.workspace), true)]);
    for ((dir, boundary), project) in dirs {
        let root = match dir.canonicalize() {
            Ok(path) => path,
            Err(err) if boundary.is_some() && err.kind() == std::io::ErrorKind::NotFound => {
                continue;
            }
            Err(err) => {
                issue(&mut catalog, dir, err.to_string());
                continue;
            }
        };
        if boundary.is_some_and(|b| !b.canonicalize().is_ok_and(|b| root.starts_with(b))) {
            issue(&mut catalog, dir, "skill root escapes its source");
            continue;
        }
        if !visited.insert(root.clone()) {
            continue;
        }
        let entries = match fs::read_dir(&root) {
            Ok(entries) => entries,
            Err(err) => {
                issue(&mut catalog, dir, err.to_string());
                continue;
            }
        };
        for entry in entries {
            let path = match entry {
                Ok(e) if e.path().is_dir() => e.path().join("SKILL.md"),
                Ok(_) => continue,
                Err(err) => {
                    issue(&mut catalog, dir.clone(), err.to_string());
                    continue;
                }
            };
            match load(&path, &root) {
                Err(reason) => issue(&mut catalog, path, reason),
                Ok((skill, mut meta)) => {
                    meta.project = project;
                    if let Some(winner) = found.get(&skill.name) {
                        issue(
                            &mut catalog,
                            path,
                            format!("shadowed by {}", winner.path.display()),
                        );
                    } else {
                        catalog.metadata.insert(skill.name.clone(), meta);
                        found.insert(skill.name.clone(), skill);
                    }
                }
            }
        }
    }
    catalog.skills = found.into_values().collect();
    catalog.diagnostics.sort_by(|a, b| a.path.cmp(&b.path));
    catalog
}

fn issue(catalog: &mut SkillCatalog, path: PathBuf, reason: impl Into<String>) {
    catalog.diagnostics.push(SkillDiagnostic {
        path,
        reason: reason.into(),
    });
}

fn load(path: &Path, root: &Path) -> Result<(SkillSummary, SkillMetadata), &'static str> {
    let canonical = path
        .canonicalize()
        .map_err(|_| "missing or unreadable SKILL.md")?;
    if !canonical.starts_with(root) || !canonical.is_file() || canonical.to_str().is_none() {
        return Err("expected a regular UTF-8 path within the skill root");
    }
    let file = File::open(&canonical).map_err(|_| "cannot open SKILL.md")?;
    let name = path
        .parent()
        .and_then(Path::file_name)
        .and_then(|s| s.to_str())
        .ok_or("invalid directory name")?;
    let h = parse_header(BufReader::new(file), name)?;
    Ok((
        SkillSummary {
            name: h.name,
            description: h
                .description
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" "),
            path: canonical,
        },
        SkillMetadata {
            project: false,
            license: h.license,
            compatibility: h.compatibility,
            metadata: h.metadata,
            allowed_tools: h.allowed_tools,
        },
    ))
}

pub(crate) fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.chars().count() <= 64
        && !name.starts_with('-')
        && !name.ends_with('-')
        && !name.contains("--")
        && name
            .chars()
            .all(|c| c == '-' || (c.is_alphanumeric() && !c.is_uppercase()))
}

fn parse_header(reader: impl BufRead, name: &str) -> Result<Header, &'static str> {
    let mut lines = reader.take(16 * 1024).lines();
    let mut next = || {
        lines
            .next()
            .ok_or("missing delimiter or header exceeds 16 KiB")?
            .map_err(|_| "unreadable UTF-8 header")
    };
    if next()?.trim_start_matches('\u{feff}').trim() != "---" {
        return Err("missing YAML frontmatter");
    }
    let mut yaml = String::new();
    loop {
        let line = next()?;
        if line.trim_end() == "---" {
            break;
        }
        yaml.push_str(&line);
        yaml.push('\n');
    }
    let h: Header =
        serde_saphyr::from_str(&yaml).map_err(|_| "invalid YAML or missing name/description")?;
    if !valid_name(&h.name) || h.name != name {
        return Err("invalid name or directory mismatch");
    }
    if h.description.trim().is_empty() || h.description.chars().count() > 1024 {
        return Err("description must contain 1–1024 characters");
    }
    if h.compatibility
        .as_deref()
        .is_some_and(|s| s.trim().is_empty() || s.chars().count() > 500)
    {
        return Err("compatibility must contain 1–500 characters");
    }
    Ok(h)
}

pub(crate) fn body<'a>(text: &'a str, name: &str) -> Result<&'a str, &'static str> {
    let mut reader = text.as_bytes();
    parse_header(&mut reader, name)?;
    let body = &text[text.len() - reader.len()..];
    if body.trim().is_empty() {
        return Err("SKILL.md has no instructions");
    }
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bounded_metadata_and_precedence() -> std::io::Result<()> {
        let home = tempfile::tempdir()?;
        let project = tempfile::tempdir()?;
        for (base, desc) in [(project.path(), "project"), (home.path(), "personal")] {
            let dir = base.join(".agents/skills/review");
            fs::create_dir_all(&dir)?;
            fs::write(
                dir.join("SKILL.md"),
                format!(
                    "\u{feff}---\r\nname: review\r\ndescription: >\r\n  {desc}\r\n  review\r\nlicense: MIT\r\ncompatibility: Rust\r\nmetadata:\r\n  author: test\r\nallowed-tools: shell\r\n---\r\nPRIVATE"
                ),
            )?;
        }
        let roots = Roots {
            home: Some(home.path().into()),
            workspace: project.path().into(),
        };
        let result = scan(&roots, &[]);
        assert_eq!(result.skills.len(), 1);
        assert_eq!(result.skills[0].description, "personal review");
        assert_eq!(result.metadata["review"].metadata["author"], "test");
        assert_eq!(result.metadata["review"].license.as_deref(), Some("MIT"));
        assert_eq!(
            result.metadata["review"].compatibility.as_deref(),
            Some("Rust")
        );
        assert_eq!(
            result.metadata["review"].allowed_tools.as_deref(),
            Some("shell")
        );
        assert_eq!(result.diagnostics.len(), 1);
        assert!(!format!("{result:?}").contains("PRIVATE"));
        Ok(())
    }

    #[test]
    fn validates_names_and_unicode_character_limits() {
        for name in ["", "-a", "a-", "a--a", "a_b", "FOO", &"a".repeat(65)] {
            assert!(!valid_name(name));
        }
        let header = |d, c| {
            format!(
                "---\nname: a\ndescription: {}\ncompatibility: {}\n---\n",
                "验".repeat(d),
                "x".repeat(c)
            )
        };
        assert!(parse_header(header(1024, 500).as_bytes(), "a").is_ok());
        assert!(parse_header(header(1025, 500).as_bytes(), "a").is_err());
        assert!(parse_header(header(1, 501).as_bytes(), "a").is_err());
        assert!(parse_header(header(1, 1).as_bytes(), "b").is_err());
        assert!(parse_header(b"---\nname: a\n---\n".as_slice(), "a").is_err());
        assert!(
            parse_header(
                header(1, 1)
                    .replace("---\nname", &format!("---\n#{}\nname", "x".repeat(16384)))
                    .as_bytes(),
                "a"
            )
            .is_err()
        );
        assert!(body(&header(1, 1), "a").is_err());
        assert_eq!(
            body(&(header(1, 1) + "  instructions\n---\n"), "a"),
            Ok("  instructions\n---\n")
        );
    }

    #[cfg(unix)]
    #[test]
    fn rejects_links_outside_root() -> std::io::Result<()> {
        let workspace = tempfile::tempdir()?;
        let dir = workspace.path().join(".agents/skills/review");
        fs::create_dir_all(&dir)?;
        let file = workspace.path().join("outside");
        fs::write(&file, "---\nname: review\ndescription: external\n---\n")?;
        std::os::unix::fs::symlink(file, dir.join("SKILL.md"))?;
        let result = scan(
            &Roots {
                home: None,
                workspace: workspace.path().into(),
            },
            &[],
        );
        assert_eq!(result.skills.len(), 0);
        assert_eq!(result.diagnostics.len(), 1);
        Ok(())
    }
}
