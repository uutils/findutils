// Copyright 2017 Google Inc.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

pub mod error;
pub mod matchers;

use error::ParseError;
use matchers::{entry::dir_id, Follow, WalkEntry, WalkError};
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fs::Metadata;
use std::io::IsTerminal;
use std::io::{self, stderr, stdout, BufRead, BufReader, BufWriter, Read, Write};
use std::mem;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::SystemTime;
use uucore::error::strip_errno;
use uucore::fs::FileInformation;
use walkdir::cursor::Cursor;

pub struct Config {
    /// Whether to stay out of directories on other file systems (-xdev, -mount).
    same_file_system: bool,
    /// Whether to ignore the mount points themselves as well (-mount).
    skip_mount_points: bool,
    depth_first: bool,
    /// Whether -depth (or -d) was given, rather than implied by -delete.
    explicit_depth: bool,
    /// Whether the expression uses -prune.
    uses_prune: bool,
    /// Whether the expression uses -delete.
    uses_delete: bool,
    min_depth: usize,
    max_depth: usize,
    sorted_output: bool,
    help_requested: bool,
    version_requested: bool,
    debug_help_requested: bool,
    today_start: bool,
    no_leaf_dirs: bool,
    ignore_readdir_race: bool,
    warnings_enabled: bool,
    last_non_option: Option<String>,
    follow: Follow,
    files0_argument: Option<String>,
    /// Whether the expression uses -ok or -okdir, which prompt on stderr and
    /// read the answer from stdin when there is no terminal.
    interactive_exec: bool,
    /// Shared by every action that writes to standard output, so that a
    /// failed write is reported only once.
    stdout_errors: matchers::StdoutErrors,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            same_file_system: false,
            skip_mount_points: false,
            depth_first: false,
            explicit_depth: false,
            uses_prune: false,
            uses_delete: false,
            min_depth: 0,
            max_depth: usize::MAX,
            sorted_output: false,
            help_requested: false,
            version_requested: false,
            debug_help_requested: false,
            today_start: false,
            // Directory information and traversal are done by walkdir,
            // and this configuration field will exist as
            // a compatibility item for GNU findutils.
            no_leaf_dirs: false,
            ignore_readdir_race: false,
            warnings_enabled: false,
            last_non_option: None,
            follow: Follow::Never,
            files0_argument: None, // This option exclusively for -files0-from argument.
            interactive_exec: false,
            stdout_errors: matchers::StdoutErrors::default(),
        }
    }
}

/// Trait that encapsulates various dependencies (output, clocks, etc.) that we
/// might want to fake out for unit tests.
pub trait Dependencies {
    fn get_output(&self) -> &RefCell<dyn Write>;
    fn now(&self) -> SystemTime;
    /// Write `prompt` to stderr and return whether the user's response is
    /// affirmative (starts with 'y' or 'Y').
    ///
    /// POSIX specifies that -ok writes a prompt to stderr but leaves the input
    /// source implementation-defined.  GNU find reads from /dev/tty so that
    /// the answer comes from the real terminal even when stdin is redirected;
    /// BSD find reads from stdin unconditionally.
    fn confirm(&self, prompt: &str) -> bool;
}

/// How much output to gather before writing it when stdout is not a terminal.
const OUTPUT_BUFFER_SIZE: usize = 64 * 1024;

/// Struct that holds the dependencies we use when run as the real executable.
pub struct StandardDependencies {
    output: Rc<RefCell<dyn Write>>,
    now: SystemTime,
    /// Open handle to /dev/tty for reading -ok responses, or None when stdin
    /// is not a terminal (pipe/file) or we are on Windows.  Opened once at
    /// construction so we don't re-open it for every matched file.
    tty: Option<RefCell<BufReader<std::fs::File>>>,
}

impl StandardDependencies {
    #[must_use]
    pub fn new() -> Self {
        #[cfg(unix)]
        let tty = if std::io::stdin().is_terminal() {
            std::fs::File::open("/dev/tty")
                .ok()
                .map(|f| RefCell::new(BufReader::new(f)))
        } else {
            None
        };
        #[cfg(not(unix))]
        let tty = None;

        // Line-buffered at a terminal, otherwise written in blocks.
        let output: Rc<RefCell<dyn Write>> = if stdout().is_terminal() {
            Rc::new(RefCell::new(stdout()))
        } else {
            Rc::new(RefCell::new(BufWriter::with_capacity(
                OUTPUT_BUFFER_SIZE,
                stdout(),
            )))
        };

        Self {
            output,
            now: SystemTime::now(),
            tty,
        }
    }
}

impl Default for StandardDependencies {
    fn default() -> Self {
        Self::new()
    }
}

impl Dependencies for StandardDependencies {
    fn get_output(&self) -> &RefCell<dyn Write> {
        self.output.as_ref()
    }

    fn now(&self) -> SystemTime {
        self.now
    }

    fn confirm(&self, prompt: &str) -> bool {
        // POSIX requires the prompt on stderr.
        eprint!("{}", prompt);
        let _ = stderr().flush();

        // self.tty is Some when stdin was a terminal at startup: read from the
        // controlling terminal so responses come from the keyboard even when
        // stdin is occupied (e.g. `find -files0-from - -ok rm {} \;`).
        // Otherwise fall back to stdin — BSD find's behaviour, and what we
        // want when stdin is a pipe supplying scripted responses.
        if let Some(tty) = &self.tty {
            is_affirmative(&mut *tty.borrow_mut())
        } else {
            // Not through io::stdin(): its buffer would swallow the input
            // after the answer, which later readers of stdin still need.
            #[cfg(not(windows))]
            let stdin = Ok::<_, io::Error>(RawStdin);
            #[cfg(windows)]
            let stdin = std::os::windows::io::AsHandle::as_handle(&io::stdin())
                .try_clone_to_owned()
                .map(std::fs::File::from);
            stdin.is_ok_and(is_affirmative)
        }
    }
}

/// Stdin without a buffer. Reading a duplicate of the descriptor as a `File`
/// would also do, but std cannot duplicate one on WASI.
#[cfg(not(windows))]
struct RawStdin;

#[cfg(not(windows))]
impl Read for RawStdin {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        Ok(rustix::io::read(io::stdin(), buf)?)
    }
}

/// Reads one line, or up to EOF, and returns whether it starts with 'y' or 'Y'
/// after any whitespace. Takes bytes because the answer need not be UTF-8.
// Reading byte by byte is the point: a buffer would take more than the line.
#[allow(clippy::unbuffered_bytes)]
fn is_affirmative(input: impl Read) -> bool {
    let mut first = None;
    // bytes() asks for one byte at a time and retries when interrupted.
    for byte in input.bytes() {
        match byte {
            Ok(b'\n') => break,
            Ok(byte) if first.is_none() && !byte.is_ascii_whitespace() => first = Some(byte),
            Ok(_) => {}
            // Any other error declines, as does EOF with nothing read.
            Err(_) => return false,
        }
    }
    matches!(first, Some(b'y' | b'Y'))
}

/// The result of parsing the command-line arguments into useful forms.
struct ParsedInfo {
    matcher: Box<dyn self::matchers::Matcher>,
    paths: Vec<String>,
    /// Starting points supplied via `-files0-from`, read lazily so that an
    /// endless or very large input (e.g. `-files0-from /dev/urandom`) does not
    /// have to fit in memory.
    files0_paths: Option<Files0Paths>,
    config: Config,
}

/// Iterator over the NUL-separated starting points of `-files0-from`.
///
/// <https://www.gnu.org/software/findutils/manual/html_node/find_html/Starting-points.html>
struct Files0Paths {
    reader: Box<dyn BufRead>,
    /// The source as GNU find names it in diagnostics.
    source: String,
    /// How many entries have been read, empty ones included.
    position: usize,
    /// Set once an empty entry was skipped, which makes find exit with 1.
    skipped_empty: bool,
}

impl Files0Paths {
    fn new(reader: Box<dyn BufRead>, source: String) -> Self {
        Self {
            reader,
            source,
            position: 0,
            skipped_empty: false,
        }
    }
}

