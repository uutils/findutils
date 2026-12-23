// Use of this source code is governed by a MIT-style
// license that can be found in the LICENSE file or at
// https://opensource.org/licenses/MIT.

// spell-checker:ignore ipath iname regextype xtype lname ilname samefile newermt mmin noleaf

#![no_main]

use std::fs::{self, File, Permissions};
use std::io::Write;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::process::Command;
use std::sync::OnceLock;
use std::time::{Duration, SystemTime};

use findutils::find::{find_main, StandardDependencies};
use libfuzzer_sys::arbitrary::{Result, Unstructured};
use libfuzzer_sys::fuzz_target;

mod common;

const START_PATHS: &[&str] = &[
    ".",
    "tree",
    "tree/",
    "./tree/sub",
    "tree//sub",
    "tree/link_dir",
    "tree/dangling",
    "missing",
];
const PATTERNS: &[&str] = &[
    "*",
    "",
    "a*",
    "*.txt",
    "?",
    "[a-c]*",
    "[!a]*",
    "[^a]*",
    "[]x]*",
    "[",
    "[a",
    "\\*",
    "\\",
    "a\\",
    "[[:digit:]]*",
    ".*",
    "*sub*",
    "tree/*",
    "./tree/*",
    "*/b?d",
    "SUB",
    "tree",
    "x[y]",
    "x\\[y\\]",
    "with space",
    "*/",
    "**",
];
const REGEXES: &[&str] = &[
    ".*",
    ".*/a.*",
    "tree/[a-c]+",
    ".*\\.txt",
    ".*\\(sub\\|deep\\).*",
    ".*(sub|deep).*",
    ".*/b?d",
    "tree",
    "[",
    "a\\{1,2\\}",
    ".*[0-9]+",
    ".*/.",
    "\\(",
    "(",
    "+",
    "*",
    ".*\\w",
    "^tree.*$",
    "",
];
// The types that find lacks are left out, they would hide other differences.
const REGEX_TYPES: &[&str] = &["emacs", "posix-basic", "posix-extended", "grep", "bogus"];
const TYPES: &[&str] = &[
    "f", "d", "l", "p", "s", "b", "c", "f,d", "l,f", "f,", ",", "ff", "x", "",
];
const SIGNS: &[&str] = &["", "+", "-"];
const NUMBERS: &[&str] = &[
    "0",
    "1",
    "2",
    "3",
    "7",
    "01",
    "512",
    "1.5",
    "0.5",
    "",
    "x",
    "1x",
    "+1",
    "9223372036854775807",
    "18446744073709551616",
];
const SIZE_UNITS: &[&str] = &["", "c", "w", "b", "k", "M", "G", "T", "z", "cc"];
const PERMISSIONS: &[&str] = &[
    "644",
    "0",
    "000",
    "755",
    "4755",
    "7777",
    "10000",
    "u=rw",
    "u+w",
    "g-w",
    "a=r",
    "o=",
    "=",
    "+x",
    "u=r,g=r",
    "u=g",
    "a+X",
    "u+s",
    "+t",
    "u",
    "8",
    "",
    "u=rwx,go=rx",
    ",",
];
const DIRECTIVES: &[&str] = &[
    "p", "f", "h", "P", "H", "s", "b", "k", "m", "M", "d", "D", "i", "n", "l", "y", "Y", "u", "g",
    "U", "G", "F", "S", "t", "T@", "TY", "Tm", "Td", "TH", "TT", "T+", "Tj", "Ta", "Tb", "Tc",
    "Ts", "TD", "Tk", "TZ", "%", "q", "T", "",
];
const FLAGS: &[&str] = &["", "", "", "-", "0", "#", "+", " ", "-0"];
const WIDTHS: &[&str] = &["", "", "", "1", "12", ".3", "12.3", ".0", "."];
const LITERALS: &[&str] = &[
    " ", ":", "\\t", "\\\\", "\\101", "\\0", "\\n", "\\q", "\\1234", "\\8", "\\", "text",
];
const REFERENCES: &[&str] = &[
    "tree/a",
    "tree/sub",
    "tree/link_file",
    "tree/dangling",
    "missing",
];
const DATES: &[&str] = &[
    "2001-02-03",
    "2001-02-03 04:05:06",
    "@1000000000",
    "2015-06-07T08:09:10",
    "nonsense",
    "",
];

