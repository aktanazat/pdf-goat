//! The MCP surface: the `capabilities`, `inspect`, `run`, and `render` tools and
//! capabilities resources. Fast and read-only verbs execute in-process on `spawn_blocking`
//! backed by an LRU `Document` cache validated via `(dev, ino, size, mtime_ns)`, while
//! Vision OCR, network HTML rendering, setup downloads, and unknown/stand-in commands keep
//! child process isolation.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::os::unix::process::ExitStatusExt;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use goat_common::ledger::{Job, ledger_detail, record_job};
use goat_common::output::QUOTED_CHARS;
use goat_common::paths;
use goat_common::{Ctx, ParseFailure};
use pdf_core::Document;
use pdf_goat::registry;
use rmcp::model::{
    CallToolRequestParams, CallToolResponse, CallToolResult, ContentBlock, Implementation,
    InitializeResult, JsonObject, ListResourceTemplatesResult, ListResourcesResult,
    ListToolsResult, PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse,
    ReadResourceResult, Resource, ResourceContents, ResourceTemplate, ServerCapabilities, Tool,
    ToolAnnotations, object,
};
use rmcp::service::RequestContext;
use rmcp::{ErrorData, RoleServer, ServerHandler};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use tokio_util::task::TaskTracker;

use crate::child::{self, Failure, Finished};
use crate::reply;

const INSTRUCTIONS: &str = "\
pdf-goat reads, searches, renders, edits, fills, signs, redacts, OCRs, converts, compares \
and optimizes PDFs. Use `capabilities` to find a command and its arguments, `inspect` for \
read-only inspection/search/text/verify commands, `run` for write/edit/export commands, and \
`render` to look at a page.

Paths are absolute. A change never touches its input; it writes the file named by `-o`. \
Before reporting a change, read the output back through `inspect` (text, search, \
form list, security verify, compare-text) and look at the changed region with render.

Coordinates are PDF points from the top-left, y down. Search rects, the --at and --rect \
of edit add-text, the --rect of edit add-image, annotate, form create, links add and \
security sign, and render's marks are measured on the unrotated crop box, /Rotate \
ignored; add-text and add-image return the bbox they used in that frame. Render's clip is \
measured on the page as displayed, rotation applied. The two frames agree only on a page \
without /Rotate (inspect reports rotation).";

const INSPECT: &str = "\
Run a read-only pdf-goat inspection command without modifying files. Allowed commands: \
`info`, `inspect`, `count`, `text`, `search`, `preflight`, `form list`, `bookmarks list`, \
`links list`, `attachments list`, `security verify`, `compare-text`, `metadata`, \
`accessibility check`, `jobs`. Refuses `-o` / `--output` flags.";

const READ_ONLY_COMMANDS: &[&str] = &[
    "info",
    "inspect",
    "count",
    "text",
    "search",
    "preflight",
    "form list",
    "bookmarks list",
    "links list",
    "attachments list",
    "security verify",
    "compare-text",
    "metadata",
    "accessibility check",
    "jobs",
];

const CAPABILITIES: &str = "\
Describe pdf-goat's commands as JSON. Without `selector`: every command family and \
top-level command. With `selector`, one family (edit, form, security, ...) or one \
top-level command (info, search, render, ...): the exact arguments of each command in it. \
Look a command up here before calling `run` with it.";

/// The `run` tool's description; stderr is quoted up to [`QUOTED_CHARS`], as in the reply.
fn run_description() -> String {
    format!(
        "\
Run one pdf-goat command and return its JSON result. `command` is the command path: \
`info`, `text`, `search`, `edit add-text`, `form fill`, `security sign`. `args` is the \
rest of the command line, one token per item, exactly as the CLI takes it, for example \
[\"/abs/in.pdf\", \"--text\", \"Approved\", \"--page\", \"1\", \"--at\", \"72,72\", \
\"-o\", \"/abs/out.pdf\"]. A failed command (nonzero exit or \"ok\": false) comes back \
as an error carrying pdf-goat's message. PNG and JPEG files in the result's outputs come \
back as images: the first 4, each at most 5 MiB. A result over 24,000 bytes comes back \
shortened, with the path of a file that holds all of it; so does stderr over \
{QUOTED_CHARS} characters. A command that writes replaces \
an existing -o file, except redact, annotate --quad and security encrypt, decrypt and \
permissions, which refuse one. Those three security commands read passwords from a private \
pipe that MCP cannot pass, so they fail here. `setup` downloads models."
    )
}

