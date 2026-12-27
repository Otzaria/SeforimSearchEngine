//! The docs of several terms' postings, asked in ascending order (tantivy's
//! [`DocUnion`], also behind its span and phrase slots), over posting lists
//! opened once for every range and thread that reads them ([`TermLists`]). Shared by the
//! relevance order's parts ([`crate::search::order`]), the line regex's word
//! positions ([`crate::search::_line_shape`]) and the cross-line slots
//! ([`crate::search::_cross_line`]).

pub use tantivy::query::{DocUnion, PositionsOf, TermLists};
