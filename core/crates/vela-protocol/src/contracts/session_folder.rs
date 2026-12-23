//! Folder hierarchy types, commands, and events for the `Session` contract.

use crate::contracts::session::{ListScope, SessionOpError};
use crate::core::envelope::{Command, Event, Timestamp};
use crate::core::id::{FolderId, TrashBatchId};

/// Hierarchical folder record organizing user sessions.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionFolder {
    /// Immutable folder identifier.
    pub folder_id: FolderId,
    /// Mutable display name.
    pub name: String,
    /// Optional parent folder (`None` means root).
    pub parent_folder_id: Option<FolderId>,
    /// Creation timestamp.
    pub created_at: Timestamp,
    /// Last modification timestamp.
    pub updated_at: Timestamp,
    /// Soft-delete timestamp when inside the trash.
    pub deleted_at: Option<Timestamp>,
    /// Batch identifier when trashed as part of a parent folder deletion.
    pub trash_batch_id: Option<TrashBatchId>,
}

/// Folder filter criteria for listing sessions or sub-folders.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum FolderFilter {
    /// Match all items regardless of folder.
    #[default]
    All,
    /// Match only items directly in the root directory (`folder_id == None`).
    RootOnly,
    /// Match items inside the specified folder.
    InFolder(FolderId),
}

/// Creates a new active folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderCreate {
    /// Folder display name.
    pub name: String,
    /// Optional active parent folder.
    pub parent_folder_id: Option<FolderId>,
}

impl Command for FolderCreate {
    type Reply = Result<SessionFolder, SessionOpError>;
}

/// Renames an active folder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderRename {
    /// Target folder identifier.
    pub folder_id: FolderId,
    /// New folder display name.
    pub name: String,
}

impl Command for FolderRename {
    type Reply = Result<SessionFolder, SessionOpError>;
}

/// Moves a folder under a new active parent (or root), rejecting hierarchy cycles.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderMove {
    /// Target folder identifier.
    pub folder_id: FolderId,
    /// New parent folder (`None` for root).
    pub new_parent_id: Option<FolderId>,
}

impl Command for FolderMove {
    type Reply = Result<SessionFolder, SessionOpError>;
}

/// Lists active or trashed folders under a filter.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderList {
    /// Parent folder filter.
    pub parent_folder_id: FolderFilter,
    /// Active or trashed scope.
    pub scope: ListScope,
}

impl Command for FolderList {
    type Reply = Result<Vec<SessionFolder>, SessionOpError>;
}

/// Stage-1 soft delete moving a folder and its active descendants to trash under one batch ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderDelete {
    /// Target folder identifier.
    pub folder_id: FolderId,
}

impl Command for FolderDelete {
    type Reply = Result<TrashBatchId, SessionOpError>;
}

/// Restores a trashed folder and items sharing its `trash_batch_id`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderRestore {
    /// Target folder identifier.
    pub folder_id: FolderId,
}

impl Command for FolderRestore {
    type Reply = Result<SessionFolder, SessionOpError>;
}

/// Stage-2 permanent deletion of a trashed folder and all nested sessions/history.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderPurge {
    /// Target folder identifier.
    pub folder_id: FolderId,
}

impl Command for FolderPurge {
    type Reply = Result<(), SessionOpError>;
}

/// Folder lifecycle action emitted in [`FolderChanged`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FolderChangeAction {
    /// Folder created.
    Created,
    /// Folder renamed.
    Renamed,
    /// Folder moved.
    Moved,
    /// Folder soft-deleted to trash.
    Trashed,
    /// Folder restored from trash.
    Restored,
    /// Folder permanently purged.
    Purged,
}

/// Broadcast when a folder is created, renamed, moved, trashed, restored, or purged.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderChanged {
    /// Affected folder identifier.
    pub folder_id: FolderId,
    /// Change action.
    pub action: FolderChangeAction,
}

impl Event for FolderChanged {}
