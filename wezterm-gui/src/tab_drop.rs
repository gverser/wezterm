//! What dropping a dragged tab does, decided from plain facts about the
//! drag and the place it is dropped on, so that every case of the design's
//! drop table can be tested without a window.
//!
//! A top tab (on the window tab bar) always moves as a whole tab: its id and
//! the splits inside it are kept. A strip tab (on the one-row strip of a
//! split) always moves as the single terminal it shows.
use mux::domain::DomainId;
use mux::pane::PaneId;
use mux::tab::{SplitDirection, SplitRequest, TabDest, TabId};

/// The share of a split's width or height, from each edge, in which a drop
/// puts the tab beside it rather than into its stack.
pub const EDGE_BAND: f32 = 0.3;

/// Which part of a split the pointer is over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Zone {
    Left,
    Right,
    Top,
    Bottom,
    Center,
}

impl Zone {
    /// The split that puts a new side on this edge of the target.
    fn request(self) -> Option<SplitRequest> {
        let (direction, target_is_second) = match self {
            Zone::Left => (SplitDirection::Horizontal, false),
            Zone::Right => (SplitDirection::Horizontal, true),
            Zone::Top => (SplitDirection::Vertical, false),
            Zone::Bottom => (SplitDirection::Vertical, true),
            Zone::Center => return None,
        };
        Some(SplitRequest {
            direction,
            target_is_second,
            ..Default::default()
        })
    }
}

/// The zone of a split at pixel rect (`left`, `top`, `width`, `height`) that
/// the point (`x`, `y`) is in: the nearest edge if it is within
/// `EDGE_BAND` of it, else the middle.
pub fn zone_at(left: f32, top: f32, width: f32, height: f32, x: f32, y: f32) -> Zone {
    // Distances to each edge as a share of the size across it, so that a
    // wide split and a tall one get bands of the same proportion.
    let fx = if width > 0. { (x - left) / width } else { 0.5 };
    let fy = if height > 0. { (y - top) / height } else { 0.5 };
    let mut zone = Zone::Center;
    let mut nearest = EDGE_BAND;
    for (edge, distance) in [
        (Zone::Left, fx),
        (Zone::Right, 1. - fx),
        (Zone::Top, fy),
        (Zone::Bottom, 1. - fy),
    ] {
        if distance < nearest {
            nearest = distance;
            zone = edge;
        }
    }
    zone
}

/// The part of the rect that `zone` would give the dropped tab: the half
/// on that side, or all of it for the middle.
pub fn zone_rect(left: f32, top: f32, width: f32, height: f32, zone: Zone) -> (f32, f32, f32, f32) {
    let (half_width, half_height) = (width / 2., height / 2.);
    match zone {
        Zone::Left => (left, top, half_width, height),
        Zone::Right => (left + half_width, top, half_width, height),
        Zone::Top => (left, top, width, half_height),
        Zone::Bottom => (left, top + half_height, width, half_height),
        Zone::Center => (left, top, width, height),
    }
}

/// The member of a stack (`stack`, in strip order) that stands for it as a
/// drop target: the first one that is not the dragged pane, since a pane
/// cannot be placed beside or into a stack by naming itself.
pub fn stack_target(stack: &[PaneId], dragged: Option<PaneId>) -> Option<PaneId> {
    stack
        .iter()
        .copied()
        .find(|&id| Some(id) != dragged)
        .or_else(|| stack.first().copied())
}

/// What is being dragged, and what the drop table needs to know about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Dragged {
    pub what: What,
    /// The tab it belongs to, and that tab's place in its window.
    pub tab_id: TabId,
    pub tab_index: usize,
    /// Every pane of that tab, hidden stack members included.
    pub tab_pane_count: usize,
    /// Whether any stack of that tab has more than one member.
    pub tab_has_stacks: bool,
    pub domain: DomainId,
    pub tmux: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum What {
    TopTab,
    StripTab {
        pane_id: PaneId,
        /// Members of the stack it is in, itself included.
        stack_len: usize,
    },
}

/// The tab a strip or split belongs to, as the drop table needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TargetTab {
    pub tab_id: TabId,
    pub header_rows: usize,
    pub domain: DomainId,
    pub tmux: bool,
}

