use http::{HeaderName, HeaderValue};

use crate::error::{Error, Kind, Result};
use crate::profile::HeaderPosition;
use crate::wire::HeaderPair;

#[expect(
    clippy::map_err_ignore,
    reason = "the public HeaderList API takes impl TryInto with no bound on the error type, so the source cannot be kept"
)]
pub(crate) fn name(n: impl TryInto<HeaderName>) -> Result<HeaderName> {
    n.try_into()
        .map_err(|_| Error::new(Kind::Request).with_message("invalid header name"))
}

#[expect(
    clippy::map_err_ignore,
    reason = "the public HeaderList API takes impl TryInto with no bound on the error type, so the source cannot be kept"
)]
pub(crate) fn value(v: impl TryInto<HeaderValue>) -> Result<HeaderValue> {
    v.try_into()
        .map_err(|_| Error::new(Kind::Request).with_message("invalid header value"))
}

pub(crate) fn utf8_pair(
    n: impl TryInto<HeaderName>,
    v: impl TryInto<HeaderValue>,
    label: &str,
) -> std::result::Result<(String, String), String> {
    let name = name(n).map_err(|err| err.to_string())?;
    let key = name.as_str();
    let val = value(v)
        .ok()
        .and_then(|v| std::str::from_utf8(v.as_bytes()).ok().map(str::to_owned))
        .ok_or_else(|| format!("invalid {label} `{}`", key.escape_debug()))?;
    Ok((key.to_owned(), val))
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HeaderEntry {
    pub(crate) name: HeaderName,
    pub(crate) value: HeaderValue,
    pub(crate) anchor: Option<HeaderPosition>,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub(crate) struct HeaderList {
    inner: Vec<HeaderEntry>,
}

impl std::fmt::Debug for HeaderList {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list()
            .entries(crate::util::masked(
                self.inner
                    .iter()
                    .map(|entry| (entry.name.as_str(), entry.value.as_bytes())),
            ))
            .finish()
    }
}

impl HeaderList {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn len(&self) -> usize {
        self.inner.len()
    }

    pub(crate) fn reserve(&mut self, additional: usize) {
        self.inner.reserve(additional);
    }

    pub(crate) fn has_anchors(&self) -> bool {
        self.inner.iter().any(|entry| entry.anchor.is_some())
    }

    pub(crate) fn drain_entries(&mut self) -> impl Iterator<Item = HeaderEntry> + '_ {
        self.inner.drain(..)
    }

    pub(crate) fn push_raw(
        &mut self,
        name: HeaderName,
        value: HeaderValue,
        anchor: Option<HeaderPosition>,
    ) {
        self.inner.push(HeaderEntry {
            name,
            value,
            anchor,
        });
    }

    pub(crate) fn move_first_to_front(&mut self, name: &HeaderName) {
        if let Some(idx) = self.inner.iter().position(|e| e.name == name) {
            self.inner[..=idx].rotate_right(1);
        }
    }

    pub(crate) fn from_pairs<N, V>(headers: Vec<(N, V)>) -> Result<Self>
    where
        N: TryInto<HeaderName>,
        V: TryInto<HeaderValue>,
    {
        let mut list = Self::new();
        for (n, v) in headers {
            list.append(n, v)?;
        }
        Ok(list)
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.inner.is_empty()
    }

    fn push(
        &mut self,
        n: impl TryInto<HeaderName>,
        v: impl TryInto<HeaderValue>,
        anchor: Option<HeaderPosition>,
    ) -> Result<()> {
        if self.inner.is_empty() {
            self.inner.reserve(2);
        }
        self.push_raw(name(n)?, value(v)?, anchor);
        Ok(())
    }

    pub(crate) fn append(
        &mut self,
        n: impl TryInto<HeaderName>,
        v: impl TryInto<HeaderValue>,
    ) -> Result<()> {
        self.push(n, v, None)
    }

    pub(crate) fn set(
        &mut self,
        n: impl TryInto<HeaderName>,
        v: impl TryInto<HeaderValue>,
    ) -> Result<()> {
        let name = name(n)?;
        let value = value(v)?;
        self.remove_all(name.as_str());
        self.push_raw(name, value, None);
        Ok(())
    }

    pub(crate) fn append_anchored(
        &mut self,
        anchor: HeaderPosition,
        n: impl TryInto<HeaderName>,
        v: impl TryInto<HeaderValue>,
    ) -> Result<()> {
        self.push(n, v, Some(anchor))
    }

    pub(crate) fn remove_all(&mut self, name: &str) {
        self.inner
            .retain(|entry| !entry.name.as_str().eq_ignore_ascii_case(name));
    }

    pub(crate) fn remove_where(&mut self, drop: impl Fn(&HeaderName) -> bool) {
        self.inner.retain(|entry| !drop(&entry.name));
    }

    pub(crate) fn get(&self, name: &str) -> Option<&HeaderValue> {
        self.inner
            .iter()
            .find(|entry| entry.name.as_str().eq_ignore_ascii_case(name))
            .map(|entry| &entry.value)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&HeaderName, &HeaderValue)> {
        self.inner.iter().map(|entry| (&entry.name, &entry.value))
    }

    pub(crate) fn entries(&self) -> impl Iterator<Item = &HeaderEntry> {
        self.inner.iter()
    }
}

impl<N, V> TryFrom<Vec<(N, V)>> for HeaderList
where
    N: TryInto<HeaderName>,
    V: TryInto<HeaderValue>,
{
    type Error = Error;

    fn try_from(headers: Vec<(N, V)>) -> Result<Self> {
        Self::from_pairs(headers)
    }
}

pub(crate) fn reorder(headers: &mut Vec<HeaderPair>, order: &[String]) {
    let rank = |name: &str| order.iter().position(|n| n.eq_ignore_ascii_case(name));
    let mut groups: Vec<(usize, Vec<HeaderPair>)> = Vec::new();
    let mut tail: Vec<HeaderPair> = Vec::new();
    let mut interior: Vec<HeaderPair> = Vec::new();
    for header in std::mem::take(headers) {
        match (rank(&header.0), groups.last_mut()) {
            (Some(pos), _) => {
                if let Some(last) = groups.last_mut() {
                    last.1.append(&mut interior);
                }
                groups.push((pos, vec![header]));
            }
            (None, Some(_)) => interior.push(header),
            (None, None) => tail.push(header),
        }
    }
    tail.append(&mut interior);
    groups.sort_by_key(|group| group.0);
    headers.extend(groups.into_iter().flat_map(|group| group.1));
    headers.extend(tail);
}
