//! 维护日志区分待补报、已确认和需人工核对的记录。只有新任务可以进入执行。
use super::result;
use crate::file_transaction as files;
use crate::{AgentResult as Result, connection, identity::Identity, local_state::persist};
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};
use wccs_protocol::maintenance::{Command, Result as TaskResult, Template};
#[derive(Deserialize, Serialize)]
pub(super) struct Record {
    pub(super) server: String,
    pub(super) device_binding: String,
    pub(super) command: Command,
    pub(super) result: TaskResult,
    pub(super) acknowledged: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) inspection_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) preparation_digest: Option<String>,
}
pub(super) fn save(path: &Path, record: &Record) -> Result<()> {
    persist(path, &serde_json::to_vec(record)?)
}
/// Only an acknowledged inspection from this device/endpoint can authorize a later step.
pub(super) fn inspection_root(
    path: &Path,
    record: &Record,
    options: &wccs_protocol::recovery::Options,
) -> Option<String> {
    let job = &record.command.recovery.as_ref()?.inspection_job;
    let name = format!("{job}.json");
    if !wccs_protocol::valid_id(job) || !wccs_protocol::recovery::relative(&name) {
        return None;
    }
    let confirmed = std::path::absolute(path.parent()?.join("confirmed")).ok()?;
    let _guards = crate::file_transaction::guard_directory(&confirmed, false).ok()?;
    let bytes =
        crate::file_transaction::read_regular(&confirmed.join(name), 1024 * 1024).ok()??;
    let saved: Record = serde_json::from_slice(&bytes).ok()?;
    if saved.acknowledged
        && saved.server == record.server
        && saved.device_binding == record.device_binding
        && saved.command.device_id == record.command.device_id
        && saved.command.generation == record.command.generation
        && saved.command.instance_id == record.command.instance_id
        && saved.command.job_id == *job
        && saved.result.job_id == *job
        && saved.result.stage == "succeeded"
        && saved.result.detail == "recovery_inspected"
        && matches!(&saved.command.template, Template::Recovery { options: old } if old.action == "inspect" && options.same_scope(old))
    {
        saved.inspection_root
    } else {
        None
    }
}
fn history_path(path: &Path, group: &str) -> Result<std::path::PathBuf> {
    let directory = path.parent().ok_or("maintenance_path_invalid")?.join(group);
    fs::create_dir_all(&directory)?;
    Ok(directory.join(path.file_name().ok_or("maintenance_path_invalid")?))
}

pub(super) fn archive_ack(path: &Path, record: &mut Record) -> Result<()> {
    record.acknowledged = true;
    // Keep the digest of the complete command; large immutable payloads have
    // already been accepted by the server. Commit the marker before unlinking.
    record.command.recovery = None;
    // Version 1 transactions may still need the original profile after a failed rollback.
    if record.preparation_digest.is_some() || record.result.detail != "rollback_failed" {
        record.command.preparation = None;
    }
    record.result.recovery = None;
    save(&history_path(path, "confirmed")?, record)?;
    fs::remove_file(path)?;
    Ok(())
}

fn load_pending(path: &Path) -> Result<Option<Record>> {
    // The command and result can each contain one recovery manifest.
    let limit = 2 * wccs_protocol::recovery::MAX_MANIFEST_BYTES as u64 + 16 * 1024 * 1024;
    let Some(bytes) =
        files::read_regular(path, limit).map_err(|_| "maintenance_record_unreadable")?
    else {
        return Ok(None);
    };
    let parsed = serde_json::from_slice::<Record>(&bytes)
        .ok()
        .filter(|record| {
            files::job_filename(&record.command.job_id)
                .ok()
                .as_deref()
                .map(std::ffi::OsStr::new)
                == path.file_name()
                && record.result.job_id == record.command.job_id
                && (record.command.preparation.is_none()
                    || record.acknowledged
                    || record.result.command_digest == super::command_digest(&record.command))
        });
    if parsed.is_none() {
        fs::rename(path, history_path(path, "quarantine")?)?;
        eprintln!("maintenance_journal_quarantined");
    }
    Ok(parsed)
}

