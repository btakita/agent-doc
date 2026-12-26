/// Zstandard decompression (RFC 8878) in plain Dart: neither Dart nor Flutter
/// ships a decoder.
///
/// Covers what `zstd::bulk::compress` emits: frames that state their content
/// size and use no dictionary. Frame checksums are skipped, not verified.
library;

import 'dart:typed_data';

/// Bytes past the end that word-sized reads and copies may touch.
const _slack = 16;

/// Decompress the concatenated frames in [input].
List<Uint8List> zstdDecode(Uint8List input) {
  final padded = Uint8List(input.length + _slack)..setAll(0, input);
  final contents = <Uint8List>[];
  for (var at = 0; at < input.length;) {
    final frame = _Frame(padded, at, input.length);
    contents.add(frame.decode());
    at = frame.at;
  }
  return contents;
}

Never _corrupt(String what) => throw FormatException('zstd: $what');

class _Frame {
  _Frame(this.src, this.at, this.end) : data = ByteData.sublistView(src);

  final Uint8List src;
  final ByteData data;
  final int end;
  int at;

  late final Uint8List out;
  late final ByteData outData;
  int size = 0;

  // Carried from block to block.
  _Huffman? huffman;
  final tables = List<_Fse?>.filled(3, null);
  int offset1 = 1, offset2 = 4, offset3 = 8;

  Uint8List literals = Uint8List(0);
  int literalCount = 0;

  Uint8List decode() {
    if (data.getUint32(at, Endian.little) != 0xFD2FB528) _corrupt('magic');
    final descriptor = src[at + 4];
    at += 5;
    final singleSegment = descriptor & 0x20 != 0;
    if (descriptor & 3 != 0) _corrupt('dictionary');
    if (!singleSegment) at++; // window size
    final int contentSize;
    switch (descriptor >> 6) {
      case 0 when singleSegment:
        contentSize = src[at];
        at += 1;
      case 1:
        contentSize = data.getUint16(at, Endian.little) + 256;
        at += 2;
      case 2:
        contentSize = data.getUint32(at, Endian.little);
        at += 4;
      default:
        _corrupt('content size');
    }
    out = Uint8List(contentSize + _slack);
    outData = ByteData.sublistView(out);

    for (var last = false; !last;) {
      final header = data.getUint32(at, Endian.little) & 0xFFFFFF;
      at += 3;
      last = header & 1 != 0;
      final length = header >> 3;
      final type = header >> 1 & 3;
      if (at + (type == 1 ? 1 : length) > end) _corrupt('block is cut short');
      switch (type) {
        case 0:
          out.setRange(size, size += length, src, at);
          at += length;
        case 1:
          out.fillRange(size, size += length, src[at++]);
        case 2:
          _sequences(_literals(at), at + length);
          at += length;
        default:
          _corrupt('block type');
      }
    }
    if (size != contentSize) _corrupt('content size');
    if (descriptor & 4 != 0) at += 4;
    return Uint8List.sublistView(out, 0, size);
  }

  /// Fill [literals] and return where the sequences start.
  int _literals(int p) {
    final header = data.getUint64(p, Endian.little);
    final type = header & 3, format = header >> 2 & 3;
    if (type < 2) {
      final (bytes, count) = switch (format) {
        1 => (2, header >> 4 & 0xFFF),
        3 => (3, header >> 4 & 0xFFFFF),
        _ => (1, header >> 3 & 0x1F),
      };
      p += bytes;
      literals = Uint8List(count + _slack);
      literalCount = count;
      if (type == 1) {
        literals.fillRange(0, count, src[p]);
        return p + 1;
      }
      literals.setRange(0, count, src, p);
      return p + count;
    }

    final (bytes, bits) = switch (format) {
      2 => (4, 14),
      3 => (5, 18),
      _ => (3, 10),
    };
    final mask = (1 << bits) - 1;
    final count = header >> 4 & mask;
    p += bytes;
    final next = p + (header >> 4 + bits & mask);
    literals = Uint8List(count + _slack);
    literalCount = count;
    if (type == 2) {
      final (tree, treeEnd) = _Huffman.read(this, p);
      huffman = tree;
      p = treeEnd;
    }
    final tree = huffman ?? _corrupt('missing Huffman table');
    if (format == 0) {
      tree.decode(data, p, next, literals, 0, count);
      return next;
    }
    final quarter = count + 3 >> 2;
    var start = p + 6;
    for (var i = 0; i < 4; i++) {
      final stop =
          i == 3 ? next : start + data.getUint16(p + 2 * i, Endian.little);
      final to = i == 3 ? count : quarter * (i + 1);
      tree.decode(data, start, stop, literals, quarter * i, to);
      start = stop;
    }
    return next;
  }

