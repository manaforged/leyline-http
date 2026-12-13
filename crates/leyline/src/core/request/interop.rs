use std::cell::RefCell;
use std::sync::Arc;

use http::HeaderMap;

use super::download::Download;
use super::send::http_scheme;
use super::{Carry, Draft, RequestBuilder};
use crate::core::Redirect;
use crate::core::config::Proxy;
use crate::core::headers::HeaderList;
use crate::core::retry::Retry;
use crate::core::session::{BeforeSend, Protocol, Session};
use crate::deadline::Timeout;
use crate::error::{Error, Result};
use crate::profile::{HeaderPosition, RequestKind};
use crate::wire::Body;

const MAX_RECYCLED_HEADERS: usize = 64;

thread_local! {
    static HOOK_HEADERS: RefCell<HeaderMap> = RefCell::new(HeaderMap::new());
}

fn take_hook_headers(min_cap: usize) -> HeaderMap {
    let mut map = HOOK_HEADERS
        .try_with(|cell| {
            cell.try_borrow_mut()
                .map(|mut slot| std::mem::take(&mut *slot))
                .ok()
        })
        .ok()
        .flatten()
        .unwrap_or_default();
    if map.capacity() < min_cap {
        map.reserve(min_cap);
    }
    map
}

fn return_hook_headers(mut map: HeaderMap) {
    map.clear();
    if let Ok(()) = HOOK_HEADERS.try_with(|cell| {
        if let Ok(mut slot) = cell.try_borrow_mut() {
            *slot = map;
        }
    }) {}
}

#[derive(Clone, Default)]
struct Layout(Vec<(http::HeaderName, Option<HeaderPosition>)>);

impl Draft {
    pub(super) fn hooked(&mut self, session: &Session, hook: &BeforeSend) -> Result<()> {
        let layout = (self.headers.has_anchors() || self.headers.len() > 1)
            .then(|| Layout::of(&self.headers));
        let single = if layout.is_none() {
            self.headers.entries().next().map(|e| e.name.clone())
        } else {
            None
        };
        let mut request = self.as_http()?;
        let sent = request.uri().clone();
        let outcome = hook(&mut request);
        let (mut parts, body) = request.into_parts();
        self.body = body;
        let recycle = parts.headers.len() <= MAX_RECYCLED_HEADERS
            && parts.headers.capacity() <= MAX_RECYCLED_HEADERS;
        let headers_result = outcome.and_then(|()| match layout {
            Some(layout) => layout.list(&parts.headers).map(|list| self.headers = list),
            None => {
                fill_header_list_from_map(&mut self.headers, &mut parts.headers, single.as_ref());
                Ok(())
            }
        });
        if recycle {
            return_hook_headers(parts.headers);
        }
        headers_result?;
        self.method = parts.method;
        if parts.uri != sent {
            let url = absolute(&parts.uri)?;
            http_scheme(&url)?;
            self.url = Some(url.into());
        }
        self.refresh_inferred_preset(session);
        Ok(())
    }

    pub(super) fn into_http(mut self, default_retry: &Retry) -> Result<http::Request<Body>> {
        let layout = Layout::of(&self.headers);
        let mut request = self.as_http()?;
        let carry = &mut self.carry;
        let options = request.extensions_mut();
        if carry.preset_user
            && let Some(kind) = carry.preset.take()
        {
            options.insert(kind);
        } else {
            carry.preset = None;
        }
        carry.preset_user = false;
        let mut retry = None;
        if let Some(overrides) = carry.overrides.as_deref_mut() {
            if let Some(timeouts) = overrides.timeouts.take() {
                options.insert(timeouts);
            }
            retry = overrides.retry_policy.take();
            if let Some(redirect) = overrides.redirect.take() {
                options.insert(redirect);
            }
            if let Some(proxy) = overrides.proxy.take() {
                options.insert(proxy);
            }
        }
        match retry {
            Some(policy) if policy.is_configured() => {
                options.insert(policy);
            }
            Some(_) => {}
            None if default_retry.is_configured() => {
                options.insert(default_retry.clone());
            }
            None => {}
        }
        if let Some(protocol) = carry.protocol.take() {
            options.insert(protocol);
        }
        if !layout.0.is_empty() {
            options.insert(layout);
        }
        if let Some(download) = self.build.as_deref_mut().and_then(|b| b.download.take()) {
            options.insert(download);
        }
        options.insert(self.carry);
        Ok(request)
    }

