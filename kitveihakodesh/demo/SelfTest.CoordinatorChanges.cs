using System;
using System.Collections.Generic;
using System.IO;
using System.Linq;
using System.Threading;
using System.Threading.Tasks;
using Microsoft.Data.Sqlite;
using KitveiHakodesh.SeforimDbReading;
using KitveiHakodesh.SeforimDbReading.FullTextSearch;
using KitveiHakodesh.SeforimDbReading.SeforimDbFullTextSearch;

namespace SeforimSearch.Demo
{
    internal static partial class SelfTest
    {
        /// <summary>A copy of the fixture with a content hash per book, so changes go through the per-book update.</summary>
        private static string CopyWithHashes(string db, string dir, string name)
        {
            string copy = Path.Combine(dir, name);
            File.Copy(db, copy, overwrite: true);
            Execute(copy, "ALTER TABLE book ADD COLUMN contentHash INTEGER; UPDATE book SET contentHash = id * 1000;");
            return copy;
        }

        private static void Execute(string db, string sql)
        {
            using var conn = new SqliteConnection($"Data Source={db};Pooling=False");
            conn.Open();
            using var cmd = conn.CreateCommand();
            cmd.CommandText = sql;
            cmd.ExecuteNonQuery();
        }

        /// <summary>Issue #106 items 16, 17: the first book of the catalog grew (or went), so the database numbers the
        /// second one anew while the index still has it at its old positions. The mistake it catches: the
        /// database's numbering used on the index, giving other lines, or skipping hits on a resume.</summary>
        private static void PositionsBeforeRepack(string db, string dir)
        {
            string copy = CopyWithHashes(db, dir, "before-repack.db"), index = Path.Combine(dir, "index-before-repack");
            SeforimDbFtsEngine Open() => new SeforimDbFtsEngine(index, new SeforimDbSqliteDataSource(copy));

            // "eta" is inside "beta" only: every third line
            void FindsBook1(SeforimDbFtsEngine engine, string when)
            {
                var one = engine.SubstringCandidates("eta", new[] { (1, 0, 10) });
                Check(one != null && one.Select(c => c.LineIndex).SequenceEqual(new[] { 0, 3, 6, 9 })
                      && one.All(c => c.BookId == 1 && c.LineId == c.LineIndex + 1), when + ": book 1: " + (one == null ? "not answered" : string.Join(" ", one)));
            }
            void FindsBoth(SeforimDbFtsEngine engine, string when)
            {
                FindsBook1(engine, when);
                var both = engine.SubstringCandidates("eta", new[] { (1, 0, 10), (2, 0, 10) })!;
                Check(both.Select(c => c.BookId).SequenceEqual(new[] { 1, 1, 1, 1, 2, 2, 2, 2 })
                      && both.Skip(4).All(c => c.LineId == LinesPerBook + c.LineIndex + 1), when + ": both books: " + string.Join(" ", both));
                // the end of a book: no line of the next one
                var end = engine.SubstringCandidates("eta", new[] { (2, LinesPerBook - 3, int.MaxValue) })!;
                Check(end.Select(c => c.LineIndex).SequenceEqual(new[] { LinesPerBook - 3 }), when + ": the end of book 2: " + string.Join(" ", end));
            }
            void Resumes(SeforimDbFtsEngine engine, long position, string when)
            {
                long? after = engine.PositionOfLine(1);
                Check(after == position, when + ": the place of the resume line: " + after);
                var rest = new List<long>();
                foreach (var batch in new SeforimDbFtsSearcher().SearchInBatches(
                             engine, "beta", int.MaxValue, false, 8, null, new FtsTermTable(), afterPosition: position))
                    rest.AddRange(batch.Hits.Select(h => h.LineId));
                var expected = Enumerable.Range(1, LinesPerBook - 1).Where(k => k % 3 == 0).Select(k => (long)k + 1);
                Check(rest.SequenceEqual(expected), when + ": the resume gives the rest: " + rest.Count + ", first " + rest.FirstOrDefault());
            }
            // the app's stream: from the start while two numberings are mixed, whatever the line, on the same index too
            void Streams(SeforimDbFtsEngine engine, bool restarts, string when)
            {
                var c = new SeforimDbFtsIndexCoordinator(engine);
                var full = StreamAll(c, "beta");
                int all = full.Sum(f => f.Results.Count), before = full.SelectMany(f => f.Results).TakeWhile(h => h.LineId != 1).Count() + 1;
                var resumed = StreamAll(c, "beta", resumeAfterLineId: 1, indexStamp: StampOf(full));
                int got = resumed.Sum(f => f.Results.Count);
                bool restarted = resumed.Any(f => f.Restarted);
                Check(restarted == restarts && got == (restarts ? all : all - before), $"{when}: a resumed stream: restarted {restarted}, {got} of {all} hits");
            }
            void CutOffAfterOneBook(SeforimDbFtsEngine engine)
            {
                engine.Index.UpdateLinesPerCommit = 0;   // a commit per book, also for one that only goes
                using var cts = new CancellationTokenSource();
                Check(Throws<OperationCanceledException>(() => engine.Index.UpdateChangedBooks(cts.Token, line => { if (line.Contains(" 1 / 2 books")) cts.Cancel(); })),
                      "the update was cut off");
                Check(File.Exists(Path.Combine(index, "background_merge.json")), "the repack is recorded");
            }
            void Finish(SeforimDbFtsEngine engine)
            {
                Check(engine.Index.UpdateChangedBooks().Applicable, "the update goes on");
                engine.Index.WaitBackgroundMerge();
            }

            using (var engine = Open())
            {
                engine.Index.BuildLines(linesPerCommit: 500, heapBytes: 60_000_000);
                FindsBoth(engine, "built");
                Resumes(engine, LinesPerBook + 1, "built");
                Streams(engine, false, "built");
            }

            Execute(copy, $"INSERT INTO line (id, bookId, lineIndex, content, heRef) VALUES (9001, 2, {LinesPerBook}, 'omega', ''), " +
                          $"(9002, 2, {LinesPerBook + 1}, 'omega', ''), (9003, 2, {LinesPerBook + 2}, 'omega', '');" +
                          "UPDATE book SET contentHash = contentHash + 1;");
            using (var engine = Open())
            {
                FindsBoth(engine, "book 2 grew, no update yet");
                Resumes(engine, LinesPerBook + 1, "book 2 grew, no update yet");

                // book 2 is written, book 1 is not: positions of both overlap
                CutOffAfterOneBook(engine);
                Check(engine.PositionOfLine(9003) == LinesPerBook + 3, "book 2 is new");
                Resumes(engine, LinesPerBook + 1, "before the repack");
                Streams(engine, true, "before the repack");
                // several segments have no FM sidecar: not answered, never other lines
                Check(engine.SubstringCandidates("eta", new[] { (1, 0, 10) }) == null, "before the repack: the caller reads the lines");
                Finish(engine);
                FindsBoth(engine, "after the repack");
                Resumes(engine, LinesPerBook + 4, "after the repack");
                Streams(engine, false, "after the repack");

                // book 2 goes: its lines are deleted, one segment stays, book 1 is at its old place
                Execute(copy, "DELETE FROM line WHERE bookId = 2; DELETE FROM book WHERE id = 2; UPDATE book SET contentHash = contentHash + 1;");
                CutOffAfterOneBook(engine);
                FindsBook1(engine, "book 2 gone, before the repack");
                Resumes(engine, LinesPerBook + 4, "book 2 gone, before the repack");
                Finish(engine);
                FindsBook1(engine, "book 2 gone, after the repack");
                Resumes(engine, 1, "book 2 gone, after the repack");

                // in the database, not in the index: not answered (the caller reads the lines), never "no line"
                Execute(copy, "INSERT INTO line (id, bookId, lineIndex, content, heRef) VALUES (9100, 3, 0, 'beta', '');");
                Check(engine.SubstringCandidates("eta", new[] { (1, 0, 10), (3, 0, 10) }) == null, "a book the index does not hold yet");
                Check(engine.PositionOfLine(9100) == null, "a line the index does not hold yet");
            }
        }

