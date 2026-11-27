//! Moves between tabs and windows, through the whole `Mux`: these need the
//! global mux, so they run one at a time.
use crate::domain::{DomainId, SplitSource};
use crate::pane::PaneId;
use crate::tab::{SplitDirection, SplitRequest, Tab, TabDest, TabId};
use crate::test_pane::*;
use crate::{Mux, WindowId};
use config::keyassignment::SpawnTabDomain;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use wezterm_term::TerminalSize;

const D1: DomainId = 9001;
const D2: DomainId = 9002;

static LOCK: Mutex<()> = Mutex::new(());

struct Fixture {
    mux: Arc<Mux>,
    _guard: MutexGuard<'static, ()>,
}

fn fixture() -> Fixture {
    let guard = LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    static SCHEDULER: OnceLock<()> = OnceLock::new();
    SCHEDULER.get_or_init(|| {
        // Dropping a window builder schedules a prune on the main thread;
        // nothing here runs the queue, so give it somewhere to go.
        if !promise::spawn::is_scheduler_configured() {
            std::mem::forget(promise::spawn::SimpleExecutor::new());
        }
    });
    let mux = Arc::new(Mux::new(None));
    mux.add_domain(&TestDomain::new(D1));
    mux.add_domain(&TestDomain::new(D2));
    Mux::set_mux(&mux);
    Fixture { mux, _guard: guard }
}

fn sz() -> TerminalSize {
    size(24, 80)
}

fn right() -> SplitRequest {
    SplitRequest {
        direction: SplitDirection::Horizontal,
        target_is_second: true,
        ..Default::default()
    }
}

/// A tab in domain `domain` with one leaf per id, each split off to the
/// right of the one before; the last one is active.
fn tab_in(f: &Fixture, domain: DomainId, header_rows: usize, pane_ids: &[PaneId]) -> Arc<Tab> {
    tab_sized(f, domain, header_rows, sz(), pane_ids)
}

fn tab_sized(
    f: &Fixture,
    domain: DomainId,
    header_rows: usize,
    tab_size: TerminalSize,
    pane_ids: &[PaneId],
) -> Arc<Tab> {
    let tab = Arc::new(Tab::with_header_rows(&tab_size, header_rows));
    tab.assign_pane(&FakePane::in_domain(pane_ids[0], tab_size, domain));
    for (leaf, id) in pane_ids.iter().enumerate().skip(1) {
        let split = tab.compute_split_size(leaf - 1, right()).unwrap();
        tab.split_and_insert(
            leaf - 1,
            right(),
            FakePane::in_domain(*id, split.second, domain),
        )
        .unwrap();
    }
    f.mux.add_tab_no_panes(&tab);
    for pane in tab.iter_all_panes() {
        f.mux.add_pane(&pane).unwrap();
    }
    tab
}

fn window_with(f: &Fixture, tabs: &[&Arc<Tab>]) -> WindowId {
    let builder = f.mux.new_empty_window(None, None);
    let window_id = *builder;
    for tab in tabs {
        f.mux.add_tab_to_window(tab, window_id).unwrap();
    }
    window_id
}

fn tabs_of(f: &Fixture, window_id: WindowId) -> Vec<TabId> {
    f.mux
        .get_window(window_id)
        .unwrap()
        .iter()
        .map(|tab| tab.tab_id())
        .collect()
}

fn active_tab_of(f: &Fixture, window_id: WindowId) -> TabId {
    f.mux
        .get_window(window_id)
        .unwrap()
        .get_active()
        .unwrap()
        .tab_id()
}

fn leaves_of(tab: &Tab) -> Vec<Vec<PaneId>> {
    tab.iter_stacks().iter().map(|s| ids(&s.panes)).collect()
}

fn block_on<T>(f: impl std::future::Future<Output = T>) -> T {
    promise::spawn::block_on(f)
}

