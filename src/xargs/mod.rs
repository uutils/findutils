// Copyright 2021 Collabora, Ltd.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

use std::{
    collections::VecDeque,
    error::Error,
    ffi::{OsStr, OsString},
    fmt::Display,
    fs,
    io::{self, BufRead, BufReader, Read, Write},
    process::{ExitStatus, Stdio},
    sync::{
        atomic::{AtomicBool, Ordering},
        mpsc, Condvar, Mutex, MutexGuard, PoisonError,
    },
    thread::ScopedJoinHandle,
};

use clap::{crate_version, error::ErrorKind, Arg, ArgAction};
use uucore::error::strip_errno;
use uucore::os_str_as_bytes_lossy;
use uucore::quoting_style::locale_aware_shell_escape;

#[cfg(unix)]
use argmax::Command as ExecCommand;
#[cfg(unix)]
use signal_hook::{
    consts::{SIGUSR1, SIGUSR2},
    iterator::Signals,
};
#[cfg(not(unix))]
use std::process::Command as ExecCommand;

/// The signal that ends a command writing to a closed pipe.
const SIGPIPE: i32 = 13;

mod options {
    pub const COMMAND: &str = "COMMAND";

    pub const ARG_FILE: &str = "arg-file";
    pub const DELIMITER: &str = "delimiter";
    pub const EOF: &str = "eof";
    pub const EOF_E: &str = "eof-E";
    pub const EXIT: &str = "exit";
    pub const MAX_ARGS: &str = "max-args";
    pub const MAX_CHARS: &str = "max-chars";
    pub const MAX_LINES: &str = "max-lines";
    pub const MAX_LINES_L: &str = "max-lines-l";
    pub const MAX_PROCS: &str = "max-procs";
    pub const NO_RUN_IF_EMPTY: &str = "no-run-if-empty";
    pub const NULL: &str = "null";
    pub const REPLACE: &str = "replace";
    pub const REPLACE_I: &str = "replace-I";
    pub const VERBOSE: &str = "verbose";
}

/// Renders a command line the way -t prints it: words separated by spaces,
/// each quoted only where a shell would need it.
fn format_command_line(command: &std::process::Command) -> String {
    std::iter::once(command.get_program())
        .chain(command.get_args())
        .map(locale_aware_shell_escape)
        .collect::<Vec<_>>()
        .join(" ")
}

struct Options {
    arg_file: Option<String>,
    delimiter: Option<u8>,
    exit_if_pass_char_limit: bool,
    max_args: Option<usize>,
    max_chars: Option<usize>,
    max_lines: Option<usize>,
    no_run_if_empty: bool,
    null: bool,
    replace: Option<String>,
    verbose: bool,
    eof_delimiter: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum ArgumentKind {
    /// An argument provided as part of the initial command line.
    Initial,
    /// An argument that was terminated by a newline or custom delimiter.
    HardTerminated,
    /// An argument that was terminated by non-newline whitespace.
    SoftTerminated,
    /// A replacement line that is not itself passed as an argv entry.
    Replacement,
}

#[derive(Debug, PartialEq, Eq)]
struct Argument {
    arg: OsString,
    kind: ArgumentKind,
}

struct ExhaustedCommandSpace {
    arg: Argument,
    out_of_chars: bool,
}

/// A "limiter" to constrain the size of a single command line. Given a cursor
/// pointing to the next limiter that should be tried.
trait CommandSizeLimiter {
    fn try_arg(
        &mut self,
        arg: Argument,
        cursor: LimiterCursor<'_>,
    ) -> Result<Argument, ExhaustedCommandSpace>;
    /// Whether the command line holds everything a limit of -n or -L allows,
    /// so the command had already been started.
    fn is_complete(&self) -> bool {
        false
    }
    fn dyn_clone(&self) -> Box<dyn CommandSizeLimiter + Send + Sync>;
}

/// A pointer to the next limiter. A limiter should *always* call the cursor's
/// `try_next` *before* updating its own state, to ensure that all other limiters
/// are okay with the argument first.
struct LimiterCursor<'collection> {
    limiters: &'collection mut [Box<dyn CommandSizeLimiter + Send + Sync>],
}

impl LimiterCursor<'_> {
    fn try_next(self, arg: Argument) -> Result<Argument, ExhaustedCommandSpace> {
        if self.limiters.is_empty() {
            Ok(arg)
        } else {
            let (current, remaining) = self.limiters.split_at_mut(1);
            current[0].try_arg(
                arg,
                LimiterCursor {
                    limiters: remaining,
                },
            )
        }
    }
}

struct LimiterCollection {
    limiters: Vec<Box<dyn CommandSizeLimiter + Send + Sync>>,
}

impl LimiterCollection {
    fn new() -> Self {
        Self { limiters: vec![] }
    }

    fn add(&mut self, limiter: impl CommandSizeLimiter + Send + Sync + 'static) {
        self.limiters.push(Box::new(limiter));
    }

    fn try_arg(&mut self, arg: Argument) -> Result<Argument, ExhaustedCommandSpace> {
        let cursor = LimiterCursor {
            limiters: &mut self.limiters[..],
        };
        cursor.try_next(arg)
    }

    fn is_complete(&self) -> bool {
        self.limiters.iter().any(|limiter| limiter.is_complete())
    }
}

impl Clone for LimiterCollection {
    fn clone(&self) -> Self {
        Self {
            limiters: self
                .limiters
                .iter()
                .map(|limiter| limiter.dyn_clone())
                .collect(),
        }
    }
}

/// Turns the bytes of an input item into an argument. They are passed on
/// unchanged where the platform allows arbitrary bytes in arguments.
fn os_string_from_input(bytes: Vec<u8>) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(bytes)
    }
    #[cfg(not(unix))]
    {
        match String::from_utf8(bytes) {
            Ok(s) => s.into(),
            Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned().into(),
        }
    }
}

/// Replaces every occurrence of `pattern` in `arg` with `replacement`,
/// working on bytes so that arguments that are not valid UTF-8 survive.
fn replace_in_os_str(arg: &OsStr, pattern: &str, replacement: &OsStr) -> OsString {
    let arg = os_str_as_bytes_lossy(arg);
    let replacement = os_str_as_bytes_lossy(replacement);
    let pattern = pattern.as_bytes();
    if pattern.is_empty() {
        // Like GNU xargs, an empty pattern only matches an argument that is
        // itself empty; any other argument is left as it is.
        let bytes = if arg.is_empty() { replacement } else { arg };
        return os_string_from_input(bytes.into_owned());
    }
    let mut result = Vec::with_capacity(arg.len());
    let mut rest = &arg[..];
    while let Some(pos) = rest.windows(pattern.len()).position(|w| w == pattern) {
        result.extend_from_slice(&rest[..pos]);
        result.extend_from_slice(&replacement);
        rest = &rest[pos + pattern.len()..];
    }
    result.extend_from_slice(rest);
    os_string_from_input(result)
}

#[cfg(windows)]
fn count_osstr_chars_for_exec(s: &OsStr) -> usize {
    use std::os::windows::ffi::OsStrExt;

    const BACKSLASH: u16 = b'\\' as u16;
    const QUOTE: u16 = b'"' as u16;
    const SPACE: u16 = b' ' as u16;
    const TAB: u16 = b'\t' as u16;

    // Include +1 for either the null terminator or trailing space.
    let mut len = 1;
    let mut backslashes = 0usize;
    let mut quote = s.is_empty();

    for wch in s.encode_wide() {
        len += 1;

        match wch {
            BACKSLASH => backslashes += 1,
            QUOTE => {
                // Account for n+1 additional backslashes before a quote.
                len += backslashes + 1;
                backslashes = 0;
            }
            SPACE | TAB => {
                quote = true;
                backslashes = 0;
            }
            _ => backslashes = 0,
        }
    }

    if quote {
        // Account for n backslashes before the closing quote.
        len += backslashes + 2;
    }

    len
}

#[cfg(unix)]
fn count_osstr_chars_for_exec(s: &OsStr) -> usize {
    use std::os::unix::ffi::OsStrExt;
    // Include +1 for the null terminator.
    s.as_bytes().len() + 1
}

#[cfg(not(any(unix, windows)))]
fn count_osstr_chars_for_exec(s: &OsStr) -> usize {
    // Include +1 for the null terminator.
    s.as_encoded_bytes().len() + 1
}

#[derive(Clone)]
struct MaxCharsCommandSizeLimiter {
    current_size: usize,
    max_chars: usize,
}

impl MaxCharsCommandSizeLimiter {
    fn new(max_chars: usize) -> Self {
        Self {
            current_size: 0,
            max_chars,
        }
    }

    /// The default string budget; the command builder enforces the system limit separately.
    fn new_default() -> Self {
        const DEFAULT_MAX_CHARS: usize = 128 * 1024;
        #[cfg(unix)]
        let max_chars = DEFAULT_MAX_CHARS;
        #[cfg(not(unix))]
        let max_chars = DEFAULT_MAX_CHARS.min(system_arg_max());
        Self::new(max_chars)
    }
}

#[cfg(windows)]
fn system_arg_max() -> usize {
    // CreateProcess allows 32767 code units; std::process adds quotes around the program name.
    32767 - 2
}

#[cfg(not(any(unix, windows)))]
fn system_arg_max() -> usize {
    4096
}

impl CommandSizeLimiter for MaxCharsCommandSizeLimiter {
    fn try_arg(
        &mut self,
        arg: Argument,
        cursor: LimiterCursor<'_>,
    ) -> Result<Argument, ExhaustedCommandSpace> {
        if arg.kind == ArgumentKind::Replacement {
            return cursor.try_next(arg);
        }
        let chars = count_osstr_chars_for_exec(&arg.arg);
        if self.current_size + chars <= self.max_chars {
            let arg = cursor.try_next(arg)?;
            self.current_size += chars;
            Ok(arg)
        } else {
            Err(ExhaustedCommandSpace {
                arg,
                out_of_chars: true,
            })
        }
    }

    fn dyn_clone(&self) -> Box<dyn CommandSizeLimiter + Send + Sync> {
        Box::new(self.clone())
    }
}

#[derive(Clone)]
struct MaxArgsCommandSizeLimiter {
    current_args: usize,
    max_args: usize,
}

impl MaxArgsCommandSizeLimiter {
    fn new(max_args: usize) -> Self {
        Self {
            current_args: 0,
            max_args,
        }
    }
}

impl CommandSizeLimiter for MaxArgsCommandSizeLimiter {
    fn try_arg(
        &mut self,
        arg: Argument,
        cursor: LimiterCursor<'_>,
    ) -> Result<Argument, ExhaustedCommandSpace> {
        if self.current_args < self.max_args {
            let arg = cursor.try_next(arg)?;
            if arg.kind != ArgumentKind::Initial {
                self.current_args += 1;
            }
            Ok(arg)
        } else {
            Err(ExhaustedCommandSpace {
                arg,
                out_of_chars: false,
            })
        }
    }

    fn dyn_clone(&self) -> Box<dyn CommandSizeLimiter + Send + Sync> {
        Box::new(self.clone())
    }

