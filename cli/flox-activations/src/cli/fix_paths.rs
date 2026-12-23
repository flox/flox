use std::collections::{HashSet, VecDeque};
use std::io::Write;
use std::path::PathBuf;

use clap::Args;
use shell_gen::{GenerateShell, SetVar, Shell};
use tracing::debug;

use super::{join_dir_list, separate_dir_list};
use crate::attach_diff::{FLOX_ENV_DIRS_ADD_SBIN_VAR, FLOX_ENV_DIRS_VAR};

#[derive(Debug, Args)]
pub struct FixPathsArgs {
    #[arg(help = "Which shell syntax to return.")]
    #[arg(short, long, value_name = "SHELL")]
    pub shell: String,
    #[arg(help = "The contents of FLOX_ENV_DIRS.")]
    #[arg(short, long, value_name = "STRING", env = FLOX_ENV_DIRS_VAR, hide_env_values = true)]
    pub env_dirs: String,
    #[arg(help = "The contents of _FLOX_ENV_DIRS_ADD_SBIN (which may be unset or empty).")]
    #[arg(long, value_name = "STRING", env = FLOX_ENV_DIRS_ADD_SBIN_VAR, hide_env_values = true, default_value = "")]
    pub sbin_dirs: String,
    #[arg(help = "The contents of PATH.")]
    #[arg(
        short,
        long,
        value_name = "STRING",
        env = "PATH",
        hide_env_values = true
    )]
    pub path: String,
    #[arg(help = "The contents of MANPATH.")]
    #[arg(
        short,
        long,
        value_name = "STRING",
        env = "MANPATH",
        hide_env_values = true
    )]
    pub manpath: String,
}

impl FixPathsArgs {
    pub fn handle_inner(&self, output: &mut impl Write) -> Result<(), anyhow::Error> {
        debug!(
            "Preparing to fix path vars, FLOX_ENV_DIRS={}",
            self.env_dirs
        );
        let new_path = fix_path_var(&self.env_dirs, &self.sbin_dirs, &self.path);
        let new_manpath = fix_manpath_var(&self.env_dirs, &self.manpath);
        let shell: Shell = self.shell.parse()?;
        SetVar::exported_no_expansion("PATH", &new_path).generate_with_newline(shell, output)?;
        SetVar::exported_no_expansion("MANPATH", &new_manpath)
            .generate_with_newline(shell, output)?;
        Ok(())
    }

    pub fn handle(&self) -> Result<(), anyhow::Error> {
        let mut stdout = std::io::stdout();
        self.handle_inner(&mut stdout)?;
        Ok(())
    }
}

/// Adds subdirectories of FLOX_ENV_DIRS to the front of the provided list
/// of directories.
/// If suffixes is empty, adds each dir in FLOX_ENV_DIRS directly.
/// Suffixes are expected *not* to contain a leading slash.
pub fn prepend_dirs_to_pathlike_var(
    flox_env_dirs: &[PathBuf],
    suffixes: &[impl AsRef<str>],
    existing_dirs: &[PathBuf],
) -> Vec<PathBuf> {
    let mut dir_set = HashSet::new();
    let mut dirs = VecDeque::new();
    // Directories at the front of the list have been activated most recently,
    // so their directories should go at the front of the list. However, if
    // we just iterate in the typical order and prepend those directories to
    // PATH, you'll get those directories in reverse order of activation, so
    // we iterate in reverse order while prepending.
    for dir in flox_env_dirs.iter().rev() {
        if suffixes.is_empty() {
            // If no suffixes, add the directory directly
            if dir_set.insert(dir.clone()) {
                dirs.push_front(dir.clone())
            }
        } else {
            for suffix in suffixes.iter().rev() {
                let new_dir = dir.join(suffix.as_ref());
                // Insert returns `true` if the value was _newly_ inserted
                if dir_set.insert(new_dir.clone()) {
                    dirs.push_front(new_dir)
                }
            }
        }
    }
    // This is an empty string caused by splitting on a leading ':' or by
    // splitting a '::' (as found in MANPATH). We don't want to dedup these.
    let empty = PathBuf::from("");

    // By populating the set with our Flox dirs first, we ensure that they'll
    // always be at the front of the dir list and subsequent copies will be
    // deduped.
    for existing_dir in existing_dirs.iter() {
        if existing_dir == &empty {
            dirs.push_back(empty.clone());
        }
        // Insert returns `true` if the value was _newly_ inserted
        else if dir_set.insert(existing_dir.clone()) {
            dirs.push_back(existing_dir.clone());
        }
    }

    dirs.into_iter().collect::<Vec<_>>()
}

