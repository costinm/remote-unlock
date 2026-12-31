//! Launch identities, named supervisor units and local fuzzy search.
mod identity;
mod instance;
use anyhow::Result;
use fval::wire::Encoder;
pub use identity::{route, validate_compartment, Identity, LaunchPolicy, Route};
pub use instance::{Instance, Lifecycle};

#[derive(Clone, Debug)]
pub struct App {
    pub name: String,
    pub unit: String,
    pub host: Option<String>,
    pub identity: Option<String>,
}

impl App {
    /// ssh-mesh proto/mesh-init.proto: MeshInit.Start(name). No caller-supplied
    /// command, arguments, environment or UID. The unit controls the identity.
    pub fn start_message(&self) -> Result<Vec<u8>> {
        let mut e = Encoder::to_vec();
        e.begin_tagged()?;
        e.u64(2)?;
        e.u64(2)?; // Start
        e.u64(3)?;
        e.u64(1)?; // request ID
        e.u64(5)?;
        e.begin_tagged()?;
        e.u64(1)?;
        e.bytes(self.unit.as_bytes())?;
        e.end()?;
        if let Some(host) = &self.host {
            e.u64(9)?;
            e.bytes(host.as_bytes())?;
        }
        e.u64(13)?;
        e.u64(3)?; // mesh-init
        e.end()?;
        Ok(e.finish_vec())
    }
}

/// Match each word independently, preferring contiguous runs and word starts.
/// Ties retain the source order. Only the query needs a lowercase copy.
pub fn ranked<'a>(query: &str, labels: impl Iterator<Item = &'a str>) -> Vec<usize> {
    let query = query.to_lowercase();
    let mut matches = Vec::new();
    for (index, label) in labels.enumerate() {
        if let Some(score) = query.split_whitespace().try_fold(0, |sum, word| {
            let mut wanted = word.chars().peekable();
            let first = *wanted.peek()?;
            let suffix = &word[first.len_utf8()..];
            let remaining = suffix.chars().count();
            let mut score = 0i64;
            let mut boundary = true;
            let mut adjacent = false;
            let mut chars = label.chars().flat_map(char::to_lowercase);
            let mut pos = 0;
            while let Some(ch) = chars.next() {
                // An earlier initial must not hide a contiguous run (Firefox / fox).
                if ch == first && chars.clone().take(remaining).eq(suffix.chars()) {
                    return Some(
                        sum + 12 * (remaining as i64 + 1) + if boundary { 8 } else { 0 } - pos,
                    );
                }
                pos += 1;
                if wanted.next_if_eq(&ch).is_some() {
                    score += if adjacent {
                        12
                    } else if boundary {
                        8
                    } else {
                        0
                    };
                    if wanted.peek().is_none() {
                        return Some(sum + score);
                    }
                    adjacent = true;
                } else {
                    score -= if adjacent { 3 } else { 1 };
                    adjacent = false;
                }
                boundary = !ch.is_alphanumeric();
            }
            None
        }) {
            matches.push((-score, index));
        }
    }
    matches.sort_unstable();
    matches.into_iter().map(|(_, index)| index).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn words_can_cross_fields_in_either_order() {
        assert_eq!(ranked("fox", ["F-ox", "Firefox"].into_iter()), [1, 0]);
        let rows = ["a: Code Host", "b: Chrome", "a: Chat"];
        assert_eq!(ranked("ch", rows.into_iter()), [1, 2, 0]);
        assert_eq!(ranked("CrM B", rows.into_iter()), [1]);
        assert_eq!(ranked("", rows.into_iter()), [0, 1, 2]);
        assert!(ranked("xyz", rows.into_iter()).is_empty());
    }
}