impl Iterator for Files0Paths {
    type Item = Result<String, Box<dyn Error>>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            let mut buffer = Vec::new();
            match self.reader.read_until(0, &mut buffer) {
                Err(e) => {
                    return Some(Err(format!(
                        "'{}': read error: {}",
                        self.source,
                        strip_errno(&e)
                    )
                    .into()));
                }
                Ok(0) => return None,
                Ok(_) => self.position += 1,
            }
            // A trailing separator terminates the name; without one we are at
            // EOF and the bytes read are still a name.
            if buffer.last() == Some(&0) {
                buffer.pop();
            }
            if buffer.is_empty() {
                // Skip it so as to avoid a file not found error.
                eprintln!(
                    "{}: '{}':{}: invalid zero-length file name",
                    program_name(),
                    self.source,
                    self.position
                );
                self.skipped_empty = true;
                continue;
            }
            return Some(String::from_utf8(buffer).map_err(Into::into));
        }
    }
}

/// The flags of `-D`, as GNU find lists them for `-D help`.
const DEBUG_FLAGS: &[(&str, &str)] = &[
    (
        "exec",
        "Show diagnostic information relating to -exec, -execdir, -ok and -okdir",
    ),
    (
        "opt",
        "Show diagnostic information relating to optimisation",
    ),
    ("rates", "Indicate how often each predicate succeeded"),
    ("search", "Navigate the directory tree verbosely"),
    ("stat", "Trace calls to stat(2) and lstat(2)"),
    (
        "time",
        "Show diagnostic information relating to time-of-day and timestamp comparisons",
    ),
    ("tree", "Display the expression tree"),
    ("all", "Set all of the debug flags (but help)"),
    ("help", "Explain the various -D options"),
];

/// Parse a pre-path `-H`/`-L`/`-P` flag cluster (such as `-H`, `-HL`, or
/// `-HLP`), returning the symlink-following mode of the last flag.
fn parse_follow_flags(arg: &str) -> Option<Follow> {
    let flags = arg.strip_prefix('-')?;
    let mut follow = None;
    for flag in flags.bytes() {
        follow = Some(match flag {
            b'H' => Follow::Roots,
            b'L' => Follow::Always,
            b'P' => Follow::Never,
            _ => return None,
        });
    }
    follow
}

/// Function to generate a `ParsedInfo` from the strings supplied on the command-line.
fn parse_args(args: &[&str]) -> Result<ParsedInfo, Box<dyn Error>> {
    let mut paths = vec![];
    let mut i = 0;
    let mut config = Config {
        warnings_enabled: std::io::stdin().is_terminal()
            && env::var_os("POSIXLY_CORRECT").is_none(),
        ..Config::default()
    };

    while i < args.len() {
        match args[i] {
            "-O0" | "-O1" | "-O2" | "-O3" => {
                // GNU find optimization level flag (ignored)
            }
            "-D" => {
                // GNU find's debug flags. The flags are checked but no debug
                // output is produced.
                let Some(flags) = args.get(i + 1) else {
                    return Err(ParseError::new("Missing argument after the -D option.")
                        .at(i)
                        .into());
                };
                if flags.is_empty() {
                    return Err(ParseError::new("Empty argument to the -D option.")
                        .at(i + 1)
                        .into());
                }
                for flag in flags.split(',').filter(|flag| !flag.is_empty()) {
                    if flag == "help" {
                        config.debug_help_requested = true;
                    } else if !DEBUG_FLAGS.iter().any(|(name, _)| *name == flag) {
                        eprintln!(
                            "{}: Ignoring unrecognised debug flag '{flag}'",
                            program_name()
                        );
                    }
                }
                i += 1;
                // GNU find lists the flags and exits 0 even if later
                // arguments would be invalid (`find -D help -bogus`).
                if config.debug_help_requested {
                    return Ok(ParsedInfo {
                        matcher: matchers::build_top_level_matcher(&[], &mut config)?,
                        paths: vec![],
                        files0_paths: None,
                        config,
                    });
                }
            }
            "--" => {
                // End of flags
                i += 1;
                break;
            }
            arg => {
                if let Some(follow) = parse_follow_flags(arg) {
                    config.follow = follow;
                } else {
                    break;
                }
            }
        }

        i += 1;
    }

    let paths_start = i;
    while i < args.len() && is_path_word(args[i]) && args[i] != "!" && args[i] != "(" {
        paths.push(args[i].to_string());
        i += 1;
    }
    // `.` is only the default when no starting point was given. An explicit
    // `.` still counts as a file operand for -files0-from below.
    let paths_given = i > paths_start;
    if !paths_given {
        paths.push(".".to_string());
    }
    // The matcher builder only sees the expression part of the command line, so
    // any argument index it reports has to be moved back to where that part
    // started.
    let matcher = matchers::build_top_level_matcher(&args[i..], &mut config)
        .map_err(|e| ParseError::shift(e, i))?;
    let mut files0_paths = None;
    if let Some(name) = &config.files0_argument {
        if paths_given {
            return Err(From::from(format!(
                "extra operand '{}'\n{}: file operands cannot be combined with -files0-from",
                paths[0],
                program_name()
            )));
        }
        let (reader, source): (Box<dyn BufRead>, String) = if name == "-" {
            // Both would read stdin, so the starting points and the answers to
            // the prompts would compete for the same bytes.  GNU find rejects
            // the combination rather than producing arbitrary results.
            if config.interactive_exec {
                return Err(From::from(
                    "when -ok or -okdir is in use, the option -files0-from \
                     cannot also read from standard input",
                ));
            }

            (Box::new(io::stdin().lock()), "(standard input)".to_string())
        } else {
            let file = std::fs::File::open(name)
                .map_err(|e| format!("cannot open '{name}' for reading: {}", strip_errno(&e)))?;

            #[cfg(unix)]
            if config.interactive_exec && is_file_stdin(&file)? {
                return Err(format!(
                    "when -ok or -okdir is in use, the option \
                     -files0-from cannot also read from standard input, but the \
                     file ('{name}') used for -files0-from appears to refer to the same \
                     file as the standard input"
                )
                .into());
            }

            (Box::new(BufReader::new(file)), name.clone())
        };

        files0_paths = Some(Files0Paths::new(reader, source));

        paths.clear();
    }
    Ok(ParsedInfo {
        matcher,
        paths,
        files0_paths,
        config,
    })
}

/// The device an entry is on, or `None` if it is unknown.
#[cfg(unix)]
fn device(metadata: Option<&Metadata>) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    metadata.map(MetadataExt::dev)
}

#[cfg(not(unix))]
fn device(_metadata: Option<&Metadata>) -> Option<u64> {
    None
}

#[cfg(unix)]
fn is_file_stdin(file: &std::fs::File) -> std::io::Result<bool> {
    let file_metadata = nix::sys::stat::fstat(file)?;
    let stdin_metadata = nix::sys::stat::fstat(io::stdin())?;

    Ok(file_metadata.st_dev == stdin_metadata.st_dev
        && file_metadata.st_ino == stdin_metadata.st_ino)
}

fn is_on_other_device(entry: &WalkEntry, root_device: Option<u64>) -> bool {
    root_device.is_some()
        && device(entry.metadata().ok()).is_some_and(|dev| Some(dev) != root_device)
}

/// How many directories to keep open. Beyond that, the ones closest to the
/// starting point are closed and their remaining entries accessed by path.
fn max_open_dirs() -> usize {
    #[cfg(unix)]
    let limit = rustix::process::getrlimit(rustix::process::Resource::Nofile).current;
    #[cfg(not(unix))]
    let limit: Option<u64> = None;
    // Leave the other half to the output files, -exec and so on.
    limit.map_or(128, |limit| (limit / 2).clamp(4, 128) as usize)
}

/// The walk through a starting point.
///
/// `CursorBuilder::contents_first` returns a directory only after its contents, when
/// reading it has already renewed its access time and -delete or -exec may have
/// changed it further. So -depth is done here: a directory is held back, with
/// the metadata it had before, until its contents are done.
struct Walk<'a> {
    entries: Cursor,
    root: &'a Path,
    config: &'a Config,
    /// The device to stay on, for -xdev and -mount.
    device: Option<u64>,
    /// The directories that contain the starting point, for the loops of -L.
    above_root: Vec<FileInformation>,
    /// With -L -sorted, the dangling links, which walkdir gives before the
    /// sorted entries of their directory.
    dangling: BTreeMap<PathBuf, WalkEntry>,
    /// The directories whose contents are not finished, outermost first.
    held: Vec<WalkEntry>,
    /// What comes after them, last first.
    next: Vec<Result<WalkEntry, WalkError>>,
}

