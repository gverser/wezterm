//! The ssh session form's "测试连接": connect with what the form holds and
//! log in once, then hang up, without opening a terminal.
//!
//! The connection is set up exactly as the session's would be
//! (`ssh_domain_for`), so that what works here works there. Prompts are
//! answered from the form and never guessed at twice: a wrong password tried
//! over and over is how accounts get locked.

use crate::sessions::ssh::{ssh_domain_for, user_ssh_config, SshAuth, SshHost};
use crate::sessions::NodeId;
use std::time::Duration;
use wezterm_ssh::{AuthenticationPrompt, HostVerificationEvent, Session, SessionEvent};

/// Who and where, as the status line names them: `user@host:port`, leaving
/// out what the form leaves to the defaults.
pub fn target(host: &SshHost) -> String {
    let mut target = String::new();
    let user = host.user.trim();
    if !user.is_empty() {
        target.push_str(user);
        target.push('@');
    }
    target.push_str(host.host.trim());
    if let Some(port) = host.port {
        target.push_str(&format!(":{port}"));
    }
    target
}

/// Answers a test login's prompts from the form.
pub struct ProbeAuth {
    key: bool,
    password: String,
    tried: bool,
}

impl ProbeAuth {
    pub fn new(host: &SshHost) -> Self {
        Self {
            key: host.auth == SshAuth::Key,
            password: host.password.clone(),
            tried: false,
        }
    }

    /// The answers to `prompts`, or why the login can't go on.
    pub fn answer(&mut self, prompts: &[AuthenticationPrompt]) -> Result<Vec<String>, String> {
        let mut answers = vec![];
        for prompt in prompts {
            // Asked here, for the key on this machine, not by the server.
            if prompt.prompt.to_lowercase().contains("passphrase") {
                return Err(
                    "这个私钥设了口令，测试连接没法输入；打开会话时会在终端里问".to_string()
                );
            }
            if !mux::ssh::is_password_prompt(prompt) {
                return Err(format!(
                    "服务器还要求回答「{}」，测试里答不了",
                    prompt.prompt.trim()
                ));
            }
            if self.key {
                return Err("服务器没有接受这个私钥，还在要密码".to_string());
            }
            if self.tried {
                return Err("密码不对".to_string());
            }
            if self.password.is_empty() {
                return Err("服务器要密码，但没填密码".to_string());
            }
            self.tried = true;
            answers.push(self.password.clone());
        }
        Ok(answers)
    }
}

/// How long the server gets for each step: answering, then each reply.
const STEP_TIMEOUT: Duration = Duration::from_secs(15);

enum Next {
    Event(SessionEvent),
    Closed,
    TimedOut,
}

/// The next event, giving up after `wait` if there is one.
fn next_event(events: &smol::channel::Receiver<SessionEvent>, wait: Option<Duration>) -> Next {
    smol::block_on(async {
        let next = async {
            match events.recv().await {
                Ok(event) => Next::Event(event),
                Err(_) => Next::Closed,
            }
        };
        match wait {
            Some(wait) => {
                smol::future::or(next, async {
                    smol::Timer::after(wait).await;
                    Next::TimedOut
                })
                .await
            }
            None => next.await,
        }
    })
}

