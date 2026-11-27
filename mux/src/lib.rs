use crate::client::{ClientId, ClientInfo};
use crate::pane::{CachePolicy, Pane, PaneId};
use crate::pane_stack::pane_cell_size;
use crate::ssh_agent::AgentProxy;
use crate::tab::{member_size, SplitRequest, Tab, TabDest, TabId};
use crate::window::{Window, WindowId};
use anyhow::{anyhow, Context, Error};
use config::keyassignment::SpawnTabDomain;
use config::{configuration, ExitBehavior, GuiPosition};
use domain::{Domain, DomainId, DomainState, SplitSource};
use filedescriptor::{poll, pollfd, socketpair, AsRawSocketDescriptor, FileDescriptor, POLLIN};
#[cfg(unix)]
use libc::{c_int, SOL_SOCKET, SO_RCVBUF, SO_SNDBUF};
use log::error;
use metrics::histogram;
use parking_lot::{
    MappedRwLockReadGuard, MappedRwLockWriteGuard, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard,
};
use percent_encoding::percent_decode_str;
use portable_pty::{CommandBuilder, ExitStatus, PtySize};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::convert::TryInto;
use std::io::{Read, Write};
#[cfg(windows)]
use std::os::raw::c_int;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::thread;
use std::time::{Duration, Instant};
use termwiz::escape::csi::{DecPrivateMode, DecPrivateModeCode, Device, Mode};
use termwiz::escape::{Action, CSI};
use thiserror::*;
use wezterm_term::{Clipboard, ClipboardSelection, DownloadHandler, TerminalSize};
#[cfg(windows)]
use windows_sys::Win32::Networking::WinSock::{SOL_SOCKET, SO_RCVBUF, SO_SNDBUF};

pub mod activity;
pub mod client;
pub mod connui;
pub mod domain;
pub mod localpane;
#[cfg(test)]
mod move_test;
pub mod pane;
pub mod pane_stack;
pub mod renderable;
pub mod ssh;
pub mod ssh_agent;
pub mod tab;
pub mod termwiztermtab;
#[cfg(test)]
mod test_pane;
pub mod tmux;
pub mod tmux_commands;
mod tmux_pty;
pub mod window;

use crate::activity::Activity;

pub const DEFAULT_WORKSPACE: &str = "default";

/// What the Feishu service process is doing.
///
/// Defined here rather than in codec because MuxNotification carries it, and
/// mux cannot depend on codec -- the dependency runs the other way.
#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
pub enum FeishuState {
    /// No process running.
    Stopped,
    /// Started, but it has not connected to the bridge yet.
    Starting,
    /// Connected to the bridge. This says nothing about whether the service
    /// reached Feishu itself -- that happens beyond our sight, and its own log
    /// is where to look for it.
    Connected,
    /// The process exited on its own.
    Failed,
}

#[derive(Clone, Debug)]
pub enum MuxNotification {
    PaneOutput(PaneId),
    PaneAdded(PaneId),
    PaneRemoved(PaneId),
    WindowCreated(WindowId),
    WindowRemoved(WindowId),
    WindowInvalidated(WindowId),
    WindowWorkspaceChanged(WindowId),
    /// The tabs of a window were put in a different order. The window is
    /// invalidated too; this says why, so that a client domain knows to tell
    /// its server, which would otherwise hand the old order back on the next
    /// attach.
    WindowTabsReordered(WindowId),
    ActiveWorkspaceChanged(Arc<ClientId>),
    Alert {
        pane_id: PaneId,
        alert: wezterm_term::Alert,
    },
    Empty,
    AssignClipboard {
        pane_id: PaneId,
        selection: ClipboardSelection,
        clipboard: Option<String>,
    },
    SaveToDownloads {
        name: Option<String>,
        data: Arc<Vec<u8>>,
    },
    TabAddedToWindow {
        tab_id: TabId,
        window_id: WindowId,
    },
    PaneFocused(PaneId),
    /// A pane's Feishu subscription was turned on or off. Carried across the
    /// wire as Pdu::PaneFeishuChanged so that every GUI sees it, not just the
    /// one whose user flipped the switch.
    PaneFeishuChanged {
        pane_id: PaneId,
        enabled: bool,
    },
    /// The Feishu service process changed state. Reaches every GUI as
    /// Pdu::FeishuServiceStatus so their panels agree on what is running.
    FeishuServiceStatusChanged {
        state: FeishuState,
        detail: Option<String>,
    },
    TabResized(TabId),
    TabTitleChanged {
        tab_id: TabId,
        title: String,
    },
    WindowTitleChanged {
        window_id: WindowId,
        title: String,
    },
    WorkspaceRenamed {
        old_workspace: String,
        new_workspace: String,
    },
}

static LAST_SUBSCRIBER_ID: AtomicUsize = AtomicUsize::new(0);

pub struct Mux {
    tabs: RwLock<HashMap<TabId, Arc<Tab>>>,
    panes: RwLock<HashMap<PaneId, Arc<dyn Pane>>>,
    windows: RwLock<HashMap<WindowId, Window>>,
    default_domain: RwLock<Option<Arc<dyn Domain>>>,
    domains: RwLock<HashMap<DomainId, Arc<dyn Domain>>>,
    domains_by_name: RwLock<HashMap<String, Arc<dyn Domain>>>,
    subscribers: RwLock<HashMap<usize, Box<dyn Fn(MuxNotification) -> bool + Send + Sync>>>,
    banner: RwLock<Option<String>>,
    clients: RwLock<HashMap<ClientId, ClientInfo>>,
    identity: RwLock<Option<Arc<ClientId>>>,
    num_panes_by_workspace: RwLock<HashMap<String, usize>>,
    /// Panes the user asked to mirror to Feishu. Deliberately not persisted: a
    /// pane that goes away takes its subscription with it, and the next pane to
    /// be handed that id is a different pane entirely.
    feishu_panes: RwLock<HashSet<PaneId>>,
    /// Last known state of the Feishu service. On the server this is set by the
    /// process manager; on a GUI client it is whatever the server last told us.
    /// Kept here rather than per-window so several windows cannot disagree.
    feishu_service: RwLock<(FeishuState, Option<String>)>,
    main_thread_id: std::thread::ThreadId,
    agent: Option<AgentProxy>,
}

const BUFSIZE: usize = 1024 * 1024;

/// This function applies parsed actions to the pane and notifies any
/// mux subscribers about the output event
fn send_actions_to_mux(pane: &Weak<dyn Pane>, dead: &Arc<AtomicBool>, actions: Vec<Action>) {
    let start = Instant::now();
    match pane.upgrade() {
        Some(pane) => {
            pane.perform_actions(actions);
            histogram!("send_actions_to_mux.perform_actions.latency").record(start.elapsed());
            Mux::notify_from_any_thread(MuxNotification::PaneOutput(pane.pane_id()));
        }
        None => {
            // Something else removed the pane from
            // the mux, so signal that we should stop
            // trying to process it in read_from_pane_pty.
            dead.store(true, Ordering::Relaxed);
        }
    }
    histogram!("send_actions_to_mux.rate").record(1.);
}

/// Waits up to `delay` for `pfd` to become readable.
///
/// On Windows a poll timeout is rounded up to the system timer tick, about
/// 15.6ms, so the 3ms that output coalescing asks for became 15ms. Every
/// chunk of output that no more output followed sat that long before it was
/// shown -- an echoed keystroke among them; measured on 2026-11-27, read to
/// handover took 14-15ms. There, poll without waiting and sleep in short
/// steps instead: std's sleep uses a high-resolution timer.
#[cfg(windows)]
fn wait_readable(pfd: &mut [pollfd], delay: Duration) -> bool {
    const STEP: Duration = Duration::from_micros(500);
    let deadline = Instant::now() + delay;
    loop {
        if let Ok(1) = poll(pfd, Some(Duration::ZERO)) {
            return true;
        }
        let now = Instant::now();
        if now >= deadline {
            return false;
        }
        std::thread::sleep((deadline - now).min(STEP));
    }
}

#[cfg(not(windows))]
fn wait_readable(pfd: &mut [pollfd], delay: Duration) -> bool {
    matches!(poll(pfd, Some(delay)), Ok(1))
}

