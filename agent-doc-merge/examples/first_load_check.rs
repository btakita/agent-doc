//! Controller side of `scripts/first-load-check.py`.
//!
//! `prepare <case> <dir> [text-file]` builds a replica and writes its first
//! load; `merge <dir>` applies the phone's edits beside concurrent desktop ones.

use agent_doc_merge::crdt_sync::{ReplicaState, decode_update_ops};
use agent_doc_merge::first_load::{decode_first_load, encode_first_load};
use anyhow::{Context, Result, bail, ensure};
use lazily::{OpId, TextOp};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;
use std::time::Instant;

/// 53-bit ids, the range the controller mints replica ids from.
const PEERS: [u64; 4] = [
    1,
    4_213_907_551_206_113,
    8_840_127_766_120_455,
    6_029_481_113_875_902,
];

struct Rng(u64);

impl Rng {
    fn below(&mut self, limit: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % limit.max(1) as u64) as usize
    }
}

fn synthetic_text(chars: usize) -> String {
    const WORDS: [&str; 24] = [
        "queue",
        "editor",
        "phone",
        "the",
        "a",
        "replica",
        "load",
        "first",
        "naïve",
        "converge",
        "日本語",
        "👩‍💻",
        "session",
        "of",
        "and",
        "to",
        "document",
        "→",
        "controller",
        "is",
        "in",
        "edit",
        "bytes",
        "text",
    ];
    let mut rng = Rng(0x5eed);
    let mut text = String::from("\u{feff}---\ntitle: synthetic\n---\n");
    let mut count = text.chars().count();
    while count < chars {
        let word = WORDS[rng.below(WORDS.len())];
        let end = match rng.below(40) {
            0 => ".\n\n## ",
            1 => "\n- [ ] ",
            2..=4 => ", ",
            _ => " ",
        };
        text.push_str(word);
        text.push_str(end);
        count += word.chars().count() + end.chars().count();
    }
    text
}

/// Four replicas edit concurrently and exchange deltas, leaving tombstones.
fn with_history(text: &str, rounds: usize) -> Result<ReplicaState> {
    let source: Vec<char> = text.chars().collect();
    let seed = ReplicaState::from_text(PEERS[0], text);
    let encoded = seed.encode_state();
    let mut replicas = vec![seed];
    for peer in &PEERS[1..] {
        replicas.push(ReplicaState::from_encoded(*peer, &encoded)?);
    }
    let mut rng = Rng(0x1234_5678_9abc);
    for _ in 0..rounds {
        let mut updates = Vec::new();
        for replica in &replicas {
            let before = replica.state_vector();
            let mut cursor = rng.below(replica.text().chars().count());
            for _ in 0..10 {
                let length = replica.text().chars().count();
                cursor = cursor.min(length);
                let delete = rng.below(30).min(length - cursor);
                let size = if rng.below(20) == 0 {
                    600
                } else {
                    rng.below(25)
                };
                let start = rng.below(source.len().saturating_sub(size));
                let insert: String = source[start..].iter().take(size).collect();
                replica.apply_local_edit(cursor as u32, delete as u32, &insert);
                cursor += insert.chars().count();
            }
            updates.push(replica.diff(&before)?);
        }
        for (target, replica) in replicas.iter().enumerate() {
            for (origin, update) in updates.iter().enumerate() {
                if origin != target {
                    replica.apply_update(update)?;
                }
            }
        }
    }
    let text = replicas[0].text();
    ensure!(
        replicas.iter().all(|replica| replica.text() == text),
        "generated history did not converge"
    );
    Ok(replicas.swap_remove(0))
}

/// Two replicas type a character at a time and backspace, as a person does.
fn with_keystrokes(text: &str) -> Result<ReplicaState> {
    let near = ReplicaState::from_text(PEERS[0], text);
    let far = ReplicaState::from_encoded(PEERS[1], &near.encode_state())?;
    let mut rng = Rng(0xbead);
    for _ in 0..40 {
        let mut updates = Vec::new();
        for replica in [&near, &far] {
            let before = replica.state_vector();
            let mut cursor = 100 + rng.below(text.chars().count() / 2);
            for _ in 0..100 {
                if rng.below(12) == 0 {
                    for _ in 0..1 + rng.below(20) {
                        cursor -= 1;
                        replica.apply_local_edit(cursor as u32, 1, "");
                        // Flush: a relayed keystroke is not coalesced with the next.
                        replica.diff(&before)?;
                    }
                }
                let typed = char::from(b'a' + rng.below(26) as u8);
                replica.apply_local_edit(cursor as u32, 0, &typed.to_string());
                replica.diff(&before)?;
                cursor += 1;
            }
            updates.push(replica.diff(&before)?);
        }
        near.apply_update(&updates[1])?;
        far.apply_update(&updates[0])?;
    }
    ensure!(near.text() == far.text(), "keystrokes did not converge");
    Ok(near)
}

