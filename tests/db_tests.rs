// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

mod common;

use std::process::Command;

use assert_cmd::{assert::OutputAssertExt, cargo::CommandCargoExt};
use rstest::rstest;

const DB_FLAG: &str = "--database=test_data/db/test_data_db";
const INVALID_DB_FLAG: &str = "--database=test_data/db/invalid_db";
const OLD_DB_FLAG: &str = "--database=test_data/db/old_db";

#[test]
fn test_locate_no_matches() {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["usr", DB_FLAG])
        .assert()
        .failure();
}

#[test]
fn test_locate_match() {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["test_data", DB_FLAG])
        .assert()
        .success();
}

#[test]
fn test_locate_no_matches_basename() {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["test_data1234567890", "--basename", DB_FLAG])
        .assert()
        .failure();
}

#[test]
fn test_locate_match_basename() {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["abbbc", "--basename", DB_FLAG])
        .assert()
        .success();
}

#[test]
fn test_locate_existing() {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["abbbc", "--existing", DB_FLAG])
        .assert()
        .success();
}

#[test]
fn test_locate_non_existing() {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["abbbc", "--non-existing", DB_FLAG])
        .assert()
        .failure();
}

#[rstest]
#[case::plain(&[])]
#[case::regex(&["--regex"])]
#[case::limit_is_ignored(&["--limit=1"])]
fn test_locate_statistics_without_pattern(#[case] extra: &[&str]) {
    let mut args = vec!["--statistics", DB_FLAG];
    args.extend(extra);
    let output = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("All Filenames: "), "{stdout}");
    assert!(!stdout.contains("Matching Filenames"), "{stdout}");
    let count: usize = stdout
        .lines()
        .find_map(|l| l.strip_prefix("All Filenames: "))
        .unwrap()
        .parse()
        .unwrap();
    assert!(count > 1, "{stdout}");
}

#[rstest]
#[case::existing("--existing")]
#[case::non_existing("--non-existing")]
fn test_locate_statistics_without_pattern_existence(#[case] flag: &str) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let present = dir.path().display().to_string();
    let missing = dir.path().join("missing").display().to_string();
    let mut contents = b"\0LOCATE02\0\0".to_vec();
    for path in [&present, &missing] {
        contents.extend_from_slice(path.as_bytes());
        contents.extend_from_slice(b"\0\0");
    }
    contents.pop();
    std::fs::write(&db, contents).unwrap();
    let output = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args([
            "--statistics",
            flag,
            &format!("--database={}", db.display()),
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Matching Filenames: 1\n"), "{stdout}");
    assert!(!stdout.contains("All Filenames"), "{stdout}");
}

#[test]
fn test_locate_statistics_with_pattern_reports_matches() {
    let output = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["abbbc", "--statistics", DB_FLAG])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Matching Filenames: "), "{stdout}");
    assert!(!stdout.contains("All Filenames"), "{stdout}");
}

#[test]
fn test_locate_statistics_without_pattern_prints_no_entries() {
    let output = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["--statistics", "--print", DB_FLAG])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("abbbc"), "{stdout}");
}

#[test]
fn test_locate_statistics_without_pattern_counts_glob_metachars() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    std::fs::write(&db, b"\0LOCATE02\0\0/a*b\0\0/foo\0").unwrap();
    let output = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["--statistics", &format!("--database={}", db.display())])
        .output()
        .unwrap();
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("All Filenames: 2\n"), "{stdout}");
}

#[rstest]
#[case("emacs")]
#[case("grep")]
#[case("posix-basic")]
#[case("posix-extended")]
fn test_locate_regex(#[case] input: &str) {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args([
            r"\<abb[[:alpha:]]c$",
            "--regex",
            format!("--regextype={input}").as_str(),
            DB_FLAG,
        ])
        .assert()
        .success();
}

#[test]
fn test_locate_regex_dollar_in_the_middle() {
    // With the default type it is an ordinary character there, and no name has one.
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args([".*$.*", "--regex", DB_FLAG])
        .assert()
        .failure()
        .stdout("");
}

#[rstest]
#[case("--all")]
#[case("-A")]
#[case("-a")]
fn test_locate_all(#[case] flag: &str) {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args([DB_FLAG, flag, "abb", "bbc"])
        .assert()
        .success();
}

