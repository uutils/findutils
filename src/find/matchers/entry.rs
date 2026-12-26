//! Paths encountered during a walk.

use std::cell::OnceCell;
use std::error::Error;
use std::ffi::OsStr;
use std::fmt::{self, Display, Formatter};
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use faccess::{AccessMode, PathExt};
use walkdir::cursor::{CursorEntry, Dir, ReadDirBuffer};

use super::Follow;

/// Wrapper for a directory entry.
#[derive(Debug)]
enum Entry<'a> {
    /// Wraps an explicit path and depth.
    Explicit(PathBuf, usize),
    /// Wraps an entry of the walk, with its path if it is not the one to show.
    Walked(CursorEntry<'a>, Option<PathBuf>),
}

/// File types.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum FileType {
    Unknown,
    Fifo,
    CharDevice,
    Directory,
    BlockDevice,
    Regular,
    Symlink,
    Socket,
}

impl FileType {
    pub fn is_dir(self) -> bool {
        self == Self::Directory
    }

    pub fn is_file(self) -> bool {
        self == Self::Regular
    }

    pub fn is_symlink(self) -> bool {
        self == Self::Symlink
    }
}

/// Converts a file type that has the methods of the one of std.
macro_rules! impl_from_file_type {
    ($file_type:ty, $extension:path) => {
        impl From<$file_type> for FileType {
            fn from(t: $file_type) -> Self {
                if t.is_dir() {
                    return Self::Directory;
                }
                if t.is_file() {
                    return Self::Regular;
                }
                if t.is_symlink() {
                    return Self::Symlink;
                }

                #[cfg(unix)]
                {
                    use $extension as _;

                    if t.is_fifo() {
                        return Self::Fifo;
                    }
                    if t.is_char_device() {
                        return Self::CharDevice;
                    }
                    if t.is_block_device() {
                        return Self::BlockDevice;
                    }
                    if t.is_socket() {
                        return Self::Socket;
                    }
                }

                Self::Unknown
            }
        }
    };
}

impl_from_file_type!(fs::FileType, std::os::unix::fs::FileTypeExt);
impl_from_file_type!(walkdir::FileType, walkdir::os::unix::FileTypeExt);

/// An error encountered while walking a file system.
#[derive(Clone, Debug)]
pub struct WalkError {
    /// The path that caused the error, if known.
    path: Option<PathBuf>,
    /// The depth below the root path, if known.
    depth: Option<usize>,
    /// The io::Error::raw_os_error(), if known.
    raw: Option<i32>,
}

impl WalkError {
    /// Get the path this error occurred on, if known.
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Get the traversal depth when this error occurred, if known.
    pub fn depth(&self) -> Option<usize> {
        self.depth
    }

    /// Get the kind of I/O error.
    pub fn kind(&self) -> ErrorKind {
        io::Error::from(self).kind()
    }

    /// Check for ErrorKind::{NotFound,NotADirectory}.
    pub fn is_not_found(&self) -> bool {
        if self.kind() == ErrorKind::NotFound {
            return true;
        }

        // NotADirectory is nightly-only
        #[cfg(unix)]
        {
            if self.raw == Some(uucore::libc::ENOTDIR) {
                return true;
            }
        }

        false
    }

    /// Check for ErrorKind::FilesystemLoop.
    pub fn is_loop(&self) -> bool {
        #[cfg(unix)]
        return self.raw == Some(uucore::libc::ELOOP);

        #[cfg(not(unix))]
        return false;
    }
}

impl Display for WalkError {
    fn fmt(&self, f: &mut Formatter<'_>) -> Result<(), fmt::Error> {
        let ioe = io::Error::from(self);
        if let Some(path) = &self.path {
            write!(f, "{}: {}", path.display(), ioe)
        } else {
            write!(f, "{}", ioe)
        }
    }
}

impl Error for WalkError {}

impl From<io::Error> for WalkError {
    fn from(e: io::Error) -> Self {
        Self::from(&e)
    }
}

impl From<&io::Error> for WalkError {
    fn from(e: &io::Error) -> Self {
        Self {
            path: None,
            depth: None,
            raw: e.raw_os_error(),
        }
    }
}

impl From<walkdir::Error> for WalkError {
    fn from(e: walkdir::Error) -> Self {
        Self::from(&e)
    }
}

