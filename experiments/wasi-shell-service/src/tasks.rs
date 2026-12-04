use std::{
    collections::HashMap,
    io::{self, ErrorKind},
    pin::Pin,
    sync::{Arc, Mutex as SyncMutex},
    task::{Context as PollContext, Poll},
};

use tokio::{
    io::{AsyncWrite, AsyncWriteExt, DuplexStream},
    task::{AbortHandle, JoinHandle},
};
use wasmtime::{Result, Store, StoreLimitsBuilder, component::ResourceTable};
use wasmtime_wasi::{
    I32Exit, WasiCtx, WasiCtxView, WasiView,
    cli::{AsyncStdinStream, IsTerminal, StdoutStream},
    p2::bindings::CommandPre,
};

pub(crate) use crate::bindings::fungi::shell::tools;
use tools::Outcome;

pub(crate) const FUEL: u64 = 200_000_000;
const MEMORY: usize = 64 * 1024 * 1024;
const CHUNK: usize = 4096;
const OUTPUT: usize = 8192;

#[derive(Clone, Default)]
pub(crate) struct Capture(Arc<SyncMutex<(Vec<u8>, bool)>>);

impl Capture {
    pub(crate) fn snapshot(&self) -> String {
        let guard = self.0.lock().unwrap();
        let bytes = &guard.0;
        let end = std::str::from_utf8(bytes)
            .err()
            .filter(|e| e.error_len().is_none())
            .map_or(bytes.len(), |e| e.valid_up_to());
        String::from_utf8_lossy(&bytes[..end]).into_owned()
    }
    fn take_bytes(&self) -> (Vec<u8>, bool) {
        std::mem::take(&mut *self.0.lock().unwrap())
    }

    pub(crate) fn take(&self) -> (String, bool) {
        let (bytes, truncated) = self.take_bytes();
        (String::from_utf8_lossy(&bytes).into_owned(), truncated)
    }
}

impl IsTerminal for Capture {
    fn is_terminal(&self) -> bool {
        false
    }
}

impl StdoutStream for Capture {
    fn async_stream(&self) -> Box<dyn AsyncWrite + Send + Sync> {
        Box::new(self.clone())
    }
}

impl AsyncWrite for Capture {
    fn poll_write(
        self: Pin<&mut Self>,
        _: &mut PollContext<'_>,
        input: &[u8],
    ) -> Poll<io::Result<usize>> {
        let (bytes, truncated) = &mut *self.0.lock().unwrap();
        let length = input.len().min(OUTPUT - bytes.len());
        bytes.extend_from_slice(&input[..length]);
        *truncated |= length < input.len();
        Poll::Ready(Ok(input.len()))
    }

    fn poll_flush(self: Pin<&mut Self>, _: &mut PollContext<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(self: Pin<&mut Self>, _: &mut PollContext<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

pub(crate) struct Context {
    wasi: WasiCtx,
    table: ResourceTable,
    pub(crate) limits: wasmtime::StoreLimits,
}

impl Context {
    pub(crate) fn new(wasi: WasiCtx) -> Self {
        Self {
            wasi,
            table: ResourceTable::new(),
            limits: StoreLimitsBuilder::new().memory_size(MEMORY).build(),
        }
    }
}

impl WasiView for Context {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.wasi,
            table: &mut self.table,
        }
    }
}

struct Job {
    input: Option<DuplexStream>,
    running: JoinHandle<Result<Outcome>>,
}

impl Drop for Job {
    fn drop(&mut self) {
        self.running.abort();
    }
}

pub(crate) type ActiveJobs = Arc<SyncMutex<HashMap<u32, AbortHandle>>>;

pub(crate) struct Tasks {
    shell_grant: bool,
    pub interrupted: Option<Arc<std::sync::atomic::AtomicBool>>,
    tools: Arc<CommandPre<Context>>,
    active: ActiveJobs,
    jobs: HashMap<u32, Job>,
    next_id: u32,
}

const CATALOG: &[(&str, &[&str])] = &[
    ("wc", &["-c"]),
    ("wc", &["-l"]),
    ("head", &["-c", "1"]),
    ("head", &["-n", "1"]),
    ("sort", &[]),
    ("sleep", &["30"]),
];

impl Tasks {
    pub(crate) fn new(
        tools: Arc<CommandPre<Context>>,
        active: ActiveJobs,
        shell_grant: bool,
    ) -> Self {
        Self {
            tools,
            active,
            shell_grant,
            interrupted: None,
            jobs: HashMap::new(),
            next_id: 1,
        }
    }
    pub(crate) fn clear(&mut self) {
        self.jobs.clear();
        self.interrupted = None;
    }
    fn allowed(&self) -> impl Iterator<Item = (&'static str, &'static [&'static str])> {
        CATALOG
            .iter()
            .copied()
            .filter(|(tool, _)| self.shell_grant || *tool != "sleep")
    }
}

impl tools::Host for Tasks {
    async fn catalog(&mut self) -> Result<Vec<(String, Vec<String>)>> {
        Ok(self
            .allowed()
            .map(|(tool, args)| (tool.into(), args.iter().map(|s| s.to_string()).collect()))
            .collect())
    }

