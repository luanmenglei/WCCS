//! Small, durable file replacements used by the fixed preparation templates.
use crate::{host::Result, local_state::persist};
use serde::{Deserialize, Serialize};
mod conditional;
use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wccs_protocol::digest;
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
};

const MAX_FILE_BYTES: usize = 256 * 1024;
const MAX_JOURNAL_BYTES: usize = 16 * 1024 * 1024;

#[derive(Deserialize, Serialize)]
pub struct Update {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_id: Option<String>,
    pub path: PathBuf,
    pub content: Vec<u8>,
    pub previous: Option<Vec<u8>>,
}
#[derive(Deserialize, Serialize)]
pub struct Journal {
    pub schema: u32,
    pub job_id: String,
    pub phase: String,
    pub completion: String,
    pub files: Vec<Update>,
}
pub fn bytes_digest(bytes: &[u8]) -> String {
    // Packages contain UTF-8, while shortcut transactions may contain binary data.
    wccs_protocol::bytes_digest(bytes)
}
pub fn guard_directory(path: &Path, create: bool) -> Result<Vec<fs::File>> {
    guard_chain(path, create, DirectoryUse::Publish)
}

pub(crate) fn guard_recovery_root(path: &Path) -> Result<Vec<fs::File>> {
    guard_chain(path, false, DirectoryUse::Inspect)
}

#[derive(Clone, Copy)]
pub(crate) enum DirectoryUse {
    Publish,
    Inspect,
    Clean,
}

fn guard_chain(path: &Path, create: bool, usage: DirectoryUse) -> Result<Vec<fs::File>> {
    // Windows canonicalize() returns verbatim drive paths. Use the validated drive
    // form for component traversal too, so the bare prefix is never opened as a directory.
    let value = path.to_str().ok_or("target_path_invalid")?;
    let value = value.strip_prefix(r"\\?\").unwrap_or(value);
    let path = Path::new(value);
    if !(wccs_protocol::preparation::directory(value)
        || (!create
            && (wccs_protocol::recovery::volume_root(value)
                || (value.len() > 3
                    && value.is_char_boundary(3)
                    && wccs_protocol::recovery::volume_root(&value[..3])
                    && wccs_protocol::recovery::relative(&value[3..].replace('\\', "/"))))))
    {
        return Err("target_path_invalid".into());
    }
    let mut current = PathBuf::new();
    let mut guards = Vec::new();
    for component in path.components() {
        current.push(component);
        if !current.has_root() {
            continue;
        }
        if create && !current.exists() {
            fs::create_dir(&current)?;
        }
        guards.push(guard_component(&current, usage)?);
    }
    Ok(guards)
}
/// The caller holds every parent. Opening the entry itself prevents following a junction.
pub(crate) fn guard_component(path: &Path, usage: DirectoryUse) -> Result<fs::File> {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
    use windows::Win32::Storage::FileSystem::{
        DELETE, FILE_READ_ATTRIBUTES, FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE,
    };
    // Renaming a child into its parent needs write sharing on that parent. All modes
    // deny deletion of the directory itself. Recovery edits only through scanned handles.
    let (extra_access, share) = match usage {
        DirectoryUse::Publish => (0, FILE_SHARE_READ | FILE_SHARE_WRITE),
        DirectoryUse::Inspect => (0, FILE_SHARE_READ),
        DirectoryUse::Clean => (DELETE.0, FILE_SHARE_READ),
    };
    let file = fs::OpenOptions::new()
        // Attributes-only handles do not participate in Windows sharing checks.
        .access_mode(FILE_TRAVERSE.0 | FILE_READ_ATTRIBUTES.0 | extra_access)
        .share_mode(share.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    let metadata = file.metadata()?;
    if !metadata.is_dir() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
        return Err("target_reparse_point".into());
    }
    Ok(file)
}
/// Check the opened object before reading it as a privileged service. A hard link
/// can name a file from outside the selected tree without being a reparse point.
pub(crate) fn regular_length(file: &fs::File) -> Result<u64> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_DIRECTORY, GetFileInformationByHandle,
        },
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: file owns the handle and the output structure lives through this call.
    unsafe { GetFileInformationByHandle(HANDLE(file.as_raw_handle()), &mut info)? };
    if info.dwFileAttributes & (FILE_ATTRIBUTE_DIRECTORY.0 | FILE_ATTRIBUTE_REPARSE_POINT.0) != 0 {
        return Err("target_reparse_point".into());
    }
    if info.nNumberOfLinks != 1 {
        return Err("target_link_count_invalid".into());
    }
    Ok(u64::from(info.nFileSizeHigh) << 32 | u64::from(info.nFileSizeLow))
}