#[rstest]
#[case("--all")]
#[case("-A")]
#[case("-a")]
fn test_locate_all_requires_every_pattern(#[case] flag: &str) {
    // only "abb" matches an entry; with --all/-A/-a every pattern has to match
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args([DB_FLAG, flag, "zzzz_nomatch", "abb"])
        .assert()
        .failure();
}

#[test]
fn test_locate_any_pattern_without_all() {
    // same patterns as above, but without --all a single matching pattern is enough
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args([DB_FLAG, "zzzz_nomatch", "abb"])
        .assert()
        .success();
}

#[test]
fn test_locate_all_regex() {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["abb", "b*c", "--all", "--regex", DB_FLAG])
        .assert()
        .success();
}

#[test]
fn test_locate_ignore_case_plain() {
    let assert = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["-i", "-c", "abbbc", DB_FLAG])
        .assert()
        .success();
    assert_eq!(String::from_utf8_lossy(&assert.get_output().stdout), "3\n");
}

#[test]
fn test_locate_ignore_case_plain_all() {
    let assert = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["--ignore-case", "--all", "-c", "ABB", "bbc", DB_FLAG])
        .assert()
        .success();
    assert_eq!(String::from_utf8_lossy(&assert.get_output().stdout), "3\n");
}

#[test]
fn test_locate_invalid_db() {
    let assert = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["test_data", INVALID_DB_FLAG])
        .assert()
        .failure();
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout);
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    // the second record has a shared prefix count of -2, so only the first entry is valid
    assert_eq!(stdout, "./test_data\n");
    assert!(stderr.contains("corrupt or invalid"), "{stderr}");
}

// a LOCATE02 shared prefix count must stay within the previous entry (#967)
#[rstest]
#[case::negative(b"\0LOCATE02\0\x00/srv\0\xfe/q\0", "/srv\n")]
#[case::past_end(b"\0LOCATE02\0\x00/srv\0\x03Q\0\x03R\0", "/srv\n/srQ\n")]
#[case::past_end_first_entry(b"\0LOCATE02\0\x01/srv\0", "")]
fn test_locate_rejects_out_of_range_prefix(#[case] db: &[u8], #[case] valid_entries: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bad.db");
    std::fs::write(&path, db).unwrap();
    let assert = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["/", &format!("--database={}", path.display())])
        .assert()
        .failure();
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout);
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert_eq!(stdout, valid_entries);
    assert!(stderr.contains("corrupt or invalid"), "{stderr}");
}

#[test]
fn test_locate_outdated_db() {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["test_data", OLD_DB_FLAG])
        .assert()
        .success();
}

#[test]
fn test_locate_large_max_database_age() {
    for age in ["1000000000000", "18446744073709551615"] {
        Command::cargo_bin("locate")
            .expect("couldn't find locate binary")
            .arg("test_data")
            .arg(format!("--max-database-age={age}"))
            .arg(OLD_DB_FLAG)
            .assert()
            .success();
    }
}

#[test]
fn test_locate_warning_database_too_old() {
    let assert = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["test_data", "--max-database-age=0", DB_FLAG])
        .assert()
        .success();

    let stderr = String::from_utf8(assert.get_output().stderr.clone()).unwrap();
    assert!(
        stderr.contains("warning: database ‘test_data/db/test_data_db’ is more than 0 days old")
    );
}

#[test]
fn test_locate_print_help() {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .arg("--help")
        .assert()
        .success();
}

#[test]
fn test_locate_version() {
    let assert = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .arg("--version")
        .assert()
        .success();

    let stdout = String::from_utf8_lossy(&assert.get_output().stdout);
    assert!(
        stdout.starts_with("locate "),
        "expected stdout to start with 'locate ', got: {stdout:?}"
    );
}

#[test]
fn test_updatedb_version() {
    // Regression test: `updatedb --version` used to print
    // "Error: updatedb X.Y.Z" to stderr and exit non-zero. It must print
    // "updatedb X.Y.Z" to stdout and succeed, like the other utilities.
    let assert = Command::cargo_bin("updatedb")
        .expect("couldn't find updatedb binary")
        .arg("--version")
        .assert()
        .success();

    let output = assert.get_output();
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    assert!(
        stdout.starts_with("updatedb "),
        "expected stdout to start with 'updatedb ', got: {stdout:?}"
    );
    assert!(
        !stdout.contains("Error") && !stderr.contains("Error"),
        "version output must not contain 'Error': stdout={stdout:?}, stderr={stderr:?}"
    );
    assert!(
        stderr.is_empty(),
        "--version should write nothing to stderr, got: {stderr:?}"
    );
}

