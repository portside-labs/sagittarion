//! Sagittarion core.
//!
//! Everything the UI and the drivers agree on lives here:
//!
//! * [`config`]: what a saved connection looks like (secrets are kept apart, in the OS keychain).
//! * [`driver`]: the [`Driver`] trait every database backend implements.
//! * [`result`]: columnar, append-only result storage that drivers stream into and the grid reads from
//!   without copying. This is what lets the app hold millions of rows.
//! * [`schema`]: catalog and table metadata for the sidebar and the structure view.
//! * [`dialect`]: identifier quoting, literals and the SQL the app writes on the user's behalf.
//! * [`split`]: splitting scripts into statements, per dialect.
//! * [`export`]: streaming CSV, TSV, JSON, SQL and Markdown writers.

pub mod config;
pub mod ddl;
pub mod dialect;
pub mod driver;
pub mod error;
pub mod export;
pub mod format;
pub mod kind;
pub mod result;
pub mod schema;
pub mod split;
pub mod value;

pub use config::*;
pub use dialect::Dialect;
pub use driver::*;
pub use error::DbError;
pub use kind::DbKind;
pub use result::*;
pub use schema::*;
pub use value::*;

/// Re-exported so drivers share one cancellation type.
pub use tokio_util::sync::CancellationToken;
