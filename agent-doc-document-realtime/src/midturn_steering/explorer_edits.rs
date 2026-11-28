//! A changed Explorer quote steers its existing turn under the same receipt.

use super::{
    Candidate, SteeringChange, SteeringDispatch, SteeringItem, SteeringSource, SteeringWatermark,
    content_hash,
};
use agent_doc_element_exchange::exchange_component;
use agent_doc_markdown_ast::{
    exchange_tree::{ExchangeNodeKind, parse_exchange_nodes},
    explorer_prompt::{ANSWER_PREFIX, exchange_request_header, quote_at, request_id},
};
use std::borrow::Cow;
use std::collections::BTreeMap;
use std::ops::Range;

struct Request {
    span: Range<usize>,
    draft: String,
}

fn requests(source: &str) -> BTreeMap<String, Option<Request>> {
    let mut requests = BTreeMap::new();
    if !source.contains(ANSWER_PREFIX) {
        return requests;
    }
    let Some(exchange) = exchange_component(source) else {
        return requests;
    };
    let mut start = exchange.open_end;
    for node in parse_exchange_nodes(exchange.content(source)) {
        let offset = start;
        start += node.lines.iter().map(String::len).sum::<usize>();
        if node.kind != ExchangeNodeKind::Prompt {
            continue;
        }
        let header = node.lines.iter().take_while(|line| line.trim().is_empty());
        let offset = offset + header.map(String::len).sum::<usize>();
        let Some((receipt, request)) = request_at(source, offset) else {
            continue;
        };
        requests
            .entry(receipt)
            .and_modify(|duplicate| *duplicate = None)
            .or_insert(Some(request));
    }
    requests
}

fn request_at(source: &str, offset: usize) -> Option<(String, Request)> {
    let header = source.get(offset..)?.lines().next()?;
    let (header, _) = exchange_request_header(header)?;
    let receipt = request_id(header)?;
    let quote = quote_at(source, offset, receipt)?;
    Some((
        receipt.to_string(),
        Request {
            span: offset..quote.range.end,
            draft: quote.draft,
        },
    ))
}

pub(super) fn submitted_request(verbatim: &str) -> Option<(String, String)> {
    let (receipt, request) = request_at(verbatim, 0)?;
    Some((receipt, request.draft))
}

pub(super) fn candidates<'a>(
    watermark: &SteeringWatermark,
    baseline: &str,
    current: &'a str,
) -> (Cow<'a, str>, Vec<Candidate>) {
    let previous = requests(baseline);
    let mut masked = Cow::Borrowed(current);
    let mut replacements = Vec::new();
    let mut candidates = Vec::new();
    let requests = requests(current);
    let mut requests: Vec<_> = requests
        .into_iter()
        .filter_map(|(receipt, request)| Some((receipt, request?)))
        .collect();
    requests.sort_by_key(|(_, request)| request.span.start);
    for (receipt, request) in requests {
        let original = match previous.get(&receipt) {
            Some(None) => continue,
            Some(Some(original)) => Some(original),
            None => None,
        };
        let Some(last_draft) = watermark
            .acknowledged_explorer_prompts
            .get(&receipt)
            .or_else(|| original.map(|original| &original.draft))
        else {
            continue;
        };
        let original_text = original.map_or("", |original| &baseline[original.span.clone()]);
        let verbatim = &current[request.span.clone()];
        // The ordinary Exchange diff classifies new prompts and must not see
        // this same-receipt edit as a new work item.
        if original_text != verbatim {
            replacements.push((request.span, original_text));
        }
        if &request.draft == last_draft {
            continue;
        }
        let hash = content_hash(&request.draft);
        candidates.push(Candidate {
            key: format!("explorer:{receipt}:{hash}"),
            content_hash: hash,
            exchange_identity: None,
            explorer_prompt: Some((receipt, request.draft)),
            item: SteeringItem {
                source: SteeringSource::Exchange,
                change: SteeringChange::Edited,
                dispatch: SteeringDispatch::AddressNow,
                current_item: true,
                verbatim: verbatim.trim_end_matches(['\r', '\n']).to_string(),
                previous: Some(last_draft.clone()),
                presets: Vec::new(),
                possibly_partial: false,
                owner: None,
                generation: None,
                worker_id: None,
                explicit: false,
                vector: None,
                prompt_tree: None,
                queue_mode: None,
            },
        });
    }
    for (span, original) in replacements.into_iter().rev() {
        masked.to_mut().replace_range(span, original);
    }
    (masked, candidates)
}
