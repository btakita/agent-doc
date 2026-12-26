//! Encoding of a whole text-CRDT graph for a phone's first load.
//!
//! Separate from [`crate::crdt_sync::encode_update_ops`]: the controller and the
//! editors keep sending and accepting exactly what they do today. The matching
//! Dart decoder is `agent-doc-merge/dart/lib/first_load.dart`. The requirement
//! and the shared check are in `docs/topics/phone-first-load.md`.
//!
//! Elements are laid out in document order, tombstones included. That order and
//! the ids fix every origin, so origins are not sent: an element sorts after its
//! origin and siblings are newest-first, which makes the origin the nearest
//! ancestor-or-self of the preceding element with a smaller id.
//!
//! ```text
//! version, FNV-1a checksum of the rest (u32 LE), zstd(columns), zstd(text)
//! ```
//!
//! `columns` holds LEB128 integers:
//! - peers: count, ids
//! - UTF-8 length of the live text
//! - spans: count, then field by field: peer index, counter, kind and length,
//!   start; by peer and counter
//! - detached origins: count, then the peer index and counter each of the last
//!   `count` inserts by start was typed after
//!
//! A span is an insert or a delete that one peer made in sequence: consecutive
//! ids, over a stretch of the document. An insert that starts inside another
//! interrupts it, and the outer one resumes when the inner one is complete.
//! Counters are relative to the end of the peer's previous span and starts to
//! the end of its previous span of the same kind, so an editing session is
//! mostly zeros and lengths. Detached inserts follow the document; their origin
//! has not arrived yet, so it is sent. `text` is the live characters, then the
//! deleted ones.

use crate::crdt_sync::{opids_from_pairs, validate_text_ops};
use anyhow::{Context, Result, bail, ensure};
use lazily::{OpId, TextOp};
use std::collections::BTreeMap;
use std::ops::Range;

const VERSION: u8 = 1;
const HEADER: usize = 5;
/// Higher levels cost the controller more time than their bytes save at
/// 10 Mbit/s.
const ZSTD_LEVEL: i32 = 7;

/// Encode every op of a replica, in whatever order the caller holds them.
pub fn encode_first_load(ops: &[TextOp]) -> Result<Vec<u8>> {
    let (elements, peer_indexes) = sorted_by_id(ops)?;
    let (order, mut spans, detached) = document_order(ops, &peer_indexes, &elements);

    let mut live = String::with_capacity(ops.len());
    let mut dead = String::new();
    let mut delete: Option<Span> = None;
    let in_order = order.into_iter().flat_map(|range| &elements[range]);
    for (position, element) in in_order.enumerate() {
        if element.has(DELETED)
            && let Some(id) = ops[element.op as usize].deleted
        {
            dead.push(element.ch()?);
            match &mut delete {
                Some(open) if open.start + open.len == position && open.next_is(id) => {
                    open.len += 1;
                }
                _ => spans.extend(delete.replace(Span::new(Kind::Delete, position, 1, id))),
            }
        } else {
            live.push(element.ch()?);
        }
    }
    spans.extend(delete);
    spans.sort_unstable_by_key(|span| (span.id.peer(), span.id.counter()));
    let named = spans.iter().map(|span| &span.id).chain(&detached);
    let mut peers: Vec<u64> = named.map(OpId::peer).collect();
    peers.sort_unstable();
    peers.dedup();
    // Dart orders ids as signed integers.
    ensure!(
        peers.last().is_none_or(|peer| i64::try_from(*peer).is_ok()),
        "peer id is out of range for a first load"
    );

    let mut columns = Vec::new();
    put(&mut columns, peers.len() as u64);
    peers.iter().for_each(|peer| put(&mut columns, *peer));
    put(&mut columns, live.len() as u64);
    put_spans(&mut columns, &spans, &peers);
    put(&mut columns, detached.len() as u64);
    for origin in detached {
        put(&mut columns, index_of(&peers, origin.peer()) as u64);
        put(&mut columns, origin.counter());
    }
    live.push_str(&dead);

    let mut out = vec![VERSION, 0, 0, 0, 0];
    for part in [columns.as_slice(), live.as_bytes()] {
        out.extend(zstd::bulk::compress(part, ZSTD_LEVEL).context("compress first load")?);
    }
    let checksum = fnv1a(&out[HEADER..]);
    out[1..HEADER].copy_from_slice(&checksum.to_le_bytes());
    Ok(out)
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Insert,
    Delete,
}

