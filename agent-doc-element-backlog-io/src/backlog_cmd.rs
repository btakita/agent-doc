//! # Module: backlog_cmd
//!
//! CLI subcommands for managing tracked work components.
//!
//! - `agent-doc backlog <FILE> add <item>` — add a backlog item at the beginning
//!   (supports canonical `id=<custom> ` syntax and compatibility `[#custom] ` input
//!   to preserve a custom id)
//! - `agent-doc backlog <FILE> remove <target>` — remove by content match
//! - `agent-doc backlog <FILE> reopen <id>` — move an archived item back to open
//!   tracked work, optionally reactivating its queue directive
//! - `agent-doc backlog <FILE> prune` — remove completed items
//! - `agent-doc backlog <FILE> list` — print backlog items
//! - `agent-doc icebox <FILE> ...` uses the same granular tracked-work
//!   operations against the `agent:icebox` component.

use anyhow::{Context, Result};
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};

use crate::done_archive::{archive_pending_done, external_done_archive_ids};
use agent_doc_element::component_scope::{self, ComponentWriteScope};
use agent_doc_element::element;
use agent_doc_element::element::is_backlog_component;
use agent_doc_element_backlog::backlog;
use agent_doc_element_review::{
    ReviewItemView, ReviewListFilter, UngateTasksReport, ensure_review_component_in_document,
    find_review_component_in_content, remove_review_items_from_document,
    resolve_review_items_in_document,
};

fn operator_request_queue_item(action: &str) -> Option<&str> {
    let (_, rest) = action.split_once(" for queue item ‘")?;
    rest.split_once("’ in agent:exchange:")
        .map(|(queue_item, _)| queue_item)
}

/// Open operator-request todos answered inline on their linked queue row.
///
/// The canonical local answer is `[#request-id]: <answer>`. Legacy prefix
/// rows are also recognized when their original queue item gained a non-empty
/// `: <answer>` suffix. A live sub-prompt under the work row counts as well
/// (`#subpromptanswer`).
pub fn answered_queue_operator_action_ids(content: &str) -> Result<Vec<String>> {
    let Some(todo) = agent_doc_element::todo::find_todo_component(content)? else {
        return Ok(Vec::new());
    };
    let requests = todo
        .content(content)
        .lines()
        .filter_map(agent_doc_element::todo::parse_todo_line)
        .filter(|item| item.state.is_open())
        .filter_map(|item| {
            let id = item.own_id?;
            let queue_item = operator_request_queue_item(item.action)?;
            Some((id.to_ascii_lowercase(), queue_item.to_string()))
        })
        .collect::<Vec<_>>();
    if requests.is_empty() {
        return Ok(Vec::new());
    }

    let components = element::parse(content).context("failed to parse components")?;
    let queues = agent_doc_queue::queue_set::QueueSet::parse(content, &components)?;
    let mut answered = Vec::new();
    for queue in queues.blocks() {
        let entries = &queue.entries;
        for (index, entry) in entries.iter().enumerate() {
            let agent_doc_queue::document_queue::QueueEntry::Prompt(prompt) = entry else {
                continue;
            };
            for (id, queue_item) in &requests {
                if (agent_doc_document::queue_projection::operator_action_is_answered(
                    &prompt.text,
                    id,
                    queue_item,
                ) || nested_leaf_answers_operator_request(content, entries, index, id))
                    && !answered.contains(id)
                {
                    answered.push(id.clone());
                }
            }
        }
    }
    Ok(answered)
}

/// `#subpromptanswer` / `#multi-queue-operator-answer`: a tracked parent and
/// its indented leaves are separate queue entries (`#queuenest`), unlike a
/// folded free-text sub-prompt block. A live executable free-text leaf beneath
/// a work row carrying `request_id` is nevertheless the operator's answer to
/// that row. Group labels and tracked child directives are context/work, not
/// answers, and struck leaves are historical evidence rather than a new answer.
fn nested_leaf_answers_operator_request(
    content: &str,
    entries: &[agent_doc_queue::document_queue::QueueEntry],
    parent_index: usize,
    request_id: &str,
) -> bool {
    use agent_doc_queue::document_queue::{QueueEntry, entry_is_group_parent};

    let Some(QueueEntry::Prompt(parent)) = entries.get(parent_index) else {
        return false;
    };
    if !agent_doc_document::queue_projection::operator_request_annotation_ids(&parent.text)
        .iter()
        .any(|id| id.eq_ignore_ascii_case(request_id))
    {
        return false;
    }

    for (index, entry) in entries.iter().enumerate().skip(parent_index + 1) {
        let Some(indent) = (match entry {
            QueueEntry::Prompt(prompt) | QueueEntry::Completed(prompt) => Some(prompt.indent),
            _ => None,
        }) else {
            continue;
        };
        if indent <= parent.indent {
            break;
        }
        let QueueEntry::Prompt(prompt) = entry else {
            continue;
        };
        if entry_is_group_parent(entries, index) {
            continue;
        }
        if agent_doc_queue::queue_response::queue_prompt_text_is_free_text(content, &prompt.text) {
            return true;
        }
    }
    false
}

/// `#queueoperatoranswer`: lowercased request ids answered by a live queue row
/// that is nothing but an operator answer (`[#request-id]: <answer>`, or the
/// request id as its own row with the answer nested beneath it). Every queue
/// block is scanned: selection controls execution order, not answer visibility.
pub fn queue_operator_answer_row_ids(content: &str) -> Result<Vec<String>> {
    let components = element::parse(content).context("failed to parse components")?;
    let queues = agent_doc_queue::queue_set::QueueSet::parse(content, &components)?;
    let mut ids = Vec::new();
    for queue in queues.blocks() {
        for entry in &queue.entries {
            let agent_doc_queue::document_queue::QueueEntry::Prompt(prompt) = entry else {
                continue;
            };
            if let Some(id) =
                agent_doc_document::queue_projection::operator_answer_row_request_id(&prompt.text)
                && !ids.contains(&id)
            {
                ids.push(id);
            }
        }
    }
    Ok(ids)
}

/// Project blocking operator requests onto their originating rows in every
/// queue block. Existing annotations survive only while the same-id todo
/// remains open. Queue selection controls execution, never projection scope.
pub fn sync_queue_operator_actions(file: &Path, actions: &[(String, String)]) -> Result<bool> {
    let full = read_command_document(file, "sync queue operator actions")?;
    let open_todo_ids = agent_doc_element::todo::open_todo_ids(&full);
    let Some(target) = agent_doc_queue::document_queue::project_all_prompt_operator_actions(
        &full,
        actions,
        &open_todo_ids,
    )?
    else {
        return Ok(false);
    };
    persist_pending_write(file, &full, &target)?;
    emit_pending_receipt(Receipt::Stderr(
        "[queue] synchronized operator-action indicators".to_string(),
    ));
    Ok(true)
}

thread_local! {
    static FORCE_DISK_PENDING_WRITE: Cell<bool> = const { Cell::new(false) };
    static PENDING_WRITE_TRANSACTION: RefCell<Option<PendingWriteTransaction>> =
        const { RefCell::new(None) };
}

#[derive(Debug)]
struct DeferredPendingWrite {
    file: PathBuf,
    initial: String,
    target: String,
    force_disk: bool,
    /// `#cpwritecomponentscoped`: the union of the component occurrences every
    /// staged mutation declared it changes, or `None` once any mutation in the
    /// envelope is not expressible as component-body edits (it created or removed
    /// a component, or moved the framing text between them). `None` publishes
    /// unscoped, because an incomplete scope would refuse a legitimate write.
    component_scope: Option<ComponentWriteScope>,
}

/// Union `addition` into an accumulated scope, where `None` on either side means
/// "scope unknown" and poisons the result.
fn merge_component_scope(
    accumulated: Option<ComponentWriteScope>,
    addition: Option<ComponentWriteScope>,
) -> Option<ComponentWriteScope> {
    let (accumulated, addition) = (accumulated?, addition?);
    Some(ComponentWriteScope::new(
        accumulated
            .components()
            .iter()
            .chain(addition.components().iter())
            .cloned(),
    ))
}

#[derive(Debug)]
struct DeferredRawWrite {
    file: PathBuf,
    target: String,
}

#[derive(Debug)]
struct PendingWriteTransaction {
    primary_file: PathBuf,
    documents: Vec<DeferredPendingWrite>,
    raw_writes: Vec<DeferredRawWrite>,
    /// `#txreceipt` (GH #68 §3): success receipts staged by mutations inside
    /// the envelope. They print only after every buffered write publishes; a
    /// dry run or an aborted envelope drops them, so a rolled-back write can
    /// never leave an "archived 1 entry" line behind.
    receipts: Vec<Receipt>,
}

/// One statement that a tracked-work change happened. It is true only once the
/// change landed, whichever channel carries it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Receipt {
    Stderr(String),
    Stdout(String),
    OpsLog { file: PathBuf, line: String },
}

impl Receipt {
    fn emit(self) {
        match self {
            Receipt::Stderr(message) => eprintln!("{message}"),
            Receipt::Stdout(message) => println!("{message}"),
            Receipt::OpsLog { file, line } => agent_doc_ops_log_io::log_op(&file, &line),
        }
    }
}

/// `#txreceipt`: emit a mutation's success receipt now, or -- inside a
/// tracked-work transaction -- hold it until the envelope actually publishes.
fn emit_pending_receipt(receipt: Receipt) {
    let unstaged = PENDING_WRITE_TRANSACTION.with(|slot| match slot.borrow_mut().as_mut() {
        Some(transaction) => {
            transaction.receipts.push(receipt);
            None
        }
        None => Some(receipt),
    });
    if let Some(receipt) = unstaged {
        receipt.emit();
    }
}

fn pending_ops_log(file: &Path, line: String) {
    emit_pending_receipt(Receipt::OpsLog {
        file: file.to_path_buf(),
        line,
    });
}

#[cfg(test)]
fn staged_receipts() -> Option<Vec<Receipt>> {
    PENDING_WRITE_TRANSACTION.with(|slot| slot.borrow().as_ref().map(|t| t.receipts.clone()))
}

macro_rules! pending_receipt {
    ($($arg:tt)*) => {
        emit_pending_receipt(Receipt::Stderr(format!($($arg)*)))
    };
}

pub fn with_force_disk_pending_writes<T>(
    force_disk: bool,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    if !force_disk {
        return f();
    }

    FORCE_DISK_PENDING_WRITE.with(|slot| {
        let previous = slot.replace(true);
        let result = f();
        slot.set(previous);
        result
    })
}

fn transaction_path(file: &Path) -> PathBuf {
    if file.is_absolute() {
        file.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(file))
            .unwrap_or_else(|_| file.to_path_buf())
    }
}

fn transaction_document_content(file: &Path) -> Option<String> {
    let file = transaction_path(file);
    PENDING_WRITE_TRANSACTION.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|transaction| {
                transaction
                    .documents
                    .iter()
                    .find(|document| document.file == file)
            })
            .map(|document| document.target.clone())
    })
}

fn register_transaction_document(file: &Path, content: &str) {
    let file = transaction_path(file);
    PENDING_WRITE_TRANSACTION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(transaction) = slot.as_mut() else {
            return;
        };
        if transaction
            .documents
            .iter()
            .any(|document| document.file == file)
        {
            return;
        }
        transaction.documents.push(DeferredPendingWrite {
            file,
            initial: content.to_string(),
            target: content.to_string(),
            force_disk: false,
            component_scope: Some(ComponentWriteScope::default()),
        });
    });
}

fn stage_transaction_pending_write(
    file: &Path,
    current: &str,
    target: &str,
    force_disk: bool,
) -> Result<bool> {
    let file = transaction_path(file);
    PENDING_WRITE_TRANSACTION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(transaction) = slot.as_mut() else {
            return Ok(false);
        };
        let document = if let Some(document) = transaction
            .documents
            .iter_mut()
            .find(|document| document.file == file)
        {
            document
        } else {
            transaction.documents.push(DeferredPendingWrite {
                file: file.clone(),
                initial: current.to_string(),
                target: current.to_string(),
                force_disk,
                component_scope: Some(ComponentWriteScope::default()),
            });
            transaction
                .documents
                .last_mut()
                .expect("deferred pending write was just inserted")
        };
        if document.target != current {
            if document.target == document.initial {
                // A first mutation may materialize its missing component in
                // memory before calling the shared persistence boundary (for
                // example `review_add`). Adopt that preparatory shape while
                // preserving the original bytes as the final publish/CAS
                // baseline. Once any mutation is staged, every later command
                // must consume the exact virtual target.
                document.target = current.to_string();
            } else {
                anyhow::bail!(
                    "tracked-work transaction lost its document cursor for {}",
                    file.display()
                );
            }
        }
        document.component_scope = merge_component_scope(
            document.component_scope.take(),
            component_scope::changed_component_scope(current, target),
        );
        document.target = target.to_string();
        document.force_disk |= force_disk;
        Ok(true)
    })
}

fn persist_pending_write_now(
    file: &Path,
    current: &str,
    target: &str,
    force_disk: bool,
) -> Result<()> {
    // GH #40 / `#ghrecvpolicy`: creating `agent:review`, `agent:done`,
    // `agent:icebox`, ... follows the recipient's `[receive]` policy for
    // non-owner senders. No I/O when the write creates no component.
    agent_doc_project_config_io::workspace_access::enforce_sender_created_components(
        file, current, target,
    )?;
    if force_disk {
        std::fs::write(file, target)
            .with_context(|| format!("pending_write: failed to write {}", file.display()))?;
        crate::record_document_write_provenance(file, target);
        agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "pending_write_writeback file={} transport=disk_force reason=force_disk len={} hash={}",
                file.display(),
                target.len(),
                agent_doc_hash::content_hash(target)
            ),
        );
        crate::attribute_agent_write_to_baseline(file, current, target);
        return Ok(());
    }

    crate::converge_or_disk_write(file, current, target, "pending_write")?;
    // `#backlogiceboxreview`: only a write that landed is attributed. A deferred
    // (still-retained) write returns `Err` above and leaves the baseline alone,
    // so a write that never lands cannot be pre-absorbed into it.
    crate::attribute_agent_write_to_baseline(file, current, target);
    Ok(())
}

fn persist_pending_write(file: &Path, current: &str, target: &str) -> Result<()> {
    let force_disk = FORCE_DISK_PENDING_WRITE.with(Cell::get);
    if stage_transaction_pending_write(file, current, target, force_disk)? {
        return Ok(());
    }
    persist_pending_write_scoped(
        file,
        current,
        target,
        force_disk,
        component_scope::changed_component_scope(current, target),
    )
}

/// Publish one tracked-work write under its declared component scope
/// (`#cpwritecomponentscoped`), so the relay diffs only those component bodies
/// and refuses a target that drifted outside them.
fn persist_pending_write_scoped(
    file: &Path,
    current: &str,
    target: &str,
    force_disk: bool,
    scope: Option<ComponentWriteScope>,
) -> Result<()> {
    match scope {
        Some(scope) => component_scope::with_component_write_scope(scope, || {
            persist_pending_write_now(file, current, target, force_disk)
        }),
        None => persist_pending_write_now(file, current, target, force_disk),
    }
}

/// Plan every tracked-work command in `f` against virtual document contents and
/// publish the resulting targets only after the entire mutation envelope
/// validates. Same-document closeout flags therefore produce one tracked-work
/// write, and a later semantic error cannot strand earlier adds or moves.
pub fn with_pending_write_transaction<T>(
    primary_file: &Path,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    run_pending_write_transaction(primary_file, true, f)
}

/// `#prmergeguardpr`: plan the same tracked-work mutation envelope against
/// virtual document contents and then **discard** every buffered target. The
/// caller learns whether the flag set would be rejected without any document,
/// archive, or editor write happening — so closeout can validate mutations
/// before the response cell is published instead of stranding a half-applied
/// cycle when a later mutation turns out to be rejectable.
pub fn with_pending_write_transaction_dry_run<T>(
    primary_file: &Path,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    run_pending_write_transaction(primary_file, false, f)
}

/// How many times one tracked-work change is derived before it gives up because
/// every derivation lost to a concurrent write. Same budget as the queue claim
/// projection. One background maintenance pass writes the document about four
/// times.
const LOST_WRITE_MAX_ATTEMPTS: u32 = 8;

/// `#q-a1916b38ef89`: run one tracked-work change on `file`, and run it again
/// from a fresh read when its write loses to a concurrent writer.
///
/// Detached queue maintenance rewrites the document while a foreground command
/// is between its read and its compare-and-swap. The refused write touched
/// nothing ([`agent_doc_effect_cas::LostWriteRace`]), so `f` re-reads the
/// document that won and derives the change over it; the concurrent write is
/// never overwritten and the change lands at most once. Lazily owns the attempts
/// (`#implementlazilyowned`): each lost race is `Superseded`, and every other
/// error is returned unchanged.
///
/// Each attempt is its own tracked-work transaction, so its success receipts
/// print only after the write lands. `f` must mutate nothing but `file` and the
/// archives it stages through the transaction, which are put back when the
/// document write loses. The one exception is the additive, id-keyed record of
/// queue rows this binary mirrors, which must exist before the row is visible.
/// A change that discards text must also pass [`FirstDiscards`].
/// Inside a caller's transaction `f` only stages, so it runs once and that
/// transaction owns the write.
pub fn rederive_on_lost_write<T>(
    file: &Path,
    operation: &str,
    mut f: impl FnMut() -> Result<T>,
) -> Result<T> {
    if PENDING_WRITE_TRANSACTION.with(|slot| slot.borrow().is_some()) {
        return f();
    }
    let drive = agent_doc_effect_cas::drive_effect_epochs(
        &format!("tracked-work:{operation}:{}", file.display()),
        "document:unobserved",
        LOST_WRITE_MAX_ATTEMPTS,
        &mut |epoch| match with_pending_write_transaction(file, &mut f) {
            Ok(value) => Ok(agent_doc_effect_cas::EpochStep::Applied {
                receipt: value,
                authority: format!("landed:{}", epoch.attempt),
            }),
            Err(error) => match error.downcast_ref::<agent_doc_effect_cas::LostWriteRace>() {
                Some(race) => Ok(agent_doc_effect_cas::EpochStep::Superseded {
                    observed: race.current_hash.clone(),
                    reason: error,
                }),
                None => Err(error),
            },
        },
        &mut |attempt, error: &anyhow::Error| {
            agent_doc_ops_log_io::log_op(
                file,
                &format!(
                    "tracked_work_lost_write_retry file={} operation={operation} attempt={attempt} max={LOST_WRITE_MAX_ATTEMPTS} error={} (#q-a1916b38ef89)",
                    file.display(),
                    format!("{error:#}").replace('\n', " | "),
                ),
            );
            Ok(agent_doc_effect_cas::Pace::Continue)
        },
    )?;
    match drive {
        agent_doc_effect_cas::EpochDrive::Applied(value) => Ok(value),
        agent_doc_effect_cas::EpochDrive::Exhausted { reason, .. }
        | agent_doc_effect_cas::EpochDrive::Stopped { reason, .. } => {
            Err(reason.context(format!(
                "{operation} was not applied to {}: another writer changed the document during all {LOST_WRITE_MAX_ATTEMPTS} attempts. Nothing was written; run it again once the other writer finishes (#q-a1916b38ef89)",
                file.display()
            )))
        }
    }
}

/// What the first derivation of a change was going to delete or replace
/// (`#q-0a15e6278919`).
///
/// `edit`, `remove`, `clear` and the update half of `upsert` discard text that
/// exists nowhere else. Deriving them again from the document that won could
/// discard text its author wrote after this command read the document: another
/// edit of the same item, an item added to a list being cleared, a new match for
/// `remove --contains`. A later attempt may therefore discard only what the
/// first one was going to; anything else ends the command with nothing written.
#[derive(Debug, Default)]
struct FirstDiscards {
    first: Option<HashSet<String>>,
}

impl FirstDiscards {
    fn admit(&mut self, file: &Path, discarded: Vec<String>) -> Result<()> {
        let Some(first) = &self.first else {
            self.first = Some(discarded.into_iter().collect());
            return Ok(());
        };
        let unseen: Vec<&str> = discarded
            .iter()
            .filter(|text| !first.contains(*text))
            .map(|text| text.lines().next().unwrap_or_default())
            .collect();
        anyhow::ensure!(
            unseen.is_empty(),
            "another writer changed {} while this command ran, and applying the command now would discard text it had not read: {}. Nothing was written; check the document, then run the command again if it is still right (#q-0a15e6278919)",
            file.display(),
            unseen
                .iter()
                .map(|line| format!("`{}`", element::item_text_preview(line)))
                .collect::<Vec<_>>()
                .join(", ")
        );
        Ok(())
    }
}

/// Lines of `before` that `after` no longer holds, checkbox included.
fn dropped_lines(before: &str, after: &str) -> Vec<String> {
    let kept: HashSet<&str> = after.lines().map(str::trim).collect();
    before
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !kept.contains(line))
        .map(str::to_string)
        .collect()
}

/// Item texts of `before` that `after` no longer holds. The checkbox is left
/// out: an edit keeps whatever state the item has.
fn replaced_item_texts(before: &str, after: &str) -> Vec<String> {
    let texts = |body: &str| {
        backlog::parse_items(body)
            .1
            .into_iter()
            .map(|item| {
                format!("[#{}] {}\n{}", item.id, item.text, item.continuation)
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
    };
    let kept: HashSet<String> = texts(after).into_iter().collect();
    texts(before)
        .into_iter()
        .filter(|text| !kept.contains(text))
        .collect()
}

/// One standalone tracked-work command that writes the document
/// (`agent-doc backlog|icebox|review <FILE> ...`).
///
/// `done` is separate because its completion also strikes the queue, and `list`
/// and `keep-unqueued` do not write the document.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TrackedWorkCommand {
    Add { item: String, gated: bool },
    Upsert { key: String, text: String },
    Remove { target: String, contains: bool },
    Reap,
    Backfill,
    Reopen { id: String, queue: bool },
    Requeue { ids: Vec<String> },
    Edit { id: String, text: String },
    Clear,
    Reorder { ids: Vec<String> },
    ResolveGate { gate_type: String },
    SetGateType { id: String, gate_type: String },
    SetVerify { id: String, spec: String },
    SetAttr { attr: String, value: Option<String> },
    UnsetAttr { attr: String },
}

impl TrackedWorkCommand {
    fn name(&self) -> &'static str {
        match self {
            Self::Add { gated: false, .. } => "add",
            Self::Add { gated: true, .. } => "add_gated",
            Self::Upsert { .. } => "upsert",
            Self::Remove { .. } => "remove",
            Self::Reap => "reap",
            Self::Backfill => "backfill",
            Self::Reopen { .. } => "reopen",
            Self::Requeue { .. } => "requeue",
            Self::Edit { .. } => "edit",
            Self::Clear => "clear",
            Self::Reorder { .. } => "reorder",
            Self::ResolveGate { .. } => "resolve_gate",
            Self::SetGateType { .. } => "set_gate_type",
            Self::SetVerify { .. } => "set_verify",
            Self::SetAttr { .. } => "set_attr",
            Self::UnsetAttr { .. } => "unset_attr",
        }
    }
}

