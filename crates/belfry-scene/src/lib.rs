//! Scene model for Belfry and an importer for XSplit Broadcaster
//! presentation files.

pub mod model;
pub mod xsplit;

pub use model::*;
pub use xsplit::{import_xsplit, import_xsplit_file, looks_like_xsplit, ImportError, ImportNote, ImportReport};
