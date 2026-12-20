//! Exact fix commands for misplaced component-marker attributes
//! (`#componentattr`).
//!
//! Preflight's `misplaced_component_attr` warning used to tell the operator to
//! hand-edit a marker ("delete them from `agent:active`"), because no command
//! edited a non-queue component's opening marker. `agent-doc component attr`
//! now does, so every such warning names the exact command line instead.
//!
//! The warning policy is pure and does not know the document path, so the
//! rendered commands carry [`FILE_PLACEHOLDER`]; the preflight adapter that
//! owns the path substitutes it ([`with_file`]).

/// Stands in for the document path in a rendered fix command.
pub const FILE_PLACEHOLDER: &str = "<FILE>";

/// Stands in for a queue id the operator has to choose.
pub const QUEUE_ID_PLACEHOLDER: &str = "<QUEUE_ID>";

/// Replace [`FILE_PLACEHOLDER`] with the caller's document path.
pub fn with_file(message: &str, file_display: &str) -> String {
    message.replace(FILE_PLACEHOLDER, &shell_word(file_display))
}

/// Quote `word` for a POSIX shell (and zsh with `extendedglob`, where a bare
/// `#` is a glob operator) unless it is made only of plainly safe characters.
pub fn shell_word(word: &str) -> String {
    if word == FILE_PLACEHOLDER || word == QUEUE_ID_PLACEHOLDER {
        return word.to_string();
    }
    let safe = !word.is_empty()
        && word.chars().all(|ch| {
            ch.is_ascii_alphanumeric()
                || matches!(ch, '-' | '_' | '.' | '/' | ':' | '=' | ',' | '@')
        });
    if safe {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// The 1-based position of `components[index]` among the components that share
/// its name, or `None` when it is the only one (no `--occurrence` needed).
pub fn same_name_occurrence(
    components: &[agent_doc_element::element::Component],
    index: usize,
) -> Option<usize> {
    let name = components.get(index)?.name.as_str();
    let total = components.iter().filter(|c| c.name == name).count();
    if total < 2 {
        return None;
    }
    Some(
        components[..index]
            .iter()
            .filter(|c| c.name == name)
            .count()
            + 1,
    )
}

fn component_selector(component: &str, occurrence: Option<usize>) -> String {
    let mut command = format!(
        "agent-doc component attr {FILE_PLACEHOLDER} --component {}",
        shell_word(component)
    );
    if let Some(occurrence) = occurrence {
        command.push_str(&format!(" --occurrence {occurrence}"));
    }
    command
}

/// `agent-doc component attr <FILE> --component NAME [--occurrence N] --remove KEY...`
pub fn component_attr_remove_command(
    component: &str,
    occurrence: Option<usize>,
    keys: &[String],
) -> String {
    let mut command = component_selector(component, occurrence);
    let mut seen = Vec::new();
    for key in keys {
        if seen.contains(key) {
            continue;
        }
        seen.push(key.clone());
        command.push_str(&format!(" --remove {}", shell_word(key)));
    }
    command
}

/// `agent-doc queue attr <FILE> --id QUEUE_ID --set KEY[=VALUE]...`
pub fn queue_attr_set_command(queue_id: &str, sets: &[(String, Option<String>)]) -> String {
    let mut command = format!(
        "agent-doc queue attr {FILE_PLACEHOLDER} --id {}",
        shell_word(queue_id)
    );
    for (key, value) in sets {
        let token = match value {
            Some(value) => format!("{key}={value}"),
            None => key.clone(),
        };
        command.push_str(&format!(" --set {}", shell_word(&token)));
    }
    command
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remove_command_quotes_only_unsafe_words_and_dedupes_keys() {
        assert_eq!(
            component_attr_remove_command(
                "active",
                None,
                &["preset".into(), "go".into(), "go".into()]
            ),
            "agent-doc component attr <FILE> --component active --remove preset --remove go"
        );
        assert_eq!(
            component_attr_remove_command("backlog", Some(2), &["auto".into()]),
            "agent-doc component attr <FILE> --component backlog --occurrence 2 --remove auto"
        );
    }

    #[test]
    fn queue_set_command_quotes_a_hash_preset_value() {
        assert_eq!(
            queue_attr_set_command(
                "main",
                &[
                    ("preset".into(), Some("#sdk-release-goal".into())),
                    ("go".into(), None)
                ]
            ),
            "agent-doc queue attr <FILE> --id main --set 'preset=#sdk-release-goal' --set go"
        );
    }

    #[test]
    fn with_file_substitutes_and_quotes_the_path() {
        assert_eq!(
            with_file(
                "run `agent-doc component attr <FILE> --component active`",
                "tasks/sdk/sdk-dev.md"
            ),
            "run `agent-doc component attr tasks/sdk/sdk-dev.md --component active`"
        );
        assert_eq!(
            with_file("x <FILE> y", "my docs/a b.md"),
            "x 'my docs/a b.md' y"
        );
    }
}
