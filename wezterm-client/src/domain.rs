use crate::client::Client;
use crate::pane::ClientPane;
use anyhow::{anyhow, bail};
use async_trait::async_trait;
use codec::{DecodedPdu, ListPanesResponse, MoveTab, SpawnV2, SplitPane};
use config::keyassignment::SpawnTabDomain;
use config::{SshDomain, TlsDomainClient, UnixDomain};
use mux::connui::{ConnectionUI, ConnectionUIParams};
use mux::domain::{alloc_domain_id, Domain, DomainId, DomainState, SplitSource};
use mux::pane::{Pane, PaneId};
use mux::tab::{
    configured_header_rows, member_size, SplitRequest, Tab, TabDest, TabId, MAX_HEADER_ROWS,
};
use mux::window::WindowId;
use mux::{Mux, MuxNotification};
use portable_pty::CommandBuilder;
use promise::spawn::spawn_into_new_thread;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use wezterm_term::TerminalSize;

pub struct ClientInner {
    pub client: Client,
    pub local_domain_id: DomainId,
    pub local_echo_threshold_ms: Option<u64>,
    pub overlay_lag_indicator: bool,
    remote_to_local_window: Mutex<HashMap<WindowId, WindowId>>,
    remote_to_local_tab: Mutex<HashMap<TabId, TabId>>,
    remote_to_local_pane: Mutex<HashMap<PaneId, PaneId>>,
    pub focused_remote_pane_id: Mutex<Option<PaneId>>,
    resync: Mutex<ResyncState>,
}

/// The client a domain is attached through, and the pushes for panes that
/// came in before it was.
///
/// The server pushes a pane's changes to a client as soon as it connects,
/// while the client is still fetching the pane list it would route them by.
/// A push dropped then is lost for good: the server counts it as delivered
/// and sends nothing more until the pane changes again, which for an idle
/// terminal is never. The pane was left at seqno 0, so every line it fetched
/// looked newer than that and was fetched again on every frame, keeping a
/// core busy for as long as the terminal stayed idle.
///
/// Both live under one lock, so a push is either kept here or routed after
/// the client is set; never neither.
struct Attachment<T> {
    client: Option<T>,
    early: Vec<(PaneId, DecodedPdu)>,
}

impl<T> Default for Attachment<T> {
    fn default() -> Self {
        Self {
            client: None,
            early: vec![],
        }
    }
}

impl<T: Clone> Attachment<T> {
    fn client(&self) -> Option<T> {
        self.client.clone()
    }

    /// Keeps a push that came in with no client to route it by; gives it
    /// back if there is one.
    fn keep_early(&mut self, pane_id: PaneId, decoded: DecodedPdu) -> Option<DecodedPdu> {
        if self.client.is_some() {
            return Some(decoded);
        }
        self.early.push((pane_id, decoded));
        None
    }

    /// Sets the client and hands over the pushes kept until now, oldest
    /// first.
    fn attach(&mut self, client: T) -> Vec<(PaneId, DecodedPdu)> {
        self.client = Some(client);
        std::mem::take(&mut self.early)
    }

    /// Drops the client, and any push still kept from its connection.
    fn detach(&mut self) {
        self.client = None;
        self.early.clear();
    }
}

/// Bookkeeping for `ClientInner::request_resync`.
#[derive(Default)]
struct ResyncState {
    /// Bumped by every request; a request is covered by a pane list fetched
    /// after it was made.
    requested: u64,
    /// The highest request covered by a pane list that has been processed.
    done: u64,
    /// A fetch is scheduled or under way; new requests wait for it to pick
    /// them up instead of starting another.
    active: bool,
    /// Who to tell, and of which request, once it is covered.
    waiters: Vec<(u64, ResyncWaiter)>,
}

type ResyncWaiter = futures::channel::oneshot::Sender<Result<(), String>>;

impl ResyncState {
    /// Records a request; true if the caller must start the fetch loop.
    fn request(&mut self, waiter: ResyncWaiter) -> bool {
        self.requested += 1;
        self.waiters.push((self.requested, waiter));
        !std::mem::replace(&mut self.active, true)
    }

    /// The request the next fetch covers, or None, ending the loop, if
    /// every request is covered.
    fn next_target(&mut self) -> Option<u64> {
        if self.done >= self.requested {
            self.active = false;
            None
        } else {
            Some(self.requested)
        }
    }

    /// Marks a fetch covering `target` as applied and returns the waiters
    /// it covers.
    fn finish(&mut self, target: u64) -> Vec<ResyncWaiter> {
        self.done = target;
        let (covered, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.waiters)
            .into_iter()
            .partition(|(request, _)| *request <= target);
        self.waiters = waiting;
        covered.into_iter().map(|(_, waiter)| waiter).collect()
    }
}

impl ClientInner {
    /// Asks for the server's pane list to be fetched and applied, and
    /// returns a receiver for the outcome.
    ///
    /// Requests are coalesced. The fetch starts on a later turn of the main
    /// thread, so every request made before then shares it; requests made
    /// while it is under way share the next one. The server sends the
    /// notification for a change it made (TabResized, TabAddedToWindow)
    /// before its answer to the request that caused it, so the resync that
    /// notification asks for and the one the requester asks for on getting
    /// the answer are one fetch rather than two.
    fn request_resync(self: &Arc<Self>) -> futures::channel::oneshot::Receiver<Result<(), String>> {
        let (tx, rx) = futures::channel::oneshot::channel();
        if self.resync.lock().unwrap().request(tx) {
            let inner = Arc::clone(self);
            promise::spawn::spawn_into_main_thread(async move { inner.run_resyncs().await })
                .detach();
        }
        rx
    }

    async fn run_resyncs(self: Arc<Self>) {
        loop {
            let target = match self.resync.lock().unwrap().next_target() {
                Some(target) => target,
                None => return,
            };
            log::trace!("resync: fetching the pane list for request {}", target);
            let result = match self.client.list_panes().await {
                Ok(panes) => ClientDomain::process_pane_list(Arc::clone(&self), panes, None)
                    .map_err(|err| format!("{:#}", err)),
                Err(err) => Err(format!("{:#}", err)),
            };
            let covered = self.resync.lock().unwrap().finish(target);
            for waiter in covered {
                waiter.send(result.clone()).ok();
            }
        }
    }

    fn remote_to_local_window(&self, remote_window_id: WindowId) -> Option<WindowId> {
        let map = self.remote_to_local_window.lock().unwrap();
        map.get(&remote_window_id).cloned()
    }

    pub(crate) fn expire_stale_mappings(&self) {
        let mux = Mux::get();

        self.remote_to_local_pane
            .lock()
            .unwrap()
            .retain(|_remote_pane_id, local_pane_id| mux.get_pane(*local_pane_id).is_some());

        self.remote_to_local_tab
            .lock()
            .unwrap()
            .retain(
                |remote_tab_id, local_tab_id| match mux.get_tab(*local_tab_id) {
                    Some(tab) => {
                        for pane in tab.iter_all_panes() {
                            if pane.domain_id() == self.local_domain_id {
                                return true;
                            }
                        }
                        log::trace!(
                            "expire_stale_mappings: domain: {}. will remove \
                            {remote_tab_id} -> {local_tab_id} tab mapping \
                            because tab contains no panes from this domain",
                            self.local_domain_id,
                        );
                        false
                    }
                    None => false,
                },
            );

        self.remote_to_local_window
            .lock()
            .unwrap()
            .retain(
                |_remote_window_id, local_window_id| match mux.get_window(*local_window_id) {
                    Some(w) => {
                        for tab in w.iter() {
                            for pane in tab.iter_all_panes() {
                                if pane.domain_id() == self.local_domain_id {
                                    return true;
                                }
                            }
                        }
                        false
                    }
                    None => false,
                },
            );
    }