const RENDER: &str = "\
Render one or more pages (or a contact sheet) to PNG/JPEG directly from memory. \
`page` counts from 1 (default 1); `pages` accepts ranges like \"1-4\" or \"1,3,5\"; \
`sheet` lays pages out N columns across in one contact sheet image; `format` is \"png\" \
(default) or \"jpg\" (faster/smaller). `dpi` defaults to 96 (50 for sheets). A rectangle \
is \"x0,y0,x1,y1\" or [x0, y0, x1, y1] in points, from the top-left, y down. `clip` \
renders only that rectangle of the page as displayed (rotation applied). `marks` outlines \
rectangles in search's unrotated crop-box frame.";

const CAPABILITIES_URI: &str = "pdf-goat://capabilities";
const CAPABILITIES_TEMPLATE: &str = "pdf-goat://capabilities/{selector}";
/// Maximum open PDF documents cached in memory by `(dev, ino, size, mtime_ns)`.
const DOC_CACHE_CAP: usize = 16;
/// Commands that stay in isolated child processes (Vision OCR, network HTML fetch, downloads, office).
const CHILD_ISOLATED_COMMANDS: &[&str] = &["convert ocr", "from-html", "setup", "office"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DocCacheKey {
    dev: u64,
    ino: u64,
    size: u64,
    mtime_ns: i64,
}

impl DocCacheKey {
    fn of(path: &Path) -> Result<Self, String> {
        let meta = std::fs::metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
        let mtime_ns = meta
            .mtime()
            .saturating_mul(1_000_000_000)
            .saturating_add(meta.mtime_nsec());
        Ok(Self {
            dev: meta.dev(),
            ino: meta.ino(),
            size: meta.len(),
            mtime_ns,
        })
    }
}

struct DocCache {
    entries: VecDeque<(DocCacheKey, Arc<Document>)>,
}

impl DocCache {
    fn new() -> Self {
        Self {
            entries: VecDeque::with_capacity(DOC_CACHE_CAP),
        }
    }

    fn open_or_get(&mut self, path: &Path) -> Result<Arc<Document>, String> {
        let key = DocCacheKey::of(path)?;
        if let Some(pos) = self.entries.iter().position(|(k, _)| *k == key) {
            let entry = self.entries.remove(pos).expect("index valid");
            let doc = Arc::clone(&entry.1);
            self.entries.push_back(entry);
            return Ok(doc);
        }
        let doc = Document::open(path).map_err(|e| e.to_string())?;
        if doc.needs_password() {
            return Err("document closed or encrypted".to_owned());
        }
        let doc = Arc::new(doc);
        if self.entries.len() >= DOC_CACHE_CAP {
            self.entries.pop_front();
        }
        self.entries.push_back((key, Arc::clone(&doc)));
        Ok(doc)
    }
}

pub struct Server {
    pdf_goat: PathBuf,
    session: Session,
    children: TaskTracker,
    doc_cache: Arc<Mutex<DocCache>>,
}

/// The server's scratch directory: render outputs and full copies of large results.
pub struct Session {
    dir: PathBuf,
    sequence: AtomicU64,
}

impl Session {
    /// A path in the session directory no earlier call used: `<dir>/<kind>-<n><suffix>`.
    pub fn fresh(&self, kind: &str, suffix: &str) -> PathBuf {
        let n = self.sequence.fetch_add(1, Ordering::Relaxed) + 1;
        self.dir.join(format!("{kind}-{n}{suffix}"))
    }
}

impl Server {
    pub fn new(pdf_goat: PathBuf, session: PathBuf) -> Self {
        Self {
            pdf_goat,
            session: Session {
                dir: session,
                sequence: AtomicU64::new(0),
            },
            children: TaskTracker::new(),
            doc_cache: Arc::new(Mutex::new(DocCache::new())),
        }
    }

    /// Tracks every running pdf-goat child, so shutdown can wait for all of them.
    pub fn children(&self) -> TaskTracker {
        self.children.clone()
    }

    async fn pdf_goat(
        &self,
        args: &[OsString],
        context: &RequestContext<RoleServer>,
    ) -> Result<Finished, Failure> {
        child::run(&self.pdf_goat, args, &self.children, context.ct.cancelled()).await
    }

    /// Runs `capabilities` directly in-process (<0.2 ms, zero subprocess spawn).
    fn run_capabilities_in_process(selector: Option<&str>) -> Result<Value, String> {
        let words: Vec<&str> = selector
            .into_iter()
            .flat_map(|s| s.split_whitespace())
            .collect();
        let mut map = registry::cli()
            .capabilities(&words)
            .map_err(|e| e.envelope_text())?;
        map.insert("ok".into(), Value::Bool(true));
        Ok(Value::Object(map))
    }

    /// Returns whether `args` should run in-process rather than spawning a child binary.
    fn should_run_in_process(args: &[OsString]) -> bool {
        let tokens: Vec<String> = args
            .iter()
            .take(2)
            .map(|a| a.to_string_lossy().into_owned())
            .collect();
        let first = tokens.first().map(String::as_str).unwrap_or("");
        let first_two = if tokens.len() >= 2 {
            format!("{} {}", tokens[0], tokens[1])
        } else {
            first.to_owned()
        };
        if CHILD_ISOLATED_COMMANDS
            .iter()
            .any(|&cmd| cmd == first || cmd == first_two)
        {
            return false;
        }
        // Only run commands recognized by our compiled registry in-process; unknown commands
        // (including test stand-ins like `chatty`/`ignore-term`/`finish-on-term`) stay child-run.
        registry::cli().parse(args).is_ok()
    }

    /// Executes a compiled CLI invocation in-process on a blocking worker thread, producing
    /// the exact same JSON envelope and ledger behavior as `pdf-goat --agent`.
    async fn run_in_process(&self, args: Vec<OsString>) -> Finished {
        let finished = tokio::task::spawn_blocking(move || {
            let start = Instant::now();
            let (mut result, status, message, ledger) = match registry::cli().parse(&args) {
                Err(ParseFailure::Help(text)) => {
                    return Finished {
                        status: ExitStatus::from_raw(0),
                        stdout: text.into_bytes(),
                        stderr: Vec::new(),
                    };
                }
                Err(ParseFailure::Usage(message)) => {
                    let mut env = Map::new();
                    env.insert("verb".into(), "pdf-goat".into());
                    env.insert("inputs".into(), Value::Array(Vec::new()));
                    env.insert("outputs".into(), Value::Array(Vec::new()));
                    env.insert("error".into(), message.clone().into());
                    (env, false, Some(message), None)
                }
                Ok(invocation) => {
                    let ctx = Ctx::from_env();
                    let ledger = invocation
                        .ledgered()
                        .then(|| (ctx.home().to_path_buf(), invocation.name.clone()));
                    match invocation.run(&ctx) {
                        Ok(result) => (result, true, None, ledger),
                        Err(error) => {
                            let mut env = Map::new();
                            env.insert("verb".into(), invocation.name.clone().into());
                            env.insert("inputs".into(), Value::Array(Vec::new()));
                            env.insert("outputs".into(), Value::Array(Vec::new()));
                            env.insert("error".into(), error.envelope_text().into());
                            (env, false, Some(error.ledger_text().to_owned()), ledger)
                        }
                    }
                }
            };
            let duration_ms = i64::try_from(start.elapsed().as_millis()).unwrap_or(i64::MAX);
            if let Some((home, name)) = ledger {
                let verb = match result.get("verb") {
                    Some(Value::String(verb)) => verb.clone(),
                    _ => name,
                };
                let empty = Value::Array(Vec::new());
                let detail = Value::Object(ledger_detail(&result));
                let job = Job {
                    verb: &verb,
                    status: if status { "success" } else { "error" },
                    inputs: result.get("inputs").unwrap_or(&empty),
                    outputs: result.get("outputs").unwrap_or(&empty),
                    detail: &detail,
                    message: message.as_deref(),
                    duration_ms,
                };
                if let Err(error) = record_job(&home, &job) {
                    return Finished {
                        status: ExitStatus::from_raw(1 << 8),
                        stdout: Vec::new(),
                        stderr: format!("pdf-goat: {}\n", error.envelope_text()).into_bytes(),
                    };
                }
            }
            result.insert("ok".into(), status.into());
            let stdout = format!("{}\n", goat_common::py::json_pretty(&Value::Object(result)))
                .into_bytes();
            Finished {
                status: ExitStatus::from_raw(if status { 0 } else { 1 << 8 }),
                stdout,
                stderr: Vec::new(),
            }
        })
        .await;
        match finished {
            Ok(done) => done,
            Err(err) => Finished {
                status: ExitStatus::from_raw(1 << 8),
                stdout: Vec::new(),
                stderr: format!("pdf-goat-mcp worker failed: {err}\n").into_bytes(),
            },
        }
    }

    /// Renders page(s) or a contact sheet in-process using the LRU `Document` cache, returning
    /// encoded image bytes directly from memory without writing to disk.
    async fn render_in_process(&self, args: RenderArgs) -> CallToolResult {
        type RenderOutput = (Value, Vec<(Vec<u8>, &'static str)>);
        let doc_cache = Arc::clone(&self.doc_cache);
        let outcome = tokio::task::spawn_blocking(move || -> Result<RenderOutput, String> {
            let source = paths::resolve(&args.file).map_err(|e| e.envelope_text())?;
            let doc = {
                let mut cache = doc_cache.lock().unwrap_or_else(PoisonError::into_inner);
                cache.open_or_get(&source)?
            };
            let pages_spec: Option<String> = match (args.pages, args.page) {
                (Some(p), _) => Some(p),
                (None, Some(n)) => Some(n.to_string()),
                (None, None) if args.sheet.is_some() => None,
                (None, None) => Some("1".to_owned()),
            };
            let format = args.format.as_deref().unwrap_or("png");
            let clip_arg = args.clip.map(Rect::arg);
            let mark_args: Vec<String> = args
                .marks
                .unwrap_or_default()
                .into_iter()
                .map(Rect::arg)
                .collect();
            let ctx = Ctx::from_env();
            let tuning = ctx.pool().map_err(|e| e.envelope_text())?;
            let rendered = pdf_render::render_in_memory(
                doc,
                &source,
                pages_spec.as_deref(),
                args.dpi.map(i64::from),
                format,
                clip_arg.as_deref(),
                &mark_args,
                args.sheet.map(i64::from),
                &tuning,
            )
            .map_err(|e| e.envelope_text())?;
            let imgs = rendered
                .images
                .into_iter()
                .map(|img| (img.bytes, img.mime))
                .collect();
            Ok((Value::Object(rendered.metadata), imgs))
        })
        .await;

        match outcome {
            Ok(Ok((meta, imgs))) => {
                let mut content = Vec::with_capacity(1 + imgs.len());
                content.push(ContentBlock::text(
                    serde_json::to_string(&meta).unwrap_or_else(|_| meta.to_string()),
                ));
                let shown = imgs.len().min(4);
                for (bytes, mime) in imgs.into_iter().take(4) {
                    if bytes.len() <= 5 * 1024 * 1024 {
                        content.push(ContentBlock::image(STANDARD.encode(bytes), mime));
                    }
                }
                if shown == 0 {
                    content.push(ContentBlock::text("no pages rendered"));
                }
                CallToolResult::success(content)
            }
            Ok(Err(message)) => CallToolResult::error(vec![ContentBlock::text(message)]),
            Err(err) => CallToolResult::error(vec![ContentBlock::text(format!(
                "render worker failed: {err}"
            ))]),
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CapabilitiesArgs {
    selector: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RunArgs {
    command: String,
    args: Option<Vec<String>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RenderArgs {
    file: String,
    page: Option<u32>,
    pages: Option<String>,
    sheet: Option<u32>,
    format: Option<String>,
    dpi: Option<u32>,
    clip: Option<Rect>,
    marks: Option<Vec<Rect>>,
}

/// A rectangle as the CLI's `"x0,y0,x1,y1"` text or as the `[x0, y0, x1, y1]` array a
/// `search` hit's `rect` and an edit's `bbox` carry.
#[derive(Deserialize)]
#[serde(
    untagged,
    expecting = "a rectangle, \"x0,y0,x1,y1\" or [x0, y0, x1, y1]"
)]
enum Rect {
    Text(String),
    Points([f64; 4]),
}

impl Rect {
    /// The rectangle as the CLI's `x0,y0,x1,y1` argument.
    fn arg(self) -> String {
        match self {
            Rect::Text(text) => text,
            Rect::Points([x0, y0, x1, y1]) => format!("{x0},{y0},{x1},{y1}"),
        }
    }
}

fn run_args(RunArgs { command, args }: RunArgs) -> Vec<OsString> {
    let command = command.split_whitespace().map(OsString::from);
    command
        .chain(args.unwrap_or_default().into_iter().map(OsString::from))
        .collect()
}

fn inspect_args(RunArgs { command, args }: RunArgs) -> Result<Vec<OsString>, String> {
    let normalized = command.split_whitespace().collect::<Vec<_>>().join(" ");
    if !READ_ONLY_COMMANDS.contains(&normalized.as_str()) {
        return Err(format!(
            "inspect only allows read-only commands ({}); use `run` for `{normalized}`",
            READ_ONLY_COMMANDS.join(", ")
        ));
    }
    let extra = args.unwrap_or_default();
    let end = extra.iter().position(|a| a == "--").unwrap_or(extra.len());
    for token in &extra[..end] {
        if token == "-o"
            || token == "--output"
            || token.starts_with("-o=")
            || token.starts_with("--output=")
        {
            return Err(format!(
                "inspect refuses output flag `{token}`; use `run` to write files"
            ));
        }
    }
    Ok(run_args(RunArgs {
        command: normalized,
        args: Some(extra),
    }))
}

fn parse<T: DeserializeOwned>(arguments: JsonObject) -> Result<T, String> {
    serde_json::from_value(Value::Object(arguments))
        .map_err(|error| format!("invalid arguments: {error}"))
}

fn tools() -> Vec<Tool> {
    let rect = |description: &str| {
        json!({
            "anyOf": [
                { "type": "string" },
                { "type": "array", "items": { "type": "number" }, "minItems": 4, "maxItems": 4 },
            ],
            "description": format!("\"x0,y0,x1,y1\" or [x0, y0, x1, y1] in PDF points, {description}"),
        })
    };
    vec![
        Tool::new(
            "capabilities",
            CAPABILITIES,
            object(json!({
                "type": "object",
                "properties": {
                    "selector": {
                        "type": "string",
                        "description": "one command family (edit, form, ...) or top-level command (info, render, ...)",
                    },
                },
                "additionalProperties": false,
            })),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(true)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
        ),
        Tool::new(
            "inspect",
            INSPECT,
            object(json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "a read-only command path, for example `info`, `search`, `text`, or `form list`",
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "the rest of the command line, one token per item (no -o/--output)",
                    },
                },
                "required": ["command"],
                "additionalProperties": false,
            })),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(true)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
        ),
        Tool::new(
            "run",
            run_description(),
            object(json!({
                "type": "object",
                "properties": {
                    "command": {
                        "type": "string",
                        "description": "the command path, for example `info` or `edit add-text`",
                    },
                    "args": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "the rest of the command line, one token per item",
                    },
                },
                "required": ["command"],
                "additionalProperties": false,
            })),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(false)
                .destructive(true)
                .idempotent(false)
                .open_world(true),
        ),
        Tool::new(
            "render",
            RENDER,
            object(json!({
                "type": "object",
                "properties": {
                    "file": { "type": "string", "description": "absolute path of the PDF" },
                    "page": { "type": "integer", "minimum": 1, "default": 1 },
                    "pages": { "type": "string", "description": "page range or list, e.g. \"1-4\" or \"1,3,5\"" },
                    "sheet": { "type": "integer", "minimum": 1, "description": "contact sheet columns (combines pages into one image)" },
                    "format": { "type": "string", "enum": ["png", "jpg"], "default": "png" },
                    "dpi": { "type": "integer", "minimum": 1, "default": 96 },
                    "clip": rect("on the page as displayed"),
                    "marks": {
                        "type": "array",
                        "items": rect("in search's frame"),
                        "description": "rectangles to outline",
                    },
                },
                "required": ["file"],
                "additionalProperties": false,
            })),
        )
        .with_annotations(
            ToolAnnotations::new()
                .read_only(true)
                .destructive(false)
                .idempotent(true)
                .open_world(false),
        ),
    ]
}

impl ServerHandler for Server {
    fn get_info(&self) -> InitializeResult {
        InitializeResult::new(
            ServerCapabilities::builder()
                .enable_tools()
                .enable_resources()
                .build(),
        )
        .with_server_info(Implementation::new("pdf-goat", env!("CARGO_PKG_VERSION")))
        .with_instructions(INSTRUCTIONS)
    }

    async fn list_tools(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, ErrorData> {
        Ok(ListToolsResult::with_all_items(tools()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, ErrorData> {
        let arguments = request.arguments.unwrap_or_default();
        let result = match request.name.as_ref() {
            "capabilities" => match parse::<CapabilitiesArgs>(arguments) {
                Err(message) => CallToolResult::error(vec![ContentBlock::text(message)]),
                Ok(args) => match Self::run_capabilities_in_process(args.selector.as_deref()) {
                    Ok(value) => CallToolResult::success(vec![ContentBlock::text(
                        serde_json::to_string(&value).unwrap_or_else(|_| value.to_string()),
                    )]),
                    Err(message) => CallToolResult::error(vec![ContentBlock::text(message)]),
                },
            },
            "render" => match parse::<RenderArgs>(arguments) {
                Err(message) => CallToolResult::error(vec![ContentBlock::text(message)]),
                Ok(args) => self.render_in_process(args).await,
            },
            "inspect" => match parse::<RunArgs>(arguments).and_then(inspect_args) {
                Err(message) => CallToolResult::error(vec![ContentBlock::text(message)]),
                Ok(args) => {
                    let finished = if Self::should_run_in_process(&args) {
                        self.run_in_process(args).await
                    } else {
                        match self.pdf_goat(&args, &context).await {
                            Ok(done) => done,
                            Err(failure) => {
                                return Ok(CallToolResult::error(vec![ContentBlock::text(
                                    failure.to_string(),
                                )])
                                .into());
                            }
                        }
                    };
                    reply::tool_result(&finished, &self.session).await
                }
            },
            "run" => match parse::<RunArgs>(arguments).map(run_args) {
                Err(message) => CallToolResult::error(vec![ContentBlock::text(message)]),
                Ok(args) => {
                    let finished = if Self::should_run_in_process(&args) {
                        self.run_in_process(args).await
                    } else {
                        match self.pdf_goat(&args, &context).await {
                            Ok(done) => done,
                            Err(failure) => {
                                return Ok(CallToolResult::error(vec![ContentBlock::text(
                                    failure.to_string(),
                                )])
                                .into());
                            }
                        }
                    };
                    reply::tool_result(&finished, &self.session).await
                }
            },
            unknown => {
                return Err(ErrorData::invalid_params(
                    format!("no tool named {unknown}"),
                    None,
                ));
            }
        };
        Ok(result.into())
    }

    async fn list_resources(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourcesResult, ErrorData> {
        Ok(ListResourcesResult::with_all_items(vec![
            Resource::new(CAPABILITIES_URI, "capabilities")
                .with_description("Every pdf-goat command family and top-level command.")
                .with_mime_type("application/json"),
        ]))
    }

    async fn list_resource_templates(
        &self,
        _request: Option<PaginatedRequestParams>,
        _context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, ErrorData> {
        Ok(ListResourceTemplatesResult::with_all_items(vec![
            ResourceTemplate::new(CAPABILITIES_TEMPLATE, "capabilities-selector")
                .with_description(
                    "The arguments of one command family (edit, form, ...) or top-level \
                     command (info, render, ...).",
                )
                .with_mime_type("application/json"),
        ]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, ErrorData> {
        let uri = request.uri;
        let selector = if uri == CAPABILITIES_URI {
            None
        } else {
            let selector = uri
                .strip_prefix(CAPABILITIES_URI)
                .and_then(|rest| rest.strip_prefix('/'))
                .filter(|selector| !selector.is_empty() && !selector.contains('/'))
                .ok_or_else(|| {
                    ErrorData::resource_not_found(format!("no resource at {uri}"), None)
                })?;
            Some(selector.to_owned())
        };
        let text = match Self::run_capabilities_in_process(selector.as_deref()) {
            Ok(value) => serde_json::to_string(&value).unwrap_or_else(|_| value.to_string()),
            Err(message) => return Err(ErrorData::resource_not_found(message, None)),
        };
        let _ = context;
        Ok(ReadResourceResult::new(vec![
            ResourceContents::text(text, uri).with_mime_type("application/json"),
        ])
        .into())
    }
}
