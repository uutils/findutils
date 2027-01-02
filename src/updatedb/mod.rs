// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

use std::{
    cell::RefCell,
    ffi::OsStr,
    fmt::Display,
    fs::{self, File, Metadata, OpenOptions},
    io::{self, stderr, BufRead, BufReader, BufWriter, Write},
    path::{Path, PathBuf},
    rc::Rc,
    str::FromStr,
    time::SystemTime,
};

use clap::{
    builder::{PossibleValuesParser, TypedValueParser},
    crate_version, value_parser, Arg, ArgAction, ArgMatches, Command,
};
use uucore::error::{strip_errno, UResult, USimpleError};

use crate::find::{find_main, Dependencies};

pub use crate::locate::DEFAULT_DB_PATH;

// TODO: the `localuser` and `netuser` arguments are accepted but not yet honored; handling them
// will likely involve splitting the find logic into two calls.
pub struct Config {
    find_options: String,
    local_paths: Vec<PathBuf>,
    net_paths: Vec<String>,
    prune_paths: Vec<PathBuf>,
    prune_fs: Vec<String>,
    output: PathBuf,
    db_format: DbFormat,
}

impl From<ArgMatches> for Config {
    fn from(value: ArgMatches) -> Self {
        Self {
            find_options: value
                .get_one::<String>("findoptions")
                .cloned()
                .unwrap_or_else(String::new),
            local_paths: value.get_one::<String>("localpaths").map_or_else(
                || vec![PathBuf::from("/")],
                |s| {
                    s.split_whitespace()
                        .filter_map(|s| PathBuf::from_str(s).ok())
                        .collect()
                },
            ),
            net_paths: value
                .get_one::<String>("netpaths")
                .map(|s| {
                    s.split_whitespace()
                        .map(std::borrow::ToOwned::to_owned)
                        .collect()
                })
                .unwrap_or_default(),
            prune_paths: value.get_one::<String>("prunepaths").map_or_else(
                || {
                    ["/tmp", "/usr/tmp", "/var/tmp", "/afs"]
                        .into_iter()
                        .map(PathBuf::from)
                        .collect()
                },
                |s| s.split_whitespace().map(PathBuf::from).collect(),
            ),
            prune_fs: value.get_one::<String>("prunefs").map_or_else(
                || {
                    ["nfs", "NFS", "proc"]
                        .into_iter()
                        .map(str::to_string)
                        .collect()
                },
                |s| {
                    s.split_whitespace()
                        .map(std::borrow::ToOwned::to_owned)
                        .collect()
                },
            ),
            db_format: value
                .get_one::<DbFormat>("dbformat")
                .copied()
                .unwrap_or_default(),
            output: value
                .get_one::<PathBuf>("output")
                .cloned()
                .unwrap_or_else(|| PathBuf::from(DEFAULT_DB_PATH)),
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub enum DbFormat {
    #[default]
    Locate02,
}

// used for locate's --statistics
impl Display for DbFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Locate02 => f.write_str("GNU LOCATE02"),
        }
    }
}

fn uu_app() -> Command {
    Command::new("updatedb")
        .version(crate_version!())
        .arg(
            Arg::new("findoptions")
                .long("findoptions")
                .require_equals(true)
                .env("FINDOPTIONS")
                .action(ArgAction::Append),
        )
        .arg(
            Arg::new("localpaths")
                .long("localpaths")
                .require_equals(true)
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("netpaths")
                .long("netpaths")
                .require_equals(true)
                .env("NETPATHS")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("prunepaths")
                .long("prunepaths")
                .require_equals(true)
                .env("PRUNEPATHS")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("prunefs")
                .long("prunefs")
                .require_equals(true)
                .env("PRUNEFS")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("output")
                .long("output")
                .require_equals(true)
                .value_parser(value_parser!(PathBuf))
                .default_value(DEFAULT_DB_PATH)
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("localuser")
                .long("localuser")
                .require_equals(true)
                .env("LOCALUSER")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("netuser")
                .long("netuser")
                .require_equals(true)
                .env("NETUSER")
                .action(ArgAction::Set),
        )
        .arg(
            Arg::new("dbformat")
                .long("dbformat")
                .require_equals(true)
                .value_parser(PossibleValuesParser::new(["LOCATE02"]).map(|_| DbFormat::Locate02))
                .action(ArgAction::Set),
        )
}