    fn record_remote_to_local_window_mapping(
        &self,
        remote_window_id: WindowId,
        local_window_id: WindowId,
    ) {
        let mut map = self.remote_to_local_window.lock().unwrap();
        map.insert(remote_window_id, local_window_id);
        log::trace!(
            "record_remote_to_local_window_mapping: {} -> {}",
            remote_window_id,
            local_window_id
        );
    }

    fn local_to_remote_tab(&self, local_tab_id: TabId) -> Option<TabId> {
        let map = self.remote_to_local_tab.lock().unwrap();
        for (remote, local) in map.iter() {
            if *local == local_tab_id {
                return Some(*remote);
            }
        }
        None
    }

    fn local_to_remote_window(&self, local_window_id: WindowId) -> Option<WindowId> {
        let map = self.remote_to_local_window.lock().unwrap();
        for (remote, local) in map.iter() {
            if *local == local_window_id {
                return Some(*remote);
            }
        }
        None
    }

    pub fn remote_to_local_pane_id(&self, remote_pane_id: PaneId) -> Option<TabId> {
        let mut pane_map = self.remote_to_local_pane.lock().unwrap();

        if let Some(id) = pane_map.get(&remote_pane_id) {
            return Some(*id);
        }

        let mux = Mux::get();

        for pane in mux.iter_panes() {
            if pane.domain_id() != self.local_domain_id {
                continue;
            }
            if let Some(pane) = pane.downcast_ref::<ClientPane>() {
                if pane.remote_pane_id() == remote_pane_id {
                    let local_pane_id = pane.pane_id();
                    pane_map.insert(remote_pane_id, local_pane_id);
                    return Some(local_pane_id);
                }
            }
        }
        None
    }
    pub fn remove_old_pane_mapping(&self, remote_pane_id: PaneId) {
        let mut pane_map = self.remote_to_local_pane.lock().unwrap();
        pane_map.remove(&remote_pane_id);
    }

    pub fn remove_old_tab_mapping(&self, remote_tab_id: TabId) {
        let mut tab_map = self.remote_to_local_tab.lock().unwrap();
        let old = tab_map.remove(&remote_tab_id);
        log::trace!("remove_old_tab_mapping: {remote_tab_id} -> {old:?}");
    }

    fn record_remote_to_local_tab_mapping(&self, remote_tab_id: TabId, local_tab_id: TabId) {
        let mut map = self.remote_to_local_tab.lock().unwrap();
        let prior = map.insert(remote_tab_id, local_tab_id);
        log::trace!(
            "record_remote_to_local_tab_mapping: {} -> {} \
             (prior={prior:?}, domain={})",
            remote_tab_id,
            local_tab_id,
            self.local_domain_id,
        );
    }

    pub fn remote_to_local_tab_id(&self, remote_tab_id: TabId) -> Option<TabId> {
        let map = self.remote_to_local_tab.lock().unwrap();
        map.get(&remote_tab_id).copied()
    }

    pub fn is_local(&self) -> bool {
        self.client.is_local
    }
}

#[derive(Clone, Debug)]
pub enum ClientDomainConfig {
    Unix(UnixDomain),
    Tls(TlsDomainClient),
    Ssh(SshDomain),
}

impl ClientDomainConfig {
    pub fn name(&self) -> &str {
        match self {
            ClientDomainConfig::Unix(unix) => &unix.name,
            ClientDomainConfig::Tls(tls) => &tls.name,
            ClientDomainConfig::Ssh(ssh) => &ssh.name,
        }
    }

    pub fn local_echo_threshold_ms(&self) -> Option<u64> {
        match self {
            ClientDomainConfig::Unix(unix) => unix.local_echo_threshold_ms,
            ClientDomainConfig::Tls(tls) => tls.local_echo_threshold_ms,
            ClientDomainConfig::Ssh(ssh) => ssh.local_echo_threshold_ms,
        }
    }

    pub fn overlay_lag_indicator(&self) -> bool {
        match self {
            ClientDomainConfig::Unix(unix) => unix.overlay_lag_indicator,
            ClientDomainConfig::Tls(tls) => tls.overlay_lag_indicator,
            ClientDomainConfig::Ssh(ssh) => ssh.overlay_lag_indicator,
        }
    }

    pub fn label(&self) -> String {
        match self {
            ClientDomainConfig::Unix(unix) => format!("unix mux {}", unix.socket_path().display()),
            ClientDomainConfig::Tls(tls) => format!("TLS mux {}", tls.remote_address),
            ClientDomainConfig::Ssh(ssh) => {
                if let Some(user) = &ssh.username {
                    format!("SSH mux {}@{}", user, ssh.remote_address)
                } else {
                    format!("SSH mux {}", ssh.remote_address)
                }
            }
        }
    }

    pub fn connect_automatically(&self) -> bool {
        match self {
            ClientDomainConfig::Unix(unix) => unix.connect_automatically,
            ClientDomainConfig::Tls(tls) => tls.connect_automatically,
            ClientDomainConfig::Ssh(ssh) => ssh.connect_automatically,
        }
    }
}

impl ClientInner {
    pub fn new(
        local_domain_id: DomainId,
        client: Client,
        local_echo_threshold_ms: Option<u64>,
        overlay_lag_indicator: bool,
    ) -> Self {
        Self {
            client,
            local_domain_id,
            local_echo_threshold_ms,
            overlay_lag_indicator,
            remote_to_local_window: Mutex::new(HashMap::new()),
            remote_to_local_tab: Mutex::new(HashMap::new()),
            remote_to_local_pane: Mutex::new(HashMap::new()),
            focused_remote_pane_id: Mutex::new(None),
            resync: Mutex::new(ResyncState::default()),
        }
    }
}

pub struct ClientDomain {
    config: ClientDomainConfig,
    label: String,
    inner: Mutex<Attachment<Arc<ClientInner>>>,
    local_domain_id: DomainId,
}

async fn update_remote_workspace(
    local_domain_id: DomainId,
    pdu: codec::SetWindowWorkspace,
) -> anyhow::Result<()> {
    let inner = ClientDomain::get_client_inner_for_domain(local_domain_id)?;
    inner.client.set_window_workspace(pdu).await?;
    Ok(())
}