    fn is_complete(&self) -> bool {
        self.current_args >= self.max_args
    }
}

#[derive(Clone)]
struct MaxLinesCommandSizeLimiter {
    current_line: usize,
    max_lines: usize,
}

impl MaxLinesCommandSizeLimiter {
    fn new(max_lines: usize) -> Self {
        Self {
            current_line: 1,
            max_lines,
        }
    }
}

impl CommandSizeLimiter for MaxLinesCommandSizeLimiter {
    fn try_arg(
        &mut self,
        arg: Argument,
        cursor: LimiterCursor<'_>,
    ) -> Result<Argument, ExhaustedCommandSpace> {
        if self.current_line <= self.max_lines {
            let arg = cursor.try_next(arg)?;
            // The name of this limiter is a bit of a lie: although this limits
            // by max "lines", if a custom delimiter is used, xargs uses that
            // instead. So, this actually limits based on the max amount of hard
            // terminations.
            if arg.kind == ArgumentKind::HardTerminated {
                self.current_line += 1;
            }
            Ok(arg)
        } else {
            Err(ExhaustedCommandSpace {
                arg,
                out_of_chars: false,
            })
        }
    }

    fn dyn_clone(&self) -> Box<dyn CommandSizeLimiter + Send + Sync> {
        Box::new(self.clone())
    }

    fn is_complete(&self) -> bool {
        self.current_line > self.max_lines
    }
}

enum CommandResult {
    Success,
    Failure,
}

impl CommandResult {
    fn combine(&mut self, other: Self) {
        if matches!(*self, Self::Success) {
            *self = other;
        }
    }
}

#[derive(Debug)]
enum CommandExecutionError {
    // exit code 255
    UrgentlyFailed,
    Killed { signal: i32 },
    CannotRun(io::Error),
    NotFound,
    Unknown,
}

impl Display for CommandExecutionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UrgentlyFailed => write!(f, "Command exited with code 255"),
            Self::Killed { signal } => {
                write!(f, "Command was killed with signal {signal}")
            }
            Self::CannotRun(err) => write!(f, "Command could not be run: {err}"),
            Self::NotFound => write!(f, "Command not found"),
            Self::Unknown => write!(f, "Unknown error running command"),
        }
    }
}

impl Error for CommandExecutionError {}

enum ExecAction {
    Command(Vec<OsString>),
    Echo,
}

struct CommandBuilderOptions {
    action: ExecAction,
    limiters: LimiterCollection,
    verbose: bool,
    close_stdin: bool,
    replace: Option<String>,
    max_chars: usize,
}
impl CommandBuilderOptions {
    fn new(
        action: ExecAction,
        mut limiters: LimiterCollection,
        replace: Option<String>,
        max_chars: usize,
    ) -> Result<Self, ExhaustedCommandSpace> {
        if replace.is_none() {
            let initial_args = match &action {
                ExecAction::Command(args) => args.iter().map(std::convert::AsRef::as_ref).collect(),
                ExecAction::Echo => vec![OsStr::new("echo")],
            };
            for arg in initial_args {
                limiters.try_arg(Argument {
                    arg: arg.to_owned(),
                    kind: ArgumentKind::Initial,
                })?;
            }
        }

        Ok(Self {
            action,
            limiters,
            verbose: false,
            close_stdin: false,
            replace,
            max_chars,
        })
    }

    fn uses_replacement(&self) -> bool {
        self.replace.is_some()
    }

    /// Build a fresh command for a batch, with the system budget supplied by argmax on Unix.
    fn command_for(&self, replacement: Option<&OsStr>) -> Result<ExecCommand, XargsError> {
        let (program, initial_args): (&OsStr, &[OsString]) = match &self.action {
            ExecAction::Command(args) => {
                let (program, args) = args.split_first().ok_or(CommandExecutionError::Unknown)?;
                (program, args)
            }
            ExecAction::Echo => (OsStr::new("echo"), &[]),
        };
        let replaced_args: Option<Vec<OsString>> =
            self.replace
                .as_ref()
                .zip(replacement)
                .map(|(pattern, replacement)| {
                    initial_args
                        .iter()
                        .map(|arg| replace_in_os_str(arg, pattern, replacement))
                        .collect()
                });
        let args = replaced_args.as_deref().unwrap_or(initial_args);
        let chars = args
            .iter()
            .fold(count_osstr_chars_for_exec(program), |size, arg| {
                size.saturating_add(count_osstr_chars_for_exec(arg))
            });
        if chars > self.max_chars {
            return Err(XargsError::ArgumentTooLarge);
        }
        #[cfg(not(unix))]
        if chars > system_arg_max() {
            return Err(XargsError::ArgumentTooLarge);
        }
        let mut command = ExecCommand::new(program);
        #[cfg(unix)]
        command
            .try_args(args)
            .map_err(|_| XargsError::ArgumentTooLarge)?;
        #[cfg(not(unix))]
        command.args(args);
        Ok(command)
    }
}

/// Counts the commands that are starting or running, so that a command that
/// cannot start because the system has no process to spare (`EAGAIN`) waits for
/// another command to end and tries again, instead of failing.
#[derive(Default)]
struct RunningCommands {
    state: Mutex<RunningState>,
    changed: Condvar,
}

#[derive(Default)]
struct RunningState {
    /// Commands that are starting, running, or waiting to try again.
    active: usize,
    /// Commands waiting for another command to end before they try again.
    waiting: usize,
    /// Grows each time a command ends or gives up.
    ended: u64,
    /// Slots taken under `-P`.
    slots: usize,
    /// How many slots there are, changed by `SIGUSR1` and `SIGUSR2`.
    max_slots: usize,
}

/// A slot under `-P`, freed when dropped.
struct Slot<'a>(&'a RunningCommands);

impl Drop for Slot<'_> {
    fn drop(&mut self) {
        self.0.lock().slots -= 1;
        self.0.changed.notify_all();
    }
}

impl RunningCommands {
    fn lock(&self) -> MutexGuard<'_, RunningState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn wait<'a>(&'a self, state: MutexGuard<'a, RunningState>) -> MutexGuard<'a, RunningState> {
        self.changed
            .wait(state)
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits until fewer than `max_slots` commands run, then takes a slot.
    fn acquire_slot(&self) -> Slot<'_> {
        let mut state = self.lock();
        while state.slots >= state.max_slots {
            state = self.wait(state);
        }
        state.slots += 1;
        Slot(self)
    }

    /// `SIGUSR1` allows one more command at once, `SIGUSR2` one less but never
    /// less than one. Commands already running are left alone.
    #[cfg(unix)]
    fn handle_signal(&self, signal: i32) {
        let mut state = self.lock();
        state.max_slots = if signal == SIGUSR1 {
            state.max_slots.saturating_add(1)
        } else {
            state.max_slots.saturating_sub(1).max(1)
        };
        self.changed.notify_all();
    }

    fn status(&self, command: &mut ExecCommand) -> io::Result<ExitStatus> {
        self.run(|| command.spawn(), |mut child| child.wait())
    }

    fn run<C, R>(
        &self,
        mut spawn: impl FnMut() -> io::Result<C>,
        wait: impl FnOnce(C) -> io::Result<R>,
    ) -> io::Result<R> {
        let mut state = self.lock();
        state.active += 1;
        let result = loop {
            let ended = state.ended;
            drop(state);
            let spawned = spawn();
            state = self.lock();
            match spawned {
                Ok(child) => {
                    drop(state);
                    let result = wait(child);
                    state = self.lock();
                    break result;
                }
                // Try again at once if a command ended while we were spawning;
                // otherwise only wait if another command can still end and
                // wake us up.
                Err(e)
                    if e.kind() == io::ErrorKind::WouldBlock
                        && (state.ended != ended || state.active > state.waiting + 1) =>
                {
                    state.waiting += 1;
                    while state.ended == ended {
                        state = self.wait(state);
                    }
                    state.waiting -= 1;
                }
                Err(e) => break Err(e),
            }
        };
        state.active -= 1;
        state.ended += 1;
        self.changed.notify_all();
        result
    }
}

struct CommandBuilder<'options> {
    options: &'options CommandBuilderOptions,
    /// With `-I`, only there once the line that goes into it is known.
    command: Option<ExecCommand>,
    limiters: LimiterCollection,
}

impl CommandBuilder<'_> {
    fn new(options: &CommandBuilderOptions) -> Result<CommandBuilder<'_>, XargsError> {
        Ok(CommandBuilder {
            options,
            command: if options.uses_replacement() {
                None
            } else {
                Some(options.command_for(None)?)
            },
            limiters: options.limiters.clone(),
        })
    }

    fn add_arg(&mut self, mut arg: Argument) -> Result<(), ExhaustedCommandSpace> {
        // A failed builder is flushed and replaced by process_input.
        if self.options.uses_replacement() {
            if count_osstr_chars_for_exec(&arg.arg) > self.options.max_chars {
                return Err(ExhaustedCommandSpace {
                    arg,
                    out_of_chars: true,
                });
            }
            arg.kind = ArgumentKind::Replacement;
        }
        let arg = self.limiters.try_arg(arg)?;
        if self.options.uses_replacement() {
            let Ok(command) = self.options.command_for(Some(&arg.arg)) else {
                return Err(ExhaustedCommandSpace {
                    arg,
                    out_of_chars: true,
                });
            };
            self.command = Some(command);
        } else if let Some(command) = self.command.as_mut() {
            #[cfg(unix)]
            command
                .try_arg(&arg.arg)
                .map_err(|_| ExhaustedCommandSpace {
                    arg,
                    out_of_chars: true,
                })?;
            #[cfg(not(unix))]
            command.arg(arg.arg);
        }
        Ok(())
    }

    /// Whether the command line is full, so that the next argument would
    /// start a new command.
    fn is_complete(&self) -> bool {
        self.limiters.is_complete()
    }

    fn execute(self, running: &RunningCommands) -> Result<CommandResult, XargsError> {
        let mut command = self.command.ok_or(CommandExecutionError::Unknown)?;
        if self.options.close_stdin {
            command.stdin(Stdio::null());
        }

        if self.options.verbose {
            eprintln!("{}", format_command_line(&command));
        }

        let result = match &self.options.action {
            ExecAction::Command(_) => match running.status(&mut command) {
                Ok(status) => {
                    if status.success() {
                        Ok(CommandResult::Success)
                    } else if let Some(err) = status.code() {
                        if err == 255 {
                            Err(CommandExecutionError::UrgentlyFailed)
                        } else {
                            Ok(CommandResult::Failure)
                        }
                    } else {
                        #[cfg(unix)]
                        {
                            use std::os::unix::process::ExitStatusExt;
                            if let Some(signal) = status.signal() {
                                Err(CommandExecutionError::Killed { signal })
                            } else {
                                Err(CommandExecutionError::Unknown)
                            }
                        }

                        #[cfg(not(unix))]
                        Err(CommandExecutionError::Unknown)
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    Err(CommandExecutionError::NotFound)
                }
                Err(e) => Err(CommandExecutionError::CannotRun(e)),
            },
            // Failures end up the way they would with a real `echo`.
            ExecAction::Echo => {
                let mut line = command
                    .get_args()
                    .map(os_str_as_bytes_lossy)
                    .collect::<Vec<_>>()
                    .join(&b' ');
                line.push(b'\n');
                match io::stdout().write_all(&line) {
                    Ok(()) => Ok(CommandResult::Success),
                    Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                        Err(CommandExecutionError::Killed { signal: SIGPIPE })
                    }
                    Err(e) => {
                        eprintln!("echo: write error: {}", strip_errno(&e));
                        Ok(CommandResult::Failure)
                    }
                }
            }
        };
        result.map_err(XargsError::from)
    }
}

