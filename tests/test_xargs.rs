// Copyright 2021 Collabora, Ltd.
//
// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

// Integration tests for the xargs command using the uutests framework.
// These are integration tests (rather than unit tests) so that the
// testing-commandline binary is guaranteed to be built first.
use uutests::util::{CmdResult, TestScenario};

use common::test_helpers::path_to_testing_commandline;

mod common;

fn ucmd() -> uutests::util::UCommand {
    TestScenario::new("xargs").cmd(env!("CARGO_BIN_EXE_xargs"))
}

#[test]
fn xargs_basics() {
    ucmd()
        .pipe_in("abc\ndef g\\hi  'i  j \"k'")
        .succeeds()
        .stdout_only("abc def ghi i  j \"k\n");
}

#[test]
fn xargs_trailing_blanks() {
    // A blank before the final newline is a delimiter, so it must not produce
    // a trailing empty argument (GNU findutils behaves the same way).
    for input in [
        "aaa \nbbb \n",
        "aaa\nbbb \n",
        "aaa \nbbb\n",
        "aaa  \nbbb  \n",
    ] {
        ucmd()
            .arg("-n1")
            .pipe_in(input)
            .succeeds()
            .stdout_only("aaa\nbbb\n");
    }
}

#[test]
fn xargs_quoted_empty_argument() {
    // An empty quoted string is a real argument, unlike a run of blanks.
    ucmd()
        .args(&["-n1"])
        .pipe_in("'' aaa \"\"\n")
        .succeeds()
        .stdout_only("\naaa\n\n");
}

/// The output lines of a successful parallel run, which come in any order.
fn sorted_lines(result: &CmdResult) -> Vec<&str> {
    result.no_stderr();
    let mut lines: Vec<_> = result.stdout_str().lines().collect();
    lines.sort_unstable();
    lines
}

#[test]
fn xargs_parallel_one() {
    ucmd()
        .args(&["-P1", "-n1"])
        .pipe_in("abc\ndef g\\hi  'i  j \"k'")
        .succeeds()
        .stdout_only("abc\ndef\nghi\ni  j \"k\n");
}

#[test]
fn xargs_parallel_many() {
    let result = ucmd()
        .args(&["-P3", "-n1"])
        .pipe_in("abc\ndef g\\hi  'i  j \"k'")
        .succeeds();
    assert_eq!(sorted_lines(&result), ["abc", "def", "ghi", "i  j \"k"]);
}

#[test]
fn xargs_null() {
    ucmd()
        .args(&["-0n1"])
        .pipe_in("ab c\0d\tef\0")
        .succeeds()
        .stdout_only("ab c\nd\tef\n");
}

#[test]
fn xargs_delim() {
    ucmd()
        .args(&["-d1"])
        .pipe_in("ab1cd1ef")
        .succeeds()
        .stdout_only("ab cd ef\n");

    ucmd()
        .args(&["-d\\t", "-n1"])
        .pipe_in("a\nb\td e\tfg")
        .succeeds()
        .stdout_only("a\nb\nd e\nfg\n");

    ucmd()
        .args(&["-d\\0"])
        .pipe_in("ab\0cd\0ef")
        .succeeds()
        .stdout_only("ab cd ef\n");

    ucmd()
        .args(&["-d\\72"])
        .pipe_in("ab:cd:ef")
        .succeeds()
        .stdout_only("ab cd ef\n");

    ucmd()
        .args(&["-d\\400"])
        .fails_with_code(1)
        .stderr_contains("invalid")
        .no_stdout();

    ucmd()
        .args(&["-dabc"])
        .fails_with_code(1)
        .stderr_contains("invalid")
        .no_stdout();
}

#[test]
fn xargs_null_conflict() {
    ucmd()
        .args(&["-d\t", "-0n1"])
        .pipe_in("ab c\0d\tef\0")
        .succeeds()
        .stdout_only("ab c\nd\tef\n");
}

#[rstest::rstest]
#[case::null(&["-0"], "a\0\0b\0", &["a\n\nb\n"])]
#[case::comma(&["-d,"], "a,,b,", &["a\n\nb\n"])]
#[case::newline(&["-d\\n"], "a\n\nb", &["a\n\nb\n"])]
#[case::leading_and_trailing(&["-0"], "\0a\0\0", &["\na\n\n"])]
#[case::no_run_if_empty(&["-0", "-r"], "\0", &["\n"])]
#[case::max_args(&["-0", "-n2"], "a\0\0b\0", &["a\n\n", "b\n"])]
#[case::max_lines_comma(&["-d,", "-L2"], "a,,b,", &["a\n\n", "b\n"])]
#[case::max_lines_newline(&["-d\\n", "-L2"], "a\n\nb\n", &["a\n\n", "b\n"])]
fn xargs_delimiter_empty_items(
    #[case] options: &[&str],
    #[case] input: &str,
    #[case] expected_batches: &[&str],
) {
    let expected: String = expected_batches
        .iter()
        .map(|batch| ["args=\n--no_print_cwd\n", batch].concat())
        .collect();
    ucmd()
        .args(options)
        .args(&[
            path_to_testing_commandline().as_str(),
            "-",
            "--no_print_cwd",
        ])
        .pipe_in(input)
        .succeeds()
        .stdout_only(expected);
}

#[rstest::rstest]
#[case::null(&["-0"], "a\0\0b\0", &["xay", "xy", "xby"])]
#[case::comma(&["-d,"], "a,,b,", &["xay", "xy", "xby"])]
#[case::newline(&["-d\\n"], "a\n\nb\n", &["xay", "xy", "xby"])]
// Without -0 or -d, -I reads lines and skips empty ones.
#[case::no_delimiter(&[], "a\n\nb\n", &["xay", "xby"])]
fn xargs_replace_empty_items(
    #[case] options: &[&str],
    #[case] input: &str,
    #[case] expected_args: &[&str],
) {
    let expected: String = expected_args
        .iter()
        .map(|arg| ["args=\n--no_print_cwd\n", arg, "\n"].concat())
        .collect();
    ucmd()
        .args(options)
        .args(&["-I{}", &path_to_testing_commandline()])
        .args(&["-", "--no_print_cwd", "x{}y"])
        .pipe_in(input)
        .succeeds()
        .stdout_only(expected);
}

// echo plus its terminator takes five bytes; the empty argument takes one.
#[cfg(unix)]
#[rstest::rstest]
#[case::comma_8("-d,", "8", "a,,b,", "a \nb\n")]
#[case::comma_9("-d,", "9", "a,,b,", "a \nb\n")]
#[case::comma_10("-d,", "10", "a,,b,", "a  b\n")]
#[case::newline_8("-d\\n", "8", "a\n\nb\n", "a \nb\n")]
#[case::newline_9("-d\\n", "9", "a\n\nb\n", "a \nb\n")]
#[case::newline_10("-d\\n", "10", "a\n\nb\n", "a  b\n")]
fn xargs_explicit_delimiter_size_limit_empty_items(
    #[case] option: &str,
    #[case] limit: &str,
    #[case] input: &str,
    #[case] expected: &str,
) {
    ucmd()
        .args(&[option, "-s", limit])
        .pipe_in(input)
        .succeeds()
        .stdout_only(expected);
}

