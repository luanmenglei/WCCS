//! Apply the explicitly approved file set once, before acknowledging a contest start.
mod staging;

use crate::http_response::SuccessResponse;
use crate::{
    file_transaction::{
        DirectoryUse, guard_component, guard_directory, read_regular, regular_length,
    },
    host::Result,
    local_state::{StagedFile, rename_open_file},
    login_native, login_windows,
    preparation::known_folder,
};
use std::{
    collections::HashSet,
    fs,
    io::{Read, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    thread,
};
use wccs_protocol::{
    control::{Command, DesktopFiles, DesktopMaterial},
    distribution::CHUNK_SIZE,
};
use windows::Win32::{
    Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT,
    UI::Shell::{FOLDERID_Desktop, FOLDERID_Profile, FOLDERID_PublicDesktop},
};

pub struct Worker {
    deadline: Arc<AtomicU64>,
    thread: Option<thread::JoinHandle<Result<()>>>,
}
impl Worker {
    pub fn start(path: PathBuf, command: Command, sid: String, deadline_ms: u64) -> Self {
        let deadline = Arc::new(AtomicU64::new(deadline_ms));
        let expires = deadline.clone();
        let thread = thread::spawn(move || {
            apply(&path, &command, &sid, || {
                if crate::service::monotonic_ms() >= expires.load(Ordering::Acquire) {
                    Err("desktop_authorization_ended".into())
                } else {
                    Ok(())
                }
            })
        });
        Self {
            deadline,
            thread: Some(thread),
        }
    }
    pub fn progress(&mut self, deadline_ms: u64) -> Result<bool> {
        let now = crate::service::monotonic_ms();
        if now >= self.deadline.load(Ordering::Acquire) || now >= deadline_ms {
            self.revoke();
            return Err("desktop_authorization_ended".into());
        }
        self.deadline.store(deadline_ms, Ordering::Release);
        if self
            .thread
            .as_ref()
            .is_some_and(|thread| !thread.is_finished())
        {
            return Ok(false);
        }
        if let Some(thread) = self.thread.take() {
            thread.join().map_err(|_| "desktop_worker_failed")??;
        }
        Ok(true)
    }
    pub fn revoke(&self) {
        self.deadline.store(0, Ordering::Release);
    }
    #[cfg(test)]
    pub(super) fn from_test_thread(
        deadline: Arc<AtomicU64>,
        thread: thread::JoinHandle<Result<()>>,
    ) -> Self {
        Self {
            deadline,
            thread: Some(thread),
        }
    }
}
impl Drop for Worker {
    fn drop(&mut self) {
        self.revoke();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn visit_entries(
    root: &Path,
    check: &impl Fn() -> Result<()>,
    mut visit: impl FnMut(String) -> Result<()>,
) -> Result<()> {
    check()?;
    for entry in fs::read_dir(root)? {
        check()?;
        let name = entry?
            .file_name()
            .into_string()
            .map_err(|_| "desktop_name_invalid")?;
        // Validate the enumerated component before using it in a Win32 path.
        if !wccs_protocol::recovery::relative(&name) {
            return Err("desktop_name_invalid".into());
        }
        visit(name)?;
    }
    check()
}

struct Download {
    client: reqwest::blocking::Client,
    url: String,
    device: String,
    credential: String,
}

impl Download {
    fn open(path: &Path, command: &Command) -> Result<Self> {
        let identity = serde_json::from_slice(&fs::read(path)?)?;
        let server = crate::connection::server(path, &identity).map_err(|e| e.to_string())?;
        Ok(Self {
            client: crate::discovery::client(path, 6, 6)?,
            credential: crate::identity::credential(path, &identity).map_err(|e| e.to_string())?,
            url: format!("{server}/api/device/desktop-files/{}", command.command_id),
            device: command.device_id.clone(),
        })
    }
    fn chunk(
        &self,
        artifact: &str,
        index: usize,
        buffer: &mut [u8],
        check: &impl Fn() -> Result<()>,
    ) -> Result<()> {
        loop {
            check()?;
            let response = self
                .client
                .get(format!("{}/{artifact}/{index}", self.url))
                .bearer_auth(&self.credential)
                .header("X-WCCS-Device-ID", &self.device)
                .send()?;
            if response.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
                thread::sleep(std::time::Duration::from_millis(
                    100 + rand::random::<u64>() % 400,
                ));
                continue;
            }
            let mut response = response.require_success()?;
            response.read_exact(buffer)?;
            if response.read(&mut [0])? != 0 {
                return Err("desktop_chunk_length_invalid".into());
            }
            return Ok(());
        }
    }
}

fn stage_file(
    work: &Path,
    staged: &Path,
    file: &DesktopMaterial,
    download: Option<&Download>,
    check: &impl Fn() -> Result<()>,
) -> Result<fs::File> {
    let version = work.join("WCCS-resources").join(&file.id);
    let mut local = if version.join(&file.name).try_exists()? {
        let guards = guard_directory(&version, false)?;
        let source = fs::OpenOptions::new()
            .read(true)
            .share_mode(1)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(version.join(&file.name))?;
        if regular_length(&source)? != file.size {
            return Err("desktop_material_changed".into());
        }
        Some((source, guards))
    } else {
        None
    };
    check()?;
    use windows::Win32::Storage::FileSystem::{DELETE, FILE_GENERIC_READ, FILE_GENERIC_WRITE};
    let mut output = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .access_mode(FILE_GENERIC_READ.0 | FILE_GENERIC_WRITE.0 | DELETE.0)
        .share_mode(0)
        .open(staged.join(&file.name))?;
    crate::local_state::remove_open_file(&output)?;
    let mut hashes = String::new();
    let mut buffer = vec![0; CHUNK_SIZE];
    let mut index = 0;
    let mut remaining = file.size;
    while remaining > 0 {
        check()?;
        let n = remaining.min(CHUNK_SIZE as u64) as usize;
        if let Some((source, _)) = &mut local {
            source.read_exact(&mut buffer[..n])?;
        } else {
            download.ok_or("desktop_material_missing")?.chunk(
                &file.id,
                index,
                &mut buffer[..n],
                check,
            )?;
        }
        index += 1;
        check()?;
        output.write_all(&buffer[..n])?;
        hashes.push_str(&wccs_protocol::bytes_digest(&buffer[..n]));
        remaining -= n as u64;
    }
    if wccs_protocol::digest(&hashes) != file.chunks_digest {
        return Err("desktop_material_changed".into());
    }
    check()?;
    output.sync_all()?;
    Ok(output)
}

fn apply(
    identity: &Path,
    command: &Command,
    sid: &str,
    check: impl Fn() -> Result<()>,
) -> Result<()> {
    let files = command
        .desktop_files
        .as_ref()
        .filter(|f| f.valid())
        .ok_or("desktop_plan_invalid")?;
    check()?;
    let (work, account) = login_native::maintenance_account(identity, &command.device_id)?;
    if login_windows::token_sid(account.0)? != sid
        || !login_native::maintenance_active(
            identity,
            &command.device_id,
            &command.session_key,
            sid,
        )
    {
        return Err("desktop_account_changed".into());
    }
    let roots = DesktopRoots::open(account.0)?;
    let journal_path = journal_path(identity);
    recover_account(
        &journal_path,
        &command.device_id,
        sid,
        account.0,
        &roots,
        &check,
    )?;
    check()?;
    let download = (!files.materials.is_empty())
        .then(|| Download::open(identity, command))
        .transpose()?;
    let state = journal_path.parent().ok_or("desktop_path_invalid")?;
    let _state_guards = guard_directory(state, true)?;
    let run = wccs_protocol::token();
    let retained = roots.profile.join(format!("WCCS-desktop-{run}"));
    let staged = retained.join("materials");
    let old = retained.join("previous");
    let common_old = state.join(&run);
    let (user_guards, common_guards, mut staging) = {
        let user = login_windows::as_user(account.0, || {
            fs::create_dir(&retained)?;
            let mut guards = guard_directory(&retained, false)?;
            fs::create_dir(&staged)?;
            guards.push(guard_component(&staged, DirectoryUse::Publish)?);
            fs::create_dir(&old)?;
            guards.push(guard_component(&old, DirectoryUse::Publish)?);
            Ok(guards)
        })?;
        fs::create_dir(&common_old)?;
        let common = guard_directory(&common_old, false)?;
        let record = staging::Record::new(&command.device_id, sid, &roots.profile, &run, state)?;
        (user, common, record)
    };
    staging.begin(state)?;
    let result = (|| -> Result<()> {
        let handles = login_windows::as_user(account.0, || {
            files
                .materials
                .iter()
                .map(|file| stage_file(&work, &staged, file, download.as_ref(), &check))
                .collect::<Result<Vec<_>>>()
        })?;
        check()?;
        staging.keep_verified(state, &files.materials, handles)?;
        reconcile(
            files,
            Locations {
                private: &roots.private,
                public: &roots.public,
                old: &old,
                common_old: &common_old,
                staged: &staged,
            },
            &check,
            &journal_path,
            (&command.command_id, &command.device_id, sid),
            |entry, reverse, material, check| {
                if entry.common {
                    entry.rename(reverse, material, check)
                } else {
                    login_windows::as_user(account.0, || entry.rename(reverse, material, check))
                }
            },
        )
    })();
    drop(user_guards);
    drop(common_guards);
    // A pending move journal still needs its source and destination directories for rollback.
    if !journal_path.try_exists()?
        && let Err(error) = staging.clean_as_account(state, account.0, &|| Ok(()))
    {
        // The move journal already committed or rolled back. Preserve its outcome and retry cleanup later.
        crate::host::log_error(identity, "desktop_staging_cleanup_pending", error.as_ref());
    }
    result
}

struct DesktopRoots {
    private: PathBuf,
    public: PathBuf,
    profile: PathBuf,
    _guards: Vec<fs::File>,
}

impl DesktopRoots {
    fn open(token: windows::Win32::Foundation::HANDLE) -> Result<Self> {
        let private = known_folder(&FOLDERID_Desktop, Some(token))?;
        let profile = known_folder(&FOLDERID_Profile, Some(token))?;
        let public = known_folder(&FOLDERID_PublicDesktop, None)?;
        let mut guards = guard_directory(&private, false)?;
        guards.extend(guard_directory(&public, false)?);
        guards.extend(guard_directory(&profile, false)?);
        let private_dir = private.canonicalize()?;
        let public_dir = public.canonicalize()?;
        let profile_dir = profile.canonicalize()?;
        if !private_dir.starts_with(&profile_dir)
            || private_dir == profile_dir
            || private_dir.starts_with(&public_dir)
            || public_dir.starts_with(&private_dir)
        {
            return Err("desktop_folder_scope_invalid".into());
        }
        Ok(Self {
            private,
            public,
            profile,
            _guards: guards,
        })
    }

    fn permits(&self, entry: &DesktopMove, journal_dir: &Path) -> bool {
        let (Some(from), Some(to), Some(name)) = (
            entry.from.parent(),
            entry.to.parent(),
            entry.from.file_name().and_then(|s| s.to_str()),
        ) else {
            return false;
        };
        if entry.from.file_name() != entry.to.file_name()
            || !wccs_protocol::recovery::relative(name)
        {
            return false;
        }
        if entry.common {
            return from == self.public && generated_directory(to, journal_dir, "");
        }
        let (backup, leaf) = if from == self.private {
            (to, "previous")
        } else if to == self.private {
            (from, "materials")
        } else {
            return false;
        };
        backup.file_name().and_then(|s| s.to_str()) == Some(leaf)
            && backup
                .parent()
                .is_some_and(|parent| generated_directory(parent, &self.profile, "WCCS-desktop-"))
    }
}

fn generated_directory(path: &Path, parent: &Path, prefix: &str) -> bool {
    path.parent() == Some(parent)
        && path
            .file_name()
            .and_then(|s| s.to_str())
            .and_then(|s| s.strip_prefix(prefix))
            .is_some_and(valid_run_id)
}

fn valid_run_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
}

struct Locations<'a> {
    private: &'a Path,
    public: &'a Path,
    old: &'a Path,
    common_old: &'a Path,
    staged: &'a Path,
}

