//! The ssh session form's "测试连接" on screen: the form says how the test is
//! going and how it went, and a host not seen before is asked about in a
//! form of its own, after which the ssh form comes back as it was.
//!
//! The test itself, which blocks, runs on a thread of its own
//! (`sessions::ssh_probe`); what it finds comes back through the window.

use crate::sessions::{forms, ssh_probe};
use crate::termwindow::form::{FormModal, FormState, StatusKind};
use crate::termwindow::modal::Modal;
use crate::termwindow::TermWindowNotif;
use crate::TermWindow;
use ::window::WindowOps;
use std::cell::RefCell;
use std::rc::Rc;
use wezterm_ssh::HostVerificationEvent;

/// Which modal `modal` is, to tell later whether it is still the one up.
fn modal_id(modal: &Rc<dyn Modal>) -> usize {
    Rc::as_ptr(modal) as *const () as usize
}

impl TermWindow {
    /// Connect and log in with what the ssh form `state` holds, which is
    /// the modal that is up; the form shows how it goes.
    pub(crate) fn test_ssh_connection(&mut self, state: &FormState) {
        let Some(form) = self.get_modal() else {
            return;
        };
        let Some(window) = self.window.clone() else {
            return;
        };
        let asked = modal_id(&form);
        let (_, host) = forms::ssh_form_values(state);
        let target = ssh_probe::target(&host);
        if let Some(form) = form.downcast_ref::<FormModal>() {
            form.set_status(StatusKind::Busy, &format!("正在连接 {target} …"), self);
        }
        std::thread::spawn(move || {
            let asking = window.clone();
            let result = ssh_probe::run(&host, move |verify| {
                asking.notify(TermWindowNotif::Apply(Box::new(move |tw| {
                    tw.confirm_test_host(asked, verify)
                })));
            });
            window.notify(TermWindowNotif::Apply(Box::new(move |tw| {
                // The form may have been closed meanwhile.
                let Some(modal) = tw.get_modal().filter(|m| modal_id(m) == asked) else {
                    return;
                };
                let Some(form) = modal.downcast_ref::<FormModal>() else {
                    return;
                };
                match result {
                    Ok(()) => {
                        form.set_status(StatusKind::Ok, &format!("连接成功：{target} 登录通过"), tw)
                    }
                    Err(why) => {
                        form.set_status(StatusKind::Failed, &format!("测试失败：{why}"), tw)
                    }
                }
            })));
        });
    }

    /// Ask whether to trust a host the test hasn't seen before, in place of
    /// the ssh form `asked`, which comes back either way.
    fn confirm_test_host(&mut self, asked: usize, verify: HostVerificationEvent) {
        let Some(form) = self.get_modal().filter(|m| modal_id(m) == asked) else {
            // The form has gone: there is no one to ask.
            let _ = verify.try_answer(false);
            return;
        };
        let message = verify.message.clone();
        let verify = Rc::new(RefCell::new(Some(verify)));
        let answer = Rc::new(move |trust: bool, tw: &mut TermWindow| {
            if let Some(verify) = verify.borrow_mut().take() {
                let _ = verify.try_answer(trust);
            }
            tw.set_modal(Rc::clone(&form));
        });
        let declined = Rc::clone(&answer);
        let confirm = FormModal::new(forms::confirm_form("确认主机指纹", &message, "信任并继续"))
            .on_submit(move |_, tw| answer(true, tw))
            .on_cancel(move |tw| declined(false, tw));
        self.open_form(confirm);
    }
}