  void _sequences(int p, int blockEnd) {
    var count = src[p++];
    if (count == 255) {
      count = data.getUint16(p, Endian.little) + 0x7F00;
      p += 2;
    } else if (count >= 128) {
      count = (count - 128 << 8) + src[p++];
    }
    final literals = this.literals;
    var literal = 0;
    if (count > 0) {
      final modes = src[p++];
      for (var kind = 0; kind < 3; kind++) {
        switch (modes >> 6 - 2 * kind & 3) {
          case 0:
            tables[kind] = _Fse.predefined[kind];
          case 1:
            tables[kind] = _Fse.constant(kind, src[p++]);
          case 2:
            final (table, end) = _Fse.read(data, p, kind);
            tables[kind] = table;
            p = end;
        }
      }
      final lengths = tables[0] ?? _corrupt('missing table');
      final offsets = tables[1] ?? _corrupt('missing table');
      final matches = tables[2] ?? _corrupt('missing table');

      final bits = _Bits(data, p, blockEnd);
      var lengthState = bits.read(lengths.log);
      var offsetState = bits.read(offsets.log);
      var matchState = bits.read(matches.log);
      final out = this.out, outData = this.outData;
      final literalData = ByteData.sublistView(literals);
      final limit = out.length - _slack;
      var size = this.size;
      for (var i = 1; i <= count; i++) {
        final lengthEntry = lengths.entries[lengthState];
        final offsetEntry = offsets.entries[offsetState];
        final matchEntry = matches.entries[matchState];
        final code = (offsetEntry >> 32) + bits.read(offsetEntry & 0xFF);
        final match = (matchEntry >> 32) + bits.read(matchEntry & 0xFF);
        final length = (lengthEntry >> 32) + bits.read(lengthEntry & 0xFF);
        if (i < count) {
          lengthState = bits.nextState(lengthEntry);
          matchState = bits.nextState(matchEntry);
          offsetState = bits.nextState(offsetEntry);
        }

        // Codes 1 to 3 repeat a recent offset, shifted by one after no literals.
        final recent = code > 3 ? 4 : (length == 0 ? code + 1 : code);
        final offset = switch (recent) {
          1 => offset1,
          2 => offset2,
          3 => offset3,
          _ => code > 3 ? code - 3 : offset1 - 1,
        };
        if (recent > 2) offset3 = offset2;
        if (recent > 1) offset2 = offset1;
        offset1 = offset;

        final matchAt = size + length;
        if (literal + length > literalCount ||
            matchAt + match > limit ||
            offset > matchAt ||
            offset <= 0) {
          _corrupt('sequence');
        }
        // Whole words: the slack absorbs what is written past the end.
        for (var j = 0; j < length; j += 8) {
          outData.setUint64(size + j,
              literalData.getUint64(literal + j, Endian.little), Endian.little);
        }
        literal += length;
        size = matchAt + match;
        final from = matchAt - offset;
        if (offset >= 8) {
          for (var j = 0; j < match; j += 8) {
            outData.setUint64(matchAt + j,
                outData.getUint64(from + j, Endian.little), Endian.little);
          }
        } else {
          for (var j = 0; j < match; j++) {
            out[matchAt + j] = out[from + j];
          }
        }
      }
      if (bits.left != 0) _corrupt('sequence bits');
      this.size = size;
    }
    out.setRange(size, size += literalCount - literal, literals, literal);
  }
}

/// Bits read from the end of a byte range towards its start.
class _Bits {
  /// The highest set bit of the last byte marks where the data ends.
  _Bits(this.data, this.start, int end)
      : left = (end - start - 1) * 8 + data.getUint8(end - 1).bitLength - 1 {
    if (left < 0) _corrupt('bit stream');
  }

  final ByteData data;
  final int start;
  int left;

  /// Up to 56 bits.
  @pragma('vm:prefer-inline')
  int read(int count) {
    left -= count;
    return data.getUint64(start + (left >> 3), Endian.little) >>> (left & 7) &
        (1 << count) - 1;
  }