trait ArgumentReader {
    fn next(&mut self) -> io::Result<Option<Argument>>;

    /// Number of bytes read from the underlying input but not yet consumed.
    /// Only used on unix to seek stdin back when `-E` stops reading early.
    #[cfg(unix)]
    fn buffered_bytes(&self) -> usize {
        0
    }
}

/// Buffer chunk size for reading input arguments (8 KiB accommodates `/dev/kmsg` max record length and matches `BufReader`'s default).
const INPUT_BUFFER_SIZE: usize = 8192;

/// Maximum consecutive `BrokenPipe` retries before giving up and returning the error.
const MAX_CONSECUTIVE_BROKEN_PIPE: usize = 128;

struct NonFatalPipeReader<R: Read> {
    inner: R,
}

impl<R: Read> NonFatalPipeReader<R> {
    fn new(inner: R) -> Self {
        Self { inner }
    }
}

impl<R: Read> Read for NonFatalPipeReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let mut broken_pipe_retries = 0;
        loop {
            match self.inner.read(buf) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                // Special character devices like `/dev/kmsg` return EPIPE (BrokenPipe)
                // when kernel log buffer records are overwritten before being read.
                // Retrying allows reading the next available record.
                Err(e) if e.kind() == io::ErrorKind::BrokenPipe => {
                    broken_pipe_retries += 1;
                    if broken_pipe_retries > MAX_CONSECUTIVE_BROKEN_PIPE {
                        return Err(e);
                    }
                }
                Err(e) => return Err(e),
            }
        }
    }
}

/// An opening quote that was never closed.
///
/// It is carried inside an [`io::Error`] so that it can travel through
/// [`ArgumentReader::next`], which reports errors as [`io::Error`].
#[derive(Debug)]
struct UnterminatedQuote(u8);

impl Display for UnterminatedQuote {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let quote = if self.0 == b'\'' { "single" } else { "double" };
        write!(
            f,
            "unmatched {quote} quote; by default quotes are special to xargs unless you use the -0 option"
        )
    }
}

impl Error for UnterminatedQuote {}

/// Whether an [`io::Error`] from the input reader is an [`UnterminatedQuote`].
fn is_unterminated_quote(e: &io::Error) -> bool {
    e.get_ref()
        .is_some_and(<dyn Error + Send + Sync>::is::<UnterminatedQuote>)
}

struct WhitespaceDelimitedArgumentReader<R: Read> {
    rd: BufReader<NonFatalPipeReader<R>>,
    // -I: each line is one argument, blanks inside it included.
    whole_lines: bool,
}

impl<R> WhitespaceDelimitedArgumentReader<R>
where
    R: Read,
{
    fn new(rd: R) -> Self {
        Self {
            rd: BufReader::with_capacity(INPUT_BUFFER_SIZE, NonFatalPipeReader::new(rd)),
            whole_lines: false,
        }
    }

    fn whole_lines(rd: R) -> Self {
        Self {
            whole_lines: true,
            ..Self::new(rd)
        }
    }
}

impl<R> ArgumentReader for WhitespaceDelimitedArgumentReader<R>
where
    R: Read,
{
    #[cfg(unix)]
    fn buffered_bytes(&self) -> usize {
        self.rd.buffer().len()
    }

    fn next(&mut self) -> io::Result<Option<Argument>> {
        enum Escape {
            Slash,
            Quote(u8),
        }

        let mut result = vec![];
        let mut terminated_by_newline = false;
        // Whether we're inside an argument. This is *not* the same as
        // `!result.is_empty()`: quotes and escapes start an argument without
        // necessarily contributing any bytes to it, so `''` is a genuine empty
        // argument, while a run of blanks is just a delimiter.
        let mut in_argument = false;

        let mut escape: Option<Escape> = None;
        let mut buffer: &[u8] = &[];
        let mut consumed = 0;
        loop {
            if consumed == buffer.len() {
                // Only reads once the data left by the previous call is used up.
                self.rd.consume(consumed);
                consumed = 0;
                buffer = self.rd.fill_buf()?;

                if buffer.is_empty() {
                    if let Some(Escape::Quote(q)) = &escape {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            UnterminatedQuote(*q),
                        ));
                    }
                    // Anything we skipped over was a delimiter, not an
                    // argument, so there is nothing left to emit.
                    if result.is_empty() {
                        return Ok(None);
                    }
                    break;
                }
            }

            let byte = buffer[consumed];
            consumed += 1;
            match (&escape, byte) {
                (Some(Escape::Quote(quote)), c) if c == *quote => escape = None,
                (Some(Escape::Quote(q)), b'\n') => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        UnterminatedQuote(*q),
                    ));
                }
                (Some(Escape::Quote(_)), c) => result.push(c),
                (Some(Escape::Slash), c) => {
                    result.push(c);
                    escape = None;
                }
                (None, c @ (b'"' | b'\'')) => {
                    in_argument = true;
                    escape = Some(Escape::Quote(c));
                }
                (None, b'\\') => {
                    in_argument = true;
                    escape = Some(Escape::Slash);
                }
                (None, c @ (b' ' | b'\t' | b'\n'))
                    if in_argument && (c == b'\n' || !self.whole_lines) =>
                {
                    terminated_by_newline = c == b'\n';
                    break;
                }
                // Any isspace() byte is skipped before an argument, but only
                // blanks and newlines end one, as in GNU xargs and POSIX.
                (None, b' ' | b'\t' | b'\n' | b'\r' | b'\x0b' | b'\x0c') if !in_argument => {}
                (None, c) => {
                    in_argument = true;
                    result.push(c);
                }
            }
        }
        self.rd.consume(consumed);

        Ok(Some(Argument {
            arg: os_string_from_input(result),
            kind: if terminated_by_newline {
                ArgumentKind::HardTerminated
            } else {
                ArgumentKind::SoftTerminated
            },
        }))
    }
}

/// Reads items ended by the -0 or -d delimiter. Two delimiters in a row
/// give an empty item, which is still an argument.
struct ByteDelimitedArgumentReader<R: Read> {
    rd: BufReader<NonFatalPipeReader<R>>,
    delimiter: u8,
}

impl<R> ByteDelimitedArgumentReader<R>
where
    R: Read,
{
    fn new(rd: R, delimiter: u8) -> Self {
        Self {
            rd: BufReader::new(NonFatalPipeReader::new(rd)),
            delimiter,
        }
    }
}

impl<R> ArgumentReader for ByteDelimitedArgumentReader<R>
where
    R: Read,
{
    fn next(&mut self) -> io::Result<Option<Argument>> {
        let mut buf = vec![];
        let bytes_read = self.rd.read_until(self.delimiter, &mut buf)?;
        if bytes_read == 0 {
            return Ok(None);
        }
        if buf.last() == Some(&self.delimiter) {
            buf.pop();
        }
        Ok(Some(Argument {
            arg: os_string_from_input(buf),
            kind: ArgumentKind::HardTerminated,
        }))
    }
}

struct EofArgumentReader {
    reader: Box<dyn ArgumentReader + Send>,
    eof_delimiter: OsString,
    eof_found: bool,
}

impl EofArgumentReader {
    fn new(reader: Box<dyn ArgumentReader + Send>, eof_delimiter: &String) -> Self {
        Self {
            reader,
            eof_delimiter: eof_delimiter.into(),
            eof_found: false,
        }
    }
}

impl ArgumentReader for EofArgumentReader {
    #[cfg(unix)]
    fn buffered_bytes(&self) -> usize {
        self.reader.buffered_bytes()
    }

    fn next(&mut self) -> io::Result<Option<Argument>> {
        Ok(if self.eof_found {
            None
        } else {
            self.reader.next()?.and_then(|arg| {
                if arg.arg == self.eof_delimiter {
                    self.eof_found = true;
                    None
                } else {
                    Some(arg)
                }
            })
        })
    }
}

#[derive(Debug)]
enum XargsError {
    ArgumentTooLarge,
    CommandExecution(CommandExecutionError),
    Io(io::Error),
    Untyped(String),
    /// An error after an earlier command already failed, so xargs still
    /// reports it but keeps exit status 123 instead of downgrading to 1.
    AfterCommandFailure(Box<Self>),
}

impl XargsError {
    fn exit_code(&self) -> i32 {
        match self {
            Self::CommandExecution(CommandExecutionError::UrgentlyFailed) => 124,
            Self::CommandExecution(CommandExecutionError::Killed { .. }) => 125,
            Self::CommandExecution(CommandExecutionError::CannotRun(_)) => 126,
            Self::CommandExecution(CommandExecutionError::NotFound) => 127,
            Self::AfterCommandFailure(_) => 123,
            Self::ArgumentTooLarge
            | Self::CommandExecution(CommandExecutionError::Unknown)
            | Self::Io(_)
            | Self::Untyped(_) => 1,
        }
    }
}

impl Display for XargsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::ArgumentTooLarge => write!(f, "Argument too large"),
            Self::CommandExecution(e) => write!(f, "{e}"),
            Self::Io(e) => write!(f, "{e}"),
            Self::Untyped(s) => write!(f, "{s}"),
            Self::AfterCommandFailure(e) => write!(f, "{e}"),
        }
    }
}

impl Error for XargsError {}

impl From<String> for XargsError {
    fn from(s: String) -> Self {
        Self::Untyped(s)
    }
}

impl From<&'_ str> for XargsError {
    fn from(s: &'_ str) -> Self {
        s.to_owned().into()
    }
}

impl From<CommandExecutionError> for XargsError {
    fn from(e: CommandExecutionError) -> Self {
        Self::CommandExecution(e)
    }
}

impl From<io::Error> for XargsError {
    fn from(e: io::Error) -> Self {
        Self::Io(e)
    }
}

struct InputProcessOptions {
    exit_if_pass_char_limit: bool,
    max_args: Option<usize>,
    max_lines: Option<usize>,
    no_run_if_empty: bool,
    /// The `-P` value, if given; `0` means as many commands as possible.
    max_procs: Option<usize>,
}

impl InputProcessOptions {
    fn new(
        exit_if_pass_char_limit: bool,
        max_args: Option<usize>,
        max_lines: Option<usize>,
        no_run_if_empty: bool,
        max_procs: Option<usize>,
    ) -> Self {
        Self {
            exit_if_pass_char_limit,
            max_args,
            max_lines,
            no_run_if_empty,
            max_procs,
        }
    }
}

