using System.Collections.Generic;
using KitveiHakodesh.SeforimDbReading.SeforimDbFullTextSearch;

namespace KitveiHakodesh.SeforimDbReading.FullTextSearch
{
    /// <summary>
    /// One full-text hit (KitveiHakodesh Core's FtsHit, same fields): the line,
    /// its book, and the snippet DESCRIPTOR located once, by the search's own check,
    /// over the MATCHED LINE's text alone: the page renders the window
    /// [<see cref="SnippetStart"/>, <see cref="SnippetEnd"/>) of that text with
    /// <see cref="SnippetMarks"/> highlighted. A <see cref="SnippetFlagShort"/> window
    /// also gets plain context from the neighbour lines (<see cref="FtsSnippetText"/>),
    /// presentation only, never part of the descriptor. No TOC entry: the page reads
    /// row headers by line id for the rows it renders.
    /// </summary>
    public sealed class FtsHit
    {
        public long LineId { get; set; }
        public long BookId { get; set; }
        public int Score { get; set; }
        public int WordDistance { get; set; }
        public int SnippetStart { get; set; }
        public int SnippetEnd { get; set; }
        /// <summary>(start, length, termId) triples; termId into the search's <see cref="FtsTermTable"/>.</summary>
        public int[] SnippetMarks { get; set; } = System.Array.Empty<int>();
        public int SnippetFlags { get; set; }

        /// <summary>Index with positions: the window decided during the search, as word
        /// positions (word-level descriptor). Null once the descriptor above is final (always
        /// on an index without positions). Demo host side: not part of Core's DTO.</summary>
        public KitveiHakodesh.Search.WordWindow? Window { get; set; }

        /// <summary>Turns <see cref="Window"/> into the final descriptor with the line text
        /// (<see cref="FtsWindowFinisher.Finish"/>). Null when nothing is pending.</summary>
        public FtsWindowFinisher? Finisher { get; set; }

        /// <summary>The snippet descriptor still waits for the line text (<see cref="Window"/>).</summary>
        public bool IsPending => Window != null;

        public const int SnippetFlagLeadingEllipsis = 1;
        public const int SnippetFlagTrailingEllipsis = 2;
        /// <summary>The window holds fewer words than the requested context: the line is too
        /// short to fill it, so the page fetches its neighbour lines with it.</summary>
        public const int SnippetFlagShort = 4;

        // Hit -> source (issue #13, Core 02236a02): a hit in a virtual notes book (LineId >= 2^30,
        // see SeforimDbNoteIds) opens its SOURCE line with the note shown. Derived
        // from the ids.

        /// <summary>The hit is a footnote (a line of a virtual notes book).</summary>
        public bool IsNote => SeforimDbNoteIds.IsVirtual(LineId);
        /// <summary>The line to open: the note's source line, else <see cref="LineId"/>.</summary>
        public long SourceLineId => SeforimDbNoteIds.SourceLineOf(LineId);
        /// <summary>The note's index in its source line; -1 for a plain line.</summary>
        public int NoteIndex => SeforimDbNoteIds.TryDecodeLine(LineId, out _, out int n) ? n : -1;
        /// <summary>The book to open: the notes book's source book, else <see cref="BookId"/>.</summary>
        public long SourceBookId => SeforimDbNoteIds.SourceBookOf(BookId);
    }

