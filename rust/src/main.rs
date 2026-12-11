#[cfg(not(target_family = "wasm"))]
fn main() -> Result<(), Box<dyn std::error::Error>> {
    // SAFETY: `main` has not started any thread.
    unsafe { hrns_tui::run() }
}

#[cfg(target_family = "wasm")]
fn main() {}
