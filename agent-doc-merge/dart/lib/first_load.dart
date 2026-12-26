/// Decoder for `agent-doc-merge/src/first_load.rs`, which documents the format.
library;

import 'dart:convert';
import 'dart:math';
import 'dart:typed_data';

import 'package:lazily/lazily.dart';

import 'src/zstd.dart';

const _version = 1;
const _headerLength = 5;

/// Build the phone's replica, owned by [peer], from an encoded first load.
///
/// Throws when [encoded] is cut short, damaged or of another version.
TextCrdt bootstrapFirstLoad(int peer, Uint8List encoded) {
  if (encoded.length < _headerLength) {
    throw const FormatException('first load is cut short');
  }
  if (encoded[0] != _version) {
    throw FormatException('unknown first load version ${encoded[0]}');
  }
  final body = Uint8List.sublistView(encoded, _headerLength);
  if (ByteData.sublistView(encoded).getUint32(1, Endian.little) !=
      _fnv1a(body)) {
    throw const FormatException('first load is damaged');
  }
  final [columns, text] = zstdDecode(body);
  final input = _Columns(columns);
  final peers = input.list(input.next());
  final liveLength = input.next();
  final (inserts, deletes) = input.spans(peers);
  // The last inserts wait for an origin that has not arrived yet.
  final detached = input.next();
  final origins = {
    for (final insert in inserts.skip(inserts.length - detached))
      insert.id: input.origin(peers),
  };

  final runs = _runs(
    inserts,
    deletes,
    _Text(_decodeUtf8(Uint8List.sublistView(text, 0, liveLength))),
    _Text(_decodeUtf8(Uint8List.sublistView(text, liveLength))),
  );
  if (origins.isEmpty) return TextCrdt.fromDocumentOrder(peer, runs);
  final end = runs.indexWhere((run) => origins.containsKey(run.id));
  return TextCrdt.fromDocumentOrder(peer, runs.take(end))
    ..applyDelta([
      for (final run in runs.skip(end)) ..._ops(run, origins[run.id]),
    ]);
}

/// One op per character of a detached [run]. Without an [origin] of its own it
/// continues the insert before it.
Iterable<TextOp> _ops(TextRun run, OpId? origin) sync* {
  final TextRun(:id, :deleted) = run;
  var i = 0;
  for (final rune in run.text.runes) {
    yield TextOp(
      id: OpId(id.counter + i, id.peer),
      ch: String.fromCharCode(rune),
      origin:
          i == 0 && origin != null ? origin : OpId(id.counter + i - 1, id.peer),
      deleted: deleted == null ? null : OpId(deleted.counter + i, deleted.peer),
    );
    i++;
  }
}

/// The document as runs that no edit interrupts and that are live or deleted as
/// a whole.
List<TextRun> _runs(
    List<_Span> inserts, List<_Span> deletes, _Text live, _Text dead) {
  final runs = <TextRun>[];
  // Inserts that have started; each interrupts the one before it.
  final open = <_Span>[];
  var nextInsert = 0, nextDelete = 0, position = 0;
  while (true) {
    if (nextInsert < inserts.length && inserts[nextInsert].start == position) {
      open.add(inserts[nextInsert++]);
    }
    if (open.isEmpty) break;
    final insert = open.last;
    var length = insert.length;
    if (nextInsert < inserts.length) {
      length = min(length, inserts[nextInsert].start - position);
    }
    OpId? deleted;
    if (nextDelete < deletes.length) {
      final delete = deletes[nextDelete];
      if (delete.start > position) {
        length = min(length, delete.start - position);
      } else {
        length = min(length, delete.length);
        deleted = delete.id;
        delete.drop(length);
        if (delete.length == 0) nextDelete++;
      }
    }
    final text = (deleted == null ? live : dead).take(length);
    runs.add(TextRun(insert.id, text, deleted: deleted));
    position += length;
    insert.drop(length);
    if (insert.length == 0) open.removeLast();
  }
  return runs;
}

/// Consecutive ids over consecutive elements of the document.
class _Span {
  _Span(this.start, this.length, this.id);

  int start;
  int length;
  OpId id;

  void drop(int count) {
    start += count;
    length -= count;
    id = OpId(id.counter + count, id.peer);
  }
}

/// Text that is taken from the front, some code points at a time.
class _Text {
  _Text(this.text);

  final String text;
  int at = 0;

  String take(int count) {
    final start = at;
    for (; count > 0; count--) {
      at += text.codeUnitAt(at) & 0xFC00 == 0xD800 ? 2 : 1;
    }
    return text.substring(start, at);
  }
}

/// Reader of LEB128 integers.
class _Columns {
  _Columns(this.bytes);

  final Uint8List bytes;
  int at = 0;

  int next() {
    var value = 0;
    for (var shift = 0;; shift += 7) {
      final byte = bytes[at++];
      value |= (byte & 0x7F) << shift;
      if (byte < 0x80) return value;
    }
  }

  List<int> list(int count) => [for (var i = 0; i < count; i++) next()];

  OpId origin(List<int> peers) {
    final peer = peers[next()];
    return OpId(next(), peer);
  }

  /// Inserts and deletes, each by start.
  (List<_Span>, List<_Span>) spans(List<int> peers) {
    int signed(int value) => value >> 1 ^ -(value & 1);

    final count = next();
    final peerIndexes = list(count);
    final counters = list(count);
    final lengths = list(count);
    final starts = list(count);
    final counterEnds = List.filled(peers.length, 0);
    final startEnds = [0, 0];
    final spans = (<_Span>[], <_Span>[]);
    for (var i = 0; i < count; i++) {
      final peer = peerIndexes[i], length = lengths[i] >> 1;
      final kind = lengths[i] & 1;
      final counter = counterEnds[peer] + signed(counters[i]);
      final start = startEnds[kind] + signed(starts[i]);
      counterEnds[peer] = counter + length;
      startEnds[kind] = start + length;
      (kind == 0 ? spans.$1 : spans.$2)
          .add(_Span(start, length, OpId(counter, peers[peer])));
    }
    spans.$1.sort((a, b) => a.start.compareTo(b.start));
    spans.$2.sort((a, b) => a.start.compareTo(b.start));
    return spans;
  }
}

/// [utf8] drops a leading byte order mark, but here it is a character.
String _decodeUtf8(Uint8List bytes) {
  final text = utf8.decode(bytes);
  final marked = bytes.length >= 3 &&
      bytes[0] == 0xEF &&
      bytes[1] == 0xBB &&
      bytes[2] == 0xBF;
  return marked ? '\uFEFF$text' : text;
}

/// 32-bit FNV-1a.
int _fnv1a(Uint8List bytes) {
  var hash = 0x811C9DC5;
  for (final byte in bytes) {
    hash = (hash ^ byte) * 0x01000193 & 0xFFFFFFFF;
  }
  return hash;
}