/// This is the parsing loop for the given pane.
/// It reads all data sent to `rx` (from pane PTY) and handles all terminal events for this pane.
fn parse_buffered_data(pane: Weak<dyn Pane>, dead: &Arc<AtomicBool>, mut rx: FileDescriptor) {
    let mut buf = vec![0; configuration().mux_output_parser_buffer_size];
    let mut parser = termwiz::escape::parser::Parser::new();
    let mut actions = vec![];
    let mut hold = false;
    let mut action_size = 0;
    let mut delay = Duration::from_millis(configuration().mux_output_parser_coalesce_delay_ms);
    let mut deadline = None;

    loop {
        match rx.read(&mut buf) {
            Ok(size) if size == 0 => {
                dead.store(true, Ordering::Relaxed);
                break;
            }
            Err(_) => {
                dead.store(true, Ordering::Relaxed);
                break;
            }
            Ok(size) => {
                parser.parse(&buf[0..size], |action| {
                    let mut flush = false;
                    match &action {
                        Action::CSI(CSI::Mode(Mode::SetDecPrivateMode(DecPrivateMode::Code(
                            DecPrivateModeCode::SynchronizedOutput,
                        )))) => {
                            // Synchronized output frame started:
                            // => We hold off ~all actions that applies changes to the terminal.
                            hold = true;

                            // => We also flush prior actions
                            flush = true;
                        }
                        Action::CSI(CSI::Mode(Mode::ResetDecPrivateMode(
                            DecPrivateMode::Code(DecPrivateModeCode::SynchronizedOutput),
                        ))) => {
                            // Synchronized output frame ended:
                            // => We flush out all pending actions to the terminal.
                            hold = false;
                            flush = true;
                        }
                        Action::CSI(CSI::Device(dev)) if matches!(**dev, Device::SoftReset) => {
                            // Soft reset requested
                            hold = false;
                            flush = true;
                        }
                        _ => {}
                    };
                    action.append_to(&mut actions);

                    if flush && !actions.is_empty() {
                        send_actions_to_mux(&pane, &dead, std::mem::take(&mut actions));
                        action_size = 0;
                    }
                });
                action_size += size;
                if !actions.is_empty() && !hold {
                    // If we haven't accumulated too much data,
                    // pause for a short while to increase the chances
                    // that we coalesce a full "frame" from an unoptimized
                    // TUI program
                    if action_size < buf.len() {
                        let poll_delay = match deadline {
                            None => {
                                deadline.replace(Instant::now() + delay);
                                Some(delay)
                            }
                            Some(target) => target.checked_duration_since(Instant::now()),
                        };
                        if let Some(poll_delay) = poll_delay {
                            let mut pfd = [pollfd {
                                fd: rx.as_socket_descriptor(),
                                events: POLLIN,
                                revents: 0,
                            }];
                            if wait_readable(&mut pfd, poll_delay) {
                                // We can read now without blocking, so accumulate
                                // more data into actions
                                continue;
                            }

                            // Not readable in time: let the data we have flow into
                            // the terminal model
                        }
                    }

                    send_actions_to_mux(&pane, &dead, std::mem::take(&mut actions));
                    deadline = None;
                    action_size = 0;
                }

                let config = configuration();
                buf.resize(config.mux_output_parser_buffer_size, 0);
                delay = Duration::from_millis(config.mux_output_parser_coalesce_delay_ms);
            }
        }
    }

    // Don't forget to send anything that we might have buffered
    // to be displayed before we return from here; this is important
    // for very short lived commands so that we don't forget to
    // display what they displayed.
    if !actions.is_empty() {
        send_actions_to_mux(&pane, &dead, std::mem::take(&mut actions));
    }
}

fn set_socket_buffer(fd: &mut FileDescriptor, option: i32, size: usize) -> anyhow::Result<()> {
    let size = size as c_int;
    let socklen = std::mem::size_of_val(&size);
    unsafe {
        let res = libc::setsockopt(
            fd.as_socket_descriptor(),
            SOL_SOCKET,
            option,
            &size as *const c_int as *const _,
            socklen as _,
        );
        if res == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error()).context("setsockopt")
        }
    }
}

fn allocate_socketpair() -> anyhow::Result<(FileDescriptor, FileDescriptor)> {
    let (mut tx, mut rx) = socketpair().context("socketpair")?;
    set_socket_buffer(&mut tx, SO_SNDBUF, BUFSIZE)
        .context("SO_SNDBUF")
        .ok();
    set_socket_buffer(&mut rx, SO_RCVBUF, BUFSIZE)
        .context("SO_RCVBUF")
        .ok();
    Ok((tx, rx))
}

/// This function is run in a separate thread; its purpose is to perform
/// blocking reads from the pty (non-blocking reads are not portable to
/// all platforms and pty/tty types), parse the escape sequences and
/// relay the actions to the mux thread to apply them to the pane.
fn read_from_pane_pty(
    pane: Weak<dyn Pane>,
    banner: Option<String>,
    mut reader: Box<dyn std::io::Read>,
) {
    let mut buf = vec![0; BUFSIZE];

    // This is used to signal that an error occurred either in this thread,
    // or in the main mux thread.  If `true`, this thread will terminate.
    let dead = Arc::new(AtomicBool::new(false));

    let (pane_id, exit_behavior) = match pane.upgrade() {
        Some(pane) => (pane.pane_id(), pane.exit_behavior()),
        None => return,
    };

    let (mut tx, rx) = match allocate_socketpair() {
        Ok(pair) => pair,
        Err(err) => {
            log::error!("read_from_pane_pty: Unable to allocate a socketpair: {err:#}");
            localpane::emit_output_for_pane(
                pane_id,
                &format!(
                    "⚠️  wezterm: read_from_pane_pty: \
                    Unable to allocate a socketpair: {err:#}"
                ),
            );
            return;
        }
    };

    // Spawn parser thread for this pane
    std::thread::spawn({
        let dead = Arc::clone(&dead);
        move || parse_buffered_data(pane, &dead, rx)
    });

    if let Some(banner) = banner {
        tx.write_all(banner.as_bytes()).ok();
    }

    // Loop until the pane or the main mux thread is dead.
    // Read data from the pane pty and send it to the parser thread via tx/rx.
    while !dead.load(Ordering::Relaxed) {
        match reader.read(&mut buf) {
            Ok(size) if size == 0 => {
                log::trace!("read_pty EOF: pane_id {}", pane_id);
                break;
            }
            Err(err) => {
                error!("read_pty failed: pane {} {:?}", pane_id, err);
                break;
            }
            Ok(size) => {
                histogram!("read_from_pane_pty.bytes.rate").record(size as f64);
                log::trace!("read_pty pane {pane_id} read {size} bytes");
                // Send received data to this pane parser thread.
                if let Err(err) = tx.write_all(&buf[..size]) {
                    error!(
                        "read_pty failed to write to parser for pane {}: {:?}",
                        pane_id, err
                    );
                    break;
                }
            }
        }
    }

    match exit_behavior.unwrap_or_else(|| configuration().exit_behavior) {
        ExitBehavior::Hold | ExitBehavior::CloseOnCleanExit => {
            // We don't know if we can unilaterally close
            // this pane right now, so don't!
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::get();
                log::trace!("checking for dead windows after EOF on pane {}", pane_id);
                mux.prune_dead_windows();
            })
            .detach();
        }
        ExitBehavior::Close => {
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::get();
                mux.remove_pane(pane_id);
            })
            .detach();
        }
    }

    dead.store(true, Ordering::Relaxed);
}

lazy_static::lazy_static! {
    static ref MUX: Mutex<Option<Arc<Mux>>> = Mutex::new(None);
}

pub struct MuxWindowBuilder {
    window_id: WindowId,
    activity: Option<Activity>,
    notified: bool,
}

impl MuxWindowBuilder {
    fn notify(&mut self) {
        if self.notified {
            return;
        }
        self.notified = true;
        let activity = self.activity.take().unwrap();
        let window_id = self.window_id;
        let mux = Mux::get();
        if mux.is_main_thread() {
            // If we're already on the mux thread, just send the notification
            // immediately.
            // This is super important for Wayland; if we push it to the
            // spawn queue below then the extra milliseconds of delay
            // causes it to get confused and shutdown the connection!?
            mux.notify(MuxNotification::WindowCreated(window_id));
        } else {
            promise::spawn::spawn_into_main_thread(async move {
                if let Some(mux) = Mux::try_get() {
                    mux.notify(MuxNotification::WindowCreated(window_id));
                    drop(activity);
                }
            })
            .detach();
        }
    }
}

impl Drop for MuxWindowBuilder {
    fn drop(&mut self) {
        self.notify();
    }
}

impl std::ops::Deref for MuxWindowBuilder {
    type Target = WindowId;

    fn deref(&self) -> &WindowId {
        &self.window_id
    }
}

impl Mux {
    pub fn new(default_domain: Option<Arc<dyn Domain>>) -> Self {
        let mut domains = HashMap::new();
        let mut domains_by_name = HashMap::new();
        if let Some(default_domain) = default_domain.as_ref() {
            domains.insert(default_domain.domain_id(), Arc::clone(default_domain));

            domains_by_name.insert(
                default_domain.domain_name().to_string(),
                Arc::clone(default_domain),
            );
        }

        let agent = if config::configuration().mux_enable_ssh_agent {
            Some(AgentProxy::new())
        } else {
            None
        };

        Self {
            tabs: RwLock::new(HashMap::new()),
            panes: RwLock::new(HashMap::new()),
            windows: RwLock::new(HashMap::new()),
            default_domain: RwLock::new(default_domain),
            domains_by_name: RwLock::new(domains_by_name),
            domains: RwLock::new(domains),
            subscribers: RwLock::new(HashMap::new()),
            banner: RwLock::new(None),
            clients: RwLock::new(HashMap::new()),
            identity: RwLock::new(None),
            num_panes_by_workspace: RwLock::new(HashMap::new()),
            feishu_panes: RwLock::new(HashSet::new()),
            feishu_service: RwLock::new((FeishuState::Stopped, None)),
            main_thread_id: std::thread::current().id(),
            agent,
        }
    }

    fn get_default_workspace(&self) -> String {
        let config = configuration();
        config
            .default_workspace
            .as_deref()
            .unwrap_or(DEFAULT_WORKSPACE)
            .to_string()
    }

