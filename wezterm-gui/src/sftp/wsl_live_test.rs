//! The file page's WSL operations against a real distribution: through
//! `\\wsl$` as the default user, and by commands run there as another one.
//! Ignored unless asked for:
//!
//! ```text
//! $env:WEZTERM_LIVE_WSL = 'Ubuntu'
//! cargo test -p wezterm-gui --bin wezterm-gui -- --ignored sftp::wsl_live_test
//! ```
//!
//! Each test works in a directory of its own under /tmp and removes it.

use crate::sessions::wsl::{self, WslTarget};
use crate::sftp::remote::Remote;
use crate::sftp::transfer::{
    run_wsl_as_download, run_wsl_as_upload, run_wsl_download, run_wsl_upload,
};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;

struct Live {
    target: WslTarget,
    dir: String,
}

impl Live {
    fn new(name: &str) -> Option<Self> {
        Self::new_as(name, None)
    }

    /// As `user`, in a directory only that user may enter.
    fn new_as(name: &str, user: Option<&str>) -> Option<Self> {
        let distro = std::env::var("WEZTERM_LIVE_WSL").ok()?;
        let target = WslTarget {
            distro,
            user: user.map(str::to_string),
        };
        let dir = format!("/tmp/wezterm-live-{name}-{}", std::process::id());
        let live = Self { target, dir };
        live.sh(&format!(
            "rm -rf '{0}' && mkdir -p '{0}' && chmod 700 '{0}'",
            live.dir
        ));
        Some(live)
    }

    fn remote(&self) -> Remote {
        Remote::wsl(self.target.clone())
    }

    fn path(&self, name: &str) -> String {
        format!("{}/{name}", self.dir)
    }

    fn sh(&self, script: &str) -> String {
        smol::block_on(wsl::run(&self.target, &["sh", "-c", script])).expect(script)
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        self.sh(&format!("rm -rf '{}'", self.dir));
    }
}

#[test]
#[ignore]
fn wsl_page_lists_makes_renames_and_deletes() {
    let Some(live) = Live::new("ops") else { return };
    let remote = live.remote();
    live.sh(&format!(
        "cd '{}' && printf abc > 'a b.txt' && printf x > 'c:d' && ln -s /usr usr-link && ln -s 'a b.txt' file-link",
        live.dir
    ));
    smol::block_on(async {
        let mut names: Vec<(String, bool, bool, Option<u64>)> = remote
            .list_dir(&live.dir)
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.is_dir, e.is_link, e.size))
            .collect();
        names.sort();
        assert_eq!(names[0], ("a b.txt".to_string(), false, false, Some(3)));
        assert_eq!(names[1].0, "c:d", "named as Linux has it");
        assert!(names.iter().any(|n| n.0 == "usr-link" && n.2 && !n.1));

        let (is_dir, to, _) = remote.follow_link(&live.path("usr-link")).await.unwrap();
        assert_eq!((is_dir, to.as_str()), (true, "/usr"));
        let (is_dir, to, size) = remote.follow_link(&live.path("file-link")).await.unwrap();
        assert_eq!((is_dir, size), (false, Some(3)));
        assert_eq!(to, live.path("a b.txt"));

        remote.create_dir(&live.path("新目录")).await.unwrap();
        let err = remote.create_dir(&live.path("新目录")).await.unwrap_err();
        assert!(err.starts_with("新建文件夹失败：已存在"), "{}", err);

        let err = remote
            .rename(&live.path("a b.txt"), &live.path("c:d"))
            .await
            .unwrap_err();
        assert_eq!(err, "重命名失败：已有同名的「c:d」");
        remote
            .rename(&live.path("a b.txt"), &live.path("e.txt"))
            .await
            .unwrap();

        live.sh(&format!("touch '{}'", live.path("新目录/x")));
        let err = remote.remove(&live.path("新目录"), true).await.unwrap_err();
        assert!(err.starts_with("目录不为空："), "{}", err);
        remote.remove(&live.path("新目录/x"), false).await.unwrap();
        remote.remove(&live.path("新目录"), true).await.unwrap();
        remote.remove(&live.path("usr-link"), false).await.unwrap();

        // A Windows drive, read on the drive rather than through \\wsl$.
        let drive = remote.list_dir("/mnt/c").await.unwrap();
        assert!(drive
            .iter()
            .any(|e| e.name.eq_ignore_ascii_case("windows") && e.is_dir));

        let err = remote.list_dir(&live.path("nope")).await.unwrap_err();
        assert!(err.starts_with("不存在（"), "{}", err);
    });
    assert_eq!(
        live.sh(&format!("cd '{}' && ls -A | sort | tr '\\n' ' '", live.dir)),
        "c:d e.txt file-link "
    );
}