        private static string? StampOf(List<FtsStreamChunk> frames) => frames.Single(f => f.IndexStamp != null).IndexStamp;

        /// <summary>A search begun before a per-book update and resumed when its merge has ended. The mistake it
        /// catches: the hits go on after the line's new place, and a new hit before it is never sent.</summary>
        private static void ResumeAcrossUpdate(string db, string dir)
        {
            string copy = CopyWithHashes(db, dir, "resume-across.db");
            using var engine = new SeforimDbFtsEngine(Path.Combine(dir, "index-resume-across"), new SeforimDbSqliteDataSource(copy));
            engine.Index.BuildLines(linesPerCommit: 500, heapBytes: 60_000_000);
            var c = new SeforimDbFtsIndexCoordinator(engine);
            List<long> Ids(List<FtsStreamChunk> frames) => frames.SelectMany(f => f.Results).Select(h => h.LineId).ToList();
            void Update(string sql, bool repack)
            {
                Execute(copy, sql + "UPDATE book SET contentHash = contentHash + 1 WHERE id = 2;");
                var r = engine.Index.UpdateChangedBooks();
                Check(r.Changed == 1 && r.Repack == repack && r.MergeStarted, "updated: " + r);
                engine.Index.WaitBackgroundMerge();
                Check(!engine.Index.BackgroundMergePending, "its merge ended");
            }
            // what a caller has after a run cut off at line 1 (book 2 comes first in the catalog) and its resume
            void Resumes(List<FtsStreamChunk> begun, bool restarts, long newLine, string when)
            {
                var held = Ids(begun).TakeWhile(id => id != 1).Append(1L).ToList();
                var now = Ids(StreamAll(c, "beta"));
                if (newLine != 0) Check(!held.Contains(newLine) && now.IndexOf(newLine) is >= 0 and int at && at < now.IndexOf(1), when + ": a new hit before the line");
                var resumed = StreamAll(c, "beta", resumeAfterLineId: 1, indexStamp: StampOf(begun));
                Check(resumed.Any(f => f.Restarted) == restarts, when + ": restarted: " + !restarts);
                var has = restarts ? Ids(resumed) : held.Concat(Ids(resumed)).ToList();
                Check(has.SequenceEqual(now), $"{when}: {has.Count} hits, {now.Count} in the index");
            }

            var first = StreamAll(c, "beta");
            Resumes(first, false, 0, "the same index");
            Update($"INSERT INTO line (id, bookId, lineIndex, content, heRef) VALUES (9001, 2, {LinesPerBook}, 'omega beta', '');", repack: true);
            Resumes(first, true, 9001, "after a repack");
            var second = StreamAll(c, "beta");
            Resumes(second, false, 0, "begun after the repack");
            Update($"UPDATE line SET content = 'omega beta' WHERE id = {LinesPerBook + 2};", repack: false);
            Resumes(second, true, LinesPerBook + 2, "after an update that moved no line");
        }