/// Run one standalone tracked-work command on `list`, deriving it again when its
/// write loses to a concurrent writer (`#q-0a15e6278919`).
///
/// This is the one place the standalone commands get their retry, so a new
/// [`TrackedWorkCommand`] cannot be added without it. Whatever must not change
/// between attempts is fixed here, outside them: the `set-verify` timestamp and
/// [`FirstDiscards`].
pub fn run_standalone(
    file: &Path,
    list: backlog::TrackedWorkList,
    command: &TrackedWorkCommand,
) -> Result<()> {
    use TrackedWorkCommand as Command;
    use backlog::TrackedWorkList::{Backlog, Icebox};

    if let (Backlog, Command::Add { item, gated }) = (list, command) {
        // Its read-back must see the landed document, not the staged one.
        return add_verified(file, item, *gated);
    }
    let set_at = unix_now_secs();
    let mut discards = FirstDiscards::default();
    let operation = format!("{}_{}", list.label(), command.name());
    rederive_on_lost_write(file, &operation, || match (list, command) {
        (_, Command::SetAttr { attr, value }) => set_attr(file, list, attr, value.as_deref()),
        (_, Command::UnsetAttr { attr }) => unset_attr(file, list, attr),
        (Backlog | Icebox, Command::Remove { target, contains }) => {
            remove_from_list(file, list, target, *contains, &mut discards)
        }
        (Backlog | Icebox, Command::Reap) => reap_list(file, list),
        (Backlog | Icebox, Command::Backfill) => backfill_list(file, list),
        (Backlog | Icebox, Command::Edit { id, text }) => {
            edit_list(file, list, id, text, &mut discards)
        }
        (Backlog | Icebox, Command::Clear) => clear_list(file, list, &mut discards),
        (Backlog, Command::Reopen { id, queue }) => reopen(file, id, *queue),
        (Icebox, Command::Reopen { id, queue }) => icebox_reopen(file, id, *queue),
        (Backlog, Command::Reorder { ids }) => reorder(file, ids),
        (Icebox, Command::Reorder { ids }) => icebox_reorder(file, ids),
        (Icebox, Command::Add { item, gated: false }) => icebox_add(file, item),
        (Backlog, Command::Upsert { key, text }) => {
            upsert_pinned(file, key, text, &mut discards).map(|_| ())
        }
        (Backlog, Command::Requeue { ids }) => requeue(file, ids),
        (Backlog, Command::ResolveGate { gate_type }) => resolve_gate(file, gate_type),
        (Backlog, Command::SetGateType { id, gate_type }) => set_gate_type(file, id, gate_type),
        (Backlog, Command::SetVerify { id, spec }) => set_gate_verify_at(file, id, spec, set_at),
        _ => anyhow::bail!(
            "agent:{} does not support `{}`",
            list.label(),
            command.name()
        ),
    })
}

/// `#trackedworkdropped`: a structural refusal when this envelope's target for
/// `document` has broken component markers that its initial content did not.
///
/// A document that was already broken is left to the existing write-boundary
/// guards and repair paths; this gate only refuses breakage the envelope itself
/// introduced, and names the target line that carries the offending marker so
/// the tracked item responsible is identifiable.
fn tracked_work_structure_refusal(document: &DeferredPendingWrite) -> Option<anyhow::Error> {
    if document.initial == document.target {
        return None;
    }
    let reason = agent_doc_element::element::component_parse_failure(&document.target)?;
    if agent_doc_element::element::component_parse_failure(&document.initial).is_some() {
        return None;
    }
    let offending_lines: Vec<String> = document
        .target
        .lines()
        .enumerate()
        .filter(|(_, line)| {
            !agent_doc_element::element::live_component_markers_in_item_text(line).is_empty()
                && !document.initial.lines().any(|initial| initial == *line)
        })
        .map(|(index, line)| {
            format!(
                "line {}: {}",
                index + 1,
                agent_doc_element::element::item_text_preview(line)
            )
        })
        .collect();
    let offending = if offending_lines.is_empty() {
        String::new()
    } else {
        format!(
            " Offending tracked-work line(s): {}.",
            offending_lines.join("; ")
        )
    };
    Some(anyhow::anyhow!(
        "tracked-work mutations for {} would break its component structure ({reason}), so \
         the whole tracked-work envelope was refused and nothing was written.{offending} A \
         tracked item's text must not carry a literal agent-doc component marker; quote it \
         in backticks or rephrase it, then rerun (#trackedworkdropped)",
        document.file.display()
    ))
}

fn run_pending_write_transaction<T>(
    primary_file: &Path,
    publish: bool,
    f: impl FnOnce() -> Result<T>,
) -> Result<T> {
    let primary_file = transaction_path(primary_file);
    PENDING_WRITE_TRANSACTION.with(|slot| {
        if slot.borrow().is_some() {
            anyhow::bail!("nested tracked-work transactions are not supported");
        }
        *slot.borrow_mut() = Some(PendingWriteTransaction {
            primary_file,
            documents: Vec::new(),
            raw_writes: Vec::new(),
            receipts: Vec::new(),
        });
        Ok(())
    })?;

    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
    let transaction = PENDING_WRITE_TRANSACTION.with(|slot| {
        slot.borrow_mut()
            .take()
            .expect("tracked-work transaction disappeared")
    });
    let value = match result {
        Ok(Ok(value)) => value,
        Ok(Err(err)) => return Err(err),
        Err(payload) => std::panic::resume_unwind(payload),
    };

    // `#trackedworkdropped`: the envelope must not be the thing that breaks a
    // document's component structure. The write boundary would refuse such a
    // target anyway ("refusing structurally invalid canonical target") — but
    // only at publish time, after the response cell is already durable, which
    // strands the response beside a tracked-work half that can never land.
    // Checking here makes the validation pass (`publish == false`) refuse it
    // first, while nothing is authoritative.
    for document in &transaction.documents {
        if let Some(refusal) = tracked_work_structure_refusal(document) {
            return Err(refusal);
        }
    }

    if !publish {
        // Validation-only pass: the whole envelope planned successfully, so the
        // buffered targets are dropped and nothing becomes authoritative.
        return Ok(value);
    }

    let mut published_raw_writes = Vec::with_capacity(transaction.raw_writes.len());
    for raw_write in transaction.raw_writes {
        let previous = match std::fs::read_to_string(&raw_write.file) {
            Ok(content) => Some(content),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => {
                return Err(err).with_context(|| {
                    format!(
                        "failed to read archive {} before its deferred write",
                        raw_write.file.display()
                    )
                });
            }
        };
        if let Some(parent) = raw_write.file.parent() {
            std::fs::create_dir_all(parent).with_context(|| {
                format!(
                    "failed to create deferred archive directory {}",
                    parent.display()
                )
            })?;
        }
        agent_doc_fs::write_atomic(&raw_write.file, raw_write.target.as_bytes()).with_context(
            || {
                format!(
                    "failed to publish deferred archive {}",
                    raw_write.file.display()
                )
            },
        )?;
        published_raw_writes.push((raw_write, previous));
    }

    let mut a_document_landed = false;
    let mut documents = transaction.documents;
    documents.sort_by_key(|document| document.file == transaction.primary_file);
    for document in documents {
        if document.initial == document.target {
            continue;
        }
        if let Err(error) = persist_pending_write_scoped(
            &document.file,
            &document.initial,
            &document.target,
            document.force_disk,
            document.component_scope.clone(),
        ) {
            if !a_document_landed
                && error
                    .downcast_ref::<agent_doc_effect_cas::LostWriteRace>()
                    .is_some()
            {
                undo_raw_writes(published_raw_writes).map_err(|undo| {
                    anyhow::anyhow!("{undo:#}; the document write itself failed first: {error:#}")
                })?;
            }
            return Err(error);
        }
        a_document_landed = true;
    }
    for receipt in transaction.receipts {
        receipt.emit();
    }
    Ok(value)
}

/// `#q-0a15e6278919`: put the archives back when the document they belong to
/// provably was not written.
///
/// Archives publish before the document, so a crash between the two duplicates
/// a completed item instead of losing it. A lost race is not a crash: leaving
/// the archive changed would drop the item `reopen` took out of it, and make a
/// second derivation start from a state its first one invented. An archive that
/// someone else changed in between is not touched and is an error, which also
/// stops the retry.
fn undo_raw_writes(published: Vec<(DeferredRawWrite, Option<String>)>) -> Result<()> {
    for (written, previous) in published.into_iter().rev() {
        let archive = written.file.display();
        let current = std::fs::read_to_string(&written.file)
            .with_context(|| format!("failed to read archive {archive} to restore it"))?;
        anyhow::ensure!(
            current == written.target,
            "archive {archive} was changed by another writer and could not be restored; compare it with git before running the command again (#q-0a15e6278919)"
        );
        match previous {
            Some(previous) => agent_doc_fs::write_atomic(&written.file, previous.as_bytes()),
            None => std::fs::remove_file(&written.file).map_err(Into::into),
        }
        .with_context(|| format!("failed to restore archive {archive}"))?;
    }
    Ok(())
}

pub(crate) fn deferred_raw_content(file: &Path) -> Option<String> {
    let file = transaction_path(file);
    PENDING_WRITE_TRANSACTION.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|transaction| {
                transaction
                    .raw_writes
                    .iter()
                    .find(|write| write.file == file)
            })
            .map(|write| write.target.clone())
    })
}

pub(crate) fn stage_raw_write(file: &Path, target: String) -> bool {
    let file = transaction_path(file);
    PENDING_WRITE_TRANSACTION.with(|slot| {
        let mut slot = slot.borrow_mut();
        let Some(transaction) = slot.as_mut() else {
            return false;
        };
        if let Some(write) = transaction
            .raw_writes
            .iter_mut()
            .find(|write| write.file == file)
        {
            write.target = target;
        } else {
            transaction
                .raw_writes
                .push(DeferredRawWrite { file, target });
        }
        true
    })
}

/// Apply a caller-supplied pure document rewrite through the tracked-work write
/// path, so it lands with exactly the same reachability as the backlog mutation
/// it accompanies.
///
/// `#queueatcreate` / `#5d9f`: the same-cycle queue enqueue used to persist via
/// `persist_queue_maintenance_doc`, which hard-requires a ready editor model and
/// discards its work otherwise. A backlog add in the SAME write persists via
/// `persist_pending_write` -> `converge_or_disk_write`, which succeeds. So one
/// write could grow `agent:backlog` while silently dropping the matching
/// `agent:queue` head — two persistence paths with different reachability, which
/// is the bug surface itself. Routing the enqueue through here makes backlog and
/// queue move together or not at all.
///
/// `rewrite` receives the current document and returns the new document, or
/// `None` to leave it untouched. Returns whether a write happened.
pub fn apply_document_rewrite(
    file: &Path,
    source: &str,
    rewrite: impl FnOnce(&str) -> Result<Option<String>>,
) -> Result<bool> {
    let current = read_command_document(file, source)?;
    let Some(target) = rewrite(&current)? else {
        return Ok(false);
    };
    if target == current {
        return Ok(false);
    }
    persist_pending_write(file, &current, &target)?;
    Ok(true)
}

fn read_command_document(file: &Path, source: &str) -> Result<String> {
    if let Some(content) = transaction_document_content(file) {
        return Ok(content);
    }
    let force_disk = FORCE_DISK_PENDING_WRITE.with(Cell::get);
    let content = if force_disk {
        crate::force_disk_document_content(file, source)
            .with_context(|| format!("{source}: failed to read disk document"))
    } else {
        crate::current_document_content(file, source)
            .with_context(|| format!("{source}: failed to resolve current document"))
    }?;
    register_transaction_document(file, &content);
    Ok(content)
}

fn find_tracked_list_component(
    file: &Path,
    list: backlog::TrackedWorkList,
) -> Result<(String, element::Component)> {
    let content = read_command_document(file, "backlog_find_tracked_list_component")?;
    let comp = backlog::find_tracked_work_component_in_content(&content, list)?;
    Ok((content, comp))
}

fn find_pending_component(file: &Path) -> Result<(String, element::Component)> {
    find_tracked_list_component(file, backlog::TrackedWorkList::Backlog)
}

fn find_component_containing_open_id(
    file: &Path,
    id: &str,
) -> Result<(String, element::Component)> {
    let content = read_command_document(file, "backlog_find_open_id_component")?;
    let comp = backlog::find_open_tracked_work_component_in_content(&content, id)?;
    Ok((content, comp))
}

pub fn open_item_component_name(file: &Path, id: &str) -> Result<Option<String>> {
    let content = read_command_document(file, "backlog_open_item_component")?;
    backlog::open_tracked_work_component_name_in_content(&content, id)
}

fn tracked_work_id_already_resolved_in_content(
    file: &Path,
    content: &str,
    id: &str,
) -> Result<bool> {
    let id = backlog::normalize_pending_id(id);
    if id.is_empty() {
        return Ok(false);
    }
    if agent_doc_cycle_state_io::resolved_pending_ids(file)?.contains(&id) {
        return Ok(true);
    }

    if backlog::content_has_resolved_tracked_work_id(content, &id)? {
        return Ok(true);
    }

    // External `agent:done archive=...` is the canonical completed-work
    // surface for large sessions. A pending-only closeout repair may arrive
    // after mark -> reap moved the item there; treating that as "not found"
    // makes the otherwise-idempotent `--done` repair impossible and leaves the
    // committed cycle permanently failing session-check.
    Ok(external_done_archive_ids(file, content)?.contains(&id))
}

fn log_symptom_dedupe(file: &Path, surface: &str, id: &str, key: &backlog::SymptomDedupeKey) {
    pending_ops_log(
        file,
        format!(
            "symptom_dedupe_attached file={} surface={} id={} {}",
            file.display(),
            surface,
            backlog::normalize_pending_id(id),
            key.log_fields()
        ),
    );
}

/// Log and report that an explicit-id add is already satisfied by the document.
///
/// `#captureresumereplaynotidempotent`: a captured-closeout resume replays the
/// tracked-work mutations it recorded, so it can reach an add its own earlier
/// run already inserted. Same id + same text is the same item, so the add is a
/// no-op instead of the `#preset-item-id-collision-enforce` refusal that used
/// to turn a fully-applied document into `refusing to commit a half-applied
/// cycle`. A different text under the same id is still a real collision.
fn explicit_add_already_satisfied(
    file: &Path,
    full_content: &str,
    surface: &str,
    item: &str,
) -> bool {
    satisfied_add(file, full_content, surface, item).is_some()
}

/// [`explicit_add_already_satisfied`], returning the id the add already landed
/// under. `#respondcloseoutbacklog`: covers an inferred leading bare `#tag` as
/// well as `id=` / `[#id]`, so a second application of the same bare-tag add is
/// a logged no-op instead of a duplicate filed under a coined id.
fn satisfied_add(file: &Path, full_content: &str, surface: &str, item: &str) -> Option<String> {
    let satisfied = backlog::add_already_satisfied(full_content, item)?;
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "backlog_add_already_satisfied file={} surface={surface} component={} id=#{} item={}",
            file.display(),
            satisfied.component,
            satisfied.id,
            item.replace('\n', " "),
        ),
    );
    Some(satisfied.id)
}

/// Ids a newly minted tracked-work identity must not reuse. The pure document
/// registry includes active rows, completed rows, presets, and inline done
/// history; this I/O adapter adds the configured external done archive.
fn reserved_identity_ids(file: &Path, content: &str) -> Result<HashSet<String>> {
    let mut reserved = backlog::document_reserved_identity_ids(content);
    reserved.extend(external_done_archive_ids(file, content)?);
    Ok(reserved)
}

/// Add a new item to the pending component (assigns a stable hash id + `[ ]`
/// or `[/]`) at the beginning of the list. Supports canonical `id=<custom> `
/// syntax and compatibility `[#custom] ` input to preserve a custom id. Prints
/// the assigned hash id to stdout.
pub fn add(file: &Path, item: &str, gated: bool) -> Result<()> {
    let (full_content, comp) = find_pending_component(file)?;
    if explicit_add_already_satisfied(file, &full_content, "backlog", item) {
        return Ok(());
    }
    backlog::ensure_new_item_explicit_id_available(&full_content, item)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let doc_id = agent_doc_hash::document_id_for_path(file);
    let reserved = reserved_identity_ids(file, &full_content)?;
    let outcome = backlog::op_add_with_outcome_reserved(existing, item, &doc_id, gated, &reserved)?;
    let canonical = backlog::canonicalize_tracked_work_body(&outcome.body, &doc_id);
    let new_doc = comp.replace_content(&full_content, &canonical);
    persist_pending_write(file, &full_content, &new_doc)?;
    if let Some(key) = outcome.deduped_key.as_ref() {
        log_symptom_dedupe(file, "backlog", &outcome.id, key);
    }
    Ok(())
}

/// `#addreadback` (GH #69 §3): the standalone `agent-doc backlog <FILE> add`
/// command. A write the editor path only *retained* returns Ok while the next
/// command's read may not see it, so a script issuing adds back to back lost
/// every item but one with exit 0 and no output. After the add, re-read through
/// the SAME resolver the next command uses and fail loudly unless the new item
/// -- and every item that was already there -- is visible. Exit non-zero is
/// the caller's cue to retry or batch (`write --commit --backlog-add ... ×N`).
///
/// `before` is the document the landed attempt derived from, so an item another
/// writer removed during a lost race is not reported as lost by this add.
pub fn add_verified(file: &Path, item: &str, gated: bool) -> Result<()> {
    let before = rederive_on_lost_write(file, "backlog_add", || {
        let before = read_command_document(file, "backlog_add_readback_before")?;
        add(file, item, gated)?;
        Ok(before)
    })?;
    let after = read_command_document(file, "backlog_add_readback_after")?;
    add_readback_verdict(file, &before, &after, item)
}

fn backlog_item_ids(content: &str) -> Result<Vec<String>> {
    let comp = match backlog::find_tracked_work_component_in_content(
        content,
        backlog::TrackedWorkList::Backlog,
    ) {
        Ok(comp) => comp,
        Err(_) => return Ok(Vec::new()),
    };
    let (_, items, _) = backlog::parse_items(comp.content(content));
    Ok(items.into_iter().map(|item| item.id).collect())
}

fn add_readback_verdict(file: &Path, before: &str, after: &str, item: &str) -> Result<()> {
    let before_ids = backlog_item_ids(before)?;
    let after_ids = backlog_item_ids(after)?;
    let lost: Vec<&String> = before_ids
        .iter()
        .filter(|id| !after_ids.contains(id))
        .collect();
    let added = after_ids.iter().any(|id| !before_ids.contains(id));
    // A dedupe (the item was already tracked) is a satisfied no-op.
    let already_present = before == after && before.contains(item.trim());
    if lost.is_empty() && (added || already_present) {
        return Ok(());
    }
    anyhow::bail!(
        "backlog add: the write for {} was accepted but is NOT visible to the next command yet \
         (new item visible: {added}; previously visible items now missing: {}). Running more \
         `backlog add` calls now would build on the stale document and silently lose items. \
         Retry once the editor delivers, or add them in ONE write: `agent-doc write --commit {} \
         --backlog-only --backlog-add \"...\" --backlog-add \"...\"` (#addreadback)",
        file.display(),
        if lost.is_empty() {
            "none".to_string()
        } else {
            lost.iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(", ")
        },
        file.display()
    )
}

/// `#backlogupsert` (GH #69 §4): add-or-update keyed on a caller-supplied
/// stable key instead of the text hash. A collector syncing external state
/// (`[GL:proj!12:review]`, `[JIRA:ABC-1]`) calls this every run: the open
/// backlog item whose text contains `key` is edited in place (id kept) when its
/// text changed, otherwise a new item is added. `text` gains a `key ` prefix
/// when it does not already contain the key, so the next run matches it.
/// Returns the id only when a new item was inserted. Errors when the key
/// matches more than one open item -- that is ambiguous, not an upsert.
pub fn upsert(file: &Path, key: &str, text: &str) -> Result<Option<String>> {
    upsert_pinned(file, key, text, &mut FirstDiscards::default())
}