/// Groups the input arguments into ready-to-run commands.
///
/// Errors are yielded in input order: when the input ends with an error, the
/// command built so far is yielded first, if it should run, and the error
/// right after it.
struct CommandBatchIter<'a> {
    builder_options: &'a CommandBuilderOptions,
    args: &'a mut (dyn ArgumentReader + Send),
    options: &'a InputProcessOptions,
    /// Taken when the input ends.
    current_builder: Option<CommandBuilder<'a>>,
    have_pending_command: bool,
    pending_error: Option<XargsError>,
    done: bool,
}

impl<'a> CommandBatchIter<'a> {
    fn new(
        builder_options: &'a CommandBuilderOptions,
        args: &'a mut (dyn ArgumentReader + Send),
        options: &'a InputProcessOptions,
    ) -> Result<Self, XargsError> {
        Ok(Self {
            current_builder: Some(CommandBuilder::new(builder_options)?),
            builder_options,
            args,
            options,
            have_pending_command: false,
            pending_error: None,
            done: false,
        })
    }

    fn current_builder(&mut self) -> &mut CommandBuilder<'a> {
        self.current_builder
            .as_mut()
            .expect("the builder is only taken when the input ends")
    }

    /// Ends the iteration: yields `last` if given, then `error` if given.
    fn finish(
        &mut self,
        last: Option<CommandBuilder<'a>>,
        error: Option<XargsError>,
    ) -> Option<Result<CommandBuilder<'a>, XargsError>> {
        self.done = true;
        match last {
            Some(builder) => {
                self.pending_error = error;
                Some(Ok(builder))
            }
            None => error.map(Err),
        }
    }
}

impl<'a> Iterator for CommandBatchIter<'a> {
    type Item = Result<CommandBuilder<'a>, XargsError>;

    fn next(&mut self) -> Option<Self::Item> {
        if let Some(e) = self.pending_error.take() {
            return Some(Err(e));
        }
        if self.done {
            return None;
        }
        loop {
            let arg = match self.args.next() {
                Ok(Some(arg)) => arg,
                Ok(None) => {
                    let run = !self.options.no_run_if_empty || self.have_pending_command;
                    let last = self.current_builder.take().filter(|_| run);
                    return self.finish(last, None);
                }
                // An unmatched quote ends the input; the arguments already
                // read are used up, and the half-read argument is dropped.
                // With -x nothing starts after the bad quote, except a batch
                // that is already complete: GNU starts a full batch as soon
                // as it fills, before the quote.
                Err(e) if is_unterminated_quote(&e) => {
                    let run = self.have_pending_command
                        && (!self.options.exit_if_pass_char_limit
                            || self.current_builder().is_complete());
                    let last = self.current_builder.take().filter(|_| run);
                    return self.finish(last, Some(e.into()));
                }
                Err(e) => return self.finish(None, Some(e.into())),
            };

            if let Err(ExhaustedCommandSpace { arg, out_of_chars }) =
                self.current_builder().add_arg(arg)
            {
                let mut next_builder = match CommandBuilder::new(self.builder_options) {
                    Ok(builder) => builder,
                    Err(e) => return self.finish(None, Some(e)),
                };
                let arg_fits = next_builder.add_arg(arg).is_ok();
                // -x exits without running the pending command: with -L or -n
                // once the command is too long, otherwise only if the argument alone does not fit.
                if out_of_chars
                    && self.options.exit_if_pass_char_limit
                    && (!arg_fits
                        || self.options.max_args.is_some()
                        || self.options.max_lines.is_some())
                {
                    return self.finish(None, Some(XargsError::ArgumentTooLarge));
                }
                let ready = std::mem::replace(self.current_builder(), next_builder);
                let ready = self.have_pending_command.then_some(ready);
                if !arg_fits {
                    return self.finish(ready, Some(XargsError::ArgumentTooLarge));
                }
                self.have_pending_command = true;
                if ready.is_some() {
                    return ready.map(Ok);
                }
                continue;
            }

            self.have_pending_command = true;
        }
    }
}

/// Runs one command in parallel mode.
///
/// Once any command fails in a way that aborts xargs (e.g. it exits with 255),
/// `stop` is set so that no new command is started, as in GNU xargs. A command
/// that got here always runs: it comes before the ones that are left out.
fn run_parallel_batch(
    builder: CommandBuilder<'_>,
    stop: &AtomicBool,
    running: &RunningCommands,
) -> Result<CommandResult, XargsError> {
    let result = builder.execute(running);
    if result.is_err() {
        stop.store(true, Ordering::Relaxed);
    }
    result
}

fn combine_results(
    first: Result<CommandResult, XargsError>,
    second: Result<CommandResult, XargsError>,
) -> Result<CommandResult, XargsError> {
    match (first?, second) {
        (mut result, Ok(other)) => {
            result.combine(other);
            Ok(result)
        }
        (CommandResult::Failure, Err(e)) if e.exit_code() == 1 => {
            Err(XargsError::AfterCommandFailure(Box::new(e)))
        }
        (_, Err(e)) => Err(e),
    }
}

fn process_input(
    builder_options: &CommandBuilderOptions,
    args: &mut (dyn ArgumentReader + Send),
    options: &InputProcessOptions,
) -> Result<CommandResult, XargsError> {
    let batches = CommandBatchIter::new(builder_options, args, options)?;

    if let Some(max_procs) = options.max_procs {
        return process_input_parallel(batches, max_procs);
    }
    let running = RunningCommands::default();
    let mut result = Ok(CommandResult::Success);
    for batch in batches {
        let step = batch.and_then(|builder| builder.execute(&running));
        result = combine_results(result, step);
        if result.is_err() {
            break;
        }
    }
    result
}

type Worker<'scope> = ScopedJoinHandle<'scope, Result<CommandResult, XargsError>>;

/// Joins the workers whose command has finished. If none has and `wait` is
/// set, waits for the oldest one instead.
fn join_workers(
    workers: &mut VecDeque<Worker<'_>>,
    result: &mut Result<CommandResult, XargsError>,
    wait: bool,
) {
    let (finished, running) = std::mem::take(workers)
        .into_iter()
        .partition::<VecDeque<_>, _>(ScopedJoinHandle::is_finished);
    *workers = running;
    let mut finished = finished;
    if finished.is_empty() && wait {
        finished.extend(workers.pop_front());
    }
    for worker in finished {
        let worker_result = worker
            .join()
            .unwrap_or_else(|panic| std::panic::resume_unwind(panic));
        let so_far = std::mem::replace(result, Ok(CommandResult::Success));
        *result = combine_results(so_far, worker_result);
    }
}

#[cfg(unix)]
struct CloseOnDrop(signal_hook::iterator::Handle);

#[cfg(unix)]
impl Drop for CloseOnDrop {
    fn drop(&mut self) {
        self.0.close();
    }
}

/// `-P`: runs up to `max_procs` commands at once, one thread per command. Input
/// is only read once there is room for another command. When no more threads
/// can be started, waits for a command to finish and tries again.
fn process_input_parallel(
    mut batches: CommandBatchIter<'_>,
    max_procs: usize,
) -> Result<CommandResult, XargsError> {
    let stop = AtomicBool::new(false);
    let running = RunningCommands::default();
    running.lock().max_slots = match max_procs {
        0 => usize::MAX,
        limit => limit,
    };
    // From here on these signals no longer kill xargs. Several of the same kind
    // sent at once may count as one.
    #[cfg(unix)]
    let mut signals = Signals::new([SIGUSR1, SIGUSR2])?;
    #[cfg(unix)]
    let signals_handle = signals.handle();

    std::thread::scope(|scope| {
        // Ends the signal thread on every way out, a panic included, since the
        // scope waits for it.
        #[cfg(unix)]
        let _close_signals = CloseOnDrop(signals_handle);
        // Without a thread to spare the signals are merely ignored.
        #[cfg(unix)]
        let _ = std::thread::Builder::new().spawn_scoped(scope, || {
            for signal in signals.forever() {
                running.handle_signal(signal);
            }
        });

        let mut workers = VecDeque::new();
        let mut result = Ok(CommandResult::Success);

        let end = loop {
            let slot = running.acquire_slot();
            if stop.load(Ordering::Relaxed) {
                break Ok(CommandResult::Success);
            }
            let Some(batch) = batches.next() else {
                break Ok(CommandResult::Success);
            };
            let builder = match batch {
                Ok(builder) => builder,
                Err(e) => break Err(e),
            };
            // A finished thread keeps its resources until it is joined.
            join_workers(&mut workers, &mut result, false);
            // The command is sent once the thread runs, so that it is kept
            // if the thread cannot be started.
            let job = loop {
                let (job, next_job) = mpsc::channel();
                let stop = &stop;
                let running = &running;
                let spawned =
                    std::thread::Builder::new().spawn_scoped(scope, move || {
                        match next_job.recv() {
                            Ok((builder, _slot)) => run_parallel_batch(builder, stop, running),
                            Err(_) => Ok(CommandResult::Success),
                        }
                    });
                match spawned {
                    Ok(worker) => {
                        workers.push_back(worker);
                        break Ok(job);
                    }
                    Err(e) if workers.is_empty() => break Err(e),
                    Err(_) => join_workers(&mut workers, &mut result, true),
                }
            };
            match job {
                Ok(job) => {
                    // A command may have failed while we waited for input or a
                    // thread. The worker only stops receiving once it has the command.
                    if !stop.load(Ordering::Relaxed) {
                        let _ = job.send((builder, slot));
                    }
                }
                Err(e) => break Err(format!("Failed to start a thread: {e}").into()),
            }
        };

        while !workers.is_empty() {
            join_workers(&mut workers, &mut result, true);
        }
        // The error of a command comes before one in the input.
        combine_results(result, end)
    })
}

fn parse_delimiter(s: &str) -> Result<u8, String> {
    match s.strip_prefix('\\') {
        Some(hex) if hex.starts_with('x') => {
            u8::from_str_radix(&hex[1..], 16).map_err(|e| format!("Invalid hex sequence: {e}"))
        }
        Some(oct) if oct.starts_with(|c: char| c.is_digit(8)) => u32::from_str_radix(oct, 8)
            .ok()
            .and_then(|value| u8::try_from(value).ok())
            .ok_or_else(|| format!("Invalid octal sequence: \\{oct}")),
        Some(special) => match special {
            "a" => Ok(b'\x07'),
            "b" => Ok(b'\x08'),
            "f" => Ok(b'\x0C'),
            "n" => Ok(b'\n'),
            "r" => Ok(b'\r'),
            "t" => Ok(b'\t'),
            "v" => Ok(b'\x0B'),
            "\\" => Ok(b'\\'),
            _ => Err(format!("Invalid escape sequence: \\{special}")),
        },
        None if s.len() == 1 => Ok(s.as_bytes()[0]),
        None => Err("Delimiter must be one byte".to_owned()),
    }
}

fn validate_positive_usize(s: &str) -> Result<usize, String> {
    match s.parse::<usize>() {
        Ok(v) if v > 0 => Ok(v),
        Ok(v) => Err(format!("Value must be > 0, not: {v}")),
        Err(e) => Err(e.to_string()),
    }
}