        /// <summary>Issue #106 item 18: the database changes again while the update of the first change runs. The
        /// mistake it catches: the second change is only looked at after a restart.</summary>
        private static void DbChangedDuringUpdate(string db, string dir)
        {
            string copy = CopyWithHashes(db, dir, "changed-twice.db");
            SeforimDbFtsIndexCoordinator? c = null;
            int updates = 0;
            bool? started = null;
            c = new SeforimDbFtsIndexCoordinator(new SeforimDbSqliteDataSource(copy), Path.Combine(dir, "index-changed-twice"), false, (_, msg, _) =>
            {
                // said once the update has read which books changed
                if (!msg.StartsWith("FTS update: per-book update", StringComparison.Ordinal) || Interlocked.Increment(ref updates) != 1) return;
                Execute(copy, $"INSERT INTO line (id, bookId, lineIndex, content, heRef) VALUES (9002, 2, {LinesPerBook}, 'upsilon', '');" +
                              "UPDATE book SET contentHash = 2001 WHERE id = 2;");
                started = c!.RebuildIfDbChanged();
            });
            c.EnsureIndexing();
            WaitIdle(c);
            Execute(copy, $"INSERT INTO line (id, bookId, lineIndex, content, heRef) VALUES (9001, 1, {LinesPerBook}, 'sigma', '');" +
                          "UPDATE book SET contentHash = 1001 WHERE id = 1;");
            Check(c.RebuildIfDbChanged(), "the first change starts an update");
            WaitIdle(c);
            Check(started == false, "the second change starts nothing beside it");
            Check(updates == 2, "looked at once, when the first update ended: " + updates);
            Check(c.Search("sigma", 0, int.MaxValue, false, 8).Results.Select(h => h.LineId).SequenceEqual(new long[] { 9001 }), "the first change is found");
            Check(c.Search("upsilon", 0, int.MaxValue, false, 8).Results.Select(h => h.LineId).SequenceEqual(new long[] { 9002 }), "the second change is found");
            Check(!c.RebuildIfDbChanged(), "nothing is left to do");
            c.Shutdown();
            c.ReleaseIdleResources();
        }

