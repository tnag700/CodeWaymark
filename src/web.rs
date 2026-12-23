use super::*;
use axum::{
    Extension, Json, Router,
    extract::{DefaultBodyLimit, Request, State},
    http::{StatusCode, header},
    middleware::{self, Next},
    response::{Html, IntoResponse, Response},
    routing::{get, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::fs;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    max_hops: u8,
    depth: u8,
    budget_tokens: u32,
    include_inferred: bool,
    include_tests: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            max_hops: 3,
            depth: 2,
            budget_tokens: 4000,
            include_inferred: false,
            include_tests: false,
        }
    }
}

impl Settings {
    fn valid(&self) -> bool {
        (1..=6).contains(&self.max_hops)
            && (1..=3).contains(&self.depth)
            && (512..=50000).contains(&self.budget_tokens)
    }
    fn path(root: &Path) -> PathBuf {
        root.join(".codewaymark/settings.json")
    }
    fn read(root: &Path) -> Option<Self> {
        let path = Self::path(root);
        if !path.is_file() || !flows::plain(root, &path) {
            return None;
        }
        serde_json::from_slice::<Self>(&fs::read(path).ok()?)
            .ok()
            .filter(Self::valid)
    }
}

// Apply saved defaults to both transports. Absent settings preserve the stdio contract.
pub(super) fn defaults(name: &str, args: &mut Map<String, Value>) {
    let Some(root) = args
        .get("project_path")
        .and_then(Value::as_str)
        .map(Path::new)
    else {
        return;
    };
    if !root.is_absolute() {
        return;
    }
    let Some(s) = Settings::read(root) else {
        return;
    };
    args.entry("budget_tokens")
        .or_insert(json!(s.budget_tokens));
    if matches!(
        name,
        "get_architecture"
            | "trace_flow"
            | "build_flow"
            | "get_feature"
            | "get_context"
            | "discover_flows"
            | "analyze_async"
    ) {
        args.entry("include_tests")
            .or_insert(json!(s.include_tests));
        if name != "analyze_async" {
            args.entry("include_inferred")
                .or_insert(json!(s.include_inferred));
        }
    }
    if matches!(
        name,
        "trace_flow" | "build_flow" | "get_feature" | "discover_flows"
    ) {
        args.entry("max_hops").or_insert(json!(s.max_hops));
    }
    if name == "get_architecture" {
        args.entry("depth").or_insert(json!(s.depth));
    }
}

struct Location {
    root: PathBuf,
    manifest: Option<PathBuf>,
    revision: Option<String>,
    source: Option<String>,
    path_prefix: Option<String>,
}

struct App {
    local: Arc<Location>,
    snapshots: Mutex<std::collections::HashMap<String, Arc<Location>>>,
    host: String,
    server: CodeWaymark,
}
type Web = State<Arc<App>>;

async fn guard(State(app): Web, mut request: Request, next: Next) -> Response {
    let headers = request.headers();
    if headers
        .get(header::HOST)
        .is_none_or(|v| v != app.host.as_str())
        || headers
            .get(header::ORIGIN)
            .is_some_and(|v| v != format!("http://{}", app.host).as_str())
    {
        return StatusCode::FORBIDDEN.into_response();
    }
    let location = if let Some(key) = headers.get("x-codewaymark-snapshot") {
        let Some(location) = app
            .snapshots
            .lock()
            .await
            .get(key.to_str().unwrap_or_default())
            .cloned()
        else {
            return invalid("Снимок недоступен. Повторите импорт.").into_response();
        };
        location
    } else {
        app.local.clone()
    };
    request.extensions_mut().insert(location);
    let mut res = next.run(request).await;
    let h = res.headers_mut();
    h.insert(header::CACHE_CONTROL, "no-store".parse().unwrap());
    h.insert(header::REFERRER_POLICY, "no-referrer".parse().unwrap());
    h.insert(header::X_CONTENT_TYPE_OPTIONS, "nosniff".parse().unwrap());
    h.insert(header::CONTENT_SECURITY_POLICY,"default-src 'self'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; form-action 'self'; object-src 'none'; base-uri 'none'".parse().unwrap());
    res
}

fn generation(root: &Path) -> Option<String> {
    let path = root.join(DB);
    if !flows::plain(root, &path) {
        return None;
    }
    rusqlite::Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .ok()?
        .query_row(
            "SELECT generation FROM architecture_state WHERE id=1",
            [],
            |row| row.get(0),
        )
        .ok()
}

async fn info(Extension(app): Extension<Arc<Location>>) -> Json<Value> {
    Json(
        json!({"project":app.root.file_name().unwrap().to_string_lossy(),"root":app.root,
        "version":env!("CARGO_PKG_VERSION"),"tools":CodeWaymark::tool_router().list_all(),
        "settings":Settings::read(&app.root).unwrap_or_default(),"generation":generation(&app.root),
        "manifest":app.manifest,"revision":app.revision,"source":app.source,"path_prefix":app.path_prefix}),
    )
}

type Reply = Result<Json<Value>, (StatusCode, Json<Value>)>;
fn invalid(message: impl ToString) -> (StatusCode, Json<Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({"error":message.to_string()})),
    )
}
async fn settings(Extension(app): Extension<Arc<Location>>, Json(data): Json<Value>) -> Reply {
    let s: Settings = serde_json::from_value(data.clone()).map_err(invalid)?;
    if !s.valid() {
        return Err(invalid("Глубина 1–3, переходы 1–6, бюджет 512–50000."));
    }
    let path = Settings::path(&app.root);
    if !flows::plain(&app.root, &path) || (path.exists() && Settings::read(&app.root).is_none()) {
        return Err(invalid(
            "Проверьте .codewaymark/settings.json перед сохранением.",
        ));
    }
    flows::publish(&path, &serde_json::to_vec_pretty(&s).unwrap()).map_err(invalid)?;
    Ok(Json(data))
}

