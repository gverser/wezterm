# `MovePanesToNewTabs`

{{since('nightly')}}

Makes every terminal of the current window tab a window tab of its own:
each split, and each terminal stacked in a split, whether or not it is the
one shown. They take the place of the window tab on the tab bar, in order:
splits from left to right and top to bottom, and within a split in the order
of its tabs. The terminal that had the focus stays in the original window tab,
which stays the active one.

This undoes dragging several window tabs into one, as far as putting each
terminal back on the tab bar goes; it does not remember how they were split
before.

Each terminal is resized once, straight to the size of the window tab. The new
window tabs have a tab strip if the original one had.

A window tab with a single terminal is left as it is.

There is no default key assignment. It is in the command palette, or you can
bind it yourself:

```lua
local wezterm = require 'wezterm'
local act = wezterm.action
local config = {}

config.keys = {
  {
    key = 'b',
    mods = 'CTRL|SHIFT|ALT',
    action = act.MovePanesToNewTabs,
  },
}
return config
```

See also:

 * [SpreadPaneStack](SpreadPaneStack.md)
 * [PaneSelect](PaneSelect.md), whose `MoveToNewTab` mode moves one terminal
 * [wezterm cli move-tab](../../../cli/cli/move-tab.md)
