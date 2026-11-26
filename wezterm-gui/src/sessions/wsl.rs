//! The WSL distribution behind a pane, for the sidebar's file page and the
//! monitor that follows the shell's directory.
//!
//! The page reads and writes the distribution's files from Windows, through
//! `\\wsl$\<distribution>`, which serves them as the distribution's default
//! user; what Windows can't do -- follow a link, find a user's home, replace
//! a file keeping its mode -- is asked of the distribution with `wsl.exe`.

use crate::sessions::dirs::parse_wsl_session_domain;
use mux::domain::{DomainId, LocalDomain};
use std::path::PathBuf;
use std::time::Duration;

/// How long a question put to the distribution may take. Starting a
/// stopped one takes a few seconds.
pub const WSL_TIMEOUT: Duration = Duration::from_secs(20);

/// A WSL distribution, and the user to act as there; None for its default
/// one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WslTarget {
    pub distro: String,
    pub user: Option<String>,
}

/// The distribution and user the domain named `domain` runs in: one of the
/// configured WSL domains (`configured`), or one the sidebar makes for a
/// WSL session (see `wsl_session_domain`). None for any other domain.
pub fn wsl_target(domain: &str, configured: &[config::WslDomain]) -> Option<WslTarget> {
    if let Some(d) = configured.iter().find(|d| d.name == domain) {
        return Some(WslTarget {
            distro: d.distribution.clone().unwrap_or_else(|| d.name.clone()),
            user: d.username.clone(),
        });
    }
    let (distro, user) = parse_wsl_session_domain(domain)?;
    Some(WslTarget {
        distro,
        user: Some(user).filter(|u| !u.is_empty()),
    })
}

/// The distribution behind domain `domain_id`, when it is a WSL one.
pub fn target_of_domain(domain_id: DomainId) -> Option<WslTarget> {
    if !cfg!(windows) {
        return None;
    }
    let domain = mux::Mux::get().get_domain(domain_id)?;
    // Only a local domain runs wsl.exe; a remote one may be named anything.
    domain.downcast_ref::<LocalDomain>()?;
    wsl_target(domain.domain_name(), &config::configuration().wsl_domains())
}