fn mux_notify_client_domain(local_domain_id: DomainId, notif: MuxNotification) -> bool {
    let mux = Mux::get();
    let domain = match mux.get_domain(local_domain_id) {
        Some(domain) => domain,
        None => return false,
    };
    let client_domain = match domain.downcast_ref::<ClientDomain>() {
        Some(c) => c,
        None => return false,
    };

    match notif {
        MuxNotification::ActiveWorkspaceChanged(_client_id) => {
            // TODO: advice remote host of interesting workspaces
        }
        MuxNotification::WorkspaceRenamed {
            old_workspace,
            new_workspace,
        } => {
            if let Some(inner) = client_domain.inner() {
                let workspaces = Mux::get().iter_workspaces();
                if workspaces.contains(&old_workspace) {
                    promise::spawn::spawn(async move {
                        inner
                            .client
                            .rename_workspace(codec::RenameWorkspace {
                                old_workspace,
                                new_workspace,
                            })
                            .await
                    })
                    .detach();
                }
            }
        }
        MuxNotification::WindowWorkspaceChanged(window_id) => {
            // Mux::get_window() may trigger a borrow error if called
            // immediately; defer the bulk of this work.
            // <https://github.com/wezterm/wezterm/issues/2638>
            promise::spawn::spawn_into_main_thread(async move {
                let mux = Mux::get();
                let domain = match mux.get_domain(local_domain_id) {
                    Some(domain) => domain,
                    None => return,
                };
                let domain = match domain.downcast_ref::<ClientDomain>() {
                    Some(domain) => domain,
                    None => return,
                };
                if let Some(remote_window_id) = domain.local_to_remote_window_id(window_id) {
                    if let Some(workspace) = mux
                        .get_window(window_id)
                        .map(|w| w.get_workspace().to_string())
                    {
                        promise::spawn::spawn_into_main_thread(async move {
                            let request = codec::SetWindowWorkspace {
                                window_id: remote_window_id,
                                workspace,
                            };
                            let _ = update_remote_workspace(local_domain_id, request).await;
                        })
                        .detach();
                    }
                } else {
                    log::debug!(
                        "local window id {window_id} has no known remote window \
                        id while reconciling a local WindowWorkspaceChanged event"
                    );
                }
            })
            .detach();
        }
        MuxNotification::WindowTabsReordered(window_id) => {
            // Sent while the window is still borrowed for the reorder, so
            // reading it has to wait, as with WindowWorkspaceChanged above.
            promise::spawn::spawn_into_main_thread(async move {
                let (inner, request) = {
                    let mux = Mux::get();
                    let domain = match mux.get_domain(local_domain_id) {
                        Some(domain) => domain,
                        None => return,
                    };
                    let domain = match domain.downcast_ref::<ClientDomain>() {
                        Some(domain) => domain,
                        None => return,
                    };
                    let (remote_window_id, inner) =
                        match (domain.local_to_remote_window_id(window_id), domain.inner()) {
                            (Some(remote_window_id), Some(inner)) => (remote_window_id, inner),
                            _ => return,
                        };
                    // Only the tabs that came from this server: a local window
                    // can hold tabs from other domains as well.
                    let tab_ids: Vec<TabId> = match mux.get_window(window_id) {
                        Some(window) => window
                            .iter()
                            .filter_map(|tab| domain.local_to_remote_tab_id(tab.tab_id()))
                            .collect(),
                        None => return,
                    };
                    (
                        inner,
                        codec::SetWindowTabOrder {
                            window_id: remote_window_id,
                            tab_ids,
                        },
                    )
                };
                if let Err(err) = inner.client.set_window_tab_order(request).await {
                    log::error!("while sending the new tab order to the server: {err:#}");
                }
            })
            .detach();
        }
        MuxNotification::TabTitleChanged { tab_id, title } => {
            if let Some(remote_tab_id) = client_domain.local_to_remote_tab_id(tab_id) {
                if let Some(inner) = client_domain.inner() {
                    promise::spawn::spawn(async move {
                        inner
                            .client
                            .set_tab_title(codec::TabTitleChanged {
                                tab_id: remote_tab_id,
                                title,
                            })
                            .await
                    })
                    .detach();
                }
            }
        }
        MuxNotification::WindowTitleChanged {
            window_id,
            title: _,
        } => {
            if let Some(remote_window_id) = client_domain.local_to_remote_window_id(window_id) {
                if let Some(inner) = client_domain.inner() {
                    promise::spawn::spawn_into_main_thread(async move {
                        // De-bounce the title propagation.
                        // There is a bit of a race condition with these async
                        // updates that can trigger a cycle of WindowTitleChanged
                        // PDUs being exchanged between client and server if the
                        // title is changed twice in quick succession.
                        // To avoid that, here on the client, we wait a second
                        // and then report the now-current name of the window, rather
                        // than propagating the title encoded in the MuxNotification.
                        smol::Timer::after(std::time::Duration::from_secs(1)).await;
                        if let Some(mux) = Mux::try_get() {
                            let title = mux
                                .get_window(window_id)
                                .map(|win| win.get_title().to_string());
                            if let Some(title) = title {
                                inner
                                    .client
                                    .set_window_title(codec::WindowTitleChanged {
                                        window_id: remote_window_id,
                                        title,
                                    })
                                    .await?;
                            }
                        }
                        anyhow::Result::<()>::Ok(())
                    })
                    .detach();
                }
            }
        }
        _ => {}
    }
    true
}

impl ClientDomain {
    pub fn new(config: ClientDomainConfig) -> Self {
        let local_domain_id = alloc_domain_id();
        let label = config.label();
        Mux::get().subscribe(move |notif| mux_notify_client_domain(local_domain_id, notif));
        Self {
            config,
            label,
            inner: Mutex::new(Attachment::default()),
            local_domain_id,
        }
    }

    fn inner(&self) -> Option<Arc<ClientInner>> {
        self.inner.lock().unwrap().client()
    }

    pub fn connect_automatically(&self) -> bool {
        self.config.connect_automatically()
    }

    pub fn perform_detach(&self) {
        log::info!("detached domain {}", self.local_domain_id);
        self.inner.lock().unwrap().detach();
        let mux = Mux::get();
        mux.domain_was_detached(self.local_domain_id);
    }

    /// Keeps a push for a pane that came in before the domain was attached,
    /// to be handled once it is; gives it back if the domain is attached.
    pub(crate) fn keep_early_push(
        &self,
        pane_id: PaneId,
        decoded: DecodedPdu,
    ) -> Option<DecodedPdu> {
        self.inner.lock().unwrap().keep_early(pane_id, decoded)
    }

    pub fn remote_to_local_pane_id(&self, remote_pane_id: TabId) -> Option<TabId> {
        let inner = self.inner()?;
        inner.remote_to_local_pane_id(remote_pane_id)
    }

    pub fn remote_to_local_window_id(&self, remote_window_id: WindowId) -> Option<WindowId> {
        let inner = self.inner()?;
        inner.remote_to_local_window(remote_window_id)
    }

    pub fn local_to_remote_window_id(&self, local_window_id: WindowId) -> Option<WindowId> {
        let inner = self.inner()?;
        inner.local_to_remote_window(local_window_id)
    }

    pub fn local_to_remote_tab_id(&self, local_tab_id: TabId) -> Option<TabId> {
        let inner = self.inner()?;
        inner.local_to_remote_tab(local_tab_id)
    }

    pub fn get_client_inner_for_domain(domain_id: DomainId) -> anyhow::Result<Arc<ClientInner>> {
        let mux = Mux::get();
        let domain = mux
            .get_domain(domain_id)
            .ok_or_else(|| anyhow!("invalid domain id {}", domain_id))?;
        let domain = domain
            .downcast_ref::<Self>()
            .ok_or_else(|| anyhow!("domain {} is not a ClientDomain", domain_id))?;

        if let Some(inner) = domain.inner() {
            Ok(inner)
        } else {
            bail!("domain has no assigned client");
        }
    }

    /// The reader in the mux may have decided to give up on one or
    /// more tabs at the time that a disconnect was detected, and
    /// it's also possible that another client connected and adjusted
    /// the set of tabs since we were connected, so we need to re-sync.
    pub async fn reattach(domain_id: DomainId, ui: ConnectionUI) -> anyhow::Result<()> {
        let inner = Self::get_client_inner_for_domain(domain_id)?;

        let panes = inner.client.list_panes().await?;
        Self::process_pane_list(inner, panes, None)?;

        ui.close();
        Ok(())
    }

