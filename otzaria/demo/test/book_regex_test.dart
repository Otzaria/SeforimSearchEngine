// The regex words of a search in one book, found from its lines (BookRegex): the same
// lines as the plain search, and a request that is searched as given.
import 'dart:io';

import 'package:otzaria_search/otzaria_search.dart';
import 'package:test/test.dart';

String? _nativePath() {
  final env = Platform.environment['SEFORIM_SEARCH_NATIVE'];
  if (env != null) return env;
  var dir = Directory.current;
  for (var i = 0; i < 5; i++) {
    final f = File('${dir.path}/target/release/${SeforimNative.defaultFileName}');
    if (f.existsSync()) return f.path;
    dir = dir.parent;
  }
  return null;
}

/// A word of five letters, one of its own for each [i].
String _word(int i) {
  const letters = 'אבגדהוזחטיכלמנסעפצקרשת';
  return [for (var k = 0, n = i; k < 5; k++, n ~/= 22) letters[n % 22]].join();
}

void main() {
  final texts = [for (var i = 0; i < 6000; i++) i.isEven ? 'רבי ${_word(i)}' : _word(i)];
  late Directory tmp;
  late SeforimIndex index;

  setUpAll(() {
    SeforimNative.load(_nativePath());
    tmp = Directory.systemTemp.createTempSync('se_dart_book_regex_');
    index = SeforimIndex.create(tmp.path);
    final w = index.openWriter(heapBytes: 30000000, threads: 1);
    for (final (i, text) in texts.indexed) {
      w.add(LineDocument(lineId: i, position: i, bookId: 1 + i ~/ 100, text: text));
    }
    w.commit();
    w.close();
    index.reload();
  });

  tearDownAll(() {
    index.close();
    try {
      tmp.deleteSync(recursive: true);
    } on FileSystemException {
      // (a file still held on Windows)
    }
  });

  SearchOptions options(List<int>? books) => SearchOptions(terms: [
        WordSpec('רבי', alternatives: ['אמר']),
        WordSpec('x', regex: '[א-ת]{5}'),
      ], books: books);

  List<int> lines(SearchOptions options) {
    final s = index.search(options);
    try {
      return [for (final h in s.hits(0, s.hitCount)) h.lineId];
    } finally {
      s.close();
    }
  }

  test('the words come from the texts of the lines asked for', () {
    final search = options([2]);
    final regex = BookRegex.open(index, search)!;
    expect(() => regex.fillTerms(search), throwsA(isA<SeforimEngineException>()));
    final asked = <int>[];
    for (var ids = regex.wanted(20); ids.isNotEmpty; ids = regex.wanted(20)) {
      regex.addTexts(ids, [for (final id in ids) id == 100 ? null : texts[id]]);
      asked.addAll(ids);
    }
    final rabbis = [for (var i = 100; i < 200; i += 2) i];
    expect(asked, rabbis);
    regex.fillTerms(search);
    regex.close();
    regex.close();
    expect(() => regex.wanted(1), throwsStateError);
    expect(search.terms[1].regexTerms, hasLength(49));
    expect(search.regexTermsStamp, isNotNull);
    expect(lines(search), rabbis.skip(1));
    expect(lines(options([2])), rabbis);
  });

  test('nothing to do without one book or without a regex word', () {
    expect(BookRegex.open(index, options([1, 2])), isNull);
    expect(BookRegex.open(index, options(null)), isNull);
    expect(BookRegex.open(index, SearchOptions(terms: [WordSpec('רבי')], books: [2])), isNull);
  });

  test('a cancelled token ends it', () {
    final token = SearchCancelToken();
    final regex = BookRegex.open(index, options([2]), cancel: token)!;
    token.cancel();
    expect(() => regex.wanted(1), throwsA(isA<SearchCancelledException>()));
    regex.close();
  });
}
