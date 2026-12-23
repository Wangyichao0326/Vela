//! Folder hierarchy and two-stage trash operations for [`super::InMemoryStore`].

use std::collections::{HashSet, VecDeque};

use vela_protocol::contracts::session::{ListScope, SessionOpError};
use vela_protocol::contracts::session_folder::{
    FolderCreate, FolderDelete, FolderFilter, FolderList, FolderMove, FolderPurge, FolderRename,
    FolderRestore, SessionFolder,
};
use vela_protocol::{FolderId, SessionId, TrashBatchId};

use crate::store::guard::{
    next_folder_id, next_trash_batch_id, now_timestamp, validate_folder_name,
};

use super::InMemoryData;

pub(super) fn create_folder(
    data: &mut InMemoryData,
    cmd: FolderCreate,
) -> Result<SessionFolder, SessionOpError> {
    validate_folder_name(&cmd.name)?;
    if let Some(ref pid) = cmd.parent_folder_id {
        ensure_active_folder(data, pid)?;
    }
    ensure_unique_sibling_name(data, cmd.parent_folder_id.as_ref(), &cmd.name, None)?;

    let folder_id = next_folder_id()?;
    let now = now_timestamp();
    let folder = SessionFolder {
        folder_id: folder_id.clone(),
        name: cmd.name,
        parent_folder_id: cmd.parent_folder_id,
        created_at: now,
        updated_at: now,
        deleted_at: None,
        trash_batch_id: None,
    };
    data.folders.insert(folder_id, folder.clone());
    Ok(folder)
}

pub(super) fn rename_folder(
    data: &mut InMemoryData,
    cmd: FolderRename,
) -> Result<SessionFolder, SessionOpError> {
    validate_folder_name(&cmd.name)?;
    let parent_id = {
        let folder = ensure_active_folder(data, &cmd.folder_id)?;
        folder.parent_folder_id.clone()
    };
    ensure_unique_sibling_name(data, parent_id.as_ref(), &cmd.name, Some(&cmd.folder_id))?;

    let folder = data
        .folders
        .get_mut(&cmd.folder_id)
        .ok_or(SessionOpError::FolderNotFound(cmd.folder_id))?;
    folder.name = cmd.name;
    folder.updated_at = now_timestamp();
    Ok(folder.clone())
}

pub(super) fn move_folder(
    data: &mut InMemoryData,
    cmd: FolderMove,
) -> Result<SessionFolder, SessionOpError> {
    let name = {
        let folder = ensure_active_folder(data, &cmd.folder_id)?;
        folder.name.clone()
    };

    if let Some(ref new_parent_id) = cmd.new_parent_id {
        if new_parent_id == &cmd.folder_id {
            return Err(SessionOpError::FolderCycle);
        }
        ensure_active_folder(data, new_parent_id)?;
        if is_descendant_or_self(data, new_parent_id, &cmd.folder_id) {
            return Err(SessionOpError::FolderCycle);
        }
    }

    ensure_unique_sibling_name(
        data,
        cmd.new_parent_id.as_ref(),
        &name,
        Some(&cmd.folder_id),
    )?;

    let folder = data
        .folders
        .get_mut(&cmd.folder_id)
        .ok_or(SessionOpError::FolderNotFound(cmd.folder_id))?;
    folder.parent_folder_id = cmd.new_parent_id;
    folder.updated_at = now_timestamp();
    Ok(folder.clone())
}

pub(super) fn list_folders(data: &InMemoryData, cmd: &FolderList) -> Vec<SessionFolder> {
    let mut items: Vec<SessionFolder> = data
        .folders
        .values()
        .filter(|f| match cmd.scope {
            ListScope::Active => f.deleted_at.is_none(),
            ListScope::Trashed => f.deleted_at.is_some(),
        })
        .filter(|f| match &cmd.parent_folder_id {
            FolderFilter::All => true,
            FolderFilter::RootOnly => f.parent_folder_id.is_none(),
            FolderFilter::InFolder(pid) => f.parent_folder_id.as_ref() == Some(pid),
        })
        .cloned()
        .collect();

    items.sort_by(|a, b| {
        a.name
            .cmp(&b.name)
            .then_with(|| a.folder_id.cmp(&b.folder_id))
    });
    items
}

pub(super) fn delete_folder(
    data: &mut InMemoryData,
    cmd: &FolderDelete,
) -> Result<TrashBatchId, SessionOpError> {
    ensure_active_folder(data, &cmd.folder_id)?;
    let batch_id = next_trash_batch_id()?;
    let now = now_timestamp();

    let active_folder_ids = collect_descendant_folders(data, &cmd.folder_id, true);
    let active_folder_set: HashSet<FolderId> = active_folder_ids.iter().cloned().collect();

    for fid in &active_folder_ids {
        if let Some(folder) = data.folders.get_mut(fid) {
            folder.deleted_at = Some(now);
            folder.trash_batch_id = Some(batch_id.clone());
            folder.updated_at = now;
        }
    }

    let directly_affected_sessions: HashSet<SessionId> = data
        .sessions
        .values()
        .filter(|s| {
            s.meta.deleted_at.is_none()
                && s.meta
                    .folder_id
                    .as_ref()
                    .is_some_and(|fid| active_folder_set.contains(fid))
        })
        .map(|s| s.meta.session_id.clone())
        .collect();

    let child_sessions: Vec<SessionId> = data
        .sessions
        .values()
        .filter(|s| {
            s.meta.deleted_at.is_none()
                && s.meta
                    .parent_session_id
                    .as_ref()
                    .is_some_and(|pid| directly_affected_sessions.contains(pid))
        })
        .map(|s| s.meta.session_id.clone())
        .collect();

    for sid in directly_affected_sessions.into_iter().chain(child_sessions) {
        if let Some(ses) = data.sessions.get_mut(&sid) {
            ses.meta.deleted_at = Some(now);
            ses.meta.trash_batch_id = Some(batch_id.clone());
            ses.meta.updated_at = now;
        }
    }

    Ok(batch_id)
}

