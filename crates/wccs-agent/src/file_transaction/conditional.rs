//! Conditional edits for already published preparation outputs.
use super::{MAX_FILE_BYTES, Update, check_file_id, read_handle};
use crate::{host::Result, local_state};
use std::{
    fs,
    io::{Seek, Write},
    os::windows::{
        fs::OpenOptionsExt,
        io::{AsRawHandle, FromRawHandle, OwnedHandle},
    },
};
use windows::{
    Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{
            CommitTransaction, CreateFileTransactedW, CreateTransaction, DELETE,
            FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_SHARE_MODE,
            OPEN_EXISTING,
        },
    },
    core::PCWSTR,
};

// Query the actual output volume before applying the batch.
pub(super) fn check_update_volume(file: &fs::File) -> Result<()> {
    use windows::Win32::{
        Storage::FileSystem::GetVolumeInformationByHandleW,
        System::SystemServices::FILE_SUPPORTS_TRANSACTIONS,
    };
    let mut flags = 0;
    // SAFETY: the file handle stays open and the writable flags live through this query.
    unsafe {
        GetVolumeInformationByHandleW(
            HANDLE(file.as_raw_handle()),
            None,
            None,
            None,
            Some(&mut flags),
            None,
        )
    }?;
    if flags & FILE_SUPPORTS_TRANSACTIONS == 0 {
        return Err("preparation_volume_transactions_unavailable".into());
    }
    Ok(())
}

pub(super) fn delete(update: &Update) -> Result<()> {
    let file = open_for_removal(update)?;
    local_state::remove_open_file(&file)?;
    Ok(())
}

fn open_for_removal(update: &Update) -> Result<fs::File> {
    let file = fs::OpenOptions::new()
        .access_mode(FILE_GENERIC_READ.0 | DELETE.0)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(&update.path)?;
    check_file_id(update, &file)?;
    if read_handle(&file, MAX_FILE_BYTES as u64)? != update.content {
        return Err("rollback_external_change".into());
    }
    Ok(file)
}

// Updating the existing stream keeps its file ID. TxF hides a partial write even if the
// process exits. Dropping an uncommitted transaction discards the tentative new bytes.
pub(super) fn replace(update: &Update, expected: &[u8], replacement: &[u8]) -> Result<()> {
    let transaction = begin()?;
    write_checked(&transaction, update, expected, replacement)?;
    // SAFETY: all transacted file handles are closed, and transaction remains owned here.
    unsafe { CommitTransaction(HANDLE(transaction.as_raw_handle())) }?;
    Ok(())
}

fn begin() -> Result<OwnedHandle> {
    // SAFETY: default attributes and transaction settings take no borrowed input.
    let handle = unsafe {
        CreateTransaction(
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            0,
            0,
            0,
            0,
            PCWSTR::null(),
        )
    }?;
    // SAFETY: CreateTransaction succeeded and returned a new CloseHandle-owned handle.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle.0) })
}

fn write_checked(
    transaction: &OwnedHandle,
    update: &Update,
    expected: &[u8],
    replacement: &[u8],
) -> Result<()> {
    let name = wccs_session::ipc::wide(&update.path);
    // SAFETY: name is terminated, the transaction is live, and OPEN_EXISTING grants a
    // private write view without truncating the ordinary file during validation.
    let handle = unsafe {
        CreateFileTransactedW(
            PCWSTR(name.as_ptr()),
            FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0,
            FILE_SHARE_MODE(0),
            None,
            OPEN_EXISTING,
            FILE_FLAG_OPEN_REPARSE_POINT,
            None,
            HANDLE(transaction.as_raw_handle()),
            None,
            None,
        )
    }?;
    // SAFETY: the successful open gives this File sole ownership until it closes before commit.
    let mut file = unsafe { fs::File::from_raw_handle(handle.0) };
    check_file_id(update, &file)?;
    if read_handle(&file, MAX_FILE_BYTES as u64)? != expected {
        return Err("preparation_file_changed".into());
    }
    file.rewind()?;
    file.write_all(replacement)?;
    file.set_len(replacement.len() as u64)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::file_transaction::{bytes_digest, volume_file_id};
    use std::{path::Path, process::Command};

    fn update(path: &Path) -> Result<Update> {
        let file = fs::File::open(path)?;
        Ok(Update {
            path: path.to_owned(),
            parent_id: None,
            file_id: Some(bytes_digest(&volume_file_id(&file)?)),
            content: b"new".to_vec(),
            previous: Some(b"original contents".to_vec()),
        })
    }

    #[test]
    fn file_cannot_change_between_transactional_validation_and_commit() -> Result<()> {
        let root = std::env::temp_dir().join(format!("wccs-txf-{}", wccs_protocol::token()));
        fs::create_dir(&root)?;
        let path = root.join("active.json");
        fs::write(&path, b"original contents")?;
        let entry = update(&path)?;
        let transaction = begin()?;
        write_checked(&transaction, &entry, b"original contents", b"new")?;
        assert_eq!(fs::read(&path)?, b"original contents");
        assert!(fs::write(&path, b"independent edit").is_err());
        assert!(fs::rename(&path, root.join("moved")).is_err());
        assert!(fs::remove_file(&path).is_err());
        // SAFETY: write_checked closed its handle, transaction is owned by this test.
        unsafe { CommitTransaction(HANDLE(transaction.as_raw_handle())) }?;
        assert_eq!(fs::read(&path)?, b"new");
        let deleting = open_for_removal(&entry)?;
        assert!(fs::rename(&path, root.join("moved")).is_err());
        assert!(fs::write(&path, b"independent edit").is_err());
        local_state::remove_open_file(&deleting)?;
        drop(deleting);
        assert!(!path.try_exists()?);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn process_exit_before_commit_preserves_original_bytes() -> Result<()> {
        const CHILD: &str = "WCCS_TEST_UNCOMMITTED_OUTPUT";
        if let Ok(token) = std::env::var(CHILD) {
            assert!(token.len() == 64 && token.bytes().all(|b| b.is_ascii_hexdigit()));
            let path = std::env::temp_dir()
                .join(format!("wccs-uncommitted-{token}"))
                .join("active.json");
            let entry = update(&path)?;
            let transaction = begin()?;
            write_checked(&transaction, &entry, b"original contents", b"new")?;
            std::process::exit(73);
        }
        let token = wccs_protocol::token();
        let root = std::env::temp_dir().join(format!("wccs-uncommitted-{token}"));
        fs::create_dir(&root)?;
        let path = root.join("active.json");
        fs::write(&path, b"original contents")?;
        let name = std::thread::current().name().unwrap().to_owned();
        let child = Command::new(std::env::current_exe()?)
            .args(["--exact", &name])
            .env(CHILD, token)
            .output()?;
        assert_eq!(
            child.status.code(),
            Some(73),
            "{}",
            String::from_utf8_lossy(&child.stdout)
        );
        assert_eq!(fs::read(&path)?, b"original contents");
        replace(&update(&path)?, b"original contents", b"new")?;
        assert_eq!(fs::read(&path)?, b"new");
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
