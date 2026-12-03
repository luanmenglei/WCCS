//! Resumable data transfer worker, isolated from the control lease and native session thread.
use crate::http_response::{HttpStatusError, SuccessResponse};
use crate::{connection, file_transaction, host::Result, identity::Identity, local_state::persist};
use crate::{file_transaction::read_regular, local_state::StagedFile};
use reqwest::blocking::Client;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeSet, HashMap, HashSet},
    fs,
    io::{Read, Seek, Write},
    os::windows::fs::OpenOptionsExt,
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use wccs_protocol::{
    bytes_digest, digest,
    distribution::{CHUNK_SIZE, Command, Manifest, Progress},
};

#[derive(Deserialize)]
struct Reply {
    jobs: Vec<JobEntry>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum JobEntry {
    Command(Box<Command>),
    Invalid(serde::de::IgnoredAny),
}

#[derive(Default)]
struct WorkerState {
    binding: String,
    jobs: HashMap<String, JobCursor>,
    replay: ReplayState,
}

struct JobCursor {
    verified: usize,
    retry_at: Option<Instant>,
    last_seen: Instant,
}

impl WorkerState {
    fn job(&mut self, id: &str, now: Instant) -> &mut JobCursor {
        // Cursors avoid rescanning large files between batches. Eviction only costs a recheck.
        if self.jobs.len() >= 1024
            && !self.jobs.contains_key(id)
            && let Some(oldest) = self
                .jobs
                .iter()
                .min_by_key(|(_, job)| job.last_seen)
                .map(|(key, _)| key.clone())
        {
            self.jobs.remove(&oldest);
        }
        self.jobs.entry(id.to_owned()).or_insert(JobCursor {
            verified: 0,
            retry_at: None,
            last_seen: now,
        })
    }
}
#[derive(Deserialize, Serialize)]
struct Receipt {
    binding: String,
    progress: Progress,
}

pub fn diagnostic_summary(path: &Path, identity: &Identity) -> Vec<serde_json::Value> {
    let Ok(server) = connection::server(path, identity) else {
        return vec![];
    };
    let binding = format!("{server}:{}", connection::binding(identity));
    let Ok(entries) = fs::read_dir(path.with_extension("distribution")) else {
        return vec![];
    };
    entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension()?.to_str()? != "json" {
                return None;
            }
            let bytes = read_regular(&path, 16384).ok()??;
            let receipt: Receipt = serde_json::from_slice(&bytes).ok()?;
            (receipt.binding == binding && receipt.progress.valid()).then(|| serde_json::json!({
            "job_id":receipt.progress.job_id,"stage":receipt.progress.stage,
            "verified_chunks":receipt.progress.verified_chunks,"detail":receipt.progress.detail,
            "server_acknowledged":false
        }))
        })
        .take(32)
        .collect()
}

fn cache_root(path: &Path, binding: &str, manifest: &Manifest) -> PathBuf {
    path.with_extension("distribution")
        .join(digest(binding))
        .join(&manifest.id)
}
fn cached(root: &Path, manifest: &Manifest, index: usize) -> Result<bool> {
    Ok(
        read_regular(&root.join(format!("{index}.chunk")), CHUNK_SIZE as u64)?.is_some_and(
            |bytes| {
                Some(bytes.len()) == manifest.chunk_length(index)
                    && bytes_digest(&bytes) == manifest.hashes[index]
            },
        ),
    )
}
fn store_chunk(root: &Path, index: usize, bytes: &[u8]) -> Result<()> {
    let _guards = file_transaction::guard_directory(root, true)?;
    let target = root.join(format!("{index}.chunk"));
    if read_regular(&target, CHUNK_SIZE as u64)?.is_some() {
        fs::remove_file(&target)?;
    }
    let mut file = fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(target)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}
