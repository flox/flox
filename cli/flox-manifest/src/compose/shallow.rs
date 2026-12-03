use tracing::{debug, instrument, trace};

use super::{
    KeyPath,
    ManifestMergeTrait,
    MergeError,
    Warning,
    append_optional_strings,
    deep_merge_optional_containerize_config,
    map_union,
    shallow_merge_options,
};
use crate::parsed::Inner;
use crate::parsed::common::{Allows, Containerize, Include, SemverOptions, Vars};
// merge_hook operates on the latest schema's Hook (which carries
// `on-deactivate`), and merge_options on the latest schema's Options (which
// carries `activate.upgrade-notifications` and `stability`), so composing
// environments preserves those fields.
use crate::parsed::latest::{
    ActivateOptions,
    Hook,
    Install,
    ManifestLatest,
    MinimumCliVersion,
    Options,
    PkgGroups,
};
// merge_build operates on the latest schema's Build (which carries
// `sandbox-allow`), so composing environments preserves the field.
use crate::parsed::v1_13_0::{Build, Profile, ProfileDeactivate};
use crate::parsed::v1_14_0::Plugins;
// merge_services operates on the latest schema's Services (with
// `depends-on` and `shutdown.{timeout-seconds,signal}`), so composing
// environments preserves those fields.
use crate::parsed::v1_16_0::Services;

/// Merges two manifests by applying `manifest2` on top of `manifest1` and
/// overwriting any conflicts for keys within the top-level of each `ManifestV1`
/// field, with the exception of `profile` and `hooks`.
#[derive(Clone, Debug)]
pub struct ShallowMerger;

impl ShallowMerger {
    #[instrument(level = "debug", skip_all)]
    fn merge_version(_low_priority: &str, high_priority: &str) -> Result<String, MergeError> {
        // To be consistent with other "composing manifest wins" behaviors,
        // the higher priority manifest determines the manifest version
        // and therefore 'outputs' behavior.
        Ok(high_priority.to_string())
    }

    /// Only the composing (high-priority) environment's description surfaces.
    /// An included environment's description is never used as a fallback.
    #[instrument(level = "debug", skip_all)]
    fn merge_description(
        _low_priority: Option<&String>,
        high_priority: Option<&String>,
    ) -> Option<String> {
        high_priority.cloned()
    }

    #[instrument(level = "debug", skip_all)]
    fn merge_minimum_cli_version(
        low_priority: Option<&MinimumCliVersion>,
        high_priority: Option<&MinimumCliVersion>,
    ) -> Result<(Option<MinimumCliVersion>, Vec<Warning>), MergeError> {
        let (merged, maybe_warning) = shallow_merge_options(
            KeyPath::from_iter(["minimum-cli-version"]),
            low_priority.cloned(),
            high_priority.cloned(),
        );
        let warning = if let Some(warning) = maybe_warning {
            vec![warning]
        } else {
            vec![]
        };
        Ok((merged, warning))
    }

    #[instrument(level = "debug", skip_all)]
    fn merge_install(
        low_priority: &Install,
        high_priority: &Install,
    ) -> Result<(Install, Vec<Warning>), MergeError> {
        let (merged, warnings) = map_union(
            KeyPath::from_iter(["install"]),
            low_priority.inner(),
            high_priority.inner(),
        );
        Ok((Install::from(merged), warnings))
    }

    /// Keys in `manifest2` overwrite keys in `manifest1`.
    #[instrument(level = "debug", skip_all)]
    fn merge_vars(
        low_priority: &Vars,
        high_priority: &Vars,
    ) -> Result<(Vars, Vec<Warning>), MergeError> {
        let (merged, warnings) = map_union(
            KeyPath::from_iter(["vars"]),
            low_priority.inner(),
            high_priority.inner(),
        );
        Ok((Vars(merged), warnings))
    }

    #[instrument(level = "debug", skip_all)]
    fn merge_hook(
        low_priority: Option<&Hook>,
        high_priority: Option<&Hook>,
    ) -> Result<Option<Hook>, MergeError> {
        match (low_priority, high_priority) {
            (None, None) => Ok(None),
            (Some(low_priority), None) => Ok(Some(low_priority.clone())),
            (None, Some(high_priority)) => Ok(Some(high_priority.clone())),
            (Some(low_priority), Some(high_priority)) => Ok(Some(Hook {
                on_activate: append_optional_strings(
                    low_priority.on_activate.as_ref(),
                    high_priority.on_activate.as_ref(),
                ),
                // Deactivation runs in reverse order from activation (LIFO
                // cleanup), so a low-priority on-deactivate snippet should run
                // *after* the high-priority one. Append accordingly: high
                // first, then low.
                on_deactivate: append_optional_strings(
                    high_priority.on_deactivate.as_ref(),
                    low_priority.on_deactivate.as_ref(),
                ),
            })),
        }
    }

    #[instrument(level = "debug", skip_all)]
    fn merge_profile(
        low_priority: Option<&Profile>,
        high_priority: Option<&Profile>,
    ) -> Result<Option<Profile>, MergeError> {
        match (low_priority, high_priority) {
            (None, None) => Ok(None),
            (Some(low_priority), None) => Ok(Some(low_priority.clone())),
            (None, Some(high_priority)) => Ok(Some(high_priority.clone())),
            (Some(low_priority), Some(high_priority)) => {
                let common = append_optional_strings(
                    low_priority.common.as_ref(),
                    high_priority.common.as_ref(),
                );
                let bash = append_optional_strings(
                    low_priority.bash.as_ref(),
                    high_priority.bash.as_ref(),
                );
                let zsh =
                    append_optional_strings(low_priority.zsh.as_ref(), high_priority.zsh.as_ref());
                let tcsh = append_optional_strings(
                    low_priority.tcsh.as_ref(),
                    high_priority.tcsh.as_ref(),
                );
                let fish = append_optional_strings(
                    low_priority.fish.as_ref(),
                    high_priority.fish.as_ref(),
                );
                let deactivate = Self::merge_profile_deactivate(
                    low_priority.deactivate.as_ref(),
                    high_priority.deactivate.as_ref(),
                );
                Ok(Some(Profile {
                    common,
                    bash,
                    zsh,
                    fish,
                    tcsh,
                    deactivate,
                }))
            },
        }
    }