    /// Fetches the server's pane list and applies it. Concurrent calls
    /// share fetches; see `ClientInner::request_resync`.
    pub async fn resync(&self) -> anyhow::Result<()> {
        if let Some(inner) = self.inner() {
            inner
                .request_resync()
                .await
                .map_err(|_| anyhow!("resync was abandoned"))?
                .map_err(|err| anyhow!("{}", err))?;
        }
        Ok(())
    }

    pub fn process_remote_window_title_change(&self, remote_window_id: WindowId, title: String) {
        if let Some(inner) = self.inner() {
            if let Some(local_window_id) = inner.remote_to_local_window(remote_window_id) {
                if let Some(mut window) = Mux::get().get_window_mut(local_window_id) {
                    window.set_title(&title);
                }
            }
        }
    }

    pub fn process_remote_tab_title_change(&self, remote_tab_id: TabId, title: String) {
        if let Some(inner) = self.inner() {
            if let Some(local_tab_id) = inner.remote_to_local_tab_id(remote_tab_id) {
                if let Some(tab) = Mux::get().get_tab(local_tab_id) {
                    tab.set_title(&title);
                }
            }
        }
    }

    /// Apply a subscription change the server told us about.
    ///
    /// The id has to be translated: the server's pane ids and this process's
    /// pane ids are different numbering spaces, and writing the remote one
    /// into the local mux would flip the flag on some unrelated pane -- or on
    /// nothing at all, which is what made the tab bar icon sit there unchanged.
    pub fn process_remote_feishu_change(&self, remote_pane_id: PaneId, enabled: bool) {
        if let Some(inner) = self.inner() {
            if let Some(local_pane_id) = inner.remote_to_local_pane_id(remote_pane_id) {
                Mux::get().set_pane_feishu(local_pane_id, enabled);
            }
        }
    }

    fn process_pane_list(
        inner: Arc<ClientInner>,
        panes: ListPanesResponse,
        mut primary_window_id: Option<WindowId>,
    ) -> anyhow::Result<()> {
        let mux = Mux::get();
        log::debug!(
            "domain {}: ListPanes result {:#?}",
            inner.local_domain_id,
            panes
        );

        // "Mark" the current set of known remote ids, so that we can "Sweep"
        // any unreferenced ids at the bottom, garbage collection style
        let mut remote_windows_to_forget: HashSet<WindowId> = inner
            .remote_to_local_window
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect();
        let mut remote_tabs_to_forget: HashSet<WindowId> = inner
            .remote_to_local_tab
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect();
        let mut remote_panes_to_forget: HashSet<WindowId> = inner
            .remote_to_local_pane
            .lock()
            .unwrap()
            .keys()
            .copied()
            .collect();

        // The remote panes the server has active, one per tab.
        let mut server_active = vec![];
        // This domain's local tabs, each with the local window the server
        // has it in, in the server's order; and the windows that got a tab.
        let mut wanted: Vec<(WindowId, TabId)> = vec![];
        let mut added: HashSet<WindowId> = HashSet::new();

        for (tabroot, tab_title) in panes.tabs.into_iter().zip(panes.tab_titles.iter()) {
            let ids = tabroot.window_and_tab_ids();
            if let Some((remote_window_id, remote_tab_id)) = ids {
                // Still on the server, whatever else happens below.
                remote_windows_to_forget.remove(&remote_window_id);
                remote_tabs_to_forget.remove(&remote_tab_id);
            }
            let root_size = match tabroot.root_size() {
                Some(size) => size,
                None => continue,
            };

            if let Some((remote_window_id, remote_tab_id)) = ids {
                let tab;

                if let Some(tab_id) = inner.remote_to_local_tab_id(remote_tab_id) {
                    match mux.get_tab(tab_id) {
                        Some(t) => tab = t,
                        None => {
                            // We likely decided that we hit EOF on the tab and
                            // removed it from the mux.  Let's add it back, but
                            // with a new id.
                            log::trace!(
                                "we had remote_to_local_tab_id mapping of \
                                 {remote_tab_id} -> {tab_id}, but the local \
                                 tab is not in the mux, make a new tab"
                            );
                            inner.remove_old_tab_mapping(remote_tab_id);
                            tab = Arc::new(Tab::new(&root_size));
                            inner.record_remote_to_local_tab_mapping(remote_tab_id, tab.tab_id());
                            mux.add_tab_no_panes(&tab);
                        }
                    };
                } else {
                    tab = Arc::new(Tab::new(&root_size));
                    mux.add_tab_no_panes(&tab);
                    inner.record_remote_to_local_tab_mapping(remote_tab_id, tab.tab_id());
                }

                tab.set_title(tab_title);

                log::debug!("domain: {} tree: {:#?}", inner.local_domain_id, tabroot);
                let mut workspace = None;
                tab.sync_with_pane_tree(root_size, tabroot, |entry| {
                    workspace.replace(entry.workspace.clone());
                    if entry.is_active_pane {
                        server_active.push(entry.pane_id);
                    }
                    remote_panes_to_forget.remove(&entry.pane_id);
                    if let Some(pane_id) = inner.remote_to_local_pane_id(entry.pane_id) {
                        match mux.get_pane(pane_id) {
                            Some(pane) => {
                                // The pane may have moved to another tab.
                                if let Some(client_pane) = pane.downcast_ref::<ClientPane>() {
                                    client_pane.set_remote_tab_id(entry.tab_id);
                                }
                                pane
                            }
                            None => {
                                // We likely decided that we hit EOF on the tab and
                                // removed it from the mux.  Let's add it back, but
                                // with a new id.
                                inner.remove_old_pane_mapping(entry.pane_id);
                                let pane: Arc<dyn Pane> = Arc::new(ClientPane::new(
                                    &inner,
                                    entry.tab_id,
                                    entry.pane_id,
                                    entry.size,
                                    &entry.title,
                                ));
                                mux.add_pane(&pane).expect("failed to add pane to mux");
                                pane
                            }
                        }
                    } else {
                        let pane: Arc<dyn Pane> = Arc::new(ClientPane::new(
                            &inner,
                            entry.tab_id,
                            entry.pane_id,
                            entry.size,
                            &entry.title,
                        ));
                        log::debug!(
                            "domain: {} attaching to remote pane {:?} -> local pane_id {}",
                            inner.local_domain_id,
                            entry,
                            pane.pane_id()
                        );
                        mux.add_pane(&pane).expect("failed to add pane to mux");
                        pane
                    }
                });

                // The remote tab always keeps the server's header_rows. They
                // follow the server's enable_pane_tab_bar, and a tab keeps its
                // strip while it stacks panes, so a difference from the local
                // setting is expected rather than a fault.
                if tab.header_rows() != configured_header_rows() {
                    log::debug!(
                        "remote tab {} has {} header rows, the local setting {}",
                        remote_tab_id,
                        tab.header_rows(),
                        configured_header_rows()
                    );
                }

                if let Some(local_window_id) = inner.remote_to_local_window(remote_window_id) {
                    let mut window = mux
                        .get_window_mut(local_window_id)
                        .expect("no such window!?");
                    log::debug!(
                        "domain: {} adding tab to existing local window {}",
                        inner.local_domain_id,
                        local_window_id
                    );
                    if window.idx_by_id(tab.tab_id()).is_none() {
                        window.push(&tab);
                        added.insert(local_window_id);
                    }
                    wanted.push((local_window_id, tab.tab_id()));
                    continue;
                }

                if let Some(local_window_id) = primary_window_id {
                    // Verify that the workspace is consistent between the local and remote
                    // windows
                    if Some(
                        mux.get_window(local_window_id)
                            .expect("primary window to be valid")
                            .get_workspace(),
                    ) == workspace.as_deref()
                    {
                        // Yes! We can use this window
                        log::debug!(
                            "adding remote window {} as tab to local window {}",
                            remote_window_id,
                            local_window_id
                        );
                        inner.record_remote_to_local_window_mapping(
                            remote_window_id,
                            local_window_id,
                        );
                        if mux
                            .get_window(local_window_id)
                            .map_or(true, |window| window.idx_by_id(tab.tab_id()).is_none())
                        {
                            mux.add_tab_to_window(&tab, local_window_id)?;
                            added.insert(local_window_id);
                        }
                        wanted.push((local_window_id, tab.tab_id()));
                        primary_window_id.take();
                        continue;
                    }
                }
                log::debug!(
                    "making new local window for remote {} in workspace {:?}",
                    remote_window_id,
                    workspace
                );
                let position = None;
                let local_window_id = mux.new_empty_window(workspace.take(), position);
                inner.record_remote_to_local_window_mapping(remote_window_id, *local_window_id);
                mux.add_tab_to_window(&tab, *local_window_id)?;
                added.insert(*local_window_id);
                wanted.push((*local_window_id, tab.tab_id()));
            }
        }

        for (remote_window_id, window_title) in panes.window_titles {
            if let Some(local_window_id) = inner.remote_to_local_window(remote_window_id) {
                let mut window = mux
                    .get_window_mut(local_window_id)
                    .expect("no such window!?");
                window.set_title(&window_title);
            }
        }

        {
            // The server may have moved on from the pane this GUI last asked
            // it to focus; see focus_cache_after_resync.
            let mut focused = inner.focused_remote_pane_id.lock().unwrap();
            *focused = focus_cache_after_resync(*focused, &server_active);
        }

        // Bring the local windows in line with the server: a tab it moved to
        // another window leaves the one it was in, a tab it no longer has goes
        // (it may have been merged into another tab, whose local mirror now
        // holds its panes), and where tabs came or went the server's order
        // applies. Nothing else is reordered: a local reorder the server has
        // not heard of yet must not be undone.
        let stale: Vec<TabId> = remote_tabs_to_forget
            .iter()
            .filter_map(|remote_tab_id| inner.remote_to_local_tab_id(*remote_tab_id))
            .collect();
        let windows: Vec<(WindowId, Vec<TabId>)> = mux
            .iter_windows()
            .into_iter()
            .filter_map(|window_id| {
                let window = mux.get_window(window_id)?;
                Some((window_id, window.iter().map(|tab| tab.tab_id()).collect()))
            })
            .collect();
        let fixups = window_fixups(&windows, &wanted, &stale, &added);
        for (window_id, tab_id) in &fixups.remove {
            if let Some(mut window) = mux.get_window_mut(*window_id) {
                window.remove_by_id(*tab_id);
            }
        }
        for tab_id in &stale {
            if let Some(tab) = mux.get_tab(*tab_id) {
                // Its panes are not dead: they may be in another tab now.
                // Dropping the tree first keeps remove_tab from killing them;
                // the ones that did die get PaneRemoved from the server.
                tab.take_tree();
                mux.remove_tab(*tab_id);
            }
        }
        for (window_id, order) in &fixups.order {
            if let Some(mut window) = mux.get_window_mut(*window_id) {
                window.set_tab_order(order);
            }
        }
        if !fixups.remove.is_empty() || !stale.is_empty() {
            mux.prune_dead_windows();
        }

        // "Sweep" away our mapping for ids that are no longer present in the
        // latest sync
        log::debug!(
            "after sync, remote_windows_to_forget={remote_windows_to_forget:?}, \
                    remote_tabs_to_forget={remote_tabs_to_forget:?}, \
                    remote_panes_to_forget={remote_panes_to_forget:?}"
        );
        if !remote_windows_to_forget.is_empty() {
            let mut windows = inner.remote_to_local_window.lock().unwrap();
            for w in remote_windows_to_forget {
                windows.remove(&w);
            }
        }
        if !remote_tabs_to_forget.is_empty() {
            let mut tabs = inner.remote_to_local_tab.lock().unwrap();
            for t in remote_tabs_to_forget {
                tabs.remove(&t);
            }
        }
        if !remote_panes_to_forget.is_empty() {
            let mut panes = inner.remote_to_local_pane.lock().unwrap();
            for p in remote_panes_to_forget {
                panes.remove(&p);
            }
        }

        Ok(())
    }

