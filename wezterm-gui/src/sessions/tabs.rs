//! The tabs a session node is holding, and which of them are busy.
//!
//! Busy is read from what the program in a tab tells the terminal. Claude
//! Code puts a spinner frame at the front of its title while it works (◐ and
//! ◑ alternating, about once a second) and ✳ while it waits. It sends no
//! OSC 9;4 progress to WezTerm -- it only does that for ConEmu, ghostty and
//! iTerm2 -- but other programs do, so a progress report counts as well.
//! A shell running a long command says nothing either way.

use super::{NodeId, RowKind, VisibleRow};
use mux::tab::TabId;
use mux::Mux;
use wezterm_term::Progress;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// Working: a spinner in the title, or a progress report.
    Running,
    /// Claude Code waiting for input.
    Idle,
    /// Nothing says either way: a shell, an editor.
    Unknown,
}

/// The frames of Claude Code's title spinner. Only ◐ and ◑ have been seen;
/// the other two quarters are the same figure turned.
const SPINNER: [char; 4] = ['◐', '◓', '◑', '◒'];

/// Claude Code's mark while it waits for input.
const WAITING: char = '✳';

/// How the sidebar marks a working tab: one of the spinner's frames, so that
/// it reads the same as the tab bar.
pub const RUNNING_MARK: &str = "◑";
pub const WAITING_MARK: &str = "✳";

/// What a title says about the program that set it, and the title without
/// that mark.
///
/// A mark is only one when a space follows it: a title that merely starts
/// with one of these characters is left alone.
pub fn title_activity(title: &str) -> (Activity, &str) {
    let mut chars = title.chars();
    let activity = match chars.next() {
        Some(c) if SPINNER.contains(&c) => Activity::Running,
        Some(WAITING) => Activity::Idle,
        _ => return (Activity::Unknown, title),
    };
    match chars.as_str().strip_prefix(' ') {
        Some(rest) => (activity, rest),
        None => (Activity::Unknown, title),
    }
}

/// Whether a progress report says something is under way. An error is a
/// state the program stopped in, not work going on; a pause arrives as None.
pub fn progress_running(progress: &Progress) -> bool {
    matches!(progress, Progress::Percentage(_) | Progress::Indeterminate)
}

/// A pane's activity, and its title without the status mark.
pub fn pane_activity(title: &str, progress: &Progress) -> (Activity, String) {
    let (activity, rest) = title_activity(title);
    let activity = if progress_running(progress) {
        Activity::Running
    } else {
        activity
    };
    (activity, rest.to_string())
}

/// A tab works if any pane in it does, the hidden members of a stack
/// included: the one doing the work need not be the one in front. Otherwise
/// it is what the pane in front says.
pub fn tab_activity(shown: Activity, panes: impl IntoIterator<Item = Activity>) -> Activity {
    if panes.into_iter().any(|a| a == Activity::Running) {
        Activity::Running
    } else {
        shown
    }
}

/// The session node whose terminals live in `workspace`; the inverse of
/// `NodeId::workspace_name`.
pub fn session_of_workspace(workspace: &str) -> Option<NodeId> {
    workspace.strip_prefix("session:")?.parse().ok().map(NodeId)
}

/// One tab, as the sidebar lists it under its session.
#[derive(Debug, Clone, PartialEq)]
pub struct SessionTab {
    pub tab_id: TabId,
    pub title: String,
    pub activity: Activity,
}

pub fn running_count(tabs: &[SessionTab]) -> usize {
    tabs.iter()
        .filter(|tab| tab.activity == Activity::Running)
        .count()
}

/// How many tabs are running, and how many are open, across the tabs of
/// several sessions put together.
pub fn tab_totals<'a>(sessions: impl IntoIterator<Item = &'a [SessionTab]>) -> (usize, usize) {
    sessions.into_iter().fold((0, 0), |(running, open), tabs| {
        (running + running_count(tabs), open + tabs.len())
    })
}

/// The tabs open in `workspace`, window by window, each in tab bar order.
///
/// The title is the one the tab bar shows when no `format-tab-title` handler
/// changes it: the tab's own title if it was given one, otherwise that of the
/// pane in front.
pub fn session_tabs(workspace: &str) -> Vec<SessionTab> {
    let mux = Mux::get();
    let mut out = vec![];
    for window_id in mux.iter_windows_in_workspace(workspace) {
        // Cloned out so that the window's lock is not held while the panes
        // are asked for their titles.
        let tabs: Vec<_> = match mux.get_window(window_id) {
            Some(window) => window.iter().cloned().collect(),
            None => continue,
        };
        for tab in tabs {
            let panes = tab.iter_all_panes();
            let shown = tab
                .get_active_pane()
                .map(|pane| pane_activity(&pane.get_title(), &pane.get_progress()))
                .unwrap_or((Activity::Unknown, String::new()));
            let activity = tab_activity(
                shown.0,
                panes
                    .iter()
                    .map(|pane| pane_activity(&pane.get_title(), &pane.get_progress()).0),
            );
            let tab_title = tab.get_title();
            let title = if tab_title.is_empty() {
                shown.1
            } else {
                title_activity(&tab_title).1.to_string()
            };
            out.push(SessionTab {
                tab_id: tab.tab_id(),
                title,
                activity,
            });
        }
    }
    out
}

/// One line of the session tree as drawn.
#[derive(Debug, Clone, PartialEq)]
pub enum TreeLine<'a, T> {
    Node(VisibleRow<'a>),
    /// A tab of an open session, listed under it one level in.
    Tab {
        session: NodeId,
        depth: usize,
        tab: T,
    },
}

