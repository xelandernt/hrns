use std::ops::Range;

use crate::acp::AgentCommand;
use crate::skills::Skill;
use crate::subagents::SubAgent;
use crate::theme;

use super::{
    App, CODE_MODE_CHOICES, COMMANDS, Completion, DETAILS_CHOICES, Suggestion, SuggestionKind,
};

impl App {
    pub(super) fn refresh_completion(&mut self) {
        if self.draft.is_shell() {
            self.completion = self.shell_completion();
            return;
        }
        #[cfg(not(target_family = "wasm"))]
        if let Some(completion) = self.file_completion() {
            self.completion = Some(completion);
            return;
        }

        let input = self.draft.text();
        let base = queued_tail_offset(input);
        let target = &input[base..];
        let items = self
            .argument_suggestions(target)
            .map(|items| (base, items))
            .or_else(|| {
                suggestions(target, &self.commands, &self.skills, &self.subagents)
                    .map(|(offset, items)| (base + offset, items))
            });
        self.completion = items.map(|(replace_from, items)| Completion {
            items,
            selected: 0,
            replace_from,
            file: None,
        });
    }

    pub(super) fn is_command(&self, command: &str) -> bool {
        is_local_command(command) || self.agent_command(command).is_some()
    }

    pub(super) fn agent_command(&self, command: &str) -> Option<&AgentCommand> {
        let name = command.strip_prefix('/')?;
        self.commands
            .iter()
            .find(|advertised| advertised.name == name)
    }

    pub(super) fn has_unknown_command(&self, input: &str) -> bool {
        command_spans(input).any(|range| !self.is_command(&input[range]))
    }

    pub(super) fn argument_suggestions(&self, input: &str) -> Option<Vec<Suggestion>> {
        use agent_client_protocol::v1::schema::SessionConfigOptionCategory;

        let (command, rest) = input.split_once(' ')?;
        let prefix = rest.trim_start().to_ascii_lowercase();
        let choices: Vec<(String, String)> = match command {
            "/code-mode" if crate::options::code_mode(&self.options).is_some() => CODE_MODE_CHOICES
                .into_iter()
                .filter(|(value, _)| {
                    cfg!(not(target_family = "wasm")) || !value.starts_with("always-")
                })
                .map(|(value, label)| (value.into(), label.into()))
                .collect(),
            "/theme" => theme::NAMES
                .iter()
                .map(|name| (name.to_string(), "Terminal theme".into()))
                .collect(),
            "/permissions" => {
                if let Some(option) = crate::options::permissions_option(&self.options) {
                    crate::options::choices(option)
                        .into_iter()
                        .map(|choice| {
                            (
                                choice.value.to_string(),
                                choice
                                    .description
                                    .clone()
                                    .unwrap_or_else(|| choice.name.clone()),
                            )
                        })
                        .collect()
                } else {
                    [
                        ("ask", "Ask before approving tools"),
                        ("reads", "Approve read-only tools"),
                        ("all", "Approve all tools"),
                    ]
                    .into_iter()
                    .map(|(value, description)| (value.into(), description.into()))
                    .collect()
                }
            }
            "/details" => DETAILS_CHOICES
                .into_iter()
                .map(|(value, label)| (value.into(), label.into()))
                .collect(),
            "/provider" if self.features.provider_editor => [
                ("add", "Add a provider"),
                ("edit", "Edit a provider"),
                ("remove", "Remove a provider"),
            ]
            .into_iter()
            .map(|(value, description)| (value.into(), description.into()))
            .collect(),
            "/provider" if self.features.provider_routing => [
                ("set", "Set a provider route"),
                ("disable", "Disable a provider route"),
            ]
            .into_iter()
            .map(|(value, description)| (value.into(), description.into()))
            .collect(),
            "/agent" => self
                .commands
                .iter()
                .map(|command| (command.name.clone(), command.description_with_hint()))
                .collect(),
            "/effort" | "/model" | "/models" => {
                use agent_client_protocol::v1::schema::SessionConfigKind;

                let category = if command == "/effort" {
                    SessionConfigOptionCategory::ThoughtLevel
                } else {
                    SessionConfigOptionCategory::Model
                };
                let option = self
                    .options
                    .iter()
                    .find(|option| crate::options::matches_category(option, &category))?;
                match &option.kind {
                    SessionConfigKind::Boolean(_) => {
                        let description = option
                            .description
                            .clone()
                            .unwrap_or_else(|| option.name.clone());
                        vec![
                            ("on".into(), description.clone()),
                            ("off".into(), description),
                        ]
                    }
                    _ => crate::options::choices(option)
                        .into_iter()
                        .map(|choice| {
                            (
                                choice.value.to_string(),
                                choice
                                    .description
                                    .clone()
                                    .unwrap_or_else(|| choice.name.clone()),
                            )
                        })
                        .collect(),
                }
            }
            _ => return None,
        };
        let items: Vec<_> = choices
            .into_iter()
            .filter(|(value, _)| {
                !value.eq_ignore_ascii_case(&prefix)
                    && value.to_ascii_lowercase().starts_with(&prefix)
            })
            .map(|(value, description)| {
                let suffix = if matches!(command, "/provider" | "/agent") {
                    " "
                } else {
                    ""
                };
                Suggestion {
                    insert: format!("{command} {value}{suffix}"),
                    description,
                    kind: if command == "/agent" {
                        SuggestionKind::AgentCommand
                    } else {
                        SuggestionKind::LocalCommand
                    },
                }
            })
            .collect();
        (!items.is_empty()).then_some(items)
    }