fn upsert_pinned(
    file: &Path,
    key: &str,
    text: &str,
    discards: &mut FirstDiscards,
) -> Result<Option<String>> {
    let key = key.trim();
    anyhow::ensure!(!key.is_empty(), "--backlog-upsert: key must not be empty");
    let text = if text.contains(key) {
        text.trim().to_string()
    } else {
        format!("{key} {}", text.trim())
    };
    let (full_content, comp) = find_pending_component(file)?;
    let (_, items, _) = backlog::parse_items(comp.content(&full_content));
    let matches: Vec<_> = items
        .iter()
        .filter(|item| !item.is_done() && item.text.contains(key))
        .collect();
    match matches.as_slice() {
        [] => {
            discards.admit(file, Vec::new())?;
            let before: HashSet<String> = items.iter().map(|item| item.id.clone()).collect();
            add(file, &text, false)?;
            let after = read_command_document(file, "backlog_upsert_added")?;
            Ok(backlog_item_ids(&after)?
                .into_iter()
                .find(|id| !before.contains(id)))
        }
        [existing] => {
            if existing.text.trim() != text {
                edit_list(
                    file,
                    backlog::TrackedWorkList::Backlog,
                    &existing.id,
                    &text,
                    discards,
                )?;
            }
            Ok(None)
        }
        many => anyhow::bail!(
            "--backlog-upsert: key `{key}` matches {} open backlog items ({}); make the key unique",
            many.len(),
            many.iter()
                .map(|item| format!("#{}", item.id))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// Attribute edits this command accepts, per tracked-work component.
///
/// `#bkqattrcli`: an unrestricted set-attr would let a typo land a permanently
/// ignored attribute on a live document, which is the class of silent failure this
/// command exists to remove. `queue` and `priority` are the two that actually
/// change tracked-work behaviour; `queue` on `agent:icebox` and `agent:review` is
/// deliberately absent because neither list ever auto-populates `agent:queue`
/// (parked work, and gated work awaiting an external gate, respectively).
fn editable_marker_attrs(list: backlog::TrackedWorkList) -> &'static [&'static str] {
    match list {
        backlog::TrackedWorkList::Backlog => &["queue", "priority"],
        backlog::TrackedWorkList::Icebox | backlog::TrackedWorkList::Review => &["priority"],
    }
}

fn validate_editable_attr(list: backlog::TrackedWorkList, attr: &str) -> Result<()> {
    let allowed = editable_marker_attrs(list);
    if allowed.contains(&attr) {
        return Ok(());
    }
    anyhow::bail!(
        "`{attr}` is not an editable `agent:{}` attribute (accepted: {}). \
         An unrecognized attribute is parsed but ignored, so setting it would \
         look like it worked and change nothing.",
        list.label(),
        allowed.join(", "),
    )
}

/// Validate the `queue` sync mode or explicit queue id before it reaches the document.
///
/// A `queue=<garbage>` marker parses, so preflight only warns about it later while
/// nothing mirrors in the meantime. Refusing at the command boundary keeps the
/// document in a state whose behaviour matches what the operator asked for.
fn validate_attr_value(attr: &str, value: Option<&str>) -> Result<()> {
    if attr != "queue" {
        if let Some(value) = value {
            anyhow::bail!("`{attr}` is a boolean marker attribute; drop the `={value}` value");
        }
        return Ok(());
    }
    let Some(value) = value else {
        return Ok(());
    };
    if agent_doc_queue::document_queue::BacklogQueueSyncMode::parse(value).is_some()
        || agent_doc_queue::queue_set::QueueId::parse(value).is_ok()
    {
        return Ok(());
    }
    anyhow::bail!(
        "`queue={value}` is neither a recognized backlog sync mode nor a valid queue id \
         (use `sync`, `append`, `prepend`, a queue id, or the bare `queue` flag)"
    )
}

/// A syntactically valid non-mode `queue=<id>` is useful only when that queue
/// exists in this document. Manual documents with stale targets are diagnosed
/// by preflight placement debt, but the mutation command must not create one.
fn validate_queue_attr_target(content: &str, value: Option<&str>) -> Result<()> {
    let Some(value) = value.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(());
    };
    if agent_doc_queue::document_queue::BacklogQueueSyncMode::parse(value).is_some() {
        return Ok(());
    }
    let components = element::parse(content).context("failed to parse queue target components")?;
    let queues = agent_doc_queue::queue_set::QueueSet::parse(content, &components)
        .map_err(anyhow::Error::new)
        .context("failed to resolve queue target topology")?;
    if queues.block(value).is_some() {
        return Ok(());
    }
    anyhow::bail!(
        "`queue={value}` is not a recognized backlog sync mode and does not match any queue id \
         in this document (use `sync`, `append`, `prepend`, a declared queue id, or bare `queue`)"
    )
}

/// Set an attribute on a tracked-work component's opening marker.
///
/// `#bkqattrcli`: attributes live in the marker span, so no content command could
/// reach them — `agent-doc backlog add` mirrors into `agent:queue` only when the
/// marker carries `queue`, and the sole way to add it was hand-editing a file that
/// may be open in a live editor (a raw disk edit there becomes a disk candidate the
/// agent must never resolve). This routes the marker mutation through the same
/// editor-converging write path as `backlog add`.
pub fn set_attr(
    file: &Path,
    list: backlog::TrackedWorkList,
    attr: &str,
    value: Option<&str>,
) -> Result<()> {
    let attr = attr.trim();
    validate_editable_attr(list, attr)?;
    validate_attr_value(attr, value)?;
    let (full_content, comp) = find_tracked_list_component(file, list)?;
    if attr == "queue" {
        validate_queue_attr_target(&full_content, value)?;
    }
    let marker = &full_content[comp.open_start..comp.open_end];
    let next_marker = element::set_open_marker_attr(marker, attr, value)
        .with_context(|| format!("failed to set `{attr}` on agent:{}", list.label()))?;
    if next_marker == marker {
        return Ok(());
    }
    let mut new_doc = String::with_capacity(full_content.len() + next_marker.len());
    new_doc.push_str(&full_content[..comp.open_start]);
    new_doc.push_str(&next_marker);
    new_doc.push_str(&full_content[comp.open_end..]);
    persist_pending_write(file, &full_content, &new_doc)
}

/// Remove an attribute from a tracked-work component's opening marker.
/// Removing an absent attribute is a no-op.
pub fn unset_attr(file: &Path, list: backlog::TrackedWorkList, attr: &str) -> Result<()> {
    let attr = attr.trim();
    validate_editable_attr(list, attr)?;
    let (full_content, comp) = find_tracked_list_component(file, list)?;
    let marker = &full_content[comp.open_start..comp.open_end];
    let next_marker = element::unset_open_marker_attr(marker, attr)
        .with_context(|| format!("failed to unset `{attr}` on agent:{}", list.label()))?;
    if next_marker == marker {
        return Ok(());
    }
    let mut new_doc = String::with_capacity(full_content.len());
    new_doc.push_str(&full_content[..comp.open_start]);
    new_doc.push_str(&next_marker);
    new_doc.push_str(&full_content[comp.open_end..]);
    persist_pending_write(file, &full_content, &new_doc)
}

pub fn icebox_add(file: &Path, item: &str) -> Result<()> {
    add_many_to_list(
        file,
        &[item.to_string()],
        false,
        backlog::TrackedWorkList::Icebox,
    )
    .map(|_| ())
}

/// Add multiple new items while preserving the caller's flag order, top-down, at
/// the beginning of the pending list: the first item lands topmost ("what you
/// read is what you get").
fn add_many_to_list(
    file: &Path,
    items: &[String],
    gated: bool,
    list: backlog::TrackedWorkList,
) -> Result<Vec<String>> {
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let (full_content, comp) = find_tracked_list_component(file, list)?;
    let items: Vec<String> = items
        .iter()
        .filter(|item| !explicit_add_already_satisfied(file, &full_content, list.label(), item))
        .cloned()
        .collect();
    if items.is_empty() {
        return Ok(Vec::new());
    }
    let items = items.as_slice();
    for item in items {
        backlog::ensure_new_item_explicit_id_available(&full_content, item)?;
    }
    let existing = &full_content[comp.open_end..comp.close_start];
    let doc_id = agent_doc_hash::document_id_for_path(file);
    let reserved = reserved_identity_ids(file, &full_content)?;
    let outcome = backlog::op_prepend_many_with_outcomes_reserved(
        existing, items, &doc_id, gated, &reserved,
    )?;
    for failure in &outcome.failures {
        pending_receipt!(
            "warning: skipped tracked-work item {:?}: {}",
            failure.text,
            failure.error
        );
    }
    let canonical = backlog::canonicalize_tracked_work_body(&outcome.body, &doc_id);
    let new_doc = comp.replace_content(&full_content, &canonical);
    persist_pending_write(file, &full_content, &new_doc)?;
    let mut ids = Vec::new();
    for item in &outcome.outcomes {
        if item.inserted {
            ids.push(item.id.clone());
        } else if let Some(key) = item.deduped_key.as_ref() {
            log_symptom_dedupe(file, list.label(), &item.id, key);
        }
    }
    Ok(ids)
}

pub fn add_many(file: &Path, items: &[String], gated: bool) -> Result<Vec<String>> {
    add_many_to_list(file, items, gated, backlog::TrackedWorkList::Backlog)
}

pub fn icebox_add_many(file: &Path, items: &[String]) -> Result<Vec<String>> {
    add_many_to_list(file, items, false, backlog::TrackedWorkList::Icebox)
}

/// `#ah0s`: insert a new item at an explicit position relative to the active
/// list (after/before an anchor id, or at the tail), instead of the front
/// default. Returns the assigned id.
fn add_at_to_list(
    file: &Path,
    item: &str,
    position: backlog::AddPosition<'_>,
    list: backlog::TrackedWorkList,
) -> Result<String> {
    let (full_content, comp) = find_tracked_list_component(file, list)?;
    if let Some(id) = satisfied_add(file, &full_content, list.label(), item) {
        return Ok(id);
    }
    backlog::ensure_new_item_explicit_id_available(&full_content, item)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let doc_id = agent_doc_hash::document_id_for_path(file);
    let outcome = backlog::op_add_at_with_outcome(existing, item, &doc_id, false, position)?;
    let canonical = backlog::canonicalize_tracked_work_body(&outcome.body, &doc_id);
    let new_doc = comp.replace_content(&full_content, &canonical);
    persist_pending_write(file, &full_content, &new_doc)?;
    if let Some(key) = outcome.deduped_key.as_ref() {
        log_symptom_dedupe(file, list.label(), &outcome.id, key);
    }
    Ok(outcome.id)
}

fn add_at(file: &Path, item: &str, position: backlog::AddPosition<'_>) -> Result<String> {
    add_at_to_list(file, item, position, backlog::TrackedWorkList::Backlog)
}

/// `#ah0s`: `--pending-add-after <id> "<text>"`. Repeatable; chaining
/// after A "B" then after B "C" builds A→B→C deterministically.
pub fn add_after(file: &Path, anchor_id: &str, item: &str) -> Result<String> {
    add_at(file, item, backlog::AddPosition::After(anchor_id))
}

/// `#ah0s`: `--pending-add-before <id> "<text>"`.
pub fn add_before(file: &Path, anchor_id: &str, item: &str) -> Result<String> {
    add_at(file, item, backlog::AddPosition::Before(anchor_id))
}

/// `#ah0s`: `--pending-add-back "<text>"` (alias `--pending-append`) — tail insert.
pub fn add_back(file: &Path, item: &str) -> Result<String> {
    add_at(file, item, backlog::AddPosition::Last)
}

pub fn icebox_add_after(file: &Path, anchor_id: &str, item: &str) -> Result<String> {
    add_at_to_list(
        file,
        item,
        backlog::AddPosition::After(anchor_id),
        backlog::TrackedWorkList::Icebox,
    )
}

pub fn icebox_add_before(file: &Path, anchor_id: &str, item: &str) -> Result<String> {
    add_at_to_list(
        file,
        item,
        backlog::AddPosition::Before(anchor_id),
        backlog::TrackedWorkList::Icebox,
    )
}

pub fn icebox_add_back(file: &Path, item: &str) -> Result<String> {
    add_at_to_list(
        file,
        item,
        backlog::AddPosition::Last,
        backlog::TrackedWorkList::Icebox,
    )
}

/// Token-efficient query of gated `agent:review` items (`#review-list-query`).
///
/// Returns one [`ReviewItemView`] per gated item, with extracted hashtags and the
/// `NEXT:` annotation tail surfaced so a quick pass can triage a long review list
/// without reading the whole component. Read-only.
pub fn list_review_items(file: &Path, filter: &ReviewListFilter) -> Result<Vec<ReviewItemView>> {
    let content = read_command_document(file, "review_list_items")?;
    agent_doc_element_review::review_item_views_from_content(&content, filter)
}

/// gated item in `agent:review`, ensure a backlog follow-up task exists to drive
/// it back out of review (ungate → done), so gated items are not stranded.
/// On-demand and idempotent: a review id whose ungate task already exists in the
/// backlog is skipped.
pub fn add_ungate_tasks_for_review(file: &Path) -> Result<UngateTasksReport> {
    rederive_on_lost_write(file, "review_ungate_tasks", || {
        let content = read_command_document(file, "review_ungate_tasks")?;
        let plan = agent_doc_element_review::plan_ungate_tasks_for_review(&content)?;
        if !plan.task_texts.is_empty() {
            add_many(file, &plan.task_texts, false)?;
        }
        Ok(plan.report)
    })
}

/// Run lazy backfill over the pending component and write if changed.
fn backfill_list(file: &Path, list: backlog::TrackedWorkList) -> Result<()> {
    let (full_content, comp) = find_tracked_list_component(file, list)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let doc_id = agent_doc_hash::document_id_for_path(file);
    let (new_content, changed, dropped_text) =
        backlog::backfill_reporting_dropped_text(existing, &doc_id, &HashSet::new());
    // `#adbacklogorphanseg`: never delete operator-visible text silently. Each
    // removed segment is logged verbatim (newlines escaped so one drop stays one
    // log line) so the deletion is auditable and recoverable from git, rather
    // than something an operator discovers later with no record of what went.
    for segment in &dropped_text {
        pending_ops_log(
            file,
            format!(
                "backlog_non_item_text_dropped component={} bytes={} text={}",
                list.label(),
                segment.len(),
                segment.trim().replace('\n', "\\n"),
            ),
        );
        pending_receipt!(
            "[{}] removed non-item text ({} bytes) — see ops.log `backlog_non_item_text_dropped`",
            list.label(),
            segment.len(),
        );
    }
    if !changed {
        eprintln!("[{}] already canonical — no changes", list.label());
        return Ok(());
    }
    let new_doc = comp.replace_content(&full_content, &new_content);
    persist_pending_write(file, &full_content, &new_doc)?;
    Ok(())
}

/// Run lazy backfill over the backlog component and write if changed.
pub fn backfill(file: &Path) -> Result<()> {
    backfill_list(file, backlog::TrackedWorkList::Backlog)
}

pub fn icebox_backfill(file: &Path) -> Result<()> {
    backfill_list(file, backlog::TrackedWorkList::Icebox)
}

/// `#sdktododone`: when `id` names no tracked work but is the OWN id of an
/// `agent:todo` item, check that item off in place and return the updated
/// document (unchanged when it was already checked). `None` when no todo owns
/// `id`, so the caller keeps its "id not found" error.
///
/// A todo's own id is resolved by the closeout that names it with `--done`,
/// the same "own id resolved" rule that auto-completes a todo reusing a
/// backlog/review id. A todo that only CITES `id` is never touched.
fn complete_todo_owning_done_id(content: &str, id: &str) -> Result<Option<String>> {
    if !agent_doc_element::todo::todo_owns_id(content, id) {
        return Ok(None);
    }
    let id = backlog::normalize_pending_id(id);
    let outcome = agent_doc_element::todo::set_todo_item_state_in_document(
        content,
        &id,
        agent_doc_element::todo::TodoTransition::Done,
    )?;
    if outcome.changed {
        pending_receipt!(
            "[todo] done: {} checked off in agent:todo (--done named its own id)",
            outcome.label
        );
    } else {
        pending_receipt!("[todo] done: {} already checked off", outcome.label);
    }
    Ok(Some(outcome.content))
}

/// Mark an item `[x]` by id and compose every caller-owned lifecycle projection
/// into the same editor-authoritative target.
///
/// `#realtimetrackedcompletion`: a standalone completion is a live lifecycle
/// checkpoint, not a response closeout. It deliberately leaves the completed
/// row available for the ordinary reap/archive boundary, while making the
/// linked todo and generated top-backlog status current immediately. The
/// caller projection lets the binary also strike the matching queue row without
/// publishing an observably inconsistent intermediate document.
///
/// This derives and writes once. Run it under [`rederive_on_lost_write`] so a
/// concurrent write makes it derive again instead of failing.
pub fn done_with_target_projection<F>(file: &Path, id: &str, project_target: F) -> Result<()>
where
    F: FnOnce(&str) -> Result<String>,
{
    let full_content = read_command_document(file, "backlog_done")?;
    let mut target = full_content.clone();
    let mut backlog_changed = false;

    match backlog::find_open_tracked_work_component_in_content(&target, id) {
        Ok(comp) => {
            let existing = &target[comp.open_end..comp.close_start];
            let new_content = backlog::op_done(existing, id)?;
            let canonical = backlog::canonicalize_tracked_work_body(
                &new_content,
                &agent_doc_hash::document_id_for_path(file),
            );
            backlog_changed = is_backlog_component(&comp.name);
            target = comp.replace_content(&target, &canonical);
            if let Some(updated) = complete_todo_owning_done_id(&target, id)? {
                target = updated;
            }
        }
        Err(_) if tracked_work_id_already_resolved_in_content(file, &target, id)? => {
            eprintln!(
                "[pending] done: id [#{}] is already resolved; reconciling lifecycle projections",
                backlog::normalize_pending_id(id)
            );
            if let Some(updated) = complete_todo_owning_done_id(&target, id)? {
                target = updated;
            }
        }
        Err(err) => {
            // `#sdktododone`: an id that names no tracked work but is an
            // `agent:todo` item's own id completes that todo.
            if let Some(updated) = complete_todo_owning_done_id(&target, id)? {
                target = updated;
            } else {
                return Err(err);
            }
        }
    }

    if backlog_changed
        && let Some(reconciled) =
            agent_doc_document::status_projection::reconcile_top_backlog_status_content(&target)?
    {
        target = reconciled;
    }
    target = project_target(&target).context("failed to compose completed tracked-work target")?;
    if target != full_content {
        persist_pending_write(file, &full_content, &target)?;
    }
    Ok(())
}

/// Mark an item `[x]` by id.
pub fn done(file: &Path, id: &str) -> Result<()> {
    rederive_on_lost_write(file, "backlog_done", || {
        done_with_target_projection(file, id, |content| Ok(content.to_string()))
    })
}

fn reopen_in_list(
    file: &Path,
    id: &str,
    list: backlog::TrackedWorkList,
    enqueue: bool,
) -> Result<()> {
    let full_content = read_command_document(file, "backlog_reopen")?;
    let id = backlog::normalize_pending_id(id);
    anyhow::ensure!(!id.is_empty(), "reopened backlog id must not be empty");
    anyhow::ensure!(
        backlog::find_open_tracked_work_component_in_content(&full_content, &id).is_err(),
        "cannot reopen #{}: an open tracked-work item already uses that id",
        id
    );

    let archive = backlog::find_done_archive_component_in_content(&full_content)?;
    let mut target = full_content.clone();

    let item = if let Some(archive_path) = archive.attrs.get("archive") {
        let archive_file = crate::done_archive::resolve_done_archive_target(file, archive_path)?;
        let archive_content = match deferred_raw_content(&archive_file) {
            Some(content) => content,
            None => std::fs::read_to_string(&archive_file).with_context(|| {
                format!("failed to read done archive {}", archive_file.display())
            })?,
        };
        let (rewritten, item) = crate::done_archive::take_done_archive_item(&archive_content, &id)?;
        anyhow::ensure!(
            stage_raw_write(&archive_file, rewritten),
            "backlog reopen lost its external archive transaction"
        );
        item
    } else {
        let (rewritten, item) =
            crate::done_archive::take_done_archive_item(archive.content(&full_content), &id)?;
        target = archive.replace_content(&full_content, &rewritten);
        item
    };

    let target_component = backlog::find_tracked_work_component_in_content(&target, list)?;
    let target_body = target_component.content(&target);
    let inserted = backlog::op_insert_item_first(target_body, item);
    let canonical = backlog::canonicalize_tracked_work_body(
        &inserted,
        &agent_doc_hash::document_id_for_path(file),
    );
    target = target_component.replace_content(&target, &canonical);

    let mut requeued = false;
    if enqueue
        && let Some(projected) =
            agent_doc_queue::backlog_sync::reopen_actionable_id_in_content(&target, &id)?
    {
        target = projected;
        requeued = true;
    }

    persist_pending_write(file, &full_content, &target)?;
    if requeued {
        // `#mirrorbinaryownedids`: the reactivated `do [#id]` row is this
        // command's projection, not an operator queue addition.
        agent_doc_cycle_state_io::record_queue_mirrored_ids_or_warn(
            file,
            std::slice::from_ref(&id),
            "backlog_reopen_queue",
        );
    }
    pending_receipt!(
        "[pending] reopened #{} into {}{}",
        id,
        list.label(),
        if enqueue {
            " and reactivated its queue directive"
        } else {
            ""
        }
    );
    Ok(())
}

/// Move a completed/archive item back to the open backlog.
pub fn reopen(file: &Path, id: &str, enqueue: bool) -> Result<()> {
    rederive_on_lost_write(file, "backlog_reopen", || {
        reopen_in_list(file, id, backlog::TrackedWorkList::Backlog, enqueue)
    })
}

/// Move a completed/archive item back to the open icebox.
pub fn icebox_reopen(file: &Path, id: &str, enqueue: bool) -> Result<()> {
    anyhow::ensure!(
        !enqueue,
        "icebox reopen cannot enqueue parked work; reopen it into backlog instead"
    );
    rederive_on_lost_write(file, "icebox_reopen", || {
        reopen_in_list(file, id, backlog::TrackedWorkList::Icebox, false)
    })
}

/// `GH #129`: restore a live `do [#id]` queue directive for each open backlog id
/// whose queue head was dropped (`agent-doc backlog <FILE> requeue <id>...`).
///
/// This is the binary-owned repair the `#queue-clear-unrun-items` session-check
/// finding names. It is a tracked-work projection like `done`/`reopen`, so it
/// needs no admitted cycle and stays legal after a preflight admission-deadline
/// refusal, which forbids a response write but not a binary repair. Once the
/// head is back in the queue the guard sees it as still queued; no
/// `write --commit` follows.
pub fn requeue(file: &Path, ids: &[String]) -> Result<()> {
    anyhow::ensure!(!ids.is_empty(), "requeue needs at least one id");
    rederive_on_lost_write(file, "backlog_requeue", || {
        let full_content = read_command_document(file, "backlog_requeue")?;
        let plan = agent_doc_queue::backlog_sync::requeue_open_ids_in_content(&full_content, ids)?;
        if let Some(target) = plan.content.as_deref() {
            persist_pending_write(file, &full_content, target)?;
            // `#mirrorbinaryownedids`: restored heads are binary repair.
            agent_doc_cycle_state_io::record_queue_mirrored_ids_or_warn(
                file,
                &plan.restored,
                "backlog_requeue",
            );
        }
        pending_ops_log(
            file,
            format!(
                "backlog_requeue file={} restored={} already_live={} (GH #129)",
                file.display(),
                if plan.restored.is_empty() {
                    "-".to_string()
                } else {
                    plan.restored.join(",")
                },
                if plan.already_live.is_empty() {
                    "-".to_string()
                } else {
                    plan.already_live.join(",")
                },
            ),
        );
        for id in &plan.restored {
            pending_receipt!("[pending] requeued #{} as a live `do [#{}]` head", id, id);
        }
        for id in &plan.already_live {
            pending_receipt!("[pending] #{} already has a live queue head; unchanged", id);
        }
        Ok(())
    })
}

/// `GH #129`: accept that the operator removed the queue head of each open
/// backlog id on purpose (`agent-doc backlog <FILE> keep-unqueued <id>...`).
///
/// Records the ids as kept open on the last cycle's state — the same lifecycle
/// proof a closeout's explicit keep-open edit leaves — so the
/// `#queue-clear-unrun-items` guard stops reporting them. The document is not
/// written, so this is legal without an admitted cycle. Refuses an id that is
/// not open backlog or that still has a live queue head (nothing to accept).
pub fn keep_unqueued(file: &Path, ids: &[String]) -> Result<()> {
    anyhow::ensure!(!ids.is_empty(), "keep-unqueued needs at least one id");
    let content = read_command_document(file, "backlog_keep_unqueued")?;
    let open: std::collections::HashSet<String> = backlog::open_backlog_ids_in_content(&content)
        .into_iter()
        .map(|id| backlog::normalize_pending_id(&id))
        .collect();
    let live: std::collections::HashSet<String> =
        agent_doc_queue::queue_closeout_guard::committed_queue_head_ids(&content)
            .into_iter()
            .map(|id| backlog::normalize_pending_id(&id))
            .collect();
    let mut normalized = Vec::new();
    for raw in ids {
        let id = backlog::normalize_pending_id(raw);
        anyhow::ensure!(!id.is_empty(), "keep-unqueued id must not be empty");
        anyhow::ensure!(
            open.contains(&id),
            "cannot keep #{id} unqueued: it does not name an open agent:backlog item"
        );
        anyhow::ensure!(
            !live.contains(&id),
            "cannot keep #{id} unqueued: it still has a live agent:queue head"
        );
        if !normalized.contains(&id) {
            normalized.push(id);
        }
    }
    let Some(_) = agent_doc_cycle_state_io::record_pending_kept_open_ids(file, &normalized)? else {
        anyhow::bail!(
            "cannot keep {} unqueued: {} has no cycle state, so there is no queue-head removal to accept",
            normalized
                .iter()
                .map(|id| format!("#{id}"))
                .collect::<Vec<_>>()
                .join(", "),
            file.display()
        );
    };
    agent_doc_ops_log_io::log_op(
        file,
        &format!(
            "backlog_keep_unqueued file={} ids={} (GH #129)",
            file.display(),
            normalized.join(",")
        ),
    );
    for id in &normalized {
        pending_receipt!("[pending] kept #{} open without a queue head", id);
    }
    Ok(())
}

/// Complete and reap tracked-work ids through one authoritative document target.
///
/// Committing closeouts use this operation so `--done` never exposes an
/// intermediate `[x]` row that a later maintenance write must rediscover. The
/// removed items are archived and top-backlog status is reconciled before the
/// single editor/disk projection. Non-committing `write --done` continues to use
/// [`done`] so its intentionally visible `[x]` state remains available.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoneAndReapOutcome {
    pub removed_ids: Vec<String>,
    pub target_content: Option<String>,
}

pub fn done_and_reap_many(file: &Path, ids: &[String]) -> Result<DoneAndReapOutcome> {
    done_and_reap_many_with_target_projection(file, ids, |content| Ok(content.to_string()))
}