fn volume_file_id(handle: &fs::File) -> Result<Vec<u8>> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{FILE_ID_INFO, FileIdInfo, GetFileInformationByHandleEx},
    };
    let mut info = FILE_ID_INFO::default();
    // SAFETY: the pinned directory handle and sized, writable FILE_ID_INFO outlive the call.
    unsafe {
        GetFileInformationByHandleEx(
            HANDLE(handle.as_raw_handle()),
            FileIdInfo,
            (&raw mut info).cast(),
            size_of::<FILE_ID_INFO>() as u32,
        )
    }
    .map_err(|_| "directory_identity_unavailable")?;
    if info.FileId.Identifier == [0; 16] {
        return Err("directory_identity_unavailable".into());
    }
    let mut bytes = Vec::with_capacity(32);
    bytes.extend_from_slice(&info.VolumeSerialNumber.to_le_bytes());
    bytes.extend_from_slice(&info.FileId.Identifier);
    Ok(bytes)
}

pub(crate) fn directory_identity(handle: &fs::File) -> Result<String> {
    use std::os::windows::fs::MetadataExt;
    let mut bytes = volume_file_id(handle)?;
    bytes.extend_from_slice(&handle.metadata()?.creation_time().to_le_bytes());
    Ok(wccs_protocol::bytes_digest(&bytes))
}

pub(crate) fn read_regular(path: &Path, maximum: u64) -> Result<Option<Vec<u8>>> {
    let Some(file) = open_read(path)? else {
        return Ok(None);
    };
    Ok(Some(read_handle(&file, maximum)?))
}

