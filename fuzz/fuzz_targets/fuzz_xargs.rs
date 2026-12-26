// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

#![no_main]

use std::sync::OnceLock;

use findutils::xargs::xargs_main;
use libfuzzer_sys::arbitrary::{Result, Unstructured};
use libfuzzer_sys::fuzz_target;

mod common;
use common::pick;

const INPUT_FILE: &str = "input";
const PIECES: &[&str] = &[
    "a",
    "bc",
    "word",
    " ",
    "  ",
    "\t",
    "\n",
    "\n\n",
    " \n",
    "'",
    "\"",
    "\\",
    "\\\n",
    "\\ ",
    "''",
    "\"\"",
    "'q r'",
    "\"s t\"",
    "\0",
    "_",
    "EOF",
    "{}",
    "\r",
    "\u{b}",
    "é",
    "longer-word",
    ",",
];
const NUMBERS: &[&str] = &["1", "2", "3", "5", "0", "-1", "x", "", "+2", "2x"];
const SIZES: &[&str] = &["10", "20", "40", "60", "100", "1000", "x", "99999999999"];
const DELIMITERS: &[&str] = &[
    ",", "\\n", "\\0", "\\t", "a", " ", "\\\\", "\\x2c", "\\054", "ab", "", "\\q",
];
const MARKERS: &[&str] = &["{}", "_", "a", "X"];
/// Shows where each argument starts and ends.
const SHOW: &str = "printf '[%s]' \"$@\"; echo";

/// `option` followed by its value, attached or not.
fn with_value(u: &mut Unstructured<'_>, option: &str, values: &[&str]) -> Result<Vec<String>> {
    let value = pick(u, values)?;
    Ok(if u.arbitrary()? {
        vec![option.to_string(), value.to_string()]
    } else {
        let equals = if option.starts_with("--") { "=" } else { "" };
        vec![format!("{option}{equals}{value}")]
    })
}

fn option(u: &mut Unstructured<'_>) -> Result<Vec<String>> {
    match u.int_in_range(0..=9)? {
        0 => Ok(vec![pick(u, &["-0", "--null"])?.to_string()]),
        1 => {
            let option = pick(u, &["-d", "--delimiter"])?;
            with_value(u, option, DELIMITERS)
        }
        2 => {
            let option = pick(u, &["-n", "--max-args"])?;
            with_value(u, option, NUMBERS)
        }
        3 => with_value(u, "-L", NUMBERS),
        4 => Ok(vec![format!(
            "{}{}",
            pick(u, &["-l", "--max-lines="])?,
            pick(u, NUMBERS)?
        )]),
        5 => with_value(u, "-I", MARKERS),
        6 => Ok(vec![format!(
            "{}{}",
            pick(u, &["-i", "--replace="])?,
            pick(u, MARKERS)?
        )]),
        7 => {
            let option = pick(u, &["-s", "--max-chars"])?;
            with_value(u, option, SIZES)
        }
        8 => {
            let option = pick(u, &["-E", "-e", "--eof"])?;
            let marker = pick(u, &["_", "EOF", "a", ""])?;
            Ok(match option {
                "-E" => vec![option.to_string(), marker.to_string()],
                "-e" => vec![format!("-e{marker}")],
                _ => vec![format!("--eof={marker}")],
            })
        }
        _ => {
            let flags = [
                "-x",
                "--exit",
                "-r",
                "--no-run-if-empty",
                "-t",
                "-P1",
                "-bogus",
                "-n",
            ];
            Ok(vec![pick(u, &flags)?.to_string()])
        }
    }
}

fn command(u: &mut Unstructured<'_>) -> Result<Vec<&'static str>> {
    let mut command = match u.int_in_range(0..=9)? {
        0 | 1 => vec![],
        2 => vec!["echo", "first"],
        3 => vec!["false"],
        4 => vec!["sh", "-c", "exit 255"],
        5 => vec!["./missing"],
        _ => vec!["sh", "-c", SHOW, "sh"],
    };
    if !command.is_empty() {
        for _ in 0..u.int_in_range(0..=2)? {
            command.push(pick(u, &["{}", "x{}y{}", "_", "-n", "a"])?);
        }
    }
    Ok(command)
}

fn input_and_arguments(u: &mut Unstructured<'_>) -> Result<(String, Vec<String>)> {
    let mut args = vec!["-a".to_string(), INPUT_FILE.to_string()];
    for _ in 0..u.int_in_range(0..=3)? {
        args.extend(option(u)?);
    }
    args.extend(command(u)?.into_iter().map(str::to_string));
    let mut input = String::new();
    for _ in 0..u.int_in_range(0..=12)? {
        input += pick(u, PIECES)?;
    }
    // Known differences, which would hide the others: a NUL that is not the
    // delimiter, and a quote that opens at the very end.
    // The last delimiter given wins, and the value of -d may be the next argument.
    let is_delimiter = |arg: &String| {
        ["-0", "--null", "-d", "--delimiter"]
            .iter()
            .any(|option| arg.starts_with(option))
    };
    let delimited_by_nul =
        args.iter()
            .rposition(is_delimiter)
            .is_some_and(|last| match args[last].as_str() {
                "-0" | "--null" => true,
                "-d" | "--delimiter" => args.get(last + 1).is_some_and(|value| value == "\\0"),
                attached => attached.ends_with("\\0"),
            });
    if !delimited_by_nul {
        input = input.replace('\0', "");
    }
    if input.ends_with(['"', '\'']) {
        input.push('\n');
    }
    Ok((input, args))
}

fuzz_target!(|data: &[u8]| {
    static GNU_XARGS: OnceLock<String> = OnceLock::new();
    let gnu_xargs = GNU_XARGS.get_or_init(|| common::set_up("xargs"));

    if let Ok((input, args)) = input_and_arguments(&mut Unstructured::new(data)) {
        // Through a file, as what `io::stdin()` buffers would leak into the
        // next run.
        std::fs::write(INPUT_FILE, &input).unwrap();
        println!("Input: {input:?}");
        common::compare("xargs", gnu_xargs, &args, xargs_main, |output| output);
    }
});
