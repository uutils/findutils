// Use of this source code is governed by a MIT-style license that can be
// found in the LICENSE file or at https://opensource.org/licenses/MIT.

use clap_mangen::Man;
use findutils::{locate, updatedb, xargs};
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::Path;

fn main() -> io::Result<()> {
    let dir = std::env::args_os()
        .nth(1)
        .ok_or_else(|| io::Error::other("usage: cargo run --example manpages -- DIRECTORY"))?;
    generate(Path::new(&dir))
}

fn generate(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    // find has its own expression parser rather than a clap command.
    fs::write(dir.join("find.1"), include_bytes!("../docs/man/find.1"))?;
    let locate = locate::uu_app().long_about(
        "Search names recorded by updatedb. New or removed files are reflected only \
         after the database is refreshed. By default any matching substring is sufficient.",
    );
    let updatedb = updatedb::uu_app().long_about(
        "Use --option=value to set each option. The database may reveal names of files \
         its readers cannot access. Choose its location and permissions accordingly.",
    );
    let xargs = xargs::xargs_command().long_about(
        "Append input items to the command arguments. By default blanks and newlines \
         separate items, and quotes and backslashes protect literal characters. \
         Without a command, print each batch of arguments separated by spaces.",
    );
    for (command, extra) in [
        (locate, include_str!("../docs/man/locate.extra")),
        (updatedb, include_str!("../docs/man/updatedb.extra")),
        (xargs, include_str!("../docs/man/xargs.extra")),
    ] {
        // clap falls back to the argument ID in --help, but clap_mangen
        // needs explicit value names to show which options take arguments.
        let command = command.mut_args(|arg| {
            if arg.get_action().takes_values() && arg.get_value_names().is_none() {
                let id = arg.get_id().clone();
                arg.value_name(id)
            } else {
                arg
            }
        });
        let page = Man::new(command)
            .date("2026-12-24")
            .manual("uutils findutils");
        let mut file = File::create(dir.join(page.get_filename()))?;
        page.render(&mut file)?;
        file.write_all(extra.as_bytes())?;
    }
    Ok(())
}

#[test]
fn generates_all_four_pages() {
    let dir = tempfile::tempdir().unwrap();
    generate(dir.path()).unwrap();
    for (name, option) in [
        ("find", "newerXY"),
        ("locate", "<regextype>"),
        ("updatedb", "<prunepaths>"),
        ("xargs", "<delimiter>"),
    ] {
        let page = fs::read_to_string(dir.path().join(format!("{name}.1"))).unwrap();
        assert!(page.contains(option), "{name} lacks {option}");
        assert!(page.contains("EXAMPLES"), "{name} lacks examples");
    }
}
