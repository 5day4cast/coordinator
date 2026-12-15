pub mod api;
pub mod config;
pub mod domain;
pub use coordinator_infra as infra;
#[cfg(test)]
mod layer_boundary_tests;
pub mod metrics;
pub mod satellite_sync;
pub mod startup;
pub use coordinator_templates as templates;

// Entry points for the `coordinator` and `wallet-cli` binaries (in `coordinator-cli`); everything
// else is reached through its module.
pub use config::{
    get_settings_with_cli, setup_logger, BitcoinSettings, CliSettings, ConfigurableSettings,
    LnSettings,
};
pub use infra::bitcoin::{Bitcoin, BitcoinClient, SendOptions};
pub use startup::Application;