/// Apply a pure document projection inside the current pending-write
/// transaction, publishing it through the same staged target as every other
/// tracked-work mutation.
///
/// `#donequeuestrike`: closeout composes the `agent:queue` strike into
/// `done_and_reap_many_with_target_projection` only when the reap runs in the
/// same write. When the reap is deferred — a retained response write, or
/// `--pending-only` without `--commit` — the backlog item is still transitioned
/// to `[x]`, so the strike has to reach the document through this path or the
/// completed item stays a live queue prompt for the next drain.
///
/// Returns the published target when the projection changed anything.
pub fn project_tracked_work_document<F>(
    file: &Path,
    source: &str,
    project: F,
) -> Result<Option<String>>
where
    F: FnOnce(&str) -> Result<String>,
{
    let full_content = read_command_document(file, source)?;
    let target =
        project(&full_content).context("failed to compose tracked-work document projection")?;
    if target == full_content {
        return Ok(None);
    }
    persist_pending_write(file, &full_content, &target)?;
    Ok(Some(target))
}

/// Compose an additional pure document projection into the same write that
/// archives and reaps completed tracked work.
///
/// This lets closeout include the matching queue strike in the exact target,
/// so editor delivery can never expose or retain a backlog-only deletion.
pub fn done_and_reap_many_with_target_projection<F>(
    file: &Path,
    ids: &[String],
    project_target: F,
) -> Result<DoneAndReapOutcome>
where
    F: FnOnce(&str) -> Result<String>,
{
    if ids.is_empty() {
        return Ok(DoneAndReapOutcome {
            removed_ids: Vec::new(),
            target_content: None,
        });
    }
    done_and_reap_inner(file, ids, "backlog_done_and_reap", project_target)
}

/// Reap every checked `[x]` row still listed in tracked work, with no `--done`
/// id named (`#reportcompletereap`).
///
/// A committing closeout is the reap boundary. An item a standalone
/// `agent-doc backlog <FILE> done <id>` checked (`#realtimetrackedcompletion`)
/// or a deferred closeout left `[x]` is archived by the next committing
/// closeout through the same one-target write as `--done`, instead of
/// surviving as completed residue that session-check reports until a later
/// preflight. No completed row means no write.
pub fn reap_completed_residue_with_target_projection<F>(
    file: &Path,
    project_target: F,
) -> Result<DoneAndReapOutcome>
where
    F: FnOnce(&str) -> Result<String>,
{
    done_and_reap_inner(file, &[], "backlog_reap_completed_residue", project_target)
}

fn done_and_reap_inner<F>(
    file: &Path,
    ids: &[String],
    source: &str,
    project_target: F,
) -> Result<DoneAndReapOutcome>
where
    F: FnOnce(&str) -> Result<String>,
{
    let full_content = read_command_document(file, source)?;
    let mut target = full_content.clone();
    let mut removed_items = Vec::new();
    let mut removed_ids = Vec::new();
    let mut seen = HashSet::new();
    let mut backlog_changed = false;
    let doc_id = agent_doc_hash::document_id_for_path(file);

    // `#reportcompletereap`: this is the committing reap boundary, so every
    // checked `[x]` row still listed in tracked work leaves with it — an id a
    // standalone `backlog done` (`#realtimetrackedcompletion`) or a deferred
    // closeout checked earlier is reaped by the next committing `--done`
    // instead of surviving as completed residue that session-check reports.
    let residue_ids: Vec<String> = backlog::completed_tracked_items_in_content(&full_content)
        .unwrap_or_default()
        .into_iter()
        .map(|item| item.id)
        .filter(|id| !id.is_empty())
        .collect();

    for raw_id in ids.iter().chain(residue_ids.iter()) {
        let id = backlog::normalize_pending_id(raw_id);
        if id.is_empty() || !seen.insert(id.clone()) {
            continue;
        }

        // Checked but never reaped: `--done` on it reaps it now rather than
        // calling it resolved and leaving the `[x]` row behind.
        let open_or_checked = backlog::find_open_tracked_work_component_in_content(&target, &id)
            .or_else(|err| {
                backlog::find_completed_tracked_work_component_in_content(&target, &id).ok_or(err)
            });
        let comp = match open_or_checked {
            Ok(comp) => comp,
            Err(_) if tracked_work_id_already_resolved_in_content(file, &target, &id)? => {
                eprintln!(
                    "[pending] done: id [#{id}] is already resolved; leaving backlog unchanged"
                );
                continue;
            }
            Err(err) => {
                // `#sdktododone`: `--done <todo own id>` completes the todo in
                // this same transaction; its `[#id]: ...` queue head is struck
                // by the queue projection below like any other done id.
                if let Some(updated) = complete_todo_owning_done_id(&target, &id)? {
                    target = updated;
                    continue;
                }
                return Err(err);
            }
        };
        let existing = &target[comp.open_end..comp.close_start];
        let (new_content, item) = backlog::op_take_item(existing, &id)?;
        let canonical = backlog::canonicalize_tracked_work_body(&new_content, &doc_id);
        backlog_changed |= is_backlog_component(&comp.name);
        target = comp.replace_content(&target, &canonical);
        removed_ids.push(item.id.clone());
        removed_items.push(item);
    }

    if !removed_items.is_empty() {
        target = archive_pending_done(file, &target, &removed_items)
            .context("failed to archive completed item(s) to agent:done")?
            .context("failed to archive completed item(s) to agent:done")?;
        if backlog_changed
            && let Some(reconciled) =
                agent_doc_document::status_projection::reconcile_top_backlog_status_content(
                    &target,
                )?
        {
            target = reconciled;
        }
    }
    target = project_target(&target).context("failed to compose completed tracked-work target")?;
    if target == full_content {
        return Ok(DoneAndReapOutcome {
            removed_ids: Vec::new(),
            target_content: None,
        });
    }

    persist_pending_write(file, &full_content, &target)?;
    pending_receipt!(
        "[pending] completed and reaped {} item(s) atomically: {}",
        removed_ids.len(),
        removed_ids.join(", ")
    );
    Ok(DoneAndReapOutcome {
        removed_ids,
        target_content: Some(target),
    })
}

/// Transition an item to `Gated` (`[/]`) by id.
/// Idempotent on already-gated items; errors on `Done` items.
pub fn gate(file: &Path, id: &str) -> Result<()> {
    let (full_content, comp) = find_pending_component(file)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let (new_backlog, mut item) = match backlog::op_take_item(existing, id) {
        Ok(found) => found,
        Err(_) => {
            if let Some(review_comp) = find_review_component_in_content(&full_content)? {
                let (_, review_items, _) = backlog::parse_items(review_comp.content(&full_content));
                let normalized = backlog::normalize_pending_id(id);
                if review_items
                    .into_iter()
                    .any(|item| item.id == normalized && !item.is_done())
                {
                    return Ok(());
                }
            }
            return gate_in_place(file, id);
        }
    };

    match backlog::validate_transition(item.state, backlog::PendingOp::Gate)? {
        backlog::TransitionResult::Transition(state) => item.state = state,
        backlog::TransitionResult::NoOp => {}
    }
    item.gate_type = None;

    let mut new_doc = comp.replace_content(
        &full_content,
        &backlog::canonicalize_tracked_work_body(
            &new_backlog,
            &agent_doc_hash::document_id_for_path(file),
        ),
    );
    let (content_with_review, review_comp) = ensure_review_component_in_document(&new_doc)?;
    new_doc = content_with_review;
    let review_body = review_comp.content(&new_doc);
    // `#gatecollapse` (GH #68 §2): the id is ALREADY live in `agent:review`, so
    // the backlog copy is the stale half of a split gate (the
    // `preset_item_id_collision` "agent:backlog + agent:review" shape). Gating
    // collapses the split onto the existing review entry instead of inserting a
    // second one, which makes `--backlog-gate <id>` the one-flag repair.
    let (_, review_items, _) = backlog::parse_items(review_body);
    if review_items
        .iter()
        .any(|existing| existing.id == item.id && !existing.is_done())
    {
        persist_pending_write(file, &full_content, &new_doc)?;
        pending_receipt!(
            "[pending] backlog-gate: #{} was already live in agent:review; removed the stale agent:backlog copy",
            item.id
        );
        return Ok(());
    }
    let new_review = backlog::op_insert_item_first(review_body, item);
    let review_comp = find_review_component_in_content(&new_doc)?
        .context("document has no review component after insertion")?;
    let new_doc = review_comp.replace_content(
        &new_doc,
        &backlog::canonicalize_tracked_work_body(
            &new_review,
            &agent_doc_hash::document_id_for_path(file),
        ),
    );
    persist_pending_write(file, &full_content, &new_doc)?;
    Ok(())
}

/// Add a new review item directly to `agent:review`. Returns the assigned id
/// only when a new item was inserted so the caller can record actual same-cycle
/// adds (`#opsproof-samecycle-add`).
pub fn review_add(file: &Path, item: &str) -> Result<Option<String>> {
    let read_content = read_command_document(file, "review_add")?;
    let (full_content, comp) = ensure_review_component_in_document(&read_content)?;
    // GH #40: the write below starts from the scaffolded cut, so check the
    // scaffold itself against the recipient's `[receive]` policy here.
    agent_doc_project_config_io::workspace_access::enforce_sender_created_components(
        file,
        &read_content,
        &full_content,
    )?;
    // `#todoaddidhijack`: like `--backlog-add` / `--icebox-add`, an explicit
    // review id must not take an id another active source already owns. A
    // replay of this very add (same id, same text, already in agent:review)
    // keeps its existing no-op handling below.
    let replay = backlog::add_already_satisfied(&full_content, item)
        .is_some_and(|satisfied| element::is_review_component(&satisfied.component));
    if !replay {
        backlog::ensure_new_item_explicit_id_available(&full_content, item)?;
    }
    let existing = &full_content[comp.open_end..comp.close_start];
    let doc_id = agent_doc_hash::document_id_for_path(file);
    let reserved = reserved_identity_ids(file, &full_content)?;
    let outcome = backlog::op_add_with_outcome_reserved(existing, item, &doc_id, true, &reserved)?;
    let canonical = backlog::canonicalize_tracked_work_body(&outcome.body, &doc_id);
    let new_doc = comp.replace_content(&full_content, &canonical);
    persist_pending_write(file, &full_content, &new_doc)?;
    if let Some(key) = outcome.deduped_key.as_ref() {
        log_symptom_dedupe(file, "review", &outcome.id, key);
    }
    Ok(outcome.inserted.then_some(outcome.id))
}

/// `#todoids`: the tracked-work evidence todo ids are evaluated against.
///
/// File-IO adapter over [`agent_doc_element_done::todo_link_index_in_content`]
/// (which owns the component policy): with `include_archive`, each
/// `agent:done archive=` file is read (its staged content inside a
/// tracked-work transaction); a missing archive contributes nothing.
/// `extra_resolved` adds this closeout's `--done` / `--review-resolve` ids.
///
/// Fail closed: a document that does not parse, or an archive that exists but
/// cannot be read, is an error, never an empty index.
pub fn todo_link_index_in_content(
    file: &Path,
    content: &str,
    include_archive: bool,
    extra_resolved: &[String],
) -> Result<agent_doc_element::todo::TodoLinkIndex> {
    let mut read_archive = |archive_path: &str| -> Result<Option<String>> {
        if !include_archive {
            return Ok(None);
        }
        let target = crate::done_archive::resolve_done_archive_target(file, archive_path)?;
        if let Some(staged) = deferred_raw_content(&target) {
            return Ok(Some(staged));
        }
        match std::fs::read_to_string(&target) {
            Ok(text) => Ok(Some(text)),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(err) => Err(err)
                .with_context(|| format!("failed to read done archive {}", target.display())),
        }
    };
    agent_doc_element_done::todo_link_index_in_content(content, &mut read_archive, extra_resolved)
}

/// `#operatortodo` / `#todoids`: append one operator action to `agent:todo`
/// as `- [ ] [#<id>] <action>`, creating the component when the document has
/// none.
///
/// Every existing todo line is preserved byte-for-byte, and an action already
/// present (in any checkbox state) is a no-op, so a replayed closeout never
/// duplicates or resurrects a todo. `#todoaddidhijack`: the own id is the
/// caller's explicit `id=`, which always wins, else is MINTED like a backlog
/// id, collision-free against the document's ids and every tracked id the done
/// archive holds; it is never the id of open tracked work (an explicit id that
/// an open review/backlog/icebox item owns, or that names resolved work, is
/// rejected). An action citing exactly one open tracked item links to it with
/// `(source: agent:<component> [#<id>])`. Returns whether a line was appended.
pub fn todo_add(file: &Path, text: &str) -> Result<bool> {
    Ok(todo_add_in_closeout(file, text, &[])?.inserted)
}

/// What one closeout `--todo-add` did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoAddReceipt {
    /// Whether the document changed (a new row, or a locator added in place).
    pub inserted: bool,
    /// The own id of a NEW row this add appended; `None` when the add folded
    /// into, or qualified, an existing row.
    pub new_todo_id: Option<String>,
}

/// [`todo_add`] inside a closeout that also resolves `resolving_this_closeout`
/// (its `--done` / `--review-resolve` ids).
///
/// `#todoaddonsamecycledone`: the add is evaluated against the tracked state
/// from BEFORE this closeout's `--done` (the todo ops run first, so those items
/// are still open), but it never layers on an item the same closeout resolves:
/// such an action is a follow-up raised by finishing that item, so it gets a
/// standalone minted id and no `(source: ...)` locator. Layering would make the
/// row the operator prompt for finished work, which this closeout's
/// auto-completion checks off at once, and a later replay (evaluated after the
/// item is resolved) would then mint a second, surrogate copy.
pub fn todo_add_in_closeout(
    file: &Path,
    text: &str,
    resolving_this_closeout: &[String],
) -> Result<TodoAddReceipt> {
    let full_content = read_command_document(file, "todo_add")?;
    let doc_id = agent_doc_hash::document_id_for_path(file);
    let reserved = backlog::document_reserved_identity_ids(&full_content);
    // An unreadable archive only weakens minted-id reservation and the
    // resolved-id rejection; it never links anything, so it is not fatal.
    let mut links = match todo_link_index_in_content(file, &full_content, true, &[]) {
        Ok(links) => links,
        Err(err) => {
            eprintln!(
                "[todo] todo-add: done archive unreadable ({err:#}); linking against the document only"
            );
            todo_link_index_in_content(file, &full_content, false, &[])?
        }
    };
    for id in resolving_this_closeout {
        links.mark_resolving_this_closeout(id);
    }
    let id_for = |action: &str, counter: u64| backlog::generate_hash_n(action, &doc_id, counter, 4);
    let outcome = agent_doc_element::todo::add_todo_item_to_document(
        &full_content,
        text,
        &id_for,
        &reserved,
        &links,
    )?;
    let id_label = match (outcome.id.as_deref(), outcome.source.as_ref()) {
        (Some(id), Some((source, component))) => {
            format!(" [#{id}] (source: agent:{component} #{source})")
        }
        (Some(id), None) => format!(" [#{id}]"),
        (None, _) => String::new(),
    };
    if outcome.inserted {
        persist_pending_write(file, &full_content, &outcome.content)?;
        if outcome.source_reference_added {
            pending_receipt!(
                "[todo] todo-add: added visible source reference{} to existing operator action",
                id_label
            );
        } else {
            pending_receipt!(
                "[todo] todo-add: {}appended operator action{} to agent:todo",
                if outcome.created_component {
                    "created agent:todo and "
                } else {
                    ""
                },
                id_label
            );
        }
    } else {
        pending_receipt!(
            "[todo] todo-add: operator action{} already present in agent:todo{}",
            id_label,
            if outcome.sub_items_kept {
                "; its nested lines differ from this add's sub-items and were kept (use --todo-edit with multi-line text to replace them)"
            } else {
                ""
            }
        );
    }
    Ok(TodoAddReceipt {
        inserted: outcome.inserted,
        new_todo_id: (outcome.inserted && !outcome.source_reference_added)
            .then(|| outcome.id.clone())
            .flatten(),
    })
}

/// `#todoids`: check off every OPEN `agent:todo` item whose OWN id is resolved
/// tracked work — the operator prompt for a gate or backlog item that is now
/// finished. `resolved_this_cycle` carries this closeout's `--done` /
/// `--review-resolve` ids. Each completion prints a held receipt; the caller
/// logs `todo_auto_done` to `ops.log` once the envelope publishes (a
/// validation pass must leave no trace).
///
/// Fail closed: when the link evidence cannot be read, nothing is completed
/// and `None` is returned so the caller can log
/// `todo_auto_done_skipped reason=link_evidence_unreadable`; the closeout
/// continues. Items that only cite resolved work are left to the `#tododone`
/// advisory. Returns the completed ids.
pub fn todo_auto_complete_linked(
    file: &Path,
    resolved_this_cycle: &[String],
) -> Result<Option<Vec<String>>> {
    todo_auto_complete_linked_except(file, resolved_this_cycle, &[])
}

/// [`todo_auto_complete_linked`], never checking off a todo in
/// `added_this_closeout` (`#todoaddonsamecycledone`: a todo this closeout's
/// `--todo-add` created is outstanding operator work by definition, so the
/// same closeout's `--done` never reaps it).
pub fn todo_auto_complete_linked_except(
    file: &Path,
    resolved_this_cycle: &[String],
    added_this_closeout: &[String],
) -> Result<Option<Vec<String>>> {
    let full_content = read_command_document(file, "todo_auto_complete")?;
    if agent_doc_element::todo::find_todo_component(&full_content)
        .ok()
        .flatten()
        .is_none()
    {
        return Ok(Some(Vec::new()));
    }
    let links = match todo_link_index_in_content(file, &full_content, true, resolved_this_cycle) {
        Ok(links) => links,
        Err(err) => {
            eprintln!(
                "[todo] auto-done skipped: tracked-work evidence unreadable ({err:#}); no todo was completed"
            );
            return Ok(None);
        }
    };
    let outcome = agent_doc_element::todo::auto_complete_linked_todos_except(
        &full_content,
        &links,
        added_this_closeout,
    )?;
    if outcome.completed.is_empty() {
        return Ok(Some(Vec::new()));
    }
    persist_pending_write(file, &full_content, &outcome.content)?;
    for id in &outcome.completed {
        pending_receipt!(
            "[todo] auto-done: #{id} in agent:todo (its linked tracked work #{id} is resolved)"
        );
    }
    Ok(Some(outcome.completed))
}

/// `#todoids`: record a closeout's automatic todo completions in `ops.log`
/// after its tracked-work envelope published (a validation pass must leave no
/// trace). `None` means the link evidence was unreadable and nothing was
/// completed (fail closed).
pub fn log_todo_auto_done(file: &Path, completed: Option<&[String]>) {
    match completed {
        None => agent_doc_ops_log_io::log_op(
            file,
            &format!(
                "todo_auto_done_skipped file={} reason=link_evidence_unreadable",
                file.display()
            ),
        ),
        Some(ids) => {
            for id in ids {
                agent_doc_ops_log_io::log_op(
                    file,
                    &format!(
                        "todo_auto_done file={} id={} reason=linked_work_resolved",
                        file.display(),
                        id
                    ),
                );
            }
        }
    }
}

/// Persist one todo item mutation and print its receipt.
fn persist_todo_mutation(
    file: &Path,
    full_content: &str,
    outcome: agent_doc_element::todo::TodoMutationOutcome,
    verb: &str,
) -> Result<bool> {
    if outcome.changed {
        persist_pending_write(file, full_content, &outcome.content)?;
        pending_receipt!(
            "[todo] {verb}: {} in agent:todo{}",
            outcome.label,
            if outcome.reconciled > 0 {
                format!(
                    " (folded {} duplicate cop{})",
                    outcome.reconciled,
                    if outcome.reconciled == 1 { "y" } else { "ies" }
                )
            } else {
                String::new()
            }
        );
    } else {
        pending_receipt!("[todo] {verb}: {} already up to date", outcome.label);
    }
    Ok(outcome.changed)
}

/// `#tododone`: check one `agent:todo` item off (`[x]`) in place by its own id,
/// a cited `#id`, or its exact text. Idempotent; folds any duplicate copy of
/// the item (`#tododupdone`). `#todolink`: the same write strikes the queue row
/// whose work identity is that todo's own id, and checks a todo whose linked
/// row is already a completion strike. Returns whether the document changed.
pub fn todo_done(file: &Path, selector: &str) -> Result<bool> {
    let full_content = read_command_document(file, "todo_done")?;
    let outcome = agent_doc_element::todo::set_todo_item_state_in_document(
        &full_content,
        selector,
        agent_doc_element::todo::TodoTransition::Done,
    )?;
    let linked = agent_doc_queue::linked_todo_queue::sync_linked_todo_queue(&outcome.content)?
        .unwrap_or_else(|| outcome.content.clone());
    persist_todo_queue_link(file, &full_content, outcome, linked, "todo-done")
}

/// `#tododone`: uncheck one `agent:todo` item (`[ ]`) in place. Idempotent.
/// `#todolink`: also restores the linked completion strike.
pub fn todo_reopen(file: &Path, selector: &str) -> Result<bool> {
    let full_content = read_command_document(file, "todo_reopen")?;
    let outcome = agent_doc_element::todo::set_todo_item_state_in_document(
        &full_content,
        selector,
        agent_doc_element::todo::TodoTransition::Reopen,
    )?;
    let linked = agent_doc_queue::linked_todo_queue::restore_linked_queue_after_todo_reopen(
        &full_content,
        &outcome.content,
    )?
    .unwrap_or_else(|| outcome.content.clone());
    persist_todo_queue_link(file, &full_content, outcome, linked, "todo-reopen")
}

fn persist_todo_queue_link(
    file: &Path,
    full_content: &str,
    outcome: agent_doc_element::todo::TodoMutationOutcome,
    linked: String,
    verb: &str,
) -> Result<bool> {
    let queue_linked = linked != outcome.content;
    if linked == full_content {
        pending_receipt!("[todo] {verb}: {} already up to date", outcome.label);
        return Ok(false);
    }
    persist_pending_write(file, full_content, &linked)?;
    if outcome.changed {
        pending_receipt!(
            "[todo] {verb}: {} in agent:todo{}",
            outcome.label,
            if outcome.reconciled > 0 {
                format!(
                    " (folded {} duplicate cop{})",
                    outcome.reconciled,
                    if outcome.reconciled == 1 { "y" } else { "ies" }
                )
            } else {
                String::new()
            }
        );
    }
    if queue_linked {
        pending_receipt!("[todo] {verb}: {} linked queue row updated", outcome.label);
    }
    Ok(true)
}

/// `#tododone`: replace one `agent:todo` item's text, keeping its id, state,
/// and position. Re-applying the same text is a no-op.
pub fn todo_edit(file: &Path, selector: &str, text: &str) -> Result<bool> {
    let full_content = read_command_document(file, "todo_edit")?;
    let reserved = if text.contains('\n') {
        backlog::document_reserved_identity_ids(&full_content)
    } else {
        HashSet::new()
    };
    let outcome = agent_doc_element::todo::edit_todo_item_in_document_with_reserved_ids(
        &full_content,
        selector,
        text,
        &reserved,
    )?;
    persist_todo_mutation(file, &full_content, outcome, "todo-edit")
}

/// `#tododone`: delete one `agent:todo` item that no longer applies. Errors when
/// no item matches; a finished item is checked off with [`todo_done`] instead.
pub fn todo_remove(file: &Path, selector: &str) -> Result<bool> {
    let full_content = read_command_document(file, "todo_remove")?;
    let outcome = agent_doc_element::todo::remove_todo_item_from_document(&full_content, selector)?;
    persist_todo_mutation(file, &full_content, outcome, "todo-remove")
}