#[test]
fn move_tab_into_another_window_at_an_index() {
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1]);
    let b = tab_in(&f, D1, 1, &[2]);
    let c = tab_in(&f, D1, 1, &[3]);
    let d = tab_in(&f, D1, 1, &[4]);
    let w1 = window_with(&f, &[&a, &b]);
    let w2 = window_with(&f, &[&c, &d]);

    let landed = block_on(f.mux.move_tab(
        a.tab_id(),
        TabDest::Window {
            window_id: Some(w2),
            index: 1,
            workspace: None,
        },
    ))
    .unwrap();

    assert_eq!(landed, w2);
    assert_eq!(tabs_of(&f, w2), vec![c.tab_id(), a.tab_id(), d.tab_id()]);
    assert_eq!(active_tab_of(&f, w2), a.tab_id());
    assert_eq!(tabs_of(&f, w1), vec![b.tab_id()]);
    assert_eq!(leaves_of(&a), vec![vec![1]], "the tab itself is unchanged");
}

#[test]
fn moving_the_last_tab_out_closes_its_window() {
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1]);
    let c = tab_in(&f, D1, 1, &[3]);
    let w1 = window_with(&f, &[&a]);
    let w2 = window_with(&f, &[&c]);

    block_on(f.mux.move_tab(
        a.tab_id(),
        TabDest::Window {
            window_id: Some(w2),
            index: 5,
            workspace: None,
        },
    ))
    .unwrap();

    assert_eq!(
        tabs_of(&f, w2),
        vec![c.tab_id(), a.tab_id()],
        "an index past the end appends"
    );
    assert!(f.mux.get_window(w1).is_none());
}

#[test]
fn move_tab_into_a_new_window_in_a_workspace() {
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1]);
    let b = tab_in(&f, D1, 1, &[2]);
    let w1 = window_with(&f, &[&a, &b]);

    let landed = block_on(f.mux.move_tab(
        b.tab_id(),
        TabDest::Window {
            window_id: None,
            index: 0,
            workspace: Some("session-x".to_string()),
        },
    ))
    .unwrap();

    assert_ne!(landed, w1);
    assert_eq!(tabs_of(&f, landed), vec![b.tab_id()]);
    assert_eq!(
        f.mux.get_window(landed).unwrap().get_workspace(),
        "session-x"
    );
    assert_eq!(tabs_of(&f, w1), vec![a.tab_id()]);
}

#[test]
fn move_tab_beside_a_pane_grafts_the_whole_tree() {
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1]);
    let b = tab_in(&f, D1, 1, &[2, 3]);
    let w1 = window_with(&f, &[&a, &b]);

    let landed = block_on(f.mux.move_tab(
        b.tab_id(),
        TabDest::Split {
            pane_id: 1,
            request: right(),
        },
    ))
    .unwrap();

    assert_eq!(landed, w1);
    assert_eq!(leaves_of(&a), vec![vec![1], vec![2], vec![3]]);
    assert_eq!(a.get_active_pane().unwrap().pane_id(), 3);
    assert!(
        f.mux.get_tab(b.tab_id()).is_none(),
        "the emptied tab is gone"
    );
    assert_eq!(tabs_of(&f, w1), vec![a.tab_id()]);
    assert!(
        f.mux.get_pane(2).is_some() && f.mux.get_pane(3).is_some(),
        "the moved panes live on"
    );
    assert_eq!(active_tab_of(&f, w1), a.tab_id());
}

#[test]
fn move_tab_into_a_stack_flattens_it() {
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1]);
    let b = tab_in(&f, D1, 1, &[2, 3]);
    let w1 = window_with(&f, &[&a, &b]);

    block_on(f.mux.move_tab(
        b.tab_id(),
        TabDest::Stack {
            pane_id: 1,
            index: 1,
        },
    ))
    .unwrap();

    let stacks = a.iter_stacks();
    assert_eq!(
        (ids(&stacks[0].panes), stacks[0].visible),
        (vec![1, 2, 3], 2)
    );
    assert_eq!(a.get_active_pane().unwrap().pane_id(), 3);
    assert!(f.mux.get_tab(b.tab_id()).is_none());
    assert_eq!(tabs_of(&f, w1), vec![a.tab_id()]);
}

