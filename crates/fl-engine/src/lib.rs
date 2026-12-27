pub mod api;
pub mod backup;
pub mod club_identity;
pub mod club_names;
pub mod countries;
pub mod game_coverage;
pub mod locations;
pub mod lock;
pub mod log;
pub mod match_db;
pub mod matcher;
pub mod native;
pub mod pages;
pub mod paths;
pub mod pes_names;
pub mod pipeline;
pub mod planning;
pub mod report;
pub mod scrape;
pub mod services;
mod team_catalog;
#[cfg(test)]
mod test_support;

pub use pipeline::{run_update, run_update_with};
pub use services::{Clock, FixedClock, Services, SystemClock};
