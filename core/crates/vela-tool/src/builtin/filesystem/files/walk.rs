//! Descriptor-relative traversal. Ignore rules come only from checked files in the tree.

use ignore::gitignore::{Gitignore, GitignoreBuilder};
use std::path::Path;

use crate::builtin::filesystem::access::{Access, Fault, Node, Result};

const SKIPPED_DIRS: &[&str] = &[".git", "target", "node_modules"];

fn skipped_dir(name: &str) -> bool {
    if cfg!(any(windows, target_os = "macos")) {
        SKIPPED_DIRS
            .iter()
            .any(|dir| dir.eq_ignore_ascii_case(name))
    } else {
        SKIPPED_DIRS.contains(&name)
    }
}

pub(super) struct Budget {
    pub bytes: usize,
    pub entries: usize,
    pub hits: usize,
    pub lines: usize,
    pub tree: usize,
    pub subtree: usize,
}

pub(super) trait Visitor {
    fn finished(&self) -> bool {
        false
    }
    fn include_ignored(&self) -> bool {
        false
    }
    fn descend(&self, _: &Node) -> bool {
        true
    }
    fn visit(&mut self, fs: &Access<'_>, node: &Node, budget: &mut Budget) -> Result<()>;
}

pub(super) fn walk(
    fs: &Access<'_>,
    root: &Node,
    budget: &mut Budget,
    visitor: &mut impl Visitor,
) -> Result<()> {
    // Search below a subdirectory also inherits directory-local ignore rules.
    // No global excludes, parent repositories or unchecked path-based readers.
    let mut rules = Vec::new();
    let base = fs.root_containing(&root.path)?;
    let mut parent = base.path.clone();
    for component in Path::new(fs.relative(&root.path)?.as_ref()).components() {
        if rules.len() >= 48 {
            return Err(Fault::Limit);
        }
        if visitor.include_ignored() {
            break;
        }
        let dir = fs.pin(base, &parent)?;
        rules.push(ignore_file(fs, &dir, budget)?);
        parent.push(component);
        let is_dir = parent != root.path || root.meta.is_dir();
        if is_dir && component.as_os_str().to_str().is_some_and(skipped_dir)
            || ignored(&rules, &parent, is_dir)
        {
            return Err(Fault::Filtered);
        }
    }
    if root.meta.is_file() {
        return visitor.visit(fs, root, budget);
    }
    descend(fs, root, budget, visitor, &mut rules)
}

fn descend(
    fs: &Access<'_>,
    dir: &Node,
    budget: &mut Budget,
    visitor: &mut impl Visitor,
    rules: &mut Vec<Option<Gitignore>>,
) -> Result<()> {
    if rules.len() >= 48 {
        return Err(Fault::Limit);
    }
    rules.push(if visitor.include_ignored() {
        None
    } else {
        ignore_file(fs, dir, budget)?
    });
    let mut names = Vec::new();
    for entry in fs.entries(dir)? {
        fs.check()?;
        let name = entry?;
        budget.entries = budget.entries.checked_sub(1).ok_or(Fault::Limit)?;
        if !name.chars().any(char::is_control) {
            names.push(name);
        }
    }
    names.sort_unstable();
    for name in names {
        if visitor.finished() {
            break;
        }
        let path = dir.path.join(&name);
        let node = match fs.pin(dir, &path) {
            Err(Fault::Filtered) => continue,
            result => result?,
        };
        let is_dir = node.meta.is_dir();
        if !visitor.include_ignored()
            && (is_dir && skipped_dir(&name) || ignored(rules, &path, is_dir))
        {
            continue;
        }
        visitor.visit(fs, &node, budget)?;
        if is_dir && visitor.descend(&node) {
            descend(fs, &node, budget, visitor, rules)?;
        }
    }
    rules.pop();
    dir.verify(&dir.stamp)
}

fn ignored(rules: &[Option<Gitignore>], path: &Path, is_dir: bool) -> bool {
    rules
        .iter()
        .rev()
        .flatten()
        .map(|g| g.matched(path, is_dir))
        .find(|m| !m.is_none())
        .is_some_and(|m| m.is_ignore())
}

fn ignore_file(fs: &Access<'_>, dir: &Node, budget: &mut Budget) -> Result<Option<Gitignore>> {
    let node = match fs.pin(dir, &dir.path.join(".gitignore")) {
        Err(Fault::Missing) => return Ok(None),
        result => result?,
    };
    let text = fs.text(&node, &mut budget.bytes, 64 * 1024)?;
    let mut builder = GitignoreBuilder::new(&dir.path);
    for (i, line) in text.lines().enumerate() {
        if i >= 1024 || line.len() > 4096 {
            return Err(Fault::Limit);
        }
        builder
            .add_line(None, line)
            .map_err(|_| Fault::Unavailable)?;
    }
    builder.build().map(Some).map_err(|_| Fault::Unavailable)
}
