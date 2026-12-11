//! Weld API, in the `steel` crate (the program): hands the running server to `weld_api`, so a mod that
//! fails can message the players and stop the server cleanly (`on_mod_failure`, design wasm.md §6).

use std::sync::Arc;

use tokio_util::task::TaskTracker;

use crate::SteelServer;

/// Hook (`head` on `SteelServer::start`): passes the server on; never takes over the start.
pub fn capture_server(server: &mut SteelServer, _tasks: &mut TaskTracker) -> Option<()> {
    steel_core::mods::weld_api::hooks::set_server(&Arc::clone(&server.server));
    None
}
