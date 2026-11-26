//! Where a local session's directory lives, judged by its domain, so that
//! the form's "浏览…" can open the folder dialog in the right place and put
//! back a path the domain can use.
//!
//! A WSL domain runs `wsl.exe --cd <dir>`, which takes a Linux path, or a
//! Windows one that WSL translates; the folder dialog sees the distribution
//! as `\\wsl$\<distribution>`. An ssh or tls domain is another machine,
//! which the folder dialog can't see at all.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirHome {
    /// This machine's file system.
    Local,
    /// Inside WSL distribution `.0`.
    Wsl(String),
    /// Another machine: an ssh or tls domain.
    Remote,
}

/// The configured domains, as far as where their directories live goes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Domains {
    /// The domain a session with none named runs in; None for "local".
    pub default: Option<String>,
    /// (domain, distribution) of each WSL domain.
    pub wsl: Vec<(String, String)>,
    /// The ssh and tls domains.
    pub remote: Vec<String>,
}

impl Domains {
    pub fn from_config(config: &config::Config) -> Self {
        Self {
            remote: config
                .ssh_domains()
                .into_iter()
                .map(|d| d.name)
                .chain(config.tls_clients.iter().map(|d| d.name.clone()))
                .collect(),
            ..Self::wsl_only(config)
        }
    }

    /// Only as far as telling WSL domains goes: leaves out the ssh domains,
    /// which take reading `~/.ssh/config`, for when it is asked often, such
    /// as every time the tree is drawn.
    pub fn wsl_only(config: &config::Config) -> Self {
        Self {
            default: config.default_domain.clone(),
            wsl: config
                .wsl_domains()
                .into_iter()
                .map(|d| {
                    let config::WslDomain {
                        name, distribution, ..
                    } = d;
                    // As the mux runs it: the distribution, else the name.
                    let distro = distribution.unwrap_or_else(|| name.clone());
                    (name, distro)
                })
                .collect(),
            remote: vec![],
        }
    }

    /// Whether `domain` (blank: the default one) is a WSL distribution's.
    pub fn is_wsl(&self, domain: &str) -> bool {
        matches!(self.home_of(domain), DirHome::Wsl(_))
    }

    /// Where the directory of a session in domain `domain` lives; blank is
    /// the default domain. A name that is none of these is taken for local.
    pub fn home_of(&self, domain: &str) -> DirHome {
        let domain = match (domain.trim(), &self.default) {
            ("", Some(default)) => default.as_str(),
            ("", None) => return DirHome::Local,
            (domain, _) => domain,
        };
        if let Some((_, distro)) = self.wsl.iter().find(|(name, _)| name == domain) {
            return DirHome::Wsl(distro.clone());
        }
        let sidebar_ssh = wezterm_sessions::ssh::node_of_domain_name(domain).is_some();
        if sidebar_ssh || self.remote.iter().any(|name| name == domain) {
            return DirHome::Remote;
        }
        DirHome::Local
    }
}

/// Whether `path` is a Windows path that doesn't depend on a current
/// directory: on a drive, or on a server.
fn is_windows_absolute(path: &str) -> bool {
    let b = path.as_bytes();
    let drive = b.len() >= 3
        && b[0].is_ascii_alphabetic()
        && b[1] == b':'
        && (b[2] == b'\\' || b[2] == b'/');
    drive || path.starts_with(r"\\")
}