impl Walk<'_> {
    /// The next entry, with directories before their contents.
    fn read(&mut self) -> Option<Result<WalkEntry, WalkError>> {
        loop {
            if let Some(next) = self.next.pop() {
                return Some(next);
            }
            let result = self.entries.next();
            let result =
                result.map(|entry| WalkEntry::from_walkdir(entry, self.root, self.config.follow));
            let is_loop = matches!(&result, Some(Ok(entry)) if entry.is_loop(&self.above_root));
            match &result {
                // Not returned: the error for it comes next.
                _ if is_loop => {}
                Some(Ok(entry))
                    if self.config.sorted_output
                        && self.config.follow == Follow::Always
                        && entry.depth() > 0
                        && entry.file_type().is_symlink() =>
                {
                    let link = WalkEntry::new(entry.path(), entry.depth(), Follow::Never);
                    self.dangling.insert(entry.path().into(), link);
                    continue;
                }
                // walkdir has its own idea of what a link given as starting point leads
                // to. If it changed since, don't list what the tests don't see.
                Some(Ok(entry)) if entry.depth() == 0 && !entry.file_type().is_dir() => {
                    self.entries.skip_current_dir();
                }
                // walkdir would open it, which may fail, to find this out.
                Some(Ok(entry))
                    if entry.file_type().is_dir() && is_on_other_device(entry, self.device) =>
                {
                    self.entries.skip_current_dir();
                }
                _ => {}
            }
            if self.dangling.is_empty() && !is_loop {
                return result;
            }
            let later_links = match &result {
                Some(Ok(entry)) => self.dangling.split_off(entry.path()),
                // Can come before the sorted entries too.
                Some(Err(_)) => return result,
                None => BTreeMap::new(),
            };
            let earlier_links = mem::replace(&mut self.dangling, later_links);
            if !is_loop {
                self.next.extend(result);
            }
            self.next.extend(earlier_links.into_values().rev().map(Ok));
        }
    }
}

impl Iterator for Walk<'_> {
    type Item = Result<WalkEntry, WalkError>;

    fn next(&mut self) -> Option<Self::Item> {
        if !self.config.depth_first {
            return self.read();
        }
        loop {
            let Some(result) = self.read() else {
                return self.held.pop().map(Ok);
            };
            let finished = self.held.last().is_some_and(|dir| match &result {
                Ok(entry) => dir.depth() >= entry.depth(),
                // An error from reading `dir` has its depth too, but comes before it.
                Err(err) => {
                    err.depth().is_some_and(|depth| dir.depth() >= depth)
                        && err.path() != Some(dir.path())
                }
            });
            if finished {
                self.next.push(result);
                return self.held.pop().map(Ok);
            }
            match result {
                Ok(entry) if entry.file_type().is_dir() => {
                    // Only fills the cache: an error is reported by what uses the metadata.
                    let _ = entry.metadata();
                    self.held.push(entry);
                }
                result => return Some(result),
            }
        }
    }
}

fn process_dir(
    dir: &str,
    config: &Config,
    deps: &dyn Dependencies,
    matcher: &dyn matchers::Matcher,
    quit: &mut bool,
) -> i32 {
    // min_depth is applied in the loop below: Cursor does not apply it to
    // broken symlinks, which it returns as errors.
    let mut walkdir = Cursor::builder()
        .max_depth(config.max_depth)
        .same_file_system(config.same_file_system)
        .follow_links(config.follow == Follow::Always)
        .follow_root_links(config.follow != Follow::Never)
        .max_open(max_open_dirs());
    if config.sorted_output {
        walkdir = walkdir.sort_by_file_name();
    }

    // Looked up here because -mindepth can hide the starting point's own entry.
    let root_device = if config.same_file_system {
        device(config.follow.root_metadata(dir).ok().as_ref())
    } else {
        None
    };

    let mut above_root = vec![];
    if config.follow == Follow::Always {
        let root = Path::new(dir).canonicalize().unwrap_or_default();
        above_root.extend(root.ancestors().skip(1).filter_map(dir_id));
    }

    let mut ret = 0;

    // Slightly yucky loop handling here :-(. See docs for
    // Cursor::skip_current_dir for explanation.
    let mut it = Walk {
        entries: walkdir.build(dir),
        root: dir.as_ref(),
        config,
        device: root_device,
        above_root,
        dangling: BTreeMap::new(),
        held: vec![],
        next: vec![],
    };
    // As Cursor seems not providing a function to check its stack,
    // using current_dir is a workaround to check leaving directory.
    let mut current_dir: Option<PathBuf> = None;
    while let Some(result) = it.next() {
        match result {
            // With -ignore_readdir_race, an entry that vanished after its
            // parent directory was read is not an error.  Starting points
            // (depth 0) are still reported, as GNU find does.
            Err(err)
                if config.ignore_readdir_race
                    && err.is_not_found()
                    && err.depth().is_some_and(|depth| depth > 0) => {}
            Err(err) => {
                ret = 1;
                let mut matcher_io = matchers::MatcherIO::for_walk(deps, dir.as_ref(), config);
                let message = strip_errno(&io::Error::from(&err));
                match err.path() {
                    Some(path) if err.is_cycle() => matcher_io.report(format_args!(
                        "{}: File system loop detected; the following directory is part of the cycle: '{}'",
                        program_name(),
                        path.display()
                    )),
                    Some(path) => matcher_io.report(format_args!(
                        "{}: '{}': {message}",
                        program_name(),
                        path.display()
                    )),
                    None => matcher_io.report(format_args!("{}: {message}", program_name())),
                }
                // Nobody reads the output anymore.
                if matcher_io.should_quit() {
                    *quit = true;
                    break;
                }
            }
            Ok(entry) if entry.depth() < config.min_depth => {}
            // Nothing to prune here: `Walk::read` already skipped the contents, so
            // skip_current_dir would skip the rest of the parent.
            Ok(entry) if config.skip_mount_points && is_on_other_device(&entry, root_device) => {}
            Ok(entry) => {
                let mut matcher_io = matchers::MatcherIO::for_walk(deps, dir.as_ref(), config);

                // A starting point gets its own -execdir batch, even when
                // it shares a working directory with its children (e.g. /).
                let new_dir = if entry.depth() == 0 {
                    None
                } else {
                    entry.path().parent()
                };
                if new_dir != current_dir.as_deref() {
                    if current_dir.is_some() {
                        matcher.finished_dir(&mut matcher_io);
                    }
                    current_dir = new_dir.map(std::path::Path::to_path_buf);
                }

                matcher.matches(&entry, &mut matcher_io);
                if entry.depth() == 0 {
                    matcher.finished_dir(&mut matcher_io);
                }
                match matcher_io.exit_code() {
                    0 => {}
                    code => ret = code,
                }
                if matcher_io.should_quit() {
                    *quit = true;
                    break;
                }
                // -prune does nothing under -depth: the directory's contents
                // have already been visited, and skipping now would skip the
                // rest of its parent instead.
                if matcher_io.should_skip_current_dir() && !config.depth_first {
                    it.entries.skip_current_dir();
                }
            }
        }
    }

    let mut matcher_io = matchers::MatcherIO::for_walk(deps, dir.as_ref(), config);
    if current_dir.is_some() {
        matcher.finished_dir(&mut matcher_io);
    }
    matcher.finished(&mut matcher_io);
    // This is implemented for exec +.
    match matcher_io.exit_code() {
        0 => {}
        code => ret = code,
    }
    // The flush before a pending batch may be what finds stdout closed.
    *quit |= matcher_io.should_quit();

    ret
}

