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
/// over two lines, the next one (-1: none). [given]: the texts the caller holds
/// (user lines; null: no text). [textParts]: library lines are laid out with their notes, as the
/// index has them ([otzariaNoteLayout]).
typedef LineCheck = ({Int64List lines, Int64List? next, Map<int, String?> given, bool textParts});

/// The texts of [check] read through [source], in one block of UTF-8. A line
/// becomes a Dart string only when the source has no bytes for it
/// ([LineBytesSource]), or when it has footnotes or markers to lay out: the
/// layout leaves every other line as it is ([otzariaNoteParts]). A line
/// without a text (or an unreadable one) is empty, a next line null.
Future<LineBatch> readLines(SeforimDataSource source, LineCheck check) async {
  final (:lines, :next, :given, :textParts) = check;
  final asText = <int>{}, real = <int>{};
  for (final id in lines.followedBy(next ?? const <int>[])) {
    if (id != -1 && !given.containsKey(id)) (isVirtualId(id) ? asText : real).add(id);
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
      final text = bytes == null ? texts[id] : _string(bytes);
      if (text != null) read[id] = utf8.encode(otzariaNoteLayout(text, notes[id]));
    }
  }
  final none = Uint8List(0);
  Uint8List? of(int id) {
    if (read[id] case final bytes?) return bytes;
    final text = given[id] ?? texts[id];
    return text == null ? null : read[id] = utf8.encode(text);
  }

  return LineBatch([for (final id in lines) of(id) ?? none], next == null ? null : [for (final id in next) of(id)]);
}

/// The string of [bytes], a U+FEFF at their start kept (the source took off the
/// one that is no text; the decoder would drop one more).
String _string(Uint8List bytes) {
  final text = utf8.decode(bytes);
  return bytes.length >= 3 && bytes[0] == 0xEF && bytes[1] == 0xBB && bytes[2] == 0xBF ? '\uFEFF$text' : text;
}