    pub fn is_main_thread(&self) -> bool {
        std::thread::current().id() == self.main_thread_id
    }

    fn recompute_pane_count(&self) {
        let mut count = HashMap::new();
        for window in self.windows.read().values() {
            let workspace = window.get_workspace();
            for tab in window.iter() {
                *count.entry(workspace.to_string()).or_insert(0) += match tab.count_panes() {
                    Some(n) => n,
                    None => {
                        // Busy: abort this and we'll retry later
                        return;
                    }
                };
            }
        }
        *self.num_panes_by_workspace.write() = count;
    }

    pub fn client_had_input(&self, client_id: &ClientId) {
        if let Some(info) = self.clients.write().get_mut(client_id) {
            info.update_last_input();
        }
        if let Some(agent) = &self.agent {
            agent.update_target();
        }
    }

    pub fn record_input_for_current_identity(&self) {
        if let Some(ident) = self.identity.read().as_ref() {
            self.client_had_input(ident);
        }
    }

    pub fn record_focus_for_current_identity(&self, pane_id: PaneId) {
        if let Some(ident) = self.identity.read().as_ref() {
            self.record_focus_for_client(ident, pane_id);
        }
    }

    pub fn resolve_focused_pane(
        &self,
        client_id: &ClientId,
    ) -> Option<(DomainId, WindowId, TabId, PaneId)> {
        let pane_id = self.clients.read().get(client_id)?.focused_pane_id?;
        let (domain, window, tab) = self.resolve_pane_id(pane_id)?;
        Some((domain, window, tab, pane_id))
    }

    pub fn record_focus_for_client(&self, client_id: &ClientId, pane_id: PaneId) {
        let mut prior = None;
        if let Some(info) = self.clients.write().get_mut(client_id) {
            prior = info.focused_pane_id;
            info.update_focused_pane(pane_id);
        }

        if prior == Some(pane_id) {
            return;
        }
        // Synthesize focus events
        if let Some(prior_id) = prior {
            if let Some(pane) = self.get_pane(prior_id) {
                pane.focus_changed(false);
            }
        }
        if let Some(pane) = self.get_pane(pane_id) {
            pane.focus_changed(true);
        }
    }

    /// Called by PaneFocused event handlers to reconcile a remote
    /// pane focus event and apply its effects locally
    pub fn focus_pane_and_containing_tab(&self, pane_id: PaneId) -> anyhow::Result<()> {
        let pane = self
            .get_pane(pane_id)
            .ok_or_else(|| anyhow::anyhow!("pane {pane_id} not found"))?;

        let (_domain, window_id, tab_id) = self
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow::anyhow!("can't find {pane_id} in the mux"))?;

        // Focus/activate the containing tab within its window
        {
            let mut win = self
                .get_window_mut(window_id)
                .ok_or_else(|| anyhow::anyhow!("window_id {window_id} not found"))?;
            let tab_idx = win
                .idx_by_id(tab_id)
                .ok_or_else(|| anyhow::anyhow!("tab {tab_id} not in {window_id}"))?;
            win.save_and_then_set_active(tab_idx);
        }

        // Focus/activate the pane locally
        let tab = self
            .get_tab(tab_id)
            .ok_or_else(|| anyhow::anyhow!("tab {tab_id} not found"))?;

        tab.set_active_pane(&pane);

