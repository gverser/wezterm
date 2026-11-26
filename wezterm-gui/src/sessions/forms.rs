//! The forms the sidebar shows: editing an ssh session, editing a local
//! session, editing the command templates the local one offers, and
//! confirming something.
//!
//! These only build and read `FormState`s, so that the field rules can be
//! tested without a window; `termwindow::sidebar` puts them on screen.

use crate::sessions::dirs::{parse_wsl_session_domain, wsl_session_domain};
use crate::sessions::ssh::{SshAuth, SshHost};
use crate::sessions::SessionSpawn;
use crate::termwindow::form::{DropAction, Dropdown, Field, FormButton, FormState, PickSource};
use crate::termwindow::list_modal::{ListAction, ListRow, ListState, Needs};
use config::keyassignment::SpawnTabDomain;
use std::path::PathBuf;
use std::rc::Rc;
use wezterm_sessions::{CommandTemplate, CommandTemplates, TemplateError};
use wezterm_term::{KeyCode, KeyModifiers};

pub const SSH_FIELDS: [&str; 7] = [
    "名称",
    "主机",
    "端口",
    "用户名",
    "认证方式",
    "密码",
    "私钥文件",
];
const AUTH_PASSWORD: &str = "密码";
const AUTH_KEY: &str = "私钥";

pub fn ssh_form(name: &str, host: Option<&SshHost>) -> FormState {
    let title = if host.is_some() {
        "编辑 SSH 会话"
    } else {
        "新建 SSH 会话"
    };
    let blank = SshHost {
        host: String::new(),
        port: None,
        user: String::new(),
        auth: SshAuth::Password,
        password: String::new(),
        key_path: String::new(),
    };
    let h = host.unwrap_or(&blank);
    let auth = match h.auth {
        SshAuth::Password => AUTH_PASSWORD,
        SshAuth::Key => AUTH_KEY,
    };
    let mut state = FormState::new(
        title,
        vec![
            Field::text(SSH_FIELDS[0], name),
            Field::text(SSH_FIELDS[1], &h.host),
            Field::text(
                SSH_FIELDS[2],
                &h.port.map(|p| p.to_string()).unwrap_or_default(),
            )
            .with_placeholder("默认 22"),
            Field::text(SSH_FIELDS[3], &h.user),
            Field::choice(SSH_FIELDS[4], &[AUTH_PASSWORD, AUTH_KEY], auth),
            Field::password(SSH_FIELDS[5], &h.password),
            Field::text(SSH_FIELDS[6], &h.key_path),
        ],
        vec![
            FormButton::Primary("保存".to_string()),
            FormButton::Cancel("取消".to_string()),
            FormButton::Extra("浏览…".to_string(), 6),
            FormButton::Action("测试连接".to_string()),
        ],
    );
    apply_auth_choice(&mut state);
    // A new session starts at the host, the one field that must be filled.
    if host.is_none() {
        state.focus_field(1);
    }
    state
}

/// A blank port is fine and means "not set"; anything else must be a port.
fn parse_port(text: &str) -> Result<Option<u16>, ()> {
    let text = text.trim();
    if text.is_empty() {
        return Ok(None);
    }
    match text.parse::<u16>() {
        Ok(0) | Err(_) => Err(()),
        Ok(port) => Ok(Some(port)),
    }
}

pub fn validate_ssh_form(state: &FormState) -> Vec<(usize, String)> {
    let mut errors = vec![];
    if state.value("主机").trim().is_empty() {
        errors.push((state.index_of("主机").unwrap(), "主机不能为空".to_string()));
    }
    if parse_port(state.value("端口")).is_err() {
        errors.push((
            state.index_of("端口").unwrap(),
            "端口必须是 1–65535 的整数".to_string(),
        ));
    }
    if state.value("认证方式") == AUTH_KEY && state.value("私钥文件").trim().is_empty() {
        errors.push((
            state.index_of("私钥文件").unwrap(),
            "私钥文件不能为空".to_string(),
        ));
    }
    errors
}

/// The node name and host the form describes. Call after validating.
pub fn ssh_form_values(state: &FormState) -> (String, SshHost) {
    let host = state.value("主机").trim().to_string();
    let name = match state.value("名称").trim() {
        "" => host.clone(),
        name => name.to_string(),
    };
    (
        name,
        SshHost {
            host,
            port: parse_port(state.value("端口")).unwrap_or(None),
            user: state.value("用户名").trim().to_string(),
            auth: if state.value("认证方式") == AUTH_KEY {
                SshAuth::Key
            } else {
                SshAuth::Password
            },
            // Spaces can be part of a password.
            password: state.value("密码").to_string(),
            key_path: state.value("私钥文件").trim().to_string(),
        },
    )
}

/// Only the field the chosen method uses can be edited.
pub fn apply_auth_choice(state: &mut FormState) {
    let key = state.value("认证方式") == AUTH_KEY;
    if let Some(i) = state.index_of("密码") {
        state.fields[i].enabled = !key;
    }
    if let Some(i) = state.index_of("私钥文件") {
        state.fields[i].enabled = key;
    }
    if !state
        .fields
        .get(state.focus)
        .map(|f| f.enabled)
        .unwrap_or(true)
    {
        state.focus_next();
    }
}

fn domain_to_string(domain: &SpawnTabDomain) -> String {
    match domain {
        SpawnTabDomain::DefaultDomain | SpawnTabDomain::CurrentPaneDomain => String::new(),
        SpawnTabDomain::DomainName(name) => name.clone(),
        SpawnTabDomain::DomainId(id) => id.to_string(),
    }
}

