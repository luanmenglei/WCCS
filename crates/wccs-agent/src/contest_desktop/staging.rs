//! Tracks only verified download copies. Desktop originals are never cleanup candidates.
use super::{
    DesktopFiles, DesktopMaterial, FileIdentity, file_identity, identify, material_matches,
    valid_run_id,
};
use crate::{
    file_transaction::{DirectoryUse, guard_component, guard_directory, read_regular},
    host::Result,
    local_state, login_windows,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    io::{ErrorKind, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};
use windows::Win32::{
    Foundation::{ERROR_DIR_NOT_EMPTY, HANDLE},
    Storage::FileSystem::{
        DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ, FILE_SHARE_READ,
    },
};

pub(super) const RECORD: &str = "staging.json";

#[derive(Serialize, Deserialize)]
struct Verified {
    material: DesktopMaterial,
    object: FileIdentity,
}

#[derive(Serialize, Deserialize)]
pub(super) struct Record {
    device: String,
    sid: String,
    profile: PathBuf,
    run: String,
    retained: FileIdentity,
    staged: FileIdentity,
    previous: FileIdentity,
    common: FileIdentity,
    copies: Vec<Verified>,
}

fn require_id(identity: FileIdentity) -> Result<FileIdentity> {
    if identity.index == 0 {
        return Err("desktop_staging_identity_unavailable".into());
    }
    Ok(identity)
}

impl Record {
    pub(super) fn new(
        device: &str,
        sid: &str,
        profile: &Path,
        run: &str,
        state: &Path,
    ) -> Result<Self> {
        let retained = profile.join(format!("WCCS-desktop-{run}"));
        let required = |path: &Path| -> Result<FileIdentity> {
            require_id(identify(path)?.ok_or("desktop_staging_missing")?)
        };
        Ok(Self {
            device: device.into(),
            sid: sid.into(),
            profile: profile.into(),
            run: run.into(),
            retained: required(&retained)?,
            staged: required(&retained.join("materials"))?,
            previous: required(&retained.join("previous"))?,
            common: required(&state.join(run))?,
            copies: vec![],
        })
    }

    pub(super) fn begin(&self, state: &Path) -> Result<()> {
        let mut file = local_state::StagedFile::create(&state.join(RECORD))?;
        file.file.write_all(&serde_json::to_vec(self)?)?;
        Ok(file.commit(false)?)
    }

    pub(super) fn load(
        state: &Path,
        device: &str,
        sid: &str,
        profile: &Path,
    ) -> Result<Option<Self>> {
        let Some(bytes) = read_regular(&state.join(RECORD), 256 * 1024)? else {
            return Ok(None);
        };
        let record: Self = serde_json::from_slice(&bytes)?;
        let files = DesktopFiles {
            keep: vec![],
            materials: record.copies.iter().map(|c| c.material.clone()).collect(),
        };
        if record.device != device
            || record.sid != sid
            || record.profile != profile
            || !valid_run_id(&record.run)
            || !files.valid()
        {
            return Err("desktop_staging_conflict".into());
        }
        Ok(Some(record))
    }

    fn record_verified(
        &mut self,
        state: &Path,
        materials: &[DesktopMaterial],
        handles: &[fs::File],
    ) -> Result<()> {
        if materials.len() != handles.len() {
            return Err("desktop_staging_conflict".into());
        }
        self.copies = materials
            .iter()
            .zip(handles)
            .map(|(material, handle)| {
                Ok(Verified {
                    material: material.clone(),
                    object: require_id(file_identity(handle)?)?,
                })
            })
            .collect::<Result<_>>()?;
        local_state::persist(&state.join(RECORD), &serde_json::to_vec(self)?)
            .map_err(|e| e.to_string().into())
    }

    pub(super) fn keep_verified(
        &mut self,
        state: &Path,
        materials: &[DesktopMaterial],
        handles: Vec<fs::File>,
    ) -> Result<()> {
        // Persist the entire batch before releasing the first delete-on-close disposition.
        self.record_verified(state, materials, &handles)?;
        for handle in handles {
            local_state::delete_on_close(&handle, false)?;
        }
        Ok(())
    }

    pub(super) fn clean_as_account(
        &self,
        state: &Path,
        token: HANDLE,
        check: &impl Fn() -> Result<()>,
    ) -> Result<()> {
        self.clean(state, || {
            login_windows::as_user(token, || self.clean_private(check))
        })
    }

    fn clean(&self, state: &Path, private: impl FnOnce() -> Result<()>) -> Result<()> {
        if state.join("pending.json").try_exists()? {
            return Err("desktop_recovery_conflict".into());
        }
        private()?;
        remove_empty(&state.join(&self.run), &self.common)?;
        Ok(fs::remove_file(state.join(RECORD))?)
    }

    fn clean_private(&self, check: &impl Fn() -> Result<()>) -> Result<()> {
        check()?;
        let _profile = guard_directory(&self.profile, false)?;
        let retained = self.profile.join(format!("WCCS-desktop-{}", self.run));
        let Some(parent) = owned_directory(&retained, &self.retained, DirectoryUse::Publish)?
        else {
            return Ok(());
        };
        let staged = retained.join("materials");
        if let Some(guard) = owned_directory(&staged, &self.staged, DirectoryUse::Publish)? {
            for copy in &self.copies {
                check()?;
                copy.remove(&staged, check)?;
            }
            drop(guard);
            remove_empty(&staged, &self.staged)?;
        }
        remove_empty(&retained.join("previous"), &self.previous)?;
        drop(parent);
        remove_empty(&retained, &self.retained)
    }
}

impl Verified {
    fn remove(&self, directory: &Path, check: &impl Fn() -> Result<()>) -> Result<()> {
        let mut file = match fs::OpenOptions::new()
            .access_mode(FILE_GENERIC_READ.0 | DELETE.0)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(directory.join(&self.material.name))
        {
            Ok(file) => file,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        // A rollback can legitimately change a copy's creation time during rename.
        if self.object.same_file_id(&file_identity(&file)?)
            && material_matches(&mut file, &self.material, check)?
        {
            check()?;
            local_state::remove_open_file(&file)?;
        }
        Ok(())
    }
}

// All callers hold the parent directory. Recheck identity on the very handle used for deletion.
fn owned_directory(
    path: &Path,
    owner: &FileIdentity,
    usage: DirectoryUse,
) -> Result<Option<fs::File>> {
    let file = match guard_component(path, usage) {
        Ok(file) => file,
        Err(e)
            if e.downcast_ref::<std::io::Error>()
                .is_some_and(|io| io.kind() == ErrorKind::NotFound) =>
        {
            return Ok(None);
        }
        Err(e) => return Err(e),
    };
    let current = file_identity(&file)?;
    Ok((owner.same_file_id(&current) && owner.created == current.created).then_some(file))
}

fn remove_empty(path: &Path, owner: &FileIdentity) -> Result<()> {
    if let Some(file) = owned_directory(path, owner, DirectoryUse::Clean)? {
        match local_state::remove_open_file(&file) {
            Ok(()) => {}
            Err(e)
                if e.kind() == ErrorKind::DirectoryNotEmpty
                    || e.raw_os_error() == Some(ERROR_DIR_NOT_EMPTY.to_hresult().0) => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::contest_desktop::stage_file;

    struct Run {
        root: PathBuf,
        profile: PathBuf,
        state: PathBuf,
        retained: PathBuf,
        staged: PathBuf,
        run: String,
    }

    impl Run {
        fn open(root: PathBuf) -> Self {
            let profile = root.join("profile");
            let state = root.join("state");
            let run = "a".repeat(64);
            let retained = profile.join(format!("WCCS-desktop-{run}"));
            let staged = retained.join("materials");
            Self {
                root,
                profile,
                state,
                retained,
                staged,
                run,
            }
        }

        fn create() -> Result<Self> {
            let run = Self::open(
                std::env::temp_dir().join(format!("wccs-staging-{}", wccs_protocol::token())),
            );
            for path in [
                &run.staged,
                &run.retained.join("previous"),
                &run.state.join(&run.run),
            ] {
                fs::create_dir_all(path)?;
            }
            run.record()?.begin(&run.state)?;
            Ok(run)
        }

        fn record(&self) -> Result<Record> {
            Record::new("device", "sid", &self.profile, &self.run, &self.state)
        }

        fn load(&self) -> Result<Record> {
            Record::load(&self.state, "device", "sid", &self.profile)?
                .ok_or_else(|| "record_missing".into())
        }

        fn materials(&self, names: &[&str]) -> Result<Vec<DesktopMaterial>> {
            let version = self.root.join("WCCS-resources/approved");
            fs::create_dir_all(&version)?;
            let data = vec![b'x'; wccs_protocol::distribution::CHUNK_SIZE + 1];
            let hashes: String = data
                .chunks(wccs_protocol::distribution::CHUNK_SIZE)
                .map(wccs_protocol::bytes_digest)
                .collect();
            names
                .iter()
                .map(|name| {
                    fs::write(version.join(name), &data)?;
                    Ok(DesktopMaterial {
                        id: "approved".into(),
                        name: (*name).into(),
                        size: data.len() as u64,
                        chunks_digest: wccs_protocol::digest(&hashes),
                    })
                })
                .collect()
        }

        fn stage(&self, files: &[DesktopMaterial]) -> Result<Vec<fs::File>> {
            files
                .iter()
                .map(|file| stage_file(&self.root, &self.staged, file, None, &|| Ok(())))
                .collect()
        }

        fn recover(&self) -> Result<()> {
            let record = self.load()?;
            record.clean(&self.state, || record.clean_private(&|| Ok(())))
        }
    }

    #[test]
    fn stop_during_digest_preserves_remaining_copies_for_next_startup() -> Result<()> {
        use std::cell::Cell;
        let run = Run::create()?;
        let files = run.materials(&["first.pdf", "second.pdf"])?;
        let record = &mut run.load()?;
        record.keep_verified(&run.state, &files, run.stage(&files)?)?;
        let first = run.staged.join("first.pdf");
        let second = run.staged.join("second.pdf");
        let calls_after_first = Cell::new(0);
        let check = || -> Result<()> {
            if !first.exists() {
                calls_after_first.set(calls_after_first.get() + 1);
                // Before the second copy, then before its first and second chunk.
                if calls_after_first.get() == 3 {
                    return Err("service_stopping".into());
                }
            }
            Ok(())
        };
        let error = record
            .clean(&run.state, || record.clean_private(&check))
            .unwrap_err();
        assert_eq!(error.to_string(), "service_stopping");
        assert!(!first.exists() && second.is_file() && run.state.join(RECORD).is_file());
        assert_eq!(
            fs::read(&second)?,
            fs::read(run.root.join("WCCS-resources/approved/second.pdf"))?
        );
        run.recover()?;
        assert!(!run.retained.exists() && !run.state.join(RECORD).exists());
        fs::remove_dir_all(run.root)?;
        Ok(())
    }
    #[test]
    fn repeated_bad_second_download_releases_the_whole_batch() -> Result<()> {
        let run = Run::create()?;
        let mut files = run.materials(&["first.pdf", "second.pdf"])?;
        files[1].chunks_digest = "0".repeat(64);
        for _ in 0..3 {
            assert!(run.stage(&files).is_err());
            assert_eq!(fs::read_dir(&run.staged)?.count(), 0);
        }
        run.recover()?;
        assert!(!run.retained.exists() && !run.state.join(&run.run).exists());
        assert!(run.root.join("WCCS-resources/approved/first.pdf").is_file());
        fs::remove_dir_all(run.root)?;
        Ok(())
    }

    #[test]
    fn process_exit_before_and_during_batch_handoff_is_recoverable() -> Result<()> {
        const CHILD: &str = "WCCS_TEST_ONLY_STAGE_CHILD";
        if let Some(root) = std::env::var_os(CHILD) {
            let run = Run::open(root.into());
            let files = run.materials(&["one.pdf", "two.pdf"])?;
            let handles = run.stage(&files)?;
            if std::env::var_os("WCCS_TEST_ONLY_STAGE_RETAIN_ONE").is_some() {
                run.load()?.record_verified(&run.state, &files, &handles)?;
                local_state::delete_on_close(&handles[0], false)?;
            }
            std::process::exit(71);
        }
        for retained in [false, true] {
            let run = Run::create()?;
            let mut child = std::process::Command::new(std::env::current_exe()?);
            child.args(["--exact","contest_desktop::staging::tests::process_exit_before_and_during_batch_handoff_is_recoverable"]).env(CHILD,&run.root);
            if retained {
                child.env("WCCS_TEST_ONLY_STAGE_RETAIN_ONE", "1");
            }
            assert_eq!(child.status()?.code(), Some(71));
            assert_eq!(run.staged.join("one.pdf").try_exists()?, retained);
            assert!(!run.staged.join("two.pdf").try_exists()?);
            run.recover()?;
            assert!(!run.retained.exists() && !run.state.join(RECORD).exists());
            fs::remove_dir_all(run.root)?;
        }
        Ok(())
    }

    #[test]
    fn recovery_after_commit_and_rollback_only_removes_staged_copies() -> Result<()> {
        use crate::contest_desktop::{Locations, reconcile};

        for cancel in [false, true] {
            let run = Run::create()?;
            let private = run.profile.join("Desktop");
            let public = run.root.join("PublicDesktop");
            fs::create_dir(&private)?;
            fs::create_dir(&public)?;
            fs::write(private.join("guide.pdf"), b"original guide")?;
            fs::write(public.join("lesson.txt"), b"original lesson")?;
            let materials = run.materials(&["guide.pdf", "notes.pdf"])?;
            run.load()?
                .keep_verified(&run.state, &materials, run.stage(&materials)?)?;
            let previous = run.retained.join("previous");
            let common = run.state.join(&run.run);
            let files = DesktopFiles {
                keep: vec![],
                materials,
            };
            let result = reconcile(
                &files,
                Locations {
                    private: &private,
                    public: &public,
                    old: &previous,
                    common_old: &common,
                    staged: &run.staged,
                },
                &|| Ok(()),
                &run.state.join("pending.json"),
                ("job", "device", "sid"),
                |entry, reverse, material, check| {
                    if cancel && !reverse && material.is_some_and(|m| m.name == "notes.pdf") {
                        return Err("synthetic_cancellation".into());
                    }
                    entry.rename(reverse, material, check)
                },
            );
            assert_eq!(result.is_err(), cancel);
            run.recover()?;
            assert!(!run.staged.exists() && !run.state.join(RECORD).exists());
            if cancel {
                assert_eq!(fs::read(private.join("guide.pdf"))?, b"original guide");
                assert_eq!(fs::read(public.join("lesson.txt"))?, b"original lesson");
                assert!(
                    !private.join("notes.pdf").exists() && !common.exists() && !previous.exists()
                );
            } else {
                assert_eq!(fs::read(previous.join("guide.pdf"))?, b"original guide");
                assert_eq!(fs::read(common.join("lesson.txt"))?, b"original lesson");
                for material in files.materials {
                    assert_eq!(
                        fs::read(private.join(&material.name))?,
                        fs::read(run.root.join("WCCS-resources/approved").join(material.name))?
                    );
                }
            }
            fs::remove_dir_all(run.root)?;
        }
        Ok(())
    }

    #[test]
    fn changed_directory_identity_and_invalid_record_never_select_foreign_files() -> Result<()> {
        let run = Run::create()?;
        let files = run.materials(&["guide.pdf"])?;
        run.load()?
            .keep_verified(&run.state, &files, run.stage(&files)?)?;
        let path = run.state.join(RECORD);
        let bytes = fs::read(&path)?;
        let mut invalid = run.load()?;
        invalid.run = "../elsewhere".into();
        fs::write(&path, serde_json::to_vec(&invalid)?)?;
        assert!(run.recover().is_err());
        assert!(run.staged.join("guide.pdf").exists());
        fs::write(&path, bytes)?;
        let other = run.root.join("relocated");
        fs::rename(&run.staged, &other)?;
        fs::create_dir(&run.staged)?;
        // Even the recorded file object must be inside the recorded directory.
        fs::rename(other.join("guide.pdf"), run.staged.join("guide.pdf"))?;
        run.recover()?;
        assert!(run.staged.join("guide.pdf").is_file());
        fs::remove_dir_all(run.root)?;
        Ok(())
    }

    #[test]
    fn recovery_retries_locks_and_preserves_originals_and_changed_copies() -> Result<()> {
        let run = Run::create()?;
        let files = run.materials(&["locked.pdf", "changed.pdf", "replaced.pdf"])?;
        run.load()?
            .keep_verified(&run.state, &files, run.stage(&files)?)?;
        let original = run.retained.join("previous/locked.pdf");
        let public = run.state.join(&run.run).join("lecture.pdf");
        let extra = run.staged.join("answer.cpp");
        for path in [&original, &public, &extra] {
            fs::write(path, b"original")?;
        }
        fs::write(
            run.staged.join("changed.pdf"),
            vec![b'y'; files[1].size as usize],
        )?;
        let replaced = run.staged.join("replaced.pdf");
        fs::rename(&replaced, run.root.join("relocated.pdf"))?;
        fs::copy(run.root.join("relocated.pdf"), &replaced)?;
        assert!(Record::load(&run.state, "device", "other", &run.profile).is_err());
        let pending = run.state.join("pending.json");
        fs::write(&pending, b"pending")?;
        assert!(run.recover().is_err());
        fs::remove_file(pending)?;
        let lock = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(run.staged.join("locked.pdf"))?;
        assert!(run.recover().is_err());
        assert!(run.state.join(RECORD).is_file());
        drop(lock);
        run.recover()?;
        assert!(!run.staged.join("locked.pdf").exists() && !run.state.join(RECORD).exists());
        assert_eq!(fs::read(run.staged.join("changed.pdf"))?[0], b'y');
        assert_eq!(
            fs::read(&replaced)?,
            fs::read(run.root.join("relocated.pdf"))?
        );
        for path in [&original, &public, &extra] {
            assert_eq!(fs::read(path)?, b"original");
        }
        fs::remove_dir_all(run.root)?;
        Ok(())
    }
}