#[test]
fn xargs_if_empty() {
    // Should echo at least once still.
    ucmd().succeeds().no_stderr().stdout_only("\n");

    // Should never echo.
    ucmd().args(&["--no-run-if-empty"]).succeeds().no_output();
}

#[test]
fn xargs_repeated_no_run_if_empty() {
    ucmd().args(&["-r", "-r"]).succeeds().no_output();
}

#[test]
fn xargs_replace_empty_input() {
    ucmd()
        .args(&["-I", "{}", "echo", "hello", "{}"])
        .succeeds()
        .no_output();
    ucmd().args(&["-i", "echo", "{}"]).succeeds().no_output();
}

#[test]
fn xargs_max_args() {
    ucmd()
        .args(&["-n2"])
        .pipe_in("ab cd ef\ngh i")
        .succeeds()
        .stdout_only("ab cd\nef gh\ni\n");
}

#[test]
fn xargs_repeated_max_args() {
    ucmd()
        .args(&["-n", "1", "-n", "2", "echo"])
        .pipe_in("a b c\n")
        .succeeds()
        .stdout_only("a b\nc\n");
}

#[test]
fn xargs_max_lines() {
    for arg in ["-L2", "--max-lines=2", "-l2"] {
        ucmd()
            .arg(arg)
            .pipe_in("ab cd\nef\ngh i\n\njkl\n")
            .succeeds()
            .stdout_only("ab cd ef\ngh i jkl\n");
    }
    ucmd()
        .arg("-l")
        .pipe_in("ab cd\nef\ngh i\n\njkl\n")
        .succeeds()
        .stdout_only("ab cd\nef\ngh i\njkl\n");
}

#[test]
fn xargs_max_lines_l_value_must_be_attached() {
    // `-l` only takes an attached value, so `echo` is the command here.
    ucmd()
        .args(&["-l", "echo"])
        .pipe_in("ab cd\nef\n")
        .succeeds()
        .stdout_only("ab cd\nef\n");
    // `-l=2` passes "=2" as the value, which is not a number. No input is
    // piped in, since xargs exits before reading it.
    ucmd().arg("-l=2").fails();
}

#[test]
fn xargs_max_args_lines_conflict() {
    // -n2 is last, so it should be given priority.
    ucmd()
        .args(&["-L2", "-n2"])
        .pipe_in("ab cd ef\ngh i")
        .succeeds()
        .stderr_contains("mutually exclusive")
        .stdout_is("ab cd\nef gh\ni\n");

    // -n2 is last, so it should be given priority.
    ucmd()
        .args(&["-I=_", "-n2", "echo", "_"])
        .pipe_in("ab   cd ef\ngh i\njkl")
        .succeeds()
        .stderr_contains("mutually exclusive")
        .stdout_is("_ ab cd\n_ ef gh\n_ i jkl\n");

    // -L2 is last, so it should be given priority.
    ucmd()
        .args(&["-n2", "-L2"])
        .pipe_in("ab cd\nef\ngh i\n\njkl\n")
        .succeeds()
        .stderr_contains("mutually exclusive")
        .stdout_is("ab cd ef\ngh i jkl\n");

    // -L2 is last, so it should be given priority.
    ucmd()
        .args(&["-I=_", "-L2", "echo", "_"])
        .pipe_in("ab cd\nef\ngh i\n\njkl\n")
        .succeeds()
        .stderr_contains("mutually exclusive")
        .stdout_is("_ ab cd ef\n_ gh i jkl\n");

    for redundant_arg in ["-L2", "-n2"] {
        // -I={} is last, so it should be given priority.
        ucmd()
            .args(&[redundant_arg, "-I={}", "echo", "{} bar"])
            .pipe_in("ab  cd ef\ngh i\njkl")
            .succeeds()
            .stderr_contains("mutually exclusive")
            .stdout_is("ab  cd ef bar\ngh i bar\njkl bar\n");
    }
}

#[test]
fn xargs_max_lines_long_option_is_the_long_form_of_l() {
    // The value is optional and must be attached, so `echo` is the command.
    ucmd()
        .args(&["--max-lines", "echo", "-"])
        .pipe_in("u v\nw\n")
        .succeeds()
        .stdout_only("- u v\n- w\n");

    ucmd()
        .args(&["-n3", "--max-lines=1"])
        .pipe_in("u v\nw\n")
        .succeeds()
        .stdout_is("u v\nw\n")
        .stderr_is(
            "xargs: warning: options --max-args and --max-lines/-l are mutually \
             exclusive, ignoring previous --max-args value\n",
        );
}

#[test]
fn xargs_conflicting_options_warning_names_options() {
    ucmd()
        .args(&["-L3", "-n1"])
        .pipe_in("u v\nw\n")
        .succeeds()
        .stdout_is("u\nv\nw\n")
        .stderr_is(
            "xargs: warning: options --max-lines and --max-args/-n are mutually \
             exclusive, ignoring previous --max-lines value\n",
        );

    ucmd()
        .args(&["-n2", "-l1"])
        .pipe_in("u v\nw\n")
        .succeeds()
        .stdout_is("u v\nw\n")
        .stderr_is(
            "xargs: warning: options --max-args and --max-lines/-l are mutually \
             exclusive, ignoring previous --max-args value\n",
        );

    // A bare -l is -l1.
    ucmd()
        .args(&["-n2", "-l"])
        .pipe_in("u v\nw\n")
        .succeeds()
        .stdout_is("u v\nw\n")
        .stderr_is(
            "xargs: warning: options --max-args and --max-lines/-l are mutually \
             exclusive, ignoring previous --max-args value\n",
        );

    // A bare -i is -i{}.
    ucmd()
        .args(&["-n2", "-i", "echo", "<{}>"])
        .pipe_in("w\n")
        .succeeds()
        .stdout_is("<w>\n")
        .stderr_is(
            "xargs: warning: options --max-args and --replace/-I/-i are mutually \
             exclusive, ignoring previous --max-args value\n",
        );

    // -L and -l set the same option: the last one wins, with no warning.
    ucmd()
        .args(&["-L3", "-l"])
        .pipe_in("u v\nw\nx\n")
        .succeeds()
        .stdout_only("u v\nw\nx\n");

    ucmd()
        .args(&["-l", "-L3"])
        .pipe_in("u v\nw\nx\n")
        .succeeds()
        .stdout_only("u v w x\n");

    // -n1 given before -I is overridden and reported.
    ucmd()
        .args(&["-n1", "-I", "%%", "echo", "<%%>"])
        .pipe_in("w\n")
        .succeeds()
        .stdout_is("<w>\n")
        .stderr_is(
            "xargs: warning: options --max-args and --replace/-I/-i are mutually \
             exclusive, ignoring previous --max-args value\n",
        );

    ucmd()
        .args(&["-I", "%%", "-L2", "echo", "<%%>"])
        .pipe_in("w\n")
        .succeeds()
        .stdout_is("<%%> w\n")
        .stderr_is(
            "xargs: warning: options --replace and -L are mutually \
             exclusive, ignoring previous --replace value\n",
        );

    // -n1 given after -I is silently ignored.
    ucmd()
        .args(&["-I", "%%", "-n1", "echo", "<%%>"])
        .pipe_in("w\n")
        .succeeds()
        .stdout_only("<w>\n");
}