pub fn quarantined_count(path: &Path) -> usize {
    ["maintenance", "maintenance-v2"]
        .iter()
        .filter_map(|ext| fs::read_dir(path.with_extension(ext).join("quarantine")).ok())
        .flatten()
        .filter_map(|entry| entry.ok())
        .filter(|entry| entry.path().extension().is_some_and(|ext| ext == "json"))
        .count()
}

pub fn diagnostic_summary(path: &Path, identity: &Identity) -> Vec<serde_json::Value> {
    let entries = ["maintenance", "maintenance-v2"]
        .into_iter()
        .flat_map(|extension| {
            let base = path.with_extension(extension);
            [
                base.clone(),
                base.join("confirmed"),
                base.join("quarantine"),
            ]
        })
        .filter_map(|directory| fs::read_dir(directory).ok())
        .flatten();
    let binding = connection::binding(identity);
    let mut records: Vec<Record> = entries
        .filter_map(|entry| {
            let path = entry.ok()?.path();
            if path.extension()?.to_str()? != "json"
                || fs::metadata(&path).ok()?.len() > 2 * 1024 * 1024
            {
                return None;
            }
            let record: Record = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
            (record.device_binding == binding
                && record.result.valid()
                && wccs_protocol::valid_id(&record.command.request_id))
            .then_some(record)
        })
        .collect();
    records.sort_by_key(|record| std::cmp::Reverse(record.command.expires_at));
    records.into_iter().take(32).map(|record|json!({
        "job_id":record.result.job_id,"request_id":record.command.request_id,
        "stage":record.result.stage,"detail":record.result.detail,
        "server_acknowledged":record.acknowledged,
        "steps":record.result.steps.iter().map(|s|json!({"phase":s.phase,"outcome":s.outcome})).collect::<Vec<_>>()
    })).collect()
}
const JOURNALS: [&str; 2] = ["maintenance", "maintenance-v2"];

pub(super) fn open_worker(identity: &Path, test_mode: bool) -> Result<Vec<fs::File>> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let mut guards = Vec::new();
    let absolute = std::path::absolute(identity)?;
    for group in JOURNALS {
        guards.extend(
            crate::file_transaction::guard_directory(&absolute.with_extension(group), true)
                .map_err(|_| "maintenance_journal_directory_invalid")?,
        );
    }
    // Both journal formats belong to the same executor, including during startup recovery.
    let owner = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
        .open(absolute.with_extension(JOURNALS[0]).join("worker.lock"))?;
    crate::file_transaction::regular_length(&owner).map_err(|_| "maintenance_lock_invalid")?;
    guards.push(owner);
    for group in JOURNALS {
        let directory = absolute.with_extension(group);
        for history in ["confirmed", "quarantine"] {
            guards.extend(
                files::guard_directory(&directory.join(history), true)
                    .map_err(|_| "maintenance_history_invalid")?,
            );
        }
        recover(&directory, identity, test_mode)?;
    }
    Ok(guards)
}

fn native_recovery_allowed(test_mode: bool) -> bool {
    !test_mode && wccs_session::ipc::is_system().unwrap_or(false)
}

fn verify_transaction(
    record: &Record,
    identity: &Identity,
    transaction: &files::Journal,
) -> crate::host::Result<()> {
    let completion = match record.command.template {
        Template::PrepareDesktop { .. } => "desktop_updated",
        Template::DeployScripts { .. } => "scripts_activated",
        _ => return Err("preparation_template_required".into()),
    };
    if record.device_binding != connection::binding(identity)
        || record.command.device_id != identity.device_id
        || record.command.job_id != transaction.job_id
        || record.result.job_id != transaction.job_id
        || transaction.completion != completion
        || (record.result.stage == "succeeded" && transaction.phase != "committed")
        || (record.result.detail == "rollback_complete" && transaction.phase != "rolled_back")
    {
        return Err("preparation_record_mismatch".into());
    }
    if record.command.preparation.is_some()
        && record.result.command_digest != super::command_digest(&record.command)
    {
        return Err("preparation_command_mismatch".into());
    }
    match &record.preparation_digest {
        Some(digest)
            if matches!(transaction.schema, 2 | 3)
                && *digest
                    == files::snapshot_digest(transaction, &record.result.command_digest)? =>
        {
            Ok(())
        }
        None if transaction.schema == 1 => {
            crate::preparation::verify_legacy_outputs(&record.command, transaction)
        }
        _ => Err("preparation_snapshot_mismatch".into()),
    }
}

