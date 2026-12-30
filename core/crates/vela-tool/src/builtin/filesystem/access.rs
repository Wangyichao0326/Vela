//! Enforce the lease and snapshot across targets, search hits, edits and continuation pages.

#[cfg(unix)]
#[path = "access/unix.rs"]
mod backend;
#[cfg(windows)]
#[path = "access/windows.rs"]
mod backend;
mod stage;
use backend::Handle;
pub(super) use stage::Stage;

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::fs::{File, Metadata};
use std::io::{Read, Seek};
use std::path::{Path, PathBuf};

use vela_protocol::CancellationToken;
use vela_protocol::contracts::filesystem::{FileStamp, FilesystemLease};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fault {
    Missing,
    /// The target already exists, so a creation op must not write over it.
    Exists,
    Filtered,
    Unavailable,
    Binary,
    Limit,
    Stale,
    Cancelled,
}

pub(super) type Result<T> = std::result::Result<T, Fault>;

pub(super) struct Access<'a> {
    lease: &'a FilesystemLease,
    cancel: CancellationToken,
    roots: BTreeMap<String, Node>,
    versions: RefCell<Versions>,
    salt: [u8; 16],
}

#[derive(Default)]
struct Versions {
    paths: BTreeMap<PathBuf, FileStamp>,
    bytes: usize,
}

impl Versions {
    fn record(&mut self, node: &Node) -> Result<()> {
        if let Some(prior) = self.paths.get(&node.path) {
            return node.verify(prior);
        }
        let cost = node.path.as_os_str().len() + size_of::<FileStamp>() + 96;
        if self.bytes + cost > 4 * 1024 * 1024 {
            return Err(Fault::Limit);
        }
        self.bytes += cost;
        self.paths.insert(node.path.clone(), node.stamp);
        Ok(())
    }
}

pub(super) struct Node {
    pub path: PathBuf,
    pub meta: Metadata,
    pub stamp: FileStamp,
    handle: Handle,
}

impl Node {
    fn pinned(path: &Path, handle: Handle) -> Result<Self> {
        let stamp = FileStamp::from_file(&handle.file).map_err(|_| Fault::Filtered)?;
        let meta = handle.file.metadata().map_err(|_| Fault::Unavailable)?;
        if !(meta.is_dir() || meta.is_file() && stamp.links == 1) {
            return Err(Fault::Filtered);
        }
        let path = path.components().collect();
        let node = Self {
            path,
            meta,
            stamp,
            handle,
        };
        node.verify(&node.stamp)?;
        Ok(node)
    }

    pub fn verify(&self, expected: &FileStamp) -> Result<()> {
        if self.stamp != *expected
            || FileStamp::from_file(&self.handle.file).map_err(|_| Fault::Stale)? != *expected
            || !self.handle.bound_to(&self.path, expected)
        {
            return Err(Fault::Stale);
        }
        Ok(())
    }

    pub fn writable(&self) -> bool {
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            if self.meta.mode() & 0o6000 != 0 {
                return false;
            }
        }
        !self.meta.permissions().readonly()
    }
}

/// Pins a workspace root and reports the spelling every later path comparison uses.
#[cfg(windows)]
fn pinned_root(path: &Path) -> Result<(PathBuf, Handle)> {
    let path = std::path::absolute(path).map_err(|_| Fault::Stale)?;
    // Pin the original Windows directory chain before resolving its canonical spelling.
    let handle = Handle::root(&path)?;
    let path = std::fs::canonicalize(&path).map_err(|_| Fault::Stale)?;
    Ok((path, handle))
}

/// Pins a workspace root and reports the spelling every later path comparison uses.
#[cfg(not(windows))]
fn pinned_root(path: &Path) -> Result<(PathBuf, Handle)> {
    // A workspace can be registered through a symlinked path (for example /var on macOS).
    // NOFOLLOW_ANY only opens the canonical spelling, and descriptors report it too.
    let path = std::fs::canonicalize(path).map_err(|_| Fault::Stale)?;
    let handle = Handle::root(&path)?;
    Ok((path, handle))
}