#[test]
#[ignore]
fn wsl_home_is_the_users() {
    let Some(live) = Live::new("home") else {
        return;
    };
    let home = smol::block_on(live.remote().home()).unwrap();
    assert_eq!(home, live.sh("printf %s \"$HOME\""));
    let root = WslTarget {
        user: Some("root".to_string()),
        ..live.target.clone()
    };
    assert_eq!(smol::block_on(Remote::wsl(root).home()).unwrap(), "/root");
}

#[test]
#[ignore]
fn wsl_page_as_root_lists_makes_renames_and_deletes_where_only_root_may() {
    let Some(live) = Live::new_as("root-ops", Some("root")) else {
        return;
    };
    let remote = live.remote();
    assert!(matches!(remote, Remote::WslAs(_)));
    live.sh(&format!(
        "cd '{}' && printf abc > 'a b.txt' && printf x > 'c:d' && mkdir 中文 && ln -s /usr usr-link && ln -s 'a b.txt' file-link",
        live.dir
    ));
    smol::block_on(async {
        // \\wsl$, as the default user, can't get in.
        let default_user = Remote::wsl(WslTarget {
            user: None,
            ..live.target.clone()
        });
        let err = default_user.list_dir(&live.dir).await.unwrap_err();
        assert!(err.starts_with("权限不足（"), "{}", err);

        let mut names: Vec<(String, bool, bool, Option<u64>)> = remote
            .list_dir(&live.dir)
            .await
            .unwrap()
            .into_iter()
            .map(|e| (e.name, e.is_dir, e.is_link, e.size))
            .collect();
        names.sort();
        assert_eq!(
            names,
            vec![
                ("a b.txt".to_string(), false, false, Some(3)),
                ("c:d".to_string(), false, false, Some(1)),
                ("file-link".to_string(), false, true, None),
                ("usr-link".to_string(), false, true, None),
                ("中文".to_string(), true, false, None),
            ]
        );

        let (is_dir, to, _) = remote.follow_link(&live.path("usr-link")).await.unwrap();
        assert_eq!((is_dir, to.as_str()), (true, "/usr"));
        let (is_dir, to, size) = remote.follow_link(&live.path("file-link")).await.unwrap();
        assert_eq!((is_dir, size), (false, Some(3)));
        assert_eq!(to, live.path("a b.txt"));

        assert!(remote.exists(&live.path("c:d")).await);
        assert!(remote.exists(&live.path("usr-link")).await);
        assert!(!remote.exists(&live.path("nope")).await);

        remote.create_dir(&live.path("新目录")).await.unwrap();
        let err = remote.create_dir(&live.path("新目录")).await.unwrap_err();
        assert!(err.starts_with("新建文件夹失败：已存在"), "{}", err);

        let err = remote
            .rename(&live.path("a b.txt"), &live.path("c:d"))
            .await
            .unwrap_err();
        assert_eq!(err, "重命名失败：已有同名的「c:d」");
        remote
            .rename(&live.path("a b.txt"), &live.path("e.txt"))
            .await
            .unwrap();

        live.sh(&format!("touch '{}'", live.path("新目录/x")));
        let err = remote.remove(&live.path("新目录"), true).await.unwrap_err();
        assert!(err.starts_with("目录不为空："), "{}", err);
        remote.remove(&live.path("新目录/x"), false).await.unwrap();
        remote.remove(&live.path("新目录"), true).await.unwrap();
        remote.remove(&live.path("usr-link"), false).await.unwrap();
        let err = remote.remove(&live.path("nope"), false).await.unwrap_err();
        assert!(err.starts_with("删除失败：不存在（"), "{}", err);

        let err = remote.list_dir(&live.path("nope")).await.unwrap_err();
        assert!(err.starts_with("不存在（"), "{}", err);
        let err = remote.list_dir(&live.path("c:d")).await.unwrap_err();
        assert!(err.starts_with("不是目录（"), "{}", err);

        // What root makes is root's.
        assert_eq!(
            live.sh(&format!("stat -c %U '{}'", live.path("中文")))
                .trim(),
            "root"
        );
    });
    assert_eq!(
        live.sh(&format!("cd '{}' && ls -A | sort | tr '\\n' ' '", live.dir)),
        "c:d e.txt file-link 中文 "
    );
}