impl From<&walkdir::Error> for WalkError {
    fn from(e: &walkdir::Error) -> Self {
        Self {
            path: e.path().map(std::borrow::ToOwned::to_owned),
            depth: Some(e.depth()),
            raw: e.io_error().and_then(std::io::Error::raw_os_error),
        }
    }
}

impl From<WalkError> for io::Error {
    fn from(e: WalkError) -> Self {
        Self::from(&e)
    }
}

impl From<&WalkError> for io::Error {
    fn from(e: &WalkError) -> Self {
        e.raw
            .map_or_else(|| ErrorKind::Other.into(), Self::from_raw_os_error)
    }
}

/// A path encountered while walking a file system.
#[derive(Debug)]
pub struct WalkEntry<'a> {
    /// The wrapped path/dirent.
    inner: Entry<'a>,
    /// Whether to follow symlinks.
    follow: Follow,
    /// Cached metadata.
    meta: OnceCell<Result<Metadata, WalkError>>,
    /// The parent directory, if the walk closed it and the path is too long.
    reopened_parent: OnceCell<Option<Dir>>,
}

/// Directory prefix and basename of a Unix starting point, as used by
/// -execdir and -printf %f. Keep one trailing slash on the basename.
#[cfg(unix)]
fn split_starting_point(bytes: &[u8]) -> (&[u8], &[u8]) {
    let Some(last) = bytes.iter().rposition(|&b| b != b'/') else {
        // The root is its own working directory and argument.
        return (b"/", b"/");
    };
    let start = bytes[..last]
        .iter()
        .rposition(|&b| b == b'/')
        .map_or(0, |i| i + 1);
    let end = (last + 2).min(bytes.len());
    (&bytes[..start], &bytes[start..end])
}

/// A length that system calls take everywhere: `PATH_MAX` is 1024 on macOS.
const LONG_PATH: usize = 1000;

/// Opens a directory whose path may be longer than what system calls take.
fn open_step_by_step(path: &Path) -> io::Result<Dir> {
    let mut components = path.components();
    let first = components.next().ok_or(ErrorKind::NotFound)?;
    components.try_fold(Dir::open(first)?, |dir, name| dir.open_dir(name))
}

/// Gets the metadata of `name` in `dir`. std only does it from a path or an
/// open file, so open the file itself, without reading it.
#[cfg(unix)]
fn stat_at(dir: &Dir, name: &OsStr, follow: bool) -> io::Result<Metadata> {
    use rustix::fs::{openat, Mode, OFlags};

    #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
    let (open, no_follow) = (OFlags::PATH, OFlags::NOFOLLOW);
    // There the file has to be readable.
    #[cfg(target_vendor = "apple")]
    let (open, no_follow) = (
        OFlags::NONBLOCK,
        OFlags::from_bits_retain(uucore::libc::O_SYMLINK as _),
    );
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "freebsd",
        target_vendor = "apple"
    )))]
    let (open, no_follow) = (OFlags::NONBLOCK, OFlags::NOFOLLOW);

    let flags = if follow { open } else { open | no_follow };
    let file = openat(dir, name, flags | OFlags::CLOEXEC, Mode::empty())?;
    fs::File::from(file).metadata()
}

/// The path to show for a `path` found in the walk of `root`, if it is another.
///
/// Leaving a directory drops what follows the last normal component of the
/// starting point, e.g. "dir//" and "dir/." both become "dir".
fn respell(root: &Path, path: &Path) -> Option<PathBuf> {
    let root_bytes = root.as_os_str().as_encoded_bytes();
    if path.as_os_str().as_encoded_bytes().starts_with(root_bytes) {
        return None;
    }
    let below_root = path.strip_prefix(root).ok()?;
    if below_root.as_os_str().is_empty() {
        return Some(root.into());
    }
    Some(root.join(below_root))
}

impl<'a> WalkEntry<'a> {
    /// Create a new WalkEntry for a specific file.
    pub fn new(path: impl Into<PathBuf>, depth: usize, follow: Follow) -> Self {
        Self {
            inner: Entry::Explicit(path.into(), depth),
            follow,
            meta: OnceCell::new(),
            reopened_parent: OnceCell::new(),
        }
    }

