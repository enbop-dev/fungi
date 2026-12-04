use crate::http::fungi::shell_service::session::{Evaluation, EvaluationError};
use crate::{
    bindings::{Session, fungi},
    tasks::{ActiveJobs, Capture, Context, FUEL, Tasks, tools},
};
use std::{
    path::Path,
    sync::{Arc, Mutex as SyncMutex},
    time::Duration,
};
use tokio::sync::Mutex;
use wasmtime::{
    Engine, Result, Store, Trap,
    component::{Component, HasSelf, Linker},
};
use wasmtime_wasi::{FsPerms, WasiCtx, WasiCtxView, WasiView, p2::bindings::CommandPre};
const EVAL_DEADLINE: Duration = Duration::from_secs(40);
struct Root {
    io: Option<Arc<crate::runs::Input>>,
    ctx: Context,
    tasks: Tasks,
}

impl fungi::shell::terminal::Host for Root {
    async fn read_input(&mut self, maximum: u32) -> Result<Vec<u8>> {
        match &self.io {
            Some(input) => Ok(input.read(maximum.min(4096) as usize).await),
            None => Ok(vec![]),
        }
    }
}

impl WasiView for Root {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        self.ctx.ctx()
    }
}

pub struct Resident {
    owner: SyncMutex<Option<Arc<crate::runs::Input>>>,
    shell: Session,
    tools: Arc<CommandPre<Context>>,
    store: Mutex<Option<Store<Root>>>,
    active: ActiveJobs,
    stdout: Capture,
    stderr: Capture,
}

impl Resident {
    pub async fn new(engine: &Engine, shell: &Path, tool: &Path, workspace: &Path) -> Result<Self> {
        let mut tool_linker = Linker::new(engine);
        wasmtime_wasi::p2::add_to_linker_async(&mut tool_linker)?;
        let tool = Component::from_file(engine, tool)?;
        let tools = Arc::new(CommandPre::new(tool_linker.instantiate_pre(&tool)?)?);
        let mut shell_linker = Linker::new(engine);
        wasmtime_wasi::p3::add_to_linker(&mut shell_linker)?;
        tools::add_to_linker::<_, HasSelf<Tasks>>(&mut shell_linker, |root: &mut Root| {
            &mut root.tasks
        })?;
        fungi::shell::terminal::add_to_linker::<_, HasSelf<Root>>(&mut shell_linker, |root| root)?;
        let stdout = Capture::default();
        let stderr = Capture::default();
        let mut wasi = WasiCtx::builder();
        wasi.preopened_dir(workspace, "/work", FsPerms::ReadWrite)?
            .stdout(stdout.clone())
            .stderr(stderr.clone());
        let active = ActiveJobs::default();
        let mut store = Store::new(
            engine,
            Root {
                io: None,
                ctx: Context::new(wasi.build()),
                tasks: Tasks::new(tools.clone(), active.clone(), true),
            },
        );
        store.limiter(|root| &mut root.ctx.limits);
        store.set_fuel(FUEL)?;
        store.fuel_async_yield_interval(Some(100_000))?;
        let shell = Session::instantiate_async(
            &mut store,
            &Component::from_file(engine, shell)?,
            &shell_linker,
        )
        .await?;
        let init = "cd /work".to_string();
        let status = store
            .run_concurrent(async |cx| shell.call_eval(cx, init).await)
            .await??;
        wasmtime::ensure!(status == Ok(0), "initializing the workspace: {status:?}");
        Ok(Self {
            owner: SyncMutex::default(),
            shell,
            tools,
            store: Mutex::new(Some(store)),
            active,
            stdout,
            stderr,
        })
    }

    pub(crate) fn request_tasks(&self) -> Tasks {
        Tasks::new(self.tools.clone(), ActiveJobs::default(), false)
    }

    pub async fn evaluate(
        &self,
        script: String,
    ) -> std::result::Result<Evaluation, EvaluationError> {
        self.run(script, None).await
    }

    pub(crate) fn snapshot(&self, input: &Arc<crate::runs::Input>) -> (String, String) {
        let owner = self.owner.lock().unwrap();
        if owner.as_ref().is_some_and(|o| Arc::ptr_eq(o, input)) {
            (self.stdout.snapshot(), self.stderr.snapshot())
        } else {
            Default::default()
        }
    }
    pub(crate) fn interrupt(&self, input: &Arc<crate::runs::Input>) {
        let owner = self.owner.lock().unwrap();
        if owner.as_ref().is_some_and(|o| Arc::ptr_eq(o, input)) {
            self.cancel_foreground();
        }
    }
    pub(crate) async fn run(
        &self,
        script: String,
        input: Option<Arc<crate::runs::Input>>,
    ) -> std::result::Result<Evaluation, EvaluationError> {
        let mut slot = self.store.try_lock().map_err(|_| EvaluationError::Busy)?;
        let Some(store) = slot.as_mut() else {
            return Err(EvaluationError::Ended);
        };
        store.set_fuel(FUEL).map_err(|_| EvaluationError::Ended)?;
        store.data_mut().tasks.interrupted = input.as_ref().map(|i| i.interrupted.clone());
        store.data_mut().io = input.clone();
        *self.owner.lock().unwrap() = input;
        let execution = store.run_concurrent(async |cx| self.shell.call_eval(cx, script).await);
        let result = tokio::time::timeout(EVAL_DEADLINE, execution).await;
        *self.owner.lock().unwrap() = None;
        store.data_mut().io = None;
        let Ok(result) = result else {
            for (_, task) in self.active.lock().unwrap().drain() {
                task.abort();
            }
            *slot = None;
            self.stdout.take();
            self.stderr.take();
            return Err(EvaluationError::ScriptFailed(
                "evaluation exceeded the 40 second deadline; restart the service".into(),
            ));
        };
        let result = result.and_then(|result| result);
        store.data_mut().tasks.clear();
        self.active.lock().unwrap().clear();
        let (stdout, out_truncated) = self.stdout.take();
        let (stderr, err_truncated) = self.stderr.take();
        match result {
            Ok(Ok(status)) => Ok(Evaluation {
                status,
                stdout,
                stderr,
                truncated: out_truncated || err_truncated,
            }),
            Ok(Err(message)) => Err(EvaluationError::ScriptFailed(message)),
            Err(error) => {
                let message = if error.downcast_ref::<Trap>() == Some(&Trap::OutOfFuel) {
                    "evaluation exceeded the instruction budget; restart the worker"
                } else {
                    "evaluation trapped; restart the worker"
                };
                eprintln!("Brush session ended: {error:#}");
                *slot = None;
                Err(EvaluationError::ScriptFailed(message.into()))
            }
        }
    }

    pub fn cancel_foreground(&self) -> bool {
        let mut cancelled = false;
        for task in self.active.lock().unwrap().values() {
            if !task.is_finished() {
                task.abort();
                cancelled = true;
            }
        }
        cancelled
    }
}
