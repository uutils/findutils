// Copyright 2021 Chad Williamson <chad@dahc.us>
//
// Use of this source code is governed by an MIT-style license that can be
// found in the LICENSE file or at https://opensource.org/licenses/MIT.

// Integration tests for the find command using the uutests framework.

use regex::Regex;
use std::fs::{self, File};
use std::io::ErrorKind;
use std::io::{Read, Write};
use std::path::Path;
use std::time;
use tempfile::Builder;
use uutests::util::TestScenario;

#[cfg(unix)]
use std::os::unix::fs::symlink;

#[cfg(windows)]
use std::os::windows::fs::{symlink_dir, symlink_file};

use common::test_helpers::fix_up_slashes;

mod common;

/// How `find` names itself in errors.
const PROGRAM: &str = "find";

/// How uucore heads an expression report: argv[0]'s base name, which keeps the
/// `.exe` on Windows.
const REPORT_PROGRAM: &str = if cfg!(windows) { "find.exe" } else { "find" };

/// Returns a UCommand for `find` with the working directory set to the
/// repository root, so that tests using relative `test_data/` paths work.
fn ucmd() -> uutests::util::UCommand {
    let ts = TestScenario::new("find");
    let mut cmd = ts.cmd(env!("CARGO_BIN_EXE_find"));
    cmd.current_dir(env!("CARGO_MANIFEST_DIR"));
    cmd
}

// Variants of fix_up_slashes that properly escape the forward slashes for
// use in a regex.
#[cfg(windows)]
fn fix_up_regex_slashes(re: &str) -> String {
    re.replace('/', "\\\\")
}

#[cfg(not(windows))]
fn fix_up_regex_slashes(re: &str) -> String {
    re.to_owned()
}

#[test]
fn no_args() {
    ucmd().succeeds().no_stderr().stdout_contains("test_data");
}

#[test]
fn find_version() {
    // Regression test: `find --version` used to print "find (Rust) X.Y.Z",
    // deviating from the format used by the other utilities. It must print
    // "find X.Y.Z" to stdout and exit successfully.
    let output = ucmd().arg("--version").succeeds();
    let result = output.no_stderr();

    assert!(
        result.stdout_str().starts_with("find "),
        "expected stdout to start with 'find ', got: {:?}",
        result.stdout_str()
    );
    assert!(
        !result.stdout_str().contains("(Rust)"),
        "version output should not contain '(Rust)': {:?}",
        result.stdout_str()
    );

    let second_word = result.stdout_str().split_whitespace().nth(1).unwrap_or("");
    assert!(
        second_word
            .chars()
            .next()
            .is_some_and(|c| c.is_ascii_digit()),
        "expected the second word to be the version number, got: {:?}",
        result.stdout_str()
    );
}

#[test]
fn two_matchers_both_match() {
    ucmd()
        .args(&["-type", "d", "-name", "test_data"])
        .succeeds()
        .no_stderr()
        .stdout_contains("test_data");
}

#[test]
fn two_matchers_one_matches() {
    ucmd()
        .args(&["-type", "f", "-name", "test_data"])
        .succeeds()
        .no_output();
}

#[test]
fn warns_when_global_option_follows_test() {
    ucmd()
        .args(&["-warn", "-type", "d", "-maxdepth", "0"])
        .succeeds()
        .stdout_is(".\n")
        .stderr_is(
            "find: warning: you have specified the global option -maxdepth after the argument \
             -type, but global options are not positional, i.e., -maxdepth affects tests \
             specified before it as well as those specified after it.  Please specify global \
             options before other arguments.\n",
        );

    ucmd()
        .args(&["-warn", "-type", "d", "-nowarn", "-maxdepth", "0"])
        .succeeds()
        .stdout_only(".\n")
        .no_stderr();
}

#[test]
fn does_not_warn_for_help_or_version_after_test() {
    for option in ["-help", "--help", "-version", "--version"] {
        ucmd()
            .args(&["-warn", "-type", "d", option])
            .succeeds()
            .no_stderr();
    }
}

#[test]
fn multiple_matcher_success() {
    ucmd()
        .args(&["-type", "f,d,l", "-name", "abbbc"])
        .succeeds()
        .no_stderr()
        .stdout_contains("abbbc");

    ucmd()
        .args(&["-xtype", "f,d,l", "-name", "abbbc"])
        .succeeds()
        .no_stderr()
        .stdout_contains("abbbc");
}

#[test]
fn invalid_newerxy_predicate_is_rejected() {
    // GNU find rejects over-long / invalid -newerXY tokens instead of matching a
    // valid prefix (issue #782: -neweraBcmty was accepted as -neweraB).
    ucmd()
        .args(&["-neweraBcmty", "."])
        .fails()
        .stderr_contains("unknown predicate `-neweraBcmty'")
        .no_stdout();

    ucmd()
        .args(&["-newermmEXTRA", "."])
        .fails()
        .stderr_contains("unknown predicate `-newermmEXTRA'")
        .no_stdout();
}

#[cfg(unix)]
#[test]
fn non_utf8_argument_is_rejected_gracefully() {
    // A non-UTF-8 argument must produce a clean error, not a panic (#816).
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    ucmd()
        .arg(OsString::from_vec(vec![b'-', b'p', 0xff]))
        .fails()
        .stderr_contains("non-UTF-8")
        .no_stdout();
}

#[test]
fn size_rejects_non_numeric_prefix() {
    // A non-numeric prefix or an invalid double sign is rejected, matching GNU.
    for bad in ["x5c", "abc5c", "+-5c", "--5c", "+++5c"] {
        ucmd()
            .args(&["./test_data", "-size", bad])
            .fails()
            .stderr_contains("argument to -size")
            .no_stdout();
    }
    for good in ["5c", "+5c", "-5c", "++5c", "-+5c"] {
        ucmd().args(&["./test_data", "-size", good]).succeeds();
    }
}

#[test]
#[cfg(unix)]
fn non_numeric_argument_is_reported() {
    for option in ["-inum", "-links", "-uid", "-gid"] {
        for bad in ["12z", "", "+", "+-1", "--1", "+++1"] {
            ucmd()
                .args(&["./test_data/simple", option, bad])
                .fails_with_code(1)
                .no_stdout()
                .stderr_is(format!("find: non-numeric argument to {option}: '{bad}'\n"));
        }
        for good in ["1", "+1", "-1", "++1", "-+1"] {
            ucmd()
                .args(&["./test_data/simple", option, good])
                .succeeds()
                .no_stderr();
        }
    }
    // The time options do accept a second '-'.
    ucmd()
        .args(&["./test_data/simple", "-mtime", "+-3"])
        .succeeds()
        .no_stderr();
}

#[test]
fn nan_time_argument_is_reported() {
    // GNU find has its own message for a NaN, and does not repeat the sign.
    for option in [
        "-amin", "-cmin", "-mmin", "-atime", "-ctime", "-mtime", "-used",
    ] {
        for (arg, shown) in [("nan", "nan"), ("-NaN", "NaN"), ("--nan", "nan")] {
            ucmd()
                .args(&["./test_data/simple", option, arg])
                .fails_with_code(1)
                .no_stdout()
                .stderr_contains(format!("invalid not-a-number argument: `{shown}'"));
        }
    }
}

#[test]
fn depth_rejects_signed_value() {
    // A signed depth like "+1" is rejected, matching GNU find.
    for opt in ["-maxdepth", "-mindepth"] {
        ucmd()
            .args(&["./test_data", opt, "+1"])
            .fails()
            .stderr_contains("positive decimal integer argument");
        ucmd().args(&["./test_data", opt, "1"]).succeeds();
    }
}

#[test]
fn mindepth_exceeds_maxdepth_outputs_nothing() {
    // When -mindepth is greater than -maxdepth no entry can match, so for
    // accessible starting points find prints nothing and exits successfully,
    // matching GNU find.
    ucmd()
        .args(&["./test_data/simple", "-mindepth", "2", "-maxdepth", "1"])
        .succeeds()
        .no_stdout();
}

#[test]
fn mindepth_exceeds_maxdepth_reports_missing_starting_point() {
    for args in [
        &["test_data/no_such_file", "-mindepth", "2", "-maxdepth", "1"][..],
        &["test_data/no_such_file", "-mindepth", "1", "-maxdepth", "0"],
        &[
            "test_data/simple",
            "test_data/no_such_file",
            "-mindepth",
            "2",
            "-maxdepth",
            "1",
        ],
    ] {
        let result = ucmd().args(args).fails_with_code(1);
        result
            .no_stdout()
            .stderr_contains(format!("{PROGRAM}: 'test_data/no_such_file': "));
        #[cfg(unix)]
        result.stderr_is(format!(
            "{PROGRAM}: 'test_data/no_such_file': No such file or directory\n"
        ));
    }
}

#[cfg(unix)]
struct UnreadableDirGuard {
    temp_dir: tempfile::TempDir,
    path: std::path::PathBuf,
}

#[cfg(unix)]
impl Drop for UnreadableDirGuard {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;

        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o755));
    }
}

/// Runs `f` with a temporary root containing `relative` chmod'd to `0o000`,
/// restoring permissions before cleanup. Skips `f` when the current user
/// (e.g. root) can still read mode-000 directories.
#[cfg(unix)]
fn with_unreadable_dir(prefix: &str, relative: &str, f: impl FnOnce(&Path)) {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = Builder::new().prefix(prefix).tempdir().unwrap();
    let path = temp_dir.path().join(relative);
    fs::create_dir_all(&path).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let guard = UnreadableDirGuard { temp_dir, path };
    if fs::read_dir(&guard.path).is_err() {
        f(guard.temp_dir.path());
    }
}

#[test]
#[cfg(unix)]
fn mindepth_exceeds_maxdepth_reports_unreadable_directory() {
    with_unreadable_dir("find_mindepth_", "parent/unreadable", |root| {
        let expected_err = format!("{PROGRAM}: 'parent/unreadable': Permission denied\n");

        // -maxdepth 0 does not descend into the starting point, so no read
        // error is reported.
        ucmd()
            .current_dir(root)
            .args(&["parent/unreadable", "-mindepth", "1", "-maxdepth", "0"])
            .succeeds()
            .no_stdout()
            .no_stderr();

        // -maxdepth 1 descends into the starting point and must report EACCES
        // even though -mindepth 2 prevents any entry from matching.
        ucmd()
            .current_dir(root)
            .args(&["parent/unreadable", "-mindepth", "2", "-maxdepth", "1"])
            .fails_with_code(1)
            .no_stdout()
            .stderr_is(&expected_err);

        // At -maxdepth 1, parent/unreadable is at depth 1 and is not descended
        // into, so no error is reported.
        ucmd()
            .current_dir(root)
            .args(&["parent", "-mindepth", "2", "-maxdepth", "1"])
            .succeeds()
            .no_stdout()
            .no_stderr();

        // At -maxdepth 2, parent/unreadable must be opened to reach depth 2.
        ucmd()
            .current_dir(root)
            .args(&["parent", "-mindepth", "3", "-maxdepth", "2"])
            .fails_with_code(1)
            .no_stdout()
            .stderr_is(&expected_err);
    });
}

#[test]
fn mindepth_skips_broken_symlink_when_following() {
    let temp_dir = Builder::new()
        .prefix("find_mindepth_link_")
        .tempdir()
        .unwrap();
    let root = temp_dir.path();
    create_symlink_following_fixture(root);

    for args in [
        &["-L", "broken-link", "-mindepth", "1"][..],
        &["-H", "broken-link", "-mindepth", "1"],
        &["-L", ".", "-mindepth", "2"],
        &["-L", "broken-link", "-mindepth", "2", "-maxdepth", "1"],
    ] {
        ucmd()
            .current_dir(root)
            .args(args)
            .succeeds()
            .no_stdout()
            .no_stderr();
    }
}

#[test]
#[cfg(unix)]
fn symlink_cycle_is_named_when_following() {
    let temp_dir = Builder::new().prefix("find_cycle_").tempdir().unwrap();
    let root = temp_dir.path();
    fs::create_dir(root.join("dir")).unwrap();
    std::os::unix::fs::symlink("..", root.join("dir/up")).unwrap();
    File::create(root.join("file")).unwrap();

    // The walk goes on after the cycle
    ucmd()
        .current_dir(root)
        .args(&["-L", ".", "-sorted"])
        .fails_with_code(1)
        .stdout_is(".\n./dir\n./file\n")
        .stderr_is(
            "find: File system loop detected; \
             the following directory is part of the cycle: './dir/up'\n",
        );
}

#[test]
fn expression_diagnostics_stay_out_of_the_way_of_scripts() {
    // A test harness captures stderr, so it is never a terminal and the error
    // must stay the single GNU-compatible line -- which is what the GNU and
    // bfs compatibility suites assert on. `never` holds even at a terminal;
    // any value other than `always` reads as unset rather than as "on".
    for value in [None, Some(""), Some("never"), Some("NEVER"), Some("1")] {
        let mut command = ucmd();
        command.args(&["-true", "-o", "-nmae", "x"]);
        if let Some(value) = value {
            command.env("UUTILS_DIAG", value);
        }
        let output = command.fails().no_stdout().stderr_str().to_owned();
        assert_eq!(
            output.trim_end(),
            format!("{PROGRAM}: unknown predicate `-nmae'")
        );
    }
}

#[test]
fn expression_diagnostics_underline_the_bad_argument() {
    // Asking for a report has to produce one, including at a redirected
    // stderr like this test's.
    for value in ["always", "ALWAYS"] {
        let output = ucmd()
            .args(&["-true", "-o", "-nmae", "x"])
            .env("UUTILS_DIAG", value)
            .fails()
            .no_stdout()
            .stderr_str()
            .to_owned();

        // The plain message still leads, so nothing that matched before stops
        // matching.
        assert!(output.starts_with(&format!("{REPORT_PROGRAM}: unknown predicate `-nmae'\n")));
        assert!(output.contains("-true -o -nmae x"));
        assert!(output.contains("not a known predicate"));
        assert!(output.contains("did you mean `-name'?"));
        // Piped output must not be coloured.
        assert!(!output.contains('\u{1b}'));
    }
}

#[test]
fn expression_diagnostics_do_not_guess_at_two_letter_arguments() {
    // `-H` is a real option, valid only before the paths; put it after them and
    // it reaches the expression parser. Every two-character predicate is one
    // edit away from it, so any suggestion here would be arbitrary.
    let output = ucmd()
        .args(&[".", "-H"])
        .env("UUTILS_DIAG", "always")
        .fails()
        .no_stdout()
        .stderr_str()
        .to_owned();

    assert!(output.starts_with(&format!("{REPORT_PROGRAM}: unknown predicate `-H'\n")));
    assert!(!output.contains("did you mean"));
}

#[test]
fn exec_plus_placeholder_errors() {
    ucmd()
        .args(&["-exec", "echo", "{}", "{}", "+"])
        .fails()
        .no_stdout()
        .stderr_is("find: Only one instance of {} is supported with -exec ... +\n");

    ucmd()
        .args(&["-exec", "echo", "a{}b", "{}", "+"])
        .fails()
        .no_stdout()
        .stderr_is("find: Only one instance of {} is supported with -exec ... +\n");

    ucmd()
        .args(&["-execdir", "echo", "{}", "{}", "+"])
        .fails()
        .no_stdout()
        .stderr_is("find: Only one instance of {} is supported with -execdir ... +\n");
}

#[test]
fn exec_plus_after_embedded_placeholder_is_an_argument() {
    // Like GNU find 4.11, a '+' only ends the command right after '{}'.
    ucmd()
        .args(&[
            "test_data/simple",
            "-maxdepth",
            "0",
            "-exec",
            "echo",
            "x{}",
            "+",
            ";",
        ])
        .succeeds()
        .stdout_is("xtest_data/simple +\n")
        .no_stderr();

    ucmd()
        .args(&["-exec", "echo", "x{}", "+"])
        .fails()
        .no_stdout()
        .stderr_is("find: missing argument to `-exec'\n");
}

#[test]
fn multiple_matcher_failure() {
    ucmd()
        .args(&["-type", "fd", "-name", "abbb"])
        .fails()
        .stderr_contains("Must separate multiple arguments")
        .no_stdout();

    ucmd()
        .args(&["-type", "f,", "-name", "abbb"])
        .fails()
        .stderr_contains("list is ending on: ','")
        // GNU prints a single "find: " prefix; the message must not double it.
        .stderr_does_not_contain("find: find:")
        .no_stdout();

    ucmd()
        .args(&["-type", "f,f", "-name", "abbb"])
        .fails()
        .stderr_contains("Duplicate file type")
        .no_stdout();

    ucmd()
        .args(&["-type", "", "-name", "abbb"])
        .fails()
        .stderr_contains("should contain at least one letter")
        .no_stdout();

    ucmd()
        .args(&["-type", "x,y", "-name", "abbb"])
        .fails()
        .stderr_contains("Unknown argument to -type: x")
        .no_stdout();

    // x-type tests below
    ucmd()
        .args(&["-xtype", "fd", "-name", "abbb"])
        .fails()
        .stderr_contains("Must separate multiple arguments")
        .no_stdout();

    ucmd()
        .args(&["-xtype", "f,", "-name", "abbb"])
        .fails()
        .stderr_contains("list is ending on: ','")
        .stderr_does_not_contain("find: find:")
        .no_stdout();

    ucmd()
        .args(&["-xtype", "f,f", "-name", "abbb"])
        .fails()
        .stderr_contains("Duplicate file type")
        .no_stdout();

    ucmd()
        .args(&["-xtype", "", "-name", "abbb"])
        .fails()
        .stderr_contains("should contain at least one letter")
        .no_stdout();

    ucmd()
        .args(&["-xtype", "x,y", "-name", "abbb"])
        .fails()
        .stderr_contains("Unknown argument to -xtype: x")
        .no_stdout();

    // An empty entry in the middle or at the start of the list is not a
    // missing last type.
    for (flag, list) in [("-type", "f,,d"), ("-type", ",f"), ("-xtype", ",")] {
        ucmd()
            .args(&[flag, list, "-name", "abbb"])
            .fails()
            .stderr_contains(format!("Unknown argument to {flag}: ,"))
            .no_stdout();
    }
}

#[test]
fn files0_empty_file() {
    ucmd()
        .args(&["-files0-from", "./test_data/simple/abbbc"])
        .succeeds()
        .no_output();
}

#[test]
fn files0_file_basic_success() {
    ucmd()
        .args(&["-files0-from", "./test_data/simple/abbbc"])
        .succeeds()
        .no_output();

    #[cfg(unix)]
    {
        let temp_dir = Builder::new().prefix("find_cmd_").tempdir().unwrap();
        let test_file = temp_dir.path().join("test_files0");
        let mut file = File::create(&test_file).expect("created test file");
        file.write_all(b"./test_data/\0./test_data/simple/\0")
            .expect("file write error");

        ucmd()
            .args(&["-files0-from", &test_file.display().to_string()])
            .succeeds()
            .no_stderr()
            .stdout_contains("/test_data/");
    }
}

#[test]
fn files0_invalid_utf8_fails() {
    let temp_dir = Builder::new().prefix("find_files0_").tempdir().unwrap();
    let path_list = temp_dir.path().join("paths0");
    fs::write(&path_list, b"\xff\nfile2.txt\n").expect("wrote path list");

    ucmd()
        .arg("-files0-from")
        .arg(path_list)
        .fails()
        .stderr_contains("invalid utf-8 sequence")
        .no_stdout();
}

#[test]
fn files0_empty_pipe() {
    ucmd()
        .args(&["-files0-from", "-"])
        .pipe_in(b"" as &[u8])
        .succeeds()
        .no_output();
}

#[test]
fn files0_pipe_basic() {
    ucmd()
        .pipe_in(b"./test_data/simple\0./test_data/links" as &[u8])
        .args(&["-files0-from", "-"])
        .succeeds()
        .no_stderr()
        .stdout_contains("./test_data/");
}

#[test]
fn binary_operator_right_after_and_fails() {
    ucmd()
        .args(&["-true", "-a", "-o", "-true"])
        .fails_with_code(1)
        .no_stdout()
        .stderr_contains(
            "invalid expression; you have used a binary operator '-o' with nothing before it.",
        );
}

#[test]
fn files0_pipe_double_nul() {
    ucmd()
        .pipe_in(b"./test_data/simple\0\0./test_data/links" as &[u8])
        .args(&["-files0-from", "-"])
        .fails_with_code(1)
        .stderr_contains("'(standard input)':2: invalid zero-length file name")
        .stdout_contains("./test_data/");
}

#[test]
fn files0_zero_length_name_is_reported_with_position() {
    ucmd()
        .args(&["-files0-from", "-", "-print"])
        .pipe_in("./test_data/simple/abbbc\0./test_data/simple/subdir\0\0")
        .fails_with_code(1)
        .stdout_contains("./test_data/simple/abbbc\n")
        .stderr_contains("'(standard input)':3: invalid zero-length file name");

    ucmd()
        .args(&["-files0-from", "-", "-print"])
        .pipe_in("\0./test_data/simple/abbbc\0")
        .fails_with_code(1)
        .stdout_is("./test_data/simple/abbbc\n")
        .stderr_is("find: '(standard input)':1: invalid zero-length file name\n");

    let temp_dir = Builder::new().prefix("find_files0_").tempdir().unwrap();
    let list0 = temp_dir.path().join("list0");
    fs::write(&list0, b"./test_data/simple/abbbc\0\0").expect("wrote path list");
    ucmd()
        .args(&["-files0-from", &list0.display().to_string(), "-print"])
        .fails_with_code(1)
        .stdout_is("./test_data/simple/abbbc\n")
        .stderr_is(format!(
            "find: '{}':2: invalid zero-length file name\n",
            list0.display()
        ));
}