fn pick<'a>(u: &mut Unstructured<'_>, choices: &[&'a str]) -> Result<&'a str> {
    u.choose(choices).copied()
}

fn number(u: &mut Unstructured<'_>) -> Result<String> {
    // Mostly valid numbers, which sit at the front of the list.
    let numbers = if u.ratio(4, 5)? {
        &NUMBERS[..5]
    } else {
        NUMBERS
    };
    Ok(format!("{}{}", pick(u, SIGNS)?, pick(u, numbers)?))
}

/// A `-printf` format. It ends in a newline so that the output of each file
/// can be told apart, whatever the order in which files are visited.
fn format(u: &mut Unstructured<'_>) -> Result<String> {
    let mut format = String::new();
    for _ in 0..u.int_in_range(1..=4)? {
        if u.ratio(1, 3)? {
            format += pick(u, LITERALS)?;
        } else {
            format += &format!(
                "%{}{}{}",
                pick(u, FLAGS)?,
                pick(u, WIDTHS)?,
                pick(u, DIRECTIVES)?
            );
        }
    }
    Ok(format + "\\n")
}

fn push(args: &mut Vec<String>, words: &[&str]) {
    args.extend(words.iter().map(ToString::to_string));
}

fn primary(u: &mut Unstructured<'_>, args: &mut Vec<String>) -> Result<()> {
    match u.int_in_range(0..=24)? {
        0 | 1 => {
            let test = pick(u, &["-name", "-iname", "-path", "-ipath", "-wholename"])?;
            push(args, &[test, pick(u, PATTERNS)?]);
        }
        2 => push(
            args,
            &[pick(u, &["-lname", "-ilname"])?, pick(u, PATTERNS)?],
        ),
        3 => {
            if u.arbitrary()? {
                push(args, &["-regextype", pick(u, REGEX_TYPES)?]);
            }
            push(args, &[pick(u, &["-regex", "-iregex"])?, pick(u, REGEXES)?]);
        }
        4 | 5 => push(args, &[pick(u, &["-type", "-xtype"])?, pick(u, TYPES)?]),
        6 | 7 => {
            let size = number(u)? + pick(u, SIZE_UNITS)?;
            push(args, &["-size", &size]);
        }
        8 | 9 => {
            let mode = pick(u, &["", "-", "/"])?.to_string() + pick(u, PERMISSIONS)?;
            push(args, &["-perm", &mode]);
        }
        10 => {
            let test = pick(u, &["-links", "-uid", "-gid", "-inum"])?;
            push(args, &[test, &number(u)?]);
        }
        11 => push(args, &[pick(u, &["-mtime", "-mmin"])?, &number(u)?]),
        12 => push(
            args,
            &[pick(u, &["-newer", "-samefile"])?, pick(u, REFERENCES)?],
        ),
        13 => push(args, &["-newermt", pick(u, DATES)?]),
        14 => {
            let test = pick(
                u,
                &[
                    "-empty",
                    "-readable",
                    "-writable",
                    "-executable",
                    "-nouser",
                    "-true",
                    "-false",
                ],
            )?;
            push(args, &[test]);
        }
        15 | 16 => {
            let option = pick(u, &["-maxdepth", "-mindepth"])?;
            let depth = pick(u, &["0", "1", "2", "3", "-1", "+1", "x", ""])?;
            push(args, &[option, depth]);
        }
        17 => {
            let option = pick(u, &["-depth", "-d", "-xdev", "-noleaf", "-follow"])?;
            push(args, &[option]);
        }
        18 => push(args, &["-prune"]),
        19 => push(args, &[pick(u, &["-print", "-print0"])?]),
        20..=22 => push(args, &["-printf", &format(u)?]),
        23 => {
            let command = pick(u, &["echo", "true", "false", "./missing"])?;
            push(
                args,
                &["-exec", command, pick(u, &["{}", "a{}b{}", "x"])?, ";"],
            );
        }
        // An unknown predicate, a missing argument, a stray word...
        _ => push(
            args,
            &[pick(
                u,
                &["-bogus", "-name", "-exec", "word", "", "-", "-size"],
            )?],
        ),
    }
    Ok(())
}

fn expression(u: &mut Unstructured<'_>, args: &mut Vec<String>, depth: u8) -> Result<()> {
    for i in 0..u.int_in_range(1..=3)? {
        if i > 0 {
            push(args, pick_operator(u)?);
        }
        if u.ratio(1, 5)? {
            push(args, &[pick(u, &["!", "-not"])?]);
        }
        if depth > 0 && u.ratio(1, 5)? {
            push(args, &["("]);
            expression(u, args, depth - 1)?;
            // Now and then leave it open.
            if !u.ratio(1, 20)? {
                push(args, &[")"]);
            }
        } else {
            primary(u, args)?;
        }
    }
    Ok(())
}

fn pick_operator(u: &mut Unstructured<'_>) -> Result<&'static [&'static str]> {
    let operators: &[&[&str]] = &[
        &[],
        &["-a"],
        &["-o"],
        &[","],
        &["-and"],
        &["-or"],
        &["-o", "-o"],
    ];
    u.choose(operators).copied()
}

fn arguments(u: &mut Unstructured<'_>) -> Result<Vec<String>> {
    let mut args = Vec::new();
    if u.ratio(1, 3)? {
        push(&mut args, &[pick(u, &["-H", "-L", "-P", "-O2", "--"])?]);
    }
    for _ in 0..u.int_in_range(0..=2)? {
        push(&mut args, &[pick(u, START_PATHS)?]);
    }
    if u.ratio(9, 10)? {
        expression(u, &mut args, 2)?;
    }
    Ok(args)
}

/// Fills the current directory with files that tell the tests apart. Their
/// times are fixed and far from the thresholds of `-mtime` and the like.
fn create_tree() -> std::io::Result<()> {
    let time = |seconds| SystemTime::UNIX_EPOCH + Duration::from_secs(seconds);
    fs::create_dir_all("tree/sub/deep")?;
    fs::create_dir("tree/empty_dir")?;
    fs::create_dir("tree/.hidden")?;
    for (path, size, mode, seconds) in [
        ("tree/a", 0, 0o644, 1_000_000_000),
        ("tree/b.txt", 1, 0o600, 1_433_664_550),
        ("tree/SUB", 511, 0o755, 981_173_106),
        ("tree/x[y]", 512, 0o444, 86_400),
        ("tree/*", 513, 0o4755, 0),
        ("tree/with space", 1024, 0o2644, 1_600_000_000),
        ("tree/sub/bad", 1025, 0o000, 1_000_000_001),
        ("tree/sub/c1.txt", 4097, 0o666, 1_234_567_890),
        ("tree/sub/deep/abc", 70_000, 0o777, 1_300_000_000),
        ("tree/.hidden/.x", 2, 0o640, 1_111_111_111),
    ] {
        let mut file = File::create(path)?;
        file.write_all(&vec![b'z'; size])?;
        file.set_modified(time(seconds))?;
        // Some file systems only settle the block count then.
        file.sync_all()?;
        fs::set_permissions(path, Permissions::from_mode(mode))?;
    }
    fs::hard_link("tree/a", "tree/sub/a_again")?;
    symlink("b.txt", "tree/link_file")?;
    symlink("sub", "tree/link_dir")?;
    symlink("nowhere", "tree/dangling")?;
    symlink("itself", "tree/itself")?;
    // No link to a parent directory: the loops of -L are a known difference.
    // Only the time of a link itself is left to set, which std cannot do.
    let touched = Command::new("touch")
        .args(["-h", "-d", "@1400000000", "tree/link_file", "tree/link_dir"])
        .args(["tree/dangling", "tree/itself"])
        .status()?;
    assert!(touched.success());
    for (path, mode) in [("tree/empty_dir", 0o1777), ("tree/.hidden", 0o700)] {
        fs::set_permissions(path, Permissions::from_mode(mode))?;
    }
    for path in [
        "tree/empty_dir",
        "tree/.hidden",
        "tree/sub/deep",
        "tree/sub",
        "tree",
        ".",
    ] {
        File::open(path)?.set_modified(time(1_200_000_000))?;
    }
    Ok(())
}

/// Files are visited in the order of the directory, which may differ.
fn sort_records(output: String) -> String {
    let mut records: Vec<_> = output.split_inclusive(['\n', '\0']).collect();
    records.sort_unstable();
    records.concat()
}

fn main(args: &[&str]) -> i32 {
    find_main(args, &StandardDependencies::new())
}

fuzz_target!(|data: &[u8]| {
    static GNU_FIND: OnceLock<String> = OnceLock::new();
    let gnu_find = GNU_FIND.get_or_init(|| {
        let gnu_find = common::gnu_program("find");
        // What the GNU one gets from uufuzz.
        std::env::set_var("LC_ALL", "C");
        common::enter_new_directory();
        create_tree().unwrap();
        gnu_find
    });

    if let Ok(args) = arguments(&mut Unstructured::new(data)) {
        common::compare("find", gnu_find, &args, main, sort_records);
    }
});
