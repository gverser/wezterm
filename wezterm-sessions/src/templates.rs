//! Command templates: named commands that the session form's 命令 field can
//! be filled in from, kept in `$DATA_DIR/command_templates.json`.
//!
//! The file is read afresh whenever the templates are wanted rather than
//! kept in memory, so that every window, and every gui process, shows the
//! same list.

use crate::store::{load_json_or_default, save_json};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommandTemplate {
    pub name: String,
    pub command: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct CommandTemplates {
    /// In the order they are listed in: the order they were added, unless
    /// moved since.
    #[serde(default)]
    pub templates: Vec<CommandTemplate>,
}

/// Why a template can't be saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TemplateError {
    EmptyName,
    EmptyCommand,
    /// Another template already has this name.
    DuplicateName,
}

impl CommandTemplates {
    pub fn find(&self, name: &str) -> Option<&CommandTemplate> {
        self.templates.iter().find(|t| t.name == name)
    }

    /// What is wrong with saving `name` and `command`, in place of the
    /// template called `replacing` or, with None, as a new one. Empty when
    /// nothing is. Names are compared trimmed; keeping a template's own name
    /// is not a clash.
    pub fn check(&self, name: &str, command: &str, replacing: Option<&str>) -> Vec<TemplateError> {
        let name = name.trim();
        let mut errors = vec![];
        if name.is_empty() {
            errors.push(TemplateError::EmptyName);
        } else if replacing != Some(name) && self.find(name).is_some() {
            errors.push(TemplateError::DuplicateName);
        }
        if command.trim().is_empty() {
            errors.push(TemplateError::EmptyCommand);
        }
        errors
    }

    /// Save `template`, trimmed, in place of the one called `replacing`,
    /// where it was in the list; added at the end when `replacing` is None,
    /// or names a template that is no longer there.
    pub fn put(
        &mut self,
        template: CommandTemplate,
        replacing: Option<&str>,
    ) -> Result<(), TemplateError> {
        if let Some(err) = self
            .check(&template.name, &template.command, replacing)
            .into_iter()
            .next()
        {
            return Err(err);
        }
        let template = CommandTemplate {
            name: template.name.trim().to_string(),
            command: template.command.trim().to_string(),
        };
        let at = replacing.and_then(|old| self.templates.iter().position(|t| t.name == old));
        match at {
            Some(i) => self.templates[i] = template,
            None => self.templates.push(template),
        }
        Ok(())
    }

    /// Move the template called `name` down the list (`delta > 0`) or up,
    /// stopping at the ends. Returns whether it moved.
    pub fn move_by(&mut self, name: &str, delta: isize) -> bool {
        let Some(from) = self.templates.iter().position(|t| t.name == name) else {
            return false;
        };
        let last = self.templates.len() as isize - 1;
        let to = (from as isize + delta).clamp(0, last) as usize;
        if to == from {
            return false;
        }
        let template = self.templates.remove(from);
        self.templates.insert(to, template);
        true
    }

    /// Returns whether there was such a template.
    pub fn remove(&mut self, name: &str) -> bool {
        let before = self.templates.len();
        self.templates.retain(|t| t.name != name);
        self.templates.len() != before
    }
}

pub fn command_templates_file_name() -> PathBuf {
    config::DATA_DIR.join("command_templates.json")
}

/// None when the file is missing; one that won't parse is moved aside to
/// `.json.bad`, like `sessions.json`.
pub fn load_command_templates_from(path: &Path) -> CommandTemplates {
    load_json_or_default(path, "command templates")
}

pub fn save_command_templates_to(path: &Path, templates: &CommandTemplates) -> anyhow::Result<()> {
    save_json(path, templates)
}

pub fn load_command_templates() -> CommandTemplates {
    load_command_templates_from(&command_templates_file_name())
}

/// A failed write is logged: the form that asked has already closed.
pub fn save_command_templates(templates: &CommandTemplates) {
    let path = command_templates_file_name();
    if let Err(err) = save_command_templates_to(&path, templates) {
        log::error!("failed to save {}: {err:#}", path.display());
    }
}

#[cfg(test)]
mod test {
    use super::*;

    fn t(name: &str, command: &str) -> CommandTemplate {
        CommandTemplate {
            name: name.to_string(),
            command: command.to_string(),
        }
    }

    fn two() -> CommandTemplates {
        CommandTemplates {
            templates: vec![t("跳板机", "ssh -J jump host"), t("日志", "tail -F a.log")],
        }
    }