    pub(super) fn accept_completion(&mut self) {
        let Some(completion) = self.completion.take() else {
            return;
        };
        let Some(suggestion) = completion.items.get(completion.selected) else {
            self.completion = Some(completion);
            return;
        };
        #[cfg(not(target_family = "wasm"))]
        if let Some(file) = completion.file {
            self.insert_file_reference(file.range, &suggestion.insert);
            return;
        }
        if completion.replace_from == 0 && !self.draft.is_shell() {
            self.draft.set_text(&suggestion.insert);
        } else {
            self.draft
                .replace_from(completion.replace_from, &suggestion.insert);
        }
    }

    pub(super) fn select_completion(&mut self, forward: bool) {
        let Some(completion) = &mut self.completion else {
            return;
        };
        let len = completion.items.len();
        if len == 0 {
            return;
        }
        completion.selected = if forward {
            (completion.selected + 1) % len
        } else {
            (completion.selected + len - 1) % len
        };
    }
}

pub(super) fn is_local_command(command: &str) -> bool {
    COMMANDS.iter().any(|(name, _)| *name == command)
}

pub(super) fn slash_command(text: &str) -> Option<&str> {
    text.starts_with('/')
        .then(|| &text[..text.find(char::is_whitespace).unwrap_or(text.len())])
}

/// Yields the byte range of each leading slash command through any `/queue ` chain.
pub(super) fn command_spans(text: &str) -> impl Iterator<Item = Range<usize>> + '_ {
    let mut next_offset = Some(0);
    std::iter::from_fn(move || {
        let offset = next_offset?;
        let slice = &text[offset..];
        let command = slash_command(slice)?;
        let span = offset..offset + command.len();
        next_offset = (command == "/queue")
            .then(|| &slice[command.len()..])
            .filter(|rest| rest.starts_with(char::is_whitespace))
            .map(|rest| text.len() - rest.trim_start().len());
        Some(span)
    })
}

/// Returns the byte offset of the command/prompt inside zero or more leading `/queue ` prefixes.
pub(super) fn queued_tail_offset(text: &str) -> usize {
    let mut tail = 0;
    for span in command_spans(text) {
        if &text[span.clone()] != "/queue" {
            break;
        }
        let rest = &text[span.end..];
        if !rest.starts_with(char::is_whitespace) {
            break;
        }
        tail = text.len() - rest.trim_start().len();
    }
    tail
}

pub(super) fn suggestions(
    text: &str,
    commands: &[AgentCommand],
    skills: &[Skill],
    subagents: &[SubAgent],
) -> Option<(usize, Vec<Suggestion>)> {
    if text.contains('\n') || text.trim().is_empty() {
        return None;
    }
    let start = last_token_start(text)?;
    let token = &text[start..];
    if let Some(prefix) = token.strip_prefix('$') {
        let items: Vec<Suggestion> = skills
            .iter()
            .filter(|skill| {
                skill.user_invocable && skill.id.starts_with(prefix) && skill.id != prefix
            })
            .map(|skill| Suggestion {
                insert: format!("${} ", skill.id),
                description: skill.description.clone(),
                kind: SuggestionKind::Skill,
            })
            .collect();
        return (!items.is_empty()).then_some((start, items));
    }
    if let Some(prefix) = token.strip_prefix('#') {
        let items: Vec<Suggestion> = subagents
            .iter()
            .filter(|agent| agent.id.starts_with(prefix) && agent.id != prefix)
            .map(|agent| Suggestion {
                insert: format!("#{} ", agent.id),
                description: agent.description.clone(),
                kind: SuggestionKind::SubAgent,
            })
            .collect();
        return (!items.is_empty()).then_some((start, items));
    }
    if start == 0 && token.starts_with('/') {
        let mut items: Vec<Suggestion> = COMMANDS
            .iter()
            .filter(|(command, _)| command.starts_with(token) && *command != token)
            .map(|(command, description)| Suggestion {
                insert: format!("{command} "),
                description: (*description).to_owned(),
                kind: SuggestionKind::LocalCommand,
            })
            .collect();
        for command in commands {
            let slash = format!("/{}", command.name);
            if is_local_command(&slash) || !slash.starts_with(token) || slash == token {
                continue;
            }
            items.push(Suggestion {
                insert: format!("{slash} "),
                description: command.description_with_hint(),
                kind: SuggestionKind::AgentCommand,
            });
        }
        return (!items.is_empty()).then_some((0, items));
    }
    None
}

pub(super) fn last_token_start(text: &str) -> Option<usize> {
    let mut start = 0;
    for (index, character) in text.char_indices() {
        if character.is_whitespace() {
            start = index + character.len_utf8();
        }
    }
    (start < text.len()).then_some(start)
}
