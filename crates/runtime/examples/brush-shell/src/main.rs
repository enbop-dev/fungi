#[cfg(target_os = "wasi")]
fn main() -> std::io::Result<()> {
    brush_shell::guest::run()
}

#[cfg(not(target_os = "wasi"))]
fn main() -> Result<(), &'static str> {
    Err("build brush-shell for wasm32-wasip3 and run with fungi run --tasks --no-task-preopens")
}