/// `len` elements from `start` in document order, with ids counting up from `id`.
struct Span {
    kind: Kind,
    start: usize,
    len: usize,
    id: OpId,
}

impl Span {
    fn new(kind: Kind, start: usize, len: usize, id: OpId) -> Self {
        Self {
            kind,
            start,
            len,
            id,
        }
    }

    fn next_is(&self, id: OpId) -> bool {
        id.peer() == self.id.peer() && id.counter() == self.id.counter() + self.len as u64
    }
}

/// What the encoder needs of nearly every op, small enough to sort by value:
/// looking each op up in id order would miss the cache.
#[derive(Clone, Copy)]
struct Element {
    /// Peer index above, counter in the low [`COUNTER_BITS`].
    key: u64,
    /// Index of the op.
    op: u32,
    /// The character and the flags below.
    ch: u32,
}

const COUNTER_BITS: u32 = 48;
/// The origin is the same peer's previous id.
const FOLLOWS: u32 = 1 << 31;
const DELETED: u32 = 1 << 30;

impl Element {
    fn has(&self, flag: u32) -> bool {
        self.ch & flag != 0
    }

    fn ch(&self) -> Result<char> {
        char::from_u32(self.ch & !(FOLLOWS | DELETED)).context("invalid character")
    }
}

const RADIX_BITS: u32 = 8;

/// The ops by peer, then counter, and each peer's place in that sort. A
/// comparison sort would be most of the encoding time.
fn sorted_by_id(ops: &[TextOp]) -> Result<(Vec<Element>, BTreeMap<u64, u64>)> {
    ensure!(
        u32::try_from(ops.len()).is_ok(),
        "too many ops for a first load"
    );
    let mut elements = Vec::with_capacity(ops.len());
    let mut peers = BTreeMap::new();
    let mut last = (0, 0);
    let mut newest = 0;
    for (index, op) in ops.iter().enumerate() {
        validate_text_ops(std::slice::from_ref(op))?;
        let (counter, peer) = (op.id.counter(), op.id.peer());
        if last.0 != peer || peers.is_empty() {
            let index = peers.len() as u64;
            last = (peer, *peers.entry(peer).or_insert(index));
        }
        newest = newest.max(counter);
        let follows = op
            .origin
            .is_some_and(|origin| origin.counter() + 1 == counter && origin.peer() == peer);
        elements.push(Element {
            key: last.1 << COUNTER_BITS | counter,
            op: index as u32,
            ch: u32::from(op.ch)
                | if follows { FOLLOWS } else { 0 }
                | if op.deleted.is_some() { DELETED } else { 0 },
        });
    }
    ensure!(
        newest >> COUNTER_BITS == 0 && peers.len() <= 1 << (u64::BITS - COUNTER_BITS),
        "op ids are out of range for a first load"
    );

    // Skip the bits that are zero in every counter.
    let used = u64::BITS - newest.leading_zeros();
    let bits = used + usize::BITS - peers.len().leading_zeros();
    let compact = |key: u64| key >> COUNTER_BITS << used | key & ((1 << used) - 1);
    let mut spare = elements.clone();
    for shift in (0..bits).step_by(RADIX_BITS as usize) {
        radix_pass(&mut elements, &mut spare, |element| {
            compact(element.key) >> shift
        });
    }
    ensure!(
        elements.windows(2).all(|pair| pair[0].key < pair[1].key),
        "duplicate op id in first load"
    );
    Ok((elements, peers))
}

/// Stable sort of `elements` by the low bits of `digit`.
fn radix_pass(
    elements: &mut Vec<Element>,
    spare: &mut Vec<Element>,
    digit: impl Fn(&Element) -> u64,
) {
    let digit = |element: &Element| digit(element) as usize & ((1 << RADIX_BITS) - 1);
    let mut slots = [0usize; 1 << RADIX_BITS];
    elements
        .iter()
        .for_each(|element| slots[digit(element)] += 1);
    let mut total = 0;
    for slot in &mut slots {
        total += std::mem::replace(slot, total);
    }
    for element in elements.iter() {
        let slot = &mut slots[digit(element)];
        spare[*slot] = *element;
        *slot += 1;
    }
    std::mem::swap(elements, spare);
}

