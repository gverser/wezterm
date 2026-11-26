//! What the file page does to the files it shows: over sftp on an ssh
//! connection, or in a WSL distribution -- through `\\wsl$`, or by commands
//! run there as the session's user.
//!
//! Each operation gives the message to show when it fails.

use crate::sessions::wsl::{self, linux_name, WslTarget};
use crate::sftp::model::{
    display_name, display_path, explain_io_error, explain_sftp_error, FileEntry,
};
use crate::sftp::wsl_as;
use std::path::Path;
use wezterm_ssh::Sftp;

#[derive(Clone)]
pub enum Remote {
    Sftp(Sftp),
    /// A WSL distribution as its default user, through `\\wsl$`.
    Wsl(WslTarget),
    /// A WSL distribution as the user named, by commands run there (see
    /// `wsl_as`).
    WslAs(WslTarget),
}

fn describe(err: impl std::fmt::Display) -> String {
    explain_sftp_error(&err.to_string())
}

fn io(err: std::io::Error) -> String {
    explain_io_error(&err)
}

impl Remote {
    /// The page for a WSL distribution: through `\\wsl$`, unless the session
    /// names a user, which only commands run there can act as.
    pub fn wsl(target: WslTarget) -> Self {
        match target.user {
            Some(_) => Self::WslAs(target),
            None => Self::Wsl(target),
        }
    }

    /// The WSL distribution the page is in, if it is in one.
    pub fn wsl_target(&self) -> Option<&WslTarget> {
        match self {
            Self::Sftp(_) => None,
            Self::Wsl(target) | Self::WslAs(target) => Some(target),
        }
    }

    /// The directory the page starts in.
    pub async fn home(&self) -> Result<String, String> {
        match self {
            Self::Sftp(sftp) => sftp
                .canonicalize(".")
                .await
                .map(|p| p.to_string())
                .map_err(describe),
            Self::Wsl(target) | Self::WslAs(target) => wsl::home(target).await,
        }
    }

    pub async fn list_dir(&self, path: &str) -> Result<Vec<FileEntry>, String> {
        match self {
            Self::Sftp(sftp) => crate::sftp::list_dir(sftp, path).await,
            Self::Wsl(target) => {
                let unc = target.windows_path(path);
                smol::unblock(move || list_wsl_dir(&unc)).await
            }
            Self::WslAs(target) => wsl_as::list_dir(target, path).await,
        }
    }

    /// Where the link at `path` leads: whether to a directory, the path to
    /// go to or fetch, and a file's size.
    pub async fn follow_link(&self, path: &str) -> Result<(bool, String, Option<u64>), String> {
        match self {
            Self::Sftp(sftp) => {
                let meta = sftp.metadata(path).await.map_err(describe)?;
                Ok((meta.ty.is_dir(), path.to_string(), meta.size))
            }
            // Windows can't follow a link through \\wsl$.
            Self::Wsl(target) | Self::WslAs(target) => wsl::resolve(target, path).await,
        }
    }

    /// Whether an upload to `path` would replace something.
    pub async fn exists(&self, path: &str) -> bool {
        match self {
            Self::Sftp(sftp) => sftp.metadata(path).await.is_ok(),
            Self::Wsl(target) => {
                let unc = target.windows_path(path);
                smol::unblock(move || std::fs::symlink_metadata(&unc).is_ok()).await
            }
            Self::WslAs(target) => wsl_as::exists(target, path).await,
        }
    }

    pub async fn create_dir(&self, path: &str) -> Result<(), String> {
        let made = match self {
            Self::Sftp(sftp) => sftp.create_dir(path, 0o755).await.map_err(describe),
            Self::Wsl(target) => {
                let unc = target.windows_path(path);
                smol::unblock(move || std::fs::create_dir(&unc))
                    .await
                    .map_err(io)
            }
            Self::WslAs(target) => wsl_as::create_dir(target, path).await,
        };
        made.map_err(|err| format!("新建文件夹失败：{err}"))
    }

    /// Rename `old` to `new`, refusing if something already has the new
    /// name.
    pub async fn rename(&self, old: &str, new: &str) -> Result<(), String> {
        let name = || display_name(new.rsplit('/').next().unwrap_or(new)).into_owned();
        match self {
            Self::Sftp(sftp) => crate::sftp::rename_file(sftp, old, new).await,
            Self::Wsl(target) => {
                let (from, to) = (target.windows_path(old), target.windows_path(new));
                let name = name();
                smol::unblock(move || {
                    // Windows would replace it.
                    if std::fs::symlink_metadata(&to).is_ok() {
                        return Err(format!("重命名失败：已有同名的「{name}」"));
                    }
                    std::fs::rename(&from, &to).map_err(|err| format!("重命名失败：{}", io(err)))
                })
                .await
            }
            Self::WslAs(target) => match wsl_as::rename(target, old, new).await {
                Ok(true) => Ok(()),
                Ok(false) => Err(format!("重命名失败：已有同名的「{}」", name())),
                Err(err) => Err(format!("重命名失败：{err}")),
            },
        }
    }

    /// Delete a file, or a directory only if it is empty.
    pub async fn remove(&self, path: &str, is_dir: bool) -> Result<(), String> {
        let not_empty = format!("目录不为空：{}", display_path(path));
        let failed = |err: String| format!("删除失败：{err}");
        match self {
            Self::Sftp(sftp) => {
                if !is_dir {
                    return sftp
                        .remove_file(path)
                        .await
                        .map_err(|e| failed(describe(e)));
                }
                let empty = crate::sftp::dir_is_empty(sftp, path)
                    .await
                    .map_err(failed)?;
                if !empty {
                    return Err(not_empty);
                }
                sftp.remove_dir(path).await.map_err(|e| failed(describe(e)))
            }
            Self::Wsl(target) => {
                let unc = target.windows_path(path);
                smol::unblock(move || {
                    if !is_dir {
                        return std::fs::remove_file(&unc).map_err(|e| failed(io(e)));
                    }
                    let mut entries = std::fs::read_dir(&unc).map_err(|e| failed(io(e)))?;
                    if entries.next().is_some() {
                        return Err(not_empty);
                    }
                    std::fs::remove_dir(&unc).map_err(|e| failed(io(e)))
                })
                .await
            }
            Self::WslAs(target) => match wsl_as::remove(target, path, is_dir).await {
                Ok(()) => Ok(()),
                Err(wsl_as::Removal::NotEmpty) => Err(not_empty),
                Err(wsl_as::Removal::Failed(err)) => Err(failed(err)),
            },
        }
    }
}

/// The entries of a directory in a WSL distribution, named as Linux names
/// them. A link is listed as itself: Windows can't see what it leads to.
fn list_wsl_dir(unc: &Path) -> Result<Vec<FileEntry>, String> {
    let mut entries = vec![];
    for entry in std::fs::read_dir(unc).map_err(io)? {
        let entry = entry.map_err(io)?;
        let ty = entry.file_type().map_err(io)?;
        let is_dir = ty.is_dir();
        entries.push(FileEntry {
            name: linux_name(&entry.file_name().to_string_lossy()),
            is_dir,
            is_link: ty.is_symlink(),
            size: match is_dir {
                true => None,
                false => entry.metadata().ok().map(|m| m.len()),
            },
        });
    }
    Ok(entries)
}