/// The starting points are read incrementally, so output for the earlier ones
/// appears even though a later one is invalid UTF-8 (see issue #779: the input
/// used to be slurped into memory in its entirety before anything was walked).
#[test]
fn files0_streams_before_invalid_utf8() {
    ucmd()
        .pipe_in(b"./test_data/simple\0\xff\0" as &[u8])
        .args(&["-files0-from", "-"])
        .fails()
        .stdout_contains("./test_data/simple")
        .stderr_contains("invalid utf-8 sequence");
}

/// A starting point given on the command line can't be mixed with
/// -files0-from, even when it is `.`, the same path find uses by default.
#[test]
fn files0_with_file_operand_is_rejected() {
    for operand in [".", "./test_data"] {
        ucmd()
            .args(&[operand, "-files0-from", "./test_data/simple/abbbc"])
            .fails()
            .code_is(1)
            .no_stdout()
            .stderr_is(format!(
                "find: extra operand '{operand}'\n\
                 find: file operands cannot be combined with -files0-from\n"
            ));
    }
}

/// Both the starting points and the answers to the prompts would be read from
/// stdin, so GNU find rejects the combination up front (bfs `gnu/*_ok` tests).
#[test]
fn files0_stdin_with_ok_is_rejected() {
    // No pipe_in(): find must reject the combination before reading anything,
    // so feeding it input would just race the exit and break the pipe.
    for action in ["-ok", "-okdir"] {
        ucmd()
            .args(&["-files0-from", "-", action, "echo", "{}", ";"])
            .fails()
            .no_stdout()
            .stderr_contains(
                "when -ok or -okdir is in use, the option -files0-from \
                 cannot also read from standard input",
            );
    }
}

#[test]
#[cfg(target_os = "linux")]
fn files0_dev_stdin_with_ok_is_rejected() {
    for action in ["-ok", "-okdir"] {
        ucmd()
            .args(&["-files0-from", "/dev/stdin", action, "echo", "{}", ";"])
            .fails_with_code(1)
            .no_stdout()
            .stderr_contains(
                "when -ok or -okdir is in use, the option \
                 -files0-from cannot also read from standard input, but the \
                 file ('/dev/stdin') used for -files0-from appears to refer \
                 to the same file as the standard input",
            );
    }
}

#[test]
#[cfg(unix)]
fn files0_same_file_as_stdin_is_rejected() {
    let temp_dir = Builder::new().tempdir().unwrap();
    let list = temp_dir.path().join("list.txt");

    fs::write(&list, b"test_data/simple\0").unwrap();

    for action in ["-ok", "-okdir"] {
        ucmd()
            .arg("-files0-from")
            .arg(&list)
            .args(&[action, "echo", "{}", ";"])
            .set_stdin(File::open(&list).unwrap())
            .fails_with_code(1)
            .no_stdout()
            .stderr_contains(format!(
                "when -ok or -okdir is in use, the option \
                 -files0-from cannot also read from standard input, but the \
                 file ('{}') used for -files0-from appears to refer \
                 to the same file as the standard input",
                list.display()
            ));
    }
}

#[test]
#[cfg(unix)]
fn files0_with_closed_stdin_is_allowed() {
    let temp_dir = Builder::new().tempdir().unwrap();
    let list = temp_dir.path().join("list.txt");
    fs::write(&list, b"").unwrap();

    for action in ["-ok", "-okdir"] {
        TestScenario::new("find")
            .cmd_shell(format!(
                "exec '{}' -files0-from '{}' {} echo '{{}}' ';' <&-",
                env!("CARGO_BIN_EXE_find"),
                list.display(),
                action,
            ))
            .succeeds()
            .no_output();
    }
}

/// Reading the starting points from a file leaves stdin free for the prompts,
/// so the combination is allowed.
#[test]
fn files0_file_with_ok_is_allowed() {
    let temp_dir = Builder::new().prefix("find_files0_ok_").tempdir().unwrap();
    let starting_points = temp_dir.path().join("starting_points");
    fs::write(&starting_points, b"./test_data/simple\0").unwrap();

    ucmd()
        .args(&[
            "-files0-from",
            &starting_points.display().to_string(),
            "-ok",
            "echo",
            "{}",
            ";",
        ])
        // Declined, so nothing is run and every entry is consumed.
        .pipe_in(b"n\n" as &[u8])
        .succeeds()
        .no_stdout()
        .stderr_contains("< echo ... ./test_data/simple > ?");
}

#[test]
#[cfg(unix)]
fn execdir_starting_points() {
    let command = common::test_helpers::path_to_testing_commandline();
    let data = fs::canonicalize("test_data").unwrap();
    let simple = data.join("simple");
    for (path, directory, argument) in [
        ("/", Path::new("/"), "/"),
        ("///", Path::new("/"), "/"),
        ("test_data/simple///", &data, "./simple/"),
        ("test_data/simple/.", &simple, "./."),
        ("test_data/simple/..", &simple, "./.."),
    ] {
        for end in ["+", ";"] {
            ucmd()
                .args(&[path, "-maxdepth", "0", "-execdir", &command, "-", "{}", end])
                .succeeds()
                .no_stderr()
                .stdout_is(format!("cwd={}\nargs=\n{argument}\n", directory.display()));
        }
    }
}

#[test]
#[cfg(unix)]
fn execdir_batches_starting_point_separately_from_children() {
    for (order, expected) in [
        (&[][..], "./.\n./abbbc ./subdir\n"),
        (&["-depth"][..], "./abbbc ./subdir\n./.\n"),
    ] {
        ucmd()
            .args(&["test_data/simple/.", "-maxdepth", "1", "-sorted"])
            .args(order)
            .args(&["-execdir", "echo", "{}", "+"])
            .succeeds()
            .no_stderr()
            .stdout_is(expected);
    }
}

#[test]
#[cfg(unix)]
fn execdir_root_failure_survives_quit() {
    ucmd()
        .args(&["/", "-maxdepth", "0"])
        .args(&["-execdir", "false", "{}", "+", "-quit"])
        .fails_with_code(1)
        .no_output();
}

/// -execdir/-okdir chdir into the directory being scanned, so a relative $PATH
/// entry would resolve there; GNU find refuses to run at all.
#[cfg(unix)]
#[test]
fn execdir_rejects_relative_path_entries() {
    for action in ["-execdir", "-okdir"] {
        ucmd()
            .env("PATH", "/nonexistent-bin:")
            .args(&["./test_data/simple", action, "echo", "{}", ";"])
            .fails()
            .no_stdout()
            .stderr_contains("The current directory is included in the PATH");

        ucmd()
            .env("PATH", "tools/bin:/nonexistent-bin")
            .args(&["./test_data/simple", action, "echo", "{}", ";"])
            .fails()
            .no_stdout()
            .stderr_contains("The relative path 'tools/bin' is included in the PATH");
    }
}

/// An absolute $PATH is fine, and -exec/-ok (which do not chdir) never care.
#[cfg(unix)]
#[test]
fn exec_accepts_relative_path_entries() {
    // /bin on Linux, /usr/bin on macOS: keep both so `true` resolves either way.
    ucmd()
        .env("PATH", "tools/bin:/bin:/usr/bin")
        .args(&["./test_data/simple", "-exec", "true", "{}", ";"])
        .succeeds()
        .no_output();
}

#[test]
fn files0_no_file() {
    #[cfg(unix)]
    {
        ucmd()
            .args(&["-files0-from", "xyz.nonexistentFile"])
            .fails_with_code(1)
            .no_stdout()
            .stderr_is(
                "find: cannot open 'xyz.nonexistentFile' for reading: \
                 No such file or directory\n",
            );
    }
    #[cfg(windows)]
    {
        ucmd()
            .args(&["-files0-from", "xyz.nonexistantFile"])
            .fails()
            .stderr_contains("The system cannot find the file specified.")
            .no_stdout();
    }
}

/// A directory can be opened but not read, so the error only shows up once the
/// starting points are being read.
#[test]
#[cfg(unix)]
fn files0_read_error_names_the_file() {
    ucmd()
        .args(&["-files0-from", "./test_data"])
        .fails_with_code(1)
        .no_stdout()
        .stderr_is("find: './test_data': read error: Is a directory\n");

    ucmd()
        .args(&["-files0-from", "-"])
        .set_stdin(File::open("./test_data").expect("opened directory"))
        .fails_with_code(1)
        .no_stdout()
        .stderr_is("find: '(standard input)': read error: Is a directory\n");
}

#[test]
fn files0_basic() {
    ucmd()
        .arg("-files0-from")
        .fails()
        .stderr_contains("missing argument to `-files0-from'")
        .no_stdout();
}

#[test]
fn matcher_with_side_effects_at_end() {
    let temp_dir = Builder::new().prefix("find_cmd_").tempdir().unwrap();

    let temp_dir_path = temp_dir.path().to_str().unwrap();
    let test_file = temp_dir.path().join("test");
    File::create(&test_file).expect("created test file");

    ucmd()
        .args(&[temp_dir_path, "-name", "test", "-delete"])
        .succeeds()
        .no_output();

    assert!(!test_file.exists(), "test file should be deleted");
    assert!(temp_dir.path().exists(), "temp dir should NOT be deleted");
}

#[test]
fn matcher_with_side_effects_in_front() {
    let temp_dir = Builder::new().prefix("find_cmd_").tempdir().unwrap();

    let temp_dir_path = temp_dir.path().to_str().unwrap();
    let test_file = temp_dir.path().join("test");
    File::create(&test_file).expect("created test file");

    ucmd()
        .args(&[temp_dir_path, "-delete", "-name", "test"])
        .succeeds()
        .no_output();

    assert!(!test_file.exists(), "test file should be deleted");
    assert!(!temp_dir.path().exists(), "temp dir should also be deleted");
}

// The file is removed by -exec before -delete gets to it, which is what a
// readdir race looks like to -delete.
#[test]
#[cfg(unix)]
fn delete_vanished_file_is_an_error_by_default() {
    for args in [
        &["-name", "test", "-exec", "rm", "{}", ";", "-delete"][..],
        &[
            "-ignore_readdir_race",
            "-noignore_readdir_race",
            "-name",
            "test",
            "-exec",
            "rm",
            "{}",
            ";",
            "-delete",
        ][..],
    ] {
        let temp_dir = Builder::new().prefix("find_cmd_").tempdir().unwrap();
        File::create(temp_dir.path().join("test")).expect("created test file");

        ucmd()
            .arg(temp_dir.path())
            .args(args)
            .fails_with_code(1)
            .no_stdout()
            .stderr_contains("No such file or directory");
    }
}

#[test]
#[cfg(unix)]
fn delete_vanished_file_with_ignore_readdir_race() {
    // It is a global option, so its position in the expression is irrelevant.
    for args in [
        &[
            "-ignore_readdir_race",
            "-name",
            "test",
            "-exec",
            "rm",
            "{}",
            ";",
            "-delete",
        ][..],
        &[
            "-name",
            "test",
            "-exec",
            "rm",
            "{}",
            ";",
            "-delete",
            "-ignore_readdir_race",
        ][..],
    ] {
        let temp_dir = Builder::new().prefix("find_cmd_").tempdir().unwrap();
        let test_file = temp_dir.path().join("test");
        File::create(&test_file).expect("created test file");

        ucmd()
            .arg(temp_dir.path())
            .args(args)
            .succeeds()
            .no_output();

        assert!(!test_file.exists(), "test file should be deleted");
        assert!(temp_dir.path().exists(), "temp dir should NOT be deleted");
    }
}

// While "a" is visited, -exec removes the directory "b", which has already
// been read from "d" but not opened yet.  -sorted makes "a" come first.
#[cfg(unix)]
fn vanished_dir_during_walk() -> tempfile::TempDir {
    let temp_dir = Builder::new().prefix("find_cmd_").tempdir().unwrap();
    File::create(temp_dir.path().join("a")).expect("created test file");
    fs::create_dir_all(temp_dir.path().join("b").join("inner")).expect("created test dir");
    temp_dir
}

#[test]
#[cfg(unix)]
fn vanished_dir_during_walk_is_an_error_by_default() {
    let temp_dir = vanished_dir_during_walk();
    let b = temp_dir.path().join("b");

    ucmd()
        .arg(temp_dir.path())
        .args(&["-sorted", "-name", "a", "-exec", "rm", "-rf"])
        .arg(&b)
        .args(&[";", "-print"])
        .fails_with_code(1)
        .stdout_is(format!("{}\n", temp_dir.path().join("a").display()))
        .stderr_contains("No such file or directory");
}

#[test]
#[cfg(unix)]
fn vanished_dir_during_walk_with_ignore_readdir_race() {
    let temp_dir = vanished_dir_during_walk();
    let b = temp_dir.path().join("b");

    ucmd()
        .arg(temp_dir.path())
        .args(&["-ignore_readdir_race", "-sorted", "-name", "a"])
        .args(&["-exec", "rm", "-rf"])
        .arg(&b)
        .args(&[";", "-print"])
        .succeeds()
        .no_stderr()
        .stdout_is(format!("{}\n", temp_dir.path().join("a").display()));

    assert!(!b.exists(), "b should have been removed by -exec");
}

#[test]
fn missing_start_point_still_reported_with_ignore_readdir_race() {
    let temp_dir = Builder::new().prefix("find_cmd_").tempdir().unwrap();
    let missing = temp_dir.path().join("missing");

    ucmd()
        .arg(&missing)
        .arg("-ignore_readdir_race")
        .fails_with_code(1)
        .no_stdout()
        .stderr_contains("missing");
}

// This could be covered by a unit test in principle... in practice, changing
// the working dir can't be done safely in unit tests unless `--test-threads=1`
// or `serial` goes everywhere, and it doesn't seem possible to get an
// appropriate `walkdir::DirEntry` for "." without actually changing dirs
// (or risking deletion of the repo itself).
#[test]
fn delete_on_dot_dir() {
    let temp_dir = Builder::new().prefix("example").tempdir().unwrap();

    // "." should be matched (confirmed by the print), but not deleted.
    ucmd()
        .current_dir(temp_dir.path())
        .args(&[".", "-delete", "-print"])
        .succeeds()
        .no_stderr()
        .stdout_only(".\n");

    assert!(temp_dir.path().exists(), "temp dir should still exist");
}

/// Creates `keep/f` and `other` in a new temporary directory.
fn prune_delete_tree() -> tempfile::TempDir {
    let temp_dir = Builder::new()
        .prefix("find_prune_delete_")
        .tempdir()
        .unwrap();
    fs::create_dir(temp_dir.path().join("keep")).unwrap();
    File::create(temp_dir.path().join("keep").join("f")).unwrap();
    File::create(temp_dir.path().join("other")).unwrap();
    temp_dir
}

#[test]
fn find_prune_with_delete_is_rejected() {
    for expression in [
        &["-name", "keep", "-prune", "-o", "-type", "f", "-delete"][..],
        &["-type", "f", "-delete", "-o", "-name", "keep", "-prune"],
        &["(", "-prune", ")", "-delete"],
    ] {
        let temp_dir = prune_delete_tree();
        ucmd()
            .arg(temp_dir.path())
            .args(expression)
            .fails_with_code(1)
            .stderr_only(format!(
                "{PROGRAM}: The -delete action automatically turns on -depth, but -prune \
                 does nothing when -depth is in effect.  If you want to carry on anyway, \
                 just explicitly use the -depth option.\n"
            ));

        assert!(temp_dir.path().join("keep").join("f").exists());
        assert!(temp_dir.path().join("other").exists());
    }
}

#[test]
fn find_prune_with_delete_and_explicit_depth_runs() {
    for expression in [
        &[
            "-depth", "-name", "keep", "-prune", "-o", "-type", "f", "-delete",
        ][..],
        &[
            "-name", "keep", "-prune", "-o", "-type", "f", "-delete", "-depth",
        ],
    ] {
        let temp_dir = prune_delete_tree();
        ucmd()
            .arg(temp_dir.path())
            .args(expression)
            .succeeds()
            .no_output();

        // -prune does nothing under -depth, so keep/f is deleted too.
        assert!(!temp_dir.path().join("keep").join("f").exists());
        assert!(!temp_dir.path().join("other").exists());
        assert!(temp_dir.path().join("keep").exists());
    }
}

#[test]
fn find_depth_prune_still_visits_siblings() {
    // Every sibling matches -prune, so whichever one the walk returns first, the
    // others come after it. Skipping the rest of the parent there would lose them.
    let temp_dir = Builder::new()
        .prefix("find_depth_prune_")
        .tempdir()
        .unwrap();
    let names = ["p1", "p2", "p3", "p4", "p5"];
    for name in names {
        fs::create_dir(temp_dir.path().join(name)).unwrap();
        File::create(temp_dir.path().join(name).join("f")).unwrap();
    }

    let result = ucmd()
        .arg(temp_dir.path())
        .args(&[
            "-depth", "-name", "p*", "-prune", "-o", "-type", "f", "-print",
        ])
        .succeeds();

    let mut printed: Vec<&str> = result.stdout_str().lines().collect();
    printed.sort_unstable();
    let expected: Vec<String> = names
        .iter()
        .map(|name| temp_dir.path().join(name).join("f").display().to_string())
        .collect();
    assert_eq!(printed, expected);
}

#[test]
fn regex_types() {
    let temp_dir = Builder::new().prefix("find_cmd_").tempdir().unwrap();

    let temp_dir_path = temp_dir.path().to_str().unwrap();
    let test_file = temp_dir.path().join("teeest");
    File::create(test_file).expect("created test file");

    ucmd()
        .arg(temp_dir_path)
        .arg("-regex")
        .arg(fix_up_regex_slashes(".*/tE+st"))
        .succeeds()
        .no_output();

    ucmd()
        .arg(temp_dir_path)
        .arg("-iregex")
        .arg(fix_up_regex_slashes(".*/tE+st"))
        .succeeds()
        .no_stderr()
        .stdout_contains("teeest");

    ucmd()
        .arg(temp_dir_path)
        .args(&["-regextype", "posix-basic", "-regex"])
        .arg(fix_up_regex_slashes(r".*/te\{1,3\}st"))
        .succeeds()
        .no_stderr()
        .stdout_contains("teeest");

    ucmd()
        .arg(temp_dir_path)
        .args(&["-regextype", "posix-extended", "-regex"])
        .arg(fix_up_regex_slashes(".*/te{1,3}st"))
        .succeeds()
        .no_stderr()
        .stdout_contains("teeest");

    ucmd()
        .arg(temp_dir_path)
        .args(&["-regextype", "ed", "-regex"])
        .arg(fix_up_regex_slashes(r".*/te\{1,3\}st"))
        .succeeds()
        .no_stderr()
        .stdout_contains("teeest");

    ucmd()
        .arg(temp_dir_path)
        .args(&["-regextype", "sed", "-regex"])
        .arg(fix_up_regex_slashes(r".*/te\{1,3\}st"))
        .succeeds()
        .no_stderr()
        .stdout_contains("teeest");
}

#[rstest::rstest]
#[case::inherited(
    &["-regextype", "posix-basic", "("],
    &[")"],
    "f1+"
)]
#[case::inherited_nested(
    &["-regextype", "posix-basic", "(", "("],
    &[")", ")"],
    "f1+"
)]
#[case::propagated(
    &["(", "-regextype", "posix-basic", ")"],
    &[],
    "f1+"
)]
#[case::propagated_nested(
    &["(", "(", "-regextype", "posix-basic", ")", ")"],
    &[],
    "f1+"
)]
#[case::overridden(
    &["-regextype", "posix-basic", "(", "-regextype", "posix-extended", ")"],
    &[],
    "f1"
)]
#[case::positional(
    &[
        "-regextype", "posix-extended", "-regex", ".*f[0-9]+",
        "(", "-regextype", "posix-basic", ")", "!"
    ],
    &[],
    "f1"
)]
#[case::short_circuited(
    &["(", "-false", "-a", "-regextype", "posix-basic", ")", "-o", "("],
    &[")"],
    "f1+"
)]
fn regex_type_parentheses(
    #[values("-regex", "-iregex")] predicate: &str,
    #[case] before: &[&str],
    #[case] after: &[&str],
    #[case] expected: &str,
) {
    let temp_dir = Builder::new().prefix("find_regex_").tempdir().unwrap();
    fs::create_dir(temp_dir.path().join("d")).unwrap();
    File::create(temp_dir.path().join("d/f1")).unwrap();
    File::create(temp_dir.path().join("d/f1+")).unwrap();

    // Basic syntax matches the literal '+', while extended syntax matches f1.
    let pattern = if predicate == "-iregex" {
        ".*/F[0-9]+"
    } else {
        ".*/f[0-9]+"
    };
    ucmd()
        .current_dir(temp_dir.path())
        .env("LC_ALL", "C")
        .arg("d")
        .args(before)
        .arg(predicate)
        .arg(fix_up_regex_slashes(pattern))
        .args(after)
        .arg("-print")
        .succeeds()
        .no_stderr()
        .stdout_only(fix_up_slashes(&format!("d/{expected}\n")));
}