fn verify_file(path: &Path, manifest: &Manifest) -> Result<bool> {
    use std::os::windows::fs::OpenOptionsExt;
    let mut file = fs::OpenOptions::new()
        .read(true)
        .share_mode(1)
        .custom_flags(windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(path)?;
    if file_transaction::regular_length(&file)? != manifest.size {
        return Ok(false);
    }
    verify_chunks(&mut file, manifest)
}
fn verify_chunks(file: &mut fs::File, manifest: &Manifest) -> Result<bool> {
    for (index, expected) in manifest.hashes.iter().enumerate() {
        let mut bytes = vec![0; manifest.chunk_length(index).ok_or("manifest_invalid")?];
        file.read_exact(&mut bytes)?;
        if bytes_digest(&bytes) != *expected {
            return Ok(false);
        }
    }
    Ok(true)
}
fn publish(path: &Path, binding: &str, command: &Command, test_mode: bool) -> Result<()> {
    let parent = if test_mode {
        path.with_extension("distribution-output")
    } else {
        PathBuf::from(&command.directory)
    };
    let root = parent.join("WCCS-resources");
    let _guards = file_transaction::guard_directory(&root, true)?;
    file_transaction::owned_root(&root, &command.device_id)?;
    let version = root.join(&command.manifest.id);
    let _version_guards = file_transaction::guard_directory(&version, true)?;
    file_transaction::owned_root(&version, &command.device_id)?;
    let target = version.join(&command.manifest.name);
    if fs::symlink_metadata(&target).is_ok() {
        return if verify_file(&target, &command.manifest)? {
            Ok(())
        } else {
            Err("file_conflict".into())
        };
    }
    let cache = cache_root(path, binding, &command.manifest);
    let _cache_guards = file_transaction::guard_directory(&cache, false)?;
    let mut staged = StagedFile::create(&target)?;
    for (index, expected) in command.manifest.hashes.iter().enumerate() {
        let bytes = read_regular(&cache.join(format!("{index}.chunk")), CHUNK_SIZE as u64)?
            .ok_or("cache_corrupt")?;
        if bytes_digest(&bytes) != *expected
            || Some(bytes.len()) != command.manifest.chunk_length(index)
        {
            return Err("cache_corrupt".into());
        }
        staged.file.write_all(&bytes)?;
    }
    staged.file.rewind()?;
    // This handle owns a newly created, delete-pending file. Windows may report
    // zero links until publication. Its length and bytes are verified directly.
    if staged.file.metadata()?.len() != command.manifest.size
        || !verify_chunks(&mut staged.file, &command.manifest)?
    {
        return Err("cache_corrupt".into());
    }
    publish_verified(staged, &target, &command.manifest)
}

fn publish_verified(staged: StagedFile, target: &Path, manifest: &Manifest) -> Result<()> {
    // Keep the verified handle until publication. A competing destination is
    // accepted only when it already contains the same complete artifact.
    if let Err(error) = staged.commit(false) {
        if fs::symlink_metadata(target).is_ok() {
            return if verify_file(target, manifest)? {
                Ok(())
            } else {
                Err("file_conflict".into())
            };
        }
        return Err(error.into());
    }
    Ok(())
}
fn permanent_rejection(status: reqwest::StatusCode) -> bool {
    matches!(status.as_u16(), 400 | 403 | 404 | 409 | 410 | 422)
}

fn report(
    client: &Client,
    server: &str,
    identity: &Identity,
    credential: &str,
    receipt: &Receipt,
) -> Result<()> {
    #[derive(Deserialize)]
    struct Ack {
        accepted: bool,
        job_id: String,
    }
    let response = client
        .post(format!("{server}/api/device/distribution/progress"))
        .bearer_auth(credential)
        .header("X-WCCS-Device-ID", &identity.device_id)
        .json(&receipt.progress)
        .send()?;
    let ack: Ack = crate::http_response::read_ack(response)?;
    if !ack.accepted || ack.job_id != receipt.progress.job_id {
        return Err("distribution_ack_mismatch".into());
    }
    Ok(())
}
// Keep ownership of the exact on-disk receipt until the acknowledgement is checked.
fn save_result(path: &Path, receipt: &Receipt) -> Result<fs::File> {
    let mut staged = StagedFile::create(path)?;
    serde_json::to_writer(&mut staged.file, receipt)?;
    Ok(staged.commit_open(false)?)
}

const REPLAY_BATCH: usize = 4;
const REPLAY_START_WINDOW: Duration = Duration::from_secs(1);
const RETRY_DELAY: Duration = Duration::from_secs(2);

#[derive(Default)]
struct ReplayState {
    after: Option<String>,
    retry_at: Option<Instant>,
}

pub fn worker(path: &Path, test_mode: bool, stop: Arc<AtomicBool>) {
    let Ok(client) = crate::discovery::client(path, 8, 3) else {
        return;
    };
    let mut state = WorkerState::default();
    while !stop.load(Ordering::Relaxed) {
        match cycle(&client, path, test_mode, &stop, &mut state) {
            Ok(true) => continue,
            Ok(false) => {}
            Err(error) => {
                crate::host::log_error(path, "distribution_sync_unavailable", error.as_ref())
            }
        }
        for _ in 0..10 {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }
}
pub fn simulate_once(path: &Path) -> Result<()> {
    let client = crate::discovery::client(path, 8, 8)?;
    cycle(
        &client,
        path,
        true,
        &AtomicBool::new(false),
        &mut WorkerState::default(),
    )?;
    Ok(())
}
fn cycle(
    client: &Client,
    path: &Path,
    test_mode: bool,
    stop: &AtomicBool,
    state: &mut WorkerState,
) -> Result<bool> {
    let identity: Identity = serde_json::from_slice(&fs::read(path)?)?;
    let credential = crate::identity::credential(path, &identity)
        .map_err(|_| "distribution_credential_unavailable")?;
    let server =
        connection::server(path, &identity).map_err(|_| "distribution_server_unavailable")?;
    let binding = format!("{server}:{}", connection::binding(&identity));
    let directory = path.with_extension("distribution");
    let _guards = file_transaction::guard_directory(&directory, true)?;
    // Only one command executor may inspect and publish for this identity at a time.
    use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let owner = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(directory.join("worker.lock"))?;
    file_transaction::regular_length(&owner)?;
    if state.binding != binding {
        state.jobs.clear();
        state.replay = ReplayState::default();
        state.binding.clone_from(&binding);
    }
    let transfer = Transfer {
        client,
        path,
        server: &server,
        identity: &identity,
        credential: &credential,
        binding: &binding,
        test_mode,
    };
    let mut attempted = HashSet::new();
    let polled = transfer.poll(&directory, stop, state, &mut attempted);
    // A failed poll can coexist with a working progress endpoint.
    let replayed = transfer.replay(&directory, stop, &mut state.replay, &attempted)?;
    Ok(polled? || replayed)
}

struct Transfer<'a> {
    client: &'a Client,
    path: &'a Path,
    server: &'a str,
    identity: &'a Identity,
    credential: &'a str,
    binding: &'a str,
    test_mode: bool,
}

impl Transfer<'_> {
    fn poll(
        &self,
        directory: &Path,
        stop: &AtomicBool,
        state: &mut WorkerState,
        attempted: &mut HashSet<String>,
    ) -> Result<bool> {
        if stop.load(Ordering::Relaxed) {
            return Ok(false);
        }
        let adapter = if self.test_mode {
            "simulation"
        } else {
            "service"
        };
        let reply: Reply = self
            .client
            .post(format!("{}/api/device/distribution/poll", self.server))
            .bearer_auth(self.credential)
            .header("X-WCCS-Device-ID", &self.identity.device_id)
            .json(&serde_json::json!({"adapter":adapter}))
            .send()?
            .require_success()?
            .json()?;
        let mut advanced = false;
        for entry in reply.jobs {
            if stop.load(Ordering::Relaxed) {
                break;
            }
            let JobEntry::Command(command) = entry else {
                eprintln!("distribution_command_invalid");
                continue;
            };
            if command.device_id != self.identity.device_id
                || command.adapter != adapter
                || !wccs_protocol::valid_id(&command.job_id)
                || !wccs_protocol::distribution::filename(&command.job_id)
                || !command.manifest.valid()
                || !wccs_protocol::preparation::directory(&command.directory)
                || !(65536..=16777216).contains(&command.bytes_per_second)
            {
                eprintln!("distribution_command_invalid");
                continue;
            }
            let file_name = format!("{}.json", command.job_id);
            let receipt_path = directory.join(&file_name);
            match fs::symlink_metadata(&receipt_path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                _ => continue,
            }
            if !attempted.insert(file_name) {
                continue;
            }
            let now = Instant::now();
            let cursor = state.job(&command.job_id, now);
            cursor.last_seen = now;
            if cursor.retry_at.is_some_and(|at| at > now) {
                continue;
            }
            match self.process(&command, cursor, &receipt_path) {
                Ok(progress) => {
                    advanced |= progress;
                    cursor.retry_at = None;
                }
                Err(_) => {
                    cursor.retry_at = Some(Instant::now() + RETRY_DELAY);
                    eprintln!("distribution_job_retry_pending");
                }
            }
        }
        Ok(advanced)
    }

    fn process(
        &self,
        command: &Command,
        cursor: &mut JobCursor,
        receipt_path: &Path,
    ) -> Result<bool> {
        let cache = cache_root(self.path, self.binding, &command.manifest);
        let total = command.manifest.hashes.len();
        let mut advanced = false;
        let prefix = (|| -> Result<()> {
            let _guards = file_transaction::guard_directory(&cache, true)?;
            while cursor.verified < total && cached(&cache, &command.manifest, cursor.verified)? {
                cursor.verified += 1;
            }
            Ok(())
        })();
        let result = match prefix {
            Err(error) => Err(error),
            Ok(()) if cursor.verified == total && command.publish => {
                publish(self.path, self.binding, command, self.test_mode)
                    .map(|()| ("published", "file_published"))
            }
            Ok(()) if cursor.verified == total => Ok(("ready", "awaiting_publication")),
            Ok(()) => {
                let index = cursor.verified;
                match self.download(command, index)? {
                    Some(bytes) => store_chunk(&cache, index, &bytes).map(|()| {
                        cursor.verified += 1;
                        advanced = true;
                        if cursor.verified == total {
                            ("ready", "awaiting_publication")
                        } else {
                            ("downloading", "chunks_verified")
                        }
                    }),
                    None => Ok(("failed", "transfer_failed")),
                }
            }
        };
        let (stage, detail) = result.unwrap_or_else(|error| {
            (
                "failed",
                match error.to_string().as_str() {
                    "target_reparse_point" => "target_reparse_point",
                    "file_conflict" => "file_conflict",
                    "cache_corrupt" => "cache_corrupt",
                    _ => "transfer_failed",
                },
            )
        });
        let receipt = Receipt {
            binding: self.binding.into(),
            progress: Progress {
                job_id: command.job_id.clone(),
                stage: stage.into(),
                verified_chunks: cursor.verified,
                detail: detail.into(),
            },
        };
        let file = save_result(receipt_path, &receipt)?;
        if self.deliver(receipt_path, &file, &receipt).is_err() {
            eprintln!("distribution_receipt_pending");
        }
        Ok(advanced)
    }

    fn deliver(&self, path: &Path, file: &fs::File, receipt: &Receipt) -> Result<()> {
        match report(
            self.client,
            self.server,
            self.identity,
            self.credential,
            receipt,
        ) {
            Ok(()) => Ok(crate::local_state::remove_open_file(file)?),
            Err(e)
                if e.downcast_ref::<HttpStatusError>()
                    .is_some_and(|err| permanent_rejection(err.0)) =>
            {
                quarantine(path, file)
            }
            Err(e) => Err(e),
        }
    }

    fn replay_one(&self, path: &Path) -> Result<()> {
        use windows::Win32::Storage::FileSystem::{
            DELETE, FILE_FLAG_OPEN_REPARSE_POINT, FILE_GENERIC_READ,
        };
        let mut file = match fs::OpenOptions::new()
            .access_mode(FILE_GENERIC_READ.0 | DELETE.0)
            .share_mode(0)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(path)
        {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e.into()),
        };
        let length = file_transaction::regular_length(&file)?;
        if length > 16384 {
            return quarantine(path, &file);
        }
        let mut bytes = vec![0; length as usize];
        file.read_exact(&mut bytes)?;
        let receipt = serde_json::from_slice::<Receipt>(&bytes).ok().filter(|r| {
            r.binding == self.binding
                && r.progress.valid()
                && Some(r.progress.job_id.as_str()) == path.file_stem().and_then(|s| s.to_str())
        });
        match receipt {
            Some(receipt) => self.deliver(path, &file, &receipt),
            None => quarantine(path, &file),
        }
    }

    fn replay(
        &self,
        directory: &Path,
        stop: &AtomicBool,
        state: &mut ReplayState,
        attempted: &HashSet<String>,
    ) -> Result<bool> {
        if stop.load(Ordering::Relaxed) || state.retry_at.is_some_and(|at| Instant::now() < at) {
            return Ok(false);
        }
        let cursor = directory.join("replay.cursor");
        let after = state.after.get_or_insert_with(|| {
            read_regular(&cursor, 1024)
                .ok()
                .flatten()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_default()
        });
        // Keep at most one window in memory. Inspect names only, and open selected receipts by handle.
        let mut window = BTreeSet::new();
        let mut overflow = false;
        for entry in fs::read_dir(directory)? {
            if stop.load(Ordering::Relaxed) {
                return Ok(false);
            }
            let name = entry?.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !name.ends_with(".json") || attempted.contains(name) {
                continue;
            }
            window.insert((name <= after.as_str(), name.to_owned()));
            if window.len() > REPLAY_BATCH {
                window.pop_last();
                overflow = true;
            }
        }
        let started = Instant::now();
        let mut failed = false;
        let mut last = None;
        for (_, name) in window {
            if stop.load(Ordering::Relaxed) || started.elapsed() >= REPLAY_START_WINDOW {
                overflow = true;
                break;
            }
            if self.replay_one(&directory.join(&name)).is_err() {
                failed = true;
                eprintln!("distribution_receipt_pending");
            }
            last = Some(name);
        }
        if let Some(last) = last {
            // A skipped or busy entry cannot monopolize the first slot after a service restart.
            if (failed || overflow) && *after != last && persist(&cursor, last.as_bytes()).is_err()
            {
                // The checkpoint is a scheduling hint. Keep rotating in memory if the disk is full.
                eprintln!("distribution_cursor_failed");
            }
            *after = last;
        }
        state.retry_at = (failed || !overflow).then(|| Instant::now() + RETRY_DELAY);
        Ok(overflow && !failed)
    }

    fn download(&self, command: &Command, index: usize) -> Result<Option<Vec<u8>>> {
        let response = self
            .client
            .get(format!(
                "{}/api/device/distribution/{}/{index}",
                self.server, command.job_id
            ))
            .bearer_auth(self.credential)
            .header("X-WCCS-Device-ID", &self.identity.device_id)
            .send()?;
        if permanent_rejection(response.status()) {
            return Ok(None);
        }
        let response = response.require_success()?;
        let mut bytes = Vec::new();
        response
            .take(CHUNK_SIZE as u64 + 1)
            .read_to_end(&mut bytes)?;
        Ok((Some(bytes.len()) == command.manifest.chunk_length(index)
            && bytes_digest(&bytes) == command.manifest.hashes[index])
            .then_some(bytes))
    }
}