fn do_find(args: &[&str], deps: &dyn Dependencies) -> Result<i32, Box<dyn Error>> {
    let paths_and_matcher = parse_args(args)?;
    if paths_and_matcher.config.debug_help_requested {
        let mut output = deps.get_output().borrow_mut();
        writeln!(output, "Valid arguments for -D:")?;
        for (name, help) in DEBUG_FLAGS {
            writeln!(output, "{name:<10} {help}")?;
        }
        output.flush()?;
        return Ok(0);
    }
    if paths_and_matcher.config.help_requested {
        print_help(deps)?;
        deps.get_output().borrow_mut().flush()?;
        return Ok(0);
    }
    if paths_and_matcher.config.version_requested {
        print_version(deps)?;
        deps.get_output().borrow_mut().flush()?;
        return Ok(0);
    }

    let mut files0_paths = paths_and_matcher.files0_paths;
    let paths: Box<dyn Iterator<Item = Result<String, Box<dyn Error>>>> =
        match files0_paths.as_mut() {
            Some(files0_paths) => Box::new(files0_paths),
            None => Box::new(paths_and_matcher.paths.into_iter().map(Ok)),
        };

    let mut ret = 0;
    let mut quit = false;
    for path in paths {
        let path = path?;
        let dir_ret = process_dir(
            &path,
            &paths_and_matcher.config,
            deps,
            &*paths_and_matcher.matcher,
            &mut quit,
        );
        if dir_ret != 0 {
            ret = dir_ret;
        }
        if quit {
            break;
        }
    }
    if ret == 0 && files0_paths.is_some_and(|files0_paths| files0_paths.skipped_empty) {
        ret = 1;
    }

    let mut matcher_io =
        matchers::MatcherIO::for_walk(deps, Path::new(""), &paths_and_matcher.config);
    matcher_io.flush_output();
    match matcher_io.exit_code() {
        0 => Ok(ret),
        code => Ok(code),
    }
}

fn print_help(deps: &dyn Dependencies) -> Result<(), io::Error> {
    writeln!(
        &mut deps.get_output().borrow_mut(),
        r"Usage: find [path...] [expression]

If no path is supplied then the current working directory is used by default.

Options (before paths):
 -P                       Never follow symbolic links (default)
 -L                       Follow symbolic links
 -H                       Follow symbolic links on the command line only
 -Olevel                  Optimization level (0-3, currently ignored)
 -D debugopts             Debug flags (checked, currently ignored); -D help lists them

Operators:
 ( EXPR )                 Force precedence
 ! EXPR / -not EXPR       Negate expression
 EXPR -a / -and EXPR      Logical AND (default)
 EXPR -o / -or EXPR       Logical OR
 EXPR , EXPR              List (both evaluated, result of last used)

Positional options:
 -daystart                Measure times from start of today
 -follow                  Dereference symbolic links
 -maxdepth N              Descend at most N levels
 -mindepth N              Do not apply tests at levels less than N
 -d / -depth              Process directory contents before directory itself
 -mount                   Ignore other file systems, including their mount points
 -xdev                    Do not descend into other file systems
 -noleaf                  Do not optimize by assuming 2+ hard links
 -ignore_readdir_race     Do not report files that vanish during the search
 -noignore_readdir_race   Report files that vanish during the search (default)
 -sorted                  Sort directory contents by name (non-standard)
 -regextype type          Set regex syntax (default: emacs)
 -files0-from file        Read starting points from file, NUL-separated
 -warn / -nowarn          Turn warning messages on or off

Tests:
 -name pattern            Base name matches shell pattern
 -iname pattern           Like -name but case-insensitive
 -path pattern            Full path matches shell pattern
 -ipath pattern           Like -path but case-insensitive
 -wholename pattern       Same as -path
 -iwholename pattern      Same as -ipath
 -lname pattern           Symlink target matches pattern
 -ilname pattern          Like -lname but case-insensitive
 -regex pattern           Full path matches regular expression
 -iregex pattern          Like -regex but case-insensitive
 -type [bcdflps]          File is of given type
 -xtype [bcdflps]         Like -type but check symlink target
 -fstype type             File is on filesystem of given type
 -size [+-]N[bcwkMG]      File uses N units of space
 -empty                   File is empty (regular file or directory)
 -newer file              Modified more recently than file
 -anewer file             Accessed more recently than file was modified
 -cnewer file             Status changed more recently than file was modified
 -newerXY ref             File's X time is newer than ref's Y time (X,Y: aBcmt)
 -ctime [+-]N             Status changed N*24 hours ago
 -atime [+-]N             Accessed N*24 hours ago
 -mtime [+-]N             Modified N*24 hours ago
 -cmin [+-]N              Status changed N minutes ago
 -amin [+-]N              Accessed N minutes ago
 -mmin [+-]N              Modified N minutes ago
 -perm [-/]mode           Permission bits match mode
 -samefile file           Same inode as file
 -readable                Readable by current user
 -writable                Writable by current user
 -executable              Executable by current user
 -user name/uid           Owned by user
 -nouser                  No user corresponds to file's UID
 -uid [+-]N               Numeric user ID matches
 -group name/gid          Owned by group
 -nogroup                 No group corresponds to file's GID
 -gid [+-]N               Numeric group ID matches
 -inum [+-]N              Inode number matches (Unix only)
 -links [+-]N             Hard link count matches (Unix only)
 -true                    Always true
 -false                   Always false

Actions:
 -print                   Print path followed by newline (default)
 -print0                  Print path followed by NUL
 -printf format           Print formatted string
 -fprint file             Like -print but write to file
 -fprint0 file            Like -print0 but write to file
 -fprintf file format     Like -printf but write to file
 -ls                      List in ls -dils format
 -fls file                Like -ls but write to file
 -exec command ;          Execute command for each file
 -exec command {{}} +       Execute command with multiple files
 -execdir command ;       Like -exec but in file's directory
 -execdir command {{}} +    Like -exec {{}} + but in file's directory
 -ok command ;            Like -exec but prompt user first
 -okdir command ;         Like -execdir but prompt user first
 -delete                  Delete files (implies -depth)
 -prune                   Do not descend into directory
 -quit                    Exit immediately
"
    )
}

fn print_version(deps: &dyn Dependencies) -> Result<(), io::Error> {
    writeln!(
        &mut deps.get_output().borrow_mut(),
        "find {}",
        env!("CARGO_PKG_VERSION")
    )
}

/// Whether a command-line word is a file name rather than an option: any
/// word not starting with `-`, or a lone `-`.
pub(crate) fn is_path_word(arg: &str) -> bool {
    arg == "-" || !arg.starts_with('-')
}

/// The name `find` was invoked as, for prefixing its messages: the base name
/// of argv[0], without the `.exe` that Windows executables carry.
pub fn program_name() -> &'static str {
    let name = uucore::util_name();
    let path = std::path::Path::new(name);
    if cfg!(windows)
        && path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"))
    {
        if let Some(stem) = path.file_stem().and_then(std::ffi::OsStr::to_str) {
            return stem;
        }
    }
    name
}

/// Does all the work for find.
///
/// All main has to do is pass in the command-line args and exit the process
/// with the exit code. Note that the first string in args is expected to be
/// the name of the executable.
pub fn find_main(args: &[&str], deps: &dyn Dependencies) -> i32 {
    match do_find(&args[1..], deps) {
        Ok(ret) => ret,
        Err(e) => {
            // This error is the one to report, not a failure to write.
            let _ = deps.get_output().borrow_mut().flush();
            // `do_find` was handed argv without the program name.
            let e = ParseError::shift(e, 1);
            // Only at a terminal or with `UUTILS_DIAG=always`, so captured
            // output (the GNU and bfs suites) keeps the single GNU line.
            let rendered = uucore::diagnostics::enabled()
                && e.downcast_ref::<ParseError>()
                    .is_some_and(|parse_error| parse_error.render(args));
            // The report heads itself with the same line.
            if !rendered {
                writeln!(&mut stderr(), "{}: {e}", program_name()).unwrap();
            }
            1
        }
    }
}

#[cfg(test)]
mod tests {

    use std::fs;
    use std::io::{Cursor, ErrorKind, Read};
    use std::time::Duration;
    use tempfile::Builder;

    #[cfg(unix)]
    use std::os::unix::fs::symlink;

    #[cfg(windows)]
    use std::os::windows::fs::symlink_file;

    use crate::find::matchers::time::ChangeTime;
    use crate::find::matchers::MatcherIO;

    use super::*;

    #[cfg(windows)]
    /// Windows-only bodge for converting between path separators.
    pub fn fix_up_slashes(path: &str) -> String {
        path.replace('/', "\\")
    }

    #[cfg(not(windows))]
    /// Do nothing equivalent of the above for non-windows systems.
    pub fn fix_up_slashes(path: &str) -> String {
        path.to_string()
    }

