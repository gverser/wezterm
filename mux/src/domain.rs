//! A Domain represents an instance of a multiplexer.
//! For example, the gui frontend has its own domain,
//! and we can connect to a domain hosted by a mux server
//! that may be local, running "remotely" inside a WSL
//! container or actually remote, running on the other end
//! of an ssh session somewhere.

use crate::localpane::LocalPane;
use crate::pane::{alloc_pane_id, Pane, PaneId};
use crate::pane_stack::pane_cell_size;
use crate::tab::{configured_header_rows, member_size, SplitRequest, Tab, TabDest, TabId};
use crate::window::WindowId;
use crate::Mux;
use anyhow::{bail, Context, Error};
use async_trait::async_trait;
use config::keyassignment::{SpawnCommand, SpawnTabDomain};
use config::{configuration, ExecDomain, SerialDomain, ValueOrFunc, WslDomain};
use downcast_rs::{impl_downcast, Downcast};
use parking_lot::Mutex;
use portable_pty::{native_pty_system, CommandBuilder, ExitStatus, MasterPty, PtySize, PtySystem};
use std::collections::HashMap;
use std::ffi::OsString;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use wezterm_term::TerminalSize;

static DOMAIN_ID: ::std::sync::atomic::AtomicUsize = ::std::sync::atomic::AtomicUsize::new(0);
pub type DomainId = usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DomainState {
    Detached,
    Attached,
}

pub fn alloc_domain_id() -> DomainId {
    DOMAIN_ID.fetch_add(1, ::std::sync::atomic::Ordering::Relaxed)
}

#[derive(Debug, Clone, PartialEq)]
pub enum SplitSource {
    Spawn {
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
    },
    MovePane(PaneId),
}

#[async_trait(?Send)]
pub trait Domain: Downcast + Send + Sync {
    /// Spawn a new command within this domain
    async fn spawn(
        &self,
        size: TerminalSize,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
        window: WindowId,
    ) -> anyhow::Result<Arc<Tab>> {
        // The pane must start at the member size, not the full tab size, or
        // it would be resized again as soon as the tab reserves its strip row.
        let header_rows = configured_header_rows();
        let pane = self
            .spawn_pane(member_size(&size, header_rows), command, command_dir)
            .await
            .context("spawn")?;

        let tab = Arc::new(Tab::with_header_rows(&size, header_rows));
        tab.assign_pane(&pane);

        let mux = Mux::get();
        mux.add_tab_and_active_pane(&tab)?;
        mux.add_tab_to_window(&tab, window)?;

        Ok(tab)
    }

