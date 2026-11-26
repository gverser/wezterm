//! The command templates behind the session form's 命令 dropdown: saving the
//! command typed there as one, and the dialog they are managed in.
//!
//! Each of these takes the session form's place while it is up, and puts the
//! form back when it is done, with what was typed in it kept and its
//! dropdown showing the templates as they now are.

use crate::sessions::forms;
use crate::termwindow::form::FormModal;
use crate::termwindow::list_modal::ListModal;
use crate::TermWindow;
use std::rc::Rc;
use wezterm_sessions::templates::{load_command_templates, save_command_templates};
use wezterm_sessions::CommandTemplate;

/// Puts the session form back up.
type Back = Rc<dyn Fn(&mut TermWindow)>;

/// Where a template form goes when it closes: given the name it saved
/// under, or None when it was cancelled.
type Done = Rc<dyn Fn(&mut TermWindow, Option<String>)>;

impl TermWindow {
    /// Carry out action `action` of the session form's command dropdown;
    /// the form is the modal that is up, `command` what its command field
    /// holds. Its list reads the templates again when it next drops down.
    pub(crate) fn command_template_action(&mut self, action: usize, command: &str) {
        let Some(form) = self.get_modal() else {
            return;
        };
        let back: Back = Rc::new(move |tw: &mut TermWindow| tw.set_modal(Rc::clone(&form)));
        match action {
            forms::SAVE_AS_TEMPLATE => {
                let done: Done = Rc::new(move |tw, _| back(tw));
                self.edit_command_template(None, command.trim(), done);
            }
            forms::MANAGE_TEMPLATES => self.show_command_templates(back, None),
            _ => {}
        }
    }

    /// The form for a new template with `command` filled in, or with `old`
    /// for editing it.
    fn edit_command_template(&mut self, old: Option<CommandTemplate>, command: &str, done: Done) {
        let replacing = old.as_ref().map(|t| t.name.clone());
        let state = match &old {
            Some(t) => forms::template_form(false, &t.name, &t.command),
            None => forms::template_form(true, "", command),
        };
        let validate_replacing = replacing.clone();
        let cancelled = Rc::clone(&done);
        let form = FormModal::new(state)
            .validate(move |state| {
                forms::validate_template_form(
                    state,
                    &load_command_templates(),
                    validate_replacing.as_deref(),
                )
            })
            .on_submit(move |state, tw| {
                let template = forms::template_form_values(state);
                let name = template.name.clone();
                // Read again: another window may have changed them since.
                let mut templates = load_command_templates();
                match templates.put(template, replacing.as_deref()) {
                    Ok(()) => save_command_templates(&templates),
                    Err(err) => log::error!("not saving command template {name:?}: {err:?}"),
                }
                done(tw, Some(name));
            })
            .on_cancel(move |tw| cancelled(tw, None));
        self.open_form(form);
    }

    /// The dialog the templates are managed in, with row `selected`
    /// selected. Closing it goes `back`.
    fn show_command_templates(&mut self, back: Back, selected: Option<usize>) {
        let templates = load_command_templates();
        let names: Vec<String> = templates.templates.iter().map(|t| t.name.clone()).collect();
        let on_close = Rc::clone(&back);
        let list = ListModal::new(forms::template_list(&templates, selected))
            .on_action(move |action, selected, tw| {
                let back = Rc::clone(&back);
                // Back to this list, on the template just saved, or else
                // where the selection was.
                let reopen: Done = Rc::new(move |tw, saved| {
                    let at = saved
                        .and_then(|name| {
                            load_command_templates()
                                .templates
                                .iter()
                                .position(|t| t.name == name)
                        })
                        .or(selected);
                    tw.show_command_templates(Rc::clone(&back), at);
                });
                let name = selected.and_then(|i| names.get(i).cloned());
                match action {
                    forms::LIST_NEW => tw.edit_command_template(None, "", reopen),
                    forms::LIST_EDIT => {
                        let old = name.and_then(|n| load_command_templates().find(&n).cloned());
                        match old {
                            Some(old) => tw.edit_command_template(Some(old), "", reopen),
                            // Gone since the list was drawn.
                            None => reopen(tw, None),
                        }
                    }
                    forms::LIST_DELETE => {
                        if let Some(name) = name {
                            tw.confirm_delete_command_template(name, reopen);
                        }
                    }
                    forms::LIST_UP | forms::LIST_DOWN => {
                        if let Some(name) = name {
                            let delta = if action == forms::LIST_UP { -1 } else { 1 };
                            let mut templates = load_command_templates();
                            if templates.move_by(&name, delta) {
                                save_command_templates(&templates);
                            }
                            reopen(tw, Some(name));
                        }
                    }
                    _ => {}
                }
            })
            .on_close(move |tw| on_close(tw));
        self.set_modal(Rc::new(list));
    }

    fn confirm_delete_command_template(&mut self, name: String, done: Done) {
        let cancelled = Rc::clone(&done);
        let form = FormModal::new(forms::delete_template_form(&name))
            .on_submit(move |_, tw| {
                let mut templates = load_command_templates();
                if templates.remove(&name) {
                    save_command_templates(&templates);
                }
                done(tw, None);
            })
            .on_cancel(move |tw| cancelled(tw, None));
        self.open_form(form);
    }
}
