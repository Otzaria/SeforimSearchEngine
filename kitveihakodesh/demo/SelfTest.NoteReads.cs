using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Text;
using Microsoft.Data.Sqlite;
using KitveiHakodesh.SeforimDbReading;
using KitveiHakodesh.SeforimDbReading.FullTextSearch;
using KitveiHakodesh.SeforimDbReading.OtzariaIndex;
using KitveiHakodesh.SeforimDbReading.SeforimDbFullTextSearch;

namespace SeforimSearch.Demo
{
    internal static partial class SelfTest
    {
        private sealed class Reports : IProgress<OtzariaBuildProgress>
        {
            public readonly List<OtzariaBuildProgress> All = new List<OtzariaBuildProgress>();
            public void Report(OtzariaBuildProgress value) => All.Add(value);
        }

        /// <summary>Which reads of <c>line_note</c>, and how many counts of the whole library, a build and an update
        /// make in both index formats; the documents are those of a build that asks every line for notes (the twin of
        /// the Dart demo's <c>note_reads_test.dart</c>).</summary>
        private static void NoteReadsTest(string unusedDb, string dir)
        {
            string db = CreateNotesDb(dir, "note-reads",
                "ALTER TABLE book ADD COLUMN contentHash INTEGER; UPDATE book SET contentHash = id * 10;" +
                "INSERT INTO line (id, bookId, lineIndex, content) VALUES (1, 1, 0, 'alpha beta'), (2, 1, 1, 'alpha'), (3, 1, 2, 'omega')," +
                " (4, 2, 0, 'alpha'), (5, 2, 1, 'kappa <sup class=\"footnote-marker\">1</sup> alpha'), (6, 2, 2, 'omega');" +
                "INSERT INTO line_note VALUES (1, 0, 5, 0, 'gamma'), (1, 1, 5, 0, 'delta'), (2, 0, NULL, 0, 'gamma');");
            void Sql(string sql)
            {
                using var c = new SqliteConnection($"Data Source={db};Pooling=False");
                c.Open();
                using var cmd = c.CreateCommand();
                cmd.CommandText = sql;
                cmd.ExecuteNonQuery();
            }

            // ---- Otzaria's format
            var selected = new List<(string Sql, object[] Args)>();
            int Scans() => selected.Count(s => s.Sql.Contains("DISTINCT l.bookId FROM line_note"));
            int Counts() => selected.Count(s => s.Sql.Contains("COUNT(*)"));
            List<long> LookedUp() => selected.Where(s => s.Sql.Contains("FROM line_note") && s.Sql.Contains("n.lineId IN"))
                .SelectMany(s => s.Args).Select(a => (long)a).ToList();
            string index = Path.Combine(dir, "note-reads-otzaria");
            OtzariaSeforimSource.Selected = (sql, args) => selected.Add((sql, args));
            try
            {
                var reports = new Reports();
                OtzariaIndexBuilder.Build(db, index, reports);
                Check(Scans() == 1 && Counts() == 1, $"a build: {Scans()} reads of the books with notes, {Counts()} counts of the library");
                Check(LookedUp().SequenceEqual(new long[] { 1, 2, 3 }), "book 2 has no notes, its lines are not looked up: " + string.Join(",", LookedUp()));
                Check(reports.All.Where(r => r.Stage == "indexing").All(r => r.Total == 6), "the total is the lines fed");

                selected.Clear();
                File.SetLastWriteTimeUtc(db, DateTime.UtcNow.AddSeconds(5)); // the file changed, no book did
                var e = OtzariaIndexBuilder.Ensure(db, index);
                Check(e.Outcome != OtzariaEnsureOutcome.Built && Scans() == 0 && Counts() == 0,
                    $"no book changed: {e}, {Scans()} scans, {Counts()} counts");

                selected.Clear();
                Sql("UPDATE line SET content = 'alpha sigma' WHERE id = 4; UPDATE book SET contentHash = 21 WHERE id = 2;");
                e = OtzariaIndexBuilder.Ensure(db, index);
                Check(e.Outcome == OtzariaEnsureOutcome.Updated && e.Update!.Changed == 1 && Scans() == 0 && Counts() == 1,
                    $"one book changed: {e}, {Scans()} scans, {Counts()} counts");
            }
            finally { OtzariaSeforimSource.Selected = null; }

            using (var source = new OtzariaSeforimSource(db))
            {
                static string Of(KitveiHakodesh.Search.LineDocument d) =>
                    string.Join("|", d.LineId, d.BookId, d.Position, d.NoCross, d.IndexedText);
                var every = new List<string>();
                foreach (long book in source.CatalogBookOrder())
                    every.AddRange(OtzariaIndexBuilder.BookLineDocuments(source, book, every.Count).Select(Of));
                Check(OtzariaIndexBuilder.BuildFeed(source).Select(Of).SequenceEqual(every), "the same documents as with every line looked up");
                Check(source.BookHasNotes(1) && !source.BookHasNotes(2), "the books with notes");
                Sql("INSERT INTO line_note VALUES (6, 0, 0, 0, 'eta');");
                Check(source.BookHasNotes(2), "read again after another connection's commit");
            }

            // ---- Kitvei HaKodesh's own format (notes books)
            int Counted(Action a)
            {
                int before = SeforimDbCorpusConnection.LibraryCounts;
                a();
                return SeforimDbCorpusConnection.LibraryCounts - before;
            }
            using (var corpus = new SeforimDbFtsCorpus(db))
            {
                var ranges = corpus.BookPositionRanges(out var order);
                Check(order.SequenceEqual(corpus.CatalogBookOrder()), "one read gives the order");
                var alone = corpus.BookPositionRanges();
                Check(ranges.Count == alone.Count && ranges.All(r => alone[r.Key] == r.Value), "and the ranges");
                Check(ranges.Values.Sum(r => r.Count) == corpus.CountDocuments(), "their sum is the documents' count");
                foreach (long skip in new long[] { 0, 2, 4, 9 })
                    Check(corpus.ReadDocumentsWithBookInResultOrder(skip, order, ranges, default)
                        .SequenceEqual(corpus.ReadDocumentsWithBookInResultOrder(skip)), "the same documents from " + skip);
            }
            using (var engine = new SeforimDbFtsEngine(Path.Combine(dir, "note-reads-index"), new SeforimDbSqliteDataSource(db)))
            {
                void Build() => engine.Index.BuildLines(linesPerCommit: 500, heapBytes: 60_000_000);
                int n = Counted(Build);
                var state = engine.Index.ReadBuildState()!;
                Check(n == 1 && state.Complete && state.LinesDone == 10 && state.TotalLines == 10 && state.Books != null,
                    $"a build counts the library once: {n}, {state.LinesDone} / {state.TotalLines} lines");
                Check((n = Counted(Build)) == 0, "a complete index: no count, " + n);
                var r = new Func<string>(() => engine.Index.UpdateChangedBooks().ToString()!);
                string said = "";
                Check((n = Counted(() => said = r())) == 0, $"no book changed: no count, {n}, {said}");
                Sql("UPDATE line SET content = 'alpha tau' WHERE id = 4; UPDATE book SET contentHash = 22 WHERE id = 2;");
                Check((n = Counted(() => said = r())) == 1, $"one book changed: one count, {n}, {said}");
                engine.Index.WaitBackgroundMerge();
                Check(NotesSearch(engine, "tau", out _).Select(h => h.LineId).SequenceEqual(new long[] { 4 }), "the changed line is found");
            }

            // ---- the layout
            Check(OtzariaNoteLayout.FootnoteRanges("a<sup class=\"FootNote-Marker\">1</sup>").Count == 1, "a marker in either case");
            Check(OtzariaNoteLayout.FootnoteRanges("a<sup>1</sup>").Count == 0, "no marker");
            var random = new Random(7);
            string[] pieces = { "a", "bc ", "\u05D0\u05D1", "&amp;", "&nolimit ", "<b>", "</b>", "<br>", "\U0001F600", "</i>", "<sup>1</sup>", "< " };
            const string mark = "<i class=\"footnote\">x</i>";
            for (int round = 0; round < 500; round++)
            {
                string line = string.Concat(Enumerable.Range(0, 1 + random.Next(14)).Select(_ => pieces[random.Next(pieces.Length)]));
                var places = Enumerable.Range(0, 20).OrderBy(_ => random.Next()).Take(1 + random.Next(6)).ToList();
                // each note alone: its offset, and whether it cuts a surrogate pair
                var alone = places.Select((p, n) =>
                {
                    string one = OtzariaNoteLayout.RehydrateLineNotes(line, new[] { new OtzariaLineNote(p, false, "x") })!;
                    int at = one.IndexOf(mark, StringComparison.Ordinal);
                    bool cut = at > 0 && one[at - 1] == '\uFFFD';
                    return (At: cut ? at - 1 : at, Cut: cut, N: n);
                }).OrderBy(x => x.At).ThenBy(x => x.Cut).ThenBy(x => x.N);
                var expected = new StringBuilder();
                int last = 0;
                foreach (var (at, cut, n) in alone)
                {
                    expected.Append(line, last, at - last);
                    if (cut) expected.Append('\uFFFD');
                    expected.Append("<i class=\"footnote\">n").Append(n).Append("</i>");
                    if (cut) expected.Append('\uFFFD');
                    last = cut ? at + 2 : at;
                }
                expected.Append(line, last, line.Length - last);
                string? all = OtzariaNoteLayout.RehydrateLineNotes(line, places.Select((p, n) => new OtzariaLineNote(p, false, "n" + n)).ToList());
                Check(all == expected.ToString(), "many notes go where each goes alone: " + line + " at " + string.Join(",", places));
            }
        }
    }
}
