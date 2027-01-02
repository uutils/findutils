// Copyright 2022 Collabora, Ltd.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

use std::{error::Error, fmt, str::FromStr};

use onig::{
    EncodedBytes, Regex, RegexOptions, SearchOptions, Syntax, SyntaxBehavior, SyntaxOperator,
};
use uucore::i18n::{get_ctype_encoding, UEncoding};

use super::{Matcher, MatcherIO, WalkEntry};

#[derive(Debug)]
pub struct ParseRegexTypeError(String);

impl Error for ParseRegexTypeError {}

impl fmt::Display for ParseRegexTypeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "Invalid regex type: {} (must be one of {})",
            self.0,
            RegexType::VALUES
                .iter()
                .map(|t| format!("'{t}'"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RegexType {
    #[default]
    Emacs,
    Grep,
    PosixBasic,
    PosixExtended,
}

impl RegexType {
    pub const VALUES: &'static [Self] = &[
        Self::Emacs,
        Self::Grep,
        Self::PosixBasic,
        Self::PosixExtended,
    ];

    /// Get the Oniguruma syntax for this type, with the operators of GNU find.
    fn syntax(self) -> Syntax {
        let mut syntax = *match self {
            Self::Emacs => Syntax::emacs(),
            Self::Grep => Syntax::grep(),
            Self::PosixBasic => Syntax::posix_basic(),
            Self::PosixExtended => Syntax::posix_extended(),
        };
        // GNU find has no \n or \t, they are plain letters. The flag also turns on \y, which
        // matches between any two characters.
        syntax.disable_operators(SyntaxOperator::SYNTAX_OPERATOR_ESC_CONTROL_CHARS);
        syntax.enable_operators(
            SyntaxOperator::SYNTAX_OPERATOR_POSIX_BRACKET
                | SyntaxOperator::SYNTAX_OPERATOR_ESC_W_WORD
                | SyntaxOperator::SYNTAX_OPERATOR_ESC_S_WHITE_SPACE
                | SyntaxOperator::SYNTAX_OPERATOR_ESC_B_WORD_BOUND
                | SyntaxOperator::SYNTAX_OPERATOR_ESC_LTGT_WORD_BEGIN_END
                | SyntaxOperator::SYNTAX_OPERATOR_ESC_GNU_BUF_ANCHOR,
        );
        // The onig crate has no names for the flags given as numbers here.
        if self == Self::Emacs {
            // ONIG_SYN_BRE_ANCHOR_AT_EDGE_OF_SUBEXP, without which the $ in a$b is an anchor, and
            // ONIG_SYN_ALLOW_EMPTY_RANGE_IN_CC.
            syntax.set_behavior(SyntaxBehavior::from_bits_retain((1 << 14) | (1 << 22)));
        }
        if self == Self::PosixBasic {
            // ONIG_SYN_OP_ESC_PLUS_ONE_INF and ONIG_SYN_OP_ESC_QMARK_ZERO_ONE
            let plus_and_question_mark = SyntaxOperator::from_bits_retain((1 << 5) | (1 << 7));
            syntax.enable_operators(
                SyntaxOperator::SYNTAX_OPERATOR_ESC_VBAR_ALT | plus_and_question_mark,
            );
        }
        syntax
    }

    /// Compile `pattern` for find and locate.
    pub(crate) fn compile(
        self,
        pattern: &str,
        ignore_case: bool,
        encoding: UEncoding,
    ) -> Result<Regex, Box<dyn Error>> {
        let (pattern, options) = if ignore_case {
            // GNU find never matches a lower case letter that is escaped then, but Oniguruma does.
            // \b, \s and \w are left alone because they are operators. Skip bracket expressions,
            // where a backslash is an ordinary character.
            let escapes = regex::Regex::new(
                r"(?s)\[\^?\]?(?:\[:[a-z]+:\]|[^\]])*(?:\]|$)|\\([ac-rt-vx-z])|\\.",
            )?;
            let nothing = "[^[:ascii:][:^ascii:]]";
            let pattern = escapes.replace_all(pattern, |c: &regex::Captures| {
                c.get(1).map_or(&c[0], |_| nothing).to_owned()
            });
            (pattern, RegexOptions::REGEX_OPTION_IGNORECASE)
        } else {
            (pattern.into(), RegexOptions::REGEX_OPTION_NONE)
        };
        // ONIG_OPTION_DIGIT_IS_ASCII (1 << 17) restricts POSIX [:digit:] to ASCII 0-9 while
        // preserving bracket-expression syntax diagnostics and Unicode handling for other classes.
        let options = options | RegexOptions::from_bits_retain(1 << 17);
        let syntax = self.syntax();
        let regex = match encoding {
            UEncoding::Utf8 => Regex::with_options(&pattern, options, &syntax),
            // Every byte is a character in the C locale.
            UEncoding::Ascii => Regex::with_options_and_encoding(
                EncodedBytes::ascii(pattern.as_bytes()),
                options,
                &syntax,
            ),
        }?;
        Ok(regex)
    }
}

impl fmt::Display for RegexType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Emacs => write!(f, "emacs"),
            Self::Grep => write!(f, "grep"),
            Self::PosixBasic => write!(f, "posix-basic"),
            Self::PosixExtended => write!(f, "posix-extended"),
        }
    }
}