impl DirHome {
    /// Where the folder dialog should open for a directory field holding
    /// `typed`, to be tried in turn: the first that is a folder wins.
    pub fn starts(&self, typed: &str) -> Vec<PathBuf> {
        let typed = typed.trim();
        let DirHome::Wsl(distro) = self else {
            return if typed.is_empty() {
                vec![]
            } else {
                vec![PathBuf::from(typed)]
            };
        };
        let root = format!(r"\\wsl$\{distro}\");
        let mut starts = vec![];
        if let Some(rest) = typed.strip_prefix('/') {
            starts.push(PathBuf::from(format!("{root}{}", rest.replace('/', r"\"))));
        } else if is_windows_absolute(typed) {
            starts.push(PathBuf::from(typed));
        }
        starts.push(PathBuf::from(root));
        starts
    }

    /// What goes in the directory field for folder `picked`; Err says why
    /// the domain can't use it.
    pub fn dir_for(&self, picked: &Path) -> Result<String, String> {
        let DirHome::Wsl(distro) = self else {
            return Ok(picked.display().to_string());
        };
        let text = picked.to_string_lossy().replace('/', r"\");
        let text = if let Some(rest) = text.strip_prefix(r"\\?\UNC\") {
            format!(r"\\{rest}")
        } else if let Some(rest) = text.strip_prefix(r"\\?\") {
            rest.to_string()
        } else {
            text
        };
        let Some(unc) = text.strip_prefix(r"\\") else {
            // On a drive: wsl.exe translates it.
            return Ok(text);
        };
        let mut parts = unc.splitn(3, '\\');
        let server = parts.next().unwrap_or("");
        let share = parts.next().unwrap_or("");
        let rest = parts.next().unwrap_or("").trim_end_matches('\\');
        let in_wsl =
            server.eq_ignore_ascii_case("wsl$") || server.eq_ignore_ascii_case("wsl.localhost");
        if !in_wsl {
            return Err(format!("{distro} 里用不了网络上的文件夹"));
        }
        if !share.eq_ignore_ascii_case(distro) {
            return Err(format!("这个文件夹在 {share} 里，不在 {distro} 里"));
        }
        Ok(format!("/{}", rest.replace('\\', "/")))
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn domains() -> Domains {
        Domains {
            default: None,
            wsl: vec![
                ("WSL:Ubuntu".to_string(), "Ubuntu".to_string()),
                ("dev".to_string(), "Ubuntu-22.04".to_string()),
            ],
            remote: vec!["SSH:web".to_string(), "prod-tls".to_string()],
        }
    }

    fn wsl() -> DirHome {
        DirHome::Wsl("Ubuntu".to_string())
    }

    #[test]
    fn the_domain_says_where_the_directory_lives() {
        let d = domains();
        assert_eq!(d.home_of(""), DirHome::Local);
        assert_eq!(d.home_of("local"), DirHome::Local);
        assert_eq!(d.home_of("unix"), DirHome::Local, "a mux server here");
        assert_eq!(d.home_of(" WSL:Ubuntu "), wsl());
        assert_eq!(d.home_of("dev"), DirHome::Wsl("Ubuntu-22.04".to_string()));
        assert_eq!(d.home_of("SSH:web"), DirHome::Remote);
        assert_eq!(d.home_of("prod-tls"), DirHome::Remote);
        assert_eq!(d.home_of("sidebar-ssh:12"), DirHome::Remote);
    }

    #[test]
    fn a_blank_domain_is_the_default_one() {
        let mut d = domains();
        d.default = Some("WSL:Ubuntu".to_string());
        assert_eq!(d.home_of(" "), wsl());
        d.default = Some("SSH:web".to_string());
        assert_eq!(d.home_of(""), DirHome::Remote);
    }

    #[test]
    fn wsl_domains_come_from_the_config_with_their_distribution() {
        let mut config = config::Config::default();
        config.wsl_domains = Some(vec![
            config::WslDomain {
                name: "WSL:Ubuntu".to_string(),
                distribution: Some("Ubuntu".to_string()),
                username: None,
                default_cwd: None,
                default_prog: None,
            },
            // No distribution: wsl.exe is given the domain's name.
            config::WslDomain {
                name: "Debian".to_string(),
                distribution: None,
                username: None,
                default_cwd: None,
                default_prog: None,
            },
        ]);
        config.ssh_domains = Some(vec![config::SshDomain {
            name: "SSH:web".to_string(),
            ..Default::default()
        }]);
        config.default_domain = Some("WSL:Ubuntu".to_string());
        let d = Domains::from_config(&config);
        assert_eq!(
            d.wsl,
            vec![
                ("WSL:Ubuntu".to_string(), "Ubuntu".to_string()),
                ("Debian".to_string(), "Debian".to_string()),
            ]
        );
        assert_eq!(d.remote, vec!["SSH:web".to_string()]);
        assert_eq!(d.default.as_deref(), Some("WSL:Ubuntu"));
    }

    #[test]
    fn whether_a_domain_is_wsl_goes_by_the_config_not_the_name() {
        let mut d = domains();
        assert!(d.is_wsl("dev"), "named as the user pleased");
        assert!(d.is_wsl("WSL:Ubuntu"));
        assert!(!d.is_wsl("WSL:Gone"), "named like one, but there is none");
        assert!(!d.is_wsl("local"));
        assert!(!d.is_wsl("SSH:web"));
        assert!(!d.is_wsl(""));
        d.default = Some("dev".to_string());
        assert!(d.is_wsl(""), "blank is the default domain");
    }

    #[test]
    fn wsl_only_reads_no_more_than_it_needs() {
        let mut config = config::Config::default();
        config.wsl_domains = Some(vec![config::WslDomain {
            name: "dev".to_string(),
            distribution: Some("Ubuntu-22.04".to_string()),
            username: None,
            default_cwd: None,
            default_prog: None,
        }]);
        config.ssh_domains = Some(vec![config::SshDomain {
            name: "SSH:web".to_string(),
            ..Default::default()
        }]);
        config.default_domain = Some("dev".to_string());
        let d = Domains::wsl_only(&config);
        assert_eq!(d.wsl, vec![("dev".to_string(), "Ubuntu-22.04".to_string())]);
        assert_eq!(d.default.as_deref(), Some("dev"));
        assert!(d.remote.is_empty());
    }

    #[test]
    fn a_local_dialog_starts_at_the_folder_typed() {
        assert_eq!(
            DirHome::Local.starts(r" D:\work dir "),
            vec![PathBuf::from(r"D:\work dir")]
        );
        assert_eq!(DirHome::Local.starts("  "), Vec::<PathBuf>::new());
        assert_eq!(
            DirHome::Local.dir_for(Path::new(r"D:\中文 目录")),
            Ok(r"D:\中文 目录".to_string())
        );
    }

    #[test]
    fn a_wsl_dialog_starts_inside_the_distribution() {
        assert_eq!(
            wsl().starts("/home/me/proj"),
            vec![
                PathBuf::from(r"\\wsl$\Ubuntu\home\me\proj"),
                PathBuf::from(r"\\wsl$\Ubuntu\"),
            ]
        );
        // A Windows path, which wsl.exe also takes, is tried as it is.
        assert_eq!(
            wsl().starts(r"D:\work"),
            vec![PathBuf::from(r"D:\work"), PathBuf::from(r"\\wsl$\Ubuntu\")]
        );
        // Nothing, or something only the shell can expand: the root.
        assert_eq!(wsl().starts(""), vec![PathBuf::from(r"\\wsl$\Ubuntu\")]);
        assert_eq!(
            wsl().starts("~/proj"),
            vec![PathBuf::from(r"\\wsl$\Ubuntu\")]
        );
    }

    #[test]
    fn a_folder_inside_the_distribution_becomes_a_linux_path() {
        assert_eq!(
            wsl().dir_for(Path::new(r"\\wsl$\Ubuntu\home\me\中文 目录")),
            Ok("/home/me/中文 目录".to_string())
        );
        // As newer Windows names it, and in whatever case.
        assert_eq!(
            wsl().dir_for(Path::new(r"\\wsl.localhost\ubuntu\opt\app\")),
            Ok("/opt/app".to_string())
        );
        assert_eq!(
            wsl().dir_for(Path::new(r"\\?\UNC\wsl$\Ubuntu\srv")),
            Ok("/srv".to_string())
        );
        assert_eq!(
            wsl().dir_for(Path::new(r"\\wsl$\Ubuntu")),
            Ok("/".to_string())
        );
    }

    #[test]
    fn a_folder_on_a_drive_is_kept_for_wsl_to_translate() {
        assert_eq!(
            wsl().dir_for(Path::new(r"C:\Users\me")),
            Ok(r"C:\Users\me".to_string())
        );
    }

    #[test]
    fn a_folder_wsl_cannot_reach_is_refused() {
        assert_eq!(
            wsl().dir_for(Path::new(r"\\wsl$\docker-desktop\tmp")),
            Err("这个文件夹在 docker-desktop 里，不在 Ubuntu 里".to_string())
        );
        assert_eq!(
            wsl().dir_for(Path::new(r"\\fileserver\share\x")),
            Err("Ubuntu 里用不了网络上的文件夹".to_string())
        );
    }
}
