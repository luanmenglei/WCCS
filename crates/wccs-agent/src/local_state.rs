//! 凭据、任务和恢复日志共用的本机文件写入操作。
use crate::AgentResult as Result;
use std::{
    fs,
    io::{self, Write},
    os::windows::{ffi::OsStrExt, fs::OpenOptionsExt, io::AsRawHandle},
    path::{Path, PathBuf},
};
use windows::Win32::{
    Foundation::HANDLE,
    Storage::FileSystem::{
        DELETE, FILE_DISPOSITION_INFO, FILE_GENERIC_READ, FILE_GENERIC_WRITE, FILE_RENAME_INFO,
        FileDispositionInfo, FileRenameInfo, SetFileInformationByHandle,
    },
};

pub(crate) fn persist(path: &Path, bytes: &[u8]) -> Result<()> {
    Ok(atomic_replace(path, bytes)?)
}

pub(crate) fn delete_on_close(file: &fs::File, delete: bool) -> io::Result<()> {
    let info = FILE_DISPOSITION_INFO { DeleteFile: delete };
    // SAFETY: file owns the live handle with DELETE access; info lives through the call.
    unsafe {
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileDispositionInfo,
            (&info as *const FILE_DISPOSITION_INFO).cast(),
            size_of_val(&info) as u32,
        )?;
    }
    Ok(())
}

pub(crate) fn atomic_replace(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut staged = StagedFile::create(path)?;
    staged.file.write_all(bytes)?;
    staged.commit(true)
}

pub(crate) struct StagedFile {
    pub(crate) file: fs::File,
    target: PathBuf,
}

impl StagedFile {
    pub(crate) fn create(path: &Path) -> io::Result<Self> {
        let target = std::path::absolute(path)?;
        let temporary = target.with_file_name(format!(".wccs-{}.tmp", wccs_protocol::token()));
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .access_mode(FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0 | DELETE.0)
            .share_mode(0)
            .open(temporary)?;
        delete_on_close(&file, true)?;
        Ok(Self { file, target })
    }

    pub(crate) fn commit(self, replace: bool) -> io::Result<()> {
        self.commit_open(replace).map(drop)
    }

    pub(crate) fn commit_open(self, replace: bool) -> io::Result<fs::File> {
        let Self { file, target } = self;
        file.sync_all()?;
        delete_on_close(&file, false)?;
        if let Err(error) = rename_open_file(&file, &target, replace) {
            delete_on_close(&file, true)?;
            return Err(error);
        }
        Ok(file)
    }
}

pub(crate) fn remove_open_file(file: &fs::File) -> io::Result<()> {
    delete_on_close(file, true)
}

pub(crate) fn rename_open_file(file: &fs::File, target: &Path, replace: bool) -> io::Result<()> {
    let name: Vec<u16> = std::path::absolute(target)?
        .as_os_str()
        .encode_wide()
        .collect();
    let length = u32::try_from(size_of_val(name.as_slice()))
        .map_err(|_| io::Error::other("target_path_too_long"))?;
    let size = length
        .checked_add(size_of::<FILE_RENAME_INFO>() as u32)
        .ok_or_else(|| io::Error::other("target_path_too_long"))?;
    let mut buffer = vec![0usize; (size as usize).div_ceil(size_of::<usize>())];
    let info = buffer.as_mut_ptr().cast::<FILE_RENAME_INFO>();
    // SAFETY: the zeroed, pointer-aligned allocation holds the header, the entire UTF-16
    // name and a terminator. The caller owns the source handle throughout the rename.
    unsafe {
        (*info).Anonymous.ReplaceIfExists = replace;
        (*info).FileNameLength = length;
        std::ptr::copy_nonoverlapping(
            name.as_ptr(),
            (&raw mut (*info).FileName).cast(),
            name.len(),
        );
        SetFileInformationByHandle(
            HANDLE(file.as_raw_handle()),
            FileRenameInfo,
            info.cast(),
            size,
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn concurrent_state_files_keep_their_own_contents() {
        let root = std::env::temp_dir().join(format!("wccs-persist-{}", wccs_protocol::token()));
        fs::create_dir(&root).unwrap();
        let legacy = root.join("device.durable.tmp");
        fs::write(&legacy, b"existing file").unwrap();
        let targets = [
            "device.credential",
            "device.completed",
            "device.pending.json",
        ];
        let start = std::sync::Barrier::new(targets.len());
        std::thread::scope(|scope| {
            for name in targets {
                let path = root.join(name);
                let start = &start;
                scope.spawn(move || {
                    start.wait();
                    for revision in 0..8 {
                        let contents = format!("{name}-{revision}");
                        persist(&path, contents.as_bytes()).unwrap();
                        assert_eq!(fs::read(&path).unwrap(), contents.as_bytes());
                    }
                });
            }
        });
        assert_eq!(fs::read(legacy).unwrap(), b"existing file");
        assert_eq!(fs::read_dir(&root).unwrap().count(), targets.len() + 1);
        fs::remove_dir_all(root).unwrap();
    }
}
