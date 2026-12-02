---
tags:
  - pane
---
# `auto_equalize_panes = true`

{{since('nightly')}}

When `true`, splitting a pane gives every pane in its row (for a split to the
left or right) or column (for a split up or down) the same share, instead of
halving the pane that was split. Splitting the right hand pane of two side by
side panes makes three columns of a third each, rather than one half and two
quarters.

Only that row or column changes: panes elsewhere in the window tab keep their
size, including any that were resized by hand. A pane that is itself split
the other way counts as wide as its widest row, so that the columns line up:
splitting the left pane of `A | (B over C|D)` gives four columns of a quarter
each, with `B` spanning the right two.

Closing a pane evens out the rest of its row or column in the same way,
rather than giving all its room to the neighbor that took its place.

This applies to splits that ask for the default size, which is what
[SplitHorizontal](../keyassignment/SplitHorizontal.md),
[SplitVertical](../keyassignment/SplitVertical.md), dragging a tab or pane
beside another, and `wezterm cli split-pane` without `--cells` or `--percent`
do. A split with an explicit size other than 50% is made at that size, as
before. Nothing is evened out while a pane is zoomed.

Each terminal whose size changes is resized once, straight to its new size.

Set it to `false` to have a split halve the pane, and a closed pane's room
go to its neighbor, as upstream wezterm does:

```lua
config.auto_equalize_panes = false
```

Either way, [EqualizePanes](../keyassignment/EqualizePanes.md)
(`CTRL+SHIFT+ALT+=`) evens out the whole window tab on demand.