fn journal_path(identity: &Path) -> PathBuf {
    identity
        .with_extension("desktop-image")
        .join("pending.json")
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DesktopJournal {
    command: String,
    device: String,
    sid: String,
    moves: Vec<DesktopMove>,
    // Includes the pending rename. Recovery accepts either side of that rename.
    #[serde(skip)]
    attempted: usize,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct DesktopMove {
    from: PathBuf,
    to: PathBuf,
    common: bool,
    file: FileIdentity,
}

#[derive(serde::Serialize, serde::Deserialize, Eq, PartialEq)]
struct FileIdentity {
    volume: u32,
    index: u64,
    created: u64,
    modified: u64,
}

impl FileIdentity {
    fn same_file_id(&self, other: &Self) -> bool {
        self.index != 0 && self.index == other.index && self.volume == other.volume
    }

    fn matches_after_move(&self, other: &Self) -> bool {
        // NTFS can tunnel a previous destination's creation time into a renamed file.
        self == other || (self.same_file_id(other) && self.modified == other.modified)
    }
}

fn identify(path: &Path) -> Result<Option<FileIdentity>> {
    use windows::Win32::Storage::FileSystem::FILE_FLAG_BACKUP_SEMANTICS;
    let handle = match fs::OpenOptions::new()
        .access_mode(0x80)
        .share_mode(7)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0 | FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    Ok(Some(file_identity(&handle)?))
}
fn file_identity(handle: &fs::File) -> Result<FileIdentity> {
    use std::os::windows::io::AsRawHandle;
    use windows::Win32::{
        Foundation::HANDLE,
        Storage::FileSystem::{BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle},
    };
    let mut info = BY_HANDLE_FILE_INFORMATION::default();
    // SAFETY: the borrowed file handle and initialized writable output outlive the synchronous call.
    unsafe {
        GetFileInformationByHandle(HANDLE(handle.as_raw_handle()), &mut info)?;
    }
    let time = |t: windows::Win32::Foundation::FILETIME| {
        (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
    };
    Ok(FileIdentity {
        volume: info.dwVolumeSerialNumber,
        index: (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow),
        created: time(info.ftCreationTime),
        modified: time(info.ftLastWriteTime),
    })
}

fn material_matches(
    handle: &mut fs::File,
    material: &DesktopMaterial,
    check: &dyn Fn() -> Result<()>,
) -> Result<bool> {
    if regular_length(handle)? != material.size {
        return Ok(false);
    }
    let mut hashes = String::new();
    let mut remaining = material.size;
    let mut buffer = vec![0; CHUNK_SIZE];
    while remaining > 0 {
        check()?;
        let n = remaining.min(CHUNK_SIZE as u64) as usize;
        handle.read_exact(&mut buffer[..n])?;
        hashes.push_str(&wccs_protocol::bytes_digest(&buffer[..n]));
        remaining -= n as u64;
    }
    Ok(wccs_protocol::digest(&hashes) == material.chunks_digest)
}

impl DesktopMove {
    fn restore(&self, token: windows::Win32::Foundation::HANDLE) -> Result<()> {
        let action = || self.rename(true, None, &|| Ok(())).map(drop);
        if self.common {
            action()
        } else {
            login_windows::as_user(token, action)
        }
    }

    fn rename(
        &self,
        reverse: bool,
        material: Option<&DesktopMaterial>,
        check: &dyn Fn() -> Result<()>,
    ) -> Result<fs::File> {
        use windows::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_WRITE_THROUGH, FILE_GENERIC_READ,
            FILE_READ_ATTRIBUTES, FILE_SHARE_READ,
        };
        let (from, to) = if reverse {
            (&self.to, &self.from)
        } else {
            (&self.from, &self.to)
        };
        let read_access = if material.is_some() {
            FILE_GENERIC_READ
        } else {
            FILE_READ_ATTRIBUTES
        };
        let mut handle = fs::OpenOptions::new()
            .access_mode(read_access.0 | DELETE.0)
            .share_mode(FILE_SHARE_READ.0)
            .custom_flags(
                FILE_FLAG_OPEN_REPARSE_POINT.0
                    | FILE_FLAG_BACKUP_SEMANTICS.0
                    | FILE_FLAG_WRITE_THROUGH.0,
            )
            .open(from)?;
        let current = file_identity(&handle)?;
        let same = if reverse {
            self.file.matches_after_move(&current)
        } else {
            self.file == current
        };
        if !same {
            return Err("desktop_contents_changed".into());
        }
        if let Some(material) = material
            && !material_matches(&mut handle, material, check)?
        {
            return Err("desktop_material_changed".into());
        }
        check()?;
        rename_open_file(&handle, to, false)?;
        Ok(handle)
    }
}

const MAX_JOURNAL_BYTES: u64 = 64 * 1024 * 1024;

// The serializer flushes bounded chunks to an unpublished, delete-on-close file.
struct JournalWriter<'a, F> {
    file: &'a mut fs::File,
    check: &'a F,
    remaining: u64,
}

impl<F: Fn() -> Result<()>> Write for JournalWriter<'_, F> {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        (self.check)().map_err(std::io::Error::other)?;
        if bytes.len() as u64 > self.remaining {
            return Err(std::io::Error::other("desktop_journal_too_large"));
        }
        let written = self.file.write(bytes)?;
        self.remaining -= written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.file.flush()
    }
}

