// Footnotes are read only where there are any: which reads of `line_note` (and
// how many counts of the whole library) a build, an open and an update make,
// by the SQL they run, and that the results are those of a source that does
// not tell its own books apart (OwnBooksSource).
import 'dart:convert';
import 'dart:io';
import 'dart:math';
import 'dart:typed_data';

import 'package:otzaria_search/note_layout.dart' show namesFootnotes;
import 'package:otzaria_search/otzaria_search.dart';
import 'package:otzaria_search/seforim_db_sqlite.dart';
import 'package:sqlite3/sqlite3.dart';
import 'package:test/test.dart';

import 'support/fts_terms.dart';
import 'support/recording_source.dart';
import 'support/search_rows.dart';

String? _nativePath() {
  final env = Platform.environment['SEFORIM_SEARCH_NATIVE'];
  if (env != null && env.isNotEmpty) return env;
  var dir = Directory.current;
  for (var i = 0; i < 5; i++) {
    final f = File('${dir.path}/target/release/${SeforimNative.defaultFileName}');
    if (f.existsSync()) return f.path;
    dir = dir.parent;
  }
  return null;
}

/// The statements a database's connections ran.
class _Sql {
  final all = <(String, List<Object?>)>[];

  /// Reads of which books have notes, or of how many: the whole `line_note`.
  int get noteScans =>
      all.where((s) => s.$1.contains('FROM line_note') && (s.$1.contains('DISTINCT') || s.$1.contains('GROUP BY'))).length;

  /// Counts of the lines of every book.
  int get lineCounts => all.where((s) => s.$1.contains('FROM line GROUP BY bookId')).length;

  /// Counts of the lines (or notes) of one book.
  int get bookCounts => all.where((s) => s.$1.startsWith('SELECT COUNT(*)') && s.$1.contains('bookId = ?')).length;

  /// The lines looked up in `line_note`.
  List<int> get lookedUp => [
        for (final (sql, params) in all)
          if (sql.contains('FROM line_note') && sql.contains('n.lineId IN')) ...params.cast<int>()
      ];

  /// `line_note` is not read at all, but for the id guard's limits.
  bool get noNotesRead => !all.any((s) => s.$1.contains('FROM line_note') && !s.$1.startsWith('SELECT max('));
}

class _Connection implements SeforimSqlConnection {
  _Connection(this._inner, this._log);
  final SeforimSqlConnection _inner;
  final _Sql _log;
  @override
  List<List<Object?>> select(String sql, [List<Object?> params = const []]) {
    _log.all.add((sql, params));
    return _inner.select(sql, params);
  }

  @override
  void execute(String sql) => _inner.execute(sql);
  @override
  Uint8List decodeFrame(Uint8List frame) => _inner.decodeFrame(frame);
  @override
  void close() => _inner.close();
}

/// A host's source without [OwnBooksSource].
class _HostSource extends RecordingSource implements LineNotesSource {
  _HostSource(SeforimSqlDb super.inner);
  @override
  Map<int, List<LineNote>> lineNoteRows(Iterable<int> lineIds) => (inner as SeforimSqlDb).lineNoteRows(lineIds);
}