fn quarantine(path: &Path, file: &fs::File) -> Result<()> {
    let rejected = path.with_extension(format!("{}.rejected", wccs_protocol::token()));
    crate::local_state::rename_open_file(file, &rejected, false)?;
    eprintln!("distribution_receipt_rejected");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn busy_download_does_not_block_its_peer_or_immediately_retry() -> Result<()> {
        use serde_json::json;
        use std::io::{BufRead, BufReader};
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let server = format!("http://{}", listener.local_addr()?);
        let command = |id| {
            json!({
                "job_id":id,"device_id":"device","generation":1,
                "manifest":{"id":id,"name":"file.txt","size":1,"hashes":[bytes_digest(b"x")]},
                "directory":"C:\\Contest","publish":false,"bytes_per_second":65536,"adapter":"simulation"
            })
        };
        let busy = command("busy");
        let batch = json!({"jobs":[busy,command("healthy")]}).to_string();
        let second = json!({"jobs":[busy]}).to_string();
        let ack = json!({"accepted":true,"job_id":"healthy"}).to_string();
        let peer = std::thread::spawn(move || -> Result<()> {
            for (path, status, body) in [
                ("poll", 200, batch.as_str()),
                ("busy/0", 503, ""),
                ("healthy/0", 200, "x"),
                ("progress", 200, &ack),
                ("poll", 200, &second),
            ] {
                let (mut socket, _) = listener.accept()?;
                let mut reader = BufReader::new(&socket);
                let mut line = String::new();
                reader.read_line(&mut line)?;
                assert!(line.contains(&format!(" /api/device/distribution/{path} HTTP/")));
                let mut length = 0;
                loop {
                    line.clear();
                    if reader.read_line(&mut line)? == 0 || line == "\r\n" {
                        break;
                    }
                    if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = value.trim().parse()?;
                    }
                }
                reader.read_exact(&mut vec![0; length])?;
                write!(
                    socket,
                    "HTTP/1.1 {status} Test\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )?;
            }
            Ok(())
        });
        let root = std::env::temp_dir().join(format!("wccs-batch-{}", wccs_protocol::token()));
        fs::create_dir(&root)?;
        let path = root.canonicalize()?.join("identity.json");
        fs::write(&path, json!({"server":server,"device_id":"device","enrollment_token":"synthetic","device_token":wccs_protocol::token()}).to_string())?;
        let mut state = WorkerState::default();
        let client = crate::discovery::client(&path, 2, 2)?;
        let stop = AtomicBool::new(false);
        assert!(cycle(&client, &path, true, &stop, &mut state)?);
        assert!(
            !path
                .with_extension("distribution")
                .join("healthy.json")
                .exists()
        );
        assert_eq!(state.jobs["healthy"].verified, 1);
        assert_eq!(state.jobs["busy"].verified, 0);
        assert!(state.jobs["busy"].retry_at.is_some());
        // Keep the second poll independent of wall-clock delays on slow test hosts.
        let retry = Some(Instant::now() + Duration::from_secs(60));
        state.jobs.get_mut("busy").unwrap().retry_at = retry;
        assert!(!cycle(&client, &path, true, &stop, &mut state)?);
        assert_eq!(state.jobs["busy"].retry_at, retry);
        peer.join().unwrap()?;
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn malformed_command_does_not_discard_its_peers() {
        let reply: Reply = serde_json::from_value(serde_json::json!({"jobs": [
            {"job_id":"incomplete"},
            {"job_id":"valid","device_id":"device","generation":1,
             "manifest":{"id":"artifact","name":"notice.txt","size":1,"hashes":[bytes_digest(b"x")]},
             "directory":"C:\\Contest","publish":false,"bytes_per_second":65536,"adapter":"service"}
        ]})).unwrap();
        assert!(matches!(&reply.jobs[0], JobEntry::Invalid(_)));
        assert!(matches!(&reply.jobs[1], JobEntry::Command(c) if c.job_id == "valid"));
    }

    #[test]
    fn pending_result_cannot_be_replaced_or_unlinked_during_acknowledgement() -> Result<()> {
        let root = std::env::temp_dir().join(format!("wccs-spool-{}", wccs_protocol::token()));
        fs::create_dir(&root)?;
        let path = root.join("job.json");
        let mut receipt = Receipt {
            binding: "synthetic".into(),
            progress: Progress {
                job_id: "job".into(),
                stage: "ready".into(),
                verified_chunks: 1,
                detail: "awaiting_publication".into(),
            },
        };
        let file = save_result(&path, &receipt)?;
        assert!(fs::rename(&path, root.join("different.json")).is_err());
        assert!(fs::remove_file(&path).is_err());
        drop(file);
        receipt.progress.stage = "published".into();
        receipt.progress.detail = "file_published".into();
        assert!(save_result(&path, &receipt).is_err());
        let still_pending: Receipt = serde_json::from_slice(&fs::read(&path)?)?;
        assert_eq!(still_pending.progress.stage, "ready");
        assert_eq!(fs::read_dir(&root)?.count(), 1);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn replay_window_resumes_after_busy_entries_across_restarts() -> Result<()> {
        let root = std::env::temp_dir().join(format!("wccs-replay-{}", wccs_protocol::token()));
        fs::create_dir(&root)?;
        let mut locked = Vec::new();
        for i in 0..REPLAY_BATCH {
            let path = root.join(format!("busy-{i}.json"));
            locked.push(
                fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .share_mode(0)
                    .open(path)?,
            );
        }
        let invalid = root.join("late.json");
        fs::write(&invalid, b"invalid")?;
        let identity: Identity = serde_json::from_value(serde_json::json!({
            "server":"http://127.0.0.1","device_id":"device","enrollment_token":"synthetic"
        }))?;
        let client = Client::new();
        let transfer = Transfer {
            client: &client,
            path: &root.join("identity.json"),
            server: &identity.server,
            identity: &identity,
            credential: "synthetic",
            binding: "synthetic",
            test_mode: true,
        };
        let stop = AtomicBool::new(false);
        let attempted = HashSet::new();
        transfer.replay(&root, &stop, &mut ReplayState::default(), &attempted)?;
        assert!(invalid.exists());
        // A fresh worker loads the checkpoint even though none of the busy files was removed.
        transfer.replay(&root, &stop, &mut ReplayState::default(), &attempted)?;
        assert!(!invalid.exists());
        let rejected = fs::read_dir(&root)?
            .flatten()
            .find(|e| e.path().extension().is_some_and(|s| s == "rejected"))
            .unwrap();
        assert_eq!(fs::read(rejected.path())?, b"invalid");
        drop(locked);
        fs::remove_dir_all(root)?;
        Ok(())
    }
    #[test]
    fn diagnostic_receipts_redact_binding_and_reject_unknown_reason() {
        let root = std::env::temp_dir().join(format!(
            "wccs-distribution-diagnostic-{}",
            wccs_protocol::token()
        ));
        let path = root.join("identity.json");
        let identity:Identity=serde_json::from_value(serde_json::json!({"server":"https://example.test","device_id":"device","enrollment_token":"SECRET_ENROLLMENT","device_token":"SECRET_DEVICE"})).unwrap();
        let directory = path.with_extension("distribution");
        fs::create_dir_all(&directory).unwrap();
        let binding = format!("https://example.test:{}", connection::binding(&identity));
        let receipt = serde_json::json!({"binding":binding,"progress":{"job_id":"job","stage":"failed","verified_chunks":1,"detail":"transfer_failed"}});
        fs::write(directory.join("job.json"), receipt.to_string()).unwrap();
        let summary = serde_json::json!(diagnostic_summary(&path, &identity)).to_string();
        assert!(summary.contains("transfer_failed"));
        assert!(!summary.contains("SECRET"));
        assert!(!summary.contains("example.test"));
        assert!(!summary.contains(&binding));
        let mut malicious = receipt;
        malicious["progress"]["detail"] = serde_json::json!("SECRET_FROM_ERROR");
        fs::write(directory.join("job.json"), malicious.to_string()).unwrap();
        assert!(diagnostic_summary(&path, &identity).is_empty());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn publication_reuses_verified_chunks_and_preserves_changed_files() {
        let root =
            std::env::temp_dir().join(format!("wccs-distribution-{}", wccs_protocol::token()));
        fs::create_dir(&root).unwrap();
        let identity = root.canonicalize().unwrap().join("identity.json");
        let content = b"contest resource";
        let command = Command {
            job_id: "job".into(),
            device_id: "device".into(),
            generation: 1,
            manifest: Manifest {
                id: "artifact".into(),
                name: "资料.txt".into(),
                size: content.len() as u64,
                hashes: vec![bytes_digest(content)],
            },
            directory: "C:\\unused-native-target".into(),
            publish: true,
            bytes_per_second: 65536,
            adapter: "simulation".into(),
        };
        let cache = cache_root(&identity, "binding", &command.manifest);
        store_chunk(&cache, 0, content).unwrap();
        assert!(cached(&cache, &command.manifest, 0).unwrap());
        publish(&identity, "binding", &command, true).unwrap();
        publish(&identity, "binding", &command, true).unwrap();
        let target = identity
            .with_extension("distribution-output")
            .join("WCCS-resources/artifact/资料.txt");
        assert_eq!(fs::read(&target).unwrap(), content);
        let unrelated = target.with_file_name(".job.partial");
        fs::write(&unrelated, b"unrelated").unwrap();
        fs::remove_file(&target).unwrap();
        publish(&identity, "binding", &command, true).unwrap();
        assert_eq!(fs::read(&unrelated).unwrap(), b"unrelated");
        let mut retry = StagedFile::create(&target).unwrap();
        retry.file.write_all(content).unwrap();
        publish_verified(retry, &target, &command.manifest).unwrap();
        fs::write(&target, b"contestant edit").unwrap();
        let mut staged = StagedFile::create(&target).unwrap();
        staged.file.write_all(content).unwrap();
        assert!(publish_verified(staged, &target, &command.manifest).is_err());
        assert!(publish(&identity, "binding", &command, true).is_err());
        assert_eq!(fs::read(&target).unwrap(), b"contestant edit");
        fs::remove_dir_all(root).unwrap();
    }
}
