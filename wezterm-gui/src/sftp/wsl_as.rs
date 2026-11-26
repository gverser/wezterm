//! The file page in a WSL distribution for a session that logs in as someone
//! other than the distribution's default user. `\\wsl$` only ever acts as
//! that default user, so here each operation is a command that wsl.exe runs
//! in the distribution as the session's user, the way sftp acts as whoever
//! logged in: what that user may not touch is refused, and what they make
//! is theirs.
//!
//! Commands run with LC_ALL=C, so that the reason a failure gives can be
//! read (see `explain_wsl_said`).

use crate::sessions::wsl::{self, WslTarget};
use crate::sftp::model::{explain_wsl_said, FileEntry};
use std::io::Read;
use std::process::{ChildStdin, ChildStdout, Stdio};
use std::sync::mpsc;

/// The entries of the directory $1: each one's type as find gives it (d, f,
/// l, ...), its size and its name, ended by a NUL. The slash makes find
/// itself refuse a path that isn't a directory.
pub const LIST_SCRIPT: &str = r#"find "${1%/}/" -mindepth 1 -maxdepth 1 -printf '%y %s %f\0'"#;

/// Where an upload to $1 goes -- through a link, the file it leads to --
/// and whether something is there: prints 1 or 0, then the path.
pub const PREPARE_SCRIPT: &str = r#"p=$1; if [ -L "$p" ]; then p=$(readlink -f -- "$p") || exit 1; fi; if [ -e "$p" ]; then echo 1; else echo 0; fi; printf %s "$p""#;

/// Renames $1 to $2 unless something is at $2, when it prints `taken`.
const RENAME_SCRIPT: &str =
    r#"if [ -e "$2" ] || [ -L "$2" ]; then printf taken; else mv -- "$1" "$2"; fi"#;

/// Writes what comes in to $1.
const WRITE_SCRIPT: &str = r#"cat > "$1""#;

/// `exec` run in the C locale, so that its errors are in English.
fn c_locale<'a>(exec: &[&'a str]) -> Vec<&'a str> {
    let mut all = vec!["env", "LC_ALL=C"];
    all.extend_from_slice(exec);
    all
}

/// Run `exec` as the target's user: what it printed, or why it failed,
/// explained.
async fn run(target: &WslTarget, exec: &[&str]) -> Result<String, String> {
    wsl::run(target, &c_locale(exec))
        .await
        .map_err(|said| explain_wsl_said(&said))
}

/// What `LIST_SCRIPT` printed, as the page lists it. A link is listed as
/// itself, as through `\\wsl$`; opening it asks where it leads.
pub fn parse_listing(out: &[u8]) -> Vec<FileEntry> {
    out.split(|&b| b == 0)
        .filter_map(|record| {
            let record = String::from_utf8_lossy(record);
            let mut parts = record.splitn(3, ' ');
            let (kind, size, name) = (parts.next()?, parts.next()?, parts.next()?);
            if kind.is_empty() || name.is_empty() {
                return None;
            }
            let (is_dir, is_link) = (kind == "d", kind == "l");
            Some(FileEntry {
                name: name.to_string(),
                is_dir,
                is_link,
                size: match is_dir || is_link {
                    true => None,
                    false => size.parse().ok(),
                },
            })
        })
        .collect()
}

/// What `PREPARE_SCRIPT` printed: whether something is there, and the path
/// to write.
pub fn parse_prepared(out: &str) -> Option<(bool, String)> {
    let (there, path) = out.split_once('\n')?;
    let there = match there {
        "1" => true,
        "0" => false,
        _ => return None,
    };
    Some((there, path.to_string())).filter(|(_, p)| p.starts_with('/'))
}

pub async fn list_dir(target: &WslTarget, path: &str) -> Result<Vec<FileEntry>, String> {
    let out = wsl::run_bytes(target, &c_locale(&["sh", "-c", LIST_SCRIPT, "sh", path]))
        .await
        .map_err(|said| explain_wsl_said(&said))?;
    Ok(parse_listing(&out))
}