// In the C locale every byte is a character, even in a valid UTF-8 sequence.
// APFS rejects non-UTF-8 filenames.
#[cfg(all(unix, not(target_vendor = "apple")))]
#[rstest::rstest]
#[case::c_two_bytes(&[("LC_ALL", "C")], "./..", b"./\xc3\xa9\n./\xe2\x84\n")]
#[case::c_one_byte(&[("LC_ALL", "C")], "./.", b"./\xff\n")]
#[case::c_negated_bracket(&[("LC_ALL", "C")], "./[^a][^a]", b"./\xc3\xa9\n./\xe2\x84\n")]
#[case::c_literal(&[("LC_ALL", "C")], "./é", b"./\xc3\xa9\n")]
#[case::utf8_one_character(&[("LC_ALL", "C.UTF-8")], "./[é]", b"./\xc3\xa9\n")]
// An empty LC_ALL counts as unset, and LC_CTYPE comes before LANG.
#[case::lc_ctype_c(
    &[("LC_ALL", ""), ("LC_CTYPE", "C"), ("LANG", "C.UTF-8")],
    "./..",
    b"./\xc3\xa9\n./\xe2\x84\n"
)]
#[case::lc_ctype_utf8(
    &[("LC_ALL", ""), ("LC_CTYPE", "C.UTF-8"), ("LANG", "C")],
    "./[é]",
    b"./\xc3\xa9\n"
)]
fn regex_uses_locale_encoding(
    #[values("-regex", "-iregex")] predicate: &str,
    #[case] env: &[(&str, &str)],
    #[case] pattern: &str,
    #[case] expected: &[u8],
) {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp_dir = Builder::new().prefix("find_regex_").tempdir().unwrap();
    for name in [b"\xc3\xa9".as_slice(), b"\xe2\x84", b"\xff"] {
        File::create(temp_dir.path().join(OsStr::from_bytes(name))).unwrap();
    }

    ucmd()
        .current_dir(temp_dir.path())
        .envs(env.iter().copied())
        .args(&[".", "-sorted", predicate, pattern])
        .succeeds()
        .no_stderr()
        .stdout_is_bytes(expected);
}

#[rstest::rstest]
#[case("emacs", r".*\y.*", "y")]
#[case("emacs", r".*/\n", "n")]
#[case("posix-extended", r".*\Y.*", "Y")]
#[case("posix-basic", r".*/\t", "t")]
#[case("emacs", ".*$.*", "a$b")]
#[case("emacs", ".*^.*", "a^b")]
fn regex_type_ordinary_characters(
    #[case] regex_type: &str,
    #[case] pattern: &str,
    #[case] expected: &str,
) {
    let temp_dir = Builder::new().prefix("find_regex_").tempdir().unwrap();
    // Y and y are the same file on macOS and Windows.
    for name in ["a", "n", "t", expected] {
        File::create(temp_dir.path().join(name)).unwrap();
    }

    ucmd()
        .current_dir(temp_dir.path())
        .args(&[".", "-regextype", regex_type, "-regex"])
        .arg(fix_up_regex_slashes(pattern))
        .succeeds()
        .no_stderr()
        .stdout_only(fix_up_slashes(&format!("./{expected}\n")));
}

#[rstest::rstest]
#[case("emacs", "d/[[:digit:]]+", "12")]
#[case("emacs", r"d/\w\s\w", "a b")]
#[case("emacs", "d/a[z-a]?b", "ab")]
#[case("grep", r"d/a\Sb", "a+b")]
#[case("posix-basic", r"d/\(12\|x\)", "12")]
#[case("posix-basic", r"d/\w*b", "ab")]
#[case("posix-extended", r"d/\w+\>\Sb", "a+b")]
#[case("posix-extended", r"\`d/a\Bb\'", "ab")]
#[case("sed", r"d/a\+b", "ab")]
#[case("sed", r"d/[^[:space:]]a\?b", "ab")]
fn regex_type_gnu_operators(
    #[case] regex_type: &str,
    #[case] pattern: &str,
    #[case] expected: &str,
) {
    let temp_dir = Builder::new().prefix("find_regex_").tempdir().unwrap();
    fs::create_dir(temp_dir.path().join("d")).unwrap();
    for name in ["12", "a b", "a+b", "ab"] {
        File::create(temp_dir.path().join("d").join(name)).unwrap();
    }

    ucmd()
        .current_dir(temp_dir.path())
        .args(&["d", "-regextype", regex_type, "-regex"])
        .arg(fix_up_regex_slashes(pattern))
        .succeeds()
        .no_stderr()
        .stdout_only(fix_up_slashes(&format!("d/{expected}\n")));
}

#[rstest::rstest]
#[case(r"d/.*\t.*", "")]
#[case(r"d/.*\(t\|\t\)", "T")]
#[case(r"d/\q?[\a]", "a")]
fn iregex_escaped_lower_case_letter(#[case] pattern: &str, #[case] expected: &str) {
    let temp_dir = Builder::new().prefix("find_regex_").tempdir().unwrap();
    fs::create_dir(temp_dir.path().join("d")).unwrap();
    for name in ["a", "T"] {
        File::create(temp_dir.path().join("d").join(name)).unwrap();
    }

    let output = if expected.is_empty() {
        String::new()
    } else {
        fix_up_slashes(&format!("d/{expected}\n"))
    };
    ucmd()
        .current_dir(temp_dir.path())
        .args(&["d", "-iregex"])
        .arg(fix_up_regex_slashes(pattern))
        .succeeds()
        .no_stderr()
        .stdout_only(output);
}

#[test]
fn iregex_unclosed_bracket() {
    ucmd()
        .args(&["test_data/simple", "-iregex", r".*[\t"])
        .fails()
        .no_stdout();
}

#[test]
fn empty_files() {
    let temp_dir = Builder::new().prefix("find_cmd_").tempdir().unwrap();
    let temp_dir_path = temp_dir.path().to_str().unwrap();

    ucmd()
        .args(&[temp_dir_path, "-empty"])
        .succeeds()
        .no_stderr()
        .stdout_only(fix_up_slashes(&format!("{temp_dir_path}\n")));

    let test_file_path = temp_dir.path().join("test");
    let mut test_file = File::create(&test_file_path).unwrap();

    ucmd()
        .args(&[temp_dir_path, "-empty"])
        .succeeds()
        .no_stderr()
        .stdout_only(fix_up_slashes(&format!(
            "{}\n",
            test_file_path.to_string_lossy()
        )));

    let subdir_path = temp_dir.path().join("subdir");
    std::fs::create_dir(&subdir_path).unwrap();

    ucmd()
        .args(&[temp_dir_path, "-empty", "-sorted"])
        .succeeds()
        .no_stderr()
        .stdout_only(fix_up_slashes(&format!(
            "{}\n{}\n",
            subdir_path.to_string_lossy(),
            test_file_path.to_string_lossy()
        )));

    write!(test_file, "x").unwrap();
    test_file.sync_all().unwrap();

    ucmd()
        .args(&[temp_dir_path, "-empty", "-sorted"])
        .succeeds()
        .no_stderr()
        .stdout_only(fix_up_slashes(&format!(
            "{}\n",
            subdir_path.to_string_lossy(),
        )));
}

#[test]
#[cfg(unix)]
fn empty_reports_unreadable_directory() {
    with_unreadable_dir("find_empty_", "unreadable", |root| {
        // Like GNU find, -empty is false for a directory it cannot read,
        // and the error is reported and makes find exit with status 1.
        ucmd()
            .current_dir(root)
            .args(&["unreadable", "-maxdepth", "0", "-not", "-empty"])
            .fails_with_code(1)
            .stdout_is("unreadable\n")
            .stderr_is(format!("{PROGRAM}: 'unreadable': Permission denied\n"));
        // Without -maxdepth 0, both -empty and the directory walk report
        // the error, so GNU find prints it twice.
        ucmd()
            .current_dir(root)
            .args(&["unreadable", "-empty"])
            .fails_with_code(1)
            .no_stdout()
            .stderr_is(format!(
                "{PROGRAM}: 'unreadable': Permission denied\n\
                 {PROGRAM}: 'unreadable': Permission denied\n"
            ));
    });
}

/// Creates `old/sub/f` and the empty directory `old/empty`, last accessed and
/// modified 40 days ago, in a new temporary directory.
fn old_tree() -> tempfile::TempDir {
    let temp_dir = Builder::new().prefix("find_old_").tempdir().unwrap();
    let top = temp_dir.path().join("old");
    fs::create_dir_all(top.join("sub")).unwrap();
    fs::create_dir(top.join("empty")).unwrap();
    File::create(top.join("sub").join("f")).unwrap();
    let old = time::SystemTime::now() - time::Duration::from_secs(40 * 24 * 60 * 60);
    for path in [
        &top.join("sub").join("f"),
        &top.join("sub"),
        &top.join("empty"),
        &top,
    ] {
        filetime::set_file_times(path, old.into(), old.into()).unwrap();
    }
    temp_dir
}

#[test]
fn delete_removes_old_directory_after_its_contents() {
    // Deleting old/sub/f makes old/sub new, which must not save it.
    let temp_dir = old_tree();
    ucmd()
        .arg(temp_dir.path())
        .args(&["-mindepth", "1", "-mtime", "+30", "-delete"])
        .succeeds()
        .no_output();
    assert!(!temp_dir.path().join("old").exists());
}

#[test]
fn delete_keeps_old_directory_after_its_new_contents() {
    for start in ["", "old"] {
        let temp_dir = old_tree();
        let old = temp_dir.path().join("old");
        fs::remove_file(old.join("sub").join("f")).unwrap();
        // Set explicitly, a directory listing on Windows can still have the old time.
        let now = time::SystemTime::now();
        filetime::set_file_times(old.join("sub"), now.into(), now.into()).unwrap();
        ucmd()
            .arg(temp_dir.path().join(start))
            .args(&["-type", "d", "-name", "[os]*", "-mtime", "-7", "-delete"])
            .succeeds()
            .no_output();
        assert!(!old.join("sub").exists());
        assert!(old.exists());
    }
}

#[test]
fn delete_removes_nested_empty_directories() {
    // -empty looks at what is left of a directory, unlike the other tests.
    let temp_dir = Builder::new().prefix("find_nested_").tempdir().unwrap();
    fs::create_dir_all(temp_dir.path().join("a").join("b").join("c")).unwrap();
    ucmd()
        .arg(temp_dir.path())
        .args(&["-mindepth", "1", "-empty", "-delete"])
        .succeeds()
        .no_output();
    assert!(!temp_dir.path().join("a").exists());
}

#[test]
#[cfg(unix)]
fn depth_uses_directory_metadata_from_before_its_contents() {
    use std::os::unix::fs::PermissionsExt;

    for option in ["-P", "-H", "-L"] {
        let temp_dir = Builder::new().prefix("find_depth_").tempdir().unwrap();
        let dir = temp_dir.path().join("d");
        fs::create_dir_all(dir.join("sub")).unwrap();
        File::create(dir.join("sub").join("f")).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        fs::set_permissions(dir.join("sub"), fs::Permissions::from_mode(0o755)).unwrap();
        ucmd()
            .current_dir(temp_dir.path())
            .args(&[
                option, "d", "-depth", "-type", "f", "-exec", "chmod", "700", "d", "d/sub", ";",
                "-o", "-type", "d", "-printf", "%p %m\\n",
            ])
            .succeeds()
            .stdout_only("d/sub 755\nd 755\n");
        let mode = fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
}

// The tests of access times cannot fail on a file system that does not record
// them, such as one mounted with noatime.

#[test]
fn delete_keeps_directories_with_old_access_time() {
    // Reading a directory renews its access time, but find must not see that.
    for test in [
        &["-atime", "-30"][..],
        &["-amin", "-60"],
        &["-newerat", "2 days ago"],
        &["-anewer", "ref"],
    ] {
        let temp_dir = old_tree();
        File::create(temp_dir.path().join("ref")).unwrap();
        ucmd()
            .current_dir(temp_dir.path())
            .args(&["old", "-mindepth", "1"])
            .args(test)
            .arg("-delete")
            .succeeds()
            .no_output();
        assert!(temp_dir.path().join("old").join("empty").exists());
    }
}

#[test]
fn access_time_of_directories_is_from_before_reading_them() {
    for start in [
        &["-P", "old"][..],
        &["-L", "old"],
        &["-H", "old"],
        #[cfg(unix)]
        &["-L", "link"],
        #[cfg(unix)]
        &["-H", "link"],
    ] {
        for expression in [
            &["-depth", "-atime", "-30"][..],
            &["-depth", "-sorted", "-atime", "-30"],
            #[cfg(unix)]
            &["-depth", "-used", "-20"],
            // -empty reads the directory before -atime is reached
            &["-empty", "-atime", "-30"],
            &["-depth", "-empty", "-atime", "-30"],
        ] {
            let temp_dir = old_tree();
            #[cfg(unix)]
            symlink("old", temp_dir.path().join("link")).unwrap();
            ucmd()
                .current_dir(temp_dir.path())
                .args(start)
                .args(&["-type", "d"])
                .args(expression)
                .succeeds()
                .no_output();
        }
    }
}

#[test]
fn depth_order_with_depth_limits() {
    let temp_dir = old_tree();
    File::create(temp_dir.path().join("old").join("z")).unwrap();
    for (options, expected) in [
        (&[][..], "old/empty\nold/sub/f\nold/sub\nold/z\nold\n"),
        (
            &["-mindepth", "1"],
            "old/empty\nold/sub/f\nold/sub\nold/z\n",
        ),
        (&["-mindepth", "2"], "old/sub/f\n"),
        (&["-maxdepth", "1"], "old/empty\nold/sub\nold/z\nold\n"),
        (&["-maxdepth", "0"], "old\n"),
    ] {
        ucmd()
            .current_dir(temp_dir.path())
            .args(&["old", "-depth", "-sorted"])
            .args(options)
            .succeeds()
            .stdout_only(fix_up_slashes(expected));
    }
}

#[test]
#[cfg(unix)]
fn depth_quits_before_error_after_directory() {
    use std::os::unix::fs::PermissionsExt;

    for target in [".", "../unreadable"] {
        let temp_dir = old_tree();
        let unreadable = temp_dir.path().join("unreadable");
        fs::create_dir(&unreadable).unwrap();
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o000)).unwrap();
        symlink(target, temp_dir.path().join("old").join("z")).unwrap();
        ucmd()
            .current_dir(temp_dir.path())
            .args(&[
                "-L", "old", "-depth", "-sorted", "-name", "sub", "-print", "-quit",
            ])
            .succeeds()
            .stdout_only("old/sub\n");
        fs::set_permissions(&unreadable, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// Creates the links under test_data/links that the -printf tests read.
fn create_printf_links() {
    #[cfg(unix)]
    {
        if let Err(e) = symlink("abbbc", "test_data/links/link-f") {
            assert!(
                e.kind() == ErrorKind::AlreadyExists,
                "Failed to create sym link: {e:?}"
            );
        }
        if let Err(e) = symlink("subdir", "test_data/links/link-d") {
            assert!(
                e.kind() == ErrorKind::AlreadyExists,
                "Failed to create sym link: {e:?}"
            );
        }
        if let Err(e) = symlink("missing", "test_data/links/link-missing") {
            assert!(
                e.kind() == ErrorKind::AlreadyExists,
                "Failed to create sym link: {e:?}"
            );
        }
        if let Err(e) = symlink("abbbc/x", "test_data/links/link-notdir") {
            assert!(
                e.kind() == ErrorKind::AlreadyExists,
                "Failed to create sym link: {e:?}"
            );
        }
        if let Err(e) = symlink("link-loop", "test_data/links/link-loop") {
            assert!(
                e.kind() == ErrorKind::AlreadyExists,
                "Failed to create sym link: {e:?}"
            );
        }
    }
    #[cfg(windows)]
    {
        if let Err(e) = symlink_file("abbbc", "test_data/links/link-f") {
            assert!(
                e.kind() == ErrorKind::AlreadyExists,
                "Failed to create sym link: {:?}",
                e
            );
        }
        if let Err(e) = symlink_dir("subdir", "test_data/links/link-d") {
            assert!(
                e.kind() == ErrorKind::AlreadyExists,
                "Failed to create sym link: {:?}",
                e
            );
        }
        if let Err(e) = symlink_file("missing", "test_data/links/link-missing") {
            assert!(
                e.kind() == ErrorKind::AlreadyExists,
                "Failed to create sym link: {:?}",
                e
            );
        }
        if let Err(e) = symlink_file("abbbc/x", "test_data/links/link-notdir") {
            assert!(
                e.kind() == ErrorKind::AlreadyExists,
                "Failed to create sym link: {:?}",
                e
            );
        }
    }
}

#[test]
fn find_printf() {
    create_printf_links();
    ucmd()
        .arg(fix_up_slashes("./test_data/simple"))
        .args(&["-sorted", "-printf", "%f %d %h %H %p %P %y\n"])
        .succeeds()
        .no_stderr()
        .stdout_only(fix_up_slashes(
            "simple 0 ./test_data ./test_data/simple \
            ./test_data/simple  d\n\
            abbbc 1 ./test_data/simple ./test_data/simple \
            ./test_data/simple/abbbc abbbc f\n\
            subdir 1 ./test_data/simple ./test_data/simple \
            ./test_data/simple/subdir subdir d\n\
            ABBBC 2 ./test_data/simple/subdir ./test_data/simple \
            ./test_data/simple/subdir/ABBBC subdir/ABBBC f\n",
        ));

    fs::create_dir_all("a").expect("Failed to create directory 'a'");
    let result = ucmd().args(&["a", "-printf", "%A+"]).succeeds();

    let output_str = result.stdout_str();
    let re = Regex::new(r"^\d{4}-\d{2}-\d{2}\+\d{2}:\d{2}:\d{2}\.\d{9}0$")
        .expect("Failed to compile regex");
    assert!(
        re.is_match(output_str.trim()),
        "Output did not match expected timestamp format"
    );

    ucmd()
        .arg(fix_up_slashes("./test_data/links"))
        .args(&["-sorted", "-type", "l", "-printf", "%f %l %y %Y\n"])
        .succeeds()
        .no_stderr()
        .stdout_only(
            [
                "link-d subdir l d\n",
                "link-f abbbc l f\n",
                #[cfg(unix)]
                "link-loop link-loop l L\n",
                "link-missing missing l N\n",
                // We can't detect ENOTDIR on non-unix platforms yet.
                #[cfg(not(unix))]
                "link-notdir abbbc/x l ?\n",
                #[cfg(unix)]
                "link-notdir abbbc/x l N\n",
            ]
            .join(""),
        );
}

#[test]
fn find_printf_type_of_followed_links() {
    create_printf_links();

    ucmd()
        .args(&["-H", &fix_up_slashes("./test_data/links/link-f")])
        .args(&["-printf", "%y %Y\n"])
        .succeeds()
        .no_stderr()
        .stdout_only("f f\n");

    ucmd()
        .args(&["-L", &fix_up_slashes("./test_data/links/link-d")])
        .args(&["-maxdepth", "0", "-printf", "%y %Y\n"])
        .succeeds()
        .no_stderr()
        .stdout_only("d d\n");

    // A dangling link has nothing to follow, so it is still a link.
    ucmd()
        .args(&["-L", &fix_up_slashes("./test_data/links/link-missing")])
        .args(&["-printf", "%y %Y\n"])
        .succeeds()
        .no_stderr()
        .stdout_only("l N\n");
}

#[test]
fn find_printf_reserved_directives_are_errors() {
    for (format, directive) in [
        ("%(", "`%(' is reserved"),
        ("a%{b", "`%{' is reserved"),
        ("%[\n", "`%[' is reserved"),
        ("%-5(", "`%(' is reserved"),
    ] {
        ucmd()
            .args(&["./test_data/simple", "-printf", format])
            .fails_with_code(1)
            .no_stdout()
            .stderr_contains(directive);
    }
}

#[test]
fn find_printf_backslash_c_runs_the_next_action() {
    ucmd()
        .arg(fix_up_slashes("./test_data/simple"))
        .args(&["-sorted", "-printf", "%f\\c%s\\n", "-printf", "|\\n"])
        .succeeds()
        .no_stderr()
        .stdout_only("simple|\nabbbc|\nsubdir|\nABBBC|\n");
}

#[rstest::rstest]
#[case::incomplete_directive(r"%f\c%", "simple", b"")]
#[case::unknown_directive(r"%f\c%Q", "simple", b"")]
#[case::unknown_escape(r"%f\c\q", "simple", b"")]
#[case::octal_escape_after_stop(r"%f\c\377", "simple", b"")]
#[case::escaped_backslash(r"\\c%f", r"\csimple", b"")]
#[case::prior_escape_warning(r"\q\c%", r"\q", b"find: warning: unrecognized escape '\\q'\n")]
#[case::prior_directive_warning(
    r"%Q\c%",
    "%Q",
    b"find: warning: unrecognized format directive '%Q'\n"
)]
fn find_printf_and_fprintf_backslash_c_ignores_remaining_format(
    #[case] format: &str,
    #[case] expected: &str,
    #[case] expected_stderr: &[u8],
) -> Result<(), Box<dyn std::error::Error>> {
    let starting_point = fix_up_slashes("test_data/simple");
    ucmd()
        .arg(&starting_point)
        .args(&["-maxdepth", "0", "-printf", format, "-printf", "|next\n"])
        .succeeds()
        .stderr_is_bytes(expected_stderr)
        .stdout_is_bytes(format!("{expected}|next\n").as_bytes());

    let temp_dir = Builder::new().prefix("find_fprintf_stop_").tempdir()?;
    let output = temp_dir.path().join("out");
    ucmd()
        .arg(&starting_point)
        .args(&["-maxdepth", "0", "-fprintf"])
        .arg(&output)
        .args(&[format, "-printf", "|next\n"])
        .succeeds()
        .stderr_is_bytes(expected_stderr)
        .stdout_is_bytes(b"|next\n");
    assert_eq!(fs::read(output)?, expected.as_bytes());
    Ok(())
}

