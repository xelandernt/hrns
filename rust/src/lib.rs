mod acp;
mod app;
mod attachments;
mod composer;
mod elicitation;
mod highlight;
mod mcp_types;
mod options;
mod preferences;
mod skills;
mod socket;
mod subagents;
mod theme;
mod tool_input;
mod transcript;

#[cfg(not(target_family = "wasm"))]
mod client_io;
#[cfg(not(target_family = "wasm"))]
mod config_file;
#[cfg(not(target_family = "wasm"))]
mod mcp;
#[cfg(not(target_family = "wasm"))]
mod model_options;
#[cfg(not(target_family = "wasm"))]
mod native;
#[cfg(not(target_family = "wasm"))]
mod terminal_title;
#[cfg(target_family = "wasm")]
mod web;

/// Run the native client.
///
/// # Safety
///
/// The process must have no other thread yet: startup moves variables out of the process
/// environment, which is only sound while no other thread can read it.
#[cfg(not(target_family = "wasm"))]
pub unsafe fn run() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: the caller guarantees the process has no other thread.
    unsafe { native::run() }?;
    Ok(())
}

#[cfg(target_family = "wasm")]
pub use web::WebTerminal;