/// The command field's dropdown actions, by index.
pub const SAVE_AS_TEMPLATE: usize = 0;
pub const MANAGE_TEMPLATES: usize = 1;

/// The templates as a dropdown's picks: listed by name, giving the command.
pub fn template_picks(templates: &CommandTemplates) -> Vec<(String, String)> {
    templates
        .templates
        .iter()
        .map(|t| (t.name.clone(), t.command.clone()))
        .collect()
}

/// The form for a local session; `new` when it is to be created on saving.
/// Its command can be filled in from the templates `templates` gives, and
/// its domain from the picks `domains` gives (see `domain_picks`); each is
/// asked for again whenever its list drops down. `can_browse` when there is
/// a folder dialog to fill the directory in from.
pub fn local_form(
    new: bool,
    name: &str,
    spawn: &SessionSpawn,
    templates: impl Fn() -> CommandTemplates + 'static,
    domains: impl Fn() -> Vec<(String, String)> + 'static,
    can_browse: bool,
) -> FormState {
    let title = if new { "新建会话" } else { "编辑会话" };
    let domain_source = PickSource(Rc::new(domains));
    let mut state = FormState::new(
        title,
        vec![
            Field::text("名称", name),
            Field::text("域", &domain_to_string(&spawn.domain)).with_dropdown(Dropdown {
                button: "选择 ▾".to_string(),
                picks: (domain_source.0)(),
                empty: "没有可用的域".to_string(),
                actions: vec![],
                source: Some(domain_source),
            }),
            directory_field(spawn),
            command_field(spawn, templates),
        ],
        vec![
            FormButton::Primary("保存".to_string()),
            FormButton::Cancel("取消".to_string()),
        ],
    );
    if can_browse {
        add_browse_button(&mut state);
    }
    state
}

/// 目录, holding where `spawn` starts.
fn directory_field(spawn: &SessionSpawn) -> Field {
    Field::text(
        "目录",
        &spawn
            .cwd
            .as_ref()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default(),
    )
}

/// 命令, holding what `spawn` runs, with the command templates that
/// `templates` gives to drop down.
fn command_field(
    spawn: &SessionSpawn,
    templates: impl Fn() -> CommandTemplates + 'static,
) -> Field {
    let source = PickSource(Rc::new(move || template_picks(&templates())));
    let command = spawn
        .args
        .as_ref()
        .and_then(|args| shlex::try_join(args.iter().map(|s| s.as_str())).ok())
        .unwrap_or_default();
    Field::text("命令", &command).with_dropdown(Dropdown {
        button: "模板 ▾".to_string(),
        picks: (source.0)(),
        empty: "还没有模板".to_string(),
        actions: vec![
            DropAction::new("把当前命令存为模板…", true),
            DropAction::new("管理模板…", false),
        ],
        source: Some(source),
    })
}

/// "浏览…" beside 目录, to pick it in the folder dialog.
fn add_browse_button(state: &mut FormState) {
    if let Some(dir) = state.index_of("目录") {
        state
            .buttons
            .push(FormButton::Extra("浏览…".to_string(), dir));
    }
}

/// The form for a WSL session; `new` when it is to be created on saving.
/// Its distribution is picked from `distros`, the installed ones with the
/// default first; a blank user is the distribution's default one. The
/// command and `can_browse` are as for `local_form`.
pub fn wsl_form(
    new: bool,
    name: &str,
    spawn: &SessionSpawn,
    distros: Vec<String>,
    templates: impl Fn() -> CommandTemplates + 'static,
    can_browse: bool,
) -> FormState {
    let title = if new {
        "新建 WSL 会话"
    } else {
        "编辑 WSL 会话"
    };
    let (distro, user) = match &spawn.domain {
        SpawnTabDomain::DomainName(name) => parse_wsl_session_domain(name).unwrap_or_default(),
        _ => Default::default(),
    };
    let distro = if distro.is_empty() {
        distros.first().cloned().unwrap_or_default()
    } else {
        distro
    };
    let picks = distros.iter().map(|d| (d.clone(), d.clone())).collect();
    let mut state = FormState::new(
        title,
        vec![
            Field::text("名称", name),
            Field::text("发行版", &distro).with_dropdown(Dropdown {
                button: "选择 ▾".to_string(),
                picks,
                empty: "没有装 WSL 发行版".to_string(),
                actions: vec![],
                source: None,
            }),
            Field::text("用户", &user).with_placeholder("默认用户"),
            directory_field(spawn),
            command_field(spawn, templates),
        ],
        vec![
            FormButton::Primary("保存".to_string()),
            FormButton::Cancel("取消".to_string()),
        ],
    );
    if can_browse {
        add_browse_button(&mut state);
    }
    state
}

/// What is wrong with a WSL session form; `distros` are the installed
/// distributions.
pub fn validate_wsl_form(state: &FormState, distros: &[String]) -> Vec<(usize, String)> {
    let mut errors = vec![];
    let distro = state.value("发行版").trim();
    if let Some(i) = state.index_of("发行版") {
        if distro.is_empty() {
            errors.push((i, "发行版不能为空".to_string()));
        } else if !distros.iter().any(|d| d == distro) {
            errors.push((i, format!("没有装叫「{distro}」的发行版")));
        }
    }
    let user = state.value("用户").trim();
    if user.contains(char::is_whitespace) || user.contains('@') {
        if let Some(i) = state.index_of("用户") {
            errors.push((i, "用户名不能有空格或 @".to_string()));
        }
    }
    errors.extend(command_errors(state));
    errors
}

