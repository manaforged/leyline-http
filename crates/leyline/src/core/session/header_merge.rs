use std::borrow::Cow;

use crate::header_str::HeaderStr;
use crate::profile::{HeaderPosition, infer_anchor};
use crate::util::header_position;
use crate::wire::HeaderPair;

use crate::core::headers::HeaderList;

static INTERNED_HEADERS: &[http::HeaderName] = &[
    http::header::ACCEPT,
    http::header::ACCEPT_ENCODING,
    http::header::ACCEPT_LANGUAGE,
    http::header::AUTHORIZATION,
    http::header::CACHE_CONTROL,
    http::header::CONTENT_LENGTH,
    http::header::CONTENT_TYPE,
    http::header::COOKIE,
    http::header::HOST,
    http::header::ORIGIN,
    http::header::REFERER,
    http::header::USER_AGENT,
];

fn header_name_cow(name: &str) -> Cow<'static, str> {
    if let Some(known) = INTERNED_HEADERS.iter().find(|k| k.as_str() == name) {
        Cow::Borrowed(known.as_str())
    } else if name == "x-api-key" {
        Cow::Borrowed("x-api-key")
    } else {
        Cow::Owned(name.to_owned())
    }
}

fn keep_entry(entry: &crate::core::headers::HeaderEntry, strip_cross_origin: bool) -> bool {
    !(strip_cross_origin && crate::util::cross_origin_header(entry.name.as_str()))
}

fn replace_existing_headers<'a>(
    headers: &mut Vec<HeaderPair>,
    extra: &'a HeaderList,
    strip_cross_origin: bool,
) -> Vec<&'a str> {
    let mut consumed: Vec<&'a str> = Vec::new();
    for entry in extra
        .entries()
        .filter(|e| keep_entry(e, strip_cross_origin))
    {
        if entry.anchor.is_some() {
            continue;
        }
        let name = entry.name.as_str();
        if consumed.contains(&name) {
            continue;
        }
        let Some(pos) = header_position(headers, name) else {
            continue;
        };
        headers.remove(pos);
        for (offset, matched) in extra
            .entries()
            .filter(|e| {
                keep_entry(e, strip_cross_origin) && e.anchor.is_none() && e.name.as_str() == name
            })
            .enumerate()
        {
            let item = (header_name_cow(matched.name.as_str()), text(&matched.value));
            let insert_at = (pos + offset).min(headers.len());
            headers.insert(insert_at, item);
        }
        consumed.push(name);
    }
    consumed
}

pub(crate) fn apply_extra_headers(
    headers: &mut Vec<HeaderPair>,
    extra: &HeaderList,
    strip_cross_origin: bool,
) {
    let consumed = if headers.is_empty() {
        Vec::new()
    } else {
        replace_existing_headers(headers, extra, strip_cross_origin)
    };
    headers.reserve(extra.len());
    let base_len = headers.len();
    let mut insertions: Vec<(usize, Vec<HeaderPair>)> = Vec::new();
    let mut tail: Vec<HeaderPair> = Vec::new();
    for entry in extra
        .entries()
        .filter(|e| keep_entry(e, strip_cross_origin))
    {
        let name = entry.name.as_str();
        if entry.anchor.is_none() && consumed.contains(&name) {
            continue;
        }
        let anchor = entry.anchor.or_else(|| infer_anchor(name));
        let target_idx = anchor_target_index(&headers[..base_len], anchor);
        let item = (header_name_cow(name), text(&entry.value));
        if target_idx == base_len && insertions.is_empty() {
            headers.push(item);
        } else if target_idx == base_len {
            tail.push(item);
        } else if let Some((_, bucket)) = insertions.iter_mut().find(|(i, _)| *i == target_idx) {
            bucket.push(item);
        } else {
            insertions.push((target_idx, vec![item]));
        }
    }

    insertions.sort_by_key(|b| std::cmp::Reverse(b.0));
    for (idx, bucket) in insertions {
        for (offset, item) in bucket.into_iter().enumerate() {
            let insert_at = (idx + offset).min(headers.len());
            headers.insert(insert_at, item);
        }
    }
    headers.extend(tail);
}

fn text(v: &http::HeaderValue) -> HeaderStr {
    match std::str::from_utf8(v.as_bytes()) {
        Ok(s) => HeaderStr::from(s),
        Err(_) => HeaderStr::from(String::from_utf8_lossy(v.as_bytes()).into_owned()),
    }
}

fn anchor_target_index(headers: &[HeaderPair], anchor: Option<HeaderPosition>) -> usize {
    let Some(anchor) = anchor else {
        return headers.len();
    };
    let Some(idx) = header_position(headers, anchor.anchor_name()) else {
        return headers.len();
    };
    if anchor.is_before() { idx } else { idx + 1 }
}

#[cfg(test)]
mod tests;