    fn finish_attach(
        domain_id: DomainId,
        client: Client,
        panes: ListPanesResponse,
        primary_window_id: Option<WindowId>,
    ) -> anyhow::Result<()> {
        let mux = Mux::get();
        let domain = mux
            .get_domain(domain_id)
            .ok_or_else(|| anyhow!("invalid domain id {}", domain_id))?;
        let domain = domain
            .downcast_ref::<Self>()
            .ok_or_else(|| anyhow!("domain {} is not a ClientDomain", domain_id))?;
        let threshold = domain.config.local_echo_threshold_ms();
        let overlay_lag_indicator = domain.config.overlay_lag_indicator();

        let inner = Arc::new(ClientInner::new(
            domain_id,
            client,
            threshold,
            overlay_lag_indicator,
        ));
        let early = domain.inner.lock().unwrap().attach(Arc::clone(&inner));

        Self::process_pane_list(inner, panes, primary_window_id)?;

        // Only now is there a pane list to route them by. They count as
        // delayed: a later push for the same pane may get there first.
        for (pane_id, decoded) in early {
            crate::client::process_unilateral_inner(pane_id, domain_id, decoded, true);
        }

        Ok(())
    }
}

/// What a resync still has to change in the local windows once every remote
/// tab has a local tab in the window the server has it in.
#[derive(Debug, PartialEq, Default)]
struct WindowFixups {
    /// (window, tab): the tab is in this local window, but the server has it
    /// in another one, or no longer has it at all.
    remove: Vec<(WindowId, TabId)>,
    /// Windows whose tabs changed, with this domain's tabs in the order the
    /// server has them.
    order: Vec<(WindowId, Vec<TabId>)>,
}

/// `windows` are the local windows and their tabs as they are now; `wanted`
/// are this domain's local tabs, each with the local window the server has
/// it in, in the server's order; `stale` are this domain's local tabs the
/// server no longer has; `added` are the windows this resync added tabs to.
fn window_fixups(
    windows: &[(WindowId, Vec<TabId>)],
    wanted: &[(WindowId, TabId)],
    stale: &[TabId],
    added: &HashSet<WindowId>,
) -> WindowFixups {
    let wanted_window: HashMap<TabId, WindowId> = wanted
        .iter()
        .map(|(window_id, tab_id)| (*tab_id, *window_id))
        .collect();
    let mut fixups = WindowFixups::default();
    let mut changed: Vec<WindowId> = vec![];
    for (window_id, tabs) in windows {
        for tab_id in tabs {
            let misplaced = match wanted_window.get(tab_id) {
                Some(wanted) => wanted != window_id,
                None => stale.contains(tab_id),
            };
            if misplaced {
                fixups.remove.push((*window_id, *tab_id));
                if !changed.contains(window_id) {
                    changed.push(*window_id);
                }
            }
        }
        if added.contains(window_id) && !changed.contains(window_id) {
            changed.push(*window_id);
        }
    }
    changed.sort_unstable();
    for window_id in changed {
        let order: Vec<TabId> = wanted
            .iter()
            .filter(|(wanted, _)| *wanted == window_id)
            .map(|(_, tab_id)| *tab_id)
            .collect();
        if !order.is_empty() {
            fixups.order.push((window_id, order));
        }
    }
    fixups
}

