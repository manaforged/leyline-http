use std::sync::{Arc, LazyLock};

use super::types::BrowserProfile;

const JSON: &str = include_str!(concat!(env!("OUT_DIR"), "/bare.json"));
#[cfg(feature = "profile-toml")]
const SOURCE: &str = include_str!("../../profiles/bare.toml");
const VERSION_TOKEN: &str = "{crate_version}";

static BARE: LazyLock<Arc<BrowserProfile>> = LazyLock::new(|| Arc::new(BrowserProfile::bare()));

impl BrowserProfile {
    pub fn bare() -> Self {
        let json = JSON.replace(VERSION_TOKEN, env!("CARGO_PKG_VERSION"));
        #[cfg(feature = "profile-toml")]
        let source = Some(SOURCE.replace(VERSION_TOKEN, env!("CARGO_PKG_VERSION")));
        #[cfg(not(feature = "profile-toml"))]
        let source: Option<String> = None;
        Self::from_json(&json, source.as_deref())
            .expect("bundled bare profile is statically valid (profile_validation)")
    }

    pub(crate) fn bare_shared() -> Arc<Self> {
        Arc::clone(&*BARE)
    }
}