    /// Merge per-shell deactivation scripts. Deactivation runs in reverse
    /// order from activation (LIFO cleanup), so a low-priority deactivate
    /// snippet should run *after* the high-priority one. Append accordingly:
    /// high first, then low.
    #[instrument(level = "debug", skip_all)]
    fn merge_profile_deactivate(
        low_priority: Option<&ProfileDeactivate>,
        high_priority: Option<&ProfileDeactivate>,
    ) -> Option<ProfileDeactivate> {
        match (low_priority, high_priority) {
            (None, None) => None,
            (Some(low), None) => Some(low.clone()),
            (None, Some(high)) => Some(high.clone()),
            (Some(low), Some(high)) => Some(ProfileDeactivate {
                common: append_optional_strings(high.common.as_ref(), low.common.as_ref()),
                bash: append_optional_strings(high.bash.as_ref(), low.bash.as_ref()),
                zsh: append_optional_strings(high.zsh.as_ref(), low.zsh.as_ref()),
                fish: append_optional_strings(high.fish.as_ref(), low.fish.as_ref()),
                tcsh: append_optional_strings(high.tcsh.as_ref(), low.tcsh.as_ref()),
            }),
        }
    }

    #[instrument(level = "debug", skip_all)]
    fn merge_options(
        low_priority: &Options,
        high_priority: &Options,
    ) -> Result<(Options, Vec<Warning>), MergeError> {
        let mut warnings = vec![];
        let root_key = KeyPath::from_iter(["options"]);
        let allow_key = root_key.push("allow");

        let (merged_allow_unfree, allow_unfree_warning) = shallow_merge_options(
            allow_key.push("unfree"),
            low_priority.allow.unfree,
            high_priority.allow.unfree,
        );

        let (merged_allow_broken, allow_broken_warning) = shallow_merge_options(
            allow_key.push("broken"),
            low_priority.allow.broken,
            high_priority.allow.broken,
        );

        let (merged_allow_licenses, allow_licenses_warning) = shallow_merge_options(
            allow_key.push("licenses"),
            low_priority.allow.licenses.as_deref(),
            high_priority.allow.licenses.as_deref(),
        );

        let (merged_semver_allow_pre_releases, allow_pre_releases_warning) = shallow_merge_options(
            root_key.extend(["semver", "allow-pre-releases"]),
            low_priority.semver.allow_pre_releases,
            high_priority.semver.allow_pre_releases,
        );

        let (merged_cuda_detection, cuda_detection_warning) = shallow_merge_options(
            root_key.push("cuda-detection"),
            low_priority.cuda_detection,
            high_priority.cuda_detection,
        );

        let (merged_systems, systems_warning) = shallow_merge_options(
            root_key.push("systems"),
            low_priority.systems.clone(),
            high_priority.systems.clone(),
        );

        let (merged_activate_mode, activate_mode_warning) = shallow_merge_options(
            root_key.extend(["activate", "mode"]),
            low_priority.activate.mode.clone(),
            high_priority.activate.mode.clone(),
        );

        let (merged_activate_upgrade_notifications, activate_upgrade_notifications_warning) =
            shallow_merge_options(
                root_key.extend(["activate", "upgrade-notifications"]),
                low_priority.activate.upgrade_notifications,
                high_priority.activate.upgrade_notifications,
            );

        let (merged_stability, stability_warning) = shallow_merge_options(
            root_key.push("stability"),
            low_priority.stability.clone(),
            high_priority.stability.clone(),
        );

        let merged = Options {
            systems: merged_systems,
            allow: Allows {
                unfree: merged_allow_unfree,
                broken: merged_allow_broken,
                licenses: merged_allow_licenses,
            },
            semver: SemverOptions {
                allow_pre_releases: merged_semver_allow_pre_releases,
            },
            cuda_detection: merged_cuda_detection,
            activate: ActivateOptions {
                mode: merged_activate_mode,
                upgrade_notifications: merged_activate_upgrade_notifications,
            },
            stability: merged_stability,
        };

        warnings.extend(
            [
                activate_mode_warning,
                activate_upgrade_notifications_warning,
                allow_unfree_warning,
                allow_broken_warning,
                allow_licenses_warning,
                allow_pre_releases_warning,
                cuda_detection_warning,
                stability_warning,
                systems_warning,
            ]
            .into_iter()
            .flatten(),
        );

        Ok((merged, warnings))
    }

    #[instrument(level = "debug", skip_all)]
    fn merge_services(
        low_priority: &Services,
        high_priority: &Services,
    ) -> Result<(Services, Vec<Warning>), MergeError> {
        let (merged_map, warnings) = map_union(
            KeyPath::from_iter(["services"]),
            low_priority.inner(),
            high_priority.inner(),
        );
        // High priority auto_start wins; fall back to low priority if high
        // priority doesn't set it.
        let auto_start = high_priority.auto_start.or(low_priority.auto_start);
        Ok((
            Services {
                auto_start,
                service_map: merged_map,
            },
            warnings,
        ))
    }