    async fn split_pane(
        &self,
        source: SplitSource,
        tab: TabId,
        pane_id: PaneId,
        split_request: SplitRequest,
    ) -> anyhow::Result<Arc<dyn Pane>> {
        let mux = Mux::get();
        let tab = match mux.get_tab(tab) {
            Some(t) => t,
            None => anyhow::bail!("Invalid tab id {}", tab),
        };

        // The target may be a hidden stack member, so look it up by leaf.
        let pane_index = match tab.leaf_index_of(pane_id) {
            Some(index) => index,
            None => anyhow::bail!("invalid pane id {}", pane_id),
        };

        match source {
            SplitSource::Spawn {
                command,
                command_dir,
            } => {
                let split_size = match tab.compute_split_size(pane_index, split_request) {
                    Some(s) => s,
                    None => anyhow::bail!("invalid pane index {}", pane_index),
                };
                // split_size is a slot; spawn at the member size inside it.
                let pane = self
                    .spawn_pane(
                        member_size(&split_size.second, tab.header_rows()),
                        command,
                        command_dir,
                    )
                    .await?;
                // The layout may have changed while spawning.
                let pane_index = match tab.leaf_index_of(pane_id) {
                    Some(index) => index,
                    None => anyhow::bail!("invalid pane id {}", pane_id),
                };
                tab.split_and_insert(pane_index, split_request, Arc::clone(&pane))?;
                Ok(pane)
            }
            SplitSource::MovePane(src_pane_id) => {
                if src_pane_id == pane_id {
                    anyhow::bail!("cannot move pane {} beside itself", pane_id);
                }
                let (_domain, _window, src_tab) = mux
                    .resolve_pane_id(src_pane_id)
                    .ok_or_else(|| anyhow::anyhow!("pane {} not found", src_pane_id))?;
                let src_tab = match mux.get_tab(src_tab) {
                    Some(t) => t,
                    None => anyhow::bail!("Invalid tab id {}", src_tab),
                };
                // A refusal must leave the pane where it was, and the target
                // as it was, zoom included.
                let was_zoomed = tab.get_zoomed_pane().is_some();
                let result = if src_tab.tab_id() == tab.tab_id() {
                    move_pane_beside_within_tab(
                        &tab,
                        pane_index,
                        pane_id,
                        src_pane_id,
                        split_request,
                    )
                } else {
                    // Join the new tab first and leave the old one after, so
                    // that a refusal has nothing to undo.
                    let pane = src_tab
                        .iter_all_panes()
                        .into_iter()
                        .find(|pane| pane.pane_id() == src_pane_id)
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "pane {} not found in its containing tab!?",
                                src_pane_id
                            )
                        })?;
                    tab.split_and_insert(pane_index, split_request, Arc::clone(&pane))
                        .map(|_| {
                            src_tab.remove_pane(src_pane_id);
                            if src_tab.is_dead() {
                                mux.remove_tab(src_tab.tab_id());
                            }
                            pane
                        })
                };
                if result.is_err() && was_zoomed && tab.get_zoomed_pane().is_none() {
                    tab.set_zoomed(true);
                }
                if result.is_ok() {
                    // Neither split_and_insert nor remove_pane says so, and a
                    // moved pane makes no new output to give it away: without
                    // this, clients other than the one that asked (a GUI,
                    // when the cli moves panes) keep the old layout.
                    mux.notify(crate::MuxNotification::TabResized(tab.tab_id()));
                    if src_tab.tab_id() != tab.tab_id() && !src_tab.is_dead() {
                        mux.notify(crate::MuxNotification::TabResized(src_tab.tab_id()));
                    }
                }
                result
            }
        }
    }

    async fn spawn_pane(
        &self,
        size: TerminalSize,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
    ) -> anyhow::Result<Arc<dyn Pane>>;

    /// Spawns a new pane and adds it to the stack holding `target_pane_id`.
    /// The default works for domains whose `spawn_pane` adds the pane to the
    /// mux itself; remote domains override this to ask their server.
    async fn spawn_pane_in_stack(
        &self,
        tab_id: TabId,
        target_pane_id: PaneId,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
    ) -> anyhow::Result<Arc<dyn Pane>> {
        let mux = Mux::get();
        let tab = mux
            .get_tab(tab_id)
            .ok_or_else(|| anyhow::anyhow!("Invalid tab id {}", tab_id))?;
        // Fail before spawning anything, so no process is left behind.
        if tab.header_rows() == 0 {
            anyhow::bail!("tab {} has no pane tab bar", tab_id);
        }
        if !tab.contains_pane(target_pane_id) {
            anyhow::bail!("pane {} is not in tab {}", target_pane_id, tab_id);
        }
        let target = mux
            .get_pane(target_pane_id)
            .ok_or_else(|| anyhow::anyhow!("invalid pane id {}", target_pane_id))?;
        // The target's size is already the member size.
        let size = pane_cell_size(&*target);

        let pane = self.spawn_pane(size, command, command_dir).await?;
        if let Err(err) = tab.add_pane_to_stack(target_pane_id, None, Arc::clone(&pane)) {
            // Don't leave a live process that belongs to no tab.
            mux.remove_pane(pane.pane_id());
            return Err(err);
        }
        Ok(pane)
    }

    /// Moves `pane_id`, which is in tab `tab_id`, into the stack holding
    /// `target_pane_id`, which may be in another tab.
    async fn move_pane_to_stack(
        &self,
        tab_id: TabId,
        pane_id: PaneId,
        target_pane_id: PaneId,
        index: usize,
    ) -> anyhow::Result<()> {
        let mux = Mux::get();
        let tab = mux
            .get_tab(tab_id)
            .ok_or_else(|| anyhow::anyhow!("Invalid tab id {}", tab_id))?;
        if tab.contains_pane(target_pane_id) {
            tab.move_pane_to_stack(pane_id, target_pane_id, index)
        } else {
            mux.move_pane_to_stack_in_other_tab(tab_id, pane_id, target_pane_id, index)
        }
    }

    /// Lays the members of the stack holding `pane_id`, which is in tab
    /// `tab_id`, out side by side; see `Tab::spread_stack`. Remote domains
    /// override this to ask their server.
    async fn spread_stack(&self, tab_id: TabId, pane_id: PaneId) -> anyhow::Result<bool> {
        let tab = Mux::get()
            .get_tab(tab_id)
            .ok_or_else(|| anyhow::anyhow!("Invalid tab id {}", tab_id))?;
        tab.spread_stack(pane_id)
    }

    /// Whether this process lays out the tabs of this domain, so that their
    /// header rows follow `enable_pane_tab_bar` when it changes (see
    /// `Mux::set_header_rows_of_tabs`). Domains whose tabs are laid out
    /// elsewhere, a mux server's or tmux's, return false.
    fn header_rows_follow_config(&self) -> bool {
        true
    }

    /// The mux calls this on the domain of a tab whose panes are each to
    /// become a tab of their own (see `Mux::move_panes_to_new_tabs`), to
    /// let the domain do it. If this returns Ok(false), the mux does it
    /// itself; remote domains ask their server and return Ok(true).
    async fn move_panes_to_new_tabs(&self, _tab_id: TabId) -> anyhow::Result<bool> {
        Ok(false)
    }

    /// The mux calls this on the domain of a tab that is being moved (see
    /// `Mux::move_tab`), to let the domain do the move, returning the
    /// window the tab ends up in. If this returns Ok(None), the mux moves
    /// it itself by changing its local tabs and windows.
    async fn move_tab(&self, _tab_id: TabId, _dest: TabDest) -> anyhow::Result<Option<WindowId>> {
        Ok(None)
    }

    /// The mux will call this method on the domain of the pane that
    /// is being moved to give the domain a chance to handle the movement.
    /// If this method returns Ok(None), then the mux will handle the
    /// movement itself by mutating its local Tabs and Windows.
    async fn move_pane_to_new_tab(
        &self,
        _pane_id: PaneId,
        _window_id: Option<WindowId>,
        _workspace_for_new_window: Option<String>,
        _index: Option<usize>,
    ) -> anyhow::Result<Option<(Arc<Tab>, WindowId)>> {
        Ok(None)
    }

    /// Returns false if the `spawn` method will never succeed.
    /// There are some internal placeholder domains that are
    /// pre-created with local UI that we do not want to allow
    /// to show in the launcher/menu as launchable items.
    fn spawnable(&self) -> bool {
        true
    }

    /// Returns true if the `detach` method can be used
    /// to detach the domain, preserving the associated
    /// panes, or false if the `detach` method will never
    /// succeed
    fn detachable(&self) -> bool;

    /// Returns the domain id, which is useful for obtaining
    /// a handle on the domain later.
    fn domain_id(&self) -> DomainId;

    /// Returns the name of the domain.
    /// Should be a short identifier.
    fn domain_name(&self) -> &str;

    /// Returns a label describing the domain.
    async fn domain_label(&self) -> String {
        self.domain_name().to_string()
    }

    /// Re-attach to any tabs that might be pre-existing in this domain
    async fn attach(&self, window_id: Option<WindowId>) -> anyhow::Result<()>;

    /// Detach all tabs
    fn detach(&self) -> anyhow::Result<()>;

    /// Indicates the state of the domain
    fn state(&self) -> DomainState;
}
impl_downcast!(Domain);

