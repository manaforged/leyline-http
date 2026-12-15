#![forbid(unsafe_code)]
macro_rules! string_id_serde {
    ($ty:ty) => {
        impl serde::Serialize for $ty {
            fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(self.id())
            }
        }

        impl<'de> serde::Deserialize<'de> for $ty {
            fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let id = String::deserialize(deserializer)?;
                id.parse().map_err(serde::de::Error::custom)
            }
        }
    };
}

pub(crate) mod anchor;
mod bare;
pub(crate) mod brand;
pub(crate) mod browser;
mod coding;
mod extension;
pub(crate) mod fingerprint;
pub(crate) mod h2;
mod h3;
mod identity;
pub(crate) mod languages;
pub(crate) mod permutation;
pub(crate) mod platform;
pub(crate) mod preset;
pub(crate) mod registry;
mod tcp;
pub(crate) mod types;

#[cfg(feature = "scrape")]
pub use crate::audit::Fingerprint;
pub use anchor::HeaderPosition;
pub(crate) use anchor::infer_anchor;
pub(crate) use brand::ChromiumBrand;
pub(crate) use browser::{Browser, Family};
pub use coding::Encoding;
pub(crate) use extension::Carrier;
pub(crate) use fingerprint::FingerprintSpec;
#[cfg(feature = "scrape")]
pub(crate) use fingerprint::{
    JA3_POINT_FORMATS, JA3_RECORD_VERSION, JA4_TCP, akamai_fingerprint,
};
pub(crate) use h2::{DEFAULT_WINDOW_SIZE, NO_PRIORITY_FRAMES, parse_pseudo_order};
pub(crate) use h2::{H2Settings, PseudoOrder, SettingId};
pub(crate) use h3::H3Profile;
#[cfg(feature = "http3")]
pub(crate) use h3::{
    H3ConnectionIdLength, H3CryptoReorder, H3CryptoSplit, H3Grease, H3Order, H3Setting,
    H3TransportParam, H3VersionGrease, H3VersionInformation,
};
pub(crate) use platform::Platform;
pub(crate) use preset::HeaderStyle;
pub use preset::RequestKind;
#[cfg(test)]
pub(crate) use registry::ProfileRegistry;
pub use tcp::TcpProfile;
pub(crate) use types::CertCompression;
pub(crate) use types::TlsVersion;
pub(crate) use types::{BrowserHeaders, BrowserProfile, H2Profile, TlsProfile};
