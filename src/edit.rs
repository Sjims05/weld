//! Text edits on a source file, made from syn's positions and applied all at once.
//!
//! Most edits are insertions that open and close around an expression (`HOOK(` and `)`), so
//! several mods can wrap the same spot: the mod that loads first ends up outermost.

use anyhow::{Result, bail};
use proc_macro2::LineColumn;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Kind {
    /// Inserted text that opens around something (or a statement put in front of it).
    Open,
    /// Inserted text that closes around something.
    Close,
    /// Text replaced from `start` to `end`; nothing else may change inside it.
    Replace,
}

#[derive(Clone, Debug)]
pub struct Edit {
    pub start: usize,
    pub end: usize,
    pub text: String,
    pub kind: Kind,
    /// Load-order position of the mod; lower is outer.
    pub rank: usize,
    /// Who asked for it, for error messages.
    pub owner: String,
    /// For the opening half of a pair made by `around`: where its closing half goes.
    pub closes_at: Option<usize>,
}

impl Edit {
    pub fn open(at: usize, text: impl Into<String>, rank: usize, owner: &str) -> Self {
        Self { start: at, end: at, text: text.into(), kind: Kind::Open, rank, owner: owner.into(), closes_at: None }
    }

    pub fn close(at: usize, text: impl Into<String>, rank: usize, owner: &str) -> Self {
        Self { start: at, end: at, text: text.into(), kind: Kind::Close, rank, owner: owner.into(), closes_at: None }
    }

    /// An opening and a closing insertion around `start..end`.
    pub fn around(start: usize, end: usize, open: &str, close: &str, rank: usize, owner: &str) -> [Self; 2] {
        let mut first = Self::open(start, open, rank, owner);
        first.closes_at = Some(end);
        [first, Self::close(end, close, rank, owner)]
    }

    pub fn replace(start: usize, end: usize, text: impl Into<String>, rank: usize, owner: &str) -> Self {
        Self { start, end, text: text.into(), kind: Kind::Replace, rank, owner: owner.into(), closes_at: None }
    }

    /// At one position: closings (inner first), then openings (outer first), then a replacement.
    fn order(&self) -> (u8, i64) {
        let rank = self.rank as i64;
        match self.kind {
            Kind::Close => (0, -rank),
            Kind::Open => (1, rank),
            Kind::Replace => (2, 0),
        }
    }
}

/// Applies all edits to `text`. Identical insertions (such as two mods both making a parameter
/// `mut`) are made once.
pub fn apply(text: &str, mut edits: Vec<Edit>) -> Result<String> {
    check_nesting(&edits)?;
    edits.sort_by(|a, b| a.start.cmp(&b.start).then(a.order().cmp(&b.order())));
    edits.dedup_by(|later, earlier| {
        later.kind == Kind::Open && later.text == "mut " && later.start == earlier.start && later.text == earlier.text
    });
    let mut out = String::with_capacity(text.len() + edits.iter().map(|e| e.text.len()).sum::<usize>());
    let mut pos = 0;
    let mut last_replace: Option<&Edit> = None;
    for e in &edits {
        if e.start < pos {
            let r = last_replace.expect("only replacements skip text");
            bail!(
                "{} replaces code that {} also changes; they can't both apply (change the load order or drop one)",
                r.owner,
                e.owner
            );
        }
        out.push_str(&text[pos..e.start]);
        out.push_str(&e.text);
        pos = e.end;
        if e.kind == Kind::Replace {
            last_replace = Some(e);
        }
    }
    out.push_str(&text[pos..]);
    Ok(out)
}

/// Pairs made by `around` must nest: where two overlap, one holds the other, and where they share an
/// end, the outer one (lower rank) is the one that reaches further. Otherwise the woven code wouldn't
/// compile, so it's refused here with both owners named.
fn check_nesting(edits: &[Edit]) -> Result<()> {
    let pairs: Vec<(usize, usize, usize, &str)> =
        edits.iter().filter_map(|e| e.closes_at.map(|end| (e.start, end, e.rank, e.owner.as_str()))).collect();
    for (i, a) in pairs.iter().enumerate() {
        for b in &pairs[i + 1..] {
            let (outer, inner) = if (a.2, a.0) <= (b.2, b.0) { (a, b) } else { (b, a) };
            let overlap = inner.0 < outer.1 && outer.0 < inner.1;
            if a.2 != b.2 && overlap && !(outer.0 <= inner.0 && inner.1 <= outer.1) {
                bail!(
                    "{} and {} change overlapping code that doesn't nest (for example `wrap` and `before`/`after`                      on the same awaited call); change the load order, the order in the manifest, or drop one",
                    outer.3,
                    inner.3
                );
            }
        }
    }
    Ok(())
}

/// Turns syn's line/column positions (1-based line, column in chars) into byte offsets.
pub struct LineIndex<'a> {
    text: &'a str,
    starts: Vec<usize>,
}

impl<'a> LineIndex<'a> {
    pub fn new(text: &'a str) -> Self {
        let starts = std::iter::once(0).chain(text.match_indices('\n').map(|(i, _)| i + 1)).collect();
        Self { text, starts }
    }

    pub fn offset(&self, lc: LineColumn) -> usize {
        let start = self.starts[lc.line - 1];
        let line = &self.text[start..];
        start + line.char_indices().nth(lc.column).map_or(line.len(), |(i, _)| i)
    }

    /// Byte range of anything syn can give a span for.
    pub fn range(&self, node: &impl syn::spanned::Spanned) -> (usize, usize) {
        let span = node.span();
        (self.offset(span.start()), self.offset(span.end()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_insertions_follow_load_order() {
        let text = "x = f(a);";
        let mut edits = Vec::new();
        edits.extend(Edit::around(4, 8, "A(", ")", 0, "a"));
        edits.extend(Edit::around(4, 8, "B(", ")", 1, "b"));
        assert_eq!(apply(text, edits).unwrap(), "x = A(B(f(a)));");
    }

    #[test]
    fn replacement_conflicts_name_both_mods() {
        let text = "fn f() { g(); }";
        let edits = vec![
            Edit::replace(7, 15, "{ h() }", 0, "mod a: replace `f`"),
            Edit::open(9, "x();", 1, "mod b: head `f`"),
        ];
        let err = apply(text, edits).unwrap_err().to_string();
        assert!(err.contains("mod a") && err.contains("mod b"), "{err}");
    }
}
