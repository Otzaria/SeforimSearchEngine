//! The user-regex words of a search in one book, decided on the texts the host hands in.
//!
//! The index does not list a book's words: only a walk of the whole dictionary names the terms a
//! regex matches, and its cost follows the library, not the book. So in one book, where that walk
//! is not worth it (`LineIndex::regexes_in_book`), a regex word is not looked up at all: every line
//! the other words leave is a candidate (`SnippetSession::count_needs_text`), and the regex runs on
//! the words of the candidates' texts as the locate and count calls get them. The terms it accepts
//! join the matchers there, as if the walk had found them, so the distance, the order, the phrases,
//! the excluded words and the marks work as for any word on an index without positions. No cap: a
//! line is found exactly when the regex matches in its text.

use std::collections::HashSet;

use crate::search::searcher::pool::{parallel, search_pool, PARALLEL_MIN_BYTES};
use crate::search::searcher::CancelToken;
use crate::search::snippets::session::{HitText, SnippetSession};
use crate::search::term_expansion::options_automaton::run;
use crate::{Error, GroupSpec, MatchedTerm, RegexWord, Result};

/// Notice: a regex word in one book is decided on the texts, and its search is in catalog order
/// (relevance asked).
pub const NOTICE_BOOK_REGEX_CATALOG: &str = "book_regex_catalog_order";

/// The regex words of one slot.
pub(crate) type SlotRegexes = Vec<RegexWord>;

/// The regex words among `group`'s members, compiled.
pub(crate) fn slot_regexes(group: &GroupSpec) -> Result<SlotRegexes> {
    let mut words = Vec::new();
    for regex in group.regexes() {
        if let GroupSpec::Regex { pattern, compiled } = regex {
            words.push(match compiled {
                Some(word) => word.clone(),
                None => {
                    RegexWord::compile(pattern).map_err(|e| Error::Unsupported(e.to_string()))?
                }
            });
        }
    }
    Ok(words)
}

/// A slot that holds a word: (slot, word).
pub(crate) type HeldBy = Vec<(usize, usize)>;

/// See the module docs.
#[derive(Default)]
pub(crate) struct TextWords {
    words: Vec<RegexWord>,
    /// The words each matcher's slots hold, aligned with the session's matchers.
    pub(crate) matchers: Vec<HeldBy>,
    /// ... each text-level negative's (and required phrase's).
    pub(crate) negatives: Vec<HeldBy>,
    /// ... the request's groups'.
    pub(crate) groups: HeldBy,
    /// The accepted words of the texts read so far.
    found: HashSet<MatchedTerm>,
}

/// A word of a text and which regex words accept it.
type Accepted = (MatchedTerm, Vec<usize>);

impl TextWords {
    /// The words of `slots`, each with its slot.
    pub(crate) fn held_by(&mut self, slots: &[SlotRegexes]) -> HeldBy {
        let mut held = HeldBy::new();
        for (slot, regexes) in slots.iter().enumerate() {
            for regex in regexes {
                let known = self
                    .words
                    .iter()
                    .position(|word| word.pattern() == regex.pattern());
                let word = known.unwrap_or_else(|| {
                    self.words.push(regex.clone());
                    self.words.len() - 1
                });
                held.push((slot, word));
            }
        }
        held
    }

    /// The words' patterns, and back ([`Self::of_patterns`]; a saved matcher).
    pub(crate) fn patterns(&self) -> Vec<String> {
        self.words
            .iter()
            .map(|word| word.pattern().to_string())
            .collect()
    }

    pub(crate) fn of_patterns(patterns: &[String]) -> Result<TextWords> {
        let compile = |pattern: &String| {
            RegexWord::compile(pattern).map_err(|e| Error::Unsupported(e.to_string()))
        };
        Ok(TextWords {
            words: patterns.iter().map(compile).collect::<Result<_>>()?,
            ..Default::default()
        })
    }

    /// Whether every word `held` names exists.
    pub(crate) fn knows(&self, held: &HeldBy) -> bool {
        held.iter().all(|&(_, word)| word < self.words.len())
    }

