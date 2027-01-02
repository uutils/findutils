// Copyright 2017 Google Inc.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

use std::borrow::Cow;
use std::cell::RefCell;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::Command;

use uucore::error::strip_errno;

use super::{Matcher, MatcherIO, WalkEntry};

enum Arg {
    FileArg(Vec<OsString>),
    LiteralArg(OsString),
}

fn parse_arg(s: &str) -> Arg {
    let parts = s.split("{}").collect::<Vec<_>>();
    if parts.len() == 1 {
        Arg::LiteralArg(OsString::from(s))
    } else {
        Arg::FileArg(parts.iter().map(OsString::from).collect())
    }
}

/// Working directory and replacement for `{}` in `-exec` and `-execdir`.
fn command_path(entry: &WalkEntry, in_parent: bool) -> (Option<&Path>, Cow<'_, Path>) {
    if !in_parent {
        return (None, Cow::Borrowed(entry.path()));
    }

    let (parent, name) = entry.parent_and_name();
    // A bare file name has an empty parent. Leave the command in the current directory.
    let dir = (!parent.as_os_str().is_empty()).then_some(parent);
    (dir, Cow::Owned(Path::new(".").join(name)))
}

/// Report that `executable` could not be run, in the same form as GNU find.
fn report_run_error(executable: &str, error: &std::io::Error, matcher_io: &mut MatcherIO) {
    matcher_io.report(format_args!(
        "{}: '{executable}': {}",
        crate::find::program_name(),
        strip_errno(error)
    ));
}

#[cfg(unix)]
fn execdir_access_error(dir: &Path) -> Option<std::io::Error> {
    nix::unistd::access(dir, nix::unistd::AccessFlags::X_OK)
        .err()
        .map(|error| std::io::Error::from_raw_os_error(error as i32))
}

/// Reject a relative `$PATH` entry, which GNU find refuses for
/// `-execdir`/`-okdir` since they run the command from the scanned directory.
pub fn check_path_for_relative_entries(action: &str) -> Result<(), Box<dyn Error>> {
    match std::env::var_os("PATH") {
        Some(path) => check_path_entries(&path, action),
        None => Ok(()),
    }
}

fn check_path_entries(path: &OsStr, action: &str) -> Result<(), Box<dyn Error>> {
    for entry in crate::split_paths(path) {
        if entry.as_os_str().is_empty() || entry == Path::new(".") {
            return Err(From::from(format!(
                "The current directory is included in the PATH environment variable, \
                 which is insecure in combination with the {action} action of find.  \
                 Please remove the current directory from your $PATH (that is, remove \
                 \".\", doubled colons, or leading or trailing colons)"
            )));
        }
        if entry.is_relative() {
            return Err(From::from(format!(
                "The relative path '{}' is included in the PATH environment variable, \
                 which is insecure in combination with the {action} action of find.  \
                 Please remove that entry from $PATH",
                entry.display()
            )));
        }
    }
    Ok(())
}

pub struct SingleExecMatcher {
    executable: Arg,
    args: Vec<Arg>,
    exec_in_parent_dir: bool,
    interactive: bool,
}

impl SingleExecMatcher {
    pub fn new(
        executable: &str,
        args: &[&str],
        exec_in_parent_dir: bool,
    ) -> Result<Self, Box<dyn Error>> {
        Ok(Self::new_impl(executable, args, exec_in_parent_dir, false))
    }

    pub fn new_interactive(
        executable: &str,
        args: &[&str],
        exec_in_parent_dir: bool,
    ) -> Result<Self, Box<dyn Error>> {
        Ok(Self::new_impl(executable, args, exec_in_parent_dir, true))
    }

    fn new_impl(
        executable: &str,
        args: &[&str],
        exec_in_parent_dir: bool,
        interactive: bool,
    ) -> Self {
        let transformed_args = args.iter().map(|&a| parse_arg(a)).collect();

        Self {
            executable: parse_arg(executable),
            args: transformed_args,
            exec_in_parent_dir,
            interactive,
        }
    }
}

impl Matcher for SingleExecMatcher {
    fn matches(&self, file_info: &WalkEntry, matcher_io: &mut MatcherIO) -> bool {
        // Before the prompt, and before anything the command prints.
        if !matcher_io.flush_output() {
            return false;
        }
        let (dir, path_to_file) = command_path(file_info, self.exec_in_parent_dir);

        let resolved_executable = match self.executable {
            Arg::LiteralArg(ref a) => a.clone(),
            Arg::FileArg(ref parts) => parts.join(path_to_file.as_os_str()),
        };

        if self.interactive {
            // GNU find prints a fixed, abbreviated prompt of the form
            // "< executable ... pathname > ? ".  It does not render the
            // substituted argument list, and always shows the full path of
            // the entry being processed (even for -okdir, whose command runs
            // with the "./basename" form).
            let prompt = format!(
                "< {} ... {} > ? ",
                resolved_executable.to_string_lossy(),
                file_info.path().to_string_lossy()
            );

            if !matcher_io.confirm(&prompt) {
                return false;
            }
        }

        let mut command = Command::new(&resolved_executable);

        for arg in &self.args {
            match *arg {
                Arg::LiteralArg(ref a) => command.arg(a.as_os_str()),
                Arg::FileArg(ref parts) => command.arg(parts.join(path_to_file.as_os_str())),
            };
        }
        if let Some(dir) = dir {
            #[cfg(unix)]
            if let Some(error) = execdir_access_error(dir) {
                matcher_io.report(format_args!(
                    "find: cannot enter directory '{}' to run command on '{}': {}",
                    dir.display(),
                    path_to_file.display(),
                    strip_errno(&error)
                ));
                matcher_io.set_exit_code(1);
                return false;
            }
            command.current_dir(dir);
        }
        match command.status() {
            Ok(status) => status.success(),
            Err(e) => {
                report_run_error(&resolved_executable.to_string_lossy(), &e, matcher_io);
                false
            }
        }
    }

