mod bindings;
mod http;
mod runs;
mod session;
mod tasks;

use std::{path::PathBuf, sync::Arc};

use tokio::net::TcpListener;
use wasmtime::{Config, Engine, Result};

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [shell, entry, coreutils, workspace, token_file] = args.as_slice() else {
        wasmtime::bail!(
            "usage: fungi-shell-worker SHELL.wasm HTTP.wasm COREUTILS.wasm WORKSPACE TOKEN_FILE"
        );
    };
    let journal = token_file.parent().unwrap().join("runs");
    let token = tokio::fs::read_to_string(token_file).await?;
    let token = token.trim();
    wasmtime::ensure!(
        token.len() >= 32 && token.bytes().all(|b| b.is_ascii_alphanumeric()),
        "use a random alphanumeric token with at least 32 characters"
    );
    wasmtime::ensure!(workspace.is_dir(), "workspace must exist");
    let mut config = Config::new();
    config
        .wasm_component_model_async(true)
        .consume_fuel(true)
        .cranelift_opt_level(wasmtime::OptLevel::None);
    if let Some(directory) = std::env::var_os("FUNGI_SHELL_CACHE") {
        let mut cache = wasmtime::CacheConfig::new();
        cache.with_directory(PathBuf::from(directory));
        config.cache(Some(wasmtime::Cache::new(cache)?));
    }
    let engine = Engine::new(&config)?;
    let session = Arc::new(session::Resident::new(&engine, shell, coreutils, workspace).await?);
    let server = http::router(&engine, entry, session, format!("Bearer {token}"), &journal)?;
    let port = std::env::var("FUNGI_SHELL_PORT")
        .unwrap_or_else(|_| "0".into())
        .parse::<u16>()?;
    let listener = TcpListener::bind(("127.0.0.1", port)).await?;
    println!("listening {}", listener.local_addr()?);
    axum::serve(listener, server)
        .await
        .map_err(wasmtime::Error::from)
}
