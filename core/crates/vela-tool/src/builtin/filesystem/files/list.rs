//! Count authorized descendants of collapsed directories in the same traversal.
use super::render::Section;
use super::walk::{Budget, Visitor, walk};
use crate::builtin::filesystem::access::{Access, Fault, Node, Result};
use std::path::Path;
use vela_protocol::contracts::filesystem::ListOptions;

struct Tree<'a> {
    options: &'a ListOptions,
    root: &'a Path,
    entries: Vec<(String, bool, usize, usize)>,
}
impl Tree<'_> {
    fn depth(&self, node: &Node) -> usize {
        node.path.components().count() - self.root.components().count()
    }
}

impl Visitor for Tree<'_> {
    fn include_ignored(&self) -> bool {
        self.options.include_ignored
    }
    fn descend(&self, node: &Node) -> bool {
        self.options.subtree_counts || self.depth(node) <= self.options.max_depth
    }
    fn visit(&mut self, fs: &Access<'_>, node: &Node, budget: &mut Budget) -> Result<()> {
        let depth = self.depth(node);
        if depth <= self.options.max_depth {
            budget.tree = budget.tree.checked_sub(1).ok_or(Fault::Limit)?;
            self.entries.push((
                fs.relative(&node.path)?.into(),
                node.meta.is_dir(),
                depth,
                0,
            ));
        } else if let Some(last) = self.entries.last_mut() {
            last.3 += 1;
        }
        Ok(())
    }
}

pub(super) fn list(
    fs: &Access<'_>,
    root: &Node,
    options: &ListOptions,
    budget: &mut Budget,
    out: &mut Section,
) -> Result<()> {
    let mut tree = Tree {
        options,
        root: &root.path,
        entries: Vec::new(),
    };
    let result = walk(fs, root, budget, &mut tree);
    out.entries = tree.entries.len();
    if result.is_ok() && tree.entries.is_empty() {
        out.line("", "(empty directory)");
    }
    tree.entries
        .sort_by(|a, b| (a.2, !a.1, &a.0).cmp(&(b.2, !b.1, &b.0)));
    let parents: std::collections::BTreeSet<_> = tree
        .entries
        .iter()
        .filter_map(|(name, ..)| Path::new(name).parent())
        .collect();
    for (name, dir, depth, count) in &tree.entries {
        let suffix = if !*dir {
            String::new()
        } else if result.is_ok() && *count == 0 && !parents.contains(Path::new(name)) {
            "/ (empty)".into()
        } else if *depth != options.max_depth || result.is_err() {
            "/".into()
        } else if options.subtree_counts {
            format!(
                "/ ({}{} entries total)",
                (*count).min(budget.subtree),
                if *count > budget.subtree { "+" } else { "" }
            )
        } else {
            format!("/ ({count} children)")
        };
        out.line(name, &suffix);
    }
    result
}