/// Moves `src_pane_id` beside leaf `pane_index` (holding `pane_id`) of the
/// same tab. The split is checked first: taking the pane out only ever
/// gives the target more room, so if it fits now it fits then, and a
/// refusal leaves the pane where it was.
fn move_pane_beside_within_tab(
    tab: &Arc<Tab>,
    pane_index: usize,
    pane_id: PaneId,
    src_pane_id: PaneId,
    split_request: SplitRequest,
) -> anyhow::Result<Arc<dyn Pane>> {
    tab.check_split(pane_index, split_request)?;
    let pane = tab
        .remove_pane(src_pane_id)
        .ok_or_else(|| anyhow::anyhow!("pane {} not found in its containing tab!?", src_pane_id))?;
    // Taking the pane out may have renumbered the leaves.
    let pane_index = tab
        .leaf_index_of(pane_id)
        .ok_or_else(|| anyhow::anyhow!("invalid pane id {}", pane_id))?;
    tab.split_and_insert(pane_index, split_request, Arc::clone(&pane))?;
    Ok(pane)
}

/// `wslenv`, a WSLENV value, also passing `name` into WSL; unchanged if it
/// already does, with whatever flags it gives the name there.
fn wslenv_with(wslenv: &str, name: &str) -> String {
    let named = wslenv
        .split(':')
        .any(|entry| entry.split('/').next() == Some(name));
    match (named, wslenv.is_empty()) {
        (true, _) => wslenv.to_string(),
        (false, true) => name.to_string(),
        (false, false) => format!("{wslenv}:{name}"),
    }
}

