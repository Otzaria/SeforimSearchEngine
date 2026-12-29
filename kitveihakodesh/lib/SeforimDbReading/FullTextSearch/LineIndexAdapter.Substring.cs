using System;
using System.Collections.Generic;
using System.Linq;
using System.Threading;
using KitveiHakodesh.Search;
using KitveiHakodesh.SeforimDbReading.SeforimDbFullTextSearch;

namespace KitveiHakodesh.SeforimDbReading.FullTextSearch
{
    public sealed partial class LineIndexAdapter
    {
        /// <summary>From this many ranges on, FtsLib runs one query over their span and assigns
        /// each row to its range (kept here: the row order and range assignment follow it).</summary>
        internal const int ManyRanges = 16;

        /// <summary>
        /// FtsLib's <c>Fts5SeforimIndex.FindSubstringCandidates</c> (issue G-K1): the lines inside
        /// blocks of index positions (FtsLib's 1-based rowids) that may hold
        /// <paramref name="query"/> as a substring, as (range, position, line id). Every query
        /// word is cut into the indexer's terms and each term is the group of EVERY dictionary
        /// term containing it (the engine's substring query: FM sidecar, no affix budget); lines
        /// holding all groups, restricted to the ranges, come back in FtsLib's order: fewer than
        /// 16 ranges = range by range, each ascending; more = one ascending pass, each row given
        /// to the first range (by start) not ending before it. A superset: the caller confirms
        /// the substring on the text.
        ///
        /// Null when the index cannot answer exactly (FtsLib's null): a word with no indexable
        /// term, no FM sidecar, or a term contained in more than
        /// <paramref name="maxTermsPerFragment"/> dictionary terms (the engine's
        /// <c>decline_over_cap</c>).
        /// </summary>
        public List<(int Range, long Position, long LineId)>? FindSubstringCandidates(
            string query, IReadOnlyList<(long First, long Last)> ranges, int maxTermsPerFragment, CancellationToken ct)
        {
            if (!SeforimIndex.Exists(_indexPath)) return null;
            // FtsLib's positions start at 1, the engine's at 0 (same order).
            var engineRanges = new List<(long First, long Last)>(ranges.Count);
            foreach (var (first, last) in ranges)
                if (last >= 1 && last >= first) engineRanges.Add((Math.Max(first, 1) - 1, last - 1));
            var positions = SubstringHits(query, maxTermsPerFragment, o => o.PositionRanges = engineRanges, ct);
            if (positions == null) return null;

            var found = new List<(int, long, long)>();
            if (ranges.Count < ManyRanges)
            {
                for (int range = 0; range < ranges.Count; range++)
                {
                    int at = LowerBound(positions, ranges[range].First);
                    for (int i = at; i < positions.Count && positions[i].Position <= ranges[range].Last; i++)
                        found.Add((range, positions[i].Position, positions[i].LineId));
                }
                return found;
            }
            var order = new int[ranges.Count];
            for (int i = 0; i < order.Length; i++) order[i] = i;
            Array.Sort(order, (a, b) => ranges[a].First.CompareTo(ranges[b].First));
            int cursor = 0;   // rows and ranges both ascend: the cursor only moves forward
            foreach (var (position, lineId, _) in positions)
            {
                while (cursor < order.Length && ranges[order[cursor]].Last < position) cursor++;
                if (cursor == order.Length) break;
                if (ranges[order[cursor]].First <= position) found.Add((order[cursor], position, lineId));
            }
            return found;
        }

        /// <summary>The same query over lines of books, as the index numbers them (<c>line_ranges</c>): the
        /// lines as (position from 1, line id, book id) in catalog order; null as
        /// <see cref="FindSubstringCandidates"/>'s.</summary>
        internal List<(long Position, long LineId, long BookId)>? SubstringLines(
            string query, List<(long BookId, long FirstLine, long LastLine)> lines, int maxTermsPerFragment, CancellationToken ct) =>
            !SeforimIndex.Exists(_indexPath) ? null
                : SubstringHits(query, maxTermsPerFragment, o => o.LineRanges = lines, ct);

        /// <summary>The substring query over <paramref name="scope"/>'s lines, in catalog order; null when declined.</summary>
        private List<(long Position, long LineId, long BookId)>? SubstringHits(
            string query, int maxTermsPerFragment, Action<SearchOptions> scope, CancellationToken ct)
        {
            // the substring is plain text, no syntax: one literal word per whitespace part
            var words = (query ?? "").Split((char[]?)null, StringSplitOptions.RemoveEmptyEntries);
            var options = new SearchOptions(words.Select(w => new WordSpec(w)))
            {
                Substring = true,
                DeclineOverCap = true,
                MaxExpandedTerms = maxTermsPerFragment,
            };
            scope(options);
            using var session = Engine().Search(options, ct);
            if (session.GetInfo().Declined) return null;
            var found = new List<(long Position, long LineId, long BookId)>((int)Math.Min(session.HitCount, int.MaxValue));
            for (long offset = 0; offset < session.HitCount; offset += 65536)
            {
                ct.ThrowIfCancellationRequested();
                foreach (var hit in session.GetHits(offset, 65536)) found.Add((hit.Position + 1, hit.LineId, hit.BookId));
            }
            // catalog order, as FtsLib's rowid order (the engine returns it so; kept explicit)
            found.Sort((a, b) => a.Position.CompareTo(b.Position));
            return found;
        }

        /// <summary>Each line's position in the index (FtsLib's, from 1); 0 = the index does not hold it.</summary>
        internal long[] PositionsOfLines(IReadOnlyList<long> lineIds)
        {
            var positions = new long[lineIds.Count];
            if (lineIds.Count == 0 || !SeforimIndex.Exists(_indexPath)) return positions;
            var index = Engine();
            long[] stored = index.FirstValues("position", lineIds);
            // the engine's 0 is its first position or an absent line: the line's book tells which
            var unsure = new List<long>();
            for (int i = 0; i < stored.Length; i++) if (stored[i] == 0) unsure.Add(lineIds[i]);
            long[] books = unsure.Count == 0 ? Array.Empty<long>() : index.FirstValues("book_id", unsure);
            for (int i = 0, k = 0; i < stored.Length; i++)
                positions[i] = stored[i] != 0 || books[k++] != 0 ? stored[i] + 1 : 0;
            return positions;
        }

        private static int LowerBound(List<(long Position, long LineId, long BookId)> sorted, long value)
        {
            int lo = 0, hi = sorted.Count;
            while (lo < hi)
            {
                int mid = (lo + hi) >> 1;
                if (sorted[mid].Position < value) lo = mid + 1; else hi = mid;
            }
            return lo;
        }
    }
}