#[test]
fn test_locate_invalid_flag() {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .arg("--unknown")
        .assert()
        .failure();
}

// an un-compilable regex should be reported as an error rather than silently matching nothing
#[test]
fn test_locate_invalid_regex() {
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["[", "--regex", DB_FLAG])
        .assert()
        .failure();
}

#[test]
fn test_updatedb() {
    let tmp = tempfile::tempdir().unwrap();
    Command::cargo_bin("updatedb")
        .expect("couldn't find updatedb binary")
        .args([
            "--localpaths=./test_data".to_string(),
            format!("--output={}", tmp.path().join("db").display()),
        ])
        .assert()
        .success();
}

#[test]
fn test_updatedb_accepts_root_in_prunepaths() {
    let tmp = tempfile::tempdir().unwrap();
    Command::cargo_bin("updatedb")
        .unwrap()
        .args(["--localpaths=test_data", "--prunepaths=/"])
        .arg(format!("--output={}", tmp.path().join("db").display()))
        .assert()
        .success();
}

#[test]
fn test_updatedb_rejects_trailing_slash_in_prunepaths() {
    let tmp = tempfile::tempdir().unwrap();
    let db = tmp.path().join("db");
    let result = Command::cargo_bin("updatedb")
        .unwrap()
        .args(["--localpaths=test_data", "--prunepaths=/tmp /var/tmp/"])
        .arg(format!("--output={}", db.display()))
        .assert()
        .code(1);
    let stderr = String::from_utf8_lossy(&result.get_output().stderr);
    assert!(stderr.contains("/var/tmp/: pruned paths should not contain trailing slashes"));
    assert!(!db.exists());
}

#[test]
fn test_updatedb_invalid_flag() {
    Command::cargo_bin("updatedb")
        .expect("couldn't find updatedb binary")
        .args(["--unknown"])
        .assert()
        .failure();
}

// empty prunefs/prunepaths must not produce an invalid find expression (e.g. an empty `( )` group)
#[test]
fn test_updatedb_empty_prune() {
    let tmp = tempfile::tempdir().unwrap();
    Command::cargo_bin("updatedb")
        .expect("couldn't find updatedb binary")
        .args([
            "--localpaths=./test_data".to_string(),
            format!("--output={}", tmp.path().join("db").display()),
            "--prunefs=".to_string(),
            "--prunepaths=".to_string(),
        ])
        .assert()
        .success();
}

// when the output database can't be created, updatedb must report a clear error naming the path
// and must not leak the raw "(os error N)" suffix
#[test]
fn test_updatedb_output_create_error() {
    let tmp = tempfile::tempdir().unwrap();
    // a path under a non-existent directory can't be created
    let bad_output = tmp.path().join("does-not-exist").join("db");
    let assert = Command::cargo_bin("updatedb")
        .expect("couldn't find updatedb binary")
        .args([
            "--localpaths=./test_data".to_string(),
            format!("--output={}", bad_output.display()),
        ])
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(
        stderr.contains("cannot create") && stderr.contains(&bad_output.display().to_string()),
        "stderr did not name the un-creatable output path: {stderr:?}"
    );
    assert!(
        !stderr.contains("os error"),
        "stderr leaked the raw OS error: {stderr:?}"
    );
}

// build a database from a temp tree with updatedb, then query it back with locate. This is the
// only test that exercises the full pipeline (writer + reader) and is platform-independent.
#[test]
fn test_updatedb_locate_roundtrip() {
    // create the tree under the target dir so the path has no spaces (updatedb splits
    // --localpaths on whitespace, mirroring GNU's space-separated convention)
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let marker = "locate_roundtrip_marker";
    std::fs::write(dir.path().join(marker), b"").unwrap();
    let db = dir.path().join("db");

    Command::cargo_bin("updatedb")
        .expect("couldn't find updatedb binary")
        .args([
            format!("--localpaths={}", dir.path().display()),
            format!("--output={}", db.display()),
        ])
        .assert()
        .success();

    let assert = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args([marker.to_string(), format!("--database={}", db.display())])
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout);
    assert!(
        stdout.contains(marker),
        "locate output did not contain the indexed file: {stdout:?}"
    );
}