/// Where the pointer is, in the window the drag started in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Over {
    /// The gap `gap` of the window tab bar, counting every tab drawn there.
    TopBar { gap: usize },
    /// The gap `gap` of the strip of the stack holding `target_pane_id`;
    /// `from` is the dragged pane's place in that stack if it is a member.
    Strip {
        tab: TargetTab,
        target_pane_id: PaneId,
        gap: usize,
        from: Option<usize>,
    },
    /// Zone `zone` of the split whose stack holds `target_pane_id` and has
    /// `stack_len` members; `holds_dragged` if the dragged pane is one.
    Split {
        tab: TargetTab,
        target_pane_id: PaneId,
        stack_len: usize,
        holds_dragged: bool,
        zone: Zone,
    },
}

/// What a release does.
#[derive(Debug, Clone, PartialEq)]
pub enum DropAction {
    /// Leaves everything as it is: not a place to drop, or the tab is
    /// already there.
    Nothing,
    /// Moves tab `tab_id` to index `to` of its own window.
    Reorder { tab_id: TabId, to: usize },
    /// Moves tab `tab_id` as a whole; see `Mux::move_tab`.
    MoveTab { tab_id: TabId, dest: TabDest },
    /// Moves pane `pane_id` into the stack holding `target_pane_id`.
    PaneToStack {
        pane_id: PaneId,
        target_pane_id: PaneId,
        index: usize,
    },
    /// Moves pane `pane_id` beside the split holding `target_pane_id`.
    PaneBeside {
        pane_id: PaneId,
        target_pane_id: PaneId,
        request: SplitRequest,
    },
    /// Moves pane `pane_id` out into a new tab at `index` of its window.
    PaneToNewTab { pane_id: PaneId, index: usize },
}

impl DropAction {
    pub fn is_nothing(&self) -> bool {
        *self == DropAction::Nothing
    }
}

/// What dropping `dragged` where the pointer is, `over`, does.
pub fn plan(dragged: &Dragged, over: &Over) -> DropAction {
    match (dragged.what, over) {
        (What::StripTab { pane_id, .. }, Over::TopBar { gap }) if dragged.tab_pane_count > 1 => {
            DropAction::PaneToNewTab {
                pane_id,
                index: *gap,
            }
        }
        // A top tab, or a strip tab that is all of its tab and so moves that
        // tab, the same as dragging its top tab would.
        (_, Over::TopBar { gap }) => match move_index(Some(dragged.tab_index), *gap) {
            Some(to) => DropAction::Reorder {
                tab_id: dragged.tab_id,
                to,
            },
            None => DropAction::Nothing,
        },

        (
            What::TopTab,
            Over::Strip {
                tab,
                target_pane_id,
                gap,
                ..
            },
        ) => {
            if !can_join(dragged, tab) || tab.header_rows == 0 {
                return DropAction::Nothing;
            }
            DropAction::MoveTab {
                tab_id: dragged.tab_id,
                dest: TabDest::Stack {
                    pane_id: *target_pane_id,
                    index: *gap,
                },
            }
        }

        (
            What::TopTab,
            Over::Split {
                tab,
                target_pane_id,
                stack_len,
                zone,
                ..
            },
        ) => {
            if !can_join(dragged, tab) {
                return DropAction::Nothing;
            }
            match zone.request() {
                Some(request) => {
                    // The tab brings its stacks along, and they need a strip.
                    if tab.header_rows == 0 && dragged.tab_has_stacks {
                        return DropAction::Nothing;
                    }
                    DropAction::MoveTab {
                        tab_id: dragged.tab_id,
                        dest: TabDest::Split {
                            pane_id: *target_pane_id,
                            request,
                        },
                    }
                }
                None => {
                    if tab.header_rows == 0 {
                        return DropAction::Nothing;
                    }
                    DropAction::MoveTab {
                        tab_id: dragged.tab_id,
                        dest: TabDest::Stack {
                            pane_id: *target_pane_id,
                            index: *stack_len,
                        },
                    }
                }
            }
        }

        (
            What::StripTab { pane_id, .. },
            Over::Strip {
                tab,
                target_pane_id,
                gap,
                from,
            },
        ) => {
            if from.is_none() && (!can_join(dragged, tab) || tab.header_rows == 0) {
                return DropAction::Nothing;
            }
            match move_index(*from, *gap) {
                Some(index) => DropAction::PaneToStack {
                    pane_id,
                    target_pane_id: *target_pane_id,
                    index,
                },
                None => DropAction::Nothing,
            }
        }

        (
            What::StripTab { pane_id, stack_len },
            Over::Split {
                tab,
                target_pane_id,
                stack_len: target_len,
                holds_dragged,
                zone,
            },
        ) => {
            if !*holds_dragged && !can_join(dragged, tab) {
                return DropAction::Nothing;
            }
            match zone.request() {
                Some(request) => {
                    // Beside the split it is alone in: it is there already.
                    if *holds_dragged && stack_len == 1 {
                        return DropAction::Nothing;
                    }
                    DropAction::PaneBeside {
                        pane_id,
                        target_pane_id: *target_pane_id,
                        request,
                    }
                }
                None => {
                    if *holds_dragged || tab.header_rows == 0 {
                        return DropAction::Nothing;
                    }
                    DropAction::PaneToStack {
                        pane_id,
                        target_pane_id: *target_pane_id,
                        index: *target_len,
                    }
                }
            }
        }
    }
}