#[test]
fn xargs_each_max_args_value_is_checked_against_replace() {
    // -n4 already overrode -I, so the later -n1 applies.
    ucmd()
        .args(&["-I", "%%", "-n4", "-n1", "echo", "<%%>"])
        .pipe_in("u v\n")
        .succeeds()
        .stdout_is("<%%> u\n<%%> v\n")
        .stderr_is(
            "xargs: warning: options --replace and --max-args/-n are mutually \
             exclusive, ignoring previous --replace value\n",
        );

    // -I overrides -n4, and the later -n1 is silently ignored.
    ucmd()
        .args(&["-n4", "-I", "%%", "-n1", "echo", "<%%>"])
        .pipe_in("u v\n")
        .succeeds()
        .stdout_is("<u v>\n")
        .stderr_is(
            "xargs: warning: options --max-args and --replace/-I/-i are mutually \
             exclusive, ignoring previous --max-args value\n",
        );
}

#[test]
fn xargs_max_chars() {
    for arg in ["-s11", "--max-chars=11"] {
        ucmd()
            .arg(arg)
            .pipe_in("ab cd efg")
            .succeeds()
            .stdout_only("ab cd\nefg\n");
    }

    // Behavior should be the same with -x: without -L or -n, it only takes
    // effect for an argument that does not fit into a command of its own.
    ucmd()
        .args(&["-xs11"])
        .pipe_in("ab cd efg")
        .succeeds()
        .stdout_only("ab cd\nefg\n");

    ucmd()
        .args(&["-s10"])
        .pipe_in("abcdefghijkl ab")
        .fails_with_code(1)
        .stderr_contains("Error:")
        .no_stdout();
}

#[test]
fn xargs_max_chars_runs_pending_command_before_error() {
    // An argument that can never fit must not discard the command built so
    // far: it still runs before xargs reports the error.
    for procs in ["-P1", "-P2", "-P0"] {
        ucmd()
            .args(&["-s11", procs])
            .pipe_in("ab cd abcdefghijkl ef")
            .fails_with_code(1)
            .stderr_contains("Error:")
            .stdout_is("ab cd\n");
    }
}

#[test]
fn xargs_exit_on_large() {
    ucmd()
        .args(&["-xs11", "-n2"])
        .pipe_in("ab cd efg h i")
        .succeeds()
        .stdout_only("ab cd\nefg h\ni\n");

    ucmd()
        .args(&["-xs11", "-n2"])
        .pipe_in("abcdefg hijklmn")
        .fails_with_code(1)
        .stderr_contains("Error:")
        .no_stdout();
}

#[test]
fn xargs_exit_on_large_single_argument() {
    // With -x nothing runs; without -x the command built so far runs first.
    ucmd()
        .args(&["-xs11"])
        .pipe_in("ab cdefghijkl")
        .fails_with_code(1)
        .stderr_contains("Error:")
        .no_stdout();

    ucmd()
        .args(&["-s11"])
        .pipe_in("ab cdefghijkl")
        .fails_with_code(1)
        .stderr_contains("Error:")
        .stdout_is("ab\n");
}

#[test]
#[cfg(unix)]
fn xargs_batches_large_input_below_system_limit() {
    // Arguments totalling more than ARG_MAX must be split into several
    // command invocations instead of failing with E2BIG.
    let arg_count = 60_000;
    let input = (0..arg_count)
        .map(|i| format!("/some/path/to/a/file/with/a/long/name-{i:06}"))
        .collect::<Vec<_>>()
        .join("\n");

    let result = ucmd().arg("echo").pipe_in(input).succeeds();
    assert_eq!(
        arg_count,
        result.stdout_str().split_ascii_whitespace().count()
    );
}

#[test]
#[cfg(target_os = "linux")]
fn xargs_explicit_size_can_exceed_default_cap() {
    // An explicit -s larger than the 128 KiB default cap must be honored:
    // ~200 KiB of arguments fit into a single invocation with -s 300000.
    let arg_count = 4_000;
    let input = (0..arg_count)
        .map(|i| format!("/quite/a/long/path/segment/for/padding-{i:06}"))
        .collect::<Vec<_>>()
        .join("\n");

    let result = ucmd()
        .args(&["-s", "300000", "echo"])
        .pipe_in(input)
        .succeeds();
    assert_eq!(1, result.stdout_str().lines().count());
    assert_eq!(
        arg_count,
        result.stdout_str().split_ascii_whitespace().count()
    );
}

#[test]
#[cfg(target_os = "linux")]
fn xargs_explicit_size_accounts_for_argument_pointers() {
    // Linux gives exec one quarter of the stack limit, with a floor of 32 pages.
    // A private 1 MiB child stack keeps the test independent of the host's ARG_MAX.
    let arg_max = (256 * 1024).max(linux_argument_string_limit());
    // The strings fit, but their argv pointers push the command over ARG_MAX.
    let arg_count = 1024;
    let argument = "x".repeat(arg_max / arg_count - 3);
    // A larger inherited environment must also reduce the space available to argv.
    for env_size in [0, 32 * 1024] {
        let result = TestScenario::new("xargs")
            .cmd("sh")
            .args(&[
                "-c",
                "ulimit -s 1024 && exec \"$@\"",
                "sh",
                env!("CARGO_BIN_EXE_xargs"),
            ])
            .env("XARGS_LIMIT_ENV", "v".repeat(env_size))
            .args(&["-s", &arg_max.to_string(), "echo"])
            .pipe_in(format!("{argument}\n").repeat(arg_count))
            .succeeds();
        assert!(result.stdout_str().lines().count() > 1);
        assert_eq!(
            arg_count,
            result.stdout_str().split_ascii_whitespace().count()
        );
    }
}

#[cfg(target_os = "linux")]
fn linux_argument_string_limit() -> usize {
    // SAFETY: sysconf takes a constant selector and does not access caller memory.
    let page_size = unsafe { uucore::libc::sysconf(uucore::libc::_SC_PAGESIZE) };
    assert!(page_size > 0, "sysconf must return a positive page size");
    usize::try_from(page_size)
        .expect("page size must fit usize")
        .checked_mul(32)
        .expect("argument limit must fit usize")
}

#[test]
#[cfg(target_os = "linux")]
fn xargs_oversized_argument_exit_status() {
    // The string budget fits, but one exec argument exceeds Linux's per-argument limit.
    let string_limit = linux_argument_string_limit();
    for (replace, input_size, prefix) in [
        (false, string_limit + 1, ""),
        (false, string_limit + 1, "ok\n"),
        (true, string_limit / 3 + 1, ""),
    ] {
        let mut command = ucmd();
        command.args(&["-s", &(string_limit * 2).to_string()]);
        if replace {
            command.args(&["-I", "{}"]);
        }
        command.arg("echo");
        if replace {
            command.arg("{}{}{}");
        }
        let result = command
            .pipe_in(format!("{prefix}{}", "x".repeat(input_size)))
            .fails_with_code(1);
        result
            .stderr_contains("Argument too large")
            .stdout_is(prefix);
    }
}