/// The node name and spawn a WSL session form describes. Call after
/// validating. A blank name is the distribution's.
pub fn wsl_form_values(state: &FormState, old: &SessionSpawn) -> (String, SessionSpawn) {
    let distro = state.value("发行版").trim();
    let name = match state.value("名称").trim() {
        "" => distro.to_string(),
        name => name.to_string(),
    };
    (
        name,
        SessionSpawn {
            domain: SpawnTabDomain::DomainName(wsl_session_domain(distro, state.value("用户"))),
            cwd: cwd_value(state),
            args: args_value(state),
            env: old.env.clone(),
        },
    )
}

/// The domain a session form says to start in: 域 in a session form, the
/// distribution and user in a WSL session form.
pub fn form_domain(state: &FormState) -> String {
    match state.index_of("发行版") {
        Some(_) => wsl_session_domain(state.value("发行版"), state.value("用户")),
        None => state.value("域").trim().to_string(),
    }
}

/// Whether `spawn` is a WSL session's, edited in `wsl_form`: one that names
/// a distribution as `wsl_session_domain` does.
pub fn is_wsl_session(spawn: &SessionSpawn) -> bool {
    matches!(&spawn.domain, SpawnTabDomain::DomainName(name)
        if parse_wsl_session_domain(name).is_some())
}

/// The 域 dropdown's picks, from the names of the domains there are and
/// the default one's: the default first, which leaves the field blank, then
/// the domains a session can be put in, local first and the rest by name.
pub fn domain_picks(names: &[String], default: &str) -> Vec<(String, String)> {
    // The mux's own, for overlays such as the launcher, and the ones the
    // sidebar's ssh sessions run in, which belong to those sessions.
    let internal = |name: &str| {
        name == "TermWizTerminalDomain"
            || wezterm_sessions::ssh::node_of_domain_name(name).is_some()
    };
    let mut names: Vec<&String> = names.iter().filter(|n| !internal(n)).collect();
    names.sort_by_key(|n| (n.as_str() != "local", n.to_lowercase()));
    std::iter::once((format!("默认（{default}）"), String::new()))
        .chain(names.into_iter().map(|n| (n.clone(), n.clone())))
        .collect()
}

/// Whether a command that isn't blank splits into a program and its
/// arguments.
fn command_parses(command: &str) -> bool {
    shlex::split(command).map_or(false, |a| !a.is_empty())
}

/// What is wrong with a local session form; `domains` are the names of
/// the domains there are.
pub fn validate_local_form(state: &FormState, domains: &[String]) -> Vec<(usize, String)> {
    let mut errors = vec![];
    let domain = state.value("域").trim();
    if !domain.is_empty() && !domains.iter().any(|d| d == domain) {
        if let Some(i) = state.index_of("域") {
            errors.push((i, format!("没有叫「{domain}」的域")));
        }
    }
    errors.extend(command_errors(state));
    errors
}

/// 命令, if it holds something that doesn't split into a program and its
/// arguments.
fn command_errors(state: &FormState) -> Option<(usize, String)> {
    let command = state.value("命令").trim();
    if command.is_empty() || command_parses(command) {
        return None;
    }
    Some((state.index_of("命令")?, "命令无法解析".to_string()))
}

/// Where the form says to start: None for the default.
fn cwd_value(state: &FormState) -> Option<PathBuf> {
    match state.value("目录").trim() {
        "" => None,
        dir => Some(PathBuf::from(dir)),
    }
}

/// What the form says to run: None for the default shell.
fn args_value(state: &FormState) -> Option<Vec<String>> {
    match state.value("命令").trim() {
        "" => None,
        command => shlex::split(command).filter(|a| !a.is_empty()),
    }
}

/// The node name and spawn the form describes. Blank fields mean "the
/// default", as in the prompts this form replaced; `env` is not on the form
/// and is carried over from `old`.
pub fn local_form_values(state: &FormState, old: &SessionSpawn) -> (String, SessionSpawn) {
    let domain = match state.value("域").trim() {
        "" => SpawnTabDomain::DefaultDomain,
        name => SpawnTabDomain::DomainName(name.to_string()),
    };
    (
        state.value("名称").trim().to_string(),
        SessionSpawn {
            domain,
            cwd: cwd_value(state),
            args: args_value(state),
            env: old.env.clone(),
        },
    )
}

/// The form for a command template: a new one when `new`.
pub fn template_form(new: bool, name: &str, command: &str) -> FormState {
    let title = if new {
        "新建命令模板"
    } else {
        "编辑命令模板"
    };
    FormState::new(
        title,
        vec![Field::text("名称", name), Field::text("命令", command)],
        vec![
            FormButton::Primary("保存".to_string()),
            FormButton::Cancel("取消".to_string()),
        ],
    )
}

/// What is wrong with the template form, by field, as saved among
/// `templates` in place of the one called `replacing` (None: a new one).
pub fn validate_template_form(
    state: &FormState,
    templates: &CommandTemplates,
    replacing: Option<&str>,
) -> Vec<(usize, String)> {
    let name = state.index_of("名称").unwrap_or(0);
    let command = state.index_of("命令").unwrap_or(1);
    let mut errors: Vec<(usize, String)> = templates
        .check(state.value("名称"), state.value("命令"), replacing)
        .into_iter()
        .map(|err| match err {
            TemplateError::EmptyName => (name, "名称不能为空".to_string()),
            TemplateError::DuplicateName => (name, "已有同名模板".to_string()),
            TemplateError::EmptyCommand => (command, "命令不能为空".to_string()),
        })
        .collect();
    let text = state.value("命令").trim();
    if !text.is_empty() && !command_parses(text) {
        errors.push((command, "命令无法解析".to_string()));
    }
    errors
}

