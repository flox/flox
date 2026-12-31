use std::borrow::Cow;
use std::fmt::Display;
use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("Unsupported shell '{}'", .0)]
    UnsupportedShell(String),
    #[error(transparent)]
    IO(#[from] std::io::Error),
}

/// ShellWithPath represents a shell along with a PathBuf used to run it,
/// although the PathBuf may or may not be absolute
#[derive(Debug, PartialEq, Clone, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellWithPath {
    Bash(PathBuf),
    Fish(PathBuf),
    Tcsh(PathBuf),
    Zsh(PathBuf),
}

impl TryFrom<&Path> for ShellWithPath {
    type Error = Error;

    fn try_from(value: &Path) -> std::prelude::v1::Result<Self, Self::Error> {
        match value.file_name() {
            Some(name) if name == "bash" => Ok(ShellWithPath::Bash(value.to_owned())),
            Some(name) if name == "fish" => Ok(ShellWithPath::Fish(value.to_owned())),
            Some(name) if name == "tcsh" => Ok(ShellWithPath::Tcsh(value.to_owned())),
            Some(name) if name == "zsh" => Ok(ShellWithPath::Zsh(value.to_owned())),
            _ => Err(Error::UnsupportedShell(value.to_string_lossy().to_string())),
        }
    }
}

impl Display for ShellWithPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ShellWithPath::Bash(_) => write!(f, "bash"),
            ShellWithPath::Fish(_) => write!(f, "fish"),
            ShellWithPath::Tcsh(_) => write!(f, "tcsh"),
            ShellWithPath::Zsh(_) => write!(f, "zsh"),
        }
    }
}

impl ShellWithPath {
    /// Get the path to the shell executable
    pub fn exe_path(&self) -> &Path {
        match self {
            ShellWithPath::Bash(path) => path,
            ShellWithPath::Fish(path) => path,
            ShellWithPath::Tcsh(path) => path,
            ShellWithPath::Zsh(path) => path,
        }
    }

    /// Get the name of the shell rather than the path to the executable
    pub fn name(&self) -> &str {
        match self {
            ShellWithPath::Bash(_) => "bash",
            ShellWithPath::Fish(_) => "fish",
            ShellWithPath::Tcsh(_) => "tcsh",
            ShellWithPath::Zsh(_) => "zsh",
        }
    }
}

/// The shells that we support generating code for
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    Zsh,
    Tcsh,
    Fish,
}

impl std::str::FromStr for Shell {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "bash" => Ok(Self::Bash),
            "zsh" => Ok(Self::Zsh),
            "tcsh" => Ok(Self::Tcsh),
            "fish" => Ok(Self::Fish),
            _ => Err(Error::UnsupportedShell(s.to_string())),
        }
    }
}

impl From<ShellWithPath> for Shell {
    fn from(value: ShellWithPath) -> Self {
        match value {
            ShellWithPath::Bash(_) => Shell::Bash,
            ShellWithPath::Fish(_) => Shell::Fish,
            ShellWithPath::Tcsh(_) => Shell::Tcsh,
            ShellWithPath::Zsh(_) => Shell::Zsh,
        }
    }
}

impl From<Shell> for ShellWithPath {
    /// Build a [ShellWithPath] from a bare [Shell], using the shell's name as
    /// the (non-absolute) executable path. Useful when only the shell kind is
    /// known (e.g. from a `--shell` argument) and the absolute path isn't
    /// needed.
    fn from(value: Shell) -> Self {
        let path = PathBuf::from(value.to_string());
        match value {
            Shell::Bash => ShellWithPath::Bash(path),
            Shell::Zsh => ShellWithPath::Zsh(path),
            Shell::Tcsh => ShellWithPath::Tcsh(path),
            Shell::Fish => ShellWithPath::Fish(path),
        }
    }
}

impl Display for Shell {
    // This trait requires `fmt` with this exact signature.
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        match self {
            Self::Bash => write!(f, "bash"),
            Self::Zsh => write!(f, "zsh"),
            Self::Tcsh => write!(f, "tcsh"),
            Self::Fish => write!(f, "fish"),
        }
    }
}

impl Shell {
    /// Quote `value` as a single word.
    ///
    /// `shell_escape` writes for POSIX shells, where a backslash inside single
    /// quotes is literal. fish reads `\\` and `\'` there as escapes, so a
    /// backslash before a quote would end the quoted string early.
    pub fn quote<'a>(&self, value: Cow<'a, str>) -> Cow<'a, str> {
        match self {
            Self::Fish if value.contains('\\') => {
                let escaped = value.replace('\\', r"\\").replace('\'', r"\'");
                Cow::Owned(format!("'{escaped}'"))
            },
            _ => shell_escape::escape(value),
        }
    }

    /// Set a shell variable that is not exported
    pub fn set_var_not_exported(&self, var: &str, value: &str) -> String {
        let escaped_value = self.quote(Cow::Borrowed(value));
        match self {
            Self::Bash => format!("{var}={escaped_value};"),
            Self::Fish => format!("set -g {var} {escaped_value};"),
            Self::Tcsh => format!("set {var} = {escaped_value};"),
            Self::Zsh => format!("typeset -g {var}={escaped_value};"),
        }
    }

    /// The variable a shell uses to refer to its own PID
    pub fn self_pid_var(&self) -> &'static str {
        match self {
            Self::Bash => "$$",
            Self::Fish => "$fish_pid",
            Self::Tcsh => "$$",
            Self::Zsh => "$$",
        }
    }
}