    fn as_http(&mut self) -> Result<http::Request<Body>> {
        let url = self
            .url()
            .ok_or_else(|| Error::from(url::ParseError::EmptyHost))?;
        let uri = url.as_str().parse::<http::Uri>()?;
        let mut headers = take_hook_headers(
            self.headers
                .len()
                .saturating_add(2)
                .min(MAX_RECYCLED_HEADERS),
        );
        for entry in self.headers.drain_entries() {
            headers.append(entry.name, entry.value);
        }
        let mut request = http::Request::new(std::mem::take(&mut self.body));
        *request.method_mut() = std::mem::take(&mut self.method);
        *request.uri_mut() = uri;
        *request.headers_mut() = headers;
        Ok(request)
    }
}

fn fill_header_list_from_map(
    list: &mut HeaderList,
    headers: &mut HeaderMap,
    first: Option<&http::HeaderName>,
) {
    list.reserve(headers.len());
    let mut current: Option<http::HeaderName> = None;
    for (name, value) in headers.drain() {
        if let Some(name) = name {
            current = Some(name);
        }
        if let Some(name) = current.as_ref() {
            list.push_raw(name.clone(), value, None);
        }
    }
    if let Some(first) = first {
        list.move_first_to_front(first);
    }
}

impl RequestBuilder {
    pub(crate) fn from_http(session: &Session, request: http::Request<Body>) -> Self {
        let (mut parts, body) = request.into_parts();
        let url = absolute(&parts.uri);
        let mut builder = Self::new(
            session,
            parts.method,
            url.as_ref().ok().cloned().map(Into::into),
        );
        if let Err(err) = url {
            builder.fail(err);
        }
        let options = &mut parts.extensions;
        let layout = options.remove::<Layout>().unwrap_or_default();
        match layout.list(&parts.headers) {
            Ok(headers) => builder.draft.headers = headers,
            Err(err) => builder.fail(err),
        }
        builder.draft.body = body;
        if let Some(download) = options.remove::<Box<Download>>() {
            builder.draft.build_extras_mut().download = Some(download);
        }
        if let Some(rest) = options.remove::<Carry>() {
            let fresh = std::mem::replace(&mut builder.draft.carry, rest);
            builder.draft.carry.preset = fresh.preset;
            if let Some(overrides) = builder.draft.carry.overrides.as_deref_mut() {
                overrides.retry_policy = None;
            }
        }
        if let Some(kind) = options.remove::<RequestKind>() {
            builder = builder.kind(kind);
        }
        if let Some(timeouts) = options.remove::<Timeout>() {
            builder = builder.timeout(timeouts);
        }
        if let Some(policy) = options.remove::<Retry>() {
            builder = builder.retry(policy);
        }
        if let Some(policy) = options.remove::<Redirect>() {
            builder = builder.redirect(policy);
        }
        if let Some(proxy) = options.remove::<Proxy>() {
            builder = builder.proxy(proxy);
        }
        if let Some(protocol) = options.remove::<Protocol>() {
            builder = builder.protocol(protocol);
        }
        builder
    }
}

fn absolute(uri: &http::Uri) -> Result<Arc<url::Url>> {
    Ok(Arc::new(url::Url::parse(&uri.to_string())?))
}

impl Layout {
    fn of(headers: &HeaderList) -> Self {
        Self(
            headers
                .entries()
                .map(|entry| (entry.name.clone(), entry.anchor))
                .collect(),
        )
    }

    fn list(&self, headers: &HeaderMap) -> Result<HeaderList> {
        let mut left: Vec<_> = headers
            .keys()
            .map(|name| (name, headers.get_all(name).iter()))
            .collect();
        let mut list = HeaderList::new();
        for (name, anchor) in &self.0 {
            let values = left.iter_mut().find(|(kept, _)| *kept == name);
            let Some(value) = values.and_then(|(_, values)| values.next()) else {
                continue;
            };
            match anchor {
                Some(anchor) => list.append_anchored(*anchor, name.clone(), value.clone())?,
                None => list.append(name.clone(), value.clone())?,
            }
        }
        for (name, values) in left {
            for value in values {
                list.append(name.clone(), value.clone())?;
            }
        }
        Ok(list)
    }
}
