// The demo's `userdocs` command: what thousands of user documents cost a search, measured the way
// Otzaria's app searches (dev/full-library-runs/user_documents_speed.py drives it).
import 'dart:convert';
import 'dart:io';
import 'dart:math';

import 'package:otzaria_search/otzaria_query.dart' show OtzariaOption, OtzariaSearch, SearchMode;
import 'package:otzaria_search/otzaria_search.dart';
import 'package:otzaria_search/seforim_db_sqlite.dart';

/// The searches: exact mode; [forms] = grammatical prefixes and suffixes.
const _queries = <String, ({String text, bool forms})>{
  'w1-forms': (text: _word, forms: true),
  'w3-forms': (text: _phrase, forms: true),
  'w1-plain': (text: _word, forms: false),
};
const _word = 'שבת';
const _phrase = 'זמן קריאת שמע';

/// `make`: a fresh user index of [docs] generated documents, every second one a PDF, committed
/// each 64 MB of text without a merge on one thread, as the app's indexing run commits them.
/// Prints one JSON line.
Future<void> makeUserDocuments(SeforimLibrary lib, String directory, {required int docs}) async {
  const commitBytes = 64 << 20;
  await lib.openUserIndex(directory, create: true);
  final clock = Stopwatch()..start();
  final generator = _Documents();
  var pending = <UserDocument>[];
  var pendingBytes = 0, bytes = 0, lines = 0, commits = 0;
  Future<void> commit() async {
    if (pending.isEmpty) return;
    await lib.updateUserDocuments(put: pending, merge: false, threads: 1);
    commits++;
    bytes += pendingBytes;
    pending = [];
    pendingBytes = 0;
    stderr.writeln('  commit $commits: ${bytes >> 20} MB of text, ${clock.elapsed.inSeconds} s');
  }

  for (var i = 0; i < docs; i++) {
    final doc = generator.document(i);
    pending.add(doc);
    lines += doc.lines.length;
    for (final l in doc.lines) {
      pendingBytes += utf8.encode(l.text).length;
    }
    if (pendingBytes >= commitBytes) await commit();
  }
  await commit();
  // the engine goes on merging for a moment after a commit: the app waits for the files too
  await _filesSettled(directory);
  stdout.writeln(jsonEncode({
    'docs': docs,
    'lines': lines,
    'text_mb': bytes / (1 << 20),
    'commits': commits,
    'pieces': pieces(directory),
    'make_ms': clock.elapsedMilliseconds,
  }));
}

/// `hold`: keeps the update lock of [directory] until stdin ends. An open in another process then
/// starts no background merge: the state between an indexing run and its merge can be searched
/// in fresh processes.
Future<void> holdUpdateLock(String directory) async {
  final lock = UpdateLock.take(directory, owner: 'userdocs hold');
  try {
    stdout.writeln(jsonEncode({'held': true}));
    await stdout.flush();
    await stdin.drain<void>();
  } finally {
    lock.release();
  }
}

/// `time`: every row of [rows] (`query/order/scope`, e.g. `w1-forms/generation/all`) once and then
/// [runs] times more, round after round, one JSON line a run. [userIndex] null: no user documents.
/// [merging]: the open starts the background merge; each run says whether it was still at work
/// before and after it, and the merge is waited for at the end.
Future<void> timeUserDocuments(SeforimLibrary lib, SeforimDb db, String? userIndex,
    {required List<String> rows, required int runs, bool merging = false}) async {
  if (userIndex != null && await lib.openUserIndex(userIndex)) {
    throw StateError('the user index was of an older layout and is empty now');
  }
  SeforimIndex? watch;
  final merge = Stopwatch()..start();
  try {
    if (merging) watch = SeforimIndex.openReadOnly(userIndex!);
    if (watch != null && !watch.backgroundMergeRunning) throw StateError('no background merge is running');
    lib.maxHeldSearches = 0; // every run searches
    final documents = [...await lib.documents()]..sort((a, b) => a.key.compareTo(b.key));
    final requests = {for (final row in rows) row: await _request(lib, db, documents, row)};
    stdout.writeln(jsonEncode({
      'user_docs': documents.length,
      'pieces': userIndex == null ? 0 : pieces(userIndex),
    }));
    for (var run = 0; run <= runs; run++) {
      for (final MapEntry(key: row, value: request) in requests.entries) {
        final before = watch?.backgroundMergeRunning;
        final r = await _timed(lib, request);
        stdout.writeln(jsonEncode({
          'row': row,
          'run': run,
          if (before != null) 'merging': before && watch!.backgroundMergeRunning,
          ...r,
        }));
      }
    }
    if (watch != null) {
      while (watch.backgroundMergeRunning) {
        await Future<void>.delayed(const Duration(milliseconds: 100));
      }
      stdout.writeln(jsonEncode({'merge_ms': merge.elapsedMilliseconds, 'pieces_after': pieces(userIndex!)}));
    }
  } finally {
    watch?.close();
  }
}

/// The pieces (segments) of the index at [directory].
int pieces(String directory) =>
    ((jsonDecode(File('$directory/meta.json').readAsStringSync()) as Map)['segments'] as List).length;