#[test]
#[cfg(unix)]
fn xargs_replacement_size_uses_the_actual_argv() {
    // The input buffer and the expanded command each have their own -s limit.
    for (template, input_size, expected) in [
        ("{}", 14, Some(format!("{}\n", "x".repeat(14)))),
        ("fixed", 19, Some("fixed\n".to_owned())),
        ("{}{}{}", 6, None),
        ("fixed", 20, None),
    ] {
        let mut command = ucmd();
        command
            .args(&["-s", "20", "-I", "{}", "echo", template])
            .pipe_in("x".repeat(input_size));
        if let Some(expected) = expected {
            command.succeeds().stdout_only(expected);
        } else {
            command
                .fails_with_code(1)
                .stderr_contains("Argument too large")
                .no_stdout();
        }
    }
}

#[test]
fn xargs_replacement_defers_command_limits_until_input() {
    for command in [vec!["echo", "{}"], vec![]] {
        for input in ["", "\n", "x\n"] {
            let mut xargs = ucmd();
            xargs
                .args(&["-I", "{}", "-s", "1"])
                .args(&command)
                .pipe_in(input);
            if input == "x\n" {
                xargs
                    .fails_with_code(1)
                    .stderr_contains("Argument too large")
                    .no_stdout();
            } else {
                xargs.succeeds().no_output();
            }
        }
    }
}

#[test]
fn xargs_exec() {
    check_exec_stdin(&[]);
}

#[test]
fn xargs_arg_file_dash() {
    check_exec_stdin(&["-a", "-"]);
}

fn check_exec_stdin(options: &[&str]) {
    let result = ucmd()
        .args(options)
        .args(&[
            "-n2",
            &path_to_testing_commandline(),
            "-",
            "--print_stdin",
            "--no_print_cwd",
        ])
        .pipe_in("a b c\nd")
        .succeeds();
    result.no_stderr();
    assert_eq!(
        result.stdout_str(),
        "stdin=\nargs=\n--print_stdin\n--no_print_cwd\na\nb\n\
            stdin=\nargs=\n--print_stdin\n--no_print_cwd\nc\nd\n",
    );
}

#[test]
fn xargs_exec_stdin_open() {
    let temp_file = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(temp_file.path(), b"a b c").unwrap();

    let result = ucmd()
        .args(&[
            "-a",
            &temp_file.path().to_string_lossy(),
            &path_to_testing_commandline(),
            "-",
            "--print_stdin",
            "--no_print_cwd",
        ])
        .pipe_in("test")
        .succeeds();
    result.no_stderr();
    assert_eq!(
        result.stdout_str(),
        "stdin=test\nargs=\n--print_stdin\n--no_print_cwd\na\nb\nc\n",
    );
}

#[test]
fn xargs_exec_failure() {
    let result = ucmd()
        .args(&[
            "-n1",
            &path_to_testing_commandline(),
            "-",
            "--no_print_cwd",
            "--exit_with_failure",
        ])
        .pipe_in("a b")
        .run();
    result.code_is(123);
    result.no_stderr();
    assert_eq!(
        result.stdout_str(),
        "args=\n--no_print_cwd\n--exit_with_failure\na\n\
                args=\n--no_print_cwd\n--exit_with_failure\nb\n",
    );
}

#[test]
fn xargs_exec_urgent_failure() {
    let result = ucmd()
        .args(&[
            "-n1",
            &path_to_testing_commandline(),
            "-",
            "--no_print_cwd",
            "--exit_with_urgent_failure",
        ])
        .pipe_in("a b")
        .run();
    result.code_is(124);
    assert!(
        !result.stderr_str().is_empty(),
        "stderr should not be empty"
    );
    assert_eq!(
        result.stdout_str(),
        "args=\n--no_print_cwd\n--exit_with_urgent_failure\na\n"
    );
}

#[test]
#[cfg(unix)]
fn xargs_exec_with_signal() {
    let result = ucmd()
        .args(&[
            "-n1",
            &path_to_testing_commandline(),
            "-",
            "--no_print_cwd",
            "--exit_with_signal",
        ])
        .pipe_in("a b")
        .run();
    result.code_is(125);
    assert!(
        !result.stderr_str().is_empty(),
        "stderr should not be empty"
    );
    assert_eq!(
        result.stdout_str(),
        "args=\n--no_print_cwd\n--exit_with_signal\na\n"
    );
}

#[test]
fn xargs_exec_urgent_failure_parallel() {
    // When a command exits with 255, no new command is launched: each of the
    // two workers runs at most the command it already started.
    let result = ucmd()
        .args(&[
            "-n1",
            "-P2",
            &path_to_testing_commandline(),
            "-",
            "--no_print_cwd",
            "--exit_with_urgent_failure",
        ])
        .pipe_in("a b c d e f g h i j")
        .run();
    result.code_is(124);
    assert!(
        !result.stderr_str().is_empty(),
        "stderr should not be empty"
    );
    let runs = result.stdout_str().matches("args=").count();
    assert!(
        (1..=2).contains(&runs),
        "expected at most 2 commands to run, got {runs}"
    );
}

#[test]
fn xargs_parallel_runs_all_commands_before_a_failure() {
    // The seventh line gets too long once it replaces both `{}`. The lines
    // before it still have to run and the one after it must not. Repeated, as
    // the threads may start in any order.
    let input = format!("a\nb\nc\nd\ne\nf\n{}\ng\n", "y".repeat(60));
    for _ in 0..50 {
        let result = ucmd()
            .args(&["-P0", "-s100", "-I{}", "echo", "{}", "{}"])
            .pipe_in(input.clone())
            .fails_with_code(1);
        // On macOS, echo writes each argument on its own.
        let mut letters: Vec<_> = result.stdout_str().split_whitespace().collect();
        letters.sort_unstable();
        assert_eq!(letters.concat(), "aabbccddeeff");
    }
}

#[test]
fn xargs_parallel_runs_all_commands_before_exit_255() {
    // Every command writes a file, the last one exits with 255.
    let input = format!("{}--exit_with_urgent_failure", "x ".repeat(30));
    for _ in 0..20 {
        let temp_dir = tempfile::tempdir().unwrap();
        ucmd()
            .args(&["-P0", "-n1", &path_to_testing_commandline()])
            .arg(temp_dir.path())
            .pipe_in(input.clone())
            .fails_with_code(124);
        assert_eq!(std::fs::read_dir(temp_dir.path()).unwrap().count(), 31);
    }
}

#[test]
fn xargs_parallel_failure_wins_over_input_error() {
    for procs in ["-P1", "-P2", "-P0"] {
        ucmd()
            .args(&[procs, "-n1", "this-file-does-not-exist"])
            .pipe_in("a 'b")
            .fails_with_code(127)
            .no_stdout();
    }
}