#[test]
fn a_refused_tab_move_changes_nothing() {
    let f = fixture();
    let tiny = tab_sized(&f, D1, 1, size(4, 80), &[1]);
    let b = tab_in(&f, D1, 1, &[2, 3]);
    let w1 = window_with(&f, &[&tiny, &b]);
    let before = leaves_of(&b);

    let err = block_on(f.mux.move_tab(
        b.tab_id(),
        TabDest::Split {
            pane_id: 1,
            request: SplitRequest {
                direction: SplitDirection::Vertical,
                target_is_second: true,
                ..Default::default()
            },
        },
    ))
    .unwrap_err();
    assert!(err.to_string().contains("space"), "{:#}", err);
    assert_eq!(leaves_of(&b), before);
    assert_eq!(b.get_active_pane().unwrap().pane_id(), 3);
    assert_eq!(leaves_of(&tiny), vec![vec![1]]);
    assert_eq!(tabs_of(&f, w1), vec![tiny.tab_id(), b.tab_id()]);
}

#[test]
fn move_tab_rejects_a_target_inside_itself() {
    let f = fixture();
    let b = tab_in(&f, D1, 1, &[2, 3]);
    let _w1 = window_with(&f, &[&b]);
    assert!(block_on(f.mux.move_tab(
        b.tab_id(),
        TabDest::Split {
            pane_id: 2,
            request: right(),
        },
    ))
    .is_err());
    assert_eq!(leaves_of(&b), vec![vec![2], vec![3]]);
}

#[test]
fn move_tab_rejects_a_target_in_another_domain() {
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1]);
    let b = tab_in(&f, D2, 1, &[2]);
    let _w1 = window_with(&f, &[&a, &b]);
    let err = block_on(f.mux.move_tab(
        b.tab_id(),
        TabDest::Stack {
            pane_id: 1,
            index: 0,
        },
    ))
    .unwrap_err();
    assert!(err.to_string().contains("domain"), "{:#}", err);
    assert!(f.mux.get_tab(b.tab_id()).is_some());
    assert_eq!(leaves_of(&a), vec![vec![1]]);
}

#[test]
fn move_pane_to_a_stack_in_another_tab() {
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1]);
    let b = tab_in(&f, D1, 1, &[2, 3]);
    let _w1 = window_with(&f, &[&a, &b]);

    block_on(f.mux.move_pane_to_stack(3, 1, 1)).unwrap();

    assert_eq!(leaves_of(&a), vec![vec![1, 3]]);
    assert_eq!(a.get_active_pane().unwrap().pane_id(), 3);
    assert_eq!(leaves_of(&b), vec![vec![2]]);
}

#[test]
fn moving_the_last_pane_of_a_tab_to_a_stack_removes_the_tab() {
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1]);
    let b = tab_in(&f, D1, 1, &[2]);
    let w1 = window_with(&f, &[&a, &b]);

    block_on(f.mux.move_pane_to_stack(2, 1, 0)).unwrap();

    assert_eq!(leaves_of(&a), vec![vec![2, 1]]);
    assert!(f.mux.get_tab(b.tab_id()).is_none());
    assert_eq!(tabs_of(&f, w1), vec![a.tab_id()]);
}

#[test]
fn a_refused_cross_tab_stack_move_changes_nothing() {
    let f = fixture();
    let a = tab_in(&f, D1, 0, &[1]); // no header rows: no stacks
    let b = tab_in(&f, D1, 1, &[2, 3]);
    let _w1 = window_with(&f, &[&a, &b]);
    assert!(block_on(f.mux.move_pane_to_stack(3, 1, 0)).is_err());
    assert_eq!(leaves_of(&a), vec![vec![1]]);
    assert_eq!(leaves_of(&b), vec![vec![2], vec![3]]);

    let c = tab_in(&f, D2, 1, &[4]);
    let _w2 = window_with(&f, &[&c]);
    let err = block_on(f.mux.move_pane_to_stack(3, 4, 0)).unwrap_err();
    assert!(err.to_string().contains("domain"), "{:#}", err);
    assert_eq!(leaves_of(&b), vec![vec![2], vec![3]]);
}