#[test]
fn test_locate_one_byte_db() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db_1byte");
    std::fs::write(&db, b"X").unwrap();
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .arg(format!("--database={}", db.display()))
        .arg("foo")
        .assert()
        .code(1);
}

#[cfg(unix)]
#[test]
fn test_locate_non_utf8_argument() {
    // A non-UTF-8 argument must produce a clean error, not a panic in
    // std::env::args.
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let assert = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .arg(OsString::from_vec(vec![0xff]))
        .assert()
        .code(1);
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(
        stderr.contains("non-UTF-8"),
        "expected an error naming the invalid argument, got: {stderr:?}"
    );
}

#[cfg(unix)]
#[test]
fn test_updatedb_non_utf8_argument() {
    // A non-UTF-8 argument must produce a clean error, not a panic in
    // std::env::args.
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    let assert = Command::cargo_bin("updatedb")
        .expect("couldn't find updatedb binary")
        .arg(OsString::from_vec(vec![0xff]))
        .assert()
        .code(1);
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(
        stderr.contains("non-UTF-8"),
        "expected an error naming the invalid argument, got: {stderr:?}"
    );
}

#[test]
fn test_updatedb_dbformat_locate02() {
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out.db");
    Command::cargo_bin("updatedb")
        .expect("couldn't find updatedb binary")
        .arg("--dbformat=LOCATE02")
        .arg(format!("--localpaths={}", dir.path().display()))
        .arg(format!("--output={}", out.display()))
        .assert()
        .success();
    assert!(out.is_file(), "expected database file at {}", out.display());
}

#[test]
fn test_updatedb_dbformat_invalid() {
    let assert = Command::cargo_bin("updatedb")
        .expect("couldn't find updatedb binary")
        .arg("--dbformat=foo")
        .assert()
        .failure();
    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert_eq!(
        stderr,
        "Error: error: invalid value 'foo' for '--dbformat=<dbformat>'\n  [possible values: LOCATE02]\n\nFor more information, try '--help'.\n\n"
    );
}

#[test]
fn test_default_database_paths() {
    assert_eq!(
        findutils::locate::DEFAULT_DB_PATH,
        findutils::updatedb::DEFAULT_DB_PATH
    );
    #[cfg(not(windows))]
    assert_eq!(
        findutils::locate::DEFAULT_DB_PATH,
        "/usr/local/var/locatedb"
    );
    #[cfg(windows)]
    assert_eq!(
        findutils::locate::DEFAULT_DB_PATH,
        r"C:\ProgramData\locatedb"
    );
}

#[test]
fn test_locate_split_database_paths() {
    let joined_paths =
        std::env::join_paths(["test_data/db/test_data_db", "test_data/db/invalid_db"]).unwrap();
    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args([
            "abbbc",
            &format!("--database={}", joined_paths.to_string_lossy()),
        ])
        .assert()
        .failure();
}

// a stored path containing glob metacharacters is matched as plain text (#964)
#[test]
fn test_locate_entry_with_glob_metachars() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let archive = dir.path().join("[archive]");
    std::fs::create_dir(&archive).unwrap();
    std::fs::write(archive.join("payroll.xls"), b"").unwrap();
    std::fs::write(dir.path().join("plain.sh"), b"").unwrap();
    std::fs::write(dir.path().join("plain[1].sh"), b"").unwrap();
    #[cfg(unix)]
    std::fs::write(dir.path().join(r"odd*?\name"), b"").unwrap();
    let db = dir.path().join("db");

    Command::cargo_bin("updatedb")
        .expect("couldn't find updatedb binary")
        .args([
            format!("--localpaths={}", dir.path().display()),
            format!("--output={}", db.display()),
        ])
        .assert()
        .success();
    let db_flag = format!("--database={}", db.display());

    let locate = |args: &[&str]| {
        let assert = Command::cargo_bin("locate")
            .expect("couldn't find locate binary")
            .args(args)
            .arg(&db_flag)
            .assert()
            .success();
        String::from_utf8_lossy(&assert.get_output().stdout).into_owned()
    };

    let stdout = locate(&["payroll"]);
    assert!(stdout.contains("[archive]"), "{stdout:?}");
    let stdout = locate(&["plain"]);
    assert!(stdout.contains("plain[1].sh"), "{stdout:?}");
    assert!(stdout.contains("plain.sh"), "{stdout:?}");
    let stdout = locate(&["--basename", "--all", "plain", "1"]);
    assert!(stdout.contains("plain[1].sh"), "{stdout:?}");
    // the count must agree with the listing: the directory and the file inside it
    assert_eq!(locate(&["-c", "archive"]).trim(), "2");
    assert_eq!(locate(&["-c", "plain"]).trim(), "2");
    #[cfg(unix)]
    {
        let stdout = locate(&["name"]);
        assert!(stdout.contains(r"odd*?\name"), "{stdout:?}");
    }
}