#[rstest::rstest]
#[case::sequential(&["-n1"])]
#[case::parallel_one(&["-P1", "-n1"])]
#[case::parallel_two(&["-P2", "-n1"])]
fn xargs_exit_123_survives_trailing_input_error(#[case] extra_args: &[&str]) {
    let cmd = path_to_testing_commandline();
    let failing = [cmd.as_str(), "-", "--no_print_cwd", "--exit_with_failure"];

    // Unmatched quote after a failed command still reports the quote error
    // while keeping exit status 123.
    ucmd()
        .args(extra_args)
        .args(&failing)
        .pipe_in("a\n\"b\n")
        .fails_with_code(123)
        .stderr_contains("unmatched double quote")
        .stdout_contains("\na\n");

    // Argument too large after a failed command also keeps exit status 123.
    let limit = cmd.len() + 80;
    let limit_str = limit.to_string();
    let oversized = format!("a\n{}\n", "x".repeat(limit));
    ucmd()
        .args(extra_args)
        .args(&["-s", &limit_str])
        .args(&failing)
        .pipe_in(oversized)
        .fails_with_code(123)
        .stderr_contains("Argument too large")
        .stdout_contains("\na\n");
}

#[test]
fn xargs_exit_123_vs_pending_and_urgent_failure() {
    let cmd = path_to_testing_commandline();
    let failing = [cmd.as_str(), "-", "--no_print_cwd", "--exit_with_failure"];

    // Without -x, the pending batch runs before the quote error and fails (123).
    ucmd()
        .args(&failing)
        .pipe_in("a \"b\n")
        .fails_with_code(123)
        .stderr_contains("unmatched double quote")
        .stdout_contains("\na\n");

    // With -x, the incomplete pending batch is dropped, so no command failed (1).
    ucmd()
        .arg("-x")
        .args(&failing)
        .pipe_in("a \"b\n")
        .fails_with_code(1)
        .stderr_contains("unmatched double quote")
        .no_stdout();

    // A later exit-255 command still overrides 123 with 124.
    ucmd()
        .args(&["-n1", cmd.as_str(), "-", "--no_print_cwd"])
        .pipe_in("--exit_with_failure\n--exit_with_urgent_failure\n\"b\n")
        .fails_with_code(124)
        .stderr_contains("exited with code 255");
}

#[test]
fn xargs_parallel_zero() {
    // `-P 0` runs as many commands at once as possible.
    for arg in ["-P0", "--max-procs=0"] {
        let result = ucmd().args(&[arg, "-n1"]).pipe_in("a b c d e").succeeds();
        assert_eq!(sorted_lines(&result), ["a", "b", "c", "d", "e"]);
    }
}

#[test]
#[cfg(target_os = "linux")]
fn xargs_parallel_zero_waits_at_thread_limit() {
    // With 64 MiB thread stacks in 1 GB of address space only a few threads
    // fit, so -P0 has to wait for running commands before starting others.
    let mut numbers: Vec<_> = (1..=100).map(|i| i.to_string()).collect();
    let result = TestScenario::new("xargs")
        .cmd("sh")
        .env("RUST_MIN_STACK", "67108864")
        .env("MALLOC_ARENA_MAX", "1")
        .args(&[
            "-c",
            "ulimit -v 1000000 && exec \"$0\" -P0 -n1 sh -c 'sleep 0.1; echo \"$0\"'",
            env!("CARGO_BIN_EXE_xargs"),
        ])
        .pipe_in(numbers.join("\n"))
        .succeeds();
    numbers.sort_unstable();
    assert_eq!(sorted_lines(&result), numbers);
}

#[test]
fn xargs_parallel_more_procs_than_cpus() {
    let result = ucmd()
        .args(&["-P64", "-n1"])
        .pipe_in("a b c d e")
        .succeeds();
    assert_eq!(sorted_lines(&result), ["a", "b", "c", "d", "e"]);
}

#[test]
fn xargs_exec_negative_parallel() {
    ucmd()
        .args(&["-P=-1"])
        .fails_with_code(1)
        .stderr_contains("Error:")
        .no_stdout();
}

#[test]
#[cfg(target_os = "linux")]
fn xargs_reports_output_errors() {
    let full = || {
        std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/full")
            .unwrap()
    };

    for option in ["--help", "--version"] {
        ucmd()
            .arg(option)
            .set_stdout(full())
            .fails_with_code(1)
            .stderr_contains("write error: No space left on device");
    }

    // Without a command the output is written by xargs itself.
    ucmd()
        .arg("-n1")
        .pipe_in("left right")
        .set_stdout(full())
        .fails_with_code(123)
        .stderr_is("echo: write error: No space left on device\n".repeat(2));
}

#[test]
#[cfg(unix)]
fn xargs_stops_when_its_output_is_closed() {
    let (reader, writer) = std::io::pipe().unwrap();
    drop(reader);
    ucmd()
        .arg("-n1")
        .pipe_in("left right")
        .set_stdout(writer)
        .fails_with_code(125)
        .stderr_contains("killed with signal 13");
}

#[test]
fn xargs_exec_not_found() {
    ucmd()
        .args(&["this-file-does-not-exist"])
        .fails_with_code(127)
        .stderr_contains("Error:")
        .no_stdout();
}

#[test]
fn xargs_exec_verbose() {
    ucmd()
        .args(&[
            "-n2",
            "--verbose",
            &path_to_testing_commandline(),
            "-",
            "--print_stdin",
            "--no_print_cwd",
        ])
        .pipe_in("a b c\nd")
        .succeeds()
        .stderr_contains("testing-commandline")
        .stdout_is(
            "stdin=\nargs=\n--print_stdin\n--no_print_cwd\na\nb\n\
            stdin=\nargs=\n--print_stdin\n--no_print_cwd\nc\nd\n",
        );
}

#[test]
#[cfg(unix)]
fn xargs_verbose_quotes_like_a_shell() {
    // -t prints the words separated by spaces, quoting only those a shell
    // would need quoted, not the Rust debug form of the command.
    ucmd()
        .args(&["-t", "true", "", "x=1"])
        .pipe_in("a \"b c\" 'd$e' \"it's\" 'f\tg'\n")
        .succeeds()
        .no_stdout()
        .stderr_is("true '' 'x=1' a 'b c' 'd$e' \"it's\" 'f'$'\\t''g'\n");
}

#[test]
#[cfg(unix)]
fn xargs_keeps_non_utf8_bytes() {
    // Without a command, the items are echoed back unchanged.
    ucmd()
        .pipe_in(b"q\xffz\n".to_vec())
        .succeeds()
        .stdout_is_bytes(b"q\xffz\n");

    ucmd()
        .args(&["-0", "printf", "%s-"])
        .pipe_in(b"q\xffz\0".to_vec())
        .succeeds()
        .stdout_is_bytes(b"q\xffz-");

    ucmd()
        .args(&["-d", "x", "printf", "%s-"])
        .pipe_in(b"q\xffzx".to_vec())
        .succeeds()
        .stdout_is_bytes(b"q\xffz-");

    ucmd()
        .args(&["-I{}", "printf", "%s-", "a{}b"])
        .pipe_in(b"q\xffz\n".to_vec())
        .succeeds()
        .stdout_is_bytes(b"aq\xffzb-");

    // -t shell-quotes the bytes that are not valid UTF-8.
    ucmd()
        .args(&["-t", "printf", "%s-"])
        .pipe_in(b"q\xffz\n".to_vec())
        .succeeds()
        .stdout_is_bytes(b"q\xffz-")
        .stderr_is("printf %s- 'q'$'\\377''z'\n");
}

