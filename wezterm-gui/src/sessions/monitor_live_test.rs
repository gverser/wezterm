//! The monitor script in a real WSL distribution. Ignored unless asked for:
//!
//! ```text
//! $env:WEZTERM_LIVE_WSL = 'Ubuntu'
//! cargo test -p wezterm-gui --bin wezterm-gui -- --ignored monitor_live
//! ```
//!
//! Works in a directory of its own under /tmp and removes it.

use crate::sessions::monitor::monitor_exec;
use crate::sessions::monitor_proto::{FrameParser, ParseEvent, MONITOR_SCRIPT};
use crate::sessions::wsl::{self, WslTarget};
use std::io::{BufRead, BufReader, Write};
use std::process::Stdio;
use std::sync::mpsc;
use std::time::Duration;

/// A shell in a terminal of its own, in `dir`, carrying what a wezterm pane's
/// shell carries for pane `pane` of wezterm process `owner`.
fn fake_pane(target: &WslTarget, dir: &str, pane: u64, owner: &str) -> config::ProcessTree {
    // Every process carrying the ids is in `dir`, whichever is reported.
    let run = format!(
        "cd '{dir}' && exec env WEZTERM_REMOTE_PANE={pane} WEZTERM_PANE_OWNER_PID={owner} \
         script -qfc 'exec sleep 120' /dev/null"
    );
    let mut cmd = wsl::command(target, &["sh", "-c", &run]);
    // Held open: `script` ends when its input does.
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    config::ProcessTree::spawn(&mut cmd).unwrap()
}

/// The monitor run for wezterm process `owner`, and its frames as they come.
fn monitor(target: &WslTarget, owner: &str) -> (config::ProcessTree, mpsc::Receiver<ParseEvent>) {
    let mut cmd = wsl::command(target, &monitor_exec(owner));
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut tree = config::ProcessTree::spawn(&mut cmd).unwrap();
    tree.child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(MONITOR_SCRIPT.as_bytes())
        .unwrap();
    let stdout = tree.child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut parser = FrameParser::default();
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Some(event) = parser.feed_line(&line) {
                if tx.send(event).is_err() {
                    break;
                }
            }
        }
    });
    (tree, rx)
}

/// The panes reported in each of the next `frames` frames.
fn reported(rx: &mpsc::Receiver<ParseEvent>, frames: usize) -> Vec<Vec<(u64, Option<String>)>> {
    (0..frames)
        .map(|_| match rx.recv_timeout(Duration::from_secs(30)) {
            Ok(ParseEvent::Frame(frame)) => frame.cwds,
            other => panic!("expected a frame, got {:?}", other),
        })
        .collect()
}

#[test]
#[ignore]
fn the_monitor_reports_only_its_own_processs_panes() {
    let Ok(distro) = std::env::var("WEZTERM_LIVE_WSL") else {
        return;
    };
    let target = WslTarget { distro, user: None };
    let dir = format!("/tmp/wezterm-live-monitor-{}", std::process::id());
    let sh = |script: &str| smol::block_on(wsl::run(&target, &["sh", "-c", script])).unwrap();
    sh(&format!(
        "rm -rf '{dir}' && mkdir -p '{dir}/mine' '{dir}/theirs'"
    ));
    // Removed however the test ends, with the fake panes: ending wsl.exe
    // leaves what it started there running.
    struct Cleanup<'a>(&'a dyn Fn(&str) -> String, String);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            (self.0)(&format!(
                "for p in /proc/[0-9]*; do case $(readlink $p/cwd) in '{0}'/*) kill ${{p#/proc/}};; esac; done 2>/dev/null; rm -rf '{0}'",
                self.1
            ));
        }
    }
    let _cleanup = Cleanup(&sh, dir.clone());

    // Two wezterm processes, each with a pane 7.
    let theirs = fake_pane(&target, &format!("{dir}/theirs"), 7, "111");
    let mine = fake_pane(&target, &format!("{dir}/mine"), 7, "222");

    let (mut mon, rx) = monitor(&target, "222");
    let frames = reported(&rx, 6);
    mon.kill();
    // The panes take a moment to start; once there, only ours is seen.
    let last = frames.last().unwrap().clone();
    assert_eq!(last, vec![(7, Some(format!("{dir}/mine")))], "{:?}", frames);
    assert!(
        frames.iter().all(|f| f
            .iter()
            .all(|(_, d)| d.as_deref().map_or(true, |d| d.ends_with("/mine")))),
        "{:?}",
        frames
    );

    // A process with no panes there sees none.
    let (mut mon, rx) = monitor(&target, "333");
    let frames = reported(&rx, 3);
    mon.kill();
    assert!(frames.iter().all(|f| f.is_empty()), "{:?}", frames);

    drop((theirs, mine));
}