    async fn start(&mut self, program: String, args: Vec<String>) -> Result<Result<u32, String>> {
        let Some((tool, _)) = self.allowed().find(|(tool, argv)| {
            program.strip_prefix("/catalog/") == Some(*tool) && *argv == args.as_slice()
        }) else {
            return Ok(Err("tool or arguments outside the workspace catalog".into()));
        };
        if self.jobs.len() >= 16 {
            return Ok(Err("foreground pipeline exceeds 16 tools".into()));
        }
        let pre = self.tools.clone();
        let (input, reader) = tokio::io::duplex(CHUNK);
        let running = tokio::spawn(async move {
            let out = Capture::default();
            let err = Capture::default();
            let mut wasi = WasiCtx::builder();
            wasi.args(&["coreutils", tool])
                .args(&args)
                .stdin(AsyncStdinStream::new(reader))
                .stdout(out.clone())
                .stderr(err.clone());
            let mut store = Store::new(pre.engine(), Context::new(wasi.build()));
            store.limiter(|cx| &mut cx.limits);
            store.set_fuel(FUEL)?;
            store.fuel_async_yield_interval(Some(100_000))?;
            let cmd = pre.instantiate_async(&mut store).await?;
            let code = match cmd.wasi_cli_run().call_run(&mut store).await {
                Ok(Ok(())) => 0,
                Ok(Err(())) => 1,
                Err(error) if error.is::<I32Exit>() => {
                    error.downcast_ref::<I32Exit>().unwrap().0.try_into()?
                }
                Err(error) => return Err(error),
            };
            let (stdout, out_truncated) = out.take_bytes();
            let (stderr, err_truncated) = err.take_bytes();
            wasmtime::ensure!(
                !out_truncated && !err_truncated,
                "tool result exceeds 8 KiB"
            );
            Ok(Outcome {
                code,
                stdout,
                stderr,
            })
        });
        let id = self.next_id;
        self.next_id = self
            .next_id
            .checked_add(1)
            .ok_or_else(|| wasmtime::format_err!("tool IDs exhausted"))?;
        self.active
            .lock()
            .unwrap()
            .insert(id, running.abort_handle());
        if self
            .interrupted
            .as_ref()
            .is_some_and(|flag| flag.load(std::sync::atomic::Ordering::SeqCst))
        {
            running.abort();
        }
        self.jobs.insert(
            id,
            Job {
                input: (tool != "sleep").then_some(input),
                running,
            },
        );
        Ok(Ok(id))
    }

    async fn write_input(&mut self, id: u32, chunk: Vec<u8>) -> Result<Result<bool, String>> {
        let Some(input) = self.jobs.get_mut(&id).and_then(|job| job.input.as_mut()) else {
            return if self.jobs.contains_key(&id) {
                Ok(Ok(false))
            } else {
                Ok(Err("no child input".into()))
            };
        };
        if chunk.len() > CHUNK {
            return Ok(Err("tool write exceeds 4 KiB".into()));
        }
        Ok(match input.write_all(&chunk).await {
            Ok(()) => Ok(true),
            Err(error) if error.kind() == ErrorKind::BrokenPipe => Ok(false),
            Err(error) => Err(error.to_string()),
        })
    }

    async fn wants_input(&mut self, id: u32) -> Result<bool> {
        Ok(self.jobs.get(&id).is_some_and(|job| job.input.is_some()))
    }

    async fn abort(&mut self, id: u32) -> Result<()> {
        self.jobs.remove(&id);
        self.active.lock().unwrap().remove(&id);
        Ok(())
    }

    async fn finish(&mut self, id: u32) -> Result<Result<Outcome, String>> {
        let Some(mut job) = self.jobs.remove(&id) else {
            return Ok(Err("no child".into()));
        };
        drop(job.input.take());
        let result = (&mut job.running).await;
        self.active.lock().unwrap().remove(&id);
        match result {
            Ok(Ok(outcome)) => Ok(Ok(outcome)),
            Ok(Err(error)) => {
                eprintln!("WASI tool failed: {error:#}");
                Ok(Err("WASI tool failed its execution limits".into()))
            }
            Err(error) if error.is_cancelled() => Ok(Ok(Outcome {
                code: 130,
                stdout: vec![],
                stderr: vec![],
            })),
            Err(error) => Err(error.into()),
        }
    }
}