/// Adds [ids] to the lines [source] could not decode
/// ([SeforimSqlDb.unreadableLineIds]); a source of the host's own has none.
void recordUnreadable(SeforimDataSource source, Int64List ids) {
  if (source is SeforimSqlDb) source.unreadableLineIds.addAll(ids);
  if (source is CompositeSeforimDataSource) source.addUnreadable(ids);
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

/// The isolates that read lines' texts, each through a data source of its own:
/// one set per library, at most [most], shared by the searches that [open] it.
/// They end with the last of those searches; the next one starts new ones.
final class LineReaders {
  /// [unreadable]: gets the lines a reader could not decode, as its data source
  /// records them.
  LineReaders(this._opener, this._unreadable);
  final SeforimDataSourceOpener _opener;
  final void Function(Int64List ids) _unreadable;
  final _open = <LineReads>{};
  _Running? _running;
  var _opened = 0;

  /// Completes when the readers ended before now have closed their data sources.
  var _ended = Future<void>.value();

  /// One processor is left to the caller; more than four gain little (the
  /// caller puts the hits in their groups, and the engine checks the batches,
  /// one after the other).
  static final int most = (Platform.numberOfProcessors - 1).clamp(1, 4);

  /// The readers for one search or grouping, until its [LineReads.close].
  LineReads open() {
    final reads = LineReads._(this, _running ??= _Running(this), _opened++);
    _open.add(reads);
    return reads;
  }

  /// Ends every use; completes when no reader has a data source open.
  Future<void> close() async {
    await Future.wait([for (final r in _open.toList()) r.close()]);
    await _ended;
  }
}

/// The readers of [LineReaders] while a search uses them.
final class _Running {
  _Running(this._all);
  final LineReaders _all;
  final _readers = <Future<_Reader>>[];
  var _started = false, ready = false, turn = 0;
  (Object, StackTrace)? failed;

  /// Reader [r], started when there is work for it: after those of before
  /// ended, so there are never more than [LineReaders.most].
  Future<_Reader> reader(int r) {
    while (_readers.length <= r) {
      final before = _all._ended;
      _readers.add(before.then((_) => _Reader.spawn(_all._opener, _all._unreadable))..ignore());
    }
    return _readers[r];
  }

  /// Starts them all, each data source opened: [ready] from then on, or
  /// [failed].
  void start() {
    if (_started) return;
    _started = true;
    Future.wait([for (var r = 0; r < LineReaders.most; r++) reader(r).then((x) => x.ask(-1, true))]).then<void>((_) {
      ready = true;
    }, onError: (Object e, StackTrace st) {
      failed = (e, st);
    }).ignore();
  }

  Future<void> close() => Future.wait([
        for (final r in _readers) r.then((r) => r.close(), onError: (_) {}),
      ]);
}

/// One search's use of the [LineReaders]. For keys a reader starts when there
/// are lines for it, and opens its data source with its first library line; for
/// checks all of them start at [start]. [close] when the grouping or the search
/// ends.
final class LineReads {
  LineReads._(this._all, this._running, this._id);
  final LineReaders _all;
  final _Running _running;
  final int _id;
  final _underway = <Future<Object>>{};
  Future<void>? _closing;

  /// Starts every reader, its data source opened: [ready] from then on.
  void start() => _running.start();

  /// Whether the readers [start] started take work now. Throws the error of one
  /// that could not open its data source.
  bool get ready {
    if (_running.failed case (final e, final st)) Error.throwWithStackTrace(e, st);
    return _running.ready;
  }

  /// [readLines] on the next reader in turn.
  Future<LineBatch> lines(LineCheck check) => _ask(_running.turn++ % LineReaders.most, check);

  /// The key of each of these library lines (0: no text, or too short), in
  /// their order. Shared out so that no reader gets less than one read.
  Future<List<Int64List>> ofLines(Int64List ids) {
    final parts = (ids.length / _linesPerRead).ceil().clamp(1, LineReaders.most);
    final size = (ids.length / parts).ceil();
    return Future.wait([
      for (var p = 0; p < parts; p++)
        _ask<Int64List>(p, Int64List.sublistView(ids, min(p * size, ids.length), min((p + 1) * size, ids.length))),
    ]);
  }

  /// The key of each of these texts (null: 0).
  Future<Int64List> ofTexts(List<String?> texts) => _ask(0, texts);

  Future<T> _ask<T>(int reader, Object job) async {
    if (_closing != null) throw StateError('the reads of line texts are closed');
    final work = _running.reader(reader).then((r) => r.ask(_id, job));
    _underway.add(work);
    try {
      final answer = await work;
      if (_closing != null) throw StateError('the reads of line texts are closed');
      return answer as T;
    } finally {
      _underway.remove(work);
    }
  }

  /// Ends its reads, one underway at its next [_linesPerRead] lines (those
  /// waiting behind it never start), and the readers when no other search uses
  /// them; completes when nothing of it runs.
  Future<void> close() => _closing ??= _close();

  Future<void> _close() {
    _all._open.remove(this);
    if (!_all._open.any((r) => identical(r._running, _running))) {
      _all._running = null;
      return _all._ended = Future.wait([_all._ended, _running.close()]);
    }
    if (_underway.isNotEmpty) {
      for (final r in _running._readers) {
        r.then((r) => r.end(_id), onError: (_) {});
      }
    }
    return Future.wait([for (final w in _underway) w.then<void>((_) {}, onError: (_) {})]);
  }
}

final class _Reader {
  _Reader._(this._send, this._ended);
  final SendPort _send;
  final Completer<void> _ended;
  final _asked = Queue<Completer<Object>>();

  static Future<_Reader> spawn(SeforimDataSourceOpener open, void Function(Int64List ids) unreadable) async {
    final receive = ReceivePort();
    final ready = Completer<SendPort>(), ended = Completer<void>();
    _Reader? reader;
    receive.listen((m) {
      switch (m) {
        case SendPort():
          ready.complete(m);
        case (unreadable: final Int64List ids):
          unreadable(ids);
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
        default: // the answer: keys, a [LineBatch], true, or false (its search ended)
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

  /// [job] for the search [reads].
  Future<Object> ask(int reads, Object job) {
    if (_ended.isCompleted) return Future.error(StateError('the reader of line texts ended'));
    final c = Completer<Object>()..future.ignore();
    _asked.add(c);
    _send.send((reads, job));
    return c.future;
  }

  /// Ends the jobs of the search [reads].
  void end(int reads) => _send.send(reads);

  Future<void> close() {
    _send.send(null);
    return _ended.future;
  }
}

/// A reader's isolate: line ids or texts in, their keys out; a [LineCheck] in,
/// its [LineBatch] out; true (open the data source) in and out; or the error;
/// false for a job of a search that ended (a number in). Before the answer, the
/// lines it could not decode. In the order asked; null ends it.
void _read((SendPort, SeforimDataSourceOpener) args) {
  final (out, open) = args;
  final jobs = ReceivePort();
  SeforimDataSource? source;
  var closed = false;
  final ended = <int>{};
  var last = Future<void>.value();

  Future<Int64List> keys(int reads, Object job) async {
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
    for (var from = 0; from < at.length && !closed && !ended.contains(reads); from += _linesPerRead) {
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

  Future<Object> answer(int reads, Object job) async {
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
        return keys(reads, job);
    }
  }

  /// Tells the lines the data source could not decode since the last time.
  void tellUnreadable() {
    final db = source;
    final ids = switch (db) {
      SeforimSqlDb() => db.unreadableLineIds,
      CompositeSeforimDataSource() => db.unreadableLineIds,
      _ => const <int>{},
    };
    if (ids.isEmpty) return;
    out.send((unreadable: Int64List.fromList([...ids])));
    if (db is SeforimSqlDb) db.clearUnreadable();
    if (db is CompositeSeforimDataSource) db.clearUnreadable();
  }

  jobs.listen((message) {
    if (message is int) {
      ended.add(message);
      return;
    }
    if (message == null) closed = true;
    last = last.then((_) async {
      if (message == null) {
        try {
          source?.close();
        } finally {
          Isolate.exit();
        }
      }
      // a turn of the event loop: a close sent behind the jobs is seen
      if (!closed) await Future<void>.delayed(Duration.zero);
      if (closed) return;
      final (reads, job) = message as (int, Object);
      try {
        final value = ended.contains(reads) ? false : await answer(reads, job);
        tellUnreadable();
        out.send(value);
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
