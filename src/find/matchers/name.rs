// Copyright 2017 Google Inc.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

use super::glob::Pattern;
use super::{Matcher, MatcherIO, WalkEntry};

/// This matcher makes a comparison of the name against a shell wildcard
/// pattern. See `glob::Pattern` for details on the exact syntax.
pub struct NameMatcher {
    pattern: Pattern,
}

impl NameMatcher {
    pub fn new(pattern_string: &str, caseless: bool) -> Self {
        let pattern = Pattern::new(pattern_string, caseless);
        Self { pattern }
    }
}

impl Matcher for NameMatcher {
    fn matches(&self, file_info: &WalkEntry, _: &mut MatcherIO) -> bool {
        let name = file_info.file_name().to_string_lossy();

        #[cfg(unix)]
        if name.len() > 1 && name.chars().all(|x| x == '/') {
            self.pattern.matches("/")
        } else {
            self.pattern.matches(&name)
        }

        #[cfg(not(unix))]
        self.pattern.matches(&name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::find::matchers::tests::get_dir_entry_for;
    use crate::find::tests::FakeDependencies;
    use std::io::ErrorKind;

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[cfg(windows)]
    use std::os::windows::fs::symlink_file;

    fn create_file_link() {
        #[cfg(unix)]
        if let Err(e) = symlink("abbbc", "test_data/links/link-f") {
            assert!(
                e.kind() == ErrorKind::AlreadyExists,
                "Failed to create sym link: {e:?}"
            );
        }
        #[cfg(windows)]
        if let Err(e) = symlink_file("abbbc", "test_data/links/link-f") {
            assert!(
                e.kind() == ErrorKind::AlreadyExists,
                "Failed to create sym link: {:?}",
                e
            );
        }
    }

    #[rstest::rstest]
    #[case::wrong_case("simple", "abbbc", "A*C", false, false)]
    #[case::right_case("simple", "abbbc", "abb?c", false, true)]
    #[case::no_match("simple", "abbbc", "shouldn't match", false, false)]
    #[case::link_name("links", "link-f", "link?f", false, true)]
    #[case::caseless_wrong_case("simple", "abbbc", "A*C", true, true)]
    #[case::caseless_right_case("simple", "abbbc", "abb?c", true, true)]
    #[case::caseless_no_match("simple", "abbbc", "shouldn't match", true, false)]
    #[case::caseless_link_name("links", "link-f", "linK?f", true, true)]
    fn matches_file_name(
        #[case] directory: &str,
        #[case] file_name: &str,
        #[case] pattern: &str,
        #[case] caseless: bool,
        #[case] expected: bool,
    ) {
        create_file_link();

        let entry = get_dir_entry_for(&format!("test_data/{directory}"), file_name);
        let matcher = NameMatcher::new(pattern, caseless);
        let deps = FakeDependencies::new();
        assert_eq!(
            matcher.matches(&entry, &mut deps.new_matcher_io()),
            expected
        );
    }

    #[test]
    #[cfg(unix)]
    fn slash_match_returns_true() {
        let dir_to_match = get_dir_entry_for("///", "");
        let matcher = NameMatcher::new("/", true);
        let deps = FakeDependencies::new();
        assert!(matcher.matches(&dir_to_match, &mut deps.new_matcher_io()));
    }

    #[test]
    #[cfg(unix)]
    fn only_one_slash() {
        let dir_to_match = get_dir_entry_for("/", "");
        let matcher = NameMatcher::new("/", false);
        let deps = FakeDependencies::new();
        assert!(matcher.matches(&dir_to_match, &mut deps.new_matcher_io()));
    }
}
