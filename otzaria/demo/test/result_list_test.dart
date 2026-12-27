// SeforimLibrary.search / rows: a search runs once, its bare results are held,
// and showing them (scrolling, another grouping, the same search again) reads
// only the rows shown. Each test names the mistake it catches.
import 'dart:async';
import 'dart:convert';
import 'dart:io';
import 'dart:isolate';
import 'dart:math';
import 'dart:typed_data';

import 'package:otzaria_search/line_readers.dart';
import 'package:otzaria_search/otzaria_search.dart';
import 'package:otzaria_search/seforim_db_sqlite.dart';
import 'package:sqlite3/sqlite3.dart';
import 'package:test/test.dart';

import 'support/fts_terms.dart';
import 'support/recording_source.dart';
import 'support/search_rows.dart';

const _books = 8, _lines = 30;
const _said = 'אמר רבי יוחנן משום רבי שמעון';

/// The tables of a seforim.db, filled by [fill].
void _createDb(String path, void Function(Database w) fill) {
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
  fill(w);
  w.execute('COMMIT');
  w.close();
}

/// 240 lines, all with `alpha`; every line ends with `delta`, each fifth
/// starts with `omega` (a phrase over two lines). Sections per book: 14 lines
/// before the first heading (more than a card shows), then two of 8 lines, each
/// opened by a heading. A TOC entry for every line (issue #76). A note on
/// each seventh line.
void _fillSmall(Database w) {
  var id = 1;
  for (var b = 1; b <= _books; b++) {
    w.execute('INSERT INTO book VALUES (?, 1, ?, ?, ?)', [b, 'b$b', b, b]);
    for (var k = 0; k < _lines; k++) {
      final line = '${k % 5 == 0 ? 'omega' : 'w${k % 5}'} alpha $_said ${k % 3} delta';
      final text = k == 14 || k == 22 ? '<h2>$line</h2>' : line;
      w.execute('INSERT INTO line VALUES (?, ?, ?, ?, ?, ?)', [id, b, k, text, 'ref $b:$k', id]);
      if (k % 7 == 0) w.execute('INSERT INTO line_note VALUES (?, 0, 1, 1, ?)', [id, 'w1 alpha note $_said']);
      id++;
    }
  }
}

const _many = 9000;

/// 9,000 lines of one book, two lines a section (a heading and a line, each
/// with a TOC entry of its own): more hits and more groups than one chunk of
/// the held arrays (4,096).
void _fillMany(Database w) {
  w.execute("INSERT INTO book VALUES (1, 1, 'one', 1, 1)");
  final insert = w.prepare('INSERT INTO line VALUES (?, 1, ?, ?, NULL, ?)');
  for (var k = 0; k < _many; k++) {
    insert.execute([k + 1, k, k.isEven ? '<h2>w1 alpha</h2>' : 'w1 alpha', k + 1]);
  }
  insert.close();
}

/// [texts], a line each, in books of 1,000.
void _fillLines(Database w, List<String> texts) {
  final insert = w.prepare('INSERT INTO line VALUES (?, ?, ?, ?, NULL, NULL)');
  for (var i = 0; i < texts.length; i++) {
    final book = i ~/ 1000 + 1;
    if (i % 1000 == 0) w.execute('INSERT INTO book VALUES (?, 1, ?, ?, ?)', [book, 'b$book', book, book]);
    insert.execute([i + 1, book, i % 1000, texts[i]]);
  }
  insert.close();
}

/// The section of every library line and note, computed apart from the index:
/// a new one at each heading line and each book, a note in its line's.
Map<int, int> _sections(SeforimDataSource source) {
  final out = <int, int>{};
  for (final book in source.catalogBookOrder()) {
    int? section;
    for (final line in source.bookLines(book)) {
      if (noteSourceOf(line.id) case final note?) {
        out[line.id] = out[note.sourceLineId]!;
      } else {
        if (section == null || line.text.startsWith('<h')) section = line.id;
        out[line.id] = section;
      }
    }
  }
  return out;
}

String _snippet(Snippet? s) =>
    s == null ? 'none' : '${s.start}-${s.end} ${[for (final m in s.marks) '${m.start}+${m.length}']}';

String _card(SearchHit h) => '${h.lineId}>${h.nextLineId} book ${h.bookId} "${h.text}" ${_snippet(h.snippet)} '
    '${h.groupSize} ${[for (final s in h.siblings) '${s.lineId} in ${s.bookId}']}';

/// The rows a search has, computed apart from the library's own search: every
/// hit of one plain engine search, its text located in that session (a hit the
/// text decides against dropped), grouped by [groupInOrder] over the whole list.
Future<List<String>> _expected(SeforimLibrary lib, SearchOptions options, Grouping? grouping) async {
  final s = await lib.worker.search(options);
  try {
    final hits = await s.hits(0, s.hitCount);
    final ids = {for (final h in hits) h.lineId, for (final h in hits) ?h.nextLineId};
    final user = [for (final id in ids) if (isUserId(id)) id];
    final userTexts = await lib.userLineTexts(user);
    final sources = await lib.lineSources(user);
    final library = [for (final id in ids) if (!isUserId(id)) id];
    final texts = <int, String>{
      ...await lib.withNotes({...await lib.source.lineTexts(library)}),
      for (var i = 0; i < user.length; i++) user[i]: userTexts[i]!,
    };
    final sections = _sections(lib.source);
    // the user documents hold no heading: a page of the PDF is a section, and
    // the whole text file
    final pages = {for (var i = 0; i < user.length; i++) user[i]: sources[i]!.key.endsWith('.pdf') ? sources[i]!.locator : 0};
    final snippets = await s.locatePairs(
        [for (final h in hits) texts[h.lineId]!], [for (final h in hits) h.nextLineId == null ? null : texts[h.nextLineId]]);
    final decided = await s.countNeedsText;
    final rows = [
      for (var i = 0; i < hits.length; i++)
        if (!decided || snippets[i] != null) (hits[i], snippets[i])
    ];
    (int, int) keyOf((PlacedHit, Snippet?) r) {
      final id = r.$1.lineId;
      if (grouping == Grouping.identicalText) return groupKey(grouping!, sectionKey: 0, lineId: id, textKey: lineDedupHash(texts[id]!));
      if (grouping == null) return (2, id);
      return isUserId(id) ? (r.$1.bookId, pages[id]!) : groupKey(grouping, sectionKey: sections[id]!, lineId: id);
    }

    return [
      for (final g in groupInOrder(rows, keyOf))
        _card(SearchHit(
          hitIndex: 0,
          lineId: g.members.first.$1.lineId,
          bookId: g.members.first.$1.bookId,
          bookTitle: '',
          lineIndex: 0,
          reference: '',
          text: [texts[g.members.first.$1.lineId], if (g.members.first.$1.nextLineId case final n?) texts[n]].join('\n'),
          snippet: g.members.first.$2,
          nextLineId: g.members.first.$1.nextLineId,
          groupSize: g.members.length,
          siblings: [
            for (final (h, _) in g.members.skip(1).take(mergedSiblingsCap)) GroupSibling(h.lineId, h.bookId, '', 0, '')
          ],
        ))
    ];
  } finally {
    await s.close();
  }
}