/// The pane this GUI last asked the server to focus (`cached`), checked
/// against the panes the server has active after a resync. `advise_focus`
/// skips asking for the cached pane again; if the server has since made
/// another pane active -- by splitting, by adding to a stack, for a cli
/// command -- skipping would leave the server on that other pane while this
/// GUI shows the cached one, until the next resync pulls the GUI over too.
fn focus_cache_after_resync(cached: Option<PaneId>, server_active: &[PaneId]) -> Option<PaneId> {
    cached.filter(|pane_id| server_active.contains(pane_id))
}

impl ClientDomain {
    /// The index among the server's tabs of `local_window_id` that matches
    /// local index `local_index`: a local window may also hold tabs of other
    /// domains, which the server does not count.
    fn remote_index_in_window(&self, local_window_id: WindowId, local_index: usize) -> usize {
        match Mux::get().get_window(local_window_id) {
            Some(window) => window
                .iter()
                .take(local_index)
                .filter(|tab| self.local_to_remote_tab_id(tab.tab_id()).is_some())
                .count(),
            None => local_index,
        }
    }

    /// The server only knows its own pane ids, so a local pane can be named
    /// in a request only if it mirrors one of this domain's remote panes.
    fn remote_pane_id_of(&self, local_pane_id: PaneId) -> anyhow::Result<PaneId> {
        let pane = Mux::get()
            .get_pane(local_pane_id)
            .ok_or_else(|| anyhow!("pane_id {} is invalid", local_pane_id))?;
        if pane.domain_id() != self.local_domain_id {
            anyhow::bail!(
                "pane_id {} belongs to domain {}, not {}",
                local_pane_id,
                pane.domain_id(),
                self.local_domain_id
            );
        }
        let pane = pane
            .downcast_ref::<ClientPane>()
            .ok_or_else(|| anyhow!("pane_id {} is not a ClientPane", local_pane_id))?;
        Ok(pane.remote_pane_id)
    }
}

#[async_trait(?Send)]
impl Domain for ClientDomain {
    /// The server lays these tabs out; their header rows come from it.
    fn header_rows_follow_config(&self) -> bool {
        false
    }

    fn domain_id(&self) -> DomainId {
        self.local_domain_id
    }

    fn domain_name(&self) -> &str {
        self.config.name()
    }

    async fn domain_label(&self) -> String {
        self.label.to_string()
    }

    async fn spawn_pane(
        &self,
        _size: TerminalSize,
        _command: Option<CommandBuilder>,
        _command_dir: Option<String>,
    ) -> anyhow::Result<Arc<dyn Pane>> {
        anyhow::bail!("spawn_pane not implemented for ClientDomain")
    }

    /// Forward the request to the remote; we need to translate the local ids
    /// to those that match the remote for the request, resync the changed
    /// structure, and then translate the results back to local
    async fn move_pane_to_new_tab(
        &self,
        pane_id: PaneId,
        window_id: Option<WindowId>,
        workspace_for_new_window: Option<String>,
        index: Option<usize>,
    ) -> anyhow::Result<Option<(Arc<Tab>, WindowId)>> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;

        let local_pane = Mux::get()
            .get_pane(pane_id)
            .ok_or_else(|| anyhow!("pane_id {} is invalid", pane_id))?;
        let pane = local_pane
            .downcast_ref::<ClientPane>()
            .ok_or_else(|| anyhow!("pane_id {} is not a ClientPane", pane_id))?;

        let remote_window_id =
            window_id.and_then(|local_window| self.local_to_remote_window_id(local_window));
        let remote_index = match (window_id, index) {
            (Some(local_window), Some(index)) => {
                Some(self.remote_index_in_window(local_window, index))
            }
            _ => index,
        };

        let result = inner
            .client
            .move_pane_to_new_tab(codec::MovePaneToNewTab {
                pane_id: pane.remote_pane_id,
                window_id: remote_window_id,
                workspace_for_new_window,
                index: remote_index,
            })
            .await?;

        // A local window that holds no tab of this server has no server
        // window yet: the server made one, which is to show up in it.
        if let (Some(local_window), None) = (window_id, remote_window_id) {
            inner.record_remote_to_local_window_mapping(result.window_id, local_window);
        }

        self.resync().await?;

        let local_tab_id = inner
            .remote_to_local_tab_id(result.tab_id)
            .ok_or_else(|| anyhow!("remote tab {} didn't resolve after resync", result.tab_id))?;

        let local_win_id = self
            .remote_to_local_window_id(result.window_id)
            .ok_or_else(|| {
                anyhow!(
                    "remote window {} didn't resolve after resync",
                    result.window_id
                )
            })?;

        let tab = Mux::get()
            .get_tab(local_tab_id)
            .ok_or_else(|| anyhow!("local tab {local_tab_id} is invalid"))?;