        /// <summary>Issue #106: a change reported while the database cannot be read. The mistake it catches: the
        /// change is only looked at after a restart, or when the database changes once more.</summary>
        private static void DbUnreadableWhenChanged(string db, string dir)
        {
            string copy = CopyWithHashes(db, dir, "unreadable-change.db");
            int unread = 0;
            var c = new SeforimDbFtsIndexCoordinator(new SeforimDbSqliteDataSource(copy), Path.Combine(dir, "index-unreadable-change"), false, (_, msg, _) =>
            {
                if (msg.Contains("could not be looked at")) Interlocked.Increment(ref unread);
            });
            c.EnsureIndexing();
            WaitIdle(c);
            // (no table to read: as a locked database, without its wait)
            Execute(copy, "ALTER TABLE line RENAME TO line_away;");
            Check(!c.RebuildIfDbChanged(), "nothing starts");
            for (int i = 0; i < 20; i++)
            {
                Check(c.Status().IsReady, "the index answers meanwhile");
                Thread.Sleep(10);
            }
            Execute(copy, "BEGIN; ALTER TABLE line_away RENAME TO line;" +
                          $"INSERT INTO line (id, bookId, lineIndex, content, heRef) VALUES (9001, 1, {LinesPerBook}, 'sigma', '');" +
                          "UPDATE book SET contentHash = 1001 WHERE id = 1; COMMIT;");
            var until = DateTime.UtcNow.AddMinutes(1);
            while (c.Search("sigma", 0, int.MaxValue, false, 8).Results.Count == 0)
            {
                if (DateTime.UtcNow > until) throw new TimeoutException("the change was never looked at again");
                Thread.Sleep(20);
            }
            WaitIdle(c);
            Check(Volatile.Read(ref unread) == 1, "logged once: " + unread);
            Check(!c.RebuildIfDbChanged(), "nothing is left to do");
            c.Shutdown();
            c.ReleaseIdleResources();
        }

        /// <summary>Issue #106 item 20: after an update the engine goes on with a repack. The mistake it catches: the
        /// coordinator says it is idle, and closes the index, which stops the repack.</summary>
        private static void BusyWhileMerging(string db, string dir)
        {
            string copy = CopyWithHashes(db, dir, "busy-merge.db"), index = Path.Combine(dir, "index-busy-merge");
            string record = Path.Combine(index, "background_merge.json");
            AddManyWords(copy, 30_000, 10);   // a repack long enough to be met
            var c = new SeforimDbFtsIndexCoordinator(new SeforimDbSqliteDataSource(copy), index, false, (_, _, _) => { });
            Check(!c.IsBusy && c.DescribeResidentState().Contains("engine=none"), "asking opens nothing");
            c.EnsureIndexing();
            WaitIdle(c);
            // (above every line id: the fingerprint sees the highest one)
            Execute(copy, "INSERT INTO line (id, bookId, lineIndex, content, heRef) VALUES (900001, 2, " + LinesPerBook + ", 'sigma', '');" +
                          "UPDATE book SET contentHash = 2001 WHERE id = 2;");
            Check(c.RebuildIfDbChanged(), "the update started");
            var until = DateTime.UtcNow.AddMinutes(3);
            while (!c.ReleaseIdleResources())
            {
                bool idle = !c.IsBusy;
                Check(!idle || !File.Exists(record), "idle only when the repack is done");
                if (DateTime.UtcNow > until) throw new TimeoutException("never released");
                Thread.Sleep(1);
            }
            Check(!File.Exists(record), "closed only when the repack is done");
            Check(c.Search("sigma", 0, int.MaxValue, false, 8).Results.Count == 1, "the new line is found");
            c.Shutdown();
            c.ReleaseIdleResources();
        }

