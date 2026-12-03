//! Host transport profile and ingress feature declarations.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

/// An ingress capability supplied by the active host transport.
///
/// Separate from extension authority capabilities: a capability grants an admitted
/// extension authority, while a transport feature determines whether that extension
/// can be admitted at all.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TransportFeature {
    /// The transport admits extensions requiring authenticated HTTP; the HTTP gateway separately
    /// enforces authentication on requests to protected routes.
    AuthenticatedHttp,
}

impl TransportFeature {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthenticatedHttp => "authenticated_http",
        }
    }
}

/// Immutable features exposed by one active transport composition.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct TransportProfile {
    features: BTreeSet<TransportFeature>,
}

impl TransportProfile {
    pub fn new(features: impl IntoIterator<Item = TransportFeature>) -> Self {
        Self {
            features: features.into_iter().collect(),
        }
    }

    fn supports(&self, feature: TransportFeature) -> bool {
        self.features.contains(&feature)
    }

    pub fn missing(
        &self,
        required: impl IntoIterator<Item = TransportFeature>,
    ) -> Vec<TransportFeature> {
        required
            .into_iter()
            .filter(|feature| !self.supports(*feature))
            .collect()
    }
}
