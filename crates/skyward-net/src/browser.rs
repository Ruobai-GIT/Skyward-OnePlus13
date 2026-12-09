//! Bounded, asynchronous text browser. Networking and document parsing run off the UI thread.
use crate::http::Servers;

#[derive(Clone, PartialEq)]
pub enum Command {
    Navigate(String),
    Follow(usize),
    Submit {
        form: usize,
        values: Vec<(usize, String)>,
    },
    Back,
    Forward,
    Reload,
    Stop,
}
#[derive(Clone, Default, PartialEq)]
pub struct BrowserState {
    pub generation: u64,
    pub address: String,
    pub loading: bool,
    pub can_back: bool,
    pub can_forward: bool,
    pub document: Option<Document>,
    pub error: Option<String>,
}
// Content and URLs are deliberately absent from Debug, including response titles/labels:
// even apparently harmless text may echo a password or token supplied by a server.
impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Navigate(_) => f.write_str("Navigate([redacted])"),
            Self::Submit { form, values } => f
                .debug_struct("Submit")
                .field("form", form)
                .field("override_count", &values.len())
                .finish(),
            Self::Follow(index) => f.debug_tuple("Follow").field(index).finish(),
            Self::Back => f.write_str("Back"),
            Self::Forward => f.write_str("Forward"),
            Self::Reload => f.write_str("Reload"),
            Self::Stop => f.write_str("Stop"),
        }
    }
}
impl std::fmt::Debug for BrowserState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowserState")
            .field("generation", &self.generation)
            .field("loading", &self.loading)
            .field("can_back", &self.can_back)
            .field("can_forward", &self.can_forward)
            .field("document", &self.document)
            .field("has_error", &self.error.is_some())
            .finish()
    }
}
impl std::fmt::Debug for Document {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Document")
            .field("status", &self.status)
            .field("text_bytes", &self.text.len())
            .field("link_count", &self.links.len())
            .field("form_count", &self.forms.len())
            .field("truncated", &self.truncated)
            .finish()
    }
}
impl std::fmt::Debug for Link {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Link([redacted])")
    }
}
impl std::fmt::Debug for Form {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Form")
            .field("method", &self.method)
            .field("field_count", &self.fields.len())
            .field("unsupported", &self.unsupported.is_some())
            .finish()
    }
}
impl std::fmt::Debug for FormField {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FormField")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}
#[derive(Clone, PartialEq)]
pub struct Document {
    pub url: String,
    pub title: String,
    pub text: String,
    pub status: u16,
    pub links: Vec<Link>,
    pub forms: Vec<Form>,
    pub truncated: bool,
}
#[derive(Clone, PartialEq)]
pub struct Link {
    pub label: String,
    pub url: String,
}
#[derive(Clone, PartialEq)]
pub struct Form {
    pub action: String,
    pub method: Method,
    pub fields: Vec<FormField>,
    pub submit_label: String,
    pub unsupported: Option<String>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Method {
    Get,
    Post,
}
#[derive(Clone, PartialEq)]
pub struct FormField {
    pub name: String,
    pub label: String,
    pub value: String,
    pub kind: FieldKind,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    Text,
    Password,
    Hidden,
}

use std::io::Read;
use std::sync::{
    Arc, Condvar, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::{Duration, Instant};
use url::Url;
mod document;

const URL_LIMIT: usize = 4096;
const BODY_LIMIT: usize = 512 * 1024;
const TEXT_LIMIT: usize = 64 * 1024;
const FIELD_LIMIT: usize = 4096;
const SUBMISSION_LIMIT: usize = 64 * 1024;
const HISTORY_LIMIT: usize = 8;
const HISTORY_BYTES: usize = 1024 * 1024;
const REQUEST_BUDGET: Duration = Duration::from_secs(30);

struct Request {
    generation: u64,
    url: Url,
    method: Method,
    body: String,
}
struct Completion {
    generation: u64,
    result: Result<(Document, Method), String>,
}
#[derive(Default)]
struct Slots {
    pending: Option<Request>,
    completed: Option<Completion>,
}
struct Shared {
    slots: Mutex<Slots>,
    wake: Condvar,
    generation: AtomicU64,
    closed: AtomicBool,
}
struct Entry {
    document: Document,
    method: Method,
}

/// One I/O worker, with a latest-only pending slot and completion slot.
/// Stop/Drop invalidate work immediately, but do not interrupt a blocking DNS/read syscall.
/// Neither method joins the worker. No URL, request, form value or transport error chain is logged.
/// Embedders must suppress ureq TRACE logging: upstream TRACE exposes request queries.
pub struct Browser {
    state: BrowserState,
    shared: Arc<Shared>,
    history: Vec<Entry>,
    cursor: Option<usize>,
    current_method: Option<Method>,
}
impl Browser {
    pub fn new(servers: Servers) -> anyhow::Result<Self> {
        let shared = Arc::new(Shared {
            slots: Mutex::new(Slots::default()),
            wake: Condvar::new(),
            generation: AtomicU64::new(0),
            closed: AtomicBool::new(false),
        });
        let io = shared.clone();
        // Dropping the JoinHandle detaches; the worker owns its own shutdown state.
        std::thread::Builder::new()
            .name("browser-io".into())
            .spawn(move || worker(io, servers))?;
        Ok(Self {
            state: BrowserState::default(),
            shared,
            history: Vec::new(),
            cursor: None,
            current_method: None,
        })
    }
    pub fn dispatch(&mut self, command: Command) -> BrowserState {
        self.invalidate();
        let next = match command {
            Command::Navigate(address) => {
                valid_url(&address).map(|url| (url, Method::Get, String::new()))
            }
            Command::Stop => {
                self.state.address = self
                    .state
                    .document
                    .as_ref()
                    .map(|d| d.url.clone())
                    .unwrap_or_default();
                self.state.error =
                    Some("Stopped (an earlier DNS/read may still be finishing)".into());
                return self.snapshot();
            }
            Command::Follow(index) => self
                .state
                .document
                .as_ref()
                .and_then(|d| d.links.get(index))
                .ok_or_else(|| "Link is no longer available".to_string())
                .and_then(|l| valid_url(&l.url))
                .map(|url| (url, Method::Get, String::new())),
            Command::Back | Command::Forward => {
                if let Some(cursor) = self.cursor {
                    let next = if command == Command::Back {
                        cursor.checked_sub(1)
                    } else {
                        cursor.checked_add(1).filter(|i| *i < self.history.len())
                    };
                    if let Some(next) = next {
                        self.cursor = Some(next);
                        self.state.document = Some(self.history[next].document.clone());
                        self.current_method = Some(self.history[next].method);
                    }
                }
                self.state.address = self
                    .state
                    .document
                    .as_ref()
                    .map(|d| d.url.clone())
                    .unwrap_or_default();
                return self.snapshot();
            }
            Command::Reload => {
                if self.current_method == Some(Method::Post) {
                    Err("Reload requires resubmit form explicitly".into())
                } else {
                    self.state
                        .document
                        .as_ref()
                        .ok_or_else(|| "No document to reload".to_string())
                        .and_then(|d| valid_url(&d.url))
                        .map(|url| (url, Method::Get, String::new()))
                }
            }
            Command::Submit { form, values } => self.submission(form, &values),
        };
        match next {
            Ok((url, method, body)) => {
                self.state.address = url.to_string();
                self.state.loading = true;
                self.shared
                    .slots
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .pending = Some(Request {
                    generation: self.state.generation,
                    url,
                    method,
                    body,
                });
                self.shared.wake.notify_one();
            }
            Err(error) => self.state.error = Some(error),
        }
        self.snapshot()
    }
    pub fn poll(&mut self) -> Option<BrowserState> {
        let completion = self
            .shared
            .slots
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .completed
            .take()?;
        if completion.generation != self.state.generation {
            return None;
        }
        self.state.loading = false;
        match completion.result {
            Ok((document, method)) => {
                self.current_method = Some(method);
                self.state.address = document.url.clone();
                self.state.document = Some(document.clone());
                if let Some(cursor) = self.cursor {
                    self.history.truncate(cursor + 1);
                }
                self.history.push(Entry { document, method });
                while self.history.len() > HISTORY_LIMIT
                    || self
                        .history
                        .iter()
                        .map(|e| model_bytes(&e.document))
                        .sum::<usize>()
                        > HISTORY_BYTES
                {
                    self.history.remove(0);
                }
                self.cursor = self.history.len().checked_sub(1);
            }
            Err(error) => self.state.error = Some(error),
        }
        Some(self.snapshot())
    }
    fn submission(
        &self,
        index: usize,
        overrides: &[(usize, String)],
    ) -> Result<(Url, Method, String), String> {
        let form = self
            .state
            .document
            .as_ref()
            .and_then(|d| d.forms.get(index))
            .ok_or("Form is no longer available")?;
        if let Some(reason) = &form.unsupported {
            return Err(reason.clone());
        }
        if overrides.len() > 32 {
            return Err("Too many field overrides".into());
        }
        let mut seen = [false; 32];
        for (index, value) in overrides {
            let field = form.fields.get(*index).ok_or("Invalid field index")?;
            if field.kind == FieldKind::Hidden || seen[*index] {
                return Err("Hidden or duplicate field override".into());
            }
            if value.len() > FIELD_LIMIT {
                return Err("Field value exceeds 4096 bytes".into());
            }
            seen[*index] = true;
        }
        let mut pairs = Vec::new();
        let mut size = 0;
        for (index, field) in form.fields.iter().enumerate() {
            let value = overrides
                .iter()
                .find(|(i, _)| *i == index)
                .map(|(_, v)| v.as_str())
                .unwrap_or(&field.value);
            size +=
                encoded_len(&field.name) + 1 + encoded_len(value) + usize::from(!pairs.is_empty());
            if size > SUBMISSION_LIMIT {
                return Err("Encoded submission exceeds 64 KiB".into());
            }
            pairs.push((field.name.as_str(), value));
        }
        let body = url::form_urlencoded::Serializer::new(String::with_capacity(size))
            .extend_pairs(pairs)
            .finish();
        let mut url = valid_url(&form.action)?;
        if form.method == Method::Get {
            url.set_query(Some(&body));
            let url = valid_url(url.as_str())?;
            Ok((url, Method::Get, String::new()))
        } else {
            Ok((url, Method::Post, body))
        }
    }
    fn invalidate(&mut self) {
        self.state.generation = self.state.generation.wrapping_add(1);
        self.shared
            .generation
            .store(self.state.generation, Ordering::Release);
        self.state.loading = false;
        self.state.error = None;
        let mut slots = self.shared.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.pending = None;
        slots.completed = None;
    }
    fn snapshot(&mut self) -> BrowserState {
        self.state.can_back = self.cursor.is_some_and(|i| i > 0);
        self.state.can_forward = self.cursor.is_some_and(|i| i + 1 < self.history.len());
        self.state.clone()
    }
}
impl Drop for Browser {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::Release);
        self.shared.generation.fetch_add(1, Ordering::AcqRel);
        let mut slots = self.shared.slots.lock().unwrap_or_else(|e| e.into_inner());
        slots.pending = None;
        slots.completed = None;
        self.shared.wake.notify_one();
    }
}
fn current(shared: &Shared, generation: u64) -> bool {
    !shared.closed.load(Ordering::Acquire)
        && shared.generation.load(Ordering::Acquire) == generation
}
fn worker(shared: Arc<Shared>, servers: Servers) {
    let agent = crate::http::agent(servers);
    loop {
        let job = {
            let mut slots = shared.slots.lock().unwrap_or_else(|e| e.into_inner());
            while slots.pending.is_none() && !shared.closed.load(Ordering::Acquire) {
                slots = shared.wake.wait(slots).unwrap_or_else(|e| e.into_inner());
            }
            if shared.closed.load(Ordering::Acquire) {
                return;
            }
            slots.pending.take().expect("pending request")
        };
        if !current(&shared, job.generation) {
            continue;
        }
        let result = fetch(&agent, &shared, &job);
        let mut slots = shared.slots.lock().unwrap_or_else(|e| e.into_inner());
        if current(&shared, job.generation) {
            slots.completed = Some(Completion {
                generation: job.generation,
                result,
            });
        }
    }
}
fn valid_url(value: &str) -> Result<Url, String> {
    if value.len() > URL_LIMIT {
        return Err("URL exceeds 4096 bytes".into());
    }
    let url = Url::parse(value).map_err(|_| "Enter an absolute http(s) URL".to_string())?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return Err("Only http(s) URLs without credentials are supported".into());
    }
    if url.as_str().len() > URL_LIMIT {
        return Err("URL exceeds 4096 bytes".into());
    }
    Ok(url)
}
fn resolve(base: &Url, value: &str) -> Result<Url, String> {
    if value.len() > URL_LIMIT {
        return Err("URL exceeds 4096 bytes".into());
    }
    let url = base
        .join(value)
        .map_err(|_| "Invalid relative URL".to_string())?;
    valid_url(url.as_str())
}
fn fetch(
    agent: &ureq::Agent,
    shared: &Shared,
    job: &Request,
) -> Result<(Document, Method), String> {
    let until = Instant::now() + REQUEST_BUDGET;
    let mut url = job.url.clone();
    let mut method = job.method;
    for hop in 0..=5 {
        if !current(shared, job.generation) {
            return Err("Stopped".into());
        }
        let remaining = until
            .checked_duration_since(Instant::now())
            .ok_or("Request time budget expired")?;
        let mut target = url.clone();
        target.set_fragment(None);
        let response = match method {
            Method::Get => agent
                .get(target.as_str())
                .header("Accept-Encoding", "identity")
                .config()
                .max_redirects(0)
                .max_redirects_will_error(false)
                .timeout_global(Some(remaining))
                .build()
                .call(),
            Method::Post => agent
                .post(target.as_str())
                .header("Accept-Encoding", "identity")
                .header("Content-Type", "application/x-www-form-urlencoded")
                .config()
                .max_redirects(0)
                .max_redirects_will_error(false)
                .timeout_global(Some(remaining))
                .build()
                .send(job.body.as_bytes()),
        };
        // Deliberately discard upstream error text (can contain URL/query/header values).
        let mut response = response.map_err(|_| {
            "Network/TLS request failed (check connection and certificate)".to_string()
        })?;
        if !current(shared, job.generation) {
            return Err("Stopped".into());
        }
        let status = response.status().as_u16();
        if matches!(status, 301 | 302 | 303 | 307 | 308) {
            if method == Method::Post && status != 303 {
                return Err("POST redirect requires resubmit form explicitly".into());
            }
            if hop == 5 {
                return Err("Redirect limit (5) reached".into());
            }
            let location = response
                .headers()
                .get("location")
                .and_then(|v| v.to_str().ok())
                .ok_or("Redirect has no valid Location")?;
            let next = resolve(&url, location)?;
            if url.scheme() == "https" && next.scheme() != "https" {
                return Err("HTTPS downgrade redirect blocked".into());
            }
            url = next;
            method = Method::Get;
            continue;
        }
        let content_type = response
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        let html = content_kind(content_type)?;
        if response
            .headers()
            .get("content-encoding")
            .and_then(|v| v.to_str().ok())
            .is_some_and(|v| !v.eq_ignore_ascii_case("identity"))
        {
            return Err("Unsupported response content encoding".into());
        }
        if response
            .headers()
            .get("content-length")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.parse::<u64>().ok())
            .is_some_and(|n| n > BODY_LIMIT as u64)
        {
            return Err("Response exceeds 512 KiB".into());
        }
        let mut bytes = Vec::with_capacity(8192);
        let mut reader = response.body_mut().as_reader();
        let mut chunk = [0u8; 8192];
        loop {
            if !current(shared, job.generation) {
                return Err("Stopped".into());
            }
            if Instant::now() >= until {
                return Err("Request time budget expired".into());
            }
            let wanted = chunk.len().min(BODY_LIMIT + 1 - bytes.len());
            let n = reader
                .read(&mut chunk[..wanted])
                .map_err(|_| "Response read failed".to_string())?;
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&chunk[..n]);
            if bytes.len() > BODY_LIMIT {
                return Err("Response exceeds 512 KiB".into());
            }
        }
        let text = std::str::from_utf8(&bytes)
            .map_err(|_| "Unsupported text encoding (UTF-8 required)".to_string())?;
        if text.contains('\0') {
            return Err("Binary response is not supported".into());
        }
        let document = document::parse(&url, text, status, html)?;
        return Ok((document, job.method));
    }
    Err("Redirect limit reached".into())
}
fn content_kind(value: &str) -> Result<bool, String> {
    let mut parts = value.split(';');
    let kind = parts.next().unwrap_or("").trim().to_ascii_lowercase();
    for parameter in parts {
        if let Some((key, value)) = parameter.trim().split_once('=') {
            if key.trim().eq_ignore_ascii_case("charset")
                && !matches!(
                    value
                        .trim()
                        .trim_matches(['\'', '"'])
                        .to_ascii_lowercase()
                        .as_str(),
                    "utf-8" | "utf8" | "us-ascii" | "ascii"
                )
            {
                return Err("Unsupported text encoding (UTF-8 required)".into());
            }
        }
    }
    match kind.as_str() {
        "text/html" | "application/xhtml+xml" => Ok(true),
        "text/plain" => Ok(false),
        _ => Err("Unsupported content type (text/html or text/plain required)".into()),
    }
}
fn encoded_len(value: &str) -> usize {
    value
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || matches!(b, b'*' | b'-' | b'.' | b'_' | b' ') {
                1
            } else {
                3
            }
        })
        .sum()
}
fn model_bytes(d: &Document) -> usize {
    d.url.len()
        + d.title.len()
        + d.text.len()
        + d.links
            .iter()
            .map(|l| l.label.len() + l.url.len())
            .sum::<usize>()
        + d.forms
            .iter()
            .map(|f| {
                f.action.len()
                    + f.submit_label.len()
                    + f.unsupported.as_ref().map_or(0, String::len)
                    + f.fields
                        .iter()
                        .map(|v| v.name.len() + v.label.len() + v.value.len())
                        .sum::<usize>()
            })
            .sum::<usize>()
}

#[cfg(test)]
mod tests;
