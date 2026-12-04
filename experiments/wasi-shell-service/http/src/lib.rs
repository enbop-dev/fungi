wit_bindgen::generate!({ world: "entry", generate_all });
use fungi::shell_service::session::{self, EvaluationError};
use serde_json::{Value, json};
use wasi::http::types::{ErrorCode, Fields, Method, Request, Response};

struct Entry;
impl exports::wasi::http::handler::Guest for Entry {
    async fn handle(request: Request) -> Result<Response, ErrorCode> {
        let path = request.get_path_with_query().unwrap_or_default();
        let (status, body) = if !matches!(request.get_method(), Method::Post) {
            (405, json!({"error": "use POST"}))
        } else {
            match path.as_str() {
                "/catalog" => (200, json!({"tools": fungi::shell::tools::catalog()})),
                "/eval" | "/argv" => {
                    let (_done, done) = wit_future::new(|| Ok(()));
                    let (contents, trailers) = Request::consume_body(request, done);
                    let bytes = contents.collect().await;
                    trailers.await?;
                    if path == "/argv" {
                        argv(&bytes)
                    } else {
                        match String::from_utf8(bytes) {
                            Ok(script) if !script.trim().is_empty() => evaluate(&script),
                            _ => (400, json!({"error": "expected a nonempty UTF-8 script"})),
                        }
                    }
                }
                "/cancel" if session::cancel_foreground() => (202, json!({"cancelled": true})),
                "/cancel" => (409, json!({"error": "no foreground WASI tool"})),
                _ => (404, json!({"error": "unknown route"})),
            }
        };
        respond(status, body)
    }
}

fn argv(bytes: &[u8]) -> (u16, Value) {
    use fungi::shell::tools;
    let Ok((tool, args, input)) = serde_json::from_slice::<(String, Vec<String>, String)>(bytes)
    else {
        return (400, json!({"error":"expected [tool, argv, stdin]"}));
    };
    let job = match tools::start(&format!("/catalog/{tool}"), &args) {
        Ok(id) => id,
        Err(reason) => return (403, json!({"error":reason})),
    };
    if let Err(reason) = tools::write_input(job, input.as_bytes()) {
        tools::abort(job);
        return (422, json!({"error":reason}));
    }
    match tools::finish(job) {
        Ok(result) => (
            200,
            json!({"status":result.code,"stdout":String::from_utf8_lossy(&result.stdout),
                                  "stderr":String::from_utf8_lossy(&result.stderr),"truncated":false}),
        ),
        Err(reason) => (422, json!({"error":reason})),
    }
}

fn evaluate(script: &str) -> (u16, Value) {
    match session::evaluate(script) {
        Ok(result) => (
            200,
            json!({"status": result.status, "stdout": result.stdout,
                                  "stderr": result.stderr, "truncated": result.truncated}),
        ),
        Err(EvaluationError::Busy) => (409, json!({"error": "session is busy"})),
        Err(EvaluationError::Ended) => (503, json!({"error": "session ended; restart the worker"})),
        Err(EvaluationError::ScriptFailed(message)) => (422, json!({"error": message})),
    }
}

fn respond(status: u16, body: Value) -> Result<Response, ErrorCode> {
    let (mut writer, reader) = wit_stream::new();
    let (_trailers, trailers) = wit_future::new(|| Ok(None));
    let headers = Fields::new();
    headers.append("content-type", b"application/json").unwrap();
    let (response, _sent) = Response::new(headers, Some(reader), trailers);
    response.set_status_code(status).unwrap();
    wit_bindgen::spawn_local(async move {
        let _ = writer.write_all(body.to_string().into_bytes()).await;
    });
    Ok(response)
}
export!(Entry);