void main() {
  late Directory tmp;
  late String small, smallIdx, many, manyIdx;
  final native = Platform.environment['SEFORIM_SEARCH_NATIVE'];
  var opened = 0;

  setUpAll(() async {
    SeforimNative.load(native);
    tmp = Directory.systemTemp.createTempSync('se_dart_results_');
    small = '${tmp.path}/small.db';
    smallIdx = '${tmp.path}/small-idx';
    many = '${tmp.path}/many.db';
    manyIdx = '${tmp.path}/many-idx';
    _createDb(small, _fillSmall);
    _createDb(many, _fillMany);
    await SeforimLibrary.buildOrUpdateIndex(SeforimDb.opener(small), smallIdx, nativePath: native).toList();
    await SeforimLibrary.buildOrUpdateIndex(SeforimDb.opener(many), manyIdx, nativePath: native).toList();
  });

  tearDownAll(() {
    try {
      tmp.deleteSync(recursive: true);
    } catch (_) {}
  });

  Future<(SeforimLibrary, RecordingSource)> open({bool large = false}) async {
    final source = RecordingSource(SeforimDb.open(large ? many : small));
    return (
      await SeforimLibrary.open(large ? manyIdx : smallIdx, source: source, opener: SeforimDb.opener(large ? many : small), closeSource: true, nativePath: native),
      source
    );
  }

  /// The small library with a user index of two documents.
  Future<(SeforimLibrary, RecordingSource)> openWithUser() async {
    final (lib, source) = await open();
    await lib.openUserIndex('${tmp.path}/user-${opened++}', create: true);
    await lib.updateUserDocuments(put: [
      UserDocuments.fromText('c:/a.txt', 'w1 alpha user $_said 0 delta\nomega alpha next\nw2 alpha user'),
      UserDocuments.fromPdfPages('c:/b.pdf', 's', const [
        PdfPageText(0, 'w1 alpha page\nw2 alpha page'),
        PdfPageText(1, 'w1 alpha second page'),
      ]),
    ]);
    return (lib, source);
  }

  SearchOptions words([String q = 'alpha']) => SearchOptions(terms: ftsTerms(q));

  // Catches: a hit lost, repeated or out of order between chunks; a group's
  // size, first hit or siblings wrong; a row located otherwise by the saved
  // matcher than by the search's own session; a wrong book id.
  final generations = {for (var b = 1; b <= _books; b++) b: b.isEven ? 1 : 2};
  final requests = <String, SearchOptions Function()>{
    'catalog order': words,
    'relevance order': () => words()..order = ResultsOrder.relevance,
    'generation order': () => SearchOptions(
        terms: ftsTerms('alpha'), order: ResultsOrder.generation, bookGenerations: generations),
    'a phrase over two lines': () => words('"delta omega"'),
    'a line regex': () => SearchOptions(lineRegex: r'/^w[12] /'),
  };
  for (final MapEntry(key: name, value: options) in requests.entries) {
    for (final grouping in [null, ...Grouping.values]) {
      test('$name, grouping ${grouping?.name}: the rows of the whole list computed apart', () async {
        final (lib, _) = await openWithUser();
        try {
          final want = await _expected(lib, options(), grouping);
          expect(want, isNotEmpty);
          final (list, rows) = await searchRows(lib, options(), grouping: grouping, window: 7);
          expect([for (final h in rows) _card(h)], want);
          expect((list.length, list.complete), (want.length, true));
          expect(list.groupCount, grouping == null ? null : want.length);
          final counts = await lib.counts(options());
          expect((list.hitCount, list.counts!.total), (counts.total, counts.total));
          expect(list.counts!.byBook, counts.byBook);
          expect(rows.any((h) => h.userSource != null), isTrue);
          if (name == 'a phrase over two lines') {
            expect(rows.any((h) => h.nextLineId != null && h.snippet != null), isTrue);
          } else if (grouping == null) {
            expect(rows.any((h) => isVirtualId(h.lineId) && !isUserId(h.lineId)), isTrue, reason: 'notes are among the hits');
          }
        } finally {
          await lib.close();
        }
      });
    }
  }

  // Catches: a page, a scroll back or a regrouping that searches again, or
  // reads lines it does not show.
  test('a second page, scrolling back and another grouping start no search', () async {
    final (lib, source) = await open();
    try {
      final list = await lib.search(words()).last;
      expect(lib.engineSearches, 1);
      expect(source.reads, 0, reason: 'the words decide the hits: nothing is read until rows are shown');
      final first = await lib.rows(list, 0, 50);
      expect(source.texts, {for (final h in first) h.lineId});
      final second = await lib.rows(list, 50, 50);
      expect(second.map((h) => h.hitIndex), [for (var i = 50; i < 100; i++) i]);
      final texts = source.texts.length;
      expect((await lib.rows(list, 0, 50)).map(_card), first.map(_card));
      expect(source.texts.length, texts);
      expect(await lib.rows(list, list.length, 50), isEmpty);
      expect((await lib.rows(list, list.length - 3, 50)).length, 3);

      final before = source.reads;
      final grouped = await lib.search(words(), grouping: Grouping.sameSection).last;
      expect(source.reads, before, reason: 'the sections come from the index');
      expect(grouped.groupCount, 3 * _books);
      expect((await lib.rows(grouped, 0, 1)).single.groupSize, greaterThan(1));
      final reads = source.reads;
      await lib.search(words(), grouping: Grouping.identicalText).last;
      expect(source.reads, reads, reason: 'the texts are read off this isolate');
      await lib.search(words(), grouping: Grouping.identicalText).last;
      await lib.search(words(), grouping: Grouping.sameSection).last;
      expect(source.reads, reads);
      expect(lib.engineSearches, 1);
    } finally {
      await lib.close();
    }
  });

  // Issue #76. Catches: a card per line in a book whose every line has a TOC
  // entry of its own, a page that groups otherwise than the whole list, and the
  // TOC entries (what a result's title is read from) changed with the grouping.
  test('a TOC entry for every line: one group per heading', () async {
    final db = '${tmp.path}/own-toc.db', idx = '${tmp.path}/own-toc-idx';
    _createDb(db, (w) {
      w.execute('CREATE TABLE line_toc (lineId INTEGER PRIMARY KEY, tocEntryId INTEGER)');
      w.execute("INSERT INTO book VALUES (1, 1, 'one', 1, 1), (2, 1, 'two', 2, 2)");
      for (var id = 1; id <= 40; id++) {
        // book 1: chapters of 20 and 10 lines; book 2: 10 lines, no heading
        final text = id == 1 || id == 21 ? '<h2>alpha chapter</h2>' : 'alpha line';
        w.execute('INSERT INTO line VALUES (?, ?, ?, ?, NULL, NULL)', [id, id <= 30 ? 1 : 2, id <= 30 ? id - 1 : id - 31, text]);
        w.execute('INSERT INTO line_toc VALUES (?, ?)', [id, 1000 + id]);
      }
    });
    await SeforimLibrary.buildOrUpdateIndex(SeforimDb.opener(db), idx, nativePath: native).toList();
    final source = SeforimDb.open(db);
    final lib =
        await SeforimLibrary.open(idx, source: source, opener: SeforimDb.opener(db), closeSource: true, nativePath: native);
    try {
      final (list, whole) = await searchRows(lib, words(), grouping: Grouping.sameSection);
      expect([for (final h in whole) (h.lineId, h.groupSize)], [(1, 20), (21, 10), (31, 10)]);
      expect((list.groupCount, list.hitCount), (3, 40));
      final (_, paged) = await searchRows(lib, words(), grouping: Grouping.sameSection, window: 1);
      expect(paged.map(_card), whole.map(_card));
      expect(source.sectionsOf([for (var id = 1; id <= 40; id++) id]), {for (var id = 1; id <= 40; id++) id: 1000 + id});
    } finally {
      await lib.close();
    }
  });

  // Issue #76. Catches: a grouping whose sections are not the ones the
  // same-section search looks in, for a book's lines, its notes and user documents.
  test('grouping and the same-section search mean the same sections, on random books', () async {
    final random = Random(76);
    // every line has `common`; a section stays within what a card shows whole
    String line() => ['common', if (random.nextInt(4) == 0) 'left', if (random.nextInt(4) == 0) 'right'].join(' ');
    final db = '${tmp.path}/random.db', idx = '${tmp.path}/random-idx';
    _createDb(db, (w) {
      var id = 1;
      for (var b = 1; b <= 30; b++) {
        w.execute('INSERT INTO book VALUES (?, 1, ?, ?, ?)', [b, 'b$b', b, b]);
        var held = 0;
        for (var k = 0, n = 1 + random.nextInt(40); k < n; k++, id++) {
          final heading = held > mergedSiblingsCap - 2 || random.nextInt(5) == 0;
          if (heading) held = 0;
          final text = heading ? '<h2>${line()}</h2>' : line();
          // TOC entries that follow no heading
          w.execute('INSERT INTO line VALUES (?, ?, ?, ?, NULL, ?)', [id, b, k, text, random.nextInt(50)]);
          held++;
          if (random.nextInt(6) == 0) {
            w.execute('INSERT INTO line_note VALUES (?, 0, 1, 1, ?)', [id, line()]);
            held++;
          }
        }
      }
    });
    await SeforimLibrary.buildOrUpdateIndex(SeforimDb.opener(db), idx, nativePath: native).toList();
    final lib = await SeforimLibrary.open(idx,
        source: SeforimDb.open(db), opener: SeforimDb.opener(db), closeSource: true, nativePath: native);
    try {
      await lib.openUserIndex('${tmp.path}/random-user', create: true);
      await lib.updateUserDocuments(put: [
        for (var d = 0; d < 10; d++)
          UserDocuments.fromText(
              'c:/$d.txt', [for (var i = 0; i < 30; i++) i % 10 == 3 || random.nextInt(6) == 0 ? '<h2>${line()}</h2>' : line()].join('\n')),
        UserDocuments.fromPdfPages('c:/p.pdf', 's', [
          for (var p = 0; p < 12; p++) PdfPageText(p, [for (var i = 0; i < 6; i++) line()].join('\n')),
        ]),
      ]);
      final (_, lines) = await searchRows(lib, words('common'));
      final texts = {for (final h in lines) h.lineId: h.text};
      final (_, cards) = await searchRows(lib, words('common'), grouping: Grouping.sameSection);
      final want = <int>{};
      for (final card in cards) {
        final members = [card.lineId, for (final s in card.siblings) s.lineId];
        expect(members.length, card.groupSize);
        bool has(int id, String word) => texts[id]!.contains(word);
        if (members.any((id) => has(id, 'left')) && members.any((id) => has(id, 'right'))) {
          want.addAll(members.where((id) => has(id, 'left') || has(id, 'right')));
        }
      }
      final (_, found) = await searchRows(lib, words('left right')..sameSection = true);
      expect({for (final h in found) h.lineId}, want);
      expect(want.any(isUserId), isTrue);
      expect(want.any((id) => isVirtualId(id) && !isUserId(id)), isTrue);
      expect(cards.where((c) => c.groupSize > 1).length, greaterThan(50));
    } finally {
      await lib.close();
    }
  });

  // Catches: a key that leaves out a part of the request (another search's
  // results served), or holds what only changes the display (searched again).
  test('the same request again starts no search, however it is shown; another request does', () async {
    final (lib, _) = await open();
    try {
      final (_, rows) = await searchRows(lib, words('w1'));
      expect((await searchRows(lib, words('w1'))).$2.map(_card), rows.map(_card));
      final narrow = words('w1')..contextWords = 1;
      expect([for (final h in (await searchRows(lib, narrow)).$2) _card(h)], await _expected(lib, narrow, null));
      final (_, all) = await searchRows(lib, words('w1'), matchMode: SnippetMatchMode.allMatches);
      expect(all.first.snippet!.start, 0);
      expect(all.first.snippet!.end, all.first.text.length);
      expect((await lib.search(words('w1'), maxRows: 5).last).length, 5);
      expect(lib.engineSearches, 1);

      expect((await lib.search(words('w2')).last).hitCount, isNot(rows.length));
      final inBook = SearchOptions(terms: ftsTerms('w1'), books: [1]);
      expect((await lib.search(inBook).last).hitCount, lessThan(rows.length));
      expect(lib.engineSearches, 3);
    } finally {
      await lib.close();
    }
  });

  // Catches: old results served after the user index (a peer of the library's)
  // changed, was attached or was closed.
  test('an index change searches again', () async {
    final (lib, _) = await open();
    try {
      final alone = (await lib.search(words()).last).hitCount;
      await lib.openUserIndex('${tmp.path}/user-${opened++}', create: true);
      await lib.updateUserDocuments(put: [UserDocuments.fromText('c:/n.txt', 'alpha one')]);
      expect((await lib.search(words()).last).hitCount, alone + 1);
      expect(lib.engineSearches, 2);
      await lib.updateUserDocuments(put: [UserDocuments.fromText('c:/n.txt', 'alpha one\nalpha two')]);
      expect((await lib.search(words()).last).hitCount, alone + 2);
      expect((await lib.search(words()).last).hitCount, alone + 2);
      expect(lib.engineSearches, 3);
      await lib.closeUserIndex();
      expect((await lib.search(words()).last).hitCount, alone);
      expect(lib.engineSearches, 4);
      expect(lib.heldSearches, 1, reason: 'the results of the old index are dropped');
    } finally {
      await lib.close();
    }
  });

  // Catches: a cache without a bound, one that drops the newest, and one that
  // counts searches but not bytes.
  test('the least recently used searches go first, by count and by bytes', () async {
    final (lib, _) = await open();
    try {
      expect((lib.maxHeldSearches, lib.maxHeldBytes), (100, 32 * 1024 * 1024));
      Future<int> searched(String q) async {
        final before = lib.engineSearches;
        await lib.search(words(q)).last;
        return lib.engineSearches - before;
      }

      lib.maxHeldSearches = 3;
      for (final q in ['w1', 'w2', 'w3']) {
        await searched(q);
      }
      expect(await searched('w1'), 0); // used again: w2 is now the oldest
      expect(await searched('w4'), 1);
      expect(lib.heldSearches, 3);
      expect([await searched('w1'), await searched('w3'), await searched('w4')], [0, 0, 0]);
      expect(await searched('w2'), 1);

      await lib.releaseMemory();
      expect((lib.heldSearches, lib.heldBytes), (0, 0));
      lib.maxHeldSearches = 100;
      // three searches of 48 lines each
      await searched('w2');
      expect(lib.heldBytes, greaterThanOrEqualTo(48 * 4));
      lib.maxHeldBytes = lib.heldBytes * 5 ~/ 2;
      await searched('w3');
      await searched('w4');
      expect(lib.heldSearches, 2);
      expect(lib.heldBytes, lessThanOrEqualTo(lib.maxHeldBytes));
      expect(await searched('w2'), 1);

      // too large to hold at all: the host's own list still gives its rows
      lib.maxHeldBytes = 10;
      expect(lib.heldSearches, 0);
      final (list, rows) = await searchRows(lib, words());
      expect((rows.length, lib.heldSearches), (list.length, 0));
    } finally {
      await lib.close();
    }
  });

  // Catches: values lost or cut at the edge of a chunk of the held arrays,
  // eight bytes a hit where four do, a first list that has to wait for the
  // whole search, and rows of a running search that differ from the final ones.
  test('9,000 hits: rows while it runs, and across the chunks held', () async {
    final (lib, source) = await open(large: true);
    try {
      final lengths = <int>[];
      List<String>? early;
      late ResultList list;
      await for (list in lib.search(SearchOptions(lineRegex: r'/^w1 alpha$/'))) {
        lengths.add(list.length);
        early ??= [for (final h in await lib.rows(list, 0, 50)) _card(h)];
      }
      expect(lengths.length, greaterThan(1));
      expect(lengths.first, lessThan(_many));
      expect(lengths, [...lengths]..sort());
      expect((list.length, list.complete), (_many, true));
      expect(source.largestRead, lessThanOrEqualTo(4096));
      expect([for (final h in await lib.rows(list, 0, 50)) _card(h)], early);
      expect((await lib.rows(list, 4090, 12)).map((h) => h.lineId), [for (var i = 4091; i <= 4102; i++) i]);
      expect((await lib.rows(list, _many - 1, 1)).single.lineId, _many);
      expect(lib.heldBytes, inInclusiveRange(_many * 4, _many * 8 - 1));

      final groups = await lib.search(SearchOptions(lineRegex: r'/^w1 alpha$/'), grouping: Grouping.sameSection).last;
      expect(groups.length, _many ~/ 2);
      final rows = await lib.rows(groups, 4090, 12);
      expect(rows.map((h) => (h.lineId, h.groupSize, h.siblings.single.lineId)),
          [for (var g = 4090; g < 4102; g++) (2 * g + 1, 2, 2 * g + 2)]);
      expect(lib.engineSearches, 1);
    } finally {
      await lib.close();
    }
  });

  // Catches: a search going on after its listener left, a stopped search held
  // as if it were whole, and rows of one that hang or come back empty.
  test('a cancel midway leaves nothing running', () async {
    final (lib, source) = await open(large: true);
    try {
      final options = SearchOptions(lineRegex: r'/^w1 alpha$/');
      final lists = StreamIterator(lib.search(options));
      expect(await lists.moveNext(), isTrue);
      final list = lists.current;
      expect(list.complete, isFalse);
      await lists.cancel();
      final reads = source.reads;
      await Future<void>.delayed(const Duration(milliseconds: 200));
      expect(source.reads, reads);
      expect(source.texts.length, lessThan(_many));
      expect(lib.heldSearches, 0);
      await expectLater(lib.rows(list, 0, 10), throwsA(isA<SearchEndedError>()));

      // the caller's token: the stream ends with the error
      final token = SearchCancelToken();
      Object? error;
      try {
        await for (final _ in lib.search(options, cancel: token)) {
          token.cancel();
        }
      } catch (e) {
        error = e;
      }
      expect(error, isA<SearchCancelledException>());
      expect(lib.heldSearches, 0);
      expect((await lib.search(options).last).length, _many, reason: 'the next search runs whole');
    } finally {
      await lib.close();
    }
  });

  // Catches: a close that leaves the search reading a closed database, or a
  // stream that never ends.
  test('a close midway ends the search; its lists give no more rows', () async {
    for (var round = 0; round < 10; round++) {
      final (lib, source) = await open(large: true);
      final lists = StreamIterator(lib.search(SearchOptions(lineRegex: r'/^w1 alpha$/')));
      expect(await lists.moveNext(), isTrue);
      final list = lists.current;
      final reading = lib.rows(list, 0, 10);
      // read before the close, or ended by it: never a hang or another error
      final asked = reading.then<Object>((rows) => rows, onError: (Object e) => e);
      await lib.close();
      expect(await asked, anyOf(hasLength(10), isA<SearchEndedError>()));
      final reads = source.reads;
      await expectLater(() async {
        while (await lists.moveNext()) {}
      }(), throwsA(isA<SearchEndedError>()));
      expect(source.reads, reads);
      await expectLater(lib.rows(list, 0, 10), throwsA(isA<SearchEndedError>()));
      await expectLater(lib.search(words()).last, throwsA(isA<SearchEndedError>()));
    }
  });

  /// Holds the reads of line texts of [source] until the returned `release`;
  /// `reached` completes when one waits.
  ({Future<void> reached, void Function() release}) holdTexts(RecordingSource source) {
    final reached = Completer<void>(), hold = Completer<void>();
    source
      ..hold = hold.future
      ..onTexts = (_) {
        if (!reached.isCompleted) reached.complete();
      };
    return (
      reached: reached.future,
      release: () {
        source
          ..hold = null
          ..onTexts = null;
        hold.complete();
      }
    );
  }

  // Catches: a search started while the user index closes, which finds user
  // lines and no texts for them, and is then held as the whole result of the
  // unchanged user index when it is opened again.
  test('a search asked for while the user index closes runs after it', () async {
    final (lib, source) = await openWithUser();
    final userDir = '${tmp.path}/user-${opened - 1}';
    try {
      SearchOptions options() => SearchOptions(lineRegex: r'/^w1 /');
      final whole = await lib.search(options()).last;
      final ofUser = (await lib.rows(whole, 0, whole.length)).where((h) => h.userSource != null).length;
      expect(ofUser, greaterThan(0));
      await lib.releaseMemory();

      final held = holdTexts(source);
      final ended = expectLater(lib.search(options()), emitsThrough(emitsError(isA<SearchEndedError>())));
      await held.reached;
      final closing = lib.closeUserIndex();
      final during = lib.search(options()).last;
      await Future<void>.delayed(const Duration(milliseconds: 50));
      held.release();
      await closing;
      await ended;
      expect((await during).hitCount, whole.hitCount - ofUser);

      await lib.openUserIndex(userDir);
      expect((await lib.search(options()).last).hitCount, whole.hitCount);
    } finally {
      await lib.close();
    }
  });

  // Catches: the engine's own cancel error for a search the library ended.
  test('a search ended inside the engine says it was ended, not cancelled', () async {
    final (lib, _) = await open(large: true);
    try {
      var ended = 0;
      for (var round = 0; round < 40; round++) {
        await lib.releaseMemory();
        final result = lib.search(words()).last.then<Object>((l) => l, onError: (Object e) => e);
        // the first rounds before the engine starts, the others further on
        if (round >= 10) await Future<void>.delayed(Duration(microseconds: (round - 10) * 100));
        await lib.closeUserIndex();
        final got = await result;
        expect(got, anyOf(isA<ResultList>(), isA<SearchEndedError>()));
        if (got is SearchEndedError) ended++;
      }
      expect(ended, greaterThan(0));
    } finally {
      await lib.close();
    }
  });

  // Catches: user rows read as empty lines, or from a closed index.
  test('closing the user index waits for the rows being read', () async {
    final (lib, source) = await openWithUser();
    try {
      final list = await lib.search(words()).last;
      final held = holdTexts(source);
      final reading = lib.rows(list, 0, list.length);
      await held.reached;
      final closing = lib.closeUserIndex();
      await Future<void>.delayed(const Duration(milliseconds: 50));
      held.release();
      final user = (await reading).where((h) => h.userSource != null).toList();
      expect(user, isNotEmpty);
      expect(user.map((h) => h.text), everyElement(contains('alpha')));
      await closing;
    } finally {
      await lib.close();
    }
  });

  /// A running search of the many lines whose next text read waits (until
  /// `release`), and a second listener of it, grouped, with its first list.
  Future<({StreamIterator<ResultList> first, StreamIterator<ResultList> joined, void Function() release})> joinHeld(
      SeforimLibrary lib, RecordingSource source) async {
    SearchOptions options() => SearchOptions(lineRegex: r'/^w1 alpha$/');
    final searches = lib.engineSearches;
    final first = StreamIterator(lib.search(options()));
    expect(await first.moveNext(), isTrue);
    final held = holdTexts(source);
    await held.reached;
    try {
      final joined = StreamIterator(lib.search(options(), grouping: Grouping.sameSection));
      // the engine's run stands still: the list is of what was found before
      expect(await joined.moveNext(), isTrue);
      expect(joined.current.complete, isFalse);
      expect(joined.current.length, greaterThan(0));
      expect(lib.engineSearches, searches + 1);
      return (first: first, joined: joined, release: held.release);
    } catch (_) {
      held.release(); // a close waits for the read
      rethrow;
    }
  }

  // Catches: another grouping asked for mid-run that searches again, misses or
  // repeats the hits found before it, waits for the next read to show them, or
  // is held up by a listener that takes no lists.
  test('another grouping of a running search joins it, with the rows of a fresh one', () async {
    final (lib, source) = await open(large: true);
    final (fresh, _) = await open(large: true);
    try {
      final (first: first, joined: joined, release: release) = await joinHeld(lib, source);
      release();
      while (!joined.current.complete) {
        expect(await joined.moveNext(), isTrue);
      }
      final list = joined.current;
      final want = await fresh.search(SearchOptions(lineRegex: r'/^w1 alpha$/'), grouping: Grouping.sameSection).last;
      expect((list.length, list.hitCount, list.groupCount), (want.length, want.hitCount, want.groupCount));
      for (final from in [0, 4090, list.length - 20]) {
        expect((await lib.rows(list, from, 20)).map(_card), (await fresh.rows(want, from, 20)).map(_card));
      }
      // the first listener took nothing meanwhile: its last list is whole too
      while (!first.current.complete) {
        expect(await first.moveNext(), isTrue);
      }
      expect(first.current.length, _many);
      expect(await joined.moveNext(), isFalse);
      expect(lib.engineSearches, 1);
    } finally {
      await lib.close();
      await fresh.close();
    }
  });

  // Catches: a listener that leaves (its subscription or its token) and takes
  // the engine's run, or the other listeners, with it.
  test('the first listener leaves; the others run to the end', () async {
    final (lib, source) = await open(large: true);
    try {
      final (first: first, joined: joined, release: release) = await joinHeld(lib, source);
      final token = SearchCancelToken();
      final third = StreamIterator(lib.search(SearchOptions(lineRegex: r'/^w1 alpha$/'), cancel: token));
      expect(await third.moveNext(), isTrue);
      // while the run stands still: neither waits for it
      await first.cancel();
      token.cancel();
      await expectLater(third.moveNext(), throwsA(isA<SearchCancelledException>()));
      release();
      while (!joined.current.complete) {
        expect(await joined.moveNext(), isTrue);
      }
      expect((joined.current.hitCount, joined.current.length), (_many, _many ~/ 2));
      expect((lib.engineSearches, lib.heldSearches), (1, 1));
    } finally {
      await lib.close();
    }
  });

  // Catches: a run that goes on with no listener, and a new search that joins
  // a run already stopped.
  test('the last listener leaves: the engine stops', () async {
    final (lib, source) = await open(large: true);
    try {
      final (first: first, joined: joined, release: release) = await joinHeld(lib, source);
      final list = joined.current;
      await first.cancel();
      final gone = joined.cancel();
      final again = lib.search(SearchOptions(lineRegex: r'/^w1 alpha$/')).last;
      release();
      await gone;
      await expectLater(lib.rows(list, 0, 10), throwsA(isA<SearchEndedError>()));
      expect((await again).length, _many);
      expect(lib.engineSearches, 2);

      await lib.releaseMemory();
      final (first: a, joined: b, release: go) = await joinHeld(lib, source);
      final stopped = Future.wait([a.cancel(), b.cancel()]);
      go();
      await stopped;
      final reads = source.reads;
      await Future<void>.delayed(const Duration(milliseconds: 200));
      expect(source.reads, reads);
      expect(lib.heldSearches, 0);
    } finally {
      await lib.close();
    }
  });

  // Catches: a joined listener that outlives the user index, or hangs.
  test('closing the user index ends every listener of a search', () async {
    final (lib, source) = await openWithUser();
    try {
      SearchOptions options() => SearchOptions(lineRegex: r'/^w1 /');
      final held = holdTexts(source);
      final ended = emitsThrough(emitsError(isA<SearchEndedError>()));
      final first = expectLater(lib.search(options()), ended);
      await held.reached;
      final joined = expectLater(lib.search(options(), grouping: Grouping.sameSection), ended);
      await Future<void>.delayed(const Duration(milliseconds: 50));
      expect(lib.engineSearches, 1);
      final closing = lib.closeUserIndex();
      held.release();
      await Future.wait([closing, first, joined]);
      expect(lib.heldSearches, 0);
      final (_, rows) = await searchRows(lib, options());
      expect(rows.where((h) => h.userSource != null), isEmpty);
      expect(lib.engineSearches, 2);
    } finally {
      await lib.close();
    }
  });

  // Catches: a search that joins a run of the index as it was before a change.
  test('a changed index: the same request starts its own search', () async {
    final (lib, source) = await openWithUser();
    try {
      SearchOptions options() => SearchOptions(lineRegex: r'/^w1 /');
      final before = (await lib.search(options()).last).hitCount;
      await lib.releaseMemory();
      final held = holdTexts(source);
      final first = lib.search(options()).last;
      await held.reached;
      await lib.updateUserDocuments(put: [UserDocuments.fromText('c:/new.txt', 'w1 alpha new')]);
      final second = lib.search(options()).last;
      await Future<void>.delayed(const Duration(milliseconds: 50));
      held.release();
      expect((await first).hitCount, before);
      expect((await second).hitCount, before + 1);
      expect(lib.engineSearches, 3);
    } finally {
      await lib.close();
    }
  });

  // Catches: single lines that find their neighbours, or a user document's
  // lines left out.
  test('a search in single lines of a book, a user document included', () async {
    final (lib, _) = await openWithUser();
    try {
      final (_, all) = await searchRows(lib, words());
      final user = (await lib.documents()).firstWhere((d) => d.key.endsWith('a.txt')).bookId;
      final wanted = {(2, 3), (2, 9), (5, 0), (user, 1)};
      final (list, rows) =
          await searchRows(lib, words()..lineRanges = [for (final (book, line) in wanted) (book, line, line)]);
      expect({for (final h in rows) (h.bookId, h.lineIndex)}, wanted);
      expect(rows.map((h) => h.lineId), [for (final h in all) if (wanted.contains((h.bookId, h.lineIndex))) h.lineId]);
      expect(list.hitCount, wanted.length);
    } finally {
      await lib.close();
    }
  });

  // Catches: the forms of one word given to another, a word without a match
  // left out (the lists then no longer follow the words), forms of a list that
  // are not those of its hits.
  test('the forms each word matched, in the words\' order', () async {
    final (lib, _) = await open();
    try {
      SearchOptions options() => SearchOptions(terms: ftsTerms('w* al*'));
      final lists = await lib.search(options()).toList();
      expect([for (final l in lists) if (!l.complete) ...l.wordTerms], isEmpty);
      final list = lists.last;
      expect([for (final g in list.wordTerms) g.toSet()], [
        {'w1', 'w2', 'w3', 'w4'},
        {'alpha'}
      ]);
      expect({for (final g in list.wordTerms) ...g}, list.terms.toSet());
      // the held list of a repeated search has them too
      expect((await lib.search(options()).last).wordTerms, list.wordTerms);
      expect(lib.engineSearches, 1);
      expect((await lib.search(SearchOptions(terms: ftsTerms('alpha | nowhere'))).last).wordTerms, [
        ['alpha']
      ]);
    } finally {
      await lib.close();
    }
  });

  // Catches: marks other than the row's own, a text that does not match
  // marked, a search run for them, and marks read from a closed library.
  test('the marks of a search in given texts are those of its rows', () async {
    final (lib, source) = await open();
    try {
      final (list, rows) = await searchRows(lib, words('"delta omega"'));
      final reads = source.reads;
      final lines = [for (final h in rows) h.text.split('\n')];
      expect(lines.map((l) => l.length), everyElement(2));
      final marks = await lib.marks(list, [for (final l in lines) l.first], next: [for (final l in lines) l.last]);
      expect(marks.map(_snippet), rows.map((h) => _snippet(h.snippet)));

      const text = 'alpha beta alpha', none = 'beta';
      Future<List<Object?>> starts(SnippetMatchMode mode) async => [
            for (final s in await lib.marks(await lib.search(words(), matchMode: mode).last, const [none, text]))
              s?.marks.map((m) => (m.start, m.length)).toList()
          ];
      expect((await starts(SnippetMatchMode.bestWindow)).first, isNull);
      expect(await starts(SnippetMatchMode.allMatches), [
        null,
        [(0, 5), (11, 5)]
      ]);
      expect(lib.engineSearches, 2);
      expect(source.reads, reads, reason: 'the host gave the texts');
      expect(await lib.marks(list, const []), isEmpty);
      await expectLater(lib.marks(list, const [text], next: const []), throwsArgumentError);

      // asked for before the close: answered; after it: refused
      final asked = lib.marks(list, [lines.first.first], next: [lines.first.last]);
      final closing = lib.close();
      expect(_snippet((await asked).single), _snippet(rows.first.snippet));
      await closing;
      await expectLater(lib.marks(list, const [text]), throwsA(isA<SearchEndedError>()));
    } finally {
      await lib.close();
    }
  });

  // Catches: marks of a list that still runs, which wait for its end.
  test('marks while the search runs', () async {
    final (lib, source) = await open(large: true);
    try {
      final (first: first, joined: joined, release: release) = await joinHeld(lib, source);
      expect((await lib.marks(joined.current, const ['w1 alpha', 'w2 alpha'])).map((s) => s != null), [true, false]);
      release();
      await Future.wait([first.cancel(), joined.cancel()]);
    } finally {
      await lib.close();
    }
  });

  // Catches: another program's commit not seen, a reload without one, titles
  // of before the change, and a held list given for the changed index.
  test('info, and a reload only when another program changed the index', () async {
    final idx = '${tmp.path}/changed-idx';
    await SeforimLibrary.buildOrUpdateIndex(SeforimDb.opener(small), idx, nativePath: native).toList();
    final source = _Titles(SeforimDb.open(small));
    final lib = await SeforimLibrary.open(idx,
        source: source, opener: SeforimDb.opener(small), closeSource: true, nativePath: native);
    try {
      final before = await lib.search(words()).last;
      final info = await lib.info();
      expect((info.numLines, info.textParts), (before.hitCount, false));
      expect(info.payload, isNotNull);
      expect(await lib.reloadIfChanged(), isFalse);
      expect(source.titleReads, 1);

      final other = SeforimIndex.open(idx);
      final writer = other.openWriter()..deleteBook(3);
      writer
        ..commit(info.payload)
        ..close();
      other.close();
      expect(await lib.reloadIfChanged(), isTrue);
      expect(await lib.reloadIfChanged(), isFalse);
      final after = await lib.search(words()).last;
      expect(after.hitCount, before.hitCount - before.counts!.byBook[3]!);
      expect((await lib.info()).numLines, after.hitCount);
      await lib.bookTitles();
      expect(source.titleReads, 2);
      // the list of before still gives its rows
      expect((await lib.rows(before, 0, 5)).map((h) => h.snippet), everyElement(isNotNull));

      // a change while the titles are read: they are read again
      await lib.reload();
      source.onTitles = lib.reload;
      await lib.bookTitles();
      source.onTitles = null;
      await lib.bookTitles();
      expect(source.titleReads, 4);
    } finally {
      await lib.close();
    }
  });

  group('identical text', () {
    late String db, idx;
    late List<String> texts;
    const lines = 12000;

    setUpAll(() async {
      db = '${tmp.path}/same.db';
      idx = '${tmp.path}/same-idx';
      final random = Random(11);
      final long = [for (var i = 0; i < 700; i++) 'alpha $_said ${'אבגדהוזחטיכלמנסעפצ'[i % 17]}$i'];
      texts = [
        for (var i = 0; i < lines; i++)
          switch (random.nextInt(4)) {
            0 => 'alpha אמר רבי', // too short: never grouped
            1 => '<b>${long[random.nextInt(700)].replaceAll(' ', ', ')}</b>.',
            _ => long[random.nextInt(700)],
          }
      ];
      _createDb(db, (d) => _fillLines(d, texts));
      await SeforimLibrary.buildOrUpdateIndex(SeforimDb.opener(db), idx, nativePath: native).toList();
    });

    /// The groups of [ids], made one line after the other from the whole texts:
    /// first line, size, siblings.
    List<String> simple(List<int> ids, String Function(int) textOf) {
      final groups = <Object, List<int>>{};
      for (final id in ids) {
        final hash = lineDedupHash(textOf(id));
        (groups[hash == 0 ? (id,) : hash] ??= []).add(id);
      }
      return [for (final g in groups.values) '${g.first} x${g.length} ${g.skip(1).take(mergedSiblingsCap)}'];
    }

    Future<List<String>> grouped(SeforimLibrary lib, ResultList list) async => [
          for (final h in await lib.rows(list, 0, list.length)) '${h.lineId} x${h.groupSize} ${h.siblings.map((s) => s.lineId)}'
        ];

    // Catches: a key given to another hit (the readers read in the order of the
    // ids, in parts), a user line without its own text, a group cut between
    // two reads or two readers.
    test('the groups equal those of the whole texts, in both orders, also regrouped and while it runs', () async {
      final lib = await SeforimLibrary.open(idx,
          source: SeforimDb.open(db), opener: SeforimDb.opener(db), closeSource: true, nativePath: native);
      try {
        await lib.openUserIndex('${tmp.path}/same-user', create: true);
        final user = [for (var i = 0; i < 3000; i++) texts[i * 3]];
        await lib.updateUserDocuments(put: [UserDocuments.fromText('c:/same.txt', user.join('\n'))]);
        for (final order in [ResultsOrder.catalog, ResultsOrder.relevance]) {
          SearchOptions options() => words()..order = order;
          final plain = await lib.search(options()).last;
          expect(plain.length, lines + user.length);
          final hits = await lib.rows(plain, 0, plain.length);
          final textOf = {for (final h in hits) h.lineId: h.text};
          final want = simple([for (final h in hits) h.lineId], (id) => textOf[id] ?? '');
          expect(want.length, inInclusiveRange(700, lines));

          final regrouped = await lib.search(options(), grouping: Grouping.identicalText).last;
          expect(regrouped.groupCount, want.length);
          expect(await grouped(lib, regrouped), want);

          await lib.releaseMemory();
          final searches = lib.engineSearches;
          final (whole, joined) = await (
            lib.search(options(), grouping: Grouping.identicalText).last,
            lib.search(options(), grouping: Grouping.identicalText).last,
          ).wait;
          expect(lib.engineSearches, searches + 1);
          expect(await grouped(lib, whole), want);
          expect(await grouped(lib, joined), want);
        }
      } finally {
        await lib.close();
      }
    });

    // Catches: a data source of the grouping left open (Windows then refuses to
    // replace the database), or opened again for a grouping held already.
    test('its data sources are closed with it: at its end, when it is cancelled, when the library closes', () async {
      final events = ReceivePort();
      final opened = <Object?>[];
      events.listen(opened.add);
      Future<void> settled() => Future<void>.delayed(const Duration(milliseconds: 50));
      int open() => opened.where((e) => e == 'open').length - opened.where((e) => e == 'close').length;
      final lib = await SeforimLibrary.open(idx,
          source: SeforimDb.open(db), opener: _noted(db, events.sendPort), closeSource: true, nativePath: native);
      try {
        await lib.search(words(), grouping: Grouping.identicalText).last;
        await settled();
        final first = opened.length;
        expect(first, greaterThan(1));
        expect(open(), 0);
        await lib.search(words(), grouping: Grouping.identicalText).last;
        await settled();
        expect(opened.length, first, reason: 'a grouping made once is held');

        await lib.releaseMemory();
        final token = SearchCancelToken();
        final cancelled = StreamIterator(lib.search(words(), grouping: Grouping.identicalText, cancel: token));
        expect(await cancelled.moveNext(), isTrue);
        token.cancel();
        await expectLater(() async {
          while (await cancelled.moveNext()) {}
        }(), throwsA(isA<SearchCancelledException>()));
        await settled();
        expect(open(), 0);

        await lib.releaseMemory();
        final ended = StreamIterator(lib.search(words(), grouping: Grouping.identicalText));
        expect(await ended.moveNext(), isTrue);
        final closing = lib.close();
        await expectLater(() async {
          while (await ended.moveNext()) {}
        }(), throwsA(isA<SearchEndedError>()));
        await closing;
        await settled();
        expect(open(), 0);
      } finally {
        await lib.close();
        events.close();
      }
    });

    // Catches: a search that hangs, or gives rows, when the texts cannot be read.
    test('an error of its data source ends the search with it', () async {
      final lib = await SeforimLibrary.open(idx,
          source: SeforimDb.open(db), opener: SeforimDb.opener('${tmp.path}/none.db'), closeSource: true, nativePath: native);
      try {
        await expectLater(lib.search(words(), grouping: Grouping.identicalText).last, throwsA(isA<SqliteException>()));
        expect((await lib.search(words()).last).length, lines);
      } finally {
        await lib.close();
      }
    });
  });

  group('hits the texts decide, read on other isolates', () {
    late String db, plainIdx, partsIdx, pairs, pairsIdx;
    late List<String> texts;
    const lines = 12000;
    SearchOptions regex({int? maxHits}) => SearchOptions(lineRegex: r'/alpha, beta$/', maxHits: maxHits);

    setUpAll(() async {
      db = '${tmp.path}/regex.db';
      plainIdx = '${tmp.path}/regex-idx';
      partsIdx = '${tmp.path}/regex-parts';
      pairs = '${tmp.path}/pairs.db';
      pairsIdx = '${tmp.path}/pairs-idx';
      final random = Random(5);
      // the comma is in no index: every line is a candidate, about half pass
      texts = [
        for (var i = 0; i < lines; i++)
          switch (random.nextInt(6)) {
            0 => 'w$i FOOTNOTE alpha, beta',
            1 => 'w$i alpha, beta<sup class="footnote-marker">1</sup>',
            2 => '<b>w$i</b> $_said alpha, beta',
            _ => 'w$i alpha beta',
          }
      ];
      _createDb(db, (w) {
        _fillLines(w, texts);
        for (var i = 1; i <= lines; i += 13) {
          w.execute('INSERT INTO line_note VALUES (?, 0, 3, 1, ?)', [i, i.isEven ? 'alpha, beta' : 'alpha beta']);
        }
      });
      _createDb(
          pairs,
          (w) => _fillLines(w, [
                for (var i = 0; i < lines; i++)
                  const ['w1 alpha', 'beta w2', 'alpha beta', 'beta w1 alpha'][random.nextInt(4)]
              ]));
      Future<void> build(String path, String idx, IndexOptions options) =>
          SeforimLibrary.buildOrUpdateIndex(SeforimDb.opener(path), idx, options: options, nativePath: native).toList();
      await build(db, plainIdx, const IndexOptions());
      await build(db, partsIdx, const IndexOptions(textParts: true));
      await build(pairs, pairsIdx, const IndexOptions(positions: false));
    });

    /// Each read of [source] takes a while, so the readers start before this
    /// isolate has read everything itself.
    void slow(RecordingSource source) =>
        source.onTexts = (_) => source.hold = Future<void>.delayed(const Duration(milliseconds: 100));
    void fast(RecordingSource source) => source
      ..onTexts = null
      ..hold = null;

    /// The rows of [options] equal those of one plain engine search given all
    /// the texts at once; also cut by a cap, and counted.
    Future<void> equalsWhole(SeforimLibrary lib, RecordingSource source, SearchOptions Function({int? maxHits}) options) async {
      final want = await _expected(lib, options(), null);
      final candidates = await lib.worker.search(options());
      expect(want.length, inExclusiveRange(3000, candidates.hitCount));
      await candidates.close();

      slow(source);
      final list = await lib.search(options()).last;
      fast(source);
      expect((list.length, list.hitCount, list.truncated), (want.length, want.length, false));
      final rows = [for (var at = 0; at < list.length; at += 500) ...await lib.rows(list, at, 500)];
      expect([for (final h in rows) _card(h)], want);

      slow(source);
      final counts = await lib.counts(options());
      fast(source);
      expect((counts.total, counts.exact), (want.length, true));
      expect(counts.byBook.values.fold<int>(0, (a, b) => a + b), want.length);

      // the cap is met while later reads are underway
      slow(source);
      final cut = await lib.search(options(maxHits: 2500)).last;
      fast(source);
      expect((cut.length, cut.truncated), (2500, true));
      expect([for (final h in await lib.rows(cut, 0, 2500)) _card(h)], want.take(2500));
    }

    // Catches: a hit lost, doubled or out of order between two reads or two
    // readers; a line checked without its notes or with another line's text; a
    // user line or a notes line without its text; hits past the cap kept.
    for (final parts in [false, true]) {
      for (final bytes in [true, false]) {
        test('the hits of one whole check, in order: ${parts ? 'lines of parts' : 'notes books'}, '
            '${bytes ? 'seforim.db' : 'a source of strings'}', () async {
          final events = ReceivePort();
          var opens = 0;
          events.listen((e) => opens += e == 'open' ? 1 : 0);
          final source = _TextSource(SeforimDb.open(db));
          final lib = await SeforimLibrary.open(parts ? partsIdx : plainIdx,
              source: source,
              opener: bytes ? SeforimDb.opener(db) : _noted(db, events.sendPort),
              closeSource: true,
              nativePath: native);
          try {
            await lib.openUserIndex('${tmp.path}/regex-user-$parts-$bytes', create: true);
            await lib.updateUserDocuments(put: [UserDocuments.fromText('c:/r.txt', texts.take(1500).join('\n'))]);
            await equalsWhole(lib, source, regex);
            if (!bytes) expect(opens, greaterThan(0), reason: 'the readers read');
          } finally {
            await lib.close();
            events.close();
          }
        });
      }
    }

    // Catches: a part's line ids given back as another part's, or the lines of
    // a part without bytes left out.
    test('the hits of one whole check: two databases, one of them read as strings', () async {
      final idx = '${tmp.path}/regex-two';
      final both = CompositeSeforimDataSource.opener([
        (slot: 0, open: SeforimDb.opener(db)),
        (slot: 2, open: SeforimDb.opener(db)),
      ]);
      await SeforimLibrary.buildOrUpdateIndex(both, idx, nativePath: native).toList();
      final source = RecordingSource(both());
      final lib = await SeforimLibrary.open(idx,
          source: source,
          opener: CompositeSeforimDataSource.opener([
            (slot: 0, open: SeforimDb.opener(db)),
            (slot: 2, open: _strings(db)),
          ]),
          closeSource: true,
          nativePath: native);
      try {
        await equalsWhole(lib, source, regex);
      } finally {
        await lib.close();
      }
    });

    // Catches: a hit over two lines checked without its next line, or with
    // another hit's.
    test('hits over two lines on an index without positions', () async {
      final source = RecordingSource(SeforimDb.open(pairs));
      final lib = await SeforimLibrary.open(pairsIdx,
          source: source, opener: SeforimDb.opener(pairs), closeSource: true, nativePath: native);
      try {
        SearchOptions options() => SearchOptions(terms: ftsTerms('"alpha beta"'), crossLine: true);
        final want = await _expected(lib, options(), null);
        expect(want.where((c) => !c.contains('>null ')).length, greaterThan(1000));
        slow(source);
        final list = await lib.search(options()).last;
        fast(source);
        expect(list.length, want.length);
        expect([
          for (var at = 0; at < list.length; at += 500)
            for (final h in await lib.rows(list, at, 500)) _card(h)
        ], want);
        expect((await lib.counts(options())).total, want.length);
      } finally {
        await lib.close();
      }
    });

    // Catches: isolates started for a search the first reads decide.
    test('a short search starts no reader', () async {
      final events = ReceivePort();
      final opens = <Object?>[];
      events.listen(opens.add);
      final lib = await SeforimLibrary.open(smallIdx,
          source: SeforimDb.open(small), opener: _noted(small, events.sendPort), closeSource: true, nativePath: native);
      try {
        expect((await lib.search(SearchOptions(lineRegex: r'/^w1 alpha/')).last).length, greaterThan(0));
        await Future<void>.delayed(const Duration(milliseconds: 50));
        expect(opens, isEmpty);
      } finally {
        await lib.close();
        events.close();
      }
    });

    // Catches: a reader (its data source) left open by a search that ended, was
    // left or cancelled, or whose library closed; a stopped search held as whole.
    test('its data sources are closed with it: at its end, cancelled, left, on close', () async {
      final events = ReceivePort();
      var open = 0;
      Completer<void>? first;
      events.listen((e) {
        open += e == 'open' ? 1 : -1;
        if (first case final f? when !f.isCompleted) f.complete();
      });
      Future<void> allClosed() async {
        final waited = Stopwatch()..start();
        do {
          await Future<void>.delayed(const Duration(milliseconds: 50));
        } while (open != 0 && waited.elapsedMilliseconds < 5000);
        expect(open, 0);
      }

      final source = RecordingSource(SeforimDb.open(db));
      final lib = await SeforimLibrary.open(plainIdx,
          source: source,
          opener: _noted(db, events.sendPort, delay: const Duration(milliseconds: 50)),
          closeSource: true,
          nativePath: native);
      try {
        slow(source);
        final whole = (await lib.search(regex()).last).length;
        await allClosed();

        await lib.releaseMemory();
        final token = SearchCancelToken();
        final cancelAt = first = Completer<void>();
        final cancelled = lib.search(regex(), cancel: token).last;
        unawaited(cancelAt.future.then((_) => token.cancel()));
        await expectLater(cancelled, throwsA(isA<SearchCancelledException>()));
        await allClosed();
        expect(lib.heldSearches, 0);

        final leaveAt = first = Completer<void>();
        final left = lib.search(regex()).listen((_) {});
        await leaveAt.future;
        await left.cancel();
        await allClosed();
        expect(lib.heldSearches, 0);

        expect((await lib.search(regex()).last).length, whole, reason: 'the next search runs whole');
        await allClosed();

        await lib.releaseMemory();
        final closeAt = first = Completer<void>();
        final ended = expectLater(lib.search(regex()).last, throwsA(isA<SearchEndedError>()));
        await closeAt.future;
        await lib.close();
        await ended;
        await allClosed();
      } finally {
        await lib.close();
        events.close();
      }
    });

    // Catches: a close that completes while the count's isolates still hold the
    // database open.
    test('a count is ended by close, its data sources closed', () async {
      final events = ReceivePort();
      var open = 0;
      final first = Completer<void>();
      events.listen((e) {
        open += e == 'open' ? 1 : -1;
        if (!first.isCompleted) first.complete();
      });
      final source = RecordingSource(SeforimDb.open(db));
      final lib = await SeforimLibrary.open(plainIdx,
          source: source,
          opener: _noted(db, events.sendPort, delay: const Duration(milliseconds: 50)),
          closeSource: true,
          nativePath: native);
      try {
        slow(source);
        final ended = expectLater(lib.counts(regex()), throwsA(isA<SearchEndedError>()));
        await first.future;
        await lib.close();
        // only what the isolates told before their end is still on its way
        await Future<void>.delayed(Duration.zero);
        expect(open, 0);
        await ended;
      } finally {
        await lib.close();
        events.close();
      }
    });

    // Catches: each search with isolates of its own; a search that ends the
    // readers another one still uses.
    test('searches at once share the readers', () async {
      final events = ReceivePort();
      var open = 0, most = 0;
      final first = Completer<void>();
      events.listen((e) {
        open += e == 'open' ? 1 : -1;
        if (open > most) most = open;
        if (!first.isCompleted) first.complete();
      });
      final source = RecordingSource(SeforimDb.open(db));
      final lib = await SeforimLibrary.open(plainIdx,
          source: source,
          opener: _noted(db, events.sendPort, delay: const Duration(milliseconds: 20)),
          closeSource: true,
          nativePath: native);
      try {
        final want = (await _expected(lib, regex(), null)).length;
        final wantGroups = (await _expected(lib, words(), Grouping.identicalText)).length;
        slow(source);
        final token = SearchCancelToken();
        final cancelled =
            expectLater(lib.search(SearchOptions(lineRegex: r'/w\d+ alpha, beta$/'), cancel: token).last, throwsA(isA<SearchCancelledException>()));
        unawaited(first.future.then((_) => token.cancel()));
        final (whole, grouped, capped) = await (
          lib.search(regex()).last,
          lib.search(words(), grouping: Grouping.identicalText).last,
          lib.search(regex(maxHits: 3500)).last,
        ).wait;
        await cancelled;
        expect((whole.length, grouped.length, capped.length), (want, wantGroups, 3500));
        await lib.close();
        await Future<void>.delayed(Duration.zero);
        expect(open, 0);
        expect(most, inInclusiveRange(1, 4));
      } finally {
        await lib.close();
        events.close();
      }
    });

    // Catches: a grouping handed to the readers as a few long jobs, which a
    // search's read then waits behind; keys put with other lines.
    test("a search's read is not held by a grouping of many lines", () async {
      final events = ReceivePort();
      final readers = LineReaders(_noted(db, events.sendPort, delay: const Duration(milliseconds: 20)), (_) {});
      try {
        const times = 5; // 60 jobs of 1,000 lines
        final ids = Int64List.fromList([for (var t = 0; t < times; t++) for (var i = lines; i > 0; i--) i]);
        var grouped = false;
        final keys = readers.open().ofLines(ids).whenComplete(() => grouped = true);
        final search = readers.open()..start();
        while (!search.ready) {
          await Future<void>.delayed(const Duration(milliseconds: 1));
        }
        await Future.wait([
          for (var r = 0; r < LineReaders.most; r++)
            search.lines((lines: Int64List.fromList([1, 2]), next: null, given: const {}, textParts: false)),
        ]);
        expect(grouped, isFalse);
        final want = [for (var i = lines; i > 0; i--) lineDedupHash(texts[i - 1])];
        expect([for (final part in await keys) ...part], [for (var t = 0; t < times; t++) ...want]);
      } finally {
        await readers.close();
        events.close();
      }
    });

    // Catches: the hits collected where the engine counts them alone.
    test('a count the query decides runs no search, also without positions', () async {
      final lib = await SeforimLibrary.open(pairsIdx,
          source: SeforimDb.open(pairs), opener: SeforimDb.opener(pairs), closeSource: true, nativePath: native);
      try {
        final counts = await lib.counts(words());
        expect((lib.engineSearches, lib.heldSearches), (0, 0));
        final list = await lib.search(words()).last;
        expect((counts.total, counts.exact), (list.hitCount, true));
        expect(counts.byBook, list.counts!.byBook);
      } finally {
        await lib.close();
      }
    });

    // Catches: a count that searches again what is held or running, and a
    // declined search counted as an exact 0.
    test('a count takes the totals of the same search, held or running', () async {
      final lib = await SeforimLibrary.open(plainIdx,
          source: SeforimDb.open(db), opener: SeforimDb.opener(db), closeSource: true, nativePath: native);
      try {
        final (list, counts) = await (lib.search(regex(), matchMode: SnippetMatchMode.allMatches).last, lib.counts(regex())).wait;
        expect(lib.engineSearches, 1);
        expect((counts.total, counts.exact), (list.hitCount, true));
        expect((await lib.counts(regex())).total, list.hitCount);
        expect(lib.engineSearches, 1);

        // no indexable term: declined, as over an expansion cap
        SearchOptions declined() => SearchOptions(terms: ftsTerms('!!!'), substring: true);
        expect((await lib.worker.count(declined())).declined, isTrue);
        expect((await lib.counts(declined())).exact, isFalse);
        expect((await lib.search(declined()).last).counts!.exact, isFalse);
        expect((await lib.counts(declined())).exact, isFalse, reason: 'from the held search');
      } finally {
        await lib.close();
      }
    });

    // Catches: a row that cannot be decoded, read on another isolate and told
    // to nobody.
    test('the rows the readers could not decode are in the caller\'s source', () async {
      final bad = '${tmp.path}/bad-rows.db';
      _createDb(bad, (w) {
        _fillLines(w, ['good', 'cut', 'good']);
        w.execute("UPDATE line SET content = X'28B52FFD' WHERE id = 2"); // a zstd frame cut short
      });
      final both = CompositeSeforimDataSource.opener([(slot: 1, open: SeforimDb.opener(bad))]);
      for (final opener in [SeforimDb.opener(bad), both]) {
        final source = opener();
        Set<int> unreadable() =>
            source is SeforimSqlDb ? source.unreadableLineIds : (source as CompositeSeforimDataSource).unreadableLineIds;
        final readers = LineReaders(opener, (ids) => recordUnreadable(source, ids));
        try {
          int id(int line) => source is SeforimSqlDb ? line : compositeLineId(1, line);
          final lines = Int64List.fromList([id(1), id(2), id(3)]);
          final reads = readers.open();
          final batch = await reads.lines((lines: lines, next: null, given: const {}, textParts: false));
          expect(batch.lengths, [4, 0, 4]);
          expect(unreadable(), {id(2)});
          if (source is SeforimSqlDb) source.clearUnreadable();
          if (source is CompositeSeforimDataSource) source.clearUnreadable();
          await reads.ofLines(lines); // the keys of a grouping
          expect(unreadable(), {id(2)});
        } finally {
          await readers.close();
          source.close();
        }
      }
    });

    // Catches: a next line without a text checked as an empty line; a U+FEFF of
    // the text lost where the line is laid out.
    test('readLines: absent lines, a next line without a text, a second BOM', () async {
      final path = '${tmp.path}/bom.db';
      _createDb(path, (w) => _fillLines(w, ['\uFEFF\uFEFFfootnote', 'x']));
      final db = SeforimDb.open(path);
      try {
        final text = db.lineTexts([1])[1]!;
        Future<LineBatch> read(SeforimDataSource source, bool textParts) => readLines(source, (
              lines: Int64List.fromList([1, 2, 99]),
              next: Int64List.fromList([2, 99, -1]),
              given: const {},
              textParts: textParts,
            ));
        for (final source in <SeforimDataSource>[db, _TextSource(db)]) {
          for (final parts in [false, true]) {
            expect((await read(source, parts)).lengths, [utf8.encode(text).length, 1, 1, -1, 0, -1]);
          }
        }
      } finally {
        db.close();
      }
    });

    // Catches: a search that hangs, or is held without the hits of a read that
    // failed.
    for (final (name, opener, error) in [
      ('of its opening', () => SeforimDb.opener('${tmp.path}/none.db'), isA<SqliteException>()),
      ('of a later read', () => _failing(db), isA<StateError>().having((e) => e.message, 'message', 'no texts')),
    ]) {
      test('an error on another isolate ends the search with it: $name', () async {
        final source = RecordingSource(SeforimDb.open(db));
        final lib =
            await SeforimLibrary.open(plainIdx, source: source, opener: opener(), closeSource: true, nativePath: native);
        try {
          slow(source);
          await expectLater(lib.search(regex()).last, throwsA(error));
          expect(lib.heldSearches, 0);
          await expectLater(lib.counts(regex()), throwsA(error));
          fast(source);
          expect((await lib.search(words()).last).length, greaterThanOrEqualTo(lines));
        } finally {
          await lib.close();
        }
      });
    }
  });
}