#[test]
#[ignore]
fn wsl_transfers_as_root_round_trip_and_keep_a_replaced_files_mode() {
    let Some(live) = Live::new_as("root-xfer", Some("root")) else {
        return;
    };
    let local_dir =
        std::env::temp_dir().join(format!("wezterm-live-root-xfer-{}", std::process::id()));
    std::fs::create_dir_all(&local_dir).unwrap();
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let up = local_dir.join("up.bin");
    std::fs::write(&up, &data).unwrap();
    let cancel = || Arc::new(AtomicBool::new(false));
    let t = || live.target.clone();

    smol::block_on(async {
        let dest = live.path("中文 文件.bin");
        let mut last = 0;
        run_wsl_as_upload(t(), up.clone(), dest.clone(), cancel(), |n| last = n)
            .await
            .unwrap();
        assert_eq!(last, data.len() as u64);
        assert_eq!(
            live.sh(&format!("stat -c '%s %U' '{dest}'")).trim(),
            format!("{} root", data.len())
        );

        let down = local_dir.join("down.bin");
        run_wsl_as_download(t(), dest.clone(), down.clone(), cancel(), |_| {})
            .await
            .unwrap();
        assert_eq!(std::fs::read(&down).unwrap(), data);

        // Replacing keeps the mode; nothing partial is left behind.
        live.sh(&format!("chmod 751 '{dest}'"));
        std::fs::write(&up, b"new").unwrap();
        run_wsl_as_upload(t(), up.clone(), dest.clone(), cancel(), |_| {})
            .await
            .unwrap();
        assert_eq!(
            live.sh(&format!("stat -c '%a %s' '{dest}'")).trim(),
            "751 3"
        );

        // Through a link, the file it leads to is replaced.
        live.sh(&format!("cd '{}' && ln -s '中文 文件.bin' link", live.dir));
        std::fs::write(&up, b"via link").unwrap();
        run_wsl_as_upload(t(), up.clone(), live.path("link"), cancel(), |_| {})
            .await
            .unwrap();
        assert_eq!(live.sh(&format!("cat '{dest}'")), "via link");
        assert_eq!(
            live.sh(&format!("readlink '{}'", live.path("link"))).trim(),
            "中文 文件.bin"
        );

        // Failures say why, and leave nothing behind on either side.
        let missing = local_dir.join("missing.bin");
        let err = run_wsl_as_download(t(), live.path("nope"), missing.clone(), cancel(), |_| {})
            .await
            .unwrap_err();
        assert!(err.starts_with("不存在（"), "{}", err);
        assert!(!missing.exists());
        assert!(!crate::sftp::transfer::partial_download_path(&missing).exists());
        let err = run_wsl_as_upload(t(), up.clone(), live.path("nope/x.bin"), cancel(), |_| {})
            .await
            .unwrap_err();
        assert!(err.starts_with("不存在（"), "{}", err);

        // A cancelled upload leaves nothing behind.
        std::fs::write(&up, &data).unwrap();
        let stop = Arc::new(AtomicBool::new(true));
        let err = run_wsl_as_upload(t(), up.clone(), live.path("gone.bin"), stop, |_| {})
            .await
            .unwrap_err();
        assert_eq!(err, crate::sftp::transfer::CANCELLED);
    });
    assert_eq!(
        live.sh(&format!("ls -A '{}' | sort | tr '\\n' ' '", live.dir)),
        "link 中文 文件.bin "
    );
    std::fs::remove_dir_all(&local_dir).unwrap();
}