impl DesktopJournal {
    fn plan(
        files: &DesktopFiles,
        dirs: &Locations<'_>,
        binding: (&str, &str, &str),
        check: &impl Fn() -> Result<()>,
        max_bytes: u64,
    ) -> Result<Self> {
        check()?;
        let mut journal = Self {
            command: binding.0.into(),
            device: binding.1.into(),
            sid: binding.2.into(),
            moves: Vec::new(),
            attempted: 0,
        };
        let mut remaining = max_bytes
            .checked_sub(serde_json::to_vec(&journal)?.len() as u64)
            .ok_or("desktop_journal_too_large")?;
        let mut add = |from: PathBuf, to: PathBuf, common| -> Result<()> {
            let file = identify(&from)?.ok_or("desktop_contents_changed")?;
            let entry = DesktopMove {
                from,
                to,
                common,
                file,
            };
            let encoded =
                serde_json::to_vec(&entry)?.len() as u64 + u64::from(!journal.moves.is_empty());
            remaining = remaining
                .checked_sub(encoded)
                .ok_or("desktop_journal_too_large")?;
            journal.moves.push(entry);
            Ok(())
        };
        let keep: HashSet<_> = files.keep.iter().map(|s| s.to_lowercase()).collect();
        let mut found = HashSet::new();
        for (root, backup, common) in [
            (dirs.private, dirs.old, false),
            (dirs.public, dirs.common_old, true),
        ] {
            visit_entries(root, check, |name| {
                let key = name.to_lowercase();
                if keep.contains(&key) {
                    if !found.insert(key) {
                        return Err("desktop_image_file_missing_or_ambiguous".into());
                    }
                    return Ok(());
                }
                add(root.join(&name), backup.join(name), common)
            })?;
        }
        if found.len() != keep.len() {
            return Err("desktop_image_file_missing_or_ambiguous".into());
        }
        for file in &files.materials {
            check()?;
            add(
                dirs.staged.join(&file.name),
                dirs.private.join(&file.name),
                false,
            )?;
        }
        Ok(journal)
    }