/// Whether anything, a dangling link included, is at `path`.
pub async fn exists(target: &WslTarget, path: &str) -> bool {
    run(
        target,
        &["sh", "-c", r#"[ -e "$1" ] || [ -L "$1" ]"#, "sh", path],
    )
    .await
    .is_ok()
}

pub async fn create_dir(target: &WslTarget, path: &str) -> Result<(), String> {
    run(target, &["mkdir", "--", path]).await.map(|_| ())
}

/// Rename `old` to `new`; false, doing nothing, if `new` is taken.
pub async fn rename(target: &WslTarget, old: &str, new: &str) -> Result<bool, String> {
    let out = run(target, &["sh", "-c", RENAME_SCRIPT, "sh", old, new]).await?;
    Ok(out != "taken")
}

/// Why `remove` didn't.
pub enum Removal {
    NotEmpty,
    Failed(String),
}

/// Delete a file, or a directory only if it is empty.
pub async fn remove(target: &WslTarget, path: &str, is_dir: bool) -> Result<(), Removal> {
    let exec = match is_dir {
        true => ["rmdir", "--", path],
        false => ["rm", "--", path],
    };
    match wsl::run(target, &c_locale(&exec)).await {
        Ok(_) => Ok(()),
        Err(said) if said.trim_end().ends_with("Directory not empty") => Err(Removal::NotEmpty),
        Err(said) => Err(Removal::Failed(explain_wsl_said(&said))),
    }
}

/// Where an upload to `path` is to be written, and whether it replaces a
/// file: through a link, the file it leads to.
pub async fn prepare_upload(target: &WslTarget, path: &str) -> Result<(bool, String), String> {
    let out = run(target, &["sh", "-c", PREPARE_SCRIPT, "sh", path]).await?;
    parse_prepared(&out).ok_or_else(|| format!("找不到 {path} 指向哪里"))
}

/// Put the finished upload at `partial` where nothing was.
pub async fn move_into_place(target: &WslTarget, partial: &str, dest: &str) -> Result<(), String> {
    run(target, &["mv", "-f", "--", partial, dest])
        .await
        .map(|_| ())
}

/// Remove what a failed upload left, if anything.
pub async fn remove_quietly(target: &WslTarget, path: &str) {
    let _ = run(target, &["rm", "-f", "--", path]).await;
}

/// wsl.exe running a command as the target's user that a file streams into
/// or out of, while it is copied.
pub struct Streaming {
    tree: config::ProcessTree,
    stderr: mpsc::Receiver<Vec<u8>>,
}

impl Streaming {
    /// `exec`, with its input piped if `input`, else its output.
    fn spawn(target: &WslTarget, exec: &[&str], input: bool) -> Result<Self, String> {
        let mut cmd = wsl::command(target, &c_locale(exec));
        let (stdin, stdout) = match input {
            true => (Stdio::piped(), Stdio::null()),
            false => (Stdio::null(), Stdio::piped()),
        };
        cmd.stdin(stdin).stdout(stdout).stderr(Stdio::piped());
        let mut tree = config::ProcessTree::spawn(&mut cmd)
            .map_err(|err| format!("启动 wsl.exe 失败：{err}"))?;
        // Read as it comes, so that a chatty failure can't stall it.
        let pipe = tree.child.stderr.take();
        let (tx, stderr) = mpsc::channel();
        std::thread::spawn(move || {
            let mut said = vec![];
            if let Some(mut pipe) = pipe {
                let _ = pipe.read_to_end(&mut said);
            }
            let _ = tx.send(said);
        });
        Ok(Self { tree, stderr })
    }

    /// Wait for it to end: whether it succeeded, and if not why, explained.
    /// Blocks.
    pub fn finish(mut self) -> Result<(), String> {
        let status = self.tree.child.wait().map_err(|err| err.to_string())?;
        let said = self.stderr.recv().unwrap_or_default();
        match status.success() {
            true => Ok(()),
            false => Err(explain_wsl_said(&wsl::failure_said(&said, status))),
        }
    }
}

/// The file at `path`, as `cat` there reads it out.
pub fn read_file(target: &WslTarget, path: &str) -> Result<FileReader, String> {
    let mut process = Streaming::spawn(target, &["cat", "--", path], false)?;
    let stdout = process
        .tree
        .child
        .stdout
        .take()
        .ok_or_else(|| "wsl.exe 没有输出".to_string())?;
    Ok(FileReader {
        stdout,
        process: Some(process),
    })
}

/// A file read out of the distribution. Its end is where `cat` stopped:
/// reading there fails, with why, if `cat` failed. Dropping it part way ends
/// `cat`.
pub struct FileReader {
    stdout: ChildStdout,
    process: Option<Streaming>,
}

impl Read for FileReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.stdout.read(buf)?;
        if n > 0 || buf.is_empty() {
            return Ok(n);
        }
        match self.process.take().map(Streaming::finish) {
            Some(Err(why)) => Err(std::io::Error::new(std::io::ErrorKind::Other, why)),
            _ => Ok(0),
        }
    }
}

/// Something to write the file at `path` through: what is written goes
/// there once the input is closed and the process has finished.
pub fn write_file(target: &WslTarget, path: &str) -> Result<(ChildStdin, Streaming), String> {
    let mut process = Streaming::spawn(target, &["sh", "-c", WRITE_SCRIPT, "sh", path], true)?;
    let stdin = process
        .tree
        .child
        .stdin
        .take()
        .ok_or_else(|| "wsl.exe 没有输入".to_string())?;
    Ok((stdin, process))
}

#[cfg(test)]
mod test {
    use super::*;

    fn entry(name: &str, is_dir: bool, is_link: bool, size: Option<u64>) -> FileEntry {
        FileEntry {
            name: name.to_string(),
            is_dir,
            is_link,
            size,
        }
    }

    #[test]
    fn a_listing_gives_each_entry_its_kind_and_size() {
        let out = "f 3 a b.txt\0d 4096 中文\0l 4 usr-link\0f 0 two\nlines\0p 0 fifo\0".as_bytes();
        assert_eq!(
            parse_listing(out),
            vec![
                entry("a b.txt", false, false, Some(3)),
                entry("中文", true, false, None),
                entry("usr-link", false, true, None),
                entry("two\nlines", false, false, Some(0)),
                entry("fifo", false, false, Some(0)),
            ]
        );
        assert_eq!(parse_listing(b""), vec![]);
        // Whatever can't be read as a record is left out.
        assert_eq!(
            parse_listing(b"f 3\0f x y\0"),
            vec![entry("y", false, false, None)]
        );
    }

    #[test]
    fn a_prepared_upload_says_whether_it_replaces_something() {
        assert_eq!(
            parse_prepared("1\n/tmp/a b"),
            Some((true, "/tmp/a b".to_string()))
        );
        assert_eq!(
            parse_prepared("0\n/tmp/new"),
            Some((false, "/tmp/new".to_string()))
        );
        assert_eq!(parse_prepared("0\n"), None);
        assert_eq!(parse_prepared("x\n/tmp/a"), None);
        assert_eq!(parse_prepared(""), None);
    }
}
