// The regex words of a search in one book on a worker's index ([BookRegex]).
import 'dart:typed_data';

import 'async_search.dart';
import 'book_regex.dart';
import 'index.dart';
import 'models.dart';
import 'session.dart' show LineBatch;

/// Lines of a book whose texts an [AsyncBookRegex] wants. [more]: there may be others.
typedef BookRegexLines = ({int part, Int64List ids, bool more});

/// [BookRegex] on a [SearchWorker]'s index, for a host that searches through the worker's own
/// calls (`SeforimLibrary` does this itself, and gives the filled request:
/// `SeforimLibrary.withBookRegexes`). A book and its notes book searched together
/// ([SearchOptions.oneBook]) are one book here.
///
/// ```dart
/// final regex = await AsyncBookRegex.open(worker, options, cancel: token);
/// if (regex != null) {
///   try {
///     for (var more = true; more;) {
///       final lines = await regex.wanted(1000);
///       more = lines.more;
///       if (lines.ids.isNotEmpty) await regex.addLines(lines, await textsOf(lines.ids));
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
      (o) => o.put(_BookRegexes.open(o.index, options, cancel == 0 ? null : SearchCancelToken.at(cancel)));

  /// The next lines (at most [max]) whose texts are wanted. None when the index's dictionary
  /// answered. The next may be asked for before the texts of these are given.
  Future<BookRegexLines> wanted(int max) => _worker.run(_wanted(_id, max));

  static Object? Function(WorkerObjects) _wanted(int id, int max) => (o) => o.get<_BookRegexes>(id).wanted(max);

  /// [BookRegex.addLines] of [lines]' texts.
  Future<void> addLines(BookRegexLines lines, LineBatch texts) => _worker.run(_add(_id, lines.part, lines.ids, texts));

  static Object? Function(WorkerObjects) _add(int id, int part, Int64List ids, LineBatch texts) => (o) {
        o.get<_BookRegexes>(id).parts[part].addLines(ids, texts);
        return null;
      };

  /// The request to search: a copy of the options given to [open], with what the regexes mean
  /// ([BookRegex.fillTerms]). Its paging, order and context may be changed for further pages,
  /// its words and its scope may not.
  Future<SearchOptions> filled() => _worker.run(_filled(_id));

  static Object? Function(WorkerObjects) _filled(int id) => (o) => o.get<_BookRegexes>(id).filled();

  /// Frees it on the worker (which frees it too when it closes). Idempotent.
  Future<void> close() async {
    if (_closed) return;
    _closed = true;
    await _worker.run<void>(_close(_id));
  }

  static Object? Function(WorkerObjects) _close(int id) => (o) {
        (o.remove(id) as _BookRegexes?)?.close();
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

/// On the worker: a [BookRegex] of the book, and one of its notes book when that is searched
/// with it (the engine takes them for two).
final class _BookRegexes {
  _BookRegexes._(this._options, this.parts);
  final SearchOptions _options;

  /// None: nothing to find out ([BookRegex.open]).
  final List<BookRegex> parts;

  /// The part whose lines are asked for now.
  var _at = 0;

  static _BookRegexes open(SeforimIndex index, SearchOptions options, SearchCancelToken? cancel) {
    final books = options.books;
    final parts = <BookRegex>[];
    void add() {
      if (BookRegex.open(index, options, cancel: cancel) case final regex?) parts.add(regex);
    }

    try {
      switch (options.oneBook) {
        case [final book, final notes]:
          for (final id in [book, notes]) {
            options.books = [id];
            add();
          }
        default:
          add();
      }
    } catch (_) {
      for (final regex in parts) {
        regex.close();
      }
      rethrow;
    } finally {
      options.books = books;
    }
    return _BookRegexes._(options, parts);
  }

  BookRegexLines wanted(int max) {
    while (_at < parts.length) {
      final part = _at;
      final ids = parts[part].wanted(max);
      if (ids.length < max) _at++;
      if (ids.isNotEmpty) return (part: part, ids: Int64List.fromList(ids), more: _at < parts.length);
    }
    return (part: 0, ids: Int64List(0), more: false);
  }

  SearchOptions filled() {
    if (parts.length < 2) {
      for (final regex in parts) {
        regex.fillTerms(_options);
      }
      return _options;
    }
    // what a regex means in the two books together
    final words = _regexWords(_options).toList();
    final terms = [for (final _ in words) <String>{}];
    for (final regex in parts) {
      regex.fillTerms(_options);
      for (final (i, word) in words.indexed) {
        terms[i].addAll(word.regexTerms ?? const []);
      }
    }
    for (final (i, word) in words.indexed) {
      word.regexTerms = terms[i].toList()..sort();
    }
    return _options;
  }

  void close() {
    for (final regex in parts) {
      regex.close();
    }
  }
}