// The LOCATE02 format elides bytes from the path until the first byte that differs from the
// previous entry. It keeps a running total of the prefix length, and uses 1 or 3 bytes to write
// the difference from the previous prefix length. Paths are provided in sorted order by find.
struct Frcoder<'a> {
    reader: BufReader<&'a [u8]>,
    prev: Option<Vec<u8>>,
    prefix: usize,
    ty: DbFormat,
}

impl<'a> Frcoder<'a> {
    fn new(v: &'a [u8], ty: DbFormat) -> Self {
        Self {
            reader: BufReader::new(v),
            prev: None,
            prefix: 0,
            ty,
        }
    }

    fn generate_header(&self) -> Vec<u8> {
        match self.ty {
            DbFormat::Locate02 => "\0LOCATE02\0".as_bytes().to_vec(),
        }
    }
}

impl Iterator for Frcoder<'_> {
    type Item = Vec<u8>;

    fn next(&mut self) -> Option<Self::Item> {
        let mut path = Vec::new();
        // find prints nul bytes after each path
        if self.reader.read_until(b'\0', &mut path).ok()? == 0 {
            return None;
        }
        // the delimiter must not count as shared, or a repeated path is written without it
        if path.last() == Some(&b'\0') {
            path.pop();
        }

        let prefix = path
            .iter()
            .zip(self.prev.as_deref().unwrap_or_default())
            .take_while(|(a, b)| a == b)
            .count();

        let diff = prefix as i32 - self.prefix as i32;

        // if the prefix delta exceeds 0x7f, we use 0x80 to signal that the next two bytes comprise
        // the delta
        let mut out = Vec::new();
        if diff.abs() > 0x7f {
            out.push(0x80);
            out.extend((diff as i16).to_be_bytes());
        } else {
            out.push(diff as u8);
        }

        out.extend(path.iter().skip(prefix));
        out.push(b'\0');

        self.prefix = prefix;
        self.prev = Some(path);

        Some(out)
    }
}

// capture find's stdout
struct CapturedDependencies {
    output: Rc<RefCell<dyn Write>>,
    now: SystemTime,
}

impl CapturedDependencies {
    fn new(output: Rc<RefCell<dyn Write>>) -> Self {
        Self {
            output,
            now: SystemTime::now(),
        }
    }
}

impl Dependencies for CapturedDependencies {
    fn get_output(&self) -> &RefCell<dyn Write> {
        self.output.as_ref()
    }

    fn now(&self) -> SystemTime {
        self.now
    }

    fn confirm(&self, _prompt: &str) -> bool {
        // updatedb runs non-interactively; there is nothing to confirm.
        false
    }
}

fn do_updatedb(args: &[&str]) -> UResult<()> {
    let matches = match uu_app().try_get_matches_from(args) {
        Ok(m) => m,
        Err(e) => match e.kind() {
            clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion => {
                print!("{e}");
                return Ok(());
            }
            _ => return Err(uucore::error::UClapError::with_exit_code(e, 1).into()),
        },
    };
    let config = Config::from(matches);

    // offload most of the logic to find. Build the argument list as discrete tokens rather than
    // a single string so that paths and options aren't re-split on whitespace and so that an empty
    // `prunefs`/`prunepaths` can't produce an invalid expression (e.g. an empty `( )` group).
    let mut tokens: Vec<String> = Vec::new();
    tokens.extend(
        config
            .local_paths
            .iter()
            .filter_map(|p| p.to_str())
            .map(String::from),
    );
    tokens.extend(config.net_paths.iter().cloned());
    // FINDOPTIONS is a single string of options, split on whitespace as GNU updatedb does
    tokens.extend(config.find_options.split_whitespace().map(String::from));

    // Each clause prunes a subtree (by filesystem type or by path); the final clause prints the
    // entry. Clauses are OR-ed together so a path that matches no prune clause gets printed.
    let mut clauses: Vec<Vec<String>> = Vec::new();
    if !config.prune_fs.is_empty() {
        let mut clause = vec![String::from("(")];
        for (i, fs) in config.prune_fs.iter().enumerate() {
            if i > 0 {
                clause.push(String::from("-or"));
            }
            clause.push(String::from("-fstype"));
            clause.push(fs.clone());
        }
        clause.push(String::from(")"));
        clause.push(String::from("-prune"));
        clauses.push(clause);
    }
    for path in config.prune_paths.iter().filter_map(|p| p.to_str()) {
        if path != "/" && path.ends_with('/') {
            return Err(USimpleError::new(
                1,
                format!("{path}: pruned paths should not contain trailing slashes"),
            ));
        }
        clauses.push(vec![
            String::from("-regex"),
            path.to_string(),
            String::from("-prune"),
        ]);
    }
    clauses.push(vec![String::from("-print0")]);

    for (i, clause) in clauses.into_iter().enumerate() {
        if i > 0 {
            tokens.push(String::from("-or"));
        }
        tokens.extend(clause);
    }
    tokens.push(String::from("-sorted"));

    let mut find_args = vec!["find"];
    find_args.extend(tokens.iter().map(String::as_str));

    let output = Rc::new(RefCell::new(Vec::new()));
    let deps = CapturedDependencies::new(output.clone());
    find_main(find_args.as_slice(), &deps);

    let output = output.borrow();
    write_database(&config.output, |writer| {
        let frcoder = Frcoder::new(output.as_slice(), config.db_format);
        writer.write_all(&frcoder.generate_header())?;
        for v in frcoder {
            writer.write_all(v.as_slice())?;
        }
        Ok(())
    })
}