void main() {
  final native = _nativePath();
  late Directory tmp;
  late String dbPath;

  void sql(String statements) {
    final w = sqlite3.open(dbPath);
    w.execute(statements);
    w.close();
  }

  /// Books 1 (lines 1-3), 2 (4-6) and 3 (7-9); [notes]: on lines 1 and 2 of
  /// book 1 and line 9 of book 3, none in book 2.
  void createDb({bool notes = true}) {
    sql('''
CREATE TABLE category (id INTEGER PRIMARY KEY, parentId INTEGER, title TEXT, level INTEGER, orderIndex INTEGER);
CREATE TABLE book (id INTEGER PRIMARY KEY, categoryId INTEGER, title TEXT, orderIndex INTEGER, contentHash INTEGER);
CREATE TABLE line (id INTEGER PRIMARY KEY, bookId INTEGER, lineIndex INTEGER, content, heRef TEXT, tocEntryId INTEGER);
CREATE INDEX idx_line ON line(bookId, lineIndex);
CREATE TABLE line_note (lineId INTEGER NOT NULL, noteIndex INTEGER NOT NULL, charPos INTEGER, hasMarker INTEGER, body,
  PRIMARY KEY (lineId, noteIndex)) WITHOUT ROWID;
INSERT INTO category VALUES (1, NULL, 'c', 0, 1);
INSERT INTO book VALUES (1, 1, 'one', 1, 10), (2, 1, 'two', 2, 20), (3, 1, 'three', 3, 30);
INSERT INTO line VALUES (1, 1, 0, 'alpha beta', NULL, NULL), (2, 1, 1, 'alpha', NULL, NULL), (3, 1, 2, 'omega', NULL, NULL),
  (4, 2, 0, 'alpha', NULL, NULL), (5, 2, 1, 'kappa <sup class="footnote-marker">1</sup> alpha', NULL, NULL), (6, 2, 2, 'omega', NULL, NULL),
  (7, 3, 0, 'alpha', NULL, NULL), (8, 3, 1, 'omega', NULL, NULL), (9, 3, 2, 'alpha', NULL, NULL);
''');
    if (notes) {
      sql("INSERT INTO line_note VALUES (1, 0, 5, 0, 'gamma'), (1, 1, 5, 0, 'delta'), (2, 0, NULL, 0, 'gamma'), (9, 0, 2, 0, 'zeta')");
    }
  }

  setUp(() {
    SeforimNative.load(native);
    tmp = Directory.systemTemp.createTempSync('se_dart_note_reads_');
    dbPath = '${tmp.path}/seforim.db';
  });
  tearDown(() {
    try {
      tmp.deleteSync(recursive: true);
    } catch (_) {}
  });

  (SeforimSqlDb, _Sql) open() {
    final log = _Sql();
    final db = SeforimSqlDb(dbPath, (p) => _Connection(SqliteSeforimConnection.open(p), log));
    log.all.clear();
    return (db, log);
  }

  String payloadOf(String idx) {
    final index = SeforimIndex.open(idx, noMerge: true);
    try {
      return index.info().payload!;
    } finally {
      index.close();
    }
  }

  for (final textParts in [true, false]) {
    final options = IndexOptions(textParts: textParts);
    final mode = textParts ? 'lines of parts' : 'notes books';

    test('$mode: a build counts the library once and reads once which books have notes', () {
      createDb();
      final (db, log) = open();
      final idx = '${tmp.path}/idx';
      final totals = <int>{};
      buildIndexFromDb(db, idx, options: options, onProgress: (p) {
        if (p.stage == IndexBuildStage.indexing) totals.add(p.total);
      });
      db.close();
      expect(log.noteScans, 1);
      expect(log.lineCounts, 1);
      expect(log.bookCounts, 0);
      expect(totals, {textParts ? 9 : 13}); // the lines fed, notes books' too
      // book 2 has no notes: none of its lines is looked up
      expect(log.lookedUp.toSet(), textParts ? {1, 2, 3, 7, 8, 9} : isEmpty);
    });

    test('$mode: opening, asking for changes and an update that finds none', () async {
      createDb();
      final idx = '${tmp.path}/idx';
      final (db, log) = open();
      buildIndexFromDb(db, idx, options: options);
      db.close();

      // the stamp of the order needs the notes books only where they take positions
      final (asked, askedLog) = open();
      var index = SeforimIndex.open(idx);
      expect(bookUpdateNeeded(index, asked), isFalse);
      expect(askedLog.noteScans, textParts ? 0 : 1);
      expect(askedLog.lineCounts, 0);
      final none = updateChangedBooks(index, asked);
      expect((none.applicable, none.changed, none.added, none.removed, none.repack), (true, 0, 0, 0, false));
      expect(askedLog.noteScans, textParts ? 0 : 1); // the set of the same opening
      expect(askedLog.lineCounts, 0);
      if (textParts) expect(askedLog.noNotesRead, isTrue);
      asked.close();
      expect(log.noteScans, 1);

      // one book changed: the library is counted once
      sql("UPDATE line SET content = 'alpha sigma' WHERE id = 4; UPDATE book SET contentHash = 21 WHERE id = 2");
      final (changed, changedLog) = open();
      final r = updateChangedBooks(index, changed);
      expect((r.changed, r.repack, r.linesWritten), (1, false, 3));
      expect(changedLog.lineCounts, 1);
      expect(changedLog.noteScans, textParts ? 0 : 1);
      changed.close();
      index.waitBackgroundMerge();
      index.close();

      final (source, openLog) = open();
      final lib = await SeforimLibrary.open(idx,
          source: source, opener: SeforimDb.opener(dbPath), closeSource: true, nativePath: native);
      try {
        expect(openLog.noNotesRead, isTrue); // the titles of the pages need none
        final hits = (await searchRows(lib, SearchOptions(terms: ftsTerms('gamma')))).$2;
        expect([for (final h in hits) h.lineId], textParts ? [1, 2] : [noteLineId(1, 0), noteLineId(2, 0)]);
        expect({for (final h in hits) h.bookTitle}, {textParts ? 'one' : '${SeforimSqlDb.notesTitlePrefix} one'});
        expect(openLog.noteScans, 0);
        expect((await lib.bookTitles()).keys.toSet(), {1, 2, 3, if (!textParts) ...[notesBookId(1), notesBookId(3)]});
        expect(openLog.noteScans, textParts ? 0 : 1);
      } finally {
        await lib.close();
      }
    });

    test('$mode: the same index from a source that does not tell its own books', () async {
      for (final notes in [true, false]) {
        dbPath = '${tmp.path}/seforim_$notes.db';
        createDb(notes: notes);
        final ours = '${tmp.path}/ours_$notes', host = '${tmp.path}/host_$notes';
        final own = SeforimDb.open(dbPath), other = _HostSource(SeforimDb.open(dbPath));
        expect(fedBookOrder(own, null, textParts), fedBookOrder(other, null, textParts));
        expect(fedBookOrder(own, [3], textParts), fedBookOrder(other, [3], textParts));
        List<Object?> fed(SeforimDataSource db, {required bool ask}) => [
              for (final b in fedBookOrder(db, null, textParts))
                for (final d in bookLineDocuments(db, b, 0,
                    textParts: textParts, mayHaveNotes: !ask || !textParts || (db as OwnBooksSource).bookHasNotes(b)))
                  (d.lineId, d.bookId, d.position, d.noCross, d.sectionOf, d.indexedText)
            ];
        expect(fed(own, ask: true), fed(other, ask: false));
        buildIndexFromDb(own, ours, options: options);
        buildIndexFromDb(other, host, options: options);
        expect(payloadOf(ours), payloadOf(host));
        own.close();
        other.close();

        Future<List<Object?>> rows(String idx, SeforimDataSource source) async {
          final lib = await SeforimLibrary.open(idx,
              source: source, opener: SeforimDb.opener(dbPath), closeSource: true, nativePath: native);
          try {
            return [
              for (final q in ['alpha', 'gamma', 'omega', 'zeta'])
                for (final h in (await searchRows(lib, SearchOptions(terms: ftsTerms(q)))).$2)
                  (q, h.lineId, h.bookId, h.bookTitle, h.text)
            ];
          } finally {
            await lib.close();
          }
        }

        expect(await rows(ours, SeforimDb.open(dbPath)), await rows(host, _HostSource(SeforimDb.open(dbPath))));
      }
    });
  }

  test('the books with notes are read once per opening, and again after a change', () {
    createDb();
    final (db, log) = open();
    expect(db.booksWithNotes(), {1, 3});
    expect([for (final b in [1, 2, 3]) db.bookHasNotes(b)], [true, false, true]);
    expect(db.catalogBookOrder(), [1, notesBookId(1), 2, 3, notesBookId(3)]);
    expect(log.noteScans, 1);
    sql("INSERT INTO line_note VALUES (5, 0, 0, 0, 'eta'); DELETE FROM line_note WHERE lineId = 9");
    expect(db.bookHasNotes(2), isTrue);
    expect(db.booksWithNotes(), {1, 2});
    expect(log.noteScans, 2);
    expect(db.bookLineCounts(), {1: 3, 2: 3, 3: 3, notesBookId(1): 3, notesBookId(2): 1});
    db.close();

    // the counts tell the set on their way
    final (counted, countedLog) = open();
    counted.bookLineCounts();
    expect(counted.booksWithNotes(), {1, 2});
    expect(countedLog.noteScans, 1);
    counted.close();
  });

  test('a note without an integer noteIndex is looked for only in its book', () {
    createDb();
    sql("INSERT INTO line_note VALUES (8, 'x', 0, 0, 'eta')");
    int looked(_Sql log) => log.all.where((s) => s.$1.startsWith('SELECT DISTINCT l.id')).length;
    final (db, log) = open();
    final skipped = <SkippedLine>[];
    buildIndexFromDb(db, '${tmp.path}/idx', onSkip: skipped.add);
    expect([for (final s in skipped) (s.bookId, s.lineId)], [(notesBookId(3), 8)]);
    expect(looked(log), 1); // book 3's, not book 1's
    db.close();
    // nothing known of the books: the book read is asked, not the whole library
    final (alone, aloneLog) = open();
    expect(() => alone.bookLines(notesBookId(3)).toList(), throwsFormatException);
    expect(alone.bookLines(notesBookId(1)), hasLength(3));
    expect((looked(aloneLog), aloneLog.noteScans - looked(aloneLog)), (2, 0));
    alone.close();
  });

  test('a composite tells its own books, of a part that does not too', () async {
    createDb();
    final src = CompositeSeforimDataSource(
        [CompositePart(0, SeforimDb.open(dbPath)), CompositePart(2, _HostSource(SeforimDb.open(dbPath)))]);
    final books = [1, 2, 3, for (final b in [1, 2, 3]) compositeBookId(2, b)];
    expect(src.ownBookOrder(), books);
    expect(src.ownBookLineCounts(), {for (final b in books) b: 3});
    final titles = await src.ownBookTitles();
    expect([for (final b in books) titles[b]], ['one', 'two', 'three', 'one', 'two', 'three']);
    expect(titles.containsKey(notesBookId(1)), isFalse);
    // the second part cannot tell which of its books have notes: any may
    expect([for (final b in books) src.bookHasNotes(b)], [true, false, true, true, true, true]);
    src.close();
  });

  test('the word footnote, in bytes and in strings', () {
    for (final (text, named) in [
      ('', false),
      ('footnot', false),
      ('foot note', false),
      ('footnote', true),
      ('<sup class="FootNote-marker">', true),
      ('\u05D0\u05D1 fofootnote', true),
      ('\u0146ootnote', false), // its low byte alone is an F
      ('FOOTNOTE', true),
    ]) {
      expect(namesFootnotes(text.codeUnits), named, reason: text);
      expect(namesFootnotes(utf8.encode(text)), named, reason: text);
    }
  });

  test('many notes of a line go where each goes alone, in any order of places', () {
    final random = Random(7);
    const pieces = ['a', 'bc ', '\u05D0\u05D1', '&amp;', '&nolimit ', '<b>', '</b>', '<br>', '\u{1F600}', '</i>', '<sup>1</sup>', '< '];
    const mark = '<i class="footnote">x</i>';
    for (var round = 0; round < 500; round++) {
      final line = [for (var i = random.nextInt(14); i >= 0; i--) pieces[random.nextInt(pieces.length)]].join();
      final places = ([for (var p = 0; p < 20; p++) p]..shuffle(random)).take(1 + random.nextInt(6)).toList();
      // each note alone: its offset, and whether it cuts a surrogate pair
      final alone = <(int, bool, int)>[];
      for (final (n, p) in places.indexed) {
        final out = rehydrateLineNotes(line, [LineNote(p, false, 'x')])!;
        final at = out.indexOf(mark);
        final cut = at > 0 && out.codeUnitAt(at - 1) == 0xFFFD;
        alone.add((cut ? at - 1 : at, cut, n));
      }
      alone.sort((a, b) => a.$1 != b.$1
          ? a.$1.compareTo(b.$1)
          : a.$2 != b.$2
              ? (a.$2 ? 1 : -1) // before the pair, then inside it
              : a.$3.compareTo(b.$3));
      final expected = StringBuffer();
      var last = 0;
      for (final (at, cut, n) in alone) {
        expected.write(line.substring(last, at));
        // distinct places: one place cuts a given pair
        expected.write('${cut ? '\uFFFD' : ''}<i class="footnote">n$n</i>${cut ? '\uFFFD' : ''}');
        last = cut ? at + 2 : at;
      }
      expected.write(line.substring(last));
      expect(rehydrateLineNotes(line, [for (final (n, p) in places.indexed) LineNote(p, false, 'n$n')]), '$expected',
          reason: '$line $places');
    }
  });

  test('the fingerprint of every kind of row is that of the text put together', () {
    int? fnv(List<int> text) {
      if (text.isEmpty) return null;
      var h = 0xcbf29ce484222325;
      for (final b in text) {
        h = (h ^ b) * 0x00000100000001b3;
      }
      return h == 0 ? 1 : h;
    }

    const bom = [0xEF, 0xBB, 0xBF];
    Uint8List bytes(List<Object> parts) =>
        Uint8List.fromList([for (final p in parts) ...p is String ? utf8.encode(p) : p as List<int>]);
    final uri = 'data:${'A' * 64}';
    for (final (rows, text) in [
      ([bytes(['alpha']), bytes(['beta\ngamma']), bytes([])], ['alpha\nbeta\ngamma\n']),
      ([bytes([bom, 'alpha']), bytes([bom, 'beta'])], [bom, 'alpha\n', bom, 'beta']),
      ([bytes(['a', [0xFF], 'b']), bytes(['\u05D0'])], ['a\uFFFDb\n\u05D0']), // bad UTF-8
      ([bytes(['x $uri!y'])], ['x !y']),
      ([bytes(['x data:AA!'])], ['x data:AA!']), // too short to be dropped
      ([bytes([bom, 'x data:AA!'])], ['x data:AA!']), // a BOM goes with a data URI only
    ]) {
      expect(libraryBookTextFingerprint(rows, const []), fnv(bytes(text)), reason: '$text');
    }

    // with notes: the bodies put back, the first BOM dropped, the other rows as they are
    const note = (lineIndex: 2, charPos: 2, hasMarker: false, body: 'n');
    final rows = [bytes([bom, 'alpha']), bytes(['beta\ngamma']), bytes([[0xFF], 'c'])];
    final laid = rehydrateInlineNotes('gamma', const [note])!;
    expect(laid, contains('n</i>'));
    expect(libraryBookTextFingerprint(rows, const [note]), fnv(utf8.encode('alpha\nbeta\n$laid\n\uFFFDc')));
  });
}
