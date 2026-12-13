use std::ops::Deref;
use std::sync::{Arc, OnceLock};

use super::HeaderPair;

/// A request header list, owned by one request or shared from the header cache.
#[derive(Clone)]
pub(crate) enum RequestHeaders {
    Owned(Vec<HeaderPair>),
    Shared(Arc<HeaderBlock>),
}

/// A cached header list with its HTTP/1.1 field lines, encoded on first use.
pub(crate) struct HeaderBlock {
    pairs: Vec<HeaderPair>,
    h1: OnceLock<Option<Vec<u8>>>,
    h2_ready: bool,
    h2_list_size: usize,
}

impl RequestHeaders {
    pub(crate) fn shared_block(&self) -> Option<&Arc<HeaderBlock>> {
        match self {
            Self::Owned(_) => None,
            Self::Shared(block) => Some(block),
        }
    }

    pub(crate) fn is_h2_ready(&self) -> bool {
        match self {
            Self::Owned(pairs) => super::h2_ready(pairs),
            Self::Shared(block) => block.h2_ready,
        }
    }

    pub(crate) fn h2_list_size(&self) -> usize {
        match self {
            Self::Owned(pairs) => pairs
                .iter()
                .map(|(name, value)| name.len() + value.len() + 32)
                .sum(),
            Self::Shared(block) => block.h2_list_size,
        }
    }

    /// Returns the list for changes, copying a shared block first.
    pub(crate) fn to_mut(&mut self) -> &mut Vec<HeaderPair> {
        if let Self::Shared(block) = self {
            *self = Self::Owned(block.pairs.clone());
        }
        match self {
            Self::Owned(pairs) => pairs,
            Self::Shared(_) => unreachable!("a shared block was replaced above"),
        }
    }

    pub(crate) fn into_vec(self) -> Vec<HeaderPair> {
        match self {
            Self::Owned(pairs) => pairs,
            Self::Shared(block) => {
                Arc::try_unwrap(block).map_or_else(|block| block.pairs.clone(), |block| block.pairs)
            }
        }
    }

    /// Returns the encoded HTTP/1.1 field lines of a shared block whose fields are all valid.
    pub(crate) fn h1_lines(&self) -> Option<&[u8]> {
        match self {
            Self::Owned(_) => None,
            Self::Shared(block) => block
                .h1
                .get_or_init(|| super::h1::field_lines(&block.pairs))
                .as_deref(),
        }
    }
}

impl Deref for RequestHeaders {
    type Target = [HeaderPair];

    fn deref(&self) -> &[HeaderPair] {
        match self {
            Self::Owned(pairs) => pairs,
            Self::Shared(block) => &block.pairs,
        }
    }
}

impl From<Vec<HeaderPair>> for RequestHeaders {
    fn from(pairs: Vec<HeaderPair>) -> Self {
        Self::Owned(pairs)
    }
}

impl<'a> IntoIterator for &'a RequestHeaders {
    type Item = &'a HeaderPair;
    type IntoIter = std::slice::Iter<'a, HeaderPair>;

    fn into_iter(self) -> Self::IntoIter {
        self.iter()
    }
}

impl HeaderBlock {
    pub(crate) fn new(pairs: Vec<HeaderPair>) -> Self {
        let h2_ready = super::h2_ready(&pairs);
        let h2_list_size = pairs
            .iter()
            .map(|(name, value)| name.len() + value.len() + 32)
            .sum();
        Self {
            pairs,
            h1: OnceLock::new(),
            h2_ready,
            h2_list_size,
        }
    }
}