#[test]
fn test_locate_limit_spans_databases() {
    // --limit caps the whole output, not each database (GNU)
    let joined_paths =
        std::env::join_paths(["test_data/db/test_data_db", "test_data/db/test_data_db"]).unwrap();
    let db_flag = format!("--database={}", joined_paths.to_string_lossy());

    let assert = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["test_data", "--count", "--limit=3", &db_flag])
        .assert()
        .success();
    assert_eq!(String::from_utf8_lossy(&assert.get_output().stdout), "3\n");

    let assert = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["test_data", "--null", "--limit=3", &db_flag])
        .assert()
        .success();
    // --null: one of the test entries has a newline in its name
    assert_eq!(
        String::from_utf8_lossy(&assert.get_output().stdout)
            .split_terminator('\0')
            .count(),
        3
    );
}

#[test]
fn test_locate_limit_statistics_reports_every_database() {
    // --statistics still describes each database once --limit is used up
    let joined_paths =
        std::env::join_paths(["test_data/db/test_data_db", "test_data/db/test_data_db"]).unwrap();
    let db_flag = format!("--database={}", joined_paths.to_string_lossy());

    let assert = Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args(["test_data", "--statistics", "--limit=1", &db_flag])
        .assert()
        .success();
    let stdout = String::from_utf8_lossy(&assert.get_output().stdout);
    assert_eq!(
        stdout
            .matches("Database test_data/db/test_data_db is in the")
            .count(),
        2
    );
    // the running match count never goes past the limit
    let matching: Vec<&str> = stdout
        .lines()
        .filter(|l| l.starts_with("Matching Filenames:"))
        .collect();
    assert_eq!(matching, ["Matching Filenames: 1", "Matching Filenames: 1"]);
}