    /// <summary>One pushed frame of a streaming search (Core's FtsStreamChunk, same fields).
    /// The final frame has <c>Done</c> true. <c>Ready</c> false = index not built: sent as
    /// the first and only frame.</summary>
    public sealed class FtsStreamChunk
    {
        public bool Ready { get; set; } = true;
        public List<FtsHit> Results { get; set; } = new List<FtsHit>();
        /// <summary>Matched-term strings first seen in this frame, in id order: the receiver
        /// appends them to its table, which the hits' mark term ids index into.</summary>
        public List<string> NewTerms { get; set; } = new List<string>();
        /// <summary>Snippet texts for the first hits of the search only
        /// (<see cref="SeforimDbFtsSearcher.SeedSnippetTextHitCount"/>); a resumed search seeds none.</summary>
        public List<FtsSnippetText> SnippetTexts { get; set; } = new List<FtsSnippetText>();
        public bool Done { get; set; }
        public string? Error { get; set; }
        /// <summary>The identity of the index snapshot this search reads (<see cref="FtsSnapshot.Stamp"/>), on
        /// one frame of its own before the first results: kept with the hits, and given back to resume after one of
        /// them (<see cref="SeforimDbFtsIndexCoordinator.StreamSearch"/>).</summary>
        public string? IndexStamp { get; set; }
        /// <summary>On the <see cref="IndexStamp"/> frame: a RESUMED search that could not go on after the hits
        /// held (the index changed since), so it runs from the start: the receiver drops them.</summary>
        public bool Restarted { get; set; }
        /// <summary>What the engine is doing (validate, parse, expand, lookup, fetch, snippets,
        /// enrich). Until the first results frame a stage change is a frame of its own; after
        /// it, the latest stage rides on the next results frame.</summary>
        public string? Stage { get; set; }
        /// <summary>Matched rows first found undecodable in this frame (skipped as empty, issue
        /// #13); the receiver sums them. The Done frame carries the total in
        /// <see cref="UnreadableRowCount"/> with the first error.</summary>
        public List<long> UnreadableLineIds { get; set; } = new List<long>();
        public int UnreadableRowCount { get; set; }
        public string? UnreadableError { get; set; }
    }

    /// <summary>One search's matched-term strings, numbered in first-seen order
    /// (Core's FtsTermTable). Thread-safe.</summary>
    public sealed class FtsTermTable
    {
        private readonly System.Collections.Concurrent.ConcurrentDictionary<string, int> _ids =
            new System.Collections.Concurrent.ConcurrentDictionary<string, int>();
        private readonly List<string> _terms = new List<string>();
        private int _sent;

        public int IdOf(string term)
        {
            if (_ids.TryGetValue(term, out int id)) return id;
            lock (_terms)
            {
                if (_ids.TryGetValue(term, out id)) return id;
                id = _terms.Count;
                _terms.Add(term);
                _ids[term] = id;
                return id;
            }
        }

        public List<string> TakeNewTerms()
        {
            lock (_terms)
            {
                var fresh = _terms.GetRange(_sent, _terms.Count - _sent);
                _sent = _terms.Count;
                return fresh;
            }
        }

        public List<string> All()
        {
            lock (_terms) return new List<string>(_terms);
        }
    }

    /// <summary>
    /// Core's engine handle (SeforimDbFtsEngine): the index plus a way to open
    /// the corpus. One instance serves searches and the build.
    /// </summary>
    public sealed class SeforimDbFtsEngine : System.IDisposable
    {
        /// <summary>seforim.db as the host reads it (the host layer holds no SQL of its own).</summary>
        private readonly SeforimDbSqliteDataSource _source;

        /// <param name="source">The host's seforim.db layer (default: the demo's SeforimDb/
        /// SeforimDbSqliteDataSource). Not owned: Dispose only releases its idle connections.</param>
        public SeforimDbFtsEngine(string indexPath, SeforimDbSqliteDataSource source)
        {
            _source = source ?? throw new System.ArgumentNullException(nameof(source));
            Index = new LineIndexAdapter(indexPath, source);
        }

        /// <summary>The data source this engine reads.</summary>
        public SeforimDbSqliteDataSource Source => _source;

        public LineIndexAdapter Index { get; }

        /// <summary>A lease on the database; Dispose ends it (a pooling source keeps the database open).</summary>
        public SeforimDbFtsCorpus OpenCorpus() => _source.OpenCorpus();

