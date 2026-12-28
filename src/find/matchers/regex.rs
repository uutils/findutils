// Copyright 2022 Collabora, Ltd.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

use std::{borrow::Cow, error::Error, fmt, str::FromStr, sync::LazyLock};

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
            RegexType::names()
                .map(|t| format!("'{t}'"))
                .collect::<Vec<_>>()
                .join(", ")
        )
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum RegexType {
    Emacs,
    #[default]
    FindutilsDefault,
    Grep,
    PosixBasic,
    PosixMinimalBasic,
    PosixExtended,
    PosixEgrep,
    Awk,
    PosixAwk,
    GnuAwk,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum BracketState {
    AfterOpen,
    AfterNegation,
    Inside,
}

const GNU_WORD_AND_BUF_OPS: SyntaxOperator = SyntaxOperator::SYNTAX_OPERATOR_ESC_W_WORD
    .union(SyntaxOperator::SYNTAX_OPERATOR_ESC_S_WHITE_SPACE)
    .union(SyntaxOperator::SYNTAX_OPERATOR_ESC_B_WORD_BOUND)
    .union(SyntaxOperator::SYNTAX_OPERATOR_ESC_LTGT_WORD_BEGIN_END)
    .union(SyntaxOperator::SYNTAX_OPERATOR_ESC_GNU_BUF_ANCHOR);

/// Replace unescaped newlines outside bracket expressions with an alternation
/// operator (`|` or `\|`) for `grep`, `egrep`, and `posix-egrep`.
fn rewrite_newline_alt(pattern: &str, escaped_alt: bool) -> Cow<'_, str> {
    if !pattern.contains('\n') {
        return Cow::Borrowed(pattern);
    }

    let mut out = String::with_capacity(pattern.len() + 8);
    let mut chars = pattern.chars().peekable();
    let mut bracket: Option<BracketState> = None;

    while let Some(ch) = chars.next() {
        if let Some(state) = bracket {
            out.push(ch);
            match (ch, chars.peek().copied()) {
                ('[', Some(delim @ (':' | '.' | '='))) => {
                    chars.next();
                    out.push(delim);
                    while let Some(inner) = chars.next() {
                        out.push(inner);
                        if inner == delim && chars.peek() == Some(&']') {
                            chars.next();
                            out.push(']');
                            break;
                        }
                    }
                    bracket = Some(BracketState::Inside);
                }
                ('^', _) if state == BracketState::AfterOpen => {
                    // Negation right after '[' keeps a following ']' literal,
                    // whereas a second '^' (e.g. `[^^]`) is ordinary.
                    bracket = Some(BracketState::AfterNegation);
                }
                (']', _) if state == BracketState::Inside => {
                    bracket = None;
                }
                _ => {
                    bracket = Some(BracketState::Inside);
                }
            }
            continue;
        }

        match ch {
            '\\' => {
                out.push('\\');
                if let Some(next) = chars.next() {
                    out.push(next);
                }
            }
            '[' => {
                bracket = Some(BracketState::AfterOpen);
                out.push('[');
            }
            '\n' => {
                if escaped_alt {
                    out.push_str(r"\|");
                } else {
                    out.push('|');
                }
            }
            _ => out.push(ch),
        }
    }

    Cow::Owned(out)
}