/// Whether what is dragged may join `tab`: not itself, not across domains,
/// and never in or out of tmux, which keeps its own layout.
fn can_join(dragged: &Dragged, tab: &TargetTab) -> bool {
    let into_itself = matches!(dragged.what, What::TopTab) && tab.tab_id == dragged.tab_id;
    !into_itself && !dragged.tmux && !tab.tmux && tab.domain == dragged.domain
}

/// The index to move something at `from` to for a drop into `gap`, where
/// `gap` counts it and the index counts from after it is taken out; None if
/// that leaves it where it is. `from` is None if it comes from elsewhere.
fn move_index(from: Option<usize>, gap: usize) -> Option<usize> {
    crate::pane_strip::move_index_for_drop(from, gap)
}

#[cfg(test)]
mod test {
    use super::*;

    const D: DomainId = 1;

    fn top(tab_id: TabId, tab_index: usize, tab_pane_count: usize, stacks: bool) -> Dragged {
        Dragged {
            what: What::TopTab,
            tab_id,
            tab_index,
            tab_pane_count,
            tab_has_stacks: stacks,
            domain: D,
            tmux: false,
        }
    }

    fn strip(
        tab_id: TabId,
        tab_index: usize,
        pane_id: PaneId,
        stack_len: usize,
        tab_pane_count: usize,
    ) -> Dragged {
        Dragged {
            what: What::StripTab { pane_id, stack_len },
            tab_id,
            tab_index,
            tab_pane_count,
            tab_has_stacks: stack_len > 1,
            domain: D,
            tmux: false,
        }
    }

    fn target(tab_id: TabId) -> TargetTab {
        TargetTab {
            tab_id,
            header_rows: 1,
            domain: D,
            tmux: false,
        }
    }

    fn split_over(tab_id: TabId, target_pane_id: PaneId, stack_len: usize, zone: Zone) -> Over {
        Over::Split {
            tab: target(tab_id),
            target_pane_id,
            stack_len,
            holds_dragged: false,
            zone,
        }
    }

    fn beside(direction: SplitDirection, target_is_second: bool) -> SplitRequest {
        SplitRequest {
            direction,
            target_is_second,
            ..Default::default()
        }
    }

    #[test]
    fn zones_are_the_nearest_edge_within_the_band() {
        // 100 x 50 at (10, 20).
        let z = |x: f32, y: f32| zone_at(10., 20., 100., 50., x, y);
        assert_eq!(z(15., 45.), Zone::Left);
        assert_eq!(z(105., 45.), Zone::Right);
        assert_eq!(z(60., 22.), Zone::Top);
        assert_eq!(z(60., 68.), Zone::Bottom);
        assert_eq!(z(60., 45.), Zone::Center);
        // Just inside and just outside the 30% band on the left.
        assert_eq!(z(39., 45.), Zone::Left);
        assert_eq!(z(41., 45.), Zone::Center);
        // In a corner, the edge it is relatively closer to wins.
        assert_eq!(z(12., 30.), Zone::Left);
        assert_eq!(z(30., 21.), Zone::Top);
    }

    #[test]
    fn zone_rects_are_halves() {
        let r = |zone| zone_rect(10., 20., 100., 50., zone);
        assert_eq!(r(Zone::Left), (10., 20., 50., 50.));
        assert_eq!(r(Zone::Right), (60., 20., 50., 50.));
        assert_eq!(r(Zone::Top), (10., 20., 100., 25.));
        assert_eq!(r(Zone::Bottom), (10., 45., 100., 25.));
        assert_eq!(r(Zone::Center), (10., 20., 100., 50.));
    }

    #[test]
    fn a_stack_is_targeted_by_a_member_other_than_the_dragged_pane() {
        assert_eq!(stack_target(&[2, 3], Some(2)), Some(3));
        assert_eq!(stack_target(&[2, 3], Some(3)), Some(2));
        assert_eq!(stack_target(&[2, 3], None), Some(2));
        assert_eq!(stack_target(&[2, 3], Some(9)), Some(2));
        // Alone in its stack, it is the only name the stack has.
        assert_eq!(stack_target(&[2], Some(2)), Some(2));
        assert_eq!(stack_target(&[], None), None);
    }