/// Walk the origin tree of `elements`, which are sorted by peer and counter.
///
/// Returns the element ranges in document order, a span for each chain by its
/// start, and the origins of the detached chains at the end of both.
fn document_order(
    ops: &[TextOp],
    peers: &BTreeMap<u64, u64>,
    elements: &[Element],
) -> (Vec<Range<usize>>, Vec<Span>, Vec<OpId>) {
    let mut chains: Vec<Range<usize>> = Vec::new();
    let mut previous = 0;
    for (index, element) in elements.iter().enumerate() {
        match chains.last_mut() {
            Some(chain) if element.has(FOLLOWS) && previous + 1 == element.key => {
                chain.end += 1;
            }
            _ => chains.push(index..index + 1),
        }
        previous = element.key;
    }

    // Every chain by the element it was typed after, then oldest first.
    let op = |element: usize| &ops[elements[element].op as usize];
    let mut children = Vec::new();
    let mut roots = Vec::new();
    for (index, chain) in chains.iter().enumerate() {
        let TextOp { id, origin, .. } = op(chain.start);
        match origin {
            None => roots.push((*id, index)),
            Some(origin) => {
                let parent = peers.get(&origin.peer()).and_then(|peer| {
                    let key = peer << COUNTER_BITS | origin.counter();
                    elements
                        .binary_search_by_key(&key, |element| element.key)
                        .ok()
                });
                if let Some(parent) = parent {
                    children.push((parent, *id, index));
                }
            }
        }
    }
    children.sort_unstable();
    roots.sort_unstable();

    // Depth first, newest sibling first: the oldest is pushed first. An entry is
    // a chain and the element to resume it from.
    let mut stack: Vec<(usize, usize)> = roots
        .iter()
        .map(|(_, index)| (*index, chains[*index].start))
        .collect();
    let mut order = Vec::with_capacity(chains.len() * 2);
    let mut spans = Vec::with_capacity(chains.len());
    let mut visited = vec![false; chains.len()];
    let mut position = 0;
    while let Some((index, start)) = stack.pop() {
        let chain = &chains[index];
        if start == chain.start {
            visited[index] = true;
            spans.push(Span::new(
                Kind::Insert,
                position,
                chain.len(),
                op(chain.start).id,
            ));
        }
        let first = children.partition_point(|(parent, ..)| *parent < start);
        let end = match children.get(first) {
            Some((parent, ..)) if *parent < chain.end => parent + 1,
            _ => chain.end,
        };
        order.push(start..end);
        position += end - start;
        let mut rest = (end < chain.end).then(|| op(end).id);
        for (_, id, child) in children[first..]
            .iter()
            .take_while(|child| child.0 + 1 == end)
        {
            if rest.is_some_and(|rest| rest < *id) {
                rest = None;
                stack.push((index, end));
            }
            stack.push((*child, chains[*child].start));
        }
        if rest.is_some() {
            stack.push((index, end));
        }
    }

    // What the walk did not reach descends from an origin that has not arrived.
    let mut detached = Vec::new();
    for (index, chain) in chains.iter().enumerate() {
        if let Some(origin) = op(chain.start).origin
            && !visited[index]
        {
            detached.push(origin);
            spans.push(Span::new(
                Kind::Insert,
                position,
                chain.len(),
                op(chain.start).id,
            ));
            order.push(chain.clone());
            position += chain.len();
        }
    }
    (order, spans, detached)
}

fn index_of(peers: &[u64], peer: u64) -> usize {
    peers.partition_point(|other| *other < peer)
}

fn put(out: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        out.push(value as u8 | 0x80);
        value >>= 7;
    }
    out.push(value as u8);
}

fn put_signed(out: &mut Vec<u8>, value: i64) {
    put(out, ((value << 1) ^ (value >> 63)) as u64);
}

fn put_spans(out: &mut Vec<u8>, spans: &[Span], peers: &[u64]) {
    put(out, spans.len() as u64);
    spans
        .iter()
        .for_each(|span| put(out, index_of(peers, span.id.peer()) as u64));
    let mut ends = vec![0; peers.len()];
    for span in spans {
        let end = &mut ends[index_of(peers, span.id.peer())];
        put_signed(out, span.id.counter() as i64 - *end);
        *end = span.id.counter() as i64 + span.len as i64;
    }
    spans
        .iter()
        .for_each(|span| put(out, (span.len as u64) << 1 | span.kind as u64));
    let mut ends = [0, 0];
    for span in spans {
        let end = &mut ends[span.kind as usize];
        put_signed(out, span.start as i64 - *end);
        *end = (span.start + span.len) as i64;
    }
}

fn fnv1a(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5, |hash, byte| {
        (hash ^ u32::from(*byte)).wrapping_mul(0x0100_0193)
    })
}

