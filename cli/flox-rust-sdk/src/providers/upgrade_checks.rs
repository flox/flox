use std::fs::{self, File, TryLockError};
use std::path::{Path, PathBuf};

use flox_core::open_lock_file;
use flox_manifest::lockfile::Lockfile;
use serde::{Deserialize, Serialize};
use thiserror::Error;
use time::OffsetDateTime;
use tracing::debug;

use crate::models::environment::UpgradeResult;

#[derive(Debug, Error)]
pub enum UpgradeChecksError {
    #[error("Failed to acquire lock")]
    Lock(#[source] std::io::Error),
    #[error("Failed to read upgrade information")]
    Read(#[source] std::io::Error),
    #[error("Failed to write upgrade information")]
    Write(#[source] std::io::Error),
    #[error("Failed to parse upgrade information")]
    Deserialize(#[source] serde_json::Error),
    #[error("Failed to serialize upgrade information")]
    Serialize(#[source] serde_json::Error),
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct UpgradeInformation {
    /// The last time the upgrade check was performed
    #[serde(with = "time::serde::iso8601")]
    pub last_checked: OffsetDateTime,
    /// The outcome of the last upgrade check
    #[serde(flatten)]
    pub outcome: UpgradeCheckOutcome,
}

impl UpgradeInformation {
    /// The lockfile that the check upgraded or failed to upgrade.
    pub fn checked_lockfile(&self) -> Option<&Lockfile> {
        match &self.outcome {
            UpgradeCheckOutcome::Succeeded(upgrade_result) => upgrade_result.old_lockfile.as_ref(),
            UpgradeCheckOutcome::Failed(failed_check) => Some(&failed_check.lockfile),
        }
    }

    /// The result of the check, if it succeeded.
    pub fn upgrade_result(&self) -> Option<&UpgradeResult> {
        match &self.outcome {
            UpgradeCheckOutcome::Succeeded(upgrade_result) => Some(upgrade_result),
            UpgradeCheckOutcome::Failed(_) => None,
        }
    }
}

/// The outcome of an upgrade check.
///
/// Each variant is written under its own key. A successful check keeps the
/// `upgrade_result` key, so its record is unchanged from older CLI versions.
/// Those versions fail to parse a failed check's record, discard it, and
/// check again.
#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
#[allow(clippy::large_enum_variant)] // a guard holds a single record
pub enum UpgradeCheckOutcome {
    #[serde(rename = "upgrade_result")]
    Succeeded(UpgradeResult),
    #[serde(rename = "failed_check")]
    Failed(FailedUpgradeCheck),
}

#[derive(Debug, Clone, PartialEq, Deserialize, Serialize)]
pub struct FailedUpgradeCheck {
    /// The lockfile that the check failed to upgrade
    pub lockfile: Lockfile,
    /// Why the check failed, as it would be shown to the user
    pub error: String,
}

/// A guard for a file containing upgrade information,
/// located at [Self::upgrade_information_path].
/// A guard is created in an [Unlocked] state,
/// in which the upgrade information can be read but not written.
/// The guard can be locked to gain exclusive access to the file
/// via a file lock,
/// allowing the upgrade information to be mutated
/// and [Self::commit]ed back to the file.
#[derive(Debug)]
pub struct UpgradeInformationGuard<LockState> {
    /// The upgrade information found at [Self::upgrade_information_path]
    /// or [None] if no information was found.
    ///
    /// This field can be mutated iff the guard is [Locked].
    info: Option<UpgradeInformation>,
    upgrade_information_path: PathBuf,
    _lock: LockState,
}

/// The state marker for an unlocked guard.
#[derive(Debug)]
pub struct Unlocked;

/// The state marker for a locked guard.
/// This holds a file lock which prevents concurrent writes
/// to the underlying locked upgrade information file.
#[derive(Debug)]
pub struct Locked {
    _lock: File,
}

/// Operations valid for a guard of any state.
impl<L> UpgradeInformationGuard<L> {
    /// Returns the upgrade information found at [Self::upgrade_information_path]
    /// or [None] if no information was found.
    pub fn info(&self) -> &Option<UpgradeInformation> {
        &self.info
    }
}

/// Operations valid for an [Unlocked] guard.
impl UpgradeInformationGuard<Unlocked> {
    /// Reads the upgrade information for an environment located at `dot_flox_path`
    /// and returns an unlocked guard.
    ///
    /// The upgrade information is stored in a file located at the path
    /// provided by [upgrade_information_path].
    /// If no information is found, this methods succeeds
    /// and returns a guard with [None] as the upgrade information.
    /// This guard can then be locked and mutated to store new information.
    pub fn read_in(
        cache_dir: impl AsRef<Path>,
    ) -> Result<UpgradeInformationGuard<Unlocked>, UpgradeChecksError> {
        let upgrade_information_path = upgrade_information_path(cache_dir);
        let info = read_upgrade_information(&upgrade_information_path)?;

        debug!(
            ?upgrade_information_path,
            "created unlocked upgrade information guard"
        );

        Ok(UpgradeInformationGuard {
            info,
            upgrade_information_path,
            _lock: Unlocked,
        })
    }

    /// Attempts to lock the guard and return a locked guard.
    ///
    /// If the guard is already locked, this method returns `Ok(Err(self))`
    /// without waiting.
    pub fn lock_if_unlocked(
        self,
    ) -> Result<Result<UpgradeInformationGuard<Locked>, Self>, UpgradeChecksError> {
        let Some(lock) = try_acquire_lock(&self.upgrade_information_path)? else {
            debug!(upgrade_information_path=?self.upgrade_information_path, "lock already taken");
            return Ok(Err(self));
        };

        debug!(upgrade_information_path=?self.upgrade_information_path, "lock acquired");
        Ok(Ok(UpgradeInformationGuard {
            info: self.info,
            upgrade_information_path: self.upgrade_information_path,
            _lock: Locked { _lock: lock },
        }))
    }
}

/// Operations valid for a [Locked] guard.
/// While locked, this guard has exclusive access to the underlying upgrade information file.
/// When the guard is dropped, the lock is released.
impl UpgradeInformationGuard<Locked> {
    /// Returns a mutable reference to the upgrade information.
    ///
    /// This method is used to set or update the stored upgrade information.
    pub fn info_mut(&mut self) -> &mut Option<UpgradeInformation> {
        &mut self.info
    }

    /// Commits the upgrade information to the file system.
    ///
    /// Updates the file at [Self::upgrade_information_path] to the current state of the guard.
    /// If the guard has no upgrade information, and a file exists at [Self::upgrade_information_path],
    /// the file is deleted.
    /// Otherwise, [Self::info] is serialized to json and written to the file.
    pub fn commit(&self) -> Result<(), UpgradeChecksError> {
        if self.info.is_none() && self.upgrade_information_path.exists() {
            debug!(upgrade_information_path=?self.upgrade_information_path, "deleting upgrade information");
            fs::remove_file(&self.upgrade_information_path).map_err(UpgradeChecksError::Write)?;
            return Ok(());
        }

        if self.info.is_none() {
            debug!("no upgrade information to write");
            return Ok(());
        }

        let info_str = serde_json::to_string(&self.info).map_err(UpgradeChecksError::Serialize)?;
        fs::write(&self.upgrade_information_path, info_str).map_err(UpgradeChecksError::Write)?;

        debug!(upgrade_information_path=?self.upgrade_information_path, "wrote upgrade information");
        Ok(())
    }
}

/// Returns the path to the upgrade information file
/// for an environment located at `dot_flox_path`.
///
/// The upgrade information is stored in a file located at the path
/// ```text
/// cache_dir/upgrade-checks-{path_hash(dot_flox_path)}.json
/// ```
fn upgrade_information_path(cache_dir: impl AsRef<Path>) -> PathBuf {
    cache_dir.as_ref().join("upgrade-checks.json")
}

/// Tries to acquire a lock on the upgrade information file.
/// Returns [None] if the lock is already taken, without waiting.
fn try_acquire_lock(
    upgrade_information_path: impl AsRef<Path>,
) -> Result<Option<File>, UpgradeChecksError> {
    let lock_path = upgrade_information_path.as_ref().with_extension("lock");

    let lock = open_lock_file(&lock_path).map_err(UpgradeChecksError::Lock)?;

    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(err)) => Err(UpgradeChecksError::Lock(err)),
    }
}

/// Reads an [UpgradeInformation] from a file at `upgrade_information_path`.
fn read_upgrade_information(
    upgrade_information_path: impl AsRef<Path>,
) -> Result<Option<UpgradeInformation>, UpgradeChecksError> {
    if !upgrade_information_path.as_ref().exists() {
        return Ok(None);
    }

    let info_str =
        fs::read_to_string(&upgrade_information_path).map_err(UpgradeChecksError::Read)?;

    let info = match serde_json::from_str(&info_str) {
        Ok(info) => Some(info),
        Err(err) => {
            debug!(?err, path = ?upgrade_information_path.as_ref(), "discarding existing upgrade information");
            None
        },
    };

    Ok(info)
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;
    use std::time::Duration;

    use super::*;

    #[test]
    fn try_acquire_lock_does_not_wait_for_lock() {
        let temp_file = tempfile::NamedTempFile::new().unwrap();
        let path = temp_file.path();

        std::thread::scope(|scope| {
            let (wait_for_first_lock_sender, wait_for_first_lock_receiver) = mpsc::sync_channel(0);
            let (wait_for_second_lock_sender, wait_for_second_lock_receiver) =
                mpsc::sync_channel(0);

            // first lock
            scope.spawn(move || {
                // acquire the lock and hold it while another process attempts to acquire it
                let lock = try_acquire_lock(path).unwrap();
                assert!(lock.is_some());

                // synchronize second attempt to acquire the lock,
                // to run after the first lock.
                wait_for_first_lock_sender.send(()).unwrap();

                // fail the test if the second attempt to acquire the lock blocks
                wait_for_second_lock_receiver
                    .recv_timeout(Duration::from_secs(1))
                    .unwrap()
            });

            // second lock
            scope.spawn(move || {
                let _ = wait_for_first_lock_receiver.recv();
                let lock = try_acquire_lock(path).unwrap();
                assert!(lock.is_none());
                wait_for_second_lock_sender.send(()).unwrap();
            });
        });
    }

    #[test]
    fn upgrade_information_is_none_if_absent() {
        let temp_dir = tempfile::tempdir().unwrap();

        let guard = UpgradeInformationGuard::read_in(temp_dir.path()).unwrap();
        assert_eq!(guard.info(), &None);
    }

    #[test]
    fn upgrade_information_is_discarded_if_invalid() {
        let temp_dir = tempfile::tempdir().unwrap();
        let path = upgrade_information_path(temp_dir.path());

        // The more likely cause of a deserialization failure is that an
        // existing serialized `Lockfile` is missing new non-optional fields and
        // is no longer forwards-compatible, but we use a simpler variation for
        // the test.
        fs::write(&path, r#"{"missing_fields": true}"#).unwrap();

        let guard = UpgradeInformationGuard::read_in(temp_dir.path()).unwrap();
        assert_eq!(guard.info(), &None);
    }

    #[test]
    fn upgrade_information_is_discarded_if_not_committed() {
        let temp_dir = tempfile::tempdir().unwrap();

        let guard = UpgradeInformationGuard::read_in(temp_dir.path()).unwrap();
        let mut locked = guard.lock_if_unlocked().unwrap().unwrap();

        *locked.info_mut() = Some(UpgradeInformation {
            last_checked: OffsetDateTime::now_utc().replace_millisecond(0).unwrap(),
            outcome: UpgradeCheckOutcome::Succeeded(UpgradeResult {
                old_lockfile: None,
                new_lockfile: Lockfile::default(),
                store_path: None,
            }),
        });

        drop(locked);

        let guard = UpgradeInformationGuard::read_in(temp_dir.path()).unwrap();
        assert_eq!(guard.info(), &None);
    }

    #[test]
    fn upgrade_information_is_written_if_committed() {
        let temp_dir = tempfile::tempdir().unwrap();

        let guard = UpgradeInformationGuard::read_in(temp_dir.path()).unwrap();
        let mut locked = guard.lock_if_unlocked().unwrap().unwrap();
        let info = UpgradeInformation {
            last_checked: OffsetDateTime::now_utc().replace_millisecond(0).unwrap(),
            outcome: UpgradeCheckOutcome::Succeeded(UpgradeResult {
                old_lockfile: None,
                new_lockfile: Lockfile::default(),
                store_path: None,
            }),
        };
        let _ = locked.info_mut().insert(info.clone());
        locked.commit().unwrap();

        drop(locked);

        let guard = UpgradeInformationGuard::read_in(temp_dir.path()).unwrap();
        assert_eq!(guard.info(), &Some(info));
    }

    /// A record of a successful check as every CLI version writes it.
    fn successful_check_record(lockfile: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "last_checked": "+001970-01-01T00:00:00.000000000Z",
            "upgrade_result": {
                "old_lockfile": lockfile,
                "new_lockfile": lockfile,
                "store_path": null,
            },
        })
    }

    fn successful_check(lockfile: Lockfile) -> UpgradeInformation {
        UpgradeInformation {
            last_checked: OffsetDateTime::UNIX_EPOCH,
            outcome: UpgradeCheckOutcome::Succeeded(UpgradeResult {
                old_lockfile: Some(lockfile.clone()),
                new_lockfile: lockfile,
                store_path: None,
            }),
        }
    }

    #[test]
    fn reads_successful_check_as_older_versions_write_it() {
        let lockfile = serde_json::to_value(Lockfile::default()).unwrap();

        let info: UpgradeInformation =
            serde_json::from_value(successful_check_record(&lockfile)).unwrap();

        assert_eq!(info, successful_check(Lockfile::default()));
    }

    #[test]
    fn writes_successful_check_as_older_versions_read_it() {
        let lockfile = serde_json::to_value(Lockfile::default()).unwrap();

        let written = serde_json::to_value(successful_check(Lockfile::default())).unwrap();

        assert_eq!(written, successful_check_record(&lockfile));
    }

    /// Flox 1.21.1 records a failed check as the lockfile upgraded to itself,
    /// plus `"check_failed": true`. Reading that as a check that found no
    /// upgrades keeps the cooldown until the record ages out.
    #[test]
    fn reads_failed_check_from_1_21_1_as_check_without_upgrades() {
        let lockfile = serde_json::to_value(Lockfile::default()).unwrap();
        let mut record = successful_check_record(&lockfile);
        record["check_failed"] = serde_json::Value::Bool(true);

        let info: UpgradeInformation = serde_json::from_value(record).unwrap();

        assert_eq!(info, successful_check(Lockfile::default()));
    }

    /// A failed check records only the lockfile it checked and the error.
    #[test]
    fn writes_failed_check_without_upgrade_result() {
        let lockfile = serde_json::to_value(Lockfile::default()).unwrap();
        let info = UpgradeInformation {
            last_checked: OffsetDateTime::UNIX_EPOCH,
            outcome: UpgradeCheckOutcome::Failed(FailedUpgradeCheck {
                lockfile: Lockfile::default(),
                error: "Log in to FloxHub.".to_string(),
            }),
        };

        let written = serde_json::to_value(&info).unwrap();

        assert_eq!(
            written,
            serde_json::json!({
                "last_checked": "+001970-01-01T00:00:00.000000000Z",
                "failed_check": {
                    "lockfile": lockfile,
                    "error": "Log in to FloxHub.",
                },
            })
        );
    }
}
