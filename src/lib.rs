//! orest - a PostgREST-compatible REST API server for Oracle Database.
//!
//! The crate is split along the same seams as PostgREST itself:
//!
//! * [`query`] - the URL grammar (`select`, filters, `order`, `and`/`or`)
//! * [`plan`] - a request resolved against the schema cache
//! * [`sql`] - the Oracle dialect (identifiers, binds, JSON generation)
//! * [`schema`] - the schema cache and the data dictionary queries
//! * [`db`] - sessions, transactions and session setup
//! * [`api`] - media types, preferences and ranges
//! * [`auth`] - JWT verification and role selection
//! * [`server`] - routing and the read path

pub mod api;
pub mod auth;
pub mod config;
pub mod db;
pub mod error;
pub mod openapi;
pub mod plan;
pub mod queries;
pub mod query;
pub mod schema;
pub mod server;
pub mod sql;
