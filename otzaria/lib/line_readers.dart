/// Lines' texts read off the calling isolate: for the hits the texts decide
/// (a [LineBatch] for the engine's check) and for identical-text grouping (only
/// their keys, [lineDedupHash]); used by library.dart only.
library;

import 'dart:async';
import 'dart:collection';
import 'dart:convert';
import 'dart:io';
import 'dart:isolate';
import 'dart:math';
import 'dart:typed_data';

import 'composite_source.dart';
import 'data_source.dart';
import 'note_ids.dart' show isVirtualId;
import 'note_layout.dart';
import 'seforim_sql_db.dart';
import 'session.dart' show LineBatch;
import 'user_documents.dart';

/// The most lines a reader reads between two looks at whether it is closed.
const int _linesPerRead = 1024;

/// The hits whose texts the engine checks next: each hit's line and, for a hit
/// over two lines, the next one. [given]: the texts the caller holds (user
/// lines). [textParts]: library lines are laid out with their notes, as the
/// index has them ([otzariaNoteLayout]).
typedef LineCheck = ({Int64List lines, List<int?>? next, Map<int, String> given, bool textParts});

/// The texts of [check] read through [source], in one block of UTF-8. A line
/// becomes a Dart string only when the source has no bytes for it
/// ([LineBytesSource]), or when it has footnotes or markers to lay out: the
/// layout leaves every other line as it is ([otzariaNoteParts]). A line
/// without a text (or an unreadable one) is empty.
Future<LineBatch> readLines(SeforimDataSource source, LineCheck check) async {
  final (:lines, :next, :given, :textParts) = check;
  final asText = <int>{}, real = <int>{};
  for (final id in lines.followedBy(next?.nonNulls ?? const <int>[])) {
    if (!given.containsKey(id)) (isVirtualId(id) ? asText : real).add(id);
  }
  final read = <int, Uint8List>{};
  if (source is LineBytesSource) {
    // a row whose bytes are not well-formed joins the lines read as strings
    read.addAll(await (source as LineBytesSource).lineBytes(real.toList(), asText));
  } else {
    asText.addAll(real);
  }
  final texts = asText.isEmpty ? const <int, String>{} : await source.lineTexts(asText);
  if (textParts) {
    final notes = source.hasNotes ? await (source as LineNotesSource).lineNoteRows(real) : const <int, List<LineNote>>{};
    for (final id in real) {
      final bytes = read[id];
      if (bytes != null && !notes.containsKey(id) && !_namesFootnotes(bytes)) continue;
      final text = bytes == null ? texts[id] : utf8.decode(bytes);
      if (text != null) read[id] = utf8.encode(otzariaNoteLayout(text, notes[id]));
    }
  }
  final none = Uint8List(0);
  Uint8List of(int id) => read[id] ??= switch (given[id] ?? texts[id]) { final text? => utf8.encode(text), null => none };
  return LineBatch([for (final id in lines) of(id)], next == null ? null : [for (final id in next) id == null ? null : of(id)]);
}

/// Whether the line [html] has the word `footnote` (ASCII case-insensitive):
/// without it no element is a marker or a body ([footnoteRanges]).
bool _namesFootnotes(Uint8List html) {
  const word = [0x66, 0x6F, 0x6F, 0x74, 0x6E, 0x6F, 0x74, 0x65];
  final last = html.length - word.length;
  next:
  for (var i = 0; i <= last; i++) {
    for (var k = 0; k < word.length; k++) {
      if (html[i + k] | 0x20 != word[k]) continue next;
    }
    return true;
  }
  return false;
}

/// The isolates that read lines' texts, each through a data source of its own.
/// For keys a reader starts when there are lines for it, and opens its data
/// source with its first library line; for checks all of them start at
/// [start]. [close] when the grouping or the search ends: nothing stays open
/// after it.
final class LineReaders {
  LineReaders(this._open);
  final SeforimDataSourceOpener _open;
  final _readers = <Future<_Reader>>[];
  Future<void>? _closing;

  /// One processor is left to the caller; more than four gain little (the
  /// caller puts the hits in their groups, and the engine checks the batches,
  /// one after the other).
  static final int most = (Platform.numberOfProcessors - 1).clamp(1, 4);

  var _ready = false;
  (Object, StackTrace)? _failed;
  var _turn = 0;

  /// Starts every reader, its data source opened: [ready] from then on.
  void start() {
    Future.wait([for (var r = 0; r < most; r++) _ask<bool>(r, true)]).then<void>((_) {
      _ready = true;
    }, onError: (Object e, StackTrace st) {
      _failed = (e, st);
    }).ignore();
  }

  /// Whether the readers [start] started take work now. Throws the error of one
  /// that could not open its data source.
  bool get ready {
    if (_failed case (final e, final st)) Error.throwWithStackTrace(e, st);
    return _ready;
  }

  /// [readLines] on the next reader in turn.
  Future<LineBatch> lines(LineCheck check) => _ask(_turn++ % most, check);