fn open_read(path: &Path) -> Result<Option<fs::File>> {
    use std::os::windows::fs::OpenOptionsExt;
    match fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
    {
        Ok(file) => Ok(Some(file)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn read_handle(mut file: &fs::File, maximum: u64) -> Result<Vec<u8>> {
    let length = regular_length(file)?;
    if length > maximum {
        return Err("target_file_invalid".into());
    }
    let mut bytes = vec![0; usize::try_from(length)?];
    file.read_exact(&mut bytes)?;
    Ok(bytes)
}
pub(crate) fn read_file(path: &Path) -> Result<Option<Vec<u8>>> {
    read_regular(path, MAX_FILE_BYTES as u64)
}
fn save(path: &Path, journal: &Journal) -> Result<()> {
    let bytes = serde_json::to_vec(journal)?;
    // Reserve the longest phase name before applying the first change. JSON-encoded
    // previous bytes also count towards the restart reader's size limit.
    if journal.phase == "prepared"
        && bytes.len() + ("rolling_back".len() - "prepared".len()) > MAX_JOURNAL_BYTES
    {
        return Err("preparation_journal_size".into());
    }
    persist(path, &bytes).map_err(|_| "preparation_journal_failed".into())
}
/// The phase changes during rollback. The ordered output paths and both byte images must stay fixed.
pub(crate) fn snapshot_digest(journal: &Journal, command_digest: &str) -> Result<String> {
    Ok(wccs_protocol::bytes_digest(&serde_json::to_vec(&(
        command_digest,
        &journal.job_id,
        &journal.completion,
        &journal.files,
    ))?))
}

fn valid_output(path: &Path) -> bool {
    let Some(value) = path.to_str() else {
        return false;
    };
    let value = value.strip_prefix(r"\\?\").unwrap_or(value);
    value
        .get(..3)
        .is_some_and(wccs_protocol::recovery::volume_root)
        && wccs_protocol::recovery::relative(&value[3..].replace('\\', "/"))
}

pub(crate) fn job_filename(job: &str) -> Result<String> {
    let name = format!("{job}.json");
    if !wccs_protocol::valid_id(job) || !wccs_protocol::recovery::relative(&name) {
        return Err("preparation_job_id_invalid".into());
    }
    Ok(name)
}

pub fn apply(
    journal_path: &Path,
    job: &str,
    completion: &str,
    files: Vec<(PathBuf, Vec<u8>)>,
    bind: impl FnOnce(&Journal) -> Result<()>,
    mut authorized: impl FnMut() -> bool,
    verify: impl FnOnce(&[Update]) -> Result<()>,
) -> Result<Journal> {
    if journal_path.file_name() != Some(std::ffi::OsStr::new(&job_filename(job)?)) {
        return Err("preparation_job_id_mismatch".into());
    }
    if files.is_empty()
        || files.len() > 96
        || files
            .iter()
            .any(|(path, bytes)| !valid_output(path) || bytes.len() > MAX_FILE_BYTES)
        || files.iter().map(|(_, bytes)| bytes.len()).sum::<usize>() > 2 * 1024 * 1024
    {
        return Err("preparation_output_limit".into());
    }
    let targets: std::collections::HashSet<_> = files
        .iter()
        .map(|(path, _)| path.to_string_lossy().to_ascii_lowercase())
        .collect();
    if targets.len() != files.len() {
        return Err("duplicate_output_path".into());
    }
    let started = Instant::now();
    let mut guards = Vec::new();
    let mut updates = Vec::new();
    let mut staged = Vec::new();
    for (path, content) in files {
        guards.extend(guard_directory(
            path.parent().ok_or("target_parent_missing")?,
            true,
        )?);
        let parent_id = Some(directory_identity(
            guards.last().ok_or("target_parent_missing")?,
        )?);
        let (previous, file_id, new_file) = match open_read(&path)? {
            Some(file) => {
                let previous = read_handle(&file, MAX_FILE_BYTES as u64)?;
                if previous != content {
                    conditional::check_update_volume(&file)?;
                }
                (Some(previous), volume_file_id(&file)?, None)
            }
            None => {
                let mut stage = crate::local_state::StagedFile::create(&path)?;
                stage.file.write_all(&content)?;
                (None, volume_file_id(&stage.file)?, Some(stage))
            }
        };
        staged.push(new_file);
        updates.push(Update {
            file_id: Some(bytes_digest(&file_id)),
            parent_id,
            path,
            content,
            previous,
        });
    }
    let mut journal = Journal {
        schema: 3,
        job_id: job.into(),
        phase: "prepared".into(),
        completion: completion.into(),
        files: updates,
    };
    bind(&journal)?;
    save(journal_path, &journal)?;
    let operation = (|| -> Result<()> {
        journal.phase = "applying".into();
        save(journal_path, &journal)?;
        for (update, stage) in journal.files.iter().zip(staged) {
            if started.elapsed() > Duration::from_secs(60) || !authorized() {
                return Err("preparation_authorization_ended".into());
            }
            match (&update.previous, stage) {
                (None, Some(stage)) => stage.commit(false)?,
                (Some(previous), None) if previous != &update.content => {
                    conditional::replace(update, previous, &update.content)?;
                }
                (Some(_), None) => {}
                _ => return Err("preparation_staging_mismatch".into()),
            }
        }
        let _published = pin_published(&journal)?;
        verify(&journal.files)?;
        if started.elapsed() > Duration::from_secs(60) || !authorized() {
            return Err("preparation_authorization_ended".into());
        }
        journal.phase = "committed".into();
        save(journal_path, &journal)?;
        Ok(())
    })();
    if operation.is_err() {
        rollback(journal_path, &mut journal).map_err(|_| "rollback_failed")?;
        return Err("rollback_complete".into());
    }
    Ok(journal)
}
fn pin_output_parent(update: &Update) -> Result<Vec<fs::File>> {
    let guards = guard_directory(update.path.parent().ok_or("target_parent_missing")?, false)?;
    if let Some(expected) = &update.parent_id
        && &directory_identity(guards.last().ok_or("target_parent_missing")?)? != expected
    {
        return Err("preparation_output_directory_changed".into());
    }
    Ok(guards)
}

fn check_file_id(update: &Update, file: &fs::File) -> Result<()> {
    if let Some(expected) = &update.file_id
        && bytes_digest(&volume_file_id(file)?) != *expected
    {
        return Err("preparation_file_changed".into());
    }
    Ok(())
}

fn pin_published(journal: &Journal) -> Result<Vec<fs::File>> {
    let mut files = Vec::new();
    for update in &journal.files {
        let file = open_read(&update.path)?.ok_or("preparation_verify_failed")?;
        check_file_id(update, &file)?;
        if read_handle(&file, MAX_FILE_BYTES as u64)? != update.content {
            return Err("preparation_verify_failed".into());
        }
        files.push(file);
    }
    Ok(files)
}

pub fn rollback(path: &Path, journal: &mut Journal) -> Result<()> {
    // Validate the entire batch before touching a destination. Keep all parent directories pinned.
    let mut guards = Vec::new();
    for update in &journal.files {
        guards.extend(pin_output_parent(update)?);
        let current = if let Some(file) = open_read(&update.path)? {
            check_file_id(update, &file)?;
            Some(read_handle(&file, MAX_FILE_BYTES as u64)?)
        } else {
            None
        };
        if current != update.previous && current.as_deref() != Some(&update.content) {
            return Err("rollback_external_change".into());
        }
    }
    journal.phase = "rolling_back".into();
    save(path, journal)?;
    for update in journal.files.iter().rev() {
        let current = read_file(&update.path)?;
        if current == update.previous {
            continue;
        }
        if current.as_deref() != Some(&update.content) {
            return Err("rollback_external_change".into());
        }
        if let Some(previous) = &update.previous {
            conditional::replace(update, &update.content, previous)?;
        } else {
            conditional::delete(update)?;
        }
    }
    journal.phase = "rolled_back".into();
    save(path, journal)
}
fn read_journal(path: &Path) -> Result<Option<Journal>> {
    let Some(bytes) = read_regular(path, MAX_JOURNAL_BYTES as u64)? else {
        return Ok(None);
    };
    let journal: Journal = serde_json::from_slice(&bytes)?;
    if !matches!(journal.schema, 1..=3)
        || path.file_name() != Some(std::ffi::OsStr::new(&job_filename(&journal.job_id)?))
        || journal.files.is_empty()
        || journal.files.len() > 96
        || journal.files.iter().any(|f| {
            (journal.schema == 3 && f.file_id.as_ref().is_none_or(|id| id.len() != 64))
                || (journal.schema >= 2 && f.parent_id.as_ref().is_none_or(|id| id.len() != 64))
                || !valid_output(&f.path)
                || f.content.len() > MAX_FILE_BYTES
                || f.previous
                    .as_ref()
                    .is_some_and(|b| b.len() > MAX_FILE_BYTES)
        })
        || ![
            "prepared",
            "applying",
            "committed",
            "rolling_back",
            "rolled_back",
        ]
        .contains(&journal.phase.as_str())
        || !["desktop_updated", "scripts_activated"].contains(&journal.completion.as_str())
    {
        return Err("preparation_journal_invalid".into());
    }
    Ok(Some(journal))
}

pub fn recover(
    path: &Path,
    verify: impl FnOnce(&Journal) -> Result<()>,
) -> Result<Option<Journal>> {
    let directory = path.parent().ok_or("preparation_directory_missing")?;
    if !directory.try_exists()? {
        return Ok(None);
    }
    let _guards = guard_directory(&std::path::absolute(directory)?, false)?;
    let Some(mut journal) = read_journal(path)? else {
        return Ok(None);
    };
    verify(&journal)?;
    recover_verified(path, &mut journal)?;
    Ok(Some(journal))
}

fn recover_verified(path: &Path, journal: &mut Journal) -> Result<()> {
    if journal.phase == "committed" {
        let mut parents = Vec::new();
        for update in &journal.files {
            parents.extend(pin_output_parent(update)?);
        }
        pin_published(journal).map_err(|_| "committed_output_changed")?;
    } else if journal.phase != "rolled_back" {
        rollback(path, journal)?;
    }
    Ok(())
}
/// Failed terminal receipts remain immutable. Retry their unfinished rollback
/// before accepting another job; never overwrite an externally modified file.
pub fn recover_pending(directory: &Path, verify: impl Fn(&Journal) -> Result<()>) -> Result<()> {
    if !directory.try_exists()? {
        return Ok(());
    }
    let _guards = guard_directory(&std::path::absolute(directory)?, false)?;
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().and_then(|v| v.to_str()) != Some("json") {
            continue;
        }
        let mut journal = read_journal(&path)?.ok_or("preparation_journal_missing")?;
        if !["committed", "rolled_back"].contains(&journal.phase.as_str()) {
            verify(&journal)?;
            recover_verified(&path, &mut journal)?;
        }
    }
    Ok(())
}
pub fn owned_root(root: &Path, owner: &str) -> Result<(PathBuf, Vec<u8>)> {
    let _guards = guard_directory(root, true)?;
    let marker = root.join(".wccs-owner.json");
    let bytes = serde_json::to_vec(&serde_json::json!({"schema_version":1,"owner":digest(owner)}))?;
    match read_file(&marker)? {
        Some(previous) if previous != bytes => return Err("target_ownership_conflict".into()),
        None if fs::read_dir(root)?.next().is_some() => return Err("target_not_empty".into()),
        None => {
            persist(&marker, &bytes).map_err(|_| "ownership_marker_failed")?;
        }
        _ => {}
    }
    Ok((marker, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn guarded_publication_pins_parents_and_allows_child_replacement() {
        let root = std::env::temp_dir().join(format!("wccs-publish-{}", wccs_protocol::token()));
        let parent = root.join("parent");
        let output = parent.join("output");
        let guards = guard_directory(&output, true).unwrap();
        assert!(fs::rename(&output, parent.join("other")).is_err());
        assert!(fs::rename(&parent, root.join("moved")).is_err());
        let file = output.join("content");
        crate::local_state::atomic_replace(&file, b"one").unwrap();
        crate::local_state::atomic_replace(&file, b"two").unwrap();
        assert_eq!(fs::read(file).unwrap(), b"two");
        drop(guards);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn a_same_content_arrival_is_preserved_on_create_and_rollback() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("wccs-create-race-{}", wccs_protocol::token()));
        fs::create_dir(&root)?;
        let target = root.join("new.cmd");
        let journal = root.join("job.json");
        let returned = apply(
            &journal,
            "job",
            "scripts_activated",
            vec![(target.clone(), b"same".to_vec())],
            |_| {
                fs::write(&target, b"same")?;
                Ok(())
            },
            || true,
            |_| Ok(()),
        );
        assert_eq!(returned.err().unwrap().to_string(), "rollback_failed");
        assert_eq!(fs::read(&target)?, b"same");
        assert!(recover(&journal, |_| Ok(())).is_err());
        fs::rename(&target, root.join("user-copy.cmd"))?;
        assert_eq!(recover(&journal, |_| Ok(()))?.unwrap().phase, "rolled_back");
        assert_eq!(fs::read(root.join("user-copy.cmd"))?, b"same");
        assert_eq!(fs::read_dir(&root)?.count(), 2);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn verified_outputs_stay_pinned_through_final_authorization() -> Result<()> {
        let root = std::env::temp_dir().join(format!("wccs-pinned-{}", wccs_protocol::token()));
        fs::create_dir(&root)?;
        let first = root.join("first");
        let second = root.join("second");
        fs::write(&first, b"previous")?;
        let journal = root.join("job.json");
        let verified = std::cell::Cell::new(false);
        apply(
            &journal,
            "job",
            "scripts_activated",
            vec![
                (first.clone(), b"one".to_vec()),
                (second.clone(), b"two".to_vec()),
            ],
            |_| Ok(()),
            || {
                if verified.get() {
                    assert!(fs::write(&first, b"other").is_err());
                    assert!(fs::rename(&second, root.join("moved")).is_err());
                }
                true
            },
            |_| {
                assert_eq!(fs::read(&first)?, b"one");
                verified.set(true);
                Ok(())
            },
        )?;
        assert!(verified.get());
        fs::write(&first, b"edited after commit")?;
        assert!(recover(&journal, |_| Ok(())).is_err());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn oversized_rollback_snapshot_is_rejected_before_writing() {
        let root = std::env::temp_dir().join(format!("wccs-budget-{}", wccs_protocol::token()));
        fs::create_dir(&root).unwrap();
        let state = root.join("job.json");
        let previous = vec![255; MAX_FILE_BYTES];
        let mut outputs = Vec::new();
        for i in 0..16 {
            let path = root.join(format!("{i}.bin"));
            fs::write(&path, &previous).unwrap();
            outputs.push((path, vec![1]));
        }
        let error = apply(
            &state,
            "job",
            "desktop_updated",
            outputs,
            |_| Ok(()),
            || true,
            |_| Ok(()),
        )
        .err()
        .unwrap();
        assert_eq!(error.to_string(), "preparation_journal_size");
        assert!(!state.exists());
        for entry in fs::read_dir(&root).unwrap() {
            assert_eq!(fs::read(entry.unwrap().path()).unwrap(), previous);
        }
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn snapshot_reads_only_a_bounded_file_without_an_active_writer() {
        let path = std::env::temp_dir().join(format!("wccs-read-{}", wccs_protocol::token()));
        fs::write(&path, b"data").unwrap();
        let writer = fs::OpenOptions::new().write(true).open(&path).unwrap();
        assert!(read_file(&path).is_err());
        drop(writer);
        assert!(read_regular(&path, 3).is_err());
        assert_eq!(read_regular(&path, 4).unwrap().unwrap(), b"data");
        fs::remove_file(&path).unwrap();
        assert!(read_file(&path).unwrap().is_none());
    }
    #[test]
    fn locked_destination_rolls_back_prior_file_and_removes_temporary() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!("wccs-lock-{}", wccs_protocol::token()));
        fs::create_dir(&root).unwrap();
        let first = root.join("first.txt");
        let locked = root.join("locked.txt");
        fs::write(&first, b"first-old").unwrap();
        fs::write(&locked, b"locked-old").unwrap();
        let handle = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .open(&locked)
            .unwrap();
        let unrelated = locked.with_extension("wccs-locked-job.tmp");
        fs::write(&unrelated, b"keep").unwrap();
        let state = root.join("locked-job.json");
        let error = apply(
            &state,
            "locked-job",
            "desktop_updated",
            vec![
                (first.clone(), b"first-new".to_vec()),
                (locked.clone(), b"locked-new".to_vec()),
            ],
            |_| Ok(()),
            || true,
            |_| Ok(()),
        )
        .err()
        .unwrap();
        assert_eq!(error.to_string(), "rollback_complete");
        assert_eq!(fs::read(&first).unwrap(), b"first-old");
        assert_eq!(fs::read(&locked).unwrap(), b"locked-old");
        assert_eq!(fs::read(unrelated).unwrap(), b"keep");
        assert_eq!(fs::read_dir(&root).unwrap().count(), 4);
        assert_eq!(
            recover(&state, |_| Ok(())).unwrap().unwrap().phase,
            "rolled_back"
        );
        drop(handle);
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn committed_restart_verifies_content_and_failed_verifier_restores_old_bytes() {
        let root =
            std::env::temp_dir().join(format!("wccs-file-commit-{}", wccs_protocol::token()));
        fs::create_dir(&root).unwrap();
        let file = root.join("active.json");
        let state = root.join("job.json");
        fs::write(&file, b"old").unwrap();
        assert!(
            apply(
                &state,
                "job",
                "scripts_activated",
                vec![(file.clone(), b"new".to_vec())],
                |_| Ok(()),
                || true,
                |_| Err("account_access_denied".into())
            )
            .is_err()
        );
        assert_eq!(fs::read(&file).unwrap(), b"old");
        apply(
            &state,
            "job",
            "scripts_activated",
            vec![(file.clone(), b"new".to_vec())],
            |_| Ok(()),
            || true,
            |_| Ok(()),
        )
        .unwrap();
        assert_eq!(
            recover(&state, |_| Ok(())).unwrap().unwrap().phase,
            "committed"
        );
        fs::write(&file, b"external").unwrap();
        assert!(recover(&state, |_| Ok(())).is_err());
        assert_eq!(fs::read(&file).unwrap(), b"external");
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn interrupted_apply_rolls_back_and_retry_preserves_external_edits() {
        let root = std::env::temp_dir().join(format!("wccs-files-{}", wccs_protocol::token()));
        fs::create_dir(&root).unwrap();
        let a = root.join("a");
        let b = root.join("b");
        let state = root.join("job.json");
        fs::write(&a, b"before").unwrap();
        let mut calls = 0;
        assert!(
            apply(
                &state,
                "job",
                "desktop_updated",
                vec![(a.clone(), b"after".to_vec()), (b.clone(), b"new".to_vec())],
                |_| Ok(()),
                || {
                    calls += 1;
                    calls < 2
                },
                |_| Ok(())
            )
            .is_err()
        );
        assert_eq!(fs::read(&a).unwrap(), b"before");
        assert!(!b.exists());
        assert_eq!(
            recover(&state, |_| Ok(())).unwrap().unwrap().phase,
            "rolled_back"
        );
        let mut journal = Journal {
            schema: 1,
            job_id: "job".into(),
            phase: "applying".into(),
            completion: "desktop_updated".into(),
            files: vec![Update {
                file_id: None,
                parent_id: None,
                path: a.clone(),
                content: b"after".to_vec(),
                previous: Some(b"before".to_vec()),
            }],
        };
        fs::write(&a, b"external").unwrap();
        save(&state, &journal).unwrap();
        assert!(rollback(&state, &mut journal).is_err());
        assert_eq!(fs::read(&a).unwrap(), b"external");
        assert!(recover_pending(&root, |_| Ok(())).is_err());
        fs::write(&a, b"after").unwrap();
        recover_pending(&root, |_| Ok(())).unwrap();
        assert_eq!(fs::read(&a).unwrap(), b"before");
        fs::remove_dir_all(root).unwrap();
    }
}
