// This file is part of the uutils findutils package.
//
// For the full copyright and license information, please view the LICENSE
// file that was distributed with this source code.
use std::{
    fs::File,
    io::{stderr, Write},
    time::SystemTime,
};

use super::{Matcher, MatcherIO, StdoutErrors, WalkEntry, WalkError};

/// Formats the date column: the time of day for
/// timestamps from 180 days before find started until one hour after it,
/// comparing whole seconds, and the year for anything else.
fn format_date(
    modified: SystemTime,
    now: SystemTime,
    time_zone: jiff::tz::TimeZone,
) -> Option<String> {
    // The manual doesn't give these limits, they were checked against GNU find 4.11.0. Exactly
    // 180 days ago and exactly one hour ahead still show the time.
    const RECENT_PAST_SECS: i64 = 180 * 24 * 60 * 60;
    const RECENT_FUTURE_SECS: i64 = 60 * 60;

    let modified = jiff::Timestamp::try_from(modified).ok()?;
    let now = jiff::Timestamp::try_from(now).ok()?.as_second();
    let recent = now - RECENT_PAST_SECS..=now + RECENT_FUTURE_SECS;
    let format = if recent.contains(&modified.as_second()) {
        "%b %e %H:%M"
    } else {
        "%b %e  %Y"
    };
    Some(
        modified
            .to_zoned_datetime(time_zone)
            .strftime(format)
            .to_string(),
    )
}

#[cfg(windows)]
fn format_permissions(file_attributes: u32) -> String {
    let mut attributes = Vec::new();

    // https://learn.microsoft.com/en-us/windows/win32/fileio/file-attribute-constants
    if file_attributes & 0x0001 != 0 {
        attributes.push("read-only");
    }
    if file_attributes & 0x0002 != 0 {
        attributes.push("hidden");
    }
    if file_attributes & 0x0004 != 0 {
        attributes.push("system");
    }
    if file_attributes & 0x0020 != 0 {
        attributes.push("archive");
    }
    if file_attributes & 0x0040 != 0 {
        attributes.push("compressed");
    }
    if file_attributes & 0x0080 != 0 {
        attributes.push("offline");
    }

    attributes.join(", ")
}

pub struct Ls {
    output_file: Option<File>,
    stdout_errors: StdoutErrors,
}

/// Escape a file name the way GNU `find -ls` does: white space, `"` and `\`
/// are backslash-escaped, common controls get their C escapes, and any other
/// non-printable byte is written as a three-digit octal escape. The result is
/// ASCII, so invalid UTF-8 in a name is preserved as octal bytes instead of
/// being replaced.
fn escape_name(name: &[u8]) -> String {
    let mut escaped = String::with_capacity(name.len());
    for &byte in name {
        match byte {
            b' ' => escaped.push_str("\\ "),
            b'"' => escaped.push_str("\\\""),
            b'\\' => escaped.push_str("\\\\"),
            b'\x08' => escaped.push_str("\\b"),
            b'\t' => escaped.push_str("\\t"),
            b'\n' => escaped.push_str("\\n"),
            b'\x0c' => escaped.push_str("\\f"),
            b'\r' => escaped.push_str("\\r"),
            0x21..=0x7e => escaped.push(char::from(byte)),
            _ => {
                escaped.push('\\');
                escaped.push(char::from(b'0' + ((byte >> 6) & 7)));
                escaped.push(char::from(b'0' + ((byte >> 3) & 7)));
                escaped.push(char::from(b'0' + (byte & 7)));
            }
        }
    }
    escaped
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
    let message = uucore::error::strip_errno(&std::io::Error::from(e));
    let path = e.path().unwrap_or_else(|| file_info.path());
    writeln!(
        &mut stderr(),
        "{}: '{}': {message}",
        crate::find::program_name(),
        path.display()
    )
    .unwrap();
    matcher_io.set_exit_code(1);
}

impl Ls {
    fn format_last_modified(metadata: &std::fs::Metadata, now: SystemTime) -> String {
        metadata
            .modified()
            .ok()
            .and_then(|t| format_date(t, now, jiff::tz::TimeZone::system()))
            .unwrap_or_default()
    }

    pub fn new(output_file: Option<File>) -> Self {
        Self {
            output_file,
            stdout_errors: StdoutErrors::default(),
        }
    }

    pub fn with_stdout_errors(mut self, stdout_errors: StdoutErrors) -> Self {
        self.stdout_errors = stdout_errors;
        self
    }