/// The options that set how many arguments go into each command.
#[derive(Clone, Copy, PartialEq)]
enum BatchOption {
    MaxLines,
    MaxArgs,
    Replace,
}

impl BatchOption {
    /// How the option is named when it is the one being overridden.
    fn long_name(self) -> &'static str {
        match self {
            Self::MaxLines => "--max-lines",
            Self::MaxArgs => "--max-args",
            Self::Replace => "--replace",
        }
    }
}

/// Of the given options, the one that appears last on the command line.
fn last_given<'a>(matches: &clap::ArgMatches, ids: &[&'a str]) -> Option<&'a str> {
    ids.iter()
        .filter_map(|&id| {
            matches
                .indices_of(id)
                .and_then(|mut indices| indices.next_back())
                .map(|index| (index, id))
        })
        .max()
        .map(|(_, id)| id)
}

fn normalize_options(options: Options, matches: &clap::ArgMatches) -> Options {
    // -L, -l, -n and -I/-i are mutually exclusive: the last one given wins and
    // each option it overrides is reported, naming both.
    let mut given: Vec<(usize, BatchOption, &str)> = Vec::new();
    for (id, option, spelling) in [
        (options::MAX_LINES, BatchOption::MaxLines, "-L"),
        (
            options::MAX_LINES_L,
            BatchOption::MaxLines,
            "--max-lines/-l",
        ),
        (options::MAX_ARGS, BatchOption::MaxArgs, "--max-args/-n"),
        (options::REPLACE, BatchOption::Replace, "--replace/-I/-i"),
        (options::REPLACE_I, BatchOption::Replace, "--replace/-I/-i"),
    ] {
        given.extend(
            matches
                .indices_of(id)
                .into_iter()
                .flatten()
                .map(|index| (index, option, spelling)),
        );
    }
    given.sort_by_key(|&(index, _, _)| index);

    // The -n values, in the same order as the -n occurrences in `given`.
    let mut max_args_values = matches
        .get_many::<usize>(options::MAX_ARGS)
        .into_iter()
        .flatten();

    let mut winner: Option<BatchOption> = None;
    for (_, option, spelling) in given {
        let is_single_arg = option == BatchOption::MaxArgs && max_args_values.next() == Some(&1);
        match winner {
            Some(previous) if previous != option => {
                // -n1 after -I changes nothing, as -I already takes one
                // argument at a time.
                if previous == BatchOption::Replace && is_single_arg {
                    continue;
                }
                let previous = previous.long_name();
                eprintln!(
                    "xargs: warning: options {previous} and {spelling} are mutually exclusive, \
                    ignoring previous {previous} value"
                );
                winner = Some(option);
            }
            _ => winner = Some(option),
        }
    }

    let (max_args, max_lines, replace) = match winner {
        None => (None, None, None),
        Some(BatchOption::MaxLines) => (None, options.max_lines, None),
        Some(BatchOption::MaxArgs) => (options.max_args, None, None),
        // If `replace`, all matches in initial args should be replaced with extra args read from stdin.
        // It is possible to have multiple matches and multiple extra args, and the Cartesian product is desired.
        // To be specific, we process extra args one by one, and replace all matches with the same extra arg in each time.
        Some(BatchOption::Replace) => (Some(1), None, options.replace),
    };

    let delimiter = match (options.delimiter, options.null) {
        (Some(delimiter), true) => {
            if matches.indices_of(options::NULL).unwrap().next_back()
                > matches.indices_of(options::DELIMITER).unwrap().next_back()
            {
                Some(b'\0')
            } else {
                Some(delimiter)
            }
        }
        (Some(delimiter), false) => Some(delimiter),
        (None, true) => Some(b'\0'),
        (None, false) => None,
    };

    let eof_delimiter = if delimiter.is_some() {
        None
    } else {
        options.eof_delimiter
    };

    Options {
        arg_file: options.arg_file,
        delimiter,
        exit_if_pass_char_limit: options.exit_if_pass_char_limit,
        max_args,
        max_chars: options.max_chars,
        max_lines,
        no_run_if_empty: options.no_run_if_empty,
        null: options.null,
        replace,
        verbose: options.verbose,
        eof_delimiter,
    }
}

/// Find the option of `command` that `is_option` matches, ignoring positionals.
fn find_option(command: &clap::Command, is_option: impl Fn(&Arg) -> bool) -> Option<&Arg> {
    command
        .get_arguments()
        .filter(|arg| !arg.is_positional())
        .find(|arg| is_option(arg))
}

/// Find the option of `command` whose long name is `name`, or, like GNU
/// getopt_long, starts with `name` when no other long name does.
fn find_long_option<'a>(command: &'a clap::Command, name: &str) -> Option<&'a Arg> {
    if let Some(option) = find_option(command, |a| a.get_long() == Some(name)) {
        return Some(option);
    }
    let mut prefixed = command
        .get_arguments()
        .filter(|arg| arg.get_long().is_some_and(|long| long.starts_with(name)));
    match (prefixed.next(), prefixed.next()) {
        (Some(option), None) => Some(option),
        _ => None,
    }
}

/// Whether `arg` needs a value (`Some(true)`), takes an optional one
/// (`Some(false)`), or takes none (`None`). Its command must be built.
fn value_required(arg: &Arg) -> Option<bool> {
    let range = arg.get_num_args()?;
    (range.max_values() > 0).then(|| range.min_values() > 0)
}

/// Rewrite attached values like `-eVALUE` to `-e=VALUE` for options with
/// clap's `require_equals`. Stops at the command, like GNU getopt.
fn attach_short_equals(command: &clap::Command, args: &[&str]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut rest = args.iter();
    if let Some(name) = rest.next() {
        out.push((*name).to_owned());
    }
    while let Some(&arg) = rest.next() {
        if arg == "--" || arg == "-" || !arg.starts_with('-') {
            out.push(arg.to_owned());
            break;
        }
        let mut next_is_value = false;
        if let Some(long) = arg.strip_prefix("--") {
            out.push(arg.to_owned());
            next_is_value = !long.contains('=')
                && find_long_option(command, long).and_then(value_required) == Some(true);
        } else {
            // A cluster of short options, for example `-tn1` or `-tecd`.
            let cluster = &arg[1..];
            let mut rewritten = None;
            for (i, c) in cluster.char_indices() {
                let Some(option) = find_option(command, |a| a.get_short() == Some(c)) else {
                    break;
                };
                let value = &cluster[i + c.len_utf8()..];
                match value_required(option) {
                    None => continue,
                    Some(true) => next_is_value = value.is_empty(),
                    Some(false) => {
                        if option.is_require_equals_set() && !value.is_empty() {
                            rewritten = Some((&cluster[..i], c, value));
                        }
                    }
                }
                break;
            }
            match rewritten {
                Some((flags, c, value)) => {
                    if !flags.is_empty() {
                        out.push(format!("-{flags}"));
                    }
                    out.push(format!("-{c}={value}"));
                }
                None => out.push(arg.to_owned()),
            }
        }
        if next_is_value {
            if let Some(&value) = rest.next() {
                out.push(value.to_owned());
            }
        }
    }
    out.extend(rest.map(|arg| (*arg).to_owned()));
    out
}

fn xargs_command() -> clap::Command {
    clap::Command::new("xargs")
        .version(crate_version!())
        .args_override_self(true)
        .infer_long_args(true)
        .about("Run commands using arguments derived from standard input")
        .arg(
            Arg::new(options::COMMAND)
                .help("The command to run")
                .trailing_var_arg(true)
                .num_args(0..)
                .value_parser(clap::value_parser!(OsString)),
        )
        .arg(
            Arg::new(options::ARG_FILE)
                .short('a')
                .long(options::ARG_FILE)
                .allow_hyphen_values(true)
                .help("Read arguments from the given file instead of stdin"),
        )
        .arg(
            Arg::new(options::DELIMITER)
                .short('d')
                .long(options::DELIMITER)
                .allow_hyphen_values(true)
                .help("Use the given delimiter to split the input")
                .value_parser(parse_delimiter),
        )
        .arg(
            Arg::new(options::EXIT)
                .short('x')
                .long(options::EXIT)
                .help(
                    "Terminate if a constructed command line would exceed the size \
                    limit (see -s) rather than reducing the argument count",
                )
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new(options::MAX_ARGS)
                .short('n')
                .long(options::MAX_ARGS)
                .allow_hyphen_values(true)
                .help(
                    "Set the max number of arguments read from stdin to be passed \
                    to each command invocation (mutually exclusive with -L and -I/-i)",
                )
                // Keep every occurrence: each one can override an earlier -I.
                .action(ArgAction::Append)
                .value_parser(validate_positive_usize),
        )
        .arg(
            Arg::new(options::MAX_LINES)
                .short('L')
                .allow_hyphen_values(true)
                .help(
                    "Set the max number of lines from stdin to be passed to each \
                    command invocation (mutually exclusive with -n and -I/-i)",
                )
                .value_parser(validate_positive_usize),
        )
        .arg(
            Arg::new(options::MAX_LINES_L)
                .short('l')
                .long(options::MAX_LINES)
                .num_args(0..=1)
                // Like GNU getopt, only an attached value (`-l2`) is the
                // option's: in `xargs -l echo`, echo is the command.
                .require_equals(true)
                // Without a value the option still needs an index to be ordered
                // against -L, -n and -I.
                .default_missing_value("1")
                .require_equals(true)
                .help(
                    "Equivalent to -L, but with a default value of 1 if max-lines \
                    is unspecified",
                )
                .value_name("max-lines")
                .value_parser(validate_positive_usize),
        )
        .arg(
            Arg::new(options::MAX_PROCS)
                .short('P')
                .long(options::MAX_PROCS)
                .allow_hyphen_values(true)
                .help(
                    "Run up to this many commands in parallel (default: 1, 0: as many as possible)",
                )
                .value_parser(clap::value_parser!(usize)),
        )
        .arg(
            Arg::new(options::NO_RUN_IF_EMPTY)
                .short('r')
                .long(options::NO_RUN_IF_EMPTY)
                .help("If there are no input arguments, do not run the command at all")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new(options::NULL)
                .short('0')
                .long(options::NULL)
                .help("Split the input by null terminators rather than whitespace")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new(options::MAX_CHARS)
                .short('s')
                .long(options::MAX_CHARS)
                .allow_hyphen_values(true)
                .help(
                    "Set the max number of characters to be passed to each \
                    invocation",
                )
                .value_parser(validate_positive_usize),
        )
        .arg(
            Arg::new(options::VERBOSE)
                .short('t')
                .long(options::VERBOSE)
                .help("Print each command to stderr before executing it")
                .action(ArgAction::SetTrue),
        )
        .arg(
            Arg::new(options::REPLACE)
                .long(options::REPLACE)
                .short('i')
                .num_args(0..=1)
                .require_equals(true)
                .default_missing_value("{}")
                .value_parser(clap::value_parser!(String))
                .value_name("R")
                .help("If R is specified, the same as -I R; otherwise, the same as -I {}"),
        )
        .arg(
            Arg::new(options::REPLACE_I)
                .short('I')
                .num_args(1)
                .allow_hyphen_values(true)
                .value_name("R")
                .help(
                    "Replace R in initial arguments with names read from standard input; \
                    also, the input is split at newlines only
                    (mutually exclusive with -L and -n)",
                )
                .overrides_with(options::REPLACE)
                .value_parser(clap::value_parser!(String)),
        )
        .arg(
            Arg::new(options::EOF)
                .short('E')
                .num_args(1)
                .allow_hyphen_values(true)
                .value_name("eof-string")
                .help(
                    "If specified, stop processing the input upon reaching an input \
                        item that matches eof-string (ignored if -d or -0 is used)",
                )
                .value_parser(clap::value_parser!(String)),
        )
        .arg(
            Arg::new(options::EOF_E)
                .short('e')
                .long(options::EOF)
                .num_args(0..=1)
                .require_equals(true)
                .allow_hyphen_values(true)
                .value_name("eof-string")
                .help("Alias for -E")
                .overrides_with(options::EOF)
                .value_parser(clap::value_parser!(String)),
        )
}

