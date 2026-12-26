// Phone side of scripts/first-load-check.py. Not part of the decoder.
import 'dart:convert';
import 'dart:io';
import 'dart:typed_data';

import 'package:agent_doc_first_load/first_load.dart';
import 'package:lazily/lazily.dart';

const phonePeer = 7318349394477057; // 53-bit, like a minted client id

/// Every element's id, character, origin and tombstone, ordered by id.
String graph(TextCrdt crdt) {
  final ops = crdt.deltaSince({})..sort((a, b) => a.id.compareTo(b.id));
  final out = StringBuffer();
  void id(OpId? v) =>
      v == null ? out.write(' -') : out.write(' ${v.counter}.${v.peer}');
  for (final op in ops) {
    out.write(op.ch.runes.single);
    id(op.id);
    id(op.origin);
    id(op.deleted);
    out.writeln();
  }
  return out.toString();
}

void require(bool ok, String what) {
  if (!ok) {
    stderr.writeln('FAIL $what');
    exit(1);
  }
}

void requireRefusal(Uint8List wire, String what) {
  try {
    bootstrapFirstLoad(phonePeer, wire);
  } catch (_) {
    return;
  }
  require(false, 'refusing $what');
}

void main(List<String> args) {
  final dir = args[1];
  String read(String name) {
    final bytes = File('$dir/$name').readAsBytesSync();
    // utf8.decode drops a leading byte order mark, which is a character here.
    final marked = bytes.length > 2 && bytes[0] == 0xEF && bytes[1] == 0xBB;
    return '${marked ? '\uFEFF' : ''}${utf8.decode(bytes)}';
  }

  final wire = File('$dir/wire.bin').readAsBytesSync();
  if (args[0] == 'time') {
    // From received bytes to the text the first screen shows.
    final watch = Stopwatch()..start();
    final crdt = bootstrapFirstLoad(phonePeer, wire);
    var length = crdt.text().length;
    final ms = watch.elapsedMicroseconds / 1000;
    final middle = crdt.len() ~/ 2;
    watch.reset();
    crdt.insert(middle, 'x');
    length += crdt.text().length;
    final keyMs = watch.elapsedMicroseconds / 1000;
    print(jsonEncode({
      'ms': ms,
      'key_ms': keyMs,
      'rss': ProcessInfo.maxRss,
      'length': length,
    }));
    return;
  }
  if (args[0] == 'refuse') {
    final cuts = {for (var i = 0; i < 16; i++) wire.length * i ~/ 16};
    for (final cut in {...cuts, wire.length - 1}) {
      requireRefusal(wire.sublist(0, cut), 'load cut to $cut bytes');
    }
    requireRefusal(Uint8List.fromList(wire)..[0] = 0xFF, 'unknown version');
    return;
  }
  final crdt = bootstrapFirstLoad(phonePeer, wire);
  require(crdt.text() == read('text.txt'), 'bootstrap text');
  require(graph(crdt) == read('graph.txt'), 'bootstrap identity');
  final before = crdt.versionVector();
  // Concurrent with the desktop edits: an insert beside theirs, one inside old
  // text, and deletes that overlap theirs.
  crdt.insertStr(1, 'PHONE😀');
  crdt.insertStr(crdt.len() ~/ 2, ' phone middle ');
  for (var i = 0; i < 5; i++) {
    crdt.delete(20);
  }
  final delta = crdt.deltaSince(before).map((op) => op.toWire()).toList();
  if (args[0] == 'edit') {
    File('$dir/phone.json').writeAsStringSync(jsonEncode(delta));
    return;
  }
  // 'converge': replays the same edits, then receives the desktop's.
  final back = (jsonDecode(read('desktop.json')) as List).map(TextOp.fromWire);
  crdt.applyDelta(back.toList());
  require(crdt.text() == read('merged.txt'), 'converged text');
  require(graph(crdt) == read('merged-graph.txt'), 'converged identity');
}