impl FromStr for RegexType {
    type Err = ParseRegexTypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "emacs" => Ok(Self::Emacs),
            "grep" => Ok(Self::Grep),
            "posix-basic" => Ok(Self::PosixBasic),
            "posix-extended" => Ok(Self::PosixExtended),
            // ed and sed are the same as posix-basic
            "ed" | "sed" => Ok(Self::PosixBasic),
            _ => Err(ParseRegexTypeError(s.to_owned())),
        }
    }
}

pub struct RegexMatcher {
    regex: Regex,
    encoding: UEncoding,
}

impl RegexMatcher {
    pub fn new(
        regex_type: RegexType,
        pattern: &str,
        ignore_case: bool,
    ) -> Result<Self, Box<dyn Error>> {
        let encoding = get_ctype_encoding();
        Ok(Self {
            regex: regex_type.compile(pattern, ignore_case, encoding)?,
            encoding,
        })
    }
}

impl Matcher for RegexMatcher {
    fn matches(&self, file_info: &WalkEntry, _: &mut MatcherIO) -> bool {
        let path = file_info.path();
        match self.encoding {
            UEncoding::Utf8 => self.regex.is_match(path.to_string_lossy().as_ref()),
            UEncoding::Ascii => {
                let bytes = uucore::os_str_as_bytes_lossy(path.as_os_str());
                self.regex.match_with_encoding(
                    EncodedBytes::ascii(&bytes),
                    0,
                    SearchOptions::SEARCH_OPTION_WHOLE_STRING,
                    None,
                ) == Some(bytes.len())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::find::matchers::tests::get_dir_entry_for;
    use crate::find::tests::FakeDependencies;

    const POSIX_BASIC_INTERVALS_RE: &str = r".*/ab\{1,3\}c";
    const POSIX_EXTENDED_INTERVALS_RE: &str = r".*/ab{1,3}c";
    const EMACS_AND_POSIX_EXTENDED_KLEENE_PLUS: &str = r".*/ab+c";

    // Variants of fix_up_slashes that properly escape the forward slashes for
    // being in a regex.
    #[cfg(windows)]
    fn fix_up_regex_slashes(re: &str) -> String {
        re.replace('/', r"\\")
    }

    #[cfg(not(windows))]
    fn fix_up_regex_slashes(re: &str) -> String {
        re.to_owned()
    }

    #[test]
    fn case_sensitive_matching() {
        let abbbc = get_dir_entry_for("test_data/simple", "abbbc");
        let matcher =
            RegexMatcher::new(RegexType::Emacs, &fix_up_regex_slashes(".*/ab.BC"), false).unwrap();
        let deps = FakeDependencies::new();
        assert!(!matcher.matches(&abbbc, &mut deps.new_matcher_io()));
    }

    #[test]
    fn case_insensitive_matching() {
        let abbbc = get_dir_entry_for("test_data/simple", "abbbc");
        let matcher =
            RegexMatcher::new(RegexType::Emacs, &fix_up_regex_slashes(".*/ab.BC"), true).unwrap();
        let deps = FakeDependencies::new();
        assert!(matcher.matches(&abbbc, &mut deps.new_matcher_io()));
    }

    #[test]
    fn emacs_regex() {
        // Emacs syntax is mostly the same as POSIX extended but with escaped
        // brace intervals.
        let abbbc = get_dir_entry_for("test_data/simple", "abbbc");

        let matcher = RegexMatcher::new(
            RegexType::Emacs,
            &fix_up_regex_slashes(EMACS_AND_POSIX_EXTENDED_KLEENE_PLUS),
            true,
        )
        .unwrap();
        let deps = FakeDependencies::new();
        assert!(matcher.matches(&abbbc, &mut deps.new_matcher_io()));

        let matcher = RegexMatcher::new(
            RegexType::Emacs,
            &fix_up_regex_slashes(POSIX_EXTENDED_INTERVALS_RE),
            true,
        )
        .unwrap();
        let deps = FakeDependencies::new();
        assert!(!matcher.matches(&abbbc, &mut deps.new_matcher_io()));
    }

    #[test]
    fn posix_basic_regex() {
        let abbbc = get_dir_entry_for("test_data/simple", "abbbc");

        let matcher = RegexMatcher::new(
            RegexType::PosixBasic,
            &fix_up_regex_slashes(POSIX_BASIC_INTERVALS_RE),
            true,
        )
        .unwrap();
        let deps = FakeDependencies::new();
        assert!(matcher.matches(&abbbc, &mut deps.new_matcher_io()));

        let matcher = RegexMatcher::new(
            RegexType::PosixBasic,
            &fix_up_regex_slashes(POSIX_EXTENDED_INTERVALS_RE),
            true,
        )
        .unwrap();
        let deps = FakeDependencies::new();
        assert!(!matcher.matches(&abbbc, &mut deps.new_matcher_io()));
    }

    #[test]
    fn posix_extended_regex() {
        let abbbc = get_dir_entry_for("test_data/simple", "abbbc");

        let matcher = RegexMatcher::new(
            RegexType::PosixExtended,
            &fix_up_regex_slashes(POSIX_EXTENDED_INTERVALS_RE),
            true,
        )
        .unwrap();
        let deps = FakeDependencies::new();
        assert!(matcher.matches(&abbbc, &mut deps.new_matcher_io()));

        let matcher = RegexMatcher::new(
            RegexType::PosixExtended,
            &fix_up_regex_slashes(POSIX_BASIC_INTERVALS_RE),
            true,
        )
        .unwrap();
        let deps = FakeDependencies::new();
        assert!(!matcher.matches(&abbbc, &mut deps.new_matcher_io()));
    }

    #[test]
    fn regex_digit_class_is_ascii_only() {
        for regex_type in RegexType::VALUES {
            for ignore_case in [false, true] {
                let re = regex_type
                    .compile("[[:digit:]]", ignore_case, UEncoding::Utf8)
                    .unwrap();
                for ascii in ["0", "5", "9"] {
                    assert!(re.is_match(ascii), "{regex_type} {ignore_case} {ascii}");
                }
                for non_ascii in ["\u{0661}", "\u{0667}", "\u{0967}", "\u{ff17}", "a"] {
                    assert!(
                        !re.is_match(non_ascii),
                        "{regex_type} {ignore_case} {non_ascii:?}"
                    );
                }
                let neg = regex_type
                    .compile("[^[:digit:]]", ignore_case, UEncoding::Utf8)
                    .unwrap();
                assert!(!neg.is_match("5"), "{regex_type} {ignore_case}");
                assert!(neg.is_match("\u{0661}"), "{regex_type} {ignore_case}");
                assert!(neg.is_match("\u{ff17}"), "{regex_type} {ignore_case}");

                let internal_neg = regex_type
                    .compile("[[:^digit:]]", ignore_case, UEncoding::Utf8)
                    .unwrap();
                assert!(!internal_neg.is_match("5"), "{regex_type} {ignore_case}");
                assert!(
                    internal_neg.is_match("\u{0661}"),
                    "{regex_type} {ignore_case}"
                );

                let alpha = regex_type
                    .compile("[[:alpha:]]", ignore_case, UEncoding::Utf8)
                    .unwrap();
                assert!(alpha.is_match("é"), "{regex_type} {ignore_case}");
            }
        }

        // Invalid ranges adjacent to [:digit:] must remain rejected in ERE.
        for bad in ["[[:digit:]-z]", "[!-[:digit:]]"] {
            assert!(
                RegexType::PosixExtended
                    .compile(bad, false, UEncoding::Utf8)
                    .is_err(),
                "expected error for {bad}"
            );
        }
    }
}