/// One search as the app runs it: 100 rows in pages of 50 as the lists come, then on to the exact
/// totals. The clock runs from the call; `rows_ms` is the part of `all_ms` spent in
/// [SeforimLibrary.rows] (texts, snippets, places, references), the rest is the search. The texts
/// and the snippets of the same rows are then read once more, each by itself.
Future<Map<String, Object?>> _timed(SeforimLibrary lib, SearchOptions request) async {
  const limit = 100, page = 50;
  final clock = Stopwatch()..start(), reading = Stopwatch();
  double ms(Stopwatch s) => s.elapsedMicroseconds / 1000;
  double? list, first, all, rowsMs;
  final hits = <SearchHit>[];
  late ResultList last;
  await for (final l in lib.search(request)) {
    last = l;
    if (l.length > 0) list ??= ms(clock);
    final ready = min(limit, l.length);
    while (hits.length < ready) {
      reading.start();
      final got = await lib.rows(l, hits.length, min(page, ready - hits.length));
      reading.stop();
      if (got.isEmpty) throw StateError('no rows at ${hits.length} of $ready');
      hits.addAll(got);
      if (hits.length >= page) first ??= ms(clock);
    }
    if (hits.length >= limit && all == null) {
      all = ms(clock);
      rowsMs = ms(reading);
    }
  }
  final complete = ms(clock);
  // fewer hits than a page or than 100: that was all of them
  first ??= complete;
  all ??= complete;
  rowsMs ??= ms(reading);

  final own = [for (final h in hits) if (isUserId(h.lineId)) h.lineId];
  final library = [for (final h in hits) if (!isUserId(h.lineId)) h.lineId];
  final libraryTexts = Stopwatch()..start();
  if (library.isNotEmpty) await lib.withNotes(Map.of(await lib.source.lineTexts(library)));
  libraryTexts.stop();
  final userTexts = Stopwatch()..start();
  if (own.isNotEmpty) await lib.userLineTexts(own);
  userTexts.stop();
  // (a hit over two lines needs both texts apart: left out)
  final texts = [for (final h in hits) if (h.nextLineId == null) h.text];
  final snippets = Stopwatch()..start();
  await lib.marks(last, texts);
  snippets.stop();
  return {
    'list_ms': list,
    'first_ms': first,
    'all_ms': all,
    'complete_ms': complete,
    'rows_ms': rowsMs,
    'library_texts_ms': ms(libraryTexts),
    'user_texts_ms': ms(userTexts),
    'snippets_ms': ms(snippets),
    'hits': last.hitCount,
    'rows': hits.length,
    'user_rows': own.length,
    'pdf_rows': hits.where((h) => h.userSource?.key.endsWith('.pdf') ?? false).length,
    'text_units': hits.fold<int>(0, (n, h) => n + h.text.length),
    'truncated': last.truncated,
  };
}

/// The app's request (SeforimSearchEngineOperations.options and _orderBy, read in Otzaria's app).
Future<SearchOptions> _request(SeforimLibrary lib, SeforimDb db, List<UserDocumentInfo> documents, String row) async {
  final [id, order, scope] = row.split('/');
  final query = _queries[id] ?? (throw ArgumentError('unknown query "$id"'));
  final info = await lib.info();
  final o = OtzariaSearch(
    query: query.text,
    mode: SearchMode.exact,
    globalOptions: {
      if (query.forms) ...{OtzariaOption.grammaticalPrefixes: true, OtzariaOption.grammaticalSuffixes: true},
    },
    marksIndex: info.keepMarks,
    positionsIndex: info.positions,
  ).toOptions(contextWords: 40)
    ..hitReference = HitReference.heRef
    ..maxExpandedTerms = 50000
    ..capInScope = true;
  o.crossLine = o.proximity?.gaps != null;
  switch (scope) {
    case 'all':
      break;
    case 'user':
      if (documents.isEmpty) throw ArgumentError('$row: no user documents');
      o.books = [for (final d in documents) d.bookId];
    default:
      throw ArgumentError('unknown scope "$scope"');
  }
  final byGeneration = switch (order) {
    'generation' => true,
    'catalogue' => false,
    _ => throw ArgumentError('unknown order "$order"'),
  };
  // with user documents the app sends the catalogue order too as a rank for every book
  if (byGeneration || documents.isNotEmpty) {
    final ranks = _ranks(db, documents, byGeneration: byGeneration);
    final books = o.books;
    o.order = ResultsOrder.generation;
    o.bookGenerations.addAll(books == null ? ranks : {for (final b in books) b: ?ranks[b]});
  } else {
    o.order = ResultsOrder.catalog;
  }
  return o;
}