pub(super) fn recover_preparations(
    identity_path: &Path,
    identity: &Identity,
    test_mode: bool,
) -> crate::host::Result<()> {
    files::recover_pending(
        &identity_path.with_extension("preparation"),
        |transaction| {
            if !native_recovery_allowed(test_mode) {
                return Err("preparation_recovery_requires_system_service".into());
            }
            verify_saved_transaction(identity_path, identity, transaction)
        },
    )
}

fn verify_saved_transaction(
    identity_path: &Path,
    identity: &Identity,
    transaction: &files::Journal,
) -> crate::host::Result<()> {
    let directory = std::path::absolute(identity_path.with_extension("maintenance"))?;
    let name = files::job_filename(&transaction.job_id)?;
    for parent in [
        directory.clone(),
        directory.join("confirmed"),
        directory.join("quarantine"),
    ] {
        if !parent.try_exists()? {
            continue;
        }
        let _guards = files::guard_directory(&parent, false)?;
        // Preparation commands have bounded profiles. Recovery manifests belong to a different template.
        if let Some(bytes) = files::read_regular(&parent.join(&name), 16 * 1024 * 1024)? {
            let record: Record = serde_json::from_slice(&bytes)?;
            return verify_transaction(&record, identity, transaction);
        }
    }
    Err("original_preparation_record_missing".into())
}

fn recover(directory: &Path, identity_path: &Path, test_mode: bool) -> Result<()> {
    fs::create_dir_all(directory)?;
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let Some(mut record) = load_pending(&path)? else {
            continue;
        };
        if record.acknowledged {
            archive_ack(&path, &mut record)?;
            continue;
        }
        if !record.result.terminal() {
            let mut recovered = result(&record.command, "interrupted", "restart_interrupted");
            if record.command.preparation.is_some() {
                let identity: Identity = serde_json::from_slice(&fs::read(identity_path)?)?;
                if record.command.device_id != identity.device_id
                    || record.device_binding != connection::binding(&identity)
                {
                    continue;
                }
                let transaction_path =
                    crate::preparation::journal_path(identity_path, &record.command.job_id)
                        .map_err(|_| "preparation_job_id_invalid")?;
                if !native_recovery_allowed(test_mode) {
                    return Err("preparation_recovery_requires_system_service".into());
                }
                match files::recover(&transaction_path, |transaction| {
                    verify_transaction(&record, &identity, transaction)
                }) {
                    Ok(Some(journal)) if journal.phase == "committed" => {
                        recovered = result(&record.command, "succeeded", &journal.completion);
                        recovered.steps = journal
                            .files
                            .iter()
                            .map(|file| wccs_protocol::preparation::Step {
                                phase: "verification".into(),
                                path: file.path.to_string_lossy().into(),
                                outcome: "succeeded".into(),
                                detail: "recovered_committed_content".into(),
                            })
                            .collect();
                    }
                    Ok(Some(_)) => {
                        recovered = result(&record.command, "interrupted", "rollback_complete")
                    }
                    Ok(None) => {}
                    Err(_) => recovered = result(&record.command, "failed", "rollback_failed"),
                }
            }
            record.result = recovered;
            record.acknowledged = false;
            save(&path, &record)?;
        }
    }
    Ok(())
}

#[derive(Default)]
pub(super) struct ReplayCursor {
    after: Option<String>,
}