/// `#tododone`: open `agent:todo` items tied to tracked-work ids this closeout
/// resolved. Reads the same (possibly virtual) document as the surrounding
/// tracked-work transaction.
pub fn todo_open_references(
    file: &Path,
    ids: &[String],
) -> Result<Vec<agent_doc_element::todo::OpenTodoReference>> {
    todo_open_references_except(file, ids, &[])
}

/// [`todo_open_references`] without the todos this closeout's `--todo-add`
/// created (`#todoaddonsamecycledone`): a follow-up raised by finishing an
/// item is not a finished operator action, so the `#tododone` advisory must
/// not tell the agent to check off the row it just added.
pub fn todo_open_references_except(
    file: &Path,
    ids: &[String],
    added_this_closeout: &[String],
) -> Result<Vec<agent_doc_element::todo::OpenTodoReference>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let full_content = read_command_document(file, "todo_open_references")?;
    Ok(
        agent_doc_element::todo::open_todo_items_referencing(&full_content, ids)
            .into_iter()
            .filter(|reference| {
                !added_this_closeout
                    .iter()
                    .any(|added| added.eq_ignore_ascii_case(&reference.selector))
            })
            .collect(),
    )
}

/// `#operatortodo`: ids from `ids` that the current document's `agent:todo`
/// does not reference as `#id`. Reads the same (possibly virtual) document as
/// the surrounding tracked-work transaction.
pub fn todo_unreferenced_ids(file: &Path, ids: &[String]) -> Result<Vec<String>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let full_content = read_command_document(file, "todo_unreferenced_ids")?;
    Ok(agent_doc_element::todo::todo_unreferenced_ids(
        &full_content,
        ids,
    ))
}

/// Edit a review item's text, preserving its hash id.
pub fn review_edit(file: &Path, id: &str, text: &str) -> Result<()> {
    let full_content = read_command_document(file, "review_edit")?;
    let comp = find_review_component_in_content(&full_content)?
        .context("document has no review component")?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let new_content = backlog::op_edit(existing, id, text)?;
    let canonical = backlog::canonicalize_tracked_work_body(
        &new_content,
        &agent_doc_hash::document_id_for_path(file),
    );
    let new_doc = comp.replace_content(&full_content, &canonical);
    persist_pending_write(file, &full_content, &new_doc)?;
    Ok(())
}

/// Remove a review item by id, deleting every entry that shares the id.
///
/// This is the clean-removal flag the review list previously lacked: a stale or
/// duplicate `agent:review` entry (e.g. the identical `[/]` pair an interleaved
/// finalize leaves behind, which preflight flags as `preset_item_id_collision`)
/// can be deleted outright without an ambiguous edit-by-id. Errors when the
/// document has no review component or no item matches the id.
pub fn review_remove(file: &Path, id: &str) -> Result<()> {
    let full_content = read_command_document(file, "review_remove")?;
    let plan = remove_review_items_from_document(
        &full_content,
        id,
        &agent_doc_hash::document_id_for_path(file),
    )?;
    persist_pending_write(file, &full_content, &plan.content)?;
    pending_receipt!(
        "[pending] review-remove: removed {} entr{} for #{}",
        plan.removed.len(),
        if plan.removed.len() == 1 { "y" } else { "ies" },
        backlog::normalize_pending_id(id)
    );
    Ok(())
}

/// Resolve a review item by id: remove it from `agent:review` and archive it to
/// `agent:done`. Use this when a gated review item's work is actually complete
/// (the proper completion path, as opposed to [`review_remove`] which discards a
/// stale/duplicate entry). Errors when the document has no review component or
/// no item matches the id.
pub fn review_resolve(file: &Path, id: &str) -> Result<()> {
    let full_content = read_command_document(file, "review_resolve")?;
    let plan = resolve_review_items_in_document(
        &full_content,
        id,
        &agent_doc_hash::document_id_for_path(file),
    )?;
    let archived = archive_pending_done(file, &plan.content, &plan.removed)
        .context("failed to archive resolved review item(s) to agent:done")?
        .unwrap_or(plan.content);
    persist_pending_write(file, &full_content, &archived)?;
    pending_receipt!(
        "[pending] review-resolve: archived {} entr{} for #{} to agent:done",
        plan.removed.len(),
        if plan.removed.len() == 1 { "y" } else { "ies" },
        backlog::normalize_pending_id(id)
    );
    Ok(())
}

/// Transition an item back to `Open` (`[ ]`) by id.
/// Errors on `Open` or `Done` items — the source must be `[/]`.
pub fn ungate(file: &Path, id: &str) -> Result<()> {
    let full_content = read_command_document(file, "review_ungate")?;
    let Some(review_comp) = find_review_component_in_content(&full_content)? else {
        let (full_content, comp) = find_pending_component(file)?;
        let existing = &full_content[comp.open_end..comp.close_start];
        let new_content = backlog::op_ungate(existing, id)?;
        let canonical = backlog::canonicalize_tracked_work_body(
            &new_content,
            &agent_doc_hash::document_id_for_path(file),
        );
        let new_doc = comp.replace_content(&full_content, &canonical);
        persist_pending_write(file, &full_content, &new_doc)?;
        return Ok(());
    };
    let review_body = review_comp.content(&full_content);
    let (new_review, mut item) = match backlog::op_take_item(review_body, id) {
        Ok(found) => found,
        Err(_) => {
            let (full_content, comp) = find_pending_component(file)?;
            let existing = &full_content[comp.open_end..comp.close_start];
            let new_content = backlog::op_ungate(existing, id)?;
            let canonical = backlog::canonicalize_tracked_work_body(
                &new_content,
                &agent_doc_hash::document_id_for_path(file),
            );
            let new_doc = comp.replace_content(&full_content, &canonical);
            persist_pending_write(file, &full_content, &new_doc)?;
            return Ok(());
        }
    };

    match backlog::validate_transition(item.state, backlog::PendingOp::Ungate)? {
        backlog::TransitionResult::Transition(state) => item.state = state,
        backlog::TransitionResult::NoOp => {}
    }
    item.gate_type = None;

    let new_doc = review_comp.replace_content(
        &full_content,
        &backlog::canonicalize_tracked_work_body(
            &new_review,
            &agent_doc_hash::document_id_for_path(file),
        ),
    );
    let components = element::parse(&new_doc).context("failed to parse components")?;
    let backlog_comp = components
        .into_iter()
        .find(|c| is_backlog_component(&c.name))
        .context("document has no backlog/pending component")?;
    let backlog_body = backlog_comp.content(&new_doc);
    let new_backlog = backlog::op_insert_item_first(backlog_body, item);
    let new_doc = backlog_comp.replace_content(
        &new_doc,
        &backlog::canonicalize_tracked_work_body(
            &new_backlog,
            &agent_doc_hash::document_id_for_path(file),
        ),
    );
    persist_pending_write(file, &full_content, &new_doc)?;
    Ok(())
}

/// Legacy in-place gated-state transition retained for tests and old docs that
/// do not yet have a review component.
fn gate_in_place(file: &Path, id: &str) -> Result<()> {
    let (full_content, comp) = find_pending_component(file)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let new_content = backlog::op_gate(existing, id)?;
    if new_content == existing {
        return Ok(());
    }
    let canonical = backlog::canonicalize_tracked_work_body(
        &new_content,
        &agent_doc_hash::document_id_for_path(file),
    );
    let new_doc = comp.replace_content(&full_content, &canonical);
    persist_pending_write(file, &full_content, &new_doc)?;
    Ok(())
}

/// Edit an item's text, preserving its hash id.
/// Fail closed when a single-component write changed bytes outside that component.
///
/// `#backlogeditcorruptsreview`: on 2026-08-09 a `--backlog-edit` applied
/// correctly to its backlog line AND ALSO truncated an `agent:review` item
/// mid-word, splicing the replacement text on and deleting two other gated
/// items (review count 8 -> 6). Only HEAD being clean made it recoverable.
///
/// The mechanism is not yet proven, so this guard deliberately does not depend
/// on one: whatever produced the target, a write scoped to ONE component must
/// leave every other component byte-identical. Publishing a target that fails
/// this check destroys tracked work silently; refusing it costs one failed
/// command.
fn ensure_only_component_changed(before: &str, after: &str, component: &str) -> Result<()> {
    let (Ok(before_components), Ok(after_components)) =
        (element::parse(before), element::parse(after))
    else {
        // A hard parse error is its own failure; leave that to the callers and
        // guards that already own it. Note this is rarely hit: `element::parse`
        // returns ZERO components for unstructured text rather than erroring,
        // and that case is caught by the component-set comparison below.
        return Ok(());
    };
    let named = |components: &[element::Component], content: &str| {
        components
            .iter()
            .map(|c| (c.name.clone(), c.content(content).to_string()))
            .collect::<Vec<_>>()
    };
    let before_named = named(&before_components, before);
    let after_named = named(&after_components, after);

    if before_named.len() != after_named.len() {
        anyhow::bail!(
            "tracked-work write for `{component}` changed the document's component set              ({} -> {}); refusing to publish because a scoped edit must not add or remove              components (#backlogeditcorruptsreview)",
            before_named.len(),
            after_named.len()
        );
    }
    for ((before_name, before_body), (after_name, after_body)) in
        before_named.iter().zip(after_named.iter())
    {
        if before_name != after_name {
            anyhow::bail!(
                "tracked-work write for `{component}` reordered or renamed components                  (`{before_name}` -> `{after_name}`); refusing to publish                  (#backlogeditcorruptsreview)"
            );
        }
        if before_name != component && before_body != after_body {
            anyhow::bail!(
                "tracked-work write for `{component}` also modified `{before_name}`; refusing                  to publish. A scoped edit must leave every other component byte-identical —                  publishing this target would silently destroy tracked work                  (#backlogeditcorruptsreview)"
            );
        }
    }
    Ok(())
}

fn edit_list(
    file: &Path,
    list: backlog::TrackedWorkList,
    id: &str,
    text: &str,
    discards: &mut FirstDiscards,
) -> Result<()> {
    let (full_content, comp) = find_tracked_list_component(file, list)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let new_content = backlog::op_edit(existing, id, text)?;
    discards.admit(file, replaced_item_texts(existing, &new_content))?;
    let canonical = backlog::canonicalize_tracked_work_body(
        &new_content,
        &agent_doc_hash::document_id_for_path(file),
    );
    let new_doc = comp.replace_content(&full_content, &canonical);
    ensure_only_component_changed(&full_content, &new_doc, &comp.name)?;
    persist_pending_write(file, &full_content, &new_doc)?;
    Ok(())
}

fn edit_many_list(
    file: &Path,
    list: backlog::TrackedWorkList,
    edits: &[(String, String)],
) -> Result<()> {
    if edits.is_empty() {
        return Ok(());
    }
    let (full_content, comp) = find_tracked_list_component(file, list)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let new_content = backlog::op_edit_many(existing, edits)?;
    if new_content == existing {
        return Ok(());
    }
    let canonical = backlog::canonicalize_tracked_work_body(
        &new_content,
        &agent_doc_hash::document_id_for_path(file),
    );
    let new_doc = comp.replace_content(&full_content, &canonical);
    persist_pending_write(file, &full_content, &new_doc)?;
    Ok(())
}

/// Edit a backlog item's text, preserving its hash id.
pub fn edit(file: &Path, id: &str, text: &str) -> Result<()> {
    edit_list(
        file,
        backlog::TrackedWorkList::Backlog,
        id,
        text,
        &mut FirstDiscards::default(),
    )
}

/// Edit multiple backlog items in one read/modify/write transaction.
pub fn edit_many(file: &Path, edits: &[(String, String)]) -> Result<()> {
    edit_many_list(file, backlog::TrackedWorkList::Backlog, edits)
}

pub fn icebox_edit(file: &Path, id: &str, text: &str) -> Result<()> {
    edit_list(
        file,
        backlog::TrackedWorkList::Icebox,
        id,
        text,
        &mut FirstDiscards::default(),
    )
}

pub fn icebox_edit_many(file: &Path, edits: &[(String, String)]) -> Result<()> {
    edit_many_list(file, backlog::TrackedWorkList::Icebox, edits)
}

fn clear_list(
    file: &Path,
    list: backlog::TrackedWorkList,
    discards: &mut FirstDiscards,
) -> Result<()> {
    let (full_content, comp) = find_tracked_list_component(file, list)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let new_content = backlog::op_clear(existing)?;
    discards.admit(file, dropped_lines(existing, &new_content))?;
    let new_doc = comp.replace_content(&full_content, &new_content);
    persist_pending_write(file, &full_content, &new_doc)?;
    Ok(())
}

/// Clear all items from the backlog component.
pub fn clear(file: &Path) -> Result<()> {
    clear_list(
        file,
        backlog::TrackedWorkList::Backlog,
        &mut FirstDiscards::default(),
    )
}

pub fn icebox_clear(file: &Path) -> Result<()> {
    clear_list(
        file,
        backlog::TrackedWorkList::Icebox,
        &mut FirstDiscards::default(),
    )
}

fn reorder_list(file: &Path, list: backlog::TrackedWorkList, ids: &[String]) -> Result<()> {
    let (full_content, comp) = find_tracked_list_component(file, list)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let new_content = backlog::op_reorder(existing, ids)?;
    let canonical = backlog::canonicalize_tracked_work_body(
        &new_content,
        &agent_doc_hash::document_id_for_path(file),
    );
    let new_doc = comp.replace_content(&full_content, &canonical);
    persist_pending_write(file, &full_content, &new_doc)?;
    Ok(())
}

/// Reorder backlog items by id (comma-separated). Missing ids keep their relative order.
///
/// `#queuemirrororder`: the reorder cascades to the `agent:queue` mirror. Without
/// it there was no way to move an already-queued id at all — `agent-doc queue sync`
/// skips ids already present (`reason: already_in_queue`, so it is append-only),
/// and the only remaining levers were `--done` / `--backlog-gate`, both of which
/// assert something false about the item's state. The cascade permutes only the
/// live heads named in `ids`, among the slots they already occupy, so every other
/// queue line keeps its operator-authored position (`#qauthorder`).
pub fn reorder(file: &Path, ids: &[String]) -> Result<()> {
    reorder_list(file, backlog::TrackedWorkList::Backlog, ids)?;
    let content = read_command_document(file, "backlog_reorder_queue_mirror")?;
    match agent_doc_queue::backlog_sync::reorder_queue_mirror_in_content(&content, ids) {
        Ok(Some(updated)) => persist_pending_write(file, &content, &updated),
        Ok(None) => Ok(()),
        Err(e) => {
            eprintln!("[queue] warning: backlog reorder did not cascade to the queue mirror: {e}");
            Ok(())
        }
    }
}

pub fn icebox_reorder(file: &Path, ids: &[String]) -> Result<()> {
    reorder_list(file, backlog::TrackedWorkList::Icebox, ids)
}

fn reap_list(file: &Path, list: backlog::TrackedWorkList) -> Result<()> {
    let (full_content, comp) = find_tracked_list_component(file, list)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let doc_id = agent_doc_hash::document_id_for_path(file);
    let (canonical_content, changed) = backlog::backfill(existing, &doc_id, &HashSet::new());
    let (new_content, removed_items) = backlog::reap_with_items(&canonical_content)?;
    let removed: Vec<String> = removed_items.iter().map(|item| item.id.clone()).collect();
    let final_content = if removed.is_empty() {
        canonical_content
    } else {
        new_content
    };
    if !changed && removed.is_empty() {
        eprintln!("[{}] no [x] items to reap", list.label());
        return Ok(());
    }
    let canonical = backlog::canonicalize_tracked_work_body(
        &final_content,
        &agent_doc_hash::document_id_for_path(file),
    );
    let mut new_doc = comp.replace_content(&full_content, &canonical);
    if !removed_items.is_empty() {
        let archived = archive_pending_done(file, &new_doc, &removed_items)
            .context("failed to archive reaped item(s) to agent:done")?
            .context("failed to archive reaped item(s) to agent:done")?;
        new_doc = archived;
    }
    if matches!(list, backlog::TrackedWorkList::Backlog)
        && let Some(reconciled) =
            agent_doc_document::status_projection::reconcile_top_backlog_status_content(&new_doc)?
    {
        new_doc = reconciled;
    }
    persist_pending_write(file, &full_content, &new_doc)?;
    if changed {
        pending_receipt!(
            "[{}] backfilled missing hash ids / checkboxes before reap",
            list.label()
        );
    }
    if removed.is_empty() {
        eprintln!("[{}] no [x] items to reap", list.label());
        return Ok(());
    }
    pending_receipt!(
        "[{}] reaped {} item(s): {}",
        list.label(),
        removed.len(),
        removed.join(", ")
    );
    Ok(())
}

/// Reap `[x]` backlog items and print removed ids.
pub fn reap(file: &Path) -> Result<()> {
    reap_list(file, backlog::TrackedWorkList::Backlog)
}

pub fn icebox_reap(file: &Path) -> Result<()> {
    reap_list(file, backlog::TrackedWorkList::Icebox)
}

fn remove_from_list(
    file: &Path,
    list: backlog::TrackedWorkList,
    target: &str,
    contains: bool,
    discards: &mut FirstDiscards,
) -> Result<()> {
    let (full_content, comp) = find_tracked_list_component(file, list)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let (new_content, removed) =
        backlog::op_remove_matching_tracked_line(existing, target, contains);

    if !removed {
        eprintln!(
            "[{}] no matching item found for {:?} (match by hash id, full item line, or exact text)",
            list.label(),
            target
        );
        return Ok(());
    }

    discards.admit(file, dropped_lines(existing, &new_content))?;
    let new_doc = comp.replace_content(&full_content, &new_content);
    persist_pending_write(file, &full_content, &new_doc)?;
    Ok(())
}

/// Remove a backlog item by content match.
pub fn remove(file: &Path, target: &str, contains: bool) -> Result<()> {
    remove_from_list(
        file,
        backlog::TrackedWorkList::Backlog,
        target,
        contains,
        &mut FirstDiscards::default(),
    )
}

pub fn icebox_remove(file: &Path, target: &str, contains: bool) -> Result<()> {
    remove_from_list(
        file,
        backlog::TrackedWorkList::Icebox,
        target,
        contains,
        &mut FirstDiscards::default(),
    )
}

/// Flip every `[/<gate_type>]` backlog item of `file` to `[x]` and return the
/// flipped ids. The caller reports them once the write has landed.
fn flip_typed_gates(file: &Path, gate_type: &str) -> Result<Vec<String>> {
    let (full_content, comp) = find_pending_component(file)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let (new_content, resolved) = backlog::op_resolve_gate(existing, gate_type);
    if resolved.is_empty() {
        return Ok(resolved);
    }
    let canonical = backlog::canonicalize_tracked_work_body(
        &new_content,
        &agent_doc_hash::document_id_for_path(file),
    );
    let new_doc = comp.replace_content(&full_content, &canonical);
    persist_pending_write(file, &full_content, &new_doc)?;
    Ok(resolved)
}

/// Resolve all items with a matching typed gate (e.g., `[/release]` → `[x]`).
/// Prints resolved ids to stdout.
pub fn resolve_gate(file: &Path, gate_type: &str) -> Result<()> {
    let resolved = flip_typed_gates(file, gate_type)?;
    if resolved.is_empty() {
        eprintln!(
            "[pending] no [/{}] items to resolve in {}",
            gate_type,
            file.display()
        );
        return Ok(());
    }
    pending_receipt!(
        "[pending] resolved {} [/{}] item(s): {}",
        resolved.len(),
        gate_type,
        resolved.join(", ")
    );
    for id in resolved {
        emit_pending_receipt(Receipt::Stdout(id));
    }
    Ok(())
}

/// Set a typed gate on a gated item (e.g., `[/]` → `[/release]`).
pub fn set_gate_type(file: &Path, id: &str, gate_type: &str) -> Result<()> {
    let (full_content, comp) = find_component_containing_open_id(file, id)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let new_content = backlog::op_set_gate_type(existing, id, gate_type)?;
    let canonical = backlog::canonicalize_tracked_work_body(
        &new_content,
        &agent_doc_hash::document_id_for_path(file),
    );
    let new_doc = comp.replace_content(&full_content, &canonical);
    persist_pending_write(file, &full_content, &new_doc)?;
    pending_receipt!("[pending] set gate type [/{}] on [#{}]", gate_type, id);
    Ok(())
}

