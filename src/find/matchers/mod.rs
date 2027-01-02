// Copyright 2017 Google Inc.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

mod access;
mod delete;
mod empty;
pub(crate) mod entry;
pub mod exec;
pub mod fs;
mod glob;
mod group;
mod lname;
mod logical_matchers;
mod ls;
mod name;
#[cfg(unix)]
mod names;
mod path;
mod perm;
mod printer;
mod printf;
mod prune;
mod quit;
mod regex;
mod samefile;
mod size;
#[cfg(unix)]
mod stat;
pub mod time;
mod type_matcher;
mod user;

use self::access::AccessMatcher;
use self::delete::DeleteMatcher;
use self::empty::EmptyMatcher;
use self::exec::{check_path_for_relative_entries, MultiExecMatcher, SingleExecMatcher};
use self::group::{GroupMatcher, NoGroupMatcher};
use self::lname::LinkNameMatcher;
use self::logical_matchers::{
    nothing_before_operator_error, AndMatcherBuilder, FalseMatcher, ListMatcherBuilder, NotMatcher,
    TrueMatcher,
};
use self::name::NameMatcher;
use self::path::PathMatcher;
use self::perm::PermMatcher;
use self::printer::{PrintDelimiter, Printer};
use self::printf::Printf;
use self::prune::PruneMatcher;
use self::quit::QuitMatcher;
use self::regex::RegexMatcher;
use self::samefile::SameFileMatcher;
use self::size::SizeMatcher;
#[cfg(unix)]
use self::stat::{InodeMatcher, LinksMatcher};
use self::time::{
    FileAgeRangeMatcher, FileTimeMatcher, FileTimeType, NewerOptionMatcher, NewerOptionType,
    NewerTimeMatcher, UsedMatcher,
};
use self::type_matcher::{TypeMatcher, XtypeMatcher};
use self::user::{NoUserMatcher, UserMatcher};
use ::regex::Regex;
use fs::FileSystemMatcher;
use ls::Ls;
use std::{
    cell::Cell,
    collections::HashMap,
    error::Error,
    fs::{File, Metadata},
    io::{self, stderr, Write},
    path::{Path, PathBuf},
    rc::Rc,
    str::FromStr,
    time::SystemTime,
};
use uucore::{error::strip_errno, fs::FileInformation};

use super::error::{self, ParseError};
use super::{Config, Dependencies};

pub use entry::{FileType, WalkEntry, WalkError};
pub use regex::RegexType;

/// Symlink following mode.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Follow {
    /// Never follow symlinks (-P; default).
    Never,
    /// Follow symlinks on root paths only (-H).
    Roots,
    /// Always follow symlinks (-L).
    Always,
}

impl Follow {
    /// Check whether to follow a path of the given depth.
    pub fn follow_at_depth(self, depth: usize) -> bool {
        match self {
            Self::Never => false,
            Self::Roots => depth == 0,
            Self::Always => true,
        }
    }

    /// Get metadata for a [WalkEntry].
    pub fn metadata(self, entry: &WalkEntry) -> Result<Metadata, WalkError> {
        if self.follow_at_depth(entry.depth()) == entry.follow() {
            // Same follow flag, re-use cached metadata
            entry.metadata().cloned()
        } else if !entry.follow() && !entry.file_type().is_symlink() {
            // Not a symlink, re-use cached metadata
            entry.metadata().cloned()
        } else if entry.follow() && entry.file_type().is_symlink() {
            // Broken symlink, re-use cached metadata
            entry.metadata().cloned()
        } else {
            self.metadata_at_depth(entry.path(), entry.depth())
        }
    }

    /// Get metadata for a path from the command line.
    pub fn root_metadata(self, path: impl AsRef<Path>) -> Result<Metadata, WalkError> {
        self.metadata_at_depth(path, 0)
    }

    /// Get metadata for a path, following symlinks as necessary.
    pub fn metadata_at_depth(
        self,
        path: impl AsRef<Path>,
        depth: usize,
    ) -> Result<Metadata, WalkError> {
        let path = path.as_ref();

        if self.follow_at_depth(depth) {
            match entry::stat(path, true).map_err(WalkError::from) {
                Ok(meta) => return Ok(meta),
                Err(e) if !e.is_not_found() => return Err(e),
                _ => {}
            }
        }

        Ok(entry::stat(path, false)?)
    }
}

/// Struct holding references to outputs and any inputs that can't be derived
/// from the file/directory info.
pub struct MatcherIO<'a> {
    should_skip_dir: bool,
    exit_code: i32,
    quit: bool,
    ignore_readdir_race: bool,
    /// The starting point as supplied for this walk.
    starting_point: Option<&'a Path>,
    stdout_errors: StdoutErrors,
    deps: &'a dyn Dependencies,
}

impl<'a> MatcherIO<'a> {
    pub fn new(deps: &'a dyn Dependencies) -> Self {
        Self {
            should_skip_dir: false,
            exit_code: 0,
            quit: false,
            ignore_readdir_race: false,
            starting_point: None,
            stdout_errors: StdoutErrors::default(),
            deps,
        }
    }

    pub(super) fn for_walk(
        deps: &'a dyn Dependencies,
        starting_point: &'a Path,
        config: &Config,
    ) -> Self {
        Self {
            starting_point: Some(starting_point),
            ignore_readdir_race: config.ignore_readdir_race,
            stdout_errors: config.stdout_errors.clone(),
            ..Self::new(deps)
        }
    }

    pub fn set_ignore_readdir_race(&mut self, ignore: bool) {
        self.ignore_readdir_race = ignore;
    }

    /// Whether -ignore_readdir_race is in effect, i.e. a file that vanished
    /// after its name was read from the directory is not an error.
    #[must_use]
    pub fn ignore_readdir_race(&self) -> bool {
        self.ignore_readdir_race
    }

    pub fn mark_current_dir_to_be_skipped(&mut self) {
        self.should_skip_dir = true;
    }

    #[must_use]
    pub fn should_skip_current_dir(&self) -> bool {
        self.should_skip_dir
    }

    pub fn set_exit_code(&mut self, code: i32) {
        self.exit_code = code;
    }

    #[must_use]
    pub fn exit_code(&self) -> i32 {
        self.exit_code
    }

    pub fn quit(&mut self) {
        self.quit = true;
    }

    #[must_use]
    pub fn should_quit(&self) -> bool {
        self.quit
    }

    #[must_use]
    pub fn now(&self) -> SystemTime {
        self.deps.now()
    }

    /// Writes out the buffered standard output, so that it comes before
    /// anything a command, a prompt or a diagnostic is about to print. Returns
    /// whether someone can still read it, i.e. `false` once the pipe is closed.
    pub(super) fn flush_output(&mut self) -> bool {
        let result = self.deps.get_output().borrow_mut().flush();
        if let Err(error) = result {
            self.stdout_errors.clone().handle(&error, self);
        }
        !self.stdout_errors.closed.get()
    }

    /// Prints a diagnostic to stderr, after the output that precedes it. Must
    /// not be called while standard output is borrowed.
    pub(super) fn report(&mut self, message: impl std::fmt::Display) {
        self.flush_output();
        let _ = writeln!(&mut stderr(), "{message}");
    }

    /// Prompt the user and return whether they confirmed.  Delegates to
    /// `Dependencies::confirm` so that matchers stay testable without a real
    /// terminal — unit tests inject preset responses via `FakeDependencies`.
    #[must_use]
    pub fn confirm(&self, prompt: &str) -> bool {
        self.deps.confirm(prompt)
    }
}

/// Handles failed writes to standard output. A closed pipe ends the walk; any
/// other error is reported once for the whole command and makes find exit with
/// status 1.
#[derive(Clone, Default)]
pub(crate) struct StdoutErrors {
    reported: Rc<Cell<bool>>,
    /// Whether a write found the pipe closed. A later flush may have nothing
    /// left to write, and so succeed.
    closed: Rc<Cell<bool>>,
}

impl StdoutErrors {
    pub(crate) fn handle(&self, error: &std::io::Error, matcher_io: &mut MatcherIO) {
        if error.kind() == std::io::ErrorKind::BrokenPipe {
            self.closed.set(true);
            matcher_io.quit();
            return;
        }
        if !self.reported.replace(true) {
            let _ = writeln!(
                &mut stderr(),
                "{}: 'standard output': {}",
                crate::find::program_name(),
                strip_errno(error)
            );
        }
        matcher_io.set_exit_code(1);
    }
}

/// Print GNU find's one-line diagnostic for an entry whose stat failed and
/// record the failure in the exit status; the walk carries on with the next
/// entry, the way GNU find does. `WalkEntry::metadata()` wraps the stat error
/// in a `WalkError` that may not carry the entry's path, so the entry's own
/// path is the fallback for the `'path'` part of the message. With
/// `-ignore_readdir_race`, a vanished non-root entry is skipped silently,
/// the way the delete matcher treats one.
fn report_stat_failure(e: &WalkError, file_info: &WalkEntry, matcher_io: &mut MatcherIO) {
    if e.is_not_found() && matcher_io.ignore_readdir_race() && file_info.depth() > 0 {
        return;
    }
    if file_info.mark_stat_failure_reported() {
        return;
    }
    let message = uucore::error::strip_errno(&std::io::Error::from(e));
    let path = e.path().unwrap_or_else(|| file_info.path());
    matcher_io.report(format_args!(
        "{}: '{}': {message}",
        crate::find::program_name(),
        path.display()
    ));
    matcher_io.set_exit_code(1);
}

/// The entry's metadata, or `None` once `report_stat_failure` has reported why
/// it could not be read. A test that needs the metadata is then false.
fn metadata_or_report<'e>(
    file_info: &'e WalkEntry,
    matcher_io: &mut MatcherIO,
) -> Option<&'e Metadata> {
    file_info
        .metadata()
        .map_err(|e| report_stat_failure(&e, file_info, matcher_io))
        .ok()
}

/// A basic interface that can be used to determine whether a directory entry
/// is what's being searched for. To a first order approximation, find consists
/// of building a chain of Matcher objects, and then walking a directory tree,
/// passing each entry to the chain of Matchers.
pub trait Matcher: 'static {
    /// Boxes this matcher as a trait object.
    fn into_box(self) -> Box<dyn Matcher>
    where
        Self: Sized,
    {
        Box::new(self)
    }

    /// Returns whether the given file matches the object's predicate.
    fn matches(&self, entry: &WalkEntry, matcher_io: &mut MatcherIO) -> bool;

    /// Returns whether the matcher has any side-effects (e.g. executing a
    /// command, deleting a file). Iff no such matcher exists in the chain, then
    /// the filename will be printed to stdout. While this is a compile-time
    /// fact for most matchers, it's run-time for matchers that contain a
    /// collection of sub-Matchers.
    fn has_side_effects(&self) -> bool {
        // most matchers don't have side-effects, so supply a default implementation.
        false
    }

    /// Called after processing a starting point or a group of consecutive
    /// entries with the same parent so `-execdir` can flush its pending batch.
    fn finished_dir(&self, _matcher_io: &mut MatcherIO) {}

    /// Notification that find has finished processing all directories -
    /// allowing for any cleanup that isn't suitable for destructors (e.g.
    /// blocking calls, I/O etc.)
    fn finished(&self, _matcher_io: &mut MatcherIO) {}
}

impl Matcher for Box<dyn Matcher> {
    fn into_box(self) -> Box<dyn Matcher> {
        self
    }