    #[test]
    fn a_top_tab_reorders_along_its_bar() {
        // Tab 7 is at index 1 of four.
        let t = top(7, 1, 1, false);
        assert_eq!(
            plan(&t, &Over::TopBar { gap: 3 }),
            DropAction::Reorder { tab_id: 7, to: 2 }
        );
        assert_eq!(
            plan(&t, &Over::TopBar { gap: 0 }),
            DropAction::Reorder { tab_id: 7, to: 0 }
        );
        // The gaps on either side of it are where it already is.
        assert_eq!(plan(&t, &Over::TopBar { gap: 1 }), DropAction::Nothing);
        assert_eq!(plan(&t, &Over::TopBar { gap: 2 }), DropAction::Nothing);
    }

    #[test]
    fn a_top_tab_dropped_on_an_edge_goes_beside_that_split() {
        let t = top(7, 1, 2, false);
        assert_eq!(
            plan(&t, &split_over(3, 30, 1, Zone::Right)),
            DropAction::MoveTab {
                tab_id: 7,
                dest: TabDest::Split {
                    pane_id: 30,
                    request: beside(SplitDirection::Horizontal, true),
                },
            }
        );
        assert_eq!(
            plan(&t, &split_over(3, 30, 1, Zone::Top)),
            DropAction::MoveTab {
                tab_id: 7,
                dest: TabDest::Split {
                    pane_id: 30,
                    request: beside(SplitDirection::Vertical, false),
                },
            }
        );
    }

    #[test]
    fn a_top_tab_dropped_in_the_middle_or_on_a_strip_joins_that_stack() {
        let t = top(7, 1, 2, false);
        assert_eq!(
            plan(&t, &split_over(3, 30, 2, Zone::Center)),
            DropAction::MoveTab {
                tab_id: 7,
                dest: TabDest::Stack {
                    pane_id: 30,
                    index: 2,
                },
            },
            "the middle appends"
        );
        assert_eq!(
            plan(
                &t,
                &Over::Strip {
                    tab: target(3),
                    target_pane_id: 30,
                    gap: 1,
                    from: None,
                }
            ),
            DropAction::MoveTab {
                tab_id: 7,
                dest: TabDest::Stack {
                    pane_id: 30,
                    index: 1,
                },
            }
        );
    }

    #[test]
    fn a_top_tab_cannot_go_into_itself() {
        let t = top(7, 1, 2, false);
        assert_eq!(
            plan(&t, &split_over(7, 70, 1, Zone::Right)),
            DropAction::Nothing
        );
        assert_eq!(
            plan(&t, &split_over(7, 70, 1, Zone::Center)),
            DropAction::Nothing
        );
    }

    #[test]
    fn stacks_need_a_tab_with_header_rows() {
        let headerless = |zone| Over::Split {
            tab: TargetTab {
                header_rows: 0,
                ..target(3)
            },
            target_pane_id: 30,
            stack_len: 1,
            holds_dragged: false,
            zone,
        };
        // No stacks to join...
        assert_eq!(
            plan(&top(7, 1, 1, false), &headerless(Zone::Center)),
            DropAction::Nothing
        );
        assert_eq!(
            plan(&strip(5, 0, 50, 2, 2), &headerless(Zone::Center)),
            DropAction::Nothing
        );
        // ...and none to hold the stacks of a tab moved in beside one.
        assert_eq!(
            plan(&top(7, 1, 3, true), &headerless(Zone::Right)),
            DropAction::Nothing
        );
        // A tab without stacks can go beside, and a single pane always can.
        assert!(!plan(&top(7, 1, 2, false), &headerless(Zone::Right)).is_nothing());
        assert!(!plan(&strip(5, 0, 50, 2, 2), &headerless(Zone::Right)).is_nothing());
    }