    /// The words of `texts` that a regex accepts and no text before them had.
    fn new_in(
        &mut self,
        texts: &[HitText<'_>],
        keep_marks: bool,
        parts: bool,
        cancel: Option<&CancelToken>,
    ) -> Result<Vec<Accepted>> {
        let automata: Vec<_> = self.words.iter().map(RegexWord::automaton).collect();
        let known = &self.found;
        let read = |texts: &[HitText<'_>]| -> Vec<Accepted> {
            let mut here = HashSet::new();
            let mut accepted = Vec::new();
            for text in texts
                .iter()
                .flat_map(|&(text, next)| std::iter::once(text).chain(next))
            {
                crate::tokenizer::html_tokenizer::scan_parts(text, keep_marks, parts, |word, _| {
                    if word.is_empty() || known.contains(word) || here.contains(word) {
                        return;
                    }
                    let accepts = |automaton| match keep_marks {
                        true => run(&crate::MarkFree::new(automaton), word.as_bytes()),
                        false => run(automaton, word.as_bytes()),
                    };
                    let by: Vec<usize> = (0..automata.len())
                        .filter(|&i| accepts(&automata[i]))
                        .collect();
                    if !by.is_empty() {
                        let word = MatchedTerm::from(word);
                        here.insert(word.clone());
                        accepted.push((word, by));
                    }
                });
            }
            accepted
        };
        let bytes = texts
            .iter()
            .map(|(text, next)| text.len() + next.map_or(0, str::len))
            .sum();
        let pool = search_pool();
        let mut all = if texts.len() < 2 || !parallel(bytes, PARALLEL_MIN_BYTES) {
            read(texts)
        } else {
            use rayon::prelude::*;
            let chunk = texts.len().div_ceil(pool.current_num_threads() * 4).max(1);
            let read_chunk = |texts| CancelToken::check(cancel).map(|_| read(texts));
            let chunks: Vec<Result<Vec<Accepted>>> =
                pool.install(|| texts.par_chunks(chunk).map(read_chunk).collect());
            chunks
                .into_iter()
                .collect::<Result<Vec<_>>>()?
                .into_iter()
                .flatten()
                .collect()
        };
        all.retain(|(word, _)| self.found.insert(word.clone()));
        Ok(all)
    }
}

/// The slots of `held` that hold one of the words `by`.
fn slots_of<'h>(held: &'h HeldBy, by: &'h [usize]) -> impl Iterator<Item = usize> + 'h {
    held.iter()
        .filter(|(_, word)| by.contains(word))
        .map(|&(slot, _)| slot)
}

impl SnippetSession {
    /// Adds the words of `texts` that the search's regex words accept to its matchers
    /// ([`TextWords`]): to be called before the texts are located.
    pub(crate) fn read_words(&mut self, texts: &[HitText<'_>]) -> Result<()> {
        let Some(mut words) = self.text_words.take() else {
            return Ok(());
        };
        let accepted = words.new_in(
            texts,
            self.keep_marks,
            self.locator.reads_parts(),
            self.cancel.as_ref(),
        );
        let mut fresh: Vec<Vec<MatchedTerm>> = vec![Vec::new(); self.group_terms.len()];
        for (word, by) in accepted.iter().flatten() {
            let matchers = self
                .matchers
                .iter_mut()
                .map(|m| &mut m.prepared)
                .zip(&words.matchers);
            let negatives = self
                .negative
                .iter_mut()
                .map(|n| &mut n.prepared)
                .zip(&words.negatives);
            for (prepared, held) in matchers.chain(negatives) {
                if slots_of(held, by).next().is_some() {
                    std::sync::Arc::make_mut(prepared).add(word, slots_of(held, by));
                }
            }
            for group in slots_of(&words.groups, by) {
                if let Some(fresh) = fresh.get_mut(group) {
                    fresh.push(word.clone());
                }
            }
        }
        for (terms, fresh) in self
            .group_terms
            .iter_mut()
            .zip(fresh)
            .filter(|(_, fresh)| !fresh.is_empty())
        {
            let mut all = terms.to_vec();
            all.extend(fresh);
            all.sort_unstable();
            all.dedup();
            *terms = all.into();
        }
        self.text_words = Some(words);
        accepted.map(drop)
    }
}
