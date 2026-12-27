// The host's seforim.db access, as the package's host helpers read it
// (SeforimLibrary, SeforimIndexBuilder, updateChangedBooks, the snippet-text
// cache). The package holds no SQLite code: a host plugs in ITS OWN database
// layer (one connection, its own sqlite library) by implementing
// [SeforimDataSource]; package:otzaria_search/seforim_db_sqlite.dart is the ready-made one.
import 'dart:async';
import 'dart:typed_data';

import 'note_layout.dart' show LineNote;

/// A line's book and line index ([SeforimDataSource.lineLocations]).
typedef LineLocation = ({int bookId, int lineIndex});

/// One line fed to an index build ([SeforimDataSource.bookLines]).
class DbLine {
  DbLine(this.id, this.bookId, this.lineIndex, this.tocEntryId, this.text);
  final int id, bookId, lineIndex, tocEntryId;
  final String text;
}

/// A snippet's TEXT (KitveiHakodesh Core's FtsSnippetText): the matched line
/// and, for a short window only, the plain context before and after it.
class SnippetText {
  SnippetText(this.lineId, this.text, this.before, this.after);
  final int lineId;
  final String text, before, after;
}

/// Every seforim.db read the package's host helpers make. Ids follow the
/// package's scheme: real line / book ids below 2^53 (the user range starts at 2^62); footnotes (schema 7
/// `line_note`) as virtual notes lines / books (note_ids.dart, issue #13)
/// when [hasNotes].
///
/// Display reads ([lineTexts] .. [sectionsOf]) may answer synchronously or
/// with a Future; they run on the caller's isolate. Build reads
/// ([catalogBookOrder] .. [bookLines]) are synchronous: an index build runs
/// them on its own background isolate, where [SeforimIndexBuilder] calls the
/// host's [SeforimDataSourceOpener] to get an instance.
abstract class SeforimDataSource {
  // -- display reads (the search's host side) --

  /// The texts of these lines (a notes line: its note body). A line with no
  /// text row (or one that cannot be read) is absent.
  FutureOr<Map<int, String>> lineTexts(Iterable<int> ids);

  /// Core's `FetchSnippetTexts`: the texts of [lineIds]; [shortLineIds] also
  /// get their non-empty same-book neighbours within 2 lines on each side,
  /// joined by single spaces in document order (a notes line: no context).
  /// A line with no text row is absent.
  FutureOr<Map<int, SnippetText>> snippetTexts(Iterable<int> lineIds, Iterable<int> shortLineIds);

  /// Each line's book and line index (a notes line: its notes book and note
  /// index). Unknown ids are absent.
  FutureOr<Map<int, LineLocation>> lineLocations(Iterable<int> ids);

  /// Each line's reference text (heRef; a notes line: its source line's).
  FutureOr<Map<int, String>> heRefs(Iterable<int> ids);

  /// Book titles by id, notes books included.
  FutureOr<Map<int, String>> bookTitles();

  /// Each line's TOC entry id, e.g. for a result's title. Lines without one
  /// are absent. Not the section results are grouped by
  /// ([SeforimIndex.sectionKeys]).
  FutureOr<Map<int, int>> sectionsOf(Iterable<int> ids);

  // -- build / update reads (synchronous, on the build isolate) --

  /// Book ids in catalog order (each book's notes book right after it).
  List<int> catalogBookOrder();

  /// How many lines [bookId] feeds (a notes book: its notes).
  int bookLineCount(int bookId);

  /// Line counts per book id as the build feeds them, notes books included
  /// (one read for every book; the per-book update's position plan).
  Map<int, int> bookLineCounts();

  /// The lines of [bookId] in lineIndex order (a notes book: its notes). An
  /// error thrown here ends the index build or per-book update with it: a row
  /// that cannot be decoded must be given as an empty line, not thrown, and a
  /// database replaced by another one while it is read must be thrown, not read
  /// on (`SeforimSqlDb` does both during a build or update, and reports the row).
  Iterable<DbLine> bookLines(int bookId);