#[test]
fn xargs_replace_empty_pattern() {
    // As in GNU xargs, `-I ''` replaces an argument that is exactly empty.
    ucmd()
        .args(&["-I", "", "echo", "", "a-b"])
        .pipe_in("x\ny\n")
        .succeeds()
        .stdout_is("x a-b\ny a-b\n");
}

#[test]
fn xargs_unterminated_quote() {
    // The arguments read before the bad quote still reach the command.
    ucmd()
        .arg("echo")
        .pipe_in("m1 m2\nm3 'm4\n")
        .fails_with_code(1)
        .stderr_contains("unmatched single quote")
        .stdout_is("m1 m2 m3\n");

    ucmd()
        .args(&["-n1", "echo"])
        .pipe_in("m1\nm2\nm3 \"m4")
        .fails_with_code(1)
        .stderr_contains("unmatched double quote")
        .stdout_is("m1\nm2\nm3\n");

    // With -x only a batch that is already complete runs: it was started
    // before the quote. Anything shorter is dropped.
    ucmd()
        .args(&["-x", "echo"])
        .pipe_in("m1 m2\nm3 'm4\n")
        .fails_with_code(1)
        .stderr_contains("unmatched single quote")
        .no_stdout();

    // The GNU testsuite's unmatched-n2-x case: one argument is pending, which
    // is not a full -n2 batch, so nothing is run.
    ucmd()
        .args(&["-n2", "-x", "echo"])
        .pipe_in("one\n\"two\nthree\n")
        .fails_with_code(1)
        .stderr_contains("unmatched double quote")
        .no_stdout();

    ucmd()
        .args(&["-n2", "-x", "echo"])
        .pipe_in("m1 m2 m3 'm4\n")
        .fails_with_code(1)
        .stderr_contains("unmatched single quote")
        .stdout_is("m1 m2\n");

    ucmd()
        .args(&["-n1", "-x", "echo"])
        .pipe_in("m1 m2 'm3\n")
        .fails_with_code(1)
        .stderr_contains("unmatched single quote")
        .stdout_is("m1\nm2\n");

    ucmd()
        .args(&["-L1", "-x", "echo"])
        .pipe_in("m1 m2\n'm3\n")
        .fails_with_code(1)
        .stderr_contains("unmatched single quote")
        .stdout_is("m1 m2\n");

    // No argument was read before the quote, so there is nothing to run.
    ucmd()
        .arg("echo")
        .pipe_in("'m4\n")
        .fails_with_code(1)
        .stderr_contains("unmatched single quote")
        .no_stdout();

    // -I runs every line as it is read, so the line before the bad one ran.
    ucmd()
        .args(&["-I", "{}", "echo", "[{}]"])
        .pipe_in("m1\nm2 \"m3\n")
        .fails_with_code(1)
        .stderr_contains("unmatched double quote")
        .stdout_is("[m1]\n");
}

#[test]
fn xargs_quotes_cannot_span_lines() {
    let temp_file = tempfile::NamedTempFile::new().unwrap();

    for quote in ['\'', '"'] {
        std::fs::write(
            temp_file.path(),
            format!("alpha{quote}beta\ngamma{quote}\n"),
        )
        .unwrap();

        ucmd()
            .args(&["-a", &temp_file.path().to_string_lossy()])
            .fails_with_code(1)
            .stderr_contains("unmatched")
            .no_stdout();
    }
}

#[test]
fn xargs_zero_lines() {
    ucmd()
        .args(&[
            "-L0",
            &path_to_testing_commandline(),
            "-",
            "--print_stdin",
            "--no_print_cwd",
        ])
        // Empty stdin: -L0 is rejected before reading input, so writing
        // actual content races with xargs exiting and causes a broken pipe.
        .pipe_in("")
        .fails_with_code(1)
        .stderr_contains("Value must be > 0, not: 0")
        .no_stdout();
}

#[test]
fn xargs_replace() {
    // Like GNU, an attached `=` is part of the replace string.
    ucmd()
        .args(&["-i={}", "echo", "{} bar"])
        .pipe_in("foo")
        .succeeds()
        .stdout_only("{} bar\n");

    ucmd()
        .args(&["-i={}", "echo", "={} bar"])
        .pipe_in("foo")
        .succeeds()
        .stdout_only("foo bar\n");

    ucmd()
        .args(&["-i_", "echo", "_ bar"])
        .pipe_in("foo")
        .succeeds()
        .stdout_contains("foo bar");

    ucmd()
        .args(&["--replace=_", "echo", "_ _ bar"])
        .pipe_in("foo")
        .succeeds()
        .stdout_contains("foo foo bar");

    ucmd()
        .args(&["-i_", "echo", "_ _ bar"])
        .pipe_in("foo")
        .succeeds()
        .stdout_contains("foo foo bar");

    ucmd()
        .args(&["-i", "echo", "{} {} bar"])
        .pipe_in("foo")
        .succeeds()
        .stdout_contains("foo foo bar");

    ucmd()
        .args(&["-I={}", "echo", "{} bar {}"])
        .pipe_in("foo")
        .succeeds()
        .stdout_contains("foo bar foo");

    // Combine the two options to see which one wins
    ucmd()
        .args(&["-I=_", "-i", "echo", "{} bar {}"])
        .pipe_in("foo")
        .succeeds()
        .stdout_contains("foo bar foo");

    // other order
    ucmd()
        .args(&["-i", "-I=_", "echo", "{} bar {}"])
        .pipe_in("foo")
        .succeeds()
        .stdout_contains("{} bar {}");

    ucmd()
        .args(&["-i", "-I", "_", "echo", "{} bar _"])
        .pipe_in("foo")
        .succeeds()
        .stdout_contains("{} bar foo");

    ucmd()
        .args(&["-I", "-_", "echo", "-_ bar"])
        .pipe_in("foo")
        .succeeds()
        .stdout_contains("foo bar");

    // Expected to fail
    ucmd()
        .args(&["-I", "echo", "_ _ bar"])
        .pipe_in("foo")
        .fails()
        .stderr_contains("Error: Command not found");
}

#[test]
fn xargs_replace_default_command() {
    // The default command is echo with no initial arguments, so the replace
    // token never appears and each input item should produce a blank line.
    for args in [vec!["-I", "R"], vec!["-i"], vec!["--replace"]] {
        ucmd()
            .args(&args)
            .pipe_in("hello\nworld\n")
            .succeeds()
            .stdout_only("\n\n");
    }

    ucmd()
        .args(&["-I", "R", "echo"])
        .pipe_in("hello\nworld\n")
        .succeeds()
        .stdout_only("\n\n");

    ucmd()
        .args(&["-I", "R", "echo", "R"])
        .pipe_in("hello\nworld\n")
        .succeeds()
        .stdout_only("hello\nworld\n");
}