        /// <summary>Issue #106 item 21: snippet texts that do not arrive. The mistakes it catches: a failed read
        /// finishes the hits with an empty text for good; lines gone from the database are asked for at every request.</summary>
        private static void SnippetTextsMissing(string db, string dir)
        {
            string copy = Path.Combine(dir, "snippets-missing.db");
            File.Copy(db, copy, overwrite: true);
            using var engine = new SeforimDbFtsEngine(Path.Combine(dir, "index-snippets-missing"), new SeforimDbSqliteDataSource(copy));
            engine.Index.BuildLines(linesPerCommit: 500, heapBytes: 60_000_000);
            var c = new SeforimDbFtsIndexCoordinator(engine);
            var hits = StreamAll(c, "beta").SelectMany(f => f.Results).ToList();
            bool fail = true;
            var cache = new FtsSnippetTextCache((ids, shorts) => Task.FromResult(fail ? new List<FtsSnippetText>() : c.SnippetTexts(ids, shorts)));

            var rows = hits.Skip(200).Take(10).ToList();
            Check(rows.All(h => h.IsPending), "the hits wait for their texts");
            cache.EnsureFinished(rows).GetAwaiter().GetResult();
            Check(rows.All(h => h.IsPending) && cache.Requests == 1, "a failed read leaves them waiting, and is not repeated at once: " + cache.Requests);
            fail = false;
            cache.EnsureFinished(rows).GetAwaiter().GetResult();
            Check(rows.All(h => !h.IsPending && h.SnippetMarks.Length > 0), "the next request finishes them");

            var gone = hits.Skip(300).Take(10).ToList();
            Execute(copy, "DELETE FROM line WHERE id IN (" + string.Join(",", gone.Select(h => h.LineId)) + ")");
            var texts = c.SnippetTexts(gone.Select(h => h.LineId).ToList(), Array.Empty<long>());
            Check(texts.Count == gone.Count && texts.All(t => t.Text == ""), "a line that is gone reads empty: " + texts.Count);
            int before = cache.Requests;
            cache.EnsureFinished(gone).GetAwaiter().GetResult();
            Check(gone.All(h => !h.IsPending && h.SnippetMarks.Length == 0) && cache.Requests == before + 1, "finished without a snippet: " + (cache.Requests - before));
            cache.EnsureFinished(gone).GetAwaiter().GetResult();
            Check(cache.Requests == before + 1, "and never asked for again");
        }

        /// <summary>Issue #106 item 22: a handed-in index that does not open. The mistake it catches: the
        /// status call throws, at every call.</summary>
        private static void ExternalIndexDamaged(string db, string dir)
        {
            string index = Path.Combine(dir, "index-external-damaged");
            using (var engine = new SeforimDbFtsEngine(index, new SeforimDbSqliteDataSource(db)))
                engine.Index.BuildLines(linesPerCommit: 500, heapBytes: 60_000_000);
            var whole = new SeforimDbFtsIndexCoordinator(new SeforimDbSqliteDataSource(db), index, true, (_, _, _) => { });
            Check(whole.Status().IsReady && whole.ReleaseIdleResources(), "a whole index is used as it is");

            File.WriteAllText(Path.Combine(index, "meta.json"), "not an index");
            int errors = 0;
            var c = new SeforimDbFtsIndexCoordinator(new SeforimDbSqliteDataSource(db), index, true,
                (level, _, ex) => { if (level == FtsIndexLogLevel.Error && ex != null) errors++; });
            var status = c.Status();
            Check(status.Failed && !status.IsReady && !status.IsIndexing, "failed, not thrown");
            Check(!c.Search("beta", 0, int.MaxValue, false, 8).Ready, "a search answers: not ready");
            Check(WaitTerminal(c).Failed, "the progress stream ends");
            Check(errors == 1, "logged once: " + errors);
            Check(File.ReadAllText(Path.Combine(index, "meta.json")) == "not an index", "a handed-in index is never wiped");
        }
    }
}