fn do_xargs(args: &[&str]) -> Result<CommandResult, XargsError> {
    let mut command = xargs_command();
    command.build();
    let args = attach_short_equals(&command, args);
    let matches = command.try_get_matches_from(args);

    let matches = match matches {
        Ok(m) => m,
        Err(e) => match e.kind() {
            ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => {
                // The help/version text already has a newline.
                let mut stdout = io::stdout();
                return write!(stdout, "{e}")
                    .and_then(|()| stdout.flush())
                    .map(|()| CommandResult::Success)
                    .map_err(|e| format!("write error: {}", strip_errno(&e)).into());
            }
            _ => return Err(XargsError::from(e.to_string())),
        },
    };

    let options = Options {
        arg_file: matches
            .get_one::<String>(options::ARG_FILE)
            .filter(|path| path.as_str() != "-")
            .map(std::borrow::ToOwned::to_owned),
        delimiter: matches.get_one::<u8>(options::DELIMITER).copied(),
        exit_if_pass_char_limit: matches.get_flag(options::EXIT),
        max_args: matches
            .get_many::<usize>(options::MAX_ARGS)
            .and_then(|mut values| values.next_back())
            .copied(),
        max_chars: matches.get_one::<usize>(options::MAX_CHARS).copied(),
        max_lines: last_given(&matches, &[options::MAX_LINES, options::MAX_LINES_L])
            .and_then(|option| matches.get_one::<usize>(option).copied()),
        no_run_if_empty: matches.get_flag(options::NO_RUN_IF_EMPTY),
        null: matches.get_flag(options::NULL),
        replace: last_given(&matches, &[options::REPLACE_I, options::REPLACE])
            .and_then(|option| matches.get_one::<String>(option).cloned()),
        verbose: matches.get_flag(options::VERBOSE),
        eof_delimiter: [options::EOF_E, options::EOF]
            .iter()
            .find_map(|&option| matches.get_one::<String>(option))
            .filter(|eof| !eof.is_empty())
            .cloned(),
    };

    let options = normalize_options(options, &matches);

    let action = match matches.get_many::<OsString>(options::COMMAND) {
        Some(args) if args.len() > 0 => {
            ExecAction::Command(args.map(std::borrow::ToOwned::to_owned).collect())
        }
        _ => ExecAction::Echo,
    };
    let mut limiters = LimiterCollection::new();
    if let Some(max_args) = options.max_args {
        limiters.add(MaxArgsCommandSizeLimiter::new(max_args));
    }
    if let Some(max_lines) = options.max_lines {
        limiters.add(MaxLinesCommandSizeLimiter::new(max_lines));
    }
    let max_chars = options
        .max_chars
        .unwrap_or_else(|| MaxCharsCommandSizeLimiter::new_default().max_chars);
    limiters.add(MaxCharsCommandSizeLimiter::new(max_chars));
    #[cfg(not(unix))]
    limiters.add(MaxCharsCommandSizeLimiter::new(system_arg_max()));

    let mut builder_options =
        CommandBuilderOptions::new(action, limiters, options.replace.clone(), max_chars).map_err(
            |_| "Base command and environment are too large to fit into one command execution",
        )?;

    builder_options.verbose = options.verbose;
    builder_options.close_stdin = options.arg_file.is_none();

    let args_file: Box<dyn Read + Send> = if let Some(path) = &options.arg_file {
        Box::new(
            fs::File::open(path)
                .map_err(|e| format!("Failed to open {path}: {}", strip_errno(&e)))?,
        )
    } else {
        Box::new(io::stdin())
    };

    let mut args: Box<dyn ArgumentReader + Send> = if let Some(delimiter) = options.delimiter {
        Box::new(ByteDelimitedArgumentReader::new(args_file, delimiter))
    } else if options.replace.is_some() {
        Box::new(WhitespaceDelimitedArgumentReader::whole_lines(args_file))
    } else {
        Box::new(WhitespaceDelimitedArgumentReader::new(args_file))
    };

    if let Some(eof_delimiter) = options.eof_delimiter {
        args = Box::new(EofArgumentReader::new(args, &eof_delimiter));
    }

    let max_procs = matches.get_one::<usize>(options::MAX_PROCS).copied();

    let result = process_input(
        &builder_options,
        &mut *args,
        &InputProcessOptions::new(
            options.exit_if_pass_char_limit,
            options.max_args,
            options.max_lines,
            options.no_run_if_empty || options.replace.is_some(),
            max_procs,
        ),
    )?;

    #[cfg(unix)]
    if options.arg_file.is_none() {
        let pending = args.buffered_bytes();
        if pending > 0 {
            use nix::unistd::{lseek, Whence};
            let _ = lseek(io::stdin(), -(pending as i64), Whence::SeekCur);
        }
    }

    Ok(result)
}