// a write that fails part way through must leave the previous database alone
#[cfg(unix)]
#[test]
fn test_updatedb_failed_write_keeps_old_database() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    for i in 0..100 {
        std::fs::write(
            dir.path().join(format!("{i:03}_file_with_a_long_name")),
            b"",
        )
        .unwrap();
    }
    let db_dir = tempfile::tempdir().unwrap();
    let db = db_dir.path().join("db");
    std::fs::write(&db, b"old database").unwrap();

    // limit the size of files the child may write, so that the write fails
    let assert = Command::new("sh")
        .args(["-c", r#"trap "" XFSZ; ulimit -f 1; exec "$0" "$@""#])
        .arg(assert_cmd::cargo::cargo_bin("updatedb"))
        .arg(format!("--localpaths={}", dir.path().display()))
        .arg(format!("--output={}", db.display()))
        // the limit would also stop coverage builds from writing their profile
        .env("LLVM_PROFILE_FILE", "/dev/null")
        .assert()
        .failure();

    let stderr = String::from_utf8_lossy(&assert.get_output().stderr);
    assert!(stderr.contains("error writing"), "{stderr}");
    assert_eq!(std::fs::read(&db).unwrap(), b"old database");
    assert_eq!(std::fs::read_dir(db_dir.path()).unwrap().count(), 1);
}

// a killed run leaves its temporary file, and the next one can have the same process ID
#[cfg(unix)]
#[test]
fn test_updatedb_removes_leftover_temporary_files() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let db_dir = tempfile::tempdir().unwrap();
    let db = db_dir.path().join("db");

    // a run which is still writing holds a lock on its file
    let in_use = std::fs::File::create(db_dir.path().join("db.1.0.tmp")).unwrap();
    in_use.lock().unwrap();
    std::fs::write(db_dir.path().join("db.2.0.tmp"), b"left over").unwrap();
    std::fs::write(db_dir.path().join("db.old.tmp"), b"not ours").unwrap();

    // exec keeps the process ID of the shell
    Command::new("sh")
        .args(["-c", r#"echo old > "$DB.$$.0.tmp"; exec "$0" "$@""#])
        .arg(assert_cmd::cargo::cargo_bin("updatedb"))
        .arg(format!("--localpaths={}", dir.path().display()))
        .arg(format!("--output={}", db.display()))
        .env("DB", &db)
        .assert()
        .success();

    assert!(std::fs::read(&db).unwrap().starts_with(b"\0LOCATE02\0"));
    let mut names: Vec<_> = std::fs::read_dir(db_dir.path())
        .unwrap()
        .map(|entry| entry.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["db", "db.1.0.tmp", "db.old.tmp"]);
}

#[cfg(unix)]
#[test]
fn test_updatedb_keeps_permissions_and_symlink() {
    use std::os::unix::fs::{symlink, PermissionsExt};

    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    let link = dir.path().join("link");
    std::fs::write(&db, b"old database").unwrap();
    std::fs::set_permissions(&db, std::fs::Permissions::from_mode(0o640)).unwrap();
    symlink(&db, &link).unwrap();

    update_database(&link);

    assert!(link.is_symlink());
    assert!(std::fs::read(&db).unwrap().starts_with(b"\0LOCATE02\0"));
    assert_eq!(
        std::fs::metadata(&db).unwrap().permissions().mode() & 0o7777,
        0o640
    );
}

#[cfg(unix)]
fn update_database(db: &std::path::Path) {
    Command::cargo_bin("updatedb")
        .expect("couldn't find updatedb binary")
        .args([
            "--localpaths=./test_data".to_string(),
            format!("--output={}", db.display()),
        ])
        .assert()
        .success();
}

// a database such as root:locate 0640 must stay readable by its group
#[cfg(target_os = "linux")]
#[test]
fn test_updatedb_keeps_owner_and_group() {
    use nix::unistd::{getegid, geteuid, getgroups};
    use std::os::unix::fs::{chown, MetadataExt};

    // root can give the file away, others can only pick another of their groups
    let (uid, gid) = if geteuid().is_root() {
        (1, 1)
    } else {
        let groups = getgroups().unwrap();
        let Some(gid) = groups.into_iter().find(|&gid| gid != getegid()) else {
            return;
        };
        (geteuid().as_raw(), gid.as_raw())
    };
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    std::fs::write(&db, b"old database").unwrap();
    chown(&db, Some(uid), Some(gid)).unwrap();
    let inode = std::fs::metadata(&db).unwrap().ino();

    update_database(&db);

    let new = std::fs::metadata(&db).unwrap();
    assert_ne!(new.ino(), inode);
    assert_eq!((new.uid(), new.gid()), (uid, gid));
}

#[cfg(unix)]
#[test]
fn test_updatedb_writes_in_place_in_read_only_directory() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    // root may create files in a read-only directory
    if nix::unistd::geteuid().is_root() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db");
    std::fs::write(&db, b"old database").unwrap();
    let inode = std::fs::metadata(&db).unwrap().ino();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();

    update_database(&db);

    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(std::fs::read(&db).unwrap().starts_with(b"\0LOCATE02\0"));
    assert_eq!(std::fs::metadata(&db).unwrap().ino(), inode);
}

// a path that find prints twice in a row must not hide the entries that follow it
#[test]
fn test_updatedb_repeated_path() {
    let dir = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let twice = dir.path().join("listed-twice");
    let after = dir.path().join("zz-after");
    std::fs::write(&twice, b"").unwrap();
    std::fs::write(&after, b"").unwrap();
    let db = dir.path().join("db");

    Command::cargo_bin("updatedb")
        .expect("couldn't find updatedb binary")
        .args([
            format!("--localpaths={0} {0} {1}", twice.display(), after.display()),
            format!("--output={}", db.display()),
        ])
        .assert()
        .success();

    Command::cargo_bin("locate")
        .expect("couldn't find locate binary")
        .args([
            "zz-after".to_string(),
            format!("--database={}", db.display()),
        ])
        .assert()
        .success()
        .stdout(format!("{}\n", after.display()));
}
