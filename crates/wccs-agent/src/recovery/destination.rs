use super::*;
use std::ffi::OsString;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use windows::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};

pub(super) struct Destination {
    pub path: PathBuf,
    // Keep the physical root and each ancestor pinned until the final rescan.
    guards: Vec<fs::File>,
}

fn final_path(file: &fs::File) -> Result<PathBuf> {
    let mut buffer = vec![0u16; 260];
    loop {
        // SAFETY: the borrowed directory handle and writable slice live through this call.
        let length = unsafe {
            GetFinalPathNameByHandleW(HANDLE(file.as_raw_handle()), &mut buffer, VOLUME_NAME_GUID)
        } as usize;
        if length == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        if length < buffer.len() {
            return Ok(OsString::from_wide(&buffer[..length]).into());
        }
        buffer.resize(length + 1, 0);
    }
}

// Protected paths may be configured through a different drive letter or directory link.
fn resolved(path: &Path) -> Result<PathBuf> {
    let directory = fs::OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES.0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS.0)
        .open(path)?;
    final_path(&directory)
}

fn overlaps(left: &Path, right: &Path) -> Result<bool> {
    fn directory_prefix(path: &Path) -> Vec<u16> {
        let mut wide: Vec<_> = path.as_os_str().encode_wide().collect();
        if wide.last() != Some(&u16::from(b'\\')) {
            wide.push(u16::from(b'\\'));
        }
        wide
    }
    let left = directory_prefix(left);
    let right = directory_prefix(right);
    let length = left.len().min(right.len());
    // SAFETY: both slices contain exactly length UTF-16 units for this synchronous comparison.
    let order = unsafe { CompareStringOrdinal(&left[..length], &right[..length], true) };
    if order.0 == 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(order == CSTR_EQUAL)
}

impl Destination {
    pub fn open(path: &Path) -> Result<Self> {
        let requested = file_transaction::guard_recovery_root(path)?;
        let requested_root = requested.last().ok_or("recovery_path_invalid")?;
        let path = final_path(requested_root)?;
        let ancestors: Vec<_> = path.ancestors().collect();
        let guards = ancestors
            .into_iter()
            .rev()
            .map(|directory| {
                file_transaction::guard_component(
                    directory,
                    file_transaction::DirectoryUse::Inspect,
                )
            })
            .collect::<Result<Vec<_>>>()?;
        if final_path(guards.last().ok_or("recovery_path_invalid")?)? != path
            || final_path(requested_root)? != path
        {
            return Err("recovery_target_changed".into());
        }
        Ok(Self { path, guards })
    }

    pub fn identity(&self) -> Result<String> {
        let handle = self.guards.last().ok_or("recovery_path_invalid")?;
        file_transaction::directory_identity(handle)
            .map_err(|_| "recovery_root_identity_unavailable".into())
    }

    pub fn matches_directory(&self, path: &Path) -> Result<bool> {
        Ok(self.path == resolved(path)?)
    }

    pub fn retain_root_for_simulated_reboot(&mut self) {
        // The sibling receipt needs write sharing on its parent. The simulation has finished
        // scanning and only writes the receipt; the inspected directory itself stays pinned.
        self.guards.drain(..self.guards.len() - 1);
    }

    pub fn check_protected(
        &self,
        identity: &Path,
        executable: &Path,
        system: &Path,
        programs: &[PathBuf],
    ) -> Result<()> {
        let data = identity.parent().ok_or("recovery_path_invalid")?;
        let bin = executable.parent().ok_or("recovery_path_invalid")?;
        // Both shipped service installers put bin and data under the installation root.
        let install = if bin
            .file_name()
            .is_some_and(|name| name.eq_ignore_ascii_case("bin"))
        {
            bin.parent().ok_or("recovery_path_invalid")?
        } else {
            bin
        };
        for protected in [system, install, data]
            .into_iter()
            .chain(programs.iter().map(PathBuf::as_path))
        {
            if overlaps(&self.path, &resolved(protected)?)? {
                return Err("recovery_protected_path".into());
            }
        }
        Ok(())
    }

    pub fn volume(&self, system: &Path) -> Result<Volume> {
        let root = self
            .path
            .ancestors()
            .last()
            .ok_or("recovery_volume_unknown")?;
        let system_path = resolved(system)?;
        let guid = root.to_str().ok_or("recovery_volume_unknown")?;
        let inventory = wccs_inventory::volumes();
        let entry = inventory
            .entries
            .iter()
            .find(|v| v.drive_type == 3 && v.volume_guid_path.eq_ignore_ascii_case(guid))
            .ok_or("recovery_volume_unknown")?;
        let id = entry.identity.value().ok_or("recovery_volume_unknown")?;
        Ok(Volume {
            guid: entry.volume_guid_path.clone(),
            serial: id.serial_number.clone(),
            label: id.label.clone(),
            system: overlaps(root, &system_path)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn reopening_a_directory_preserves_its_identity_but_replacing_it_does_not() {
        let base = std::env::temp_dir().join(format!("wccs-root-id-{}", wccs_protocol::token()));
        let work = base.join("work");
        fs::create_dir_all(&work).unwrap();
        let identify = || Destination::open(&work).unwrap().identity().unwrap();
        let original = identify();
        fs::write(work.join("source.cpp"), b"contest").unwrap();
        assert_eq!(identify(), original);
        fs::rename(&work, base.join("previous")).unwrap();
        fs::create_dir(&work).unwrap();
        fs::write(work.join("source.cpp"), b"contest").unwrap();
        assert_ne!(identify(), original);
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn protected_directory_intersections_use_the_opened_windows_destination() {
        let base =
            std::env::temp_dir().join(format!("wccs-recovery-boundary-{}", wccs_protocol::token()));
        let system = base.join("Windows");
        let install = base.join("Client");
        let data = base.join("State");
        let programs = [base.join("Programs")];
        let work = base.join("Windows-contest");
        for dir in [&system, &install, &data, &programs[0], &work] {
            fs::create_dir_all(dir.join("Nested")).unwrap();
        }
        fs::create_dir(install.join("bin")).unwrap();
        let guard = |path: &Path| {
            Destination::open(path)?.check_protected(
                &data.join("device.json"),
                &install.join("bin/agent.exe"),
                &system,
                &programs,
            )
        };
        for dir in [&system, &install, &data, &programs[0]] {
            for path in [base.clone(), dir.clone(), dir.join("NESTED")] {
                assert_eq!(
                    guard(&path).unwrap_err().to_string(),
                    "recovery_protected_path"
                );
            }
        }
        guard(&work).unwrap();
        let destination = Destination::open(&work).unwrap();
        assert!(
            destination
                .matches_directory(&base.join("WINDOWS-contest"))
                .unwrap()
        );
        assert!(destination.volume(&system).unwrap().system);
        assert!(fs::rename(&work, base.join("moved")).is_err());
        drop(destination);
        fs::remove_dir_all(base).unwrap();
    }
}
