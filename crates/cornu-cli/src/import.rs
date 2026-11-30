use std::io::Read as _;
use std::path::{Path, PathBuf};

use anstyle::{AnsiColor, Style};
use clap::{Args, ValueEnum};
use cornu_core::{Environment, HttpClient, Method, Request};
use cornu_import::{Collection, Format};
use cornu_storage::Workspace;
use serde_json::{Value, json};

use crate::workspace::{self, Target, display_path};

const GREEN: Style = AnsiColor::Green.on_default();
const YELLOW: Style = AnsiColor::Yellow.on_default();
const DIM: Style = Style::new().dimmed();

#[derive(Args)]
pub struct ImportArgs {
    /// Files, URLs or `-` for standard input. A URL may be an OpenAPI spec, or a base URL or a
    /// docs page where one is found.
    #[arg(required = true, value_name = "SOURCE")]
    sources: Vec<String>,
    /// The folder to import into, relative to the workspace; its root by default.
    #[arg(long, value_name = "FOLDER")]
    into: Option<String>,
    /// What the sources hold; recognized from their content by default.
    #[arg(long, value_enum)]
    kind: Option<Kind>,
    /// The name of the imported collection, environment or request, instead of its own.
    #[arg(long)]
    name: Option<String>,
    /// Show what would be imported, without writing anything.
    #[arg(long)]
    dry_run: bool,
}

#[derive(Clone, Copy, ValueEnum)]
enum Kind {
    Postman,
    PostmanEnvironment,
    Openapi,
    Curl,
}

impl From<Kind> for Format {
    fn from(kind: Kind) -> Self {
        match kind {
            Kind::Postman => Format::PostmanCollection,
            Kind::PostmanEnvironment => Format::PostmanEnvironment,
            Kind::Openapi => Format::OpenApi,
            Kind::Curl => Format::Curl,
        }
    }
}

enum Content {
    Collection(Collection),
    Environment(Environment),
    Request(Request),
}

struct Parsed {
    source: String,
    format: Format,
    /// Where an OpenAPI spec was found from the given URL.
    found_at: Option<String>,
    warnings: Vec<String>,
    content: Content,
}

impl Parsed {
    fn name(&self) -> &str {
        match &self.content {
            Content::Collection(collection) => &collection.root.name,
            Content::Environment(environment) => &environment.name,
            Content::Request(request) => &request.name,
        }
    }

    fn requests(&self) -> usize {
        match &self.content {
            Content::Collection(collection) => collection.root.request_count(),
            Content::Environment(_) => 0,
            Content::Request(_) => 1,
        }
    }

    fn rename(&mut self, name: String) {
        match &mut self.content {
            Content::Collection(collection) => collection.root.name = name,
            Content::Environment(environment) => environment.name = name,
            Content::Request(request) => request.name = name,
        }
    }
}

fn is_url(source: &str) -> bool {
    let lower = source.to_ascii_lowercase();
    lower.starts_with("http://") || lower.starts_with("https://")
}

/// Every source is read and parsed before anything is written, so a bad one imports nothing.
pub async fn import(
    workspace: &mut Workspace,
    client: &HttpClient,
    args: ImportArgs,
    json: bool,
) -> Result<bool, String> {
    if args.name.is_some() && args.sources.len() > 1 {
        return Err("--name takes a single source".into());
    }
    let parent = match workspace::target(workspace, args.into.as_deref())? {
        Target::Folder(folder) => folder.path.clone(),
        Target::Request(_) => return Err("--into takes a folder, not a request".into()),
    };
    let mut parsed = Vec::new();
    for source in &args.sources {
        let mut item = read(client, source, args.kind.map(Format::from)).await?;
        if let Some(name) = &args.name {
            item.rename(name.clone());
        }
        parsed.push(item);
    }
    let mut written = Vec::new();
    for item in &parsed {
        let path = if args.dry_run {
            None
        } else {
            Some(write(workspace, &parent, item)?)
        };
        written.push(path);
    }
    report(&parsed, &written, args.dry_run, json);
    Ok(true)
}

