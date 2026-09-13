//! kubeclaw-broker: the credential broker. The only component in the
//! system that ever holds a plaintext secret (spec §5).

pub mod catalog;
pub mod token;

pub use catalog::{Catalog, CatalogEntry, CredentialId, CredentialPosition, SecretRef};
pub use token::{Claims, KeyRing};
