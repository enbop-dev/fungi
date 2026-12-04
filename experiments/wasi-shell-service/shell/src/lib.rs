mod pipes;

use std::io::{self, Read, Write};
use std::sync::Mutex;

use brush_builtins::{BuiltinSet, ShellBuilderExt};
use brush_core::extensions::{DefaultErrorFormatter, ProcessLauncher, ShellExtensionsImpl};
use brush_core::processes::{ChildProcess, LaunchRequest};
use brush_core::{ExecutionResult, Shell, SourceInfo};

wit_bindgen::generate!({world: "session"});

#[derive(Default, Clone)]
struct Launcher;
type Extensions = ShellExtensionsImpl<DefaultErrorFormatter, Launcher>;

impl ProcessLauncher for Launcher {
    fn pipeline_pipe(
        &self,
        shell: &Shell<impl brush_core::ShellExtensions>,
        consumer: &brush_core::parser::ast::Command,
    ) -> io::Result<
        Option<(
            brush_core::openfiles::OpenFile,
            brush_core::openfiles::OpenFile,
        )>,
    > {
        pipes::pipe(shell, consumer)
    }

    fn spawn(&self, req: LaunchRequest) -> io::Result<ChildProcess> {
        let outcome = complete(req)?;
        Ok(ChildProcess::from_future(std::future::ready(Ok(outcome))))
    }
}

fn complete(mut req: LaunchRequest) -> io::Result<ExecutionResult> {
    let program = req.program.to_str().ok_or(io::ErrorKind::InvalidInput)?;
    let mut input = req.open_files.remove_fd(0);
    let streamed = pipes::consumer(input.as_ref(), program, &req.args)?;
    let id = match streamed {
        Some(id) => id,
        None => fungi::shell::tools::start(program, &req.args)
            .map_err(|msg| io::Error::new(io::ErrorKind::PermissionDenied, msg))?,
    };
    let mut buf = [0u8; 4096];
    let pumped = (|| {
        if streamed.is_some() || !fungi::shell::tools::wants_input(id) {
            return Ok(());
        }
        while let Some(fd) = &mut input {
            let n = fd.read(&mut buf)?;
            if n == 0
                || !fungi::shell::tools::write_input(id, &buf[..n]).map_err(io::Error::other)?
            {
                break;
            }
        }
        Ok::<_, io::Error>(())
    })();
    drop(input);
    let result = fungi::shell::tools::finish(id).map_err(io::Error::other)?;
    pumped?;
    for (fd, bytes) in [(1, result.stdout), (2, result.stderr)] {
        if let Some(mut output) = req.open_files.remove_fd(fd) {
            output.write_all(&bytes)?;
            output.flush()?;
        }
    }
    Ok(ExecutionResult::new(result.code))
}

#[derive(Clone)]
struct TerminalInput;
impl Read for TerminalInput {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let bytes = fungi::shell::terminal::read_input(buf.len().min(4096) as u32);
        buf[..bytes.len()].copy_from_slice(&bytes);
        Ok(bytes.len())
    }
}
impl Write for TerminalInput {
    fn write(&mut self, _: &[u8]) -> io::Result<usize> {
        Err(io::ErrorKind::Unsupported.into())
    }
    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}
impl brush_core::openfiles::Stream for TerminalInput {
    fn clone_box(&self) -> Box<dyn brush_core::openfiles::Stream> {
        Box::new(self.clone())
    }
}

struct Session {
    runtime: tokio::runtime::Runtime,
    shell: Shell<Extensions>,
}

impl Session {
    fn new() -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .map_err(|e| e.to_string())?;
        let mut shell = runtime
            .block_on(
                Shell::builder_with_extensions::<Extensions>()
                    .default_builtins(BuiltinSet::BashMode)
                    .build(),
            )
            .map_err(|e| e.to_string())?;
        for (name, _) in fungi::shell::tools::catalog() {
            shell
                .program_location_cache_mut()
                .set(&name, format!("/catalog/{name}").into());
        }
        Ok(Self { runtime, shell })
    }
}

// The Wasip3 export can be entered on a different component task each time.
static SESSION: Mutex<Option<Session>> = Mutex::new(None);
struct Component;
impl Guest for Component {
    async fn eval(script: String) -> Result<u8, String> {
        let mut slot = SESSION.try_lock().map_err(|e| e.to_string())?;
        if slot.is_none() {
            *slot = Some(Session::new()?);
        }
        let session = slot.as_mut().unwrap();
        let mut params = session.shell.default_exec_params();
        params.set_fd(
            0,
            brush_core::openfiles::OpenFile::Stream(Box::new(TerminalInput)),
        );
        let _result = session
            .runtime
            .block_on(
                session
                    .shell
                    .run_string(&script, &SourceInfo::default(), &params),
            )
            .map_err(|e| e.to_string())?;
        io::stdout().flush().map_err(|e| e.to_string())?;
        io::stderr().flush().map_err(|e| e.to_string())?;
        Ok(session.shell.last_exit_status())
    }
}
export!(Component);