pub struct LocalDomain {
    pty_system: Mutex<Box<dyn PtySystem + Send>>,
    id: DomainId,
    name: String,
    /// The definition of a WSL domain made outside the config (`with_wsl`);
    /// one from the config is looked up there, so that a reload applies.
    wsl: Option<WslDomain>,
}

impl LocalDomain {
    pub fn new(name: &str) -> Result<Self, Error> {
        Ok(Self::with_pty_system(name, native_pty_system()))
    }

    fn resolve_exec_domain(&self) -> Option<ExecDomain> {
        config::configuration()
            .exec_domains
            .iter()
            .find(|ed| ed.name == self.name)
            .cloned()
    }

    fn resolve_wsl_domain(&self) -> Option<WslDomain> {
        if let Some(wsl) = &self.wsl {
            return Some(wsl.clone());
        }
        config::configuration()
            .wsl_domains()
            .iter()
            .find(|d| d.name == self.name)
            .cloned()
    }

    pub fn with_pty_system(name: &str, pty_system: Box<dyn PtySystem + Send>) -> Self {
        let id = alloc_domain_id();
        Self {
            pty_system: Mutex::new(pty_system),
            id,
            name: name.to_string(),
            wsl: None,
        }
    }

    pub fn new_wsl(wsl: WslDomain) -> Result<Self, Error> {
        Self::new(&wsl.name)
    }

    /// A WSL domain that isn't in the config, such as the one the session
    /// sidebar makes for a session that logs in as a user of its own: it
    /// keeps `wsl` rather than looking itself up there.
    pub fn with_wsl(wsl: WslDomain) -> Result<Self, Error> {
        let mut domain = Self::new(&wsl.name)?;
        domain.wsl = Some(wsl);
        Ok(domain)
    }

    pub fn new_exec_domain(exec_domain: ExecDomain) -> anyhow::Result<Self> {
        Self::new(&exec_domain.name)
    }

    pub fn new_serial_domain(serial_domain: SerialDomain) -> anyhow::Result<Self> {
        let port = serial_domain.port.as_ref().unwrap_or(&serial_domain.name);
        let mut serial = portable_pty::serial::SerialTty::new(&port);
        if let Some(baud) = serial_domain.baud {
            serial.set_baud_rate(baud as u32);
        }
        let pty_system = Box::new(serial);
        Ok(Self::with_pty_system(&serial_domain.name, pty_system))
    }

    #[cfg(unix)]
    fn is_conpty(&self) -> bool {
        false
    }

    #[cfg(windows)]
    fn is_conpty(&self) -> bool {
        let pty_system = self.pty_system.lock();
        let pty_system: &dyn PtySystem = &**pty_system;
        pty_system
            .downcast_ref::<portable_pty::win::conpty::ConPtySystem>()
            .is_some()
    }