#[test]
#[cfg(unix)]
fn find_printf_output_comes_before_exec_output() {
    ucmd()
        .args(&["./test_data/simple", "-maxdepth", "0"])
        .args(&["-printf", "P:%p ", "-exec", "echo", "E:{}", ";"])
        .succeeds()
        .no_stderr()
        .stdout_only("P:./test_data/simple E:./test_data/simple\n");
}

#[test]
#[cfg(unix)] // %T+ prints local time; TZ only reliably selects it on unix
fn find_printf_time_plus_fixed_width_fraction() {
    let temp_dir = Builder::new().prefix("find_time_plus_").tempdir().unwrap();
    let file_path = temp_dir.path().join("stamped");
    File::create(&file_path).expect("create test file");

    // The fraction must always be a dot followed by ten digits, even when
    // the timestamp falls on a whole second.
    for (nanos, expected) in [
        (0, "2013-06-20+11:22:33.0000000000\n"),
        (250_000_000, "2013-06-20+11:22:33.2500000000\n"),
    ] {
        filetime::set_file_mtime(
            &file_path,
            filetime::FileTime::from_unix_time(1_371_727_353, nanos),
        )
        .expect("set test file mtime");

        ucmd()
            .env("TZ", "UTC0")
            .arg(&file_path)
            .args(&["-printf", "%T+\n"])
            .succeeds()
            .stdout_only(expected);
    }
}

#[test]
fn find_printf_birth_time() {
    let temp_dir = Builder::new().prefix("find_birth_").tempdir().unwrap();
    let file_path = temp_dir.path().join("file");
    File::create(&file_path).expect("create test file");

    // Not every file system records the birth time.
    let expected = match fs::metadata(&file_path).unwrap().created() {
        Ok(time) => {
            let age = time.duration_since(std::time::UNIX_EPOCH).unwrap();
            format!("[{}.{:09}0]\n", age.as_secs(), age.subsec_nanos())
        }
        Err(_) => "[]\n".to_string(),
    };

    ucmd()
        .arg(&file_path)
        .args(&["-printf", "[%B@]\n"])
        .succeeds()
        .stdout_only(expected);
}

#[test]
#[cfg(target_os = "linux")] // procfs has no birth times
fn find_printf_unknown_birth_time_is_empty() {
    ucmd()
        .args(&["/proc/version", "-printf", "[%BY]\n"])
        .succeeds()
        .stdout_only("[]\n");
}

#[test]
#[cfg(unix)]
fn find_printf_epoch_times_before_1970() {
    let temp_dir = Builder::new().prefix("find_epoch_").tempdir().unwrap();
    let file_path = temp_dir.path().join("stamped");
    let output_path = temp_dir.path().join("output");
    File::create(&file_path).expect("create test file");

    for (seconds, nanos, expected_time) in [
        (-1, 0, "-1.0000000000"),
        (-1, 500_000_000, "-1.5000000000"),
        (0, 0, "0.0000000000"),
        (1, 500_000_000, "1.5000000000"),
    ] {
        let timestamp = filetime::FileTime::from_unix_time(seconds, nanos);
        filetime::set_file_times(&file_path, timestamp, timestamp).expect("set test file times");
        let format = "before:%A@|%T@:after\n";
        let expected = format!("before:{expected_time}|{expected_time}:after\n");

        ucmd()
            .env("LC_ALL", "C")
            .arg(&file_path)
            .args(&["-printf", format])
            .succeeds()
            .no_stderr()
            .stdout_only(&expected);

        ucmd()
            .env("LC_ALL", "C")
            .arg(&file_path)
            .arg("-fprintf")
            .arg(&output_path)
            .arg(format)
            .succeeds()
            .no_output();
        assert_eq!(fs::read(&output_path).unwrap(), expected.as_bytes());
    }
}

// Regression test for uutils/findutils#963: a file dated near i64::MIN is more
// than i64::MAX seconds old, and that age used to wrap to a negative (future)
// one. Only file systems with full 64-bit times can store such a date (tmpfs,
// hence /dev/shm), so skip when the time doesn't round-trip.
#[test]
#[cfg(unix)]
fn find_time_matches_file_dated_near_i64_min() {
    use std::os::unix::fs::MetadataExt;

    let builder = Builder::new()
        .prefix("find_i64_min_")
        .tempdir_in("/dev/shm");
    let Ok(temp_dir) = builder else { return };
    let file_path = temp_dir.path().join("ancient");
    File::create(&file_path).expect("create test file");
    // i64::MIN itself overflows inside filetime, and one second later is just as old.
    let ancient = i64::MIN + 1;
    let stored =
        filetime::set_file_mtime(&file_path, filetime::FileTime::from_unix_time(ancient, 0))
            .and_then(|()| fs::metadata(&file_path));
    if !matches!(stored, Ok(metadata) if metadata.mtime() == ancient) {
        return;
    }

    let dir = temp_dir.path().to_str().unwrap();
    let expected = format!("{}\n", file_path.to_str().unwrap());
    for older_than in [["-mtime", "+7"], ["-mmin", "+7"]] {
        ucmd()
            .args(&[dir, "-type", "f"])
            .args(&older_than)
            .succeeds()
            .stdout_only(&expected);
    }
    for newer_than in [["-mtime", "-1"], ["-mmin", "-1"]] {
        ucmd()
            .args(&[dir, "-type", "f"])
            .args(&newer_than)
            .succeeds()
            .no_output();
    }
}

#[test]
#[cfg(unix)] // TZ only reliably selects the local time zone on unix
fn find_newermt_uses_local_time() {
    let temp_dir = Builder::new().prefix("find_newermt_").tempdir().unwrap();
    // 1999-12-31 23:00 and 2000-01-01 04:00 UTC
    for (name, secs) in [("early", 946_681_200), ("late", 946_699_200)] {
        let file_path = temp_dir.path().join(name);
        File::create(&file_path).expect("create test file");
        filetime::set_file_mtime(&file_path, filetime::FileTime::from_unix_time(secs, 0))
            .expect("set test file mtime");
    }

    // 03:00 is 03:00 UTC in UTC0 and 22:00 UTC the day before in UTC-5.
    for (tz, expected) in [("UTC0", "late\n"), ("UTC-5", "early\nlate\n")] {
        let result = ucmd()
            .env("TZ", tz)
            .arg(temp_dir.path())
            .args(&[
                "-type",
                "f",
                "-newermt",
                "2000-01-01 03:00:00",
                "-printf",
                "%f\n",
            ])
            .succeeds();
        let mut names: Vec<_> = result.stdout_str().lines().collect();
        names.sort_unstable();
        assert_eq!(format!("{}\n", names.join("\n")), expected, "TZ={tz}");
    }
}

#[test]
#[cfg(unix)]
fn find_newermt_compares_nanoseconds() {
    let ts = TestScenario::new("find");
    let at = &ts.fixtures;
    at.touch("log");
    filetime::set_file_mtime(
        at.plus("log"),
        filetime::FileTime::from_unix_time(1_700_000_000, 123_456_789),
    )
    .unwrap();
    // Not newer than its own timestamp, nor than one 100 us later.
    ts.cmd(env!("CARGO_BIN_EXE_find"))
        .args(&[
            "log",
            "-newermt",
            "@1700000000.123456789",
            "-o",
            "-newermt",
            "@1700000000.123556789",
        ])
        .succeeds()
        .no_output();
    ts.cmd(env!("CARGO_BIN_EXE_find"))
        .args(&["log", "-newermt", "@1700000000.123456788"])
        .succeeds()
        .stdout_only("log\n");
}

#[test]
fn find_printf_octal_escapes_write_raw_bytes() {
    use std::fmt::Write as _;

    let mut format = String::from("é");
    for value in 0..=0o777 {
        write!(format, "\\{value:03o}").unwrap();
    }
    format.push_str("€%f\\n");
    let bytes = (0..=u8::MAX).chain(0..=u8::MAX).collect::<Vec<_>>();
    let expected = ["é".as_bytes(), &bytes, "€simple\n".as_bytes()].concat();

    ucmd()
        .args(&["test_data/simple", "-maxdepth", "0", "-printf", &format])
        .succeeds()
        .no_stderr()
        .stdout_is_bytes(&expected);

    let temp_dir = Builder::new()
        .prefix("find_fprintf_octal_")
        .tempdir()
        .unwrap();
    let output = temp_dir.path().join("out");
    ucmd()
        .args(&["test_data/simple", "-maxdepth", "0", "-fprintf"])
        .arg(&output)
        .arg(&format)
        .succeeds()
        .no_stderr()
        .stdout_is_bytes(b"");
    assert_eq!(fs::read(output).unwrap(), expected);
}

#[test]
fn find_printf_octal_escape_before_multibyte_char() {
    ucmd()
        .args(&["./test_data/simple", "-maxdepth", "0", "-printf", "\\0€\\n"])
        .succeeds()
        .no_stderr()
        .stdout_only("\0€\n");
}

#[test]
fn find_printf_unrecognized_directive_prints_literally() {
    ucmd()
        .args(&["./test_data/simple", "-maxdepth", "0", "-printf", "%€|\n"])
        .succeeds()
        .stdout_contains("%€|\n")
        .stderr_contains("unrecognized format directive '%€'");
}

#[test]
fn find_printf_unrecognized_escape_prints_literally() {
    ucmd()
        .args(&["./test_data/simple", "-maxdepth", "0", "-printf", "\\€|\n"])
        .succeeds()
        .stdout_contains("\\€|\n")
        .stderr_contains("unrecognized escape '\\€'");
}

#[test]
fn find_printf_trailing_backslash() {
    let expected_warning = b"find: warning: escape `\\' followed by nothing at all\n";
    ucmd()
        .args(&["test_data/simple", "-maxdepth", "0", "-printf", "x\\"])
        .succeeds()
        .stdout_is_bytes(b"x\\")
        .stderr_is_bytes(expected_warning);

    let temp_dir = Builder::new()
        .prefix("find_fprintf_backslash_")
        .tempdir()
        .unwrap();
    let file = temp_dir.path().join("out");
    ucmd()
        .args(&[
            "test_data/simple",
            "-maxdepth",
            "0",
            "-fprintf",
            file.to_str().unwrap(),
            "x\\",
        ])
        .succeeds()
        .stdout_is_bytes(b"")
        .stderr_is_bytes(expected_warning);
    assert_eq!(fs::read(file).unwrap(), b"x\\");
}

#[test]
fn find_printf_width_too_large() {
    ucmd()
        .args(&[
            "./test_data/simple",
            "-maxdepth",
            "0",
            "-printf",
            "%70000s\\n",
        ])
        .fails()
        .stderr_contains(format!("{PROGRAM}: Format width too large"));
    ucmd()
        .args(&[
            "./test_data/simple",
            "-maxdepth",
            "0",
            "-printf",
            "%99999999999999999999s\\n",
        ])
        .fails()
        .stderr_contains(format!("{PROGRAM}: Invalid format width"));
}

#[test]
fn find_printf_precision_too_large() {
    // GNU find prints nothing for a precision above INT_MAX, goes on, and
    // fails with EOVERFLOW instead of trying to pad that far.
    ucmd()
        .args(&[
            "./test_data/simple",
            "-maxdepth",
            "0",
            "-printf",
            "%.2147483648d%.99999999999999999999m|%.2147483647f|\\n",
        ])
        .fails_with_code(1)
        .stdout_is("|simple|\n")
        .stderr_contains("'standard output': Value too large for defined data type");
}

#[test]
fn find_path_after_expression() {
    ucmd()
        .args(&["-print", "test_data"])
        .fails_with_code(1)
        .stderr_contains("paths must precede expression: `test_data'")
        .stdout_is("");
    ucmd()
        .args(&["test_data", "-name", "a", "other", "-print"])
        .fails_with_code(1)
        .stderr_contains("paths must precede expression: `other'");
    ucmd()
        .args(&["test_data", "-print", "-"])
        .fails_with_code(1)
        .stderr_contains("paths must precede expression: `-'");
}

#[test]
fn find_printf_multibyte_char_after_directive() {
    ucmd()
        .args(&["./test_data/simple", "-maxdepth", "0", "-printf", "%€\\n"])
        .succeeds()
        .stderr_contains("find: warning: unrecognized format directive '%€'")
        .stdout_is("%€\n");
    ucmd()
        .args(&["./test_data/simple", "-maxdepth", "0", "-printf", "\\€\\n"])
        .succeeds()
        .stderr_contains("find: warning: unrecognized escape '\\€'")
        .stdout_is("\\€\n");
    ucmd()
        .args(&["./test_data/simple", "-maxdepth", "0", "-printf", "%A€"])
        .succeeds()
        .stdout_is("%€");
}

#[test]
fn find_printf_unknown_time_specifier() {
    // Conversions strftime does not know are printed as written, not rejected;
    // %T% is still strftime's literal %.
    ucmd()
        .args(&[
            "./test_data/simple",
            "-maxdepth",
            "0",
            "-printf",
            "%Tq|%Af|%CN|%TE|%T%\\n",
        ])
        .succeeds()
        .stdout_is("%q|%f|%N|%E|%\n");
}

#[test]
fn find_printf_time_directive_at_end() {
    ucmd()
        .args(&["./test_data/simple", "-maxdepth", "0", "-printf", "%T"])
        .succeeds()
        .stdout_is("%T")
        .stderr_contains("format directive `%T' should be followed by another character");
}

#[cfg(unix)]
#[test]
fn find_perm() {
    ucmd().args(&["-perm", "+rwx"]).succeeds();
    ucmd().args(&["-perm", "u+rwX"]).succeeds();
    ucmd().args(&["-perm", "u=g"]).succeeds();
}

#[cfg(unix)]
#[test]
fn find_perm_directory_symbolic_modes() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = Builder::new().prefix("find_perm_").tempdir().unwrap();
    for (name, mode, is_dir) in [
        ("d600", 0o600, true),
        ("d700", 0o700, true),
        ("f600", 0o600, false),
        ("f700", 0o700, false),
    ] {
        let path = temp_dir.path().join(name);
        if is_dir {
            fs::create_dir(&path).unwrap();
        } else {
            File::create(&path).unwrap();
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
    }

    for (pattern, expected) in [
        ("u=rwX", "d700\nf600\n"),
        ("-u+X", "d700\nf600\nf700\n"),
        ("/u+X", "d700\nf600\nf700\n"),
        ("u=rw", "d600\nf600\n"),
        ("700", "d700\nf700\n"),
    ] {
        ucmd()
            .current_dir(temp_dir.path())
            .args(&[
                "d600",
                "d700",
                "f600",
                "f700",
                "-maxdepth",
                "0",
                "-perm",
                pattern,
                "-print",
            ])
            .succeeds()
            .no_stderr()
            .stdout_is(expected);
    }
}

#[cfg(unix)]
#[test]
fn find_perm_plus_octal_is_rejected() {
    // GNU find rejects the deprecated `-perm +MODE` octal form; only symbolic
    // modes may follow a leading `+`.
    ucmd()
        .args(&["-perm", "+644"])
        .fails()
        .stderr_contains("invalid mode '+644'");
    ucmd()
        .args(&["-perm", "+0"])
        .fails()
        .stderr_contains("invalid mode '+0'");
}

#[cfg(unix)]
#[test]
fn find_perm_slash_zero_warns() {
    // GNU find warns that `-perm /000` matches everything (and still does).
    ucmd()
        .args(&["test_data/simple", "-maxdepth", "0", "-perm", "/000"])
        .succeeds()
        .stdout_is("test_data/simple\n")
        .stderr_contains(
            "warning: you have specified a mode pattern /000 (which is equivalent to /000)",
        );
    // Symbolic modes that clear every bit are the same pattern: GNU find
    // names the pattern as written.
    for pattern in ["/a-rwx", "/u="] {
        ucmd()
            .args(&["test_data/simple", "-maxdepth", "0", "-perm", pattern])
            .succeeds()
            .stdout_is("test_data/simple\n")
            .stderr_contains(format!(
                "warning: you have specified a mode pattern {pattern} (which is equivalent to /000)"
            ));
    }
    ucmd()
        .args(&["test_data/simple", "-maxdepth", "0", "-perm", "/222"])
        .succeeds()
        .no_stderr();
}

#[cfg(unix)]
#[test]
fn find_inum() {
    use std::os::unix::fs::MetadataExt;

    let inum = fs::metadata("test_data/simple/abbbc")
        .expect("metadata for abbbc")
        .ino()
        .to_string();

    ucmd()
        .args(&["test_data", "-inum", &inum])
        .succeeds()
        .no_stderr()
        .stdout_contains("abbbc");
}

#[cfg(not(unix))]
#[test]
fn find_inum() {
    ucmd()
        .args(&["test_data", "-inum", "1"])
        .fails()
        .stderr_contains("not available on this platform")
        .no_stdout();
}

/// Returns the first id from `start` for which `is_unmapped` holds.
#[cfg(unix)]
fn first_unmapped_id(start: u32, is_unmapped: impl Fn(u32) -> bool) -> u32 {
    (start..u32::MAX)
        .find(|&id| is_unmapped(id))
        .expect("an unmapped id")
}

/// Variables that `fakeroot` sets alongside `LD_PRELOAD`. `UCommand` clears
/// the environment and keeps only `LD_PRELOAD`, so without these `find` would
/// not reach the fakeroot daemon and would see the real owners.
#[cfg(unix)]
const FAKEROOT_ENV: [&str; 3] = ["FAKEROOTKEY", "FAKED_MODE", "LD_LIBRARY_PATH"];

/// Runs `find OPTION DIR TEST` and returns its output lines, sorted.
#[cfg(unix)]
fn sorted_find_output(option: &str, dir: &Path, test: &str) -> Vec<String> {
    let mut cmd = ucmd();
    for key in FAKEROOT_ENV {
        if let Some(value) = std::env::var_os(key) {
            cmd.env(key, value);
        }
    }
    let result = cmd.arg(option).arg(dir).arg(test).succeeds();
    let mut lines: Vec<String> = result.stdout_str().lines().map(String::from).collect();
    lines.sort();
    lines
}

#[cfg(unix)]
#[test]
fn find_nouser_nogroup_match_unowned_symlinks() {
    use nix::unistd::{Gid, Group, Uid, User};
    use std::os::unix::fs::lchown;

    // Giving a file an owner without a passwd/group entry needs root, real or
    // under `fakeroot` (as CI runs this test).
    if !Uid::effective().is_root() {
        return;
    }

    let unmapped_uid = first_unmapped_id(54321, |id| {
        matches!(User::from_uid(Uid::from_raw(id)), Ok(None))
    });
    let unmapped_gid = first_unmapped_id(54321, |id| {
        matches!(Group::from_gid(Gid::from_raw(id)), Ok(None))
    });

    let temp_dir = Builder::new().prefix("find_nouser_").tempdir().unwrap();
    let dir = temp_dir.path();
    // A link to a file with a known owner, and a dangling link, both unowned.
    File::create(dir.join("owned")).unwrap();
    symlink("owned", dir.join("orphan_link")).unwrap();
    symlink("missing", dir.join("dangling")).unwrap();
    for link in ["orphan_link", "dangling"] {
        lchown(dir.join(link), Some(unmapped_uid), Some(unmapped_gid)).unwrap();
    }

    let path_of = |name: &str| dir.join(name).to_string_lossy().into_owned();
    let both_links = vec![path_of("dangling"), path_of("orphan_link")];
    let dangling_only = vec![path_of("dangling")];

    for test in ["-nouser", "-nogroup"] {
        // Without following, the link's own owner counts.
        assert_eq!(sorted_find_output("-P", dir, test), both_links, "{test}");
        assert_eq!(sorted_find_output("-H", dir, test), both_links, "{test}");
        // With -L, the target's owner counts, except for a dangling link.
        assert_eq!(sorted_find_output("-L", dir, test), dangling_only, "{test}");
    }
}

#[cfg(unix)]
#[test]
fn find_links() {
    ucmd()
        .args(&["test_data", "-links", "1"])
        .succeeds()
        .no_stderr()
        .stdout_contains("abbbc");
}

#[cfg(not(unix))]
#[test]
fn find_links() {
    ucmd()
        .args(&["test_data", "-links", "1"])
        .fails()
        .stderr_contains("not available on this platform")
        .no_stdout();
}

#[test]
fn find_mount_xdev() {
    // Make sure that -mount/-xdev doesn't prune unexpectedly.
    ucmd()
        .args(&["test_data", "-mount"])
        .succeeds()
        .no_stderr()
        .stdout_contains("abbbc");

    ucmd()
        .args(&["test_data", "-xdev"])
        .succeeds()
        .no_stderr()
        .stdout_contains("abbbc");
}

