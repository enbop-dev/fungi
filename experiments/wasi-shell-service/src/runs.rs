//! Worker-private execution receipts. Persist the claim before any guest code runs.
use crate::{http::fungi::shell_service::session::EvaluationError, session::Resident};
use axum::{
    body::Body,
    http::{Response, StatusCode as S},
};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fs::{self, File},
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};
use tokio::sync::Notify;

#[derive(Default)]
pub(crate) struct Input {
    pub interrupted: Arc<std::sync::atomic::AtomicBool>,
    state: Mutex<(VecDeque<u8>, bool)>,
    changed: Notify,
}
impl Input {
    pub async fn read(&self, max: usize) -> Vec<u8> {
        loop {
            let changed = self.changed.notified();
            {
                let mut state = self.state.lock().unwrap();
                let count = max.min(state.0.len());
                if count > 0 || state.1 || max == 0 {
                    return state.0.drain(..count).collect();
                }
            }
            changed.await;
        }
    }
    fn feed(&self, bytes: &[u8], close: bool) -> Result<(), S> {
        let mut state = self.state.lock().unwrap();
        if !bytes.is_empty() && state.1 {
            return Err(S::CONFLICT);
        }
        if bytes.len() + state.0.len() > 4096 {
            return Err(S::TOO_MANY_REQUESTS);
        }
        state.0.extend(bytes);
        state.1 |= close;
        self.changed.notify_one();
        Ok(())
    }
}
pub(crate) struct Journal {
    dir: PathBuf,
    _lock: File,
    current: Mutex<Option<(String, Arc<Input>)>>,
}
type Reply = Result<Response<Body>, S>;
fn reply(status: S, body: Value) -> Reply {
    Ok(Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap())
}
impl Journal {
    pub fn open(dir: &Path) -> wasmtime::Result<Self> {
        fs::create_dir_all(dir)?;
        let lock = File::options()
            .write(true)
            .create(true)
            .truncate(false)
            .open(dir.join(".lock"))?;
        lock.try_lock()?;
        Ok(Self {
            dir: dir.to_owned(),
            _lock: lock,
            current: Mutex::default(),
        })
    }
    fn save(&self, id: &str, data: &Value) -> std::io::Result<()> {
        let tmp = self.dir.join(".pending");
        let mut file = File::create(&tmp)?;
        file.write_all(data.to_string().as_bytes())?;
        file.sync_all()?;
        fs::rename(tmp, self.dir.join(id))?;
        File::open(&self.dir)?.sync_all()
    }
    pub fn handle(self: &Arc<Self>, route: &str, body: &[u8], session: Arc<Resident>) -> Reply {
        let (id, op) = route.split_once('/').ok_or(S::NOT_FOUND)?;
        if id.len() != 32
            || !id
                .bytes()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
        {
            return Err(S::BAD_REQUEST);
        }
        let mut current = self.current.lock().unwrap();
        let input = current
            .as_ref()
            .filter(|(key, _)| key == id)
            .map(|(_, io)| io.clone());
        if matches!(op, "stdin" | "eof" | "cancel") {
            let input = input.ok_or(S::CONFLICT)?;
            if op != "stdin" && !body.is_empty() {
                return Err(S::BAD_REQUEST);
            }
            input.feed(body, op != "stdin")?;
            if op == "cancel" {
                input
                    .interrupted
                    .store(true, std::sync::atomic::Ordering::SeqCst);
                session.interrupt(&input);
            }
            return reply(S::OK, json!({"accepted":true}));
        }
        if !matches!(op, "submit" | "interactive" | "status") {
            return Err(S::NOT_FOUND);
        }
        let script = std::str::from_utf8(body).map_err(|_| S::BAD_REQUEST)?;
        let existing = match fs::read(self.dir.join(id)) {
            Ok(bytes) => Some(
                serde_json::from_slice::<Value>(&bytes).map_err(|_| S::INTERNAL_SERVER_ERROR)?,
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(_) => return Err(S::INTERNAL_SERVER_ERROR),
        };
        if let Some(rec) = existing {
            if op != "status" && (rec["script"] != script || rec["mode"] != op) {
                return Err(S::CONFLICT);
            }
            if !rec["result"].is_null() {
                return reply(S::OK, rec["result"].clone());
            }
            return match input {
                Some(input) => {
                    let (stdout, stderr) = session.snapshot(&input);
                    reply(
                        S::ACCEPTED,
                        json!({"state":"running","stdout":stdout,"stderr":stderr}),
                    )
                }
                None => reply(
                    S::OK,
                    json!({"state":"unknown","error":"Inspect workspace before deciding whether to submit a new run"}),
                ),
            };
        }
        if op == "status" {
            return Err(S::NOT_FOUND);
        }
        if script.trim().is_empty() {
            return Err(S::BAD_REQUEST);
        }
        if current.is_some() {
            return Err(S::CONFLICT);
        }
        if fs::read_dir(&self.dir)
            .map_err(|_| S::INTERNAL_SERVER_ERROR)?
            .take(1026)
            .count()
            >= 1025
        {
            return Err(S::INSUFFICIENT_STORAGE);
        }
        let io = Arc::new(Input::default());
        io.feed(&[], op == "submit")?;
        let mut receipt = json!({"script":script,"mode":op});
        self.save(id, &receipt)
            .map_err(|_| S::INTERNAL_SERVER_ERROR)?;
        *current = Some((id.into(), io.clone()));
        let (id, script, journal) = (id.to_owned(), script.to_owned(), self.clone());
        tokio::spawn(async move {
            let result = match session.run(script, Some(io)).await {
                Ok(e) => {
                    json!({"state":"done","status":e.status,"stdout":e.stdout,"stderr":e.stderr,"truncated":e.truncated})
                }
                Err(e) => json!({"state":"failed","error":match e {
                    EvaluationError::Busy=>"session busy".into(),EvaluationError::Ended=>"session ended".into(),
                    EvaluationError::ScriptFailed(msg)=>msg}}),
            };
            let mut current = journal.current.lock().unwrap();
            receipt["result"] = result;
            if let Err(error) = journal.save(&id, &receipt) {
                eprintln!("failed to persist run result: {error}")
            }
            *current = None;
        });
        reply(S::ACCEPTED, json!({"state":"running"}))
    }
}