/// The template the form describes. Call after validating.
pub fn template_form_values(state: &FormState) -> CommandTemplate {
    CommandTemplate {
        name: state.value("名称").trim().to_string(),
        command: state.value("命令").trim().to_string(),
    }
}

/// The template list's actions, by index.
pub const LIST_NEW: usize = 0;
pub const LIST_EDIT: usize = 1;
pub const LIST_DELETE: usize = 2;
pub const LIST_UP: usize = 3;
pub const LIST_DOWN: usize = 4;

/// The dialog the templates are managed in, with row `selected` selected.
pub fn template_list(templates: &CommandTemplates, selected: Option<usize>) -> ListState {
    let rows = templates
        .templates
        .iter()
        .map(|t| ListRow {
            label: t.name.clone(),
            detail: t.command.clone(),
        })
        .collect();
    let mut list = ListState::new(
        "命令模板",
        rows,
        selected,
        "还没有模板，点「新建」添加",
        vec![
            ListAction::new("新建", Needs::Nothing, Some(KeyCode::Insert)),
            ListAction::new("编辑", Needs::Selection, Some(KeyCode::Enter)),
            ListAction::new("删除", Needs::Selection, Some(KeyCode::Delete)),
            ListAction::new("上移", Needs::RowAbove, Some(KeyCode::UpArrow))
                .with_mods(KeyModifiers::ALT),
            ListAction::new("下移", Needs::RowBelow, Some(KeyCode::DownArrow))
                .with_mods(KeyModifiers::ALT),
        ],
    );
    list.hint = "↑↓ 选择　Alt+↑↓ 移动　Enter 编辑　Delete 删除　Insert 新建　Esc 关闭".to_string();
    list
}

/// Asked before a template is deleted.
pub fn delete_template_form(name: &str) -> FormState {
    let mut state = danger_confirm_form("删除命令模板", "", "删除");
    state.message = vec![
        format!("删除模板「{name}」吗？"),
        "用它建好的会话不受影响。".to_string(),
    ];
    state
}

/// Asked before a session that still has terminals running under it is
/// removed from the tree. Only the entry goes; the terminals keep running.
pub fn delete_session_form(name: &str) -> FormState {
    let mut state = danger_confirm_form("删除会话", "", "删除");
    state.message = vec![
        format!("从侧边栏删除「{name}」吗？"),
        "其下正在运行的终端会继续运行，只删除保存的条目。".to_string(),
    ];
    state
}

/// `confirm_form` for something that can't be undone: the button that does
/// it is red.
pub fn danger_confirm_form(title: &str, message: &str, ok: &str) -> FormState {
    let mut state = confirm_form(title, message, ok);
    state.danger = true;
    state
}

pub fn confirm_form(title: &str, message: &str, ok: &str) -> FormState {
    let mut state = FormState::new(
        title,
        vec![],
        vec![
            FormButton::Primary(ok.to_string()),
            FormButton::Cancel("取消".to_string()),
        ],
    );
    // A form draws each message line as a row and has no use for line
    // breaks inside one; blank lines go too, the card spaces itself.
    state.message = message
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(str::to_string)
        .collect();
    state
}

#[cfg(test)]
mod test {
    use super::*;
    use config::keyassignment::SpawnTabDomain;
    use std::cell::RefCell;
    use std::path::PathBuf;

    fn saved() -> SshHost {
        SshHost {
            host: "10.0.0.5".to_string(),
            port: Some(2222),
            user: "root".to_string(),
            auth: SshAuth::Password,
            password: "pw".to_string(),
            key_path: String::new(),
        }
    }

    fn set(state: &mut FormState, label: &str, value: &str) {
        let i = state.index_of(label).unwrap();
        state.fields[i].value = value.to_string();
    }

    #[test]
    fn new_ssh_form_leaves_port_blank() {
        let state = ssh_form("", None);
        let port = state.index_of("端口").unwrap();
        assert_eq!(state.value("端口"), "");
        assert_eq!(state.fields[port].placeholder, "默认 22");
        assert_eq!(state.value("认证方式"), "密码");
        assert_eq!(state.title, "新建 SSH 会话");
        let labels: Vec<&str> = state.fields.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(labels, SSH_FIELDS.to_vec());
    }

    #[test]
    fn an_ssh_form_can_test_the_connection() {
        for state in [ssh_form("", None), ssh_form("web", Some(&saved()))] {
            assert!(
                state
                    .buttons
                    .contains(&FormButton::Action("测试连接".to_string())),
                "{:?}",
                state.buttons
            );
        }
    }

    #[test]
    fn existing_ssh_form_shows_saved_values() {
        let state = ssh_form("web01", Some(&saved()));
        assert_eq!(state.title, "编辑 SSH 会话");
        assert_eq!(state.value("名称"), "web01");
        assert_eq!(state.value("主机"), "10.0.0.5");
        assert_eq!(state.value("端口"), "2222");
        assert_eq!(state.value("用户名"), "root");
        assert_eq!(state.value("密码"), "pw");
    }

    #[test]
    fn empty_host_is_rejected() {
        let state = ssh_form("", None);
        let errors = validate_ssh_form(&state);
        assert_eq!(
            errors,
            vec![(state.index_of("主机").unwrap(), "主机不能为空".to_string())]
        );
    }

    #[test]
    fn port_out_of_range_is_rejected() {
        for bad in ["0", "65536", "abc"] {
            let mut state = ssh_form("", None);
            set(&mut state, "主机", "h");
            set(&mut state, "端口", bad);
            let errors = validate_ssh_form(&state);
            assert_eq!(
                errors,
                vec![(
                    state.index_of("端口").unwrap(),
                    "端口必须是 1–65535 的整数".to_string()
                )],
                "port {bad:?}"
            );
        }
    }

