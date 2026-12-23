//! The Studio: a browser-based tool for authoring and previewing artifacts,
//! for use while the mobile app is built.
//!
//! Server-rendered HTML with htmx for interactivity and Leaflet for the map,
//! both vendored into the binary (only map tiles are remote). Cookie-
//! authenticated on the author tier: viewers browse, editors and admins write.
//! Reuses admin::csrf and the artifacts coordinate-resolution query.

mod ask;
pub mod assets;
pub mod finder;
pub mod help;
pub mod preview;
pub mod profile;
pub mod review;
pub mod routes;
mod search;
pub mod topics;
pub mod trails;

pub use routes::{redirect_unauthenticated, router};