    async fn fixup_command(&self, cmd: &mut CommandBuilder) -> anyhow::Result<()> {
        if let Some(wsl) = self.resolve_wsl_domain() {
            let mut args: Vec<OsString> = cmd.get_argv().clone();

            if args.is_empty() {
                if let Some(def_prog) = &wsl.default_prog {
                    for arg in def_prog {
                        args.push(arg.into());
                    }
                }
            }

            let mut argv: Vec<OsString> = vec![
                "wsl.exe".into(),
                "--distribution".into(),
                wsl.distribution
                    .as_deref()
                    .unwrap_or(wsl.name.as_str())
                    .into(),
            ];

            if let Some(cwd) = cmd.get_cwd() {
                argv.push("--cd".into());
                argv.push(cwd.into());
            }

            if let Some(user) = &wsl.username {
                argv.push("--user".into());
                argv.push(user.into());
            }

            if !args.is_empty() {
                argv.push("--exec".into());
                for arg in args {
                    argv.push(arg);
                }
            }

            // TODO: process env list and update WLSENV so that they
            // get passed through

            // Inside WSL, the pane's shell carries its id as it does at the
            // other end of an ssh connection, where the session sidebar's
            // monitor looks for it to follow the shell's directory. Every
            // wezterm process numbers its panes from 0, so the shell also
            // carries the id of the process that numbered this one.
            if let Some(pane) = cmd.get_env("WEZTERM_PANE").map(|p| p.to_owned()) {
                let wslenv = cmd
                    .get_env("WSLENV")
                    .map(|v| v.to_string_lossy().into_owned())
                    .unwrap_or_default();
                cmd.env("WEZTERM_REMOTE_PANE", pane);
                cmd.env("WEZTERM_PANE_OWNER_PID", std::process::id().to_string());
                let wslenv = wslenv_with(&wslenv, "WEZTERM_REMOTE_PANE");
                cmd.env("WSLENV", wslenv_with(&wslenv, "WEZTERM_PANE_OWNER_PID"));
            }

            cmd.clear_cwd();
            *cmd.get_argv_mut() = argv;
        } else if let Some(ed) = self.resolve_exec_domain() {
            let mut args = vec![];
            let mut set_environment_variables = HashMap::new();
            for arg in cmd.get_argv() {
                args.push(
                    arg.to_str()
                        .ok_or_else(|| anyhow::anyhow!("command argument is not utf8"))?
                        .to_string(),
                );
            }
            for (k, v) in cmd.iter_full_env_as_str() {
                set_environment_variables.insert(k.to_string(), v.to_string());
            }
            let cwd = match cmd.get_cwd() {
                Some(cwd) => Some(PathBuf::from(cwd)),
                None => None,
            };
            let spawn_command = SpawnCommand {
                label: None,
                domain: SpawnTabDomain::DomainName(ed.name.clone()),
                args: if args.is_empty() { None } else { Some(args) },
                set_environment_variables,
                cwd,
                position: None,
            };

            let spawn_command = config::with_lua_config_on_main_thread(|lua| async {
                let lua = lua.ok_or_else(|| anyhow::anyhow!("missing lua context"))?;
                let value = config::lua::emit_async_callback(
                    &*lua,
                    (ed.fixup_command.clone(), (spawn_command.clone())),
                )
                .await?;
                let cmd: SpawnCommand =
                    luahelper::from_lua_value_dynamic(value).with_context(|| {
                        format!(
                            "interpreting SpawnCommand result from ExecDomain {}",
                            ed.name
                        )
                    })?;
                Ok(cmd)
            })
            .await
            .with_context(|| format!("calling ExecDomain {} function", ed.name))?;

            // Reinterpret the SpawnCommand into the builder

            cmd.get_argv_mut().clear();
            if let Some(args) = &spawn_command.args {
                for arg in args {
                    cmd.get_argv_mut().push(arg.into());
                }
            }
            cmd.env_clear();
            for (k, v) in &spawn_command.set_environment_variables {
                cmd.env(k, v);
            }
            cmd.clear_cwd();
            if let Some(cwd) = &spawn_command.cwd {
                cmd.cwd(cwd);
            }
        } else if Path::new("/.flatpak-info").exists() {
            // We're running inside a flatpak sandbox.
            // Run the command outside the sandbox via flatpak-spawn
            let mut args = vec![
                "flatpak-spawn".to_string(),
                "--host".to_string(),
                "--watch-bus".to_string(),
            ];
            if let Some(cwd) = cmd.get_cwd() {
                args.push(format!("--directory={}", Path::new(cwd).display()));
            }

            let is_default_prog = cmd.is_default_prog();

            // Note: WEZTERM_UNIX_SOCKET, WEZTERM_CONFIG_(FILE|DIR) and other env
            // vars are not included in this.
            // We can't include them: their paths are only meaningful in the sandbox
            // and cannot be reasonably accessed from outside it in the shell.
            for (k, v) in cmd.iter_extra_env_as_str() {
                args.push(format!("--env={k}={v}"));
            }

            for arg in cmd.get_argv() {
                args.push(
                    arg.to_str()
                        .ok_or_else(|| anyhow::anyhow!("command argument is not utf8"))?
                        .to_string(),
                );
            }

            if is_default_prog {
                // We can't read $SHELL from inside the sandbox, so ask the host.
                let output = std::process::Command::new("flatpak-spawn")
                    .args(["--host", "sh", "-c", "echo $SHELL"])
                    .output()?;
                let shell = String::from_utf8_lossy(&output.stdout);

                args.push(shell.trim().to_string());
                // Assume we can pass `-l` for a login shell
                args.push("-l".to_string());
            }

            // Avoid setting up the controlling tty as that is not compatible
            // with flatpak:
            // <https://github.com/flatpak/flatpak/issues/3697>
            // <https://github.com/flatpak/flatpak/issues/3285>
            cmd.set_controlling_tty(false);

            // Re-apply to the builder
            cmd.get_argv_mut().clear();
            for arg in args {
                cmd.get_argv_mut().push(arg.into());
            }
            cmd.clear_cwd();
            log::trace!("made: {cmd:#?}");
        } else if let Some(dir) = cmd.get_cwd() {
            // I'm not normally a fan of existence checking, but not checking here
            // can be painful; in the case where a tab is local but has connected
            // to a remote system and that remote has used OSC 7 to set a path
            // that doesn't exist on the local system, process spawning can fail.
            // Another situation is `sudo -i` has the pane with set to a cwd
            // that is not accessible to the user.
            if let Err(err) = Path::new(&dir).read_dir() {
                log::warn!(
                    "Directory {:?} is not readable and will not be \
                     used for the command we are spawning: {:#}",
                    dir,
                    err
                );
                cmd.clear_cwd();
            }
        }
        Ok(())
    }