    #[instrument(level = "debug", skip_all)]
    fn merge_build(
        low_priority: &Build,
        high_priority: &Build,
    ) -> Result<(Build, Vec<Warning>), MergeError> {
        let (merged, warnings) = map_union(
            KeyPath::from_iter(["build"]),
            low_priority.inner(),
            high_priority.inner(),
        );
        Ok((Build(merged), warnings))
    }

    /// Merges plugin data whole-table per plugin name: the higher priority
    /// manifest's table for a given plugin wins outright rather than being
    /// merged key-by-key, since plugin data is opaque to Flox and partial
    /// merges could produce a table the plugin never intended.
    #[instrument(level = "debug", skip_all)]
    fn merge_plugins(
        low_priority: &Plugins,
        high_priority: &Plugins,
    ) -> Result<(Plugins, Vec<Warning>), MergeError> {
        let (merged, warnings) = map_union(
            KeyPath::from_iter(["plugins"]),
            low_priority.inner(),
            high_priority.inner(),
        );
        Ok((Plugins(merged), warnings))
    }

    /// Group settings merge per group, like install IDs: an included
    /// environment's group settings apply unless the composer configures the
    /// same group, in which case the composer's settings win.
    ///
    /// Identical settings for the same group don't override anything, so
    /// only differing settings warn.
    #[instrument(level = "debug", skip_all)]
    fn merge_pkg_groups(
        low_priority: &PkgGroups,
        high_priority: &PkgGroups,
    ) -> Result<(PkgGroups, Vec<Warning>), MergeError> {
        let mut merged = low_priority.inner().clone();
        let mut warnings = Vec::new();
        for (group, settings) in high_priority.inner() {
            if let Some(overridden) = merged.insert(group.clone(), settings.clone())
                && overridden != *settings
            {
                warnings.push(Warning::Overriding(KeyPath::from_iter([
                    "pkg-groups",
                    group.as_str(),
                ])));
            }
        }
        Ok((PkgGroups(merged), warnings))
    }

    #[instrument(level = "debug", skip_all)]
    fn merge_containerize(
        low_priority: Option<&Containerize>,
        high_priority: Option<&Containerize>,
    ) -> Result<(Option<Containerize>, Vec<Warning>), MergeError> {
        match (low_priority, high_priority) {
            (None, None) => Ok((None, vec![])),
            (Some(containerize_lp), None) => Ok((Some(containerize_lp.clone()), vec![])),
            (None, Some(containerize_hp)) => Ok((Some(containerize_hp.clone()), vec![])),
            (Some(Containerize { config: cfg_lp }), Some(Containerize { config: cfg_hp })) => {
                let (merged_config, warnings) =
                    deep_merge_optional_containerize_config(cfg_lp.as_ref(), cfg_hp.as_ref());
                Ok((
                    Some(Containerize {
                        config: merged_config,
                    }),
                    warnings,
                ))
            },
        }
    }
}