pub(super) fn restore_folder(
    data: &mut InMemoryData,
    cmd: FolderRestore,
) -> Result<SessionFolder, SessionOpError> {
    let (batch_id, target_parent, name) = {
        let folder = data
            .folders
            .get(&cmd.folder_id)
            .ok_or_else(|| SessionOpError::FolderNotFound(cmd.folder_id.clone()))?;
        if folder.deleted_at.is_none() {
            return Err(SessionOpError::InvalidOperation(
                "folder is not in trash".to_owned(),
            ));
        }
        let parent = folder.parent_folder_id.clone().filter(|pid| {
            data.folders
                .get(pid)
                .is_some_and(|p| p.deleted_at.is_none())
        });
        (folder.trash_batch_id.clone(), parent, folder.name.clone())
    };

    ensure_unique_sibling_name(data, target_parent.as_ref(), &name, Some(&cmd.folder_id))?;

    let now = now_timestamp();
    if let Some(ref bid) = batch_id {
        for folder in data.folders.values_mut() {
            if folder.trash_batch_id.as_ref() == Some(bid) {
                folder.deleted_at = None;
                folder.trash_batch_id = None;
                folder.updated_at = now;
            }
        }
        for ses in data.sessions.values_mut() {
            if ses.meta.trash_batch_id.as_ref() == Some(bid) {
                ses.meta.deleted_at = None;
                ses.meta.trash_batch_id = None;
                ses.meta.updated_at = now;
            }
        }
    }

    let folder = data
        .folders
        .get_mut(&cmd.folder_id)
        .ok_or(SessionOpError::FolderNotFound(cmd.folder_id))?;
    folder.parent_folder_id = target_parent;
    folder.deleted_at = None;
    folder.trash_batch_id = None;
    folder.updated_at = now;
    Ok(folder.clone())
}

pub(super) fn purge_folder(
    data: &mut InMemoryData,
    cmd: &FolderPurge,
) -> Result<(), SessionOpError> {
    let folder = data
        .folders
        .get(&cmd.folder_id)
        .ok_or_else(|| SessionOpError::FolderNotFound(cmd.folder_id.clone()))?;
    if folder.deleted_at.is_none() {
        return Err(SessionOpError::NotInTrash);
    }

    let folder_ids: HashSet<FolderId> = collect_descendant_folders(data, &cmd.folder_id, false)
        .into_iter()
        .collect();

    let session_ids: HashSet<SessionId> = data
        .sessions
        .values()
        .filter(|s| {
            s.meta
                .folder_id
                .as_ref()
                .is_some_and(|fid| folder_ids.contains(fid))
        })
        .map(|s| s.meta.session_id.clone())
        .collect();

    let child_session_ids: Vec<SessionId> = data
        .sessions
        .values()
        .filter(|s| {
            s.meta
                .parent_session_id
                .as_ref()
                .is_some_and(|pid| session_ids.contains(pid))
        })
        .map(|s| s.meta.session_id.clone())
        .collect();

    for sid in session_ids.into_iter().chain(child_session_ids) {
        data.sessions.remove(&sid);
    }
    for fid in folder_ids {
        data.folders.remove(&fid);
    }
    Ok(())
}

fn ensure_active_folder<'a>(
    data: &'a InMemoryData,
    folder_id: &FolderId,
) -> Result<&'a SessionFolder, SessionOpError> {
    let folder = data
        .folders
        .get(folder_id)
        .ok_or_else(|| SessionOpError::FolderNotFound(folder_id.clone()))?;
    if folder.deleted_at.is_some() {
        return Err(SessionOpError::InvalidOperation(format!(
            "folder is in trash: {folder_id}"
        )));
    }
    Ok(folder)
}

fn ensure_unique_sibling_name(
    data: &InMemoryData,
    parent_id: Option<&FolderId>,
    name: &str,
    exclude_id: Option<&FolderId>,
) -> Result<(), SessionOpError> {
    let duplicate = data.folders.values().any(|f| {
        f.deleted_at.is_none()
            && f.parent_folder_id.as_ref() == parent_id
            && f.name == name
            && Some(&f.folder_id) != exclude_id
    });
    if duplicate {
        return Err(SessionOpError::DuplicateFolderName {
            name: name.to_owned(),
        });
    }
    Ok(())
}

fn is_descendant_or_self(
    data: &InMemoryData,
    candidate_parent: &FolderId,
    ancestor: &FolderId,
) -> bool {
    let mut cursor = Some(candidate_parent.clone());
    let mut visited = HashSet::new();
    while let Some(id) = cursor {
        if &id == ancestor {
            return true;
        }
        if !visited.insert(id.clone()) {
            return true;
        }
        cursor = data
            .folders
            .get(&id)
            .and_then(|folder| folder.parent_folder_id.clone());
    }
    false
}

fn collect_descendant_folders(
    data: &InMemoryData,
    root_id: &FolderId,
    active_only: bool,
) -> Vec<FolderId> {
    let mut result = Vec::new();
    let mut queue = VecDeque::from([root_id.clone()]);
    let mut visited = HashSet::new();

    while let Some(current) = queue.pop_front() {
        if !visited.insert(current.clone()) {
            continue;
        }
        result.push(current.clone());
        for folder in data.folders.values() {
            if folder.parent_folder_id.as_ref() == Some(&current)
                && (!active_only || folder.deleted_at.is_none())
            {
                queue.push_back(folder.folder_id.clone());
            }
        }
    }
    result
}
