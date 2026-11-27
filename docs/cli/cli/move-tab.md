# `wezterm cli move-tab`

{{since('nightly')}}

*Run `wezterm cli move-tab --help` to see more help*

Moves a whole window tab, with all of its splits and the terminals stacked in
them, as dragging it does (see
[Dragging tabs](../../config/lua/config/enable_tab_bar.md#dragging-tabs)).
Exactly one of these says where it goes:

* `--window-id WINDOW_ID` - into that window, at `--index INDEX` among its
  tabs, or at the end if `--index` is omitted. It becomes the active tab.
* `--new-window` - into a new window, in the workspace named by
  `--workspace WORKSPACE` if given.
* `--split-of PANE_ID` - beside that pane, which is in another window tab, on
  the side named by `--left`, `--right`, `--top` or `--bottom` (the right if
  none is given), taking `--percent PERCENT` or `--cells CELLS` of its space
  (half if neither is given). The window tab it came from goes away.
* `--stack-of PANE_ID` - into the stack of the split that holds that pane, at
  `--index INDEX` among its terminals or at the end. That window tab needs a
  tab strip; see [enable_pane_tab_bar](../../config/lua/config/enable_pane_tab_bar.md).

`--tab-id TAB_ID` names the window tab to move; the default is the tab of the
current pane. See also [Targeting Panes](index.md#targeting-panes).

On success it prints the id of the window the tab, or its terminals, ended up
in. A move that is not possible, such as between domains, into itself, or
into the stack of a window tab without a strip, fails with the reason and
changes nothing.

## Synopsis

```console
{% include "../../examples/cmd-synopsis-wezterm-cli-move-tab--help.txt" %}
```