/// Connect to `host` and log in, then hang up; Err says what went wrong.
/// A host not seen before is put to `ask`, which must answer it. Blocks
/// until done: run it on a thread of its own.
pub fn run(host: &SshHost, ask: impl Fn(HostVerificationEvent)) -> Result<(), String> {
    let domain = ssh_domain_for(NodeId(0), host, &user_ssh_config(&host.host));
    let config = mux::ssh::ssh_domain_to_ssh_config(&domain)
        .map_err(|err| wezterm_ssh::describe_error(&err))?;
    let (session, events) =
        Session::connect(config).map_err(|err| wezterm_ssh::describe_error(&err))?;
    let mut auth = ProbeAuth::new(host);
    let mut wait = Some(STEP_TIMEOUT);
    loop {
        let event = match next_event(&events, wait) {
            Next::Event(event) => event,
            Next::Closed => return Err("连接断开了，没能登录".to_string()),
            Next::TimedOut => {
                return Err(format!("{} 秒没有回应，连接放弃了", STEP_TIMEOUT.as_secs()))
            }
        };
        wait = Some(STEP_TIMEOUT);
        match event {
            SessionEvent::Banner(_) => {}
            SessionEvent::HostVerify(verify) => {
                ask(verify);
                // However long the user takes to decide.
                wait = None;
            }
            SessionEvent::Authenticate(prompt) => {
                let answers = auth.answer(&prompt.prompts)?;
                smol::block_on(prompt.answer(answers))
                    .map_err(|err| wezterm_ssh::describe_error(&err))?;
            }
            SessionEvent::HostVerificationFailed(failed) => {
                return Err(format!(
                    "{} 的主机密钥和 known_hosts 里记的不一样，可能被冒充，没有登录",
                    failed.remote_address
                ));
            }
            SessionEvent::Error(err) => return Err(err),
            SessionEvent::Authenticated => {
                drop(session);
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn host(auth: SshAuth, password: &str) -> SshHost {
        SshHost {
            host: "10.0.0.5".to_string(),
            port: Some(2222),
            user: "root".to_string(),
            auth,
            password: password.to_string(),
            key_path: String::new(),
        }
    }

    fn prompt(text: &str, echo: bool) -> AuthenticationPrompt {
        AuthenticationPrompt {
            prompt: text.to_string(),
            echo,
        }
    }

    #[test]
    fn the_target_leaves_out_what_the_form_leaves_blank() {
        assert_eq!(target(&host(SshAuth::Password, "")), "root@10.0.0.5:2222");
        let mut h = host(SshAuth::Password, "");
        h.user = " ".to_string();
        h.port = None;
        h.host = " web ".to_string();
        assert_eq!(target(&h), "web");
    }

    #[test]
    fn the_password_is_given_once() {
        let mut auth = ProbeAuth::new(&host(SshAuth::Password, "pw"));
        let ask = [prompt("Password: ", false)];
        assert_eq!(auth.answer(&ask), Ok(vec!["pw".to_string()]));
        // Asked again: it was wrong, and isn't tried again.
        assert_eq!(auth.answer(&ask), Err("密码不对".to_string()));
    }

    #[test]
    fn without_a_password_there_is_nothing_to_give() {
        let mut auth = ProbeAuth::new(&host(SshAuth::Password, ""));
        assert_eq!(
            auth.answer(&[prompt("root@web's password:", false)]),
            Err("服务器要密码，但没填密码".to_string())
        );
    }

    #[test]
    fn a_key_login_asked_for_a_password_had_its_key_refused() {
        let mut auth = ProbeAuth::new(&host(SshAuth::Key, "pw"));
        assert_eq!(
            auth.answer(&[prompt("Password: ", false)]),
            Err("服务器没有接受这个私钥，还在要密码".to_string())
        );
    }

    #[test]
    fn other_questions_cannot_be_answered() {
        let mut auth = ProbeAuth::new(&host(SshAuth::Password, "pw"));
        assert_eq!(
            auth.answer(&[prompt("Verification code: ", true)]),
            Err("服务器还要求回答「Verification code:」，测试里答不了".to_string())
        );
    }

    #[test]
    fn a_key_with_a_passphrase_cannot_be_unlocked_here() {
        let mut auth = ProbeAuth::new(&host(SshAuth::Key, ""));
        assert_eq!(
            auth.answer(&[prompt("Passphrase for key (D:/k): ", false)]),
            Err("这个私钥设了口令，测试连接没法输入；打开会话时会在终端里问".to_string())
        );
    }

    #[test]
    fn no_prompts_need_no_answers() {
        let mut auth = ProbeAuth::new(&host(SshAuth::Password, "pw"));
        assert_eq!(auth.answer(&[]), Ok(vec![]));
    }
}