    /// A struct that implements Dependencies, but uses faked implementations,
    /// allowing us to check output, set the time returned by clocks etc.
    pub struct FakeDependencies {
        pub output: RefCell<Cursor<Vec<u8>>>,
        now: SystemTime,
        /// Preset responses for confirm(), consumed front-to-back.
        confirm_responses: RefCell<std::collections::VecDeque<bool>>,
    }

    impl<'a> FakeDependencies {
        pub fn new() -> Self {
            Self {
                output: RefCell::new(Cursor::new(Vec::<u8>::new())),
                now: SystemTime::now(),
                confirm_responses: RefCell::new(std::collections::VecDeque::new()),
            }
        }

        pub fn set_time(&mut self, new_time: SystemTime) {
            self.now = new_time;
        }

        pub fn new_matcher_io(&'a self) -> MatcherIO<'a> {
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
        #[cfg(unix)]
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

    #[test]
    fn parse_args_handles_single_dash() {
        // Apparently "-" should be treated as a directory name.
        let parsed_info = super::parse_args(&["-"]).expect("parsing should succeed");
        assert_eq!(parsed_info.paths, ["-"]);
    }

    #[test]
    fn parse_args_bad_flag() {
        //
        let result = super::parse_args(&["-asdadsafsfsadcs"]);
        if let Err(e) = result {
            assert_eq!(e.to_string(), "unknown predicate `-asdadsafsfsadcs'");
        } else {
            panic!("parse_args should have returned an error");
        }
    }

    #[test]
    fn parse_optimize_flag() {
        let parsed_info =
            super::parse_args(&["-O0", ".", "-print"]).expect("parsing should succeed");
        assert_eq!(parsed_info.paths, ["."]);
    }

    #[test]
    fn parse_h_flag() {
        let parsed_info = super::parse_args(&["-H"]).expect("parsing should succeed");
        assert_eq!(parsed_info.config.follow, Follow::Roots);
    }

    #[test]
    fn parse_l_flag() {
        let parsed_info = super::parse_args(&["-L"]).expect("parsing should succeed");
        assert_eq!(parsed_info.config.follow, Follow::Always);
    }

    #[test]
    fn parse_p_flag() {
        let parsed_info = super::parse_args(&["-P"]).expect("parsing should succeed");
        assert_eq!(parsed_info.config.follow, Follow::Never);
    }

    #[test]
    fn parse_flag_then_double_dash() {
        super::parse_args(&["-P", "--"]).expect("parsing should succeed");
    }

    #[test]
    fn parse_double_dash_then_flag() {
        super::parse_args(&["--", "-P"])
            .err()
            .expect("parsing should fail");
    }

    #[rstest::rstest]
    #[case(&["-HL"], Follow::Always, &["."])]
    #[case(&["-LH"], Follow::Roots, &["."])]
    #[case(&["-HLP"], Follow::Never, &["."])]
    #[case(&["-PHL"], Follow::Always, &["."])]
    #[case(&["-PLH"], Follow::Roots, &["."])]
    #[case(&["-HH"], Follow::Roots, &["."])]
    #[case(&["-HL", "-P"], Follow::Never, &["."])]
    #[case(&["-P", "-HL"], Follow::Always, &["."])]
    #[case(&["-O2", "-HL", "--", "dir"], Follow::Always, &["dir"])]
    fn parse_combined_follow_flags(
        #[case] args: &[&str],
        #[case] expected_follow: Follow,
        #[case] expected_paths: &[&str],
    ) {
        let parsed_info = super::parse_args(args).expect("parsing should succeed");
        assert_eq!(parsed_info.config.follow, expected_follow);
        assert_eq!(parsed_info.paths, expected_paths);
    }

    #[rstest::rstest]
    #[case(&["-HLX"], "-HLX")]
    #[case(&["--", "-HL"], "-HL")]
    #[case(&[".", "-HL"], "-HL")]
    #[case(&["-H", "-LX"], "-LX")]
    fn parse_invalid_combined_follow_flags(#[case] args: &[&str], #[case] bad: &str) {
        let err = super::parse_args(args).err().expect("parsing should fail");
        assert_eq!(err.to_string(), format!("unknown predicate `{bad}'"));
    }

    #[test]
    fn find_main_not_depth_first() {
        let deps = FakeDependencies::new();

        let rc = find_main(
            &["find", &fix_up_slashes("./test_data/simple"), "-sorted"],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes(
                "./test_data/simple\n\
                 ./test_data/simple/abbbc\n\
                 ./test_data/simple/subdir\n\
                 ./test_data/simple/subdir/ABBBC\n"
            )
        );
    }

    #[test]
    fn find_main_depth_first() {
        let deps = FakeDependencies::new();

        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/simple"),
                "-sorted",
                "-depth",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes(
                "./test_data/simple/abbbc\n\
                 ./test_data/simple/subdir/ABBBC\n\
                 ./test_data/simple/subdir\n\
                 ./test_data/simple\n"
            )
        );
    }

    #[test]
    fn find_maxdepth() {
        let deps = FakeDependencies::new();

        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/depth"),
                "-sorted",
                "-maxdepth",
                "2",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes(
                "./test_data/depth\n\
                 ./test_data/depth/1\n\
                 ./test_data/depth/1/2\n\
                 ./test_data/depth/1/f1\n\
                 ./test_data/depth/f0\n"
            )
        );
    }

    #[test]
    fn find_mindepth_greater_than_maxdepth() {
        // -mindepth greater than -maxdepth can never be satisfied, so for
        // accessible starting points find outputs nothing and succeeds,
        // matching GNU find.
        let deps = FakeDependencies::new();

        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/depth"),
                "-sorted",
                "-mindepth",
                "2",
                "-maxdepth",
                "1",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(deps.get_output_as_string(), "");
    }

