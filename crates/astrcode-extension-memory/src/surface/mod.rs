//! External surface boundaries (DTOs live ONLY in this module):
//! - LLM tools (`memory_save`, `memory_search`, `memory_forget`, `history_search`)
//! - Session/Provider/Lifecycle hooks
//! - Versioned plugin services (`memory.*@2`)
//! - Authenticated Workbench HTTP console routes

pub(crate) mod hooks;
pub(crate) mod http_api;
pub(crate) mod service;
pub(crate) mod tools;
