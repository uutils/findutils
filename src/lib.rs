// Copyright 2017 Google Inc.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

pub mod find;
pub mod locate;
pub mod updatedb;
pub mod xargs;

use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;
use std::process::{Child, Command};

/// Split a `PATH`-style list of paths.
///
/// `std::env::split_paths` only works on Unix and Windows (it panics on WASI and other
/// targets), so outside Windows the list is split on `:` directly.
#[cfg(windows)]
pub(crate) fn split_paths(paths: &OsStr) -> impl Iterator<Item = PathBuf> + '_ {
    std::env::split_paths(paths)
}

#[cfg(not(windows))]
pub(crate) fn split_paths(paths: &OsStr) -> impl Iterator<Item = PathBuf> + '_ {
    paths
        .as_encoded_bytes()
        .split(|&b| b == b':')
        .map(bytes_to_path)
}

/// Decode raw bytes into a path.
///
/// On Unix a path is an arbitrary byte string, so the bytes are used verbatim. On other
/// platforms paths aren't raw bytes, so they are decoded lossily as UTF-8.
#[cfg(unix)]
pub(crate) fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    PathBuf::from(OsStr::from_bytes(bytes))
}

#[cfg(not(unix))]
pub(crate) fn bytes_to_path(bytes: &[u8]) -> PathBuf {
    PathBuf::from(String::from_utf8_lossy(bytes).into_owned())
}

/// Start a script without a `#!` line through `/bin/sh`, as `execvp` does.
///
/// `result` is what starting `script` directly gave. It is returned unchanged unless
/// the system refused the file's format.
#[cfg(unix)]
pub(crate) fn retry_with_shell(
    result: io::Result<Child>,
    script: &Command,
    close_stdin: bool,
) -> io::Result<Child> {
    use std::io::ErrorKind::{NotADirectory, NotFound, PermissionDenied};
    use std::path::Path;

    let is_format_error =
        |e: &io::Error| e.raw_os_error() == Some(nix::errno::Errno::ENOEXEC as i32);
    if !matches!(&result, Err(e) if is_format_error(e)) {
        return result;
    }
    let spawn = |command: &mut Command| {
        command.args(script.get_args());
        if let Some(dir) = script.get_current_dir() {
            command.current_dir(dir);
        }
        if close_stdin {
            command.stdin(std::process::Stdio::null());
        }
        command.spawn()
    };
    let program = script.get_program();
    if program.as_encoded_bytes().contains(&b'/') {
        return spawn(Command::new("/bin/sh").arg(program));
    }
    let Some(paths) = std::env::var_os("PATH") else {
        return result;
    };
    // Nothing has run yet, and the search ends with the first file that does.
    for dir in split_paths(&paths) {
        let path = dir.join(program);
        match spawn(&mut Command::new(Path::new(".").join(&path))) {
            Err(e) if is_format_error(&e) => return spawn(Command::new("/bin/sh").arg(path)),
            Err(e) if matches!(e.kind(), NotFound | PermissionDenied | NotADirectory) => {}
            other => return other,
        }
    }
    result
}

#[cfg(not(unix))]
pub(crate) fn retry_with_shell(
    result: io::Result<Child>,
    _script: &Command,
    _close_stdin: bool,
) -> io::Result<Child> {
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    fn split(list: &str) -> Vec<PathBuf> {
        split_paths(OsStr::new(list)).collect()
    }

    #[test]
    fn split_paths_single_entry() {
        assert_eq!(split("/srv/locate.db"), [PathBuf::from("/srv/locate.db")]);
    }

    #[cfg(not(windows))]
    #[test]
    fn split_paths_keeps_empty_entries() {
        assert_eq!(
            split(":/opt/a.db::/var/b.db:"),
            ["", "/opt/a.db", "", "/var/b.db", ""].map(PathBuf::from)
        );
    }

    #[cfg(not(windows))]
    #[test]
    fn split_paths_empty_list() {
        assert_eq!(split(""), [PathBuf::new()]);
    }

    #[cfg(unix)]
    #[test]
    fn retry_with_shell_stops_at_the_first_file_that_runs() {
        let refused = io::Error::from_raw_os_error(nix::errno::Errno::ENOEXEC as i32);
        let mut child = retry_with_shell(Err(refused), &Command::new("true"), false).unwrap();
        assert!(child.wait().unwrap().success());
    }
}