impl RegexType {
    /// All accepted `-regextype` / `--regextype` names paired with their syntax
    /// variant. Canonical names come before aliases so `Display` finds the
    /// canonical name first.
    const ENTRIES: &'static [(&'static str, Self)] = &[
        ("findutils-default", Self::FindutilsDefault),
        ("emacs", Self::Emacs),
        ("gnu-awk", Self::GnuAwk),
        ("grep", Self::Grep),
        ("posix-awk", Self::PosixAwk),
        ("awk", Self::Awk),
        ("posix-basic", Self::PosixBasic),
        ("posix-egrep", Self::PosixEgrep),
        ("posix-extended", Self::PosixExtended),
        ("posix-minimal-basic", Self::PosixMinimalBasic),
        // Aliases
        ("ed", Self::PosixBasic),
        ("sed", Self::PosixBasic),
        ("egrep", Self::PosixEgrep),
    ];

    /// All accepted `-regextype` / `--regextype` names, including aliases.
    pub fn names() -> impl Iterator<Item = &'static str> {
        Self::ENTRIES.iter().map(|&(name, _)| name)
    }

    fn syntax(self) -> &'static Syntax {
        static POSIX_MINIMAL_BASIC: LazyLock<Syntax> = LazyLock::new(|| {
            let mut s = *Syntax::posix_basic();
            s.disable_operators(SyntaxOperator::SYNTAX_OPERATOR_ESC_CONTROL_CHARS);
            s.enable_operators(GNU_WORD_AND_BUF_OPS);
            s.enable_behavior(
                SyntaxBehavior::SYNTAX_BEHAVIOR_ALLOW_INTERVAL_LOW_ABBREV
                    | SyntaxBehavior::SYNTAX_BEHAVIOR_ALLOW_INVALID_INTERVAL
                    | SyntaxBehavior::SYNTAX_BEHAVIOR_ALLOW_UNMATCHED_CLOSE_SUBEXP,
            );
            s
        });
        static POSIX_EGREP: LazyLock<Syntax> = LazyLock::new(|| {
            let mut s = *Syntax::posix_extended();
            s.disable_operators(SyntaxOperator::SYNTAX_OPERATOR_ESC_CONTROL_CHARS);
            s.enable_operators(GNU_WORD_AND_BUF_OPS);
            s.enable_behavior(
                SyntaxBehavior::SYNTAX_BEHAVIOR_ALLOW_INVALID_INTERVAL
                    | SyntaxBehavior::SYNTAX_BEHAVIOR_ALLOW_INTERVAL_LOW_ABBREV,
            );
            s.disable_behavior(
                SyntaxBehavior::SYNTAX_BEHAVIOR_CONTEXT_INDEP_REPEAT_OPS
                    | SyntaxBehavior::SYNTAX_BEHAVIOR_CONTEXT_INVALID_REPEAT_OPS,
            );
            s
        });
        static AWK: LazyLock<Syntax> = LazyLock::new(|| {
            let mut s = *Syntax::posix_extended();
            s.disable_operators(
                SyntaxOperator::SYNTAX_OPERATOR_BRACE_INTERVAL
                    | SyntaxOperator::SYNTAX_OPERATOR_DECIMAL_BACKREF
                    | SyntaxOperator::SYNTAX_OPERATOR_ESC_CONTROL_CHARS,
            );
            s.enable_behavior(SyntaxBehavior::SYNTAX_BEHAVIOR_BACKSLASH_ESCAPE_IN_CC);
            s.disable_behavior(SyntaxBehavior::SYNTAX_BEHAVIOR_CONTEXT_INVALID_REPEAT_OPS);
            s
        });
        static POSIX_AWK: LazyLock<Syntax> = LazyLock::new(|| {
            let mut s = *Syntax::posix_extended();
            s.disable_operators(SyntaxOperator::SYNTAX_OPERATOR_ESC_CONTROL_CHARS);
            s.enable_behavior(
                SyntaxBehavior::SYNTAX_BEHAVIOR_BACKSLASH_ESCAPE_IN_CC
                    | SyntaxBehavior::SYNTAX_BEHAVIOR_ALLOW_INVALID_INTERVAL
                    | SyntaxBehavior::SYNTAX_BEHAVIOR_ALLOW_INTERVAL_LOW_ABBREV,
            );
            s
        });
        static GNU_AWK: LazyLock<Syntax> = LazyLock::new(|| {
            let mut s = *POSIX_AWK;
            s.enable_operators(GNU_WORD_AND_BUF_OPS);
            s.disable_behavior(SyntaxBehavior::SYNTAX_BEHAVIOR_CONTEXT_INVALID_REPEAT_OPS);
            s
        });

        match self {
            Self::Emacs | Self::FindutilsDefault => Syntax::emacs(),
            Self::Grep => Syntax::grep(),
            Self::PosixBasic => Syntax::posix_basic(),
            Self::PosixMinimalBasic => &POSIX_MINIMAL_BASIC,
            Self::PosixExtended => Syntax::posix_extended(),
            Self::PosixEgrep => &POSIX_EGREP,
            Self::Awk => &AWK,
            Self::PosixAwk => &POSIX_AWK,
            Self::GnuAwk => &GNU_AWK,
        }
    }

    /// Compile `pattern` using this regex type, case sensitivity, and encoding.
    pub fn compile_with_encoding(
        self,
        pattern: &str,
        ignore_case: bool,
        encoding: UEncoding,
    ) -> Result<Regex, onig::Error> {
        let pattern = match self {
            Self::Grep => rewrite_newline_alt(pattern, true),
            Self::PosixEgrep => rewrite_newline_alt(pattern, false),
            _ => Cow::Borrowed(pattern),
        };
        let mut options = if ignore_case {
            RegexOptions::REGEX_OPTION_IGNORECASE
        } else {
            RegexOptions::REGEX_OPTION_NONE
        };
        // As documented in the find(1) manual and observed with GNU find, `.`
        // matches `\n` for every regex type except `emacs`. In Oniguruma,
        // `REGEX_OPTION_MULTILINE` enables `.` matching `\n`.
        if self != Self::Emacs {
            options |= RegexOptions::REGEX_OPTION_MULTILINE;
        }
        let syntax = self.syntax();
        match encoding {
            UEncoding::Utf8 => Regex::with_options(&pattern, options, syntax),
            // Every byte is a character in the C locale.
            UEncoding::Ascii => Regex::with_options_and_encoding(
                EncodedBytes::ascii(pattern.as_bytes()),
                options,
                syntax,
            ),
        }
    }

    /// Compile `pattern` as UTF-8 using this regex type and case sensitivity.
    pub fn compile(self, pattern: &str, ignore_case: bool) -> Result<Regex, onig::Error> {
        self.compile_with_encoding(pattern, ignore_case, UEncoding::Utf8)
    }
}