#[test]
fn the_tab_holding_a_pane_is_found_from_a_stale_hint() {
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1]);
    let b = tab_in(&f, D1, 1, &[2, 3]);
    let _w1 = window_with(&f, &[&a, &b]);
    assert_eq!(
        f.mux.tab_holding_pane(3, b.tab_id()).unwrap().tab_id(),
        b.tab_id()
    );

    block_on(f.mux.move_pane_to_stack(3, 1, 0)).unwrap();

    assert_eq!(
        f.mux.tab_holding_pane(3, b.tab_id()).unwrap().tab_id(),
        a.tab_id(),
        "the hint names the tab the pane has left"
    );
    assert_eq!(
        f.mux.tab_holding_pane(3, 98765).unwrap().tab_id(),
        a.tab_id()
    );
    assert!(f.mux.tab_holding_pane(12345, a.tab_id()).is_none());
}

#[test]
fn move_pane_to_a_new_tab_at_an_index() {
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1]);
    let b = tab_in(&f, D1, 1, &[2, 3]);
    let w1 = window_with(&f, &[&a, &b]);

    let (tab, window_id) =
        block_on(f.mux.move_pane_to_new_tab(3, Some(w1), None, Some(1))).unwrap();

    assert_eq!(window_id, w1);
    assert_eq!(tabs_of(&f, w1), vec![a.tab_id(), tab.tab_id(), b.tab_id()]);
    assert_eq!(leaves_of(&tab), vec![vec![3]]);
    assert_eq!(leaves_of(&b), vec![vec![2]]);
}

#[test]
fn split_pane_moves_a_pane_in_from_another_tab() {
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1]);
    let b = tab_in(&f, D1, 1, &[2, 3]);
    let _w1 = window_with(&f, &[&a, &b]);

    block_on(f.mux.split_pane(
        1,
        right(),
        SplitSource::MovePane(3),
        SpawnTabDomain::CurrentPaneDomain,
    ))
    .unwrap();

    assert_eq!(leaves_of(&a), vec![vec![1], vec![3]]);
    assert_eq!(leaves_of(&b), vec![vec![2]]);
}

#[test]
fn a_refused_split_move_keeps_the_pane_where_it_was() {
    let f = fixture();
    let tiny = tab_sized(&f, D1, 1, size(4, 80), &[1]);
    let b = tab_in(&f, D1, 1, &[2, 3]);
    let _w1 = window_with(&f, &[&tiny, &b]);
    let below = SplitRequest {
        direction: SplitDirection::Vertical,
        target_is_second: true,
        ..Default::default()
    };

    assert!(block_on(f.mux.split_pane(
        1,
        below,
        SplitSource::MovePane(3),
        SpawnTabDomain::CurrentPaneDomain,
    ))
    .is_err());
    assert_eq!(leaves_of(&b), vec![vec![2], vec![3]], "pane 3 stays");
    assert_eq!(leaves_of(&tiny), vec![vec![1]]);

    // Within one tab too: the pane must not be taken out first.
    let tiny2 = tab_sized(&f, D1, 1, size(4, 80), &[4, 5]);
    let _w2 = window_with(&f, &[&tiny2]);
    assert!(block_on(f.mux.split_pane(
        4,
        below,
        SplitSource::MovePane(5),
        SpawnTabDomain::CurrentPaneDomain,
    ))
    .is_err());
    assert_eq!(leaves_of(&tiny2), vec![vec![4], vec![5]]);
}

#[test]
fn split_pane_refuses_to_move_a_pane_from_another_domain() {
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1]);
    let b = tab_in(&f, D2, 1, &[2, 3]);
    let _w1 = window_with(&f, &[&a, &b]);
    let err = match block_on(f.mux.split_pane(
        1,
        right(),
        SplitSource::MovePane(3),
        SpawnTabDomain::CurrentPaneDomain,
    )) {
        Ok(_) => panic!("moved a pane across domains"),
        Err(err) => err,
    };
    assert!(err.to_string().contains("domain"), "{:#}", err);
    assert_eq!(leaves_of(&b), vec![vec![2], vec![3]]);
}