        Ok(())
    }

    pub fn register_client(&self, client_id: Arc<ClientId>) {
        self.clients
            .write()
            .insert((*client_id).clone(), ClientInfo::new(client_id));
    }

    pub fn iter_clients(&self) -> Vec<ClientInfo> {
        self.clients
            .read()
            .values()
            .map(|info| info.clone())
            .collect()
    }

    /// Returns a list of the unique workspace names known to the mux.
    /// This is taken from all known windows.
    pub fn iter_workspaces(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .windows
            .read()
            .values()
            .map(|w| w.get_workspace().to_string())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// Generate a new unique workspace name
    pub fn generate_workspace_name(&self) -> String {
        let used = self.iter_workspaces();
        for candidate in names::Generator::default() {
            if !used.contains(&candidate) {
                return candidate;
            }
        }
        unreachable!();
    }

    /// Returns the effective active workspace name
    pub fn active_workspace(&self) -> String {
        self.identity
            .read()
            .as_ref()
            .and_then(|ident| {
                self.clients
                    .read()
                    .get(&ident)
                    .and_then(|info| info.active_workspace.clone())
            })
            .unwrap_or_else(|| self.get_default_workspace())
    }

    /// Returns the effective active workspace name for a given client
    pub fn active_workspace_for_client(&self, ident: &Arc<ClientId>) -> String {
        self.clients
            .read()
            .get(&ident)
            .and_then(|info| info.active_workspace.clone())
            .unwrap_or_else(|| self.get_default_workspace())
    }

    pub fn set_active_workspace_for_client(&self, ident: &Arc<ClientId>, workspace: &str) {
        let mut clients = self.clients.write();
        if let Some(info) = clients.get_mut(&ident) {
            info.active_workspace.replace(workspace.to_string());
            self.notify(MuxNotification::ActiveWorkspaceChanged(ident.clone()));
        }
    }

    /// Assigns the active workspace name for the current identity
    pub fn set_active_workspace(&self, workspace: &str) {
        if let Some(ident) = self.identity.read().clone() {
            self.set_active_workspace_for_client(&ident, workspace);
        }
    }

    pub fn rename_workspace(&self, old_workspace: &str, new_workspace: &str) {
        if old_workspace == new_workspace {
            return;
        }
        self.notify(MuxNotification::WorkspaceRenamed {
            old_workspace: old_workspace.to_string(),
            new_workspace: new_workspace.to_string(),
        });

        for window in self.windows.write().values_mut() {
            if window.get_workspace() == old_workspace {
                window.set_workspace(new_workspace);
            }
        }
        self.recompute_pane_count();
        for client in self.clients.write().values_mut() {
            if client.active_workspace.as_deref() == Some(old_workspace) {
                client.active_workspace.replace(new_workspace.to_string());
                self.notify(MuxNotification::ActiveWorkspaceChanged(
                    client.client_id.clone(),
                ));
            }
        }
    }

    /// Overrides the current client identity.
    /// Returns `IdentityHolder` which will restore the prior identity
    /// when it is dropped.
    /// This can be used to change the identity for the duration of a block.
    pub fn with_identity(&self, id: Option<Arc<ClientId>>) -> IdentityHolder {
        let prior = self.replace_identity(id);
        IdentityHolder { prior }
    }

    /// Replace the identity, returning the prior identity
    pub fn replace_identity(&self, id: Option<Arc<ClientId>>) -> Option<Arc<ClientId>> {
        std::mem::replace(&mut *self.identity.write(), id)
    }

    /// Returns the active identity
    pub fn active_identity(&self) -> Option<Arc<ClientId>> {
        self.identity.read().clone()
    }

    pub fn unregister_client(&self, client_id: &ClientId) {
        self.clients.write().remove(client_id);
    }

    pub fn subscribe<F>(&self, subscriber: F)
    where
        F: Fn(MuxNotification) -> bool + 'static + Send + Sync,
    {
        let sub_id = LAST_SUBSCRIBER_ID.fetch_add(1, Ordering::Relaxed);
        self.subscribers
            .write()
            .insert(sub_id, Box::new(subscriber));
    }

    pub fn notify(&self, notification: MuxNotification) {
        let mut subscribers = self.subscribers.write();
        subscribers.retain(|_, notify| notify(notification.clone()));
    }

    /// Turn a pane's Feishu mirroring on or off.
    ///
    /// Only reports a change when one actually happened. That matters: the
    /// service manager starts and stops the Feishu process on these
    /// notifications, and a repeated "on" would otherwise make it thrash.
    pub fn set_pane_feishu(&self, pane_id: PaneId, enabled: bool) {
        let changed = {
            let mut set = self.feishu_panes.write();
            if enabled {
                set.insert(pane_id)
            } else {
                set.remove(&pane_id)
            }
        };
        if changed {
            self.notify(MuxNotification::PaneFeishuChanged { pane_id, enabled });
        }
    }

    pub fn pane_has_feishu(&self, pane_id: PaneId) -> bool {
        self.feishu_panes.read().contains(&pane_id)
    }

    /// How many panes are currently mirrored. The service manager watches this
    /// crossing zero in either direction.
    pub fn feishu_pane_count(&self) -> usize {
        self.feishu_panes.read().len()
    }

    /// Every mirrored pane, in id order so the panel does not reshuffle itself
    /// between repaints.
    pub fn feishu_panes(&self) -> Vec<PaneId> {
        let mut ids: Vec<PaneId> = self.feishu_panes.read().iter().copied().collect();
        ids.sort_unstable();
        ids
    }

    /// Record the service state and tell anyone watching.
    ///
    /// Notifies unconditionally, unlike set_pane_feishu: a repeated Failed with
    /// a different reason is still news worth showing.
    pub fn set_feishu_service_state(&self, state: FeishuState, detail: Option<String>) {
        *self.feishu_service.write() = (state, detail.clone());
        self.notify(MuxNotification::FeishuServiceStatusChanged { state, detail });
    }

    pub fn feishu_service_state(&self) -> (FeishuState, Option<String>) {
        self.feishu_service.read().clone()
    }

    pub fn notify_from_any_thread(notification: MuxNotification) {
        if let Some(mux) = Mux::try_get() {
            if mux.is_main_thread() {
                mux.notify(notification);
                return;
            }
        }
        promise::spawn::spawn_into_main_thread(async {
            if let Some(mux) = Mux::try_get() {
                mux.notify(notification);
            }
        })
        .detach();
    }

    pub fn default_domain(&self) -> Arc<dyn Domain> {
        self.default_domain.read().as_ref().map(Arc::clone).unwrap()
    }

    pub fn set_default_domain(&self, domain: &Arc<dyn Domain>) {
        *self.default_domain.write() = Some(Arc::clone(domain));
    }

    pub fn get_domain(&self, id: DomainId) -> Option<Arc<dyn Domain>> {
        self.domains.read().get(&id).cloned()
    }

    pub fn get_domain_by_name(&self, name: &str) -> Option<Arc<dyn Domain>> {
        self.domains_by_name.read().get(name).cloned()
    }

    pub fn add_domain(&self, domain: &Arc<dyn Domain>) {
        if self.default_domain.read().is_none() {
            *self.default_domain.write() = Some(Arc::clone(domain));
        }
        self.domains
            .write()
            .insert(domain.domain_id(), Arc::clone(domain));
        self.domains_by_name
            .write()
            .insert(domain.domain_name().to_string(), Arc::clone(domain));
    }

    pub fn set_mux(mux: &Arc<Mux>) {
        MUX.lock().replace(Arc::clone(mux));
    }

    pub fn shutdown() {
        MUX.lock().take();
    }

    pub fn get() -> Arc<Mux> {
        Self::try_get().unwrap()
    }

    pub fn try_get() -> Option<Arc<Mux>> {
        MUX.lock().as_ref().map(Arc::clone)
    }

    pub fn get_pane(&self, pane_id: PaneId) -> Option<Arc<dyn Pane>> {
        self.panes.read().get(&pane_id).map(Arc::clone)
    }

    pub fn get_tab(&self, tab_id: TabId) -> Option<Arc<Tab>> {
        self.tabs.read().get(&tab_id).map(Arc::clone)
    }

    pub fn add_pane(&self, pane: &Arc<dyn Pane>) -> Result<(), Error> {
        if self.panes.read().contains_key(&pane.pane_id()) {
            return Ok(());
        }

        let clipboard: Arc<dyn Clipboard> = Arc::new(MuxClipboard {
            pane_id: pane.pane_id(),
        });
        pane.set_clipboard(&clipboard);

        let downloader: Arc<dyn DownloadHandler> = Arc::new(MuxDownloader {});
        pane.set_download_handler(&downloader);

        self.panes.write().insert(pane.pane_id(), Arc::clone(pane));
        let pane_id = pane.pane_id();
        if let Some(reader) = pane.reader()? {
            let banner = self.banner.read().clone();
            let pane = Arc::downgrade(pane);
            thread::spawn(move || read_from_pane_pty(pane, banner, reader));
        }
        self.recompute_pane_count();
        self.notify(MuxNotification::PaneAdded(pane_id));
        Ok(())
    }

    pub fn add_tab_no_panes(&self, tab: &Arc<Tab>) {
        self.tabs.write().insert(tab.tab_id(), Arc::clone(tab));
        self.recompute_pane_count();
    }

    pub fn add_tab_and_active_pane(&self, tab: &Arc<Tab>) -> Result<(), Error> {
        self.tabs.write().insert(tab.tab_id(), Arc::clone(tab));
        let pane = tab
            .get_active_pane()
            .ok_or_else(|| anyhow!("tab MUST have an active pane"))?;
        self.add_pane(&pane)
    }

    fn remove_pane_internal(&self, pane_id: PaneId) {
        log::debug!("removing pane {}", pane_id);
        let mut changed = false;
        if let Some(pane) = self.panes.write().remove(&pane_id).clone() {
            log::debug!("killing pane {}", pane_id);
            pane.kill();
            self.notify(MuxNotification::PaneRemoved(pane_id));
            // A subscription cannot outlive its pane. Saying so explicitly is
            // what lets the service manager notice that the last mirrored pane
            // just went away -- nothing else would tell it, and it would sit
            // there holding a Feishu connection nobody is watching.
            if self.feishu_panes.write().remove(&pane_id) {
                self.notify(MuxNotification::PaneFeishuChanged {
                    pane_id,
                    enabled: false,
                });
            }
            changed = true;
        }

        if changed {
            self.recompute_pane_count();
        }
    }

    fn remove_tab_internal(&self, tab_id: TabId) -> Option<Arc<Tab>> {
        log::debug!("remove_tab_internal tab {}", tab_id);

        let tab = self.tabs.write().remove(&tab_id)?;

        if let Some(mut windows) = self.windows.try_write() {
            for w in windows.values_mut() {
                w.remove_by_id(tab_id);
            }
        }

        let mut pane_ids = vec![];
        for pane in tab.iter_all_panes() {
            pane_ids.push(pane.pane_id());
        }
        log::debug!("panes to remove: {pane_ids:?}");
        for pane_id in pane_ids {
            self.remove_pane_internal(pane_id);
        }
        self.recompute_pane_count();

        Some(tab)
    }

    fn remove_window_internal(&self, window_id: WindowId) {
        log::debug!("remove_window_internal {}", window_id);

        let window = self.windows.write().remove(&window_id);
        if let Some(window) = window {
            // Gather all the domains referenced by this window
            let mut domains_of_window = HashSet::new();
            for tab in window.iter() {
                for pane in tab.iter_all_panes() {
                    domains_of_window.insert(pane.domain_id());
                }
            }

            for domain_id in domains_of_window {
                if let Some(domain) = self.get_domain(domain_id) {
                    if domain.detachable() {
                        log::info!("detaching domain");
                        if let Err(err) = domain.detach() {
                            log::error!(
                                "while detaching domain {domain_id} {}: {err:#}",
                                domain.domain_name()
                            );
                        }
                    }
                }
            }

            for tab in window.iter() {
                self.remove_tab_internal(tab.tab_id());
            }
            self.notify(MuxNotification::WindowRemoved(window_id));
        }
        self.recompute_pane_count();
    }

    pub fn remove_pane(&self, pane_id: PaneId) {
        self.remove_pane_internal(pane_id);
        self.prune_dead_windows();
    }

    pub fn remove_tab(&self, tab_id: TabId) -> Option<Arc<Tab>> {
        let tab = self.remove_tab_internal(tab_id);
        self.prune_dead_windows();
        tab
    }

    pub fn prune_dead_windows(&self) {
        if Activity::count() > 0 {
            log::trace!("prune_dead_windows: Activity::count={}", Activity::count());
            return;
        }
        let live_tab_ids: Vec<TabId> = self.tabs.read().keys().cloned().collect();
        let mut dead_windows = vec![];
        let dead_tab_ids: Vec<TabId>;
        // A window that is empty on purpose keeps the mux from declaring itself
        // empty further down: there is still something on screen waiting for the
        // user, even though no pane exists yet.
        let mut retained_empty_window = false;

        {
            let mut windows = match self.windows.try_write() {
                Some(w) => w,
                None => {
                    // It's ok if our caller already locked it; we can prune later.
                    log::trace!("prune_dead_windows: self.windows already borrowed");
                    return;
                }
            };
            for (window_id, win) in windows.iter_mut() {
                win.prune_dead_tabs(&live_tab_ids);
                if win.is_empty() {
                    if win.retain_when_empty() {
                        // The GUI opened this one with no tab in it and is
                        // showing the session sidebar. Pruning it here would
                        // take the window off the screen and, by way of the
                        // Empty notification below, quit the GUI outright.
                        log::trace!("prune_dead_windows: window {window_id} is empty by request");
                        retained_empty_window = true;
                    } else {
                        log::trace!("prune_dead_windows: window is now empty");
                        dead_windows.push(*window_id);
                    }
                }
            }

            dead_tab_ids = self
                .tabs
                .read()
                .iter()
                .filter_map(|(&id, tab)| if tab.is_dead() { Some(id) } else { None })
                .collect();
        }

        for tab_id in dead_tab_ids {
            log::trace!("tab {} is dead", tab_id);
            self.remove_tab_internal(tab_id);
        }

        for window_id in dead_windows {
            log::trace!("window {} is dead", window_id);
            self.remove_window_internal(window_id);
        }

        // is_empty() counts panes, so a deliberately empty window would otherwise
        // still look like nothing at all is going on.
        if self.is_empty() && !retained_empty_window {
            log::trace!("prune_dead_windows: is_empty, send MuxNotification::Empty");
            self.notify(MuxNotification::Empty);
        } else {
            log::trace!("prune_dead_windows: not empty");
        }
    }

    pub fn kill_window(&self, window_id: WindowId) {
        self.remove_window_internal(window_id);
        self.prune_dead_windows();
    }

    pub fn get_window(&self, window_id: WindowId) -> Option<MappedRwLockReadGuard<'_, Window>> {
        if !self.windows.read().contains_key(&window_id) {
            return None;
        }
        Some(RwLockReadGuard::map(self.windows.read(), |windows| {
            windows.get(&window_id).unwrap()
        }))
    }

    pub fn get_window_mut(
        &self,
        window_id: WindowId,
    ) -> Option<MappedRwLockWriteGuard<'_, Window>> {
        if !self.windows.read().contains_key(&window_id) {
            return None;
        }
        Some(RwLockWriteGuard::map(self.windows.write(), |windows| {
            windows.get_mut(&window_id).unwrap()
        }))
    }

    pub fn get_active_tab_for_window(&self, window_id: WindowId) -> Option<Arc<Tab>> {
        let window = self.get_window(window_id)?;
        window.get_active().map(Arc::clone)
    }

    pub fn new_empty_window(
        &self,
        workspace: Option<String>,
        position: Option<GuiPosition>,
    ) -> MuxWindowBuilder {
        let window = Window::new(workspace, position);
        let window_id = window.window_id();
        self.windows.write().insert(window_id, window);
        MuxWindowBuilder {
            window_id,
            activity: Some(Activity::new()),
            notified: false,
        }
    }

    pub fn add_tab_to_window(&self, tab: &Arc<Tab>, window_id: WindowId) -> anyhow::Result<()> {
        self.add_tab_to_window_at(tab, window_id, None)
    }

    /// Like `add_tab_to_window`, but at `index` (clamped to the end) when
    /// given.
    pub fn add_tab_to_window_at(
        &self,
        tab: &Arc<Tab>,
        window_id: WindowId,
        index: Option<usize>,
    ) -> anyhow::Result<()> {
        let tab_id = tab.tab_id();
        {
            let mut window = self
                .get_window_mut(window_id)
                .ok_or_else(|| anyhow!("add_tab_to_window: no such window_id {}", window_id))?;
            match index {
                Some(index) => {
                    let index = index.min(window.len());
                    window.insert(index, tab);
                }
                None => window.push(tab),
            }
        }
        self.recompute_pane_count();
        self.notify(MuxNotification::TabAddedToWindow { tab_id, window_id });
        Ok(())
    }

    /// Returns the ID of the window containing the given tab ID, if any.
    pub fn window_containing_tab(&self, tab_id: TabId) -> Option<WindowId> {
        for w in self.windows.read().values() {
            for t in w.iter() {
                if t.tab_id() == tab_id {
                    return Some(w.window_id());
                }
            }
        }
        None
    }

    pub fn is_empty(&self) -> bool {
        self.panes.read().is_empty()
    }

    pub fn is_workspace_empty(&self, workspace: &str) -> bool {
        *self
            .num_panes_by_workspace
            .read()
            .get(workspace)
            .unwrap_or(&0)
            == 0
    }

    pub fn is_active_workspace_empty(&self) -> bool {
        let workspace = self.active_workspace();
        self.is_workspace_empty(&workspace)
    }

    pub fn iter_panes(&self) -> Vec<Arc<dyn Pane>> {
        self.panes
            .read()
            .iter()
            .map(|(_, v)| Arc::clone(v))
            .collect()
    }

    pub fn iter_windows_in_workspace(&self, workspace: &str) -> Vec<WindowId> {
        let mut windows: Vec<WindowId> = self
            .windows
            .read()
            .iter()
            .filter_map(|(k, w)| {
                if w.get_workspace() == workspace {
                    Some(k)
                } else {
                    None
                }
            })
            .cloned()
            .collect();
        windows.sort();
        windows
    }

    pub fn iter_windows(&self) -> Vec<WindowId> {
        self.windows.read().keys().cloned().collect()
    }

    pub fn iter_domains(&self) -> Vec<Arc<dyn Domain>> {
        self.domains.read().values().cloned().collect()
    }

    pub fn resolve_pane_id(&self, pane_id: PaneId) -> Option<(DomainId, WindowId, TabId)> {
        let mut ids = None;
        for tab in self.tabs.read().values() {
            for p in tab.iter_all_panes() {
                if p.pane_id() == pane_id {
                    ids = Some((tab.tab_id(), p.domain_id()));
                    break;
                }
            }
        }
        let (tab_id, domain_id) = ids?;
        let window_id = self.window_containing_tab(tab_id)?;
        Some((domain_id, window_id, tab_id))
    }

    pub fn domain_was_detached(&self, domain: DomainId) {
        let mut dead_panes = vec![];
        for pane in self.panes.read().values() {
            if pane.domain_id() == domain {
                dead_panes.push(pane.pane_id());
            }
        }

        {
            let mut windows = self.windows.write();
            for (_, win) in windows.iter_mut() {
                for tab in win.iter() {
                    tab.kill_panes_in_domain(domain);
                }
            }
        }

        log::info!("domain detached panes: {:?}", dead_panes);
        for pane_id in dead_panes {
            self.remove_pane_internal(pane_id);
        }

        self.prune_dead_windows();
    }

    pub fn set_banner(&self, banner: Option<String>) {
        *self.banner.write() = banner;
    }

    pub fn resolve_spawn_tab_domain(
        &self,
        // TODO: disambiguate with TabId
        pane_id: Option<PaneId>,
        domain: &config::keyassignment::SpawnTabDomain,
    ) -> anyhow::Result<Arc<dyn Domain>> {
        let domain = match domain {
            SpawnTabDomain::DefaultDomain => self.default_domain(),
            SpawnTabDomain::CurrentPaneDomain => match pane_id {
                Some(pane_id) => {
                    let (pane_domain_id, _window_id, _tab_id) = self
                        .resolve_pane_id(pane_id)
                        .ok_or_else(|| anyhow!("pane_id {} invalid", pane_id))?;
                    self.get_domain(pane_domain_id)
                        .expect("resolve_pane_id to give valid domain_id")
                }
                None => self.default_domain(),
            },
            SpawnTabDomain::DomainId(domain_id) => self
                .get_domain(*domain_id)
                .ok_or_else(|| anyhow!("domain id {} is invalid", domain_id))?,
            SpawnTabDomain::DomainName(name) => {
                self.get_domain_by_name(&name).ok_or_else(|| {
                    let names: Vec<String> = self
                        .domains_by_name
                        .read()
                        .keys()
                        .map(|name| format!("\"{name}\""))
                        .collect();
                    anyhow!(
                        "domain name \"{name}\" is invalid. Possible names are {}.",
                        names.join(", ")
                    )
                })?
            }
        };
        Ok(domain)
    }

    fn resolve_cwd(
        &self,
        command_dir: Option<String>,
        pane: Option<Arc<dyn Pane>>,
        target_domain: DomainId,
        policy: CachePolicy,
    ) -> Option<String> {
        command_dir.or_else(|| {
            match pane {
                Some(pane) if pane.domain_id() == target_domain => pane
                    .get_current_working_dir(policy)
                    .and_then(|url| {
                        percent_decode_str(url.path())
                            .decode_utf8()
                            .ok()
                            .map(|path| path.into_owned())
                    })
                    .map(|path| {
                        // On Windows the file URI can produce a path like:
                        // `/C:\Users` which is valid in a file URI, but the leading slash
                        // is not liked by the windows file APIs, so we strip it off here.
                        let bytes = path.as_bytes();
                        if bytes.len() > 2 && bytes[0] == b'/' && bytes[2] == b':' {
                            path[1..].to_owned()
                        } else {
                            path
                        }
                    }),
                _ => None,
            }
        })
    }

    pub async fn split_pane(
        &self,
        // TODO: disambiguate with TabId
        pane_id: PaneId,
        request: SplitRequest,
        source: SplitSource,
        domain: config::keyassignment::SpawnTabDomain,
    ) -> anyhow::Result<(Arc<dyn Pane>, TerminalSize)> {
        let (pane_domain_id, window_id, tab_id) = self
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow!("pane_id {} invalid", pane_id))?;

        if let SplitSource::MovePane(src_pane_id) = &source {
            let (src_domain_id, _, _) = self
                .resolve_pane_id(*src_pane_id)
                .ok_or_else(|| anyhow!("pane_id {} invalid", src_pane_id))?;
            same_domain_or_err((*src_pane_id, src_domain_id), (pane_id, pane_domain_id))?;
        }

        let domain = self
            .resolve_spawn_tab_domain(Some(pane_id), &domain)
            .context("resolve_spawn_tab_domain")?;

        if domain.state() == DomainState::Detached {
            domain.attach(Some(window_id)).await?;
        }

        let current_pane = self
            .get_pane(pane_id)
            .ok_or_else(|| anyhow!("pane_id {} is invalid", pane_id))?;
        let term_config = current_pane.get_config();

        let source = match source {
            SplitSource::Spawn {
                command,
                command_dir,
            } => SplitSource::Spawn {
                command,
                command_dir: self.resolve_cwd(
                    command_dir,
                    Some(Arc::clone(&current_pane)),
                    domain.domain_id(),
                    CachePolicy::FetchImmediate,
                ),
            },
            other => other,
        };

        let pane = domain.split_pane(source, tab_id, pane_id, request).await?;
        if let Some(config) = term_config {
            pane.set_config(config);
        }

        // FIXME: clipboard

        let dims = pane.get_dimensions();

        let size = TerminalSize {
            cols: dims.cols,
            rows: dims.viewport_rows,
            pixel_height: 0, // FIXME: split pane pixel dimensions
            pixel_width: 0,
            dpi: dims.dpi,
        };

        Ok((pane, size))
    }

    /// Spawns a new pane as an extra member of the stack that holds
    /// `target_pane_id`. Always uses the target's own domain.
    pub async fn spawn_pane_in_stack(
        &self,
        target_pane_id: PaneId,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
    ) -> anyhow::Result<(Arc<dyn Pane>, TerminalSize)> {
        let (domain_id, window_id, tab_id) = self
            .resolve_pane_id(target_pane_id)
            .ok_or_else(|| anyhow!("pane_id {} invalid", target_pane_id))?;

        let domain = self
            .get_domain(domain_id)
            .ok_or_else(|| anyhow!("domain {} of pane {} not found", domain_id, target_pane_id))?;

        if domain.state() == DomainState::Detached {
            domain.attach(Some(window_id)).await?;
        }

        let target_pane = self
            .get_pane(target_pane_id)
            .ok_or_else(|| anyhow!("pane_id {} is invalid", target_pane_id))?;
        let term_config = target_pane.get_config();

        let command_dir = self.resolve_cwd(
            command_dir,
            Some(Arc::clone(&target_pane)),
            domain.domain_id(),
            CachePolicy::FetchImmediate,
        );

        let pane = domain
            .spawn_pane_in_stack(tab_id, target_pane_id, command, command_dir)
            .await?;
        if let Some(config) = term_config {
            pane.set_config(config);
        }

        let size = pane_cell_size(&*pane);
        Ok((pane, size))
    }

    /// Moves `pane_id` into the stack that holds `target_pane_id`, which
    /// may be in another tab, even another window, of the same domain.
    pub async fn move_pane_to_stack(
        &self,
        pane_id: PaneId,
        target_pane_id: PaneId,
        index: usize,
    ) -> anyhow::Result<()> {
        let (domain_id, _, tab_id) = self
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow!("pane_id {} invalid", pane_id))?;
        let (target_domain_id, _, _) = self
            .resolve_pane_id(target_pane_id)
            .ok_or_else(|| anyhow!("pane_id {} invalid", target_pane_id))?;
        same_domain_or_err((pane_id, domain_id), (target_pane_id, target_domain_id))?;

        let domain = self
            .get_domain(domain_id)
            .ok_or_else(|| anyhow!("domain {} of pane {} not found", domain_id, pane_id))?;
        domain
            .move_pane_to_stack(tab_id, pane_id, target_pane_id, index)
            .await
    }

    /// Lays the members of the stack holding `pane_id` out side by side in
    /// equal widths; see `Tab::spread_stack`. Returns whether it did.
    pub async fn spread_stack(&self, pane_id: PaneId) -> anyhow::Result<bool> {
        let (domain_id, _, tab_id) = self
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow!("pane_id {} invalid", pane_id))?;
        let domain = self
            .get_domain(domain_id)
            .ok_or_else(|| anyhow!("domain {} of pane {} not found", domain_id, pane_id))?;
        domain.spread_stack(tab_id, pane_id).await
    }

    /// Moves `pane_id` out of tab `tab_id` into the stack holding
    /// `target_pane_id` in another tab, which becomes the active tab of its
    /// window. The pane joins its new tab before it leaves the old one, so
    /// that a refusal changes nothing; a tab left without panes goes away.
    pub(crate) fn move_pane_to_stack_in_other_tab(
        &self,
        tab_id: TabId,
        pane_id: PaneId,
        target_pane_id: PaneId,
        index: usize,
    ) -> anyhow::Result<()> {
        let src_tab = self
            .get_tab(tab_id)
            .ok_or_else(|| anyhow!("tab {} not found", tab_id))?;
        let pane = src_tab
            .iter_all_panes()
            .into_iter()
            .find(|pane| pane.pane_id() == pane_id)
            .ok_or_else(|| anyhow!("pane {} is not in tab {}", pane_id, tab_id))?;
        let (_, target_window_id, target_tab_id) = self
            .resolve_pane_id(target_pane_id)
            .ok_or_else(|| anyhow!("pane_id {} invalid", target_pane_id))?;
        if target_tab_id == tab_id {
            anyhow::bail!(
                "pane {} and pane {} are in the same tab",
                pane_id,
                target_pane_id
            );
        }
        let target_tab = self
            .get_tab(target_tab_id)
            .ok_or_else(|| anyhow!("tab {} not found", target_tab_id))?;

        target_tab.add_panes_to_stack(target_pane_id, Some(index), vec![pane], pane_id)?;
        src_tab.remove_pane(pane_id);
        if src_tab.is_dead() {
            self.remove_tab(tab_id);
        }
        self.activate_tab_in_window(target_window_id, target_tab_id);
        Ok(())
    }

    fn activate_tab_in_window(&self, window_id: WindowId, tab_id: TabId) {
        if let Some(mut window) = self.get_window_mut(window_id) {
            if let Some(idx) = window.idx_by_id(tab_id) {
                window.save_and_then_set_active(idx);
            }
        }
    }

    /// Moves a whole tab: into another window, or a new one, beside a pane
    /// of another tab, or into a stack of another tab (see `TabDest`).
    /// Returns the window it ends up in. A refusal changes nothing.
    pub async fn move_tab(&self, tab_id: TabId, dest: TabDest) -> anyhow::Result<WindowId> {
        let tab = self
            .get_tab(tab_id)
            .ok_or_else(|| anyhow!("tab {} not found", tab_id))?;
        let domain_id = sole_domain_of(&tab)?;
        let domain = self
            .get_domain(domain_id)
            .ok_or_else(|| anyhow!("domain {} of tab {} not found", domain_id, tab_id))?;
        if domain.downcast_ref::<crate::tmux::TmuxDomain>().is_some() {
            anyhow::bail!(
                "tab {} belongs to tmux, which keeps its own windows and layout",
                tab_id
            );
        }
        match &dest {
            TabDest::Split { pane_id, .. } | TabDest::Stack { pane_id, .. } => {
                if tab.contains_pane(*pane_id) {
                    anyhow::bail!("pane {} is in tab {} itself", pane_id, tab_id);
                }
                let (target_domain_id, _, _) = self
                    .resolve_pane_id(*pane_id)
                    .ok_or_else(|| anyhow!("pane_id {} invalid", pane_id))?;
                if target_domain_id != domain_id {
                    anyhow::bail!(
                        "pane {} is in domain {}, but tab {} is in domain {}",
                        pane_id,
                        target_domain_id,
                        tab_id,
                        domain_id
                    );
                }
            }
            TabDest::Window {
                window_id: Some(window_id),
                ..
            } => {
                if self.get_window(*window_id).is_none() {
                    anyhow::bail!("window {} not found", window_id);
                }
            }
            TabDest::Window {
                window_id: None, ..
            } => {}
        }

        if let Some(window_id) = domain.move_tab(tab_id, dest.clone()).await? {
            return Ok(window_id);
        }
        self.move_tab_here(&tab, dest)
    }

    /// `move_tab` done on this mux's own tabs and windows.
    fn move_tab_here(&self, tab: &Arc<Tab>, dest: TabDest) -> anyhow::Result<WindowId> {
        let tab_id = tab.tab_id();
        let src_window_id = self
            .window_containing_tab(tab_id)
            .ok_or_else(|| anyhow!("tab {} is in no window", tab_id))?;
        match dest {
            TabDest::Window {
                window_id: Some(window_id),
                index,
                ..
            } if window_id == src_window_id => {
                let mut window = self
                    .get_window_mut(window_id)
                    .ok_or_else(|| anyhow!("window {} not found", window_id))?;
                let from = window
                    .idx_by_id(tab_id)
                    .ok_or_else(|| anyhow!("tab {} vanished from window {}", tab_id, window_id))?;
                let to = if index > from { index - 1 } else { index };
                let to = to.min(window.len().saturating_sub(1));
                window.move_tab(from, to);
                window.save_and_then_set_active(to);
                Ok(window_id)
            }
            TabDest::Window {
                window_id,
                index,
                workspace,
            } => {
                let window_builder;
                let window_id = match window_id {
                    Some(window_id) => window_id,
                    None => {
                        window_builder = self.new_empty_window(workspace, None);
                        *window_builder
                    }
                };
                // Every tab of a window has the size of the window.
                let size = self
                    .get_window(window_id)
                    .and_then(|window| window.get_active().map(|active| active.get_size()));
                if let Some(mut src_window) = self.get_window_mut(src_window_id) {
                    src_window.remove_by_id(tab_id);
                }
                if let Some(size) = size {
                    if size != tab.get_size() {
                        tab.resize(size);
                    }
                }
                {
                    let mut window = self
                        .get_window_mut(window_id)
                        .ok_or_else(|| anyhow!("window {} not found", window_id))?;
                    let index = index.min(window.len());
                    window.insert(index, tab);
                    window.save_and_then_set_active(index);
                }
                self.recompute_pane_count();
                self.notify(MuxNotification::TabAddedToWindow { tab_id, window_id });
                self.prune_dead_windows();
                Ok(window_id)
            }
            TabDest::Split { pane_id, request } => {
                let (target_tab, target_window_id) = self.tab_and_window_of(pane_id)?;
                let tree = tab
                    .take_tree()
                    .ok_or_else(|| anyhow!("tab {} has no panes", tab_id))?;
                if let Err((err, tree)) = target_tab.graft(pane_id, request, tree) {
                    tab.restore_tree(tree);
                    return Err(err);
                }
                self.finish_merging_tab(tab_id, target_window_id, target_tab.tab_id());
                Ok(target_window_id)
            }
            TabDest::Stack { pane_id, index } => {
                let (target_tab, target_window_id) = self.tab_and_window_of(pane_id)?;
                let tree = tab
                    .take_tree()
                    .ok_or_else(|| anyhow!("tab {} has no panes", tab_id))?;
                let show = match tree.active_pane() {
                    Some(pane) => pane.pane_id(),
                    None => {
                        tab.restore_tree(tree);
                        anyhow::bail!("tab {} has no active pane", tab_id);
                    }
                };
                if let Err(err) =
                    target_tab.add_panes_to_stack(pane_id, Some(index), tree.panes(), show)
                {
                    tab.restore_tree(tree);
                    // Some of them may already have been sized for the
                    // stack they did not join.
                    tab.resize(tab.get_size());
                    return Err(err);
                }
                self.finish_merging_tab(tab_id, target_window_id, target_tab.tab_id());
                Ok(target_window_id)
            }
        }
    }

    /// The tab that holds `pane_id`: `hint` if it still does, else whichever
    /// does now. A client names the tab it last saw a pane in, which is
    /// stale once the pane has moved, for instance after another client
    /// dragged it elsewhere.
    pub fn tab_holding_pane(&self, pane_id: PaneId, hint: TabId) -> Option<Arc<Tab>> {
        if let Some(tab) = self.get_tab(hint) {
            if tab.contains_pane(pane_id) {
                return Some(tab);
            }
        }
        let (_, _, tab_id) = self.resolve_pane_id(pane_id)?;
        self.get_tab(tab_id)
    }

    fn tab_and_window_of(&self, pane_id: PaneId) -> anyhow::Result<(Arc<Tab>, WindowId)> {
        let (_, window_id, tab_id) = self
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow!("pane_id {} invalid", pane_id))?;
        let tab = self
            .get_tab(tab_id)
            .ok_or_else(|| anyhow!("tab {} not found", tab_id))?;
        Ok((tab, window_id))
    }

    /// After every pane of tab `tab_id` went into `target_tab_id`: drops the
    /// emptied tab, which kills nothing as it holds no panes, and shows the
    /// target.
    fn finish_merging_tab(&self, tab_id: TabId, target_window_id: WindowId, target_tab_id: TabId) {
        self.remove_tab(tab_id);
        self.activate_tab_in_window(target_window_id, target_tab_id);
    }

    pub async fn move_pane_to_new_tab(
        &self,
        pane_id: PaneId,
        window_id: Option<WindowId>,
        workspace_for_new_window: Option<String>,
        index: Option<usize>,
    ) -> anyhow::Result<(Arc<Tab>, WindowId)> {
        let (domain_id, _src_window, src_tab) = self
            .resolve_pane_id(pane_id)
            .ok_or_else(|| anyhow::anyhow!("pane {} not found", pane_id))?;

        let domain = self
            .get_domain(domain_id)
            .ok_or_else(|| anyhow::anyhow!("domain {domain_id} of pane {pane_id} not found"))?;

        if let Some((tab, window_id)) = domain
            .move_pane_to_new_tab(pane_id, window_id, workspace_for_new_window.clone(), index)
            .await?
        {
            return Ok((tab, window_id));
        }

        let src_tab = match self.get_tab(src_tab) {
            Some(t) => t,
            None => anyhow::bail!("Invalid tab id {}", src_tab),
        };

        let window_builder;
        let (window_id, size) = if let Some(window_id) = window_id {
            let window = self
                .get_window_mut(window_id)
                .ok_or_else(|| anyhow!("window_id {} not found on this server", window_id))?;
            match window.get_active() {
                // A window kept deliberately empty is a legitimate destination;
                // it just has no tab to take a size from, so the pane keeps the
                // one it already had.
                None => (window_id, src_tab.get_size()),
                Some(tab) => (window_id, tab.get_size()),
            }
        } else {
            window_builder = self.new_empty_window(workspace_for_new_window, None);
            (*window_builder, src_tab.get_size())
        };

        let pane = src_tab
            .remove_pane(pane_id)
            .ok_or_else(|| anyhow::anyhow!("pane {} wasn't in its containing tab!?", pane_id))?;

        // Size it as a member, so it doesn't cover the strip row. With
        // header rows assign_pane does that itself; resizing first as well
        // would resize the pane twice to the same size.
        let header_rows = src_tab.header_rows();
        let tab = Arc::new(Tab::with_header_rows(&size, header_rows));
        if header_rows == 0 {
            pane.resize(member_size(&size, header_rows))?;
        }
        tab.assign_pane(&pane);
        self.add_tab_and_active_pane(&tab)?;
        self.add_tab_to_window_at(&tab, window_id, index)?;

        if src_tab.is_dead() {
            self.remove_tab(src_tab.tab_id());
        }

        Ok((tab, window_id))
    }

    /// Makes every pane of tab `tab_id`, hidden stack members included, a
    /// tab of its own in the same window, in `Tab::iter_all_panes` order
    /// where the tab was. The tab itself keeps its active pane, so the
    /// window's active tab stays the one it was. Each pane is resized once,
    /// to the tab's size. A tab with a single pane is left alone.
    pub async fn move_panes_to_new_tabs(&self, tab_id: TabId) -> anyhow::Result<()> {
        let tab = self
            .get_tab(tab_id)
            .ok_or_else(|| anyhow!("tab {} not found", tab_id))?;
        let keep = tab
            .get_active_pane()
            .ok_or_else(|| anyhow!("tab {} has no active pane", tab_id))?;
        let domain = self.get_domain(keep.domain_id()).ok_or_else(|| {
            anyhow!(
                "domain {} of pane {} not found",
                keep.domain_id(),
                keep.pane_id()
            )
        })?;
        if domain.move_panes_to_new_tabs(tab_id).await? {
            return Ok(());
        }

        let window_id = self
            .window_containing_tab(tab_id)
            .ok_or_else(|| anyhow!("tab {} is in no window", tab_id))?;
        let (tab_idx, active_tab_id) = {
            let window = self
                .get_window(window_id)
                .ok_or_else(|| anyhow!("window {} not found", window_id))?;
            let tab_idx = window
                .idx_by_id(tab_id)
                .ok_or_else(|| anyhow!("tab {} is not in window {}", tab_id, window_id))?;
            (tab_idx, window.get_active().map(|tab| tab.tab_id()))
        };

        let all = tab.break_up(keep.pane_id())?;
        let size = tab.get_size();
        let header_rows = tab.header_rows();
        let member = member_size(&size, header_rows);
        for (i, pane) in all.iter().enumerate() {
            if pane.pane_id() == keep.pane_id() {
                continue;
            }
            // With header rows assign_pane sizes the pane as a member itself.
            // The pane has already left the tab, so a refusal can only keep
            // its old size, as in move_pane_to_stack.
            if header_rows == 0 {
                if let Err(err) = pane.resize(member) {
                    log::error!(
                        "move_panes_to_new_tabs: resizing pane {}: {:#}",
                        pane.pane_id(),
                        err
                    );
                }
            }
            let new_tab = Arc::new(Tab::with_header_rows(&size, header_rows));
            new_tab.assign_pane(pane);
            self.add_tab_and_active_pane(&new_tab)?;
            // Pane i goes to tab_idx + i: those before the kept pane push
            // the tab right, those after it follow it.
            self.add_tab_to_window_at(&new_tab, window_id, Some(tab_idx + i))?;
        }

        // Inserting tabs before the active one shifted its index.
        if let Some(active_tab_id) = active_tab_id {
            if let Some(mut window) = self.get_window_mut(window_id) {
                if let Some(idx) = window.idx_by_id(active_tab_id) {
                    window.set_active_without_saving(idx);
                }
            }
        }
        Ok(())
    }

    /// Gives every tab of a domain that lays its tabs out here (see
    /// `Domain::header_rows_follow_config`) `rows` header rows, as far as
    /// `Tab::set_header_rows` allows; for when `enable_pane_tab_bar`
    /// changes. Returns how many tabs changed.
    pub fn set_header_rows_of_tabs(&self, rows: usize) -> usize {
        let tabs: Vec<Arc<Tab>> = self.tabs.read().values().cloned().collect();
        let mut changed = 0;
        for tab in tabs {
            let follows = tab
                .get_active_pane()
                .and_then(|pane| self.get_domain(pane.domain_id()))
                .map_or(false, |domain| domain.header_rows_follow_config());
            if follows && tab.set_header_rows(rows) {
                changed += 1;
            }
        }
        if changed > 0 {
            log::info!("{} tab(s) now have {} header row(s)", changed, rows);
        }
        changed
    }

    pub async fn spawn_tab_or_window(
        &self,
        window_id: Option<WindowId>,
        domain: SpawnTabDomain,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
        size: TerminalSize,
        current_pane_id: Option<PaneId>,
        workspace_for_new_window: String,
        window_position: Option<GuiPosition>,
    ) -> anyhow::Result<(Arc<Tab>, Arc<dyn Pane>, WindowId)> {
        let domain = self
            .resolve_spawn_tab_domain(current_pane_id, &domain)
            .context("resolve_spawn_tab_domain")?;

        let window_builder;
        let term_config;

        let (window_id, size) = if let Some(window_id) = window_id {
            let window = self
                .get_window_mut(window_id)
                .ok_or_else(|| anyhow!("window_id {} not found on this server", window_id))?;
            match window.get_active() {
                Some(tab) => {
                    let pane = tab.get_active_pane().ok_or_else(|| {
                        anyhow!("active tab in window {} has no panes", window_id)
                    })?;
                    term_config = pane.get_config();
                    (window_id, tab.get_size())
                }
                None => {
                    // A window kept deliberately empty is a legitimate target:
                    // it is exactly what the user is looking at when they pick
                    // their first session out of the sidebar. Before empty
                    // windows could survive, reaching here meant something was
                    // wrong; now it is the ordinary way in.
                    //
                    // There is no tab to inherit a size or a config from, so
                    // take the size the caller worked out from the window.
                    term_config = None;
                    (window_id, size)
                }
            }
        } else {
            term_config = None;
            window_builder = self.new_empty_window(Some(workspace_for_new_window), window_position);
            (*window_builder, size)
        };

        if domain.state() == DomainState::Detached {
            domain.attach(Some(window_id)).await?;
        }

        let cwd = self.resolve_cwd(
            command_dir,
            match current_pane_id {
                Some(id) => {
                    // Only use the cwd from the current pane if the domain
                    // is the same as the one we are spawning into
                    let (current_domain_id, _, _) = self
                        .resolve_pane_id(id)
                        .ok_or_else(|| anyhow!("pane_id {} invalid", id))?;
                    if current_domain_id == domain.domain_id() {
                        self.get_pane(id)
                    } else {
                        None
                    }
                }
                None => None,
            },
            domain.domain_id(),
            CachePolicy::FetchImmediate,
        );

        let tab = domain
            .spawn(size, command.clone(), cwd.clone(), window_id)
            .await
            .with_context(|| {
                format!(
                    "Spawning in domain `{}`: {size:?} command={command:?} cwd={cwd:?}",
                    domain.domain_name()
                )
            })?;

        let pane = tab
            .get_active_pane()
            .ok_or_else(|| anyhow!("missing active pane on tab!?"))?;

        if let Some(config) = term_config {
            pane.set_config(config);
        }

        // FIXME: clipboard?

        let mut window = self
            .get_window_mut(window_id)
            .ok_or_else(|| anyhow!("no such window!?"))?;
        if let Some(idx) = window.idx_by_id(tab.tab_id()) {
            window.save_and_then_set_active(idx);
        }

        Ok((tab, pane, window_id))
    }
}

