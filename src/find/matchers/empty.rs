// Copyright 2021 Collabora, Ltd.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

use std::io::{self, stderr, Write};

use uucore::error::strip_errno;
use walkdir::cursor::ReadDirBuffer;

use super::{entry::open_dir, Matcher, MatcherIO, WalkEntry};

pub struct EmptyMatcher;

impl EmptyMatcher {
    pub fn new() -> Self {
        Self
    }
}

impl Matcher for EmptyMatcher {
    fn matches(&self, file_info: &WalkEntry, matcher_io: &mut MatcherIO) -> bool {
        let result = if file_info.file_type().is_file() {
            file_info
                .metadata()
                .map(|meta| meta.len() == 0)
                .map_err(io::Error::from)
        } else if file_info.file_type().is_dir() {
            // Reading the directory renews its access time, so get the metadata first.
            let _ = file_info.metadata();
            open_dir(file_info.path())
                .and_then(|dir| dir.read_dir(ReadDirBuffer::new())?.advance())
                .map(|has_entry| !has_entry)
        } else {
            Ok(false)
        };

        result.unwrap_or_else(|err| {
            // Like GNU find, report the error, treat the file as not empty
            // and exit with status 1.
            let _ = writeln!(
                &mut stderr(),
                "{}: '{}': {}",
                crate::find::program_name(),
                file_info.path().display(),
                strip_errno(&err)
            );
            matcher_io.set_exit_code(1);
            false
        })
    }
}

#[cfg(test)]
mod tests {
    use tempfile::Builder;

    use super::*;
    use crate::find::matchers::tests::get_dir_entry_for;
    use crate::find::tests::FakeDependencies;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn empty_files() {
        let empty_file_info = get_dir_entry_for("test_data/simple", "abbbc");
        let nonempty_file_info = get_dir_entry_for("test_data/size", "512bytes");

        let matcher = EmptyMatcher::new();
        let deps = FakeDependencies::new();

        assert!(matcher.matches(&empty_file_info, &mut deps.new_matcher_io()));
        assert!(!matcher.matches(&nonempty_file_info, &mut deps.new_matcher_io()));
    }

    #[test]
    fn empty_directories() {
        let temp_dir = Builder::new()
            .prefix("empty_directories")
            .tempdir()
            .unwrap();
        let temp_dir_path = temp_dir.path().to_string_lossy();
        let subdir_name = "subdir";
        std::fs::create_dir(temp_dir.path().join(subdir_name)).unwrap();

        let matcher = EmptyMatcher::new();
        let deps = FakeDependencies::new();

        let file_info = get_dir_entry_for(&temp_dir_path, subdir_name);
        assert!(matcher.matches(&file_info, &mut deps.new_matcher_io()));

        std::fs::File::create(temp_dir.path().join(subdir_name).join("a")).unwrap();

        let file_info = get_dir_entry_for(&temp_dir_path, subdir_name);
        assert!(!matcher.matches(&file_info, &mut deps.new_matcher_io()));
    }

    #[test]
    fn empty_file_vs_empty_directory() {
        let empty_file_info = get_dir_entry_for("test_data/simple", "abbbc");

        let temp_dir = Builder::new()
            .prefix("empty_file_vs_empty_directory")
            .tempdir()
            .unwrap();
        let temp_dir_path = temp_dir.path().to_string_lossy();
        let subdir_name = "empty_subdir";
        std::fs::create_dir(temp_dir.path().join(subdir_name)).unwrap();

        let matcher = EmptyMatcher::new();
        let deps = FakeDependencies::new();

        // Both an empty file and an empty directory should match.
        assert!(
            matcher.matches(&empty_file_info, &mut deps.new_matcher_io()),
            "empty file should match"
        );
        let empty_dir_info = get_dir_entry_for(&temp_dir_path, subdir_name);
        assert!(
            matcher.matches(&empty_dir_info, &mut deps.new_matcher_io()),
            "empty directory should match"
        );
    }

    #[test]
    #[cfg(unix)]
    fn non_readable_directory() {
        let temp_dir = Builder::new()
            .prefix("non_readable_directory")
            .tempdir()
            .unwrap();
        let temp_dir_path = temp_dir.path().to_string_lossy();
        let subdir_name = "unreadable";
        std::fs::create_dir(temp_dir.path().join(subdir_name)).unwrap();

        let mut perms = std::fs::metadata(temp_dir.path().join(subdir_name))
            .unwrap()
            .permissions();
        perms.set_mode(0o000);
        std::fs::set_permissions(temp_dir.path().join(subdir_name), perms).unwrap();

        // If we can still read the directory, we're likely running as root.
        if std::fs::read_dir(temp_dir.path().join(subdir_name)).is_ok() {
            // Restore permissions before skipping.
            let mut perms = std::fs::metadata(temp_dir.path().join(subdir_name))
                .unwrap()
                .permissions();
            perms.set_mode(0o755);
            std::fs::set_permissions(temp_dir.path().join(subdir_name), perms).unwrap();
            return;
        }

        let matcher = EmptyMatcher::new();
        let deps = FakeDependencies::new();

        let file_info = get_dir_entry_for(&temp_dir_path, subdir_name);
        let mut matcher_io = deps.new_matcher_io();
        assert!(!matcher.matches(&file_info, &mut matcher_io));
        assert_eq!(matcher_io.exit_code(), 1);

        // Restore permissions so tempdir can be cleaned up.
        let mut perms = std::fs::metadata(temp_dir.path().join(subdir_name))
            .unwrap()
            .permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(temp_dir.path().join(subdir_name), perms).unwrap();
    }
}