/// Calculate the new PATH variable from FLOX_ENV_DIRS and the existing PATH.
///
/// Every environment gets its `bin` directory on PATH. An environment's `sbin`
/// directory is only added if the environment is listed in
/// `_FLOX_ENV_DIRS_ADD_SBIN` (i.e. it was activated with
/// `flox activate --add-sbin`).
pub fn fix_path_var(flox_env_dirs_var: &str, sbin_dirs_var: &str, path_var: &str) -> String {
    let path_dirs = separate_dir_list(path_var);
    let flox_env_dirs = separate_dir_list(flox_env_dirs_var);
    let sbin_dirs: HashSet<PathBuf> = separate_dir_list(sbin_dirs_var).into_iter().collect();
    let expanded_dirs = flox_env_dirs
        .iter()
        .flat_map(|dir| {
            if sbin_dirs.contains(dir) {
                vec![dir.join("bin"), dir.join("sbin")]
            } else {
                vec![dir.join("bin")]
            }
        })
        .collect::<Vec<_>>();
    let fixed_path_dirs = prepend_dirs_to_pathlike_var(&expanded_dirs, &[] as &[&str], &path_dirs);
    join_dir_list(fixed_path_dirs)
}

/// Calculate the new man(1) search path from FLOX_ENV_DIRS and the existing MANPATH.
///
/// Note that we *always* add a trailing ':' to MANPATH because the search path
/// for man pages is complicated.
///
/// Depending on whether leading/trailing ':' characters are present in MANPATH,
/// you get different behavior. Let "STD" be the standard search path.
/// ex.) (leading) MANPATH=":foo" -> search path is "STD:foo"
/// ex.) (trailing) MANPATH="foo:" -> search path is "foo:STD"
/// ex.) (two consecutive) MANPATH="foo::bar" -> search path is "foo:STD:bar"
/// ex.) (not leading or trailing) MANPATH="foo" -> search path is "foo"
///
/// So, we always put a trailing ':' in MANPATH so that man pages from the
/// active environments take precedence without *removing* the standard
/// search path.
pub fn fix_manpath_var(flox_env_dirs_var: &str, manpath_var: &str) -> String {
    let has_leading_colon = manpath_var.starts_with(':');
    let has_double_colon = manpath_var.contains("::");
    let has_trailing_colon = manpath_var.ends_with(':');
    let manpath_dirs = separate_dir_list(manpath_var);
    let flox_env_dirs = separate_dir_list(flox_env_dirs_var);
    let suffixes = ["share/man"];
    let fixed_manpath_dirs = prepend_dirs_to_pathlike_var(&flox_env_dirs, &suffixes, &manpath_dirs);
    let mut joined = join_dir_list(fixed_manpath_dirs);
    if !(has_leading_colon || has_trailing_colon || has_double_colon) {
        joined.push(':');
    }
    joined
}

#[cfg(test)]
mod test {
    use std::io::BufRead;
    use std::str::FromStr;

    use super::*;

    #[test]
    fn appends_suffixes() {
        let suffixes = ["suffix"];
        let flox_env_dirs = [PathBuf::from_str("/flox_env").unwrap()];
        let path_dirs = [
            PathBuf::from_str("/path1").unwrap(),
            PathBuf::from_str("/path2").unwrap(),
        ];
        let new_dirs = prepend_dirs_to_pathlike_var(&flox_env_dirs, &suffixes, &path_dirs);
        assert_eq!(new_dirs[0], PathBuf::from_str("/flox_env/suffix").unwrap());
    }

