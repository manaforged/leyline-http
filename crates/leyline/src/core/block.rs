use std::sync::{Arc, LazyLock};

use http::{HeaderName, StatusCode};
use serde::Deserialize;

use crate::core::response::Response;
use crate::error::{Error, Result};
use crate::wire::text;

const STATUS_VENDOR: &str = "status";
const BUILTIN_JSON: &str = include_str!(concat!(env!("OUT_DIR"), "/blocks.json"));

static BUILTIN_RULES: LazyLock<Rules> = LazyLock::new(|| {
    Rules::from_json(BUILTIN_JSON).expect("bundled block rules are statically valid")
});

/// A bot-protection page detected in a response, with the vendor name.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Block {
    /// The vendor served a challenge page.
    Challenge(String),
    /// The vendor served a captcha.
    Captcha(String),
    /// The vendor denied the request.
    Denied(String),
}

impl Block {
    /// Returns the name of the vendor that served the block.
    #[must_use]
    pub fn vendor(&self) -> &str {
        match self {
            Block::Challenge(vendor) | Block::Captcha(vendor) | Block::Denied(vendor) => vendor,
        }
    }
}

impl std::fmt::Display for Block {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Block::Challenge(vendor) => write!(f, "challenge ({vendor})"),
            Block::Captcha(vendor) => write!(f, "captcha ({vendor})"),
            Block::Denied(vendor) => write!(f, "denied ({vendor})"),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Kind {
    Challenge,
    Captcha,
    #[serde(alias = "block")]
    Denied,
}

#[derive(Debug, Clone, Default)]
pub(crate) struct Rules {
    rules: Arc<Vec<BlockRule>>,
}

#[derive(Debug, Clone)]
struct BlockRule {
    vendor: String,
    kind: Kind,
    status: Option<StatusCode>,
    header: Option<HeaderName>,
    value: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RulesFile {
    #[serde(default)]
    rule: Vec<RuleEntry>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleEntry {
    vendor: String,
    kind: Kind,
    status: Option<u16>,
    header: Option<String>,
    value: Option<String>,
}

impl Rules {
    pub(crate) fn builtin() -> Self {
        BUILTIN_RULES.clone()
    }

    fn from_file(file: RulesFile) -> Result<Self> {
        let rules = file
            .rule
            .into_iter()
            .map(BlockRule::try_from)
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            rules: Arc::new(rules),
        })
    }

    fn from_json(source: &str) -> Result<Self> {
        let file: RulesFile = serde_json::from_str(source)
            .map_err(|e| Error::new(crate::error::Kind::Config).with_source(e))?;
        Self::from_file(file)
    }

    #[cfg(feature = "profile-toml")]
    pub(crate) fn from_toml(source: &str) -> Result<Self> {
        let file: RulesFile = toml::from_str(source)
            .map_err(|e| Error::new(crate::error::Kind::Config).with_source(e))?;
        Self::from_file(file)
    }

    pub(crate) fn statuses(statuses: impl IntoIterator<Item = u16>) -> Result<Self> {
        let rules = statuses
            .into_iter()
            .map(|code| {
                let status = StatusCode::from_u16(code).map_err(|e| {
                    Error::config(format!("block status {code} is not a status code: {e}"))
                })?;
                Ok(BlockRule {
                    vendor: STATUS_VENDOR.to_string(),
                    kind: Kind::Denied,
                    status: Some(status),
                    header: None,
                    value: None,
                })
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(Self {
            rules: Arc::new(rules),
        })
    }

    pub(crate) fn extend(&mut self, other: Rules) {
        Arc::make_mut(&mut self.rules).extend(other.rules.iter().cloned());
    }

    #[inline]
    pub(crate) fn check(&self, response: &Response) -> Option<Block> {
        if self.rules.is_empty() {
            return None;
        }
        self.check_parts(response.status(), &response.parts.headers)
    }

    pub(crate) fn check_parts(
        &self,
        status: StatusCode,
        headers: &crate::wire::Fields,
    ) -> Option<Block> {
        self.rules
            .iter()
            .find(|rule| rule.matches(status, headers))
            .map(BlockRule::block)
    }
}

impl TryFrom<RuleEntry> for BlockRule {
    type Error = Error;

    fn try_from(entry: RuleEntry) -> Result<Self> {
        let invalid = |message: String| Error::config(message);
        if entry.status.is_none() && entry.header.is_none() {
            return Err(invalid(format!(
                "block rule for {} needs a status or a header",
                entry.vendor
            )));
        }
        if entry.value.is_some() && entry.header.is_none() {
            return Err(invalid(format!(
                "block rule for {} has a value without a header",
                entry.vendor
            )));
        }
        let status = entry
            .status
            .map(StatusCode::from_u16)
            .transpose()
            .map_err(|e| Error::new(crate::error::Kind::Config).with_source(e))?;
        let header = entry
            .header
            .map(|name| HeaderName::from_bytes(name.as_bytes()))
            .transpose()
            .map_err(|e| Error::new(crate::error::Kind::Config).with_source(e))?;
        Ok(Self {
            vendor: entry.vendor,
            kind: entry.kind,
            status,
            header,
            value: entry.value,
        })
    }
}

impl BlockRule {
    fn block(&self) -> Block {
        let vendor = self.vendor.clone();
        match self.kind {
            Kind::Challenge => Block::Challenge(vendor),
            Kind::Captcha => Block::Captcha(vendor),
            Kind::Denied => Block::Denied(vendor),
        }
    }

    fn matches(&self, status: StatusCode, headers: &crate::wire::Fields) -> bool {
        if self.status.is_some_and(|want| want != status) {
            return false;
        }
        let Some(header) = &self.header else {
            return true;
        };
        if header.as_str() == "cf-mitigated" && !headers.seen().cf_mitigated {
            return false;
        }
        let Some(expected) = &self.value else {
            return headers.any_value(header, |_| true);
        };
        headers.any_value(header, |value| {
            text(value).is_some_and(|value| value.trim().eq_ignore_ascii_case(expected))
        })
    }
}