impl fmt::Display for RegexType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = Self::ENTRIES
            .iter()
            .find_map(|&(name, ty)| (ty == *self).then_some(name))
            .expect("every RegexType variant is listed in ENTRIES");
        f.write_str(name)
    }
}

impl FromStr for RegexType {
    type Err = ParseRegexTypeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::ENTRIES
            .iter()
            .find_map(|&(name, ty)| (name == s).then_some(ty))
            .ok_or_else(|| ParseRegexTypeError(s.to_owned()))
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
        let regex = regex_type.compile_with_encoding(pattern, ignore_case, encoding)?;
        Ok(Self { regex, encoding })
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
    fn all_gnu_regextype_names_parse() {
        for name in RegexType::names() {
            let ty = RegexType::from_str(name)
                .unwrap_or_else(|e| panic!("expected {name:?} to parse: {e}"));
            assert_eq!(RegexType::from_str(&ty.to_string()).unwrap(), ty);
        }
        assert_eq!(RegexType::default(), RegexType::FindutilsDefault);
        assert_eq!(
            RegexType::from_str("findutils-default").unwrap(),
            RegexType::FindutilsDefault
        );
        assert_eq!(RegexType::from_str("ed").unwrap(), RegexType::PosixBasic);
        assert_eq!(RegexType::from_str("sed").unwrap(), RegexType::PosixBasic);
        assert_eq!(RegexType::from_str("egrep").unwrap(), RegexType::PosixEgrep);
        assert_eq!(RegexType::PosixBasic.to_string(), "posix-basic");
        assert_eq!(RegexType::PosixEgrep.to_string(), "posix-egrep");
        let err = RegexType::from_str("bogus").unwrap_err().to_string();
        assert!(err.contains("'posix-minimal-basic'"), "{err}");
        assert!(err.contains("'gnu-awk'"), "{err}");
    }