#[test]
fn xargs_replace_multiple_lines() {
    ucmd()
        .args(&["-I", "_", "echo", "[_]"])
        .pipe_in("ab c\nd  ef\ng")
        .succeeds()
        .stdout_only("[ab c]\n[d  ef]\n[g]\n");

    ucmd()
        .args(&["-I", "{}", "echo", "{} {} foo"])
        .pipe_in("bar\nbaz")
        .succeeds()
        .stdout_only("bar bar foo\nbaz baz foo\n");

    ucmd()
        .args(&["-I", "non-exist", "echo"])
        .pipe_in("abc\ndef\ng")
        .succeeds()
        .stdout_only("\n\n\n");
}

#[test]
fn xargs_help() {
    for option_style in ["-h", "--help"] {
        ucmd()
            .args(&[option_style])
            .succeeds()
            .no_stderr()
            .stdout_contains("--help");
    }
}

// Do not regress to:
//
// ❯ xargs --version
// Error: xargs 0.7.0
//
// Same for help above.
#[test]
fn xargs_version() {
    for option_style in ["-V", "--version"] {
        let output = ucmd().args(&[option_style]).succeeds();
        let result = output.no_stderr();
        assert!(
            result.stdout_str().starts_with("xargs "),
            "expected stdout to start with 'xargs ', got: {:?}",
            result.stdout_str()
        );
    }
}

#[test]
fn xargs_eof() {
    for option_style in [vec!["-ecd"], vec!["-E", "cd"], vec!["--eof=cd"]] {
        ucmd()
            .args(option_style.as_slice())
            .pipe_in("ab cd ef")
            .succeeds()
            .stdout_only("ab\n");
    }

    ucmd()
        .args(&["-E", "-end"])
        .pipe_in("ab -end ef")
        .succeeds()
        .stdout_only("ab\n");
}

#[test]
fn xargs_empty_eof() {
    for option_style in [vec!["-E", ""], vec!["--eof="]] {
        ucmd()
            .args(option_style.as_slice())
            .arg("-n1")
            .pipe_in("a\n''\nb\nc\n")
            .succeeds()
            .stdout_only("a\n\nb\nc\n");
    }
}

#[test]
fn xargs_bare_eof_disables_marker() {
    // -e and --eof without a value mean "no EOF string", so "{}" is an ordinary item
    for flag in ["-e", "--eof"] {
        ucmd()
            .arg(flag)
            .pipe_in("ab {} ef")
            .succeeds()
            .stdout_only("ab {} ef\n");
    }
}

#[test]
fn xargs_eof_does_not_consume_next_option() {
    // GNU: -e and --eof take an optional attached or --eof= value, and do not
    // swallow a following option. `xargs --eof -l` still enables line mode.
    // `-E` is different: it requires a value, so `-E -l` uses "-l" as the EOF string.
    for flag in ["-e", "--eof"] {
        ucmd()
            .args(&[flag, "-l"])
            .pipe_in("one\ntwo\n")
            .succeeds()
            .stdout_only("one\ntwo\n");
    }
}

#[test]
fn xargs_eof_separate_word_is_the_command() {
    // GNU: a word after --eof is the command, not the EOF string.
    ucmd()
        .args(&["--eof", "echo", "X"])
        .pipe_in("hello\n")
        .succeeds()
        .stdout_only("X hello\n");
}

#[test]
fn xargs_eof_attached_value_keeps_equals() {
    // GNU: with the short form the attached value is taken as is, so
    // `-e=cd` sets the EOF string to "=cd" and `-e=` sets it to "=".
    ucmd()
        .arg("-e=cd")
        .pipe_in("ab =cd ef")
        .succeeds()
        .stdout_only("ab\n");
    ucmd()
        .arg("-e=")
        .pipe_in("ab = ef")
        .succeeds()
        .stdout_only("ab\n");
}

#[test]
fn xargs_eof_rewrite_leaves_command_args_alone() {
    // Option scanning stops at the command, so its own `-e...` words are
    // passed through unchanged.
    ucmd()
        .args(&["echo", "-ecd"])
        .pipe_in("a b")
        .succeeds()
        .stdout_only("-ecd a b\n");
}

#[test]
fn xargs_eof_attached_hyphen_value() {
    for flag in ["-e-end", "--eof=-end"] {
        ucmd()
            .arg(flag)
            .pipe_in("ab -end ef")
            .succeeds()
            .stdout_only("ab\n");
    }
}

#[test]
fn xargs_eof_with_delimiter() {
    ucmd()
        .args(&["-0", "-Ecd"])
        .pipe_in("ab\0cd\0ef")
        .succeeds()
        .stdout_only("ab cd ef\n");
}

#[test]
fn xargs_arg_file_missing_strips_errno() {
    // A missing --arg-file should fail with a message naming the path and
    // must *not* expose the trailing "(os error N)" detail — matching GNU
    // xargs. The OS wording differs (Unix: "No such file or directory",
    // Windows: "The system cannot find the path specified."), so we assert
    // only the portable parts: our "Failed to open <path>:" wrapper is
    // present and the "(os error N)" suffix is gone. See issue #811.
    const MISSING: &str = "/no/such/findutils-test-path";
    ucmd()
        .args(&["--arg-file", MISSING, "echo"])
        .fails_with_code(1)
        .stderr_contains("Failed to open")
        .stderr_contains(MISSING)
        .stderr_str_check(|s| !s.contains("(os error"));
}

#[rstest::rstest]
#[case("-a")]
#[case("--arg-file")]
fn xargs_arg_file_starting_with_dash(#[case] opt: &str) {
    let temp_dir = tempfile::tempdir().unwrap();
    std::fs::write(temp_dir.path().join("-foo"), b"hello\n").unwrap();

    ucmd()
        .current_dir(temp_dir.path())
        .args(&[opt, "-foo", "echo"])
        .succeeds()
        .stdout_is("hello\n");
}

#[test]
fn xargs_delimiter_dash() {
    ucmd()
        .args(&["-d", "-", "echo"])
        .pipe_in("a-b-c")
        .succeeds()
        .stdout_is("a b c\n");
}

#[rstest::rstest]
#[case("-n", "-1", "invalid digit")]
#[case("-s", "-1", "invalid digit")]
#[case("-L", "-1", "invalid digit")]
#[case("-P", "-1", "invalid digit")]
#[case("--delimiter", "-1", "Delimiter must be one byte")]
fn xargs_negative_numeric_option_rejected_as_value(
    #[case] opt: &str,
    #[case] val: &str,
    #[case] expected_err: &str,
) {
    // Required option values starting with '-' must be parsed as the option value
    // rather than reported as unexpected argument flags (issue #985).
    ucmd()
        .args(&[opt, val, "echo"])
        .fails_with_code(1)
        .stderr_contains(expected_err)
        .stderr_str_check(|s| !s.contains("unexpected argument"));
}

