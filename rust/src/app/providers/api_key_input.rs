use super::{App, AuthChoice, Dialog, Screen};

const MAX_API_KEY_BYTES: usize = 4096;

pub(super) fn insert_api_key(
    key: &mut String,
    input_too_long: &mut bool,
    error: &mut Option<String>,
    text: &str,
) {
    if *input_too_long {
        return;
    }
    for ch in text.chars().filter(|ch| !ch.is_control()) {
        if key.len() + ch.len_utf8() > MAX_API_KEY_BYTES {
            key.clear();
            *input_too_long = true;
            *error = Some(format!(
                "API keys must be at most {MAX_API_KEY_BYTES} bytes. Press Backspace to start again."
            ));
            return;
        }
        key.push(ch);
        *error = None;
    }
}

impl App {
    pub(in crate::app) fn owns_credential_input(&self) -> bool {
        self.providers
            .as_ref()
            .is_some_and(Dialog::owns_credential_input)
    }

    pub(in crate::app) fn interrupt_api_key_login(&mut self, message: &str) -> bool {
        let Some(dialog) = &mut self.providers else {
            return false;
        };
        if !dialog.owns_credential_input() {
            return false;
        }
        if !matches!(dialog.screen, Screen::ApiKeyInterrupted) {
            // Keep the dialog in control of input after dropping the key.
            let previous = std::mem::replace(&mut dialog.screen, Screen::ApiKeyInterrupted);
            if let Screen::ApiKeyInput {
                required: Some(respond),
                ..
            } = previous
            {
                let _ = respond.send(AuthChoice::Cancelled);
            }
            dialog.error = Some(message.into());
        }
        true
    }
}
