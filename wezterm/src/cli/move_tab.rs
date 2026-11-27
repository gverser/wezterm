use clap::{ArgGroup, Parser};
use mux::pane::PaneId;
use mux::tab::{SplitDirection, SplitRequest, SplitSize, TabDest, TabId};
use mux::window::WindowId;
use wezterm_client::client::Client;

/// Exactly one of --window-id, --new-window, --split-of and --stack-of says
/// where the tab goes.
//
// The options that go with only one of them conflict with the other three
// rather than `requires` theirs: clap skips a `requires` whose target
// conflicts with an argument that is present, and the members of "dest" all
// conflict with each other, so `--stack-of 7 --left` got through. (A plain
// comment: a second doc paragraph would become the command's long help.)
#[derive(Debug, Parser, Clone)]
#[command(group(
    ArgGroup::new("dest")
        .required(true)
        .args(["window_id", "new_window", "split_of", "stack_of"])
))]
#[command(group(
    ArgGroup::new("side")
        .args(["left", "right", "top", "bottom"])
        .conflicts_with_all(["window_id", "new_window", "stack_of"])
))]
#[command(group(
    ArgGroup::new("size")
        .args(["cells", "percent"])
        .conflicts_with_all(["window_id", "new_window", "stack_of"])
))]
pub struct MoveTab {
    /// The tab to move. The default is the tab of the current pane, based
    /// on the environment variable WEZTERM_PANE.
    #[arg(long)]
    tab_id: Option<TabId>,

    /// Move the tab into this window, at --index among its tabs (the end
    /// if omitted). It becomes the window's active tab.
    #[arg(long)]
    window_id: Option<WindowId>,

    /// Move the tab into a new window, in --workspace if given.
    #[arg(long)]
    new_window: bool,

    /// Put the tab's panes beside this pane, of another tab, on the side
    /// that --left, --right, --top or --bottom names (the right if none
    /// does), taking --percent or --cells of its space (half if neither).
    #[arg(long)]
    split_of: Option<PaneId>,

    /// Add the tab's panes to the stack that holds this pane, of another
    /// tab, at --index among its members (the end if omitted). That tab
    /// needs a pane tab bar; see enable_pane_tab_bar.
    #[arg(long)]
    stack_of: Option<PaneId>,

    /// With --window-id or --stack-of: the position to move to.
    #[arg(long, conflicts_with_all = ["new_window", "split_of"])]
    index: Option<usize>,

    /// With --new-window: the workspace of the new window.
    #[arg(long, conflicts_with_all = ["window_id", "split_of", "stack_of"])]
    workspace: Option<String>,

    /// With --split-of: put the panes on its left.
    #[arg(long)]
    left: bool,

    /// With --split-of: put the panes on its right.
    #[arg(long)]
    right: bool,

    /// With --split-of: put the panes above it.
    #[arg(long)]
    top: bool,

    /// With --split-of: put the panes below it.
    #[arg(long)]
    bottom: bool,

    /// With --split-of: the number of cells the panes take.
    #[arg(long)]
    cells: Option<usize>,

    /// With --split-of: the share of the space the panes take, in percent.
    #[arg(long)]
    percent: Option<u8>,
}

impl MoveTab {
    fn dest(&self) -> anyhow::Result<TabDest> {
        // Past the end means the end, for both kinds of index.
        let index = self.index.unwrap_or(usize::MAX);
        if let Some(window_id) = self.window_id {
            Ok(TabDest::Window {
                window_id: Some(window_id),
                index,
                workspace: None,
            })
        } else if self.new_window {
            Ok(TabDest::Window {
                window_id: None,
                index: 0,
                workspace: self.workspace.clone(),
            })
        } else if let Some(pane_id) = self.split_of {
            let direction = if self.top || self.bottom {
                SplitDirection::Vertical
            } else {
                SplitDirection::Horizontal
            };
            Ok(TabDest::Split {
                pane_id,
                request: SplitRequest {
                    direction,
                    target_is_second: !(self.left || self.top),
                    top_level: false,
                    size: match (self.cells, self.percent) {
                        (Some(cells), _) => SplitSize::Cells(cells),
                        (_, Some(percent)) => SplitSize::Percent(percent),
                        (None, None) => SplitSize::Percent(50),
                    },
                },
            })
        } else if let Some(pane_id) = self.stack_of {
            Ok(TabDest::Stack { pane_id, index })
        } else {
            // clap requires one of them.
            anyhow::bail!("say where the tab goes")
        }
    }

