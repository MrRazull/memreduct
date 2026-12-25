//! Native status timing for the release checks. Each child has its own cold
//! process, with a warm file cache. No commands are taken from the caller.
use std::io::{self, Write};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

fn sample(slot: char, pair: i32) -> io::Result<()> {
    let exe = Path::new(if slot == 'A' { "A.exe" } else { "B.exe" }).canonicalize()?;
    let mut command = Command::new(exe);
    command.args(["--status", "--json"]).stdin(Stdio::null())
        .stdout(Stdio::piped()).stderr(Stdio::piped()).creation_flags(0x0800_0000);
    let start = Instant::now();
    let output = command.output()?;
    let nanoseconds = start.elapsed().as_nanos();
    if !output.status.success() || !output.stderr.is_empty() || output.stdout.len() > 4096 {
        return Err(io::Error::other("unexpected status, stderr or output size"));
    }
    let line = std::str::from_utf8(&output.stdout)
        .map_err(|_| io::Error::other("status is not UTF-8"))?.trim();
    if !line.starts_with('{') || !line.ends_with('}') || line.contains(['\n','\r','\t']) {
        return Err(io::Error::other("expected one status JSON object"));
    }
    writeln!(io::stdout().lock(), "{pair}\t{slot}\t{nanoseconds}\t{line}")
}

fn main() -> io::Result<()> {
    // Ten warm-up pairs then eighty measured. Preserve every observation.
    for pair in -9..=80 {
        for slot in if pair % 2 == 0 { ['B', 'A'] } else { ['A', 'B'] } {
            sample(slot, pair)?;
        }
    }
    Ok(())
}