    #[test]
    fn nothing_moves_between_domains_or_into_tmux() {
        let other_domain = Over::Split {
            tab: TargetTab {
                domain: 2,
                ..target(3)
            },
            target_pane_id: 30,
            stack_len: 1,
            holds_dragged: false,
            zone: Zone::Right,
        };
        assert_eq!(
            plan(&top(7, 1, 1, false), &other_domain),
            DropAction::Nothing
        );
        assert_eq!(
            plan(&strip(5, 0, 50, 2, 2), &other_domain),
            DropAction::Nothing
        );

        let tmux_target = Over::Split {
            tab: TargetTab {
                tmux: true,
                ..target(3)
            },
            target_pane_id: 30,
            stack_len: 1,
            holds_dragged: false,
            zone: Zone::Right,
        };
        assert_eq!(
            plan(&top(7, 1, 1, false), &tmux_target),
            DropAction::Nothing
        );

        // A tmux tab may still be reordered along its bar...
        let tmux_tab = Dragged {
            tmux: true,
            ..top(7, 1, 1, false)
        };
        assert_eq!(
            plan(&tmux_tab, &Over::TopBar { gap: 3 }),
            DropAction::Reorder { tab_id: 7, to: 2 }
        );
        // ...but not merged anywhere.
        assert_eq!(
            plan(&tmux_tab, &split_over(3, 30, 1, Zone::Right)),
            DropAction::Nothing
        );
    }

    #[test]
    fn a_strip_tab_reorders_its_own_stack() {
        // Pane 50 is at index 1 of a stack of three in tab 5.
        let s = strip(5, 0, 50, 3, 3);
        let on_own_strip = |gap| Over::Strip {
            tab: target(5),
            target_pane_id: 49,
            gap,
            from: Some(1),
        };
        assert_eq!(
            plan(&s, &on_own_strip(3)),
            DropAction::PaneToStack {
                pane_id: 50,
                target_pane_id: 49,
                index: 2,
            }
        );
        assert_eq!(plan(&s, &on_own_strip(1)), DropAction::Nothing);
        assert_eq!(plan(&s, &on_own_strip(2)), DropAction::Nothing);
    }

    #[test]
    fn a_strip_tab_joins_another_stack_even_in_another_tab() {
        let s = strip(5, 0, 50, 2, 2);
        assert_eq!(
            plan(
                &s,
                &Over::Strip {
                    tab: target(3),
                    target_pane_id: 30,
                    gap: 0,
                    from: None,
                }
            ),
            DropAction::PaneToStack {
                pane_id: 50,
                target_pane_id: 30,
                index: 0,
            }
        );
        assert_eq!(
            plan(&s, &split_over(3, 30, 2, Zone::Center)),
            DropAction::PaneToStack {
                pane_id: 50,
                target_pane_id: 30,
                index: 2,
            }
        );
    }

    #[test]
    fn a_strip_tab_dropped_on_an_edge_goes_beside_that_split() {
        let s = strip(5, 0, 50, 2, 2);
        assert_eq!(
            plan(&s, &split_over(3, 30, 1, Zone::Bottom)),
            DropAction::PaneBeside {
                pane_id: 50,
                target_pane_id: 30,
                request: beside(SplitDirection::Vertical, true),
            }
        );
    }

    #[test]
    fn a_strip_tab_beside_its_own_split() {
        let own = |stack_len, zone| Over::Split {
            tab: target(5),
            target_pane_id: 49,
            stack_len,
            holds_dragged: true,
            zone,
        };
        // Its own split's middle: it is already in that stack.
        assert_eq!(
            plan(&strip(5, 0, 50, 2, 2), &own(2, Zone::Center)),
            DropAction::Nothing
        );
        // Alone in its split: beside itself is where it is.
        assert_eq!(
            plan(&strip(5, 0, 50, 1, 2), &own(1, Zone::Left)),
            DropAction::Nothing
        );
        // With others in the stack, it splits off to that side.
        assert_eq!(
            plan(&strip(5, 0, 50, 2, 2), &own(2, Zone::Left)),
            DropAction::PaneBeside {
                pane_id: 50,
                target_pane_id: 49,
                request: beside(SplitDirection::Horizontal, false),
            }
        );
    }

    #[test]
    fn a_strip_tab_dropped_on_the_bar_becomes_a_tab() {
        // Tab 5 is at index 0 and holds two panes.
        let s = strip(5, 0, 50, 2, 2);
        assert_eq!(
            plan(&s, &Over::TopBar { gap: 2 }),
            DropAction::PaneToNewTab {
                pane_id: 50,
                index: 2,
            }
        );
        // The only pane of its tab: that tab moves along the bar instead.
        let alone = strip(5, 0, 50, 1, 1);
        assert_eq!(
            plan(&alone, &Over::TopBar { gap: 2 }),
            DropAction::Reorder { tab_id: 5, to: 1 }
        );
        assert_eq!(plan(&alone, &Over::TopBar { gap: 1 }), DropAction::Nothing);
    }
}
