//! Pipelines: discovery and validation (`catalog`, `spec`, `builtin`),
//! prompt templating (`template`), the autonomy knobs' stages and gates
//! (`autonomy`), team stage names and merges (`team`), swarm plans that
//! assign a team its roles (`swarm`), what archond ships
//! (`ship`), the run state machine (`engine`), the strict scenario gate
//! (`scenarios`), and edits to the unstarted stages of a run (`reshape`).
//! No process spawning and no store access: the daemon drives this crate.

pub mod acceptance;
pub mod autonomy;
pub mod builtin;
pub mod catalog;
pub mod contract;
pub mod engine;
pub mod evidence;
mod gate;
pub mod layout;
pub mod proposals;
mod record;
pub mod reshape;
pub mod review;
pub mod risk;
pub mod risk_accepted;
mod scenarios;
mod sections;
pub mod ship;
pub mod sized_nudges;
pub mod spec;
pub mod swarm;
pub mod team;
pub mod template;
pub mod workers;

pub use catalog::{Catalog, CatalogSources};
pub use engine::{ApprovedProposal, EngineAction, OperatorWait, RunDriver, SpawnPlan};
pub use gate::{
    check_records, opens_with_record_refusal, record_refusal, refuses_ship_record, submission_text,
};
pub use record::{RecordError, Refusal, Remedy};
pub use ship::{ShipOutcome, ShipPlan, ShipRecord, attribution_lines, pr_body};
pub use spec::PipelineSpec;
pub use template::RunVars;
