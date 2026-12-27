// The regex words of a search in one book on a worker's index ([BookRegex]).
import 'dart:typed_data';

import 'async_search.dart';
import 'book_regex.dart';
import 'index.dart';
import 'models.dart';
import 'session.dart' show LineBatch;

/// Lines of a book whose texts an [AsyncBookRegex] wants. [more]: there may be others.
typedef BookRegexLines = ({Int64List ids, bool more});

/// [BookRegex] on a [SearchWorker]'s index, for a host that searches through the worker's own
/// calls (`SeforimLibrary` does this itself, and gives the filled request:
/// `SeforimLibrary.withBookRegexes`).
///
/// ```dart
/// final regex = await AsyncBookRegex.open(worker, options, cancel: token);
/// if (regex != null) {
///   try {
///     for (var more = true; more;) {
///       final lines = await regex.wanted(1000);
///       more = lines.more;
///       if (lines.ids.isNotEmpty) await regex.addLines(lines.ids, await textsOf(lines.ids));
///     }
///     options = await regex.filled();
///   } finally {
///     await regex.close();
///   }
/// }
/// final session = await worker.searchStreaming(options, cancel: token);
/// ```
final class AsyncBookRegex {
  AsyncBookRegex._(this._worker, this._id, this._cancel);
  final SearchWorker _worker;
  final int _id;
  // Keeps the cancel token alive as long as this.
  // ignore: unused_field
  final SearchCancelToken? _cancel;
  var _closed = false;

  /// Whether [options] may hold a regex word in one book; else [open] gives null and asks
  /// the worker nothing.
  static bool isFor(SearchOptions options) =>
      options.lineRegex == null &&
      _regexWords(options).isNotEmpty &&
      (options.positionRanges != null || options.oneBook != null);

  /// Null when [isFor] is false. [options] is read before this returns its Future, and never
  /// changed. [cancel] stops every call but [close] ([SearchCancelledException]).
  static Future<AsyncBookRegex?> open(SearchWorker worker, SearchOptions options, {SearchCancelToken? cancel}) async {
    if (!isFor(options)) return null;
    final id = await worker.run<int>(_open(options, cancel?.address ?? 0));
    return AsyncBookRegex._(worker, id, cancel);
  }

  // (static: their closures hold nothing but their arguments)
  static Object? Function(WorkerObjects) _open(SearchOptions options, int cancel) =>
      (o) => o.put(_Opened(
          options, BookRegex.open(o.index, options, cancel: cancel == 0 ? null : SearchCancelToken.at(cancel))));

  /// The next lines (at most [max]) whose texts are wanted. None when the index's dictionary
  /// answered. The next may be asked for before the texts of these are given.
  Future<BookRegexLines> wanted(int max) => _worker.run(_wanted(_id, max));

  static Object? Function(WorkerObjects) _wanted(int id, int max) => (o) {
        final ids = o.get<_Opened>(id).regex?.wanted(max) ?? const <int>[];
        return (ids: Int64List.fromList(ids), more: ids.isNotEmpty && ids.length >= max);
      };

  /// [BookRegex.addLines].
  Future<void> addLines(Int64List ids, LineBatch texts) => _worker.run(_add(_id, ids, texts));

  static Object? Function(WorkerObjects) _add(int id, Int64List ids, LineBatch texts) => (o) {
        o.get<_Opened>(id).regex!.addLines(ids, texts);
        return null;
      };

  /// The request to search: a copy of the options given to [open], with what the regexes mean
  /// ([BookRegex.fillTerms]). Its paging, order and context may be changed for further pages,
  /// its words and its scope may not.
  Future<SearchOptions> filled() => _worker.run(_filled(_id));

  static Object? Function(WorkerObjects) _filled(int id) => (o) {
        final opened = o.get<_Opened>(id);
        opened.regex?.fillTerms(opened.options);
        return opened.options;
      };

  /// Frees it on the worker (which frees it too when it closes). Idempotent.
  Future<void> close() async {
    if (_closed) return;
    _closed = true;
    await _worker.run<void>(_close(_id));
  }

  static Object? Function(WorkerObjects) _close(int id) => (o) {
        (o.remove(id) as _Opened?)?.close();
        return null;
      };
}

/// The regex words of [options], alternatives and phrases included.
Iterable<WordSpec> _regexWords(SearchOptions options) sync* {
  Iterable<WordSpec> of(WordSpec word) sync* {
    if (word.regex != null) yield word;
    yield* word.alternatives.whereType<WordSpec>().expand(of);
  }

  yield* options.terms.expand(of);
  for (final phrase in [...options.phraseAlternatives, ...?options.exclude?.phraseAlternatives]) {
    yield* phrase.terms.expand(of);
  }
}

/// On the worker: the copy of the options, and what is to be found out for them (null: nothing).
final class _Opened {
  _Opened(this.options, this.regex);
  final SearchOptions options;
  final BookRegex? regex;

  void close() => regex?.close();
}