    #[test]
    fn flox_envs_added_in_order() {
        let suffixes = ["suffix"];
        let flox_env_dirs = [
            PathBuf::from_str("/flox_env1").unwrap(),
            PathBuf::from_str("/flox_env2").unwrap(),
        ];
        let path_dirs = [
            PathBuf::from_str("/path1").unwrap(),
            PathBuf::from_str("/path2").unwrap(),
        ];
        let new_dirs = prepend_dirs_to_pathlike_var(&flox_env_dirs, &suffixes, &path_dirs);
        assert_eq!(new_dirs, vec![
            PathBuf::from_str("/flox_env1/suffix").unwrap(),
            PathBuf::from_str("/flox_env2/suffix").unwrap(),
            PathBuf::from_str("/path1").unwrap(),
            PathBuf::from_str("/path2").unwrap(),
        ]);
    }

    #[test]
    fn duplicate_paths_removed() {
        let suffixes = ["suffix"];
        let flox_env_dirs = [
            PathBuf::from_str("/flox_env1").unwrap(),
            PathBuf::from_str("/flox_env1").unwrap(),
            PathBuf::from_str("/flox_env2").unwrap(),
            PathBuf::from_str("/flox_env2").unwrap(),
        ];
        let path_dirs = [
            PathBuf::from_str("/path1").unwrap(),
            PathBuf::from_str("/path1").unwrap(),
            PathBuf::from_str("/path2").unwrap(),
            PathBuf::from_str("/path2").unwrap(),
        ];
        let new_dirs = prepend_dirs_to_pathlike_var(&flox_env_dirs, &suffixes, &path_dirs);
        assert_eq!(new_dirs, vec![
            PathBuf::from_str("/flox_env1/suffix").unwrap(),
            PathBuf::from_str("/flox_env2/suffix").unwrap(),
            PathBuf::from_str("/path1").unwrap(),
            PathBuf::from_str("/path2").unwrap(),
        ]);
    }

    #[test]
    fn manpath_without_trailing_colon_gets_trailing_colon() {
        let env_dirs = "/foo:/bar";
        let manpath = "/baz:/qux";
        let new_manpath = fix_manpath_var(env_dirs, manpath);
        assert_eq!("/foo/share/man:/bar/share/man:/baz:/qux:", new_manpath);
    }

    #[test]
    fn manpath_with_trailing_colon_doesnt_get_new_trailing_colon() {
        let env_dirs = "/foo:/bar";
        let manpath = "/baz:/qux:";
        let new_manpath = fix_manpath_var(env_dirs, manpath);
        assert_eq!("/foo/share/man:/bar/share/man:/baz:/qux:", new_manpath);
    }

    #[test]
    fn manpath_double_colon_is_preserved() {
        // Note: this checks that the double colon is preserved _and_ that a
        //       trailing colon isn't added if the double colon exists
        let env_dirs = "/foo:/bar";
        let manpath = "/baz::/qux";
        let new_manpath = fix_manpath_var(env_dirs, manpath);
        assert_eq!("/foo/share/man:/bar/share/man:/baz::/qux", new_manpath);
    }

    #[test]
    fn manpath_with_leading_colon_gets_two_colons() {
        let env_dirs = "/foo:/bar";
        let manpath = ":/baz:/qux";
        let new_manpath = fix_manpath_var(env_dirs, manpath);
        assert_eq!("/foo/share/man:/bar/share/man::/baz:/qux", new_manpath);
    }