pub struct IdentityHolder {
    prior: Option<Arc<ClientId>>,
}

impl Drop for IdentityHolder {
    fn drop(&mut self) {
        if let Some(mux) = Mux::try_get() {
            mux.replace_identity(self.prior.take());
        }
    }
}

#[derive(Debug, Error)]
#[allow(dead_code)]
pub enum SessionTerminated {
    #[error("Process exited: {:?}", status)]
    ProcessStatus { status: ExitStatus },
    #[error("Error: {:?}", err)]
    Error { err: Error },
    #[error("Window Closed")]
    WindowClosed,
}

pub(crate) fn terminal_size_to_pty_size(size: TerminalSize) -> anyhow::Result<PtySize> {
    Ok(PtySize {
        rows: size.rows.try_into()?,
        cols: size.cols.try_into()?,
        pixel_height: size.pixel_height.try_into()?,
        pixel_width: size.pixel_width.try_into()?,
    })
}

struct MuxClipboard {
    pane_id: PaneId,
}

impl Clipboard for MuxClipboard {
    fn set_contents(
        &self,
        selection: ClipboardSelection,
        clipboard: Option<String>,
    ) -> anyhow::Result<()> {
        let mux =
            Mux::try_get().ok_or_else(|| anyhow::anyhow!("MuxClipboard::set_contents: no Mux?"))?;
        mux.notify(MuxNotification::AssignClipboard {
            pane_id: self.pane_id,
            selection,
            clipboard,
        });
        Ok(())
    }
}