    fn begin(&self, path: &Path, check: &impl Fn() -> Result<()>) -> Result<()> {
        check()?;
        if path.try_exists()? {
            return Err("desktop_recovery_conflict".into());
        }
        let mut staged = StagedFile::create(path)?;
        {
            let writer = JournalWriter {
                file: &mut staged.file,
                check,
                remaining: MAX_JOURNAL_BYTES,
            };
            let mut buffered = std::io::BufWriter::with_capacity(64 * 1024, writer);
            serde_json::to_writer(&mut buffered, self)?;
            buffered.flush()?;
        }
        check()?;
        self.save_position(path)?;
        check()?;
        Ok(staged.commit(false)?)
    }
    fn save_position(&self, path: &Path) -> Result<()> {
        let cursor = serde_json::to_vec(&(&self.command, self.attempted))?;
        crate::local_state::persist(&path.with_file_name("position.json"), &cursor)
            .map_err(|e| e.to_string().into())
    }
    fn load(path: &Path) -> Result<Option<Self>> {
        let Some(bytes) = read_regular(path, MAX_JOURNAL_BYTES)? else {
            return Ok(None);
        };
        let mut journal: Self = serde_json::from_slice(&bytes)?;
        let position = read_regular(&path.with_file_name("position.json"), 1024)?
            .ok_or("desktop_journal_invalid")?;
        let (command, attempted): (String, usize) = serde_json::from_slice(&position)?;
        if command != journal.command || attempted > journal.moves.len() {
            return Err("desktop_journal_invalid".into());
        }
        journal.attempted = attempted;
        Ok(Some(journal))
    }
    fn finish(path: &Path) -> Result<()> {
        // Absence of the plan is the commit point. A leftover cursor is reset before the next plan.
        fs::remove_file(path)?;
        let _ = fs::remove_file(path.with_file_name("position.json"));
        Ok(())
    }
    fn undo(
        &mut self,
        path: &Path,
        check: &impl Fn() -> Result<()>,
        restore: &impl Fn(&DesktopMove) -> Result<()>,
    ) -> Result<()> {
        while self.attempted > 0 {
            check()?;
            let entry = self
                .moves
                .get(self.attempted - 1)
                .ok_or("desktop_journal_invalid")?;
            let _from = guard_directory(entry.from.parent().ok_or("desktop_path_invalid")?, false)?;
            let _to = guard_directory(entry.to.parent().ok_or("desktop_path_invalid")?, false)?;
            let original = identify(&entry.from)?;
            let matches = |candidate: &FileIdentity| entry.file.matches_after_move(candidate);
            if !original.as_ref().is_some_and(matches) {
                if original.is_some() || !identify(&entry.to)?.as_ref().is_some_and(matches) {
                    return Err("desktop_recovery_conflict".into());
                }
                restore(entry)?;
            }
            self.attempted -= 1;
            self.save_position(path)?;
        }
        Self::finish(path)
    }
}

fn recover_journal(
    path: &Path,
    device: &str,
    sid: &str,
    roots: &DesktopRoots,
    check: &impl Fn() -> Result<()>,
    restore: impl Fn(&DesktopMove) -> Result<()>,
) -> Result<()> {
    check()?;
    let directory = path.parent().ok_or("desktop_path_invalid")?;
    if !directory.try_exists()? {
        return Ok(());
    }
    let _guards = guard_directory(directory, false)?;
    let Some(mut journal) = DesktopJournal::load(path)? else {
        return Ok(());
    };
    if journal.device != device || journal.sid != sid {
        return Err("desktop_recovery_conflict".into());
    }
    for entry in &journal.moves {
        check()?;
        if !roots.permits(entry, directory) {
            return Err("desktop_recovery_conflict".into());
        }
    }
    journal.undo(path, check, &restore)
}

fn recover_account(
    path: &Path,
    device: &str,
    sid: &str,
    token: windows::Win32::Foundation::HANDLE,
    roots: &DesktopRoots,
    check: &impl Fn() -> Result<()>,
) -> Result<()> {
    recover_journal(path, device, sid, roots, check, |entry| {
        entry.restore(token)
    })?;
    let state = path.parent().ok_or("desktop_path_invalid")?;
    if state.try_exists()? {
        let _guards = guard_directory(state, false)?;
        if let Some(record) = staging::Record::load(state, device, sid, &roots.profile)? {
            record.clean_as_account(state, token, check)?;
        }
    }
    Ok(())
}

// Startup only compensates an existing journal after restoring teaching policies.
pub fn recover_startup(identity: &Path, check: &impl Fn() -> Result<()>) -> Result<()> {
    check()?;
    let path = journal_path(identity);
    if !path.try_exists()? && !path.with_file_name(staging::RECORD).try_exists()? {
        return Ok(());
    }
    let info: crate::identity::Identity = serde_json::from_slice(&fs::read(identity)?)?;
    let account = login_native::desktop_rollback_account(identity, &info.device_id)?;
    recover_account(
        &path,
        &info.device_id,
        &login_windows::token_sid(account.0)?,
        account.0,
        &DesktopRoots::open(account.0)?,
        check,
    )
}