/// Decode an encoded first load. Op order need not match the encoder's input.
pub fn decode_first_load(encoded: &[u8]) -> Result<Vec<TextOp>> {
    let (header, body) = encoded
        .split_at_checked(HEADER)
        .context("first load is cut short")?;
    ensure!(
        header[0] == VERSION,
        "unknown first load version {}",
        header[0]
    );
    ensure!(
        header[1..] == fnv1a(body).to_le_bytes(),
        "first load is damaged"
    );
    let bytes = zstd::stream::decode_all(body).context("decompress first load")?;
    let mut input = bytes.as_slice();

    let peers = (0..take(&mut input)?)
        .map(|_| take(&mut input))
        .collect::<Result<Vec<_>>>()?;
    let live_bytes = take(&mut input)? as usize;
    let [chains, deletes] = take_spans(&mut input, &peers)?;
    let mut origins = Vec::new();
    for _ in 0..take(&mut input)? {
        origins.push((peer(&peers, take(&mut input)?)?, take(&mut input)?));
    }
    let attached = chains
        .len()
        .checked_sub(origins.len())
        .context("too many detached chains")?;
    let (live, dead) = std::str::from_utf8(input)
        .context("first load text")?
        .split_at_checked(live_bytes)
        .context("first load text is cut short")?;

    // Ids in document order, resuming an interrupted chain when the inner ends.
    let mut ids: Vec<(u64, u64)> = Vec::new();
    let mut open: Vec<(u64, u64, usize)> = Vec::new();
    let mut starts = chains.iter().peekable();
    loop {
        while let Some(chain) = starts.next_if(|chain| chain.0 == ids.len()) {
            open.push((chain.2, chain.3, chain.1));
        }
        let Some((peer, counter, left)) = open.last_mut() else {
            break;
        };
        ids.push((*counter, *peer));
        (*counter, *left) = (*counter + 1, *left - 1);
        if *left == 0 {
            open.pop();
        }
    }
    ensure!(starts.next().is_none(), "first load has a gap");

    // The document's origins are the nearest smaller id on the path to the
    // preceding element; a detached chain brings its own.
    let mut origin_of: Vec<Option<(u64, u64)>> = Vec::with_capacity(ids.len());
    let mut path: Vec<(u64, u64)> = Vec::new();
    let document = chains.get(attached).map_or(ids.len(), |chain| chain.0);
    for id in &ids[..document] {
        while path.last().is_some_and(|ancestor| ancestor > id) {
            path.pop();
        }
        origin_of.push(path.last().copied());
        path.push(*id);
    }
    for (chain, origin) in chains[attached..].iter().zip(&origins) {
        origin_of.push(Some((origin.1, origin.0)));
        origin_of.extend(
            ids[chain.0..chain.0 + chain.1 - 1]
                .iter()
                .map(|id| Some(*id)),
        );
    }

    let mut deleted = vec![None; ids.len()];
    for (start, len, peer, counter) in deletes {
        let range = deleted
            .get_mut(start..start + len)
            .context("delete out of range")?;
        for (slot, counter) in range.iter_mut().zip(counter..) {
            *slot = Some((counter, peer));
        }
    }

    let (mut live, mut dead) = (live.chars(), dead.chars());
    let ids = opids_from_pairs(&ids)?;
    let origins = opids_from_pairs(&origin_of.iter().flatten().copied().collect::<Vec<_>>())?;
    let deletes = opids_from_pairs(&deleted.iter().flatten().copied().collect::<Vec<_>>())?;
    let (mut origins, mut deletes) = (origins.into_iter(), deletes.into_iter());
    let mut ops = Vec::with_capacity(ids.len());
    for ((id, origin), deleted) in ids.into_iter().zip(origin_of).zip(deleted) {
        let ch = if deleted.is_some() {
            dead.next()
        } else {
            live.next()
        };
        ops.push(TextOp {
            id,
            ch: ch.context("first load text is cut short")?,
            origin: origin.and_then(|_| origins.next()),
            deleted: deleted.and_then(|_| deletes.next()),
        });
    }
    validate_text_ops(&ops)?;
    Ok(ops)
}

fn take(input: &mut &[u8]) -> Result<u64> {
    let mut value = 0;
    for shift in (0..64).step_by(7) {
        let (byte, rest) = input.split_first().context("first load is cut short")?;
        *input = rest;
        value |= u64::from(byte & 0x7F) << shift;
        if *byte < 0x80 {
            return Ok(value);
        }
    }
    bail!("first load integer is too long")
}

