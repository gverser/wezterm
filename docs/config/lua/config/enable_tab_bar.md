---
tags:
  - appearance
  - tab_bar
---
# `enable_tab_bar = true`

Controls whether the tab bar is enabled.
Set to `false` to disable it.

See also [hide_tab_bar_if_only_one_tab](hide_tab_bar_if_only_one_tab.md)

## Dragging tabs

{{since('nightly')}}

Pressing a tab on the tab bar does not switch to it straight away: releasing
the button without moving does. That way a tab that is not in front can be
dragged next to the one that is. Middle click and right click are unchanged.

Moving the pointer half a cell or more with the button down starts a drag.
Nothing moves while the button is held: the tab you are dragging is dimmed, and
the place it would go is marked, with a line between two tabs or with a wash
over the part of a split it would take. The move happens once, when you release
the button. Releasing where nothing is marked, pressing `Esc`, or the window
losing focus cancels the drag; `Esc` is not passed on to the terminal.

A window tab always moves as a whole, with all of its splits, keeping their
sizes.

| Release the tab | Result |
|-----------------|--------|
| Between two tabs on the tab bar | Move it there |
| Near an edge of a split (within 30% of its width or height) | Make it a split on that side, taking half of that split's space; it leaves the tab bar |
| In the middle of a split, or on the strip of a split | Add its terminals to that split's stack; it leaves the tab bar. Needs [enable_pane_tab_bar](enable_pane_tab_bar.md) |
| On a tab of another window of the same workspace (Windows) | Move it into that window, between the tabs the line marks |
| On a split of another window of the same workspace (Windows) | As for a split of this window |
| Outside every wezterm window (Windows) | Open a new window with it, placed so that the tab is under the pointer |

Holding the pointer still over another tab for a moment switches to that tab,
as a click would, so that you can go on to drop into one of its splits.

Some drops are not offered, and nothing is marked there:

 * between tabs from different domains, a tab cannot become a split or join a
   stack of the other; it can still be moved along a tab bar or into another
   window;
 * a tab of a tmux session attached with `tmux -CC` can only be moved along
   its own tab bar;
 * a window tab without strips (see
   [enable_pane_tab_bar](enable_pane_tab_bar.md)) has no stacks to join, and
   cannot take a dragged tab that has stacks of its own as a split either;
 * the only tab of a window is not dragged out of it to make a new window.

Taking the last tab out of a window closes that window. If the window's file
page is transferring files at the time, you are asked first, as when closing
the window.

On Windows a translucent copy of the tab follows the pointer, also outside the
window. On other systems a tab can only be dragged within its own window.

The tabs on the strips of splits can be dragged the same way; see
[enable_pane_tab_bar](enable_pane_tab_bar.md).
