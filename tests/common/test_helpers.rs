// Copyright 2017 Google Inc.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io::{Cursor, Read, Write};
use std::path::Path;
use std::time::SystemTime;

use findutils::find::matchers::{Follow, MatcherIO, WalkEntry};
use findutils::find::Dependencies;

/// A copy of `find::tests::FakeDependencies`.
/// TODO: find out how to share #[cfg(test)] functions/structs between unit
/// and integration tests.
pub struct FakeDependencies {
    pub output: RefCell<Cursor<Vec<u8>>>,
    now: SystemTime,
    /// Preset responses for confirm(), consumed front-to-back.
    confirm_responses: RefCell<VecDeque<bool>>,
}

impl FakeDependencies {
    pub fn new() -> Self {
        Self {
            output: RefCell::new(Cursor::new(Vec::<u8>::new())),
            now: SystemTime::now(),
            confirm_responses: RefCell::new(VecDeque::new()),
        }
    }

    pub fn new_matcher_io(&self) -> MatcherIO<'_> {
        MatcherIO::new(self)
    }

    pub fn get_output_as_string(&self) -> String {
        let mut cursor = self.output.borrow_mut();
        cursor.set_position(0);
        let mut contents = String::new();
        cursor.read_to_string(&mut contents).unwrap();
        contents
    }

    /// Queue a response to be returned by the next call to confirm().
    pub fn push_confirm_response(&self, response: bool) {
        self.confirm_responses.borrow_mut().push_back(response);
    }
}

impl Dependencies for FakeDependencies {
    fn get_output(&self) -> &RefCell<dyn Write> {
        &self.output
    }

    fn now(&self) -> SystemTime {
        self.now
    }

    fn confirm(&self, _prompt: &str) -> bool {
        // Return the next preset response; default to false (decline) so
        // that a test that forgets to queue a response fails safely.
        self.confirm_responses
            .borrow_mut()
            .pop_front()
            .unwrap_or(false)
    }
}

pub fn path_to_testing_commandline() -> String {
    // Cargo sets this for integration tests to wherever it put the binary, which no
    // longer has to be next to the test executable's `deps` directory.
    env!("CARGO_BIN_EXE_testing-commandline").to_string()
}

/// A command that starts with SIGCHLD ignored, as if its caller ignored it.
#[cfg(unix)]
pub fn command_ignoring_sigchld(program: &str) -> std::process::Command {
    use std::os::unix::process::CommandExt;
    use uucore::libc::{signal, SIGCHLD, SIG_ERR, SIG_IGN};

    let mut command = std::process::Command::new(program);
    // SAFETY: the closure only calls signal(), which is async-signal-safe.
    unsafe {
        command.pre_exec(|| {
            if signal(SIGCHLD, SIG_IGN) == SIG_ERR {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    command
}

#[cfg(windows)]
/// A copy of find::tests::fix_up_slashes.
/// TODO: find out how to share #[cfg(test)] functions/structs between unit
/// and integration tests.
pub fn fix_up_slashes(path: &str) -> String {
    path.replace('/', "\\")
}

#[cfg(not(windows))]
pub fn fix_up_slashes(path: &str) -> String {
    path.to_string()
}

/// A copy of `find::matchers::tests::get_dir_entry_for`.
/// TODO: find out how to share #[cfg(test)] functions/structs between unit
/// and integration tests.
pub fn get_dir_entry_for(root: &str, path: &str) -> WalkEntry {
    let root = fix_up_slashes(root);
    let root = Path::new(&root);

    let path = fix_up_slashes(path);
    let path = if path.is_empty() {
        root.to_owned()
    } else {
        root.join(path)
    };

    let depth = path.components().count() - root.components().count();

    WalkEntry::new(path, depth, Follow::Never)
}
