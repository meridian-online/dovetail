//! dovetail-core — the modelling layer's reusable library: detection, the plan
//! model, and emission. survey discovers how to load unfamiliar data; this
//! crate holds the detection layer that decision rests on.
//!
//! The core is pure Rust and holds all behaviour; the `dovetail` CLI is a thin
//! layer over it.

pub mod combine;
pub mod datapackage;
pub mod derived;
pub mod detect;
pub mod emit;
pub mod enrich;
pub mod eval;
pub mod evidence;
pub mod finetype_ext;
pub mod identifiers;
pub mod landing;
pub mod nested_eval;
pub mod nested_evidence;
pub mod nested_key;
mod nested_profile;
pub mod nested_type;
pub mod nominations;
pub mod ossie;
pub mod packages;
pub mod relate;
pub mod role_corpus;
pub mod role_eval;
pub mod role_key;
pub mod roles;
pub mod sql_tables;
pub mod structure;
pub mod survey;
pub mod transform;
pub mod typing;
pub mod unpick;
pub mod unpick_run;
pub mod unpick_sql;
mod xml_record;

pub use detect::{Detector, SampledInput, ShapeHeuristicDetector};
pub use nominations::{Nomination, Nominations};
pub use structure::{Column, Detection, Format, Structure};

#[cfg(feature = "finetype-guided")]
pub use detect::FinetypeGuidedDetector;
