//! Paths encountered during a walk.

use std::borrow::Cow;
use std::cell::{Cell, OnceCell};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt::{self, Display, Formatter};
use std::fs::{self, Metadata};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};

use faccess::{AccessMode, PathExt};
use uucore::fs::FileInformation;
use walkdir::cursor::{CursorEntry, Dir};

use super::Follow;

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
    /// Whether a followed symbolic link leads back to one of its parent directories.
    cycle: bool,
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

    /// Check for a followed symbolic link that leads back to one of its parent directories.
    /// WalkDir finds these itself, so there is no OS error for them.
    pub fn is_cycle(&self) -> bool {
        self.cycle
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
            cycle: false,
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
            cycle: e.loop_ancestor().is_some(),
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
pub struct WalkEntry {
    path: PathBuf,
    depth: usize,
    /// The type of the file and whether the path is a symbolic link, if the
    /// walk told.
    types: Option<(FileType, bool)>,
    /// Whether to follow symlinks.
    follow: Follow,
    /// Cached metadata.
    meta: OnceCell<Result<Metadata, WalkError>>,
    /// Whether a failure to read the metadata has been reported.
    stat_failure_reported: Cell<bool>,
    /// The inode number from the directory listing, if that is the one of the
    /// file being tested.
    #[cfg(unix)]
    listed_inode: Option<u64>,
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

/// The length from which system calls may refuse a path. The margin is for
/// macOS, where /var is a link and what it resolves to counts.
#[cfg(unix)]
const LONG_PATH: usize = uucore::libc::PATH_MAX as usize - 24;
#[cfg(not(unix))]
const LONG_PATH: usize = 32_767;

/// Opens a directory, in several steps if its path is too long for one.
pub(super) fn open_dir(path: &Path) -> io::Result<Dir> {
    let open = |dir: Option<Dir>, step: &Path| match dir {
        Some(dir) => dir.open_dir(step),
        None => Dir::open(step),
    };
    let mut dir = None;
    let mut step = PathBuf::new();
    for name in path {
        if step.as_os_str().len() + "/".len() + name.len() >= LONG_PATH {
            dir = Some(open(dir, &step)?);
            step.clear();
        }
        step.push(name);
    }
    open(dir, &step)
}

/// The parent directory and the name in it of a path that may be longer than
/// what system calls take.
fn split_long_path(path: &Path) -> io::Result<Option<(Dir, &OsStr)>> {
    if path.as_os_str().len() < LONG_PATH {
        return Ok(None);
    }
    path.parent()
        .zip(path.file_name())
        .map(|(parent, name)| Ok((open_dir(parent)?, name)))
        .transpose()
}

/// Gets the metadata of a path of any length.
pub(super) fn stat(path: &Path, follow: bool) -> io::Result<Metadata> {
    #[cfg(unix)]
    if let Some((dir, name)) = split_long_path(path)? {
        use rustix::fs::{openat, Mode, OFlags};

        // std only does it from a path or an open file, so open the file
        // itself, without reading it.
        #[cfg(any(target_os = "linux", target_os = "android", target_os = "freebsd"))]
        let mut flags = OFlags::PATH;
        // There the file has to be readable.
        #[cfg(not(any(target_os = "linux", target_os = "android", target_os = "freebsd")))]
        let mut flags = OFlags::NONBLOCK;
        if !follow {
            #[cfg(target_vendor = "apple")]
            flags.insert(OFlags::from_bits_retain(uucore::libc::O_SYMLINK as _));
            #[cfg(not(target_vendor = "apple"))]
            flags.insert(OFlags::NOFOLLOW);
        }
        let file = openat(dir, name, flags | OFlags::CLOEXEC, Mode::empty())?;
        return fs::File::from(file).metadata();
    }
    if follow {
        path.metadata()
    } else {
        path.symlink_metadata()
    }
}

/// Spells `path`, found in the walk of `root`, like this starting point.
///
/// Leaving a directory drops what follows the last normal component of the
/// starting point, e.g. "dir//" and "dir/." both become "dir".
fn respell<'a>(root: &Path, path: &'a Path) -> Cow<'a, Path> {
    let root_bytes = root.as_os_str().as_encoded_bytes();
    let after_root = path.as_os_str().as_encoded_bytes().strip_prefix(root_bytes);
    // "top/.hidden" does not start with the directory "top/.".
    if after_root
        .is_some_and(|rest| matches!(rest.first(), None | Some(b'/')) || root_bytes.ends_with(b"/"))
    {
        return path.into();
    }
    match path.strip_prefix(root) {
        Ok(below_root) if below_root.as_os_str().is_empty() => root.to_path_buf().into(),
        Ok(below_root) => root.join(below_root).into(),
        Err(_) => path.into(),
    }
}