struct MuxDownloader {}

impl wezterm_term::DownloadHandler for MuxDownloader {
    fn save_to_downloads(&self, name: Option<String>, data: Vec<u8>) {
        if let Some(mux) = Mux::try_get() {
            mux.notify(MuxNotification::SaveToDownloads {
                name,
                data: Arc::new(data),
            });
        }
    }
}

/// Both panes of a move must belong to one domain: a pane cannot leave the
/// domain that runs it.
fn same_domain_or_err(a: (PaneId, DomainId), b: (PaneId, DomainId)) -> anyhow::Result<()> {
    if a.1 != b.1 {
        anyhow::bail!(
            "pane {} is in domain {} and pane {} in domain {}",
            a.0,
            a.1,
            b.0,
            b.1
        );
    }
    Ok(())
}

/// The one domain all panes of `tab` belong to.
fn sole_domain_of(tab: &Tab) -> anyhow::Result<DomainId> {
    let mut domains: Vec<DomainId> = tab
        .iter_all_panes()
        .iter()
        .map(|pane| pane.domain_id())
        .collect();
    domains.sort_unstable();
    domains.dedup();
    match domains.as_slice() {
        [domain] => Ok(*domain),
        [] => anyhow::bail!("tab {} has no panes", tab.tab_id()),
        _ => anyhow::bail!("tab {} holds panes of several domains", tab.tab_id()),
    }
}