/// The tree's rows with the tabs of each open session after it.
///
/// `open_tabs` gives the tabs to list under a session: none for one that is
/// not open. Folders have no tabs of their own.
pub fn tree_lines<'a, T>(
    rows: Vec<VisibleRow<'a>>,
    mut open_tabs: impl FnMut(NodeId) -> Vec<T>,
) -> Vec<TreeLine<'a, T>> {
    let mut lines = Vec::with_capacity(rows.len());
    for row in rows {
        let (id, depth, kind) = (row.id, row.depth, row.kind);
        lines.push(TreeLine::Node(row));
        if kind == RowKind::Session {
            lines.extend(open_tabs(id).into_iter().map(|tab| TreeLine::Tab {
                session: id,
                depth: depth + 1,
                tab,
            }));
        }
    }
    lines
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn claude_codes_spinner_means_running_and_is_not_part_of_the_title() {
        assert_eq!(
            title_activity("◑ 侧边栏标签运行状态"),
            (Activity::Running, "侧边栏标签运行状态")
        );
        assert_eq!(title_activity("◐ 白皮书"), (Activity::Running, "白皮书"));
        assert_eq!(title_activity("◓ x").0, Activity::Running);
        assert_eq!(title_activity("◒ x").0, Activity::Running);
    }

    #[test]
    fn the_waiting_mark_means_idle() {
        assert_eq!(
            title_activity("✳ Claude Code"),
            (Activity::Idle, "Claude Code")
        );
    }

    #[test]
    fn any_other_title_says_nothing() {
        for title in ["pwsh.exe", "", "◑", "◑x", "✳", "a ◑ b", "vim ✳"] {
            assert_eq!(
                title_activity(title),
                (Activity::Unknown, title),
                "{title:?}"
            );
        }
    }

    #[test]
    fn progress_under_way_counts_as_running() {
        assert!(progress_running(&Progress::Percentage(40)));
        assert!(progress_running(&Progress::Indeterminate));
        assert!(!progress_running(&Progress::None));
        assert!(!progress_running(&Progress::Error(40)));
        assert_eq!(
            pane_activity("cargo", &Progress::Indeterminate),
            (Activity::Running, "cargo".to_string())
        );
        assert_eq!(
            pane_activity("✳ Claude Code", &Progress::None),
            (Activity::Idle, "Claude Code".to_string())
        );
    }

    #[test]
    fn a_tab_works_if_any_of_its_panes_does() {
        use Activity::*;
        assert_eq!(tab_activity(Idle, [Idle, Running]), Running);
        assert_eq!(tab_activity(Unknown, [Unknown, Running]), Running);
        assert_eq!(tab_activity(Idle, [Idle, Unknown]), Idle);
        assert_eq!(tab_activity(Unknown, [Idle, Unknown]), Unknown);
    }

    #[test]
    fn a_session_workspace_names_its_node() {
        assert_eq!(
            session_of_workspace(&NodeId(22).workspace_name()),
            Some(NodeId(22))
        );
        assert_eq!(session_of_workspace("default"), None);
        assert_eq!(session_of_workspace("session:"), None);
        assert_eq!(session_of_workspace("session:x"), None);
    }

    fn row(id: u64, depth: usize, kind: RowKind) -> VisibleRow<'static> {
        VisibleRow {
            id: NodeId(id),
            name: "",
            depth,
            kind,
        }
    }

    #[test]
    fn an_open_sessions_tabs_follow_it_one_level_in() {
        let rows = vec![
            row(1, 0, RowKind::Folder { expanded: true }),
            row(2, 1, RowKind::Session),
            row(3, 1, RowKind::Session),
        ];
        let lines = tree_lines(rows, |id| match id.0 {
            2 => vec!["a", "b"],
            // Asked about every session, folders never.
            3 => vec![],
            other => panic!("asked for the tabs of {}", other),
        });
        let shape: Vec<_> = lines
            .iter()
            .map(|line| match line {
                TreeLine::Node(row) => format!("node {} at {}", row.id.0, row.depth),
                TreeLine::Tab {
                    session,
                    depth,
                    tab,
                } => format!("tab {tab} of {} at {depth}", session.0),
            })
            .collect();
        assert_eq!(
            shape,
            [
                "node 1 at 0",
                "node 2 at 1",
                "tab a of 2 at 2",
                "tab b of 2 at 2",
                "node 3 at 1",
            ]
        );
    }

    #[test]
    fn running_tabs_are_counted() {
        let tab = |activity| SessionTab {
            tab_id: 0,
            title: String::new(),
            activity,
        };
        assert_eq!(
            running_count(&[
                tab(Activity::Running),
                tab(Activity::Idle),
                tab(Activity::Unknown),
                tab(Activity::Running),
            ]),
            2
        );
        assert_eq!(running_count(&[]), 0);
    }

    #[test]
    fn sidebar_totals_add_up_every_sessions_tabs() {
        let tab = |activity| SessionTab {
            tab_id: 0,
            title: String::new(),
            activity,
        };
        let busy = [tab(Activity::Running), tab(Activity::Idle)];
        let quiet = [tab(Activity::Unknown)];
        let both = [tab(Activity::Running), tab(Activity::Running)];
        assert_eq!(
            tab_totals([&busy[..], &quiet[..], &[][..], &both[..]]),
            (3, 5)
        );
        // Sessions open but none busy: the open count alone.
        assert_eq!(tab_totals([&quiet[..], &quiet[..]]), (0, 2));
        assert_eq!(tab_totals(std::iter::empty::<&[SessionTab]>()), (0, 0));
    }
}