/// What identifies a directory, whatever its path.
pub(crate) fn dir_id(path: &Path) -> Option<FileInformation> {
    let dir = open_dir(path).ok()?;
    #[cfg(windows)]
    let dir = std::os::windows::io::AsHandle::as_handle(&dir);
    FileInformation::from_file(&dir).ok()
}

impl WalkEntry {
    /// Create a new WalkEntry for a specific file.
    pub fn new(path: impl Into<PathBuf>, depth: usize, follow: Follow) -> Self {
        Self {
            path: path.into(),
            depth,
            types: None,
            follow,
            meta: OnceCell::new(),
            stat_failure_reported: Cell::new(false),
            #[cfg(unix)]
            listed_inode: None,
        }
    }

    /// Convert an entry of the walk of `root` to a [WalkEntry].  Errors due to broken symbolic links
    /// will be converted to valid entries, but other errors will be propagated.
    pub fn from_walkdir(
        result: Result<CursorEntry, walkdir::Error>,
        root: &Path,
        follow: Follow,
    ) -> Result<Self, WalkError> {
        match result {
            Ok(entry) => {
                let entry = entry.dir_entry();
                let mut ret = Self::new(respell(root, entry.path()), entry.depth(), follow);
                // DirEntry::file_type() is wrong for root symlinks when follow_root_links is set
                if entry.depth() != 0 || follow == Follow::Never {
                    ret.types = Some((entry.file_type().into(), entry.path_is_symlink()));
                    // A followed link is listed with its own number, not its target's.
                    #[cfg(unix)]
                    if entry.depth() != 0 && !(ret.follow() && entry.path_is_symlink()) {
                        ret.listed_inode = Some(walkdir::os::unix::DirEntryExt::ino(entry));
                    }
                }
                Ok(ret)
            }
            Err(e) => {
                let mut e = WalkError::from(e);
                e.path = e.path.map(|path| respell(root, &path).into_owned());
                // Detect broken symlinks and replace them with explicit entries
                if let (true, Some(path), Some(depth)) = (e.is_not_found(), e.path(), e.depth()) {
                    let link = Self::new(path, depth, Follow::Never);
                    if link.metadata().is_ok() {
                        return Ok(link);
                    }
                }
                Err(e)
            }
        }
    }

    /// Get the path to this entry.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Get the path to this entry.
    pub fn into_path(self) -> PathBuf {
        self.path
    }

    /// Get the name of this entry.
    pub fn file_name(&self) -> &OsStr {
        // Path::file_name() only works if the last component is normal
        self.path
            .components()
            .next_back()
            .map_or_else(|| self.path.as_os_str(), std::path::Component::as_os_str)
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
        self.depth
    }

    /// Get whether symbolic links are followed for this entry.
    pub fn follow(&self) -> bool {
        self.follow.follow_at_depth(self.depth())
    }

    /// Get the metadata on a cache miss.
    fn get_metadata(&self) -> Result<Metadata, WalkError> {
        self.follow.metadata_at_depth(self.path(), self.depth())
    }

    /// Get the [Metadata] for this entry, following symbolic links if appropriate.
    /// Multiple calls to this function will cache and re-use the same [Metadata].
    pub fn metadata(&self) -> Result<&Metadata, WalkError> {
        let result = self.meta.get_or_init(|| self.get_metadata());
        result.as_ref().map_err(std::clone::Clone::clone)
    }