#[cfg(test)]
mod feishu_test {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    /// A Mux plus a count of the PaneFeishuChanged notifications it has emitted.
    fn counting_mux() -> (Mux, Arc<AtomicUsize>) {
        let mux = Mux::new(None);
        let count = Arc::new(AtomicUsize::new(0));
        let c = Arc::clone(&count);
        mux.subscribe(move |n| {
            if matches!(n, MuxNotification::PaneFeishuChanged { .. }) {
                c.fetch_add(1, Ordering::SeqCst);
            }
            true
        });
        (mux, count)
    }

    #[test]
    fn panes_start_unsubscribed() {
        let mux = Mux::new(None);
        assert!(!mux.pane_has_feishu(1));
        assert_eq!(mux.feishu_pane_count(), 0);
    }

    #[test]
    fn a_repeated_subscription_is_reported_once() {
        let (mux, count) = counting_mux();
        mux.set_pane_feishu(1, true);
        mux.set_pane_feishu(1, true);
        assert!(mux.pane_has_feishu(1));
        assert_eq!(
            count.load(Ordering::SeqCst),
            1,
            "the service manager starts and stops the Feishu process on these;              reporting an unchanged state would make it thrash"
        );
    }

    #[test]
    fn unsubscribing_what_was_never_subscribed_says_nothing() {
        let (mux, count) = counting_mux();
        mux.set_pane_feishu(7, false);
        assert_eq!(count.load(Ordering::SeqCst), 0);
        assert_eq!(mux.feishu_pane_count(), 0);
    }