    #[test]
    fn a_typed_port_is_kept() {
        let mut state = ssh_form("", None);
        set(&mut state, "主机", "h");
        set(&mut state, "端口", " 2200 ");
        assert!(validate_ssh_form(&state).is_empty());
        assert_eq!(ssh_form_values(&state).1.port, Some(2200));
    }

    #[test]
    fn key_auth_requires_key_path() {
        let mut state = ssh_form("", None);
        set(&mut state, "主机", "h");
        set(&mut state, "认证方式", "私钥");
        apply_auth_choice(&mut state);
        let errors = validate_ssh_form(&state);
        assert_eq!(
            errors,
            vec![(
                state.index_of("私钥文件").unwrap(),
                "私钥文件不能为空".to_string()
            )]
        );
    }

    #[test]
    fn blank_name_falls_back_to_host() {
        let mut state = ssh_form("", None);
        set(&mut state, "主机", " 10.0.0.9 ");
        set(&mut state, "用户名", " tester ");
        set(&mut state, "密码", " p w ");
        let (name, host) = ssh_form_values(&state);
        assert_eq!(name, "10.0.0.9");
        assert_eq!(host.host, "10.0.0.9");
        assert_eq!(host.user, "tester");
        assert_eq!(host.port, None, "a blank port leaves it to ~/.ssh/config");
        assert_eq!(host.password, " p w ", "passwords are kept verbatim");
        assert_eq!(host.auth, SshAuth::Password);
    }

    #[test]
    fn key_choice_maps_to_key_auth() {
        let mut state = ssh_form("n", None);
        set(&mut state, "主机", "h");
        set(&mut state, "认证方式", "私钥");
        set(&mut state, "私钥文件", r" C:\k\id ");
        let (_, host) = ssh_form_values(&state);
        assert_eq!(host.auth, SshAuth::Key);
        assert_eq!(host.key_path, r"C:\k\id");
    }

    #[test]
    fn auth_choice_toggles_fields() {
        let mut state = ssh_form("", None);
        let pw = state.index_of("密码").unwrap();
        let key = state.index_of("私钥文件").unwrap();
        apply_auth_choice(&mut state);
        assert!(state.fields[pw].enabled);
        assert!(!state.fields[key].enabled);
        set(&mut state, "认证方式", "私钥");
        state.focus = pw;
        apply_auth_choice(&mut state);
        assert!(!state.fields[pw].enabled);
        assert!(state.fields[key].enabled);
        assert_ne!(state.focus, pw, "focus moves off a field that got disabled");
    }

    #[test]
    fn local_form_round_trips_spawn() {
        let old = SessionSpawn {
            domain: SpawnTabDomain::DomainName("main".to_string()),
            cwd: Some(PathBuf::from("D:/work")),
            args: Some(vec!["bash".to_string()]),
            env: vec![("A".to_string(), "1".to_string())]
                .into_iter()
                .collect(),
        };
        let mut state = local_form(
            false,
            "casb",
            &old,
            CommandTemplates::default,
            Vec::new,
            true,
        );
        assert_eq!(state.value("域"), "main");
        assert_eq!(state.value("目录"), "D:/work");
        assert_eq!(state.value("命令"), "bash");
        set(&mut state, "域", "");
        set(&mut state, "目录", " ");
        set(&mut state, "命令", "htop -d 5");
        assert!(validate_local_form(&state, &[]).is_empty());
        let (name, spawn) = local_form_values(&state, &old);
        assert_eq!(name, "casb");
        assert_eq!(spawn.domain, SpawnTabDomain::DefaultDomain);
        assert_eq!(spawn.cwd, None);
        assert_eq!(
            spawn.args,
            Some(vec!["htop".to_string(), "-d".to_string(), "5".to_string()])
        );
        assert_eq!(spawn.env, old.env, "env is not on the form and is kept");
    }

    #[test]
    fn a_local_form_is_titled_for_what_it_does() {
        let spawn = SessionSpawn::default();
        assert_eq!(
            local_form(
                true,
                "新建会话",
                &spawn,
                CommandTemplates::default,
                Vec::new,
                true
            )
            .title,
            "新建会话"
        );
        assert_eq!(
            local_form(
                false,
                "casb",
                &spawn,
                CommandTemplates::default,
                Vec::new,
                true
            )
            .title,
            "编辑会话"
        );
    }

    #[test]
    fn unparsable_command_is_rejected() {
        let mut state = local_form(
            false,
            "x",
            &SessionSpawn::default(),
            CommandTemplates::default,
            Vec::new,
            true,
        );
        set(&mut state, "命令", "echo \"unterminated");
        assert_eq!(
            validate_local_form(&state, &[]),
            vec![(state.index_of("命令").unwrap(), "命令无法解析".to_string())]
        );
    }

    #[test]
    fn deleting_a_session_with_terminals_asks_in_red_and_says_they_keep_running() {
        let state = delete_session_form("web-01");
        assert!(state.danger);
        assert_eq!(state.title, "删除会话");
        assert_eq!(
            state.message,
            vec![
                "从侧边栏删除「web-01」吗？".to_string(),
                "其下正在运行的终端会继续运行，只删除保存的条目。".to_string(),
            ]
        );
        assert_eq!(state.shortcut('y'), Some(true));
    }

    #[test]
    fn a_message_over_several_lines_is_shown_line_by_line() {
        let prompt = crate::sessions::close_prompt(&[("casb".to_string(), 1)]).unwrap();
        let state = confirm_form("关闭窗口", &prompt, "关闭");
        assert_eq!(
            state.message,
            vec![
                "后台还有 1 个终端在运行：".to_string(),
                "    casb（1）".to_string(),
                "全部关闭并退出吗？".to_string(),
            ]
        );
    }