impl ManifestMergeTrait for ShallowMerger {
    fn merge(
        &self,
        low_priority: &ManifestLatest,
        high_priority: &ManifestLatest,
    ) -> Result<(ManifestLatest, Vec<Warning>), MergeError> {
        trace!(section = "versions", "merging manifest section");
        let schema_version =
            Self::merge_version(&low_priority.schema_version, &high_priority.schema_version)?;

        let (minimum_cli_version, minimum_cli_version_warnings) = Self::merge_minimum_cli_version(
            low_priority.minimum_cli_version.as_ref(),
            high_priority.minimum_cli_version.as_ref(),
        )?;

        trace!(section = "install", "merging manifest section");
        let (install, install_warnings) =
            Self::merge_install(&low_priority.install, &high_priority.install)?;

        trace!(section = "pkg-groups", "merging manifest section");
        let (pkg_groups, pkg_groups_warnings) =
            Self::merge_pkg_groups(&low_priority.pkg_groups, &high_priority.pkg_groups)?;

        trace!(section = "vars", "merging manifest section");
        let (vars, vars_warnings) = Self::merge_vars(&low_priority.vars, &high_priority.vars)?;

        trace!(section = "hook", "merging manifest section");
        let hook = Self::merge_hook(low_priority.hook.as_ref(), high_priority.hook.as_ref())?;

        trace!(section = "profile", "merging manifest section");
        let profile = Self::merge_profile(
            low_priority.profile.as_ref(),
            high_priority.profile.as_ref(),
        )?;

        trace!(section = "options", "merging manifest section");
        let (options, options_warnings) =
            Self::merge_options(&low_priority.options, &high_priority.options)?;

        trace!(section = "services", "merging manifest section");
        let (services, services_warnings) =
            Self::merge_services(&low_priority.services, &high_priority.services)?;

        trace!(section = "build", "merging manifest section");
        let (build, build_warnings) = Self::merge_build(&low_priority.build, &high_priority.build)?;

        trace!(section = "containerize", "merging manifest section");
        let (containerize, containerize_warnings) = Self::merge_containerize(
            low_priority.containerize.as_ref(),
            high_priority.containerize.as_ref(),
        )?;

        trace!(section = "plugins", "merging manifest section");
        let (plugins, plugins_warnings) =
            Self::merge_plugins(&low_priority.plugins, &high_priority.plugins)?;

        debug!("manifest pair merged successfully");

        let warnings = [
            minimum_cli_version_warnings,
            install_warnings,
            pkg_groups_warnings,
            vars_warnings,
            options_warnings,
            services_warnings,
            build_warnings,
            containerize_warnings,
            plugins_warnings,
        ]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>();

        let merged_manifest = ManifestLatest {
            schema_version,
            description: Self::merge_description(
                low_priority.description.as_ref(),
                high_priority.description.as_ref(),
            ),
            minimum_cli_version,
            install,
            pkg_groups,
            vars,
            hook,
            profile,
            options,
            services,
            build,
            containerize,
            include: Include::default(),
            plugins,
        };

        Ok((merged_manifest, warnings))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use flox_test_utils::proptest::btree_maps_overlapping_keys;
    use pretty_assertions::assert_eq;
    use proptest::prelude::*;

    use super::*;
    use crate::parsed::common::{Allows, ContainerizeConfig, SemverOptions};
    use crate::parsed::latest::{ManifestPackageDescriptor, PkgGroup};
    // Build merging operates on the latest schema's BuildDescriptor.
    use crate::parsed::v1_13_0::BuildDescriptor;
    // Service merging operates on the latest schema's ServiceDescriptor.
    use crate::parsed::v1_16_0::ServiceDescriptor;

    proptest! {
        // Ensures that the vars unique to each manifest are present in the merged output,
        // and that where the two manifests overlap the higher priority manifest is present
        // in the merged output.
        #[test]
        fn merges_vars_section(maps in btree_maps_overlapping_keys::<String>(1, 3)) {
            let vars1 = Vars(maps.map1.clone());
            let vars2 = Vars(maps.map2.clone());
            let (merged, warnings) = ShallowMerger::merge_vars(&vars1, &vars2).unwrap();
            let merged = merged.inner();
            for key in maps.unique_keys_map1.iter() {
                prop_assert_eq!(maps.map1.get(key), merged.get(key));
            }
            for key in maps.unique_keys_map2.iter() {
                prop_assert_eq!(maps.map2.get(key), merged.get(key));
            }
            for key in maps.duplicate_keys.iter() {
                prop_assert_eq!(maps.map2.get(key), merged.get(key));
                prop_assert!(
                    warnings.contains(&Warning::Overriding(KeyPath::from_iter(["vars", key]))),
                    "Expected a warning about overriding the var {key} in {warnings:?}"
                );
            }
        }

        // Ensures that the package descriptors unique to each manifest are present in the merged output,
        // and that where the two manifests overlap the higher priority manifest is present
        // in the merged output.
        #[test]
        fn merges_install_section(maps in btree_maps_overlapping_keys::<ManifestPackageDescriptor>(1, 3)) {
            let install1 = &Install(maps.map1.clone());
            let install2 = &Install(maps.map2.clone());
            let (merged, warnings) = ShallowMerger::merge_install(install1, install2).unwrap();
            let merged = merged.inner();
            for key in maps.unique_keys_map1.iter() {
                prop_assert_eq!(maps.map1.get(key), merged.get(key));
            }
            for key in maps.unique_keys_map2.iter() {
                prop_assert_eq!(maps.map2.get(key), merged.get(key));
            }
            for key in maps.duplicate_keys.iter() {
                prop_assert_eq!(maps.map2.get(key), merged.get(key));
                prop_assert!(
                    warnings.contains(&Warning::Overriding(KeyPath::from_iter(["install", key]))),
                    "Expected a warning about overriding the package descriptor {key} in {warnings:?}"
                );
            }
        }

        // Ensures that the service descriptors unique to each manifest are present in the merged output,
        // and that where the two manifests overlap the higher priority manifest is present
        // in the merged output.
        #[test]
        fn merges_services_section(maps in btree_maps_overlapping_keys::<ServiceDescriptor>(1, 3)) {
            let services1 = Services {
                auto_start: None,
                service_map: maps.map1.clone(),
            };
            let services2 = Services {
                auto_start: None,
                service_map: maps.map2.clone(),
            };
            let (merged, warnings) = ShallowMerger::merge_services(&services1, &services2).unwrap();
            prop_assert_eq!(merged.auto_start, None);
            let merged = merged.inner();
            for key in maps.unique_keys_map1.iter() {
                prop_assert_eq!(maps.map1.get(key), merged.get(key));
            }
            for key in maps.unique_keys_map2.iter() {
                prop_assert_eq!(maps.map2.get(key), merged.get(key));
            }
            for key in maps.duplicate_keys.iter() {
                prop_assert_eq!(maps.map2.get(key), merged.get(key));
                prop_assert!(
                    warnings.contains(&Warning::Overriding(KeyPath::from_iter(["services", key]))),
                    "Expected a warning about overriding the service descriptor {key} in {warnings:?}"
                );
            }
        }

        // Ensures that the build descriptors unique to each manifest are present in the merged output,
        // and that where the two manifests overlap the higher priority manifest is present
        // in the merged output.
        #[test]
        fn merges_build_section(maps in btree_maps_overlapping_keys::<BuildDescriptor>(1, 3)) {
            let build1 = Build(maps.map1.clone());
            let build2 = Build(maps.map2.clone());
            let (merged, warnings) = ShallowMerger::merge_build(&build1, &build2).unwrap();
            let merged = merged.inner();
            for key in maps.unique_keys_map1.iter() {
                prop_assert_eq!(maps.map1.get(key), merged.get(key));
            }
            for key in maps.unique_keys_map2.iter() {
                prop_assert_eq!(maps.map2.get(key), merged.get(key));
            }
            for key in maps.duplicate_keys.iter() {
                prop_assert_eq!(maps.map2.get(key), merged.get(key));
                prop_assert!(
                    warnings.contains(&Warning::Overriding(KeyPath::from_iter(["build", key]))),
                    "Expected a warning about overriding the build descriptor {key} in {warnings:?}"
                );
            }
        }

        // Ensures that for any two manifests if they both have hooks, the merge joins them with a newline.
        // When one manifest has a hook and the other doesn't the hook that's present should be passed
        // straight through. on-activate joins low priority first; on-deactivate joins in reverse
        // (LIFO cleanup), high priority first.
        #[test]
        fn merges_hook_section(hook1 in any::<Option<Hook>>(), hook2 in any::<Option<Hook>>()) {
            let merged = ShallowMerger::merge_hook(hook1.as_ref(), hook2.as_ref()).unwrap();
            let hook1 = hook1.unwrap_or_default();
            let hook2 = hook2.unwrap_or_default();
            let expected_on_activate = match (hook1.on_activate, hook2.on_activate) {
                (Some(h1), Some(h2)) => Some(format!("{h1}\n{h2}")),
                (Some(h1), None) => Some(h1.clone()),
                (None, Some(h2)) => Some(h2.clone()),
                (None, None) => None,
            };
            let expected_on_deactivate = match (hook1.on_deactivate, hook2.on_deactivate) {
                (Some(h1), Some(h2)) => Some(format!("{h2}\n{h1}")),
                (Some(h1), None) => Some(h1.clone()),
                (None, Some(h2)) => Some(h2.clone()),
                (None, None) => None,
            };
            let merged = merged.unwrap_or_default();
            prop_assert_eq!(merged.on_activate, expected_on_activate);
            prop_assert_eq!(merged.on_deactivate, expected_on_deactivate);
        }

        // Ensures that two arbitrary options sections are deep merged with the exception of
        // `options.systems` and `options.allow.licenses` which should be shallow merged.
        #[test]
        fn merges_options_section(options1 in any::<Options>(), options2 in any::<Options>()) {
            let (merged, _warnings) = ShallowMerger::merge_options(&options1, &options2).unwrap();
            let systems = options2.systems.or(options1.systems);
            let licenses = if options2.allow.licenses.is_some() {
                options2.allow.licenses.clone()
            } else {
                options1.allow.licenses.clone()
            };
            let allow = Allows {
                unfree: options2.allow.unfree.or(options1.allow.unfree),
                broken: options2.allow.broken.or(options1.allow.broken),
                licenses
            };
            let semver = SemverOptions { allow_pre_releases: options2.semver.allow_pre_releases.or(options1.semver.allow_pre_releases) };
            let cuda_detection = options2.cuda_detection.or(options1.cuda_detection);
            let activate = ActivateOptions {
                mode: options2.activate.mode.or(options1.activate.mode),
                upgrade_notifications: options2.activate.upgrade_notifications.or(options1.activate.upgrade_notifications),
            };
            let stability = options2.stability.or(options1.stability);
            let expected = Options { systems, allow, semver, cuda_detection, activate, stability };
            prop_assert_eq!(merged, expected);
        }

        // Ensures that a merged config retains either user, giving precedence to the higher
        // priority config.
        #[test]
        fn containerize_cfg_shallow_merges_user(
            cfg_lp in any::<ContainerizeConfig>(),
            cfg_hp in any::<ContainerizeConfig>(),
        ) {
            let (merged, warnings) = deep_merge_optional_containerize_config(Some(&cfg_lp), Some(&cfg_hp));
            let merged = merged.unwrap();
            if cfg_hp.user.is_some() {
                prop_assert_eq!(&merged.user, &cfg_hp.user);
            } else {
                prop_assert_eq!(&merged.user, &cfg_lp.user);
            }
            if cfg_hp.user.is_some() && cfg_lp.user.is_some() {
                prop_assert!(
                    warnings.contains(&Warning::Overriding(KeyPath::from_iter(["containerize", "config", "user"]))),
                    "Expected a warning about overriding the user in {warnings:?}"
                );
            }
        }

        // Ensures that a merged config deep merges the exposed ports.
        #[test]
        fn containerize_cfg_deep_merges_ports(
            cfg_lp in any::<ContainerizeConfig>(),
            cfg_hp in any::<ContainerizeConfig>(),
        ) {
            let (merged, warnings) = deep_merge_optional_containerize_config(Some(&cfg_lp), Some(&cfg_hp));
            let merged = merged.unwrap();
            match (cfg_lp.exposed_ports, cfg_hp.exposed_ports) {
                (None, None) => prop_assert!(merged.exposed_ports.is_none()),
                (Some(lp), None) => {
                    prop_assert_eq!(merged.exposed_ports, Some(lp));
                }
                (None, Some(hp)) => {
                    prop_assert_eq!(merged.exposed_ports, Some(hp));
                }
                (Some(lp), Some(hp)) => {
                    prop_assert!(merged.exposed_ports.is_some());
                    let merged_ports = merged.exposed_ports.unwrap();
                    for port in merged_ports.iter() {
                        prop_assert!(hp.contains(port) || lp.contains(port));
                    }

                    // No warnings should be generated for extending the exposed ports.
                    for warning in warnings.iter() {
                        prop_assert_ne!(warning, &Warning::Overriding(KeyPath::from_iter(["containerize", "exposed-ports"])));
                    }

                }
            }
        }

        // Ensures that a merged config shallow merges the `cmd` since appending two
        // argument lists likely produces an invalid command.
        #[test]
        fn containerize_cfg_shallow_merges_cmd(
            cfg_lp in any::<ContainerizeConfig>(),
            cfg_hp in any::<ContainerizeConfig>(),
        ) {
            let (merged, warnings) = deep_merge_optional_containerize_config(Some(&cfg_lp), Some(&cfg_hp));
            let merged = merged.unwrap();
            if cfg_hp.cmd.is_some() {
                prop_assert_eq!(&merged.cmd, &cfg_hp.cmd);
            } else {
                prop_assert_eq!(&merged.cmd, &cfg_lp.cmd);
            }

            if cfg_hp.cmd.is_some() && cfg_lp.cmd.is_some() {
                prop_assert!(warnings.contains(&Warning::Overriding(KeyPath::from_iter(["containerize", "config", "cmd"]))), "Expected a warning about overriding the cmd in {warnings:?}");
            }
        }

        // Ensures that volumes are deep merged.
        #[test]
        fn containerize_cfg_deep_merges_volumes(
            cfg_lp in any::<ContainerizeConfig>(),
            cfg_hp in any::<ContainerizeConfig>(),
        ) {
            let (merged, warnings) = deep_merge_optional_containerize_config(Some(&cfg_lp), Some(&cfg_hp));
            let merged = merged.unwrap();
            match (cfg_lp.volumes, cfg_hp.volumes) {
                (None, None) => prop_assert!(merged.volumes.is_none()),
                (Some(lp), None) => {
                    prop_assert_eq!(merged.volumes, Some(lp));
                }
                (None, Some(hp)) => {
                    prop_assert_eq!(merged.volumes, Some(hp));
                }
                (Some(lp), Some(hp)) => {
                    prop_assert!(merged.volumes.is_some());
                    let merged_volumes = merged.volumes.unwrap();
                    for vol in merged_volumes.iter() {
                        prop_assert!(hp.contains(vol) || lp.contains(vol));
                    }
                }
            }

            // No warnings should be generated for extending the volumes set.
            for warning in warnings.iter() {
                prop_assert_ne!(warning, &Warning::Overriding(KeyPath::from_iter(["containerize", "volumes"])));
            }
        }

        // Ensures that a merged config retains a single working directory, preferably
        // the one from the higher priority config.
        #[test]
        fn containerize_cfg_shallow_merges_working_dir(
            cfg_lp in any::<ContainerizeConfig>(),
            cfg_hp in any::<ContainerizeConfig>(),
        ) {
            let (merged, warnings) = deep_merge_optional_containerize_config(Some(&cfg_lp), Some(&cfg_hp));
            let merged = merged.unwrap();
            if cfg_hp.working_dir.is_some() {
                prop_assert_eq!(&merged.working_dir, &cfg_hp.working_dir);
            } else {
                prop_assert_eq!(&merged.working_dir, &cfg_lp.working_dir);
            }

            if cfg_hp.working_dir.is_some() && cfg_lp.working_dir.is_some() {
                prop_assert!(
                    warnings.contains(&Warning::Overriding(KeyPath::from_iter(["containerize", "config", "working-dir"]))),
                    "Expected a warning about overriding the working dir in {warnings:?}"
                );
            }
        }

        // Ensures that the labels from a merged config are deep merged.
        #[test]
        fn containerize_cfg_deep_merges_labels(
            cfg_lp in any::<ContainerizeConfig>(),
            cfg_hp in any::<ContainerizeConfig>(),
        ) {
            let (merged, warnings) = deep_merge_optional_containerize_config(Some(&cfg_lp), Some(&cfg_hp));
            let merged = merged.unwrap();
            match (cfg_lp.labels, cfg_hp.labels) {
                (None, None) => prop_assert!(merged.labels.is_none()),
                (Some(lp), None) => {
                    prop_assert_eq!(merged.labels, Some(lp));
                }
                (None, Some(hp)) => {
                    prop_assert_eq!(merged.labels, Some(hp));
                }
                (Some(lp), Some(hp)) => {
                    prop_assert!(merged.labels.is_some());
                    let merged_labels = merged.labels.unwrap();
                    for key in merged_labels.keys() {
                        if hp.contains_key(key) {
                            prop_assert_eq!(merged_labels.get(key), hp.get(key));
                        } else {
                            prop_assert_eq!(merged_labels.get(key), lp.get(key));
                        }

                        if hp.contains_key(key) && lp.contains_key(key) {
                            prop_assert!(
                                warnings.contains(&Warning::Overriding(KeyPath::from_iter(["containerize", "config", "labels", key]))),
                                "Expected a warning about overriding the label {key} in {warnings:?}"
                            );
                        }
                    }
                }
            }
        }

        // Ensures that a single stop signal is retain in the merge.
        #[test]
        fn containerize_cfg_shallow_merges_stop_signal(
            cfg_lp in any::<ContainerizeConfig>(),
            cfg_hp in any::<ContainerizeConfig>(),
        ) {
            let (merged, warnings) = deep_merge_optional_containerize_config(Some(&cfg_lp), Some(&cfg_hp));
            let merged = merged.unwrap();
            if cfg_hp.stop_signal.is_some() {
                prop_assert_eq!(&merged.stop_signal, &cfg_hp.stop_signal);
            } else {
                prop_assert_eq!(&merged.stop_signal, &cfg_lp.stop_signal);
            }

            if cfg_hp.stop_signal.is_some() && cfg_lp.stop_signal.is_some() {
                prop_assert!(
                    warnings.contains(&Warning::Overriding(KeyPath::from_iter(["containerize", "config", "stop-signal"]))),
                    "Expected a warning about overriding the stop signal in {warnings:?}"
                );
            }
        }

        // This is essentially checking that the deep merge happens at all.
        // The details/correctness of the deep merge are verified by the
        // more focused tests above.
        #[test]
        fn containerize_deep_merges_config(
            cfg_lp in any::<ContainerizeConfig>(),
            cfg_hp in any::<ContainerizeConfig>()
        ) {
            let cont_lp = Containerize { config: Some(cfg_lp.clone())};
            let cont_hp = Containerize { config: Some(cfg_hp.clone())};
            let (maybe_merged, _warnings) = ShallowMerger::merge_containerize(Some(&cont_lp), Some(&cont_hp)).unwrap();
            prop_assert!(maybe_merged.is_some()); // They were both Some(_) to start out
            let merged_cont = maybe_merged.unwrap();
            prop_assert!(merged_cont.config.is_some());
            let merged_cfg = merged_cont.config.unwrap();
            let (expected_cfg, _) = deep_merge_optional_containerize_config(Some(&cfg_lp), Some(&cfg_hp));
            let expected_cfg = expected_cfg.unwrap();
            prop_assert_eq!(merged_cfg, expected_cfg);
        }
    }

    #[test]
    fn merge_services_auto_start_high_priority_some_true_overrides_low_priority_some_false() {
        let high = Services {
            auto_start: Some(true),
            service_map: Default::default(),
        };
        let low = Services {
            auto_start: Some(false),
            service_map: Default::default(),
        };
        let (merged, _) = ShallowMerger::merge_services(&low, &high).unwrap();
        assert_eq!(merged.auto_start, Some(true));
    }

    #[test]
    fn merge_services_auto_start_high_priority_some_false_overrides_low_priority_some_true() {
        let high = Services {
            auto_start: Some(false),
            service_map: Default::default(),
        };
        let low = Services {
            auto_start: Some(true),
            service_map: Default::default(),
        };
        let (merged, _) = ShallowMerger::merge_services(&low, &high).unwrap();
        assert_eq!(merged.auto_start, Some(false));
    }

    #[test]
    fn containerize_does_trivial_merge() {
        let (merged, _warnings) = ShallowMerger::merge_containerize(None, None).unwrap();
        assert_eq!(None, merged);

        let low_priority = Some(Containerize::default());
        let high_priority = None;
        let (merged, _warnings) =
            ShallowMerger::merge_containerize(low_priority.as_ref(), high_priority.as_ref())
                .unwrap();
        assert_eq!(low_priority, merged);

        let low_priority = None;
        let high_priority = Some(Containerize::default());
        let (merged, _warnings) =
            ShallowMerger::merge_containerize(low_priority.as_ref(), high_priority.as_ref())
                .unwrap();
        assert_eq!(high_priority, merged);
    }

    #[test]
    fn merges_profile_sections_both_some() {
        let low_priority = Some(Profile {
            common: Some("common1".to_string()),
            bash: Some("bash1".to_string()),
            zsh: Some("zsh1".to_string()),
            fish: Some("fish1".to_string()),
            tcsh: Some("tcsh1".to_string()),
            deactivate: None,
        });
        let high_priority = Some(Profile {
            common: Some("common2".to_string()),
            bash: Some("bash2".to_string()),
            zsh: Some("zsh2".to_string()),
            fish: Some("fish2".to_string()),
            tcsh: Some("tcsh2".to_string()),
            deactivate: None,
        });
        let expected = Some(Profile {
            common: Some("common1\ncommon2".to_string()),
            bash: Some("bash1\nbash2".to_string()),
            zsh: Some("zsh1\nzsh2".to_string()),
            fish: Some("fish1\nfish2".to_string()),
            tcsh: Some("tcsh1\ntcsh2".to_string()),
            deactivate: None,
        });
        let merged =
            ShallowMerger::merge_profile(low_priority.as_ref(), high_priority.as_ref()).unwrap();
        assert_eq!(merged, expected);
    }

    #[test]
    fn merges_profile_deactivate_runs_high_before_low() {
        let low_priority = Some(Profile {
            common: None,
            bash: None,
            zsh: None,
            fish: None,
            tcsh: None,
            deactivate: Some(ProfileDeactivate {
                common: Some("low_common".to_string()),
                bash: Some("low_bash".to_string()),
                zsh: Some("low_zsh".to_string()),
                fish: Some("low_fish".to_string()),
                tcsh: Some("low_tcsh".to_string()),
            }),
        });
        let high_priority = Some(Profile {
            common: None,
            bash: None,
            zsh: None,
            fish: None,
            tcsh: None,
            deactivate: Some(ProfileDeactivate {
                common: Some("high_common".to_string()),
                bash: Some("high_bash".to_string()),
                zsh: Some("high_zsh".to_string()),
                fish: Some("high_fish".to_string()),
                tcsh: Some("high_tcsh".to_string()),
            }),
        });
        let expected = Some(Profile {
            common: None,
            bash: None,
            zsh: None,
            fish: None,
            tcsh: None,
            // High runs first on teardown, then low — inverse of
            // activation, which appends low before high.
            deactivate: Some(ProfileDeactivate {
                common: Some("high_common\nlow_common".to_string()),
                bash: Some("high_bash\nlow_bash".to_string()),
                zsh: Some("high_zsh\nlow_zsh".to_string()),
                fish: Some("high_fish\nlow_fish".to_string()),
                tcsh: Some("high_tcsh\nlow_tcsh".to_string()),
            }),
        });
        let merged =
            ShallowMerger::merge_profile(low_priority.as_ref(), high_priority.as_ref()).unwrap();
        assert_eq!(merged, expected);
    }

    #[test]
    fn merges_profile_sections_only_low_priority() {
        let low_priority = Some(Profile {
            common: Some("common1".to_string()),
            bash: Some("bash1".to_string()),
            zsh: Some("zsh1".to_string()),
            fish: Some("fish1".to_string()),
            tcsh: Some("tcsh1".to_string()),
            deactivate: None,
        });
        let high_priority = Some(Profile::default());

        assert_eq!(
            ShallowMerger::merge_profile(low_priority.as_ref(), high_priority.as_ref()).unwrap(),
            low_priority
        );
        assert_eq!(
            ShallowMerger::merge_profile(low_priority.as_ref(), None).unwrap(),
            low_priority
        );
    }

    #[test]
    fn merges_profile_sections_only_high_priority() {
        let low_priority = Some(Profile::default());
        let high_priority = Some(Profile {
            common: Some("common2".to_string()),
            bash: Some("bash2".to_string()),
            zsh: Some("zsh2".to_string()),
            fish: Some("fish2".to_string()),
            tcsh: Some("tcsh2".to_string()),
            deactivate: None,
        });

        assert_eq!(
            ShallowMerger::merge_profile(low_priority.as_ref(), high_priority.as_ref()).unwrap(),
            high_priority,
        );
        assert_eq!(
            ShallowMerger::merge_profile(None, high_priority.as_ref()).unwrap(),
            high_priority,
        );
    }

    #[test]
    fn merges_profile_sections_both_inner_none() {
        assert_eq!(
            ShallowMerger::merge_profile(
                Some(Profile::default()).as_ref(),
                Some(Profile::default()).as_ref()
            )
            .unwrap(),
            Some(Profile::default()),
        );
    }

    #[test]
    fn merges_profile_sections_both_outer_none() {
        assert_eq!(ShallowMerger::merge_profile(None, None).unwrap(), None);
    }

    #[test]
    fn merges_plugins_section_disjoint_names_union() {
        let low_priority = Plugins(BTreeMap::from([(
            "plugin-a".to_string(),
            serde_json::json!({"TOKEN": "path/a"}),
        )]));
        let high_priority = Plugins(BTreeMap::from([(
            "plugin-b".to_string(),
            serde_json::json!({"TOKEN": "path/b"}),
        )]));

        let (merged, warnings) =
            ShallowMerger::merge_plugins(&low_priority, &high_priority).unwrap();

        assert_eq!(
            merged.inner(),
            &BTreeMap::from([
                (
                    "plugin-a".to_string(),
                    serde_json::json!({"TOKEN": "path/a"})
                ),
                (
                    "plugin-b".to_string(),
                    serde_json::json!({"TOKEN": "path/b"})
                ),
            ])
        );
        assert!(warnings.is_empty());
    }

    #[test]
    fn merges_plugins_section_overlapping_name_high_priority_wins_whole_table() {
        let low_priority = Plugins(BTreeMap::from([(
            "plugin-a".to_string(),
            serde_json::json!({"TOKEN": "low/path", "OTHER": "low/other"}),
        )]));
        let high_priority = Plugins(BTreeMap::from([(
            "plugin-a".to_string(),
            serde_json::json!({"TOKEN": "high/path"}),
        )]));

        let (merged, warnings) =
            ShallowMerger::merge_plugins(&low_priority, &high_priority).unwrap();

        // The whole low-priority table for "plugin-a" is replaced, not
        // merged key-by-key: "OTHER" does not survive.
        assert_eq!(
            merged.inner(),
            &BTreeMap::from([(
                "plugin-a".to_string(),
                serde_json::json!({"TOKEN": "high/path"}),
            )])
        );
        assert_eq!(warnings, vec![Warning::Overriding(KeyPath::from_iter([
            "plugins", "plugin-a"
        ]))]);
    }

    fn pkg_groups(groups: &[(&str, &str)]) -> PkgGroups {
        PkgGroups(
            groups
                .iter()
                .map(|(group, stability)| {
                    (group.to_string(), PkgGroup {
                        stability: Some(stability.to_string()),
                    })
                })
                .collect(),
        )
    }

    #[test]
    fn merges_pkg_groups_section_high_priority_wins() {
        let low_priority = pkg_groups(&[("legacy", "lts"), ("toplevel", "stable")]);
        let high_priority = pkg_groups(&[("toplevel", "staging")]);

        let (merged, warnings) =
            ShallowMerger::merge_pkg_groups(&low_priority, &high_priority).unwrap();

        assert_eq!(
            merged,
            pkg_groups(&[("legacy", "lts"), ("toplevel", "staging")])
        );
        assert_eq!(warnings, vec![Warning::Overriding(KeyPath::from_iter([
            "pkg-groups",
            "toplevel"
        ]))]);
    }

    #[test]
    fn merges_pkg_groups_section_identical_settings_dont_warn() {
        let low_priority = pkg_groups(&[("toplevel", "stable")]);
        let high_priority = pkg_groups(&[("toplevel", "stable")]);

        let (merged, warnings) =
            ShallowMerger::merge_pkg_groups(&low_priority, &high_priority).unwrap();

        assert_eq!(merged, pkg_groups(&[("toplevel", "stable")]));
        assert_eq!(warnings, vec![]);
    }

    /// A higher priority table for a pkg-group replaces the lower priority
    /// one as a whole, so a table without a stability unsets it.
    #[test]
    fn merges_pkg_groups_section_table_without_stability_unsets_it() {
        let low_priority = pkg_groups(&[("toplevel", "lts")]);
        let high_priority = PkgGroups(
            [("toplevel".to_string(), PkgGroup { stability: None })]
                .into_iter()
                .collect(),
        );

        let (merged, warnings) =
            ShallowMerger::merge_pkg_groups(&low_priority, &high_priority).unwrap();

        assert_eq!(merged, high_priority);
        assert_eq!(warnings, vec![Warning::Overriding(KeyPath::from_iter([
            "pkg-groups",
            "toplevel"
        ]))]);
    }

    #[test]
    fn description_composer_wins_when_both_set() {
        let result = ShallowMerger::merge_description(
            Some(&"included description".to_string()),
            Some(&"composer description".to_string()),
        );
        assert_eq!(result, Some("composer description".to_string()));
    }

    #[test]
    fn description_none_when_composer_has_none() {
        // An included env's description must never surface as a fallback.
        let result =
            ShallowMerger::merge_description(Some(&"included description".to_string()), None);
        assert_eq!(result, None);
    }
}