#[test]
#[cfg(target_os = "linux")]
fn mount_skips_mount_points_but_xdev_does_not() {
    // Assumes /proc is mounted, as on any usual Linux system.
    let find_proc = |args: &[&str]| {
        ucmd()
            .args(args)
            .args(&["-maxdepth", "1", "-name", "proc"])
            .succeeds()
            .no_stderr()
            .stdout_str()
            .to_string()
    };

    assert_eq!(find_proc(&["/", "-xdev"]), "/proc\n");
    for args in [
        &["/", "-mount"][..],
        // -mount wins over -xdev in either order.
        &["/", "-mount", "-xdev"],
        &["/", "-xdev", "-mount"],
        &["/", "-depth", "-mount"],
        // The starting point's device counts even when it is not visited.
        &["/", "-mindepth", "1", "-mount"],
    ] {
        assert_eq!(find_proc(args), "", "{args:?}");
    }

    // Both are global options, so both warn when they follow a test.
    for option in ["-mount", "-xdev"] {
        ucmd()
            .args(&["test_data", "-warn", "-name", "none", option])
            .succeeds()
            .stderr_contains(format!("the global option {option} after"));
    }

    // Skipping a mount point does not skip its siblings.
    ucmd()
        .args(&["/", "-maxdepth", "1", "-sorted", "-mount", "-name", "usr"])
        .succeeds()
        .stdout_only("/usr\n");

    // A starting point is visited even when it is a mount point.
    ucmd()
        .args(&["/proc", "-maxdepth", "0", "-mount"])
        .succeeds()
        .stdout_only("/proc\n");

    // With -L, a link to a file on another device is skipped too.
    let temp_dir = Builder::new().prefix("find_mount").tempdir().unwrap();
    let link = temp_dir.path().join("link");
    symlink("/proc/version", &link).unwrap();
    let dir = temp_dir.path().to_str().unwrap();
    ucmd()
        .args(&[dir, "-mount", "-name", "link"])
        .succeeds()
        .stdout_only(format!("{}\n", link.display()));
    ucmd()
        .args(&["-L", dir, "-mount", "-name", "link"])
        .succeeds()
        .no_output();
}

#[test]
fn find_accessible() {
    ucmd()
        .args(&["test_data", "-readable"])
        .succeeds()
        .no_stderr()
        .stdout_contains("abbbc");

    ucmd()
        .args(&["test_data", "-writable"])
        .succeeds()
        .no_stderr()
        .stdout_contains("abbbc");

    #[cfg(unix)]
    ucmd()
        .args(&["test_data", "-executable"])
        .succeeds()
        .no_stderr()
        .stdout_does_not_contain("abbbc");
}

#[test]
fn find_time() {
    let args = ["1", "+1", "-1"];
    let exception_args = ["1%2", "1%2%3", "1a2", "1%2a", "abc", "-", "+", "%"];

    let tests = [
        "-atime",
        #[cfg(unix)]
        "-ctime",
        "-mtime",
    ];
    for flag in &tests {
        for arg in &args {
            ucmd()
                .args(&["./test_data/simple", flag, arg])
                .succeeds()
                .no_stderr();
        }

        for arg in &exception_args {
            ucmd().args(&[".", flag, arg]).fails().no_stdout();
        }
    }
}

#[test]
fn expression_empty_parentheses() {
    ucmd()
        .args(&["-true", "(", ")"])
        .fails()
        .stderr_contains("empty parentheses are not allowed")
        .no_stdout();
}

#[test]
#[cfg(unix)]
fn find_with_user_predicate() {
    // Considering the different test environments,
    // the test code can only use a specific default user to perform the test,
    // such as the root user on Linux.
    ucmd()
        .args(&["test_data", "-user", "root"])
        .succeeds()
        .no_stderr();

    ucmd()
        .args(&["test_data", "-user", ""])
        .fails()
        .stderr_contains("empty")
        .no_stdout();

    ucmd()
        .args(&["test_data", "-user", " "])
        .fails()
        .stderr_contains("invalid user name or UID argument to -user")
        .no_stdout();
}

#[test]
#[cfg(unix)]
fn find_with_user_and_group_numeric_id_leading_blanks() {
    use std::os::unix::fs::MetadataExt;

    let temp_dir = Builder::new().prefix("find_user_group_").tempdir().unwrap();
    let file_path = temp_dir.path().join("file");
    File::create(&file_path).unwrap();
    let meta = file_path.metadata().unwrap();
    let uid = meta.uid();
    let gid = meta.gid();
    let file_str = file_path.to_string_lossy().into_owned();
    let expected = format!("{file_str}\n");

    for (pred, id, error) in [
        ("-user", uid, "invalid user name or UID argument to -user"),
        (
            "-group",
            gid,
            "invalid group name or GID argument to -group",
        ),
    ] {
        for arg in [format!(" {id}"), format!("\t  {id}")] {
            ucmd()
                .args(&[file_str.as_str(), pred, arg.as_str()])
                .succeeds()
                .stdout_is(&expected)
                .no_stderr();
        }

        // Trailing blanks, blanks only, and negative numbers must still be rejected.
        for bad in [format!(" {id} "), " ".to_string(), " -1".to_string()] {
            ucmd()
                .args(&[file_str.as_str(), pred, bad.as_str()])
                .fails()
                .stderr_contains(format!("{error}: '{bad}'"))
                .no_stdout();
        }
    }
}

#[test]
fn find_with_nouser_predicate() {
    ucmd()
        .args(&["test_data", "-nouser"])
        .succeeds()
        .no_stdout()
        .no_stderr();
}

#[test]
#[cfg(unix)]
fn find_with_uid_predicate() {
    use std::os::unix::fs::MetadataExt;

    let uid = Path::new("./test_data")
        .metadata()
        .unwrap()
        .uid()
        .to_string();

    ucmd()
        .args(&["test_data", "-uid", &uid])
        .succeeds()
        .no_stderr();
}

#[test]
fn find_with_group_predicate() {
    // Considering the different test environments,
    // the test code can only use a specific default user group for the test,
    // such as the root user group on Linux.
    #[cfg(target_os = "linux")]
    ucmd()
        .args(&["test_data", "-group", "root"])
        .succeeds()
        .no_stderr();

    #[cfg(target_os = "macos")]
    ucmd()
        .args(&["test_data", "-group", "staff"])
        .succeeds()
        .no_stderr();

    ucmd()
        .args(&["test_data", "-group", ""])
        .fails()
        .stderr_contains("empty")
        .no_stdout();

    ucmd()
        .args(&["test_data", "-group", " "])
        .fails()
        .stderr_contains("invalid group name or GID argument to -group:")
        .no_stdout();
}

#[test]
fn find_with_nogroup_predicate() {
    ucmd()
        .args(&["test_data", "-nogroup"])
        .succeeds()
        .no_stdout()
        .no_stderr();
}

#[test]
#[cfg(unix)]
fn find_with_gid_predicate() {
    use std::os::unix::fs::MetadataExt;

    let gid = Path::new("./test_data")
        .metadata()
        .unwrap()
        .gid()
        .to_string();

    ucmd()
        .args(&["test_data", "-gid", &gid])
        .succeeds()
        .no_stderr();
}

#[test]
fn find_newer_xy() {
    let options = [
        "a",
        #[cfg(not(target_os = "linux"))]
        "B",
        #[cfg(unix)]
        "c",
        "m",
    ];

    for x in options {
        for y in options {
            let arg = &format!("-newer{x}{y}");
            ucmd()
                .args(&[
                    "./test_data/simple/subdir",
                    arg,
                    "./test_data/simple/subdir/ABBBC",
                ])
                .succeeds()
                .no_stderr();
        }
    }

    let args = [
        "-newerat",
        #[cfg(not(target_os = "linux"))]
        "-newerBt",
        #[cfg(unix)]
        "-newerct",
        "-newermt",
    ];
    let times = [
        "jan 01, 2000",
        "jan 01, 2000 00:00:00",
        "2000-01-01",
        "2000-01-01 00:00:00",
        "2000-01-01T00:00",
        "1 Jan 2000",
        "@946684800",
        "yesterday",
    ];

    for arg in args {
        for time in times {
            ucmd()
                .args(&["./test_data/simple/subdir", arg, time])
                .succeeds()
                .no_stderr();
        }

        ucmd()
            .args(&[".", arg, "invalid"])
            .fails()
            .stderr_only(format!(
                "{PROGRAM}: I cannot figure out how to interpret ‘invalid’ as a date or time\n"
            ));
    }

    #[cfg(target_os = "linux")]
    ucmd()
        .args(&[".", "-newerBt", "jan 01, 2000"])
        .fails()
        .stderr_only(format!(
            "{PROGRAM}: This system does not provide a way to find the birth time of a file.\n"
        ));
}

#[test]
#[cfg(unix)]
fn find_newer_uses_reference_time_selected_by_y() {
    use std::os::unix::fs::MetadataExt;

    let dir = Builder::new()
        .prefix("find_newer_reference_")
        .tempdir()
        .unwrap();
    let candidate = dir.path().join("candidate");
    let reference = dir.path().join("reference");
    File::create(&candidate).unwrap();
    File::create(&reference).unwrap();

    let candidate_time = filetime::FileTime::from_unix_time(946_684_802, 0);
    let reference_time = filetime::FileTime::from_unix_time(946_684_801, 0);
    filetime::set_file_times(&candidate, candidate_time, candidate_time).unwrap();
    filetime::set_file_times(&reference, reference_time, reference_time).unwrap();

    for (option, should_print) in [
        ("-newer", true),
        ("-anewer", true),
        ("-cnewer", true),
        ("-newerac", false),
        ("-newermc", false),
    ] {
        assert_newer_result(&candidate, option, &reference, should_print);
    }

    let reference_metadata = reference.metadata().unwrap();
    let after_reference_change = filetime::FileTime::from_unix_time(
        reference_metadata.ctime() + 10,
        reference_metadata.ctime_nsec() as u32,
    );
    filetime::set_file_times(&candidate, after_reference_change, after_reference_change).unwrap();
    assert_newer_result(&candidate, "-newermc", &reference, true);

    // Changing mtime does not make the candidate's ctime old.
    let old_mtime = filetime::FileTime::from_unix_time(631_152_000, 0);
    filetime::set_file_times(&candidate, old_mtime, old_mtime).unwrap();
    for option in ["-cnewer", "-newercm"] {
        assert_newer_result(&candidate, option, &reference, true);
    }
}

fn assert_newer_result(candidate: &Path, option: &str, reference: &Path, should_print: bool) {
    let printed = format!("{}\n", candidate.display());
    ucmd()
        .arg(candidate)
        .arg(option)
        .arg(reference)
        .arg("-print")
        .succeeds()
        .no_stderr()
        .stdout_only(if should_print { &printed } else { "" });
}

#[test]
fn find_newer_distinguishes_access_and_modification_times() {
    let dir = Builder::new()
        .prefix("find_newer_distinct_")
        .tempdir()
        .unwrap();
    let candidate = dir.path().join("candidate");
    let reference = dir.path().join("reference");
    File::create(&candidate).unwrap();
    File::create(&reference).unwrap();

    let base = 946_684_800;
    filetime::set_file_times(
        &candidate,
        filetime::FileTime::from_unix_time(base + 200, 0),
        filetime::FileTime::from_unix_time(base + 300, 0),
    )
    .unwrap();
    filetime::set_file_times(
        &reference,
        filetime::FileTime::from_unix_time(base + 350, 0),
        filetime::FileTime::from_unix_time(base + 100, 0),
    )
    .unwrap();

    for (option, should_print) in [
        ("-neweraa", false),
        ("-neweram", true),
        ("-newerma", false),
        ("-newermm", true),
    ] {
        assert_newer_result(&candidate, option, &reference, should_print);
    }

    filetime::set_file_times(
        &reference,
        filetime::FileTime::from_unix_time(base + 250, 0),
        filetime::FileTime::from_unix_time(base + 200, 0),
    )
    .unwrap();
    for (option, should_print) in [
        ("-neweram", false), // Equal timestamps do not match.
        ("-newermm", true),
    ] {
        assert_newer_result(&candidate, option, &reference, should_print);
    }
}

#[test]
#[cfg(unix)]
fn find_newer_reference_symlink_obeys_follow_mode() {
    let dir = Builder::new().prefix("find_newer_link_").tempdir().unwrap();
    let candidate = dir.path().join("candidate");
    let reference = dir.path().join("reference");
    let link = dir.path().join("link");
    File::create(&candidate).unwrap();
    File::create(&reference).unwrap();
    let candidate_time = filetime::FileTime::from_unix_time(946_684_802, 0);
    let reference_time = filetime::FileTime::from_unix_time(946_684_801, 0);
    let link_time = filetime::FileTime::from_unix_time(946_684_805, 0);
    filetime::set_file_times(&candidate, candidate_time, candidate_time).unwrap();
    filetime::set_file_times(&reference, reference_time, reference_time).unwrap();
    symlink(&reference, &link).unwrap();
    filetime::set_symlink_file_times(&link, link_time, link_time).unwrap();

    let printed = format!("{}\n", candidate.display());
    for (mode, should_print) in [("-P", false), ("-H", true), ("-L", true)] {
        ucmd()
            .arg(mode)
            .arg(&candidate)
            .arg("-newermm")
            .arg(&link)
            .arg("-print")
            .succeeds()
            .no_stderr()
            .stdout_only(if should_print { &printed } else { "" });
    }

    // -follow changes how references in later predicates are read, but it
    // cannot retroactively change a reference in an earlier predicate.
    ucmd()
        .arg(&candidate)
        .arg("-follow")
        .arg("-newermm")
        .arg(&link)
        .arg("-print")
        .succeeds()
        .no_stderr()
        .stdout_only(&printed);
    ucmd()
        .arg(&candidate)
        .arg("-newermm")
        .arg(&link)
        .arg("-follow")
        .arg("-print")
        .succeeds()
        .no_stderr()
        .no_stdout();

    // The target is gone, so every mode uses the link itself.
    fs::remove_file(&reference).unwrap();
    for (time, expected) in [(link_time, ""), (reference_time, printed.as_str())] {
        filetime::set_symlink_file_times(&link, time, time).unwrap();
        for mode in ["-P", "-H", "-L"] {
            ucmd()
                .arg(mode)
                .arg(&candidate)
                .arg("-newermm")
                .arg(&link)
                .arg("-print")
                .succeeds()
                .no_stderr()
                .stdout_only(expected);
        }
    }
}

#[test]
fn find_age_range() {
    let args = ["-amin", "-cmin", "-mmin"];
    let times = ["-60", "-120", "-240", "+60", "+120", "+240"];
    let time_strings = [
        "\"-60\"", "\"-120\"", "\"-240\"", "\"-60\"", "\"-120\"", "\"-240\"",
    ];

    for arg in args {
        for time in times {
            ucmd().args(&["test_data/simple", arg, time]).succeeds();
        }
    }

    for arg in args {
        for time_string in time_strings {
            ucmd()
                .args(&["test_data/simple", arg, time_string])
                .fails()
                .stderr_contains(format!(
                    "{PROGRAM}: Expected a decimal integer (with optional + or - prefix) argument to"
                ))
                .no_stdout();
        }
    }
}

#[test]
#[cfg(unix)]
fn find_fs() {
    use findutils::find::matchers::fs::get_file_system_type;
    use std::cell::RefCell;

    let path = Path::new("./test_data/simple/subdir");
    let empty_cache = RefCell::new(None);
    let target_fs_type = get_file_system_type(path, &empty_cache).unwrap();

    // match fs type
    ucmd()
        .args(&["./test_data/simple/subdir", "-fstype", &target_fs_type])
        .succeeds()
        .stdout_contains("./test_data/simple/subdir")
        .no_stderr();

    // not match fs type
    ucmd()
        .args(&[
            "./test_data/simple/subdir",
            "-fstype",
            format!("{} foo", target_fs_type).as_str(),
        ])
        .succeeds()
        .no_output();

    // not contain fstype text.
    ucmd()
        .args(&["./test_data/simple/subdir", "-fstype"])
        .fails()
        .no_stdout();

    // void fstype
    ucmd()
        .args(&["./test_data/simple/subdir", "-fstype", " "])
        .succeeds()
        .no_output();

    let path = Path::new("./test_data/links");
    let empty_cache = RefCell::new(None);
    let target_fs_type = get_file_system_type(path, &empty_cache).unwrap();

    // working with broken links
    ucmd()
        .args(&["./test_data/links", "-fstype", &target_fs_type])
        .succeeds()
        .stdout_contains("./test_data/links/link-missing")
        .no_stderr();
}

#[test]
fn find_newer_missing_reference_names_it() {
    for predicate in ["-newer", "-anewer", "-cnewer", "-newermc", "-samefile"] {
        let result = ucmd()
            .args(&["test_data/simple", predicate, "test_data/no_such_file"])
            .fails_with_code(1);
        result
            .no_stdout()
            .stderr_contains("find: 'test_data/no_such_file': ");
        #[cfg(unix)]
        result.stderr_is("find: 'test_data/no_such_file': No such file or directory\n");
    }
}

#[test]
fn find_output_file_error_names_it() {
    for action in [
        &["-fprint"][..],
        &["-fprint0"],
        &["-fls"],
        &["-fprintf", "%p\\n"],
    ] {
        let mut args = vec!["test_data/simple", action[0], "test_data/no_such_dir/out"];
        args.extend_from_slice(&action[1..]);
        ucmd()
            .args(&args)
            .fails_with_code(1)
            .stderr_contains("find: 'test_data/no_such_dir/out': ")
            .no_stdout();
    }
}

#[test]
fn find_samefile() {
    let temp_dir = Builder::new().prefix("find_samefile_").tempdir().unwrap();
    let temp_dir_path = temp_dir.path().to_str().unwrap();
    let test_file = temp_dir.path().join("abbbc");
    let hard_link = temp_dir.path().join("hard_link");
    fs::copy("test_data/links/abbbc", &test_file).unwrap();
    fs::hard_link(&test_file, &hard_link).unwrap();

    let test_file_str = test_file.to_str().unwrap();
    let hard_link_str = hard_link.to_str().unwrap();
    let not_exist = temp_dir.path().join("not-exist-file");
    let not_exist_str = not_exist.to_str().unwrap();

    ucmd()
        .args(&[test_file_str, "-samefile", hard_link_str])
        .succeeds()
        .stdout_contains(test_file_str)
        .no_stderr();

    // test . path
    ucmd()
        .args(&[temp_dir_path, "-samefile", temp_dir_path])
        .succeeds()
        .stdout_contains(temp_dir_path)
        .no_stderr();

    ucmd()
        .args(&[temp_dir_path, "-samefile", test_file_str])
        .succeeds()
        .stdout_contains(fix_up_slashes(test_file_str))
        .no_stderr();

    // test not exist file
    ucmd()
        .args(&[temp_dir_path, "-samefile", not_exist_str])
        .fails()
        .no_stdout()
        .stderr_contains("not-exist-file");
}

#[test]
fn find_noleaf() {
    ucmd()
        .args(&["test_data/simple/subdir", "-noleaf"])
        .succeeds()
        .stdout_contains("test_data/simple/subdir")
        .no_stderr();
}

#[test]
fn find_daystart() {
    ucmd()
        .args(&["./test_data/simple/subdir", "-daystart", "-mtime", "0"])
        .succeeds()
        .no_stderr();

    // twice -daystart should be matched
    ucmd()
        .args(&[
            "./test_data/simple/subdir",
            "-daystart",
            "-daystart",
            "-mtime",
            "1",
        ])
        .succeeds()
        .no_stderr();
}

#[test]
fn find_fprinter() {
    let temp_dir = Builder::new().prefix("find_fprinter_").tempdir().unwrap();
    let printer = ["fprint", "fprint0"];

    for p in &printer {
        let out_file = temp_dir.path().join(format!("find_{p}"));
        let out_file_str = out_file.to_str().unwrap();

        ucmd()
            .args(&["test_data/simple", format!("-{p}").as_str(), out_file_str])
            .succeeds()
            .no_output();

        // read test_data/find_fprint
        let mut f = File::open(&out_file).unwrap();
        let mut contents = String::new();
        f.read_to_string(&mut contents).unwrap();
        assert!(contents.contains("test_data/simple"));
    }
}

// APFS rejects non-UTF-8 filenames; printer unit tests cover raw bytes there.
#[cfg(all(unix, not(target_vendor = "apple")))]
#[rstest::rstest]
#[case::implicit(None, b'\n', false)]
#[case::print(Some("-print"), b'\n', false)]
#[case::print0(Some("-print0"), b'\0', false)]
#[case::fprint(Some("-fprint"), b'\n', true)]
#[case::fprint0(Some("-fprint0"), b'\0', true)]
fn find_print_preserves_non_utf8_filenames(
    #[case] action: Option<&str>,
    #[case] delimiter: u8,
    #[case] writes_file: bool,
) {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp_dir = Builder::new()
        .prefix("find_print_bytes_")
        .tempdir()
        .unwrap();
    fs::create_dir(temp_dir.path().join("d")).unwrap();
    // Byte-sorted names mix valid text with invalid UTF-8. The last two 'a'
    // names must stay distinct rather than both becoming "a\u{fffd}z".
    let paths: &[&[u8]] = &[
        b"d/ascii",
        b"d/a\x80",
        b"d/a\xef\xbf\xbdz",
        b"d/a\xffz",
        "d/caf\u{e9}".as_bytes(),
    ];
    let mut expected = Vec::new();
    for path in paths {
        File::create(temp_dir.path().join(OsStr::from_bytes(path))).unwrap();
        expected.extend_from_slice(path);
        expected.push(delimiter);
    }

    // Keep the arguments ASCII: invalid bytes come from directory entries.
    let mut cmd = ucmd();
    cmd.current_dir(temp_dir.path())
        .env("LC_ALL", "C")
        .args(&["d", "-sorted", "-type", "f"]);
    if let Some(action) = action {
        cmd.arg(action);
    }
    if writes_file {
        cmd.arg("out");
    }

    let result = cmd.succeeds();
    result.no_stderr();
    if writes_file {
        result.no_stdout();
        assert_eq!(fs::read(temp_dir.path().join("out")).unwrap(), expected);
    } else {
        result.stdout_is_bytes(&expected);
    }
}

