//! Opt-in adapter for the experimental WASI Shell Service. The administrator
//! installs the worker next to fungi and provisions its components per node.
//! No launch path or native argument is selected by a remote service file.
use std::{fs, path::Path};

use anyhow::{Context, Result, ensure};
use fungi_config::paths::FungiPaths;
use tokio::process::Command;

use super::{model::ServicePortProtocol, providers::WasmtimeServiceState};

pub(super) fn command(
    launcher: &Path,
    home: &Path,
    state: &WasmtimeServiceState,
) -> Result<Option<Command>> {
    let manifest = &state.manifest;
    let bundle = home.join("shell-service");
    if manifest.name != "wasi-shell" || !bundle.try_exists()? {
        return Ok(None);
    }
    let [mount] = manifest.mounts.as_slice() else {
        anyhow::bail!("wasi-shell requires one service appdata mount");
    };
    let [port] = manifest.ports.as_slice() else {
        anyhow::bail!("wasi-shell requires one TCP endpoint");
    };
    let id = state
        .service_dir
        .file_name()
        .and_then(|name| name.to_str())
        .context("missing local service ID")?;
    let workspace = FungiPaths::from_fungi_home(home).service_appdata_dir(id);
    ensure!(
        mount.runtime_path.trim_start_matches('/') == "work"
            && mount.host_path == workspace
            && workspace.canonicalize()? == workspace,
        "wasi-shell may only mount its own appdata at /work"
    );
    ensure!(
        port.protocol == ServicePortProtocol::Tcp
            && port.service_port != 0
            && manifest.command.is_empty()
            && manifest.env.is_empty()
            && manifest.working_dir.is_none(),
        "wasi-shell accepts one TCP port and no custom launch options"
    );
    let entry = bundle.join("http.wasm");
    let len = entry.metadata()?.len();
    ensure!(
        len <= 1024 * 1024
            && state.staged_component_path.metadata()?.len() == len
            && fs::read(&entry)? == fs::read(&state.staged_component_path)?,
        "wasi-shell HTTP component does not match the locally provisioned bundle"
    );
    let worker = launcher.with_file_name(format!(
        "fungi-shell-worker{}",
        std::env::consts::EXE_SUFFIX
    ));
    let mut cmd = Command::new(worker);
    cmd.kill_on_drop(true)
        .arg(bundle.join("shell.wasm"))
        .arg(entry)
        .arg(bundle.join("coreutils.wasm"))
        .arg(workspace)
        .arg(bundle.join("token"))
        .env("FUNGI_SHELL_CACHE", bundle.join("cache"))
        .env("FUNGI_SHELL_PORT", port.service_port.to_string());
    Ok(Some(cmd))
}