  /// The key of each of these library lines (0: no text, or too short), in
  /// their order. Shared out so that no reader gets less than one read.
  Future<List<Int64List>> ofLines(Int64List ids) {
    final parts = (ids.length / _linesPerRead).ceil().clamp(1, most);
    final size = (ids.length / parts).ceil();
    return Future.wait([
      for (var p = 0; p < parts; p++)
        _ask<Int64List>(p, Int64List.sublistView(ids, min(p * size, ids.length), min((p + 1) * size, ids.length))),
    ]);
  }

  /// The key of each of these texts (null: 0).
  Future<Int64List> ofTexts(List<String?> texts) => _ask(0, texts);

  Future<T> _ask<T>(int reader, Object job) async {
    if (_closing != null) throw StateError('the readers of line texts are closed');
    if (reader == _readers.length) _readers.add(_Reader.spawn(_open)..ignore());
    return await (await _readers[reader]).ask(job) as T;
  }

  /// Ends the readers, a read underway at its next [_linesPerRead] lines (the
  /// reads waiting behind it never start); completes when their data sources
  /// are closed.
  Future<void> close() => _closing ??= Future.wait([
        for (final r in _readers) r.then((r) => r.close(), onError: (_) {}),
      ]);
}

final class _Reader {
  _Reader._(this._send, this._ended);
  final SendPort _send;
  final Completer<void> _ended;
  final _asked = Queue<Completer<Object>>();

  static Future<_Reader> spawn(SeforimDataSourceOpener open) async {
    final receive = ReceivePort();
    final ready = Completer<SendPort>(), ended = Completer<void>();
    _Reader? reader;
    receive.listen((m) {
      switch (m) {
        case SendPort():
          ready.complete(m);
        case (final Object e, final StackTrace st):
          reader?._asked.removeFirst().completeError(e, st);
        case null: // the isolate ended (onExit)
          receive.close();
          final e = StateError('the reader of line texts ended');
          if (!ready.isCompleted) ready.completeError(e);
          for (final c in reader?._asked ?? const <Completer<Object>>[]) {
            c.completeError(e);
          }
          ended.complete();
        default: // the answer: keys, a [LineBatch] or true
          reader?._asked.removeFirst().complete(m!);
      }
    });
    try {
      await Isolate.spawn(_read, (receive.sendPort, open), debugName: 'otzaria_search texts', onExit: receive.sendPort);
      return reader = _Reader._(await ready.future, ended);
    } catch (_) {
      receive.close();
      rethrow;
    }
  }

  Future<Object> ask(Object job) {
    if (_ended.isCompleted) return Future.error(StateError('the reader of line texts ended'));
    final c = Completer<Object>()..future.ignore();
    _asked.add(c);
    _send.send(job);
    return c.future;
  }

  Future<void> close() {
    _send.send(null);
    return _ended.future;
  }
}

/// A reader's isolate: line ids or texts in, their keys out; a [LineCheck] in,
/// its [LineBatch] out; true (open the data source) in and out; or the error.
/// In the order asked; null ends it.
void _read((SendPort, SeforimDataSourceOpener) args) {
  final (out, open) = args;
  final jobs = ReceivePort();
  SeforimDataSource? source;
  var closed = false;
  var last = Future<void>.value();

  Future<Int64List> keys(Object? job) async {
    if (job is List<String?>) {
      return Int64List.fromList([for (final t in job) t == null ? 0 : lineDedupHash(t)]);
    }
    final ids = job as Int64List;
    final keys = Int64List(ids.length);
    final db = source ??= open();
    // in the order the lines are stored, whatever the hits' order
    final at = List.generate(ids.length, (i) => i, growable: false);
    for (var i = 1; i < ids.length; i++) {
      if (ids[i] < ids[i - 1]) {
        at.sort((a, b) => ids[a].compareTo(ids[b]));
        break;
      }
    }
    for (var from = 0; from < at.length && !closed; from += _linesPerRead) {
      final part = at.sublist(from, min(from + _linesPerRead, at.length));
      final texts = await db.lineTexts([for (final i in part) ids[i]]);
      for (final i in part) {
        if (texts[ids[i]] case final text?) keys[i] = lineDedupHash(text);
      }
      // a turn of the event loop: a close is seen
      await Future<void>.delayed(Duration.zero);
    }
    return keys;
  }

  Future<Object> answer(Object? job) async {
    switch (job) {
      case true:
        final db = source ??= open();
        // the lines come in reading order, each read once: no page cache of a
        // connection's size per reader
        if (db is SeforimSqlDb) db.leanScan(true);
        if (db is CompositeSeforimDataSource) db.leanScan(true);
        return true;
      case final LineCheck check:
        return readLines(source!, check);
      default:
        return keys(job);
    }
  }

  jobs.listen((job) {
    if (job == null) closed = true;
    last = last.then((_) async {
      if (job == null) {
        try {
          source?.close();
        } finally {
          Isolate.exit();
        }
      }
      // a turn of the event loop: a close sent behind the jobs is seen
      if (!closed) await Future<void>.delayed(Duration.zero);
      if (closed) return;
      try {
        out.send(await answer(job));
      } catch (e, st) {
        try {
          out.send((e, st));
        } catch (_) {
          out.send((RemoteError('$e', '$st'), st)); // an error that crosses no isolate
        }
      }
    });
  });
  out.send(jobs.sendPort);
}
