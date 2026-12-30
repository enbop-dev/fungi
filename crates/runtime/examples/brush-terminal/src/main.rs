//! A single-page terminal served over a loopback HTTP connection.
#[cfg(target_os = "wasi")]
mod server;

#[cfg(target_os = "wasi")]
fn main() -> std::io::Result<()> {
    server::run()
}

#[cfg(not(target_os = "wasi"))]
fn main() -> Result<(), &'static str> {
    Err("build brush-terminal for wasm32-wasip3")
}