    #[test]
    fn the_count_follows_distinct_panes() {
        let mux = Mux::new(None);
        mux.set_pane_feishu(1, true);
        mux.set_pane_feishu(2, true);
        mux.set_pane_feishu(1, true);
        assert_eq!(
            mux.feishu_pane_count(),
            2,
            "the same pane asked for twice is still one pane"
        );
        mux.set_pane_feishu(1, false);
        assert_eq!(mux.feishu_pane_count(), 1);
    }

    #[test]
    fn turning_it_off_is_reported_too() {
        let (mux, count) = counting_mux();
        mux.set_pane_feishu(3, true);
        mux.set_pane_feishu(3, false);
        assert_eq!(count.load(Ordering::SeqCst), 2);
        assert!(!mux.pane_has_feishu(3));
    }
}

#[cfg(test)]
mod same_domain_test {
    use super::*;

    #[test]
    fn same_domain_or_err_rejects_cross_domain() {
        assert!(same_domain_or_err((1, 7), (2, 7)).is_ok());
        let err = same_domain_or_err((1, 7), (2, 8)).unwrap_err();
        assert!(err
            .to_string()
            .contains("pane 1 is in domain 7 and pane 2 in domain 8"));
    }
}

#[cfg(test)]
mod wait_readable_test {
    use super::*;
    use std::io::Write;

    fn readable(fd: &FileDescriptor) -> [pollfd; 1] {
        [pollfd {
            fd: fd.as_socket_descriptor(),
            events: POLLIN,
            revents: 0,
        }]
    }

    #[test]
    fn waits_out_the_delay_when_nothing_comes() {
        let (_tx, rx) = socketpair().unwrap();
        let start = Instant::now();
        assert!(!wait_readable(&mut readable(&rx), Duration::from_millis(5)));
        assert!(start.elapsed() >= Duration::from_millis(5));
    }

    #[test]
    fn returns_at_once_when_data_is_there_or_arrives() {
        let (mut tx, rx) = socketpair().unwrap();
        tx.write_all(b"x").unwrap();
        assert!(wait_readable(&mut readable(&rx), Duration::from_secs(10)));

        let (mut tx, rx) = socketpair().unwrap();
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(2));
            tx.write_all(b"x").unwrap();
            tx
        });
        let start = Instant::now();
        assert!(wait_readable(&mut readable(&rx), Duration::from_secs(10)));
        assert!(start.elapsed() < Duration::from_secs(5));
        drop(writer.join());
    }
}