    #[test]
    fn a_missing_file_has_no_templates() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("command_templates.json");
        assert_eq!(
            load_command_templates_from(&path),
            CommandTemplates::default()
        );
    }

    #[test]
    fn saving_and_loading_keeps_the_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("command_templates.json");
        let mut templates = two();
        templates.templates.push(t("甲", "echo \"a b\""));
        save_command_templates_to(&path, &templates).unwrap();
        assert_eq!(load_command_templates_from(&path), templates);
    }

    #[test]
    fn a_corrupt_file_is_moved_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("command_templates.json");
        std::fs::write(&path, "{not json").unwrap();
        assert_eq!(
            load_command_templates_from(&path),
            CommandTemplates::default()
        );
        assert!(dir.path().join("command_templates.json.bad").exists());
        assert!(!path.exists());
    }

    #[test]
    fn find_looks_up_by_name() {
        let templates = two();
        assert_eq!(templates.find("日志"), Some(&t("日志", "tail -F a.log")));
        assert_eq!(templates.find("没有"), None);
    }

    #[test]
    fn check_wants_a_name_and_a_command() {
        let templates = two();
        assert_eq!(
            templates.check(" ", "", None),
            vec![TemplateError::EmptyName, TemplateError::EmptyCommand]
        );
        assert_eq!(templates.check("新", "ls", None), vec![]);
    }

    #[test]
    fn check_rejects_another_templates_name() {
        let templates = two();
        assert_eq!(
            templates.check("日志", "ls", None),
            vec![TemplateError::DuplicateName]
        );
        assert_eq!(
            templates.check(" 日志 ", "ls", Some("跳板机")),
            vec![TemplateError::DuplicateName]
        );
        // Its own name is fine when editing it.
        assert_eq!(templates.check("日志", "ls", Some("日志")), vec![]);
    }

    #[test]
    fn put_adds_at_the_end() {
        let mut templates = two();
        templates.put(t("新", "ls"), None).unwrap();
        assert_eq!(templates.templates.last(), Some(&t("新", "ls")));
        assert_eq!(templates.templates.len(), 3);
    }

    #[test]
    fn put_replaces_in_place() {
        let mut templates = two();
        templates.put(t("跳板", "ssh x"), Some("跳板机")).unwrap();
        assert_eq!(
            templates.templates,
            vec![t("跳板", "ssh x"), t("日志", "tail -F a.log")]
        );
    }

    #[test]
    fn put_adds_when_the_replaced_one_has_gone() {
        let mut templates = two();
        templates.put(t("新", "ls"), Some("别的窗口删了")).unwrap();
        assert_eq!(templates.templates.len(), 3);
    }

    #[test]
    fn put_refuses_what_check_refuses() {
        let mut templates = two();
        assert_eq!(
            templates.put(t("日志", "ls"), None),
            Err(TemplateError::DuplicateName)
        );
        assert_eq!(
            templates.put(t("x", " "), None),
            Err(TemplateError::EmptyCommand)
        );
        assert_eq!(templates, two());
    }

    #[test]
    fn move_by_moves_a_template_up_or_down() {
        let mut templates = two();
        templates.templates.push(t("甲", "echo a"));
        assert!(templates.move_by("甲", -1));
        assert_eq!(
            templates.templates,
            vec![
                t("跳板机", "ssh -J jump host"),
                t("甲", "echo a"),
                t("日志", "tail -F a.log")
            ]
        );
        assert!(templates.move_by("跳板机", 1));
        assert_eq!(
            templates.templates,
            vec![
                t("甲", "echo a"),
                t("跳板机", "ssh -J jump host"),
                t("日志", "tail -F a.log")
            ]
        );
    }

    #[test]
    fn move_by_stops_at_the_ends() {
        let mut templates = two();
        assert!(!templates.move_by("跳板机", -1));
        assert!(!templates.move_by("日志", 1));
        assert!(!templates.move_by("没有", 1));
        assert_eq!(templates, two());
        // Further than there is goes as far as there is.
        assert!(templates.move_by("跳板机", 5));
        assert_eq!(
            templates.templates,
            vec![t("日志", "tail -F a.log"), t("跳板机", "ssh -J jump host")]
        );
    }

    #[test]
    fn remove_says_whether_there_was_one() {
        let mut templates = two();
        assert!(templates.remove("跳板机"));
        assert!(!templates.remove("跳板机"));
        assert_eq!(templates.templates, vec![t("日志", "tail -F a.log")]);
    }
}