    async fn build_command(
        &self,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
        pane_id: PaneId,
    ) -> anyhow::Result<CommandBuilder> {
        let config = configuration();

        let wsl = self.resolve_wsl_domain();
        let default_prog = wsl
            .as_ref()
            .map(|wsl| wsl.default_prog.as_ref())
            .unwrap_or(config.default_prog.as_ref());

        let mut cmd = match command {
            Some(mut cmd) => {
                config.apply_cmd_defaults(&mut cmd, default_prog, config.default_cwd.as_ref());
                cmd
            }
            None => config.build_prog(
                None,
                default_prog,
                wsl.as_ref()
                    .map(|wsl| wsl.default_cwd.as_ref())
                    .unwrap_or(config.default_cwd.as_ref()),
            )?,
        };
        if let Some(dir) = command_dir {
            cmd.cwd(dir);
        }
        if let Ok(sock) = std::env::var("WEZTERM_UNIX_SOCKET") {
            cmd.env("WEZTERM_UNIX_SOCKET", sock);
        }
        cmd.env("WEZTERM_PANE", pane_id.to_string());
        if let Some(sock) = Mux::get()
            .agent
            .as_ref()
            .and_then(|agent| agent.pane_sock_path())
        {
            cmd.env("SSH_AUTH_SOCK", sock);
        }
        self.fixup_command(&mut cmd).await?;
        Ok(cmd)
    }
}

/// Allows sharing the writer between the Pane and the Terminal.
/// This could potentially be eliminated in the future if we can
/// teach the Pane impl to reference the writer in the Termninal,
/// but the Pane trait returns a RefMut and that makes it a bit
/// awkward at the moment.
#[derive(Clone)]
pub(crate) struct WriterWrapper {
    writer: Arc<Mutex<Box<dyn Write + Send>>>,
}

impl WriterWrapper {
    pub fn new(writer: Box<dyn Write + Send>) -> Self {
        Self {
            writer: Arc::new(Mutex::new(writer)),
        }
    }
}

impl std::io::Write for WriterWrapper {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.writer.lock().write(buf)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.writer.lock().flush()
    }
}

/// Wraps the underlying pty; we use this as a marker for when
/// the spawn attempt failed in order to hold the pane open
pub(crate) struct FailedSpawnPty {
    inner: Mutex<Box<dyn MasterPty>>,
}

impl portable_pty::MasterPty for FailedSpawnPty {
    fn resize(&self, new_size: PtySize) -> anyhow::Result<()> {
        self.inner.lock().resize(new_size)
    }
    fn get_size(&self) -> anyhow::Result<PtySize> {
        self.inner.lock().get_size()
    }
    fn try_clone_reader(&self) -> anyhow::Result<Box<dyn std::io::Read + Send + 'static>> {
        self.inner.lock().try_clone_reader()
    }
    fn take_writer(&self) -> anyhow::Result<Box<dyn std::io::Write + Send + 'static>> {
        self.inner.lock().take_writer()
    }

    #[cfg(unix)]
    fn process_group_leader(&self) -> Option<i32> {
        None
    }

    #[cfg(unix)]
    fn as_raw_fd(&self) -> Option<std::os::fd::RawFd> {
        None
    }

    #[cfg(unix)]
    fn tty_name(&self) -> Option<std::path::PathBuf> {
        None
    }
}