    fn matches(&self, entry: &WalkEntry, matcher_io: &mut MatcherIO) -> bool {
        (**self).matches(entry, matcher_io)
    }

    fn has_side_effects(&self) -> bool {
        (**self).has_side_effects()
    }

    fn finished_dir(&self, matcher_io: &mut MatcherIO) {
        (**self).finished_dir(matcher_io);
    }

    fn finished(&self, matcher_io: &mut MatcherIO) {
        (**self).finished(matcher_io);
    }
}

#[derive(Debug, Eq, PartialEq)]
pub enum ComparableValue {
    MoreThan(u64),
    EqualTo(u64),
    LessThan(u64),
}

impl ComparableValue {
    fn matches(&self, value: u64) -> bool {
        match *self {
            Self::MoreThan(limit) => value > limit,
            Self::EqualTo(limit) => value == limit,
            Self::LessThan(limit) => value < limit,
        }
    }

    /// same as matches, but takes a signed value
    fn imatches(&self, value: i64) -> bool {
        match *self {
            Self::MoreThan(limit) => value >= 0 && (value as u64) > limit,
            Self::EqualTo(limit) => value >= 0 && (value as u64) == limit,
            Self::LessThan(limit) => value < 0 || (value as u64) < limit,
        }
    }
}

/// Builds a single `AndMatcher` containing the Matcher objects corresponding
/// to the passed in predicate arguments.
pub fn build_top_level_matcher(
    args: &[&str],
    config: &mut Config,
) -> Result<Box<dyn Matcher>, Box<dyn Error>> {
    let mut output_files = HashMap::new();
    let mut regex_type = RegexType::default();
    let (_, top_level_matcher) =
        build_matcher_tree(args, config, &mut regex_type, &mut output_files, 0, None)?;

    // -delete turns on -depth, under which -prune does nothing, so a -prune
    // meant to protect a directory from -delete would silently not.
    if config.uses_delete && config.uses_prune && !config.explicit_depth {
        return Err(From::from(
            "The -delete action automatically turns on -depth, but -prune does nothing when \
             -depth is in effect.  If you want to carry on anyway, just explicitly use the \
             -depth option.",
        ));
    }

    // if the matcher doesn't have any side-effects, then we default to printing
    if !top_level_matcher.has_side_effects() {
        let mut new_and_matcher = AndMatcherBuilder::new();
        new_and_matcher.new_and_condition(top_level_matcher);
        new_and_matcher.new_and_condition(
            Printer::new(PrintDelimiter::Newline, None)
                .with_stdout_errors(config.stdout_errors.clone()),
        );
        return Ok(new_and_matcher.build());
    }
    Ok(top_level_matcher)
}

/// Helper function for `build_matcher_tree`.
fn are_more_expressions(args: &[&str], index: usize) -> bool {
    (index < args.len() - 1) && !is_close_paren(args[index + 1])
}

fn convert_arg_to_number(
    option_name: &str,
    value_as_string: &str,
) -> Result<usize, Box<dyn Error>> {
    // Only accept plain decimal digits. Rust's `usize::from_str` also accepts a
    // leading '+', but GNU find rejects a signed value like "+1" here.
    match value_as_string.parse::<usize>() {
        Ok(val) if value_as_string.bytes().all(|b| b.is_ascii_digit()) => Ok(val),
        _ => Err(From::from(format!(
            "Expected a positive decimal integer argument to {option_name}, but got \
             `{value_as_string}'"
        ))),
    }
}

fn convert_arg_to_comparable_value(
    option_name: &str,
    value_as_string: &str,
) -> Result<ComparableValue, Box<dyn Error>> {
    let re = Regex::new(r"^([-+]?)[-+]?(\d+)$")?;
    if let Some(groups) = re.captures(value_as_string) {
        if let Ok(val) = groups[2].parse::<u64>() {
            return Ok(match &groups[1] {
                "+" => ComparableValue::MoreThan(val),
                "-" => ComparableValue::LessThan(val),
                _ => ComparableValue::EqualTo(val),
            });
        }
    }
    Err(From::from(format!(
        "Expected a decimal integer (with optional + or - prefix) argument \
         to {option_name}, but got `{value_as_string}'"
    )))
}

/// Converts the argument of a time option (`-amin`, `-atime`, `-used`, ...).
///
/// A NaN gets GNU find's own message, which names the argument without its
/// sign. The NaN is recognised behind at most two signs, the same as a number
/// in `convert_arg_to_comparable_value`: the first sign picks the comparison
/// and the value may carry one more. With three or more signs, as in `---nan`,
/// the argument is not a NaN but an invalid argument like `---1`.
fn convert_time_arg(
    option_name: &str,
    value_as_string: &str,
) -> Result<ComparableValue, Box<dyn Error>> {
    let unsigned = value_as_string.trim_start_matches(['+', '-']);
    if value_as_string.len() - unsigned.len() <= 2 && unsigned.eq_ignore_ascii_case("nan") {
        return Err(From::from(format!(
            "invalid not-a-number argument: `{unsigned}'"
        )));
    }
    convert_arg_to_comparable_value(option_name, value_as_string)
}

fn convert_arg_to_comparable_value_and_suffix(
    option_name: &str,
    value_as_string: &str,
) -> Result<(ComparableValue, String), Box<dyn Error>> {
    // Anchor at the start so a non-numeric prefix like "x5c" is rejected instead
    // of silently parsing the "5c" in the middle. After the comparison sign GNU
    // accepts one more optional '+' (so "++5c" and "-+5c" are valid, but "+-5c"
    // and "--5c" are not), which `\+?` reproduces.
    let re = Regex::new(r"^([-+]?)\+?(\d+)(.*)$")?;
    if let Some(groups) = re.captures(value_as_string) {
        if let Ok(val) = groups[2].parse::<u64>() {
            return Ok((
                match &groups[1] {
                    "+" => ComparableValue::MoreThan(val),
                    "-" => ComparableValue::LessThan(val),
                    _ => ComparableValue::EqualTo(val),
                },
                groups[3].to_string(),
            ));
        }
    }
    Err(From::from(format!(
        "Expected a decimal integer (with optional + or - prefix) and \
         (optional suffix) argument to {option_name}, but got `{value_as_string}'"
    )))
}

/// Parses the numeric ID of `-user` and `-group`. Leading blanks are accepted,
/// with `\x0b` added as `is_ascii_whitespace` does not include it.
fn parse_numeric_id(value: &str) -> Option<u32> {
    let trimmed = value.trim_start_matches(|c: char| c.is_ascii_whitespace() || c == '\x0b');
    trimmed.parse::<u32>().ok()
}

/// Parses the argument of `-inum`, `-links`, `-uid` and `-gid`.
///
/// GNU find reads these like the number of `-size`, but without a suffix. The
/// time options are more lenient: they also accept a second '-', as in "+-3".
fn convert_arg_to_comparable_integer(
    option_name: &str,
    value_as_string: &str,
) -> Result<ComparableValue, Box<dyn Error>> {
    match convert_arg_to_comparable_value_and_suffix(option_name, value_as_string) {
        Ok((value, suffix)) if suffix.is_empty() => Ok(value),
        _ => Err(From::from(format!(
            "non-numeric argument to {option_name}: '{value_as_string}'"
        ))),
    }
}

/// Parses a `-newerXt` date in `date -d` syntax, in local time, to Unix nanoseconds.
fn parse_date_str_to_timestamps(date_str: &str) -> Option<i128> {
    // An empty string is the start of today, like GNU find.
    let date_str = if date_str.is_empty() {
        "00:00"
    } else {
        date_str
    };
    let zoned = parse_datetime::parse_datetime(date_str)
        .ok()?
        .into_zoned()?;
    Some(zoned.timestamp().as_nanosecond())
}

/// This function implements the function of matching substrings of
/// X and Y from the -newerXY string.
/// X and Y are constrained to a/B/c/m and t.
/// such as: "-neweraB" -> Some(a, B) "-neweraD" -> None
///
/// The whole argument must match. A trailing suffix after a valid
/// -newerXY form (for example -neweraBcmty) is not accepted; GNU find
/// reports those as unknown predicates.
///
/// Additionally, there is support for the -anewer and -cnewer short arguments. as follows:
/// 1. -anewer is equivalent to -neweram
/// 2. -cnewer is equivalent to -newercm
///
/// If -newer is used it will be resolved to -newermm.
fn parse_str_to_newer_args(input: &str) -> Option<(String, String)> {
    if input.is_empty() {
        return None;
    }

    if input == "-newer" {
        return Some(("m".to_string(), "m".to_string()));
    }

    if input == "-anewer" {
        return Some(("a".to_string(), "m".to_string()));
    }

    if input == "-cnewer" {
        return Some(("c".to_string(), "m".to_string()));
    }

    // Require a full-token match so invalid longer forms like
    // -neweraBcmty are not treated as the valid -neweraB prefix (#782).
    let re = Regex::new(r"^-newer([aBcm])([aBcmt])$").unwrap();
    if let Some(captures) = re.captures(input) {
        let x = captures.get(1)?.as_str().to_string();
        let y = captures.get(2)?.as_str().to_string();
        Some((x, y))
    } else {
        None
    }
}

/// Opens (creating or truncating) the output file of `-fprint` and friends.
/// `/dev/stdout` and `/dev/stderr` reuse the real streams, `None` means stdout.
/// Actions whose paths lead to the same file, however spelled or linked, share
/// one cursor.
fn get_or_create_file(
    path: &str,
    output_files: &mut HashMap<FileInformation, File>,
) -> Result<Option<File>, Box<dyn Error>> {
    if path == "/dev/stdout" {
        return Ok(None);
    }
    if path == "/dev/stderr" {
        #[cfg(unix)]
        let handle = {
            use std::os::fd::AsFd;
            std::io::stderr().as_fd().try_clone_to_owned()?
        };
        #[cfg(windows)]
        let handle = {
            use std::os::windows::io::AsHandle;
            std::io::stderr().as_handle().try_clone_to_owned()?
        };
        #[cfg(any(unix, windows))]
        return Ok(Some(handle.into()));
    }
    // Truncating a file again is harmless: nothing is written while parsing.
    let file = name_file(path, File::create(path).map_err(Into::into))?;
    let identity = FileInformation::from_file(&file)?;
    if let Some(shared) = output_files.get(&identity) {
        return Ok(Some(shared.try_clone()?));
    }
    // WASI cannot duplicate handles; a lone output file must still work there.
    if let Ok(shared) = file.try_clone() {
        output_files.insert(identity, shared);
    }
    Ok(Some(file))
}

/// What a predicate or operator on the command line resolves to. The parser
/// matches on this, so it has to handle every entry of [`PREDICATES`].
#[derive(Clone, Copy)]
enum Predicate {
    Print,
    Print0,
    Printf,
    Fprint,
    Fprintf,
    Fprint0,
    Ls,
    Fls,
    True,
    False,
    Lname,
    Name,
    Path,
    Readable,
    RegexType,
    Regex,
    Iregex,
    Type,
    Xtype,
    Fstype,
    Delete,
    Newer,
    Time(FileTimeType),
    Min(FileTimeType),
    Used,
    Size,
    Empty,
    Exec,
    Prompt,
    Inum,
    Links,
    SameFile,
    User,
    NoUser,
    Uid,
    Group,
    NoGroup,
    Gid,
    Executable,
    Perm,
    Prune,
    Quit,
    Writable,
    Not,
    And,
    Or,
    Comma,
    OpenParen,
    CloseParen,
    Follow,
    DayStart,
    NoLeaf,
    IgnoreReaddirRace,
    NoIgnoreReaddirRace,
    Depth,
    Mount,
    Xdev,
    Sorted,
    Warn,
    NoWarn,
    MaxDepth,
    MinDepth,
    Help,
    Version,
    Files0From,
    /// Not in [`PREDICATES`]: a `-newerXY` form, or an unknown predicate.
    Other,
}