    /// Convert a [CursorEntry] of the walk of `root` to a [WalkEntry].  Errors due to broken
    /// symbolic links will be converted to valid entries, but other errors will be propagated.
    pub fn from_walkdir(
        result: Result<CursorEntry<'a>, walkdir::Error>,
        root: &Path,
        follow: Follow,
    ) -> Result<Self, WalkError> {
        let result = result.map_err(|e| {
            let mut e = WalkError::from(e);
            e.path = e.path.map(|path| respell(root, &path).unwrap_or(path));
            e
        });

        match result {
            Ok(entry) => {
                let dir_entry = entry.dir_entry();
                let ret = if dir_entry.depth() == 0 && follow != Follow::Never {
                    // DirEntry::file_type() is wrong for root symlinks when follow_root_links is set
                    Self::new(root, 0, follow)
                } else {
                    let path = respell(root, dir_entry.path());
                    Self {
                        inner: Entry::Walked(entry, path),
                        follow,
                        meta: OnceCell::new(),
                        reopened_parent: OnceCell::new(),
                    }
                };
                Ok(ret)
            }
            Err(e) if e.is_not_found() => {
                // Detect broken symlinks and replace them with explicit entries
                if let (Some(path), Some(depth)) = (e.path(), e.depth()) {
                    let entry = Self::new(path, depth, Follow::Never);
                    if entry.metadata().is_ok() {
                        return Ok(entry);
                    }
                }

                Err(e)
            }
            Err(e) => Err(e),
        }
    }

    /// Get the path to this entry.
    pub fn path(&self) -> &Path {
        match &self.inner {
            Entry::Explicit(path, _) => path.as_path(),
            Entry::Walked(_, Some(path)) => path,
            Entry::Walked(ent, None) => ent.dir_entry().path(),
        }
    }

    /// Get the path to this entry.
    pub fn into_path(self) -> PathBuf {
        match self.inner {
            Entry::Explicit(path, _) => path,
            Entry::Walked(_, Some(path)) => path,
            Entry::Walked(ent, None) => ent.dir_entry().path().to_path_buf(),
        }
    }

    /// Get the name of this entry.
    pub fn file_name(&self) -> &OsStr {
        match &self.inner {
            Entry::Explicit(path, _) => {
                // Path::file_name() only works if the last component is normal
                path.components()
                    .next_back()
                    .map_or_else(|| path.as_os_str(), std::path::Component::as_os_str)
            }
            Entry::Walked(ent, _) => ent.dir_entry().file_name(),
        }
    }

    /// The directory and name for -execdir. A starting point can end in
    /// an explicit "." or a slash, both of which `Path::file_name` normalizes away.
    pub(super) fn parent_and_name(&self) -> (&Path, &OsStr) {
        let path = self.path();
        #[cfg(unix)]
        if self.depth() == 0 && !path.as_os_str().is_empty() {
            use std::os::unix::ffi::OsStrExt;

            let (parent, name) = split_starting_point(path.as_os_str().as_bytes());
            return (OsStr::from_bytes(parent).as_ref(), OsStr::from_bytes(name));
        }

        (
            path.parent().unwrap_or(path),
            path.file_name().unwrap_or(path.as_os_str()),
        )
    }

    /// Get the depth of this entry below the root.
    pub fn depth(&self) -> usize {
        match &self.inner {
            Entry::Explicit(_, depth) => *depth,
            Entry::Walked(ent, _) => ent.dir_entry().depth(),
        }
    }

    /// Get whether symbolic links are followed for this entry.
    pub fn follow(&self) -> bool {
        self.follow.follow_at_depth(self.depth())
    }

    /// The open parent directory and the name of this entry in it, if its path
    /// may be longer than what system calls take.
    fn parent_dir(&self) -> Option<(&Dir, &OsStr)> {
        if cfg!(not(unix)) || self.depth() == 0 || self.path().as_os_str().len() < LONG_PATH {
            return None;
        }
        if let Entry::Walked(ent, _) = &self.inner {
            if let Some(dir) = ent.parent() {
                return Some((dir, ent.dir_entry().file_name()));
            }
        }
        let dir = self
            .reopened_parent
            .get_or_init(|| open_step_by_step(self.path().parent()?).ok());
        Some((dir.as_ref()?, self.file_name()))
    }