    pub async fn run(&self, client: Client) -> anyhow::Result<()> {
        let dest = self.dest()?;
        let tab_id = match self.tab_id {
            Some(tab_id) => tab_id,
            None => {
                let pane_id = client.resolve_pane_id(None).await?;
                let panes = client.list_panes().await?;
                panes
                    .tabs
                    .into_iter()
                    .flat_map(|tabroot| tabroot.into_pane_entries())
                    .find(|entry| entry.pane_id == pane_id)
                    .map(|entry| entry.tab_id)
                    .ok_or_else(|| anyhow::anyhow!("pane {} is in no tab", pane_id))?
            }
        };

        let moved = client.move_tab(codec::MoveTab { tab_id, dest }).await?;
        println!("{}", moved.window_id);
        Ok(())
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn parse(args: &[&str]) -> Result<MoveTab, clap::Error> {
        MoveTab::try_parse_from(std::iter::once("move-tab").chain(args.iter().copied()))
    }

    #[test]
    fn move_tab_parses_each_destination() {
        let window = parse(&["--tab-id", "3", "--window-id", "2", "--index", "1"]).unwrap();
        assert_eq!(
            window.dest().unwrap(),
            TabDest::Window {
                window_id: Some(2),
                index: 1,
                workspace: None
            }
        );
        let new_window = parse(&["--new-window", "--workspace", "w"]).unwrap();
        assert_eq!(
            new_window.dest().unwrap(),
            TabDest::Window {
                window_id: None,
                index: 0,
                workspace: Some("w".into())
            }
        );
        let split = parse(&["--split-of", "7", "--top", "--cells", "5"]).unwrap();
        assert_eq!(
            split.dest().unwrap(),
            TabDest::Split {
                pane_id: 7,
                request: SplitRequest {
                    direction: SplitDirection::Vertical,
                    target_is_second: false,
                    top_level: false,
                    size: SplitSize::Cells(5),
                },
            }
        );
        let beside = parse(&["--split-of", "7"]).unwrap();
        assert_eq!(
            beside.dest().unwrap(),
            TabDest::Split {
                pane_id: 7,
                request: SplitRequest {
                    direction: SplitDirection::Horizontal,
                    target_is_second: true,
                    top_level: false,
                    size: SplitSize::Percent(50),
                },
            }
        );
        let stack = parse(&["--stack-of", "7"]).unwrap();
        assert_eq!(
            stack.dest().unwrap(),
            TabDest::Stack {
                pane_id: 7,
                index: usize::MAX
            }
        );
    }

    #[test]
    fn move_tab_needs_exactly_one_destination() {
        assert!(parse(&["--tab-id", "3"]).is_err());
        assert!(parse(&["--window-id", "2", "--new-window"]).is_err());
        assert!(parse(&["--split-of", "7", "--stack-of", "8"]).is_err());
        // Options of one destination do not go with another.
        assert!(parse(&["--stack-of", "7", "--left"]).is_err());
        assert!(parse(&["--window-id", "2", "--workspace", "w"]).is_err());
        assert!(parse(&["--split-of", "7", "--left", "--right"]).is_err());
        assert!(parse(&["--window-id", "2", "--left"]).is_err());
        assert!(parse(&["--new-window", "--cells", "5"]).is_err());
        assert!(parse(&["--stack-of", "7", "--percent", "30"]).is_err());
        assert!(parse(&["--stack-of", "7", "--workspace", "w"]).is_err());
        assert!(parse(&["--split-of", "7", "--cells", "5", "--percent", "30"]).is_err());
        assert!(parse(&["--new-window", "--index", "1"]).is_err());
    }
}
