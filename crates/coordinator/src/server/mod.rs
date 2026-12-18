//! The coordinator's startup, in stages (called in this order by the binary's `run_server_inner`):
//! [`params`], [`db`], [`catalog`], the binary's own `build_externals`, [`wiring`], then [`serve`].

pub mod catalog;
pub mod db;
pub mod drain;
pub mod early_health;
pub mod loops;
pub mod params;
pub mod release_gate;
pub mod serve;
pub mod wiring;

pub use catalog::{load_catalog_and_keyring, CatalogAndKeyring};
pub use db::{open_database, open_database_with_tls, Database, Opened};
pub use early_health::EarlyHealth;
pub use params::StartupParams;
pub use serve::{build_recovery, serve, BoundAddrs};
pub use wiring::{bare_broker_base_url, build_wiring, Base, Externals, Wiring};