#[must_use]
pub fn xargs_main(args: &[&str]) -> i32 {
    match do_xargs(args) {
        Ok(CommandResult::Success) => 0,
        Ok(CommandResult::Failure) => 123,
        Err(e) => {
            eprintln!("Error: {e}");
            e.exit_code()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rewrite(args: &[&str]) -> Vec<String> {
        let mut command = xargs_command();
        command.build();
        attach_short_equals(&command, args)
    }

    #[test]
    fn format_command_line_quotes_only_where_needed() {
        let mut command = std::process::Command::new("echo");
        command
            .args(["plain", "a b", "it's", ""])
            .env("VAR", "value");
        assert_eq!(
            format_command_line(&command),
            "echo plain 'a b' \"it's\" ''"
        );
    }

    #[test]
    fn replace_in_os_str_replaces_every_occurrence() {
        assert_eq!(
            replace_in_os_str(OsStr::new("{}a{}{}"), "{}", OsStr::new("xy")),
            "xyaxyxy"
        );
        assert_eq!(
            replace_in_os_str(OsStr::new("abc"), "{}", OsStr::new("xy")),
            "abc"
        );
    }

    #[test]
    fn replace_in_os_str_empty_pattern_only_matches_empty_arg() {
        assert_eq!(
            replace_in_os_str(OsStr::new(""), "", OsStr::new("xy")),
            "xy"
        );
        assert_eq!(
            replace_in_os_str(OsStr::new("a-b"), "", OsStr::new("xy")),
            "a-b"
        );
    }

    #[test]
    #[cfg(unix)]
    fn replace_in_os_str_keeps_non_utf8_bytes() {
        use std::os::unix::ffi::OsStrExt;
        let replacement = OsStr::from_bytes(b"\xff");
        assert_eq!(
            replace_in_os_str(OsStr::new("a{}b"), "{}", replacement).as_bytes(),
            b"a\xffb"
        );
        assert_eq!(
            replace_in_os_str(OsStr::from_bytes(b"\xfe{}"), "{}", OsStr::new("c")).as_bytes(),
            b"\xfec"
        );
    }

    #[test]
    fn attach_short_equals_rewrites_attached_values() {
        assert_eq!(rewrite(&["xargs", "-ecd"]), ["xargs", "-e=cd"]);
        assert_eq!(rewrite(&["xargs", "-e=cd"]), ["xargs", "-e==cd"]);
        assert_eq!(rewrite(&["xargs", "-e-end"]), ["xargs", "-e=-end"]);
        assert_eq!(rewrite(&["xargs", "-tecd"]), ["xargs", "-t", "-e=cd"]);
        assert_eq!(rewrite(&["xargs", "-e"]), ["xargs", "-e"]);
        assert_eq!(rewrite(&["xargs", "-i_"]), ["xargs", "-i=_"]);
        assert_eq!(rewrite(&["xargs", "-i={}"]), ["xargs", "-i=={}"]);
        assert_eq!(rewrite(&["xargs", "-ti_"]), ["xargs", "-t", "-i=_"]);
        assert_eq!(rewrite(&["xargs", "-i"]), ["xargs", "-i"]);
        assert_eq!(rewrite(&["xargs", "-E", "-end"]), ["xargs", "-E", "-end"]);
        assert_eq!(rewrite(&["xargs", "--eof", "cd"]), ["xargs", "--eof", "cd"]);
        assert_eq!(rewrite(&["xargs", "-n", "-ecd"]), ["xargs", "-n", "-ecd"]);
        assert_eq!(
            rewrite(&["xargs", "--arg-file", "-e-file"]),
            ["xargs", "--arg-file", "-e-file"]
        );
        assert_eq!(
            rewrite(&["xargs", "--arg-f", "-e-file"]),
            ["xargs", "--arg-f", "-e-file"]
        );
        assert_eq!(rewrite(&["xargs", "--", "-ecd"]), ["xargs", "--", "-ecd"]);
    }

    #[test]
    fn attach_short_equals_rewrites_attached_max_lines() {
        assert_eq!(
            rewrite(&["xargs", "-l2", "echo"]),
            ["xargs", "-l=2", "echo"]
        );
        assert_eq!(rewrite(&["xargs", "-tl2"]), ["xargs", "-t", "-l=2"]);
        assert_eq!(rewrite(&["xargs", "-0l2"]), ["xargs", "-0", "-l=2"]);
        assert_eq!(rewrite(&["xargs", "-l", "echo"]), ["xargs", "-l", "echo"]);
        assert_eq!(rewrite(&["xargs", "-lt"]), ["xargs", "-l=t"]);
        assert_eq!(rewrite(&["xargs", "-n", "-l2"]), ["xargs", "-n", "-l2"]);
        assert_eq!(rewrite(&["xargs", "echo", "-l2"]), ["xargs", "echo", "-l2"]);
    }

    #[test]
    fn attach_short_equals_stops_at_the_command() {
        assert_eq!(rewrite(&["xargs", "echo", "-en"]), ["xargs", "echo", "-en"]);
        assert_eq!(
            rewrite(&["xargs", "-t", "grep", "-efoo"]),
            ["xargs", "-t", "grep", "-efoo"]
        );
        assert_eq!(
            rewrite(&["xargs", "-n1", "grep", "-efoo"]),
            ["xargs", "-n1", "grep", "-efoo"]
        );
        assert_eq!(
            rewrite(&["xargs", "-n", "1", "grep", "-efoo"]),
            ["xargs", "-n", "1", "grep", "-efoo"]
        );
    }

    fn make_arg_init(s: &str) -> Argument {
        Argument {
            arg: s.to_owned().into(),
            kind: ArgumentKind::Initial,
        }
    }

    fn make_arg_hard(s: &str) -> Argument {
        Argument {
            arg: s.to_owned().into(),
            kind: ArgumentKind::HardTerminated,
        }
    }

    fn make_arg_soft(s: &str) -> Argument {
        Argument {
            arg: s.to_owned().into(),
            kind: ArgumentKind::SoftTerminated,
        }
    }

    #[derive(Clone)]
    struct AlwaysRejectLimiter;

    impl CommandSizeLimiter for AlwaysRejectLimiter {
        fn try_arg(
            &mut self,
            arg: Argument,
            _cursor: LimiterCursor<'_>,
        ) -> Result<Argument, ExhaustedCommandSpace> {
            Err(ExhaustedCommandSpace {
                arg,
                out_of_chars: false,
            })
        }

        fn dyn_clone(&self) -> Box<dyn CommandSizeLimiter + Send + Sync> {
            Box::new(self.clone())
        }
    }

    fn empty_cursor() -> LimiterCursor<'static> {
        LimiterCursor { limiters: &mut [] }
    }

    enum Chunk {
        Data(&'static [u8]),
        Error(io::ErrorKind),
    }

    struct ChunkReader {
        chunks: Vec<Chunk>,
        current: usize,
    }

    impl ChunkReader {
        fn new(chunks: Vec<Chunk>) -> Self {
            Self { chunks, current: 0 }
        }
    }

    impl Read for ChunkReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            if self.current >= self.chunks.len() {
                return Ok(0);
            }

            match &mut self.chunks[self.current] {
                Chunk::Data(data) => {
                    let byte_count = std::cmp::min(data.len(), buf.len());
                    buf[..byte_count].copy_from_slice(&(*data)[..byte_count]);
                    if byte_count == data.len() {
                        self.current += 1;
                    } else {
                        *data = &(*data)[byte_count..];
                    }

                    Ok(byte_count)
                }
                Chunk::Error(kind) => {
                    self.current += 1;
                    Err(io::Error::new(*kind, "Synthesized error"))
                }
            }
        }
    }

    #[test]
    fn test_chars_limiter() {
        // Room for exactly "abc" and "a", including terminators.
        let max_chars = count_osstr_chars_for_exec(OsStr::new("abc"))
            + count_osstr_chars_for_exec(OsStr::new("a"));
        let mut limiter = MaxCharsCommandSizeLimiter::new(max_chars);
        assert!(limiter
            .try_arg(make_arg_hard("abc"), empty_cursor())
            .is_ok());
        assert!(limiter
            .try_arg(make_arg_hard("abcd"), empty_cursor())
            .is_err());
        assert!(limiter.try_arg(make_arg_hard("a"), empty_cursor()).is_ok());
    }

    #[cfg(windows)]
    #[test]
    fn test_chars_limiter_windows() {
        let mut limiter = MaxCharsCommandSizeLimiter::new(6);
        assert!(limiter
            .try_arg(make_arg_hard("abcde"), empty_cursor())
            .is_ok());
        assert!(limiter
            .try_arg(make_arg_hard("ab de"), empty_cursor())
            .is_err());
    }

    #[test]
    fn test_default_chars_limiter_caps_string_budget() {
        let default = MaxCharsCommandSizeLimiter::new_default();
        assert!(default.max_chars <= 128 * 1024);
        #[cfg(not(unix))]
        assert!(default.max_chars <= system_arg_max());
    }

    #[test]
    fn test_chars_limiter_asks_cursor() {
        let mut rejects: [Box<dyn CommandSizeLimiter + Send + Sync>; 1] =
            [Box::new(AlwaysRejectLimiter)];
        let reject_cursor = LimiterCursor {
            limiters: &mut rejects,
        };

        let mut limiter =
            MaxCharsCommandSizeLimiter::new(count_osstr_chars_for_exec(OsStr::new("abc")));
        assert!(limiter
            .try_arg(make_arg_hard("abc"), reject_cursor)
            .is_err());
        // Ensure the limiter didn't update before trying the cursor.
        assert!(limiter
            .try_arg(make_arg_hard("abc"), empty_cursor())
            .is_ok());
    }

    #[test]
    fn test_args_limiter() {
        let mut limiter = MaxArgsCommandSizeLimiter::new(2);
        // Should not count initial arguments.
        for _ in 1..3 {
            assert!(limiter
                .try_arg(make_arg_init("abc"), empty_cursor())
                .is_ok());
        }
        assert!(limiter
            .try_arg(make_arg_hard("abc"), empty_cursor())
            .is_ok());
        assert!(limiter
            .try_arg(make_arg_hard("abc"), empty_cursor())
            .is_ok());
        assert!(limiter
            .try_arg(make_arg_hard("abc"), empty_cursor())
            .is_err());
    }

    #[test]
    fn test_args_limiter_asks_cursor() {
        let mut rejects: [Box<dyn CommandSizeLimiter + Send + Sync>; 1] =
            [Box::new(AlwaysRejectLimiter)];
        let reject_cursor = LimiterCursor {
            limiters: &mut rejects,
        };

        let mut limiter = MaxArgsCommandSizeLimiter::new(1);
        assert!(limiter
            .try_arg(make_arg_hard("abc"), reject_cursor)
            .is_err());
        // Ensure the limiter didn't update before trying the cursor.
        assert!(limiter
            .try_arg(make_arg_hard("abc"), empty_cursor())
            .is_ok());
    }

    #[test]
    fn test_lines_limiter() {
        let mut limiter = MaxLinesCommandSizeLimiter::new(2);
        assert!(limiter
            .try_arg(make_arg_soft("abc"), empty_cursor())
            .is_ok());
        assert!(limiter
            .try_arg(make_arg_soft("abc"), empty_cursor())
            .is_ok());
        assert!(limiter
            .try_arg(make_arg_soft("abc"), empty_cursor())
            .is_ok());
        assert!(limiter
            .try_arg(make_arg_hard("abc"), empty_cursor())
            .is_ok());
        assert!(limiter
            .try_arg(make_arg_soft("abc"), empty_cursor())
            .is_ok());
        assert!(limiter
            .try_arg(make_arg_hard("abc"), empty_cursor())
            .is_ok());
        assert!(limiter
            .try_arg(make_arg_soft("abc"), empty_cursor())
            .is_err());
        assert!(limiter
            .try_arg(make_arg_hard("abc"), empty_cursor())
            .is_err());
    }

    #[test]
    fn test_lines_limiter_asks_cursor() {
        let mut rejects: [Box<dyn CommandSizeLimiter + Send + Sync>; 1] =
            [Box::new(AlwaysRejectLimiter)];
        let reject_cursor = LimiterCursor {
            limiters: &mut rejects,
        };

        let mut limiter = MaxLinesCommandSizeLimiter::new(1);
        assert!(limiter
            .try_arg(make_arg_hard("abc"), reject_cursor)
            .is_err());
        // Ensure the limiter didn't update before trying the cursor.
        assert!(limiter
            .try_arg(make_arg_hard("abc"), empty_cursor())
            .is_ok());
    }

    #[test]
    fn whitespace_reader_handles_arguments_across_buffers() {
        // 14 bytes per line, so that the buffer ends inside of quotes, escapes
        // and plain arguments in turn.
        let input = b"'a b' c\\ d  e\n".repeat(INPUT_BUFFER_SIZE);
        let mut reader = WhitespaceDelimitedArgumentReader::new(&input[..]);
        for line in 0..INPUT_BUFFER_SIZE {
            for (expected, kind) in [
                ("a b", ArgumentKind::SoftTerminated),
                ("c d", ArgumentKind::SoftTerminated),
                ("e", ArgumentKind::HardTerminated),
            ] {
                let arg = expected.into();
                assert_eq!(
                    reader.next().unwrap(),
                    Some(Argument { arg, kind }),
                    "line {line}"
                );
            }
        }
        assert_eq!(reader.next().unwrap(), None);
    }

    #[test]
    fn test_whitespace_delimited_reader() {
        let mut reader = WhitespaceDelimitedArgumentReader::new(ChunkReader::new(vec![
            Chunk::Data(b"abc "),
            Chunk::Data(b" def"),
            Chunk::Data(b"\nghi\t\tj"),
            Chunk::Data(b"kl\n"),
            Chunk::Data(b"mn"),
            Chunk::Error(io::ErrorKind::Interrupted),
            Chunk::Data(b"\\\t\\ o 'ab"),
            Chunk::Data(b" \"' \"xy' z\""),
        ]));

        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft("abc"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("def"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft("ghi"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("jkl"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft("mn\t o"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft("ab \""));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft("xy' z"));
        assert_eq!(reader.next().unwrap(), None);
    }

    #[test]
    fn test_whitespace_delimited_reader_trailing_blanks() {
        // A run of blanks before the final newline is a delimiter, not an
        // empty argument, no matter where in the input it appears.
        for input in [
            &b"aaa \nbbb \n"[..],
            &b"aaa\nbbb \n"[..],
            &b"aaa \nbbb\n"[..],
            &b"aaa \nbbb \n \t \n"[..],
        ] {
            let mut reader =
                WhitespaceDelimitedArgumentReader::new(ChunkReader::new(vec![Chunk::Data(input)]));
            assert_eq!(reader.next().unwrap().unwrap().arg, "aaa", "{input:?}");
            assert_eq!(reader.next().unwrap().unwrap().arg, "bbb", "{input:?}");
            assert_eq!(reader.next().unwrap(), None, "{input:?}");
        }

        // Blanks are only a soft terminator, so the newline that follows them
        // does not end the logical line (this matters for -L).
        let mut reader =
            WhitespaceDelimitedArgumentReader::new(ChunkReader::new(vec![Chunk::Data(b"aaa \n")]));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft("aaa"));
        assert_eq!(reader.next().unwrap(), None);

        let mut reader = WhitespaceDelimitedArgumentReader::new(ChunkReader::new(vec![
            Chunk::Data(b"aaa  "),
            Chunk::Error(io::ErrorKind::Interrupted),
            Chunk::Data(b" \t "),
        ]));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft("aaa"));
        assert_eq!(reader.next().unwrap(), None);

        let mut reader =
            WhitespaceDelimitedArgumentReader::new(ChunkReader::new(vec![Chunk::Data(b" \n\t\n")]));
        assert_eq!(reader.next().unwrap(), None);
    }

    #[test]
    fn test_whitespace_delimited_reader_quoted_empty_arguments() {
        // Quotes start an argument even when they contribute no bytes, so an
        // empty quoted string is a real (empty) argument.
        let mut reader = WhitespaceDelimitedArgumentReader::new(ChunkReader::new(vec![
            Chunk::Data(b"'' x \"\"\n"),
            Chunk::Data(b"y ''\n"),
        ]));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft(""));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft("x"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard(""));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft("y"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard(""));
        assert_eq!(reader.next().unwrap(), None);

        // ...but an unterminated one at end of input is dropped, as GNU does.
        let mut reader =
            WhitespaceDelimitedArgumentReader::new(ChunkReader::new(vec![Chunk::Data(b"x ''")]));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft("x"));
        assert_eq!(reader.next().unwrap(), None);
    }

    #[test]
    fn test_whitespace_delimited_reader_only_blanks_separate() {
        // CR, VT and FF are skipped before an argument but are part of one.
        let mut reader =
            WhitespaceDelimitedArgumentReader::new(ChunkReader::new(vec![Chunk::Data(
                b"\r\x0b\x0ca\rb\x0bc\x0cd e\r\n",
            )]));
        assert_eq!(
            reader.next().unwrap().unwrap(),
            make_arg_soft("a\rb\x0bc\x0cd")
        );
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("e\r"));
        assert_eq!(reader.next().unwrap(), None);
    }

    #[test]
    fn test_whitespace_delimited_reader_whole_lines() {
        let mut reader =
            WhitespaceDelimitedArgumentReader::whole_lines(ChunkReader::new(vec![Chunk::Data(
                b" \t a 'b  c' \n\n  \nd\\\ne\n",
            )]));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("a b  c "));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("d\ne"));
        assert_eq!(reader.next().unwrap(), None);
    }

    #[test]
    fn test_eof_argument_reader() {
        let filter = String::from("def");

        let reader = WhitespaceDelimitedArgumentReader::new(ChunkReader::new(vec![Chunk::Data(
            b"abc def ghi",
        )]));
        let mut wrapper = EofArgumentReader::new(Box::new(reader), &filter);
        assert_eq!(wrapper.next().unwrap().unwrap(), make_arg_soft("abc"));
        assert_eq!(wrapper.next().unwrap(), None);
        assert_eq!(wrapper.next().unwrap(), None);

        let reader = WhitespaceDelimitedArgumentReader::new(ChunkReader::new(vec![Chunk::Data(
            b"abc define undef undefined ghi",
        )]));
        let mut wrapper = EofArgumentReader::new(Box::new(reader), &filter);
        assert_eq!(wrapper.next().unwrap().unwrap(), make_arg_soft("abc"));
        assert_eq!(wrapper.next().unwrap().unwrap(), make_arg_soft("define"));
        assert_eq!(wrapper.next().unwrap().unwrap(), make_arg_soft("undef"));
        assert_eq!(wrapper.next().unwrap().unwrap(), make_arg_soft("undefined"));
        assert_eq!(wrapper.next().unwrap().unwrap(), make_arg_soft("ghi"));
        assert_eq!(wrapper.next().unwrap(), None);

        let reader = WhitespaceDelimitedArgumentReader::new(ChunkReader::new(vec![
            Chunk::Data(b"abc "),
            Chunk::Error(io::ErrorKind::Interrupted),
            Chunk::Data(b"deF "),
            Chunk::Error(io::ErrorKind::PermissionDenied),
            Chunk::Data(b"ghi "),
            Chunk::Data(b"def "),
            Chunk::Error(io::ErrorKind::PermissionDenied),
        ]));
        let mut wrapper = EofArgumentReader::new(Box::new(reader), &filter);
        assert_eq!(wrapper.next().unwrap().unwrap(), make_arg_soft("abc"));
        assert_eq!(wrapper.next().unwrap().unwrap(), make_arg_soft("deF"));
        assert_eq!(
            wrapper.next().err().unwrap().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(wrapper.next().unwrap().unwrap(), make_arg_soft("ghi"));
        assert_eq!(wrapper.next().unwrap(), None);
        assert_eq!(wrapper.next().unwrap(), None);
    }

    #[test]
    fn test_byte_delimited_reader_empty_items() {
        // The final delimiter only ends the last item; it adds no empty one.
        let mut reader = ByteDelimitedArgumentReader::new(
            ChunkReader::new(vec![Chunk::Data(b"!ab!!"), Chunk::Data(b"!c!")]),
            b'!',
        );
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard(""));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("ab"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard(""));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard(""));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("c"));
        assert_eq!(reader.next().unwrap(), None);
    }

    #[test]
    fn test_byte_delimited_reader() {
        let mut reader = ByteDelimitedArgumentReader::new(
            ChunkReader::new(vec![
                Chunk::Data(b"ab"),
                Chunk::Error(io::ErrorKind::Interrupted),
                Chunk::Data(b"c!de!"),
                Chunk::Data(b"!ef!!gh"),
                Chunk::Data(b"!ij"),
            ]),
            b'!',
        );

        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("abc"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("de"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard(""));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("ef"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard(""));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("gh"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("ij"));
        assert_eq!(reader.next().unwrap(), None);
    }

    #[test]
    fn test_whitespace_delimited_reader_broken_pipe() {
        let mut reader = WhitespaceDelimitedArgumentReader::new(ChunkReader::new(vec![
            Chunk::Data(b"abc "),
            Chunk::Error(io::ErrorKind::BrokenPipe),
            Chunk::Data(b"def "),
        ]));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft("abc"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_soft("def"));
        assert_eq!(reader.next().unwrap(), None);
    }

    #[test]
    fn test_byte_delimited_reader_broken_pipe() {
        let mut reader = ByteDelimitedArgumentReader::new(
            ChunkReader::new(vec![
                Chunk::Data(b"abc\0"),
                Chunk::Error(io::ErrorKind::BrokenPipe),
                Chunk::Data(b"def\0"),
            ]),
            b'\0',
        );
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("abc"));
        assert_eq!(reader.next().unwrap().unwrap(), make_arg_hard("def"));
        assert_eq!(reader.next().unwrap(), None);
    }

    #[test]
    fn test_reader_consecutive_broken_pipe_limit() {
        let mut chunks = vec![];
        for _ in 0..=MAX_CONSECUTIVE_BROKEN_PIPE {
            chunks.push(Chunk::Error(io::ErrorKind::BrokenPipe));
        }
        chunks.push(Chunk::Data(b"def "));
        let mut reader = WhitespaceDelimitedArgumentReader::new(ChunkReader::new(chunks));
        assert_eq!(
            reader.next().err().unwrap().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    #[test]
    fn test_delimiter_parsing() {
        assert_eq!(parse_delimiter("a").unwrap(), b'a');
        assert_eq!(parse_delimiter("\\x61").unwrap(), b'a');
        assert_eq!(parse_delimiter("\\x00061").unwrap(), b'a');
        assert_eq!(parse_delimiter("\\0141").unwrap(), b'a');
        assert_eq!(parse_delimiter("\\0000141").unwrap(), b'a');
        assert_eq!(parse_delimiter("\\n").unwrap(), b'\n');
        assert_eq!(parse_delimiter("\\0").unwrap(), b'\0');
        assert_eq!(parse_delimiter("\\72").unwrap(), b':');
        assert_eq!(parse_delimiter("\\141").unwrap(), b'a');
        assert_eq!(parse_delimiter("\\377").unwrap(), 0xff);

        assert!(parse_delimiter("\\400").is_err());
        assert!(parse_delimiter("\\0400").is_err());
        assert!(parse_delimiter("\\8").is_err());
        assert!(parse_delimiter("\\09").is_err());
        assert!(parse_delimiter("\\x").is_err());
        assert!(parse_delimiter("\\").is_err());
        assert!(parse_delimiter("abc").is_err());
    }

    fn out_of_processes() -> io::Error {
        io::Error::from(io::ErrorKind::WouldBlock)
    }

    #[test]
    fn test_running_commands_retries_once_another_command_ends() {
        let running = &RunningCommands::default();
        let (started, first_started) = mpsc::channel();
        let (end_first, first_ends) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let first = scope.spawn(move || {
                running.run(
                    || {
                        started.send(()).unwrap();
                        Ok(())
                    },
                    |()| first_ends.recv().map_err(io::Error::other),
                )
            });
            first_started.recv().unwrap();

            let mut attempts = 0;
            let second = scope.spawn(move || {
                running.run(
                    || {
                        attempts += 1;
                        if attempts == 1 {
                            end_first.send(()).unwrap();
                            Err(out_of_processes())
                        } else {
                            Ok(())
                        }
                    },
                    Ok,
                )
            });
            assert!(first.join().unwrap().is_ok());
            assert!(second.join().unwrap().is_ok());
        });
    }

    #[test]
    fn test_running_commands_retries_when_another_command_ended_during_spawn() {
        let running = &RunningCommands::default();
        let (started, first_started) = mpsc::channel();
        let (end_first, first_ends) = mpsc::channel::<()>();
        std::thread::scope(|scope| {
            let first = scope.spawn(move || {
                running.run(
                    || {
                        started.send(()).unwrap();
                        Ok(())
                    },
                    |()| first_ends.recv().map_err(io::Error::other),
                )
            });
            first_started.recv().unwrap();

            let mut attempts = 0;
            let second = scope.spawn(move || {
                running.run(
                    || {
                        attempts += 1;
                        if attempts == 1 {
                            // The first command ends completely before this
                            // spawn reports its failure.
                            end_first.send(()).unwrap();
                            while running.lock().active > 1 {
                                std::thread::yield_now();
                            }
                            Err(out_of_processes())
                        } else {
                            Ok(())
                        }
                    },
                    Ok,
                )
            });
            assert!(first.join().unwrap().is_ok());
            assert!(second.join().unwrap().is_ok());
        });
    }

    #[test]
    fn test_running_commands_fails_when_nothing_else_runs() {
        let running = RunningCommands::default();
        let result = running.run(|| Err::<(), _>(out_of_processes()), Ok);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn combine_results_keeps_123_over_input_errors() {
        let err = combine_results(
            Ok(CommandResult::Failure),
            Err(XargsError::ArgumentTooLarge),
        )
        .err()
        .unwrap();
        assert_eq!(err.exit_code(), 123);
        assert_eq!(err.to_string(), "Argument too large");

        let quote_err = io::Error::new(io::ErrorKind::InvalidInput, UnterminatedQuote(b'"'));
        let err = combine_results(Ok(CommandResult::Failure), Err(XargsError::Io(quote_err)))
            .err()
            .unwrap();
        assert_eq!(err.exit_code(), 123);
        assert!(err.to_string().contains("unmatched double quote"));

        let err = combine_results(
            Ok(CommandResult::Success),
            Err(XargsError::ArgumentTooLarge),
        )
        .err()
        .unwrap();
        assert_eq!(err.exit_code(), 1);

        // Fatal command statuses (124-127) still take precedence over 123.
        for (cx, expected_code) in [
            (CommandExecutionError::UrgentlyFailed, 124),
            (CommandExecutionError::Killed { signal: 9 }, 125),
            (
                CommandExecutionError::CannotRun(io::Error::from(io::ErrorKind::PermissionDenied)),
                126,
            ),
            (CommandExecutionError::NotFound, 127),
        ] {
            let err = combine_results(Ok(CommandResult::Failure), Err(cx.into()))
                .err()
                .unwrap();
            assert_eq!(err.exit_code(), expected_code);
        }
    }
}