fn reconcile(
    files: &DesktopFiles,
    dirs: Locations<'_>,
    check: &impl Fn() -> Result<()>,
    journal_path: &Path,
    binding: (&str, &str, &str),
    move_as_owner: impl Fn(
        &DesktopMove,
        bool,
        Option<&DesktopMaterial>,
        &dyn Fn() -> Result<()>,
    ) -> Result<fs::File>,
) -> Result<()> {
    let mut journal = DesktopJournal::plan(files, &dirs, binding, check, MAX_JOURNAL_BYTES)?;
    journal.begin(journal_path, check)?;
    let result = (|| -> Result<()> {
        let mut published = Vec::with_capacity(files.materials.len());
        // The plan appends the materials in manifest order after all desktop backups.
        let first_material = journal.moves.len() - files.materials.len();
        for (index, entry) in journal.moves.iter().enumerate() {
            check()?;
            if identify(&entry.from)?.as_ref() != Some(&entry.file) {
                return Err("desktop_contents_changed".into());
            }
            journal.attempted = index + 1;
            let material = index
                .checked_sub(first_material)
                .map(|i| &files.materials[i]);
            let handle = match journal
                .save_position(journal_path)
                .and_then(|()| move_as_owner(entry, false, material, check))
            {
                Ok(handle) => handle,
                Err(error) => {
                    // No rename took place. Restore earlier entries even if this source has changed.
                    journal.attempted = index;
                    journal.save_position(journal_path)?;
                    return Err(error);
                }
            };
            if material.is_some() {
                // Keep the verified bytes and their name protected until the plan commits.
                published.push(handle);
            }
        }
        check()?;
        let mut expected: HashSet<_> = files
            .keep
            .iter()
            .map(|s| s.to_lowercase())
            .chain(files.materials.iter().map(|f| f.name.to_lowercase()))
            .collect();
        for root in [dirs.private, dirs.public] {
            visit_entries(root, check, |name| {
                if !expected.remove(&name.to_lowercase()) {
                    return Err("desktop_contents_changed".into());
                }
                Ok(())
            })?;
        }
        if !expected.is_empty() {
            return Err("desktop_contents_changed".into());
        }
        check()?;
        DesktopJournal::finish(journal_path)
    })();
    if result.is_err() {
        journal
            .undo(journal_path, &|| Ok(()), &|entry| {
                move_as_owner(entry, true, None, &|| Ok(())).map(drop)
            })
            .map_err(|_| "desktop_recovery_conflict")?;
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entries(root: &Path) -> Result<Vec<String>> {
        let mut names = Vec::new();
        visit_entries(root, &|| Ok(()), |name| {
            names.push(name);
            Ok(())
        })?;
        Ok(names)
    }

    #[test]
    fn desktop_plan_counts_encoded_bytes_and_checks_authority_between_entries() -> Result<()> {
        use std::cell::Cell;
        let root =
            std::env::temp_dir().join(format!("wccs-desktop-scan-{}", wccs_protocol::token()));
        let paths = ["private", "public", "old", "common", "staged"].map(|name| root.join(name));
        for path in &paths {
            fs::create_dir_all(path)?;
        }
        let [private, public, old, common_old, staged] = &paths;
        let dirs = Locations {
            private,
            public,
            old,
            common_old,
            staged,
        };
        for index in 0..12 {
            fs::write(private.join(format!("讲义-{index}.txt")), b"original")?;
        }
        fs::write(public.join("help.txt"), b"public")?;
        let files = DesktopFiles {
            keep: vec!["HELP.txt".into()],
            materials: vec![],
        };
        let binding = ("job", "device", "sid");
        let plan = |limit| DesktopJournal::plan(&files, &dirs, binding, &|| Ok(()), limit);
        let encoded = serde_json::to_vec(&plan(MAX_JOURNAL_BYTES)?)?.len() as u64;
        assert_eq!(plan(encoded)?.moves.len(), 12);
        assert_eq!(
            plan(encoded - 1).err().unwrap().to_string(),
            "desktop_journal_too_large"
        );
        let visited = Cell::new(0);
        let error = visit_entries(
            private,
            &|| {
                if visited.get() == 3 {
                    return Err("desktop_authorization_ended".into());
                }
                Ok(())
            },
            |_| {
                visited.set(visited.get() + 1);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "desktop_authorization_ended");
        assert_eq!(visited.get(), 3);
        assert_eq!(entries(private)?.len(), 12);
        assert!(fs::read_dir(old)?.next().is_none() && fs::read_dir(common_old)?.next().is_none());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn cancellation_while_writing_plan_discards_unpublished_journal() -> Result<()> {
        use std::cell::Cell;
        let root =
            std::env::temp_dir().join(format!("wccs-desktop-plan-{}", wccs_protocol::token()));
        fs::create_dir(&root)?;
        let path = root.join("pending.json");
        let journal = DesktopJournal {
            command: "job".into(),
            device: "device".into(),
            sid: "sid".into(),
            attempted: 0,
            moves: (0..2000)
                .map(|i| DesktopMove {
                    from: root.join(format!("private/讲义-{i}.txt")),
                    to: root.join(format!("previous/讲义-{i}.txt")),
                    common: false,
                    file: FileIdentity {
                        volume: 1,
                        index: i + 1,
                        created: 1,
                        modified: 1,
                    },
                })
                .collect(),
        };
        assert!(serde_json::to_vec(&journal)?.len() > 2 * 64 * 1024);
        let calls = Cell::new(0);
        let error = journal
            .begin(&path, &|| {
                calls.set(calls.get() + 1);
                if calls.get() >= 3 {
                    return Err("desktop_authorization_ended".into());
                }
                Ok(())
            })
            .unwrap_err();
        assert_eq!(error.to_string(), "desktop_authorization_ended");
        assert!(fs::read_dir(&root)?.next().is_none());
        journal.begin(&path, &|| Ok(()))?;
        assert_eq!(fs::read(&path)?, serde_json::to_vec(&journal)?);
        assert_eq!(DesktopJournal::load(&path)?.unwrap().moves.len(), 2000);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn duplicate_final_name_cannot_mask_a_missing_kept_file() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("wccs-desktop-names-{}", wccs_protocol::token()));
        let paths = ["private", "public", "old", "common", "staged"].map(|name| root.join(name));
        for path in &paths {
            fs::create_dir_all(path)?;
        }
        let [private, public, old, common_old, staged] = &paths;
        fs::write(private.join("editor.lnk"), b"editor")?;
        fs::write(public.join("guide.pdf"), b"guide")?;
        fs::write(private.join("answer.cpp"), b"work")?;
        let files = DesktopFiles {
            keep: vec!["EDITOR.lnk".into(), "guide.pdf".into()],
            materials: vec![],
        };
        let result = reconcile(
            &files,
            Locations {
                private,
                public,
                old,
                common_old,
                staged,
            },
            &|| Ok(()),
            &root.join("pending.json"),
            ("job", "device", "sid"),
            |entry, reverse, material, check| {
                let handle = entry.rename(reverse, material, check)?;
                if !reverse {
                    fs::rename(public.join("guide.pdf"), public.join("Editor.lnk"))?;
                }
                Ok(handle)
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "desktop_contents_changed");
        assert_eq!(fs::read(private.join("answer.cpp"))?, b"work");
        assert_eq!(fs::read(public.join("Editor.lnk"))?, b"guide");
        assert!(!root.join("pending.json").exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn startup_stop_after_one_restored_file_resumes_from_durable_position() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("wccs-startup-undo-{}", wccs_protocol::token()));
        let private = root.join("Desktop");
        let previous = root.join("previous");
        fs::create_dir_all(&private)?;
        fs::create_dir(&previous)?;
        let mut moves = Vec::new();
        for name in ["first.cpp", "second.cpp"] {
            let to = previous.join(name);
            fs::write(&to, name.as_bytes())?;
            moves.push(DesktopMove {
                from: private.join(name),
                file: identify(&to)?.unwrap(),
                to,
                common: false,
            });
        }
        let path = root.join("pending.json");
        let mut journal = DesktopJournal {
            command: "job".into(),
            device: "device".into(),
            sid: "sid".into(),
            attempted: 2,
            moves,
        };
        journal.begin(&path, &|| Ok(()))?;
        let restore = |entry: &DesktopMove| entry.rename(true, None, &|| Ok(())).map(drop);
        let stop = || -> Result<()> {
            if private.join("second.cpp").exists() {
                return Err("service_stopping".into());
            }
            Ok(())
        };
        assert_eq!(
            journal
                .undo(&path, &stop, &restore)
                .unwrap_err()
                .to_string(),
            "service_stopping"
        );
        assert!(previous.join("first.cpp").is_file());
        let mut resumed = DesktopJournal::load(&path)?.unwrap();
        assert_eq!(resumed.attempted, 1);
        resumed.undo(&path, &|| Ok(()), &restore)?;
        for name in ["first.cpp", "second.cpp"] {
            assert_eq!(fs::read(private.join(name))?, name.as_bytes());
        }
        assert!(!path.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn process_exit_during_moves_preserves_new_files_and_recovers() -> Result<()> {
        const CHILD: &str = "WCCS_DESKTOP_CRASH_FIXTURE";
        if let Some(root) = std::env::var_os(CHILD) {
            let root = PathBuf::from(root);
            let dirs = Locations {
                private: &root.join("private"),
                public: &root.join("public"),
                old: &root.join("old"),
                common_old: &root.join("common"),
                staged: &root.join("staged"),
            };
            reconcile(
                &DesktopFiles {
                    keep: vec![],
                    materials: vec![],
                },
                dirs,
                &|| Ok(()),
                &root.join("pending.json"),
                ("job", "device", "sid"),
                |entry, reverse, material, check| {
                    entry.rename(reverse, material, check)?;
                    std::process::exit(71);
                },
            )?;
            panic!("child did not interrupt a move");
        }
        let root =
            std::env::temp_dir().join(format!("wccs-desktop-crash-{}", wccs_protocol::token()));
        for dir in ["private", "public", "old", "common", "staged"] {
            fs::create_dir_all(root.join(dir))?;
        }
        let original = root.join("private/answer.cpp");
        fs::write(&original, b"original")?;
        fs::write(root.join("public/lecture.txt"), b"lesson")?;
        let child=std::process::Command::new(std::env::current_exe()?).args(["--exact","contest_desktop::tests::process_exit_during_moves_preserves_new_files_and_recovers"]).env(CHILD,&root).status()?;
        assert_eq!(child.code(), Some(71));
        let path = root.join("pending.json");
        let mut journal = DesktopJournal::load(&path)?.unwrap();
        fs::write(&original, b"new work")?;
        assert!(
            journal
                .undo(&path, &|| Ok(()), &|entry| entry
                    .rename(true, None, &|| Ok(()))
                    .map(drop))
                .is_err()
        );
        assert_eq!(fs::read(&original)?, b"new work");
        assert_eq!(fs::read(root.join("old/answer.cpp"))?, b"original");
        fs::rename(&original, root.join("private/saved.cpp"))?;
        journal.undo(&path, &|| Ok(()), &|entry| {
            entry.rename(true, None, &|| Ok(())).map(drop)
        })?;
        assert_eq!(fs::read(&original)?, b"original");
        assert_eq!(fs::read(root.join("private/saved.cpp"))?, b"new work");
        assert!(!path.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn unpublished_file_is_downloaded_and_checked_before_use() -> Result<()> {
        let root = std::env::temp_dir().join(format!("wccs-download-{}", wccs_protocol::token()));
        let staged = root.join("staged");
        fs::create_dir_all(&staged)?;
        let server = std::net::TcpListener::bind("127.0.0.1:0")?;
        let address = server.local_addr()?;
        let peer = thread::spawn(move || -> Result<()> {
            use std::io::BufRead;
            for _ in 0..2 {
                let (mut socket, _) = server.accept()?;
                let mut reader = std::io::BufReader::new(&socket);
                let mut line = String::new();
                reader.read_line(&mut line)?;
                assert!(line.starts_with("GET /command/material/0 "));
                loop {
                    line.clear();
                    if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                        break;
                    }
                }
                socket.write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\npdf",
                )?;
            }
            Ok(())
        });
        let remote = Download {
            client: reqwest::blocking::Client::new(),
            url: format!("http://{address}/command"),
            device: "synthetic".into(),
            credential: "synthetic".into(),
        };
        let mut file = DesktopMaterial {
            name: "比赛说明.pdf".into(),
            id: "material".into(),
            size: 3,
            chunks_digest: wccs_protocol::digest(&wccs_protocol::bytes_digest(b"pdf")),
        };
        let handle = stage_file(&root, &staged, &file, Some(&remote), &|| Ok(()))?;
        crate::local_state::delete_on_close(&handle, false)?;
        drop(handle);
        assert_eq!(fs::read(staged.join(&file.name))?, b"pdf");
        file.name = "changed.pdf".into();
        file.chunks_digest = "0".repeat(64);
        assert!(stage_file(&root, &staged, &file, Some(&remote), &|| Ok(())).is_err());
        assert_eq!(entries(&staged)?, vec!["比赛说明.pdf"]);
        peer.join().unwrap()?;
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn cancellation_during_final_chunk_discards_staging_file() -> Result<()> {
        use std::{io::BufRead, sync::atomic::AtomicBool};
        let root =
            std::env::temp_dir().join(format!("wccs-stage-cancel-{}", wccs_protocol::token()));
        let staged = root.join("staged");
        fs::create_dir_all(&staged)?;
        let server = std::net::TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}", server.local_addr()?);
        let live = Arc::new(AtomicBool::new(true));
        let control = live.clone();
        let peer = thread::spawn(move || -> Result<()> {
            let (mut socket, _) = server.accept()?;
            for line in std::io::BufReader::new(&socket).lines() {
                if line?.is_empty() {
                    break;
                }
            }
            control.store(false, Ordering::Release);
            socket.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\npdf",
            )?;
            Ok(())
        });
        let remote = Download {
            client: reqwest::blocking::Client::new(),
            url,
            device: "device".into(),
            credential: "synthetic".into(),
        };
        let file = DesktopMaterial {
            id: "m".into(),
            name: "file.pdf".into(),
            size: 3,
            chunks_digest: wccs_protocol::digest(&wccs_protocol::bytes_digest(b"pdf")),
        };
        let result = stage_file(&root, &staged, &file, Some(&remote), &|| {
            if live.load(Ordering::Acquire) {
                Ok(())
            } else {
                Err("desktop_authorization_ended".into())
            }
        });
        peer.join().unwrap()?;
        assert_eq!(
            result.unwrap_err().to_string(),
            "desktop_authorization_ended"
        );
        assert!(entries(&staged)?.is_empty());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn restart_validates_all_desktop_move_scopes_before_restoring_any_file() -> Result<()> {
        let root =
            std::env::temp_dir().join(format!("wccs-desktop-scope-{}", wccs_protocol::token()));
        let profile = root.join("profile");
        let roots = DesktopRoots {
            private: profile.join("Desktop"),
            public: root.join("public"),
            profile,
            _guards: vec![],
        };
        let state = root.join("desktop-image");
        let retained = roots
            .profile
            .join(format!("WCCS-desktop-{}", wccs_protocol::token()));
        let old = retained.join("previous");
        let staged = retained.join("materials");
        let common_old = state.join(wccs_protocol::token());
        for path in [&old, &staged, &common_old, &roots.private, &roots.public] {
            fs::create_dir_all(path)?;
        }
        let mut moves = Vec::new();
        for (from, to, common) in [
            (
                roots.private.join("answer.cpp"),
                old.join("answer.cpp"),
                false,
            ),
            (
                roots.public.join("lesson.txt"),
                common_old.join("lesson.txt"),
                true,
            ),
            (
                staged.join("notes.pdf"),
                roots.private.join("notes.pdf"),
                false,
            ),
        ] {
            fs::write(&to, b"fixture")?;
            let file = identify(&to)?.unwrap();
            moves.push(DesktopMove {
                from,
                to,
                common,
                file,
            });
        }
        let mut journal = DesktopJournal {
            command: "job".into(),
            device: "device".into(),
            sid: "sid".into(),
            attempted: moves.len(),
            moves,
        };
        let path = state.join("pending.json");
        // A stale journal can still name the right file even after a desktop or backup root changed.
        let original = journal.moves[0].from.clone();
        journal.moves[0].from = root.join("answer.cpp");
        journal.begin(&path, &|| Ok(()))?;
        let restore = |entry: &DesktopMove| entry.rename(true, None, &|| Ok(())).map(drop);
        assert!(recover_journal(&path, "device", "sid", &roots, &|| Ok(()), restore).is_err());
        assert!(path.exists() && roots.private.join("notes.pdf").exists());
        assert!(!root.join("answer.cpp").exists() && !staged.join("notes.pdf").exists());
        journal.moves[0].from = original;
        journal.moves[0].common = true;
        crate::local_state::persist(&path, &serde_json::to_vec(&journal)?).unwrap();
        assert!(recover_journal(&path, "device", "sid", &roots, &|| Ok(()), restore).is_err());
        journal.moves[0].common = false;
        crate::local_state::persist(&path, &serde_json::to_vec(&journal)?).unwrap();
        recover_journal(&path, "device", "sid", &roots, &|| Ok(()), restore)?;
        for file in [
            roots.private.join("answer.cpp"),
            roots.public.join("lesson.txt"),
            staged.join("notes.pdf"),
        ] {
            assert_eq!(fs::read(file)?, b"fixture");
        }
        assert!(!path.exists());
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn final_desktop_check_requires_live_authorization_and_approved_material_bytes() -> Result<()> {
        use std::cell::Cell;
        let root =
            std::env::temp_dir().join(format!("wccs-desktop-final-{}", wccs_protocol::token()));
        let paths = ["private", "public", "old", "common", "staged"].map(|s| root.join(s));
        for path in &paths {
            fs::create_dir_all(path)?;
        }
        let [private, public, old, common_old, staged] = &paths;
        let dirs = || Locations {
            private,
            public,
            old,
            common_old,
            staged,
        };
        let plan = DesktopFiles {
            keep: vec![],
            materials: vec![DesktopMaterial {
                id: "m".into(),
                name: "notice.pdf".into(),
                size: 3,
                chunks_digest: wccs_protocol::digest(&wccs_protocol::bytes_digest(b"pdf")),
            }],
        };
        let journal = root.join("pending.json");
        let binding = ("job", "device", "sid");
        fs::write(private.join("answer.cpp"), b"contestant work")?;
        fs::write(public.join("lesson.txt"), b"public lesson")?;
        let source = staged.join("notice.pdf");
        fs::write(&source, b"old")?;
        let error = reconcile(
            &plan,
            dirs(),
            &|| Ok(()),
            &journal,
            binding,
            DesktopMove::rename,
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "desktop_material_changed");
        assert_eq!(fs::read(private.join("answer.cpp"))?, b"contestant work");
        assert_eq!(fs::read(public.join("lesson.txt"))?, b"public lesson");
        assert!(!private.join("notice.pdf").exists());

        fs::write(&source, b"pdf")?;
        let error = reconcile(
            &plan,
            dirs(),
            &|| Ok(()),
            &journal,
            binding,
            |entry, reverse, material, check| {
                if !reverse && material.is_some() {
                    fs::rename(&source, staged.join("saved.pdf"))?;
                    fs::write(&source, b"new")?;
                }
                entry.rename(reverse, material, check)
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "desktop_contents_changed");
        assert_eq!(fs::read(&source)?, b"new");
        assert_eq!(fs::read(staged.join("saved.pdf"))?, b"pdf");
        assert_eq!(fs::read(private.join("answer.cpp"))?, b"contestant work");
        assert_eq!(fs::read(public.join("lesson.txt"))?, b"public lesson");
        assert!(!journal.exists());

        fs::write(&source, b"pdf")?;
        let material_moved = Cell::new(false);
        let enumerated = Cell::new(false);
        let check = || -> Result<()> {
            if material_moved.get() {
                if enumerated.replace(true) {
                    return Err("desktop_authorization_ended".into());
                }
                // Another writer cannot change the confirmed bytes before the commit decision.
                assert!(fs::write(private.join("notice.pdf"), b"new").is_err());
            }
            Ok(())
        };
        let error = reconcile(
            &plan,
            dirs(),
            &check,
            &journal,
            binding,
            |entry, reverse, material, check| {
                let handle = entry.rename(reverse, material, check)?;
                if material.is_some() {
                    material_moved.set(true);
                }
                Ok(handle)
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "desktop_authorization_ended");
        assert!(!journal.exists());
        assert_eq!(fs::read(&source)?, b"pdf");
        assert_eq!(fs::read(private.join("answer.cpp"))?, b"contestant work");
        assert_eq!(fs::read(public.join("lesson.txt"))?, b"public lesson");
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn exact_files_on_merged_desktop_and_interrupted_apply() -> Result<()> {
        let root = std::env::temp_dir().join(format!("wccs-desktop-{}", wccs_protocol::token()));
        fs::create_dir(&root)?;
        let paths = ["private", "public", "old", "common-old", "staged"].map(|n| root.join(n));
        for path in &paths {
            fs::create_dir(path)?;
        }
        let [private, public, old, common_old, staged] = &paths;
        let dirs = || Locations {
            private,
            public,
            old,
            common_old,
            staged,
        };
        fs::write(private.join("练习.cpp"), b"original")?;
        fs::write(private.join("说明.pdf"), b"old pdf")?;
        fs::write(public.join("编辑器.lnk"), b"shortcut")?;
        fs::create_dir(public.join("课程"))?;
        fs::write(public.join("课程/unit.txt"), b"lesson")?;
        let material = DesktopMaterial {
            id: "material".into(),
            name: "说明.pdf".into(),
            size: 3,
            chunks_digest: wccs_protocol::digest(&wccs_protocol::bytes_digest(b"pdf")),
        };
        let source = root.join("WCCS-resources/material");
        fs::create_dir_all(&source)?;
        fs::write(source.join("说明.pdf"), b"pdf")?;
        let handle = stage_file(&root, staged, &material, None, &|| Ok(()))?;
        crate::local_state::delete_on_close(&handle, false)?;
        drop(handle);
        let files = DesktopFiles {
            keep: vec!["编辑器.lnk".into()],
            materials: vec![material],
        };
        assert!(files.valid());
        let mut bad = files.clone();
        bad.keep.push("missing".into());
        assert!(
            reconcile(
                &bad,
                dirs(),
                &|| Ok(()),
                &root.join("pending.json"),
                ("job", "device", "sid"),
                DesktopMove::rename
            )
            .is_err()
        );
        assert!(
            reconcile(
                &files,
                dirs(),
                &|| Ok(()),
                &root.join("pending.json"),
                ("job", "device", "sid"),
                |entry, reverse, material, check| {
                    if !reverse && entry.from.parent() == Some(staged.as_path()) {
                        return Err("synthetic_failure".into());
                    }
                    entry.rename(reverse, material, check)
                }
            )
            .is_err()
        );
        assert_eq!(fs::read(private.join("说明.pdf"))?, b"old pdf");
        assert!(public.join("课程/unit.txt").is_file());
        reconcile(
            &files,
            dirs(),
            &|| Ok(()),
            &root.join("pending.json"),
            ("job", "device", "sid"),
            DesktopMove::rename,
        )?;
        assert_eq!(entries(private)?, vec!["说明.pdf"]);
        assert_eq!(fs::read(private.join("说明.pdf"))?, b"pdf");
        assert_eq!(entries(public)?, vec!["编辑器.lnk"]);
        assert_eq!(fs::read(old.join("练习.cpp"))?, b"original");
        assert!(common_old.join("课程/unit.txt").is_file());
        fs::remove_dir_all(root)?;
        Ok(())
    }
}