    fn has_side_effects(&self) -> bool {
        true
    }
}

pub struct MultiExecMatcher {
    executable: String,
    args: Vec<OsString>,
    exec_in_parent_dir: bool,
    /// Command to build while matching.
    command: RefCell<Option<argmax::Command>>,
}

impl MultiExecMatcher {
    pub fn new(
        executable: &str,
        args: &[&str],
        exec_in_parent_dir: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let transformed_args = args.iter().map(OsString::from).collect();

        Ok(Self {
            executable: executable.to_string(),
            args: transformed_args,
            exec_in_parent_dir,
            command: RefCell::new(None),
        })
    }

    fn new_command(&self, dir: Option<&Path>, first: &OsStr) -> std::io::Result<argmax::Command> {
        let mut command = argmax::Command::new(&self.executable);
        command.try_args(&self.args)?.try_arg(first)?;
        if let Some(dir) = dir {
            command.current_dir(dir);
        }
        Ok(command)
    }

    fn flush(&self, matcher_io: &mut MatcherIO) {
        if let Some(mut command) = self.command.borrow_mut().take() {
            self.run_command(&mut command, matcher_io);
        }
    }

    fn run_command(&self, command: &mut argmax::Command, matcher_io: &mut MatcherIO) {
        // Not should_quit(): a pending batch still runs after -quit.
        if !matcher_io.flush_output() {
            return;
        }
        match command.status() {
            Ok(status) => {
                if !status.success() {
                    matcher_io.set_exit_code(1);
                }
            }
            Err(e) => {
                report_run_error(&self.executable, &e, matcher_io);
                matcher_io.set_exit_code(1);
            }
        }
    }
}

impl Matcher for MultiExecMatcher {
    fn matches(&self, file_info: &WalkEntry, matcher_io: &mut MatcherIO) -> bool {
        let (dir, path_to_file) = command_path(file_info, self.exec_in_parent_dir);
        #[cfg(unix)]
        if let Some(dir) = dir {
            if let Some(error) = execdir_access_error(dir) {
                matcher_io.report(format_args!(
                    "find: cannot enter directory '{}' to run command on '{}': {}",
                    dir.display(),
                    path_to_file.display(),
                    strip_errno(&error)
                ));
                matcher_io.set_exit_code(1);
                return false;
            }
        }
        let mut pending = self.command.borrow_mut();
        if let Some(command) = pending.as_mut() {
            if command.try_arg(path_to_file.as_os_str()).is_ok() {
                return true;
            }
            self.run_command(command, matcher_io);
        }

        // Only queue a batch once it has a file. Otherwise finishing the
        // directory would run the command with just its fixed arguments.
        *pending = match self.new_command(dir, path_to_file.as_os_str()) {
            Ok(command) => Some(command),
            Err(e) => {
                matcher_io.report(format_args!(
                    "Cannot fit a single argument {}: {}",
                    path_to_file.to_string_lossy(),
                    e
                ));
                matcher_io.set_exit_code(1);
                None
            }
        };
        true
    }

    fn finished_dir(&self, matcher_io: &mut MatcherIO) {
        if self.exec_in_parent_dir {
            self.flush(matcher_io);
        }
    }

    fn finished(&self, matcher_io: &mut MatcherIO) {
        if !self.exec_in_parent_dir {
            self.flush(matcher_io);
        }
    }

    fn has_side_effects(&self) -> bool {
        true
    }
}

// Unix-only: the cases below are written with ':' separators and rootless
// absolute paths, neither of which means the same thing on Windows.
#[cfg(all(test, unix))]
/// Only the pure helpers are tested here: everything else needs to call out to
/// an external executable, see `tests/exec_unit_tests.rs` instead.
mod tests {
    use super::{check_path_entries, command_path};
    use crate::find::matchers::tests::get_dir_entry_for;
    use std::ffi::OsStr;

    #[test]
    fn bare_starting_point_keeps_one_trailing_slash() {
        let entry = get_dir_entry_for("test_data///", "");
        let (dir, arg) = command_path(&entry, true);
        assert_eq!(dir, None);
        assert_eq!(arg.as_os_str(), OsStr::new("./test_data/"));
    }

    fn error_for(path: &str) -> String {
        check_path_entries(OsStr::new(path), "-okdir")
            .expect_err("expected the PATH to be rejected")
            .to_string()
    }

    #[test]
    fn absolute_path_entries_are_accepted() {
        assert!(check_path_entries(OsStr::new("/opt/bin:/sbin"), "-execdir").is_ok());
    }

    #[test]
    fn empty_path_entries_are_rejected() {
        for path in ["", ":/sbin", "/sbin:", "/sbin::/opt/bin"] {
            assert!(
                error_for(path).starts_with("The current directory is included"),
                "PATH {path:?} was not rejected as the current directory"
            );
        }
    }

    #[test]
    fn dot_path_entry_is_rejected() {
        assert!(error_for("/sbin:.").starts_with("The current directory is included"));
    }

    #[test]
    fn relative_path_entry_is_rejected() {
        let message = error_for("/sbin:tools/bin");
        assert!(
            message.starts_with("The relative path 'tools/bin' is included"),
            "unexpected message: {message}"
        );
        assert!(message.contains("the -okdir action of find"));
    }
}
