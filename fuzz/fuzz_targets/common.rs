// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

//! What the differential fuzzers share.

use std::ffi::OsString;
use std::process::Command;

use libfuzzer_sys::arbitrary::{Result, Unstructured};
use uufuzz::{compare_result, generate_and_run_uumain, run_gnu_cmd, CommandResult};

/// The reference binary: `$GNU_FIND` or `$GNU_XARGS`, else the one in `PATH`.
/// Panics unless it is the GNU one, as comparing uutils with itself would
/// never find anything.
fn gnu_program(name: &str) -> String {
    let variable = format!("GNU_{}", name.to_uppercase());
    let mut program = std::env::var(&variable).unwrap_or_else(|_| name.to_string());
    // A relative path would no longer work in the new directory.
    if program.contains('/') {
        let path = std::path::absolute(&program).unwrap();
        program = path.into_os_string().into_string().unwrap();
    }
    let version = Command::new(&program)
        .arg("--version")
        .output()
        .unwrap_or_else(|e| panic!("cannot run {program}: {e}"))
        .stdout;
    assert!(
        String::from_utf8_lossy(&version).contains("GNU findutils"),
        "{program} is not from GNU findutils, set {variable} to one that is"
    );
    program
}

/// Returns the reference binary, after moving to a new directory. It outlives
/// the fuzzer, which may well crash, so all of them are in `findutils-fuzz` in
/// the temporary directory.
pub fn set_up(name: &str) -> String {
    let gnu_program = gnu_program(name);
    // What the GNU one gets from uufuzz.
    std::env::set_var("LC_ALL", "C");
    let parent = std::env::temp_dir().join("findutils-fuzz");
    std::fs::create_dir_all(&parent).unwrap();
    let directory = tempfile::tempdir_in(parent).unwrap().keep();
    std::env::set_current_dir(directory).unwrap();
    gnu_program
}

pub fn pick<'a>(u: &mut Unstructured<'_>, choices: &[&'a str]) -> Result<&'a str> {
    u.choose(choices).copied()
}

/// Runs both implementations in the current directory and panics if their
/// exit status or their output, once passed through `normalize`, differ.
pub fn compare(
    name: &str,
    gnu_program: &str,
    args: &[String],
    main: fn(&[&str]) -> i32,
    normalize: fn(String) -> String,
) {
    let args: Vec<OsString> = std::iter::once(name)
        .chain(args.iter().map(String::as_str))
        .map(OsString::from)
        .collect();
    let mut ours = generate_and_run_uumain(
        &args,
        move |args| {
            let args: Vec<String> = args.map(|arg| arg.into_string().unwrap()).collect();
            main(&args.iter().map(String::as_str).collect::<Vec<_>>())
        },
        None,
    );
    let mut gnu =
        run_gnu_cmd(gnu_program, &args[1..], false, None).expect("cannot run the GNU program");
    for CommandResult { stdout, .. } in [&mut ours, &mut gnu] {
        // The brackets keep `compare_result` from ignoring the blanks at both ends.
        *stdout = format!("[{}]", normalize(std::mem::take(stdout)));
    }
    // The wording of the messages is not compared, only printed.
    compare_result(name, &format!("{:?}", &args[1..]), None, &ours, &gnu, false);
}