/// A fake child process for the case where the spawn attempt
/// failed. It reports as immediately terminated.
#[derive(Debug)]
pub(crate) struct FailedProcessSpawn {}

impl portable_pty::Child for FailedProcessSpawn {
    fn try_wait(&mut self) -> std::io::Result<Option<ExitStatus>> {
        Ok(Some(ExitStatus::with_exit_code(1)))
    }

    fn wait(&mut self) -> std::io::Result<ExitStatus> {
        Ok(ExitStatus::with_exit_code(1))
    }

    fn process_id(&self) -> Option<u32> {
        None
    }

    #[cfg(windows)]
    fn as_raw_handle(&self) -> Option<std::os::windows::io::RawHandle> {
        None
    }
}

impl portable_pty::ChildKiller for FailedProcessSpawn {
    fn kill(&mut self) -> std::io::Result<()> {
        Ok(())
    }
    fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
        Box::new(FailedProcessSpawn {})
    }
}

#[async_trait(?Send)]
impl Domain for LocalDomain {
    async fn spawn_pane(
        &self,
        size: TerminalSize,
        command: Option<CommandBuilder>,
        command_dir: Option<String>,
    ) -> anyhow::Result<Arc<dyn Pane>> {
        let pane_id = alloc_pane_id();
        let cmd = self
            .build_command(command, command_dir, pane_id)
            .await
            .context("build_command")?;
        let pair = self
            .pty_system
            .lock()
            .openpty(crate::terminal_size_to_pty_size(size)?)?;

        let command_line = cmd
            .as_unix_command_line()
            .unwrap_or_else(|err| format!("error rendering command line: {:?}", err));
        let command_description = format!(
            "\"{}\" in domain \"{}\"",
            if command_line.is_empty() {
                cmd.get_shell()
            } else {
                command_line
            },
            self.name
        );
        let child_result = pair.slave.spawn_command(cmd);
        let mut writer = WriterWrapper::new(pair.master.take_writer()?);

        let mut terminal = wezterm_term::Terminal::new(
            size,
            std::sync::Arc::new(config::TermConfig::new()),
            "WezTerm",
            config::wezterm_version(),
            Box::new(writer.clone()),
        );
        if self.is_conpty() {
            terminal.enable_conpty_quirks();
        }

        let pane: Arc<dyn Pane> = match child_result {
            Ok(child) => Arc::new(LocalPane::new(
                pane_id,
                terminal,
                child,
                pair.master,
                Box::new(writer),
                self.id,
                command_description,
            )),
            Err(err) => {
                // Show the error to the user in the new pane
                write!(writer, "{err:#}").ok();

                // and return a dummy pane that has exited
                Arc::new(LocalPane::new(
                    pane_id,
                    terminal,
                    Box::new(FailedProcessSpawn {}),
                    Box::new(FailedSpawnPty {
                        inner: Mutex::new(pair.master),
                    }),
                    Box::new(writer),
                    self.id,
                    command_description,
                ))
            }
        };

        let mux = Mux::get();
        mux.add_pane(&pane)?;

        Ok(pane)
    }

    fn domain_id(&self) -> DomainId {
        self.id
    }

    fn domain_name(&self) -> &str {
        &self.name
    }

    async fn domain_label(&self) -> String {
        if let Some(ed) = self.resolve_exec_domain() {
            match &ed.label {
                Some(ValueOrFunc::Value(wezterm_dynamic::Value::String(s))) => s.to_string(),
                Some(ValueOrFunc::Func(label_func)) => {
                    let label = config::with_lua_config_on_main_thread(|lua| async {
                        let lua = lua.ok_or_else(|| anyhow::anyhow!("missing lua context"))?;
                        let value = config::lua::emit_async_callback(
                            &*lua,
                            (label_func.clone(), (self.name.clone())),
                        )
                        .await?;
                        let label: String =
                            luahelper::from_lua_value_dynamic(value).with_context(|| {
                                format!(
                                    "interpreting SpawnCommand result from ExecDomain {}",
                                    ed.name
                                )
                            })?;
                        Ok(label)
                    })
                    .await;
                    match label {
                        Ok(label) => label,
                        Err(err) => {
                            log::error!(
                                "Error while calling label function for ExecDomain `{}`: {err:#}",
                                self.name
                            );
                            self.name.to_string()
                        }
                    }
                }
                _ => self.name.to_string(),
            }
        } else if let Some(wsl) = self.resolve_wsl_domain() {
            wsl.distribution.unwrap_or_else(|| self.name.to_string())
        } else {
            self.name.to_string()
        }
    }