    #[test]
    fn find_maxdepth_depth_first() {
        let deps = FakeDependencies::new();

        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/depth"),
                "-sorted",
                "-maxdepth",
                "2",
                "-depth",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes(
                "./test_data/depth/1/2\n\
                 ./test_data/depth/1/f1\n\
                 ./test_data/depth/1\n\
                 ./test_data/depth/f0\n\
                 ./test_data/depth\n"
            )
        );
    }

    #[test]
    fn find_prune() {
        let deps = FakeDependencies::new();

        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/depth"),
                "-sorted",
                "-print",
                ",",
                "-name",
                "1",
                "-prune",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes(
                "./test_data/depth\n\
                 ./test_data/depth/1\n\
                 ./test_data/depth/f0\n"
            )
        );
    }

    #[test]
    fn find_zero_maxdepth() {
        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/depth"),
                "-maxdepth",
                "0",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/depth\n")
        );
    }

    #[test]
    fn find_zero_maxdepth_depth_first() {
        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/depth"),
                "-maxdepth",
                "0",
                "-depth",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/depth\n")
        );
    }

    #[test]
    fn find_mindepth() {
        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/depth"),
                "-sorted",
                "-mindepth",
                "3",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes(
                "./test_data/depth/1/2/3\n\
                 ./test_data/depth/1/2/3/f3\n\
                 ./test_data/depth/1/2/f2\n"
            )
        );
    }

    #[test]
    fn find_mindepth_depth_first() {
        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/depth"),
                "-sorted",
                "-mindepth",
                "3",
                "-depth",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes(
                "./test_data/depth/1/2/3/f3\n\
                 ./test_data/depth/1/2/3\n\
                 ./test_data/depth/1/2/f2\n"
            )
        );
    }

    #[test]
    fn find_newer() {
        // create a temp directory and file that are newer than the static
        // files in the source tree.
        let new_dir = Builder::new().prefix("find_newer").tempdir().unwrap();

        let deps = FakeDependencies::new();

        let rc = find_main(
            &[
                "find",
                &new_dir.path().to_string_lossy(),
                "-newer",
                &fix_up_slashes("./test_data/simple/abbbc"),
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            format!("{}\n", new_dir.path().to_string_lossy())
        );

        // now do it the other way around, and nothing should be output
        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/simple/abbbc"),
                "-newer",
                &new_dir.path().to_string_lossy(),
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(deps.get_output_as_string(), "");
    }

    #[test]
    fn find_mtime() {
        let meta = fs::metadata("./test_data/simple/subdir/ABBBC").unwrap();

        // metadata can return errors like StringError("creation time is not available on this platform currently")
        // so skip tests that won't pass due to shortcomings in std::fs.
        if let Ok(file_time) = meta.modified() {
            file_time_helper(file_time, "-mtime");
        }
    }

    #[test]
    fn find_ctime() {
        let meta = fs::metadata("./test_data/simple/subdir/ABBBC").unwrap();

        // metadata can return errors like StringError("creation time is not available on this platform currently")
        // so skip tests that won't pass due to shortcomings in std::fs.
        if let Ok(file_time) = meta.changed() {
            file_time_helper(file_time, "-ctime");
        }
    }

    #[test]
    fn find_atime() {
        let meta = fs::metadata("./test_data/simple/subdir/ABBBC").unwrap();

        // metadata can return errors like StringError("creation time is not available on this platform currently")
        // so skip tests that won't pass due to shortcomings in std::fs.
        if let Ok(file_time) = meta.accessed() {
            file_time_helper(file_time, "-atime");
        }
    }

    /// Helper function for the `find_ctime/find_atime/find_mtime` tests.
    fn file_time_helper(file_time: SystemTime, arg: &str) {
        // check file time matches a file that's old enough
        {
            let mut deps = FakeDependencies::new();
            deps.set_time(file_time);

            let rc = find_main(
                &[
                    "find",
                    &fix_up_slashes("./test_data/simple/subdir"),
                    "-type",
                    "f",
                    arg,
                    "0",
                ],
                &deps,
            );

            assert_eq!(rc, 0);
            assert_eq!(
                deps.get_output_as_string(),
                fix_up_slashes("./test_data/simple/subdir/ABBBC\n")
            );
        }

        // now Check file time doesn't match a file that's too new
        {
            let mut deps = FakeDependencies::new();
            deps.set_time(file_time - Duration::from_secs(1));

            let rc = find_main(
                &["find", "./test_data/simple/subdir", "-type", "f", arg, "0"],
                &deps,
            );

            assert_eq!(rc, 0);
            assert_eq!(deps.get_output_as_string(), "");
        }
    }

    // Because the time when files exist locally is different
    // from the time when Github Actions pulls them,
    // it is difficult to write tests that limit a certain time period.
    //
    // For example, a Github Action may pull files from a new git commit within a few minutes,
    // causing the file time to be refreshed to the pull time.
    // and The files on the local branch may be several days old.
    //
    // So this test may not be too accurate and can only ensure that
    // the function can be correctly identified.
    #[test]
    fn find_amin_cmin_mmin() {
        let args = ["-amin", "-cmin", "-mmin"];
        let times = ["-60", "-120", "-240", "+60", "+120", "+240"];

        for arg in args {
            for time in times {
                let deps = FakeDependencies::new();
                let rc = find_main(&["find", "./test_data/simple/subdir", arg, time], &deps);

                assert_eq!(rc, 0);
            }
        }
    }

    #[test]
    fn daystart_counts_minutes_from_the_end_of_today() {
        // Use a fixed clock, so that the test can't run across midnight.
        let evening = jiff::civil::date(2025, 1, 15)
            .at(18, 0, 0, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .unwrap();
        let now = SystemTime::try_from(evening.timestamp()).unwrap();
        let dir = Builder::new().prefix("daystart").tempdir().unwrap();
        for (name, hours) in [("today", 17), ("yesterday", 19)] {
            let file = fs::File::create(dir.path().join(name)).unwrap();
            let time = now - Duration::from_secs(hours * 3600);
            file.set_times(fs::FileTimes::new().set_accessed(time).set_modified(time))
                .unwrap();
        }

        let root = dir.path().to_str().unwrap();
        for option in ["-amin", "-mmin"] {
            for (args, expected) in [
                (vec![option, "-1440"], "today\nyesterday\n"),
                (vec!["-daystart", option, "-1440"], "today\n"),
                (vec!["-daystart", option, "+1440"], "yesterday\n"),
            ] {
                let mut deps = FakeDependencies::new();
                deps.set_time(now);
                let mut all = vec!["find", root, "-sorted", "-type", "f"];
                all.extend(&args);
                all.extend(["-printf", "%f\n"]);

                assert_eq!(find_main(&all, &deps), 0);
                assert_eq!(deps.get_output_as_string(), expected, "{args:?}");
            }
        }
    }

    // The ctime can't be set, so this moves the clock around it.
    #[test]
    fn daystart_counts_cmin_from_the_end_of_today() {
        let dir = Builder::new().prefix("daystart").tempdir().unwrap();
        let file = fs::File::create(dir.path().join("file")).unwrap();
        // Not available on all platforms, see find_ctime().
        let Ok(ctime) = file.metadata().unwrap().changed() else {
            return;
        };
        let midnight = jiff::Timestamp::try_from(ctime)
            .unwrap()
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .tomorrow()
            .unwrap()
            .start_of_day()
            .unwrap();
        let midnight = SystemTime::try_from(midnight.timestamp()).unwrap();

        let root = dir.path().to_str().unwrap();
        for (now, args, expected) in [
            (ctime, vec!["-daystart", "-cmin", "-1440"], "file\n"),
            (midnight, vec!["-cmin", "-1440"], "file\n"),
            (midnight, vec!["-daystart", "-cmin", "-1440"], ""),
        ] {
            let mut deps = FakeDependencies::new();
            deps.set_time(now);
            let mut all = vec!["find", root, "-type", "f"];
            all.extend(&args);
            all.extend(["-printf", "%f\n"]);

            assert_eq!(find_main(&all, &deps), 0);
            assert_eq!(deps.get_output_as_string(), expected, "{args:?}");
        }
    }

    #[test]
    fn find_size() {
        let deps = FakeDependencies::new();
        // only look at files because the "size" of a directory is a system (and filesystem)
        // dependent thing and we want these tests to be universal.
        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/size"),
                "-type",
                "f",
                "-size",
                "1b",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/size/512bytes\n")
        );

        let deps = FakeDependencies::new();
        let rc = find_main(
            &["find", "./test_data/size", "-type", "f", "-size", "+1b"],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(deps.get_output_as_string(), "");
    }

    #[test]
    fn find_name_links() {
        create_file_link();

        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/links"),
                "-name",
                "abbbc",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/links/abbbc\n")
        );
    }

    #[test]
    fn find_lname_links() {
        create_file_link();

        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/links"),
                "-lname",
                "abbbc",
                "-sorted",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/links/link-f\n")
        );
    }

    #[test]
    fn find_ilname_links() {
        create_file_link();

        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/links"),
                "-ilname",
                "abBbc",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/links/link-f\n")
        );
    }

    #[test]
    fn find_print_then_quit() {
        let deps = FakeDependencies::new();

        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/simple"),
                &fix_up_slashes("./test_data/simple"),
                "-print",
                "-quit",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/simple\n"),
        );
    }

    #[test]
    fn test_find_newer_xy_all_args() {
        // 1. The t parameter is not allowed at the X position.
        // 2. Current Linux filesystem do not support Birthed Time queries,
        //    so the B parameter will be excluded in linux.
        #[cfg(target_os = "linux")]
        let x_options = ["a", "c", "m"];
        #[cfg(not(target_os = "linux"))]
        let x_options = ["a", "B", "c", "m"];
        #[cfg(target_os = "linux")]
        let y_options = ["a", "c", "m"];
        #[cfg(not(target_os = "linux"))]
        let y_options = ["a", "B", "c", "m"];

        for &x in &x_options {
            for &y in &y_options {
                let arg = &format!("-newer{x}{y}");
                let deps = FakeDependencies::new();
                let rc = find_main(
                    &[
                        "find",
                        "./test_data/simple/subdir",
                        arg,
                        "./test_data/simple/subdir/ABBBC",
                    ],
                    &deps,
                );

                assert_eq!(rc, 0);

                // -follow and -newerXY are separate argv tokens; they must not
                // be glued into one string or the whole token is an unknown
                // predicate once -newerXY matching is exact.
                let deps = FakeDependencies::new();
                let rc = find_main(
                    &[
                        "find",
                        "./test_data/simple/subdir",
                        "-follow",
                        arg,
                        "./test_data/simple/subdir/ABBBC",
                    ],
                    &deps,
                );

                assert_eq!(rc, 0);
            }
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_find_newer_xy_have_not_birthed_time_filesystem() {
        let y_options = ["a", "c", "m"];
        for &y in &y_options {
            let arg = &format!("-newerB{y}");
            let deps = FakeDependencies::new();
            let rc = find_main(
                &[
                    "find",
                    "./test_data/simple/subdir",
                    arg,
                    "./test_data/simple/subdir/ABBBC",
                ],
                &deps,
            );

            assert_eq!(rc, 1);
        }
    }

    #[cfg(unix)]
    #[test]
    fn test_find_newer_xy_before_changed_time() {
        // normal - before the changed time
        #[cfg(target_os = "linux")]
        let args = ["-newerat", "-newerct", "-newermt"];
        #[cfg(not(target_os = "linux"))]
        let args = ["-newerat", "-newerBt", "-newerct", "-newermt"];
        let times = ["jan 01, 2000", "jan 01, 2000 00:00:00"];

        for arg in args {
            for time in times {
                let deps = FakeDependencies::new();
                let rc = find_main(&["find", "./test_data/simple/subdir", arg, time], &deps);

                assert_eq!(rc, 0);
                assert!(deps
                    .get_output_as_string()
                    .contains("./test_data/simple/subdir"));
                assert!(deps.get_output_as_string().contains("ABBBC"));
            }
        }
    }

    #[test]
    fn test_find_newer_xy_after_changed_time() {
        // normal - after the changed time
        #[cfg(target_os = "linux")]
        let args = ["-newerat", "-newerct", "-newermt"];
        #[cfg(not(target_os = "linux"))]
        let args = ["-newerat", "-newerBt", "-newerct", "-newermt"];
        let times = ["jan 01, 2037", "jan 01, 2037 00:00:00"];

        for arg in args {
            for time in times {
                let deps = FakeDependencies::new();
                let rc = find_main(&["find", "./test_data/simple/subdir", arg, time], &deps);

                assert_eq!(rc, 0);
                assert_eq!(deps.get_output_as_string(), "");
            }
        }
    }

    #[test]
    fn test_find_newer_xy_empty_time_parameter() {
        // When an empty time parameter is passed in,
        // the program will use 00:00 of the current day as the default time.
        // Therefore, the files checkout of the git repository while
        // this test was running are likely to be newer than the default time.
        #[cfg(target_os = "linux")]
        let args = ["-newerat", "-newerct", "-newermt"];
        #[cfg(not(target_os = "linux"))]
        let args = ["-newerat", "-newerBt", "-newerct", "-newermt"];
        let time = "";

        for &arg in &args {
            let deps = FakeDependencies::new();
            let rc = find_main(&["find", "./test_data/simple/subdir", arg, time], &deps);

            assert_eq!(rc, 0);
            // Output comparison has been temporarily removed to account for the possibility that
            // migration out of the repository started before 00:00 and testing was completed after 00:00.
        }
    }

    #[test]
    fn test_find_newer_xy_error_time() {
        // Catch a parsing error.
        #[cfg(target_os = "linux")]
        let args = ["-newerat", "-newerct", "-newermt"];
        #[cfg(not(target_os = "linux"))]
        let args = ["-newerat", "-newerBt", "-newerct", "-newermt"];
        let time = "2037, jan 01";

        for &arg in &args {
            let deps = FakeDependencies::new();
            let rc = find_main(&["find", "./test_data/simple/subdir", arg, time], &deps);

            assert_eq!(rc, 1);
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_no_permission_file_error() {
        use std::{path::Path, process::Command};

        let path = Path::new("./test_data/no_permission");
        let _result = fs::create_dir(path);
        // Generate files without permissions.
        // std::fs cannot change file permissions to 000 in normal user state,
        // so use chmod via Command to change permissions.
        let _output = Command::new("chmod")
            .arg("-rwx")
            .arg("./test_data/no_permission")
            .output()
            .expect("cannot set file permission");

        let deps = FakeDependencies::new();
        let rc = find_main(&["find", "./test_data/no_permission"], &deps);

        assert_eq!(rc, 1);

        if path.exists() {
            let _result = fs::create_dir(path);
            // Remove the unreadable and writable status of the file to avoid affecting other tests.
            let _output = Command::new("chmod")
                .arg("+rwx")
                .arg("./test_data/no_permission")
                .output()
                .expect("cannot set file permission");
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_user_predicate() {
        use std::{os::unix::fs::MetadataExt, path::Path};

        use nix::unistd::{Uid, User};

        let path = Path::new("./test_data/simple/subdir");
        let uid = path.metadata().unwrap().uid();
        let user = User::from_uid(Uid::from_raw(uid)).unwrap().unwrap().name;

        let deps = FakeDependencies::new();
        let rc = find_main(
            &["find", "./test_data/simple/subdir", "-user", &user],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            "./test_data/simple/subdir\n./test_data/simple/subdir/ABBBC\n"
        );

        // test uid
        for arg in ["-uid", "-user"] {
            let deps = FakeDependencies::new();
            let rc = find_main(
                &["find", "./test_data/simple/subdir", arg, &uid.to_string()],
                &deps,
            );
            assert_eq!(rc, 0);
        }

        // test -uid +N, -uid -N
        if uid > 0 {
            let deps = FakeDependencies::new();
            let rc = find_main(
                &[
                    "find",
                    "./test_data/simple/subdir",
                    "-uid",
                    &format!("+{}", uid - 1),
                    "-uid",
                    &format!("-{}", uid + 1),
                ],
                &deps,
            );
            assert_eq!(rc, 0);
            assert_eq!(
                deps.get_output_as_string(),
                "./test_data/simple/subdir\n./test_data/simple/subdir/ABBBC\n"
            );
        }

        // test empty uid
        let deps = FakeDependencies::new();
        let rc = find_main(&["find", "./test_data/simple/subdir", "-uid", ""], &deps);
        assert_eq!(rc, 1);

        // test not a number
        let deps = FakeDependencies::new();
        let rc = find_main(&["find", "./test_data/simple/subdir", "-uid", "a"], &deps);
        assert_eq!(rc, 1);

        // test empty user name
        for &arg in &["-user", "-nouser"] {
            let deps = FakeDependencies::new();
            let rc = find_main(&["find", "./test_data/simple/subdir", arg, ""], &deps);

            assert_eq!(rc, 1);

            let deps = FakeDependencies::new();
            let rc = find_main(&["find", "./test_data/simple/subdir", arg, " "], &deps);

            assert_eq!(rc, 1);
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_nouser_predicate() {
        let deps = FakeDependencies::new();
        let rc = find_main(&["find", "./test_data/simple/subdir", "-nouser"], &deps);

        assert_eq!(rc, 0);
        assert_eq!(deps.get_output_as_string(), "");
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_group_predicate() {
        use std::{os::unix::fs::MetadataExt, path::Path};

        use nix::unistd::{Gid, Group};

        let path = Path::new("./test_data/simple/subdir");
        let gid = path.metadata().unwrap().gid();
        let group = Group::from_gid(Gid::from_raw(gid)).unwrap().unwrap().name;

        let deps = FakeDependencies::new();
        let rc = find_main(
            &["find", "./test_data/simple/subdir", "-group", &group],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            "./test_data/simple/subdir\n./test_data/simple/subdir/ABBBC\n"
        );

        // test gid
        for arg in ["-gid", "-group"] {
            let deps = FakeDependencies::new();
            let rc = find_main(
                &["find", "./test_data/simple/subdir", arg, &gid.to_string()],
                &deps,
            );
            assert_eq!(rc, 0);
        }

        // test -gid +N, -gid -N
        if gid > 0 {
            let deps = FakeDependencies::new();
            let rc = find_main(
                &[
                    "find",
                    "./test_data/simple/subdir",
                    "-gid",
                    &format!("+{}", gid - 1),
                    "-gid",
                    &format!("-{}", gid + 1),
                ],
                &deps,
            );
            assert_eq!(rc, 0);
            assert_eq!(
                deps.get_output_as_string(),
                "./test_data/simple/subdir\n./test_data/simple/subdir/ABBBC\n"
            );
        }

        // test empty gid
        let deps = FakeDependencies::new();
        let rc = find_main(&["find", "./test_data/simple/subdir", "-gid", ""], &deps);
        assert_eq!(rc, 1);

        // test not a number
        let deps = FakeDependencies::new();
        let rc = find_main(&["find", "./test_data/simple/subdir", "-gid", "a"], &deps);
        assert_eq!(rc, 1);

        // test empty user name and group name
        for &arg in &["-group", "-nogroup"] {
            let deps = FakeDependencies::new();
            let rc = find_main(&["find", "./test_data/simple/subdir", arg, ""], &deps);

            assert_eq!(rc, 1);

            let deps = FakeDependencies::new();
            let rc = find_main(&["find", "./test_data/simple/subdir", arg, " "], &deps);

            assert_eq!(rc, 1);
        }
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn test_nogroup_predicate() {
        let deps = FakeDependencies::new();
        let rc = find_main(&["find", "./test_data/simple/subdir", "-nogroup"], &deps);

        assert_eq!(rc, 0);
        assert_eq!(deps.get_output_as_string(), "");
    }

    #[test]
    #[cfg(unix)]
    fn test_fs_matcher() {
        use crate::find::tests::FakeDependencies;
        use matchers::fs::get_file_system_type;
        use std::cell::RefCell;
        use std::path::Path;

        let path = Path::new("./test_data/simple/subdir");
        let empty_cache = RefCell::new(None);
        let target_fs_type = get_file_system_type(path, &empty_cache).unwrap();

        // should match fs type
        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                "./test_data/simple/subdir",
                "-fstype",
                &target_fs_type,
            ],
            &deps,
        );

        assert_eq!(rc, 0);
    }

    #[test]
    #[cfg(unix)]
    fn test_noleaf() {
        use crate::find::tests::FakeDependencies;

        let deps = FakeDependencies::new();
        let rc = find_main(&["find", "./test_data/simple/subdir", "-noleaf"], &deps);

        assert_eq!(rc, 0);
    }

    #[test]
    fn find_maxdepth_and() {
        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                &fix_up_slashes("./test_data/depth"),
                "-maxdepth",
                "0",
                "-a",
                "-print",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/depth\n")
        );
    }

    #[test]
    #[cfg(unix)]
    fn test_daystart() {
        use crate::find::tests::FakeDependencies;

        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                "./test_data/simple/subdir",
                "-daystart",
                "-mtime",
                "0",
            ],
            &deps,
        );

        assert_eq!(rc, 0);

        // twice -daystart should be matched
        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                "./test_data/simple/subdir",
                "-daystart",
                "-daystart",
                "-mtime",
                "1",
            ],
            &deps,
        );

        assert_eq!(rc, 0);
    }

    #[test]
    fn daystart_selects_calendar_days() {
        // A fixed clock avoids depending on the date or crossing midnight.
        let now: SystemTime = jiff::civil::date(2025, 1, 15)
            .at(18, 0, 0, 0)
            .to_zoned_datetime(jiff::tz::TimeZone::system())
            .expect("fixed local date is valid")
            .timestamp()
            .try_into()
            .expect("fixed timestamp fits in SystemTime");
        let dir = tempfile::tempdir().expect("create fixture directory");
        let root = dir.path().to_str().expect("fixture path is UTF-8");
        // Yesterday at 22:00 is less than 24 hours old, so -daystart
        // must change which day it matches.
        for (name, hours) in [
            ("today", 6),
            ("yesterday", 30),
            ("yesterday_late", 20),
            ("two_days_ago", 54),
        ] {
            let path = dir.path().join(name);
            fs::File::create(&path).expect("create fixture file");
            let stamp =
                filetime::FileTime::from_system_time(now - Duration::from_secs(hours * 3600));
            filetime::set_file_times(&path, stamp, stamp).expect("set fixture timestamps");
        }

        for predicate in ["-mtime", "-atime"] {
            for (expression, expected) in [
                (vec!["-daystart", predicate, "0"], "today\n"),
                (
                    vec!["-daystart", predicate, "1"],
                    "yesterday\nyesterday_late\n",
                ),
                (vec!["-daystart", predicate, "2"], "two_days_ago\n"),
                (
                    vec!["-daystart", predicate, "+0"],
                    "two_days_ago\nyesterday\nyesterday_late\n",
                ),
                (vec!["-daystart", predicate, "-1"], "today\n"),
                (vec![predicate, "1", "-daystart"], "yesterday\n"),
                (vec![predicate, "1"], "yesterday\n"),
                (
                    vec!["-daystart", "(", predicate, "1", ")"],
                    "yesterday\nyesterday_late\n",
                ),
            ] {
                let mut deps = FakeDependencies::new();
                deps.set_time(now);
                let mut args = vec!["find", root, "-sorted", "-type", "f"];
                args.extend_from_slice(&expression);
                args.extend_from_slice(&["-printf", "%f\n"]);
                assert_eq!(find_main(&args, &deps), 0, "{expression:?}");
                assert_eq!(deps.get_output_as_string(), expected, "{expression:?}");
            }
        }
    }

    #[test]
    fn find_fprinter() {
        let printer = ["fprint", "fprint0"];

        for p in &printer {
            let deps = FakeDependencies::new();
            let rc = find_main(
                &[
                    "find",
                    "./test_data/simple",
                    format!("-{p}").as_str(),
                    format!("test_data/find_{p}").as_str(),
                ],
                &deps,
            );
            assert_eq!(rc, 0);

            let _ = fs::remove_file(format!("test_data/find_{p}"));
        }
    }

    #[test]
    fn test_follow() {
        let deps = FakeDependencies::new();
        let rc = find_main(&["find", "./test_data/simple", "-follow"], &deps);
        assert_eq!(rc, 0);
    }

    #[cfg(unix)]
    #[test]
    fn test_h_flag() {
        let deps = FakeDependencies::new();

        let rc = find_main(
            &["find", "-H", &fix_up_slashes("./test_data/links/link-d")],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes(
                "./test_data/links/link-d\n\
                 ./test_data/links/link-d/test\n"
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_l_flag() {
        let deps = FakeDependencies::new();

        let rc = find_main(
            &[
                "find",
                "-L",
                &fix_up_slashes("./test_data/links"),
                "-sorted",
            ],
            &deps,
        );

        assert_eq!(rc, 1);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes(
                "./test_data/links\n\
                 ./test_data/links/abbbc\n\
                 ./test_data/links/link-d\n\
                 ./test_data/links/link-d/test\n\
                 ./test_data/links/link-f\n\
                 ./test_data/links/link-missing\n\
                 ./test_data/links/link-notdir\n\
                 ./test_data/links/subdir\n\
                 ./test_data/links/subdir/test\n"
            )
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_p_flag() {
        let deps = FakeDependencies::new();

        let rc = find_main(
            &["find", "-P", &fix_up_slashes("./test_data/links/link-d")],
            &deps,
        );

        assert_eq!(rc, 0);
        assert_eq!(
            deps.get_output_as_string(),
            fix_up_slashes("./test_data/links/link-d\n")
        );
    }

    #[test]
    fn find_fprintf() {
        let deps = FakeDependencies::new();
        let rc = find_main(
            &[
                "find",
                "./test_data/simple",
                "-fprintf",
                "test_data/find_fprintf",
                "%h %H %p %P",
            ],
            &deps,
        );
        assert_eq!(rc, 0);

        let _ = fs::remove_file("test_data/find_fprintf");
    }

    #[test]
    #[cfg(unix)]
    fn test_ls() {
        let deps = FakeDependencies::new();
        let rc = find_main(&["find", "./test_data/simple/subdir", "-ls"], &deps);

        assert_eq!(rc, 0);
    }

    #[test]
    #[cfg(unix)]
    fn walk_skips_starting_link_not_seen_as_directory() {
        let temp_dir = Builder::new().prefix("starting_link").tempdir().unwrap();
        fs::create_dir(temp_dir.path().join("private")).unwrap();
        fs::write(temp_dir.path().join("private/file"), "").unwrap();
        let start = temp_dir.path().join("start");
        symlink("private", &start).unwrap();

        // As if the link had changed in between: walkdir follows it, the tests don't.
        let config = Config::default();
        let walk = Walk {
            entries: walkdir::cursor::Cursor::builder()
                .follow_root_links(true)
                .build(&start),
            root: &start,
            config: &config,
            device: None,
            above_root: vec![],
            dangling: BTreeMap::new(),
            held: vec![],
            next: vec![],
        };
        let paths: Vec<_> = walk
            .map(|entry| entry.unwrap().path().to_path_buf())
            .collect();
        assert_eq!(paths, [start]);
    }
}