  /// The DB holds footnotes (indexed as virtual notes books).
  bool get hasNotes;

  /// Throws, naming the id, when a line / book id or a note does not fit the
  /// virtual id scheme (note_ids.dart `checkNoteIdLimits`).
  void checkNoteIds();

  /// A stamp of the database the index is built from (recorded in the index
  /// payload; a changed stamp tells the per-book update to look).
  String fingerprint();

  /// Each book's `book.contentHash` (NULL reads as 0); null when the DB has
  /// no such column (it can then only be rebuilt whole).
  Map<int, int>? bookContentHashes();

  /// Releases the source (a library or builder that opened it calls this).
  void close();
}

/// A source that reads each line's table-of-contents path: the line's TOC
/// entry and each parent's text, root first, joined with ", " (Otzaria
/// 7.6.2's result title; [HitReference.tocPath]). A notes line takes its
/// source line's. Lines without an entry are absent. Read only for the ids
/// asked (the results shown).
abstract interface class TocPathSource {
  FutureOr<Map<int, String>> tocPaths(Iterable<int> ids);
}

/// Opens a [SeforimDataSource] on the isolate that calls it (an index build
/// runs on its own isolate). Must be sendable to that isolate: a top-level
/// or static function, or a closure over plain values such as a path.
typedef SeforimDataSourceOpener = SeforimDataSource Function();

/// A [SeforimDataSource] that also reads each line's footnotes: what a
/// library needs over an index built with lines of parts
/// (`IndexOptions.textParts`), where a line is indexed with its notes laid
/// out as Otzaria's (note_layout.dart `otzariaNoteParts`) and every text the
/// library gives back for it (`SeforimLibrary`'s snippets and checks) is that
/// laid-out text. `SeforimSqlDb` and `CompositeSeforimDataSource` implement it.
abstract interface class LineNotesSource {
  /// The `line_note` rows of the real lines [lineIds] (charPos, hasMarker,
  /// body), each line's in `noteIndex` order; a line without notes is absent.
  /// An unreadable body is left out (and recorded as the source records
  /// unreadable rows).
  FutureOr<Map<int, List<LineNote>>> lineNoteRows(Iterable<int> lineIds);
}

/// A [SeforimDataSource] that also tells of its own books alone, the virtual
/// notes books left out: an index of lines of parts
/// (`IndexOptions.textParts`) feeds none, and a library titles a notes book
/// from its source book, so neither asks which books have footnotes (a read of
/// the whole `line_note` table). `SeforimSqlDb` and `CompositeSeforimDataSource`
/// implement it; of another source the full answers are read and the notes
/// books skipped.
abstract interface class OwnBooksSource {
  /// [SeforimDataSource.bookTitles] of the books alone. It may hold notes
  /// books too; one it leaves out is titled `SeforimSqlDb.notesBookTitle`.
  FutureOr<Map<int, String>> ownBookTitles();

  /// [SeforimDataSource.catalogBookOrder] without the notes books.
  List<int> ownBookOrder();

  /// [SeforimDataSource.bookLineCounts] without the notes books.
  Map<int, int> ownBookLineCounts();

  /// False only when no line of [bookId] has a `line_note` row: a full build
  /// then looks none of its lines up. The first call may read the whole
  /// `line_note` table, so nothing that reads only a few books asks it.
  bool bookHasNotes(int bookId);
}

/// A [SeforimDataSource] that also gives lines' texts as UTF-8 bytes, for a
/// search whose hits the texts decide (`SearchOptions.lineRegex`): no Dart
/// string is made of a line that does not match. `SeforimSqlDb` and
/// `CompositeSeforimDataSource` implement it; another source's lines are read
/// with [SeforimDataSource.lineTexts].
abstract interface class LineBytesSource {
  /// The texts [SeforimDataSource.lineTexts] gives these real lines (no notes
  /// line), as well-formed UTF-8; an absent line has none. The ids of the lines
  /// to read with [SeforimDataSource.lineTexts] instead are added to [fallback].
  FutureOr<Map<int, Uint8List>> lineBytes(List<int> ids, Set<int> fallback);
}
