/// Otzaria's result grouping (`ResultGrouping`, otzaria_search_engine v5.0.0,
/// `api/search_engine.rs`), done by the host over the engine's hits.
///
/// - sameSection: hits under the same heading form one card with a count. The
///   section is the same-section search's: the key the index holds of each line
///   ([SeforimIndex.sectionKeys]), a new one at each heading line and a
///   footnote in its line's ([ScopeKeyRule]); the lines before a book's first
///   heading, or a book without one, are one section. A line the index no
///   longer holds (key 0) is its own group. A TOC entry is not a section: in
///   some books every line has one of its own.
/// - identicalText: lines whose text is the same, across books (the same
///   mishnah in several editions, a quoted midrash): Otzaria 7.6.2's
///   `ResultGrouping::IdenticalText`, keyed on its line hash ([lineDedupHash]
///   of the line's text, read by the host for the hits only). A line too short
///   for a hash (key 0) is its own group.
///
/// As in Otzaria, groups are ordered by their best member (hit
/// order here), a page counts groups, and a card lists at most [mergedSiblingsCap]
/// siblings besides its representative.
enum Grouping { sameSection, identicalText }

/// Otzaria `MERGED_SIBLINGS_CAP`.
const mergedSiblingsCap = 10;

/// Otzaria's group key: (kind, value). Section: (0, [sectionKey], the index's
/// [SeforimIndex.sectionKeys] of the line) or (2, line id) when it is 0.
/// Identical text: (1, [textKey], the line's [lineDedupHash]) or (2, line id)
/// when it is 0 (7.6.2's keys).
(int, int) groupKey(Grouping g, {required int sectionKey, required int lineId, int textKey = 0}) {
  switch (g) {
    case Grouping.sameSection:
      return sectionKey != 0 ? (0, sectionKey) : (2, lineId);
    case Grouping.identicalText:
      return textKey != 0 ? (1, textKey) : (2, lineId);
  }
}

/// One card: the hits of a group, in hit order.
class HitGroup<T> {
  HitGroup(this.key);
  final (int, int) key;
  final List<T> members = [];
}

/// Groups `items` (already in hit order) by `keyOf`, keeping first-seen
/// order: a group's first member is its best one, so groups come out sorted
/// by their representative, as Otzaria's `finalize_grouped`.
List<HitGroup<T>> groupInOrder<T>(Iterable<T> items, (int, int) Function(T) keyOf) {
  final byKey = <(int, int), HitGroup<T>>{};
  final order = <HitGroup<T>>[];
  for (final item in items) {
    final k = keyOf(item);
    final g = byKey.putIfAbsent(k, () {
      final n = HitGroup<T>(k);
      order.add(n);
      return n;
    });
    g.members.add(item);
  }
  return order;
}