/// A replica holding text whose origin is still in flight, and the late update.
fn with_late_origin(text: &str) -> Result<(ReplicaState, Vec<u8>)> {
    let replica = with_history(text, 3)?;
    let author = ReplicaState::from_encoded(PEERS[1] + 1, &replica.encode_state())?;
    let before = author.state_vector();
    author.apply_local_edit(50, 0, "in flight ");
    let late = author.diff(&before)?;
    let between = author.state_vector();
    author.apply_local_edit(60, 0, "arrived");
    replica.apply_update(&author.diff(&between)?)?;
    Ok((replica, late))
}

fn ops(replica: &ReplicaState) -> Result<Vec<TextOp>> {
    decode_update_ops(&replica.encode_state())
}

fn graph(mut ops: Vec<TextOp>) -> Result<String> {
    fn id(out: &mut String, id: Option<OpId>) -> std::fmt::Result {
        match id {
            Some(id) => write!(out, " {}.{}", id.counter(), id.peer()),
            None => write!(out, " -"),
        }
    }
    ops.sort_by_key(|op| op.id);
    let mut out = String::new();
    for op in &ops {
        write!(out, "{}", op.ch as u32)?;
        id(&mut out, Some(op.id))?;
        id(&mut out, op.origin)?;
        id(&mut out, op.deleted)?;
        writeln!(out)?;
    }
    Ok(out)
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let arg = |index: usize| args.get(index).context("missing argument");
    match arg(0)?.as_str() {
        "prepare" => {
            let dir = Path::new(arg(2)?);
            let text = match args.get(3) {
                Some(path) => fs::read_to_string(path)?,
                None => synthetic_text(60_000),
            };
            let mut late = b"[]".to_vec();
            let replica = match arg(1)?.as_str() {
                "single" => {
                    let replica = ReplicaState::from_text(PEERS[0], &text);
                    replica.apply_local_edit(0, 1, "Zé😀");
                    replica
                }
                "history" => with_history(&text, text.chars().count() / 3_000)?,
                "keystrokes" => with_keystrokes(&text)?,
                "late-origin" => {
                    let (replica, update) = with_late_origin(&text)?;
                    late = update;
                    replica
                }
                other => bail!("unknown case {other}"),
            };
            fs::write(dir.join("late.bin"), late)?;
            let ops = ops(&replica)?;
            let wire = encode_first_load(&ops)?;
            let mut encode_ms = Vec::new();
            for _ in 0..5 {
                let started = Instant::now();
                encode_first_load(&ops)?;
                encode_ms.push(started.elapsed().as_micros() as f64 / 1000.0);
            }
            encode_ms.sort_unstable_by(f64::total_cmp);
            let expected = graph(ops.clone())?;
            ensure!(
                graph(decode_first_load(&wire)?)? == expected,
                "Rust round trip changed the graph"
            );
            fs::write(dir.join("state.bin"), replica.encode_state())?;
            fs::write(dir.join("text.txt"), replica.text())?;
            fs::write(dir.join("graph.txt"), expected)?;
            fs::write(dir.join("wire.bin"), &wire)?;
            let report = serde_json::json!({
                "bytes": wire.len(),
                "current_state_bytes": replica.encode_state().len(),
                "json_bytes": serde_json::to_vec(&ops)?.len(),
                "ops": ops.len(),
                "tombstones": ops.iter().filter(|op| op.deleted.is_some()).count(),
                "encode_ms": encode_ms[2],
            });
            println!("{report}");
        }
        "merge" => {
            let dir = Path::new(arg(1)?);
            let replica = ReplicaState::from_encoded(PEERS[0], &fs::read(dir.join("state.bin"))?)?;
            let before = replica.state_vector();
            replica.apply_local_edit(1, 0, "DESK");
            replica.apply_local_edit(22, 6, "");
            let mut desktop = decode_update_ops(&replica.diff(&before)?)?;
            // The late update reaches both sides after the first load.
            let late = fs::read(dir.join("late.bin"))?;
            replica.apply_update(&late)?;
            desktop.extend(decode_update_ops(&late)?);
            fs::write(dir.join("desktop.json"), serde_json::to_vec(&desktop)?)?;
            let phone = fs::read(dir.join("phone.json"))?;
            replica.apply_update_verified(&phone)?;
            replica.apply_update_verified(&phone)?;
            fs::write(dir.join("merged.txt"), replica.text())?;
            fs::write(dir.join("merged-graph.txt"), graph(ops(&replica)?)?)?;
        }
        other => bail!("unknown command {other}"),
    }
    Ok(())
}