impl ReplayCursor {
    pub(super) fn resend_next(
        &mut self,
        identity: &Path,
        attempted: Option<&Path>,
        server: &str,
        binding: &str,
        stop: &AtomicBool,
        send: impl FnOnce(&Record) -> Result<()>,
    ) -> Result<()> {
        let cursor = identity.with_extension("maintenance-replay.cursor");
        let after = self.after.get_or_insert_with(|| {
            crate::file_transaction::read_regular(&cursor, 2048)
                .ok()
                .flatten()
                .and_then(|bytes| String::from_utf8(bytes).ok())
                .unwrap_or_default()
        });
        // Pick the next name across both generations, wrapping at the end. Open only that record.
        let mut next: Option<((bool, String), PathBuf)> = None;
        for group in JOURNALS {
            for entry in fs::read_dir(identity.with_extension(group))? {
                if stop.load(Ordering::Relaxed) {
                    return Ok(());
                }
                let path = entry?.path();
                if path.extension().is_none_or(|ext| ext != "json")
                    || Some(path.as_path()) == attempted
                {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                let key = format!("{group}/{name}");
                let order = (key <= *after, key);
                if next.as_ref().is_none_or(|(old, _)| &order < old) {
                    next = Some((order, path));
                }
            }
        }
        let Some(((_, key), path)) = next else {
            return Ok(());
        };
        if stop.load(Ordering::Relaxed) {
            return Ok(());
        }
        if *after != key {
            if persist(&cursor, key.as_bytes()).is_err() {
                eprintln!("maintenance_cursor_failed");
            }
            *after = key;
        }
        if let Some(record) = load_pending(&path)?
            && record.server == server
            && record.device_binding == binding
        {
            resend_record(&path, record, send)?;
        }
        Ok(())
    }
}

pub(super) fn resend_record(
    path: &Path,
    mut record: Record,
    send: impl FnOnce(&Record) -> Result<()>,
) -> Result<()> {
    if record.acknowledged {
        return archive_ack(path, &mut record);
    }
    if !record.result.terminal() {
        record.result = result(&record.command, "failed", "execution_failed");
        save(path, &record)?;
    }
    match send(&record) {
        Ok(()) => archive_ack(path, &mut record),
        Err(error)
            if error
                .downcast_ref::<crate::http_response::HttpStatusError>()
                .is_some_and(|e| matches!(e.0.as_u16(), 400 | 403 | 404 | 409 | 422)) =>
        {
            fs::rename(path, history_path(path, "quarantine")?)?;
            eprintln!("maintenance_receipt_requires_review");
            Ok(())
        }
        Err(error) => Err(error),
    }
}
pub(super) fn previous_receipt(
    record_path: &Path,
    command: &Command,
    server: &str,
    binding: &str,
) -> Result<Option<Record>> {
    if record_path.try_exists()?
        && let Some(record) = load_pending(record_path)?
    {
        if &record.command != command
            || record.server != server
            || record.device_binding != binding
            || record.result.job_id != command.job_id
            || record.result.command_digest != super::command_digest(command)
        {
            return Err("maintenance_identifier_conflict".into());
        }
        // Durable tombstones remain after ACK, so redelivery never repeats a side effect.
        return Ok(Some(record));
    }
    let confirmed = history_path(record_path, "confirmed")?;
    let quarantined = history_path(record_path, "quarantine")?.try_exists()?;
    if confirmed.try_exists()? || quarantined {
        let mut receipt = result(command, "interrupted", "restart_interrupted");
        if !quarantined {
            let saved: Record = serde_json::from_slice(&fs::read(confirmed)?)?;
            if saved.server != server
                || saved.device_binding != binding
                || saved.result.command_digest != receipt.command_digest
            {
                return Err("maintenance_identifier_conflict".into());
            }
            if !matches!(command.template, Template::Recovery { .. })
                || saved.result.stage != "succeeded"
            {
                receipt = saved.result;
            }
        }
        // A restored server may request work already performed. For a damaged
        // journal or compacted manifest only interruption can be attested.
        return Ok(Some(Record {
            server: server.into(),
            device_binding: binding.into(),
            command: command.clone(),
            result: receipt,
            acknowledged: false,
            preparation_digest: None,
            inspection_root: None,
        }));
    }
    Ok(None)
}
#[cfg(test)]
mod tests {
    use super::super::sample_command;
    use super::*;
    use wccs_protocol::token;