#[cfg(unix)]
#[test]
fn xargs_non_utf8_argument_is_rejected_gracefully() {
    // A non-UTF-8 argument must produce a clean error, not a panic in
    // std::env::args.
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;
    ucmd()
        .arg(OsString::from_vec(vec![b'-', b'I', 0xff]))
        .fails_with_code(1)
        .stderr_contains("non-UTF-8")
        .no_stdout();
}

#[test]
fn xargs_replace_reads_quoted_lines() {
    // Like GNU: leading blanks and blank lines are skipped, quotes are
    // removed, inner and trailing blanks stay, and -E still ends the input.
    ucmd()
        .args(&[
            "-E",
            "END",
            "-I",
            "{}",
            &path_to_testing_commandline(),
            "-",
            "--no_print_cwd",
            "[{}]",
        ])
        .pipe_in("  a b  \n\n''\n\t\"q r\" x\nEND\nlast\n")
        .succeeds()
        .stdout_only(
            "args=\n--no_print_cwd\n[a b  ]\n\
            args=\n--no_print_cwd\n[]\n\
            args=\n--no_print_cwd\n[q r x]\n",
        );
}

#[test]
fn xargs_replace_unterminated_quote() {
    // An unbalanced quote in a -I line is an error, as without -I.
    ucmd()
        .args(&[
            "-I",
            "{}",
            &path_to_testing_commandline(),
            "-",
            "--no_print_cwd",
            "[{}]",
        ])
        .pipe_in("it's\nb\n")
        .fails_with_code(1)
        .stderr_contains("unmatched single quote")
        .no_stdout();
}

#[test]
fn xargs_max_lines_l_takes_only_an_attached_value() {
    // Like GNU xargs, `-l` only takes an attached value, so the next argument
    // is the command, and it works inside a cluster of short options.
    for (args, stdout) in [
        (&["-l", "echo"][..], "a b\nc\nd\n"),
        (&["-l2", "echo"][..], "a b c\nd\n"),
        (&["-l", "-r", "echo"][..], "a b\nc\nd\n"),
        (&["-rl2", "echo"][..], "a b c\nd\n"),
    ] {
        ucmd()
            .args(args)
            .pipe_in("a b\nc\nd\n")
            .succeeds()
            .stdout_only(stdout);
    }
}

#[test]
fn xargs_long_option_unique_prefix() {
    // Like GNU getopt_long, a long option can be shortened to any unique prefix.
    ucmd()
        .args(&["--max-arg=1", "echo"])
        .pipe_in("a b\n")
        .succeeds()
        .stdout_only("a\nb\n");
    ucmd()
        .args(&["--nu", "echo"])
        .pipe_in("a b\0c\0")
        .succeeds()
        .stdout_only("a b c\n");
    // The value of a shortened option is not mistaken for the command.
    ucmd()
        .args(&["--max-a", "1", "-ec", "echo"])
        .pipe_in("a b c d\n")
        .succeeds()
        .stdout_only("a\nb\n");
    // An ambiguous prefix is still an error.
    ucmd()
        .args(&["--max", "1", "echo"])
        .fails_with_code(1)
        .no_stdout()
        .stderr_contains("unexpected argument '--max' found");
}

#[test]
#[cfg(unix)]
fn xargs_eof_seekable_stdin() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    let mut tmp = tempfile::NamedTempFile::new().unwrap();
    tmp.write_all(b"h1\nSTOP\nh2\nh3\n").unwrap();

    let script = format!("{} -E STOP echo; cat", env!("CARGO_BIN_EXE_xargs"));
    let output = Command::new("sh")
        .args(["-c", &script])
        .stdin(Stdio::from(std::fs::File::open(tmp.path()).unwrap()))
        .output()
        .unwrap();

    assert!(output.status.success());
    assert_eq!(String::from_utf8_lossy(&output.stdout), "h1\nh2\nh3\n");
}

/// Runs `xargs` on five commands that each log their start and then wait for
/// `gate` to go away, and hands the process and a way to count the commands
/// started so far to `check`. Returns the exit status once the gate is open.
#[cfg(unix)]
fn with_gated_commands(
    options: &[&str],
    check: impl FnOnce(nix::unistd::Pid, &dyn Fn(usize)),
) -> std::process::ExitStatus {
    use std::time::{Duration, Instant};

    let dir = tempfile::tempdir().unwrap();
    let items = dir.path().join("items");
    std::fs::write(&items, "v w x y z").unwrap();
    let gate = dir.path().join("gate");
    std::fs::write(&gate, "").unwrap();
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_xargs"))
        .current_dir(dir.path())
        .arg("-a")
        .arg(&items)
        .args(options)
        .args(["-n1", "sh", "-c"])
        .arg("echo >> started; while [ -e gate ]; do sleep 0.02; done")
        .spawn()
        .unwrap();
    let started = || std::fs::read(dir.path().join("started")).map_or(0, |log| log.len());
    // Waits for `expected` commands, then makes sure that no other one follows.
    let expect_started = |expected: usize| {
        let deadline = Instant::now() + Duration::from_secs(20);
        while started() < expected && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        std::thread::sleep(Duration::from_millis(200));
        assert_eq!(started(), expected);
    };
    check(
        nix::unistd::Pid::from_raw(child.id().try_into().unwrap()),
        &expect_started,
    );
    std::fs::remove_file(gate).unwrap();
    child.wait().unwrap()
}

#[test]
#[cfg(unix)]
fn xargs_sigusr1_raises_max_procs() {
    use nix::sys::signal::{kill, Signal};

    let status = with_gated_commands(&["-P1"], |xargs, expect_started| {
        expect_started(1);
        kill(xargs, Signal::SIGUSR1).unwrap();
        expect_started(2);
        kill(xargs, Signal::SIGUSR1).unwrap();
        expect_started(3);
    });
    assert!(status.success());
}

#[test]
#[cfg(unix)]
fn xargs_sigusr2_lowers_max_procs_down_to_one() {
    use nix::sys::signal::{kill, Signal};

    let status = with_gated_commands(&["-P2"], |xargs, expect_started| {
        expect_started(2);
        // The limit stops at one, so raising it twice leaves room for a third.
        for _ in 0..3 {
            kill(xargs, Signal::SIGUSR2).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        kill(xargs, Signal::SIGUSR1).unwrap();
        expect_started(2);
        kill(xargs, Signal::SIGUSR1).unwrap();
        expect_started(3);
    });
    assert!(status.success());
}

#[test]
#[cfg(unix)]
fn xargs_without_max_procs_is_killed_by_sigusr() {
    use nix::sys::signal::{kill, Signal};
    use std::os::unix::process::ExitStatusExt;

    for signal in [Signal::SIGUSR1, Signal::SIGUSR2] {
        let status = with_gated_commands(&[], |xargs, expect_started| {
            expect_started(1);
            kill(xargs, signal).unwrap();
        });
        assert_eq!(status.signal(), Some(signal as i32));
    }
}