/// Writes the database to a new file next to `path` and renames it over `path`,
/// so that a failed write keeps the old database and `locate` never reads a
/// partial one. The new file gets the permissions, owner and group of the old
/// database. Its ACLs and extended attributes are not copied, and other hard
/// links to it keep the old contents.
///
/// Writes in place, without that protection, if `path` is something other than a
/// regular file, such as `/dev/null`, if its directory does not allow creating
/// files, if a new file cannot be given the old owner and group, or if `path` is
/// a mount point, such as a file bind-mounted into a container.
fn write_database(
    path: &Path,
    contents: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> UResult<()> {
    // strip the trailing "(os error N)" so write failures read like the create error
    let error = |action: &str, e: io::Error| {
        USimpleError::new(
            1,
            format!("{action} '{}': {}", path.display(), strip_errno(&e)),
        )
    };
    // Replace the file a symlink points to, not the symlink itself.
    let target = fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let old = fs::metadata(&target).ok();

    // A database we may not write to is not replaced either.
    if old.as_ref().is_some_and(Metadata::is_file) {
        OpenOptions::new()
            .write(true)
            .open(&target)
            .map_err(|e| error("cannot create", e))?;
    }
    let temp = create_temp(path, &target, old.as_ref()).map_err(|e| error("cannot create", e))?;

    let Some((temp, file)) = temp else {
        let file = File::create(path).map_err(|e| error("cannot create", e))?;
        return write_and_flush(&file, contents).map_err(|e| error("error writing", e));
    };

    // The file stays open, and so locked, until it has the database's name.
    let written = write_and_flush(&file, contents)
        // Without this, a crash after the rename could leave an empty database.
        .and_then(|()| file.sync_all());
    // Windows may refuse to rename an open file.
    #[cfg(not(unix))]
    drop(file);
    if let Err(e) = written {
        // The write error is the one worth reporting.
        let _ = fs::remove_file(&temp);
        return Err(error("error writing", e));
    }
    match fs::rename(&temp, &target) {
        Ok(()) => {}
        // A mount point cannot be replaced, only written to.
        Err(e) if e.kind() == io::ErrorKind::ResourceBusy => {
            // The database is incomplete if this fails, so the temporary file is kept.
            fs::copy(&temp, &target).map_err(|e| {
                USimpleError::new(
                    1,
                    format!(
                        "error writing '{}': {}, the new database is kept in '{}'",
                        path.display(),
                        strip_errno(&e),
                        temp.display()
                    ),
                )
            })?;
            let _ = fs::remove_file(&temp);
        }
        Err(e) => {
            let _ = fs::remove_file(&temp);
            return Err(error("error writing", e));
        }
    }
    remove_leftovers(&target);
    Ok(())
}

/// Removes the temporary files which earlier runs have left beside `target`.
fn remove_leftovers(target: &Path) {
    let Some(name) = target.file_name() else {
        return;
    };
    let dir = match target.parent() {
        Some(dir) if !dir.as_os_str().is_empty() => dir,
        _ => Path::new("."),
    };
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !is_temp_name(&entry.file_name(), name) || !entry.file_type().is_ok_and(|t| t.is_file())
        {
            continue;
        }
        let Ok(file) = File::open(entry.path()) else {
            continue;
        };
        // A run which is still writing holds the lock.
        if file.try_lock().is_ok() {
            let _ = fs::remove_file(entry.path());
        }
    }
}

