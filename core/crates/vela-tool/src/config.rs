//! Startup configuration and default limits for `vela-tool`.

use std::path::PathBuf;

/// Default budget for tools that do not declare their own timeout (30s).
pub const DEFAULT_TOOL_TIMEOUT_MS: u64 = 30_000;
/// Absolute ceiling for tool execution, kept wide as a wedged-run backstop (2h).
pub const DEFAULT_MAX_TOOL_TIMEOUT_MS: u64 = 7_200_000;
/// Default number of Tokio worker threads owned by the `Tool` pool.
pub const DEFAULT_WORKER_THREADS: usize = 2;
/// Default grace window waiting for Mode B plugin settlement on timeout/cancel (3s).
pub const DEFAULT_MODE_B_CANCEL_GRACE_MS: u64 = 3_000;
/// Default maximum lines returned by `files.read` in a single call.
pub const DEFAULT_READ_MAX_LINES: usize = 400;
/// Default maximum bytes returned by `files.read` in a single call (32 KiB).
pub const DEFAULT_READ_MAX_BYTES: usize = 32 * 1024;
/// Default maximum matches returned by `files.search` in a single call.
pub const DEFAULT_SEARCH_MAX_MATCHES: usize = 500;
/// Default maximum bytes returned by `files.search` in a single call (32 KiB).
pub const DEFAULT_SEARCH_MAX_BYTES: usize = 32 * 1024;
/// Default maximum entries returned by `files.list` in a single call.
pub const DEFAULT_LIST_DIR_MAX_ENTRIES: usize = 200;
/// Default maximum bytes returned by `files.list` in a single call (32 KiB).
pub const DEFAULT_LIST_DIR_MAX_BYTES: usize = 32 * 1024;
/// Default per-directory cap on entries counted by `files.list`'s opt-in subtree pass.
pub const DEFAULT_LIST_DIR_SUBTREE_MAX_ENTRIES: usize = 10_000;
/// Default maximum combined output bytes captured by `shell` when paging is available (256 KiB).
pub const DEFAULT_SHELL_MAX_OUTPUT_BYTES: usize = 256 * 1024;
/// Default silence after which `shell` stops a command that printed nothing (240s).
///
/// A build, download or `git clone` can legitimately go quiet for minutes, so the window is
/// generous. `0` turns off this fallback. It is independent of the per-call `timeout_ms`.
pub const DEFAULT_SHELL_IDLE_ABORT_MS: u64 = 240_000;

/// Output and resource limits enforced by built-in Mode A tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ToolLimits {
    /// Maximum lines per `files.read` response.
    pub read_max_lines: usize,
    /// Maximum bytes per `files.read` response.
    pub read_max_bytes: usize,
    /// Maximum file/line matches per `files.search` response.
    pub search_max_matches: usize,
    /// Maximum bytes per `files.search` response.
    pub search_max_bytes: usize,
    /// Maximum directory/file entries per `files.list` response.
    pub list_dir_max_entries: usize,
    /// Maximum bytes per `files.list` response.
    pub list_dir_max_bytes: usize,
    /// Maximum entries counted per directory by `files.list`'s opt-in subtree pass.
    pub list_dir_subtree_max_entries: usize,
    /// Maximum captured bytes per `shell` invocation.
    pub shell_max_output_bytes: usize,
    /// Silence in milliseconds after which `shell` aborts a command (`0` disables it).
    pub shell_idle_abort_ms: u64,
}

impl Default for ToolLimits {
    fn default() -> Self {
        Self {
            read_max_lines: DEFAULT_READ_MAX_LINES,
            read_max_bytes: DEFAULT_READ_MAX_BYTES,
            search_max_matches: DEFAULT_SEARCH_MAX_MATCHES,
            search_max_bytes: DEFAULT_SEARCH_MAX_BYTES,
            list_dir_max_entries: DEFAULT_LIST_DIR_MAX_ENTRIES,
            list_dir_max_bytes: DEFAULT_LIST_DIR_MAX_BYTES,
            list_dir_subtree_max_entries: DEFAULT_LIST_DIR_SUBTREE_MAX_ENTRIES,
            shell_max_output_bytes: DEFAULT_SHELL_MAX_OUTPUT_BYTES,
            shell_idle_abort_ms: DEFAULT_SHELL_IDLE_ABORT_MS,
        }
    }
}

/// Startup configuration for the `Tool` module.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolModuleConfig {
    /// Workspace root directory used as the base for relative paths and `shell` CWD.
    pub working_directory: PathBuf,
    /// Default timeout in milliseconds when a tool does not declare its own.
    pub default_timeout_ms: u64,
    /// Hard maximum timeout ceiling in milliseconds.
    pub max_timeout_ms: u64,
    /// Number of Tokio worker threads (`1..=2` recommended).
    pub worker_threads: usize,
    /// Grace window in milliseconds waiting for Mode B plugins to settle after cancel/timeout.
    pub mode_b_cancel_grace_ms: u64,
    /// Resource and output caps for built-in tools.
    pub limits: ToolLimits,
    /// Whether `web_search` starts registered as `ProviderHosted`.
    pub web_search_hosted: bool,
}

impl ToolModuleConfig {
    /// Creates a [`ToolModuleConfig`] anchored at `working_directory` with default caps.
    #[must_use]
    pub fn new(working_directory: impl Into<PathBuf>) -> Self {
        Self {
            working_directory: working_directory.into(),
            default_timeout_ms: DEFAULT_TOOL_TIMEOUT_MS,
            max_timeout_ms: DEFAULT_MAX_TOOL_TIMEOUT_MS,
            worker_threads: DEFAULT_WORKER_THREADS,
            mode_b_cancel_grace_ms: DEFAULT_MODE_B_CANCEL_GRACE_MS,
            limits: ToolLimits::default(),
            web_search_hosted: false,
        }
    }

    /// Overrides the default and maximum timeout limits in milliseconds.
    #[must_use]
    pub fn with_timeouts(mut self, default_ms: u64, max_ms: u64) -> Self {
        let clamped_default = default_ms.max(1);
        self.default_timeout_ms = clamped_default;
        self.max_timeout_ms = max_ms.max(clamped_default);
        self
    }

    /// Overrides the Tokio worker pool size (clamped to at least `1`).
    #[must_use]
    pub fn with_worker_threads(mut self, threads: usize) -> Self {
        self.worker_threads = threads.max(1);
        self
    }

    /// Overrides the Mode B cancellation/timeout grace window in milliseconds.
    #[must_use]
    pub const fn with_mode_b_cancel_grace_ms(mut self, grace_ms: u64) -> Self {
        self.mode_b_cancel_grace_ms = grace_ms;
        self
    }

    /// Overrides built-in tool output limits.
    #[must_use]
    pub const fn with_limits(mut self, limits: ToolLimits) -> Self {
        self.limits = limits;
        self
    }

    /// Configures whether `web_search` starts registered as a `ProviderHosted` tool.
    #[must_use]
    pub const fn with_web_search_hosted(mut self, hosted: bool) -> Self {
        self.web_search_hosted = hosted;
        self
    }
}