async fn read(client: &HttpClient, source: &str, kind: Option<Format>) -> Result<Parsed, String> {
    if is_url(source) && matches!(kind, None | Some(Format::OpenApi)) {
        let discovered = cornu_import::discovery::discover(client, source)
            .await
            .map_err(|error| format!("{source}: {error}"))?;
        return Ok(Parsed {
            source: source.to_owned(),
            format: Format::OpenApi,
            found_at: (discovered.url != source).then_some(discovered.url),
            warnings: discovered.collection.warnings.clone(),
            content: Content::Collection(discovered.collection),
        });
    }
    let text = if source == "-" {
        let mut text = String::new();
        std::io::stdin()
            .read_to_string(&mut text)
            .map_err(|error| format!("could not read standard input: {error}"))?;
        text
    } else if is_url(source) {
        let response = client
            .send(&Request::new(Method::Get, source))
            .await
            .map_err(|error| format!("{source}: {error}"))?;
        if !response.is_success() {
            return Err(format!("{source}: the server answered {}", response.status));
        }
        response.text().into_owned()
    } else {
        std::fs::read_to_string(source)
            .map_err(|error| format!("could not read {source}: {error}"))?
    };
    let format = kind.or_else(|| cornu_import::detect(&text)).ok_or_else(|| {
        format!("could not tell what {source} holds: pass --kind postman, postman-environment, openapi or curl")
    })?;
    let failed = |error: cornu_import::ImportError| format!("{source}: {error}");
    let (warnings, content) = match format {
        Format::PostmanCollection => {
            let collection = cornu_import::postman::parse_collection(&text).map_err(failed)?;
            (collection.warnings.clone(), Content::Collection(collection))
        }
        Format::OpenApi => {
            let base = (source != "-").then_some(source);
            let collection = cornu_import::openapi::parse_spec(&text, base).map_err(failed)?;
            (collection.warnings.clone(), Content::Collection(collection))
        }
        Format::PostmanEnvironment => {
            let environment = cornu_import::postman::parse_environment(&text).map_err(failed)?;
            (Vec::new(), Content::Environment(environment))
        }
        Format::Curl => {
            let parsed = cornu_import::curl::parse(&text).map_err(failed)?;
            let mut request = parsed.request;
            if request.name.is_empty() {
                request.name = request_name(&request);
            }
            (parsed.warnings, Content::Request(request))
        }
    };
    Ok(Parsed {
        source: source.to_owned(),
        format,
        found_at: None,
        warnings,
        content,
    })
}

/// `GET /users` for `curl https://api.example/users`.
fn request_name(request: &Request) -> String {
    let path = url::Url::parse(&request.url)
        .map(|url| url.path().to_owned())
        .unwrap_or_else(|_| request.url.clone());
    format!("{} {path}", request.method.as_str())
}

fn write(workspace: &mut Workspace, parent: &Path, item: &Parsed) -> Result<PathBuf, String> {
    let failed = |error: cornu_storage::StorageError| format!("{}: {error}", item.source);
    match &item.content {
        Content::Collection(collection) => collection
            .root
            .write_into(workspace, parent)
            .map_err(failed),
        Content::Environment(environment) => {
            let index = workspace
                .create_environment(environment.clone())
                .map_err(failed)?;
            Ok(workspace.environments[index].path.clone())
        }
        Content::Request(request) => workspace
            .create_request(parent, request.clone())
            .map_err(failed),
    }
}

fn report(parsed: &[Parsed], written: &[Option<PathBuf>], dry_run: bool, json: bool) {
    if json {
        let items: Vec<Value> = parsed
            .iter()
            .zip(written)
            .map(|(item, path)| {
                json!({
                    "source": item.source,
                    "found_at": item.found_at,
                    "kind": item.format.label(),
                    "name": item.name(),
                    "requests": item.requests(),
                    "path": path.as_deref().map(display_path),
                    "warnings": item.warnings,
                })
            })
            .collect();
        println!("{}", json!({ "dry_run": dry_run, "imported": items }));
        return;
    }
    for (item, path) in parsed.iter().zip(written) {
        let what = match &item.content {
            Content::Environment(_) => String::new(),
            _ => match item.requests() {
                1 => ", 1 request".to_owned(),
                count => format!(", {count} requests"),
            },
        };
        let target = match path {
            Some(path) => format!(" into {}", display_path(path)),
            None => " (dry run, nothing written)".to_owned(),
        };
        anstream::println!(
            "{GREEN}✔{GREEN:#} {} \"{}\"{what}{target}",
            item.format.label(),
            item.name()
        );
        if let Some(url) = &item.found_at {
            anstream::println!("    {DIM}spec found at {url}{DIM:#}");
        }
        for warning in &item.warnings {
            anstream::println!("    {YELLOW}⚠{YELLOW:#} {warning}");
        }
    }
}