    /// The inode number, if known without reading the metadata.
    #[cfg(unix)]
    pub(super) fn listed_inode(&self) -> Option<u64> {
        self.listed_inode
    }

    /// Note that a failure to read the metadata is being reported. Returns
    /// whether it already was, so that several tests report it only once.
    pub(super) fn mark_stat_failure_reported(&self) -> bool {
        self.stat_failure_reported.replace(true)
    }

    /// Get the file type of this entry.
    pub fn file_type(&self) -> FileType {
        self.types.map_or_else(
            || {
                self.metadata()
                    .map_or(FileType::Unknown, |m| m.file_type().into())
            },
            |(file_type, _)| file_type,
        )
    }

    /// Check whether this entry is a symbolic link, regardless of whether links
    /// are being followed.
    pub fn path_is_symlink(&self) -> bool {
        if let Some((_, is_symlink)) = self.types {
            is_symlink
        } else if self.follow() {
            stat(&self.path, false).is_ok_and(|m| m.file_type().is_symlink())
        } else {
            self.file_type().is_symlink()
        }
    }

    /// Whether this is a followed link to a directory of the walk, or above its
    /// starting point, that contains it. The walk gives an error for it as well.
    pub(crate) fn is_loop(&self, above_root: &[FileInformation]) -> bool {
        if self.depth() == 0 || !self.file_type().is_dir() || !self.path_is_symlink() {
            return false;
        }
        let Some(target) = dir_id(self.path()) else {
            return false;
        };
        let mut walked = self.path().ancestors().skip(1).take(self.depth());
        above_root.contains(&target) || walked.any(|dir| dir_id(dir).as_ref() == Some(&target))
    }

    /// Read the target of this symbolic link.
    pub(super) fn read_link(&self) -> io::Result<PathBuf> {
        #[cfg(unix)]
        if let Some((dir, name)) = split_long_path(self.path())? {
            use std::os::unix::ffi::OsStringExt;

            let target = rustix::fs::readlinkat(dir, name, Vec::new())?;
            return Ok(std::ffi::OsString::from_vec(target.into_bytes()).into());
        }
        self.path().read_link()
    }

    /// Remove this entry, which has to be empty if it is a directory.
    pub(super) fn remove(&self) -> io::Result<()> {
        let is_dir = self.file_type().is_dir() && !self.path_is_symlink();
        match (split_long_path(self.path())?, is_dir) {
            (Some((dir, name)), true) => dir.remove_dir(name),
            (Some((dir, name)), false) => dir.remove_file(name),
            (None, true) => fs::remove_dir(self.path()),
            (None, false) => fs::remove_file(self.path()),
        }
    }

    /// Check whether the current user has this access to the entry.
    pub(super) fn is_accessible(&self, mode: AccessMode) -> bool {
        #[cfg(unix)]
        if let Ok(Some((dir, name))) = split_long_path(self.path()) {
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
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[rstest::rstest]
    #[case::same("top", "top/one", "top/one")]
    #[case::same_filesystem_root("/", "/one", "/one")]
    #[case::slashes("top//", "top/one/two", "top//one/two")]
    #[case::dot("top/.", "top/one", "top/./one")]
    #[case::dot_hidden_file("top/.", "top/.one", "top/./.one")]
    #[case::starting_point("top/", "top", "top/")]
    fn respell_keeps_the_starting_point(
        #[case] root: &str,
        #[case] path: &str,
        #[case] expected: &str,
    ) {
        // Compared as strings, since paths ignore the differences at stake.
        assert_eq!(respell(root.as_ref(), path.as_ref()).as_os_str(), expected);
    }

    #[test]
    fn stat_tells_that_a_long_path_is_missing() {
        let path = PathBuf::from("missing/".repeat(1000));
        let error = stat(&path, false).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::NotFound);
    }
}
