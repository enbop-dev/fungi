use std::{path::Path, sync::Arc, time::Duration};

use axum::{
    Router,
    body::{Body, to_bytes},
    extract::State,
    http::{Request, Response, StatusCode, header},
    response::IntoResponse,
};
use http_body_util::{BodyExt, Full};
use tokio::sync::Semaphore;
use wasmtime::{
    Engine, Result, Store, StoreLimitsBuilder,
    component::{Component, HasSelf, Linker, ResourceTable},
};
use wasmtime_wasi::{WasiCtx, WasiCtxView, WasiView};
use wasmtime_wasi_http::{
    Error, RequestOptions, WasiBody, WasiHttpCtx, WasiHttpCtxView, WasiHttpHooks, WasiHttpView,
    p3::{Request as WasiRequest, bindings::ServicePre},
};

use crate::{
    session::Resident,
    tasks::{Tasks, tools},
};

wasmtime::component::bindgen!({
    path: "http/wit", world: "bridge", imports: { default: async | trappable },
});
use fungi::shell_service::session::{self, Evaluation, EvaluationError};

type Transmission = Box<dyn Future<Output = std::result::Result<(), Error>> + Send>;
struct LoopbackOnly;
impl WasiHttpHooks for LoopbackOnly {
    fn send_request(
        &mut self,
        _: Request<WasiBody>,
        _: Option<RequestOptions>,
        _: Transmission,
    ) -> Box<
        dyn Future<Output = std::result::Result<(Response<WasiBody>, Transmission), Error>> + Send,
    > {
        Box::new(async { Err(Error::HttpRequestDenied) })
    }
}

struct Entry {
    tasks: Tasks,
    ctx: WasiCtx,
    table: ResourceTable,
    http: WasiHttpCtx,
    limits: wasmtime::StoreLimits,
    hooks: LoopbackOnly,
    session: Arc<Resident>,
}

impl WasiView for Entry {
    fn ctx(&mut self) -> WasiCtxView<'_> {
        WasiCtxView {
            ctx: &mut self.ctx,
            table: &mut self.table,
        }
    }
}
impl WasiHttpView for Entry {
    fn http(&mut self) -> WasiHttpCtxView<'_> {
        WasiHttpCtxView {
            ctx: &mut self.http,
            table: &mut self.table,
            hooks: &mut self.hooks,
        }
    }
}
impl session::Host for Entry {
    async fn evaluate(
        &mut self,
        script: String,
    ) -> Result<std::result::Result<Evaluation, EvaluationError>> {
        let session = self.session.clone();
        // A lost transport does not drop the in-flight Store. The same session
        // can cancel the tool on another connection or wait for it to finish.
        Ok(tokio::spawn(async move { session.evaluate(script).await }).await?)
    }
    async fn cancel_foreground(&mut self) -> Result<bool> {
        Ok(self.session.cancel_foreground())
    }
}

struct Server {
    runs: Arc<crate::runs::Journal>,
    pre: ServicePre<Entry>,
    session: Arc<Resident>,
    token: String,
    capacity: Semaphore,
}
impl Server {
    async fn execute(&self, request: Request<Body>) -> Result<Response<Body>, StatusCode> {
        if request
            .headers()
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            != Some(&self.token)
        {
            return Err(StatusCode::UNAUTHORIZED);
        }
        let _permit = self
            .capacity
            .try_acquire()
            .map_err(|_| StatusCode::SERVICE_UNAVAILABLE)?;
        let (parts, body) = request.into_parts();
        let bytes = tokio::time::timeout(Duration::from_secs(5), to_bytes(body, 4096))
            .await
            .map_err(|_| StatusCode::REQUEST_TIMEOUT)?
            .map_err(|_| StatusCode::PAYLOAD_TOO_LARGE)?;
        if let Some(route) = parts.uri.path().strip_prefix("/runs/") {
            if parts.method != axum::http::Method::POST {
                return Err(StatusCode::METHOD_NOT_ALLOWED);
            }
            return self
                .runs
                .handle(route, bytes.as_ref(), self.session.clone());
        }
        self.component_request(Request::from_parts(parts, Full::new(bytes)))
            .await
            .map_err(|error| {
                eprintln!("HTTP guest failed: {error:#}");
                StatusCode::INTERNAL_SERVER_ERROR
            })
    }

    async fn component_request(
        &self,
        request: Request<Full<axum::body::Bytes>>,
    ) -> Result<Response<Body>> {
        let mut store = Store::new(
            self.pre.engine(),
            Entry {
                tasks: self.session.request_tasks(),
                ctx: WasiCtx::builder().build(),
                table: ResourceTable::new(),
                http: WasiHttpCtx::new(),
                limits: StoreLimitsBuilder::new()
                    .memory_size(8 * 1024 * 1024)
                    .build(),
                hooks: LoopbackOnly,
                session: self.session.clone(),
            },
        );
        store.limiter(|entry| &mut entry.limits);
        store.set_fuel(20_000_000)?;
        let handler = self.pre.instantiate_async(&mut store).await?;
        let (request, finish) = WasiRequest::from_http(store.data_mut().http().hooks, request);
        store
            .run_concurrent(async |cx| {
                let response = handler
                    .handle(cx, request)
                    .await?
                    .map_err(|error| wasmtime::format_err!("{error:?}"))?;
                let response = cx.with(|store| response.into_http(store, async { Ok(()) }))?;
                let (parts, body) = response.into_parts();
                let contents = body.collect().await?.to_bytes();
                finish.await?;
                Ok(Response::from_parts(parts, Body::from(contents)))
            })
            .await?
    }
}

async fn dispatch(State(server): State<Arc<Server>>, request: Request<Body>) -> impl IntoResponse {
    server.execute(request).await
}

pub fn router(
    engine: &Engine,
    entry: &Path,
    session: Arc<Resident>,
    token: String,
    journal: &Path,
) -> Result<Router> {
    let mut linker = Linker::new(engine);
    wasmtime_wasi::p3::add_to_linker(&mut linker)?;
    wasmtime_wasi_http::p3::add_to_linker(&mut linker)?;
    session::add_to_linker::<_, HasSelf<Entry>>(&mut linker, |entry| entry)?;
    tools::add_to_linker::<_, HasSelf<Tasks>>(&mut linker, |ctx: &mut Entry| &mut ctx.tasks)?;
    let pre = ServicePre::new(linker.instantiate_pre(&Component::from_file(engine, entry)?)?)?;
    let server = Arc::new(Server {
        runs: Arc::new(crate::runs::Journal::open(journal)?),
        pre,
        session,
        token,
        capacity: Semaphore::new(8),
    });
    Ok(Router::new().fallback(dispatch).with_state(server))
}