#[test]
#[ignore]
fn wsl_transfers_round_trip_and_keep_a_replaced_files_mode() {
    let Some(live) = Live::new("xfer") else {
        return;
    };
    let local_dir = std::env::temp_dir().join(format!("wezterm-live-xfer-{}", std::process::id()));
    std::fs::create_dir_all(&local_dir).unwrap();
    let data: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
    let up = local_dir.join("up.bin");
    std::fs::write(&up, &data).unwrap();
    let cancel = || Arc::new(AtomicBool::new(false));

    smol::block_on(async {
        let dest = live.path("中文 文件.bin");
        let mut last = 0;
        run_wsl_upload(
            live.target.clone(),
            up.clone(),
            dest.clone(),
            cancel(),
            |n| last = n,
        )
        .await
        .unwrap();
        assert_eq!(last, data.len() as u64);
        assert_eq!(
            live.sh(&format!("stat -c %s '{dest}'")).trim(),
            data.len().to_string()
        );

        // Replacing keeps the mode; nothing partial is left behind.
        live.sh(&format!("chmod 751 '{dest}'"));
        std::fs::write(&up, b"new").unwrap();
        run_wsl_upload(
            live.target.clone(),
            up.clone(),
            dest.clone(),
            cancel(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(
            live.sh(&format!("stat -c '%a %s' '{dest}'")).trim(),
            "751 3"
        );
        assert_eq!(
            live.sh(&format!("ls -A '{}' | wc -l", live.dir)).trim(),
            "1"
        );

        // Through a link, the file it leads to is replaced.
        live.sh(&format!("cd '{}' && ln -s '中文 文件.bin' link", live.dir));
        std::fs::write(&up, b"via link").unwrap();
        run_wsl_upload(
            live.target.clone(),
            up.clone(),
            live.path("link"),
            cancel(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(live.sh(&format!("cat '{dest}'")), "via link");
        assert_eq!(
            live.sh(&format!("readlink '{}'", live.path("link"))).trim(),
            "中文 文件.bin"
        );

        let down = local_dir.join("down.bin");
        run_wsl_download(
            live.target.clone(),
            dest.clone(),
            down.clone(),
            cancel(),
            |_| {},
        )
        .await
        .unwrap();
        assert_eq!(std::fs::read(&down).unwrap(), b"via link");

        // A cancelled upload leaves nothing behind.
        std::fs::write(&up, &data).unwrap();
        let stop = Arc::new(AtomicBool::new(true));
        let err = run_wsl_upload(
            live.target.clone(),
            up.clone(),
            live.path("gone.bin"),
            stop,
            |_| {},
        )
        .await
        .unwrap_err();
        assert_eq!(err, crate::sftp::transfer::CANCELLED);
        assert_eq!(
            live.sh(&format!("ls -A '{}' | sort | tr '\\n' ' '", live.dir)),
            "link 中文 文件.bin "
        );
    });
    std::fs::remove_dir_all(&local_dir).unwrap();
}