  @pragma('vm:prefer-inline')
  int nextState(int entry) => (entry >> 16 & 0xFFFF) + read(entry >> 8 & 0xFF);
}

class _Huffman {
  _Huffman(this.log, this.entries);

  /// Length of the longest code.
  final int log;

  /// Symbol << 8 | code length, by the next [log] bits.
  final Uint16List entries;

  /// Read a description at [p]. Returns the table and where it ends.
  static (_Huffman, int) read(_Frame frame, int p) {
    final src = frame.src;
    final header = src[p++];
    final weights = Uint8List(256);
    var count = 0;
    final int end;
    if (header >= 128) {
      count = header - 127;
      end = p + (count + 1 >> 1);
      for (var i = 0; i < count; i++) {
        final pair = src[p + (i >> 1)];
        weights[i] = i.isEven ? pair >> 4 : pair & 15;
      }
    } else {
      end = p + header;
      final (table, start) = _Fse.read(frame.data, p, _Fse.weights);
      final bits = _Bits(frame.data, start, end);
      // Two states take turns until one needs bits that are not there.
      var state = bits.read(table.log), other = bits.read(table.log);
      while (true) {
        if (count > 253) _corrupt('Huffman weights');
        final entry = table.entries[state];
        weights[count++] = entry >> 32;
        if (entry >> 8 & 0xFF > bits.left) {
          weights[count++] = table.entries[other] >> 32;
          break;
        }
        state = other;
        other = bits.nextState(entry);
      }
    }

    // The last weight is implied: the codes fill a power of two.
    var total = 0;
    for (final weight in weights) {
      if (weight > 0) total += 1 << weight - 1;
    }
    final log = total.bitLength;
    final rest = (1 << log) - total;
    if (total == 0 || log > 11 || rest & rest - 1 != 0) {
      _corrupt('Huffman weights');
    }
    weights[count++] = rest.bitLength;

    final entries = Uint16List(1 << log);
    var at = 0;
    for (var weight = 1; weight <= log; weight++) {
      for (var symbol = 0; symbol < count; symbol++) {
        if (weights[symbol] != weight) continue;
        entries.fillRange(
            at, at += 1 << weight - 1, symbol << 8 | log + 1 - weight);
      }
    }
    return (_Huffman(log, entries), end);
  }

  /// Decode the stream in [start]..[end] into [out], [from]..[to].
  void decode(
      ByteData data, int start, int end, Uint8List out, int from, int to) {
    final entries = this.entries;
    final mask = (1 << log) - 1;
    // Position of the next [log] bits. It ends below zero: the bytes before
    // [start] exist, and their bits do not change which code is found.
    var at = _Bits(data, start, end).left - log;
    var i = from;
    // Four codes fit in one read.
    for (; i + 4 <= to && at >= 48; i += 4) {
      final low = at - 45 & ~7;
      final word = data.getUint64(start + (low >> 3), Endian.little);
      at -= low;
      final a = entries[word >>> at & mask];
      at -= a & 0xFF;
      final b = entries[word >>> at & mask];
      at -= b & 0xFF;
      final c = entries[word >>> at & mask];
      at -= c & 0xFF;
      final d = entries[word >>> at & mask];
      at += low - (d & 0xFF);
      out[i] = a >> 8;
      out[i + 1] = b >> 8;
      out[i + 2] = c >> 8;
      out[i + 3] = d >> 8;
    }
    for (; i < to; i++) {
      final word = data.getUint32(start + (at >> 3), Endian.little);
      final entry = entries[word >> (at & 7) & mask];
      out[i] = entry >> 8;
      at -= entry & 0xFF;
    }
    if (at != -log) _corrupt('Huffman stream');
  }
}

/// A finite state entropy table.
class _Fse {
  _Fse(this.log, this.entries);

  final int log;

  /// By state: value << 32 | next state base << 16 | bits to add to it << 8 |
  /// extra bits to add to the value.
  final Int64List entries;

  /// Kinds: literal lengths, offsets, match lengths, Huffman weights.
  static const weights = 3;