#[derive(Deserialize)]
struct Call {
    name: String,
    arguments: Map<String, Value>,
}

async fn call(
    State(state): Web,
    Extension(app): Extension<Arc<Location>>,
    Json(input): Json<Call>,
) -> Reply {
    let name = input.name.as_str();
    let mut args = input.arguments;
    if name == "import_repository" {
        let request = serde_json::from_value(Value::Object(args)).map_err(invalid)?;
        let report = import::run(request).await.map_err(invalid)?;
        let location = Location {
            root: report.project_path.clone(),
            revision: Some(report.revision.clone()),
            manifest: None,
            source: None,
            path_prefix: None,
        };
        state
            .snapshots
            .lock()
            .await
            .insert(report.snapshot_id.clone(), Arc::new(location));
        return Ok(Json(json!(report)));
    }
    args.insert("project_path".into(), json!(app.root));
    if name == "audit_flows" {
        if args.contains_key("manifest") || args.contains_key("path_prefix") {
            return Err(invalid("Путь к карте задаётся при запуске сервера."));
        }
        if let Some(path) = &app.manifest {
            args.insert("manifest".into(), json!(path));
        }
        if let Some(source) = &app.source {
            args.insert("source".into(), json!(source));
        }
        if let Some(prefix) = &app.path_prefix {
            args.insert("path_prefix".into(), json!(prefix));
        }
    }
    if matches!(name, "audit_flows" | "inspect_trace" | "inspect_sarif")
        && let Some(rev) = &app.revision
    {
        args.insert("revision".into(), json!(rev));
    }
    defaults(name, &mut args);
    macro_rules! invoke {
        ($($method:ident),+) => {
            match name {
                $(stringify!($method) => state.server.$method(Parameters(
                    serde_json::from_value(Value::Object(args)).map_err(invalid)?
                )).await.map_err(invalid)?,)+
                _=>return Err(invalid("Неизвестный инструмент")),
            }
        };
    }
    let result = invoke!(
        get_architecture,
        discover_flows,
        analyze_async,
        get_context,
        build_flow,
        get_feature,
        trace_flow,
        analyze_changes,
        audit_flows,
        inspect_trace,
        inspect_sarif
    );
    Ok(Json(result.structured_content.unwrap_or_else(|| {
        json!({"text": result.content.iter().filter_map(|c|c.as_text().map(|t|t.text.as_str())).collect::<Vec<_>>().join("\n")})
    })))
}

pub(super) async fn serve(
    server: CodeWaymark,
    mut args: impl Iterator<Item = String>,
) -> Result<(), Failure> {
    let root=PathBuf::from(args.next().ok_or("--web <absolute project path> [--port N] [--manifest PATH] [--source NAME] [--path-prefix MARKER] [--revision SHA]")?);
    validate_root(&root)?;
    let mut port = 0u16;
    let mut manifest = Some(root.join("docs/flows/graph.json")).filter(|p| p.is_file());
    let mut source = None;
    let mut path_prefix = None;
    let mut revision = None;
    while let Some(flag) = args.next() {
        let value = args.next().ok_or("Missing flag value")?;
        match flag.as_str() {
            "--port" => port = value.parse()?,
            "--manifest" => {
                let path = PathBuf::from(value);
                if !path.is_absolute() || !path.is_file() {
                    return Err("Expected absolute path to flow manifest".into());
                }
                manifest = Some(path);
            }
            "--source" => source = Some(value),
            "--path-prefix" => path_prefix = Some(value),
            "--revision" => revision = Some(value),
            _ => return Err(format!("Unknown option: {flag}").into()),
        }
    }
    let listener = tokio::net::TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, port)).await?;
    let host = listener.local_addr()?.to_string();
    let mut secret = [0; 32];
    getrandom::fill(&mut secret).map_err(|e| e.to_string())?;
    let base = format!("/{}", flows::digest(&secret));
    let url = format!("http://{host}{base}/");
    let app = Arc::new(App {
        local: Arc::new(Location {
            root,
            manifest,
            source,
            path_prefix,
            revision,
        }),
        snapshots: Mutex::default(),
        host,
        server,
    });
    let router = Router::new()
        .route(
            &format!("{base}/"),
            get(|| async { Html(include_str!("../web/index.html")) }),
        )
        .route(
            &format!("{base}/context.js"),
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/context.js"),
                )
            }),
        )
        .route(
            &format!("{base}/app.js"),
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
                    include_str!("../web/app.js"),
                )
            }),
        )
        .route(
            &format!("{base}/style.css"),
            get(|| async {
                (
                    [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
                    include_str!("../web/style.css"),
                )
            }),
        )
        .route(&format!("{base}/api/info"), get(info))
        .route(&format!("{base}/api/settings"), post(settings))
        .route(&format!("{base}/api/call"), post(call))
        .layer(DefaultBodyLimit::max(64 * 1024))
        .layer(middleware::from_fn_with_state(app.clone(), guard))
        .with_state(app);
    println!("{url}");
    axum::serve(listener, router).await?;
    Ok(())
}