/// Set a typed proof/disproof verify predicate on a gated item (`#optverify`).
/// The gate-set timestamp is stamped with the current time so the later ops.log
/// scan only counts markers emitted at or after now.
pub fn set_gate_verify(file: &Path, id: &str, spec: &str) -> Result<()> {
    set_gate_verify_at(file, id, spec, unix_now_secs())
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn set_gate_verify_at(file: &Path, id: &str, spec: &str, set_at: u64) -> Result<()> {
    let (full_content, comp) = find_component_containing_open_id(file, id)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let new_content = backlog::op_set_gate_verify(existing, id, spec, set_at)?;
    let canonical = backlog::canonicalize_tracked_work_body(
        &new_content,
        &agent_doc_hash::document_id_for_path(file),
    );
    let new_doc = comp.replace_content(&full_content, &canonical);
    persist_pending_write(file, &full_content, &new_doc)?;
    pending_receipt!(
        "[pending] set verify predicate on [#{}] (set_at={})",
        id,
        set_at
    );
    Ok(())
}

/// What [`resolve_gate_scan`] did across the documents it found.
#[derive(Debug, Default)]
pub struct GateScanReport {
    /// Gates whose document write landed.
    pub resolved: usize,
    /// Documents that could not be read or written, with the reason.
    pub failed: Vec<(PathBuf, anyhow::Error)>,
}

impl GateScanReport {
    /// An error that names every document the scan could not finish.
    pub fn ensure_complete(&self, gate_type: &str) -> Result<()> {
        anyhow::ensure!(
            self.failed.is_empty(),
            "could not confirm that the [/{gate_type}] gates of {} document(s) were resolved; every other document was processed. Running the command again is safe (#q-7c5335b746df):{}",
            self.failed.len(),
            self.failed
                .iter()
                .map(|(file, error)| format!("\n- {}: {error:#}", file.display()))
                .collect::<String>()
        );
        Ok(())
    }
}

/// Resolve a typed gate in every document under a directory
/// (`#q-7c5335b746df`).
///
/// Disk says which documents hold the gate, so a scan that finds none reads no
/// document authority and starts no controller. A gate that exists only in
/// unsaved editor text is not found. Each document found is then read and
/// written as `agent-doc backlog <FILE> resolve-gate` does it: from the live
/// editor's text when one is attached, compared before the write, and derived
/// again when another writer wins. A document that fails does not stop the
/// others. Needs the runtime command effects.
pub fn resolve_gate_scan(gate_type: &str, scope: &Path) -> GateScanReport {
    let mut report = GateScanReport::default();
    for (file, shown) in documents_with_gate_under(gate_type, scope) {
        let flipped = rederive_on_lost_write(&file, "resolve_gate_scan", || {
            flip_typed_gates(&file, gate_type)
        });
        match flipped {
            Ok(ids) if ids.is_empty() => {}
            Ok(ids) => {
                eprintln!(
                    "[resolve-gate] {}: resolved {} item(s): {}",
                    shown.display(),
                    ids.len(),
                    ids.join(", ")
                );
                report.resolved += ids.len();
            }
            Err(error) => report.failed.push((shown, error)),
        }
    }
    report
}

/// Markdown files under `scope` whose disk text has a `[/<gate_type>]` backlog
/// item, keyed by canonical path so a link is written through and not replaced.
/// The value is the path as found.
fn documents_with_gate_under(gate_type: &str, scope: &Path) -> BTreeMap<PathBuf, PathBuf> {
    let mut found = BTreeMap::new();
    let mut dirs = vec![scope.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if path.is_dir() {
                // Skip hidden dirs and common non-document dirs
                if !name.starts_with('.') && name != "node_modules" && name != "target" {
                    dirs.push(path);
                }
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("md") {
                continue;
            }
            let has_gate = std::fs::read_to_string(&path).is_ok_and(|content| {
                backlog::find_tracked_work_component_in_content(
                    &content,
                    backlog::TrackedWorkList::Backlog,
                )
                .is_ok_and(|comp| {
                    let body = &content[comp.open_end..comp.close_start];
                    !backlog::op_resolve_gate(body, gate_type).1.is_empty()
                })
            });
            if has_gate && let Ok(canonical) = path.canonicalize() {
                found.entry(canonical).or_insert(path);
            }
        }
    }
    found
}

fn list_items(file: &Path, list: backlog::TrackedWorkList) -> Result<()> {
    let (full_content, comp) = find_tracked_list_component(file, list)?;
    let existing = &full_content[comp.open_end..comp.close_start];
    let lines = backlog::printable_tracked_work_lines(existing);

    if lines.is_empty() {
        println!("(no {} items)", list.label());
        return Ok(());
    }

    for line in lines {
        println!("{}", line);
    }
    Ok(())
}

/// List current backlog items.
pub fn list(file: &Path) -> Result<()> {
    list_items(file, backlog::TrackedWorkList::Backlog)
}

pub fn icebox_list(file: &Path) -> Result<()> {
    list_items(file, backlog::TrackedWorkList::Icebox)
}

#[cfg(test)]
mod tests {
    /// `#cpwritecomponentscoped`: the envelope's declared scope is the union of
    /// every staged mutation's own component delta, and any mutation that is not
    /// expressible as component-body edits makes the whole envelope unscoped.
    mod declared_write_scope {
        use super::super::merge_component_scope;
        use agent_doc_element::ComponentWriteScope;
        use agent_doc_element::component_scope::changed_component_scope;

        const DOC: &str = concat!(
            "<!-- agent:backlog -->\n",
            "- [ ] [#a] one\n",
            "<!-- /agent:backlog -->\n",
            "<!-- agent:queue -->\n",
            "- do [#a]\n",
            "<!-- /agent:queue -->\n",
        );

        fn scope(pairs: &[(&str, usize)]) -> Option<ComponentWriteScope> {
            Some(ComponentWriteScope::from_pairs(pairs.iter().map(
                |(name, occurrence)| ((*name).to_string(), *occurrence),
            )))
        }

        #[test]
        fn two_mutations_union_into_one_declared_scope() {
            let after_backlog = DOC.replace("- [ ] [#a] one\n", "- [ ] [#a] one\n- [ ] [#b] two\n");
            let after_queue = after_backlog.replace("- do [#a]\n", "- do [#a]\n- do [#b]\n");

            let accumulated =
                merge_component_scope(scope(&[]), changed_component_scope(DOC, &after_backlog));
            let accumulated = merge_component_scope(
                accumulated,
                changed_component_scope(&after_backlog, &after_queue),
            );

            assert_eq!(accumulated, scope(&[("backlog", 0), ("queue", 0)]));
        }

        #[test]
        fn one_unscopable_mutation_makes_the_whole_envelope_unscoped() {
            // Materializing `review` cannot be expressed as component-body edits,
            // so the envelope must publish unscoped rather than refuse.
            let with_review = DOC.replace(
                "<!-- agent:queue -->\n",
                "<!-- agent:review -->\n<!-- /agent:review -->\n<!-- agent:queue -->\n",
            );

            let accumulated = merge_component_scope(
                scope(&[("backlog", 0)]),
                changed_component_scope(DOC, &with_review),
            );

            assert_eq!(accumulated, None);
        }

        #[test]
        fn an_already_unknown_scope_stays_unknown() {
            let after = DOC.replace("- do [#a]\n", "- do [#a]\n- do [#b]\n");
            assert_eq!(
                merge_component_scope(None, changed_component_scope(DOC, &after)),
                None
            );
        }
    }

    /// `#backlogeditcorruptsreview`: the observed corruption shape, and the
    /// legitimate edit it must not block.
    mod component_scope_guard {
        use super::super::ensure_only_component_changed;

        fn document(backlog: &str, review: &str) -> String {
            format!(
                "<!-- agent:backlog -->\n{backlog}\n<!-- /agent:backlog -->\n\
                 <!-- agent:review -->\n{review}\n<!-- /agent:review -->\n"
            )
        }

        #[test]
        fn a_scoped_edit_that_only_touches_its_own_component_is_allowed() {
            let before = document("- [ ] [#a] old text", "- [/] [#r1] keep\n- [/] [#r2] keep");
            let after = document("- [ ] [#a] new text", "- [/] [#r1] keep\n- [/] [#r2] keep");
            assert!(ensure_only_component_changed(&before, &after, "backlog").is_ok());
        }

        /// The live failure: the backlog edit applied AND review items vanished.
        #[test]
        fn an_edit_that_destroys_review_items_is_refused() {
            let before = document("- [ ] [#a] old text", "- [/] [#r1] keep\n- [/] [#r2] keep");
            let after = document("- [ ] [#a] new text", "- [/] [#r1] keep");

            let err = ensure_only_component_changed(&before, &after, "backlog")
                .expect_err("destroying review items must not publish");
            let message = format!("{err:#}");
            assert!(message.contains("also modified `review`"), "{message}");
            assert!(message.contains("#backlogeditcorruptsreview"), "{message}");
        }

        /// The exact splice seen live: a review item truncated mid-word with the
        /// backlog replacement text appended to it.
        #[test]
        fn an_edit_spliced_into_a_neighbouring_component_is_refused() {
            let before = document(
                "- [ ] [#a] old text",
                "- [/] [#r1] One supervisor is still stranded and cannot self-rescue",
            );
            let after = document(
                "- [ ] [#a] RE-NARROWED text",
                "- [/] [#r1] One supervisor is still stranded and cannotRE-NARROWED text",
            );

            assert!(
                ensure_only_component_changed(&before, &after, "backlog").is_err(),
                "a splice into a neighbouring component must not publish"
            );
        }

        /// A target that lost its components entirely is refused.
        ///
        /// Note `element::parse` does NOT error on plain text — it returns zero
        /// components — so the component-set comparison, not a parse failure, is
        /// what catches this. Worth pinning: the first draft of this test
        /// assumed a parse error and asserted the opposite.
        #[test]
        fn a_target_that_lost_every_component_is_refused() {
            let before = document("- [ ] [#a] text", "- [/] [#r1] keep");
            let err = ensure_only_component_changed(&before, "not a document", "backlog")
                .expect_err("a target with no components must not publish");
            assert!(format!("{err:#}").contains("component set"), "{err:#}");
        }
    }

    use super::*;
    use std::{fs, path::PathBuf};
    use tempfile::TempDir;

    fn setup_test_dir() -> (TempDir, PathBuf) {
        let tmp = TempDir::new().unwrap();
        let doc = tmp.path().join("test.md");
        (tmp, doc)
    }

    #[test]
    fn backlog_queue_attr_accepts_modes_bare_and_queue_ids() {
        for value in [
            None,
            Some("sync"),
            Some("append"),
            Some("prepend"),
            Some("build-2"),
        ] {
            validate_attr_value("queue", value).unwrap();
        }
        assert!(validate_attr_value("queue", Some("bad/id")).is_err());
    }

    #[test]
    fn canonical_local_operator_answer_resolves_its_open_request() {
        let id = "subagent-operator-request-publish-ci-pr166";
        let content = format!(
            concat!(
                "<!-- agent:exchange -->\n",
                "[#{id}] subagent operator request\n",
                "queue_item: do\n",
                "kind: permission\n",
                "blocking: true\n",
                "request: Publish the validated patch.\n",
                "choices:\n",
                "- **Commit and push to PR #166**: Publish it.\n",
                "<!-- /agent:exchange -->\n\n",
                "<!-- agent:queue -->\n",
                "- [#{id}]: **Commit and push to PR #166**\n",
                "<!-- /agent:queue -->\n\n",
                "<!-- agent:todo -->\n",
                "- [ ] [#{id}] Answer the blocking subagent permission request for queue item ‘do’ in agent:exchange: Authorize publishing.\n",
                "<!-- /agent:todo -->\n",
            ),
            id = id,
        );
        assert_eq!(
            answered_queue_operator_action_ids(&content).unwrap(),
            vec![id.to_string()]
        );
    }

    /// `#subpromptanswer`: the answer sits on an unmarked sub-prompt. The
    /// parent line does not also carry `: <answer>`, and the open todo is
    /// still resolved.
    #[test]
    fn subprompt_answer_resolves_its_open_request_without_a_parent_suffix() {
        let id = "subagent-operator-request-review-publish-marker";
        let content = format!(
            concat!(
                "<!-- agent:queue -->\n",
                "- 🙋☑️ [#subagent:reviewpublish#1] confusion about review markers [#{id}]\n",
                "  - Annotation, worker-reported\n",
                "<!-- /agent:queue -->\n\n",
                "<!-- agent:todo -->\n",
                "- [ ] [#{id}] Answer the blocking subagent question for queue item ‘confusion about review markers’ in agent:exchange: Which marker\n",
                "<!-- /agent:todo -->\n",
            ),
            id = id,
        );
        assert_eq!(
            answered_queue_operator_action_ids(&content).unwrap(),
            vec![id.to_string()]
        );

        let unanswered = content.replace(
            "  - Annotation, worker-reported\n",
            "  - ~~Annotation, worker-reported~~\n",
        );
        assert!(
            answered_queue_operator_action_ids(&unanswered)
                .unwrap()
                .is_empty()
        );
    }

    /// `#multi-queue-operator-answer`: selection is an execution concern. A
    /// live leaf in another run block still answers the request carried by its
    /// tracked parent. This is the sdk-demo.md stale-bookkeeping shape from
    /// 2026-10-29.
    #[test]
    fn tracked_parent_leaf_answers_request_in_a_nonselected_queue() {
        let id = "subagent-operator-request-search-suggest-commit-pr";
        let content = format!(
            concat!(
                "<!-- agent:run id=\"flash\" -->\n",
                "- unrelated runnable head\n",
                "<!-- /agent:run -->\n\n",
                "<!-- agent:run id=\"threads\" -->\n",
                "- 🙋 do [#search-suggest-ambiguous-status] [#{id}]\n",
                "  - **commit + push + PR to sdk-dev**\n",
                "<!-- /agent:run -->\n\n",
                "<!-- agent:todo -->\n",
                "- [ ] [#{id}] Answer the blocking subagent question for queue item ‘do [#search-suggest-ambiguous-status]’ in agent:exchange: Publish it.\n",
                "<!-- /agent:todo -->\n",
            ),
            id = id,
        );

        assert_eq!(
            answered_queue_operator_action_ids(&content).unwrap(),
            vec![id.to_string()]
        );

        let historical_only = content.replace(
            "  - **commit + push + PR to sdk-dev**\n",
            "  - ~~**commit + push + PR to sdk-dev**~~\n",
        );
        assert!(
            answered_queue_operator_action_ids(&historical_only)
                .unwrap()
                .is_empty(),
            "a struck leaf cannot retroactively answer a later request"
        );
    }

    /// The same request can appear in more than one run projection. Project it
    /// everywhere in one write so switching queue selection cannot leave a
    /// stale `🙋` row behind.
    #[test]
    fn operator_action_projection_updates_every_queue_block() {
        let first = "subagent-operator-request-first";
        let second = "subagent-operator-request-second";
        let content = format!(
            concat!(
                "<!-- agent:run id=\"flash\" -->\n",
                "- do [#first-work]\n",
                "<!-- /agent:run -->\n\n",
                "<!-- agent:run id=\"threads\" -->\n",
                "- do [#second-work]\n",
                "<!-- /agent:run -->\n\n",
                "<!-- agent:todo -->\n",
                "- [ ] [#{first}] Answer the first request.\n",
                "- [ ] [#{second}] Answer the second request.\n",
                "<!-- /agent:todo -->\n",
            ),
            first = first,
            second = second,
        );
        let (_tmp, doc) = setup_test_dir();
        fs::write(&doc, content).unwrap();

        let changed = force_pending(|| {
            sync_queue_operator_actions(
                &doc,
                &[
                    ("do [#first-work]".to_string(), first.to_string()),
                    ("do [#second-work]".to_string(), second.to_string()),
                ],
            )
        });
        assert!(changed);

        let projected = fs::read_to_string(&doc).unwrap();
        assert!(
            projected.contains(&format!("- ### 🙋 do [#first-work] [#{first}]")),
            "{projected}"
        );
        assert!(
            projected.contains(&format!("- ### 🙋 do [#second-work] [#{second}]")),
            "{projected}"
        );
    }

    /// A standalone answer row in a later run block is just as visible as one
    /// in the currently selected block.
    #[test]
    fn standalone_answer_row_is_found_across_queue_blocks() {
        let id = "subagent-operator-request-later-run";
        let content = format!(
            concat!(
                "<!-- agent:run id=\"flash\" -->\n",
                "- unrelated runnable head\n",
                "<!-- /agent:run -->\n\n",
                "<!-- agent:run id=\"threads\" -->\n",
                "- [#{id}]: Use the bot token.\n",
                "<!-- /agent:run -->\n",
            ),
            id = id,
        );
        assert_eq!(
            queue_operator_answer_row_ids(&content).unwrap(),
            vec![id.to_string()]
        );
    }

    /// GH #40 / `#ghrecvpolicy` phase 2: a tracked-work command that would
    /// scaffold `agent:review` follows the recipient's `[receive]` policy for
    /// a distinct sender and leaves the document untouched when refused; the
    /// workspace owner is never limited.
    #[test]
    fn review_scaffold_follows_recipient_receive_policy() {
        use agent_doc_project_config_io::workspace_access::{
            current_principal, enter_sender_principal,
        };
        let (tmp, doc) = doc_with_pending("- [ ] [#keep] Keep this.");
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        fs::write(
            tmp.path().join(".agent-doc/config.toml"),
            "[receive]\nauto_create_components = [\"backlog\"]\n",
        )
        .unwrap();
        let before = fs::read_to_string(&doc).unwrap();
        let sender = agent_doc_frontmatter::workspace_access::Principal::os_user(
            current_principal().uid.wrapping_add(7919),
        );
        {
            let _sender = enter_sender_principal(Some(sender));
            let err = with_test_effects(|| {
                with_force_disk_pending_writes(true, || review_add(&doc, "[#rv] Review me."))
            })
            .expect_err("a member may not create agent:review under a backlog-only policy");
            assert!(
                format!("{err:#}").contains("no agent:review component"),
                "{err:#}"
            );
        }
        assert_eq!(fs::read_to_string(&doc).unwrap(), before);

        force_pending(|| review_add(&doc, "[#rv] Review me."));
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("<!-- agent:review")
        );
    }

    struct TestBacklogCommandEffects;

    static TEST_BACKLOG_COMMAND_EFFECTS: TestBacklogCommandEffects = TestBacklogCommandEffects;

    thread_local! {
        static TEST_WRITE_COUNT: Cell<usize> = const { Cell::new(0) };
    }

    impl crate::BacklogCommandEffects for TestBacklogCommandEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            Ok(fs::read_to_string(file)?)
        }

        fn force_disk_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            Ok(fs::read_to_string(file)?)
        }

        fn converge_or_disk_write(
            &self,
            file: &Path,
            _current_content: &str,
            target_content: &str,
            _reason: &str,
        ) -> Result<()> {
            TEST_WRITE_COUNT.with(|count| count.set(count.get() + 1));
            fs::write(file, target_content)?;
            Ok(())
        }

        fn record_document_write_provenance(&self, _file: &Path, _content: &str) {}
    }

    fn with_test_effects<T>(f: impl FnOnce() -> T) -> T {
        crate::with_backlog_command_effects(&TEST_BACKLOG_COMMAND_EFFECTS, f)
    }

    fn force_pending<T>(f: impl FnOnce() -> Result<T>) -> T {
        with_test_effects(|| with_force_disk_pending_writes(true, f).unwrap())
    }

    fn doc_with_pending(items: &str) -> (TempDir, PathBuf) {
        let content = format!(
            "---\nagent_doc_session: test\n---\n\n<!-- agent:pending -->\n{}\n<!-- /agent:pending -->\n",
            items
        );
        let (tmp, doc) = setup_test_dir();
        fs::write(&doc, content).unwrap();
        (tmp, doc)
    }

    fn doc_with_pending_and_icebox(pending_items: &str, icebox_items: &str) -> (TempDir, PathBuf) {
        let content = format!(
            "---\nagent_doc_session: test\n---\n\n<!-- agent:pending -->\n{}\n<!-- /agent:pending -->\n\n<!-- agent:icebox -->\n{}\n<!-- /agent:icebox -->\n",
            pending_items, icebox_items
        );
        let (tmp, doc) = setup_test_dir();
        fs::write(&doc, content).unwrap();
        (tmp, doc)
    }

    fn doc_with_pending_and_archive(
        pending_items: &str,
        archive_items: &str,
    ) -> (TempDir, PathBuf) {
        let content = format!(
            "---\nagent_doc_session: test\n---\n\n<!-- agent:pending -->\n{}\n<!-- /agent:pending -->\n\n<!-- agent:done -->\n{}\n<!-- /agent:done -->\n",
            pending_items, archive_items
        );
        let (tmp, doc) = setup_test_dir();
        fs::write(&doc, content).unwrap();
        (tmp, doc)
    }

    fn pending_body(content: &str) -> &str {
        content
            .split("<!-- agent:pending -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:pending -->").next())
            .unwrap()
    }

    fn doc_with_preset_and_pending(preset_key: &str, items: &str) -> (TempDir, PathBuf) {
        let content = format!(
            "---\nagent_doc_session: test\nprompt_presets:\n  '#{preset_key}': do the thing\n---\n\n<!-- agent:pending -->\n{items}\n<!-- /agent:pending -->\n"
        );
        let (tmp, doc) = setup_test_dir();
        fs::write(&doc, content).unwrap();
        (tmp, doc)
    }

    /// `#backlogclosemarkeroffbyone`: the removal result is spliced back between
    /// the component markers, so dropping its trailing newline welded
    /// `<!-- /agent:pending -->` onto the surviving last item line and the
    /// structural-target guard rejected every removal. Cover the first and the
    /// last item on a document whose closing marker is the final component line.
    #[test]
    fn remove_keeps_the_closing_marker_on_its_own_line() {
        for target in ["one", "three"] {
            let (_tmp, doc) =
                doc_with_pending("- [ ] [#one] First\n- [ ] [#two] Second\n- [ ] [#three] Third");

            force_pending(|| remove(&doc, target, false));

            let content = fs::read_to_string(&doc).unwrap();
            assert_eq!(
                agent_doc_element::element::structural_corruption_reason(&content),
                None,
                "removing [#{target}] produced a structurally invalid document:\n{content}"
            );
            assert!(
                !content.contains(&format!("[#{target}]")),
                "[#{target}] survived removal:\n{content}"
            );
            assert!(
                content.contains("- [ ] [#two] Second\n"),
                "the surviving item lost its own line:\n{content}"
            );
        }
    }

    /// `backlog list` renders `[#id]`, so `remove <id>` must match that identity
    /// rather than only a raw content line (`#backlogclosemarkeroffbyone`).
    #[test]
    fn remove_matches_the_identity_backlog_list_renders() {
        for target in ["two", "#two", "- [ ] [#two] Second", "Second"] {
            let (_tmp, doc) = doc_with_pending("- [ ] [#one] First\n- [ ] [#two] Second");

            force_pending(|| remove(&doc, target, false));

            let content = fs::read_to_string(&doc).unwrap();
            assert!(
                !content.contains("[#two]"),
                "remove({target:?}) did not match the rendered item:\n{content}"
            );
            assert!(content.contains("[#one]"), "{content}");
        }
    }

    #[test]
    fn remove_does_not_leave_flush_left_item_spill_in_document() {
        let (_tmp, doc) = doc_with_pending(concat!(
            "- [ ] [#one] First issue:\n",
            "`quoted text from the issue`\n",
            "```\n",
            "captured command output\n",
            "```\n",
            "- [ ] [#two] Second\n",
        ));

        force_pending(|| remove(&doc, "one", false));

        let content = fs::read_to_string(&doc).unwrap();
        assert!(!content.contains("[#one]"), "{content}");
        assert!(!content.contains("quoted text from the issue"), "{content}");
        assert!(!content.contains("captured command output"), "{content}");
        assert!(content.contains("[#two]"), "{content}");
    }

    #[test]
    fn add_rejects_explicit_id_colliding_with_prompt_preset() {
        // #preset-item-id-collision-enforce: an explicit id matching a
        // prompt_presets key must fail closed at mutation time.
        let (_tmp, doc) = doc_with_preset_and_pending("next-steps", "- [ ] [#abcd] existing");
        let err =
            with_test_effects(|| add(&doc, "id=next-steps add follow-up", false).unwrap_err());
        let msg = format!("{err:#}");
        assert!(msg.contains("#next-steps"), "{msg}");
        assert!(msg.contains("macros"), "{msg}");
        // Document is unchanged — the colliding id was never written.
        let content = fs::read_to_string(&doc).unwrap();
        assert_eq!(content.matches("next-steps").count(), 1, "{content}");
    }

    /// GH #289: archive history participates in minting even though it is not
    /// an active dispatch identity. Otherwise the new row aliases completed
    /// work and preflight repeatedly reports a done-mirror id collision.
    #[test]
    fn add_suffixes_a_derived_id_reserved_by_the_external_done_archive() {
        let (tmp, doc) = setup_test_dir();
        fs::create_dir(tmp.path().join(".agent-doc")).unwrap();
        fs::write(
            tmp.path().join("test.done.md"),
            "- 2026-10-17 [#livepaneproof] First case; cites [#notowned]\n",
        )
        .unwrap();
        fs::write(
            &doc,
            concat!(
                "---\nagent_doc_session: test\n---\n\n",
                "<!-- agent:pending -->\n<!-- /agent:pending -->\n\n",
                "<!-- agent:done archive=test.done.md -->\n<!-- /agent:done -->\n",
            ),
        )
        .unwrap();

        force_pending(|| add(&doc, "Live-pane proof for the second case", false));

        let content = fs::read_to_string(&doc).unwrap();
        assert!(!content.contains("[#livepaneproof] Live-pane proof for the second case"));
        assert!(
            content.contains("[#livepaneproof-"),
            "the readable slug should be hash-suffixed:\n{content}"
        );
    }

    #[test]
    fn add_rejects_explicit_id_colliding_with_active_item() {
        // Bracketed `[#id]` form colliding with an existing active backlog id.
        let (_tmp, doc) = doc_with_pending("- [ ] [#gscaccess] grant Google Ads access");
        let err = with_test_effects(|| add(&doc, "[#gscaccess] duplicate", false).unwrap_err());
        let msg = format!("{err:#}");
        assert!(msg.contains("#gscaccess"), "{msg}");
        assert!(msg.contains("agent:") || msg.contains("active"), "{msg}");
    }

    #[test]
    fn add_allows_explicit_noncolliding_id() {
        let (_tmp, doc) = doc_with_preset_and_pending("next-steps", "- [ ] [#abcd] existing");
        force_pending(|| add(&doc, "id=fresh01 a new task", false));
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("[#fresh01]"), "{content}");
    }

    #[test]
    fn add_allows_auto_id_even_when_text_mentions_preset() {
        // An ordinary auto-id add (no explicit id prefix) is never blocked, even
        // when the free text references the preset token.
        let (_tmp, doc) = doc_with_preset_and_pending("next-steps", "- [ ] [#abcd] existing");
        force_pending(|| add(&doc, "plan the #next-steps rollout", false));
        let content = fs::read_to_string(&doc).unwrap();
        // The new item got a generated hash id, not the preset id.
        assert!(content.contains("rollout"), "{content}");
    }

    #[test]
    fn add_prepends_to_pending_component() {
        let (_tmp, doc) = doc_with_pending("- item one");
        force_pending(|| add(&doc, "item two", false));

        let content = fs::read_to_string(&doc).unwrap();
        let pending = content
            .split("<!-- agent:pending -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:pending -->").next())
            .unwrap();
        let lines: Vec<&str> = pending.lines().collect();
        assert!(
            lines[0].contains("item two"),
            "expected new item first, got: {}",
            pending
        );
        assert!(
            lines[1].contains("item one"),
            "expected existing item second, got: {}",
            pending
        );
        assert_eq!(content.matches("[#").count(), 2);
    }

    #[test]
    fn add_many_preserves_sequence_order_at_front() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#abcd] existing item");
        force_pending(|| {
            add_many(
                &doc,
                &["first new".to_string(), "second new".to_string()],
                false,
            )
        });

        let content = fs::read_to_string(&doc).unwrap();
        let pending = content
            .split("<!-- agent:pending -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:pending -->").next())
            .unwrap();
        let lines: Vec<&str> = pending.lines().collect();
        assert!(
            lines[0].contains("first new"),
            "expected first batch item first, got: {}",
            pending
        );
        assert!(
            lines[1].contains("second new"),
            "expected second batch item second, got: {}",
            pending
        );
        assert!(
            lines[2].contains("existing item"),
            "expected existing item after new items, got: {}",
            pending
        );
    }

    #[test]
    fn add_creates_content_if_empty() {
        let (_tmp, doc) = doc_with_pending("");
        force_pending(|| add(&doc, "new item", false));

        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("new item"));
        assert!(content.contains("[ ]"));
        assert!(content.contains("[#"));
    }

    #[test]
    fn remove_by_contains_match() {
        let (_tmp, doc) = doc_with_pending("- implement feature X\n- write tests");
        force_pending(|| remove(&doc, "feature X", true));

        let content = fs::read_to_string(&doc).unwrap();
        assert!(!content.contains("implement feature X"));
        assert!(content.contains("write tests"));
    }

    #[test]
    fn remove_noop_for_nonmatching() {
        let (_tmp, doc) = doc_with_pending("- item one");
        force_pending(|| remove(&doc, "not found", true));

        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("- item one"));
    }

    #[test]
    fn remove_exact_match_supports_ordered_parent_items() {
        let (_tmp, doc) = doc_with_pending("1. [ ] [#abcd] first item\n2. [ ] [#efgh] second item");
        force_pending(|| remove(&doc, "[ ] [#abcd] first item", false));

        let content = fs::read_to_string(&doc).unwrap();
        assert!(!content.contains("[#abcd] first item"));
        assert!(content.contains("[#efgh] second item"));
    }

    #[test]
    fn reap_removes_checked_items() {
        let (_tmp, doc) = doc_with_pending("- [ ] active\n- [x] done\n✅ finished");
        force_pending(|| reap(&doc));

        let content = fs::read_to_string(&doc).unwrap();
        let pending = pending_body(&content);
        assert!(pending.contains("active"), "{content}");
        assert!(!pending.contains("done"), "{content}");
        assert!(!pending.contains("finished"), "{content}");
        assert!(content.contains("## Done"), "{content}");
    }

    #[test]
    fn reap_removes_checked_ordered_items() {
        let (_tmp, doc) = doc_with_pending("1. [ ] active\n2. [x] done");
        force_pending(|| reap(&doc));

        let content = fs::read_to_string(&doc).unwrap();
        let pending = pending_body(&content);
        assert!(pending.contains("active"), "{content}");
        assert!(!pending.contains("done"), "{content}");
    }

    #[test]
    fn reap_noop_for_no_checked() {
        let (_tmp, doc) = doc_with_pending("- [ ] active\n- [ ] another");
        force_pending(|| reap(&doc));

        let content = fs::read_to_string(&doc).unwrap();
        let pending = pending_body(&content);
        assert!(pending.contains("active"), "{content}");
        assert!(pending.contains("another"), "{content}");
    }

    #[test]
    fn a_lost_write_race_holds_the_receipt_until_the_change_lands() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#abcd] item");
        let mut held = Vec::new();
        let mut runs = 0;
        with_test_effects(|| {
            rederive_on_lost_write(&doc, "test", || {
                runs += 1;
                pending_receipt!("applied");
                held.push(staged_receipts().expect("each attempt is a transaction"));
                if runs == 1 {
                    return Err(anyhow::Error::from(agent_doc_effect_cas::LostWriteRace {
                        message: "raced".to_string(),
                        current_hash: "winner".to_string(),
                    })
                    .context("outer context"));
                }
                Ok(())
            })
        })
        .unwrap();
        assert_eq!(runs, 2);
        // The first attempt's receipt was dropped with its transaction.
        assert_eq!(
            held,
            [
                vec![Receipt::Stderr("applied".to_string())],
                vec![Receipt::Stderr("applied".to_string())]
            ]
        );
    }

    #[test]
    fn resolved_ids_reach_stdout_only_after_the_change_lands() {
        let (_tmp, doc) = doc_with_pending("- [/release] [#abcd] item");
        let mut held = None;
        with_test_effects(|| {
            rederive_on_lost_write(&doc, "test", || {
                resolve_gate(&doc, "release")?;
                held = staged_receipts();
                Ok(())
            })
        })
        .unwrap();
        assert!(held.unwrap().contains(&Receipt::Stdout("abcd".to_string())));
    }

    #[test]
    fn only_a_proven_lost_race_is_derived_again() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#abcd] item");
        let mut runs = 0;
        let error = rederive_on_lost_write(&doc, "test", || -> Result<()> {
            runs += 1;
            anyhow::bail!("retained write; outcome unknown")
        })
        .unwrap_err();
        assert_eq!(runs, 1);
        assert_eq!(format!("{error:#}"), "retained write; outcome unknown");
    }

    #[test]
    fn a_caller_transaction_owns_the_write_and_its_lost_race() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#abcd] item");
        with_test_effects(|| {
            with_pending_write_transaction(&doc, || {
                done(&doc, "abcd")?;
                assert!(
                    fs::read_to_string(&doc)?.contains("- [ ] [#abcd] item"),
                    "the change is only staged"
                );
                Ok(())
            })
        })
        .unwrap();
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("- [x] [#abcd] item")
        );
    }

    #[test]
    fn done_marks_icebox_item_when_backlog_does_not_contain_id() {
        let (_tmp, doc) = doc_with_pending_and_icebox(
            "- [ ] [#keep1] Keep backlog item\n",
            "- [ ] [#ice01] Parked follow-up\n",
        );

        force_pending(|| done(&doc, "ice01"));

        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("<!-- agent:pending -->\n- [ ] [#keep1] Keep backlog item\n"));
        assert!(content.contains("<!-- agent:icebox -->\n- [x] [#ice01] Parked follow-up\n"));
    }

    #[test]
    fn done_and_reap_many_projects_one_target_without_intermediate_checked_row() {
        let (_tmp, doc) = doc_with_pending(
            "- [ ] [#close1] Close the first loop\n- [ ] [#keep1] Keep the next item\n",
        );
        let before = TEST_WRITE_COUNT.with(Cell::get);

        let outcome =
            with_test_effects(|| done_and_reap_many(&doc, &["close1".to_string()]).unwrap());

        assert_eq!(outcome.removed_ids, vec!["close1"]);
        assert!(outcome.target_content.is_some());
        assert_eq!(TEST_WRITE_COUNT.with(Cell::get) - before, 1);
        let content = fs::read_to_string(&doc).unwrap();
        assert!(
            !content.contains("[#close1]") || content.contains("<!-- agent:done -->"),
            "{content}"
        );
        assert!(
            !pending_body(&content).contains("[#close1]"),
            "the authoritative target must never retain an intermediate [x] row:\n{content}"
        );
        assert!(pending_body(&content).contains("[#keep1]"), "{content}");
        assert!(
            content.contains("<!-- agent:done -->") && content.contains("[#close1]"),
            "{content}"
        );
    }

    #[test]
    fn tracked_work_transaction_rolls_back_external_done_archive_with_primary_document() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("test.md");
        let archive = tmp.path().join("completed.done.md");
        let initial_doc = "---\nagent_doc_session: test\n---\n\n\
<!-- agent:pending -->\n\
- [ ] [#close1] Close the loop\n\
<!-- /agent:pending -->\n\n\
<!-- agent:done archive=\"completed.done.md\" -->\n\
<!-- /agent:done -->\n";
        let initial_archive = "# Agent Doc Completed Work\n\n";
        fs::write(&doc, initial_doc).unwrap();
        fs::write(&archive, initial_archive).unwrap();

        let error = with_test_effects(|| {
            with_pending_write_transaction(&doc, || -> Result<()> {
                done_and_reap_many(&doc, &["close1".to_string()])?;
                anyhow::bail!("reject a later tracked-work mutation");
            })
        })
        .unwrap_err();

        assert!(
            format!("{error:#}").contains("reject a later tracked-work mutation"),
            "{error:#}"
        );
        assert_eq!(
            fs::read_to_string(&doc).unwrap(),
            initial_doc,
            "the primary document must not expose the earlier resolve"
        );
        assert_eq!(
            fs::read_to_string(&archive).unwrap(),
            initial_archive,
            "the external archive must publish in the same successful envelope"
        );
    }

    #[test]
    fn backlog_clear_and_add_transaction_preserves_queue_and_exchange_bytes() {
        let (tmp, doc) = setup_test_dir();
        fs::create_dir_all(tmp.path().join(".agent-doc")).unwrap();
        let queue = concat!(
            "free-text queue context that is not a checklist\n",
            "❯ preserve the ontology follow-up #ontology\n",
        );
        let exchange = concat!(
            "❯ migrate servers to communities #svrcommmigrate\n",
            "### Re: migrate servers to communities — agent\n\n",
            "The committed response body must remain byte-for-byte intact.\n",
        );
        let initial = format!(
            "---\nagent_doc_session: test\n---\n\n\
<!-- agent:pending -->\n\
- [ ] [#olditem] Old backlog state\n\
<!-- /agent:pending -->\n\n\
<!-- agent:queue -->\n{queue}\
<!-- /agent:queue -->\n\n\
<!-- agent:exchange -->\n{exchange}\
<!-- /agent:exchange -->\n"
        );
        fs::write(&doc, initial).unwrap();

        with_test_effects(|| {
            with_pending_write_transaction(&doc, || {
                clear(&doc)?;
                add(&doc, "id=newitem Replacement backlog state", false)
            })
        })
        .unwrap();

        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("[#newitem] Replacement backlog state"));
        assert!(!content.contains("[#olditem]"));
        assert!(
            content.contains(&format!(
                "<!-- agent:queue -->\n{queue}<!-- /agent:queue -->"
            )),
            "queue bytes changed during backlog-only transaction:\n{content}"
        );
        assert!(
            content.contains(&format!(
                "<!-- agent:exchange -->\n{exchange}<!-- /agent:exchange -->"
            )),
            "exchange bytes changed during backlog-only transaction:\n{content}"
        );
    }

    #[test]
    fn done_noops_when_item_was_already_archived() {
        let (_tmp, doc) = doc_with_pending_and_archive(
            "- [ ] [#keep1] Keep backlog item\n",
            "- 2026-05-09 [#done1] Already completed\n",
        );
        force_pending(|| done(&doc, "done1"));

        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("- [ ] [#keep1] Keep backlog item"));
        assert!(content.contains("- 2026-05-09 [#done1] Already completed"));
    }

    #[test]
    fn done_noops_when_item_was_already_reaped_to_external_archive() {
        let (tmp, doc) = setup_test_dir();
        fs::create_dir(tmp.path().join(".agent-doc")).unwrap();
        let archive = tmp.path().join("doc.done.md");
        let content = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:pending -->\n",
            "- [ ] [#keep1] Keep backlog item\n",
            "<!-- /agent:pending -->\n\n",
            "<!-- agent:done archive=doc.done.md -->\n",
            "<!-- /agent:done -->\n",
        );
        fs::write(&doc, content).unwrap();
        fs::write(&archive, "- 2026-07-16 [#done1] Already reaped\n").unwrap();

        force_pending(|| done(&doc, "done1"));

        assert_eq!(fs::read_to_string(&doc).unwrap(), content);
        assert_eq!(
            fs::read_to_string(&archive).unwrap(),
            "- 2026-07-16 [#done1] Already reaped\n"
        );
    }

    #[test]
    fn reopen_moves_inline_done_item_to_backlog_and_reactivates_queue() {
        let content = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:queue priority go -->\n",
            "- ~~do [#deadscratchclean]~~\n",
            "- do [#keep1]\n",
            "<!-- /agent:queue -->\n\n",
            "<!-- agent:pending priority queue -->\n",
            "- [ ] [#keep1] Keep backlog item\n",
            "<!-- /agent:pending -->\n\n",
            "<!-- agent:done -->\n",
            "- 2026-07-16 [#deadscratchclean] Clean dead scratch files\n",
            "  preserve proof detail\n",
            "<!-- /agent:done -->\n",
        );
        let (_tmp, doc) = setup_test_dir();
        fs::write(&doc, content).unwrap();

        force_pending(|| reopen(&doc, "#deadscratchclean", true));

        let reopened = fs::read_to_string(&doc).unwrap();
        assert!(
            reopened.contains(
                "<!-- agent:pending priority queue -->\n- [ ] [#deadscratchclean] Clean dead scratch files\n  preserve proof detail\n"
            ),
            "{reopened}"
        );
        assert!(
            reopened.contains("<!-- agent:queue priority go -->\n- do [#deadscratchclean]\n"),
            "{reopened}"
        );
        assert!(!reopened.contains("~~do [#deadscratchclean]~~"));
        let done_body = reopened
            .split("<!-- agent:done -->\n")
            .nth(1)
            .and_then(|rest| rest.split("<!-- /agent:done -->").next())
            .unwrap();
        assert!(!done_body.contains("[#deadscratchclean]"), "{reopened}");
    }

    #[test]
    fn reopen_external_done_item_publishes_archive_and_document_together() {
        let tmp = TempDir::new().unwrap();
        fs::create_dir(tmp.path().join(".agent-doc")).unwrap();
        let doc = tmp.path().join("test.md");
        let archive = tmp.path().join("completed.done.md");
        let content = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:pending -->\n",
            "<!-- /agent:pending -->\n\n",
            "<!-- agent:done archive=completed.done.md -->\n",
            "<!-- /agent:done -->\n",
        );
        fs::write(&doc, content).unwrap();
        fs::write(
            &archive,
            concat!(
                "# Agent Doc Completed Work\n\n",
                "- 2026-07-16 [#deadscratchclean] Clean dead scratch files\n",
            ),
        )
        .unwrap();

        force_pending(|| reopen(&doc, "deadscratchclean", false));

        let reopened = fs::read_to_string(&doc).unwrap();
        assert!(
            reopened.contains("- [ ] [#deadscratchclean] Clean dead scratch files"),
            "{reopened}"
        );
        assert!(
            !fs::read_to_string(&archive)
                .unwrap()
                .contains("[#deadscratchclean]")
        );
    }

    #[test]
    fn done_rejects_item_archived_only_in_removed_pending_done_alias() {
        let content = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:pending -->\n",
            "- [ ] [#keep1] Keep backlog item\n",
            "<!-- /agent:pending -->\n\n",
            "<!-- agent:pending-done -->\n",
            "- 2026-05-09 [#done1] Already completed\n",
            "<!-- /agent:pending-done -->\n"
        );
        let (tmp, doc) = setup_test_dir();
        fs::write(&doc, content).unwrap();
        let err = with_test_effects(|| done(&doc, "done1").unwrap_err());
        assert!(err.to_string().contains("id not found in backlog/icebox"));
        drop(tmp);
    }

    #[test]
    fn edit_canonicalizes_nested_subtask_ids_immediately() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#tmuxcrash] parent task\n");
        force_pending(|| {
            edit(
                &doc,
                "tmuxcrash",
                "parent task\n  - child dependency\n  - child subtask",
            )
        });

        let content = fs::read_to_string(&doc).unwrap();
        let pending = content
            .split("<!-- agent:pending -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:pending -->").next())
            .unwrap();
        let lines: Vec<&str> = pending.lines().collect();
        assert_eq!(lines[0], "- [ ] [#tmuxcrash] parent task");
        assert!(
            lines[1].starts_with("  - [ ] [#tmuxcrash-"),
            "got: {}",
            lines[1]
        );
        assert!(
            lines[2].starts_with("  - [ ] [#tmuxcrash-"),
            "got: {}",
            lines[2]
        );
    }

    #[test]
    fn edit_replaces_existing_nested_subtasks_instead_of_appending() {
        let (_tmp, doc) = doc_with_pending(concat!(
            "- [ ] [#tmuxcrash] parent task\n",
            "  - [ ] [#tmuxcrash-old1] stale child\n",
            "  - [ ] [#tmuxcrash-old2] stale child two\n",
            "- [ ] [#keep1] sibling task\n"
        ));
        force_pending(|| {
            edit(
                &doc,
                "tmuxcrash",
                "parent task\n  - fresh child\n  - fresh child two",
            )
        });

        let content = fs::read_to_string(&doc).unwrap();
        let pending = content
            .split("<!-- agent:pending -->\n")
            .nth(1)
            .and_then(|rest| rest.split("\n<!-- /agent:pending -->").next())
            .unwrap();
        assert!(!pending.contains("stale child"));
        assert!(!pending.contains("stale child two"));
        let child_lines: Vec<&str> = pending
            .lines()
            .filter(|line| line.trim_start().starts_with("- [ ] [#tmuxcrash-"))
            .collect();
        assert_eq!(child_lines.len(), 2, "got: {pending}");
        assert!(pending.contains("\n- [ ] [#keep1] sibling task"));
    }

    #[test]
    fn edit_many_batches_multiple_replacements() {
        let (_tmp, doc) = doc_with_pending(concat!(
            "- [ ] [#first] first old text\n",
            "- [ ] [#second] second old text\n",
            "- [ ] [#third] third untouched\n",
        ));
        force_pending(|| {
            edit_many(
                &doc,
                &[
                    (
                        "first".to_string(),
                        "[operator-verify] first new text".to_string(),
                    ),
                    (
                        "second".to_string(),
                        "[operator-verify] second new text".to_string(),
                    ),
                ],
            )
        });

        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("- [ ] [#first] [operator-verify] first new text"));
        assert!(content.contains("- [ ] [#second] [operator-verify] second new text"));
        assert!(content.contains("- [ ] [#third] third untouched"));
        assert!(!content.contains("first old text"));
        assert!(!content.contains("second old text"));
    }

    #[test]
    fn list_prints_pending_items() {
        let (_tmp, doc) = doc_with_pending("- item one\n- item two");
        with_test_effects(|| list(&doc).unwrap());
        // Just checking it doesn't panic
    }

    #[test]
    fn resolve_gate_flips_typed_items() {
        let (_tmp, doc) = doc_with_pending(
            "- [/release] [#a1b2] Release v1.0\n- [/deploy] [#c3d4] Deploy\n- [/] [#e5f6] Generic",
        );
        force_pending(|| resolve_gate(&doc, "release"));
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("[x]"), "release item should be done");
        assert!(content.contains("[/deploy]"), "deploy should be untouched");
        assert!(content.contains("[/]"), "generic gate should be untouched");
    }

    #[test]
    fn resolve_gate_noop_no_match() {
        let (_tmp, doc) = doc_with_pending("- [/release] [#a1b2] Release");
        with_test_effects(|| resolve_gate(&doc, "deploy").unwrap());
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("[/release]"), "should be unchanged");
    }

    #[test]
    fn set_gate_type_on_gated_item() {
        let (_tmp, doc) = doc_with_pending("- [/] [#a1b2] Release v1.0");
        force_pending(|| set_gate_type(&doc, "a1b2", "release"));
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("[/release]"));
    }

    #[test]
    fn set_gate_type_follows_same_transaction_gate_into_review() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#a1b2] Release v1.0");
        force_pending(|| {
            with_pending_write_transaction(&doc, || {
                gate(&doc, "a1b2")?;
                set_gate_type(&doc, "a1b2", "release")
            })
        });

        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("<!-- agent:review -->"));
        assert!(content.contains("- [/release] [#a1b2] Release v1.0"));
        assert_eq!(content.matches("[#a1b2]").count(), 1);
    }

    /// `#addreadback` (GH #69 §3): a write that returns Ok without becoming
    /// visible to the next read (the retained-delivery shape) must fail loudly
    /// instead of exiting 0 while the item vanishes.
    struct RetainingBacklogCommandEffects;
    static RETAINING_EFFECTS: RetainingBacklogCommandEffects = RetainingBacklogCommandEffects;
    impl crate::BacklogCommandEffects for RetainingBacklogCommandEffects {
        fn current_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            Ok(fs::read_to_string(file)?)
        }
        fn force_disk_document_content(&self, file: &Path, _source: &str) -> Result<String> {
            Ok(fs::read_to_string(file)?)
        }
        fn converge_or_disk_write(&self, _: &Path, _: &str, _: &str, _: &str) -> Result<()> {
            Ok(()) // accepted, retained, never visible
        }
        fn record_document_write_provenance(&self, _file: &Path, _content: &str) {}
    }

    #[test]
    fn add_verified_fails_when_the_write_is_not_visible_to_the_next_read() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#c3d4] Other");
        let err = crate::with_backlog_command_effects(&RETAINING_EFFECTS, || {
            add_verified(&doc, "new tracked item", false)
        })
        .unwrap_err();
        assert!(format!("{err:#}").contains("#addreadback"), "{err:#}");

        with_test_effects(|| add_verified(&doc, "new tracked item", false)).unwrap();
        with_test_effects(|| add_verified(&doc, "new tracked item", false))
            .expect("re-adding a tracked item is a satisfied no-op");
    }

    /// `#backlogupsert` (GH #69 §4): a status change in a collector's text keeps
    /// the SAME item instead of adding a duplicate for the same external key.
    #[test]
    fn upsert_edits_by_stable_key_and_adds_when_absent() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#c3d4] Other");
        let first = force_pending(|| upsert(&doc, "[JIRA:ABC-1]", "needs review"))
            .expect("absent key adds");
        let content = fs::read_to_string(&doc).unwrap();
        assert!(content.contains("[JIRA:ABC-1] needs review"), "{content}");

        let again = force_pending(|| upsert(&doc, "[JIRA:ABC-1]", "[JIRA:ABC-1] approved"));
        assert!(again.is_none(), "existing key edits in place");
        let content = fs::read_to_string(&doc).unwrap();
        assert_eq!(content.matches("[JIRA:ABC-1]").count(), 1, "{content}");
        assert!(
            content.contains(&format!("[#{first}] [JIRA:ABC-1] approved")),
            "{content}"
        );
        assert!(content.contains("[#c3d4] Other"), "{content}");
    }

    /// `#txreceipt` (GH #68 §3): inside a tracked-work envelope a mutation's
    /// success receipt is HELD, not printed, so an envelope that later aborts
    /// (or a validation-only dry run) cannot leave "archived 1 entry" behind.
    #[test]
    fn review_resolve_receipt_is_held_until_the_envelope_publishes() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#c3d4] Other");
        let content = fs::read_to_string(&doc).unwrap();
        fs::write(
            &doc,
            format!(
                "{content}\n## Review\n\n<!-- agent:review -->\n- [/] [#a1b2] Release v1.0\n<!-- /agent:review -->\n"
            ),
        )
        .unwrap();

        let staged = with_test_effects(|| {
            with_pending_write_transaction_dry_run(&doc, || {
                review_resolve(&doc, "a1b2")?;
                Ok(staged_receipts().expect("transaction open"))
            })
        })
        .unwrap();
        assert_eq!(staged.len(), 1, "{staged:?}");
        assert!(
            matches!(&staged[0], Receipt::Stderr(line) if line.contains("review-resolve: archived 1 entry")),
            "{staged:?}"
        );
        assert!(staged_receipts().is_none(), "dry run drops the envelope");
        assert!(
            fs::read_to_string(&doc).unwrap().contains("- [/] [#a1b2]"),
            "dry run must not resolve the item"
        );
    }

    /// `#trackedworkdropped`: an add whose text carries a literal component
    /// marker is refused at input, naming the item, and nothing is written.
    #[test]
    fn add_refuses_item_text_with_literal_component_marker() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#c3d4] Other");
        let before = fs::read_to_string(&doc).unwrap();
        let error = with_test_effects(|| {
            with_force_disk_pending_writes(true, || {
                add(
                    &doc,
                    "Quote the fpe.md line <!-- /agent:run --> here",
                    false,
                )
            })
        })
        .unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains("Quote the fpe.md line"), "{message}");
        assert!(message.contains("`<!-- /agent:run -->`"), "{message}");
        assert_eq!(fs::read_to_string(&doc).unwrap(), before, "nothing written");
    }

    /// `#trackedworkdropped`: the envelope-level gate refuses a mutation that
    /// would break the document's component structure in BOTH passes — the
    /// validation dry run included — so closeout rejects it before the response
    /// cell is published instead of at the publish-time write boundary.
    #[test]
    fn transaction_refuses_envelope_that_breaks_component_structure() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#c3d4] Other");
        let before = fs::read_to_string(&doc).unwrap();
        let breaking = |current: &str| {
            Ok(Some(current.replacen(
                "- [ ] [#c3d4] Other",
                "- [ ] [#c3d4] Other <!-- /agent:run -->",
                1,
            )))
        };
        for dry_run in [true, false] {
            let error = with_test_effects(|| {
                with_force_disk_pending_writes(true, || {
                    let envelope =
                        || apply_document_rewrite(&doc, "test_breaking_rewrite", breaking);
                    if dry_run {
                        with_pending_write_transaction_dry_run(&doc, envelope)
                    } else {
                        with_pending_write_transaction(&doc, envelope)
                    }
                })
            })
            .unwrap_err();
            let message = format!("{error:#}");
            assert!(
                message.contains("would break its component structure"),
                "dry_run={dry_run}: {message}"
            );
            assert!(
                message.contains("line 6: - [ ] [#c3d4] Other <!-- /agent:run -->"),
                "the refusal names the offending line: {message}"
            );
            assert_eq!(fs::read_to_string(&doc).unwrap(), before, "nothing written");
        }

        // A structure-preserving envelope still publishes.
        with_test_effects(|| {
            with_force_disk_pending_writes(true, || {
                with_pending_write_transaction(&doc, || {
                    apply_document_rewrite(&doc, "test_safe_rewrite", |current| {
                        Ok(Some(current.replacen(
                            "- [ ] [#c3d4] Other",
                            "- [ ] [#c3d4] Other `<!-- /agent:run -->`",
                            1,
                        )))
                    })
                })
            })
        })
        .unwrap();
        assert!(
            fs::read_to_string(&doc)
                .unwrap()
                .contains("Other `<!-- /agent:run -->`")
        );
    }

    /// `#gatecollapse` (GH #68 §2): an id live in BOTH backlog and review (the
    /// `preset_item_id_collision` split) is repaired by one `--backlog-gate`:
    /// the stale backlog copy goes, and no second review entry is inserted.
    #[test]
    fn gate_collapses_backlog_and_review_split_onto_review_entry() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#a1b2] Release v1.0\n- [ ] [#c3d4] Other");
        let content = fs::read_to_string(&doc).unwrap();
        fs::write(
            &doc,
            format!(
                "{content}\n## Review\n\n<!-- agent:review -->\n- [/] [#a1b2] Release v1.0\n<!-- /agent:review -->\n"
            ),
        )
        .unwrap();
        assert_eq!(
            agent_doc_element_backlog::backlog::detect_identity_collisions(
                &fs::read_to_string(&doc).unwrap()
            )
            .len(),
            1,
            "fixture must start in the collision shape"
        );

        force_pending(|| gate(&doc, "a1b2"));

        let content = fs::read_to_string(&doc).unwrap();
        assert_eq!(content.matches("[#a1b2]").count(), 1, "{content}");
        assert!(content.contains("- [/] [#a1b2] Release v1.0"), "{content}");
        assert!(content.contains("- [ ] [#c3d4] Other"), "{content}");
        assert!(
            agent_doc_element_backlog::backlog::detect_identity_collisions(&content).is_empty(),
            "{content}"
        );
    }

    #[test]
    fn resolve_gate_scan_finds_across_dirs() {
        let tmp = TempDir::new().unwrap();
        let subdir = tmp.path().join("tasks");
        fs::create_dir_all(&subdir).unwrap();
        let doc1 = subdir.join("doc1.md");
        let doc2 = subdir.join("doc2.md");
        fs::write(&doc1, "---\nagent_doc_session: t1\n---\n\n<!-- agent:pending -->\n- [/release] [#a1b2] First\n<!-- /agent:pending -->\n").unwrap();
        fs::write(&doc2, "---\nagent_doc_session: t2\n---\n\n<!-- agent:pending -->\n- [/release] [#c3d4] Second\n- [/deploy] [#e5f6] Deploy\n<!-- /agent:pending -->\n").unwrap();

        let report = with_test_effects(|| resolve_gate_scan("release", tmp.path()));
        report.ensure_complete("release").unwrap();
        assert_eq!(report.resolved, 2);

        let c1 = fs::read_to_string(&doc1).unwrap();
        assert!(c1.contains("[x]"));
        let c2 = fs::read_to_string(&doc2).unwrap();
        assert!(c2.contains("[x]")); // release resolved
        assert!(c2.contains("[/deploy]")); // deploy untouched
    }

    #[test]
    fn ungate_tasks_adds_one_per_gated_review_item_and_is_idempotent() {
        let (_tmp, doc) = setup_test_dir();
        let content = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:backlog -->\n",
            "- [ ] [#keep1] unrelated open item\n",
            "<!-- /agent:backlog -->\n\n",
            "<!-- agent:review -->\n",
            "- [/] [#rev1] gated review item one\n",
            "- [/] [#rev2] gated review item two\n",
            "<!-- /agent:review -->\n",
        );
        fs::write(&doc, content).unwrap();

        let report = force_pending(|| add_ungate_tasks_for_review(&doc));
        assert_eq!(report.scanned, 2);
        assert_eq!(report.added.len(), 2, "{report:?}");
        assert!(report.skipped.is_empty());

        let after = fs::read_to_string(&doc).unwrap();
        assert!(after.contains("Ungate review item #rev1"), "{after}");
        assert!(after.contains("Ungate review item #rev2"), "{after}");

        // Re-run is idempotent: both already tracked, nothing added.
        let report2 = force_pending(|| add_ungate_tasks_for_review(&doc));
        assert_eq!(report2.scanned, 2);
        assert!(report2.added.is_empty(), "{report2:?}");
        assert_eq!(report2.skipped.len(), 2);
    }

    #[test]
    fn ungate_tasks_noop_when_no_gated_review_items() {
        let (_tmp, doc) = doc_with_pending("- [ ] [#a] open item\n");
        let report = with_test_effects(|| add_ungate_tasks_for_review(&doc).unwrap());
        assert_eq!(report.scanned, 0);
        assert!(report.added.is_empty());
    }

    #[test]
    fn list_review_items_extracts_tags_next_and_filters() {
        let (_tmp, doc) = setup_test_dir();
        let content = concat!(
            "---\nagent_doc_session: test\n---\n\n",
            "<!-- agent:review -->\n",
            "- [/] [#aa11] #foo-tag first item summary. NEXT: do the thing\n",
            "- [/] [#bb22] second item, no next, #bar\n",
            "- [/release] [#cc33] release-gated item\n",
            "<!-- /agent:review -->\n",
        );
        fs::write(&doc, content).unwrap();

        let all =
            with_test_effects(|| list_review_items(&doc, &ReviewListFilter::default()).unwrap());
        assert_eq!(all.len(), 3);

        let aa = all.iter().find(|v| v.id == "aa11").unwrap();
        assert!(aa.tags.contains(&"#foo-tag".to_string()), "{aa:?}");
        assert_eq!(aa.next.as_deref(), Some("do the thing"));

        let bb = all.iter().find(|v| v.id == "bb22").unwrap();
        assert!(bb.next.is_none());
        assert!(bb.tags.contains(&"#bar".to_string()), "{bb:?}");

        // gate-type filter
        let f = ReviewListFilter {
            gate_type: Some("release".into()),
            ..Default::default()
        };
        let rel = with_test_effects(|| list_review_items(&doc, &f).unwrap());
        assert_eq!(rel.len(), 1);
        assert_eq!(rel[0].id, "cc33");

        // has-next filter surfaces the actionable subset
        let f = ReviewListFilter {
            has_next: Some(true),
            ..Default::default()
        };
        let with_next = with_test_effects(|| list_review_items(&doc, &f).unwrap());
        assert_eq!(with_next.len(), 1);
        assert_eq!(with_next[0].id, "aa11");

        // no-next surfaces the stale-to-triage set
        let f = ReviewListFilter {
            has_next: Some(false),
            ..Default::default()
        };
        assert_eq!(
            with_test_effects(|| list_review_items(&doc, &f).unwrap()).len(),
            2
        );

        // tag filter accepts the bare form (without leading `#`)
        let f = ReviewListFilter {
            tag: Some("bar".into()),
            ..Default::default()
        };
        let tagged = with_test_effects(|| list_review_items(&doc, &f).unwrap());
        assert_eq!(tagged.len(), 1);
        assert_eq!(tagged[0].id, "bb22");
    }

    fn doc_with_review(items: &str) -> (TempDir, PathBuf) {
        let content = format!(
            "---\nagent_doc_session: test\n---\n\n<!-- agent:backlog -->\n- [ ] [#keep1] unrelated open item\n<!-- /agent:backlog -->\n\n<!-- agent:review -->\n{items}\n<!-- /agent:review -->\n"
        );
        let (tmp, doc) = setup_test_dir();
        fs::write(&doc, content).unwrap();
        (tmp, doc)
    }

    #[test]
    fn review_remove_deletes_all_entries_sharing_an_id() {
        // #reviewrm: the duplicate `[/] #saevon` shape an interleaved finalize
        // leaves behind clears in one pass, with the unrelated item preserved.
        let (_tmp, doc) = doc_with_review(concat!(
            "- [/] [#saevon] activate early-ack\n",
            "- [/] [#saevon] activate early-ack\n",
            "- [/] [#other] keep me\n",
        ));
        force_pending(|| review_remove(&doc, "saevon"));
        let after = fs::read_to_string(&doc).unwrap();
        assert!(!after.contains("#saevon"), "{after}");
        assert!(after.contains("[#other]"), "{after}");
        assert!(after.contains("[#keep1]"), "{after}");
    }

    #[test]
    fn review_remove_errors_when_id_absent() {
        let (_tmp, doc) = doc_with_review("- [/] [#aa11] only item\n");
        let err = with_test_effects(|| review_remove(&doc, "nope99").unwrap_err());
        assert!(format!("{err:#}").contains("#nope99"), "{err:#}");
        // Document is untouched on a miss.
        let after = fs::read_to_string(&doc).unwrap();
        assert!(after.contains("[#aa11]"), "{after}");
    }

    #[test]
    fn review_resolve_archives_to_done_and_removes_from_review() {
        let (_tmp, doc) = doc_with_review(concat!(
            "- [/] [#aa11] finished work\n",
            "- [/] [#bb22] still open\n",
        ));
        force_pending(|| review_resolve(&doc, "aa11"));
        let after = fs::read_to_string(&doc).unwrap();
        // Removed from review.
        let review_body = find_review_component_in_content(&after)
            .unwrap()
            .unwrap()
            .content(&after)
            .to_string();
        assert!(!review_body.contains("[#aa11]"), "{review_body}");
        assert!(review_body.contains("[#bb22]"), "{review_body}");
        // Archived as done.
        assert!(after.contains("<!-- agent:done -->"), "{after}");
        let done_body = after
            .split("<!-- agent:done -->")
            .nth(1)
            .unwrap_or_default();
        assert!(done_body.contains("[#aa11]"), "{after}");
        assert!(done_body.contains("finished work"), "{after}");
    }

    fn doc_with_backlog_and_review(review_marker: &str, review_items: &str) -> (TempDir, PathBuf) {
        let content = format!(
            "---\nagent_doc_session: test\n---\n\n<!-- agent:backlog -->\n- [ ] [#a1] open\n<!-- /agent:backlog -->\n\n{review_marker}\n{review_items}\n<!-- /agent:review -->\n",
        );
        let (tmp, doc) = setup_test_dir();
        fs::write(&doc, content).unwrap();
        (tmp, doc)
    }

    /// `#reviewpriority`: `priority` is the one editable `agent:review` marker
    /// attribute; `queue` stays refused because review work never auto-populates
    /// `agent:queue`.
    #[test]
    fn review_editable_marker_attrs_accept_priority_only() {
        assert_eq!(
            editable_marker_attrs(backlog::TrackedWorkList::Review),
            &["priority"]
        );
        validate_editable_attr(backlog::TrackedWorkList::Review, "priority").unwrap();
        let err = validate_editable_attr(backlog::TrackedWorkList::Review, "queue")
            .expect_err("queue must not be editable on agent:review");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("not an editable `agent:review` attribute") && msg.contains("priority"),
            "{msg}"
        );
    }

    #[test]
    fn review_set_attr_priority_round_trips_marker_only() {
        let (_tmp, doc) =
            doc_with_backlog_and_review("<!-- agent:review -->", "- [/] [#r1] gated one");
        let before = fs::read_to_string(&doc).unwrap();

        force_pending(|| set_attr(&doc, backlog::TrackedWorkList::Review, "priority", None));
        let after = fs::read_to_string(&doc).unwrap();
        assert!(after.contains("<!-- agent:review priority -->"), "{after}");
        assert!(
            after.contains("<!-- agent:backlog -->\n"),
            "backlog marker must be untouched:\n{after}"
        );
        assert_eq!(
            after.replace("<!-- agent:review priority -->", "<!-- agent:review -->"),
            before,
            "only the review marker may change"
        );

        force_pending(|| unset_attr(&doc, backlog::TrackedWorkList::Review, "priority"));
        assert_eq!(fs::read_to_string(&doc).unwrap(), before);
    }

    #[test]
    fn review_set_attr_refuses_queue_and_priority_values() {
        let (_tmp, doc) =
            doc_with_backlog_and_review("<!-- agent:review -->", "- [/] [#r1] gated one");
        let before = fs::read_to_string(&doc).unwrap();
        let queue = with_test_effects(|| {
            with_force_disk_pending_writes(true, || {
                set_attr(&doc, backlog::TrackedWorkList::Review, "queue", None)
            })
        });
        assert!(queue.is_err(), "queue on agent:review must be refused");
        let valued = with_test_effects(|| {
            with_force_disk_pending_writes(true, || {
                set_attr(
                    &doc,
                    backlog::TrackedWorkList::Review,
                    "priority",
                    Some("2"),
                )
            })
        });
        assert!(
            format!("{:#}", valued.expect_err("priority is a bare flag"))
                .contains("boolean marker attribute")
        );
        assert_eq!(fs::read_to_string(&doc).unwrap(), before);
    }

    /// The own id `--todo-add` assigned to the todo line carrying `action`.
    fn todo_own_id(content: &str, action: &str) -> String {
        let line = content
            .lines()
            .find(|line| {
                line.starts_with("- [ ] [#")
                    && (line.ends_with(action)
                        || line
                            .strip_suffix(')')
                            .and_then(|line| line.rsplit_once(" (source: agent:"))
                            .is_some_and(|(before, _)| before.ends_with(action)))
            })
            .unwrap_or_else(|| panic!("no id-carrying todo line for {action:?}:\n{content}"));
        let parsed = agent_doc_element::todo::parse_todo_line(line).unwrap();
        parsed.own_id.unwrap().to_string()
    }

    #[test]
    fn todo_add_creates_missing_todo_after_review_and_is_idempotent() {
        let (_tmp, doc) = doc_with_review("- [/] [#aa11] gated work\n");
        let before = fs::read_to_string(&doc).unwrap();
        assert!(!before.contains("agent:todo"));

        assert!(force_pending(|| todo_add(
            &doc,
            "Verify [#aa11] in a live pane"
        )));
        let after = fs::read_to_string(&doc).unwrap();
        let id = todo_own_id(&after, "Verify [#aa11] in a live pane");
        // `#todoaddidhijack`: the action cites exactly one open review gate,
        // so the todo links to it by locator under its own minted id; it never
        // takes the gate's id.
        assert_ne!(id, "aa11", "{after}");
        assert!(
            after.contains(&format!(
                "<!-- /agent:review -->\n\n## Todo\n\n<!-- agent:todo priority -->\n- [ ] [#{id}] Verify [#aa11] in a live pane (source: agent:review [#aa11])\n<!-- /agent:todo -->"
            )),
            "{after}"
        );
        // Only the todo section was added; review/backlog are untouched.
        assert!(after.contains("- [/] [#aa11] gated work"), "{after}");
        assert!(after.contains("[#keep1] unrelated open item"), "{after}");

        // Replaying the same action is a no-op.
        assert!(!force_pending(|| todo_add(
            &doc,
            "Verify [#aa11] in a live pane"
        )));
        assert_eq!(fs::read_to_string(&doc).unwrap(), after);
        assert!(
            force_pending(|| todo_unreferenced_ids(
                &doc,
                &["aa11".to_string(), "bb22".to_string()]
            )) == vec!["bb22".to_string()]
        );
    }

    #[test]
    fn todo_add_preserves_existing_operator_items() {
        let (tmp, doc) = setup_test_dir();
        fs::write(
            &doc,
            "---\nagent_doc_session: test\n---\n\n<!-- agent:todo -->\n- [x] Done by operator\nnote line\n- [ ] Open one\n<!-- /agent:todo -->\n",
        )
        .unwrap();
        assert!(force_pending(|| todo_add(
            &doc,
            "Publish draft docs/note.md"
        )));
        let after = fs::read_to_string(&doc).unwrap();
        let id = todo_own_id(&after, "Publish draft docs/note.md");
        assert!(
            after.contains(&format!("<!-- agent:todo -->\n- [x] Done by operator\nnote line\n- [ ] Open one\n- [ ] [#{id}] Publish draft docs/note.md\n<!-- /agent:todo -->")),
            "{after}"
        );
        drop(tmp);
    }

    /// Regression for an operator checklist that said only “Decide …” while
    /// its actual choices lived in a review row. Selecting tracked work by
    /// `id=` must leave a visible component/id locator in the rendered todo.
    #[test]
    fn todo_add_exposes_the_source_of_an_explicitly_linked_decision() {
        let (tmp, doc) = setup_test_dir();
        fs::write(
            &doc,
            concat!(
                "---\nagent_doc_session: test\n---\n\n",
                "<!-- agent:review -->\n",
                "- [/] [#monitor-drift] Choose restore probe or remove stale cron and secret\n",
                "<!-- /agent:review -->\n\n",
                "<!-- agent:todo -->\n",
                "- [ ] [#monitor-drift] Decide the monitor policy\n",
                "<!-- /agent:todo -->\n",
            ),
        )
        .unwrap();

        assert!(force_pending(|| todo_add(
            &doc,
            "id=monitor-drift Decide the monitor policy"
        )));
        let after = fs::read_to_string(&doc).unwrap();
        assert!(
            after.contains(
                "- [ ] [#monitor-drift] Decide the monitor policy (source: agent:review [#monitor-drift])"
            ),
            "{after}"
        );
        drop(tmp);
    }

    #[test]
    fn todo_done_edit_reopen_remove_preserve_operator_items() {
        let (tmp, doc) = setup_test_dir();
        let operator = "<!-- agent:todo -->\nOperator note\n- [x] Done by operator\n- [ ] Open by operator\n<!-- /agent:todo -->\n";
        fs::write(
            &doc,
            format!("---\nagent_doc_session: test\n---\n\n{operator}"),
        )
        .unwrap();
        assert!(force_pending(|| todo_add(&doc, "Rotate the deploy key")));
        let id = todo_own_id(&fs::read_to_string(&doc).unwrap(), "Rotate the deploy key");
        let body = || {
            let content = fs::read_to_string(&doc).unwrap();
            let todo = agent_doc_element::todo::find_todo_component(&content)
                .unwrap()
                .unwrap();
            todo.content(&content).to_string()
        };
        let operator_lines = "Operator note\n- [x] Done by operator\n- [ ] Open by operator\n";

        assert!(force_pending(|| todo_done(&doc, &id)));
        assert_eq!(
            body(),
            format!("{operator_lines}- [x] [#{id}] Rotate the deploy key\n")
        );
        // Idempotent replay.
        assert!(!force_pending(|| todo_done(&doc, &format!("#{id}"))));

        assert!(force_pending(|| todo_edit(
            &doc,
            &id,
            "Rotate the deploy key (rotated Tue)"
        )));
        assert_eq!(
            body(),
            format!("{operator_lines}- [x] [#{id}] Rotate the deploy key (rotated Tue)\n")
        );
        assert!(force_pending(|| todo_reopen(&doc, &id)));
        assert_eq!(
            body(),
            format!("{operator_lines}- [ ] [#{id}] Rotate the deploy key (rotated Tue)\n")
        );
        // An operator item without an id is addressable by its text.
        assert!(force_pending(|| todo_done(&doc, "Open by operator")));
        assert!(body().contains("- [x] Open by operator\n"), "{}", body());

        assert!(force_pending(|| todo_remove(&doc, &id)));
        assert_eq!(
            body(),
            "Operator note\n- [x] Done by operator\n- [x] Open by operator\n"
        );
        let err =
            with_test_effects(|| with_force_disk_pending_writes(true, || todo_remove(&doc, &id)))
                .unwrap_err();
        assert!(
            err.to_string().contains("no agent:todo item matches"),
            "{err}"
        );
        drop(tmp);
    }

    #[test]
    fn todo_open_references_name_items_tied_to_resolved_ids() {
        let (tmp, doc) = setup_test_dir();
        fs::write(
            &doc,
            "---\nagent_doc_session: test\n---\n\n<!-- agent:todo -->\n- [ ] Verify the gate live (#gate1)\n- [x] Done already (#gate1)\n<!-- /agent:todo -->\n",
        )
        .unwrap();
        let refs = force_pending(|| todo_open_references(&doc, &["gate1".to_string()]));
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].selector, "Verify the gate live (#gate1)");
        assert!(force_pending(|| todo_open_references(&doc, &[])).is_empty());
        drop(tmp);
    }
}
