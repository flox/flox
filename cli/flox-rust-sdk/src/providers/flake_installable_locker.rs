use std::collections::VecDeque;
use std::fmt::Debug;
use std::sync::{Arc, Mutex};

use enum_dispatch::enum_dispatch;
use flox_core::data::System;
use flox_manifest::lockfile::LockedInstallable;
use flox_manifest::parsed::latest::PackageDescriptorFlake;
use thiserror::Error;
use tracing::{debug, instrument};

use super::nix::nix_base_command;
use crate::models::nix_plugins::NIX_PLUGINS;
use crate::utils::CommandExt;

#[derive(Debug, Error)]
pub enum FlakeInstallableError {
    // todo: do we need to break this into more specific errors?
    #[error("Failed to lock flake installable: {0}")]
    LockInstallable(String),
    #[error("Failed to deserialize locked installable")]
    DeserializeLockedInstallable(#[from] serde_json::Error),
    #[error("Caught Nix error while locking flake:\n{0}")]
    NixError(String),
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct FlakeInstallableToLock {
    pub(crate) install_id: String,
    pub(crate) descriptor: PackageDescriptorFlake,
    pub(crate) system: System,
}

/// Required functionality to lock a flake installable
///
/// Implemented as a trait to allow mocking as evaluation is
/// time-consuming unless cached.
///
/// The trait is implemented by the [Nix] struct which is the canonical implementation
/// using the `builtins.lockFlakeInstallable` primop.
///
/// The trait is also implemented by the [`InstallableLockerMock`] struct which is used for testing.
#[enum_dispatch]
pub trait InstallableLocker {
    fn lock_flake_installable(
        &self,
        system: impl AsRef<str>,
        descriptor: &PackageDescriptorFlake,
    ) -> Result<LockedInstallable, FlakeInstallableError>;
}

#[derive(Debug)]
#[enum_dispatch(InstallableLocker)]
pub enum InstallableLockerImpl {
    Mock(InstallableLockerMock),
    Nix(Nix),
}

impl Default for InstallableLockerImpl {
    fn default() -> Self {
        InstallableLockerImpl::Nix(Nix)
    }
}

/// Sets the priority for the locked installable.
///
/// The priority order of...the priority is:
/// - Priority set in the descriptor
/// - `meta.priority` of the derivation
/// - Default priority
fn set_priority(locked: &mut LockedInstallable, descriptor: &PackageDescriptorFlake) {
    if let Some(priority) = descriptor.priority {
        locked.priority = priority;
    }
}

/// Mock implementation of [`InstallableLocker`] for testing.
#[derive(Debug, Default)]
pub struct InstallableLockerMock {
    lock_flake_installable: Arc<Mutex<VecDeque<Result<LockedInstallable, FlakeInstallableError>>>>,
}

impl InstallableLockerMock {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push_lock_result(&self, result: Result<LockedInstallable, FlakeInstallableError>) {
        self.lock_flake_installable
            .lock()
            .unwrap()
            .push_back(result);
    }

    #[allow(unused)]
    fn set_lock_results(
        &self,
        results: impl IntoIterator<Item = Result<LockedInstallable, FlakeInstallableError>>,
    ) {
        let mut queue = self.lock_flake_installable.lock().unwrap();
        queue.clear();
        queue.extend(results);
    }
}

impl InstallableLocker for InstallableLockerMock {
    fn lock_flake_installable(
        &self,
        system: impl AsRef<str>,
        descriptor: &PackageDescriptorFlake,
    ) -> Result<LockedInstallable, FlakeInstallableError> {
        let mut mocked_result = self
            .lock_flake_installable
            .lock()
            .unwrap()
            .pop_front()
            .expect("no more mock results");

        debug!(
            system=system.as_ref(),
            installable=&descriptor.flake,
            mocked_result=?mocked_result,
            "responding with mocked result"
        );

        // Same logic as the real locker
        if let Ok(ref mut lock) = mocked_result {
            set_priority(lock, descriptor);
        }

        mocked_result
    }
}

#[derive(Debug)]
pub struct Nix;
impl InstallableLocker for Nix {
    #[instrument(skip_all, fields(
        system = system.as_ref(),
        descriptor = descriptor.flake,
        progress = format!(
            "Locking flake installable '{}' for '{}'",
            descriptor.flake, system.as_ref())
    ))]
    fn lock_flake_installable(
        &self,
        system: impl AsRef<str>,
        descriptor: &PackageDescriptorFlake,
    ) -> Result<LockedInstallable, FlakeInstallableError> {
        let mut command = nix_base_command();
        command.args(["--option", "extra-plugin-files", &*NIX_PLUGINS]);
        command.arg("--refresh");
        command.args(["--option", "pure-eval", "false"]);
        command.arg("eval");
        command.arg("--no-update-lock-file");
        command.arg("--no-write-lock-file");
        command.arg("--json");
        command.args(["--system", system.as_ref()]);
        // Don't format the reference into the expression: Nix would read a `"`
        // or a `${…}` inside it as syntax. The attrset and the `locked` selector
        // are required, because `nix eval` calls a top-level function with its
        // `--argstr` arguments only when it has an attribute to select from the
        // result.
        command.args(["--argstr", "flakeRef", &descriptor.flake]);
        command.args([
            "--expr",
            "{ flakeRef }: { locked = builtins.lockFlakeInstallable flakeRef; }",
            "locked",
        ]);

        debug!(cmd=%command.display(), "running nix evaluation");

        let output = command
            .output()
            .map_err(|e| FlakeInstallableError::NixError(e.to_string()))?;

        if !output.status.success() {
            return Err(FlakeInstallableError::LockInstallable(
                String::from_utf8_lossy(&output.stderr).to_string(),
            ));
        }

        let mut lock = serde_json::from_slice(&output.stdout)
            .map_err(FlakeInstallableError::DeserializeLockedInstallable)?;

        set_priority(&mut lock, descriptor);

        Ok(lock)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use flox_manifest::parsed::common::DEFAULT_PRIORITY;
    use flox_manifest::raw::{FlakePackage, PackageToInstall};
    use indoc::formatdoc;
    use url::Url;

    use super::*;
    use crate::flox::test_helpers::flox_instance;
    use crate::models::environment::path_environment::test_helpers::new_path_environment;
    use crate::models::environment::{Environment, copy_dir_recursive};

    /// Returns the path to a bundled flake that contains a number of test packages
    /// for sped up evaluation
    fn local_test_flake() -> String {
        let manifest_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let local_test_flake_path = manifest_root
            .join("../../nix-plugins/tests/data/lock-flake-installable")
            .canonicalize()
            .unwrap();
        local_test_flake_path.to_str().unwrap().to_string()
    }

    /// Test that the output of `builtins.lockFlakeInstallable` can be deserialized
    /// into a [LockedFlakeInstallable] struct.
    #[test]
    fn test_output_format() {
        // `$system` is set by the nix devshell
        let system = env!("system");
        let installable = format!("{flake}#hello", flake = local_test_flake());

        // make sure the deserialization is not accidentally optimized away
        Nix.lock_flake_installable(system, &PackageDescriptorFlake {
            flake: installable,
            priority: None,
            systems: None,
            outputs: None,
        })
        .expect("locking local test flake should succeed");
    }

    #[test]
    fn test_catches_absent_flake() {
        let system = env!("system");
        let installable = "github:flox/trust-this-wont-be-added#hello";

        let result = Nix.lock_flake_installable(system, &PackageDescriptorFlake {
            flake: installable.to_string(),
            priority: None,
            systems: None,
            outputs: None,
        });
        assert!(
            matches!(result, Err(FlakeInstallableError::LockInstallable(_))),
            "{result:#?}"
        );
    }

    #[test]
    fn test_catches_absent_flake_output() {
        let system = env!("system");
        let installable = format!("{flake}#nonexistent", flake = local_test_flake());

        let result = Nix.lock_flake_installable(system, &PackageDescriptorFlake {
            flake: installable,
            priority: None,
            systems: None,
            outputs: None,
        });

        assert!(
            matches!(result, Err(FlakeInstallableError::LockInstallable(_))),
            "{result:#?}"
        );
    }

    #[test]
    fn catches_nix_eval_errors() {
        let (mut flox, _temp_dir) = flox_instance();
        flox.installable_locker = InstallableLockerImpl::Nix(Nix);
        let manifest = formatdoc! {r#"
        version =  1
        "#};
        let mut env = new_path_environment(&flox, &manifest);
        let crate_root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let flake_dir = crate_root
            .join("../tests/flakes/teeny-tiny-failure")
            .canonicalize()
            .unwrap();
        let pkgs = [PackageToInstall::Flake(FlakePackage {
            id: "gonna_fail".to_string(),
            url: Url::parse(&format!("path:{}", flake_dir.display())).unwrap(),
            outputs: None,
        })];
        let res = env.install(&pkgs, &flox);
        if let Err(e) = res {
            eprintln!("Error: {:?}", e);
            let err_string = e.to_string();
            let has_nix_error = err_string.contains("I'm broken inside")
                || err_string.contains("cached failure of attribute");
            assert!(has_nix_error);
        } else {
            panic!("expected an error");
        }
    }

    #[test]
    fn fills_in_priority() {
        let locked_hello = r#"
        {
            "broken": false,
            "derivation": "/nix/store/4w0wsrlfad3ilqjxk34fnkmdckiq0k0m-hello-2.12.1.drv",
            "description": "Program that produces a familiar, friendly greeting",
            "flake-description": "A collection of packages for the Nix package manager",
            "licenses": [
                "GPL-3.0-or-later"
            ],
            "locked-flake-attr-path": "legacyPackages.aarch64-darwin.hello",
            "locked-url": "github:NixOS/nixpkgs/56bf14fe1c5ba088fff3f337bc0cdf28c8227f81",
            "name": "hello-2.12.1",
            "output-names": [
                "out"
            ],
            "outputs": {
                "out": "/nix/store/ia1pdwpvhswwnbamqkzbz69ja02bjfqx-hello-2.12.1"
            },
            "outputs-to-install": [
                "out"
            ],
            "package-system": "aarch64-darwin",
            "pname": "hello",
            "priority": null,
            "requested-outputs-to-install": null,
            "system": "aarch64-darwin",
            "unfree": false,
            "version": "2.12.1"
        }
        "#;
        let mut locked: LockedInstallable = serde_json::from_str(locked_hello).unwrap();
        let descriptor = PackageDescriptorFlake {
            flake: "github:NixOS/nipxkgs#hello".to_string(),
            priority: Some(10),
            systems: None,
            outputs: None,
        };
        set_priority(&mut locked, &descriptor);
        assert_eq!(locked.priority, 10);
    }

    #[test]
    fn falls_back_to_default_priority() {
        let locked_hello = r#"
        {
            "broken": false,
            "derivation": "/nix/store/4w0wsrlfad3ilqjxk34fnkmdckiq0k0m-hello-2.12.1.drv",
            "description": "Program that produces a familiar, friendly greeting",
            "flake-description": "A collection of packages for the Nix package manager",
            "licenses": [
                "GPL-3.0-or-later"
            ],
            "locked-flake-attr-path": "legacyPackages.aarch64-darwin.hello",
            "locked-url": "github:NixOS/nixpkgs/56bf14fe1c5ba088fff3f337bc0cdf28c8227f81",
            "name": "hello-2.12.1",
            "output-names": [
                "out"
            ],
            "outputs": {
                "out": "/nix/store/ia1pdwpvhswwnbamqkzbz69ja02bjfqx-hello-2.12.1"
            },
            "outputs-to-install": [
                "out"
            ],
            "package-system": "aarch64-darwin",
            "pname": "hello",
            "requested-outputs-to-install": null,
            "system": "aarch64-darwin",
            "unfree": false,
            "version": "2.12.1"
        }
        "#;
        let mut locked: LockedInstallable = serde_json::from_str(locked_hello).unwrap();
        let descriptor = PackageDescriptorFlake {
            flake: "github:NixOS/nipxkgs#hello".to_string(),
            priority: None,
            systems: None,
            outputs: None,
        };
        set_priority(&mut locked, &descriptor);
        assert_eq!(locked.priority, DEFAULT_PRIORITY);
    }

    #[test]
    fn locking_always_fetches_fresh_copy() {
        let system = env!("system");
        let tempdir = tempfile::tempdir().unwrap();
        let flake_copy_path = tempdir.path().join("flake");

        // Copy the test flake to a temporary directory
        copy_dir_recursive(local_test_flake(), &flake_copy_path, true).unwrap();

        // Write initial description to the copied flake
        let description_file = flake_copy_path.join("refreshable-description.txt");
        let original_description = "original";
        std::fs::write(&description_file, original_description).unwrap();

        // Create a tarball of the flake
        let tarball_path = tempdir.path().join("flake.tar");
        let tar_file = std::fs::File::create(&tarball_path).unwrap();
        let mut tar = tar::Builder::new(tar_file);
        tar.append_dir_all(".", &flake_copy_path).unwrap();
        tar.finish().unwrap();

        // Lock the flake for the first time
        let installable = format!("tarball+file://{}#refreshable", tarball_path.display());
        let first_lock = Nix
            .lock_flake_installable(system, &PackageDescriptorFlake {
                flake: installable.clone(),
                priority: None,
                systems: None,
                outputs: None,
            })
            .expect("First lock should succeed");

        let first_description = first_lock.description.clone();
        assert_eq!(first_description, Some(original_description.to_string()));

        // Update the description file
        let updated_description = "updated";
        std::fs::write(&description_file, updated_description).unwrap();

        // Recreate the tarball with the updated description
        let tar_file = std::fs::File::create(&tarball_path).unwrap();
        let mut tar = tar::Builder::new(tar_file);
        tar.append_dir_all(".", &flake_copy_path).unwrap();
        tar.finish().unwrap();

        // Lock the flake again - this should fetch the fresh copy with updated description
        let second_lock = Nix
            .lock_flake_installable(system, &PackageDescriptorFlake {
                flake: installable,
                priority: None,
                systems: None,
                outputs: None,
            })
            .expect("Second lock should succeed");

        let second_description = second_lock.description.clone();
        assert_eq!(second_description, Some(updated_description.to_string()));

        // Verify that the descriptions are different, proving fresh fetch occurred
        assert_ne!(
            first_description, second_description,
            "Locking should always fetch a fresh copy and reflect updated description.txt content",
        );
    }
}