// APFS rejects non-UTF-8 filenames; printf unit tests cover raw bytes there.
#[cfg(all(unix, not(target_vendor = "apple")))]
#[rstest::rstest]
#[case::printf(false)]
#[case::fprintf(true)]
fn find_printf_preserves_non_utf8_paths_and_symlink_targets(#[case] writes_file: bool) {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let temp_dir = Builder::new()
        .prefix("find_printf_bytes_")
        .tempdir()
        .unwrap();
    fs::create_dir(temp_dir.path().join("d")).unwrap();
    fs::create_dir(temp_dir.path().join(OsStr::from_bytes(b"d/dir\xfe"))).unwrap();
    File::create(temp_dir.path().join("d/ascii")).unwrap();
    File::create(
        temp_dir
            .path()
            .join(OsStr::from_bytes(b"d/dir\xfe/caf\xc3\xa9\x80")),
    )
    .unwrap();
    File::create(
        temp_dir
            .path()
            .join(OsStr::from_bytes(b"d/dir\xfe/file\xff")),
    )
    .unwrap();
    symlink(OsStr::from_bytes(b"t\xfdgt"), temp_dir.path().join("d/sym")).unwrap();

    let format = "%p|%P|%f|%h|%l|%5.2l|%.5f|%8f|\n";
    let mut cmd = ucmd();
    cmd.current_dir(temp_dir.path()).env("LC_ALL", "C").args(&[
        "d",
        "-sorted",
        "-mindepth",
        "1",
        "(",
        "-type",
        "f",
        "-o",
        "-type",
        "l",
        ")",
    ]);
    if writes_file {
        cmd.args(&["-fprintf", "out", format]);
    } else {
        cmd.args(&["-printf", format]);
    }

    let mut expected = Vec::new();
    for line in [
        b"d/ascii|ascii|ascii|d||     |ascii|   ascii|".as_slice(),
        b"d/dir\xfe/caf\xc3\xa9\x80|dir\xfe/caf\xc3\xa9\x80|caf\xc3\xa9\x80|d/dir\xfe||     |caf\xc3\xa9|  caf\xc3\xa9\x80|",
        b"d/dir\xfe/file\xff|dir\xfe/file\xff|file\xff|d/dir\xfe||     |file\xff|   file\xff|",
        b"d/sym|sym|sym|d|t\xfdgt|   t\xfd|sym|     sym|",
    ] {
        expected.extend_from_slice(line);
        expected.push(b'\n');
    }

    let result = cmd.succeeds();
    result.no_stderr();
    if writes_file {
        result.no_stdout();
        assert_eq!(fs::read(temp_dir.path().join("out")).unwrap(), expected);
    } else {
        result.stdout_is_bytes(&expected);
    }
}

#[test]
fn find_fprint_dev_stdout_writes_to_standard_output() {
    // A redirected stdout must not be truncated or overwritten by -fprint,
    // -fprint0, -fprintf and -fls writing to /dev/stdout.
    let temp_dir = Builder::new().prefix("find_dev_stdout").tempdir().unwrap();
    let out_path = temp_dir.path().join("out");
    fs::write(&out_path, "before\n").unwrap();
    let out = fs::OpenOptions::new().append(true).open(&out_path).unwrap();

    ucmd()
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("test_data/simple"))
        .args(&[
            "abbbc",
            "-print",
            "-fprint",
            "/dev/stdout",
            "-fprint0",
            "/dev/stdout",
            "-fprintf",
            "/dev/stdout",
            "%f\n",
            "-fls",
            "/dev/stdout",
        ])
        .set_stdout(out)
        .succeeds()
        .no_stderr();

    let contents = fs::read_to_string(&out_path).unwrap();
    let ls_line = contents
        .strip_prefix("before\nabbbc\nabbbc\nabbbc\0abbbc\n")
        .unwrap_or_else(|| panic!("{contents:?}"));
    assert_eq!(ls_line.lines().count(), 1, "{contents:?}");
    assert!(ls_line.ends_with(" abbbc\n"), "{contents:?}");
}

#[test]
fn find_fprint_dev_stderr_writes_to_standard_error() {
    // Error messages and -fprint /dev/stderr output must both end up in a
    // redirected stderr.
    let temp_dir = Builder::new().prefix("find_dev_stderr").tempdir().unwrap();
    let err_path = temp_dir.path().join("err");
    let err = File::create(&err_path).unwrap();

    ucmd()
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("test_data/simple"))
        .args(&["abbbc", "does_not_exist", "-fprint", "/dev/stderr"])
        .set_stderr(err)
        .fails_with_code(1)
        .no_stdout();

    let contents = fs::read_to_string(&err_path).unwrap();
    assert!(contents.starts_with("abbbc\n"), "{contents:?}");
    assert!(contents.contains("does_not_exist"), "{contents:?}");
}

#[test]
fn find_output_actions_share_same_file() {
    let temp_dir = Builder::new()
        .prefix("find_shared_output_")
        .tempdir()
        .unwrap();
    let search_path = temp_dir.path().join("search");
    fs::create_dir(&search_path).unwrap();
    let out_file = temp_dir.path().join("output");
    let search_path_str = search_path.to_str().unwrap();
    let out_file_str = out_file.to_str().unwrap();

    ucmd()
        .args(&[
            search_path_str,
            "-maxdepth",
            "0",
            "-fprintf",
            out_file_str,
            "%p\n",
            "-fprint0",
            out_file_str,
        ])
        .succeeds()
        .no_output();

    let expected = format!("{search_path_str}\n{search_path_str}\0").into_bytes();
    assert_eq!(fs::read(out_file).unwrap(), expected);
}

#[rstest::rstest]
#[case::fprint_same_path("-fprint", "output")]
#[case::fls_same_path("-fls", "output")]
#[case::dot_prefix("-fprint", "./output")]
#[case::through_parent("-fls", "search/../output")]
#[case::hard_link("-fprint", "alias")]
fn find_output_actions_share_file_under_other_names(
    #[case] first_action: &str,
    #[case] second_path: &str,
) {
    let temp_dir = Builder::new()
        .prefix("find_output_alias_")
        .tempdir()
        .unwrap();
    let out_file = temp_dir.path().join("output");
    fs::create_dir(temp_dir.path().join("search")).unwrap();
    File::create(&out_file).unwrap();
    fs::hard_link(&out_file, temp_dir.path().join("alias")).unwrap();

    ucmd()
        .current_dir(temp_dir.path())
        .args(&["search", "-maxdepth", "0", first_action, "output"])
        .args(&["-fprint", second_path])
        .succeeds()
        .no_output();

    let contents = fs::read_to_string(out_file).unwrap();
    let lines: Vec<_> = contents.lines().collect();
    assert_eq!(lines.len(), 2, "{contents:?}");
    assert!(lines[0].ends_with("search"), "{contents:?}");
    assert_eq!(lines[1], "search");
}

#[test]
fn find_follow() {
    ucmd()
        .args(&["test_data/links/link-f", "-follow"])
        .succeeds()
        .stdout_contains("test_data/links/link-f")
        .no_stderr();
}

/// Creates file and directory targets with valid and dangling links
/// for the `-lname`/`-ilname` and `%l` tests.
fn create_symlink_following_fixture(root: &Path) {
    File::create(root.join("file-target")).expect("create target file");
    fs::create_dir(root.join("dir-target")).expect("create target directory");
    #[cfg(unix)]
    {
        symlink("file-target", root.join("file-link")).expect("create file link");
        symlink("dir-target", root.join("dir-link")).expect("create directory link");
        symlink("missing-target", root.join("broken-link")).expect("create broken link");
    }
    #[cfg(windows)]
    {
        symlink_file("file-target", root.join("file-link")).expect("create file link");
        symlink_dir("dir-target", root.join("dir-link")).expect("create directory link");
        symlink_file("missing-target", root.join("broken-link")).expect("create broken link");
    }
}

// Expected outputs are ordered as [command-line roots, descendants].
#[rstest::rstest]
#[case::physical(&["-P"], &[], &[], ["broken-link\ndir-link\nfile-link\n"; 2])]
#[case::roots(&["-H"], &[], &[], ["broken-link\n", "broken-link\ndir-link\nfile-link\n"])]
#[case::logical(&["-L"], &[], &[], ["broken-link\n"; 2])]
#[case::combined_hl(&["-HL"], &[], &[], ["broken-link\n"; 2])]
#[case::combined_lh(&["-LH"], &[], &[], ["broken-link\n", "broken-link\ndir-link\nfile-link\n"])]
#[case::combined_hlp(&["-HLP"], &[], &[], ["broken-link\ndir-link\nfile-link\n"; 2])]
#[case::follow(&[], &["-follow"], &[], ["broken-link\n"; 2])]
#[case::trailing_follow(&[], &[], &["-follow"], ["broken-link\n"; 2])]
fn find_lname_respects_symlink_following(
    #[case] options: &[&str],
    #[case] before_predicate: &[&str],
    #[case] after_predicate: &[&str],
    #[case] expected: [&str; 2],
    #[values(false, true)] descendants: bool,
    #[values(("-lname", "*target"), ("-ilname", "*TARGET"))] predicate: (&str, &str),
) {
    let temp_dir = Builder::new()
        .prefix("find_lname_")
        .tempdir()
        .expect("create temp dir");
    let root = temp_dir.path();
    create_symlink_following_fixture(root);

    let mut command = ucmd();
    command.current_dir(root).env("LC_ALL", "C").args(options);
    if descendants {
        command.args(&[".", "-maxdepth", "1", "-sorted"]);
    } else {
        command.args(&[
            "broken-link",
            "dir-link",
            "file-link",
            "dir-target",
            "file-target",
            "-maxdepth",
            "0",
        ]);
    }
    command
        .args(before_predicate)
        .args(&[predicate.0, predicate.1])
        .args(after_predicate)
        .args(&["-printf", "%f\n"])
        .succeeds()
        .no_stderr()
        .stdout_only(expected[usize::from(descendants)]);
}

// Follow expectations are ordered as [command-line roots, descendants].
#[rstest::rstest]
#[case::physical(&["-P"], &[], &[], [false; 2])]
#[case::roots(&["-H"], &[], &[], [true, false])]
#[case::logical(&["-L"], &[], &[], [true; 2])]
#[case::follow(&[], &["-follow"], &[], [true; 2])]
#[case::trailing_follow(&[], &[], &["-follow"], [true; 2])]
fn find_printf_link_target_respects_symlink_following(
    #[case] options: &[&str],
    #[case] before_action: &[&str],
    #[case] after_action: &[&str],
    #[case] follows_links: [bool; 2],
    #[values(false, true)] descendants: bool,
) {
    let temp_dir = Builder::new()
        .prefix("find_printf_link_")
        .tempdir()
        .expect("create temp dir");
    let root = temp_dir.path().join("tree");
    let output = temp_dir.path().join("output");
    fs::create_dir(&root).expect("create test tree");
    create_symlink_following_fixture(&root);

    let mut command = ucmd();
    command.current_dir(&root).env("LC_ALL", "C").args(options);
    if descendants {
        command.args(&[".", "-mindepth", "1", "-maxdepth", "1", "-sorted"]);
    } else {
        command.args(&[
            "broken-link",
            "dir-link",
            "dir-target",
            "file-link",
            "file-target",
            "-maxdepth",
            "0",
        ]);
    }
    let expected = if follows_links[usize::from(descendants)] {
        "<missing-target>\n<>\n<>\n<>\n<>\n"
    } else {
        "<missing-target>\n<dir-target>\n<>\n<file-target>\n<>\n"
    };
    command
        .args(before_action)
        .args(&["-printf", "<%l>\n", "-fprintf"])
        .arg(&output)
        .arg("<%l>\n")
        .args(after_action)
        .succeeds()
        .no_stderr()
        .stdout_only(expected);
    assert_eq!(
        fs::read(output).expect("read -fprintf output"),
        expected.as_bytes()
    );
}

#[test]
fn find_fprintf() {
    let temp_dir = Builder::new().prefix("find_fprintf_").tempdir().unwrap();
    let out_file = temp_dir.path().join("find_fprintf");
    let out_file_str = out_file.to_str().unwrap();

    ucmd()
        .args(&["test_data/simple", "-fprintf", out_file_str, "%h %H %p %P"])
        .succeeds()
        .no_output();

    // read test_data/find_fprintf
    let mut f = File::open(&out_file).unwrap();
    let mut contents = String::new();
    f.read_to_string(&mut contents).unwrap();
    assert!(contents.contains("test_data/simple"));
}

#[test]
#[cfg(unix)]
fn find_printf_dirname_keeps_doubled_slash() {
    // %h is everything before the last slash, so %h/%f gives back %p.
    ucmd()
        .args(&[
            "test_data/simple//",
            "-sorted",
            "-mindepth",
            "1",
            "-printf",
            "%h|%f|%p\n",
        ])
        .succeeds()
        .stdout_only(
            "test_data/simple/|abbbc|test_data/simple//abbbc\n\
            test_data/simple/|subdir|test_data/simple//subdir\n\
            test_data/simple//subdir|ABBBC|test_data/simple//subdir/ABBBC\n",
        );

    ucmd()
        .args(&["test_data/simple//subdir//ABBBC", "-printf", "%h|%f\n"])
        .succeeds()
        .stdout_only("test_data/simple//subdir/|ABBBC\n");
}

#[test]
#[cfg(unix)]
fn find_printf_path_keeps_trailing_slash() {
    // %p should print a starting point exactly like -print does.
    ucmd()
        .args(&[
            "test_data/simple/",
            "-maxdepth",
            "0",
            "-printf",
            "%p\n",
            "-print",
        ])
        .succeeds()
        .stdout_only("test_data/simple/\ntest_data/simple/\n");

    ucmd()
        .args(&["test_data/simple//", "-name", "abbbc", "-printf", "%p|%P\n"])
        .succeeds()
        .stdout_only("test_data/simple//abbbc|abbbc\n");
}

#[test]
fn find_printf_keeps_each_starting_point_for_descendants() -> std::io::Result<()> {
    let temp_dir = Builder::new()
        .prefix("find_printf_starting_point_")
        .tempdir()?;
    let output = temp_dir.path().join("output");
    let format = "[%H] [%P]\n";
    let expected = "[subdir/] [ABBBC]\n[subdir/.] [ABBBC]\n";

    ucmd()
        .current_dir("test_data/simple")
        .args(&[
            "subdir/", "subdir/.", "-type", "f", "-printf", format, "-fprintf",
        ])
        .arg(&output)
        .arg(format)
        .succeeds()
        .stdout_only(expected);
    assert_eq!(fs::read(output)?, expected.as_bytes());
    Ok(())
}

#[test]
#[cfg(unix)]
fn find_printf_basename_keeps_spelling_of_starting_point() {
    ucmd()
        .args(&[
            "test_data/simple/subdir/",
            "test_data/simple/subdir/.",
            "./.",
            "///",
            ".//",
            "-maxdepth",
            "0",
            "-printf",
            "[%h] [%f]\n",
        ])
        .succeeds()
        .no_stderr()
        .stdout_is(
            "[test_data/simple] [subdir/]\n\
             [test_data/simple/subdir] [.]\n\
             [.] [.]\n\
             [//] [/]\n\
             [./] [./]\n",
        );

    // GNU cuts a one-character name followed by slashes at its last slash.
    let temp_dir = Builder::new().prefix("find_printf_h_").tempdir().unwrap();
    fs::create_dir(temp_dir.path().join("d")).unwrap();
    ucmd()
        .current_dir(temp_dir.path())
        .args(&[
            "d/",
            "d//",
            "//",
            "-maxdepth",
            "0",
            "-printf",
            "[%h] [%f]\n",
        ])
        .succeeds()
        .no_stderr()
        .stdout_is("[d] [d/]\n[d/] [d/]\n[/] [/]\n");

    // Entries below a starting point still print their own name.
    ucmd()
        .args(&["test_data/simple/", "-name", "abbbc", "-printf", "%f\n"])
        .succeeds()
        .stdout_only("abbbc\n");
}

#[test]
#[cfg(target_os = "linux")]
fn find_fprintf_reports_write_error() {
    let result = ucmd()
        .args(&[".", "-maxdepth", "0", "-fprintf", "/dev/full", "%p\n"])
        .fails();
    result.no_stdout();
    let stderr = result.stderr_str();

    assert!(stderr.contains("find:"));
    assert!(stderr.contains("/dev/full"));
    assert!(stderr.contains("No space left on device"));
    assert!(!stderr.contains("panicked"));
}

#[cfg(unix)]
#[test]
fn find_used() {
    let temp_dir = Builder::new().prefix("find_used").tempdir().unwrap();
    let file = temp_dir.path().join("f");
    File::create(&file).unwrap();
    // Setting the access time also sets the change time to now.
    let later = time::SystemTime::now() + time::Duration::from_secs(12 * 3600);
    filetime::set_file_atime(&file, later.into()).unwrap();
    let file = file.to_str().unwrap();

    for (arg, expected) in [("1", true), ("-1", true), ("+0", true), ("2", false)] {
        let out = if expected {
            format!("{file}\n")
        } else {
            String::new()
        };
        ucmd()
            .args(&[file, "-used", arg])
            .succeeds()
            .no_stderr()
            .stdout_only(out);
    }

    ucmd()
        .arg("-used")
        .fails()
        .stderr_contains("missing argument to `-used'");
    ucmd()
        .args(&["-used", "x"])
        .fails()
        .stderr_contains("argument to -used, but got `x'");
}

// A new file is accessed at the instant its status changed. GNU find counts
// that as the first day after the change.
#[cfg(unix)]
#[test]
fn find_used_new_file() {
    let temp_dir = Builder::new().prefix("find_used_new").tempdir().unwrap();
    let file = temp_dir.path().join("f");
    File::create(&file).unwrap();
    let meta = std::fs::metadata(&file).unwrap();
    {
        use std::os::unix::fs::MetadataExt;
        if (meta.atime(), meta.atime_nsec()) != (meta.ctime(), meta.ctime_nsec()) {
            return;
        }
    }
    let file = file.to_str().unwrap();

    for (arg, expected) in [
        ("1", true),
        ("-1", true),
        ("-2", true),
        ("0", false),
        ("-0", false),
        ("+0", false),
        ("2", false),
    ] {
        let out = if expected {
            format!("{file}\n")
        } else {
            String::new()
        };
        ucmd()
            .args(&[file, "-used", arg])
            .succeeds()
            .no_stderr()
            .stdout_only(out);
    }
}

#[test]
fn find_fprintf_missing_arguments() {
    // Regression test: `-fprintf` with no file/format argument must report a
    // missing-argument error instead of panicking (see issue #696).
    ucmd()
        .args(&["-fprintf"])
        .fails()
        .stderr_contains("missing argument to `-fprintf'");

    ucmd()
        .args(&["-fprintf", "/tmp/find_fprintf_out"])
        .fails()
        .stderr_contains("missing argument to `-fprintf'");
}

#[test]
fn find_ls() {
    ucmd()
        .args(&["./test_data/simple/subdir", "-ls"])
        .succeeds()
        .no_stderr();
}

#[test]
#[cfg(unix)] // -exec rm removes the file between the walk and -ls
fn find_ls_reports_entry_that_cannot_be_stat() {
    // -ls used to panic when the entry could no longer be stat'ed (here: a
    // file removed by an earlier predicate). GNU find prints one diagnostic
    // per entry, sets the exit status to 1 and carries on with the rest.
    let temp_dir = Builder::new().prefix("find_ls_gone_").tempdir().unwrap();
    let a = temp_dir.path().join("a");
    let b = temp_dir.path().join("b");
    File::create(&a).expect("create test file a");
    File::create(&b).expect("create test file b");
    ucmd()
        .arg(temp_dir.path())
        .args(&["-type", "f", "-exec", "rm", "{}", ";", "-ls"])
        .fails()
        .stderr_contains(format!(
            "find: '{}': No such file or directory",
            a.display()
        ))
        .stderr_contains(format!(
            "find: '{}': No such file or directory",
            b.display()
        ))
        .stdout_is("");
}

#[test]
#[cfg(unix)] // -exec rm removes the file between the walk and -ls
fn find_ls_silent_on_vanished_entry_with_ignore_readdir_race() {
    // The delete matcher already treats a file that vanished since the
    // directory read as ignorable under -ignore_readdir_race; -ls now does
    // the same. The starting point itself (depth 0) is never a race victim
    // and stays reported.
    let temp_dir = Builder::new().prefix("find_ls_race_").tempdir().unwrap();
    let a = temp_dir.path().join("a");
    File::create(&a).expect("create test file a");
    ucmd()
        .arg(temp_dir.path())
        .args(&[
            "-ignore_readdir_race",
            "-type",
            "f",
            "-exec",
            "rm",
            "{}",
            ";",
            "-ls",
        ])
        .succeeds()
        .stderr_is("")
        .stdout_is("");
}

#[test]
#[cfg(unix)] // the missing starting point only exists as a path
fn find_ls_reports_missing_start_point_with_ignore_readdir_race() {
    // A missing starting point is a stat failure at depth 0, not a race
    // against the directory read, so -ignore_readdir_race does not silence
    // it: the diagnostic names the start point, which the stat error itself
    // does not carry.
    let temp_dir = Builder::new().prefix("find_ls_start_").tempdir().unwrap();
    let missing = temp_dir.path().join("gone");
    ucmd()
        .arg(&missing)
        .arg("-ignore_readdir_race")
        .arg("-ls")
        .fails()
        .stderr_contains(format!(
            "find: '{}': No such file or directory",
            missing.display()
        ))
        .stdout_is("");
}

