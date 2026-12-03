//! Opt-in native adapter for an explicitly provisioned, recoverable Windows test machine.
use crate::{
    host::Result,
    login_broker::{Broker, Offer},
    login_windows as platform,
};
use serde::{Deserialize, Serialize};
use std::{
    fs,
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use wccs_protocol::{
    control::{Actual, CONTROL_VERSION, Command, IpcRequest},
    login::AccountState,
    token,
};
use wccs_session::ipc::{self, Child};
const DISABLED: u32 = 2;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ImageTemplate {
    schema_version: u32,
    config: Config,
    journal: Journal,
    tool_paths: Vec<String>,
}

fn validate_image_template(source: &ImageTemplate) -> Result<()> {
    if source.schema_version != 1
        || source.journal.schema != 1
        || source.journal.device != "image-template"
        || !source.journal.desktop_prepared
        || source.journal.phase != "teaching"
        || source.journal.original_flags.is_some()
        || source.journal.command.is_some()
        || source.journal.creating_account
        || source.journal.session_key.is_some()
        || !source.journal.machine_guid.is_empty()
        || !source.config.machine_name.is_empty()
        || !source.config.machine_guid.is_empty()
        || source.tool_paths.is_empty()
    {
        return Err("image_template_not_recovered".into());
    }
    Ok(())
}

fn image_identity_lock(identity: &Path) -> Result<fs::File> {
    if !ipc::is_system()? {
        return Err("image_template_requires_system".into());
    }
    use std::os::windows::fs::OpenOptionsExt;
    Ok(fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .share_mode(0)
        .open(identity.with_extension("lock"))?)
}

pub fn export_image(identity: &Path, output: &Path) -> Result<()> {
    let _lock = image_identity_lock(identity)?;
    let device: crate::identity::Identity = serde_json::from_slice(&fs::read(identity)?)?;
    let mut native = LocalAccounts::open(
        &identity.with_extension("login-native.json"),
        &device.device_id,
    )?;
    native.recover()?;
    native.reconcile_account_creation()?;
    native.check_recovery()?;
    native.check_tools(&native.journal.prepared_tool_paths)?;
    if !native.journal.desktop_prepared {
        return Err("mother_desktop_preparation_required".into());
    }
    let _guard = crate::file_transaction::guard_directory(output, true)?;
    for entry in fs::read_dir(output)? {
        let entry = entry?;
        if ![
            "template.json",
            "contest.dpapi",
            "recovery.dpapi",
            "template.durable.tmp",
            "contest.durable.tmp",
            "recovery.durable.tmp",
        ]
        .contains(&entry.file_name().to_string_lossy().as_ref())
        {
            return Err("image_template_unknown_material".into());
        }
    }
    for name in ["contest.dpapi", "recovery.dpapi"] {
        crate::local_state::persist(&output.join(name), &fs::read(native.directory.join(name))?)
            .map_err(|_| "image_secret_copy_failed")?;
    }
    native.config.machine_name.clear();
    native.config.machine_guid.clear();
    native.journal.device = "image-template".into();
    native.journal.machine_guid.clear();
    let tool_paths = native.journal.prepared_tool_paths.clone();
    native.journal.command = None;
    native.journal.sequence = 0;
    native.journal.revision = 0;
    native.journal.step = 0;
    native.journal.session_key = None;
    native.journal.detail = "image_prepared".into();
    persist(
        &output.join("template.json"),
        &ImageTemplate {
            schema_version: 1,
            config: native.config.clone(),
            journal: native.journal,
            tool_paths,
        },
    )
}

pub fn import_image(template: &Path, identity: &Path) -> Result<()> {
    let _lock = image_identity_lock(identity)?;
    let _guard = crate::file_transaction::guard_directory(template, false)?;
    let mut source: ImageTemplate =
        serde_json::from_slice(&fs::read(template.join("template.json"))?)?;
    validate_image_template(&source)?;
    let device: crate::identity::Identity = serde_json::from_slice(&fs::read(identity)?)?;
    if !device.image_enrollment {
        return Err("image_identity_required".into());
    }
    let account = platform::user(&source.config.account_name)?.ok_or("image_account_missing")?;
    let teaching = platform::user(&source.config.teaching_name)?.ok_or("image_teaching_missing")?;
    if source.journal.account_sid.as_deref() != Some(&account.sid)
        || account.comment != source.journal.owner
        || account.flags & DISABLED != 0
        || teaching.flags & DISABLED != 0
        || teaching.sid != source.journal.teaching_sid
    {
        return Err("image_account_ownership_mismatch".into());
    }
    let secret = platform::unprotect(&template.join("contest.dpapi"))?;
    let token = platform::authenticate(&source.config.account_name, &secret)?;
    if platform::administrator(token.0)? || platform::token_sid(token.0)? != account.sid {
        return Err("image_contest_account_invalid".into());
    }
    platform::check_access(token.0, &source.tool_paths, &source.config.work_directory)?;
    let recovery = platform::unprotect(&template.join("recovery.dpapi"))?;
    let recovery_token = platform::authenticate(&source.config.recovery_name, &recovery)?;
    if !platform::administrator(recovery_token.0)?
        || platform::token_sid(recovery_token.0)? != source.config.recovery_sid
    {
        return Err("image_recovery_account_invalid".into());
    }
    source.config.machine_name = wccs_inventory::host_name()?;
    source.config.machine_guid = platform::machine_guid()?;
    source.journal.machine_guid = source.config.machine_guid.clone();
    source.journal.device = device.device_id;
    let path = identity.with_extension("login-native.json");
    if path.exists() {
        let existing = config(&path)?;
        let journal: Journal = serde_json::from_slice(&fs::read(
            path.with_extension("state").join("journal.json"),
        )?)?;
        if serde_json::to_value(existing)? != serde_json::to_value(&source.config)?
            || journal.device != source.journal.device
            || journal.owner != source.journal.owner
        {
            return Err("image_existing_account_binding_conflict".into());
        }
        return Ok(());
    }
    let directory = path.with_extension("state");
    let _destination_guard = crate::file_transaction::guard_directory(&directory, true)?;
    platform::protect(&directory.join("contest.dpapi"), &secret)?;
    platform::protect(&directory.join("recovery.dpapi"), &recovery)?;
    persist(&directory.join("journal.json"), &source.journal)?;
    // Configuration is published last. The service cannot open an incomplete import.
    persist(&path, &source.config)
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    machine_guid: String,
    machine_name: String,
    account_name: String,
    teaching_name: String,
    recovery_name: String,
    recovery_sid: String,
    work_directory: PathBuf,
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Journal {
    schema: u32,
    device: String,
    machine_guid: String,
    owner: String,
    account_sid: Option<String>,
    creating_account: bool,
    teaching_sid: String,
    revision: u64,
    sequence: i64,
    command: Option<Command>,
    phase: String,
    detail: String,
    step: u8,
    original_flags: Option<u32>,
    session_key: Option<String>,
    #[serde(default)]
    desktop_prepared: bool,
    #[serde(default)]
    prepared_tool_paths: Vec<String>,
}
pub(crate) struct LocalAccounts {
    config: Config,
    directory: PathBuf,
    journal: Journal,
    _lock: fs::File,
    recovery_ready: bool,
    tools_ready: bool,
}

struct Channels {
    login: Broker,
    power: crate::power::Broker,
}

impl Channels {
    fn is_running(&self) -> bool {
        self.login.is_running() && self.power.is_running()
    }

    fn revoke(&self) -> Result<()> {
        self.login.revoke();
        self.power.set_account(None)
    }

    fn start() -> Result<Self> {
        Ok(Self {
            login: Broker::start()?,
            power: crate::power::Broker::start()?,
        })
    }
}

enum ChannelState<T> {
    Waiting(Instant),
    Ready(T),
}

impl<T> ChannelState<T> {
    fn retry(&mut self, now: Instant, start: impl FnOnce() -> Result<T>) {
        if matches!(self, Self::Waiting(next) if now >= *next) {
            *self = match start() {
                Ok(channels) => Self::Ready(channels),
                Err(_) => Self::Waiting(now + Duration::from_secs(5)),
            };
        }
    }

    fn ready(&self) -> Option<&T> {
        match self {
            Self::Ready(channels) => Some(channels),
            Self::Waiting(_) => None,
        }
    }
}

pub struct Native {
    local: LocalAccounts,
    channels: ChannelState<Channels>,
    recovery_pending: bool,
    probe: Option<Child>,
    probe_requested: bool,
    executable: PathBuf,
    stage_started: u64,
}
fn persist(path: &Path, value: &impl Serialize) -> Result<()> {
    crate::local_state::persist(path, &serde_json::to_vec_pretty(value)?)
        .map_err(|_| "native_journal_failed".into())
}
fn config(path: &Path) -> Result<Config> {
    if !ipc::is_system()? {
        return Err("native_login_requires_system".into());
    }
    let config: Config = serde_json::from_slice(&fs::read(path)?)?;
    if platform::machine_guid()? != config.machine_guid
        || std::env::var("COMPUTERNAME")?.to_lowercase() != config.machine_name.to_lowercase()
    {
        return Err("native_login_wrong_machine".into());
    }
    if config.account_name.len() > 32
        || !config.account_name.starts_with("Wccs")
        || config
            .account_name
            .eq_ignore_ascii_case(&config.teaching_name)
        || config
            .account_name
            .eq_ignore_ascii_case(&config.recovery_name)
        || config
            .teaching_name
            .eq_ignore_ascii_case(&config.recovery_name)
    {
        return Err("native_account_configuration_invalid".into());
    }
    Ok(config)
}

/// Reuse the provisioned account identity and DPAPI secret without changing login state.
pub fn recovery_target(identity: &Path, device: &str, teaching: bool) -> Result<PathBuf> {
    let path = identity.with_extension("login-native.json");
    let config = config(&path)?;
    let directory = path.with_extension("state");
    let journal: Journal = serde_json::from_slice(&fs::read(directory.join("journal.json"))?)?;
    if journal.device != device
        || journal.machine_guid != config.machine_guid
        || journal.creating_account
        || !["controlled", "teaching"].contains(&journal.phase.as_str())
    {
        return Err("recovery_identity_changed".into());
    }
    if teaching
        && (journal.phase != "teaching"
            || journal.original_flags.is_some()
            || crate::contest_policy::state(&directory.join("contest-policy.json")).state
                != "ready"
            || identity.with_extension("waiting-policy.json").exists())
    {
        return Err("restore_teaching_required".into());
    }
    Ok(config.work_directory)
}

#[derive(Clone, Copy)]
enum AccountUse {
    Maintenance,
    DesktopRollback,
}

impl AccountUse {
    fn permits(self, journal: &Journal, config: &Config, device: &str) -> bool {
        journal.schema == 1
            && journal.device == device
            && journal.machine_guid == config.machine_guid
            && !journal.creating_account
            && match self {
                Self::Maintenance => journal.phase == "controlled",
                Self::DesktopRollback => {
                    journal.phase == "teaching"
                        && journal.original_flags.is_none()
                        && journal.session_key.is_none()
                }
            }
    }
}

pub fn maintenance_account(identity: &Path, device: &str) -> Result<(PathBuf, platform::Handle)> {
    provisioned_account(identity, device, AccountUse::Maintenance)
}

pub(super) fn desktop_rollback_account(identity: &Path, device: &str) -> Result<platform::Handle> {
    Ok(provisioned_account(identity, device, AccountUse::DesktopRollback)?.1)
}

fn provisioned_account(
    identity: &Path,
    device: &str,
    purpose: AccountUse,
) -> Result<(PathBuf, platform::Handle)> {
    let path = identity.with_extension("login-native.json");
    let config = config(&path)?;
    let state = path.with_extension("state");
    let journal: Journal = serde_json::from_slice(&fs::read(state.join("journal.json"))?)?;
    if !purpose.permits(&journal, &config, device) {
        return Err("maintenance_identity_changed".into());
    }
    let user = platform::user(&config.account_name)?.ok_or("contest_account_missing")?;
    if user.comment != journal.owner
        || journal.account_sid.as_deref() != Some(&user.sid)
        || user.flags & DISABLED != 0
    {
        return Err("contest_account_ownership".into());
    }
    let secret = platform::unprotect(&state.join("contest.dpapi"))?;
    let token = platform::authenticate(&config.account_name, &secret)?;
    if platform::token_sid(token.0)? != user.sid || platform::administrator(token.0)? {
        return Err("ordinary_account_required".into());
    }
    Ok((config.work_directory, token))
}
pub fn maintenance_active(identity: &Path, device: &str, session: &str, sid: &str) -> bool {
    let state = identity
        .with_extension("login-native.json")
        .with_extension("state");
    fs::read(state.join("journal.json"))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Journal>(&bytes).ok())
        .is_some_and(|journal| {
            journal.device == device
                && journal.phase == "controlled"
                && !journal.creating_account
                && journal.account_sid.as_deref() == Some(sid)
                && journal.session_key.as_deref() == Some(session)
        })
}
/// Provisioning consumes a local UTF-16 recovery password file. Passwords never enter argv or JSON responses.
pub fn provision(path: &Path, secret_path: &Path) -> Result<()> {
    let config = config(path)?;
    let directory = path.with_extension("state");
    fs::create_dir_all(&directory)?;
    let mut bytes = fs::read(secret_path)?;
    let secret = platform::Secret(
        bytes
            .as_chunks::<2>()
            .0
            .iter()
            .map(|p| u16::from_le_bytes([p[0], p[1]]))
            .collect(),
    );
    for b in &mut bytes {
        // SAFETY: unique mutable allocation, wipe before releasing source material.
        unsafe {
            std::ptr::write_volatile(b, 0);
        }
    }
    if !bytes.len().is_multiple_of(2) || secret.0.last() != Some(&0) || secret.0.len() > 128 {
        return Err("recovery_secret_format".into());
    }
    let token = platform::authenticate(&config.recovery_name, &secret)?;
    if platform::token_sid(token.0)? != config.recovery_sid || !platform::administrator(token.0)? {
        return Err("recovery_identity_invalid".into());
    }
    platform::protect(&directory.join("recovery.dpapi"), &secret)?;
    Ok(())
}
impl LocalAccounts {
    pub(crate) fn open(path: &Path, device: &str) -> Result<Self> {
        let config = config(path)?;
        let directory = path.with_extension("state");
        fs::create_dir_all(&directory)?;
        use std::os::windows::fs::OpenOptionsExt;
        let lock = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(0)
            .open(directory.join("recovery.lock"))?;
        let journal_path = directory.join("journal.json");
        if !journal_path.exists() {
            if platform::user(&config.account_name)?.is_some() {
                return Err("native_account_ownership_missing".into());
            }
            let teaching =
                platform::user(&config.teaching_name)?.ok_or("teaching_account_missing")?;
            let journal = Journal {
                schema: 1,
                device: device.into(),
                machine_guid: config.machine_guid.clone(),
                owner: format!("WCCS:{}", token()),
                account_sid: None,
                creating_account: false,
                teaching_sid: teaching.sid,
                revision: 0,
                sequence: 0,
                command: None,
                phase: "teaching".into(),
                detail: "standby".into(),
                step: 0,
                original_flags: None,
                session_key: None,
                desktop_prepared: false,
                prepared_tool_paths: Vec::new(),
            };
            persist(&journal_path, &journal)?;
        }
        let journal: Journal = serde_json::from_slice(&fs::read(journal_path)?)?;
        if journal.schema != 1
            || journal.machine_guid != config.machine_guid
            || journal.device != device
        {
            return Err("native_record_mismatch".into());
        }
        Ok(Self {
            config,
            directory,
            journal,
            _lock: lock,
            recovery_ready: false,
            tools_ready: false,
        })
    }
    fn refresh_readiness(&mut self) -> Result<()> {
        self.reconcile_account_creation()?;
        self.recovery_ready = self.check_recovery().is_ok();
        let paths = self
            .journal
            .command
            .as_ref()
            .and_then(|c| c.login.as_ref())
            .map_or(self.journal.prepared_tool_paths.as_slice(), |plan| {
                plan.tool_paths.as_slice()
            });
        self.tools_ready = self.check_tools(paths).is_ok();
        Ok(())
    }

    pub(crate) fn recover_offline(&mut self) -> Result<AccountState> {
        self.recover()?;
        self.refresh_readiness()?;
        Ok(self.state())
    }
    fn persist(&mut self) -> Result<()> {
        self.journal.revision += 1;
        persist(&self.directory.join("journal.json"), &self.journal)
    }
    fn check_recovery(&self) -> Result<()> {
        let secret = platform::unprotect(&self.directory.join("recovery.dpapi"))?;
        let token = platform::authenticate(&self.config.recovery_name, &secret)?;
        if platform::token_sid(token.0)? != self.config.recovery_sid
            || !platform::administrator(token.0)?
        {
            return Err("recovery_identity_invalid".into());
        }
        Ok(())
    }
    fn reconcile_account_creation(&mut self) -> Result<()> {
        if self.journal.account_sid.is_some() || !self.journal.creating_account {
            return Ok(());
        }
        let Some(user) = platform::user(&self.config.account_name)? else {
            return Ok(());
        };
        let secret = platform::unprotect(&self.directory.join("contest.dpapi"))?;
        let token = platform::authenticate(&self.config.account_name, &secret)?;
        if user.comment != self.journal.owner || platform::token_sid(token.0)? != user.sid {
            return Err("account_creation_conflict".into());
        }
        self.journal.account_sid = Some(user.sid);
        self.journal.creating_account = false;
        self.persist()
    }
    fn check_tools(&self, paths: &[String]) -> Result<()> {
        let user = platform::user(&self.config.account_name)?.ok_or("contest_account_missing")?;
        if user.comment != self.journal.owner
            || self.journal.account_sid.as_deref() != Some(&user.sid)
            || user.flags & DISABLED != 0
        {
            return Err("account_ownership_conflict".into());
        }
        let password = platform::unprotect(&self.directory.join("contest.dpapi"))?;
        let token = platform::authenticate(&self.config.account_name, &password)?;
        if platform::token_sid(token.0)? != user.sid {
            return Err("account_sid_changed".into());
        }
        platform::check_access(token.0, paths, &self.config.work_directory)
    }
    pub fn state(&self) -> AccountState {
        let teaching = platform::user(&self.config.teaching_name).ok().flatten();
        let target = platform::user(&self.config.account_name).ok().flatten();
        let account = match &target {
            None if self.journal.account_sid.is_none() => "absent",
            Some(u)
                if u.comment == self.journal.owner
                    && self.journal.account_sid.as_deref() == Some(&u.sid)
                    && u.flags & DISABLED == 0 =>
            {
                "owned"
            }
            _ => "conflict",
        };
        let session = platform::console(
            self.journal.account_sid.as_deref(),
            &self.journal.teaching_sid,
        )
        .ok();
        let session_key = ipc::discover(false).ok().map(|s| s.key);
        AccountState {
            policy: Some(crate::contest_policy::state(
                &self.directory.join("contest-policy.json"),
            )),
            adapter: "windows_test".into(),
            revision: self.journal.revision,
            phase: self.journal.phase.clone(),
            account: account.into(),
            target_sid: target.map(|u| u.sid),
            session: session
                .as_ref()
                .map_or("unknown".into(), |s| s.kind.clone()),
            observed_sid: session.and_then(|s| s.sid),
            desktop_confirmed: self.journal.phase == "controlled"
                && self.journal.session_key.is_some()
                && self.journal.session_key == session_key,
            recovery_ready: self.recovery_ready,
            tools_ready: self.tools_ready,
            teaching_enabled: teaching
                .is_some_and(|u| u.sid == self.journal.teaching_sid && u.flags & DISABLED == 0),
            detail: self.journal.detail.clone(),
        }
    }
    fn recover(&mut self) -> Result<()> {
        let policy = crate::contest_policy::recover(&self.directory.join("contest-policy.json"));
        self.restore(policy, restore_teaching_flags)
    }

    fn save_recovery(&mut self, change: impl FnOnce(&mut Journal)) -> Result<()> {
        let mut next = self.journal.clone();
        change(&mut next);
        next.revision += 1;
        persist(&self.directory.join("journal.json"), &next)?;
        self.journal = next;
        Ok(())
    }

    fn restore(
        &mut self,
        policy: Result<()>,
        flags: impl FnOnce(&Config, &Journal) -> Result<()>,
    ) -> Result<()> {
        if self.journal.phase == "teaching"
            && self.journal.original_flags.is_none()
            && self.journal.session_key.is_none()
        {
            return policy;
        }
        // The original flags and SID were journaled before applying the restriction.
        // A failed progress write must not prevent an attempt to restore that known original.
        let _ = self.save_recovery(|journal| journal.phase = "recovering".into());
        let restored = flags(&self.config, &self.journal).and(policy);
        if let Err(error) = restored {
            self.save_recovery(|journal| {
                journal.phase = "recovery_failed".into();
                journal.detail = "recovery_conflict".into();
            })?;
            return Err(error);
        }
        // Only a successful final write publishes teaching state, even on an in-process retry.
        self.save_recovery(|journal| {
            journal.original_flags = None;
            journal.phase = "teaching".into();
            journal.detail = "restored".into();
            journal.session_key = None;
        })
    }
}

fn restore_teaching_flags(config: &Config, journal: &Journal) -> Result<()> {
    if platform::machine_guid()? != journal.machine_guid {
        return Err("native_restore_machine_changed".into());
    }
    if let Some(original) = journal.original_flags {
        let current = platform::user(&config.teaching_name)?.ok_or("teaching_account_missing")?;
        if current.sid != journal.teaching_sid {
            return Err("teaching_sid_changed".into());
        }
        if current.flags != original {
            platform::set_flags(
                &config.teaching_name,
                &current.sid,
                original | DISABLED,
                original,
            )?;
            let confirmed =
                platform::user(&config.teaching_name)?.ok_or("teaching_account_missing")?;
            if confirmed.sid != journal.teaching_sid || confirmed.flags != original {
                return Err("teaching_restore_unconfirmed".into());
            }
        }
    }
    Ok(())
}

impl Native {
    pub fn open(path: &Path, device: &str, executable: PathBuf) -> Result<Self> {
        Self::start(
            LocalAccounts::open(path, device)?,
            executable,
            Channels::start,
        )
    }

    fn start(
        mut local: LocalAccounts,
        executable: PathBuf,
        start: impl FnOnce() -> Result<Channels>,
    ) -> Result<Self> {
        let recovery_pending = local.recover().is_err();
        local.refresh_readiness()?;
        let now = Instant::now();
        let mut native = Self {
            local,
            channels: ChannelState::Waiting(now),
            recovery_pending,
            probe: None,
            probe_requested: false,
            executable,
            stage_started: 0,
        };
        native.retry_channels(now, start);
        Ok(native)
    }

    fn retry_channels(&mut self, now: Instant, start: impl FnOnce() -> Result<Channels>) {
        if self.recovery_pending || self.local.journal.phase != "teaching" {
            return;
        }
        self.channels.retry(now, || {
            let channels = start()?;
            channels
                .power
                .set_account(self.local.journal.account_sid.as_deref())?;
            Ok(channels)
        });
    }

    fn live_channels(&self) -> Option<&Channels> {
        self.channels
            .ready()
            .filter(|channels| channels.is_running())
    }

    pub fn poll_channel_loss(&mut self) -> bool {
        self.retry_channels(Instant::now(), Channels::start);
        if let Some(channels) = self
            .channels
            .ready()
            .filter(|channels| !channels.is_running())
        {
            // A poisoned power lock already denies requests. Recovery must still release the session.
            let _ = channels.revoke();
            return true;
        }
        false
    }

    pub fn state(&self) -> AccountState {
        let mut state = self.local.state();
        if self.recovery_pending {
            state.phase = "recovery_failed".into();
            state.detail = "recovery_conflict".into();
            state.desktop_confirmed = false;
        } else if self.live_channels().is_none() {
            state.detail = "native_adapter_unavailable".into();
            state.desktop_confirmed = false;
            // Older servers use this field to fence login preparation.
            state.recovery_ready = false;
        }
        state
    }
    pub fn accept(&mut self, command: &Command) -> Result<()> {
        if command.action != "restore_teaching"
            && (self.live_channels().is_none() || self.recovery_pending)
        {
            return Err("native_login_unavailable".into());
        }
        if self.local.journal.command.as_ref() == Some(command) {
            return Ok(());
        }
        let plan = command.login.as_ref().ok_or("native_login_plan_missing")?;
        if plan.restrictions.as_ref().is_some_and(|r| r.enabled())
            && self.state().session == "contest"
            && !plan.confirm_session_end
        {
            return Err("contest_policy_session_confirmation_required".into());
        }
        if !crate::login::sequence_is_new(
            self.local.journal.command.as_ref(),
            self.local.journal.sequence,
            command,
        ) || self.state() != plan.snapshot
            || self
                .state()
                .skip_reason(&command.action, plan.confirm_session_end)
                .is_some()
        {
            return Err("native_login_preview_changed".into());
        }
        if let Some(channels) = self.live_channels() {
            channels.power.set_account(None)?;
        }
        self.local.journal.sequence = command.sequence;
        self.local.journal.command = Some(command.clone());
        self.local.journal.phase = if command.action == "restore_teaching" {
            "recovering"
        } else {
            "preparing"
        }
        .into();
        self.local.journal.detail = "prepared".into();
        self.local.journal.step = 0;
        self.stage_started = crate::service::monotonic_ms();
        self.local.persist()
    }
    pub fn advance(&mut self, command: &Command, clock: u64) -> Result<bool> {
        if self.local.journal.command.as_ref() != Some(command) {
            return Err("native_login_operation_mismatch".into());
        }
        if command.action == "restore_teaching" {
            self.recover()?;
            return Ok(true);
        }
        let channels = self
            .channels
            .ready()
            .filter(|channels| channels.is_running())
            .ok_or("native_login_unavailable")?;
        if !["preparing", "login_pending"].contains(&self.local.journal.phase.as_str()) {
            return Err("native_login_authority_revoked".into());
        }
        if clock.saturating_sub(self.stage_started) > 120_000 {
            return Err("native_login_timeout".into());
        }
        match self.local.journal.step {
            0 => {
                self.local.check_recovery()?;
                self.local.recovery_ready = true;
                self.local.reconcile_account_creation()?;
                let existing = platform::user(&self.local.config.account_name)?;
                if existing.is_none() {
                    if self.local.journal.account_sid.is_some() {
                        return Err("owned_account_missing".into());
                    }
                    self.local.journal.creating_account = true;
                    self.local.persist()?;
                    // Credential and ownership intent are durable before NetUserAdd.
                    let secret_path = self.local.directory.join("contest.dpapi");
                    if !secret_path.exists() {
                        let mut bytes = format!("Aa1!{}", token()).into_bytes();
                        let secret = platform::Secret(
                            bytes.iter().map(|b| u16::from(*b)).chain([0]).collect(),
                        );
                        for byte in &mut bytes {
                            // SAFETY: unique allocation holding only the generated password.
                            unsafe {
                                std::ptr::write_volatile(byte, 0);
                            }
                        }
                        platform::protect(&secret_path, &secret)?;
                    }
                    let secret = platform::unprotect(&secret_path)?;
                    let user = platform::create_user(
                        &self.local.config.account_name,
                        &self.local.journal.owner,
                        &secret,
                    )?;
                    self.local.journal.account_sid = Some(user.sid);
                    self.local.journal.creating_account = false;
                    self.local.persist()?;
                }
                platform::ensure_users_member(
                    self.local
                        .journal
                        .account_sid
                        .as_deref()
                        .ok_or("contest_sid_missing")?,
                )?;
                self.local.check_tools(
                    &command
                        .login
                        .as_ref()
                        .ok_or("tool_snapshot_missing")?
                        .tool_paths,
                )?;
                self.local.tools_ready = true;
            }
            1 => {
                let session = platform::console(
                    self.local.journal.account_sid.as_deref(),
                    &self.local.journal.teaching_sid,
                )?;
                if (session.kind == "teaching"
                    || (session.kind == "contest"
                        && command
                            .login
                            .as_ref()
                            .and_then(|p| p.restrictions.as_ref())
                            .is_some_and(|r| r.enabled())))
                    && command
                        .login
                        .as_ref()
                        .is_some_and(|p| p.confirm_session_end)
                {
                    self.local.persist()?;
                    platform::logoff(session.id.ok_or("teaching_session_missing")?)?;
                    return Ok(false);
                }
                if !["none", "contest"].contains(&session.kind.as_str()) {
                    return Err("native_session_changed".into());
                }
            }
            2 => {
                channels.power.set_account(None)?;
                if let Some(restrictions) =
                    command.login.as_ref().and_then(|p| p.restrictions.as_ref())
                {
                    crate::contest_policy::apply(
                        &self.local.directory.join("contest-policy.json"),
                        restrictions,
                    )?;
                }
                let session = platform::console(
                    self.local.journal.account_sid.as_deref(),
                    &self.local.journal.teaching_sid,
                )?;
                if !["none", "contest"].contains(&session.kind.as_str()) {
                    return Err("native_session_changed".into());
                }
                let account = platform::user(&self.local.config.teaching_name)?
                    .ok_or("teaching_account_missing")?;
                if account.sid != self.local.journal.teaching_sid {
                    return Err("teaching_account_changed".into());
                }
                self.local.journal.original_flags = Some(account.flags);
                self.local.persist()?;
                platform::set_flags(
                    &self.local.config.teaching_name,
                    &account.sid,
                    account.flags,
                    account.flags | DISABLED,
                )?;
            }
            3 => {
                let current = platform::console(
                    self.local.journal.account_sid.as_deref(),
                    &self.local.journal.teaching_sid,
                )?;
                if !["none", "contest"].contains(&current.kind.as_str()) {
                    return Err("native_session_changed".into());
                }
                let session = ipc::discover(false).ok();
                if session
                    .as_ref()
                    .is_some_and(|s| Some(s.sid()) == self.local.journal.account_sid.as_deref())
                {
                    self.local.journal.step = 4;
                } else {
                    channels.login.issue(Offer {
                        device: command.device_id.clone(),
                        instance: command.instance_id.clone(),
                        operation: command.command_id.clone(),
                        username: self.local.config.account_name.clone(),
                        sid: self
                            .local
                            .journal
                            .account_sid
                            .clone()
                            .ok_or("contest_sid_missing")?,
                        password: platform::unprotect(&self.local.directory.join("contest.dpapi"))?,
                        deadline: clock + 5_000,
                    })?;
                }
                self.local.journal.phase = "login_pending".into();
                self.local.journal.detail = "login_submitted".into();
            }
            4 => {
                if !channels.login.consumed(&command.command_id) {
                    if clock.saturating_sub(self.stage_started) > 20_000 {
                        return Err("native_login_not_consumed".into());
                    }
                    return Ok(false);
                }
            }
            _ => {
                let current = platform::console(
                    self.local.journal.account_sid.as_deref(),
                    &self.local.journal.teaching_sid,
                )?;
                if ["multiple", "rdp", "teaching", "unknown"].contains(&current.kind.as_str()) {
                    return Err("native_session_changed".into());
                }
                let Ok(session) = ipc::discover(false) else {
                    return Ok(false);
                };
                if Some(session.sid()) != self.local.journal.account_sid.as_deref() {
                    return Err("native_login_sid_mismatch".into());
                }
                if self.probe.is_none() {
                    self.probe = Some(Child::start(&self.executable, &session, false)?);
                    self.probe_requested = false;
                }
                let probe = self.probe.as_mut().unwrap();
                if !probe.ready()? {
                    return Ok(false);
                }
                if let Some(actual) = probe.pipe.receive::<Actual>()? {
                    if actual.state != "desktop"
                        || actual.command_id.as_deref() != Some(&command.command_id)
                        || actual.session_key.as_deref() != Some(&session.key)
                    {
                        return Err("native_desktop_evidence_invalid".into());
                    }
                    crate::contest_policy::verify(
                        &self.local.directory.join("contest-policy.json"),
                    )?;
                    self.local.journal.session_key = Some(session.key);
                    self.local.journal.phase = "controlled".into();
                    self.local.journal.detail = "desktop_observed".into();
                    self.local.journal.desktop_prepared = true;
                    self.local.journal.prepared_tool_paths = command
                        .login
                        .as_ref()
                        .ok_or("tool_snapshot_missing")?
                        .tool_paths
                        .clone();
                    self.probe = None;
                    self.local.persist()?;
                    return Ok(true);
                }
                let mut probe_command = command.clone();
                if self.probe_requested {
                    return Ok(false);
                }
                probe_command.action = "probe_desktop".into();
                probe_command.session_key = session.key;
                probe_command.login.as_mut().unwrap().snapshot.target_sid =
                    self.local.journal.account_sid.clone();
                probe.pipe.send(&IpcRequest {
                    presentation: None,
                    protocol_version: CONTROL_VERSION,
                    command: probe_command,
                    lease_seconds: 5,
                })?;
                self.probe_requested = true;
                return Ok(false);
            }
        }
        self.local.journal.step += 1;
        self.local.persist()?;
        Ok(false)
    }
    pub fn recover(&mut self) -> Result<()> {
        self.probe = None;
        let channels = self.channels.ready();
        let revoked = channels.map_or(Ok(()), Channels::revoke);
        let restored = self.local.recover();
        self.recovery_pending = restored.is_err();
        if channels.is_some_and(|channels| !channels.is_running()) {
            // Drop both brokers and their authorizations before another pair can be started.
            self.channels = ChannelState::Waiting(Instant::now() + Duration::from_secs(5));
            return restored;
        }
        restored?;
        revoked?;
        if let Some(channels) = channels {
            channels
                .power
                .set_account(self.local.journal.account_sid.as_deref())?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn fixture() -> serde_json::Value {
        json!({"schema_version":1,"config":{"machine_guid":"","machine_name":"",
            "account_name":"WccsContest","teaching_name":"Administrator","recovery_name":"WccsRecovery",
            "recovery_sid":"S-1-5-21-1-2-3-1001","work_directory":"C:/WCCS-Work"},
            "journal":{"schema":1,"device":"image-template","machine_guid":"","owner":"WCCS:synthetic",
            "account_sid":"S-1-5-21-1-2-3-1002","creating_account":false,"teaching_sid":"S-1-5-21-1-2-3-500",
            "revision":0,"sequence":0,"command":null,"phase":"teaching","detail":"image_prepared",
            "step":0,"original_flags":null,"session_key":null,"desktop_prepared":true},
            "tool_paths":["C:/Tools/compiler.exe"]})
    }

    // The fixture owns a temporary journal. No real account, policy, or pipe is modified.
    fn local_fixture() -> Result<LocalAccounts> {
        let mut template: ImageTemplate = serde_json::from_value(fixture())?;
        template.config.account_name = "WccsRecoveryFixture".into();
        template.journal.machine_guid = platform::machine_guid()?;
        template.config.machine_guid = template.journal.machine_guid.clone();
        template.journal.phase = "controlled".into();
        template.journal.session_key = Some("old-session".into());
        let directory = std::env::temp_dir().join(format!("wccs-local-restore-{}", token()));
        fs::create_dir(&directory)?;
        persist(&directory.join("journal.json"), &template.journal)?;
        let lock = fs::File::create(directory.join("recovery.lock"))?;
        Ok(LocalAccounts {
            config: template.config,
            journal: template.journal,
            directory,
            _lock: lock,
            recovery_ready: false,
            tools_ready: false,
        })
    }

    #[test]
    fn failed_channel_start_finds_teaching_already_restored_on_disk() -> Result<()> {
        for failure in ["login_pipe_unavailable", "power_pipe_unavailable"] {
            let local = local_fixture()?;
            let root = local.directory.clone();
            let result = Native::start(local, root.join("unused-session.exe"), || {
                let saved: Journal = serde_json::from_slice(&fs::read(root.join("journal.json"))?)?;
                assert_eq!(saved.phase, "teaching");
                assert!(saved.session_key.is_none());
                Err(failure.into())
            });
            let mut native = result?;
            let state = native.state();
            assert!(state.valid());
            assert_eq!(state.phase, "teaching");
            assert_eq!(state.detail, "native_adapter_unavailable");
            assert_eq!(
                state.skip_reason("prepare_login", false),
                Some("login_unavailable")
            );
            assert_eq!(state.skip_reason("restore_teaching", false), None);
            native.recover()?;
            assert!(native.local.journal.command.is_none());
            drop(native);
            fs::remove_dir_all(&root)?;
        }
        Ok(())
    }

    #[test]
    fn unavailable_channels_reject_old_preparation_and_execute_new_teaching_recovery() -> Result<()>
    {
        let local = local_fixture()?;
        let root = local.directory.clone();
        let mut native = Native::start(local, root.join("unused-session.exe"), || {
            Err("login_pipe_unavailable".into())
        })?;
        let mut command: Command = serde_json::from_value(json!({
            "protocol_version":1,"command_id":"previous","request_id":"request","sequence":1,"device_id":"synthetic",
            "generation":1,"device_version":1,"instance_id":"boot","session_key":"session","action":"prepare_login","expires_at":900,
            "identity":{"contest_id":"contest","contest_name":"Synthetic","contest_version":1,"participant_id":"person","name":"N","school":"S","seat_id":"seat","seat_label":"1","room_id":"r","room_version":1},
            "login":{"connection_id":"connection","snapshot":native.state(),"confirm_session_end":false}
        }))?;
        native.local.journal.command = Some(command.clone());
        native.local.journal.sequence = 1;
        native.local.persist()?;
        assert_eq!(
            native.accept(&command).unwrap_err().to_string(),
            "native_login_unavailable"
        );
        assert!(native.advance(&command, 0).is_err());
        command.action = "restore_teaching".into();
        command.sequence = 2;
        command.command_id = "restore".into();
        command.login.as_mut().unwrap().snapshot = native.state();
        native.accept(&command)?;
        assert!(native.advance(&command, 0)?);
        assert_eq!(native.state().phase, "teaching");
        assert!(native.channels.ready().is_none());
        drop(native);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn either_worker_exiting_retires_the_pair_until_teaching_recovery() -> Result<()> {
        use std::sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        };
        use std::thread;

        fn worker() -> (Arc<AtomicBool>, Arc<AtomicBool>, thread::JoinHandle<()>) {
            let stop = Arc::new(AtomicBool::new(false));
            let exit = Arc::new(AtomicBool::new(false));
            let (stopping, exiting) = (stop.clone(), exit.clone());
            let thread = thread::spawn(move || {
                while !stopping.load(Ordering::Acquire) && !exiting.load(Ordering::Acquire) {
                    thread::sleep(Duration::from_millis(1));
                }
            });
            (stop, exit, thread)
        }

        for lose_login in [true, false] {
            let local = local_fixture()?;
            let root = local.directory.clone();
            let (login_stop, login_exit, login_thread) = worker();
            let (power_stop, power_exit, power_thread) = worker();
            let channels = Channels {
                login: Broker::with_test_worker(login_stop.clone(), login_thread),
                power: crate::power::Broker::with_test_worker(power_stop.clone(), power_thread),
            };
            let mut native =
                Native::start(local, root.join("unused-session.exe"), || Ok(channels))?;
            assert!(!native.poll_channel_loss());
            let channels = native.live_channels().unwrap();
            channels.login.issue(Offer {
                device: "synthetic".into(),
                instance: "test-instance".into(),
                operation: "test-login".into(),
                username: "fixture".into(),
                sid: "synthetic-sid".into(),
                password: platform::Secret(vec![0]),
                deadline: u64::MAX,
            })?;
            assert!(channels.login.has_offer() && channels.power.has_allowed_account());
            native.local.journal.phase = "controlled".into();
            native.local.journal.session_key = Some("retired-session".into());
            native.local.persist()?;
            if lose_login { login_exit } else { power_exit }.store(true, Ordering::Release);
            let deadline = Instant::now() + Duration::from_secs(5);
            while !native.poll_channel_loss() {
                assert!(Instant::now() < deadline);
                thread::yield_now();
            }
            let channels = native.channels.ready().unwrap();
            assert!(!channels.login.has_offer() && !channels.power.has_allowed_account());
            let state = native.state();
            assert_eq!(state.detail, "native_adapter_unavailable");
            assert!(!state.desktop_confirmed && !state.recovery_ready);
            native.recover()?;
            assert!(login_stop.load(Ordering::Acquire) && power_stop.load(Ordering::Acquire));
            assert!(native.channels.ready().is_none());
            let saved: Journal = serde_json::from_slice(&fs::read(root.join("journal.json"))?)?;
            assert_eq!(saved.phase, "teaching");
            assert!(saved.session_key.is_none());
            assert!(!native.poll_channel_loss());
            drop(native);
            fs::remove_dir_all(root)?;
        }
        Ok(())
    }

    #[test]
    fn channel_retry_uses_monotonic_backoff_and_keeps_a_ready_pair() {
        let now = Instant::now();
        let mut slot = ChannelState::Waiting(now);
        let mut attempts = 0;
        for offset in [0, 1, 4, 5, 7, 10, 11, 30] {
            slot.retry(now + Duration::from_secs(offset), || {
                attempts += 1;
                if attempts < 3 {
                    Err("test_pipe_busy".into())
                } else {
                    Ok(42)
                }
            });
            assert_eq!(slot.ready(), if offset >= 10 { Some(&42) } else { None });
        }
        assert_eq!(attempts, 3);
    }

    #[test]
    fn offline_recovery_reports_state_without_opening_the_service_channels() -> Result<()> {
        let mut local = local_fixture()?;
        let report = local.recover_offline()?;
        assert_eq!(report.phase, "teaching");
        assert_eq!(report.detail, "restored");
        assert!(!report.recovery_ready && !report.tools_ready);
        let root = local.directory.clone();
        assert!(local.journal.session_key.is_none());
        drop(local);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn blocked_recovery_write_keeps_original_flags_until_final_retry() -> Result<()> {
        use std::{cell::Cell, os::windows::fs::OpenOptionsExt};
        for lock_before_progress in [true, false] {
            let mut local = local_fixture()?;
            let path = local.directory.join("journal.json");
            local.journal.original_flags = Some(512);
            local.persist()?;
            let lock = || fs::OpenOptions::new().read(true).share_mode(1).open(&path);
            let mut held = if lock_before_progress {
                Some(lock()?)
            } else {
                None
            };
            let restored = Cell::new(false);
            assert!(
                local
                    .restore(Ok(()), |_, record| {
                        assert_eq!(record.original_flags, Some(512));
                        restored.set(true);
                        if held.is_none() {
                            held = Some(lock()?);
                        }
                        Ok(())
                    })
                    .is_err()
            );
            assert!(restored.get());
            let disk: Journal = serde_json::from_slice(&fs::read(&path)?)?;
            assert_ne!(disk.phase, "teaching");
            assert_eq!(disk.phase, local.journal.phase);
            assert_eq!(local.journal.original_flags, Some(512));
            assert_eq!(disk.session_key.as_deref(), Some("old-session"));
            drop(held);
            local.restore(Ok(()), |_, record| {
                assert_eq!(record.original_flags, Some(512));
                Ok(())
            })?;
            let disk: Journal = serde_json::from_slice(&fs::read(&path)?)?;
            assert_eq!(disk.phase, "teaching");
            assert!(disk.original_flags.is_none() && disk.session_key.is_none());
            let root = local.directory.clone();
            drop(local);
            fs::remove_dir_all(root)?;
        }
        Ok(())
    }

    #[test]
    fn policy_conflict_still_attempts_owned_account_restore() -> Result<()> {
        let mut local = local_fixture()?;
        local.journal.original_flags = Some(512);
        local.persist()?;
        let mut attempted = false;
        let result = local.restore(
            Err("contest_policy_restore_conflict".into()),
            |_, record| {
                attempted = true;
                assert_eq!(record.original_flags, Some(512));
                Ok(())
            },
        );
        assert_eq!(
            result.unwrap_err().to_string(),
            "contest_policy_restore_conflict"
        );
        assert!(attempted);
        let saved: Journal =
            serde_json::from_slice(&fs::read(local.directory.join("journal.json"))?)?;
        assert_eq!(saved.phase, "recovery_failed");
        assert_eq!(saved.original_flags, Some(512));
        let root = local.directory.clone();
        drop(local);
        fs::remove_dir_all(root)?;
        Ok(())
    }

    #[test]
    fn rollback_and_maintenance_require_their_own_local_account_phase() {
        let mut template: ImageTemplate = serde_json::from_value(fixture()).unwrap();
        template.config.machine_guid = "machine".into();
        template.journal.machine_guid = "machine".into();
        let device = "image-template";
        let valid =
            |usage: AccountUse, journal: &Journal| usage.permits(journal, &template.config, device);
        let journal = &mut template.journal;
        assert!(valid(AccountUse::DesktopRollback, journal));
        assert!(!valid(AccountUse::Maintenance, journal));
        journal.phase = "controlled".into();
        assert!(!valid(AccountUse::DesktopRollback, journal));
        assert!(valid(AccountUse::Maintenance, journal));
        journal.phase = "teaching".into();
        journal.original_flags = Some(512);
        assert!(!valid(AccountUse::DesktopRollback, journal));
        journal.original_flags = None;
        journal.session_key = Some("stale".into());
        assert!(!valid(AccountUse::DesktopRollback, journal));
        journal.session_key = None;
        for (field, value) in [
            ("phase", json!("recovering")),
            ("phase", json!("recovery_failed")),
            ("schema", json!(2)),
            ("creating_account", json!(true)),
            ("machine_guid", json!("other")),
            ("device", json!("other")),
        ] {
            let mut changed = serde_json::to_value(&*journal).unwrap();
            changed[field] = value;
            assert!(!valid(
                AccountUse::DesktopRollback,
                &serde_json::from_value(changed).unwrap()
            ));
        }
    }
    #[test]
    fn image_template_requires_real_desktop_recovery_and_tools() {
        let input = fixture();
        let template: ImageTemplate = serde_json::from_value(input.clone()).unwrap();
        validate_image_template(&template).unwrap();
        assert_eq!(template.tool_paths, vec!["C:/Tools/compiler.exe"]);
        for (field, value) in [
            ("desktop_prepared", json!(false)),
            ("phase", json!("controlled")),
            ("original_flags", json!(512)),
            ("session_key", json!("old-session")),
            ("machine_guid", json!("mother-guid")),
            ("creating_account", json!(true)),
        ] {
            let mut invalid = input.clone();
            invalid["journal"][field] = value;
            assert!(validate_image_template(&serde_json::from_value(invalid).unwrap()).is_err());
        }
        let mut missing = input.clone();
        missing["tool_paths"] = json!([]);
        assert!(validate_image_template(&serde_json::from_value(missing).unwrap()).is_err());
        let mut legacy = input;
        legacy["journal"]
            .as_object_mut()
            .unwrap()
            .remove("desktop_prepared");
        assert!(validate_image_template(&serde_json::from_value(legacy).unwrap()).is_err());
    }
}
