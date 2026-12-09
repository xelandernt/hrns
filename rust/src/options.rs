use agent_client_protocol::v1::schema::{
    SessionConfigKind, SessionConfigOption, SessionConfigOptionCategory, SessionConfigOptionValue,
    SessionConfigSelectGroup, SessionConfigSelectOption, SessionConfigSelectOptions,
};

pub const CODE_MODE_CONFIG_ID: &str = "code_mode";

pub fn summary(option: &SessionConfigOption) -> String {
    match &option.kind {
        SessionConfigKind::Select(select) => {
            let values = choices(option);
            if values.is_empty() {
                format!("{} · {}", option.name, select.current_value)
            } else {
                let choices = values
                    .into_iter()
                    .map(|value| value.value.to_string())
                    .collect::<Vec<_>>()
                    .join(", ");
                format!("{} · {}\n{choices}", option.name, select.current_value)
            }
        }
        SessionConfigKind::Boolean(toggle) => format!("{} · {}", option.name, toggle.current_value),
        _ => option.name.clone(),
    }
}

pub fn value(option: &SessionConfigOption, input: &str) -> Option<SessionConfigOptionValue> {
    match &option.kind {
        SessionConfigKind::Select(_) => {
            let values = choices(option);
            let known =
                values.is_empty() || values.iter().any(|value| value.value.to_string() == input);
            known.then(|| SessionConfigOptionValue::value_id(input.to_owned()))
        }
        SessionConfigKind::Boolean(_) => match input {
            "true" | "on" => Some(SessionConfigOptionValue::boolean(true)),
            "false" | "off" => Some(SessionConfigOptionValue::boolean(false)),
            _ => None,
        },
        _ => None,
    }
}

pub fn matches_category(
    option: &SessionConfigOption,
    category: &SessionConfigOptionCategory,
) -> bool {
    option.category.as_ref() == Some(category)
}

pub fn permissions_option(options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
    options.iter().find(|option| {
        option.id.0.as_ref() == "permissions" && matches!(option.kind, SessionConfigKind::Select(_))
    })
}

pub fn permissions_value(options: &[SessionConfigOption]) -> Option<&str> {
    let option = permissions_option(options)?;
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    Some(select.current_value.0.as_ref())
}

pub fn code_mode(options: &[SessionConfigOption]) -> Option<bool> {
    let option = options
        .iter()
        .find(|option| option.id.0.as_ref() == CODE_MODE_CONFIG_ID)?;
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    match select.current_value.0.as_ref() {
        "on" => Some(true),
        "off" => Some(false),
        _ => None,
    }
}

pub fn model_option(options: &[SessionConfigOption]) -> Option<&SessionConfigOption> {
    options
        .iter()
        .find(|option| matches_category(option, &SessionConfigOptionCategory::Model))
}

pub fn selected_model(options: &[SessionConfigOption]) -> Option<&SessionConfigSelectOption> {
    let option = model_option(options)?;
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    choices(option)
        .into_iter()
        .find(|choice| choice.value == select.current_value)
}

pub fn groups(option: &SessionConfigOption) -> &[SessionConfigSelectGroup] {
    match &option.kind {
        SessionConfigKind::Select(select) => match &select.options {
            SessionConfigSelectOptions::Grouped(groups) => groups.as_slice(),
            _ => &[],
        },
        _ => &[],
    }
}

pub fn selected_model_provider(options: &[SessionConfigOption]) -> Option<&str> {
    let option = model_option(options)?;
    let SessionConfigKind::Select(select) = &option.kind else {
        return None;
    };
    groups(option).iter().find_map(|group| {
        group
            .options
            .iter()
            .any(|choice| choice.value == select.current_value)
            .then_some(group.group.0.as_ref())
    })
}

pub fn current_label(option: &SessionConfigOption) -> Option<&str> {
    match &option.kind {
        SessionConfigKind::Select(select) => choices(option)
            .into_iter()
            .find(|choice| choice.value == select.current_value)
            .map(|choice| choice.name.as_str())
            .or(Some(select.current_value.0.as_ref())),
        SessionConfigKind::Boolean(toggle) => Some(if toggle.current_value { "on" } else { "off" }),
        _ => None,
    }
}

pub fn model_config_status_label(option: &SessionConfigOption) -> Option<String> {
    match &option.kind {
        SessionConfigKind::Select(_) => current_label(option).map(str::to_owned),
        SessionConfigKind::Boolean(toggle) => Some(format!(
            "{}: {}",
            option.name,
            if toggle.current_value { "on" } else { "off" }
        )),
        _ => None,
    }
}

pub fn model_config_options(options: &[SessionConfigOption]) -> Vec<&SessionConfigOption> {
    options
        .iter()
        .filter(|option| matches_category(option, &SessionConfigOptionCategory::ModelConfig))
        .collect()
}

pub fn model_config_snapshot(options: &[SessionConfigOption]) -> Vec<(&str, Option<&str>)> {
    model_config_options(options)
        .into_iter()
        .map(|option| (option.id.0.as_ref(), current_label(option)))
        .collect()
}

pub fn choices(option: &SessionConfigOption) -> Vec<&SessionConfigSelectOption> {
    let SessionConfigKind::Select(select) = &option.kind else {
        return Vec::new();
    };
    match &select.options {
        SessionConfigSelectOptions::Ungrouped(values) => values.iter().collect(),
        SessionConfigSelectOptions::Grouped(groups) => groups
            .iter()
            .flat_map(|group| group.options.iter())
            .collect(),
        _ => Vec::new(),
    }
}