#[test]
#[cfg(unix)] // TZ only reliably selects the local time zone on unix
fn find_ls_uses_local_time() {
    let temp_dir = Builder::new().prefix("find_ls_time_").tempdir().unwrap();
    let file_path = temp_dir.path().join("stamped");
    File::create(&file_path).expect("create test file");
    // An hour ago, so the date column shows the time of day.
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
        - 3600;
    filetime::set_file_mtime(&file_path, filetime::FileTime::from_unix_time(secs, 0))
        .expect("set test file mtime");

    // POSIX TZ "UTC-5" is five hours east of UTC.
    let expected = jiff::Timestamp::from_second(secs)
        .unwrap()
        .to_zoned_datetime(jiff::tz::TimeZone::fixed(jiff::tz::offset(5)))
        .strftime("%b %e %H:%M")
        .to_string();
    let result = ucmd()
        .env("TZ", "UTC-5")
        .arg(&file_path)
        .arg("-ls")
        .succeeds();
    assert!(
        result.stdout_str().contains(&expected),
        "{} does not contain {expected}",
        result.stdout_str()
    );
}

#[test]
#[cfg(target_os = "linux")]
fn find_reports_stdout_write_error_once() {
    for actions in [
        &[][..],
        &["-print"],
        &["-print0"],
        &["-ls", "-ls"],
        &["-printf", "%p\n"],
        &["-printf", "%p\\0"],
        &["-printf", "%p "],
        &["-ls", "-printf", "%p\n"],
        &["-print", "-ls"],
        &["-print0", "-ls"],
    ] {
        let dev_full = fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap();
        ucmd()
            .arg("test_data/simple")
            .args(actions)
            .set_stdout(dev_full)
            .fails_with_code(1)
            .stderr_only("find: 'standard output': No space left on device\n");
    }
}

#[rstest::rstest]
#[case::exec(&["-exec", "touch", "{file}", ";"])]
#[case::exec_plus(&["-exec", "touch", "{file}", "{}", "+"])]
#[case::execdir_plus(&["-execdir", "touch", "{file}", "{}", "+"])]
#[cfg(unix)]
fn find_stops_when_stdout_pipe_is_closed(#[case] command: &[&str]) {
    let temp_dir = Builder::new().prefix("find_closed_pipe").tempdir().unwrap();
    let executed = temp_dir.path().join("executed");
    let command: Vec<String> = command
        .iter()
        .map(|arg| arg.replace("{file}", executed.to_str().unwrap()))
        .collect();
    for action in [&["-print"][..], &["-ls"], &["-printf", "%p\n"]] {
        let (reader, writer) = std::io::pipe().unwrap();
        drop(reader);
        ucmd()
            .arg("test_data/simple")
            .args(action)
            .args(&command)
            .set_stdout(writer)
            .run()
            .no_stderr();
        assert!(!executed.exists(), "{action:?}");
    }
}

#[test]
#[cfg(unix)]
fn find_stops_at_walk_error_when_stdout_pipe_is_closed() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    ucmd()
        .args(&["test_data/simple", "missing1", "missing2"])
        .set_stdout(writer)
        .fails_with_code(1)
        .stderr_is(format!(
            "{PROGRAM}: 'missing1': No such file or directory\n"
        ));
}

/// The write that fails is larger than the output buffer, which it leaves empty.
#[rstest::rstest]
#[case::exec_plus("-exec")]
#[case::execdir_plus("-execdir")]
#[cfg(unix)]
fn find_skips_pending_batch_after_large_write_to_closed_pipe(#[case] action: &str) {
    let temp_dir = Builder::new().prefix("find_closed_pipe").tempdir().unwrap();
    let executed = temp_dir.path().join("executed");
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    ucmd()
        .args(&["test_data/simple", "-maxdepth", "0"])
        .args(&[action, "touch", executed.to_str().unwrap(), "{}", "+"])
        .args(&["-printf", &"y".repeat(100_000)])
        .set_stdout(writer)
        .run()
        .no_stderr();
    assert!(!executed.exists());
}

#[test]
#[cfg(unix)]
fn find_skips_next_starting_point_when_pending_batch_finds_closed_pipe() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    ucmd()
        .args(&["test_data/simple", "missing", "-maxdepth", "0", "-print"])
        .args(&["-exec", "echo", "{}", "+"])
        .set_stdout(writer)
        .succeeds()
        .no_stderr();
}

#[test]
#[cfg(unix)]
fn find_runs_pending_batch_after_quit() {
    ucmd()
        .args(&["test_data/simple", "-maxdepth", "0", "-print"])
        .args(&["-exec", "echo", "batch", "{}", "+", "-quit"])
        .succeeds()
        .stdout_only("test_data/simple\nbatch test_data/simple\n");
}

#[rstest::rstest]
#[case::exec(&["-name", "b", "-exec", "echo", "ran", ";"], "ran\n")]
#[case::exec_plus(&["-name", "b", "-exec", "echo", "ran", "{}", "+"], "ran b\n")]
#[case::delete(&["-name", "b", "-delete"], "Failed to delete")]
#[case::printf(&["-printf", "%.3000000000p"], "find: 'standard output': Value too large")]
#[case::ok(&["-ok", "echo", "{}", ";"], "< echo ... b > ? ")]
#[case::vanished(&["-exec", "rm", "-r", "{}", ";", "-print", "-size", "1"], "b\nError getting file size")]
#[cfg_attr(target_os = "linux", case::other_file(&["-fprintf", "/dev/full", "x"], "find: /dev/full: "))]
#[cfg(unix)]
fn find_output_comes_before_other_writers(#[case] action: &[&str], #[case] expected: &str) {
    use std::io::Read;

    let temp_dir = Builder::new().prefix("find_order").tempdir().unwrap();
    fs::create_dir_all(temp_dir.path().join("b/inside")).unwrap();
    let (mut reader, writer) = std::io::pipe().unwrap();
    // stdout and stderr share one pipe, like `find ... 2>&1 | cat`.
    ucmd()
        .current_dir(temp_dir.path())
        .args(&["b", "-maxdepth", "0", "-print"])
        .args(action)
        .pipe_in("n\n")
        .ignore_stdin_write_error()
        .set_stdout(writer.try_clone().unwrap())
        .set_stderr(writer)
        .run();
    let mut output = String::new();
    reader.read_to_string(&mut output).unwrap();
    assert!(output.starts_with(&format!("b\n{expected}")), "{output:?}");
}

#[rstest::rstest]
#[case::empty(&["-maxdepth", "0", "-print", "-empty"])]
#[case::walk(&["-print"])]
#[cfg(unix)]
fn find_output_comes_before_unreadable_directory_error(#[case] args: &[&str]) {
    use std::io::Read;

    with_unreadable_dir("find_order_", "closed", |root| {
        let (mut reader, writer) = std::io::pipe().unwrap();
        ucmd()
            .current_dir(root)
            .arg("closed")
            .args(args)
            .set_stdout(writer.try_clone().unwrap())
            .set_stderr(writer)
            .run();
        let mut output = String::new();
        reader.read_to_string(&mut output).unwrap();
        let expected = format!("closed\n{PROGRAM}: 'closed': Permission denied\n");
        assert_eq!(output, expected);
    });
}

#[test]
#[cfg(unix)]
fn find_ls_shows_file_type_and_special_bits() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = Builder::new().prefix("find_ls_modes").tempdir().unwrap();
    let file = temp_dir.path().join("setuid");
    File::create(&file).unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o4755)).unwrap();
    symlink("setuid", temp_dir.path().join("link")).unwrap();
    let sticky = temp_dir.path().join("sticky");
    fs::create_dir(&sticky).unwrap();
    fs::set_permissions(&sticky, fs::Permissions::from_mode(0o1777)).unwrap();

    ucmd()
        .args(&[temp_dir.path().to_str().unwrap(), "-ls"])
        .succeeds()
        .stdout_contains(" -rwsr-xr-x ")
        .stdout_contains(" lrwx")
        .stdout_contains(" drwxrwxrwt ");
}

#[test]
#[cfg(unix)]
fn find_ls_shows_allocated_blocks_and_link_target() {
    use std::os::unix::fs::MetadataExt;

    let temp_dir = Builder::new().prefix("find_ls_blocks").tempdir().unwrap();
    let file = temp_dir.path().join("sparse");
    File::create(&file)
        .unwrap()
        .set_len(10 * 1024 * 1024)
        .unwrap();
    symlink("sparse", temp_dir.path().join("link")).unwrap();

    // the 1 KiB blocks actually allocated, not the size rounded up
    let blocks = fs::metadata(&file).unwrap().blocks().div_ceil(2);
    let result = ucmd().args(&[file.to_str().unwrap(), "-ls"]).succeeds();
    let fields: Vec<&str> = result.stdout_str().split_whitespace().collect();
    assert_eq!(fields[1], blocks.to_string());

    ucmd()
        .args(&[temp_dir.path().join("link").to_str().unwrap(), "-ls"])
        .succeeds()
        .stdout_contains(" -> sparse\n");
}

#[test]
#[cfg(unix)]
fn find_ls_inode_column_is_right_aligned() {
    use std::os::unix::fs::MetadataExt;

    let temp_dir = Builder::new().prefix("find_ls_inode").tempdir().unwrap();
    let file = temp_dir.path().join("plain");
    File::create(&file).unwrap();

    let metadata = fs::metadata(&file).unwrap();
    // the inode number fills 9 columns, right-aligned, and starts the line
    let expected = format!(
        "{:>9} {:>6} ",
        metadata.ino(),
        metadata.blocks().div_ceil(2)
    );

    let result = ucmd().args(&[file.to_str().unwrap(), "-ls"]).succeeds();
    assert!(
        result.stdout_str().starts_with(&expected),
        "{:?} does not start with {expected:?}",
        result.stdout_str()
    );
}

#[test]
#[cfg(unix)]
fn find_ls_shows_device_numbers() {
    use std::os::unix::fs::MetadataExt;
    use uucore::libc::{dev_t, major, minor};

    let rdev = fs::metadata("/dev/null").unwrap().rdev() as dev_t;
    let expected = format!(" {:>3}, {:>3} ", major(rdev), minor(rdev));

    ucmd()
        .args(&["/dev/null", "-ls"])
        .succeeds()
        .stdout_contains(expected);
}

// /dev/null is character device 1,3 on Linux; check the literal GNU layout.
#[test]
#[cfg(target_os = "linux")]
fn find_ls_shows_dev_null_major_minor() {
    ucmd()
        .args(&["/dev/null", "-ls"])
        .succeeds()
        .stdout_contains("  1,   3 ");
}

// Regression test for uutils/findutils#717: `-ls` used to abort (exit 101) when
// a file's owning uid/gid had no passwd/group entry; it must fall back to the
// numeric id like GNU find. Creating such a file needs privilege to chown to an
// unmapped id, so skip when that isn't available (e.g. non-root CI).
#[test]
#[cfg(unix)]
fn find_ls_unmapped_owner_renders_numeric_id() {
    use nix::unistd::{chown, Gid, Uid};

    let temp_dir = Builder::new().prefix("find_ls_unmapped").tempdir().unwrap();
    let file = temp_dir.path().join("orphan");
    File::create(&file).unwrap();

    // A uid/gid essentially never present in /etc/passwd or /etc/group.
    let unmapped = 4_000_000_000u32;
    if chown(
        &file,
        Some(Uid::from_raw(unmapped)),
        Some(Gid::from_raw(unmapped)),
    )
    .is_err()
    {
        return;
    }

    ucmd()
        .args(&[file.to_str().unwrap(), "-ls"])
        .succeeds()
        .stdout_contains(unmapped.to_string());
}

#[test]
fn find_ls_shows_year_for_old_files() {
    let temp_dir = Builder::new().prefix("find_ls_old_").tempdir().unwrap();
    let path = temp_dir.path().join("old");
    File::create(&path).unwrap();
    // 2020-06-15 12:00:00 UTC
    let mtime = filetime::FileTime::from_unix_time(1_592_222_400, 0);
    filetime::set_file_mtime(&path, mtime).unwrap();

    ucmd()
        .arg(path.to_str().unwrap())
        .arg("-ls")
        .succeeds()
        .no_stderr()
        .stdout_contains(" Jun 15  2020 ");
}

#[test]
#[cfg(unix)]
fn find_slashes() {
    ucmd()
        .args(&["///", "-maxdepth", "0", "-name", "/"])
        .succeeds()
        .no_stderr();
}

// -ok / -okdir integration tests
//
// These tests use pipe_in() to supply the user's response.  Because pipe_in()
// makes stdin a pipe, std::io::stdin().is_terminal() returns false inside the
// find subprocess, so StandardDependencies::confirm reads from stdin directly
// instead of opening /dev/tty.  No special environment variable is needed.

#[test]
fn find_ok_yes_runs_command() {
    // When the user answers "y", -ok should run the command and print output.
    ucmd()
        .args(&[
            "test_data/simple",
            "-maxdepth",
            "1",
            "-name",
            "abbbc",
            "-ok",
            "echo",
            "{}",
            ";",
        ])
        // Pipe the affirmative response for the single file found.
        .pipe_in("y\n")
        .succeeds()
        .stderr_contains("< echo") // prompt appeared
        .stdout_contains("abbbc"); // echo ran
}

#[test]
fn find_ok_no_skips_command() {
    // When the user answers "n", -ok should not run the command.
    // The expression is false so no output is produced, but find exits 0.
    ucmd()
        .args(&[
            "test_data/simple",
            "-maxdepth",
            "1",
            "-name",
            "abbbc",
            "-ok",
            "echo",
            "{}",
            ";",
        ])
        .pipe_in("n\n")
        .succeeds()
        .stderr_contains("< echo") // prompt still appeared
        .no_stdout(); // but echo was not run
}

#[test]
fn find_ok_prompt_format() {
    // The prompt should follow GNU find's "< executable args... >? " format.
    ucmd()
        .args(&[
            "test_data/simple",
            "-maxdepth",
            "1",
            "-name",
            "abbbc",
            "-ok",
            "echo",
            "{}",
            ";",
        ])
        .pipe_in("n\n")
        .succeeds()
        .stderr_contains(format!(
            "< echo ... {} > ? ",
            Path::new("test_data/simple")
                .join("abbbc")
                .to_string_lossy()
        ));
}

#[test]
fn find_ok_empty_response_declines() {
    // An empty line (just Enter) should be treated as decline.
    ucmd()
        .args(&[
            "test_data/simple",
            "-maxdepth",
            "1",
            "-name",
            "abbbc",
            "-ok",
            "echo",
            "{}",
            ";",
        ])
        .pipe_in("\n")
        .succeeds()
        .no_stdout();
}

#[test]
fn find_ok_accepts_y_variants() {
    // "Y", "yes", and " y" (leading whitespace) should all be accepted.
    for response in &["Y\n", "yes\n", " y\n"] {
        ucmd()
            .args(&[
                "test_data/simple",
                "-maxdepth",
                "1",
                "-name",
                "abbbc",
                "-ok",
                "echo",
                "{}",
                ";",
            ])
            .pipe_in(*response)
            .succeeds()
            .stdout_contains("abbbc");
    }
}

#[test]
fn find_okdir_yes_runs_command() {
    // -okdir should run the command in the file's parent directory.
    ucmd()
        .args(&[
            "test_data/simple",
            "-maxdepth",
            "1",
            "-name",
            "abbbc",
            "-okdir",
            "echo",
            "{}",
            ";",
        ])
        .pipe_in("y\n")
        .succeeds()
        .stderr_contains("< echo")
        .stdout_contains(fix_up_slashes("./abbbc"));
}

#[test]
fn find_ok_missing_semicolon() {
    // -ok without a closing ';' should be an error (just like -exec).
    ucmd()
        .args(&["test_data/simple", "-ok", "echo", "{}"])
        .pipe_in("")
        .fails()
        .stderr_contains("missing argument to `-ok'")
        .no_stdout();
}

#[test]
fn version_write_error_is_handled() {
    use std::cell::RefCell;

    struct BrokenWriter;
    impl std::io::Write for BrokenWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from_raw_os_error(28))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::from_raw_os_error(28))
        }
    }

    struct BrokenDependencies {
        output: RefCell<BrokenWriter>,
    }

    impl BrokenDependencies {
        fn new() -> Self {
            Self {
                output: RefCell::new(BrokenWriter),
            }
        }
    }

    impl findutils::find::Dependencies for BrokenDependencies {
        fn get_output(&self) -> &RefCell<dyn Write> {
            &self.output
        }

        fn now(&self) -> time::SystemTime {
            time::SystemTime::now()
        }

        fn confirm(&self, _prompt: &str) -> bool {
            false
        }
    }

    let deps = BrokenDependencies::new();
    let rc = findutils::find::find_main(&["find", "--version"], &deps);
    assert_eq!(rc, 1);
}

#[test]
fn print_write_error_is_reported_not_swallowed() {
    // Regression test: a write/flush failure other than a broken pipe
    // (e.g. a full disk) must be reported with a nonzero exit code,
    // not silently ignored or turned into a panic.
    use std::cell::RefCell;

    struct BrokenWriter;
    impl std::io::Write for BrokenWriter {
        fn write(&mut self, _buf: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::from_raw_os_error(28)) // ENOSPC
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::from_raw_os_error(28))
        }
    }

    struct BrokenDependencies {
        output: RefCell<BrokenWriter>,
    }

    impl BrokenDependencies {
        fn new() -> Self {
            Self {
                output: RefCell::new(BrokenWriter),
            }
        }
    }

    impl findutils::find::Dependencies for BrokenDependencies {
        fn get_output(&self) -> &RefCell<dyn Write> {
            &self.output
        }

        fn now(&self) -> time::SystemTime {
            time::SystemTime::now()
        }

        fn confirm(&self, _prompt: &str) -> bool {
            false
        }
    }

    let deps = BrokenDependencies::new();
    let rc = findutils::find::find_main(&["find", "test_data/simple", "-maxdepth", "0"], &deps);
    assert_eq!(rc, 1);
}

#[test]
fn find_exits_cleanly_on_broken_pipe() {
    // Regression test: `find | head` must exit cleanly instead of
    // panicking when the reader closes its end of the pipe early. (See issue#801)
    use std::io::Read;
    use std::process::{Command, Stdio};

    let mut child = Command::new(env!("CARGO_BIN_EXE_find"))
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .arg(".")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    // Drop the read end without reading, so `find`'s writes fail with
    // EPIPE once it produces more output than the pipe buffer holds.
    drop(child.stdout.take());

    let status = child.wait().unwrap();
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();

    assert!(
        status.success(),
        "find should exit cleanly on a broken pipe instead of panicking, \
         got status {status:?}, stderr: {stderr}"
    );
    assert!(
        !stderr.contains("panicked"),
        "find panicked instead of exiting cleanly on a broken pipe:\n{stderr}"
    );
}

// GNU find emits a warning when a -name/-iname pattern contains a directory
// separator (it matches basenames only, so the pattern can never match) and
// when a -path/-wholename pattern ends with '/'. find should warn on stderr
// but still exit successfully. See issue #783.
#[test]
fn name_pattern_with_separator_warns() {
    ucmd()
        .args(&["-warn", "-name", "a/b"])
        .succeeds()
        .stderr_contains("'-name' matches against basenames only")
        .stderr_contains("directory separator ('/')")
        .stderr_contains("Did you mean '-wholename'?");

    ucmd()
        .args(&["-warn", "-iname", "a/b"])
        .succeeds()
        .stderr_contains("'-iname' matches against basenames only");

    // Standard input is not a terminal here, so there is no warning by default.
    ucmd().args(&["-name", "a/b"]).succeeds().no_output();
    ucmd()
        .args(&["-warn", "-nowarn", "-name", "a/b"])
        .succeeds()
        .no_output();
}

#[test]
fn path_pattern_ending_with_separator_warns() {
    ucmd()
        .args(&["-path", "a/"])
        .succeeds()
        .stderr_contains("-path a/ will not match anything because it ends with /.");

    ucmd()
        .args(&["-wholename", "a/"])
        .succeeds()
        .stderr_contains("-wholename a/ will not match anything because it ends with /.");

    ucmd()
        .args(&["-ipath", "a/"])
        .succeeds()
        .stderr_contains("-ipath a/ will not match anything because it ends with /.");
}

/// The parser's warnings start with the name `find` was run as.
#[cfg(unix)]
#[rstest::rstest]
#[case::global_option(&["-warn", "-type", "d", "-maxdepth", "0"], "you have specified the global option -maxdepth")]
#[case::dash_operator(&["-(", "-type", "d", "-)"], "operator '-('")]
#[case::slash_in_name(&["-warn", "-name", "up/down"], "'-name' matches against basenames only")]
#[case::trailing_slash(&["-path", "up/"], "-path up/ will not match anything")]
fn parser_warnings_use_invoked_name(#[case] expression: &[&str], #[case] warning: &str) {
    let temp_dir = Builder::new().prefix("renamed_find").tempdir().unwrap();
    let renamed = temp_dir.path().join("seek");
    symlink(env!("CARGO_BIN_EXE_find"), &renamed).unwrap();

    TestScenario::new("find")
        .cmd(&renamed)
        .current_dir(temp_dir.path())
        .args(expression)
        .succeeds()
        .stderr_contains(format!("seek: warning: {warning}"))
        .stderr_does_not_contain("find: ");
}