/// Opens [path] and tells [events] of each open and close.
SeforimDataSourceOpener _noted(String path, SendPort events, {Duration delay = Duration.zero}) =>
    () => _NotedSource(SeforimDb.open(path), events, delay);

/// Opens [path] as a source that gives its lines as strings only.
SeforimDataSourceOpener _strings(String path) => () => _TextSource(SeforimDb.open(path));

/// Opens [path] as a source whose second read of line texts fails.
SeforimDataSourceOpener _failing(String path) => () {
      final source = _TextSource(SeforimDb.open(path));
      return source
        ..onTexts = (_) {
          if (source.textReads >= 2) throw StateError('no texts');
        };
    };

/// Counts the reads of the book titles; [onTitles] runs during one.
class _Titles extends RecordingSource {
  _Titles(super.inner);
  var titleReads = 0;
  Future<void> Function()? onTitles;
  @override
  Future<Map<int, String>> bookTitles() async {
    titleReads++;
    final titles = await inner.bookTitles();
    await onTitles?.call();
    return titles;
  }
}

/// Line texts as strings, and the notes per line.
class _TextSource extends RecordingSource implements LineNotesSource {
  _TextSource(super.inner);
  @override
  FutureOr<Map<int, List<LineNote>>> lineNoteRows(Iterable<int> lineIds) => (inner as LineNotesSource).lineNoteRows(lineIds);
}

class _NotedSource extends _TextSource {
  _NotedSource(super.inner, this.events, Duration delay) {
    events.send('open');
    if (delay > Duration.zero) onTexts = (_) => hold = Future<void>.delayed(delay);
  }
  final SendPort events;
  @override
  void close() {
    super.close();
    events.send('close');
  }
}