/// Window `w`'s tabs, each as the ids of its panes.
fn panes_by_tab(f: &Fixture, w: WindowId) -> Vec<Vec<PaneId>> {
    f.mux
        .get_window(w)
        .unwrap()
        .iter()
        .map(|tab| ids(&tab.iter_all_panes()))
        .collect()
}

/// Tab `a` of leaves [1], [2, 4] (4 shown and active), [3], between tabs
/// [10] and [20] of window w, all 160 columns wide; returns (w, x, a, y).
fn break_up_fixture(f: &Fixture) -> (WindowId, Arc<Tab>, Arc<Tab>, Arc<Tab>) {
    // Wide enough that the middle leaf (39 columns) can be spread in two.
    let x = tab_sized(f, D1, 1, size(24, 160), &[10]);
    let a = tab_sized(f, D1, 1, size(24, 160), &[1, 2, 3]);
    let y = tab_sized(f, D1, 1, size(24, 160), &[20]);
    let p4 = FakePane::in_domain(4, size(23, 39), D1);
    f.mux.add_pane(&p4).unwrap();
    a.add_pane_to_stack(2, None, Arc::clone(&p4)).unwrap();
    // Showing it in its stack does not move the focus there; do that too.
    a.set_active_pane(&p4);
    let w = window_with(f, &[&x, &a, &y]);
    (w, x, a, y)
}

#[test]
fn move_panes_to_new_tabs_puts_each_pane_where_the_tab_was() {
    let f = fixture();
    let (w, x, a, y) = break_up_fixture(&f);
    f.mux.get_window_mut(w).unwrap().save_and_then_set_active(1);
    let panes = a.iter_all_panes();
    assert_eq!(ids(&panes), vec![1, 2, 4, 3]);
    let before: Vec<usize> = panes.iter().map(resize_count).collect();

    block_on(f.mux.move_panes_to_new_tabs(a.tab_id())).unwrap();

    assert_eq!(
        panes_by_tab(&f, w),
        vec![vec![10], vec![1], vec![2], vec![4], vec![3], vec![20]]
    );
    let tabs = tabs_of(&f, w);
    assert_eq!(
        (tabs[0], tabs[3], tabs[5]),
        (x.tab_id(), a.tab_id(), y.tab_id())
    );
    // The tab keeps its active pane and stays the active tab.
    assert_eq!(active_tab_of(&f, w), a.tab_id());
    // Each pane is resized exactly once, to a whole tab less its strip.
    for (pane, before) in panes.iter().zip(before) {
        assert_eq!(resize_count(pane), before + 1, "pane {}", pane.pane_id());
        assert_eq!(current_size(pane), size(23, 160), "pane {}", pane.pane_id());
    }
    for tab in f.mux.get_window(w).unwrap().iter() {
        assert_eq!(tab.header_rows(), 1);
    }
}

#[test]
fn move_panes_to_new_tabs_keeps_another_active_tab_active() {
    let f = fixture();
    let (w, _x, a, y) = break_up_fixture(&f);
    f.mux.get_window_mut(w).unwrap().save_and_then_set_active(2);
    assert_eq!(active_tab_of(&f, w), y.tab_id());

    block_on(f.mux.move_panes_to_new_tabs(a.tab_id())).unwrap();

    assert_eq!(tabs_of(&f, w).len(), 6);
    assert_eq!(active_tab_of(&f, w), y.tab_id());
}

#[test]
fn move_panes_to_new_tabs_of_a_single_pane_tab_does_nothing() {
    let f = fixture();
    let x = tab_in(&f, D1, 1, &[10]);
    let a = tab_in(&f, D1, 1, &[1]);
    let w = window_with(&f, &[&x, &a]);
    block_on(f.mux.move_panes_to_new_tabs(a.tab_id())).unwrap();
    assert_eq!(tabs_of(&f, w), vec![x.tab_id(), a.tab_id()]);
}

