//! Working directories of running processes, to tell whether a lane is in use.
use crate::model::{Error, Result};
use std::path::PathBuf;

fn unreadable(detail: impl std::fmt::Display) -> Error {
    Error::new(
        "process_list",
        format!("cannot read the process list: {detail}"),
    )
}

/// Processes of other users may be missing; this process never is, so a list
/// without it is an error rather than proof that nothing runs.
#[cfg(target_os = "linux")]
pub(crate) fn working_directories() -> Result<Vec<PathBuf>> {
    std::fs::read_link(format!("/proc/{}/cwd", std::process::id())).map_err(unreadable)?;
    let mut directories = Vec::new();
    for entry in std::fs::read_dir("/proc").map_err(unreadable)? {
        let entry = entry.map_err(unreadable)?;
        if entry
            .file_name()
            .to_string_lossy()
            .bytes()
            .all(|b| b.is_ascii_digit())
            && let Ok(directory) = std::fs::read_link(entry.path().join("cwd"))
        {
            directories.push(directory);
        }
    }
    Ok(directories)
}

/// Processes of other users may be missing; this process never is, so a list
/// without it is an error rather than proof that nothing runs.
#[cfg(target_os = "macos")]
pub(crate) fn working_directories() -> Result<Vec<PathBuf>> {
    // An absolute path, because cron's PATH leaves out /usr/sbin. The C locale
    // makes lsof escape every byte outside ASCII the same way.
    let listing = crate::adapter::run(
        &["/usr/sbin/lsof", "-w", "-d", "cwd", "-Fn"].map(String::from),
        std::path::Path::new("/"),
        &[("LC_ALL".into(), "C".into())],
        None,
        60,
    )
    .map_err(|e| unreadable(e.message))?;
    let listing = String::from_utf8(listing).map_err(unreadable)?;
    let own = format!("p{}", std::process::id());
    if !listing.lines().any(|line| line == own) {
        return Err(unreadable("lsof left out this process"));
    }
    listing
        .lines()
        .filter_map(|line| line.strip_prefix('n'))
        .map(unescape)
        .collect()
}

#[cfg(target_os = "macos")]
fn unescape(name: &str) -> Result<PathBuf> {
    use std::os::unix::ffi::OsStringExt;
    let mut bytes = Vec::with_capacity(name.len());
    let mut rest = name.as_bytes();
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        if byte != b'\\' {
            bytes.push(byte);
            continue;
        }
        let (decoded, used) = match rest {
            [b'\\', ..] => (b'\\', 1),
            [b'b', ..] => (8, 1),
            [b'f', ..] => (12, 1),
            [b'n', ..] => (b'\n', 1),
            [b'r', ..] => (b'\r', 1),
            [b't', ..] => (b'\t', 1),
            [b'x', high, low, ..] => (
                std::str::from_utf8(&[*high, *low])
                    .ok()
                    .and_then(|hex| u8::from_str_radix(hex, 16).ok())
                    .ok_or_else(|| unreadable(format!("unknown escape in {name}")))?,
                3,
            ),
            _ => return Err(unreadable(format!("unknown escape in {name}"))),
        };
        bytes.push(decoded);
        rest = &rest[used..];
    }
    Ok(PathBuf::from(std::ffi::OsString::from_vec(bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_a_process_in_a_directory_with_an_unusual_name() {
        let temp = tempfile::tempdir().unwrap();
        let directory = temp.path().canonicalize().unwrap().join("bø\\x ^lane");
        std::fs::create_dir(&directory).unwrap();
        let mut child = std::process::Command::new("sleep")
            .arg("60")
            .current_dir(&directory)
            .spawn()
            .unwrap();
        let found = working_directories();
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(found.unwrap().contains(&directory));
    }
}
