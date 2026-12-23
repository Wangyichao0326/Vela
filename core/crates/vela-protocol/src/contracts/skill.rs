//! Metadata discovery and permission-checked activation of Agent Skills.

use std::{collections::BTreeMap, path::PathBuf, sync::Arc};

use crate::{CancellationToken, Command, PolicyMode, SystemError, ToolFilter};

/// A discoverable SKILL.md document, without its body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillSummary {
    /// Directory name.
    pub name: String,
    /// One-line summary.
    pub description: String,
    /// Absolute path to the instructions.
    pub path: PathBuf,
}

/// Optional fields retained locally, never interpreted as authorization.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillMetadata {
    /// Discovered under the owning workspace, outside user-configured roots.
    pub project: bool,
    /// License or path to a license.
    pub license: Option<String>,
    /// Environmental prerequisites.
    pub compatibility: Option<String>,
    /// Author-supplied metadata.
    pub metadata: BTreeMap<String, String>,
    /// Experimental tool declaration.
    pub allowed_tools: Option<String>,
}

/// A local diagnostic, never sent to the model.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillDiagnostic {
    /// Affected file or search root.
    pub path: PathBuf,
    /// Validation or precedence explanation.
    pub reason: String,
}

/// Immutable index shared by readers until the next successful rescan.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SkillCatalog {
    /// Available skills sorted by name.
    pub skills: Arc<[SkillSummary]>,
    /// Optional metadata by skill name.
    pub metadata: BTreeMap<String, SkillMetadata>,
    /// Invalid and shadowed entries.
    pub diagnostics: Vec<SkillDiagnostic>,
}

/// Session-local controls. A reload never implicitly trusts a new workspace.
#[derive(Debug, Clone, Default)]
pub struct SkillSettings {
    /// Names disabled by the operator.
    pub disabled: std::collections::BTreeSet<String>,
    /// Allow this workspace's skills to be discovered by the model.
    pub trust_project: bool,
}

/// Explicit operator choice for subsequent runs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillControl {
    /// Enable or disable a skill by name.
    Enabled(String, bool),
    /// Allow or revoke automatic selection of project skills.
    TrustProject(bool),
}
impl Command for SkillControl {
    type Reply = Result<(), SystemError>;
}

/// Query the current index and controls at the same point in time.
pub struct SkillList;
impl Command for SkillList {
    type Reply = (Arc<SkillCatalog>, SkillSettings);
}

/// Independently rescan the configured skill roots.
pub struct SkillReload;
impl Command for SkillReload {
    type Reply = Result<Arc<SkillCatalog>, SystemError>;
}

/// Prepare one immutable snapshot before inference.
pub struct PrepareSkills {
    /// Explicit mentions or a model request on the original run snapshot.
    pub selection: SkillSelection,
    /// Profile tool restrictions.
    pub filter: ToolFilter,
    /// Effective permission mode.
    pub policy_mode: PolicyMode,
    /// Frozen policy revision.
    pub revision: u64,
    /// Session workspace.
    pub workspace: PathBuf,
    /// Run cancellation token.
    pub cancellation: CancellationToken,
}
impl Command for PrepareSkills {
    type Reply = Result<RunSkills, SystemError>;
}

/// How to resolve a request without treating a model argument as user text.
pub enum SkillSelection {
    /// First step. Child runs have no user mentions.
    Initial(Option<String>),
    /// Model tool call, using exactly one catalog name.
    Activate {
        /// Requested name.
        name: String,
        /// Already approved content and immutable catalog.
        snapshot: RunSkills,
    },
}

/// Apply a policy mode change to pending and subsequent skill reads.
pub struct SkillUpdateModes(pub super::policy::PolicyUpdateModes);
impl Command for SkillUpdateModes {
    type Reply = ();
}

/// Ephemeral context. Never persisted in user messages.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunSkills {
    /// Metadata available to automatic selection.
    pub catalog: Arc<[SkillSummary]>,
    /// Cumulative bytes read, including frontmatter, for the run budget.
    pub loaded_bytes: usize,
    /// Approved contents, in activation order.
    pub active: Vec<(SkillSummary, Arc<str>)>,
}

/// Private continuation for one approved skill page.
pub struct ReadSkillPage {
    /// Descriptor from the active discovery snapshot.
    pub skill: SkillSummary,
    /// First unread line.
    pub start: usize,
    /// Run cancellation.
    pub cancellation: CancellationToken,
}
/// A bounded page of complete UTF-8 lines, without presentation markup.
pub struct SkillPage {
    /// Original text, including line endings.
    pub text: String,
    /// One-based start of the next page, if any.
    pub next_start: Option<usize>,
}

impl Command for ReadSkillPage {
    type Reply = Result<SkillPage, SystemError>;
}
