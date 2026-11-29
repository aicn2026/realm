//! Change log and ddns log, in the same format as the iptables forward script.

use std::fs::{self, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

/// Truncate the log once it grows beyond this size..
const MAX_SIZE: u64 = 200 * 1024 * 1024;
/// ..keeping the latest bytes of this size.
const KEEP_SIZE: u64 = 100 * 1024 * 1024;

pub struct Journal {
    path: Option<PathBuf>,
    warned: bool,
}

impl Journal {
    pub fn new(path: Option<&str>) -> Self {
        Self {
            path: path.map(PathBuf::from),
            warned: false,
        }
    }

    pub fn set_path(&mut self, path: Option<&str>) {
        let path = path.map(PathBuf::from);
        if path != self.path {
            self.path = path;
            self.warned = false;
        }
    }

    /// Append a line `[time] msg`, also printed to stdout.
    pub fn write(&mut self, msg: &str) {
        let line = format!("[{}] {}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"), msg);
        print!("{}", line);

        let Some(path) = &self.path else {
            return;
        };

        if let Err(e) = append(path, line.as_bytes()) {
            if !self.warned {
                self.warned = true;
                eprintln!("failed to write {}: {}", path.display(), e);
            }
        }
    }
}

fn append(path: &Path, line: &[u8]) -> std::io::Result<()> {
    if let Some(dir) = path.parent().filter(|x| !x.as_os_str().is_empty()) {
        fs::create_dir_all(dir)?;
    }

    if fs::metadata(path).is_ok_and(|x| x.len() > MAX_SIZE) {
        truncate_head(path)?;
    }

    OpenOptions::new().create(true).append(true).open(path)?.write_all(line)
}

/// Keep the latest `KEEP_SIZE` bytes, starting from a line boundary.
fn truncate_head(path: &Path) -> std::io::Result<()> {
    let mut file = fs::File::open(path)?;
    let len = file.metadata()?.len();
    file.seek(SeekFrom::Start(len.saturating_sub(KEEP_SIZE)))?;

    let mut tail = Vec::new();
    file.read_to_end(&mut tail)?;
    let start = tail.iter().position(|&x| x == b'\n').map_or(0, |x| x + 1);

    let tmp = path.with_extension("tmp");
    fs::write(&tmp, &tail[start..])?;
    fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_lines() {
        let dir = std::env::temp_dir().join(format!("realm-journal-{}", std::process::id()));
        let path = dir.join("sub").join("change.log");
        let mut journal = Journal::new(path.to_str());

        journal.write("a");
        journal.write("b");

        let content = fs::read_to_string(&path).unwrap();
        let lines: Vec<_> = content.lines().collect();
        assert_eq!(lines.len(), 2);
        assert!(lines[0].starts_with('[') && lines[0].ends_with("] a"));
        assert!(lines[1].ends_with("] b"));

        let _ = fs::remove_dir_all(dir);
    }
}
