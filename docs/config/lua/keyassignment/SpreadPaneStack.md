# `SpreadPaneStack`

{{since('nightly')}}

Lays the terminals stacked in the current split out side by side: each one
becomes a split of its own, left to right in the order of their tabs on the
strip, and together they fill the space the stack had, in equal widths. Any
columns left over after dividing go one each to the leftmost splits. The
terminal that had the focus keeps it.

It is the keyboard equivalent of the `◫` button at the right end of the tab
strip, which is there whenever a split holds more than one terminal.

The window tab must have a tab strip, which needs
[enable_pane_tab_bar](../config/enable_pane_tab_bar.md). Nothing happens, beyond
a line in the log, when the split holds a single terminal, or when it is too
narrow to give every terminal at least 10 columns. A zoomed pane is unzoomed
first.

Each terminal is resized once, straight to its new size, and the new layout
appears in one step.

The default key assignment is `CTRL+SHIFT+ALT+E`:

```lua
local wezterm = require 'wezterm'
local act = wezterm.action
local config = {}

config.enable_pane_tab_bar = true
config.keys = {
  {
    key = 'e',
    mods = 'CTRL|SHIFT|ALT',
    action = act.SpreadPaneStack,
  },
}
return config
```

There is no action that stacks them again; drag the tabs back onto one
strip, or use [MovePaneToStack](MovePaneToStack.md).

See also:

 * [enable_pane_tab_bar](../config/enable_pane_tab_bar.md)
 * [MovePanesToNewTabs](MovePanesToNewTabs.md)
 * [MovePaneToStack](MovePaneToStack.md)
