// This file is part of the uutils findutils package.
//
// For the full copyright and license information, please view the LICENSE
// file that was distributed with this source code.
use std::{
    fs::File,
    io::{stderr, Write},
};

use super::{Matcher, MatcherIO, StdoutErrors, WalkEntry, WalkError};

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

/// Print GNU find's one-line diagnostic for an entry whose stat failed.
/// `WalkEntry::metadata()` wraps the stat error in a `WalkError` that may not
/// carry the entry's path, so the entry's own path is the fallback for the
/// `'path'` part of the message.
pub(super) fn print_stat_failure(e: &WalkError, file_info: &WalkEntry) {
    let message = uucore::error::strip_errno(&std::io::Error::from(e));
    let path = e.path().unwrap_or_else(|| file_info.path());
    writeln!(
        &mut stderr(),
        "{}: '{}': {message}",
        crate::find::program_name(),
        path.display()
    )
    .unwrap();
}

/// Print the diagnostic for an entry whose stat failed and record the failure
/// in the exit status; the walk carries on with the next entry, the way GNU
/// find does. With
/// `-ignore_readdir_race`, a vanished non-root entry is skipped silently,
/// the way the delete matcher treats one.
pub(super) fn report_stat_failure(
    e: &WalkError,
    file_info: &WalkEntry,
    matcher_io: &mut MatcherIO,
) {
    if e.is_not_found() && matcher_io.ignore_readdir_race() && file_info.depth() > 0 {
        return;
    }
    print_stat_failure(e, file_info);
    matcher_io.set_exit_code(1);
}

impl Ls {
    fn format_last_modified(metadata: &std::fs::Metadata) -> String {
        metadata
            .modified()
            .ok()
            .and_then(|t| jiff::Timestamp::try_from(t).ok())
            .map(|ts| {
                ts.to_zoned_datetime(jiff::tz::TimeZone::system())
                    .strftime("%b %e %H:%M")
                    .to_string()
            })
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
        let last_modified = Self::format_last_modified(metadata);
        let mut path = file_info.path().to_string_lossy().into_owned();
        if file_info.file_type().is_symlink() {
            if let Ok(target) = std::fs::read_link(file_info.path()) {
                path.push_str(" -> ");
                path.push_str(&target.to_string_lossy());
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
        let last_modified = Self::format_last_modified(metadata);
        let path = file_info.path().to_string_lossy();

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