    #[test]
    fn confirm_form_has_message_and_two_buttons() {
        let state = confirm_form("覆盖文件", "远端已有同名文件「a」，覆盖吗？", "覆盖");
        assert!(state.fields.is_empty());
        assert_eq!(
            state.message,
            vec!["远端已有同名文件「a」，覆盖吗？".to_string()]
        );
        assert_eq!(
            state.buttons,
            vec![
                FormButton::Primary("覆盖".to_string()),
                FormButton::Cancel("取消".to_string())
            ]
        );
    }

    fn templates() -> CommandTemplates {
        CommandTemplates {
            templates: vec![
                CommandTemplate {
                    name: "跳板机".to_string(),
                    command: "ssh -J root@jump root@10.1.1.201".to_string(),
                },
                CommandTemplate {
                    name: "日志".to_string(),
                    command: "tail -F /opt/casb/logs/app.log".to_string(),
                },
            ],
        }
    }

    #[test]
    fn the_command_can_be_picked_from_the_templates() {
        let state = local_form(
            true,
            "新建会话",
            &SessionSpawn::default(),
            templates,
            Vec::new,
            true,
        );
        let field = &state.fields[state.index_of("命令").unwrap()];
        let dropdown = field.dropdown.as_ref().expect("a dropdown");
        assert_eq!(dropdown.button, "模板 ▾");
        assert_eq!(
            dropdown.picks,
            vec![
                (
                    "跳板机".to_string(),
                    "ssh -J root@jump root@10.1.1.201".to_string()
                ),
                (
                    "日志".to_string(),
                    "tail -F /opt/casb/logs/app.log".to_string()
                ),
            ]
        );
        assert_eq!(dropdown.empty, "还没有模板");
        assert_eq!(
            dropdown.actions[SAVE_AS_TEMPLATE],
            DropAction::new("把当前命令存为模板…", true)
        );
        assert_eq!(
            dropdown.actions[MANAGE_TEMPLATES],
            DropAction::new("管理模板…", false)
        );
        assert_eq!(template_picks(&templates()), dropdown.picks);
    }

    #[test]
    fn the_templates_are_read_again_each_time_the_list_drops_down() {
        let store = Rc::new(RefCell::new(CommandTemplates::default()));
        let from = Rc::clone(&store);
        let mut state = local_form(
            true,
            "新建会话",
            &SessionSpawn::default(),
            move || from.borrow().clone(),
            Vec::new,
            true,
        );
        let command = state.index_of("命令").unwrap();
        let picks = |state: &FormState| {
            state.fields[command]
                .dropdown
                .as_ref()
                .unwrap()
                .picks
                .clone()
        };
        assert_eq!(picks(&state), vec![]);
        // Added in another window while this form is up.
        *store.borrow_mut() = templates();
        state.open_dropdown(command);
        assert_eq!(picks(&state), template_picks(&templates()));
    }

