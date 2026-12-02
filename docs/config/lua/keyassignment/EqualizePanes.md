# `EqualizePanes`

{{since('nightly')}}

Lays the panes of the current window tab out afresh so that panes side by
side have the same width and panes one above the other the same height,
throughout the tab. A pane that is split the other way counts as wide (or
tall) as its widest row (or tallest column), so that, say, `A | (B over C|D)`
becomes four columns of a quarter each, with `B` spanning the right two.

Columns or rows that do not divide evenly go one each to the rightmost (or
bottom) panes. Each terminal whose size changes is resized once, straight to
its new size.

Nothing happens while a pane is zoomed, or while an overlay such as copy mode
or the launcher covers the pane.

The default key assignment is `CTRL+SHIFT+ALT+=`:

```lua
local wezterm = require 'wezterm'
local act = wezterm.action
local config = {}

config.keys = {
  {
    key = '=',
    mods = 'CTRL|SHIFT|ALT',
    action = act.EqualizePanes,
  },
}
return config
```

With [auto_equalize_panes](../config/auto_equalize_panes.md), on by default,
splitting or closing a pane already evens out the row or column it was in;
this action evens out everything else too, such as after resizing panes by
hand.

See also:

 * [auto_equalize_panes](../config/auto_equalize_panes.md)
 * [AdjustPaneSize](AdjustPaneSize.md)
 * [TogglePaneZoomState](TogglePaneZoomState.md)
