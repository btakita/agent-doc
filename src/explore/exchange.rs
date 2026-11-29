//! Response links for the authoritative source snapshot shown in the terminal.

use super::{Projection, Row, highlight::SourcePreview};
use agent_doc_document::subagent_completion;
use agent_doc_element_queue::{generated_queue_prompt_id, struck_generated_prompt_id};
use agent_doc_markdown_ast::{
    exchange_tree::{
        is_compact_response_id, parse_exchange_nodes, response_cell_spans,
        response_id_from_lookup_marker,
    },
    explorer_prompt::{ANSWER_PREFIX, answer_receipt, request_id},
    overlay::ComponentMarkerScan,
};
use agent_doc_queue::{
    document_queue::{self, QueueEntry},
    queue_directive::topic_resolves_to_only_id_directives,
    queue_response::{
        free_text_head_has_explicit_answer_evidence, queue_prompt_owned_id,
        response_explicitly_targets_queue_head, response_heading_topic,
    },
};
use std::{collections::HashSet, ops::Range};

#[derive(Default)]
pub(super) struct Exchange {
    cells: Vec<Cell>,
}

struct Cell {
    lines: Range<usize>,
    response_ids: HashSet<String>,
    item_ids: HashSet<String>,
    receipts: HashSet<String>,
    has_echo: bool,
}

impl Exchange {
    pub(super) fn project(source: &SourcePreview, projection: &Projection) -> Self {
        let Some(exchange) = projection.nodes.iter().find(|row| row.id == "exchange") else {
            return Self::default();
        };
        let first = exchange.line;
        let end = exchange.end_line.unwrap_or(first).saturating_sub(1);
        if first >= end {
            return Self::default();
        }

        let body = source.text(first..end);
        let scan = ComponentMarkerScan::new(body);
        // The exchange splitter is line based. Mask the first character of
        // fenced lines so a literal response heading or caret stays in its cell.
        let mut offset = 0;
        let mut parsed_body = body.to_owned();
        for line in body.split_inclusive('\n') {
            let start = offset + line.len() - line.trim_start_matches([' ', '\t']).len();
            if (body[start..].starts_with("###") || body[start..].starts_with('❯'))
                && scan.in_code(start)
            {
                let len = body[start..]
                    .chars()
                    .next()
                    .expect("marker starts here")
                    .len_utf8();
                parsed_body.replace_range(start..start + len, &" ".repeat(len));
            }
            offset += line.len();
        }
        let nodes = parse_exchange_nodes(&parsed_body);
        let mut positions = vec![(first, 0)];
        for node in &nodes {
            let (line, byte) = *positions.last().expect("initial position");
            positions.push((
                line + node.lines.len(),
                byte + node.lines.iter().map(String::len).sum::<usize>(),
            ));
        }

        let cells = response_cell_spans(&nodes)
            .into_iter()
            .map(|span| {
                let (start_line, start_byte) = positions[span.start];
                let (end_line, end_byte) = positions[span.end];
                Cell::project(
                    start_line..end_line,
                    &body[start_byte..end_byte],
                    start_byte,
                    &scan,
                )
            })
            .collect();
        Self { cells }
    }

    pub(super) fn related(
        &self,
        source: &SourcePreview,
        rows: &[Row],
        selected: usize,
    ) -> Vec<Range<usize>> {
        let Some(row) = rows.get(selected) else {
            return Vec::new();
        };
        let own_lines = row.source_lines(source);
        // The Document and Exchange rows already include the complete cells.
        if row.id == "document" || row.id == "exchange" || own_lines.is_empty() {
            return Vec::new();
        }

        let key = row.selection_key.as_deref().unwrap_or_default();
        let mut item_ids = HashSet::new();
        if let Some((_, id)) = key
            .strip_prefix("tracked:")
            .and_then(|key| key.rsplit_once(':'))
        {
            item_ids.insert(id.to_ascii_lowercase());
        }
        // Duplicate authored labels have no stable outline selection key.
        // Their source rows can still carry distinct queue occurrence ids.
        let is_queue = key.starts_with("queue:")
            || key.is_empty()
                && document_queue::split_list_item(source.line(own_lines.start)).is_some();
        let queue_entry = is_queue
            .then(|| source.text(own_lines.clone()))
            .and_then(|text| {
                let (entry, span) = document_queue::parse_fragment_spans(text)
                    .ok()?
                    .into_iter()
                    .next()?;
                let next_line = own_lines.start + text[..span.end].lines().count();
                match entry {
                    QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => {
                        Some((prompt.text, next_line))
                    }
                    _ => None,
                }
            });
        if let Some((prompt, _)) = &queue_entry {
            item_ids.extend(queue_prompt_owned_id(prompt));
            item_ids.extend(generated_queue_prompt_id(prompt));
            item_ids.extend(struck_generated_prompt_id(prompt).map(str::to_ascii_lowercase));
        }

        let mut receipts = HashSet::new();
        if let Some(task) = &row.task {
            receipts.insert(task.request_id.as_str());
        }
        receipts.extend(row.id.strip_prefix("prompt-answer:"));
        for child in rows[selected + 1..]
            .iter()
            .take_while(|child| child.depth > row.depth)
        {
            if child.depth == row.depth + 1
                && child.id.starts_with("prompt-task:")
                && let Some(task) = &child.task
            {
                receipts.insert(&task.request_id);
            }
        }

        let lookup_ids = queue_entry
            .as_ref()
            .map_or_else(Vec::new, |(_, next_line)| {
                row_response_ids(source, own_lines.start, *next_line)
            });
        let is_response = key.starts_with("r:");
        self.cells
            .iter()
            .filter(|cell| {
                let contained =
                    own_lines.start <= cell.lines.start && cell.lines.end <= own_lines.end;
                if contained {
                    return false;
                }
                if is_response && cell.lines.contains(&own_lines.start)
                    || lookup_ids.iter().any(|id| cell.response_ids.contains(*id))
                    || receipts.iter().any(|id| cell.receipts.contains(*id))
                    || !item_ids.is_disjoint(&cell.item_ids)
                {
                    return true;
                }
                // Old queue rows can predate stable IDs and response links.
                // An explicit echo or exact topic can still identify an answer.
                if cell.item_ids.iter().any(|id| id.starts_with("q-")) && !item_ids.is_empty() {
                    return false;
                }
                queue_entry.as_ref().is_some_and(|(prompt, _)| {
                    let response = source.text(cell.lines.clone());
                    (cell.has_echo && free_text_head_has_explicit_answer_evidence(response, prompt))
                        || response.lines().next().is_some_and(|heading| {
                            response_explicitly_targets_queue_head(heading, prompt)
                        })
                })
            })
            .map(|cell| cell.lines.clone())
            .collect()
    }
}