/// A rank for every book, as the app's BookCatalog.ranks: library books in a row share one, each
/// user document has its own, after the library. The library's generations are the database's; the
/// app's tiers of the foundational books before them are left out.
Map<int, int> _ranks(SeforimDb db, List<UserDocumentInfo> documents, {required bool byGeneration}) {
  final books = db.ownBookOrder();
  final eras = byGeneration ? _eras(db) : const <int, int>{};
  int eraOf(int book) => byGeneration ? eras[book] ?? _eraNames.length : 0;
  final ranks = <int, int>{};
  var rank = 0;
  for (var era = 0; era <= _eraNames.length; era++) {
    final inEra = [for (final b in books) if (eraOf(b) == era) b];
    if (inEra.isEmpty) continue;
    rank++;
    for (final b in inEra) {
      ranks[b] = rank;
    }
  }
  for (final d in documents) {
    ranks[d.bookId] = ++rank;
  }
  return ranks;
}

/// The app's CommentaryEra, in order; any other name comes last.
const _eraNames = ['תורה שבכתב', 'חז"ל', 'גאונים', 'ראשונים', 'אחרונים', 'מחברי זמננו'];

Map<int, int> _eras(SeforimDb db) => {
      for (final r in db.db.select('SELECT bg.bookId, g.name FROM book_generation bg JOIN generation g ON g.id = bg.generationId').rows)
        if (_eraNames.indexOf(r[1] as String) case final era when era >= 0) r[0] as int: era,
    };

/// The files of [path] did not change for 2 seconds (at most a minute), as the app waits.
Future<void> _filesSettled(String path) async {
  String sizes() => ([for (final f in Directory(path).listSync()) '${f.path}:${f.statSync().size}']..sort()).join('|');
  final waited = Stopwatch()..start();
  for (var before = '', now = sizes(); before != now && waited.elapsed.inSeconds < 60; now = sizes()) {
    before = now;
    await Future<void>.delayed(const Duration(seconds: 2));
  }
}

/// Generated documents: the same ones for the same number. The words are random letters, with
/// frequencies as in a language (Zipf); alef, he, yod and shin are not among the letters, so no
/// Divine Name or its abbreviation can come out. Among them the searched words, with prefixes and
/// suffixes: one word in 2,000 the single word, one in 100,000 starts the phrase, one in 1,000 is a
/// word of the phrase alone.
class _Documents {
  _Documents() {
    final r = Random(1);
    for (var i = 0; i < _vocabularySize; i++) {
      final n = 3 + r.nextInt(5);
      _vocabulary.add([for (var k = 0; k < n; k++) _letters[r.nextInt(_letters.length)]].join());
    }
  }

  static const _vocabularySize = 200000;
  static const _letters = 'בגדוזחטכלמנסעפצקרת';
  static const _prefixes = ['', '', '', '', 'ו', 'ה', 'ב', 'ל', 'מ', 'כ', 'ש', 'וב', 'בש', 'שב', 'וש', 'מש'];
  static const _suffixes = ['', '', '', '', 'ות', 'ו', 'ך', 'ם'];
  static final _phraseWords = _phrase.split(' ');
  final _vocabulary = <String>[];

  /// Document [i]: a text file of about 220 KB, or a PDF of about 70 pages of 300 words, on
  /// average; the sizes spread as real folders' do (many small, a few large).
  UserDocument document(int i) {
    final r = Random(1000 + i);
    final gauss = sqrt(-2 * log(1 - r.nextDouble())) * cos(2 * pi * r.nextDouble());
    final size = exp(gauss - 0.5).clamp(0.02, 12.0);
    final pdf = i.isOdd;
    return UserDocument('books/${'$i'.padLeft(6, '0')}.${pdf ? 'pdf' : 'txt'}', 'v1',
        pdf ? _pdf(r, max(1, (70 * size).round())) : _text(r, max(1, (22000 * size).round())));
  }

  /// Every page one line, as the app gives a PDF to the index.
  List<UserDocumentLine> _pdf(Random r, int pages) => [
        for (var p = 0; p < pages; p++)
          UserDocumentLine([for (var l = 0; l < 25; l++) _words(r, 12)].join('\n'), locator: p, sectionId: p + 1),
      ];

  /// A paragraph a line, a heading every 25; a line's locator is its heading.
  List<UserDocumentLine> _text(Random r, int words) {
    final out = <UserDocumentLine>[];
    var heading = 0, section = 0;
    while (words > 0) {
      if (out.length % 25 == 0) {
        heading = out.length;
        section++;
        out.add(UserDocumentLine('<h2>${_words(r, 3)}</h2>', locator: heading, sectionId: section, noCross: true));
      }
      final n = 5 + r.nextInt(70);
      out.add(UserDocumentLine(_words(r, n), locator: heading, sectionId: section));
      words -= n;
    }
    return out;
  }

  String _words(Random r, int n) => [for (var i = 0; i < n; i++) _next(r)].join(' ');

  String _next(Random r) {
    String prefix() => _prefixes[r.nextInt(_prefixes.length)];
    final x = r.nextInt(100000);
    if (x == 0) return [for (final w in _phraseWords) '${prefix()}$w'].join(' ');
    if (x <= 50) return '${prefix()}$_word${_suffixes[r.nextInt(_suffixes.length)]}';
    if (x <= 150) return '${prefix()}${_phraseWords[x % _phraseWords.length]}';
    return _vocabulary[pow(_vocabularySize, r.nextDouble()).toInt() - 1];
  }
}
