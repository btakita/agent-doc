//! Revise the quote of a running Explorer prompt without replacing its receipt.

use super::{
    Projection, PromptEdit, active_projection, escape_comment, request_receipts,
    tasks::PromptTaskState,
};
use agent_doc_element::element;
use agent_doc_hash::content_hash;
use agent_doc_markdown_ast::explorer_prompt::quote_at;
use anyhow::{Result, anyhow, ensure};
use serde::Deserialize;

#[derive(Deserialize)]
pub(super) struct Request {
    revision: String,
    target: String,
    request_id: String,
    previous_draft: String,
    draft: String,
}

pub(super) fn project(projection: &mut Projection<'_>) {
    for node in &mut projection.nodes {
        let Some(task) = node
            .task
            .as_ref()
            .filter(|task| task.state == PromptTaskState::Running)
        else {
            continue;
        };
        node.editable_draft = quote_at(
            projection.source,
            projection.line_starts[node.line - 1],
            &task.request_id,
        )
        .map(|quote| quote.draft);
    }
}

pub(super) fn prepare(source: &str, request: &Request, active: &[String]) -> Result<PromptEdit> {
    ensure!(
        content_hash(source) == request.revision,
        "The document changed. Select the prompt again."
    );
    let draft = request.draft.trim();
    ensure!(
        !draft.is_empty() && draft.chars().count() <= 1500,
        "Enter a prompt between 1 and 1500 characters."
    );
    let components = element::parse(source)?;
    let projection = active_projection(source, &components, active)?;
    let target = projection
        .nodes
        .iter()
        .find(|node| {
            node.id == request.target
                && node.task.as_ref().is_some_and(|task| {
                    task.request_id == request.request_id && task.state == PromptTaskState::Running
                })
        })
        .ok_or_else(|| anyhow!("This Explorer prompt is no longer running."))?;
    ensure!(
        request_receipts(source)
            .filter(|id| *id == request.request_id)
            .take(2)
            .count()
            == 1,
        "The running Explorer prompt receipt is ambiguous."
    );
    let quote = quote_at(
        source,
        projection.line_starts[target.line - 1],
        &request.request_id,
    )
    .ok_or_else(|| anyhow!("The submitted prompt body is no longer available."))?;
    ensure!(
        quote.draft == request.previous_draft,
        "The submitted prompt changed. Reopen it before sending another edit."
    );
    let left = quote.range.start;
    let right = quote.range.end;
    let original = &source[left..right];
    let newline = if original.contains("\r\n") {
        "\r\n"
    } else {
        "\n"
    };
    let applied_draft = draft
        .lines()
        .map(escape_comment)
        .collect::<Vec<_>>()
        .join("\n");
    let mut text = applied_draft
        .split('\n')
        .map(|line| format!("{}{line}", quote.prefix))
        .collect::<Vec<_>>()
        .join(newline);
    if original.ends_with('\n') {
        text.push_str(newline);
    }
    let offset = source[..left].encode_utf16().count();
    Ok(PromptEdit {
        offset,
        text,
        action: target.action,
        byte_offset: left,
        replace_end: Some(offset + original.encode_utf16().count()),
        applied_draft: Some(applied_draft),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ID: &str = "0123456789abcdef0123456789abcdef";
    const OLD: &str = "Start here.\nKeep 🧪 context.";

    fn header() -> String {
        format!(
            "{}repo-context-answer:{ID} in your matching response.",
            super::super::ANSWER_INSTRUCTION
        )
    }

    fn active_exchange() -> (String, Vec<String>) {
        let request = format!(
            "❯ Document Explorer prompt. {}\r\n> Start here.\r\n> Keep 🧪 context.\r\n",
            header()
        );
        let source = format!(
            "# Session 🧪\r\n<!-- agent:exchange -->\r\n{request}<!-- agent:boundary:12345678 -->\r\n<!-- /agent:exchange -->\r\n"
        );
        (source, vec![request])
    }

    fn request(source: &str, target: String) -> Request {
        Request {
            revision: content_hash(source),
            target,
            request_id: ID.to_owned(),
            previous_draft: OLD.to_owned(),
            draft: "Use this instead.\nKeep the quote.".to_owned(),
        }
    }

    #[test]
    fn explorer_revision_replaces_only_the_running_exchange_body() {
        let (source, active) = active_exchange();
        let target = format!("prompt-task:{ID}");
        let outline = super::super::project_document_prompts_with_active(&source, &active).unwrap();
        let node = outline["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["id"] == target)
            .unwrap();
        assert_eq!(node["editable_draft"], json!(OLD));
        let edit = prepare(&source, &request(&source, target), &active).unwrap();
        let original = "> Start here.\r\n> Keep 🧪 context.\r\n";
        assert_eq!(
            &source[edit.byte_offset..edit.byte_offset + original.len()],
            original
        );
        assert_eq!(
            edit.replace_end,
            Some(edit.offset + original.encode_utf16().count())
        );
        assert_eq!(edit.text, "> Use this instead.\r\n> Keep the quote.\r\n");
        let patched = source.replacen(original, &edit.text, 1);
        assert!(patched.contains(&format!("repo-context-answer:{ID}")));
        assert!(patched.contains("<!-- agent:boundary:12345678 -->"));
        assert_eq!(patched.matches("Document Explorer prompt.").count(), 1);
    }

    #[test]
    fn explorer_revision_checks_the_phase_receipt_and_both_revisions() {
        let (source, active) = active_exchange();
        let mut input = request(&source, format!("prompt-task:{ID}"));
        assert!(prepare(&source, &input, &[]).is_err());
        input.previous_draft = "Original text elsewhere.".into();
        assert!(
            prepare(&source, &input, &active)
                .err()
                .unwrap()
                .to_string()
                .contains("submitted prompt changed")
        );
        input.previous_draft = OLD.into();
        let changed = source.replace("# Session", "# Different session");
        assert!(
            prepare(&changed, &input, &active)
                .err()
                .unwrap()
                .to_string()
                .contains("document changed")
        );
        input.request_id = "11111111111111111111111111111111".into();
        assert!(prepare(&source, &input, &active).is_err());
    }

    #[test]
    fn explorer_revision_preserves_running_queue_head_and_child() {
        let source = format!(
            "# Session\n<!-- agent:run go -->\n- 🚧 {} [#q-b7fde19c]\n  > Start here.\n  > Keep 🧪 context.\n  - Keep the child.\n<!-- /agent:run -->\n",
            header(),
        );
        let outline = super::super::project_document_prompts_with_active(&source, &[]).unwrap();
        let node = outline["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["editable_draft"] == OLD)
            .unwrap();
        let edit = prepare(
            &source,
            &request(&source, node["id"].as_str().unwrap().into()),
            &[],
        )
        .unwrap();
        assert_eq!(edit.text, "  > Use this instead.\n  > Keep the quote.\n");
        assert_eq!(
            &source[..edit.byte_offset],
            &source[..source.find("  > Start here.").unwrap()]
        );
        assert!(
            source[edit.byte_offset + "  > Start here.\n  > Keep 🧪 context.\n".len()..]
                .starts_with("  - Keep the child.")
        );
    }
}