    /// Get the metadata of this entry, bypassing the cache.
    pub(super) fn stat(&self, follow: bool) -> io::Result<Metadata> {
        #[cfg(unix)]
        if let Some((dir, name)) = self.parent_dir() {
            return stat_at(dir, name, follow);
        }
        if follow {
            self.path().metadata()
        } else {
            self.path().symlink_metadata()
        }
    }

    /// Read the target of this symbolic link.
    pub(super) fn read_link(&self) -> io::Result<PathBuf> {
        #[cfg(unix)]
        if let Some((dir, name)) = self.parent_dir() {
            use std::ffi::OsString;
            use std::os::unix::ffi::OsStringExt;

            let target = rustix::fs::readlinkat(dir, name, Vec::new())?;
            return Ok(OsString::from_vec(target.into_bytes()).into());
        }
        self.path().read_link()
    }

    /// Check whether this directory has no entries.
    pub(super) fn is_empty_dir(&self) -> io::Result<bool> {
        let dir = match self.parent_dir() {
            Some((dir, name)) => dir.open_dir(name),
            None => Dir::open(self.path()),
        }?;
        let mut entries = dir.read_dir(ReadDirBuffer::new())?;
        entries.next().transpose().map(|entry| entry.is_none())
    }

    /// Remove this entry, which has to be empty if it is a directory.
    pub(super) fn remove(&self) -> io::Result<()> {
        let is_dir = self.file_type().is_dir() && !self.path_is_symlink();
        match (self.parent_dir(), is_dir) {
            (Some((dir, name)), true) => dir.remove_dir(name),
            (Some((dir, name)), false) => dir.remove_file(name),
            (None, true) => fs::remove_dir(self.path()),
            (None, false) => fs::remove_file(self.path()),
        }
    }

    /// Check whether the current user has this access to the entry.
    pub(super) fn is_accessible(&self, mode: AccessMode) -> bool {
        #[cfg(unix)]
        if let Some((dir, name)) = self.parent_dir() {
            use rustix::fs::{accessat, Access, AtFlags};

            let access = match mode {
                AccessMode::READ => Access::READ_OK,
                AccessMode::WRITE => Access::WRITE_OK,
                _ => Access::EXEC_OK,
            };
            return accessat(dir, name, access, AtFlags::EACCESS).is_ok();
        }
        self.path().access(mode).is_ok()
    }

    /// Get the [Metadata] for this entry, following symbolic links if appropriate.
    /// Multiple calls to this function will cache and re-use the same [Metadata].
    pub fn metadata(&self) -> Result<&Metadata, WalkError> {
        let result = self.meta.get_or_init(|| {
            self.follow
                .metadata_with(self.depth(), |follow| self.stat(follow))
        });
        result.as_ref().map_err(std::clone::Clone::clone)
    }

    /// Get the file type of this entry.
    pub fn file_type(&self) -> FileType {
        match &self.inner {
            Entry::Explicit(_, _) => self
                .metadata()
                .map_or(FileType::Unknown, |m| m.file_type().into()),
            Entry::Walked(ent, _) => ent.dir_entry().file_type().into(),
        }
    }

    /// Check whether this entry is a symbolic link, regardless of whether links
    /// are being followed.
    pub fn path_is_symlink(&self) -> bool {
        match &self.inner {
            Entry::Explicit(path, _) => {
                if self.follow() {
                    path.symlink_metadata()
                        .is_ok_and(|m| m.file_type().is_symlink())
                } else {
                    self.file_type().is_symlink()
                }
            }
            Entry::Walked(ent, _) => ent.dir_entry().path_is_symlink(),
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::same("top", "top/one", None)]
    #[case::same_slashes("top//", "top//one", None)]
    #[case::same_filesystem_root("/", "/one", None)]
    #[case::slashes("top//", "top/one/two", Some("top//one/two"))]
    #[case::dot("top/.", "top/one", Some("top/./one"))]
    #[case::starting_point("top/", "top", Some("top/"))]
    fn respell_keeps_the_starting_point(
        #[case] root: &str,
        #[case] path: &str,
        #[case] expected: Option<&str>,
    ) {
        let respelled = respell(root.as_ref(), path.as_ref());
        // Compared as strings, since paths ignore the differences at stake.
        assert_eq!(respelled.as_deref().and_then(Path::to_str), expected);
    }
}
