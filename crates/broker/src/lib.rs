//! kubeclaw-broker: the credential broker. The only component in the
//! system that ever holds a plaintext secret (spec §5).

pub mod catalog;
pub mod proxy;
pub mod token;

pub use catalog::{
    Catalog, CatalogEntry, CredentialId, CredentialPosition, Destination, RangeError, SecretRef,
    ServableCatalog, UpstreamScheme,
};
pub use proxy::{build_router, AppState, FileSecretStore, SecretStore, SecretValue};
pub use token::{
    Claims, IdentityClaims, KeyRing, VerifyingKeyRing, TYP_BROKER, TYP_IDENTITY, TYP_TUNNEL,
};