    #[cfg(unix)]
    fn print(
        &self,
        file_info: &WalkEntry,
        matcher_io: &mut MatcherIO,
        mut out: impl Write,
        print_error_message: bool,
    ) {
        use std::os::unix::fs::{FileTypeExt, MetadataExt};

        // GNU find prints one diagnostic for an entry whose stat fails (a
        // file removed after the directory read, a path too long, ...), sets
        // the exit status to 1 and carries on with the remaining entries.
        let metadata = match file_info.metadata() {
            Ok(metadata) => metadata,
            Err(e) => {
                report_stat_failure(&e, file_info, matcher_io);
                return;
            }
        };

        let inode_number = metadata.ino();
        // st_blocks counts 512-byte units; -ls shows 1 KiB ones
        let number_of_blocks = metadata.blocks().div_ceil(2);
        let permission = uucore::fs::display_permissions(metadata, true);
        let hard_links = metadata.nlink();
        let user = super::names::user_name(metadata.uid());
        let group = super::names::group_name(metadata.gid());
        // Device nodes have no size: the column holds their "major, minor" numbers.
        let file_type = metadata.file_type();
        let size = if file_type.is_char_device() || file_type.is_block_device() {
            let rdev = metadata.rdev() as uucore::libc::dev_t;
            format!(
                "{:>3}, {:>3}",
                uucore::libc::major(rdev),
                uucore::libc::minor(rdev)
            )
        } else {
            metadata.size().to_string()
        };
        let last_modified = Self::format_last_modified(metadata, matcher_io.now());
        let mut path = escape_name(file_info.path().as_os_str().as_encoded_bytes());
        if file_info.file_type().is_symlink() {
            if let Ok(target) = std::fs::read_link(file_info.path()) {
                path.push_str(" -> ");
                path.push_str(&escape_name(target.as_os_str().as_encoded_bytes()));
            }
        }

        match writeln!(
            out,
            "{:>9} {:>6} {:<10} {:>3} {:<8} {:<8} {:>8} {} {}",
            inode_number,
            number_of_blocks,
            permission,
            hard_links,
            user,
            group,
            size,
            last_modified,
            path,
        ) {
            Ok(_) => {}
            Err(e) => {
                if print_error_message {
                    writeln!(
                        &mut stderr(),
                        "Error writing {:?} for {}",
                        file_info.path().to_string_lossy(),
                        e
                    )
                    .unwrap();
                    matcher_io.set_exit_code(1);
                } else {
                    self.stdout_errors.handle(&e, matcher_io);
                }
            }
        }
    }

    #[cfg(not(unix))]
    fn print(
        &self,
        file_info: &WalkEntry,
        matcher_io: &mut MatcherIO,
        mut out: impl Write,
        print_error_message: bool,
    ) {
        // Non-Unix targets (Windows, wasm, ...) don't expose inode, owner,
        // group or Unix permission bits, so those columns are left blank.
        // As on Unix, one diagnostic per entry whose stat fails, exit status 1.
        let metadata = match file_info.metadata() {
            Ok(metadata) => metadata,
            Err(e) => {
                report_stat_failure(&e, file_info, matcher_io);
                return;
            }
        };

        let inode_number = 0;
        let size = metadata.len();
        let number_of_blocks = {
            let number_of_blocks = size / 1024;
            let remainder = number_of_blocks % 4;
            if remainder == 0 {
                if number_of_blocks == 0 {
                    4
                } else {
                    number_of_blocks
                }
            } else {
                number_of_blocks + (4 - remainder)
            }
        };
        #[cfg(windows)]
        let permission = {
            use std::os::windows::fs::MetadataExt;
            format_permissions(metadata.file_attributes())
        };
        #[cfg(not(windows))]
        let permission = "?---------";
        let hard_links = 0;
        let user = 0;
        let group = 0;
        let last_modified = Self::format_last_modified(metadata, matcher_io.now());
        let path = escape_name(file_info.path().as_os_str().as_encoded_bytes());

        match writeln!(
            out,
            "{:>9} {:>6} {:<10} {:>3} {:<8} {:<8} {:>8} {} {}",
            inode_number,
            number_of_blocks,
            permission,
            hard_links,
            user,
            group,
            size,
            last_modified,
            path,
        ) {
            Ok(_) => {}
            Err(e) => {
                if print_error_message {
                    writeln!(
                        &mut stderr(),
                        "Error writing {:?} for {}",
                        file_info.path().to_string_lossy(),
                        e
                    )
                    .unwrap();
                    matcher_io.set_exit_code(1);
                } else {
                    self.stdout_errors.handle(&e, matcher_io);
                }
            }
        }
    }
}

impl Matcher for Ls {
    fn matches(&self, file_info: &WalkEntry, matcher_io: &mut MatcherIO) -> bool {
        if let Some(file) = &self.output_file {
            self.print(file_info, matcher_io, file, true);
        } else {
            self.print(
                file_info,
                matcher_io,
                &mut *matcher_io.deps.get_output().borrow_mut(),
                false,
            );
        }
        true
    }

    fn has_side_effects(&self) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, UNIX_EPOCH};

    use jiff::tz::TimeZone;

    use super::{escape_name, format_date};

    #[test]
    fn escape_name_matches_gnu_quoting() {
        assert_eq!(escape_name(b"plain-name_1.txt"), "plain-name_1.txt");
        assert_eq!(escape_name(b"sp ace"), r"sp\ ace");
        assert_eq!(escape_name(b"q\"uote"), r#"q\"uote"#);
        assert_eq!(escape_name(b"back\\slash"), r"back\\slash");
        assert_eq!(escape_name(b"\x08\t\n\x0b\x0c\r"), r"\b\t\n\013\f\r");
        assert_eq!(escape_name(b"\x00\x07\x1b\x7f"), r"\000\007\033\177");
        assert_eq!(escape_name("caf\u{e9}".as_bytes()), r"caf\303\251");
        assert_eq!(escape_name(b"bad\xffname"), r"bad\377name");
    }

    #[test]
    fn date_shows_year_outside_recent_window() {
        // find started at 2023-11-14 22:13:20.9 UTC.
        let now_secs = 1_700_000_000;
        let now = UNIX_EPOCH + Duration::new(now_secs, 900_000_000);
        let date = |secs, nanos| {
            format_date(UNIX_EPOCH + Duration::new(secs, nanos), now, TimeZone::UTC).unwrap()
        };

        assert_eq!(date(now_secs - 15_552_000, 0), "May 18 22:13");
        assert_eq!(date(now_secs - 15_552_001, 999_999_999), "May 18  2023");
        assert_eq!(date(now_secs + 3_600, 500_000_000), "Nov 14 23:13");
        assert_eq!(date(now_secs + 3_601, 0), "Nov 14  2023");
        assert_eq!(
            format_date(UNIX_EPOCH - Duration::from_secs(1), now, TimeZone::UTC).unwrap(),
            "Dec 31  1969"
        );
    }
}