        /// <summary>
        /// The position of a line in the index (FtsLib's, from 1), to resume a search after it. Read from the
        /// index itself, so it is the numbering the search runs on, also while an update waits for its repack
        /// (the database may number the later books anew by then; issue #106 item 17). Null when the index does
        /// not hold the line: the caller then starts over. (Core 277de7a9.)
        /// </summary>
        public long? PositionOfLine(long lineId)
        {
            long position = Index.PositionsOfLines(new[] { lineId })[0];
            return position == 0 ? (long?)null : position;
        }

        /// <summary>Core's constant: a fragment contained in more dictionary terms than this is
        /// too common for the index to be the cheap answer; the caller reads the book instead.</summary>
        public const int MaxTermsPerSubstringFragment = 4000;

        /// <summary>
        /// Core's <c>SubstringCandidates</c>, ported step for step (issue G-K1): the lines inside
        /// the given (book, first lineIndex, last lineIndex) ranges whose text may hold
        /// <paramref name="query"/> as a substring (a superset: the caller confirms on the text),
        /// as (book, lineIndex, line id), in book order (as the ranges name them) then reading order; from
        /// <see cref="LineIndexAdapter.ManyRanges"/> books on, in catalog order. Null when the index
        /// cannot answer exactly (a fragment too common, no FM sidecar, a word with no term), when a book of the
        /// ranges is not in it yet, or when an update was published meanwhile: the caller reads the lines itself.
        /// A book with no line in the database contributes nothing.
        /// Both directions use the INDEX's numbering of each book (the engine resolves the line ranges, and a
        /// hit's lineIndex is its distance from its book's first line there), so the answer also holds while an
        /// update waits for its repack (issue #106 item 16).
        /// </summary>
        public System.Collections.Generic.List<(int BookId, int LineIndex, long LineId)>? SubstringCandidates(
            string query, System.Collections.Generic.IReadOnlyList<(int BookId, int FirstLineIndex, int LastLineIndex)> lineRanges,
            System.Threading.CancellationToken ct = default)
        {
            var none = new System.Collections.Generic.List<(int BookId, int LineIndex, long LineId)>();
            var wanted = new System.Collections.Generic.List<(long BookId, long FirstLine, long LastLine)>();
            var asked = new System.Collections.Generic.List<long>();
            var seen = new System.Collections.Generic.HashSet<long>();
            foreach (var (bookId, firstLine, lastLine) in lineRanges)
            {
                int from = System.Math.Max(0, firstLine);
                if (lastLine < from) continue;
                wanted.Add((bookId, from, lastLine));
                if (seen.Add(bookId)) asked.Add(bookId);
            }
            if (asked.Count == 0) return none;

            System.Collections.Generic.Dictionary<long, long> firstLines;
            using (var corpus = OpenCorpus()) firstLines = corpus.FirstLinesOfBooks(asked);
            asked.RemoveAll(b => !firstLines.ContainsKey(b));
            wanted.RemoveAll(r => !firstLines.ContainsKey(r.BookId));
            if (asked.Count == 0) return none;
            var firstIds = asked.ConvertAll(b => firstLines[b]);
            long[] bases = Index.PositionsOfLines(firstIds);
            if (System.Array.IndexOf(bases, 0L) >= 0) return null;

            var found = Index.SubstringLines(query, wanted, MaxTermsPerSubstringFragment, ct);
            if (found == null) return null;
            // an update published between the reads: the hits and the first lines are of two numberings
            long[] now = Index.PositionsOfLines(firstIds);
            for (int i = 0; i < bases.Length; i++) if (now[i] != bases[i]) return null;

            var place = new System.Collections.Generic.Dictionary<long, int>(asked.Count);
            for (int i = 0; i < asked.Count; i++) place[asked[i]] = i;
            // book by book: the sort keeps each book's hits in reading order
            if (asked.Count < LineIndexAdapter.ManyRanges)
                found.Sort((a, b) => a.BookId != b.BookId
                    ? place[a.BookId].CompareTo(place[b.BookId]) : a.Position.CompareTo(b.Position));
            var result = new System.Collections.Generic.List<(int BookId, int LineIndex, long LineId)>(found.Count);
            foreach (var (position, lineId, bookId) in found)
            {
                long lineIndex = position - bases[place[bookId]];
                if (lineIndex < 0) return null;   // the book changed and its update has not been written yet
                result.Add(((int)bookId, (int)lineIndex, lineId));
            }
            return result;
        }