impl<'a> Access<'a> {
    pub fn new(
        lease: &'a FilesystemLease,
        cancel: CancellationToken,
        salt: [u8; 16],
    ) -> Result<Self> {
        let mut roots = BTreeMap::new();
        for root in lease.plan.scope().workspace_roots.roots.iter() {
            let (path, handle) = pinned_root(&root.path)?;
            let root_node = Node::pinned(&path, handle)?;
            if !root_node.meta.is_dir() {
                return Err(Fault::Stale);
            }
            root_node.verify(
                lease
                    .resources
                    .workspace_roots
                    .get(&root.id)
                    .ok_or(Fault::Stale)?,
            )?;
            roots.insert(root.id.clone(), root_node);
        }
        if roots.is_empty() {
            return Err(Fault::Stale);
        }
        let access = Self {
            lease,
            cancel,
            roots,
            versions: RefCell::default(),
            salt,
        };
        access.check()?;
        for root in access.roots.values() {
            access.versions.borrow_mut().record(root)?;
        }
        Ok(access)
    }

    pub fn into_versions(self) -> BTreeMap<PathBuf, FileStamp> {
        self.versions.into_inner().paths
    }

    pub fn verify_snapshot(&self, versions: &BTreeMap<PathBuf, FileStamp>) -> Result<()> {
        for root in self.roots.values() {
            root.verify(versions.get(&root.path).ok_or(Fault::Stale)?)?;
        }
        for index in 0..self.lease.plan.steps().len() {
            if self.lease.plan.issue(index).is_some() {
                continue;
            }
            let target = self.lease.plan.access(index).ok_or(Fault::Stale)?;
            let root = self.root_for(index)?;
            if let Some(version) = versions.get(&root.path.join(target.path)) {
                self.target(index)
                    .map_err(|_| Fault::Stale)?
                    .verify(version)?;
            }
        }
        for (path, version) in versions {
            self.check()?;
            if !self.roots.values().any(|root| path == &root.path) {
                let base = self
                    .roots
                    .values()
                    .find(|root| path.starts_with(&root.path))
                    .ok_or(Fault::Stale)?;
                let node = self.pin(base, path).map_err(|_| Fault::Stale)?;
                node.verify(version)?;
            }
        }
        self.check()
    }

    pub fn root_for(&self, index: usize) -> Result<&Node> {
        let workspace = self
            .lease
            .plan
            .steps()
            .get(index)
            .map(|step| step.workspace.as_str())
            .ok_or(Fault::Stale)?;
        self.roots.get(workspace).ok_or(Fault::Stale)
    }

    pub fn root_containing(&self, path: &Path) -> Result<&Node> {
        self.roots
            .values()
            .find(|root| path.starts_with(&root.path))
            .ok_or(Fault::Filtered)
    }

    pub fn check(&self) -> Result<()> {
        if self.cancel.is_cancelled() || self.lease.plan.cancellation().is_cancelled() {
            return Err(Fault::Cancelled);
        }
        if self.lease.revoked.is_cancelled() {
            return Err(Fault::Stale);
        }
        Ok(())
    }

