// Regex words in one book through SeforimLibrary: what they mean is found from
// the book's texts before the search. The same hits as the engine's own uncapped
// search, the caller's request unchanged, and nothing read when there is no need.
import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:otzaria_search/otzaria_query.dart';
import 'package:otzaria_search/otzaria_search.dart';
import 'package:otzaria_search/semantic_search.dart';
import 'package:otzaria_search/seforim_db_sqlite.dart';
import 'package:sqlite3/sqlite3.dart';
import 'package:test/test.dart';

import 'support/recording_source.dart';
import 'support/search_rows.dart';

/// The [n]th word of six letters: another for each [n], spread over the alphabet.
String _word(int n) {
  const letters = 'בגזטכמסעפצקרת';
  return [for (var k = 0, m = (n * 7919 + 13) % 4826809; k < 6; k++, m ~/= 13) letters[m % 13]].join();
}

/// A seforim.db of [books], each its lines' texts, and [notes] by line id (from 1).
void _createDb(String path, List<List<String>> books, Map<int, String> notes) {
  final w = sqlite3.open(path);
  w.execute('CREATE TABLE category (id INTEGER PRIMARY KEY, parentId INTEGER, title TEXT, level INTEGER, '
      'orderIndex INTEGER)');
  w.execute('CREATE TABLE book (id INTEGER PRIMARY KEY, categoryId INTEGER, title TEXT, orderIndex INTEGER, '
      'contentHash INTEGER)');
  w.execute('CREATE TABLE line (id INTEGER PRIMARY KEY, bookId INTEGER, lineIndex INTEGER, content, '
      'heRef TEXT, tocEntryId INTEGER)');
  w.execute('CREATE TABLE line_note (lineId INTEGER NOT NULL, noteIndex INTEGER NOT NULL, charPos INTEGER, '
      'hasMarker INTEGER, body, PRIMARY KEY (lineId, noteIndex)) WITHOUT ROWID');
  w.execute("INSERT INTO category VALUES (1, NULL, 'c', 0, 1)");
  w.execute('BEGIN');
  final insert = w.prepare('INSERT INTO line VALUES (?, ?, ?, ?, NULL, NULL)');
  var id = 1;
  for (final (b, lines) in books.indexed) {
    w.execute('INSERT INTO book VALUES (?, 1, ?, ?, ?)', [b + 1, 'b${b + 1}', b + 1, b + 1]);
    for (final (i, text) in lines.indexed) {
      insert.execute([id++, b + 1, i, text]);
    }
  }
  insert.close();
  for (final MapEntry(key: line, value: body) in notes.entries) {
    w.execute('INSERT INTO line_note VALUES (?, 0, 1, 1, ?)', [line, body]);
  }
  w.execute('COMMIT');
  w.close();
}