    // The output is evaluated by the shell, and the env dirs contain the
    // project's directory name.
    #[test]
    fn output_does_not_expand_paths() {
        let args = FixPathsArgs {
            shell: "bash".to_string(),
            env_dirs: "/x$(touch pwned)".to_string(),
            sbin_dirs: String::new(),
            path: "/bin".to_string(),
            manpath: "/man:".to_string(),
        };
        let mut buf = Vec::new();
        args.handle_inner(&mut buf).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&buf),
            "export PATH='/x$(touch pwned)/bin:/bin';\nexport MANPATH='/x$(touch pwned)/share/man:/man:';\n"
        );
    }

    #[test]
    fn lines_have_trailing_semicolons() {
        let shells = ["bash", "zsh", "fish", "tcsh"];
        let env_dirs = "/env1:/env2";
        let path = "/foo:/bar";
        let manpath = "/baz:/qux";
        for shell in shells.iter() {
            let mut buf = vec![];
            FixPathsArgs {
                shell: shell.to_string(),
                env_dirs: env_dirs.to_string(),
                sbin_dirs: String::new(),
                path: path.to_string(),
                manpath: manpath.to_string(),
            }
            .handle_inner(&mut buf)
            .unwrap();
            for line in buf.lines() {
                assert!(line.unwrap().ends_with(';'));
            }
        }
    }

    #[test]
    fn flox_envs_moved_to_front() {
        let env_dirs = "/flox_env1";
        let path = "/path1:/flox_env1/bin";
        let fixed = fix_path_var(env_dirs, "", path);
        assert_eq!(fixed, "/flox_env1/bin:/path1");
    }

    #[test]
    fn sbin_excluded_by_default() {
        let env_dirs = "/env1:/env2";
        let path = "/foo:/bar";
        let fixed = fix_path_var(env_dirs, "", path);
        assert_eq!(fixed, "/env1/bin:/env2/bin:/foo:/bar");
    }

    #[test]
    fn sbin_included_for_enabled_dirs() {
        let env_dirs = "/env1:/env2";
        let path = "/foo:/bar";
        let fixed = fix_path_var(env_dirs, "/env1:/env2", path);
        assert_eq!(fixed, "/env1/bin:/env1/sbin:/env2/bin:/env2/sbin:/foo:/bar");
    }

    #[test]
    fn sbin_only_for_enabled_dirs_when_mixed() {
        let env_dirs = "/env1:/env2";
        let path = "/foo:/bar";
        let fixed = fix_path_var(env_dirs, "/env2", path);
        assert_eq!(fixed, "/env1/bin:/env2/bin:/env2/sbin:/foo:/bar");
    }

    #[test]
    fn existing_sbin_entries_are_preserved() {
        // fix-paths never removes entries from an existing PATH, so an sbin
        // entry added by an earlier activation survives even when sbin is
        // disabled for the environment.
        let env_dirs = "/env1";
        let path = "/env1/bin:/env1/sbin:/foo";
        let fixed = fix_path_var(env_dirs, "", path);
        assert_eq!(fixed, "/env1/bin:/env1/sbin:/foo");
    }

    #[test]
    fn handles_empty_sbin_dirs_sentinel() {
        let env_dirs = "/env1";
        let path = "/foo";
        let fixed = fix_path_var(env_dirs, "empty", path);
        assert_eq!(fixed, "/env1/bin:/foo");
    }

    #[test]
    fn handles_blank_manpath() {
        let env_dirs = "/env1:/env2";
        let manpath = "";
        let fixed = fix_manpath_var(env_dirs, manpath);
        assert_eq!(fixed, "/env1/share/man:/env2/share/man:");
    }

    #[test]
    fn handles_empty_manpath() {
        let env_dirs = "/env1:/env2";
        let manpath = "empty";
        let fixed = fix_manpath_var(env_dirs, manpath);
        assert_eq!(fixed, "/env1/share/man:/env2/share/man:");
    }

    #[test]
    fn fixing_paths_is_idempotent() {
        let env_dirs = "/env1:/env2";
        let sbin_dirs = "/env2";
        let path = "/foo:/bar";
        let manpath = "/baz:/qux";
        let fixed_path = fix_path_var(env_dirs, sbin_dirs, path);
        let fixed_manpath = fix_manpath_var(env_dirs, manpath);
        let fixed_path_again = fix_path_var(env_dirs, sbin_dirs, &fixed_path);
        let fixed_manpath_again = fix_manpath_var(env_dirs, &fixed_manpath);
        assert_eq!(fixed_path, fixed_path_again);
        assert_eq!(fixed_manpath, fixed_manpath_again);
    }
}
