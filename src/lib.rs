pub mod access;
pub mod authorized_repos;
pub mod catalog_policy;
pub mod clevos_auth;
pub mod cli;
pub mod config;
pub mod device_auth;
pub mod music_hosts;
pub mod dispatch;
pub mod git;
pub mod handlers;
pub mod http_stats;
pub mod permissions;
pub mod inference_cache;
pub mod si_console_state;
pub mod si_curation_worker;
pub mod taste;
pub mod user_analysis;
pub mod irc_bus;
pub mod irc_mesh;
pub mod mesh_events;
pub mod mesh_role;
pub mod notify;
pub mod park_tls;
pub mod peer_hook;
pub mod peer_notify;
pub mod post_push_sync;
pub mod router;
pub mod transpiler;
pub mod types;

#[cfg(test)]
mod tests;

pub use dispatch::{dispatch_request, dispatch_request_blocking};
pub use handlers::helpers;
pub use router::build_router;
pub use types::{
    AppState, GitResolveResult, ServeContext, DEFAULT_BRANCH, DEFAULT_IPFS_CACHE_ROOT,
    HEADER_BRANCH, HEADER_REPO, HEADER_TREE,
};