/// Whether `file_name` is `<database>.<process ID>.<attempt>.tmp`.
fn is_temp_name(file_name: &OsStr, database: &OsStr) -> bool {
    let number = |part: &[u8]| !part.is_empty() && part.iter().all(u8::is_ascii_digit);
    file_name
        .as_encoded_bytes()
        .strip_prefix(database.as_encoded_bytes())
        .and_then(|rest| rest.strip_prefix(b"."))
        .and_then(|rest| rest.strip_suffix(b".tmp"))
        .is_some_and(|rest| {
            let mut parts = rest.split(|&b| b == b'.');
            matches!(
                (parts.next(), parts.next(), parts.next()),
                (Some(pid), Some(attempt), None) if number(pid) && number(attempt)
            )
        })
}

/// Creates the file that is written and then renamed over `target`, or returns
/// `None` if the database has to be written in place.
fn create_temp(
    path: &Path,
    target: &Path,
    old: Option<&Metadata>,
) -> io::Result<Option<(PathBuf, File)>> {
    let replace = match old {
        Some(old) => old.is_file(),
        // A dangling symlink is written through.
        None => !path.is_symlink(),
    };
    let Some(name) = target.file_name().filter(|_| replace) else {
        return Ok(None);
    };
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    // Keep others out until the file has the old database's permissions.
    #[cfg(unix)]
    if old.is_some() {
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    // A killed run leaves its file behind, and in a container the next run often
    // has the same process ID, so skip the names that are taken.
    let mut attempt = 0;
    let (temp, file) = loop {
        let mut name = name.to_os_string();
        name.push(format!(".{}.{attempt}.tmp", std::process::id()));
        let temp = target.with_file_name(name);
        match options.open(&temp) {
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => attempt += 1,
            Ok(file) => {
                // The lock tells other runs that the file is in use. One of them
                // may have removed it before it was locked.
                let _ = file.lock();
                if temp.exists() {
                    break (temp, Ok(file));
                }
                attempt += 1;
            }
            Err(e) => break (temp, Err(e)),
        }
    };
    let file = match file {
        Ok(file) => file,
        // The directory may not take a new file although the database can be written.
        Err(e)
            if old.is_some()
                && matches!(
                    e.kind(),
                    io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
                ) =>
        {
            return Ok(None)
        }
        Err(e) => return Err(e),
    };

    if let Some(old) = old {
        // The owner goes first, as changing it can clear mode bits.
        if !copy_owner(&file, old) {
            let _ = fs::remove_file(&temp);
            return Ok(None);
        }
        if let Err(e) = file.set_permissions(old.permissions()) {
            let _ = fs::remove_file(&temp);
            return Err(e);
        }
    }
    Ok(Some((temp, file)))
}

/// Gives `file` the owner and group of `old`, and returns whether it has them.
#[cfg(unix)]
fn copy_owner(file: &File, old: &Metadata) -> bool {
    use std::os::unix::fs::{fchown, MetadataExt};

    let same = file
        .metadata()
        .is_ok_and(|new| (new.uid(), new.gid()) == (old.uid(), old.gid()));
    same || fchown(file, Some(old.uid()), Some(old.gid())).is_ok()
}

#[cfg(not(unix))]
fn copy_owner(_file: &File, _old: &Metadata) -> bool {
    true
}

fn write_and_flush(
    file: &File,
    contents: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let mut writer = BufWriter::new(file);
    contents(&mut writer)?;
    writer.flush()
}

pub fn updatedb_main(args: &[&str]) -> i32 {
    match do_updatedb(args) {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(&mut stderr(), "Error: {e}");
            1
        }
    }
}