#[test]
fn spread_stack_through_the_mux() {
    let f = fixture();
    let (_w, _x, a, _y) = break_up_fixture(&f);
    assert_eq!(leaves_of(&a), vec![vec![1], vec![2, 4], vec![3]]);
    assert!(block_on(f.mux.spread_stack(4)).unwrap());
    assert_eq!(leaves_of(&a), vec![vec![1], vec![2], vec![4], vec![3]]);
    assert_eq!(a.get_active_pane().unwrap().pane_id(), 4);
}

#[test]
fn header_rows_follow_applies_to_the_tabs_of_domains_that_lay_them_out() {
    let f = fixture();
    const REMOTE: DomainId = 9003;
    f.mux.add_domain(&TestDomain::remote(REMOTE));
    let a = tab_in(&f, D1, 0, &[1, 2]);
    let b = tab_in(&f, D2, 0, &[3]);
    let c = tab_in(&f, REMOTE, 0, &[4]);
    let _w = window_with(&f, &[&a, &b, &c]);

    assert_eq!(f.mux.set_header_rows_of_tabs(1), 2);
    assert_eq!(
        (a.header_rows(), b.header_rows(), c.header_rows()),
        (1, 1, 0)
    );
    // Already there: nothing to do.
    assert_eq!(f.mux.set_header_rows_of_tabs(1), 0);
    assert_eq!(f.mux.set_header_rows_of_tabs(0), 2);
    assert_eq!((a.header_rows(), b.header_rows()), (0, 0));
}

#[test]
fn move_pane_to_new_tab_resizes_the_pane_once() {
    for header_rows in [0, 1] {
        let f = fixture();
        let a = tab_in(&f, D1, header_rows, &[1, 2]);
        let w = window_with(&f, &[&a]);
        let p2 = a
            .iter_all_panes()
            .into_iter()
            .find(|p| p.pane_id() == 2)
            .unwrap();
        let before = resize_count(&p2);
        block_on(f.mux.move_pane_to_new_tab(2, Some(w), None, None)).unwrap();
        assert_eq!(resize_count(&p2), before + 1, "header_rows {}", header_rows);
        assert_eq!(
            current_size(&p2),
            size(24 - header_rows, 80),
            "header_rows {}",
            header_rows
        );
        drop(f);
    }
}

/// The tabs that a `TabResized` was sent for while `f` runs.
fn tabs_resized_during(fx: &Fixture, f: impl FnOnce()) -> Vec<TabId> {
    let seen = Arc::new(Mutex::new(vec![]));
    let live = Arc::new(std::sync::atomic::AtomicBool::new(true));
    {
        let seen = Arc::clone(&seen);
        let live = Arc::clone(&live);
        fx.mux.subscribe(move |n| {
            if !live.load(std::sync::atomic::Ordering::Relaxed) {
                return false;
            }
            if let crate::MuxNotification::TabResized(tab_id) = n {
                seen.lock().unwrap().push(tab_id);
            }
            true
        });
    }
    f();
    live.store(false, std::sync::atomic::Ordering::Relaxed);
    let seen = seen.lock().unwrap().clone();
    seen
}

#[test]
fn moving_a_pane_beside_another_tells_clients_the_layout_changed() {
    // A client that did not ask for the move learns of it only from a
    // notification: without one it keeps showing the old layout.
    let f = fixture();
    let a = tab_in(&f, D1, 1, &[1, 2]);
    let b = tab_in(&f, D1, 1, &[3]);
    let _w = window_with(&f, &[&a, &b]);

    let across = tabs_resized_during(&f, || {
        block_on(f.mux.split_pane(
            3,
            right(),
            SplitSource::MovePane(2),
            SpawnTabDomain::CurrentPaneDomain,
        ))
        .unwrap();
    });
    assert!(across.contains(&b.tab_id()), "{:?}", across);

    let within = tabs_resized_during(&f, || {
        block_on(f.mux.split_pane(
            3,
            SplitRequest {
                direction: SplitDirection::Vertical,
                target_is_second: true,
                ..Default::default()
            },
            SplitSource::MovePane(2),
            SpawnTabDomain::CurrentPaneDomain,
        ))
        .unwrap();
    });
    assert!(within.contains(&b.tab_id()), "{:?}", within);
}