    #[test]
    fn dot_matches_newline_except_in_emacs() {
        let newline_path = "weirdnames/\n/n";
        let basic_pat = r".*/./\(m\|n\)";
        let ext_pat = r".*/./(m|n)";

        assert!(!RegexType::Emacs
            .compile(basic_pat, false)
            .unwrap()
            .is_match(newline_path));
        assert!(RegexType::FindutilsDefault
            .compile(basic_pat, false)
            .unwrap()
            .is_match(newline_path));
        assert!(RegexType::FindutilsDefault
            .compile(r".*/./\(M\|N\)", true)
            .unwrap()
            .is_match(newline_path));
        assert!(RegexType::Grep
            .compile(basic_pat, false)
            .unwrap()
            .is_match(newline_path));
        assert!(RegexType::PosixBasic
            .compile(".*/./n", false)
            .unwrap()
            .is_match(newline_path));
        assert!(RegexType::PosixMinimalBasic
            .compile(".*/./n", false)
            .unwrap()
            .is_match(newline_path));
        for ty in [
            RegexType::PosixExtended,
            RegexType::PosixEgrep,
            RegexType::Awk,
            RegexType::PosixAwk,
            RegexType::GnuAwk,
        ] {
            assert!(
                ty.compile(ext_pat, false).unwrap().is_match(newline_path),
                "expected {ty} `.` to match newline"
            );
        }
    }

    #[test]
    fn posix_minimal_basic_disables_escaped_plus_qmark_and_alt() {
        assert!(RegexType::PosixMinimalBasic
            .compile(r"ab\{2\}", false)
            .unwrap()
            .is_match("abb"));
        assert!(!RegexType::PosixMinimalBasic
            .compile(r"ab\+", false)
            .unwrap()
            .is_match("abb"));
        assert!(RegexType::PosixMinimalBasic
            .compile(r"a\+b", false)
            .unwrap()
            .is_match("a+b"));
        assert!(!RegexType::PosixMinimalBasic
            .compile(r"abb\?", false)
            .unwrap()
            .is_match("ab"));
        assert!(!RegexType::PosixMinimalBasic
            .compile(r"ab\|ac", false)
            .unwrap()
            .is_match("ac"));
    }

    #[test]
    fn awk_posix_awk_and_gnu_awk_syntax_differences() {
        // Traditional `awk`: no `{m,n}` intervals, no `\1` backrefs, no `\w`, escapes inside `[...]`.
        assert!(RegexType::Awk
            .compile("ab+", false)
            .unwrap()
            .is_match("abb"));
        assert!(!RegexType::Awk
            .compile("ab{2}", false)
            .unwrap()
            .is_match("abb"));
        assert!(RegexType::Awk
            .compile("a{2}b", false)
            .unwrap()
            .is_match("a{2}b"));
        assert!(!RegexType::Awk
            .compile(r"a(b)\1", false)
            .unwrap()
            .is_match("abb"));
        assert!(RegexType::Awk
            .compile(r"a[\]]b", false)
            .unwrap()
            .is_match("a]b"));
        assert!(!RegexType::Awk
            .compile(r"a\wb", false)
            .unwrap()
            .is_match("a1b"));

        // `posix-awk`: `{m,n}` intervals and `\1` backrefs enabled, escapes inside `[...]`, no `\w`.
        assert!(RegexType::PosixAwk
            .compile("ab{2}", false)
            .unwrap()
            .is_match("abb"));
        assert!(RegexType::PosixAwk
            .compile(r"a(b)\1", false)
            .unwrap()
            .is_match("abb"));
        assert!(RegexType::PosixAwk
            .compile(r"a[\]]b", false)
            .unwrap()
            .is_match("a]b"));
        assert!(!RegexType::PosixAwk
            .compile(r"a\wb", false)
            .unwrap()
            .is_match("a1b"));

        // `gnu-awk`: `posix-awk` plus GNU word/whitespace escapes.
        assert!(RegexType::GnuAwk
            .compile("ab{2}", false)
            .unwrap()
            .is_match("abb"));
        assert!(RegexType::GnuAwk
            .compile(r"a\wb", false)
            .unwrap()
            .is_match("a1b"));
        assert!(RegexType::GnuAwk
            .compile(r"a\sb", false)
            .unwrap()
            .is_match("a b"));
        assert!(RegexType::GnuAwk
            .compile(r"a[\]]b", false)
            .unwrap()
            .is_match("a]b"));
    }