/// Every name the parser accepts, which also serves as the list of corrections
/// for a mistyped one. A variant missing here is never constructed, and the
/// compiler warns about it.
const PREDICATES: &[(&str, Predicate)] = &[
    ("-print", Predicate::Print),
    ("-print0", Predicate::Print0),
    ("-printf", Predicate::Printf),
    ("-fprint", Predicate::Fprint),
    ("-fprintf", Predicate::Fprintf),
    ("-fprint0", Predicate::Fprint0),
    ("-ls", Predicate::Ls),
    ("-fls", Predicate::Fls),
    ("-true", Predicate::True),
    ("-false", Predicate::False),
    ("-lname", Predicate::Lname),
    ("-ilname", Predicate::Lname),
    ("-name", Predicate::Name),
    ("-iname", Predicate::Name),
    ("-path", Predicate::Path),
    ("-ipath", Predicate::Path),
    ("-wholename", Predicate::Path),
    ("-iwholename", Predicate::Path),
    ("-readable", Predicate::Readable),
    ("-regextype", Predicate::RegexType),
    ("-regex", Predicate::Regex),
    ("-iregex", Predicate::Iregex),
    ("-type", Predicate::Type),
    ("-xtype", Predicate::Xtype),
    ("-fstype", Predicate::Fstype),
    ("-delete", Predicate::Delete),
    ("-newer", Predicate::Newer),
    ("-atime", Predicate::Time(FileTimeType::Accessed)),
    ("-ctime", Predicate::Time(FileTimeType::Changed)),
    ("-mtime", Predicate::Time(FileTimeType::Modified)),
    ("-amin", Predicate::Min(FileTimeType::Accessed)),
    ("-cmin", Predicate::Min(FileTimeType::Changed)),
    ("-mmin", Predicate::Min(FileTimeType::Modified)),
    ("-used", Predicate::Used),
    ("-size", Predicate::Size),
    ("-empty", Predicate::Empty),
    ("-exec", Predicate::Exec),
    ("-execdir", Predicate::Exec),
    ("-ok", Predicate::Prompt),
    ("-okdir", Predicate::Prompt),
    ("-inum", Predicate::Inum),
    ("-links", Predicate::Links),
    ("-samefile", Predicate::SameFile),
    ("-user", Predicate::User),
    ("-nouser", Predicate::NoUser),
    ("-uid", Predicate::Uid),
    ("-group", Predicate::Group),
    ("-nogroup", Predicate::NoGroup),
    ("-gid", Predicate::Gid),
    ("-executable", Predicate::Executable),
    ("-perm", Predicate::Perm),
    ("-prune", Predicate::Prune),
    ("-quit", Predicate::Quit),
    ("-writable", Predicate::Writable),
    ("-not", Predicate::Not),
    ("!", Predicate::Not),
    ("-and", Predicate::And),
    ("-a", Predicate::And),
    ("-or", Predicate::Or),
    ("-o", Predicate::Or),
    (",", Predicate::Comma),
    ("(", Predicate::OpenParen),
    (")", Predicate::CloseParen),
    ("-(", Predicate::OpenParen),
    ("-)", Predicate::CloseParen),
    ("-!", Predicate::Not),
    ("-,", Predicate::Comma),
    ("-follow", Predicate::Follow),
    ("-daystart", Predicate::DayStart),
    ("-noleaf", Predicate::NoLeaf),
    ("-ignore_readdir_race", Predicate::IgnoreReaddirRace),
    ("-noignore_readdir_race", Predicate::NoIgnoreReaddirRace),
    ("-d", Predicate::Depth),
    ("-depth", Predicate::Depth),
    ("-mount", Predicate::Mount),
    ("-xdev", Predicate::Xdev),
    ("-sorted", Predicate::Sorted),
    ("-warn", Predicate::Warn),
    ("-nowarn", Predicate::NoWarn),
    ("-maxdepth", Predicate::MaxDepth),
    ("-mindepth", Predicate::MinDepth),
    ("-help", Predicate::Help),
    ("--help", Predicate::Help),
    ("-version", Predicate::Version),
    ("--version", Predicate::Version),
    ("-files0-from", Predicate::Files0From),
];

fn lookup_predicate(arg: &str) -> Predicate {
    PREDICATES
        .iter()
        .find(|(name, _)| *name == arg)
        .map_or(Predicate::Other, |&(_, predicate)| predicate)
}

fn is_close_paren(arg: &str) -> bool {
    matches!(lookup_predicate(arg), Predicate::CloseParen)
}

/// Starts an error about a file given on the command line with the file's
/// quoted name, leaving out the " (os error N)" that Rust appends.
fn name_file<T>(path: &str, result: Result<T, Box<dyn Error>>) -> Result<T, String> {
    result.map_err(|e| {
        let message = if let Some(e) = e.downcast_ref::<io::Error>() {
            strip_errno(e)
        } else if let Some(e) = e.downcast_ref::<WalkError>() {
            strip_errno(&io::Error::from(e))
        } else {
            e.to_string()
        };
        format!("'{path}': {message}")
    })
}

/// Turns one of the `logical_matchers` "binary operator with nothing before it"
/// errors into a diagnostic pointing at the operator.
fn binary_operator_error(err: &dyn Error, arg_index: usize) -> ParseError {
    ParseError::new(err.to_string())
        .at(arg_index)
        .with_label("no expression before this operator")
}

/// The error for a binary operator at `args[index]` that directly follows `-a`.
fn operator_after_and_error(args: &[&str], index: usize) -> ParseError {
    binary_operator_error(&*nothing_before_operator_error(args[index]), index)
}

/// The error for a predicate at `args[index]` that is missing its argument.
fn missing_argument_error(args: &[&str], index: usize) -> ParseError {
    ParseError::new(format!("missing argument to `{}'", args[index]))
        .at(index)
        .with_label("this predicate needs an argument")
}

/// The error for an operator at `args[index]` that has nothing to apply to,
/// either because the expression ends there or because a ')' closes it.
fn missing_operand_error(args: &[&str], index: usize) -> ParseError {
    let operator = args[index];
    if args.get(index + 1).copied().is_some_and(is_close_paren) {
        ParseError::new(format!(
            "expected an expression between '{operator}' and ')'"
        ))
        .at(index)
        .with_label("nothing between this operator and the ')'")
    } else {
        ParseError::new(format!("expected an expression after '{operator}'"))
            .at(index)
            .with_label("nothing follows this operator")
    }
}

/// A "global option" (GNU find's term) applies to the whole command instead
/// of a specific test, so unlike a test it takes effect no matter where in
/// the expression it appears; `-maxdepth` after `-type f`, for instance,
/// still limits the depth of every path find visits, not just descendants of
/// paths matching `-type f`. GNU find warns when one appears after a test, as
/// implemented by `warn_if_global_option_follows_test` below.
fn is_global_option(predicate: Predicate) -> bool {
    matches!(
        predicate,
        Predicate::Depth
            | Predicate::Files0From
            | Predicate::Help
            | Predicate::IgnoreReaddirRace
            | Predicate::MaxDepth
            | Predicate::MinDepth
            | Predicate::Mount
            | Predicate::NoIgnoreReaddirRace
            | Predicate::NoLeaf
            | Predicate::Sorted
            | Predicate::Version
            | Predicate::Xdev
    )
}

fn is_testing_criterion(predicate: Predicate) -> bool {
    !is_global_option(predicate)
        && !matches!(
            predicate,
            Predicate::DayStart
                | Predicate::Follow
                | Predicate::RegexType
                | Predicate::Warn
                | Predicate::NoWarn
                | Predicate::Not
                | Predicate::And
                | Predicate::Or
                | Predicate::Comma
                | Predicate::OpenParen
                | Predicate::CloseParen
        )
}

fn is_warnable_global_option(predicate: Predicate) -> bool {
    is_global_option(predicate) && !matches!(predicate, Predicate::Help | Predicate::Version)
}

fn warn_if_global_option_follows_test(predicate: Predicate, argument: &str, config: &Config) {
    if config.warnings_enabled && is_warnable_global_option(predicate) {
        if let Some(previous) = &config.last_non_option {
            eprintln!(
                "{}: warning: you have specified the global option {argument} after the argument \
                 {previous}, but global options are not positional, i.e., {argument} \
                 affects tests specified before it as well as those specified after it.  Please \
                 specify global options before other arguments.",
                super::program_name()
            );
        }
    }
}