pub trait GenerateShell {
    fn generate(&self, shell: Shell, writer: &mut impl Write) -> Result<(), Error>;
    fn to_stmt(&self) -> Statement;

    fn generate_with_newline(&self, shell: Shell, writer: &mut impl Write) -> Result<(), Error> {
        self.generate(shell, writer)?;
        writer.write_all("\n".as_bytes())?;
        Ok(())
    }
}

#[derive(Debug, Clone)]
pub struct SetVar {
    exported: bool,
    allow_expansion: bool,
    name: String,
    value: String,
}

impl SetVar {
    pub fn exported_no_expansion(name: impl AsRef<str>, value: impl AsRef<str>) -> Self {
        Self {
            exported: true,
            allow_expansion: false,
            name: name.as_ref().to_string(),
            value: value.as_ref().to_string(),
        }
    }

    pub fn exported_with_expansion(name: impl AsRef<str>, value: impl AsRef<str>) -> Self {
        Self {
            exported: true,
            allow_expansion: true,
            name: name.as_ref().to_string(),
            value: value.as_ref().to_string(),
        }
    }

    pub fn not_exported_no_expansion(name: impl AsRef<str>, value: impl AsRef<str>) -> Self {
        Self {
            exported: false,
            allow_expansion: false,
            name: name.as_ref().to_string(),
            value: value.as_ref().to_string(),
        }
    }

    pub fn not_exported_with_expansion(name: impl AsRef<str>, value: impl AsRef<str>) -> Self {
        Self {
            exported: false,
            allow_expansion: true,
            name: name.as_ref().to_string(),
            value: value.as_ref().to_string(),
        }
    }

    pub fn unset(&self) -> UnsetVar {
        UnsetVar {
            name: self.name.clone(),
            exported: self.exported,
        }
    }
}

impl GenerateShell for SetVar {
    fn generate(&self, shell: Shell, writer: &mut impl Write) -> Result<(), Error> {
        let escaped_value = shell.quote(Cow::Borrowed(&self.value));
        match (shell, self.exported, self.allow_expansion) {
            (Shell::Bash, true, true) => {
                write!(writer, "export {}=\"{}\";", self.name, self.value)?;
            },
            (Shell::Bash, true, false) => {
                write!(writer, "export {}={};", self.name, escaped_value)?;
            },
            (Shell::Bash, false, true) => {
                write!(writer, "{}=\"{}\";", self.name, self.value)?;
            },
            (Shell::Bash, false, false) => {
                write!(writer, "{}={};", self.name, escaped_value)?;
            },
            (Shell::Zsh, true, true) => {
                write!(writer, "export {}=\"{}\";", self.name, self.value)?;
            },
            (Shell::Zsh, true, false) => {
                write!(writer, "export {}={};", self.name, escaped_value)?;
            },
            (Shell::Zsh, false, true) => {
                write!(writer, "typeset -g {}=\"{}\";", self.name, self.value)?;
            },
            (Shell::Zsh, false, false) => {
                write!(writer, "typeset -g {}={};", self.name, escaped_value)?;
            },
            (Shell::Tcsh, true, true) => {
                write!(writer, "setenv {} \"{}\";", self.name, self.value)?;
            },
            (Shell::Tcsh, true, false) => {
                write!(writer, "setenv {} {};", self.name, escaped_value)?;
            },
            (Shell::Tcsh, false, true) => {
                write!(writer, "set {} = \"{}\";", self.name, self.value)?;
            },
            (Shell::Tcsh, false, false) => {
                write!(writer, "set {} = {};", self.name, escaped_value)?;
            },
            (Shell::Fish, true, true) => {
                write!(writer, "set -gx {} \"{}\";", self.name, self.value)?;
            },
            (Shell::Fish, true, false) => {
                write!(writer, "set -gx {} {};", self.name, escaped_value)?;
            },
            (Shell::Fish, false, true) => {
                write!(writer, "set -g {} \"{}\";", self.name, self.value)?;
            },
            (Shell::Fish, false, false) => {
                write!(writer, "set -g {} {};", self.name, escaped_value)?;
            },
        }
        Ok(())
    }

    fn to_stmt(&self) -> Statement {
        Statement::SetVar(self.clone())
    }
}

/// Unsetting a variable needs to know whether it was exported because of
/// tcsh: unlike bash, zsh, and fish — which keep one variable namespace and
/// clear it with one builtin — tcsh keeps environment variables and shell
/// variables in separate namespaces with separate builtins, and each builtin
/// silently ignores the other kind. `unsetenv` on a `set` shell variable (or
/// `unset` on a `setenv` environment variable) leaves it in place, so
/// emitting the wrong one produces a script that appears to run clean but
/// leaks the variable.
#[derive(Debug, Clone)]
pub struct UnsetVar {
    name: String,
    exported: bool,
}