  static final predefined = [
    _Fse._build(0, 6, const [
      4, 3, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 2, 1, 1, 1, 2, 2, //
      2, 2, 2, 2, 2, 2, 2, 3, 2, 1, 1, 1, 1, 1, -1, -1, -1, -1,
    ]),
    _Fse._build(1, 5, const [
      1, 1, 1, 1, 1, 1, 2, 2, 2, 1, 1, 1, 1, 1, 1, //
      1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1,
    ]),
    _Fse._build(2, 6, const [
      1, 4, 3, 2, 2, 2, 2, 2, 2, 1, 1, 1, 1, 1, 1, 1, 1, 1, //
      1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, //
      1, 1, 1, 1, 1, 1, 1, 1, 1, 1, -1, -1, -1, -1, -1, -1, -1,
    ]),
  ];

  _Fse.constant(int kind, int symbol)
      : this(0, Int64List(1)..[0] = _value(kind, symbol));

  /// Read a description at [p]. Returns the table and where it ends.
  static (_Fse, int) read(ByteData data, int p, int kind) {
    var bit = p * 8;
    int peek(int count) =>
        data.getUint32(bit >> 3, Endian.little) >> (bit & 7) & (1 << count) - 1;
    final log = peek(4) + 5;
    bit += 4;
    if (log > 9) _corrupt('table log');
    final counts = <int>[];
    var left = 1 << log;
    while (left > 0) {
      // A value is 0 to left + 1. The lowest ones take one bit less.
      final width = (left + 1).bitLength;
      final half = 1 << width - 1;
      final short = 2 * half - 2 - left;
      var value = peek(width);
      if (value & half - 1 < short) {
        value &= half - 1;
        bit--;
      } else if (value >= half) {
        value -= short;
      }
      bit += width;
      counts.add(value - 1);
      left -= (value - 1).abs();
      if (value == 1) {
        for (var more = 3; more == 3;) {
          more = peek(2);
          bit += 2;
          counts.addAll(Iterable.generate(more, (_) => 0));
        }
      }
      if (left < 0 || counts.length > 256) _corrupt('table');
    }
    return (_Fse._build(kind, log, counts), bit + 7 >> 3);
  }

  factory _Fse._build(int kind, int log, List<int> counts) {
    final size = 1 << log;
    final symbols = Uint8List(size);
    // Symbols rarer than one state sit at the end; the rest are spread out.
    var high = size;
    for (var symbol = 0; symbol < counts.length; symbol++) {
      if (counts[symbol] < 0) symbols[--high] = symbol;
    }
    final step = (size >> 1) + (size >> 3) + 3;
    var at = 0;
    for (var symbol = 0; symbol < counts.length; symbol++) {
      for (var i = 0; i < counts[symbol]; i++) {
        symbols[at] = symbol;
        do {
          at = at + step & size - 1;
        } while (at >= high);
      }
    }
    final ranks = [for (final count in counts) count.abs()];
    final entries = Int64List(size);
    for (var state = 0; state < size; state++) {
      final symbol = symbols[state];
      final rank = ranks[symbol]++;
      final bits = log + 1 - rank.bitLength;
      entries[state] =
          _value(kind, symbol) | (rank << bits) - size << 16 | bits << 8;
    }
    return _Fse(log, entries);
  }

  /// What a symbol stands for: value << 32 | extra bits.
  static int _value(int kind, int symbol) {
    switch (kind) {
      case 0 when symbol < 16:
        return symbol << 32;
      case 0 when symbol < 36:
        return _lengthValues[symbol - 16] << 32 | _lengthBits[symbol - 16];
      case 1 when symbol < 31:
        return 1 << symbol + 32 | symbol;
      case 2 when symbol < 32:
        return symbol + 3 << 32;
      case 2 when symbol < 53:
        return _matchValues[symbol - 32] << 32 | _matchBits[symbol - 32];
      case weights:
        return symbol << 32;
      default:
        _corrupt('symbol');
    }
  }

  static const _lengthValues = [
    16, 18, 20, 22, 24, 28, 32, 40, 48, 64, 128, 256, 512, 1024, 2048, //
    4096, 8192, 16384, 32768, 65536,
  ];
  static const _lengthBits = [
    1, 1, 1, 1, 2, 2, 3, 3, 4, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, //
  ];
  static const _matchValues = [
    35, 37, 39, 41, 43, 47, 51, 59, 67, 83, 99, 131, 259, 515, 1027, //
    2051, 4099, 8195, 16387, 32771, 65539,
  ];
  static const _matchBits = [
    1, 1, 1, 1, 2, 2, 3, 3, 4, 4, 5, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, //
  ];
}