/// The main "translate command-line args into a matcher" function. Will call
/// itself recursively if it encounters an opening bracket. A successful return
/// consists of a tuple containing the new index into the args array to use (if
/// called recursively) and the resulting matcher.
///
/// `open_bracket` is the index of the '(' this call is parsing the contents of,
/// or `None` at the top level. It doubles as the "a ')' is expected" flag and
/// lets an unclosed bracket be pointed at in the error.
///
/// `regex_type` is shared across recursive calls because `-regextype` affects
/// all subsequent regex tests, regardless of parentheses.
fn build_matcher_tree(
    args: &[&str],
    config: &mut Config,
    regex_type: &mut RegexType,
    output_files: &mut HashMap<FileInformation, File>,
    arg_index: usize,
    mut open_bracket: Option<usize>,
) -> Result<(usize, Box<dyn Matcher>), Box<dyn Error>> {
    let mut top_level_matcher = ListMatcherBuilder::new();

    // can't use getopts for a variety or reasons:
    // order of arguments is important
    // arguments can start with + as well as -
    // multiple-character flags don't start with a double dash
    let mut i = arg_index;
    let mut invert_next_matcher = false;
    // Whether the previous token was `-a`/`-and`, which still waits for its right operand.
    let mut after_and = false;
    // Whether a token other than `-files0-from` came before, for GNU's error
    // on a `)` that starts the expression.
    let mut seen_expression_token = false;
    while i < args.len() {
        let predicate = lookup_predicate(args[i]);
        let argument = args[i];
        if matches!(argument, "-(" | "-)" | "-!" | "-,") {
            eprintln!(
                "{}: warning: operator '{argument}' (with leading dash '-') will no longer be accepted in future findutils releases!",
                super::program_name()
            );
        }
        warn_if_global_option_follows_test(predicate, argument, config);
        let starts_expression = !seen_expression_token;
        if !matches!(predicate, Predicate::Files0From) {
            seen_expression_token = true;
        }
        let possible_submatcher = match predicate {
            Predicate::Print => Some(
                Printer::new(PrintDelimiter::Newline, None)
                    .with_stdout_errors(config.stdout_errors.clone())
                    .into_box(),
            ),
            Predicate::Print0 => Some(
                Printer::new(PrintDelimiter::Null, None)
                    .with_stdout_errors(config.stdout_errors.clone())
                    .into_box(),
            ),
            Predicate::Printf => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                Some(
                    Printf::new(args[i], None)?
                        .with_stdout_errors(config.stdout_errors.clone())
                        .into_box(),
                )
            }
            Predicate::Fprint => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;

                let file = get_or_create_file(args[i], output_files)?;
                Some(
                    Printer::new(PrintDelimiter::Newline, file)
                        .with_stdout_errors(config.stdout_errors.clone())
                        .into_box(),
                )
            }
            Predicate::Fprintf => {
                if i + 2 >= args.len() {
                    return Err(missing_argument_error(args, i).into());
                }

                // Action: -fprintf file format
                // Args + 1: output file path
                // Args + 2: format string
                i += 1;
                let file = get_or_create_file(args[i], output_files)?;
                let output_path = PathBuf::from(args[i]);
                i += 1;
                Some(
                    Printf::new(args[i], file.map(|file| (file, output_path)))?
                        .with_stdout_errors(config.stdout_errors.clone())
                        .into_box(),
                )
            }
            Predicate::Fprint0 => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;

                let file = get_or_create_file(args[i], output_files)?;
                Some(
                    Printer::new(PrintDelimiter::Null, file)
                        .with_stdout_errors(config.stdout_errors.clone())
                        .into_box(),
                )
            }
            Predicate::Ls => Some(
                Ls::new(None)
                    .with_stdout_errors(config.stdout_errors.clone())
                    .into_box(),
            ),
            Predicate::Fls => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;

                let file = get_or_create_file(args[i], output_files)?;
                Some(
                    Ls::new(file)
                        .with_stdout_errors(config.stdout_errors.clone())
                        .into_box(),
                )
            }
            Predicate::True => Some(TrueMatcher.into_box()),
            Predicate::False => Some(FalseMatcher.into_box()),
            Predicate::Lname => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                Some(LinkNameMatcher::new(args[i], args[i - 1].starts_with("-i")).into_box())
            }
            Predicate::Name => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                // GNU find warns when a -name/-iname pattern contains a directory
                // separator: -name matches basenames only, so such a pattern can
                // never match and the user likely meant -wholename. See issue #783.
                // A pattern made up only of '/' (e.g. `-name /`) is left alone: `/`
                // is a valid basename for the root entry, so warning would be a
                // false alarm (GNU itself miscategorises this — bug #62227).
                if config.warnings_enabled
                    && args[i].contains('/')
                    && args[i].chars().any(|c| c != '/')
                {
                    writeln!(
                        &mut stderr(),
                        "{}: warning: '{}' matches against basenames only, but the given pattern contains a directory separator ('/'), thus the expression will evaluate to false all the time.  Did you mean '-wholename'?",
                        super::program_name(),
                        args[i - 1]
                    )
                    .unwrap();
                }
                Some(NameMatcher::new(args[i], args[i - 1].starts_with("-i")).into_box())
            }
            Predicate::Path => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                // GNU find warns when a -path/-wholename pattern ends with '/':
                // a trailing separator can never match a real path. See issue #783.
                // As with -name, a pattern of only '/' is exempt: `-path /` can
                // legitimately match the root entry.
                if args[i].ends_with('/') && args[i].chars().any(|c| c != '/') {
                    writeln!(
                        &mut stderr(),
                        "{}: warning: {} {} will not match anything because it ends with /.",
                        super::program_name(),
                        args[i - 1],
                        args[i]
                    )
                    .unwrap();
                }
                Some(PathMatcher::new(args[i], args[i - 1].starts_with("-i")).into_box())
            }
            Predicate::Readable => Some(AccessMatcher::Readable.into_box()),
            Predicate::RegexType => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                *regex_type = RegexType::from_str(args[i])?;
                Some(TrueMatcher.into_box())
            }
            Predicate::Regex => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                Some(RegexMatcher::new(*regex_type, args[i], false)?.into_box())
            }
            Predicate::Iregex => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                Some(RegexMatcher::new(*regex_type, args[i], true)?.into_box())
            }
            Predicate::Type => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                Some(TypeMatcher::new(args[i])?.into_box())
            }
            Predicate::Xtype => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                Some(XtypeMatcher::new(args[i])?.into_box())
            }
            Predicate::Fstype => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                Some(FileSystemMatcher::new(args[i].to_string()).into_box())
            }
            Predicate::Delete => {
                // -delete implicitly requires -depth
                config.depth_first = true;
                config.uses_delete = true;
                Some(DeleteMatcher::new().into_box())
            }
            Predicate::Newer => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                let path = args[i];
                let matcher = NewerOptionMatcher::new("m", "m", path, config.follow);
                Some(name_file(path, matcher)?.into_box())
            }
            Predicate::Time(file_time_type) => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                let days = convert_time_arg(args[i], args[i + 1])?;
                i += 1;
                Some(FileTimeMatcher::new(file_time_type, days, config.today_start).into_box())
            }
            Predicate::Min(file_time_type) => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                let minutes = convert_time_arg(args[i], args[i + 1])?;
                i += 1;
                Some(
                    FileAgeRangeMatcher::new(file_time_type, minutes, config.today_start)
                        .into_box(),
                )
            }
            Predicate::Used => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                let days = convert_time_arg(args[i], args[i + 1])?;
                i += 1;
                Some(UsedMatcher::new(days).into_box())
            }
            Predicate::Size => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                let (size, unit) =
                    convert_arg_to_comparable_value_and_suffix(args[i], args[i + 1])?;
                i += 1;
                Some(SizeMatcher::new(size, &unit)?.into_box())
            }
            Predicate::Empty => Some(EmptyMatcher::new().into_box()),
            Predicate::Exec => {
                // The command ends at the first ';', or at a '+' that directly
                // follows a '{}'. Any other '+' is just an argument.
                let mut arg_index = i + 1;
                while arg_index < args.len()
                    && args[arg_index] != ";"
                    && (args[arg_index - 1] != "{}" || args[arg_index] != "+")
                {
                    arg_index += 1;
                }
                let is_multi = arg_index < args.len() && args[arg_index] == "+";
                if is_multi {
                    // Every argument containing '{}' counts, including the
                    // executable and the '{}' that ends the command.
                    let placeholders = args[i + 1..arg_index]
                        .iter()
                        .filter(|arg| arg.contains("{}"))
                        .count();
                    if placeholders > 1 {
                        return Err(From::from(format!(
                            "Only one instance of {{}} is supported with {} ... +",
                            args[i]
                        )));
                    }
                }
                let required_arg = if is_multi { 3 } else { 2 };
                if arg_index < i + required_arg || arg_index == args.len() {
                    // at the minimum we need the executable and the ';'
                    // or the executable and the '{} +'
                    return Err(missing_argument_error(args, i).into());
                }
                let expression = args[i];
                if expression == "-execdir" {
                    check_path_for_relative_entries(expression)?;
                }
                let executable = args[i + 1];
                let exec_args = &args[i + 2..arg_index];
                i = arg_index;
                if is_multi {
                    Some(
                        MultiExecMatcher::new(
                            executable,
                            &exec_args[0..exec_args.len() - 1],
                            expression == "-execdir",
                        )?
                        .into_box(),
                    )
                } else {
                    Some(
                        SingleExecMatcher::new(executable, exec_args, expression == "-execdir")?
                            .into_box(),
                    )
                }
            }
            Predicate::Prompt => {
                // -ok is like -exec ... ; but prompts before each invocation.
                // Only ';' is accepted: POSIX does not define -ok ... + and
                // GNU find rejects it (batch mode makes no sense with prompts).
                let mut arg_index = i + 1;
                while arg_index < args.len() && args[arg_index] != ";" {
                    arg_index += 1;
                }
                if arg_index < i + 2 || arg_index == args.len() {
                    // Need at least the executable and the terminating ';'.
                    return Err(missing_argument_error(args, i).into());
                }
                let expression = args[i];
                if expression == "-okdir" {
                    check_path_for_relative_entries(expression)?;
                }
                config.interactive_exec = true;
                let executable = args[i + 1];
                let exec_args = &args[i + 2..arg_index];
                i = arg_index;
                Some(
                    SingleExecMatcher::new_interactive(
                        executable,
                        exec_args,
                        expression == "-okdir",
                    )?
                    .into_box(),
                )
            }
            #[cfg(unix)]
            Predicate::Inum => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                let inum = convert_arg_to_comparable_integer(args[i], args[i + 1])?;
                i += 1;
                Some(InodeMatcher::new(inum).into_box())
            }
            #[cfg(not(unix))]
            Predicate::Inum => {
                return Err(From::from(
                    "Inode numbers are not available on this platform",
                ));
            }
            #[cfg(unix)]
            Predicate::Links => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                let inum = convert_arg_to_comparable_integer(args[i], args[i + 1])?;
                i += 1;
                Some(LinksMatcher::new(inum).into_box())
            }
            #[cfg(not(unix))]
            Predicate::Links => {
                return Err(From::from("Link counts are not available on this platform"));
            }
            Predicate::SameFile => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                let path = args[i];
                Some(name_file(path, SameFileMatcher::new(path, config.follow))?.into_box())
            }
            Predicate::User => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }

                let user = args[i + 1];

                if user.is_empty() {
                    return Err(From::from("The argument to -user should not be empty"));
                }

                i += 1;
                let matcher = UserMatcher::from_user_name(user)
                    .or_else(|| Some(UserMatcher::from_uid(parse_numeric_id(user)?)))
                    .ok_or_else(|| {
                        format!("invalid user name or UID argument to -user: '{user}'")
                    })?;
                Some(matcher.into_box())
            }
            Predicate::NoUser => Some(NoUserMatcher {}.into_box()),
            Predicate::Uid => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                // check if the argument is a number
                let uid = convert_arg_to_comparable_integer(args[i], args[i + 1])?;
                i += 1;
                Some(UserMatcher::from_comparable(uid).into_box())
            }
            Predicate::Group => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }

                let group = args[i + 1];

                if group.is_empty() {
                    return Err(From::from(
                        "Argument to -group is empty, but should be a group name",
                    ));
                }

                i += 1;
                let matcher = GroupMatcher::from_group_name(group)
                    .or_else(|| Some(GroupMatcher::from_gid(parse_numeric_id(group)?)))
                    .ok_or_else(|| {
                        format!("invalid group name or GID argument to -group: '{group}'")
                    })?;
                Some(matcher.into_box())
            }
            Predicate::NoGroup => Some(NoGroupMatcher {}.into_box()),
            Predicate::Gid => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                // check if the argument is a number
                let gid = convert_arg_to_comparable_integer(args[i], args[i + 1])?;
                i += 1;
                Some(GroupMatcher::from_comparable(gid).into_box())
            }
            Predicate::Executable => Some(AccessMatcher::Executable.into_box()),
            Predicate::Perm => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                i += 1;
                Some(PermMatcher::new(args[i])?.into_box())
            }
            Predicate::Prune => {
                config.uses_prune = true;
                Some(PruneMatcher::new().into_box())
            }
            Predicate::Quit => Some(QuitMatcher.into_box()),
            Predicate::Writable => Some(AccessMatcher::Writable.into_box()),
            Predicate::Not => {
                if !are_more_expressions(args, i) {
                    return Err(missing_operand_error(args, i).into());
                }
                invert_next_matcher = !invert_next_matcher;
                None
            }
            Predicate::And => {
                if !are_more_expressions(args, i) {
                    return Err(missing_operand_error(args, i).into());
                }
                top_level_matcher
                    .check_new_and_condition(args[i])
                    .map_err(|e| binary_operator_error(e.as_ref(), i))?;
                if after_and {
                    return Err(operator_after_and_error(args, i).into());
                }
                after_and = true;
                None
            }
            Predicate::Or => {
                if !are_more_expressions(args, i) {
                    return Err(missing_operand_error(args, i).into());
                }
                if after_and {
                    return Err(operator_after_and_error(args, i).into());
                }
                top_level_matcher
                    .new_or_condition(args[i])
                    .map_err(|e| binary_operator_error(e.as_ref(), i))?;
                None
            }
            Predicate::Comma => {
                if !are_more_expressions(args, i) {
                    return Err(missing_operand_error(args, i).into());
                }
                if after_and {
                    return Err(operator_after_and_error(args, i).into());
                }
                top_level_matcher
                    .new_list_condition()
                    .map_err(|e| binary_operator_error(e.as_ref(), i))?;
                None
            }
            Predicate::OpenParen => {
                let (new_arg_index, sub_matcher) =
                    build_matcher_tree(args, config, regex_type, output_files, i + 1, Some(i))?;
                i = new_arg_index;
                Some(sub_matcher)
            }
            Predicate::CloseParen => {
                let Some(open_bracket_index) = open_bracket else {
                    // Only possible without starting points (`-files0-from`): GNU
                    // find wants an expression before a leading `)`.
                    if starts_expression {
                        return Err(ParseError::new(
                            "invalid expression: expected expression before closing parentheses ')'.",
                        )
                        .at(i)
                        .with_label("no expression before this")
                        .into());
                    }
                    return Err(ParseError::new("you have too many ')'")
                        .at(i)
                        .with_label("no matching '(' before this")
                        .into());
                };

                if open_bracket_index + 1 == i {
                    return Err(ParseError::new(
                        "invalid expression; empty parentheses are not allowed.",
                    )
                    .at(open_bracket_index)
                    .with_label("nothing between these parentheses")
                    .into());
                }

                return Ok((i, top_level_matcher.build()));
            }
            Predicate::Follow => {
                // This option affects multiple matchers.
                // 1. It will use noleaf by default. (but -noleaf No change of behavior)
                // Unless -L or -H is specified:
                // 2. changes the behaviour of the -newer predicate.
                // 3. consideration applies to -newerXY, -anewer and -cnewer
                // 4. -type predicate will always match against the type of
                //    the file that a symbolic link points to rather than the link itself.
                //
                // 5. causes the -lname and -ilname predicates always to return false.
                //    (unless they happen to match broken symbolic links)
                config.follow = Follow::Always;
                config.no_leaf_dirs = true;
                Some(TrueMatcher.into_box())
            }
            Predicate::DayStart => {
                config.today_start = true;
                Some(TrueMatcher.into_box())
            }
            Predicate::NoLeaf => {
                // No change of behavior
                config.no_leaf_dirs = true;
                Some(TrueMatcher.into_box())
            }
            Predicate::IgnoreReaddirRace => {
                // Like GNU find, this is a global option: it applies to the
                // whole expression wherever it appears, and the last of
                // -ignore_readdir_race and -noignore_readdir_race wins.
                config.ignore_readdir_race = true;
                Some(TrueMatcher.into_box())
            }
            Predicate::NoIgnoreReaddirRace => {
                config.ignore_readdir_race = false;
                Some(TrueMatcher.into_box())
            }
            Predicate::Depth => {
                config.depth_first = true;
                config.explicit_depth = true;
                Some(TrueMatcher.into_box())
            }
            Predicate::Mount => {
                config.same_file_system = true;
                config.skip_mount_points = true;
                Some(TrueMatcher.into_box())
            }
            Predicate::Xdev => {
                config.same_file_system = true;
                Some(TrueMatcher.into_box())
            }
            Predicate::Sorted => {
                config.sorted_output = true;
                Some(TrueMatcher.into_box())
            }
            Predicate::MaxDepth => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                config.max_depth = convert_arg_to_number(args[i], args[i + 1])?;
                i += 1;
                Some(TrueMatcher.into_box())
            }
            Predicate::MinDepth => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                config.min_depth = convert_arg_to_number(args[i], args[i + 1])?;
                i += 1;
                Some(TrueMatcher.into_box())
            }
            Predicate::Help => {
                config.help_requested = true;
                None
            }
            Predicate::Version => {
                config.version_requested = true;
                None
            }
            Predicate::Warn => {
                config.warnings_enabled = true;
                Some(TrueMatcher.into_box())
            }
            Predicate::NoWarn => {
                config.warnings_enabled = false;
                Some(TrueMatcher.into_box())
            }
            Predicate::Files0From => {
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                let _ = config.files0_argument.insert(args[i + 1].to_string());
                i += 1;
                Some(TrueMatcher.into_box())
            }

            Predicate::Other => {
                // Match GNU find wording for unknown predicates.
                let Some((x_option, y_option)) = parse_str_to_newer_args(args[i]) else {
                    // A word that is not an option (or a lone `-`) is a path
                    // given after the expression has started.
                    if crate::find::is_path_word(args[i]) {
                        return Err(ParseError::new(format!(
                            "paths must precede expression: `{}'",
                            args[i]
                        ))
                        .at(i)
                        .with_label("not a predicate")
                        .into());
                    }
                    let mut err = ParseError::new(format!("unknown predicate `{}'", args[i]))
                        .at(i)
                        .with_label("not a known predicate");
                    if let Some(suggestion) = error::closest_match(
                        args[i],
                        PREDICATES
                            .iter()
                            .map(|(name, _)| *name)
                            // Handled as `-newerXY` but worth suggesting.
                            .chain(["-anewer", "-cnewer"]),
                    ) {
                        err = err.with_help(format!("did you mean `{suggestion}'?"));
                    }
                    return Err(err.into());
                };
                if i >= args.len() - 1 {
                    return Err(missing_argument_error(args, i).into());
                }
                #[cfg(target_os = "linux")]
                if x_option == "B" {
                    return Err(From::from(
                        "This system does not provide a way to find the birth time of a file.",
                    ));
                }
                if y_option == "t" {
                    let time = args[i + 1];
                    let newer_time_type = NewerOptionType::from_str(x_option.as_str());
                    // Convert args to unix timestamps. (expressed in numeric types)
                    let Some(comparable_time) = parse_date_str_to_timestamps(time) else {
                        return Err(From::from(format!(
                            "I cannot figure out how to interpret ‘{}’ as a date or time",
                            args[i + 1]
                        )));
                    };
                    i += 1;
                    Some(NewerTimeMatcher::new(newer_time_type, comparable_time).into_box())
                } else {
                    let file_path = args[i + 1];
                    // Look up the reference first, so a missing file is
                    // reported the same way on every platform.
                    #[cfg(not(unix))]
                    if y_option == "c" {
                        name_file(
                            file_path,
                            config.follow.root_metadata(file_path).map_err(From::from),
                        )?;
                        return Err(From::from(format!(
                            "{}: change times are not available on this platform",
                            args[i]
                        )));
                    }
                    i += 1;
                    let matcher =
                        NewerOptionMatcher::new(&x_option, &y_option, file_path, config.follow);
                    Some(name_file(file_path, matcher)?.into_box())
                }
            }
        };
        i += 1;
        if config.help_requested || config.version_requested {
            // Ignore anything, even invalid expressions, after -help/-version
            open_bracket = None;
            break;
        }
        if let Some(submatcher) = possible_submatcher {
            after_and = false;
            if invert_next_matcher {
                top_level_matcher.new_and_condition(NotMatcher::new(submatcher));
                invert_next_matcher = false;
            } else {
                top_level_matcher.new_and_condition(submatcher);
            }
        }
        if is_testing_criterion(predicate) {
            config.last_non_option = Some(argument.to_string());
        }
    }
    if let Some(open_bracket_index) = open_bracket {
        return Err(ParseError::new(
            "invalid expression; I was expecting to find a ')' somewhere but \
             did not see one.",
        )
        .at(open_bracket_index)
        .with_label("this parenthesis is never closed")
        .into());
    }
    Ok((i, top_level_matcher.build()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::find::tests::fix_up_slashes;
    use crate::find::tests::FakeDependencies;

    /// Helper function for tests to get a [WalkEntry] object. root should
    /// probably be a string starting with `test_data/` (cargo's tests run with
    /// a working directory set to the root findutils folder).
    pub fn get_dir_entry_for(root: &str, path: &str) -> WalkEntry {
        get_dir_entry_follow(root, path, Follow::Never)
    }

    /// Get a [WalkEntry] with an explicit [Follow] flag.
    pub fn get_dir_entry_follow(root: &str, path: &str, follow: Follow) -> WalkEntry {
        let root = fix_up_slashes(root);
        let root = Path::new(&root);

        let path = fix_up_slashes(path);
        let path = if path.is_empty() {
            root.to_owned()
        } else {
            root.join(path)
        };

        let depth = path.components().count() - root.components().count();
        WalkEntry::new(path, depth, follow)
    }

    #[test]
    fn build_top_level_matcher_name() {
        let abbbc_lower = get_dir_entry_for("./test_data/simple", "abbbc");
        let abbbc_upper = get_dir_entry_for("./test_data/simple/subdir", "ABBBC");
        let mut config = Config::default();
        let deps = FakeDependencies::new();

        let matcher = build_top_level_matcher(&["-name", "a*c"], &mut config).unwrap();

        assert!(matcher.matches(&abbbc_lower, &mut deps.new_matcher_io()));
        assert!(!matcher.matches(&abbbc_upper, &mut deps.new_matcher_io()));
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/simple/abbbc\n")
        );
    }

    #[test]
    fn build_top_level_matcher_iname() {
        let abbbc_lower = get_dir_entry_for("./test_data/simple", "abbbc");
        let abbbc_upper = get_dir_entry_for("./test_data/simple/subdir", "ABBBC");
        let mut config = Config::default();
        let deps = FakeDependencies::new();

        let matcher = build_top_level_matcher(&["-iname", "a*c"], &mut config).unwrap();

        assert!(matcher.matches(&abbbc_lower, &mut deps.new_matcher_io()));
        assert!(matcher.matches(&abbbc_upper, &mut deps.new_matcher_io()));
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/simple/abbbc\n./test_data/simple/subdir/ABBBC\n")
        );
    }

    #[test]
    fn build_top_level_matcher_not() {
        for arg in &["-not", "!"] {
            let abbbc_lower = get_dir_entry_for("./test_data/simple", "abbbc");
            let mut config = Config::default();
            let deps = FakeDependencies::new();

            let matcher =
                build_top_level_matcher(&[arg, "-name", "does_not_exist"], &mut config).unwrap();

            assert!(matcher.matches(&abbbc_lower, &mut deps.new_matcher_io()));
            assert_eq!(
                deps.get_output_as_string(),
                fix_up_slashes("./test_data/simple/abbbc\n")
            );
        }
    }

    #[test]
    fn build_top_level_matcher_not_double_negation() {
        for arg in &["-not", "!"] {
            let abbbc_lower = get_dir_entry_for("./test_data/simple", "abbbc");
            let mut config = Config::default();
            let deps = FakeDependencies::new();

            let matcher =
                build_top_level_matcher(&[arg, arg, "-name", "abbbc"], &mut config).unwrap();

            assert!(matcher.matches(&abbbc_lower, &mut deps.new_matcher_io()));
            assert_eq!(
                deps.get_output_as_string(),
                fix_up_slashes("./test_data/simple/abbbc\n")
            );

            config = Config::default();
            let matcher =
                build_top_level_matcher(&[arg, arg, "-name", "does_not_exist"], &mut config)
                    .unwrap();

            assert!(!matcher.matches(&abbbc_lower, &mut deps.new_matcher_io()));
        }
    }

    #[rstest::rstest]
    #[case::missing_argument_iname(&["-iname"], "missing argument to `-iname'")]
    #[case::missing_argument_name(&["-name"], "missing argument to `-name'")]
    #[case::missing_argument_type(&["-type"], "missing argument to `-type'")]
    #[case::starts_with_or(&["-or", "-true"], "invalid expression; you have used a binary operator '-or' with nothing before it.")]
    #[case::starts_with_o(&["-o", "-true"], "invalid expression; you have used a binary operator '-o' with nothing before it.")]
    #[case::starts_with_and(&["-and", "-true"], "invalid expression; you have used a binary operator '-and' with nothing before it.")]
    #[case::starts_with_a(&["-a", "-true"], "invalid expression; you have used a binary operator '-a' with nothing before it.")]
    #[case::starts_with_comma(&[",", "-true"], "invalid expression; you have used a binary operator ',' with nothing before it.")]
    #[case::comma_after_o(&["-true", "-o", ",", "-true"], "invalid expression; you have used a binary operator ',' with nothing before it.")]
    #[case::a_after_a(&["-true", "-a", "-a", "-true"], "invalid expression; you have used a binary operator '-a' with nothing before it.")]
    #[case::and_after_a(&["-true", "-a", "-and", "-true"], "invalid expression; you have used a binary operator '-and' with nothing before it.")]
    #[case::o_after_a(&["-true", "-a", "-o", "-true"], "invalid expression; you have used a binary operator '-o' with nothing before it.")]
    #[case::or_after_a(&["-true", "-a", "-or", "-true"], "invalid expression; you have used a binary operator '-or' with nothing before it.")]
    #[case::comma_after_a(&["-true", "-a", ",", "-true"], "invalid expression; you have used a binary operator ',' with nothing before it.")]
    // An operator left dangling at the end names only itself; one cut off
    // by a ')' names both, since the ')' is what ended the expression.
    #[case::only_not(&["-not"], "expected an expression after '-not'")]
    #[case::only_bang(&["!"], "expected an expression after '!'")]
    #[case::ends_with_or(&["-true", "-or"], "expected an expression after '-or'")]
    #[case::ends_with_o(&["-true", "-o"], "expected an expression after '-o'")]
    #[case::ends_with_a(&["-true", "-a"], "expected an expression after '-a'")]
    #[case::ends_with_comma(&["-true", ","], "expected an expression after ','")]
    #[case::false_ends_with_comma(&["-false", ","], "expected an expression after ','")]
    #[case::or_before_bracket(&["(", "-empty", "-or", ")"], "expected an expression between '-or' and ')'")]
    #[case::bang_before_bracket(&["(", "!", ")", "-print"], "expected an expression between '!' and ')'")]
    #[case::not_enough_brackets(&["-true", "("], "invalid expression; I was expecting to find a ')' somewhere but did not see one.")]
    #[case::too_many_brackets(&["-type", "f", "(", "-name", "*.txt", ")", ")"], "you have too many ')'")]
    #[case::empty_brackets(&["-true", "(", ")"], "invalid expression; empty parentheses are not allowed.")]
    fn build_top_level_matcher_rejects_malformed_expression(
        #[case] args: &[&str],
        #[case] expected: &str,
    ) {
        match build_top_level_matcher(args, &mut Config::default()) {
            Err(e) => assert_eq!(e.to_string(), expected),
            Ok(_) => panic!("{args:?} should fail to parse"),
        }
    }

    #[test]
    fn build_top_level_matcher_dash_a_works() {
        for arg in &["-a", "-and"] {
            let abbbc = get_dir_entry_for("./test_data/simple", "abbbc");
            let mut config = Config::default();
            let deps = FakeDependencies::new();

            // build a matcher using an explicit -a argument
            let matcher = build_top_level_matcher(&["-true", arg, "-true"], &mut config).unwrap();
            assert!(matcher.matches(&abbbc, &mut deps.new_matcher_io()));
            assert_eq!(
                deps.get_output_as_string(),
                fix_up_slashes("./test_data/simple/abbbc\n")
            );
        }
    }

    #[test]
    fn build_top_level_matcher_or_works() {
        let abbbc = get_dir_entry_for("./test_data/simple", "abbbc");
        for args in &[
            ["-true", "-o", "-false"],
            ["-false", "-o", "-true"],
            ["-true", "-o", "-true"],
        ] {
            let mut config = Config::default();
            let deps = FakeDependencies::new();

            let matcher = build_top_level_matcher(args, &mut config).unwrap();

            assert!(matcher.matches(&abbbc, &mut deps.new_matcher_io()));
            assert_eq!(
                deps.get_output_as_string(),
                fix_up_slashes("./test_data/simple/abbbc\n")
            );
        }

        let mut config = Config::default();
        let deps = FakeDependencies::new();

        let matcher = build_top_level_matcher(&["-false", "-o", "-false"], &mut config).unwrap();

        assert!(!matcher.matches(&abbbc, &mut deps.new_matcher_io()));
        assert_eq!(deps.get_output_as_string(), "");
    }

    #[test]
    fn build_top_level_matcher_and_works() {
        let abbbc = get_dir_entry_for("./test_data/simple", "abbbc");
        for args in &[
            ["-true", "-false"],
            ["-false", "-true"],
            ["-false", "-false"],
        ] {
            let mut config = Config::default();
            let deps = FakeDependencies::new();

            let matcher = build_top_level_matcher(args, &mut config).unwrap();

            assert!(!matcher.matches(&abbbc, &mut deps.new_matcher_io()));
            assert_eq!(deps.get_output_as_string(), "");
        }

        let mut config = Config::default();
        let deps = FakeDependencies::new();

        let matcher = build_top_level_matcher(&["-true", "-true"], &mut config).unwrap();

        assert!(matcher.matches(&abbbc, &mut deps.new_matcher_io()));
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/simple/abbbc\n")
        );
    }

    #[test]
    fn build_top_level_matcher_list_works() {
        let abbbc = get_dir_entry_for("./test_data/simple", "abbbc");
        let args = ["-true", "-print", "-false", ",", "-print", "-false"];
        let mut config = Config::default();
        let deps = FakeDependencies::new();

        let matcher = build_top_level_matcher(&args, &mut config).unwrap();

        // final matcher returns false, so list matcher should too
        assert!(!matcher.matches(&abbbc, &mut deps.new_matcher_io()));
        // two print matchers means doubled output
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/simple/abbbc\n./test_data/simple/abbbc\n")
        );
    }

    #[test]
    fn build_top_level_matcher_can_use_bracket_as_arg() {
        let mut config = Config::default();
        // make sure that if we use a bracket as an argument (e.g. to -name)
        // then it isn't viewed as a bracket
        build_top_level_matcher(&["-name", "("], &mut config).unwrap();
        build_top_level_matcher(&["-name", ")"], &mut config).unwrap();
    }

    #[test]
    fn build_top_level_matcher_brackets_work() {
        let abbbc = get_dir_entry_for("./test_data/simple", "abbbc");
        // same as true | ( false & false) = true
        let args_without = ["-true", "-o", "-false", "-false"];
        // same as (true | false) & false = false
        let args_with = ["(", "-true", "-o", "-false", ")", "-false"];
        let mut config = Config::default();
        let deps = FakeDependencies::new();

        {
            let matcher = build_top_level_matcher(&args_without, &mut config).unwrap();
            assert!(matcher.matches(&abbbc, &mut deps.new_matcher_io()));
        }
        {
            let matcher = build_top_level_matcher(&args_with, &mut config).unwrap();
            assert!(!matcher.matches(&abbbc, &mut deps.new_matcher_io()));
        }
    }

    #[test]
    fn build_top_level_matcher_not_and_brackets_work() {
        let abbbc = get_dir_entry_for("./test_data/simple", "abbbc");
        // same as (true & !(false)) | true = true
        let args_without = ["-true", "-not", "-false", "-o", "-true"];
        // same as true & !(false | true) = false
        let args_with = ["-true", "-not", "(", "-false", "-o", "-true", ")"];
        let mut config = Config::default();
        let deps = FakeDependencies::new();

        {
            let matcher = build_top_level_matcher(&args_without, &mut config).unwrap();
            assert!(matcher.matches(&abbbc, &mut deps.new_matcher_io()));
        }
        {
            let matcher = build_top_level_matcher(&args_with, &mut config).unwrap();
            assert!(!matcher.matches(&abbbc, &mut deps.new_matcher_io()));
        }
    }

    #[test]
    fn build_top_level_matcher_follow_config() {
        let mut config = Config::default();

        build_top_level_matcher(&["-follow"], &mut config).unwrap();

        assert_eq!(config.follow, Follow::Always);
    }

    #[rstest::rstest]
    #[case(ComparableValue::LessThan(0), 0, false)]
    #[case(ComparableValue::LessThan(u64::MAX), 0, true)]
    #[case(ComparableValue::LessThan(0), u64::MAX, false)]
    #[case(ComparableValue::LessThan(u64::MAX), u64::MAX, false)]
    #[case(ComparableValue::EqualTo(0), 0, true)]
    #[case(ComparableValue::EqualTo(u64::MAX), 0, false)]
    #[case(ComparableValue::EqualTo(0), u64::MAX, false)]
    #[case(ComparableValue::EqualTo(u64::MAX), u64::MAX, true)]
    #[case(ComparableValue::MoreThan(0), 0, false)]
    #[case(ComparableValue::MoreThan(u64::MAX), 0, false)]
    #[case(ComparableValue::MoreThan(0), u64::MAX, true)]
    #[case(ComparableValue::MoreThan(u64::MAX), u64::MAX, false)]
    fn comparable_value_matches(
        #[case] comparable: ComparableValue,
        #[case] value: u64,
        #[case] expected: bool,
    ) {
        assert_eq!(comparable.matches(value), expected);
    }

    #[rstest::rstest]
    #[case(ComparableValue::LessThan(0), 0, false)]
    #[case(ComparableValue::LessThan(u64::MAX), 0, true)]
    #[case(ComparableValue::LessThan(0), i64::MAX, false)]
    #[case(ComparableValue::LessThan(u64::MAX), i64::MAX, true)]
    #[case(ComparableValue::LessThan(0), i64::MIN, true)]
    #[case(ComparableValue::LessThan(u64::MAX), i64::MIN, true)]
    #[case(ComparableValue::EqualTo(0), 0, true)]
    #[case(ComparableValue::EqualTo(u64::MAX), 0, false)]
    #[case(ComparableValue::EqualTo(0), i64::MAX, false)]
    #[case(ComparableValue::EqualTo(u64::MAX), i64::MAX, false)]
    #[case(ComparableValue::EqualTo(i64::MAX as u64), i64::MAX, true)]
    #[case(ComparableValue::EqualTo(0), i64::MIN, false)]
    #[case(ComparableValue::EqualTo(u64::MAX), i64::MIN, false)]
    #[case(ComparableValue::MoreThan(0), 0, false)]
    #[case(ComparableValue::MoreThan(u64::MAX), 0, false)]
    #[case(ComparableValue::MoreThan(0), i64::MAX, true)]
    #[case(ComparableValue::MoreThan(u64::MAX), i64::MAX, false)]
    #[case(ComparableValue::MoreThan(0), i64::MIN, false)]
    #[case(ComparableValue::MoreThan(u64::MAX), i64::MIN, false)]
    fn comparable_value_imatches(
        #[case] comparable: ComparableValue,
        #[case] value: i64,
        #[case] expected: bool,
    ) {
        assert_eq!(comparable.imatches(value), expected);
    }

    #[test]
    fn build_top_level_matcher_bad_ctime_value() {
        let mut config = Config::default();

        if let Err(e) = build_top_level_matcher(&["-ctime", "-123."], &mut config) {
            assert!(
                e.to_string().contains("Expected a decimal integer"),
                "bad description: {e}"
            );
        } else {
            panic!("parsing a bad ctime value should fail");
        }
    }

    #[test]
    fn build_top_level_exec_not_enough_args() {
        let mut config = Config::default();

        if let Err(e) = build_top_level_matcher(&["-exec"], &mut config) {
            assert!(e.to_string().contains("missing argument"));
        } else {
            panic!("parsing argument list with exec and no executable or semi-colon should fail");
        }

        if let Err(e) = build_top_level_matcher(&["-exec", ";"], &mut config) {
            assert!(e.to_string().contains("missing argument"));
        } else {
            panic!("parsing argument list with exec and no executable should fail");
        }

        if let Err(e) = build_top_level_matcher(&["-exec", "foo"], &mut config) {
            assert!(e.to_string().contains("missing argument"));
        } else {
            panic!("parsing argument list with exec and no executable should fail");
        }

        if let Err(e) = build_top_level_matcher(&["-exec", "+"], &mut config) {
            assert!(e.to_string().contains("missing argument"));
        } else {
            panic!("parsing argument list with exec and no executable should fail");
        }

        if let Err(e) = build_top_level_matcher(&["-exec", "foo", "+"], &mut config) {
            assert!(e.to_string().contains("missing argument"));
        } else {
            panic!("parsing argument list with exec and no brackets should fail");
        }

        if let Err(e) = build_top_level_matcher(&["-exec", "{}", "+"], &mut config) {
            assert!(e.to_string().contains("missing argument"));
        } else {
            panic!("parsing argument list with exec and no executable should fail");
        }

        if let Err(e) = build_top_level_matcher(&["-exec", "foo", "{}", "foo", "+"], &mut config) {
            assert!(e.to_string().contains("missing argument"));
        } else {
            panic!("parsing argument list with exec and + not following {{}} should fail");
        }
    }

    #[test]
    fn build_top_level_exec_should_eat_args() {
        let mut config = Config::default();
        build_top_level_matcher(&["-exec", "foo", "-o", "(", ";"], &mut config)
            .expect("parsing argument list with exec that takes brackets and -os should work");
    }

    #[test]
    fn build_top_level_exec_plus_semicolon() {
        let mut config = Config::default();
        build_top_level_matcher(&["-exec", "foo", "{}", "foo", "+", ";"], &mut config)
            .expect("only {} + should be considered a multi-exec");
    }

    #[test]
    fn build_top_level_ok_not_enough_args() {
        // -ok follows the same validation rules as -exec for missing arguments.
        let mut config = Config::default();
        if let Err(e) = build_top_level_matcher(&["-ok"], &mut config) {
            assert!(e.to_string().contains("missing argument"));
        } else {
            panic!("parsing -ok with no executable or semicolon should fail");
        }

        if let Err(e) = build_top_level_matcher(&["-ok", ";"], &mut config) {
            assert!(e.to_string().contains("missing argument"));
        } else {
            panic!("parsing -ok with no executable should fail");
        }

        if let Err(e) = build_top_level_matcher(&["-ok", "foo"], &mut config) {
            assert!(e.to_string().contains("missing argument"));
        } else {
            panic!("parsing -ok without terminating ';' should fail");
        }
    }

    #[test]
    fn build_top_level_ok_missing_semicolon() {
        let mut config = Config::default();
        build_top_level_matcher(&["-ok", "echo", "{}"], &mut config)
            .err()
            .expect("parsing -ok without ';' should fail");
    }

    #[test]
    fn build_top_level_ok_parses_correctly() {
        let mut config = Config::default();
        build_top_level_matcher(&["-ok", "echo", "{}", ";"], &mut config)
            .expect("-ok with executable, {} and ';' should succeed");
    }

    #[test]
    #[cfg(unix)]
    fn build_top_level_ok_matches_with_confirmation() {
        // When the user confirms, -ok should match (run the command and return
        // its exit status).  When the user declines, -ok is false and the
        // command is not run.
        let abbbc = get_dir_entry_for("./test_data/simple", "abbbc");
        let mut config = Config::default();

        // Confirmed: -ok behaves like -exec (prints nothing; has_side_effects
        // suppresses the default print, same as -exec).
        let matcher = build_top_level_matcher(&["-ok", "true", ";"], &mut config).unwrap();
        let deps = FakeDependencies::new();
        deps.push_confirm_response(true);
        assert!(matcher.matches(&abbbc, &mut deps.new_matcher_io()));

        // Declined: -ok is false, so the default print fires.
        let matcher = build_top_level_matcher(&["-ok", "true", ";"], &mut config).unwrap();
        let deps = FakeDependencies::new();
        deps.push_confirm_response(false);
        assert!(!matcher.matches(&abbbc, &mut deps.new_matcher_io()));
    }

    #[test]
    fn build_top_level_multi_exec_too_many_holders() {
        let mut config = Config::default();
        if let Err(e) =
            build_top_level_matcher(&["-exec", "foo", "{}", "foo", "{}", "+", ";"], &mut config)
        {
            assert!(e.to_string().contains("Only one instance of {}"));
        } else {
            panic!("parsing argument list with more than one {{}} for + should fail");
        }
    }

    #[test]
    fn build_top_level_multi_exec_names_the_predicate() {
        for predicate in ["-exec", "-execdir"] {
            let mut config = Config::default();
            let err = build_top_level_matcher(&[predicate, "foo", "{}", "{}", "+"], &mut config)
                .err()
                .expect("more than one {} with + should fail");
            assert_eq!(
                err.to_string(),
                format!("Only one instance of {{}} is supported with {predicate} ... +")
            );
        }
    }

    #[test]
    fn build_top_level_multi_exec_counts_embedded_holders() {
        // An argument containing {} counts as an instance, even when the
        // {} is not the whole argument, and so does the executable.
        for args in [
            &["-exec", "foo", "a{}b", "{}", "+"][..],
            &["-exec", "foo", "{}x", "+", "{}", "+"][..],
            &["-exec", "{}", "{}", "+"][..],
        ] {
            let mut config = Config::default();
            let err = build_top_level_matcher(args, &mut config)
                .err()
                .expect("more than one {} with + should fail");
            assert_eq!(
                err.to_string(),
                "Only one instance of {} is supported with -exec ... +"
            );
        }
    }

    #[test]
    fn build_top_level_multi_exec_plus_must_follow_bare_holder() {
        // A '+' that does not directly follow '{}' is an ordinary argument,
        // so without a later ';' the command is unterminated.
        for args in [
            &["-exec", "foo", "{}x", "+"][..],
            &["-exec", "foo", "x{}y", "+"][..],
            &["-exec", "foo", "{}{}", "+"][..],
        ] {
            let mut config = Config::default();
            let err = build_top_level_matcher(args, &mut config)
                .err()
                .expect("'+' not after '{}' should not end the command");
            assert_eq!(err.to_string(), "missing argument to `-exec'");
        }

        // With a later ';' it is a -exec ... ; command that gets the '+'.
        for args in [
            &["-exec", "foo", "{}x", "+", ";"][..],
            &["-execdir", "foo", "x{}", "+", ";"][..],
        ] {
            let mut config = Config::default();
            build_top_level_matcher(args, &mut config)
                .expect("'+' not after '{}' is an argument of -exec ... ;");
        }
    }

    #[test]
    fn build_top_level_single_exec_allows_embedded_holders() {
        let mut config = Config::default();
        build_top_level_matcher(&["-exec", "foo", "a{}b", "{}", ";"], &mut config)
            .expect("-exec ... ; accepts any number of {}, embedded or not");
    }

    #[test]
    #[cfg(unix)]
    fn build_top_level_matcher_perm() {
        let abbbc = get_dir_entry_for("./test_data/simple", "abbbc");
        let mut config = Config::default();

        // this should match: abbbc is readable
        let matcher_readable = build_top_level_matcher(&["-perm", "-u+r"], &mut config).unwrap();
        // this shouldn't match: abbbc isn't executable
        let matcher_executable = build_top_level_matcher(&["-perm", "-u+x"], &mut config).unwrap();

        let deps = FakeDependencies::new();
        assert!(matcher_readable.matches(&abbbc, &mut deps.new_matcher_io()));
        assert_eq!(deps.get_output_as_string(), "./test_data/simple/abbbc\n");

        let deps = FakeDependencies::new();
        assert!(!matcher_executable.matches(&abbbc, &mut deps.new_matcher_io()));
        assert_eq!(deps.get_output_as_string(), "");
    }

    #[test]
    #[cfg(unix)]
    fn build_top_level_matcher_perm_bad() {
        let mut config = Config::default();
        if let Err(e) = build_top_level_matcher(&["-perm", "foo"], &mut config) {
            assert_eq!(e.to_string(), "invalid mode 'foo'");
        } else {
            panic!("-perm with bad mode pattern should fail");
        }

        if let Err(e) = build_top_level_matcher(&["-perm"], &mut config) {
            assert!(e.to_string().contains("missing argument"));
        } else {
            panic!("-perm with no mode pattern should fail");
        }
    }

    #[test]
    #[cfg(not(unix))]
    fn build_top_level_matcher_perm_not_unix() {
        let mut config = Config::default();
        if let Err(e) = build_top_level_matcher(&["-perm", "444"], &mut config) {
            assert!(e.to_string().contains("not available"));
        } else {
            panic!("-perm on non-unix systems shouldn't be available");
        }

        if let Err(e) = build_top_level_matcher(&["-perm"], &mut config) {
            assert!(e.to_string().contains("missing argument"));
        } else {
            panic!("-perm with no mode pattern should fail");
        }
    }

    #[test]
    fn convert_arg_to_comparable_value_test() {
        assert_eq!(
            convert_arg_to_comparable_value("test", "10").unwrap(),
            ComparableValue::EqualTo(10),
        );
        assert_eq!(
            convert_arg_to_comparable_value("test", "+10").unwrap(),
            ComparableValue::MoreThan(10),
        );
        assert_eq!(
            convert_arg_to_comparable_value("test", "-10").unwrap(),
            ComparableValue::LessThan(10),
        );

        assert_eq!(
            convert_arg_to_comparable_value("test", "-+10").unwrap(),
            ComparableValue::LessThan(10),
        );
        assert_eq!(
            convert_arg_to_comparable_value("test", "++10").unwrap(),
            ComparableValue::MoreThan(10),
        );
    }

    #[test]
    fn convert_time_arg_test() {
        for (arg, shown) in [
            ("nan", "nan"),
            ("NaN", "NaN"),
            ("-nan", "nan"),
            ("+NAN", "NAN"),
            // Two signs: one for the comparison, one on the value.
            ("--nan", "nan"),
            ("+-NaN", "NaN"),
        ] {
            let e = convert_time_arg("-mtime", arg).unwrap_err();
            assert_eq!(
                e.to_string(),
                format!("invalid not-a-number argument: `{shown}'"),
                "{arg}"
            );
        }
        // Three signs is too many, like `---1`: a plain invalid argument.
        for arg in ["---nan", "+--nan", "nana", "na", "inf"] {
            let e = convert_time_arg("-mtime", arg).unwrap_err();
            assert!(!e.to_string().contains("not-a-number"), "{arg}: {e}");
        }
        assert!(matches!(
            convert_time_arg("-mtime", "+-3"),
            Ok(ComparableValue::MoreThan(3))
        ));
        assert!(matches!(
            convert_time_arg("-mtime", "1"),
            Ok(ComparableValue::EqualTo(1))
        ));
    }

    #[test]
    fn convert_exception_arg_to_comparable_value_test() {
        let exception_args = ["1%2", "1%2%3", "1a2", "1%2a", "abc", "-", "+", "%"];

        for arg in exception_args {
            let comparable = convert_arg_to_comparable_value("test", arg);
            assert!(
                comparable.is_err(),
                "{} should be parse to Comparable correctly",
                arg
            );
        }
    }

    #[test]
    fn parse_date_str_to_timestamps_test() {
        // Dates without a zone are local time, as in GNU find.
        let local = |y, m, d, h, min, sec| {
            jiff::civil::date(y, m, d)
                .at(h, min, sec, 0)
                .to_zoned_datetime(jiff::tz::TimeZone::system())
                .unwrap()
                .timestamp()
                .as_nanosecond()
        };

        assert_eq!(
            parse_date_str_to_timestamps("jan 01, 2025 00:00:01"),
            Some(local(2025, 1, 1, 0, 0, 1))
        );
        assert_eq!(
            parse_date_str_to_timestamps("jan 01, 2025"),
            Some(local(2025, 1, 1, 0, 0, 0))
        );

        // An empty string is the start of today.
        let today = jiff::ZonedDateTime::now().date();
        let expected = today
            .at(0, 0, 0, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .unwrap()
            .timestamp()
            .as_nanosecond();
        assert_eq!(parse_date_str_to_timestamps(""), Some(expected));

        // A year of non-ASCII decimal digits must be rejected, not panic.
        assert_eq!(parse_date_str_to_timestamps("jan 01, ٠٠٠٠"), None);
        assert_eq!(parse_date_str_to_timestamps("not a date"), None);

        // ISO 8601 date and date-time, as accepted by GNU find.
        assert_eq!(
            parse_date_str_to_timestamps("2025-01-01"),
            Some(local(2025, 1, 1, 0, 0, 0))
        );
        assert_eq!(
            parse_date_str_to_timestamps("2025-01-01 00:00:01"),
            Some(local(2025, 1, 1, 0, 0, 1))
        );
        assert_eq!(
            parse_date_str_to_timestamps("2025-01-01T00:00"),
            Some(local(2025, 1, 1, 0, 0, 0))
        );

        // Other `date -d` forms, including sub-millisecond fractional seconds.
        assert_eq!(
            parse_date_str_to_timestamps("@1735689600"),
            Some(1_735_689_600_000_000_000)
        );
        assert_eq!(
            parse_date_str_to_timestamps("@1700000000.123456789"),
            Some(1_700_000_000_123_456_789)
        );
        assert_eq!(parse_date_str_to_timestamps("@-0.25"), Some(-250_000_000));
        assert_eq!(
            parse_date_str_to_timestamps("2025-01-01 10:00 +0000"),
            Some(1_735_725_600_000_000_000)
        );
        assert_eq!(
            parse_date_str_to_timestamps("1 Jan 2025"),
            Some(local(2025, 1, 1, 0, 0, 0))
        );
        assert!(parse_date_str_to_timestamps("yesterday").is_some());
    }

    #[test]
    fn parse_str_to_newer_args_test() {
        // test for error case
        let arg = parse_str_to_newer_args("");
        assert!(arg.is_none());

        // test for short options
        // -newer equivalent to -newermm
        let arg = parse_str_to_newer_args("-newer").unwrap();
        assert_eq!(("m".to_string(), "m".to_string()), arg);

        // -anewer equivalent to -neweram
        let arg = parse_str_to_newer_args("-anewer").unwrap();
        assert_eq!(("a".to_string(), "m".to_string()), arg);

        // -cnewer equivalent to - newercm
        let arg = parse_str_to_newer_args("-cnewer").unwrap();
        assert_eq!(("c".to_string(), "m".to_string()), arg);

        let x_options = ["a", "B", "c", "m"];
        let y_options = ["a", "B", "c", "m", "t"];

        for &x in &x_options {
            for &y in &y_options {
                let eq: (String, String) = (String::from(x), String::from(y));
                let arg = parse_str_to_newer_args(&format!("-newer{x}{y}")).unwrap();
                assert_eq!(eq, arg);
            }
        }

        // Trailing junk after a valid -newerXY form must not match.
        // GNU find reports these as unknown predicates (issue #782).
        assert!(parse_str_to_newer_args("-neweraBcmty").is_none());
        assert!(parse_str_to_newer_args("-newermmEXTRA").is_none());
        assert!(parse_str_to_newer_args("-neweramtz").is_none());
        assert!(parse_str_to_newer_args("-newera").is_none());
    }

    #[test]
    fn build_top_level_matcher_rejects_invalid_newer_predicate() {
        let mut config = Config::default();
        match build_top_level_matcher(&["-neweraBcmty"], &mut config) {
            Ok(_) => panic!("invalid -newerXY suffix must be rejected"),
            Err(err) => assert_eq!(err.to_string(), "unknown predicate `-neweraBcmty'"),
        }
    }

    #[test]
    #[cfg(not(unix))]
    fn build_top_level_matcher_rejects_newer_change_time_not_unix() {
        let mut config = Config::default();
        match build_top_level_matcher(&["-newermc", "test_data/simple"], &mut config) {
            Ok(_) => panic!("-newermc needs a change time, which non-unix systems don't have"),
            Err(err) => assert_eq!(
                err.to_string(),
                "-newermc: change times are not available on this platform"
            ),
        }
    }

    #[test]
    fn build_top_level_matcher_rejects_unknown_predicate() {
        let mut config = Config::default();
        match build_top_level_matcher(&["-notarealpredicate"], &mut config) {
            Ok(_) => panic!("unknown predicates must be rejected"),
            Err(err) => assert_eq!(err.to_string(), "unknown predicate `-notarealpredicate'"),
        }
    }

    /// Parses `args`, expecting a failure, and returns the index of the
    /// argument the resulting diagnostic points at.
    fn failing_arg_index(args: &[&str]) -> Option<usize> {
        let mut config = Config::default();
        let err = build_top_level_matcher(args, &mut config)
            .err()
            .expect("expression should have been rejected");
        err.downcast_ref::<ParseError>()
            .expect("expression errors should carry an argument index")
            .arg_index()
    }

    #[test]
    fn expression_errors_point_at_the_offending_argument() {
        // The predicate that is missing its argument, not the end of the list.
        assert_eq!(failing_arg_index(&["-true", "-a", "-name"]), Some(2));
        // The mistyped predicate.
        assert_eq!(failing_arg_index(&["-true", "-o", "-nmae", "x"]), Some(2));
        // The operator with nothing after it.
        assert_eq!(failing_arg_index(&["-true", "-o"]), Some(1));
        // The operator with nothing before it.
        assert_eq!(failing_arg_index(&["-o", "-true"]), Some(0));
        assert_eq!(failing_arg_index(&[",", "-true"]), Some(0));
        // The '(' that is never closed, rather than the end of the list.
        assert_eq!(failing_arg_index(&["-true", "(", "-false"]), Some(1));
        // The '(' of the empty pair, rather than its ')'.
        assert_eq!(failing_arg_index(&["-true", "(", ")"]), Some(1));
        // The ')' that has no opener.
        assert_eq!(failing_arg_index(&["-true", ")"]), Some(1));
    }

    #[test]
    fn unknown_predicates_suggest_a_close_match() {
        let mut config = Config::default();
        let err = build_top_level_matcher(&["-nmae", "x"], &mut config)
            .err()
            .expect("typo should have been rejected");
        // The suggestion travels as help text, leaving the message GNU-compatible.
        assert_eq!(err.to_string(), "unknown predicate `-nmae'");
        assert_eq!(
            err.downcast_ref::<ParseError>().unwrap().help(),
            Some("did you mean `-name'?")
        );
    }

    #[test]
    fn build_top_level_matcher_option_logical() {
        let mut config = Config::default();
        build_top_level_matcher(&["-maxdepth", "0", "-a", "-print"], &mut config)
            .expect("logical operators like -a should work with options");
        assert_eq!(config.max_depth, 0);
    }

    #[test]
    fn build_top_level_matcher_help_invalid() {
        let mut config = Config::default();
        build_top_level_matcher(&["(", "-help", "-a"], &mut config)
            .expect("-help should stop parsing");
        assert!(config.help_requested);
    }

    #[test]
    fn build_top_level_matcher_version_invalid() {
        let mut config = Config::default();
        build_top_level_matcher(&["(", "-version", "-o", ")", ")"], &mut config)
            .expect("-version should stop parsing");
        assert!(config.version_requested);
    }

    #[test]
    fn get_or_create_file_test() {
        use std::fs;

        let mut output_files = HashMap::new();

        // remove file if hard link file exist.
        // But you can't delete a file that doesn't exist,
        // so ignore the error returned here.
        let _ = fs::remove_file("test_data/get_or_create_file_test");

        // test create file
        let mut first = get_or_create_file("test_data/get_or_create_file_test", &mut output_files)
            .unwrap()
            .unwrap();
        let mut second = get_or_create_file(
            "test_data/../test_data/get_or_create_file_test",
            &mut output_files,
        )
        .unwrap()
        .unwrap();

        // Both handles move the same cursor.
        first.write_all(b"one ").unwrap();
        second.write_all(b"two ").unwrap();
        first.write_all(b"three").unwrap();
        assert_eq!(
            fs::read("test_data/get_or_create_file_test").unwrap(),
            b"one two three"
        );

        // A missing parent directory makes the creation fail even for root,
        // who could otherwise create (and truncate) any file.
        let result = get_or_create_file(
            "test_data/no_such_dir/get_or_create_file_test",
            &mut output_files,
        );
        assert!(result.is_err());

        let _ = fs::remove_file("test_data/get_or_create_file_test");
    }

    #[test]
    fn parse_numeric_id_accepts_leading_blanks() {
        assert_eq!(parse_numeric_id("0"), Some(0));
        assert_eq!(parse_numeric_id(" 0"), Some(0));
        assert_eq!(parse_numeric_id("  \t\n\x0b\x0c\r42"), Some(42));
        assert_eq!(parse_numeric_id(" 0 "), None);
        assert_eq!(parse_numeric_id(" "), None);
        assert_eq!(parse_numeric_id(""), None);
        assert_eq!(parse_numeric_id(" -1"), None);
        assert_eq!(parse_numeric_id("-1"), None);
        assert_eq!(parse_numeric_id(" 4294967296"), None);
        assert_eq!(parse_numeric_id(" 12abc"), None);

        let mut config = Config::default();
        assert!(build_top_level_matcher(&["-user", " 0"], &mut config).is_ok());
        assert!(build_top_level_matcher(&["-group", "\t0"], &mut config).is_ok());
        assert!(build_top_level_matcher(&["-user", " 0 "], &mut config).is_err());
        assert!(build_top_level_matcher(&["-group", " 0 "], &mut config).is_err());
    }
}