void main() {
  const books = 60, lines = 100;
  final native = Platform.environment['SEFORIM_SEARCH_NATIVE'];
  late Directory tmp;
  late String db, notesIdx, partsIdx;

  setUpAll(() async {
    SeforimNative.load(native);
    tmp = Directory.systemTemp.createTempSync('se_dart_book_regex_lib_');
    db = '${tmp.path}/small.db';
    notesIdx = '${tmp.path}/notes-idx';
    partsIdx = '${tmp.path}/parts-idx';
    var n = 0;
    // in the library far more words of six letters than a book of 100 lines is walked for;
    // a heading opens a section of ten lines
    String line(int i) {
      final text = [if (i % 3 != 0) 'רבי', _word(n++), if (i.isEven) 'אמר', if (i % 4 == 1) _word(n++)].join(' ');
      return i % 10 == 0 ? '<h2>$text</h2>' : text;
    }

    _createDb(db, [for (var b = 0; b < books; b++) [for (var i = 0; i < lines; i++) line(i)]],
        {for (var id = 1; id <= books * lines; id += 7) id: 'רבי ${_word(n++)}'});
    for (final (idx, parts) in [(notesIdx, false), (partsIdx, true)]) {
      await SeforimLibrary.buildOrUpdateIndex(SeforimDb.opener(db), idx,
          options: IndexOptions(textParts: parts), nativePath: native).toList();
    }
  });

  tearDownAll(() {
    try {
      tmp.deleteSync(recursive: true);
    } catch (_) {}
  });

  Future<(SeforimLibrary, _Source)> open({bool parts = false}) async {
    final source = _Source(SeforimDb.open(db));
    final lib = await SeforimLibrary.open(parts ? partsIdx : notesIdx,
        source: source, opener: SeforimDb.opener(db), closeSource: true, nativePath: native);
    return (lib, source);
  }

  const six = '[ב-ת]{6}';
  final book2 = {for (var id = lines + 1; id <= 2 * lines; id++) id};
  SearchOptions one([List<int> scope = const [2]]) =>
      SearchOptions(terms: [WordSpec(six, regex: six)], books: [...scope]);
  SearchOptions words() => userRegexOptions('/רב[אי] $six/')..books = [2];

  /// The hits of the engine's own search, every word of the library looked up.
  Future<List<int>> engine(SeforimLibrary lib, SearchOptions options) async {
    final s = await lib.worker.search(options..maxExpandedTerms = 0);
    try {
      expect((await s.info()).truncated, isFalse);
      return [for (final h in await s.hits(0, s.hitCount)) h.lineId];
    } finally {
      await s.close();
    }
  }

  final requests = <String, SearchOptions Function()>{
    'one word': one,
    'relevance order': () => one()..order = ResultsOrder.relevance,
    'two words, relevance order': () => words()..order = ResultsOrder.relevance,
    'several words in one section': () => SearchOptions(terms: [
          WordSpec('רבי', regex: 'רב.'),
          WordSpec(six, regex: six),
          WordSpec('אמר', regex: 'אמ.'),
        ], books: [2], sameSection: true),
    'words in order, near each other': () => words()..proximity = Proximity.ordered([1]),
    'over two lines': () => words()
      ..proximity = Proximity.ordered([0])
      ..crossLine = true,
    'an alternative': () => SearchOptions(terms: [
          WordSpec('אמר', alternatives: [WordSpec(six, regex: six)]),
        ], books: [2]),
    'a book and its notes book': () => one([2, notesBookId(2)]),
    'lines of a book and of its notes book': () => SearchOptions(
        terms: [WordSpec(six, regex: six)], lineRanges: [(2, 10, 39), (notesBookId(2), 0, 3)]),
    'lines of a book': () => SearchOptions(terms: [WordSpec(six, regex: six)], lineRanges: [(2, 10, 39)]),
  };
  for (final parts in [false, true]) {
    for (final MapEntry(key: name, value: options) in requests.entries) {
      // Catches: a word of the book not found, a hit lost, added or out of order;
      // the caller's options changed; the book read again for the same search or
      // for its count; terms in the key of a held search.
      test('$name, ${parts ? 'lines of parts' : 'notes books'}: the hits of the uncapped search', () async {
        final (lib, source) = await open(parts: parts);
        try {
          final want = await engine(lib, options());
          expect(want, isNotEmpty);
          final asked = options(), before = jsonEncode(asked.toJson());
          final list = await lib.search(asked).last;
          expect(jsonEncode(asked.toJson()), before);
          expect(source.reads, greaterThan(0), reason: 'the words come from the texts');
          final own = source.texts.where((id) => !isVirtualId(id));
          expect(book2.containsAll(own), isTrue, reason: 'no other book is read');
          expect((list.length, list.truncated), (want.length, false));

          final reads = source.reads;
          final again = await lib.search(options()).last;
          expect((again.length, lib.engineSearches, source.reads), (want.length, 1, reads));
          final counts = await lib.counts(options());
          expect((counts.total, counts.exact, source.reads), (want.length, true, reads));
          expect([for (final h in await lib.rows(list, 0, list.length)) h.lineId], want);
        } finally {
          await lib.close();
        }
      });
    }
  }

  // Catches: a count or a combined search that goes to the engine without the step.
  test('counts and a combined search with no search before them', () async {
    final (lib, source) = await open();
    try {
      final want = await engine(lib, one());
      final counts = await lib.counts(one());
      expect(counts.total, want.length);
      expect(counts.byBook, {2: want.length});
      expect(source.reads, greaterThan(0));
      expect(lib.engineSearches, 0, reason: 'the count was enough');
      var reads = source.reads;
      expect((await lib.count(one())).total, want.length);
      expect(source.reads, greaterThan(reads));

      reads = source.reads;
      final request = HybridSearchRequest(query: 'רבי', fullText: one(), k: 5, mode: HybridMode.lexical);
      final session = await lib.hybridSession(request);
      try {
        expect(source.reads, greaterThan(reads), reason: 'read when the session opens');
        final page = await session.page(0, 5);
        expect((page.fullTextTotal, page.truncated), (want.length, false));
      } finally {
        await session.close();
      }
      expect((await lib.hybridSearch(request)).fullTextTotal, want.length);
      expect(request.fullText!.terms.single.regexTerms, isNull);
    } finally {
      await lib.close();
    }
  });

  // Catches: the book read again for a further page, or a filled request that the
  // library takes for another search.
  test('a filled request serves the host\'s own pages', () async {
    final (lib, source) = await open();
    try {
      final want = await engine(lib, one()..order = ResultsOrder.relevance);
      final filled = await lib.withBookRegexes(one());
      final reads = source.reads;
      expect(filled.terms.single.regexTerms, isNotEmpty);
      final s = await lib.worker.search(filled..order = ResultsOrder.relevance);
      expect([for (final h in await s.hits(0, s.hitCount)) h.lineId], want);
      await s.close();
      expect((await lib.search(filled).last).length, want.length);
      expect(source.reads, reads);
      await lib.search(one()..order = ResultsOrder.relevance).last;
      expect((lib.engineSearches, source.reads), (1, reads));
    } finally {
      await lib.close();
    }
  });

  // Catches: texts read (or a book regex opened) for nothing.
  test('nothing is read without a regex in one book, or when the dictionary answers', () async {
    final (lib, source) = await open();
    try {
      for (final options in [
        SearchOptions(terms: [WordSpec('רבי')], books: [2]),
        one([2, 3]),
        SearchOptions(terms: [WordSpec(six, regex: six)]),
      ]) {
        expect(AsyncBookRegex.isFor(options), isFalse);
        expect(await lib.withBookRegexes(options), same(options));
        await lib.search(options).last;
      }
      // a few steps in the dictionary
      final few = SearchOptions(terms: [WordSpec('רב.', regex: 'רב.')], books: [2]);
      expect((await lib.search(few).last).length, greaterThan(lines ~/ 2));
      expect(source.reads, 0);
    } finally {
      await lib.close();
    }
  });

  // Catches: a cancel seen only at the end of the book; a search that hangs or
  // leaves the worker's object behind it.
  test('a cancel while the texts are read ends it', () async {
    final (lib, source) = await open();
    try {
      final calls = <String, Future<Object?> Function(SearchCancelToken)>{
        'search': (t) => lib.search(one(), cancel: t).last,
        'counts': (t) => lib.counts(one(), cancel: t),
        'count': (t) => lib.count(one(), cancel: t),
        'the request': (t) => lib.withBookRegexes(one(), cancel: t),
        'combined': (t) => lib.hybridSearch(HybridSearchRequest(query: 'רבי', fullText: one()), cancel: t),
      };
      for (final MapEntry(key: name, value: call) in calls.entries) {
        final token = SearchCancelToken(), before = source.textReads;
        source.onTexts = (_) => token.cancel();
        await expectLater(call(token), throwsA(isA<SearchCancelledException>()), reason: name);
        expect(source.textReads, before + 1, reason: name);
      }
      source.onTexts = null;
      expect((await lib.search(one()).last).length, lines);
    } finally {
      await lib.close();
    }
  });

  // Catches: a line lost or given another's text between the reads of this
  // isolate and the readers'.
  test('a long book is read by the readers, every word of it found', () async {
    const own = 3000, other = 3300, each = 100;
    final path = '${tmp.path}/large.db', idx = '${tmp.path}/large-idx';
    var n = 0;
    _createDb(path, [
      [for (var i = 0; i < own; i++) i % 5 == 0 ? 'אמר רבי' : 'אמר ${_word(n++)}'],
      [for (var i = 0; i < other; i++) [for (var k = 0; k < each; k++) _word(n++)].join(' ')],
    ], const {});
    await SeforimLibrary.buildOrUpdateIndex(SeforimDb.opener(path), idx, nativePath: native).toList();
    final source = _Source(SeforimDb.open(path));
    final lib = await SeforimLibrary.open(idx,
        source: source, opener: SeforimDb.opener(path), closeSource: true, nativePath: native);
    try {
      // slow here, so the readers are open before this isolate has read the book
      source.onTexts = (_) => source.hold = Future<void>.delayed(const Duration(milliseconds: 500));
      final filled = await lib.withBookRegexes(one([1]));
      source
        ..onTexts = null
        ..hold = null;
      expect(source.texts.length, inExclusiveRange(0, own));
      const found = own - own ~/ 5;
      expect(filled.terms.single.regexTerms!.toSet(), {for (var i = 0; i < found; i++) _word(i)});
      final (list, rows) = await searchRows(lib, filled);
      expect((list.length, list.truncated), (found, false));
      expect([for (final h in rows) h.lineId], [for (var i = 0; i < own; i++) if (i % 5 != 0) i + 1]);
    } finally {
      await lib.close();
    }
  });

  // Catches: `one_book` said of two books, or left out for a book with its notes book.
  test('the engine is told that a book and its notes book are one', () {
    Object? sent({List<int>? books, List<(int, int, int)>? ranges}) =>
        SearchOptions(terms: [WordSpec('x')], books: books, lineRanges: ranges).toJson()['one_book'];
    final notes = notesBookId(2);
    expect(sent(books: [2, notes]), isTrue);
    expect(sent(books: [notes, 2, 2]), isTrue);
    expect(sent(ranges: [(2, 0, 5), (notes, 0, 5), (2, 9, 9)]), isTrue);
    for (final books in [null, <int>[], [2], [2, 3], [2, notesBookId(3)], [2, 3, notes]]) {
      expect(sent(books: books), isNull, reason: '$books');
    }
  });

  // Catches: the 2,000 forms or the most hits of a wider search kept for a line regex in a
  // book with its notes book, by the library or by a host's own call.
  test('a line regex in a book and its notes book is not capped', () async {
    final (lib, _) = await open();
    try {
      final scope = [2, notesBookId(2)];
      SearchOptions line() => userRegexOptions('/^רבי $six/')
        ..books = scope
        ..maxHits = 1
        ..maxExpandedTerms = 1;
      final pattern = RegExp('^רבי $six');
      final want = [
        for (final book in scope)
          for (final l in lib.source.bookLines(book))
            if (pattern.hasMatch(l.text.replaceAll('<h2>', ''))) l.id
      ];
      expect(want.where(isVirtualId), isNotEmpty);
      expect(want.length, greaterThan(lines ~/ 3));
      final (list, rows) = await searchRows(lib, line());
      expect([for (final h in rows) h.lineId], unorderedEquals(want));
      expect(list.truncated, isFalse);
      expect((await lib.counts(line())).total, want.length);
    } finally {
      await lib.close();
    }
  });

  // Catches: two steps for the pair, or words of one of them alone; a word of the pair's
  // texts missing from the request.
  test('a book and its notes book: one step, the words of both', () async {
    final index = SeforimIndex.open(notesIdx);
    final source = SeforimDb.open(db);
    try {
      final scope = [2, notesBookId(2)];
      final texts = {for (final book in scope) for (final l in source.bookLines(book)) l.id: l.text};
      final options = one(scope)..maxExpandedTerms = 1;
      final regex = BookRegex.open(index, options)!;
      final asked = <int>{};
      for (var ids = regex.wanted(30); ids.isNotEmpty; ids = regex.wanted(30)) {
        asked.addAll(ids);
        regex.addTexts(ids, [for (final id in ids) texts[id]]);
      }
      regex.fillTerms(options);
      regex.close();
      expect(asked, texts.keys.toSet());
      final word = RegExp('(?<![א-ת])$six(?![א-ת])');
      expect(options.terms.single.regexTerms!.toSet(),
          {for (final text in texts.values) for (final m in word.allMatches(text)) m[0]});
      final s = index.search(options);
      expect((s.hitCount, s.info().truncated), (texts.length, false));
      s.close();
    } finally {
      index.close();
      source.close();
    }
  });

  // Catches: a book regex whose lines were cut short by a cancel taken as whole.
  test('a cancelled step gives no request', () async {
    final (lib, _) = await open();
    try {
      final token = SearchCancelToken();
      final regex = (await AsyncBookRegex.open(lib.worker, one(), cancel: token))!;
      token.cancel();
      await expectLater(regex.wanted(1000), throwsA(isA<SearchCancelledException>()));
      await expectLater(regex.wanted(1000), throwsA(isA<SearchCancelledException>()));
      await expectLater(regex.filled(), throwsA(isA<SearchCancelledException>()));
      await regex.close();
    } finally {
      await lib.close();
    }
  });

  // Catches: a close of the user index (or the library) that completes while one of these
  // still reads, or leaves it running.
  test('closing the user index, or the library, ends each call and waits for it', () async {
    final calls = <String, Future<Object?> Function(SeforimLibrary)>{
      'counts': (lib) => lib.counts(one()),
      'count': (lib) => lib.count(one()),
      'the request': (lib) => lib.withBookRegexes(one()),
      'combined': (lib) => lib.hybridSearch(HybridSearchRequest(query: 'רבי', fullText: one())),
      'a combined session': (lib) => lib.hybridSession(HybridSearchRequest(query: 'רבי', fullText: one())),
    };
    for (final whole in [false, true]) {
      final (lib, source) = await open();
      try {
        await lib.openUserIndex('${tmp.path}/user-$whole', create: true);
        // (the library closes once)
        for (final MapEntry(key: name, value: call) in whole ? calls.entries.take(1) : calls.entries) {
          final reached = Completer<void>(), hold = Completer<void>();
          source
            ..hold = hold.future
            ..onTexts = (_) {
              if (!reached.isCompleted) reached.complete();
            };
          var over = false;
          final ended = expectLater(call(lib), throwsA(isA<SearchEndedError>()), reason: name).then((_) => over = true);
          await reached.future;
          var closed = false;
          final closing = (whole ? lib.close() : lib.closeUserIndex()).then((_) => closed = true);
          await Future<void>.delayed(const Duration(milliseconds: 50));
          expect(closed, isFalse, reason: '$name: its read is still underway');
          source
            ..hold = null
            ..onTexts = null;
          hold.complete();
          await closing;
          await ended;
          expect(over, isTrue);
        }
        if (whole) {
          await expectLater(lib.count(one()), throwsA(isA<SearchEndedError>()));
        } else {
          expect((await lib.count(one())).total, lines, reason: 'the library goes on');
        }
      } finally {
        await lib.close();
      }
    }
  });
}

/// A [RecordingSource] with its notes per line (an index of lines of parts asks for them).
class _Source extends RecordingSource implements LineNotesSource {
  _Source(super.inner);
  @override
  Map<int, List<LineNote>> lineNoteRows(Iterable<int> lineIds) =>
      (inner as SeforimDb).lineNoteRows(lineIds);
}
