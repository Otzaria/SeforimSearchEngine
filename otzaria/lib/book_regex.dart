// The regex words of a search in one book, found from the book's own lines
// (se_book_regex_*).
import 'dart:convert';
import 'dart:ffi';

import 'package:ffi/ffi.dart';

import 'index.dart';
import 'models.dart';
import 'native.dart';
import 'session.dart' show LineBatch;

SeforimNative get _n => SeforimNative.instance;

/// The step before a search with regex words ([WordSpec.regex]) in ONE book (its book
/// filter, or positions or lines of one book; its notes book with it,
/// [SearchOptions.oneBook]), where a regex has no expansion cap. The
/// words they mean are looked up in the index's dictionary where that is worth it for a
/// book of that size; else they are read from the book's texts, which the host gives:
///
/// ```dart
/// final regex = BookRegex.open(index, options);
/// if (regex != null) {
///   for (var ids = regex.wanted(1000); ids.isNotEmpty; ids = regex.wanted(1000)) {
///     regex.addTexts(ids, textsOf(ids));
///   }
///   regex.fillTerms(options);
///   regex.close();
/// }
/// index.searchStreaming(options);
/// ```
///
/// A search without this is not capped either: it looks the regexes up in the whole
/// dictionary, which takes long in a large library. It finds the same lines as long as the
/// texts given are those the index was built from (a line changed since: this finds the words
/// its text has now, that one the words it had).
final class BookRegex implements Finalizable {
  BookRegex._(this._handle, this._cancel) {
    _n.bookRegexFinalizer.attach(this, _handle, detach: this);
  }

  Pointer<Void> _handle;
  // Keeps the cancel token alive as long as this.
  // ignore: unused_field
  final SearchCancelToken? _cancel;

  /// The error that ended it: lines asked for or given then are lost, so it is never whole.
  Object? _failed;

  Pointer<Void> get _h {
    if (_failed case final error?) throw error;
    return _handle == nullptr ? throw StateError('the book regex is closed') : _handle;
  }

  Never _fail() => throw _failed = _n.error();

  /// Null when there is nothing to do (no regex word, more than one book, or a line regex):
  /// search [options] as they are. [cancel] stops every call on it ([SearchCancelledException]).
  static BookRegex? open(SeforimIndex index, SearchOptions options, {SearchCancelToken? cancel}) => using((a) {
        final (j, jl) = utf8Native(jsonEncode(options.toJson()), a);
        final h = _n.bookRegexOpen(index.handle, j, jl, cancel?.handle ?? nullptr);
        if (h != nullptr) return BookRegex._(h, cancel);
        if (_n.lastError().toDartString().isEmpty) return null;
        throw _n.error();
      });

  /// The ids of the next lines (at most [max]) whose texts are wanted; empty when there are no
  /// more, at once when the dictionary answered. The next lines may be asked for before the
  /// texts of these are given. An error, a cancel too, ends it: every later call throws it.
  List<int> wanted(int max) => using((a) {
        final out = a<Uint64>(max < 1 ? 1 : max);
        final n = _n.bookRegexWanted(_h, out, max);
        if (n < 0) _fail();
        return [for (var i = 0; i < n; i++) out[i]];
      });

  /// Gives the texts of wanted lines, in any order and any portions, each as
  /// `SearchSession.locateBatch` takes the line's (with its notes, if the index holds them in
  /// the line). Null: there is no such line any more.
  void addTexts(List<int> ids, List<String?> texts) {
    if (ids.length != texts.length) throw ArgumentError('one text per line id');
    using((a) {
      final n = ids.length;
      final lines = a<Uint64>(n == 0 ? 1 : n);
      final ptrs = a<Pointer<Uint8>>(n == 0 ? 1 : n);
      final lens = a<Size>(n == 0 ? 1 : n);
      for (var i = 0; i < n; i++) {
        final text = texts[i];
        final (p, l) = text == null ? (nullptr.cast<Uint8>(), 0) : utf8Native(text, a);
        lines[i] = ids[i];
        ptrs[i] = p;
        lens[i] = l;
      }
      if (_n.bookRegexAddTexts(_h, lines, ptrs, lens, n) < 0) _fail();
    });
  }

  /// [addTexts] of [ids]' texts in one block, never made into strings (a line that is gone:
  /// an empty text). It takes the block.
  void addLines(List<int> ids, LineBatch texts) {
    if (texts.pairs || ids.length != texts.length) throw ArgumentError('one text per line id');
    using((a) {
      final native = texts.toNative(a);
      final lines = a<Uint64>(ids.isEmpty ? 1 : ids.length);
      for (var i = 0; i < ids.length; i++) {
        lines[i] = ids[i];
      }
      if (_n.bookRegexAddTexts(_h, lines, native.texts, native.lengths, ids.length) < 0) _fail();
    });
  }

  /// Writes what the regexes mean into [options], those this was opened with:
  /// [WordSpec.regexTerms] and [SearchOptions.regexTermsStamp]. Their paging, order and context
  /// may be changed after, their words and their scope may not. Throws while a line is still
  /// wanted or a wanted line's text was not given.
  void fillTerms(SearchOptions options) {
    final request = jsonDecode(_n.takeString(_n.bookRegexRequest(_h))) as Map<String, dynamic>;
    final terms = <String, List<String>>{};
    void read(Object? json) {
      if (json is List) json.forEach(read);
      if (json is! Map) return;
      final (regex, found) = (json['regex'], json['regex_terms']);
      if (regex is String && found is List) terms[regex] = found.cast<String>();
      for (final MapEntry(:key, :value) in json.entries) {
        if (key != 'regex_terms') read(value);
      }
    }

    read(request);
    void fill(WordSpec word) {
      word.regexTerms = terms[word.regex] ?? word.regexTerms;
      word.alternatives.whereType<WordSpec>().forEach(fill);
    }

    options.terms.forEach(fill);
    for (final phrase in [...options.phraseAlternatives, ...?options.exclude?.phraseAlternatives]) {
      phrase.terms.forEach(fill);
    }
    options.regexTermsStamp = request['regex_terms_stamp'] as String?;
  }

  /// Frees it. It holds the index files it reads until then: close it before the index.
  void close() {
    if (_handle == nullptr) return;
    _n.bookRegexFinalizer.detach(this);
    _n.bookRegexFree(_handle);
    _handle = nullptr;
  }
}
