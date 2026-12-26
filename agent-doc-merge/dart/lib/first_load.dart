/// Decoder for `agent-doc-merge/src/first_load.rs`.
library;

import 'dart:convert';
import 'dart:typed_data';

import 'package:lazily/lazily.dart';

/// Build the phone's replica, owned by [peer], from an encoded first load.
TextCrdt bootstrapFirstLoad(int peer, Uint8List encoded) {
  final crdt = TextCrdt(peer);
  crdt.applyDelta((jsonDecode(utf8.decode(encoded)) as List)
      .map(TextOp.fromWire)
      .toList());
  return crdt;
}
