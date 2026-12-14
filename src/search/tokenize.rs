//! Tokenization and term interning.

/// Splits text into terms. Stateless and deterministic by construction:
/// the same text must tokenize the same way at every rebuild.
pub trait Tokenizer: Send + Sync + 'static {
    /// Folded into the keyspace names; change it when the tokenization
    /// changes so a persisted index is rebuilt.
    const NAME: &'static str;
    fn tokenize(text: &str) -> Vec<String>;

    /// A term, or the start of one, as the index would hold it: what a
    /// prefix is matched as. By default the one term `term` tokenizes to,
    /// and `term` as written when it is not exactly one.
    fn normalize(term: &str) -> String {
        let mut terms = Self::tokenize(term);
        match terms.len() {
            1 => terms.remove(0),
            _ => term.to_string(),
        }
    }
}

/// Lowercase, split on anything that is not alphanumeric.
pub struct Simple;

impl Tokenizer for Simple {
    const NAME: &'static str = "simple";
    fn tokenize(text: &str) -> Vec<String> {
        text.split(|c: char| !c.is_alphanumeric())
            .filter(|t| !t.is_empty())
            .map(|t| t.to_lowercase())
            .collect()
    }
}

/// A term's interned id: the crate's stable hash (rapidhash v3) of its
/// bytes. Stateless, so a rebuild reproduces it, and 64 bits wide, so
/// collisions are not a practical concern for any vocabulary.
pub fn intern(term: &str) -> u64 {
    crate::hash::stable(term.as_bytes())
}
