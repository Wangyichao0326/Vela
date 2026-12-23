//! Startup configuration for the `Skill` metadata index and activation module.

use std::path::PathBuf;

use vela_bus::MailboxConfig;

/// Default bounded capacity for pending background skill rescan requests.
pub const DEFAULT_SCAN_QUEUE_CAPACITY: usize = 4;

/// Configuration used when spawning the `Skill` module onto [`vela_bus::BusRuntime`].
#[derive(Debug, Clone)]
pub struct SkillModuleConfig {
    /// Optional user home directory containing `.agents/skills`.
    pub home: Option<PathBuf>,
    /// Workspace root directory containing project `.agents/skills`.
    pub workspace: PathBuf,
    /// Additional user-configured absolute skill search directories.
    pub skill_dirs: Vec<PathBuf>,
    /// Bounded queue capacity for background rescan requests.
    pub scan_queue_capacity: usize,
    /// Dual-lane mailbox configuration for the `Skill` module.
    pub mailbox_config: MailboxConfig,
}

impl SkillModuleConfig {
    /// Creates a [`SkillModuleConfig`] for the given user home, workspace root, and extra dirs.
    #[must_use]
    pub fn new(
        home: Option<PathBuf>,
        workspace: impl Into<PathBuf>,
        skill_dirs: Vec<PathBuf>,
    ) -> Self {
        Self {
            home,
            workspace: workspace.into(),
            skill_dirs,
            scan_queue_capacity: DEFAULT_SCAN_QUEUE_CAPACITY,
            mailbox_config: MailboxConfig::default(),
        }
    }
}