fn peer(peers: &[u64], index: u64) -> Result<u64> {
    peers
        .get(index as usize)
        .copied()
        .context("unknown peer in first load")
}

fn signed(value: u64) -> i64 {
    (value >> 1) as i64 ^ -((value & 1) as i64)
}

/// Start, length, and the peer and counter of the first id.
type Fields = (usize, usize, u64, u64);

/// Inserts and deletes, each by start.
fn take_spans(input: &mut &[u8], peers: &[u64]) -> Result<[Vec<Fields>; 2]> {
    let count = take(input)? as usize;
    ensure!(count <= input.len(), "first load is cut short");
    let mut column = || (0..count).map(|_| take(input)).collect::<Result<Vec<_>>>();
    let (indexes, counters, lens, starts) = (column()?, column()?, column()?, column()?);
    let mut counter_ends = vec![0i64; peers.len()];
    let mut start_ends = [0i64; 2];
    let mut spans = [Vec::new(), Vec::new()];
    for i in 0..count {
        let peer_id = peer(peers, indexes[i])?;
        let (kind, len) = ((lens[i] & 1) as usize, (lens[i] >> 1) as i64);
        let counter = counter_ends[indexes[i] as usize] + signed(counters[i]);
        let start = start_ends[kind] + signed(starts[i]);
        ensure!(
            len > 0 && counter >= 0 && start >= 0,
            "invalid span in first load"
        );
        counter_ends[indexes[i] as usize] = counter + len;
        start_ends[kind] = start + len;
        spans[kind].push((start as usize, len as usize, peer_id, counter as u64));
    }
    spans.iter_mut().for_each(|spans| spans.sort_unstable());
    Ok(spans)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crdt_sync::{ReplicaState, decode_update_ops};

    /// Three replicas insert, type and delete at pseudo-random places.
    fn history() -> Vec<TextOp> {
        let mut seed = 0x5eed_u64;
        let mut below = |limit: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed as usize % limit
        };
        let base = ReplicaState::from_text(9_007_199_254_740_991, "naïve 日本語 👩‍💻 text\n");
        let replicas =
            [1, 2, 3].map(|peer| ReplicaState::from_encoded(peer, &base.encode_state()).unwrap());
        for _ in 0..60 {
            let editor = &replicas[below(3)];
            let len = editor.text().chars().count();
            let at = below(len + 1);
            let delete = below(4).min(len - at) as u32;
            editor.apply_local_edit(at as u32, delete, &"añ😀b"[..[0, 1, 3, 7][below(4)]]);
            let (from, to) = (below(3), below(3));
            let update = replicas[from].diff(&replicas[to].state_vector()).unwrap();
            replicas[to].apply_update(&update).unwrap();
        }
        for other in &replicas[1..] {
            let update = other.diff(&replicas[0].state_vector()).unwrap();
            replicas[0].apply_update(&update).unwrap();
        }
        decode_update_ops(&replicas[0].encode_state()).unwrap()
    }

    fn by_id(mut ops: Vec<TextOp>) -> Vec<TextOp> {
        ops.sort_by_key(|op| op.id);
        ops
    }

    #[test]
    fn first_load_round_trips_concurrent_history() {
        let ops = by_id(history());
        assert!(ops.iter().any(|op| op.deleted.is_some()));
        let encoded = encode_first_load(&ops).unwrap();
        assert_eq!(by_id(decode_first_load(&encoded).unwrap()), ops);

        let reversed: Vec<TextOp> = ops.into_iter().rev().collect();
        assert_eq!(encode_first_load(&reversed).unwrap(), encoded);
        assert!(
            decode_first_load(&encode_first_load(&[]).unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn first_load_keeps_text_whose_origin_is_in_flight() {
        let mut ops = by_id(history());
        let mut index = 0;
        ops.retain(|_| {
            index += 1;
            index % 7 != 0
        });
        let encoded = encode_first_load(&ops).unwrap();
        assert_eq!(by_id(decode_first_load(&encoded).unwrap()), ops);
    }

    #[test]
    fn first_load_refuses_damage() {
        let encoded = encode_first_load(&history()).unwrap();
        for at in 0..encoded.len() {
            assert!(decode_first_load(&encoded[..at]).is_err(), "cut to {at}");
            let mut flipped = encoded.clone();
            flipped[at] ^= 1;
            assert!(decode_first_load(&flipped).is_err(), "flipped {at}");
        }
    }
}