impl UnsetVar {
    /// Unset an exported (environment) variable, as set by
    /// [`SetVar::exported_no_expansion`] and friends: `unsetenv` in tcsh.
    pub fn new(name: impl AsRef<str>) -> Self {
        Self {
            name: name.as_ref().to_string(),
            exported: true,
        }
    }

    /// Unset a shell (non-exported) variable, as set by
    /// [`SetVar::not_exported_no_expansion`] and friends: `unset` in tcsh.
    pub fn not_exported(name: impl AsRef<str>) -> Self {
        Self {
            name: name.as_ref().to_string(),
            exported: false,
        }
    }
}

impl GenerateShell for UnsetVar {
    fn generate(&self, shell: Shell, writer: &mut impl Write) -> Result<(), Error> {
        match (shell, self.exported) {
            (Shell::Bash | Shell::Zsh, _) => {
                write!(writer, "unset {};", self.name)?;
            },
            (Shell::Tcsh, true) => {
                write!(writer, "unsetenv {};", self.name)?;
            },
            (Shell::Tcsh, false) => {
                write!(writer, "unset {};", self.name)?;
            },
            (Shell::Fish, _) => {
                write!(writer, "set -e {};", self.name)?;
            },
        }
        Ok(())
    }

    fn to_stmt(&self) -> Statement {
        Statement::UnsetVar(self.clone())
    }
}

#[derive(Debug, Clone)]
pub struct Source {
    path: PathBuf,
}

impl Source {
    pub fn new(path: impl AsRef<Path>) -> Self {
        Self {
            path: path.as_ref().to_path_buf(),
        }
    }
}

impl GenerateShell for Source {
    fn generate(&self, shell: Shell, writer: &mut impl Write) -> Result<(), Error> {
        let escaped_path = shell.quote(self.path.to_string_lossy());
        write!(writer, "source {};", escaped_path)?;
        Ok(())
    }

    fn to_stmt(&self) -> Statement {
        Statement::Source(self.clone())
    }
}

// So you can use the `generate` method on literal strings e.g. for things
// that aren't variable exports or sourcing files.
impl<T: AsRef<str>> GenerateShell for T {
    fn generate(&self, _shell: Shell, writer: &mut impl Write) -> Result<(), Error> {
        write!(writer, "{}", self.as_ref()).map_err(Error::IO)?;
        Ok(())
    }

    fn to_stmt(&self) -> Statement {
        Statement::Literal(self.as_ref().to_string())
    }
}

#[derive(Debug, Clone)]
pub enum Statement {
    SetVar(SetVar),
    UnsetVar(UnsetVar),
    Source(Source),
    Literal(String),
}

impl GenerateShell for Statement {
    fn generate(&self, shell: Shell, writer: &mut impl Write) -> Result<(), Error> {
        match self {
            Statement::SetVar(var) => var.generate(shell, writer),
            Statement::UnsetVar(var) => var.generate(shell, writer),
            Statement::Source(source) => source.generate(shell, writer),
            Statement::Literal(s) => s.generate(shell, writer),
        }
    }

    fn to_stmt(&self) -> Statement {
        // lol
        self.clone()
    }
}

pub fn set_unexported_unexpanded(name: impl AsRef<str>, value: impl AsRef<str>) -> Statement {
    SetVar::not_exported_no_expansion(name, value).to_stmt()
}

pub fn set_unexported_expanded(name: impl AsRef<str>, value: impl AsRef<str>) -> Statement {
    SetVar::not_exported_with_expansion(name, value).to_stmt()
}

pub fn source_file(path: impl AsRef<Path>) -> Statement {
    Source::new(path).to_stmt()
}

pub fn literal(s: impl AsRef<str>) -> Statement {
    Statement::Literal(s.as_ref().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_escapes_backslashes_for_fish_only() {
        let value = r"/a\';touch pwned;#";
        let quoted = [Shell::Bash, Shell::Zsh, Shell::Tcsh, Shell::Fish]
            .map(|shell| shell.quote(Cow::Borrowed(value)).into_owned());
        assert_eq!(quoted, [
            r"'/a\'\'';touch pwned;#'",
            r"'/a\'\'';touch pwned;#'",
            r"'/a\'\'';touch pwned;#'",
            r"'/a\\\';touch pwned;#'",
        ]);
    }

    #[test]
    fn quote_escapes_bangs_outside_single_quotes() {
        let quoted = [Shell::Bash, Shell::Zsh, Shell::Tcsh, Shell::Fish]
            .map(|shell| shell.quote(Cow::Borrowed("/a'b!c")).into_owned());
        assert_eq!(quoted, [
            r"'/a'\''b'\!'c'",
            r"'/a'\''b'\!'c'",
            r"'/a'\''b'\!'c'",
            r"'/a'\''b'\!'c'",
        ]);
        assert_eq!(Shell::Tcsh.quote(Cow::Borrowed("/a!b")), r"'/a'\!'b'");
    }
}
