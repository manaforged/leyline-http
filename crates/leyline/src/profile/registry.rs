use std::sync::{Arc, LazyLock, OnceLock};

use crate::profile::Browser;
use crate::profile::BrowserProfile;

static SLOTS: LazyLock<Box<[OnceLock<Arc<BrowserProfile>>]>> = LazyLock::new(|| {
    (0..Browser::all().len())
        .map(|_| OnceLock::new())
        .collect::<Vec<_>>()
        .into_boxed_slice()
});

#[must_use]
pub(crate) fn global_browser(browser: Browser) -> &'static Arc<BrowserProfile> {
    let base = browser.base();
    SLOTS[base as usize].get_or_init(|| {
        Arc::new(
            BrowserProfile::from_json(base.profile_json(), base.profile_source_opt())
                .expect("built-in profile is statically valid (profile_validation)"),
        )
    })
}

#[cfg(any(test, feature = "bench-internals"))]
pub struct ProfileRegistry {
    profiles: Vec<Arc<BrowserProfile>>,
}

#[cfg(any(test, feature = "bench-internals"))]
impl std::fmt::Debug for ProfileRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut keys: Vec<(&str, u32)> = self
            .profiles
            .iter()
            .map(|profile| (profile.meta.browser.as_str(), profile.meta.version))
            .collect();
        keys.sort_unstable();
        f.debug_struct("ProfileRegistry")
            .field("profiles", &keys)
            .finish_non_exhaustive()
    }
}

#[cfg(any(test, feature = "bench-internals"))]
impl ProfileRegistry {
    #[cfg(test)]
    fn new() -> Self {
        Self {
            profiles: Vec::new(),
        }
    }

    pub fn builtin() -> Self {
        let mut reg = Self {
            profiles: Vec::new(),
        };
        for browser in Browser::all() {
            reg.load_builtin(*browser);
        }
        reg
    }

    fn load_builtin(&mut self, browser: Browser) {
        self.load_json(browser.profile_json(), browser.profile_source_opt());
    }

    fn load_json(&mut self, json_str: &str, source: Option<&str>) {
        let profile = BrowserProfile::from_json(json_str, source)
            .expect("built-in profile is statically valid (profile_validation)");
        self.insert(profile);
    }

    fn insert(&mut self, profile: BrowserProfile) {
        let profile = Arc::new(profile);
        match self.profiles.iter_mut().find(|old| {
            old.meta.browser == profile.meta.browser && old.meta.version == profile.meta.version
        }) {
            Some(slot) => *slot = profile,
            None => self.profiles.push(profile),
        }
    }

    fn find(&self, browser: &str, version: u32) -> Option<&Arc<BrowserProfile>> {
        self.profiles
            .iter()
            .find(|profile| profile.meta.browser == browser && profile.meta.version == version)
    }

    #[cfg(test)]
    pub(crate) fn get(&self, browser: &str, version: u32) -> Option<&BrowserProfile> {
        self.find(browser, version).map(|profile| &**profile)
    }

    pub fn get_browser(&self, browser: Browser) -> Option<&BrowserProfile> {
        let (name, version) = browser.profile_key();
        self.find(name, version).map(|profile| &**profile)
    }
}

#[cfg(test)]
mod tests;