impl Cell {
    fn project(
        lines: Range<usize>,
        body: &str,
        mut offset: usize,
        scan: &ComponentMarkerScan,
    ) -> Self {
        let mut cell = Self {
            lines,
            response_ids: HashSet::new(),
            item_ids: HashSet::new(),
            receipts: HashSet::new(),
            has_echo: false,
        };
        let mut echo = false;
        let mut echo_head = false;
        for (index, line) in body.split_inclusive('\n').enumerate() {
            let start = offset + line.len() - line.trim_start_matches([' ', '\t']).len();
            offset += line.len();
            if scan.in_code(start) {
                continue;
            }
            let text = line.trim();
            let heading_id = text
                .starts_with("### ")
                .then(|| {
                    let heading = text.strip_suffix(" (HEAD)").unwrap_or(text);
                    subagent_completion::split_heading_response_id(heading.trim_end_matches("~~")).1
                })
                .flatten();
            cell.response_ids.extend(
                heading_id
                    .or_else(|| response_id_from_lookup_marker(text))
                    .map(str::to_owned),
            );
            cell.receipts
                .extend(answer_receipt(line).map(str::to_owned));
            if index == 0
                && let Some(topic) = response_heading_topic(text)
            {
                cell.item_ids.extend(
                    topic_resolves_to_only_id_directives(topic)
                        .into_iter()
                        .flatten(),
                );
            }
            let Some(quoted) = text.strip_prefix('>').map(str::trim_start) else {
                echo = false;
                continue;
            };
            if let Some(first) = quoted
                .strip_prefix("**Queue prompt:**")
                .or_else(|| quoted.strip_prefix("**Queue prompts:**"))
            {
                cell.has_echo = true;
                echo = true;
                echo_head = first.trim().is_empty();
                cell.record_item(first);
            } else if echo && quoted.is_empty() {
                echo_head = true;
            } else if echo && echo_head {
                cell.record_item(quoted);
                echo_head = false;
            }
        }

        for evidence in subagent_completion::completion_evidence(body) {
            cell.record_item(&evidence.item);
            if body.contains(ANSWER_PREFIX)
                && let Some(answer) = subagent_completion::completion_response(body, &evidence.key)
            {
                cell.record_worker_receipt(&evidence.item, &answer);
            }
        }
        for record in subagent_completion::handback_records(body) {
            cell.record_item(&record.item);
            cell.record_worker_receipt(&record.item, &record.response);
        }
        cell
    }

    fn record_item(&mut self, text: &str) {
        let text = text.trim();
        if let Some(id) = generated_queue_prompt_id(text) {
            self.item_ids.insert(id);
        } else if let Some(ids) = topic_resolves_to_only_id_directives(text) {
            self.item_ids.extend(ids);
        } else if let Some(id) = queue_prompt_owned_id(text) {
            self.item_ids.insert(id);
        }
    }

    fn record_worker_receipt(&mut self, item: &str, answer: &str) {
        if let Some(receipt) = item.lines().next().and_then(request_id) {
            let scan = ComponentMarkerScan::new(answer);
            let mut offset = 0;
            for line in answer.split_inclusive('\n') {
                if !scan.in_code(offset) && answer_receipt(line) == Some(receipt) {
                    self.receipts.insert(receipt.to_owned());
                    break;
                }
                offset += line.len();
            }
        }
    }
}

/// Response tree markers are direct children of the selected queue row.
fn row_response_ids(source: &SourcePreview, row: usize, next_line: usize) -> Vec<&str> {
    let indent = |line: &str| line.len() - line.trim_start_matches([' ', '\t']).len();
    let parent_indent = indent(source.line(row));
    // Generated response trees are metadata and can fall beyond the
    // navigable outline range, so stop at the next peer in the source.
    let children = (next_line..source.line_count())
        .map(|index| source.line(index))
        .filter(|line| !line.trim().is_empty())
        .take_while(|line| indent(line) > parent_indent);
    let Some(child_indent) = children.clone().map(indent).min() else {
        return Vec::new();
    };
    children
        .filter(|line| indent(line) == child_indent)
        .filter_map(|line| {
            let marker = line.trim().strip_prefix("- ")?;
            response_id_from_lookup_marker(marker).or_else(|| {
                // Older response trees use `**Response [#r-…]:** text`.
                let (id, _) = marker.strip_prefix("**Response ")?.split_once(":**")?;
                is_compact_response_id(id).then_some(id)
            })
        })
        .collect()
}
