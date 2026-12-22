//! Profile identity and generic provider/model selection references.

use std::fmt;

use crate::error::RuntimeError;
use crate::manifest::{validate_display_text, validate_identifier, validate_token};

const MAX_PROFILE_ID_BYTES: usize = 256;
const MAX_PROFILE_NAME_BYTES: usize = 128;
const MAX_PROVIDER_ID_BYTES: usize = 128;
const MAX_MODEL_ID_BYTES: usize = 256;

/// Identity of one host profile.
///
/// A profile id is a lowercase dot-separated ASCII identifier up to
/// [`ProfileId::MAX_BYTES`] bytes, for example `default` or `local.research`.
/// It identifies a host configuration profile and carries no authority or
/// package identity.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProfileId(String);

impl ProfileId {
    /// Maximum UTF-8 byte length of a profile identity.
    pub const MAX_BYTES: usize = MAX_PROFILE_ID_BYTES;

    /// Creates a validated profile identity.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`](crate::RuntimeErrorCode::InvalidArgument) when `id` is empty, longer
    /// than [`ProfileId::MAX_BYTES`] UTF-8 bytes, or not a lowercase
    /// dot-separated ASCII identifier.
    pub fn new(id: impl Into<String>) -> Result<Self, RuntimeError> {
        let id = id.into();
        validate_identifier("profile id", &id, Self::MAX_BYTES)?;
        Ok(Self(id))
    }

    /// Returns the profile identity text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProfileId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Bounded display name of one host profile.
///
/// The name is optional human-readable text bounded to
/// [`ProfileName::MAX_BYTES`] UTF-8 bytes without ASCII control characters. It
/// never carries authority or executable behavior.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProfileName(String);

impl ProfileName {
    /// Maximum UTF-8 byte length of a profile display name.
    pub const MAX_BYTES: usize = MAX_PROFILE_NAME_BYTES;

    /// Creates a validated profile display name.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`](crate::RuntimeErrorCode::InvalidArgument) when `name` is empty or
    /// whitespace only, longer than [`ProfileName::MAX_BYTES`] UTF-8 bytes, or
    /// contains an ASCII control character.
    pub fn new(name: impl Into<String>) -> Result<Self, RuntimeError> {
        let name = name.into();
        validate_display_text("profile name", &name, Self::MAX_BYTES)?;
        Ok(Self(name))
    }

    /// Returns the profile display name text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProfileName {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Bounded identifier of a configured model provider.
///
/// A provider id names a host-configured provider adapter (for example
/// `local` or `vendor.example`); it is a lowercase dot-separated ASCII
/// identifier up to [`ProviderId::MAX_BYTES`] bytes. It references host
/// configuration only and embeds no vendor SDK, endpoint URL, credential or
/// transport setting.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ProviderId(String);

impl ProviderId {
    /// Maximum UTF-8 byte length of a provider identifier.
    pub const MAX_BYTES: usize = MAX_PROVIDER_ID_BYTES;

    /// Creates a validated provider identifier.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`](crate::RuntimeErrorCode::InvalidArgument) when `id` is empty, longer
    /// than [`ProviderId::MAX_BYTES`] UTF-8 bytes, or not a lowercase
    /// dot-separated ASCII identifier.
    pub fn new(id: impl Into<String>) -> Result<Self, RuntimeError> {
        let id = id.into();
        validate_identifier("provider id", &id, Self::MAX_BYTES)?;
        Ok(Self(id))
    }

    /// Returns the provider identifier text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProviderId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Opaque vendor model string selected through a configured provider.
///
/// The value is a bounded non-empty printable, non-whitespace ASCII token up
/// to [`ModelId::MAX_BYTES`] bytes, for example `gpt-4o-mini`, `qwen2.5:7b` or
/// `meta-llama/Llama-3.1-8B-Instruct`. The profile schema stores the vendor
/// model string without interpreting vendor semantics or embedding a vendor
/// SDK; the host provider adapter resolves it when a configured model provider
/// exists. URLs and credentials are not model identifiers.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelId(String);

impl ModelId {
    /// Maximum UTF-8 byte length of a vendor model string.
    pub const MAX_BYTES: usize = MAX_MODEL_ID_BYTES;

    /// Creates a validated vendor model string.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`](crate::RuntimeErrorCode::InvalidArgument) when `model` is empty,
    /// longer than [`ModelId::MAX_BYTES`] UTF-8 bytes, or contains whitespace,
    /// control or non-ASCII characters.
    pub fn new(model: impl Into<String>) -> Result<Self, RuntimeError> {
        let model = model.into();
        validate_token("model id", &model, Self::MAX_BYTES)?;
        Ok(Self(model))
    }

    /// Returns the vendor model string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ModelId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// Generic host-side model selection reference.
///
/// A selection pairs one configured provider id with one opaque vendor model
/// string. It contains no provider SDK type, credential, endpoint URL or
/// vendor-specific request option: the host profile/provider layer resolves
/// those when a configured model provider exists.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ModelSelection {
    provider: ProviderId,
    model: ModelId,
}

impl ModelSelection {
    /// Creates a model selection reference.
    pub fn new(provider: ProviderId, model: ModelId) -> Self {
        Self { provider, model }
    }

    /// Returns the selected configured provider id.
    pub fn provider(&self) -> &ProviderId {
        &self.provider
    }

    /// Returns the selected vendor model string.
    pub fn model(&self) -> &ModelId {
        &self.model
    }

    /// Revalidates the provider id and vendor model string bounds.
    ///
    /// The accepted grammar and byte limits match a host provider catalog
    /// selection such as `freya_capabilities::ProviderSelection`: the provider
    /// id is a lowercase dot-separated ASCII identifier up to
    /// [`ProviderId::MAX_BYTES`] bytes and the model string is a printable,
    /// non-whitespace ASCII token up to [`ModelId::MAX_BYTES`] bytes. No
    /// provider is constructed and no network or credential lookup happens.
    ///
    /// # Errors
    ///
    /// Returns [`RuntimeErrorCode::InvalidArgument`](crate::RuntimeErrorCode::InvalidArgument)
    /// when either field violates its `profile/v1` bounds.
    pub fn validate(&self) -> Result<(), RuntimeError> {
        validate_identifier("provider id", self.provider.as_str(), ProviderId::MAX_BYTES)?;
        validate_token("model id", self.model.as_str(), ModelId::MAX_BYTES)?;
        Ok(())
    }

    /// Returns the provider id and opaque vendor model string as borrowed text.
    ///
    /// A composition root maps these two validated strings into its host
    /// provider catalog selection without converting through any vendor SDK or
    /// carrying credentials in the profile schema.
    pub fn as_provider_model(&self) -> (&str, &str) {
        (self.provider.as_str(), self.model.as_str())
    }
}