    #[test]
    fn another_worker_cannot_recover_an_active_command() {
        let root = std::env::temp_dir().join(format!("wccs-maintenance-lock-{}", token()));
        fs::create_dir(&root).unwrap();
        let identity = root.join("device.json");
        let owner = open_worker(&identity, true).unwrap();
        let command = sample_command();
        let active = Record {
            server: "https://example.test".into(),
            device_binding: "binding".into(),
            result: result(&command, "executing", "display_observed"),
            command,
            acknowledged: false,
            preparation_digest: None,
            inspection_root: None,
        };
        let path = identity.with_extension("maintenance").join("job.json");
        save(&path, &active).unwrap();
        let original = fs::read(&path).unwrap();
        assert!(open_worker(&identity, true).is_err());
        assert_eq!(fs::read(&path).unwrap(), original);
        drop(owner);
        drop(open_worker(&identity, true).unwrap());
        assert_eq!(
            load_pending(&path).unwrap().unwrap().result.stage,
            "interrupted"
        );
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn retry_keeps_uncertain_receipts_and_quarantines_a_definitive_rejection() {
        use crate::http_response::SuccessResponse;
        use tokio_tungstenite::tungstenite::http;
        let root = std::env::temp_dir().join(format!("wccs-resend-{}", token()));
        let identity = root.join("device.json");
        let directory = identity.with_extension("maintenance");
        fs::create_dir_all(&directory).unwrap();
        fs::create_dir(identity.with_extension("maintenance-v2")).unwrap();
        let command = sample_command();
        let record = Record {
            server: "https://example.test".into(),
            device_binding: "binding".into(),
            result: result(&command, "executing", "display_observed"),
            command,
            acknowledged: false,
            preparation_digest: None,
            inspection_root: None,
        };
        let path = directory.join("job.json");
        save(&path, &record).unwrap();
        let original = fs::read(&path).unwrap();
        let mut cursor = ReplayCursor::default();
        let stop = AtomicBool::new(false);
        cursor
            .resend_next(
                &identity,
                None,
                &record.server,
                "other-binding",
                &stop,
                |_| panic!("foreign receipt"),
            )
            .unwrap();
        assert_eq!(fs::read(&path).unwrap(), original);
        for status in [307, 429, 503, 504, 409] {
            let sent = cursor.resend_next(
                &identity,
                None,
                &record.server,
                &record.device_binding,
                &stop,
                |_| {
                    let response = reqwest::blocking::Response::from(
                        http::Response::builder().status(status).body("").unwrap(),
                    );
                    response.require_success()?;
                    Ok(())
                },
            );
            assert_eq!(sent.is_ok(), status == 409);
            assert_eq!(path.exists(), status != 409);
        }
        assert!(directory.join("quarantine/job.json").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn root_binding_requires_a_confirmed_inspection_of_the_same_device_and_scope() {
        let base = std::env::temp_dir().join(format!("wccs-inspection-{}", token()));
        fs::create_dir(&base).unwrap();
        let path = base.join("job.json");
        let mut options: wccs_protocol::recovery::Options = serde_json::from_value(json!({
            "action":"inspect","contest_id":"contest","scope":"workspace","target":"C:\\Contest",
            "extensions":["cpp"],"skip_reason":"","previous_request":null,"confirm_session_end":false
        })).unwrap();
        let mut command = sample_command();
        command.template = Template::Recovery {
            options: options.clone(),
        };
        let mut saved = Record {
            server: "https://example.test".into(),
            device_binding: "binding".into(),
            result: result(&command, "succeeded", "recovery_inspected"),
            command: command.clone(),
            acknowledged: false,
            preparation_digest: None,
            inspection_root: Some("test-root".into()),
        };
        save(&path, &saved).unwrap();
        options.action = "archive".into();
        options.previous_request = Some(command.request_id.clone());
        command.job_id = "archive".into();
        command.template = Template::Recovery {
            options: options.clone(),
        };
        command.recovery = Some(serde_json::from_value(json!({
            "inspection_job":"job","archive_job":null,"manifest":{"target":options.target,
            "volume":{"guid":"simulation","serial":"simulation","label":"","system":false},"files":[],"directories":[]}
        })).unwrap());
        let mut next = Record {
            server: saved.server.clone(),
            device_binding: saved.device_binding.clone(),
            result: result(&command, "accepted", "persisted"),
            command,
            acknowledged: false,
            preparation_digest: None,
            inspection_root: None,
        };
        assert!(inspection_root(&path, &next, &options).is_none());
        archive_ack(&path, &mut saved).unwrap();
        assert_eq!(
            inspection_root(&path, &next, &options).as_deref(),
            Some("test-root")
        );
        let confirmed = base.join("confirmed/job.json");
        let mut legacy = json!(&saved);
        legacy.as_object_mut().unwrap().remove("inspection_root");
        fs::write(&confirmed, serde_json::to_vec(&legacy).unwrap()).unwrap();
        assert!(inspection_root(&path, &next, &options).is_none());
        save(&confirmed, &saved).unwrap();
        next.command.generation += 1;
        assert!(inspection_root(&path, &next, &options).is_none());
        next.command.generation -= 1;
        options.contest_id = "other".into();
        assert!(inspection_root(&path, &next, &options).is_none());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn restart_converts_running_journal_without_replaying_side_effects() {
        let directory = std::env::temp_dir().join(format!("wccs-maintenance-{}", token()));
        fs::create_dir(&directory).unwrap();
        let command = sample_command();
        let path = directory.join("job.json");
        let record = Record {
            server: "https://example.test".into(),
            device_binding: "binding".into(),
            result: result(&command, "executing", "display_observed"),
            command,
            acknowledged: false,
            preparation_digest: None,
            inspection_root: None,
        };
        save(&path, &record).unwrap();
        recover(&directory, &directory.join("device.json"), true).unwrap();
        let first = fs::read(&path).unwrap();
        let recovered: Record = serde_json::from_slice(&first).unwrap();
        assert_eq!(recovered.result.stage, "interrupted");
        assert!(!recovered.acknowledged);
        assert!(
            previous_receipt(
                &path,
                &recovered.command,
                "https://other.invalid",
                "binding"
            )
            .is_err()
        );
        assert!(
            previous_receipt(
                &path,
                &recovered.command,
                &recovered.server,
                "other-binding"
            )
            .is_err()
        );
        assert!(
            previous_receipt(&path, &recovered.command, &recovered.server, "binding")
                .unwrap()
                .is_some()
        );
        recover(&directory, &directory.join("device.json"), true).unwrap();
        assert_eq!(fs::read(&path).unwrap(), first);
        let confirmed = directory.join("confirmed");
        fs::create_dir(&confirmed).unwrap();
        for id in 0..4097 {
            fs::write(confirmed.join(format!("done-{id}.json")), b"historical").unwrap();
        }
        fs::write(directory.join("corrupt.json"), b"{").unwrap();
        let mut recovered: Record = serde_json::from_slice(&first).unwrap();
        recovered.acknowledged = true;
        save(&path, &recovered).unwrap();
        recover(&directory, &directory.join("device.json"), true).unwrap();
        assert!(directory.join("quarantine/corrupt.json").exists());
        assert!(confirmed.join("job.json").exists());
        assert!(!path.exists());
        assert_eq!(fs::read_dir(&confirmed).unwrap().count(), 4098);

        // 已确认任务再次下发时只返回旧回执。复用编号的其他命令必须拒绝。
        let receipt = previous_receipt(&path, &recovered.command, &recovered.server, "binding")
            .unwrap()
            .unwrap();
        assert_eq!(receipt.result, recovered.result);
        let mut conflicting = recovered.command.clone();
        conflicting.request_id = "another-request".into();
        assert!(previous_receipt(&path, &conflicting, &recovered.server, "binding").is_err());
        fs::remove_dir_all(directory).unwrap();
    }
}

#[cfg(test)]
#[path = "preparation_recovery_tests.rs"]
mod preparation_recovery_tests;