    fn names(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    #[test]
    fn domain_picks_put_the_default_first_and_leave_out_internal_ones() {
        let picks = domain_picks(
            &names(&[
                "WSL:Ubuntu",
                "sidebar-ssh:3",
                "SSH:web",
                "TermWizTerminalDomain",
                "local",
                "unix",
            ]),
            "unix",
        );
        let pair = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(
            picks,
            vec![
                pair("默认（unix）", ""),
                pair("local", "local"),
                pair("SSH:web", "SSH:web"),
                pair("unix", "unix"),
                pair("WSL:Ubuntu", "WSL:Ubuntu"),
            ]
        );
    }

    #[test]
    fn the_domain_can_be_picked_from_the_domains() {
        let state = local_form(
            true,
            "新建会话",
            &SessionSpawn::default(),
            CommandTemplates::default,
            || domain_picks(&names(&["local", "WSL:Ubuntu"]), "local"),
            true,
        );
        let field = &state.fields[state.index_of("域").unwrap()];
        let dropdown = field.dropdown.as_ref().expect("a dropdown");
        assert_eq!(dropdown.button, "选择 ▾");
        assert_eq!(dropdown.picks.len(), 3);
        assert_eq!(dropdown.picks[0].1, "");
        assert!(dropdown.actions.is_empty());
        assert!(dropdown.source.is_some(), "read afresh each time");
    }

    #[test]
    fn a_domain_there_is_none_of_is_rejected() {
        let known = names(&["local", "WSL:Ubuntu"]);
        let mut state = local_form(
            true,
            "x",
            &SessionSpawn::default(),
            CommandTemplates::default,
            Vec::new,
            true,
        );
        let domain = state.index_of("域").unwrap();
        set(&mut state, "域", "nosuch");
        assert_eq!(
            validate_local_form(&state, &known),
            vec![(domain, "没有叫「nosuch」的域".to_string())]
        );
        set(&mut state, "域", " WSL:Ubuntu ");
        assert!(validate_local_form(&state, &known).is_empty());
        set(&mut state, "域", "");
        assert!(validate_local_form(&state, &known).is_empty());
        // Both fields say what is wrong with them.
        set(&mut state, "域", "nosuch");
        set(&mut state, "命令", "echo \"unterminated");
        assert_eq!(validate_local_form(&state, &known).len(), 2);
    }

    fn distros() -> Vec<String> {
        names(&["Ubuntu", "Debian"])
    }

    #[test]
    fn a_new_wsl_form_starts_on_the_default_distribution() {
        let state = wsl_form(
            true,
            "",
            &SessionSpawn::default(),
            distros(),
            CommandTemplates::default,
            true,
        );
        assert_eq!(state.title, "新建 WSL 会话");
        let labels: Vec<&str> = state.fields.iter().map(|f| f.label.as_str()).collect();
        assert_eq!(labels, vec!["名称", "发行版", "用户", "目录", "命令"]);
        assert_eq!(state.value("发行版"), "Ubuntu");
        assert_eq!(state.value("用户"), "");
        let user = state.index_of("用户").unwrap();
        assert_eq!(state.fields[user].placeholder, "默认用户");
        let distro = &state.fields[state.index_of("发行版").unwrap()];
        let dropdown = distro.dropdown.as_ref().expect("a dropdown");
        assert_eq!(
            dropdown.picks,
            vec![
                ("Ubuntu".to_string(), "Ubuntu".to_string()),
                ("Debian".to_string(), "Debian".to_string())
            ]
        );
        let command = &state.fields[state.index_of("命令").unwrap()];
        assert!(
            command.dropdown.is_some(),
            "templates, as in a session form"
        );
        let dir = state.index_of("目录").unwrap();
        assert!(state
            .buttons
            .contains(&FormButton::Extra("浏览…".to_string(), dir)));
    }

    #[test]
    fn an_existing_wsl_session_fills_its_form() {
        let spawn = SessionSpawn {
            domain: SpawnTabDomain::DomainName("WSL:Debian@root".to_string()),
            cwd: Some(PathBuf::from("/srv/app")),
            args: Some(vec!["htop".to_string(), "-d".to_string(), "5".to_string()]),
            ..SessionSpawn::default()
        };
        let state = wsl_form(
            false,
            "app",
            &spawn,
            distros(),
            CommandTemplates::default,
            false,
        );
        assert_eq!(state.title, "编辑 WSL 会话");
        assert_eq!(state.value("名称"), "app");
        assert_eq!(state.value("发行版"), "Debian");
        assert_eq!(state.value("用户"), "root");
        assert_eq!(state.value("目录"), "/srv/app");
        assert_eq!(state.value("命令"), "htop -d 5");
        assert!(!state
            .buttons
            .iter()
            .any(|b| matches!(b, FormButton::Extra(..))));
    }

    #[test]
    fn a_wsl_form_wants_an_installed_distribution_and_a_plain_user() {
        let blank = |state: &mut FormState| {
            set(state, "发行版", "Ubuntu");
            set(state, "用户", "");
            set(state, "命令", "");
        };
        let mut state = wsl_form(
            true,
            "",
            &SessionSpawn::default(),
            distros(),
            CommandTemplates::default,
            false,
        );
        let distro = state.index_of("发行版").unwrap();
        let user = state.index_of("用户").unwrap();
        blank(&mut state);
        assert!(validate_wsl_form(&state, &distros()).is_empty());
        set(&mut state, "发行版", " ");
        assert_eq!(
            validate_wsl_form(&state, &distros()),
            vec![(distro, "发行版不能为空".to_string())]
        );
        set(&mut state, "发行版", "Arch");
        assert_eq!(
            validate_wsl_form(&state, &distros()),
            vec![(distro, "没有装叫「Arch」的发行版".to_string())]
        );
        blank(&mut state);
        set(&mut state, "用户", "a b");
        assert_eq!(
            validate_wsl_form(&state, &distros()),
            vec![(user, "用户名不能有空格或 @".to_string())]
        );
        set(&mut state, "用户", "me@x");
        assert_eq!(validate_wsl_form(&state, &distros()).len(), 1);
        blank(&mut state);
        set(&mut state, "命令", "echo \"unterminated");
        assert_eq!(
            validate_wsl_form(&state, &distros()),
            vec![(state.index_of("命令").unwrap(), "命令无法解析".to_string())]
        );
    }

    #[test]
    fn the_domain_a_form_starts_in_is_its_own_kind() {
        let mut wsl = wsl_form(
            true,
            "",
            &SessionSpawn::default(),
            distros(),
            CommandTemplates::default,
            false,
        );
        assert_eq!(form_domain(&wsl), "WSL:Ubuntu");
        set(&mut wsl, "发行版", "Debian");
        set(&mut wsl, "用户", "root");
        assert_eq!(form_domain(&wsl), "WSL:Debian@root");
        let spawn = SessionSpawn {
            domain: SpawnTabDomain::DomainName("SSH:web".to_string()),
            ..SessionSpawn::default()
        };
        let local = local_form(
            false,
            "x",
            &spawn,
            CommandTemplates::default,
            Vec::new,
            false,
        );
        assert_eq!(form_domain(&local), "SSH:web");
    }

    #[test]
    fn a_wsl_form_saves_its_distribution_and_user_as_the_domain() {
        let old = SessionSpawn {
            env: vec![("A".to_string(), "1".to_string())]
                .into_iter()
                .collect(),
            ..SessionSpawn::default()
        };
        let mut state = wsl_form(true, "", &old, distros(), CommandTemplates::default, false);
        set(&mut state, "发行版", " Debian ");
        set(&mut state, "用户", " root ");
        set(&mut state, "目录", " /tmp ");
        set(&mut state, "命令", "ls -la");
        let (name, spawn) = wsl_form_values(&state, &old);
        assert_eq!(name, "Debian", "a blank name is the distribution's");
        assert_eq!(
            spawn.domain,
            SpawnTabDomain::DomainName("WSL:Debian@root".to_string())
        );
        assert_eq!(spawn.cwd, Some(PathBuf::from("/tmp")));
        assert_eq!(spawn.args, Some(vec!["ls".to_string(), "-la".to_string()]));
        assert_eq!(spawn.env, old.env);
        set(&mut state, "名称", "开发");
        set(&mut state, "用户", "");
        set(&mut state, "目录", "");
        set(&mut state, "命令", "");
        let (name, spawn) = wsl_form_values(&state, &old);
        assert_eq!(name, "开发");
        assert_eq!(
            spawn.domain,
            SpawnTabDomain::DomainName("WSL:Debian".to_string())
        );
        assert_eq!(spawn.cwd, None);
        assert_eq!(spawn.args, None);
        assert!(is_wsl_session(&spawn));
        assert!(!is_wsl_session(&SessionSpawn::default()));
        let custom = SessionSpawn {
            domain: SpawnTabDomain::DomainName("dev".to_string()),
            ..SessionSpawn::default()
        };
        assert!(!is_wsl_session(&custom), "a config domain of its own name");
    }

    #[test]
    fn the_directory_has_a_browse_button_when_there_is_a_folder_dialog() {
        let spawn = SessionSpawn::default();
        let state = local_form(true, "新建会话", &spawn, templates, Vec::new, true);
        let dir = state.index_of("目录").unwrap();
        assert!(
            state
                .buttons
                .contains(&FormButton::Extra("浏览…".to_string(), dir)),
            "{:?}",
            state.buttons
        );
        let state = local_form(true, "新建会话", &spawn, templates, Vec::new, false);
        assert!(!state
            .buttons
            .iter()
            .any(|b| matches!(b, FormButton::Extra(..))));
    }

    #[test]
    fn a_template_form_is_titled_for_what_it_does() {
        let state = template_form(true, "", "ls -la");
        assert_eq!(state.title, "新建命令模板");
        assert_eq!(state.value("名称"), "");
        assert_eq!(state.value("命令"), "ls -la");
        assert_eq!(state.focus, state.index_of("名称").unwrap());
        let state = template_form(false, "日志", "tail -F a.log");
        assert_eq!(state.title, "编辑命令模板");
        assert_eq!(state.value("名称"), "日志");
        assert_eq!(state.value("命令"), "tail -F a.log");
        assert_eq!(
            state.buttons,
            vec![
                FormButton::Primary("保存".to_string()),
                FormButton::Cancel("取消".to_string()),
            ]
        );
    }

    #[test]
    fn a_template_needs_a_name_and_a_command() {
        let state = template_form(true, " ", "");
        let name = state.index_of("名称").unwrap();
        let command = state.index_of("命令").unwrap();
        assert_eq!(
            validate_template_form(&state, &templates(), None),
            vec![
                (name, "名称不能为空".to_string()),
                (command, "命令不能为空".to_string()),
            ]
        );
    }

    #[test]
    fn a_template_name_must_be_its_own() {
        let state = template_form(true, "日志", "ls");
        let name = state.index_of("名称").unwrap();
        assert_eq!(
            validate_template_form(&state, &templates(), None),
            vec![(name, "已有同名模板".to_string())]
        );
        // Editing 日志 keeps its name.
        assert!(validate_template_form(&state, &templates(), Some("日志")).is_empty());
    }

    #[test]
    fn a_template_command_must_parse() {
        let state = template_form(true, "坏", "echo \"unterminated");
        assert_eq!(
            validate_template_form(&state, &templates(), None),
            vec![(state.index_of("命令").unwrap(), "命令无法解析".to_string())]
        );
    }

    #[test]
    fn template_form_values_are_trimmed() {
        let state = template_form(true, " 新 ", "  ls -la ");
        assert_eq!(
            template_form_values(&state),
            CommandTemplate {
                name: "新".to_string(),
                command: "ls -la".to_string(),
            }
        );
    }

    #[test]
    fn the_template_list_shows_names_and_commands() {
        let list = template_list(&templates(), Some(1));
        assert_eq!(list.title, "命令模板");
        assert_eq!(
            list.rows[0],
            ListRow {
                label: "跳板机".to_string(),
                detail: "ssh -J root@jump root@10.1.1.201".to_string(),
            }
        );
        assert_eq!(list.selected, Some(1));
        assert_eq!(list.empty, "还没有模板，点「新建」添加");
        assert_eq!(
            list.actions[LIST_NEW],
            ListAction::new("新建", Needs::Nothing, Some(KeyCode::Insert))
        );
        assert_eq!(
            list.actions[LIST_EDIT],
            ListAction::new("编辑", Needs::Selection, Some(KeyCode::Enter))
        );
        assert_eq!(
            list.actions[LIST_DELETE],
            ListAction::new("删除", Needs::Selection, Some(KeyCode::Delete))
        );
        assert_eq!(
            list.actions[LIST_UP],
            ListAction::new("上移", Needs::RowAbove, Some(KeyCode::UpArrow))
                .with_mods(KeyModifiers::ALT)
        );
        assert_eq!(
            list.actions[LIST_DOWN],
            ListAction::new("下移", Needs::RowBelow, Some(KeyCode::DownArrow))
                .with_mods(KeyModifiers::ALT)
        );
        assert_eq!(list.actions.len(), 5);
        assert_eq!(list.close, "关闭");
        assert_eq!(
            list.hint,
            "↑↓ 选择　Alt+↑↓ 移动　Enter 编辑　Delete 删除　Insert 新建　Esc 关闭"
        );
    }

    #[test]
    fn deleting_a_template_asks_in_red() {
        let state = delete_template_form("日志");
        assert!(state.danger);
        assert_eq!(state.title, "删除命令模板");
        assert_eq!(
            state.message,
            vec![
                "删除模板「日志」吗？".to_string(),
                "用它建好的会话不受影响。".to_string(),
            ]
        );
        assert_eq!(state.buttons[0], FormButton::Primary("删除".to_string()));
    }
}