        Ok(Some((tab, local_win_id)))
    }

    async fn spawn(
        &self,
        size: TerminalSize,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
        window: WindowId,
    ) -> anyhow::Result<Arc<Tab>> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;

        let workspace = Mux::get().active_workspace();

        let result = inner
            .client
            .spawn_v2(SpawnV2 {
                domain: SpawnTabDomain::DefaultDomain,
                window_id: inner.local_to_remote_window(window),
                size,
                command,
                command_dir,
                workspace,
            })
            .await?;

        inner.record_remote_to_local_window_mapping(result.window_id, window);

        // Clamp once where the server's value enters, so that the pane and the
        // tab agree and member_size cannot overflow on a bogus value.
        let header_rows = result.header_rows.min(MAX_HEADER_ROWS);
        if header_rows != result.header_rows {
            log::warn!(
                "spawn: server sent header_rows {} out of range, using {}",
                result.header_rows,
                header_rows
            );
        }

        let pane: Arc<dyn Pane> = Arc::new(ClientPane::new(
            &inner,
            result.tab_id,
            result.pane_id,
            // The pane lives below the server's header rows, so it is
            // smaller than the tab.
            member_size(&size, header_rows),
            "wezterm",
        ));
        let tab = Arc::new(Tab::with_header_rows(&size, header_rows));
        tab.assign_pane(&pane);
        inner.remove_old_tab_mapping(result.tab_id);
        inner.record_remote_to_local_tab_mapping(result.tab_id, tab.tab_id());

        let mux = Mux::get();
        mux.add_tab_and_active_pane(&tab)?;
        mux.add_tab_to_window(&tab, window)?;

        Ok(tab)
    }

    async fn split_pane(
        &self,
        source: SplitSource,
        tab_id: TabId,
        pane_id: PaneId,
        split_request: SplitRequest,
    ) -> anyhow::Result<Arc<dyn Pane>> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;

        let mux = Mux::get();

        let tab = mux
            .get_tab(tab_id)
            .ok_or_else(|| anyhow!("tab_id {} is invalid", tab_id))?;
        let local_pane = mux
            .get_pane(pane_id)
            .ok_or_else(|| anyhow!("pane_id {} is invalid", pane_id))?;
        let pane = local_pane
            .downcast_ref::<ClientPane>()
            .ok_or_else(|| anyhow!("pane_id {} is not a ClientPane", pane_id))?;

        // The server knows its own pane ids only.
        let (command, command_dir, move_pane_id) = match source {
            SplitSource::Spawn {
                command,
                command_dir,
            } => (command, command_dir, None),
            SplitSource::MovePane(move_pane_id) => (
                None,
                None,
                Some((move_pane_id, self.remote_pane_id_of(move_pane_id)?)),
            ),
        };

        let result = inner
            .client
            .split_pane(SplitPane {
                domain: SpawnTabDomain::CurrentPaneDomain,
                pane_id: pane.remote_pane_id,
                split_request,
                command,
                command_dir,
                move_pane_id: move_pane_id.map(|(_local, remote)| remote),
            })
            .await?;

        if let Some((local_pane_id, _remote)) = move_pane_id {
            // No new pane: the server moved one this side already mirrors.
            // The resync puts it where the server has it, and takes it out
            // of the tab it left.
            self.resync().await?;
            return mux
                .get_pane(local_pane_id)
                .ok_or_else(|| anyhow!("pane_id {} is invalid", local_pane_id));
        }

        // The server made the new pane active without telling this GUI, so the
        // pane it last asked for is no longer the server's choice; asking for
        // it again, say on switching straight back, must not be skipped.
        inner.focused_remote_pane_id.lock().unwrap().take();

        let pane: Arc<dyn Pane> = Arc::new(ClientPane::new(
            &inner,
            result.tab_id,
            result.pane_id,
            result.size,
            "wezterm",
        ));

        let pane_index = match tab.leaf_index_of(pane_id) {
            Some(index) => index,
            None => anyhow::bail!("invalid pane id {}", pane_id),
        };

        tab.split_and_insert(pane_index, split_request, Arc::clone(&pane))
            .ok();

        mux.add_pane(&pane)?;

        Ok(pane)
    }

    /// The server owns the stack, so it spawns there and enforces the
    /// header_rows rule itself; the local mirror is then rebuilt from the
    /// server's pane list rather than patched here. `_tab_id` is unused:
    /// the server finds the tab from the pane id.
    async fn spawn_pane_in_stack(
        &self,
        _tab_id: TabId,
        target_pane_id: PaneId,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
    ) -> anyhow::Result<Arc<dyn Pane>> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;

        let result = inner
            .client
            .spawn_pane_in_stack(codec::SpawnPaneInStack {
                pane_id: self.remote_pane_id_of(target_pane_id)?,
                command,
                command_dir,
            })
            .await?;

        self.resync().await?;

        let local_pane_id = inner
            .remote_to_local_pane_id(result.pane_id)
            .ok_or_else(|| anyhow!("remote pane {} didn't resolve after resync", result.pane_id))?;
        Mux::get()
            .get_pane(local_pane_id)
            .ok_or_else(|| anyhow!("local pane {} is invalid", local_pane_id))
    }

    /// The server moves the tab; the resync then brings the local mirror in
    /// line, which `process_pane_list` does for moved and vanished tabs.
    async fn move_tab(&self, tab_id: TabId, dest: TabDest) -> anyhow::Result<Option<WindowId>> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;
        let remote_tab_id = self
            .local_to_remote_tab_id(tab_id)
            .ok_or_else(|| anyhow!("tab {} has no tab on the server", tab_id))?;

        let mut local_target_window = None;
        let remote_dest = match dest {
            TabDest::Window {
                window_id,
                index,
                workspace,
            } => {
                local_target_window = window_id;
                TabDest::Window {
                    window_id: window_id
                        .and_then(|local_window| self.local_to_remote_window_id(local_window)),
                    index: match window_id {
                        Some(local_window) => self.remote_index_in_window(local_window, index),
                        None => index,
                    },
                    workspace,
                }
            }
            TabDest::Split { pane_id, request } => TabDest::Split {
                pane_id: self.remote_pane_id_of(pane_id)?,
                request,
            },
            TabDest::Stack { pane_id, index } => TabDest::Stack {
                pane_id: self.remote_pane_id_of(pane_id)?,
                index,
            },
        };

        let result = inner
            .client
            .move_tab(MoveTab {
                tab_id: remote_tab_id,
                dest: remote_dest,
            })
            .await?;

        // As in move_pane_to_new_tab: a local window without a server
        // window gets the one the server made.
        if let Some(local_window) = local_target_window {
            if self.local_to_remote_window_id(local_window).is_none() {
                inner.record_remote_to_local_window_mapping(result.window_id, local_window);
            }
        }

        self.resync().await?;

        let local_window = self
            .remote_to_local_window_id(result.window_id)
            .ok_or_else(|| {
                anyhow!(
                    "remote window {} didn't resolve after resync",
                    result.window_id
                )
            })?;
        Ok(Some(local_window))
    }

    /// Must not fall back to the default, which would reorder only the local
    /// mirror and leave the server, and so every other client, unchanged.
    async fn move_pane_to_stack(
        &self,
        _tab_id: TabId,
        pane_id: PaneId,
        target_pane_id: PaneId,
        index: usize,
    ) -> anyhow::Result<()> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;

        inner
            .client
            .move_pane_to_stack(codec::MovePaneToStack {
                pane_id: self.remote_pane_id_of(pane_id)?,
                target_pane_id: self.remote_pane_id_of(target_pane_id)?,
                index,
            })
            .await?;

        self.resync().await
    }

    async fn move_panes_to_new_tabs(&self, tab_id: TabId) -> anyhow::Result<bool> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;
        let remote_tab_id = self
            .local_to_remote_tab_id(tab_id)
            .ok_or_else(|| anyhow!("tab {} has no tab on the server", tab_id))?;

        inner
            .client
            .move_panes_to_new_tabs(codec::MovePanesToNewTabs {
                tab_id: remote_tab_id,
            })
            .await?;

        self.resync().await?;
        Ok(true)
    }

    /// The server answers whether or not there was anything to spread, so
    /// this reports `true` once it has answered.
    async fn spread_stack(&self, _tab_id: TabId, pane_id: PaneId) -> anyhow::Result<bool> {
        let inner = self
            .inner()
            .ok_or_else(|| anyhow!("domain is not attached"))?;

        inner
            .client
            .spread_stack(codec::SpreadStack {
                pane_id: self.remote_pane_id_of(pane_id)?,
            })
            .await?;

        self.resync().await?;
        Ok(true)
    }

    async fn attach(&self, window_id: Option<WindowId>) -> anyhow::Result<()> {
        if self.state() == DomainState::Attached {
            // Already attached
            return Ok(());
        }

        let domain_id = self.local_domain_id;
        let config = self.config.clone();

        let activity = mux::activity::Activity::new();
        let ui = ConnectionUI::with_params(ConnectionUIParams {
            window_id,
            ..Default::default()
        });
        ui.title("wezterm: Connecting...");

        ui.async_run_and_log_error({
            let ui = ui.clone();
            async move {
                let mut cloned_ui = ui.clone();
                let client = spawn_into_new_thread(move || match &config {
                    ClientDomainConfig::Unix(unix) => {
                        let initial = true;
                        let no_auto_start = false;
                        Client::new_unix_domain(
                            Some(domain_id),
                            unix,
                            initial,
                            &mut cloned_ui,
                            no_auto_start,
                        )
                    }
                    ClientDomainConfig::Tls(tls) => Client::new_tls(domain_id, tls, &mut cloned_ui),
                    ClientDomainConfig::Ssh(ssh) => Client::new_ssh(domain_id, ssh, &mut cloned_ui),
                })
                .await?;

                ui.output_str("Checking server version\n");
                client.verify_version_compat(&ui).await?;

                ui.output_str("Version check OK!  Requesting pane list...\n");
                let panes = client.list_panes().await?;
                ui.output_str(&format!(
                    "Server has {} tabs.  Attaching to local UI...\n",
                    panes.tabs.len()
                ));
                ClientDomain::finish_attach(domain_id, client, panes, window_id)
            }
        })
        .await
        .map_err(|e| {
            ui.output_str(&format!("Error during attach: {:#}\n", e));
            e
        })?;

        ui.output_str("Attached!\n");
        drop(activity);
        ui.close();
        Ok(())
    }

    fn detachable(&self) -> bool {
        true
    }

    fn detach(&self) -> anyhow::Result<()> {
        self.perform_detach();
        Ok(())
    }

    fn state(&self) -> DomainState {
        if self.inner().is_some() {
            DomainState::Attached
        } else {
            DomainState::Detached
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn set(ids: &[WindowId]) -> HashSet<WindowId> {
        ids.iter().copied().collect()
    }

    #[test]
    fn a_tab_the_server_moved_leaves_its_old_window() {
        // Local window 1 has tabs 10 and 11, window 2 has 20; the server has
        // since moved tab 11 into window 2, after 20. The resync already
        // pushed 11 into window 2, so it is in both.
        let windows = vec![(1, vec![10, 11]), (2, vec![20, 11])];
        let wanted = vec![(1, 10), (2, 20), (2, 11)];
        let fixups = window_fixups(&windows, &wanted, &[], &set(&[2]));
        assert_eq!(fixups.remove, vec![(1, 11)]);
        assert_eq!(fixups.order, vec![(1, vec![10]), (2, vec![20, 11])]);
    }

    #[test]
    fn the_server_order_wins_only_where_tabs_came_or_went() {
        // Tab 12 went into window 1 at index 1. Window 3 merely shows its
        // tabs in another order than the server: that is a local reorder
        // the server has not heard of yet, and must not be undone.
        let windows = vec![(1, vec![10, 11, 12]), (3, vec![31, 30])];
        let wanted = vec![(1, 10), (1, 12), (1, 11), (3, 30), (3, 31)];
        let fixups = window_fixups(&windows, &wanted, &[], &set(&[1]));
        assert_eq!(fixups.remove, vec![]);
        assert_eq!(fixups.order, vec![(1, vec![10, 12, 11])]);
    }

    #[test]
    fn a_tab_the_server_no_longer_has_goes() {
        // Tab 11 was merged into tab 10 on the server.
        let windows = vec![(1, vec![10, 11])];
        let wanted = vec![(1, 10)];
        let fixups = window_fixups(&windows, &wanted, &[11], &set(&[]));
        assert_eq!(fixups.remove, vec![(1, 11)]);
        assert_eq!(fixups.order, vec![(1, vec![10])]);
    }

    #[test]
    fn tabs_of_other_domains_are_left_alone() {
        // 90 is a tab of another domain in the same local window.
        let windows = vec![(1, vec![90, 10, 11]), (2, vec![20])];
        let wanted = vec![(1, 10), (2, 20), (2, 11)];
        let fixups = window_fixups(&windows, &wanted, &[], &set(&[2]));
        assert_eq!(fixups.remove, vec![(1, 11)]);
        assert!(fixups.order.iter().all(|(_, order)| !order.contains(&90)));
    }

    #[test]
    fn focus_cache_is_dropped_when_the_server_moved_on() {
        // The server made another pane active (a split, a pane added to a
        // stack, a cli command): the pane this GUI last asked for is not the
        // server's choice any more, so asking for it again must not be
        // skipped as a repeat.
        assert_eq!(focus_cache_after_resync(Some(1), &[2]), None);
        assert_eq!(focus_cache_after_resync(Some(1), &[2, 3]), None);
        // Still active there: keep it, or every frame would ask again.
        assert_eq!(focus_cache_after_resync(Some(1), &[1]), Some(1));
        assert_eq!(focus_cache_after_resync(Some(1), &[4, 1]), Some(1));
        assert_eq!(focus_cache_after_resync(None, &[1]), None);
    }

    fn push(pane_id: PaneId) -> DecodedPdu {
        DecodedPdu {
            serial: 0,
            pdu: codec::Pdu::LivenessResponse(codec::LivenessResponse {
                pane_id,
                is_alive: true,
            }),
        }
    }

    fn kept(pushes: Vec<(PaneId, DecodedPdu)>) -> Vec<PaneId> {
        pushes.into_iter().map(|(pane_id, _)| pane_id).collect()
    }

    #[test]
    fn pushes_before_attaching_are_kept_for_the_attach() {
        let mut attachment = Attachment::<u32>::default();
        assert!(attachment.keep_early(0, push(0)).is_none());
        assert!(attachment.keep_early(1, push(1)).is_none());
        assert!(attachment.keep_early(0, push(0)).is_none());

        // Handed over oldest first, once.
        assert_eq!(kept(attachment.attach(7)), vec![0, 1, 0]);
        assert_eq!(attachment.client(), Some(7));

        // Attached, a push is given back to be routed at once.
        assert!(attachment.keep_early(2, push(2)).is_some());
        assert!(attachment.early.is_empty());
    }

    #[test]
    fn detaching_forgets_the_kept_pushes() {
        let mut attachment = Attachment::<u32>::default();
        assert!(attachment.keep_early(0, push(0)).is_none());
        attachment.detach();
        assert_eq!(attachment.client(), None);
        assert!(kept(attachment.attach(7)).is_empty());
    }

    #[test]
    fn resync_requests_during_a_fetch_share_one_more_fetch() {
        let mut state = ResyncState::default();
        let mut fetches = 0;
        let waiter = || futures::channel::oneshot::channel::<Result<(), String>>();

        // The first request starts the loop; a second one made before the
        // loop's first turn shares its fetch.
        let (a, mut a_rx) = waiter();
        let (b, mut b_rx) = waiter();
        assert!(state.request(a));
        assert!(!state.request(b));
        let target = state.next_target().unwrap();
        fetches += 1;

        // Three more arrive while that fetch is under way.
        let mut late = vec![];
        for _ in 0..3 {
            let (tx, rx) = waiter();
            assert!(!state.request(tx));
            late.push(rx);
        }
        for tx in state.finish(target) {
            tx.send(Ok(())).unwrap();
        }
        assert_eq!(a_rx.try_recv().unwrap(), Some(Ok(())));
        assert_eq!(b_rx.try_recv().unwrap(), Some(Ok(())));
        assert!(late.iter_mut().all(|rx| rx.try_recv().unwrap().is_none()));

        // They share a single further fetch, after which the loop ends.
        let target = state.next_target().unwrap();
        fetches += 1;
        for tx in state.finish(target) {
            tx.send(Ok(())).unwrap();
        }
        assert!(late
            .iter_mut()
            .all(|rx| rx.try_recv().unwrap() == Some(Ok(()))));
        assert_eq!(state.next_target(), None);
        assert_eq!(fetches, 2);

        // The next request starts the loop again.
        let (c, _c_rx) = waiter();
        assert!(state.request(c));
    }
}