        public void Dispose()
        {
            Index.Dispose();
            _source.ReleaseIdle();
        }
    }

    /// <summary>Core's FtsIndexStatus (ftsIndexingStatus / ftsIndexProgressStream), same fields.</summary>
    public sealed class FtsIndexStatus
    {
        public bool IsReady { get; set; }
        public bool IsIndexing { get; set; }
        public double Percentage { get; set; }
        public int ProcessedChunks { get; set; }
        public int TotalChunks { get; set; }
        /// <summary>No seforim database at the given path: nothing to index.</summary>
        public bool DbMissing { get; set; }
        /// <summary>The build ended without a searchable index and nothing will retry it
        /// (TERMINAL, like <see cref="IsReady"/> and <see cref="DbMissing"/>).</summary>
        public bool Failed { get; set; }
        /// <summary>The build's final phase (merge into one segment + FM sidecar): no line
        /// progress, a distinct phase rather than a stalled bar.</summary>
        public bool IsMerging { get; set; }
        public int MergePassesDone { get; set; }
        public int MergePassesExpected { get; set; }
        /// <summary>Why the index last started building, and when; null if it never has in
        /// this process.</summary>
        public KitveiHakodesh.SeforimDbReading.Common.IndexBuildReason? BuildReason { get; set; }
    }

    /// <summary>Core's FtsLinesSearchResult: substring candidates inside line ranges (the book
    /// view's in-book find, the commentary panel's find). <c>Answered</c> false: the index
    /// cannot answer exactly right now and the caller reads the lines itself. Otherwise the
    /// three parallel arrays name every line that MAY contain the query (the caller confirms
    /// the exact substring on the text).</summary>
    public sealed class FtsLinesSearchResult
    {
        public bool Answered { get; set; }
        public int[] BookIds { get; set; } = System.Array.Empty<int>();
        public int[] LineIndexes { get; set; } = System.Array.Empty<int>();
        /// <summary>The same lines' ids, to fetch their text by.</summary>
        public long[] LineIds { get; set; } = System.Array.Empty<long>();
    }

    /// <summary>Core's FtsLineRange: one (book, first lineIndex, last lineIndex) range, inclusive.</summary>
    public sealed class FtsLineRange
    {
        public int BookId { get; set; }
        public int FirstLineIndex { get; set; }
        public int LastLineIndex { get; set; }
    }

    /// <summary>Core's FtsSearchResult (the one-shot ftsSearch). <c>Ready</c> is false while
    /// the index is still building.</summary>
    public sealed class FtsSearchResult
    {
        public bool Ready { get; set; }
        public string? Error { get; set; }
        public List<FtsHit> Results { get; set; } = new List<FtsHit>();
        /// <summary>The matched-term strings the hits' mark term ids index into.</summary>
        public List<string> Terms { get; set; } = new List<string>();
        /// <summary>Snippet texts for the FIRST hits (see <see cref="FtsStreamChunk.SnippetTexts"/>).</summary>
        public List<FtsSnippetText> SnippetTexts { get; set; } = new List<FtsSnippetText>();
        /// <summary>Matched rows the search could not decode (skipped as empty, issue #13).</summary>
        public int UnreadableRowCount { get; set; }
        public List<long> UnreadableLineIds { get; set; } = new List<long>();
        public string? UnreadableError { get; set; }
    }
}