#[test]
fn name_pattern_without_separator_does_not_warn() {
    ucmd()
        .args(&["-warn", "-name", "a.txt"])
        .succeeds()
        .no_stderr();
    ucmd()
        .args(&["-warn", "-path", "a.txt"])
        .succeeds()
        .no_stderr();
    ucmd()
        .args(&["-warn", "-wholename", "a.txt"])
        .succeeds()
        .no_stderr();
}

// A pattern made up only of '/' (e.g. `-name /` or `-path /`) is a legitimate
// way to match the root entry, so it must NOT trigger the separator warning
// (GNU itself gets this wrong — bug #62227). Covers the existing `find_slashes`
// behavior. Unix-only: `///` and `/` as starting points are root paths on Unix;
// on Windows `///` is not a valid path (os error 161), so the case is exercised
// only on Unix, matching the `find_slashes` test above.
#[test]
#[cfg(unix)]
fn all_slash_pattern_does_not_warn() {
    ucmd()
        .args(&["///", "-warn", "-maxdepth", "0", "-name", "/"])
        .succeeds()
        .no_stderr();
    ucmd()
        .args(&["/", "-maxdepth", "0", "-path", "/"])
        .succeeds()
        .no_stderr();
}

#[test]
#[cfg(unix)]
fn exec_reports_a_command_it_cannot_run_like_gnu() {
    for action in ["-exec", "-execdir"] {
        // -exec ... ; is false for the file, but find still exits with 0.
        ucmd()
            .args(&[
                "./test_data/simple/abbbc",
                action,
                "xyz.nonexistentCommand",
                ";",
            ])
            .succeeds()
            .no_stdout()
            .stderr_is("find: 'xyz.nonexistentCommand': No such file or directory\n");
        ucmd()
            .args(&[
                "./test_data/simple/abbbc",
                action,
                "xyz.nonexistentCommand",
                "{}",
                "+",
            ])
            .fails_with_code(1)
            .no_stdout()
            .stderr_is("find: 'xyz.nonexistentCommand': No such file or directory\n");
    }
}

#[test]
#[cfg(unix)]
fn missing_starting_point_is_named_without_os_error() {
    ucmd()
        .args(&["./test_data/simple/abbbc", "xyz.nonexistentDir"])
        .fails()
        .stdout_is("./test_data/simple/abbbc\n")
        .stderr_is("find: 'xyz.nonexistentDir': No such file or directory\n");
}

#[test]
fn find_leading_close_paren_needs_expression() {
    for extra in [&[][..], &["-print"][..]] {
        ucmd()
            .args(&["-files0-from", "-", ")"])
            .args(extra)
            .pipe_in("")
            .fails_with_code(1)
            .no_stdout()
            .stderr_contains("expected expression before closing parentheses");
    }

    ucmd()
        .args(&["-files0-from", "-", "-files0-from", "-", ")"])
        .pipe_in("")
        .fails_with_code(1)
        .stderr_contains("expected expression before closing parentheses");

    for before in [&["-true"][..], &["-maxdepth", "1"][..], &["-depth"][..]] {
        ucmd()
            .args(&["-files0-from", "-"])
            .args(before)
            .arg(")")
            .pipe_in("")
            .fails_with_code(1)
            .stderr_contains("you have too many ')'");
    }

    ucmd()
        .args(&["./test_data/simple", "-true", ")"])
        .fails_with_code(1)
        .stderr_contains("you have too many ')'");
}

#[test]
fn find_debug_option() {
    ucmd()
        .arg("-D")
        .fails_with_code(1)
        .no_stdout()
        .stderr_contains("Missing argument after the -D option");

    ucmd()
        .args(&["-D", "", "./test_data/simple/abbbc"])
        .fails_with_code(1)
        .no_stdout()
        .stderr_contains("Empty argument to the -D option");

    for flags in ["search", "tree,stat", "exec,,all"] {
        ucmd()
            .args(&["-D", flags, "./test_data/simple/abbbc", "-maxdepth", "0"])
            .succeeds()
            .no_stderr()
            .stdout_is("./test_data/simple/abbbc\n");
    }

    ucmd()
        .args(&[
            "-L",
            "-D",
            "bogus",
            "./test_data/simple/abbbc",
            "-maxdepth",
            "0",
        ])
        .succeeds()
        .stdout_is("./test_data/simple/abbbc\n")
        .stderr_is("find: Ignoring unrecognised debug flag 'bogus'\n");

    // `-D help` lists the flags and searches nothing.
    ucmd()
        .args(&["-D", "help,tree", "./test_data/simple"])
        .succeeds()
        .no_stderr()
        .stdout_contains("Valid arguments for -D:\n")
        .stdout_contains("tree       Display the expression tree\n")
        .stdout_does_not_contain("./test_data");

    // Help is printed as soon as `-D` is parsed, so a later unknown
    // option is not an error.
    ucmd()
        .args(&["-D", "help", "-bogus"])
        .succeeds()
        .no_stderr()
        .stdout_contains("Valid arguments for -D:\n")
        .stdout_does_not_contain("bogus");
}

#[test]
fn find_help_and_version_are_not_hidden_by_a_later_error() {
    // GNU find prints -help and -version as soon as it parses them, before the
    // checks that need the whole command line.
    for (option, expected) in [
        ("-help", "Usage: find".to_string()),
        ("--help", "Usage: find".to_string()),
        ("-version", format!("find {}", env!("CARGO_PKG_VERSION"))),
        ("--version", format!("find {}", env!("CARGO_PKG_VERSION"))),
    ] {
        for args in [
            vec!["/definitely/not/here", "-prune", "-delete", option],
            vec!["-files0-from", "/definitely/not/here", option],
            vec![".", "-files0-from", "missing", option],
        ] {
            ucmd()
                .args(&args)
                .succeeds()
                .no_stderr()
                .stdout_contains(&expected);
        }
    }
    // An error before -help still wins, as in GNU find.
    ucmd()
        .args(&["-bogus", "-help"])
        .fails_with_code(1)
        .no_stdout()
        .stderr_contains("unknown predicate");
    // The -prune/-delete conflict is still reported without -help/-version.
    ucmd()
        .args(&["/definitely/not/here", "-prune", "-delete"])
        .fails_with_code(1)
        .no_stdout()
        .stderr_contains("The -delete action automatically turns on -depth");
}

/// Creates `depth` nested directories named `name`, each with an empty file,
/// a link to it and a dangling one, and returns the last one. The path may get longer than
/// what the system calls take.
#[cfg(unix)]
fn create_nested_dirs(root: &Path, name: &str, depth: usize) -> walkdir::cursor::Dir {
    let mut dir = walkdir::cursor::Dir::open(root).unwrap();
    for _ in 0..depth {
        dir.create_dir(name).unwrap();
        dir = dir.open_dir(name).unwrap();
        rustix::fs::symlinkat("leaf", &dir, "link").unwrap();
        rustix::fs::symlinkat("nowhere", &dir, "dangling").unwrap();
        let mut options = walkdir::OpenOptions::new();
        dir.open_file_with("leaf", options.write(true).create(true))
            .unwrap();
    }
    dir
}

#[rstest::rstest]
#[case::name(&["-name", "leaf"], 20)]
#[case::metadata(&["-links", "1", "-type", "f"], 20)]
#[case::empty(&["-type", "f", "-empty"], 20)]
#[case::not_empty_dir(&["-type", "d", "!", "-empty"], 21)]
#[case::link_target(&["-lname", "leaf"], 20)]
#[case::xtype(&["-type", "l", "-xtype", "f"], 20)]
#[case::readable(&["-type", "f", "-readable"], 20)]
#[case::writable(&["-type", "f", "-writable"], 20)]
#[case::executable(&["-type", "d", "-executable"], 21)]
#[case::ls(&["-lname", "leaf", "-ls"], 20)]
#[case::printf_link_target(&["-type", "l", "-printf", "%l\\n"], 40)]
#[case::depth(&["-depth", "-type", "d"], 21)]
#[case::dangling_links(&["-follow", "-lname", "nowhere"], 20)]
#[cfg(unix)]
fn paths_longer_than_path_max(#[case] args: &[&str], #[case] expected: usize) {
    let temp_dir = Builder::new().prefix("deep").tempdir().unwrap();
    create_nested_dirs(temp_dir.path(), &"n".repeat(230), 20);

    let result = ucmd().arg(temp_dir.path()).args(args).succeeds();
    result.no_stderr();
    assert_eq!(result.stdout_str().lines().count(), expected);
}

#[test]
#[cfg(unix)]
fn paths_longer_than_path_max_target_type() {
    let temp_dir = Builder::new().prefix("deep").tempdir().unwrap();
    create_nested_dirs(temp_dir.path(), &"t".repeat(230), 20);

    ucmd()
        .arg(temp_dir.path())
        .args(&["-name", "link", "-printf", "%Y\n"])
        .succeeds()
        .no_stderr()
        .stdout_is("f\n".repeat(20));
}

#[test]
#[cfg(unix)]
fn paths_longer_than_path_max_samefile() {
    let temp_dir = Builder::new().prefix("deep").tempdir().unwrap();
    let last = create_nested_dirs(temp_dir.path(), &"s".repeat(230), 20);
    let reference = temp_dir.path().join("reference");
    fs::write(&reference, "").unwrap();
    rustix::fs::linkat(
        rustix::fs::CWD,
        &reference,
        &last,
        "same",
        rustix::fs::AtFlags::empty(),
    )
    .unwrap();

    ucmd()
        .arg(temp_dir.path())
        .args(&["-samefile", reference.to_str().unwrap(), "-printf", "%f\n"])
        .succeeds()
        .stdout_contains("same\n")
        .stdout_contains("reference\n");
}

#[test]
#[cfg(unix)]
fn delete_paths_longer_than_path_max() {
    let temp_dir = Builder::new().prefix("deep").tempdir().unwrap();
    create_nested_dirs(temp_dir.path(), &"d".repeat(230), 20);

    ucmd()
        .arg(temp_dir.path())
        .args(&["-mindepth", "1", "-delete"])
        .succeeds()
        .no_output();
    assert_eq!(fs::read_dir(temp_dir.path()).unwrap().count(), 0);
}

/// More levels than files that can be open at once, first with a path that
/// remains short enough.
#[rstest::rstest]
#[case::short_path("e")]
#[case::long_path("eleven_char")]
#[cfg(unix)]
fn more_levels_than_open_files(#[case] name: &str) {
    let temp_dir = Builder::new().prefix("deep").tempdir().unwrap();
    create_nested_dirs(temp_dir.path(), name, 400);

    let find = env!("CARGO_BIN_EXE_find");
    let result = TestScenario::new("find")
        .cmd("sh")
        .args(&["-c", r#"ulimit -n 20; "$0" "$1" -name leaf -size 0"#, find])
        .arg(temp_dir.path())
        .succeeds();
    result.no_stderr();
    assert_eq!(result.stdout_str().lines().count(), 400);

    TestScenario::new("find")
        .cmd("sh")
        .args(&["-c", r#"ulimit -n 20; "$0" "$1" -mindepth 1 -delete"#, find])
        .arg(temp_dir.path())
        .succeeds()
        .no_output();
    assert_eq!(fs::read_dir(temp_dir.path()).unwrap().count(), 0);
}

#[rstest::rstest]
#[case::parent_first(&[], "d d/a d/b d/b/x d/b/y d/c d/z")]
#[case::parent_last(&["-depth"], "d/a d/b/x d/b/y d/b d/c d/z d")]
#[case::quit(&["-name", "a", "-print", "-quit"], "d/a")]
#[cfg(unix)]
fn sorted_dangling_links(#[case] args: &[&str], #[case] expected: &str) {
    let temp_dir = Builder::new().prefix("sorted").tempdir().unwrap();
    fs::create_dir_all(temp_dir.path().join("d/b")).unwrap();
    File::create(temp_dir.path().join("d/c")).unwrap();
    File::create(temp_dir.path().join("d/b/y")).unwrap();
    for link in ["d/a", "d/b/x", "d/z"] {
        symlink("missing", temp_dir.path().join(link)).unwrap();
    }

    ucmd()
        .current_dir(temp_dir.path())
        .args(&["-L", "d", "-sorted"])
        .args(args)
        .succeeds()
        .no_stderr()
        .stdout_is(format!("{}\n", expected.replace(' ', "\n")));
}

/// The errors do not change where the dangling links come: the one for a loop
/// is in order, the one for a link to itself is before the sorted entries.
#[test]
#[cfg(unix)]
fn sorted_dangling_links_with_errors() {
    let temp_dir = Builder::new().prefix("sorted").tempdir().unwrap();
    fs::create_dir_all(temp_dir.path().join("d/b")).unwrap();
    symlink("missing", temp_dir.path().join("d/b/x")).unwrap();
    symlink(".", temp_dir.path().join("d/loop")).unwrap();
    File::create(temp_dir.path().join("d/a")).unwrap();
    symlink("self", temp_dir.path().join("d/self")).unwrap();
    symlink("missing", temp_dir.path().join("d/bb")).unwrap();

    ucmd()
        .current_dir(temp_dir.path())
        .args(&["-L", "d", "-sorted", "-depth"])
        .fails()
        .stderr_contains("d/loop")
        .stdout_is("d/a\nd/b/x\nd/b\nd/bb\nd\n");
}

/// The starting point is shown as given for every entry, and in the errors.
#[rstest::rstest]
#[case::slashes("top//", "top//one top//one/.two top//.three top//")]
#[case::dot("top/.", "top/./one top/./one/.two top/./.three top/.")]
#[cfg(unix)]
fn starting_point_keeps_its_spelling(#[case] start: &str, #[case] expected: &str) {
    let temp_dir = Builder::new().prefix("spelling").tempdir().unwrap();
    fs::create_dir_all(temp_dir.path().join("top/one")).unwrap();
    for file in ["top/one/.two", "top/.three"] {
        File::create(temp_dir.path().join(file)).unwrap();
    }

    let result = ucmd()
        .current_dir(temp_dir.path())
        .args(&[start, "-depth"])
        .succeeds();
    let mut found: Vec<_> = result.stdout_str().lines().collect();
    let mut expected: Vec<_> = expected.split(' ').collect();
    found.sort_unstable();
    expected.sort_unstable();
    assert_eq!(found, expected);
}

#[test]
fn starting_point_named_dot_dot() {
    ucmd()
        .args(&["test_data/simple/..", "-maxdepth", "0", "-name", ".."])
        .succeeds()
        .no_stderr()
        .stdout_is("test_data/simple/..\n");
}

/// Only the error tells about a link to a directory that contains it: it must
/// not reach the actions, such as -delete.
#[cfg(unix)]
#[rstest::rstest]
#[case::links_first(&[], "top\ntop/in\n")]
#[case::contents_first(&["-depth"], "top/in\ntop\n")]
#[case::sorted(&["-sorted"], "top\ntop/in\n")]
fn follow_does_not_list_loops(#[case] options: &[&str], #[case] expected: &str) {
    let temp_dir = Builder::new().prefix("find_loops_").tempdir().unwrap();
    let inner = temp_dir.path().join("top/in");
    fs::create_dir_all(&inner).unwrap();
    symlink("..", inner.join("to_top")).unwrap();
    // Above the starting point.
    symlink("../..", inner.join("to_above")).unwrap();

    ucmd()
        .current_dir(temp_dir.path())
        .args(&["-L", "top"])
        .args(options)
        .fails_with_code(1)
        .stdout_is(expected)
        .stderr_contains("'top/in/to_top'")
        .stderr_contains("'top/in/to_above'");
}

// /proc and / are on different devices.
#[cfg(target_os = "linux")]
#[rstest::rstest]
#[case::xdev("-xdev")]
#[case::mount("-mount")]
fn follow_reports_loops_to_other_devices(#[case] option: &str) {
    ucmd()
        .args(&["-L", "/proc/self", "-maxdepth", "1", option])
        .args(&["-name", "root"])
        .fails_with_code(1)
        .no_stdout()
        .stderr_contains("'/proc/self/root'");
}

#[cfg(unix)]
#[test]
fn error_keeps_the_spelling_of_the_starting_point() {
    use std::os::unix::fs::PermissionsExt;

    let temp_dir = Builder::new().prefix("find_locked_").tempdir().unwrap();
    let locked = temp_dir.path().join("top/open/locked");
    fs::create_dir_all(&locked).unwrap();
    fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
    // Permissions do not stop root.
    if fs::read_dir(&locked).is_ok() {
        return;
    }

    ucmd()
        .current_dir(temp_dir.path())
        .args(&["top//", "-name", "nothing"])
        .fails_with_code(1)
        .no_stdout()
        .stderr_contains("'top//open/locked'");
}

#[test]
fn operators_with_a_leading_dash_are_accepted_with_a_warning() {
    ucmd()
        .arg(fix_up_slashes("./test_data/simple"))
        .args(&["-maxdepth", "1", "-(", "-name", "abbbc", "-)"])
        .succeeds()
        .stdout_is(fix_up_slashes("./test_data/simple/abbbc\n"))
        .stderr_contains(
            "warning: operator '-(' (with leading dash '-') will no longer be accepted",
        )
        .stderr_contains(
            "warning: operator '-)' (with leading dash '-') will no longer be accepted",
        );
}

#[test]
fn dashed_operators_behave_like_the_plain_ones() {
    // `-!` negates the next test.
    ucmd()
        .arg(fix_up_slashes("./test_data/simple"))
        .args(&["-name", "abbbc", "-!", "-name", "subdir"])
        .succeeds()
        .stdout_is(fix_up_slashes("./test_data/simple/abbbc\n"))
        .stderr_contains("warning: operator '-!'");

    // `-,` runs both sides and keeps the result of the second.
    ucmd()
        .arg(fix_up_slashes("./test_data/simple"))
        .args(&["-name", "abbbc", "-,", "-name", "subdir"])
        .succeeds()
        .stdout_is(fix_up_slashes("./test_data/simple/subdir\n"))
        .stderr_contains("warning: operator '-,'");

    // Empty dashed parentheses are still an error.
    ucmd()
        .args(&["./test_data/simple", "-(", "-)"])
        .fails()
        .stderr_contains("empty parentheses are not allowed");
}

#[rstest::rstest]
#[case::dashed_open(&["-(", "-name", "abbbc", ")"])]
#[case::dashed_close(&["(", "-name", "abbbc", "-)"])]
fn dashed_and_plain_parentheses_can_be_mixed(#[case] expression: &[&str]) {
    ucmd()
        .arg(fix_up_slashes("./test_data/simple"))
        .args(expression)
        .succeeds()
        .stdout_is(fix_up_slashes("./test_data/simple/abbbc\n"));
}

#[test]
fn dashed_operator_without_a_starting_point() {
    ucmd()
        .args(&["-!", "-name", "x", "-maxdepth", "0"])
        .succeeds()
        .stdout_is(".\n")
        .stderr_contains("warning: operator '-!'");
}

#[test]
fn dashed_not_without_operand_in_dashed_parentheses() {
    ucmd()
        .args(&["-(", "-!", "-)"])
        .fails_with_code(1)
        .no_stdout()
        .stderr_contains("expected an expression between '-!' and ')'");
}

/// A parenthesis that is the argument of a test does not open a group.
#[rstest::rstest]
#[case::plain("(")]
#[case::dashed("-(")]
fn parenthesis_as_argument_before_closing(#[case] name: &str) {
    let temp_dir = Builder::new().prefix("paren").tempdir().unwrap();
    File::create(temp_dir.path().join(name)).unwrap();

    ucmd()
        .arg(temp_dir.path())
        .args(&["(", "-name", name, ")", "-printf", "%f\n"])
        .succeeds()
        .no_stderr()
        .stdout_is(format!("{name}\n"));
}

#[test]
#[cfg(unix)]
fn find_does_not_read_relative_tz_as_file() {
    let temp_dir = tempfile::tempdir().unwrap();
    let file = temp_dir.path().join("noon");
    File::create(&file).unwrap();
    // 2001-09-10 12:00 UTC
    filetime::set_file_mtime(&file, filetime::FileTime::from_unix_time(1_000_123_200, 0)).unwrap();
    let zone = temp_dir.path().join("No-Such-Zone");
    common::test_helpers::write_time_zone_file(&zone);

    ucmd()
        .current_dir(temp_dir.path())
        .env("TZ", "No-Such-Zone")
        .args(&["noon", "-newermt", "2001-09-10 11:00", "-printf", "%TH\n"])
        .succeeds()
        .stdout_only("12\n");
    ucmd()
        .current_dir(temp_dir.path())
        .env("TZ", "No-Such-Zone")
        .args(&["noon", "-newermt", "2001-09-10 13:00"])
        .succeeds()
        .no_output();
    // An absolute path is not relative to the current directory.
    ucmd()
        .current_dir(temp_dir.path())
        .env("TZ", &zone)
        .args(&["noon", "-printf", "%TH\n"])
        .succeeds()
        .stdout_only("19\n");
}

#[rstest::rstest]
#[case::name("Asia/Tokyo")]
#[case::colon(":Asia/Tokyo")]
#[case::relative_path("../zoneinfo/Asia/Tokyo")]
#[cfg(unix)]
fn find_accepts_time_zone_name_in_tz(#[case] tz: &str) {
    let temp_dir = tempfile::tempdir().unwrap();
    let file = temp_dir.path().join("noon");
    File::create(&file).unwrap();
    // 2001-09-10 12:00 UTC
    filetime::set_file_mtime(&file, filetime::FileTime::from_unix_time(1_000_123_200, 0)).unwrap();

    ucmd()
        .current_dir(temp_dir.path())
        .env("TZ", tz)
        .args(&["noon", "-printf", "%TH\n"])
        .succeeds()
        .stdout_only("21\n");
}
