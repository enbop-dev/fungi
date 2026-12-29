use fungi_runtime::tasks::ChildFilesystem;
use wasmtime_cli::commands::{CliLinker, RunCommand};

#[derive(clap::Args)]
pub struct RunArgs {
    /// Allow this component to spawn WASI commands from its --dir mounts.
    /// By default, children inherit all directory grants (experimental).
    #[arg(long)]
    pub tasks: bool,

    /// Give children no directory access. The parent can still load commands from its mounts.
    #[arg(long, requires = "tasks")]
    pub no_task_preopens: bool,

    // Reserved for the daemon worker. This never enables the task imports by itself.
    #[cfg(all(target_os = "linux", feature = "experimental-service-tasks"))]
    #[arg(long, hide = true, requires = "tasks")]
    pub task_worker: bool,

    #[command(flatten)]
    pub command: RunCommand,
}

impl RunArgs {
    pub async fn execute_with_tasks(self) -> wasmtime::Result<()> {
        let policy = if self.no_task_preopens {
            ChildFilesystem::None
        } else {
            ChildFilesystem::Inherit
        };
        let command = run_command(self.command, policy);
        #[cfg(all(target_os = "linux", feature = "experimental-service-tasks"))]
        if self.task_worker {
            use tokio::signal::unix::{SignalKind, signal};
            let mut terminate = signal(SignalKind::terminate())?;
            return fungi_runtime::service::run(command, async {
                terminate.recv().await;
            })
            .await;
        }
        command.await
    }
}

/// Use Wasmtime's normal CLI setup, adding the task imports before instantiation.
pub async fn run_with_tasks(command: RunCommand) -> wasmtime::Result<()> {
    run_command(command, ChildFilesystem::Inherit).await
}

async fn run_command(mut command: RunCommand, policy: ChildFilesystem) -> wasmtime::Result<()> {
    command.run.common.init_logging()?;
    wasmtime::ensure!(
        command.run.validate_cli_enabled()? != Some(false)
            && command.run.common.wasi.p3 != Some(false),
        "--tasks requires WASI CLI and WASIp3"
    );
    wasmtime::ensure!(
        command.run.common.debug.debugger.is_none(),
        "--tasks does not support a debugger sidecar"
    );
    command
        .run
        .common
        .wasm
        .component_model_async
        .get_or_insert(true);
    let engine = command.new_engine()?;
    let main = command.run.load_module(
        &engine,
        command.module_and_args[0].as_ref(),
        command.module_bytes,
    )?;
    let (mut store, mut linker) = command.new_store_and_linker(&engine, &main)?;
    let CliLinker::Component(components) = &mut linker else {
        wasmtime::bail!("--tasks requires a WebAssembly component");
    };
    fungi_runtime::tasks::add_to_linker_with_filesystem(components, store.data_mut(), policy)?;
    command
        .instantiate_and_run(&engine, &mut linker, &main, &mut store)
        .await?;
    Ok(())
}