    pub fn relative<'b>(&self, path: &'b Path) -> Result<std::borrow::Cow<'b, str>> {
        let root = self
            .roots
            .values()
            .find(|root| path.starts_with(&root.path))
            .ok_or(Fault::Filtered)?;
        let name = path
            .strip_prefix(&root.path)
            .ok()
            .and_then(Path::to_str)
            .ok_or(Fault::Filtered)?;
        #[cfg(windows)]
        if name.contains('\\') {
            return Ok(name.replace('\\', "/").into());
        }
        Ok(name.into())
    }

    pub fn target(&self, index: usize) -> Result<Node> {
        let access = self.lease.plan.access(index).ok_or(Fault::Stale)?;
        let expected = self
            .lease
            .resources
            .targets
            .get(index)
            .ok_or(Fault::Stale)?;
        let root = self.root_for(index)?;
        let path = root.path.join(access.path);
        let Some(expected) = expected.as_ref() else {
            // Keep missing, filtered, and inaccessible targets actionable without allowing a
            // target created after policy preflight to become readable.
            return match self.pin(root, &path) {
                Ok(_) => Err(Fault::Stale),
                Err(fault) => Err(fault),
            };
        };
        let node = self.pin(root, &path).map_err(|fault| match fault {
            Fault::Cancelled => fault,
            _ => Fault::Stale,
        })?;
        node.verify(expected)?;
        Ok(node)
    }

    pub fn pin(&self, base: &Node, path: &Path) -> Result<Node> {
        self.check()?;
        if !(self.lease.resources.allows_path)(path) {
            return Err(Fault::Filtered);
        }
        base.verify(&base.stamp)?;
        let node = Self::resolve(base, path)?;
        if !self.lease.plan.is_resume() {
            self.versions.borrow_mut().record(&node)?;
        }
        Ok(node)
    }

    fn resolve(base: &Node, path: &Path) -> Result<Node> {
        let tail = path.strip_prefix(&base.path).map_err(|_| Fault::Stale)?;
        if !tail
            .components()
            .all(|part| matches!(part, std::path::Component::Normal(_)))
        {
            return Err(Fault::Filtered);
        }
        let handle = base.handle.resolve(&base.path, tail)?;
        let node = Node::pinned(path, handle)?;
        if node.stamp.identity[0] != base.stamp.identity[0] {
            return Err(Fault::Filtered);
        }
        Ok(node)
    }

    pub fn editable(&self) -> bool {
        vela_protocol::contracts::filesystem::edit_enabled(&self.lease.plan.scope().filter)
    }

    /// Content-addressed version tag for one file within the current run.
    ///
    /// The only thing the model can act on is this file's text at this path, so the tag
    /// hashes exactly that plus the page salt. Metadata-only churn (a `touch`, or an editor
    /// saving identical bytes through a new inode) must leave an otherwise valid edit valid;
    /// any byte change hashes differently and fails as `stale_version`.
    pub fn version(&self, node: &Node, text: &str) -> String {
        self.version_at(&node.path, text)
    }

    /// Same tag for a file the run has not resolved through a handle yet (a fresh creation),
    /// keyed by the normalized path a later `files read` will resolve to.
    pub fn version_at(&self, path: &Path, text: &str) -> String {
        use sha2::{Digest, Sha256};
        let mut hash = Sha256::new();
        hash.update(Sha256::digest(path.as_os_str().as_encoded_bytes()));
        hash.update(Sha256::digest(text.as_bytes()));
        hash.update(self.salt);
        let digest = format!("{:x}", hash.finalize());
        digest[..32].to_owned()
    }

    // Staging a sibling changes directory ctime. Check directory identity and binding,
    // then re-resolve the actual file and compare its full original metadata.
    pub fn revalidate(&self, parent: &Node, path: &Path, file: Option<&Node>) -> Result<()> {
        self.check()?;
        if !(self.lease.resources.allows_path)(path) || path.parent() != Some(&parent.path) {
            return Err(Fault::Stale);
        }
        self.check_parent(parent)?;
        match (file, Self::resolve(parent, path)) {
            (None, Err(Fault::Missing)) => (),
            (Some(old), Ok(node)) => {
                node.verify(&old.stamp)?;
                old.verify(&old.stamp)?;
            }
            _ => return Err(Fault::Stale),
        }
        self.check()
    }

    fn check_parent(&self, parent: &Node) -> Result<()> {
        self.check()?;
        let base = self
            .roots
            .values()
            .find(|root| parent.path.starts_with(&root.path))
            .ok_or(Fault::Stale)?;
        let current = Self::resolve(base, &parent.path).map_err(|_| Fault::Stale)?;
        if current.stamp.identity != parent.stamp.identity || !current.meta.is_dir() {
            return Err(Fault::Stale);
        }
        Ok(())
    }

    /// Pin the deepest existing ancestor without creating anything during preflight.
    pub fn creation_base(&self, index: usize, path: &Path) -> Result<Node> {
        let declared = self
            .lease
            .resources
            .targets
            .get(index)
            .ok_or(Fault::Stale)?;
        // A creation op needs a path that does not exist yet. Policy recorded a stamp when
        // the target already existed, which the model can act on; a denied path cannot be
        // fixed by resending, so keep the two apart.
        if declared.is_some() {
            return Err(Fault::Exists);
        }
        if !(self.lease.resources.allows_path)(path) {
            return Err(Fault::Filtered);
        }
        let root = self.root_for(index)?;
        let mut base = self.pin(root, &root.path)?;
        for name in path.strip_prefix(&root.path).map_err(|_| Fault::Stale)? {
            let next = base.path.join(name);
            match self.pin(&base, &next) {
                Ok(node) if node.meta.is_dir() && next != path => base = node,
                Err(Fault::Missing) => break,
                Ok(_) if next == path => return Err(Fault::Exists),
                Ok(_) => return Err(Fault::Stale),
                Err(e) => return Err(e),
            }
        }
        for dir in path.ancestors().skip(1).take_while(|p| *p != base.path) {
            if !(self.lease.resources.allows_path)(dir) {
                return Err(Fault::Filtered);
            }
        }
        Ok(base)
    }

    /// Create missing parents relative to verified descriptors, never following a link.
    pub fn ensure_parent(&self, base: &mut Node, path: &Path) -> Result<()> {
        let dir = path.parent().ok_or(Fault::Stale)?;
        for name in dir.strip_prefix(&base.path).map_err(|_| Fault::Stale)? {
            self.check_parent(base)?;
            let next = base.path.join(name);
            if !(self.lease.resources.allows_path)(&next) {
                return Err(Fault::Filtered);
            }
            base.handle.mkdir(&base.path, name)?;
            *base = Self::resolve(base, &next)?;
        }
        self.check_parent(base)
    }

    pub(super) fn open(&self, node: &Node) -> Result<File> {
        self.check()?;
        if !(self.lease.resources.allows_path)(&node.path) {
            return Err(Fault::Stale);
        }
        node.verify(&node.stamp)?;
        self.check()?;
        let file = node.handle.open(&node.path)?;
        node.verify(&FileStamp::from_file(&file).map_err(|_| Fault::Stale)?)?;
        self.check()?;
        Ok(file)
    }

    pub fn entries(&self, node: &Node) -> Result<impl Iterator<Item = Result<String>>> {
        backend::entries(self.open(node)?, &node.path)
    }

    pub fn text(&self, node: &Node, remaining: &mut usize, max: usize) -> Result<String> {
        if !node.meta.is_file() {
            return Err(Fault::Filtered);
        }
        let len = usize::try_from(node.meta.len()).map_err(|_| Fault::Limit)?;
        if len > max || len > *remaining {
            return Err(Fault::Limit);
        }
        let mut file = self.open(node)?;
        // Windows and macOS duplicate the pinned handle, sharing its seek offset.
        file.rewind().map_err(|_| Fault::Unavailable)?;
        let mut bytes = Vec::with_capacity(len);
        let mut chunk = [0; 8192];
        loop {
            self.check()?;
            let count = file.read(&mut chunk).map_err(|_| Fault::Unavailable)?;
            if count == 0 {
                break;
            }
            if count > len - bytes.len() {
                return Err(Fault::Stale);
            }
            *remaining -= count;
            if chunk[..count].contains(&0) {
                return Err(Fault::Binary);
            }
            bytes.extend_from_slice(&chunk[..count]);
        }
        if bytes.len() != len {
            return Err(Fault::Stale);
        }
        node.verify(&node.stamp)?;
        self.check()?;
        String::from_utf8(bytes).map_err(|_| Fault::Binary)
    }
}