    #[test]
    fn egrep_and_grep_newline_alternation() {
        let egrep_re = RegexType::PosixEgrep.compile("ab\nac", false).unwrap();
        assert!(egrep_re.is_match("ab"));
        assert!(egrep_re.is_match("ac"));
        assert!(!egrep_re.is_match("ad"));

        let egrep_group = RegexType::PosixEgrep.compile("a(b\nc)", false).unwrap();
        assert!(egrep_group.is_match("ab"));
        assert!(egrep_group.is_match("ac"));

        let grep_re = RegexType::Grep.compile("ab\nac", false).unwrap();
        assert!(grep_re.is_match("ab"));
        assert!(grep_re.is_match("ac"));

        // A newline inside a bracket expression stays literal instead of becoming `|`.
        let bracket = RegexType::PosixEgrep.compile("a[\n]b", false).unwrap();
        assert!(bracket.is_match("a\nb"));
        assert!(!bracket.is_match("a|b"));

        // Bracket expressions with POSIX classes, negated leading `]`, and escapes.
        let posix_class = RegexType::PosixEgrep
            .compile("[[:digit:]\n]x\n[[:alpha:]]y", false)
            .unwrap();
        assert!(posix_class.is_match("5x"));
        assert!(posix_class.is_match("\nx"));
        assert!(posix_class.is_match("ay"));

        let negated_bracket = RegexType::PosixEgrep.compile("[^]x\n]a\nz", false).unwrap();
        assert!(negated_bracket.is_match("ba"));
        assert!(!negated_bracket.is_match("\na"));
        assert!(negated_bracket.is_match("z"));

        let escaped = RegexType::PosixEgrep
            .compile("a\\.b\nc\\\\d", false)
            .unwrap();
        assert!(escaped.is_match("a.b"));
        assert!(escaped.is_match(r"c\d"));

        // Invalid `{` is literal in `egrep`/`posix-egrep`.
        assert!(RegexType::PosixEgrep
            .compile("a{b", false)
            .unwrap()
            .is_match("a{b"));
    }

    #[test]
    fn rewrite_newline_alt_handles_edge_cases() {
        assert_eq!(rewrite_newline_alt("abc", false), "abc");
        assert_eq!(rewrite_newline_alt("a\nb", false), "a|b");
        assert_eq!(rewrite_newline_alt("a\nb", true), r"a\|b");
        assert_eq!(
            rewrite_newline_alt("[[:alpha:]\n]\nb", false),
            "[[:alpha:]\n]|b"
        );
        assert_eq!(rewrite_newline_alt("[[.a.]\n]\nb", false), "[[.a.]\n]|b");
        assert_eq!(rewrite_newline_alt("[^]\n]\nb", false), "[^]\n]|b");
        assert_eq!(rewrite_newline_alt("[^^]\nb", false), "[^^]|b");
        assert_eq!(rewrite_newline_alt("[^^]\nb", true), r"[^^]\|b");
        assert_eq!(rewrite_newline_alt("[]\n]\nb", false), "[]\n]|b");
        assert_eq!(rewrite_newline_alt("a\\\nb", false), "a\\\nb");
        assert_eq!(rewrite_newline_alt("a\n\\", false), "a|\\");
        assert_eq!(rewrite_newline_alt("[[\n", false), "[[\n");
    }
}