/// wsl.exe running `exec` in `target`, without a console window of its own.
pub fn command(target: &WslTarget, exec: &[&str]) -> std::process::Command {
    let mut cmd = std::process::Command::new("wsl.exe");
    cmd.args(target.args(exec));
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Run `exec` in `target` and give what it printed, or why it failed.
pub async fn run(target: &WslTarget, exec: &[&str]) -> Result<String, String> {
    run_bytes(target, exec).await.map(|out| wsl_text(&out))
}

/// `run`, giving what was printed as it was printed: for output that isn't
/// text, or not only text.
pub async fn run_bytes(target: &WslTarget, exec: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = command(target, exec);
    smol::unblock(move || {
        let out =
            config::output_with_timeout(&mut cmd, WSL_TIMEOUT).map_err(|e| format!("{e:#}"))?;
        match out.status.success() {
            true => Ok(out.stdout),
            false => Err(failure_said(&out.stderr, out.status)),
        }
    })
    .await
}

/// Why a command that ended with `status` failed: what it wrote to stderr,
/// else its exit code.
pub fn failure_said(stderr: &[u8], status: std::process::ExitStatus) -> String {
    let said = wsl_text(stderr).trim().to_string();
    match said.is_empty() {
        true => format!("wsl.exe 退出码 {:?}", status.code()),
        false => said,
    }
}

/// The user's home directory in the distribution.
pub async fn home(target: &WslTarget) -> Result<String, String> {
    let home = run(target, &["sh", "-c", r#"printf %s "$HOME""#]).await?;
    match home.starts_with('/') {
        true => Ok(home),
        false => Err(format!("没有读到 {} 里的主目录", target.distro)),
    }
}

/// Where the link at `path` leads: whether to a directory, the path, and a
/// file's size. Windows can't follow a link through `\wsl$`.
pub async fn resolve(
    target: &WslTarget,
    path: &str,
) -> Result<(bool, String, Option<u64>), String> {
    let out = run(target, &["sh", "-c", RESOLVE_SCRIPT, "sh", path]).await?;
    parse_resolved(&out).ok_or_else(|| format!("找不到 {path} 指向哪里"))
}

/// Replaces `dest` with `partial`, keeping the mode of the file replaced,
/// and its owner where the user may: given dest, then partial.
pub const REPLACE_SCRIPT: &str = r#"chmod --reference="$1" -- "$2" 2>/dev/null; chown --reference="$1" -- "$2" 2>/dev/null; mv -f -- "$2" "$1""#;

/// Put `partial` in place of `dest`, which exists, as `REPLACE_SCRIPT`
/// does; a rename from Windows would give the file the default mode.
pub async fn replace_keeping_mode(
    target: &WslTarget,
    partial: &str,
    dest: &str,
) -> Result<(), String> {
    run(target, &["sh", "-c", REPLACE_SCRIPT, "sh", dest, partial])
        .await
        .map(|_| ())
}

/// The folder to show in Explorer for a session in `target`: the directory
/// its shell is in, if known; else its own directory, a Linux path or a
/// Windows one; else the distribution's root.
pub fn explorer_dir(
    target: &WslTarget,
    shell_dir: Option<&str>,
    session_dir: Option<&str>,
) -> PathBuf {
    if let Some(dir) = shell_dir.filter(|d| d.starts_with('/')) {
        return target.windows_path(dir);
    }
    match session_dir.map(str::trim) {
        Some(dir) if dir.starts_with('/') => target.windows_path(dir),
        Some(dir) if crate::sessions::dirs::is_windows_absolute(dir) => PathBuf::from(dir),
        _ => target.windows_path("/"),
    }
}

/// explorer.exe's command line for `path`: the folder itself, or, with
/// `select`, the folder it is in with it selected. Explorer reads its
/// command line its own way, so this is passed as it is.
pub fn explorer_arg(path: &std::path::Path, select: bool) -> String {
    let text = path.to_string_lossy();
    let trimmed = text.trim_end_matches('\\');
    // A bare drive, C:, would be the current directory there.
    let text = match trimmed.len() == 2 && trimmed.ends_with(':') {
        true => format!(r"{trimmed}\."),
        false => trimmed.to_string(),
    };
    match select {
        true => format!(r#"/select,"{text}""#),
        false => format!(r#""{text}""#),
    }
}

/// Show `path` in Explorer: the folder, or with `select` the folder it is in
/// with it selected.
pub fn open_in_explorer(path: &std::path::Path, select: bool) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let mut cmd = std::process::Command::new("explorer.exe");
        cmd.raw_arg(explorer_arg(path, select));
        if let Err(err) = cmd.spawn() {
            log::error!("showing {} in Explorer: {err:#}", path.display());
        }
    }
    #[cfg(not(windows))]
    let _ = (path, select);
}

/// Characters a Linux name may hold that a Windows one can't; WSL lists
/// each as the private use character this far above it.
const MOVED_BASE: u32 = 0xF000;

fn moved_by_wsl(c: char) -> bool {
    matches!(
        c,
        '\u{1}'..='\u{1f}' | '"' | '*' | ':' | '<' | '>' | '?' | '\\' | '|'
    )
}

impl WslTarget {
    /// Where Windows finds `linux_path`, an absolute path in the
    /// distribution: under `\\wsl$\<distribution>`, with the characters a
    /// Windows name can't hold given as WSL gives them, in the private use
    /// area; or, for a Windows drive that WSL mounts at /mnt/<letter>, on the
    /// drive itself, which `\\wsl$` won't serve.
    pub fn windows_path(&self, linux_path: &str) -> PathBuf {
        let mut parts = linux_path.split('/').filter(|s| !s.is_empty());
        let (first, second) = (parts.clone().next(), parts.clone().nth(1));
        if let (Some("mnt"), Some(drive)) = (first, second) {
            let mut letter = drive.chars();
            if let (Some(l), None) = (letter.next(), letter.next()) {
                if l.is_ascii_alphabetic() {
                    let rest: Vec<&str> = parts.by_ref().skip(2).collect();
                    let drive = l.to_ascii_uppercase();
                    return PathBuf::from(format!(r"{drive}:\{}", rest.join("\\")));
                }
            }
        }
        let mut unc = format!(r"\\wsl$\{}\", self.distro);
        let segments: Vec<String> = parts
            .map(|segment| {
                segment
                    .chars()
                    .map(|c| match moved_by_wsl(c) {
                        true => char::from_u32(MOVED_BASE + c as u32).unwrap_or(c),
                        false => c,
                    })
                    .collect()
            })
            .collect();
        unc.push_str(&segments.join("\\"));
        PathBuf::from(unc)
    }

    /// wsl.exe's arguments to run `exec` in the distribution as the user.
    pub fn args(&self, exec: &[&str]) -> Vec<String> {
        let mut args = vec!["-d".to_string(), self.distro.clone()];
        if let Some(user) = &self.user {
            args.push("-u".to_string());
            args.push(user.clone());
        }
        args.push("--exec".to_string());
        args.extend(exec.iter().map(|a| a.to_string()));
        args
    }
}

/// The Linux name of a file Windows lists in a WSL distribution as
/// `windows_name`: the characters WSL moved into the private use area put
/// back.
pub fn linux_name(windows_name: &str) -> String {
    windows_name
        .chars()
        .map(|c| {
            let moved = (c as u32)
                .checked_sub(MOVED_BASE)
                .and_then(char::from_u32)
                .filter(|&o| moved_by_wsl(o));
            moved.unwrap_or(c)
        })
        .collect()
}

/// Text from wsl.exe: its own messages are UTF-16, what it runs writes
/// UTF-8.
pub fn wsl_text(bytes: &[u8]) -> String {
    if !bytes.contains(&0) {
        if let Ok(text) = std::str::from_utf8(bytes) {
            return text.to_string();
        }
    }
    if bytes.len() % 2 == 0 {
        let wide: Vec<u16> = bytes
            .chunks_exact(2)
            .map(|b| u16::from_le_bytes([b[0], b[1]]))
            .collect();
        if let Ok(text) = String::from_utf16(&wide) {
            return text;
        }
    }
    String::from_utf8_lossy(bytes).replace('\0', "")
}

/// The shell script that resolves a link: prints `d`, or `f` and the file's
/// size, then where it leads.
pub const RESOLVE_SCRIPT: &str = r#"p=$(readlink -f -- "$1") || exit 1; if [ -d "$p" ]; then echo d; else echo "f $(stat -c %s -- "$p" 2>/dev/null)"; fi; printf %s "$p""#;

/// What `RESOLVE_SCRIPT` printed: whether the link leads to a directory, the
/// path it leads to, and a file's size.
pub fn parse_resolved(out: &str) -> Option<(bool, String, Option<u64>)> {
    let (kind, path) = out.split_once('\n')?;
    let (is_dir, size) = match kind.split_once(' ') {
        None if kind == "d" => (true, None),
        Some(("f", size)) => (false, size.parse().ok()),
        _ => return None,
    };
    Some((is_dir, path.to_string(), size)).filter(|(_, p, _)| p.starts_with('/'))
}

#[cfg(test)]
mod test {
    use super::*;

    fn configured() -> Vec<config::WslDomain> {
        vec![
            config::WslDomain {
                name: "dev".to_string(),
                distribution: Some("Ubuntu-22.04".to_string()),
                username: Some("alice".to_string()),
                default_cwd: None,
                default_prog: None,
            },
            config::WslDomain {
                name: "WSL:Debian".to_string(),
                distribution: None,
                username: None,
                default_cwd: None,
                default_prog: None,
            },
        ]
    }

    fn target(distro: &str, user: Option<&str>) -> Option<WslTarget> {
        Some(WslTarget {
            distro: distro.to_string(),
            user: user.map(str::to_string),
        })
    }

    #[test]
    fn a_domain_names_its_distribution_and_user() {
        let c = configured();
        assert_eq!(wsl_target("dev", &c), target("Ubuntu-22.04", Some("alice")));
        // No distribution: wsl.exe is given the domain's name.
        assert_eq!(wsl_target("WSL:Debian", &c), target("WSL:Debian", None));
        // The sidebar's own, not in the config.
        assert_eq!(wsl_target("WSL:Ubuntu", &c), target("Ubuntu", None));
        assert_eq!(
            wsl_target("WSL:Ubuntu@root", &c),
            target("Ubuntu", Some("root"))
        );
        assert_eq!(wsl_target("local", &c), None);
        assert_eq!(wsl_target("SSH:web", &c), None);
        assert_eq!(wsl_target("sidebar-ssh:3", &c), None);
    }

    #[test]
    fn a_linux_path_is_found_under_wsl_dollar() {
        let t = target("Ubuntu", None).unwrap();
        assert_eq!(t.windows_path("/"), PathBuf::from(r"\\wsl$\Ubuntu\"));
        assert_eq!(
            t.windows_path("/home/ty/中文 目录"),
            PathBuf::from(r"\\wsl$\Ubuntu\home\ty\中文 目录")
        );
        assert_eq!(
            t.windows_path("/tmp/a/"),
            PathBuf::from(r"\\wsl$\Ubuntu\tmp\a")
        );
        // A Windows drive, which WSL mounts under /mnt: \\wsl$ refuses it.
        assert_eq!(
            t.windows_path("/mnt/c/Users/me/.aws"),
            PathBuf::from(r"C:\Users\me\.aws")
        );
        assert_eq!(t.windows_path("/mnt/d"), PathBuf::from(r"D:\"));
        assert_eq!(t.windows_path("/mnt/d/"), PathBuf::from(r"D:\"));
        assert_eq!(
            t.windows_path("/mnt/wsl/x"),
            PathBuf::from(r"\\wsl$\Ubuntu\mnt\wsl\x")
        );
        assert_eq!(t.windows_path("/mnt"), PathBuf::from(r"\\wsl$\Ubuntu\mnt"));
        assert_eq!(
            t.windows_path("/mnt/cd/x"),
            PathBuf::from(r"\\wsl$\Ubuntu\mnt\cd\x")
        );
        // A name with characters Windows can't hold, as WSL lists it.
        assert_eq!(
            t.windows_path("/tmp/a:b?c\\d"),
            PathBuf::from("\\\\wsl$\\Ubuntu\\tmp\\a\u{f03a}b\u{f03f}c\u{f05c}d")
        );
    }

    #[test]
    fn explorer_shows_where_the_shell_is_else_where_the_session_starts() {
        let t = target("Ubuntu", None).unwrap();
        assert_eq!(
            explorer_dir(&t, Some("/tmp/a b"), Some("/srv")),
            PathBuf::from(r"\\wsl$\Ubuntu\tmp\a b")
        );
        assert_eq!(
            explorer_dir(&t, Some("/mnt/c/work"), None),
            PathBuf::from(r"C:\work")
        );
        assert_eq!(
            explorer_dir(&t, None, Some("/srv")),
            PathBuf::from(r"\\wsl$\Ubuntu\srv")
        );
        assert_eq!(
            explorer_dir(&t, None, Some(r"D:\work")),
            PathBuf::from(r"D:\work")
        );
        // Only the shell can expand ~; a reported "?" means unknown.
        assert_eq!(
            explorer_dir(&t, None, Some("~")),
            PathBuf::from(r"\\wsl$\Ubuntu\")
        );
        assert_eq!(
            explorer_dir(&t, Some("?"), None),
            PathBuf::from(r"\\wsl$\Ubuntu\")
        );
        assert_eq!(
            explorer_dir(&t, None, None),
            PathBuf::from(r"\\wsl$\Ubuntu\")
        );
    }

    #[test]
    fn explorer_is_told_the_folder_or_the_file_to_select() {
        use std::path::Path;
        assert_eq!(
            explorer_arg(Path::new(r"\\wsl$\Ubuntu\tmp\a b"), false),
            r#""\\wsl$\Ubuntu\tmp\a b""#
        );
        assert_eq!(
            explorer_arg(Path::new(r"\\wsl$\Ubuntu\tmp\a b.txt"), true),
            r#"/select,"\\wsl$\Ubuntu\tmp\a b.txt""#
        );
        // A trailing backslash would escape the closing quote.
        assert_eq!(
            explorer_arg(Path::new(r"\\wsl$\Ubuntu\"), false),
            r#""\\wsl$\Ubuntu""#
        );
        assert_eq!(explorer_arg(Path::new(r"C:\"), false), r#""C:\.""#);
    }

    #[test]
    fn a_listed_name_reads_as_linux_has_it() {
        assert_eq!(linux_name("colon\u{f03a}name"), "colon:name");
        assert_eq!(
            linux_name("q\u{f03f}\u{f02a}\u{f07c}\u{f022}\u{f03c}\u{f03e}"),
            "q?*|\"<>"
        );
        assert_eq!(linux_name("a\u{f05c}b"), "a\\b");
        assert_eq!(linux_name("中文 文件.txt"), "中文 文件.txt");
        // Raw bytes that aren't UTF-8 use another range; leave them be.
        assert_eq!(linux_name("x\u{f7c4}"), "x\u{f7c4}");
        assert_eq!(linux_name("\u{f041}"), "\u{f041}");
    }

    #[test]
    fn wsl_exe_is_told_the_distribution_and_the_user() {
        let t = target("Ubuntu", None).unwrap();
        assert_eq!(
            t.args(&["sh", "-s"]),
            vec!["-d", "Ubuntu", "--exec", "sh", "-s"]
        );
        let t = target("Ubuntu", Some("root")).unwrap();
        assert_eq!(
            t.args(&["true"]),
            vec!["-d", "Ubuntu", "-u", "root", "--exec", "true"]
        );
    }

    #[test]
    fn wsl_exe_text_may_be_utf16() {
        assert_eq!(wsl_text("/home/ty".as_bytes()), "/home/ty");
        assert_eq!(wsl_text("中文".as_bytes()), "中文");
        let utf16: Vec<u8> = "没有该名称的分发版。\r\n"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(wsl_text(&utf16), "没有该名称的分发版。\r\n");
        let ascii16: Vec<u8> = "Error\n"
            .encode_utf16()
            .flat_map(|u| u.to_le_bytes())
            .collect();
        assert_eq!(wsl_text(&ascii16), "Error\n");
    }

    #[test]
    fn a_resolved_link_says_what_it_leads_to() {
        assert_eq!(
            parse_resolved("d\n/usr/bin"),
            Some((true, "/usr/bin".to_string(), None))
        );
        assert_eq!(
            parse_resolved("f 382\n/usr/lib/os-release"),
            Some((false, "/usr/lib/os-release".to_string(), Some(382)))
        );
        // A size that couldn't be read.
        assert_eq!(
            parse_resolved("f \n/a"),
            Some((false, "/a".to_string(), None))
        );
        assert_eq!(parse_resolved("f 1\n"), None);
        assert_eq!(parse_resolved(""), None);
        assert_eq!(parse_resolved("x\n/a"), None);
    }
}