    async fn attach(&self, _window_id: Option<WindowId>) -> anyhow::Result<()> {
        Ok(())
    }

    fn detachable(&self) -> bool {
        false
    }

    fn detach(&self) -> anyhow::Result<()> {
        bail!("detach not implemented for LocalDomain");
    }

    fn state(&self) -> DomainState {
        DomainState::Attached
    }
}

#[cfg(test)]
mod test {
    use super::*;

    #[test]
    fn a_wsl_domain_made_outside_the_config_keeps_its_definition() {
        let wsl = WslDomain {
            name: "WSL:Ubuntu@root".to_string(),
            distribution: Some("Ubuntu".to_string()),
            username: Some("root".to_string()),
            default_cwd: Some("~".into()),
            default_prog: None,
        };
        let domain = LocalDomain::with_wsl(wsl).unwrap();
        assert_eq!(domain.domain_name(), "WSL:Ubuntu@root");
        let resolved = domain
            .resolve_wsl_domain()
            .map(|d| (d.name, d.distribution, d.username));
        assert_eq!(
            resolved,
            Some((
                "WSL:Ubuntu@root".to_string(),
                Some("Ubuntu".to_string()),
                Some("root".to_string())
            ))
        );
    }

    #[test]
    fn a_wsl_pane_tells_linux_which_pane_it_is() {
        let wsl = WslDomain {
            name: "WSL:Ubuntu".to_string(),
            distribution: Some("Ubuntu".to_string()),
            username: None,
            default_cwd: None,
            default_prog: None,
        };
        let domain = LocalDomain::with_wsl(wsl).unwrap();
        let mut cmd = CommandBuilder::new_default_prog();
        cmd.env("WEZTERM_PANE", "7");
        cmd.env("WSLENV", "TERM:COLORTERM");
        smol::block_on(domain.fixup_command(&mut cmd)).unwrap();
        assert_eq!(
            cmd.get_env("WEZTERM_REMOTE_PANE"),
            Some(std::ffi::OsStr::new("7"))
        );
        assert_eq!(
            cmd.get_env("WSLENV"),
            Some(std::ffi::OsStr::new(
                "TERM:COLORTERM:WEZTERM_REMOTE_PANE:WEZTERM_PANE_OWNER_PID"
            ))
        );
    }

    #[test]
    fn a_wsl_pane_says_which_wezterm_process_numbered_it() {
        let wsl = WslDomain {
            name: "WSL:Ubuntu".to_string(),
            distribution: Some("Ubuntu".to_string()),
            username: None,
            default_cwd: None,
            default_prog: None,
        };
        let domain = LocalDomain::with_wsl(wsl).unwrap();
        let mut cmd = CommandBuilder::new_default_prog();
        cmd.env("WEZTERM_PANE", "7");
        cmd.env("WSLENV", "TERM");
        smol::block_on(domain.fixup_command(&mut cmd)).unwrap();
        // Another wezterm process has a pane 7 too.
        let pid = std::process::id().to_string();
        assert_eq!(
            cmd.get_env("WEZTERM_PANE_OWNER_PID"),
            Some(std::ffi::OsStr::new(&pid))
        );
        assert_eq!(
            cmd.get_env("WSLENV"),
            Some(std::ffi::OsStr::new(
                "TERM:WEZTERM_REMOTE_PANE:WEZTERM_PANE_OWNER_PID"
            ))
        );
    }

    #[test]
    fn wslenv_gets_a_name_once() {
        assert_eq!(wslenv_with("", "A"), "A");
        assert_eq!(wslenv_with("TERM", "A"), "TERM:A");
        assert_eq!(wslenv_with("TERM:A", "A"), "TERM:A");
        assert_eq!(wslenv_with("A/u:TERM", "A"), "A/u:TERM");
    }
}
