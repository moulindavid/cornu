use std::path::{Path, PathBuf};
use std::time::Instant;

use cornu_core::runner::{RunPlan, Step};
use cornu_core::{
    AssertionResult, Auth, Captured, ClientOptions, Method, OAuth2, Request, Response, store,
};
use cornu_storage::{HistoryEntry, Outcome, moved_path};
use eframe::egui::{self, Color32};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

use crate::client_settings::ClientSettingsWindow;
use crate::cookies::CookiesWindow;
use crate::editor::{self, EditorState};
use crate::environments::Environments;
use crate::events::EventLog;
use crate::folder::{FolderTab, folder_view};
use crate::format;
use crate::grpc::{self, MethodPicker};
use crate::history::{HistoryAction, HistoryPanel};
use crate::import::SpecImport;
use crate::oauth::{Flow, FlowEvent, TokenAction, TokenPanel};
use crate::palette::{self, Command, Entry, Mode, Palette};
use crate::project::Project;
use crate::response::{ResponseView, status_color};
use crate::runner::{RunTarget, RunnerAction, RunnerTab, StepInfo, folder_requests};
use crate::tree::{Tree, TreeAction, grpc_color, method_color, websocket_color};
use crate::websocket::{SocketAction, SocketView, message, set_message};
use crate::widgets::{assertion_lines, captured_lines, log_lines, variable_field, vertical_split};
use crate::worker::{DocId, Progress, Worker};

const WORKSPACE_KEY: &str = "workspace";
const NEW_REQUEST: &str = "New request";

enum SendState {
    Idle,
    Sending {
        abort: AbortHandle,
        stop: Option<oneshot::Sender<()>>,
        started: Instant,
        /// The request as edited when it was sent, recorded in the history.
        sent: Box<Request>,
        timestamp: i64,
        /// Set once the response turns out to be an event stream.
        stream: Option<Box<(Response, EventLog)>>,
    },
    Done(Box<ResponseView>),
    Failed(String),
}

struct RequestDoc {
    request: Request,
    /// What is on disk; `None` for a draft that was never saved.
    saved: Option<Request>,
    state: SendState,
    editor: EditorState,
    unresolved: Vec<String>,
    captured: Vec<Captured>,
    assertions: Vec<AssertionResult>,
    /// What the scripts printed.
    logs: Vec<String>,
    socket: Option<SocketView>,
    methods: MethodPicker,
}

impl RequestDoc {
    fn new(request: Request, saved: bool) -> Self {
        Self {
            saved: saved.then(|| request.clone()),
            request,
            state: SendState::Idle,
            editor: EditorState::default(),
            unresolved: Vec::new(),
            captured: Vec::new(),
            assertions: Vec::new(),
            logs: Vec::new(),
            socket: None,
            methods: MethodPicker::default(),
        }
    }

    fn is_modified(&self) -> bool {
        self.saved
            .as_ref()
            .is_some_and(|saved| *saved != self.request)
    }

    fn title(&self) -> &str {
        if self.request.name.is_empty() {
            "Untitled request"
        } else {
            &self.request.name
        }
    }
}

enum Content {
    Request(Box<RequestDoc>),
    Folder(FolderTab),
    Runner(Box<RunnerTab>),
}

struct Document {
    id: DocId,
    /// Relative to the workspace root; `None` for drafts.
    path: Option<PathBuf>,
    content: Content,
}

impl Document {
    fn request(&self) -> Option<&RequestDoc> {
        match &self.content {
            Content::Request(doc) => Some(doc),
            Content::Folder(_) | Content::Runner(_) => None,
        }
    }

    fn is_modified(&self) -> bool {
        self.request().is_some_and(RequestDoc::is_modified)
    }

    fn is_draft(&self) -> bool {
        self.path.is_none() && matches!(self.content, Content::Request(_))
    }
}

const NEEDS_WORKSPACE: &str =
    "Open or create a workspace first: the collection is imported into it.";

pub struct CornuApp {
    worker: Worker,
    project: Project,
    documents: Vec<Document>,
    open_tabs: Vec<DocId>,
    active: Option<DocId>,
    next_id: DocId,
    response_split: f32,
    environments: Environments,
    tree: Tree,
    sidebar_tab: SidebarTab,
    history: HistoryPanel,
    notice: Option<Notice>,
    closing: Option<DocId>,
    deleting: Option<PathBuf>,
    spec_import: SpecImport,
    cookies: CookiesWindow,
    /// The jar revision last written to disk.
    cookies_saved: u64,
    tokens_saved: u64,
    oauth: Option<Flow>,
    client_settings: ClientSettingsWindow,
    palette: Palette,
    shortcuts_open: bool,
    /// Asked from the palette, carried out by the active request on its next frame.
    request_command: Option<Command>,
}

impl CornuApp {
    pub fn new(worker: Worker, workspace: Option<PathBuf>) -> Self {
        let mut app = Self {
            worker,
            project: Project::scratch(),
            documents: Vec::new(),
            open_tabs: Vec::new(),
            active: None,
            next_id: 0,
            response_split: 0.55,
            environments: Environments::default(),
            tree: Tree::default(),
            sidebar_tab: SidebarTab::default(),
            history: HistoryPanel::default(),
            notice: None,
            closing: None,
            deleting: None,
            spec_import: SpecImport::default(),
            cookies: CookiesWindow::default(),
            cookies_saved: 0,
            tokens_saved: 0,
            oauth: None,
            client_settings: ClientSettingsWindow::default(),
            palette: Palette::default(),
            shortcuts_open: false,
            request_command: None,
        };
        if let Some(root) = workspace {
            app.switch_workspace(Project::open(&root));
        }
        if app.documents.is_empty() && !app.project.is_on_disk() {
            app.new_draft();
        }
        app
    }

    fn add_document(&mut self, path: Option<PathBuf>, content: Content) -> DocId {
        let id = self.next_id;
        self.next_id += 1;
        self.documents.push(Document { id, path, content });
        self.open(id);
        id
    }

    fn new_draft(&mut self) {
        self.open_draft(Request::new(Method::Get, ""));
    }

    fn open_draft(&mut self, request: Request) {
        self.add_document(
            None,
            Content::Request(Box::new(RequestDoc::new(request, false))),
        );
    }

    fn open(&mut self, id: DocId) {
        if !self.open_tabs.contains(&id) {
            self.open_tabs.push(id);
        }
        self.active = Some(id);
    }

    fn find_by_path(&self, path: &Path, kind: impl Fn(&Content) -> bool) -> Option<DocId> {
        self.documents
            .iter()
            .find(|doc| doc.path.as_deref() == Some(path) && kind(&doc.content))
            .map(|doc| doc.id)
    }

    fn open_request(&mut self, path: &Path) {
        if let Some(id) = self.find_by_path(path, |c| matches!(c, Content::Request(_))) {
            return self.open(id);
        }
        if let Some(entry) = self.project.workspace.find_request(path) {
            let doc = RequestDoc::new(entry.request.clone(), true);
            self.add_document(Some(path.to_owned()), Content::Request(Box::new(doc)));
        }
    }

    fn open_folder(&mut self, path: &Path) {
        match self.find_by_path(path, |c| matches!(c, Content::Folder(_))) {
            Some(id) => self.open(id),
            None => {
                self.add_document(Some(path.to_owned()), Content::Folder(FolderTab::default()));
            }
        }
    }

    fn open_runner(&mut self, path: Option<PathBuf>, target: RunTarget) {
        let existing = self.documents.iter().find(|doc| {
            doc.path == path && matches!(&doc.content, Content::Runner(tab) if tab.target == target)
        });
        match existing {
            Some(doc) => self.open(doc.id),
            None => {
                self.add_document(path, Content::Runner(Box::new(RunnerTab::new(target))));
            }
        }
    }

    fn request_close(&mut self, id: DocId) {
        match self.documents.iter().find(|doc| doc.id == id) {
            Some(doc) if doc.is_modified() => self.closing = Some(id),
            _ => self.close(id),
        }
    }

    /// Drafts stay listed in the sidebar; saved documents can be reopened from the tree.
    fn close(&mut self, id: DocId) {
        if let Some(doc) = self.documents.iter_mut().find(|doc| doc.id == id)
            && let Content::Request(doc) = &mut doc.content
        {
            doc.socket = None;
        }
        if let Some(index) = self.open_tabs.iter().position(|tab| *tab == id) {
            self.open_tabs.remove(index);
            if self.active == Some(id) {
                self.active = self
                    .open_tabs
                    .get(index.min(self.open_tabs.len().saturating_sub(1)))
                    .copied();
            }
        }
        self.documents.retain(|doc| doc.id != id || doc.is_draft());
    }

    fn discard(&mut self, id: DocId) {
        self.close(id);
        self.documents.retain(|doc| doc.id != id);
    }

    fn save(&mut self, id: DocId) {
        if let Err(error) = self.try_save(id) {
            self.notice = Some(Notice::error(error));
        }
    }

    fn try_save(&mut self, id: DocId) -> Result<(), String> {
        let on_disk = self.project.is_on_disk();
        let Some(doc) = self.documents.iter_mut().find(|doc| doc.id == id) else {
            return Ok(());
        };
        let Content::Request(request_doc) = &mut doc.content else {
            return Ok(());
        };
        let workspace = &mut self.project.workspace;
        match &doc.path {
            Some(path) => {
                workspace
                    .update_request(path, request_doc.request.clone())
                    .map_err(|error| error.to_string())?;
            }
            None if on_disk => {
                let unnamed = request_doc.request.name.trim().is_empty();
                if unnamed {
                    request_doc.request.name = NEW_REQUEST.into();
                }
                let path = workspace
                    .create_request(Path::new(""), request_doc.request.clone())
                    .map_err(|error| error.to_string())?;
                if unnamed {
                    self.tree.start_rename(path.clone(), NEW_REQUEST);
                }
                doc.path = Some(path);
            }
            None => return Err("Open or create a workspace to save requests.".into()),
        }
        request_doc.saved = Some(request_doc.request.clone());
        Ok(())
    }

    fn pick_workspace(&mut self, create: bool) {
        let Some(root) = rfd::FileDialog::new().pick_folder() else {
            return;
        };
        let project = if create {
            Project::create(&root)
        } else {
            Project::open(&root)
        };
        self.switch_workspace(project);
    }

    fn import_file(&mut self, ctx: &egui::Context, kind: FileImport) {
        if !self.project.is_on_disk() {
            self.notice = Some(Notice::error(NEEDS_WORKSPACE));
            return;
        }
        let (title, filter, extensions): (_, _, &[&str]) = match kind {
            FileImport::Postman => ("Import Postman collection", "Postman collection", &["json"]),
            FileImport::OpenApi => (
                "Import OpenAPI or Swagger spec",
                "OpenAPI / Swagger",
                &["json", "yaml", "yml"],
            ),
        };
        let Some(file) = rfd::FileDialog::new()
            .set_title(title)
            .add_filter(filter, extensions)
            .pick_file()
        else {
            return;
        };
        let parsed = std::fs::read_to_string(&file)
            .map_err(|error| error.to_string())
            .and_then(|text| {
                match kind {
                    FileImport::Postman => cornu_import::postman::parse_collection(&text),
                    FileImport::OpenApi => cornu_import::openapi::parse_spec(&text, None),
                }
                .map_err(|error| error.to_string())
            });
        self.import_collection(ctx, parsed);
    }

    fn import_collection(
        &mut self,
        ctx: &egui::Context,
        parsed: Result<cornu_import::Collection, String>,
    ) {
        let written = parsed.and_then(|collection| {
            collection
                .root
                .write_into(&mut self.project.workspace, Path::new(""))
                .map(|path| (path, collection))
                .map_err(|error| error.to_string())
        });
        self.notice = Some(match written {
            Ok((path, collection)) => {
                Tree::expand(ctx, &path);
                Notice {
                    message: format!(
                        "Imported \"{}\": {} requests{}",
                        collection.root.name,
                        collection.root.request_count(),
                        match collection.warnings.len() {
                            0 => String::new(),
                            count => format!(", {count} warning(s)"),
                        }
                    ),
                    details: collection.warnings,
                    error: false,
                }
            }
            Err(error) => Notice::error(format!("Import failed: {error}")),
        });
    }

    fn import_postman_environments(&mut self) {
        let Some(files) = rfd::FileDialog::new()
            .set_title("Import Postman environments")
            .add_filter("Postman environment", &["json"])
            .pick_files()
        else {
            return;
        };
        let mut imported = Vec::new();
        let mut failures = Vec::new();
        for file in files {
            match import_postman_environment(&file, &mut self.project) {
                Ok(name) => imported.push(name),
                Err(error) => failures.push(format!("{}: {error}", file.display())),
            }
        }
        let message = match (imported.as_slice(), failures.len()) {
            ([], _) => "Environment import failed".to_owned(),
            ([name], 0) => format!("Imported environment \"{name}\""),
            (names, 0) => format!("Imported {} environments", names.len()),
            (names, failed) => format!("Imported {} environment(s), {failed} failed", names.len()),
        };
        self.notice = Some(Notice {
            message,
            error: imported.is_empty(),
            details: failures,
        });
    }

    fn close_workspace(&mut self) {
        self.switch_workspace(Ok(Project::scratch()));
    }

    fn switch_workspace(&mut self, project: Result<Project, cornu_storage::StorageError>) {
        if self.documents.iter().any(Document::is_modified) {
            self.notice = Some(Notice::error(
                "Save or close modified requests before switching workspace.",
            ));
            return;
        }
        let project = match project {
            Ok(project) => project,
            Err(error) => {
                self.notice = Some(Notice::error(error.to_string()));
                return;
            }
        };
        let saved: Vec<_> = self
            .documents
            .iter()
            .filter(|doc| !doc.is_draft())
            .map(|doc| doc.id)
            .collect();
        for id in saved {
            self.discard(id);
        }
        self.notice = match project.workspace.problems.as_slice() {
            [] => None,
            [problem] => Some(Notice::error(format!("Could not read {problem}"))),
            problems => Some(Notice {
                message: format!("Could not read {} files", problems.len()),
                details: problems.to_vec(),
                error: true,
            }),
        };
        self.project = project;
        self.load_local_state();
        let options = self.project.workspace.tree.settings.client.clone();
        if let Err(error) = self.configure_client(&options) {
            self.notice = Some(Notice::error(format!(
                "Client settings not applied: {error}"
            )));
            let _ = self.worker.configure(&ClientOptions::default());
        }
        self.client_settings = ClientSettingsWindow::default();
        self.environments.reset();
        self.tree = Tree::default();
    }

    /// Cookies and OAuth2 tokens; a scratch workspace, or a file that cannot be read, starts
    /// without any.
    fn load_local_state(&mut self) {
        let (jar, tokens) = (self.worker.cookies(), self.worker.tokens());
        jar.clear();
        tokens.clear();
        if let Some(root) = self.project.root() {
            let mut errors = Vec::new();
            if let Err(error) = cornu_storage::load_cookies(root, jar) {
                jar.clear();
                errors.push(format!("Cookies not loaded: {error}"));
            }
            if let Err(error) = cornu_storage::load_tokens(root, tokens) {
                tokens.clear();
                errors.push(format!("OAuth2 tokens not loaded: {error}"));
            }
            if !errors.is_empty() {
                self.notice = Some(Notice::error(errors.join("; ")));
            }
        }
        self.cookies_saved = jar.revision();
        self.tokens_saved = tokens.revision();
    }

    fn save_local_state(&mut self) {
        let (jar, tokens) = (self.worker.cookies(), self.worker.tokens());
        let root = self.project.root();
        if jar.revision() != self.cookies_saved {
            self.cookies_saved = jar.revision();
            if let Some(root) = root
                && let Err(error) = cornu_storage::save_cookies(root, jar)
            {
                self.notice = Some(Notice::error(format!("Cookies not saved: {error}")));
            }
        }
        if tokens.revision() != self.tokens_saved {
            self.tokens_saved = tokens.revision();
            if let Some(root) = root
                && let Err(error) = cornu_storage::save_tokens(root, tokens)
            {
                self.notice = Some(Notice::error(format!("OAuth2 tokens not saved: {error}")));
            }
        }
    }

    /// Builds the client from `options`, with paths relative to the workspace.
    fn configure_client(&mut self, options: &ClientOptions) -> Result<(), String> {
        let resolved = match self.project.root() {
            Some(root) => options.relative_to(root),
            None => options.clone(),
        };
        self.worker
            .configure(&resolved)
            .map_err(|error| error.to_string())
    }

    fn apply_client_options(&mut self, options: ClientOptions) -> Result<(), String> {
        self.configure_client(&options)?;
        let mut settings = self.project.workspace.tree.settings.clone();
        settings.client = options;
        self.project
            .save_folder(Path::new(""), settings)
            .map_err(|error| error.to_string())
    }

    fn token_action(&mut self, ctx: &egui::Context, action: TokenAction, config: OAuth2) {
        match action {
            TokenAction::Get => {
                if let Some(flow) = self.oauth.take() {
                    flow.cancel();
                }
                self.oauth = Some(Flow::start(ctx, &self.worker, config));
            }
            TokenAction::Cancel => {
                if let Some(flow) = self.oauth.take() {
                    flow.cancel();
                }
            }
            TokenAction::Clear => self.worker.tokens().remove(&config),
        }
    }

    fn poll_token_flow(&mut self, ctx: &egui::Context) {
        let Some(event) = self.oauth.as_mut().and_then(|flow| flow.poll(ctx)) else {
            return;
        };
        self.oauth = None;
        self.notice = Some(match event {
            FlowEvent::Received => Notice::info("OAuth2 token received"),
            FlowEvent::Failed(error) => Notice::error(format!("No OAuth2 token: {error}")),
        });
    }

    fn apply(&mut self, ctx: &egui::Context, action: TreeAction) {
        if let Err(error) = self.try_apply(ctx, action) {
            self.notice = Some(Notice::error(error.to_string()));
        }
    }

    fn try_apply(
        &mut self,
        ctx: &egui::Context,
        action: TreeAction,
    ) -> Result<(), cornu_storage::StorageError> {
        let workspace = &mut self.project.workspace;
        match action {
            TreeAction::OpenRequest(path) => self.open_request(&path),
            TreeAction::OpenFolder(path) => self.open_folder(&path),
            TreeAction::NewRequest(parent) => {
                let request = Request::new(Method::Get, "").with_name(NEW_REQUEST);
                let path = workspace.create_request(&parent, request)?;
                Tree::expand(ctx, &parent);
                self.tree.start_rename(path.clone(), NEW_REQUEST);
                self.open_request(&path);
            }
            TreeAction::NewFolder(parent) => {
                let path = workspace.create_folder(&parent, "New folder")?;
                Tree::expand(ctx, &parent);
                self.tree.start_rename(path, "New folder");
            }
            TreeAction::Rename(path, name) => {
                let new_path = workspace.rename(&path, &name)?;
                for doc in &mut self.documents {
                    let Some(moved) = doc
                        .path
                        .as_deref()
                        .and_then(|p| moved_path(p, &path, &new_path))
                    else {
                        continue;
                    };
                    if let Content::Request(request) = &mut doc.content
                        && moved == new_path
                    {
                        request.request.name.clone_from(&name);
                        if let Some(saved) = &mut request.saved {
                            saved.name.clone_from(&name);
                        }
                    }
                    doc.path = Some(moved);
                }
            }
            TreeAction::Duplicate(path) => {
                let copy = workspace.duplicate(&path)?;
                if workspace.find_request(&copy).is_some() {
                    self.open_request(&copy);
                }
            }
            TreeAction::Delete(path) => self.deleting = Some(path),
            TreeAction::Run(path) => {
                let target = if workspace.find_request(&path).is_some() {
                    RunTarget::Request
                } else {
                    RunTarget::Folder
                };
                self.open_runner(Some(path), target);
            }
        }
        Ok(())
    }

    fn delete(&mut self, path: &Path) {
        if let Err(error) = self.project.workspace.delete(path) {
            self.notice = Some(Notice::error(error.to_string()));
            return;
        }
        let removed: Vec<_> = self
            .documents
            .iter()
            .filter(|doc| doc.path.as_deref().is_some_and(|p| p.starts_with(path)))
            .map(|doc| doc.id)
            .collect();
        for id in removed {
            self.discard(id);
        }
    }

    fn collect_completed(&mut self) {
        let updates: Vec<_> = self.worker.updates().collect();
        for update in updates {
            let Some(document) = self.documents.iter_mut().find(|doc| doc.id == update.doc) else {
                continue;
            };
            let Content::Request(doc) = &mut document.content else {
                continue;
            };
            // A late result for a cancelled request is dropped.
            let SendState::Sending {
                sent,
                timestamp,
                started,
                stream,
                ..
            } = &mut doc.state
            else {
                continue;
            };
            let exchange = match update.progress {
                Progress::Streaming(head) => {
                    *stream = Some(Box::new((head, EventLog::default())));
                    continue;
                }
                Progress::Event(event) => {
                    if let Some(stream) = stream {
                        stream.1.push(started.elapsed(), event);
                    }
                    continue;
                }
                Progress::Done(exchange) => *exchange,
            };
            let result = exchange.outcome;
            let events = stream.take().map(|stream| stream.1);
            let outcome = match &result {
                Ok(response) => Outcome::Response {
                    status: response.status,
                    elapsed_ms: response.elapsed.as_millis() as u64,
                    size: response.size() as u64,
                },
                Err(error) => Outcome::Error {
                    message: error.to_string(),
                },
            };
            let entry = HistoryEntry {
                timestamp: *timestamp,
                request: (**sent).clone(),
                source: document.path.clone(),
                outcome,
            };
            doc.unresolved = exchange.unresolved;
            doc.captured = exchange.captured;
            doc.assertions = exchange.assertions;
            doc.logs = exchange.logs;
            store(&mut self.project.captured, &doc.captured);
            doc.state = match result {
                Ok(response) => {
                    let view = ResponseView::new(response);
                    let view = match events {
                        Some(events) => view.with_events(events),
                        None => view,
                    };
                    SendState::Done(Box::new(view))
                }
                Err(error) => SendState::Failed(error.to_string()),
            };
            if let Err(error) = self.project.history.push(entry) {
                self.notice = Some(Notice::error(error.to_string()));
            }
        }
    }

    fn handle_shortcuts(&mut self, ctx: &egui::Context) {
        if self.palette.is_open() {
            return;
        }
        // Shift variants first: a shortcut also matches with shift held.
        let bindings = [
            (palette::PALETTE_ALT, None),
            (palette::PALETTE, None),
            (palette::GO_TO, None),
            (palette::ENVIRONMENT, None),
            (palette::PREVIOUS_TAB_ALT, Some(Command::PreviousTab)),
            (palette::NEXT_TAB_ALT, Some(Command::NextTab)),
            (palette::PREVIOUS_TAB, Some(Command::PreviousTab)),
            (palette::NEXT_TAB, Some(Command::NextTab)),
            (palette::SAVE, Some(Command::Save)),
            (palette::NEW_REQUEST, Some(Command::NewRequest)),
            (palette::CLOSE_TAB, Some(Command::CloseTab)),
            (palette::FOCUS_URL, Some(Command::FocusUrl)),
            (palette::SHORTCUTS, Some(Command::Shortcuts)),
        ];
        for (shortcut, command) in bindings {
            if !ctx.input_mut(|input| input.consume_shortcut(&shortcut)) {
                continue;
            }
            match command {
                Some(command) => self.run_command(ctx, command),
                None if shortcut == palette::GO_TO => self.palette.open(Mode::Requests),
                None if shortcut == palette::ENVIRONMENT => self.palette.open(Mode::Environments),
                None => self.palette.open(Mode::Everything),
            }
            return;
        }
    }

    fn palette_entries(&self) -> Vec<Entry> {
        let on_disk = self.project.is_on_disk();
        let request_open = self
            .active
            .and_then(|id| self.documents.iter().find(|doc| doc.id == id))
            .is_some_and(|doc| doc.request().is_some());
        let mut entries = Vec::new();
        let mut command = |label: &str, command: Command, shown: bool| {
            if shown {
                entries.push(Entry::new(label, "", command));
            }
        };
        command("Send request", Command::Send, request_open);
        command("Save", Command::Save, self.active.is_some());
        command("Copy as cURL", Command::CopyAsCurl, request_open);
        command("Run with data…", Command::RunWithData, request_open);
        command("Focus the URL", Command::FocusUrl, request_open);
        command("New request", Command::NewRequest, true);
        command("Close tab", Command::CloseTab, self.active.is_some());
        command("Next tab", Command::NextTab, self.open_tabs.len() > 1);
        command(
            "Previous tab",
            Command::PreviousTab,
            self.open_tabs.len() > 1,
        );
        command("Manage environments…", Command::ManageEnvironments, true);
        command("Workspace settings", Command::WorkspaceSettings, on_disk);
        command(
            "Run every request of the workspace",
            Command::RunWorkspace,
            on_disk,
        );
        command("Show the collection", Command::ShowCollection, true);
        command("Show the history", Command::ShowHistory, true);
        command("Cookies…", Command::Cookies, true);
        command("Client settings…", Command::ClientSettings, true);
        command("Open workspace…", Command::OpenWorkspace, true);
        command("New workspace…", Command::NewWorkspace, true);
        command("Close workspace", Command::CloseWorkspace, on_disk);
        command("Import Postman collection…", Command::ImportPostman, true);
        command(
            "Import Postman environment…",
            Command::ImportPostmanEnvironment,
            true,
        );
        command(
            "Import OpenAPI / Swagger file…",
            Command::ImportOpenApiFile,
            true,
        );
        command(
            "Import OpenAPI / Swagger from URL…",
            Command::ImportOpenApiUrl,
            true,
        );
        command("Keyboard shortcuts", Command::Shortcuts, true);

        entries.push(Entry::new(
            "Environment: none",
            "",
            Command::UseEnvironment(None),
        ));
        for (index, entry) in self.project.workspace.environments.iter().enumerate() {
            let label = format!("Environment: {}", entry.environment.name);
            let detail = if self.environments.active == Some(index) {
                "active"
            } else {
                ""
            };
            entries.push(Entry::new(
                label,
                detail,
                Command::UseEnvironment(Some(index)),
            ));
        }
        for &id in &self.open_tabs {
            if let Some(doc) = self.documents.iter().find(|doc| doc.id == id) {
                entries.push(Entry::new(
                    self.tab_title(doc),
                    "open tab",
                    Command::ShowTab(id),
                ));
            }
        }
        if on_disk {
            for entry in crate::runner::folder_requests(&self.project.workspace.tree) {
                let request = &entry.request;
                let name = if request.name.is_empty() {
                    "Untitled request"
                } else {
                    &request.name
                };
                let path = entry.path.to_string_lossy().replace('\\', "/");
                let path = path
                    .strip_suffix(cornu_storage::REQUEST_SUFFIX)
                    .unwrap_or(&path);
                let detail = format!("{} {path}", request.method.as_str());
                entries.push(Entry::new(
                    name,
                    detail,
                    Command::OpenRequest(entry.path.clone()),
                ));
            }
            let mut folders = Vec::new();
            collect_folders(&self.project.workspace.tree, &mut folders);
            for (name, path) in folders {
                entries.push(Entry::new(
                    format!("Folder: {name}"),
                    path.display().to_string(),
                    Command::OpenFolder(path),
                ));
            }
        }
        entries
    }

    fn run_command(&mut self, ctx: &egui::Context, command: Command) {
        match command {
            Command::OpenRequest(path) => self.open_request(&path),
            Command::OpenFolder(path) => self.open_folder(&path),
            Command::ShowTab(id) => self.active = Some(id),
            Command::UseEnvironment(index) => self.environments.active = index,
            Command::NewRequest => self.new_draft(),
            Command::Save => {
                if let Some(id) = self.active {
                    self.save(id);
                }
            }
            Command::Send | Command::CopyAsCurl | Command::RunWithData | Command::FocusUrl => {
                self.request_command = Some(command);
            }
            Command::CloseTab => {
                if let Some(id) = self.active {
                    self.request_close(id);
                }
            }
            Command::NextTab | Command::PreviousTab => {
                let count = self.open_tabs.len();
                let current = self
                    .active
                    .and_then(|id| self.open_tabs.iter().position(|&tab| tab == id));
                if let Some(current) = current
                    && count > 1
                {
                    let next = if command == Command::NextTab {
                        (current + 1) % count
                    } else {
                        (current + count - 1) % count
                    };
                    self.active = Some(self.open_tabs[next]);
                }
            }
            Command::ManageEnvironments => self.environments.open_manager(),
            Command::OpenWorkspace => self.pick_workspace(false),
            Command::NewWorkspace => self.pick_workspace(true),
            Command::CloseWorkspace => self.close_workspace(),
            Command::WorkspaceSettings => self.open_folder(Path::new("")),
            Command::RunWorkspace => self.open_runner(Some(PathBuf::new()), RunTarget::Folder),
            Command::ImportPostman => self.import_file(ctx, FileImport::Postman),
            Command::ImportPostmanEnvironment => self.import_postman_environments(),
            Command::ImportOpenApiFile => self.import_file(ctx, FileImport::OpenApi),
            Command::ImportOpenApiUrl => {
                if self.project.is_on_disk() {
                    self.spec_import.open();
                } else {
                    self.notice = Some(Notice::error(NEEDS_WORKSPACE));
                }
            }
            Command::ClientSettings => self.client_settings.open(),
            Command::Cookies => self.cookies.open = true,
            Command::ShowCollection => self.sidebar_tab = SidebarTab::Collection,
            Command::ShowHistory => self.sidebar_tab = SidebarTab::History,
            Command::Shortcuts => self.shortcuts_open = true,
        }
    }

    fn sidebar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            let title = if self.project.is_on_disk() {
                self.project.name()
            } else {
                "No workspace"
            };
            ui.heading(title);
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.menu_button("☰", |ui| {
                    if ui.button("Open workspace…").clicked() {
                        self.pick_workspace(false);
                    }
                    if ui.button("New workspace…").clicked() {
                        self.pick_workspace(true);
                    }
                    if self.project.is_on_disk() && ui.button("Close workspace").clicked() {
                        self.close_workspace();
                    }
                    ui.separator();
                    if ui.button("Client settings…").clicked() {
                        self.client_settings.open();
                    }
                    ui.separator();
                    if ui.button("Import Postman collection…").clicked() {
                        self.import_file(ui.ctx(), FileImport::Postman);
                    }
                    if ui.button("Import Postman environment…").clicked() {
                        self.import_postman_environments();
                    }
                    if ui.button("Import OpenAPI / Swagger file…").clicked() {
                        self.import_file(ui.ctx(), FileImport::OpenApi);
                    }
                    if ui.button("Import OpenAPI / Swagger from URL…").clicked() {
                        if self.project.is_on_disk() {
                            self.spec_import.open();
                        } else {
                            self.notice = Some(Notice::error(NEEDS_WORKSPACE));
                        }
                    }
                });
            });
        });
        if let Some(root) = self.project.root() {
            let path = egui::RichText::new(root.display().to_string()).weak();
            ui.add(egui::Label::new(path).truncate());
        }
        ui.horizontal(|ui| {
            ui.selectable_value(&mut self.sidebar_tab, SidebarTab::Collection, "Collection");
            ui.selectable_value(&mut self.sidebar_tab, SidebarTab::History, "History");
        });
        ui.separator();
        if self.sidebar_tab == SidebarTab::History {
            let action = egui::ScrollArea::vertical()
                .show(ui, |ui| self.history.show(ui, &self.project.history))
                .inner;
            if let Some(action) = action {
                self.apply_history(action);
            }
            return;
        }

        let active = self
            .active
            .and_then(|id| self.documents.iter().find(|doc| doc.id == id))
            .and_then(|doc| doc.path.clone());
        let mut actions = Vec::new();
        egui::ScrollArea::vertical().show(ui, |ui| {
            if self.project.is_on_disk() {
                ui.horizontal(|ui| {
                    if ui.button("+ Request").clicked() {
                        actions.push(TreeAction::NewRequest(PathBuf::new()));
                    }
                    if ui.button("+ Folder").clicked() {
                        actions.push(TreeAction::NewFolder(PathBuf::new()));
                    }
                    if ui
                        .button("⚙")
                        .on_hover_text("Workspace auth and variables")
                        .clicked()
                    {
                        actions.push(TreeAction::OpenFolder(PathBuf::new()));
                    }
                    if ui
                        .button("▶")
                        .on_hover_text("Run every request of the workspace")
                        .clicked()
                    {
                        actions.push(TreeAction::Run(PathBuf::new()));
                    }
                });
                ui.add_space(4.0);
                let tree = &self.project.workspace.tree;
                actions.extend(self.tree.show(ui, tree, active.as_deref()));
                ui.add_space(8.0);
            } else {
                ui.label("Requests are kept as plain files you can commit to git.");
                ui.horizontal(|ui| {
                    if ui.button("Open workspace…").clicked() {
                        self.pick_workspace(false);
                    }
                    if ui.button("New workspace…").clicked() {
                        self.pick_workspace(true);
                    }
                });
                ui.add_space(8.0);
            }
            self.drafts(ui);
        });
        for action in actions {
            self.apply(ui.ctx(), action);
        }
    }

    fn apply_history(&mut self, action: HistoryAction) {
        match action {
            HistoryAction::Open(index) => {
                if let Some(entry) = self.project.history.entries().get(index) {
                    self.open_draft(entry.request.clone());
                }
            }
            HistoryAction::OpenSource(path) => {
                if self.project.workspace.find_request(&path).is_some() {
                    self.open_request(&path);
                } else {
                    self.notice = Some(Notice::error(format!(
                        "{} no longer exists.",
                        path.display()
                    )));
                }
            }
            HistoryAction::Clear => {
                if let Err(error) = self.project.history.clear() {
                    self.notice = Some(Notice::error(error.to_string()));
                }
            }
        }
    }

    fn drafts(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.strong("Drafts");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("+").on_hover_text("New draft").clicked() {
                    self.new_draft();
                }
            });
        });
        let mut clicked = None;
        let mut removed = None;
        for doc in self.documents.iter().filter(|doc| doc.is_draft()) {
            let Some(request) = doc.request() else {
                continue;
            };
            let selected = self.active == Some(doc.id);
            let mut job = egui::text::LayoutJob::default();
            job.append(
                &format!("{} ", request.request.method),
                0.0,
                egui::TextFormat::simple(
                    egui::FontId::monospace(10.0),
                    method_color(&request.request.method, ui.visuals()),
                ),
            );
            job.append(
                request.title(),
                0.0,
                egui::TextFormat::simple(
                    egui::TextStyle::Button.resolve(ui.style()),
                    ui.visuals().text_color(),
                ),
            );
            let label = ui.selectable_label(selected, job);
            if label.clicked() {
                clicked = Some(doc.id);
            }
            label.context_menu(|ui| {
                if ui.button("Delete draft").clicked() {
                    removed = Some(doc.id);
                }
            });
        }
        if let Some(id) = clicked {
            self.open(id);
        }
        if let Some(id) = removed {
            self.discard(id);
        }
    }

    fn tab_title(&self, doc: &Document) -> String {
        match &doc.content {
            Content::Request(request) if request.is_modified() => format!("● {}", request.title()),
            Content::Request(request) => request.title().to_owned(),
            Content::Runner(_) => format!("▶ {}", self.runner_name(doc)),
            Content::Folder(_) => {
                let path = doc.path.as_deref().unwrap_or(Path::new(""));
                let name = self
                    .project
                    .workspace
                    .folder(path)
                    .map_or("Folder", |folder| folder.settings.name.as_str());
                if path.as_os_str().is_empty() {
                    format!("⚙ {name}")
                } else {
                    format!("📁 {name}")
                }
            }
        }
    }

    fn tab_bar(&mut self, ui: &mut egui::Ui) {
        let mut activate = None;
        let mut close = None;
        egui::ScrollArea::horizontal().show(ui, |ui| {
            ui.horizontal(|ui| {
                for &id in &self.open_tabs {
                    let Some(doc) = self.documents.iter().find(|doc| doc.id == id) else {
                        continue;
                    };
                    let tab = ui.selectable_label(self.active == Some(id), self.tab_title(doc));
                    if tab.clicked() {
                        activate = Some(id);
                    }
                    if tab.middle_clicked() || ui.small_button("×").clicked() {
                        close = Some(id);
                    }
                    ui.separator();
                }
            });
        });
        if let Some(id) = activate {
            self.active = Some(id);
        }
        if let Some(id) = close {
            self.request_close(id);
        }
    }

    fn document_view(&mut self, ui: &mut egui::Ui, id: DocId) {
        let Some(doc) = self.documents.iter_mut().find(|doc| doc.id == id) else {
            return;
        };
        match &mut doc.content {
            Content::Folder(tab) => {
                let path = doc.path.clone().unwrap_or_default();
                let mut token = match self.project.workspace.folder(&path) {
                    Some(folder) => TokenPanel::new(
                        &folder.settings.auth,
                        &self
                            .project
                            .variables(Some(&path), self.environments.active),
                        self.worker.tokens(),
                        self.oauth.as_ref(),
                    ),
                    None => TokenPanel::default(),
                };
                if let Some(error) = folder_view(ui, &mut self.project, &path, tab, &mut token) {
                    self.notice = Some(Notice::error(error));
                }
                if let (Some(action), Some(config)) = (token.action, token.config) {
                    self.token_action(ui.ctx(), action, config);
                }
            }
            Content::Request(_) => self.request_view(ui, id),
            Content::Runner(_) => self.runner_view(ui, id),
        }
    }

    fn request_view(&mut self, ui: &mut egui::Ui, id: DocId) {
        let ctx = ui.ctx().clone();
        let command = self.request_command.take();
        let send_pressed = ui.input_mut(|input| input.consume_shortcut(&palette::SEND))
            || command == Some(Command::Send);
        let Some(doc) = self.documents.iter_mut().find(|doc| doc.id == id) else {
            return;
        };
        let variables = self
            .project
            .variables(doc.path.as_deref(), self.environments.active);
        let path = doc.path.clone();
        let Content::Request(doc) = &mut doc.content else {
            return;
        };

        let url_id = egui::Id::unique(("url", id));
        if command == Some(Command::FocusUrl) {
            ui.memory_mut(|memory| memory.request_focus(url_id));
        }
        if ui.memory(|memory| memory.has_focus(url_id))
            && let Some(command) = ui.input_mut(|input| take_curl_paste(&mut input.events))
        {
            self.notice = Some(match cornu_import::curl::parse(&command) {
                Ok(parsed) => {
                    let name = std::mem::take(&mut doc.request.name);
                    doc.request = parsed.request.with_name(name);
                    Notice {
                        message: match parsed.warnings.len() {
                            0 => "Request filled from curl command".to_owned(),
                            count => {
                                format!("Request filled from curl command, {count} warning(s)")
                            }
                        },
                        details: parsed.warnings,
                        error: false,
                    }
                }
                Err(error) => Notice::error(format!("Could not read curl command: {error}")),
            });
        }

        let resolved_url = variables.interpolate(&doc.request.url).text;
        let websocket = cornu_core::is_websocket_url(&resolved_url);
        let grpc = cornu_core::is_grpc_url(&resolved_url);
        let mut fetch_methods = false;
        if let Some(socket) = &mut doc.socket {
            socket.poll();
        }
        let socket_live = doc.socket.as_ref().is_some_and(SocketView::is_live);
        let mut send_message = false;
        let mut send = send_pressed;
        if websocket && send_pressed && socket_live {
            send = false;
            send_message = true;
        }
        let mut disconnect = false;
        let mut cancel = false;
        let mut save = false;
        let mut copy_curl = command == Some(Command::CopyAsCurl);
        let mut run = command == Some(Command::RunWithData);
        ui.horizontal(|ui| {
            if websocket {
                ui.add_sized(
                    [90.0, ui.spacing().interact_size.y],
                    egui::Label::new(
                        egui::RichText::new("WS")
                            .monospace()
                            .color(websocket_color(ui.visuals())),
                    ),
                )
                .on_hover_text("ws:// and wss:// URLs open a WebSocket");
            } else if grpc {
                ui.add_sized(
                    [90.0, ui.spacing().interact_size.y],
                    egui::Label::new(
                        egui::RichText::new("gRPC")
                            .monospace()
                            .color(grpc_color(ui.visuals())),
                    ),
                )
                .on_hover_text(
                    "grpc:// and grpcs:// URLs call a method found through server reflection",
                );
            } else {
                egui::ComboBox::from_id_salt(("method", id))
                    .selected_text(doc.request.method.as_str())
                    .width(90.0)
                    .show_ui(ui, |ui| {
                        for method in Method::STANDARD {
                            let label = method.to_string();
                            ui.selectable_value(&mut doc.request.method, method, label);
                        }
                    });
            }
            let sending = matches!(doc.state, SendState::Sending { .. });
            let streaming = matches!(
                doc.state,
                SendState::Sending {
                    stream: Some(_),
                    ..
                }
            );
            let button = match (websocket, socket_live, sending) {
                (true, true, _) => "Disconnect",
                (true, false, _) => "Connect",
                (false, _, true) if streaming => "Stop",
                (false, _, true) => "Cancel",
                (false, _, false) => "Send",
            };
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let save_button = ui.add_enabled(
                    doc.saved.is_none() || doc.is_modified(),
                    egui::Button::new("Save"),
                );
                if save_button.on_hover_text("Ctrl+S").clicked() {
                    save = true;
                }
                ui.menu_button("⋯", |ui| {
                    if ui.button("Copy as cURL").clicked() {
                        copy_curl = true;
                    }
                    if ui.button("Run with data…").clicked() {
                        run = true;
                    }
                });
                if ui.button(button).clicked() {
                    if websocket && socket_live {
                        disconnect = true;
                    } else if sending && !websocket {
                        cancel = true;
                    } else {
                        send = true;
                    }
                }
                if grpc {
                    fetch_methods = doc.methods.show(
                        ui,
                        &resolved_url,
                        &mut doc.request.url,
                        &mut doc.request.body,
                    );
                }
                let url = variable_field(
                    ui,
                    url_id,
                    &mut doc.request.url,
                    &variables,
                    "https://api.example.com/users",
                );
                if url.lost_focus() {
                    editor::extract_query(&mut doc.request.url, &mut doc.request.query);
                }
            });
        });

        if copy_curl {
            let mut request = doc.request.clone();
            request.auth = self.project.effective_auth(path.as_deref(), &request.auth);
            let mut resolved = request.resolve(&variables);
            if let Auth::OAuth2(config) = &resolved.request.auth
                && let Some(token) = self.worker.tokens().get(config)
            {
                resolved.request.auth = Auth::Bearer {
                    token: token.access_token,
                };
            }
            ctx.copy_text(cornu_import::curl::to_curl(&resolved.request));
            self.notice = Some(Notice::info(if resolved.unresolved.is_empty() {
                "Copied as cURL".to_owned()
            } else {
                format!(
                    "Copied as cURL, with unresolved variables: {}",
                    resolved.unresolved.join(", ")
                )
            }));
        }

        if websocket && (send || send_message || disconnect) {
            if disconnect {
                if let Some(socket) = &mut doc.socket {
                    socket.disconnect();
                }
            } else if send_message {
                if let Some(socket) = &doc.socket {
                    let text = variables.interpolate(message(&doc.request.body)).text;
                    socket.send(cornu_core::WsMessage::Text(text));
                }
            } else {
                let mut request = doc.request.clone();
                request.auth = self.project.effective_auth(path.as_deref(), &request.auth);
                let resolved = request.resolve(&variables);
                doc.unresolved = resolved.unresolved;
                doc.socket = Some(SocketView::new(
                    self.worker.websocket(&ctx, resolved.request),
                ));
            }
            send = false;
        }
        if cancel
            && let SendState::Sending {
                stream: Some(_),
                stop,
                ..
            } = &mut doc.state
        {
            if let Some(stop) = stop.take() {
                let _ = stop.send(());
            }
        } else if cancel && let SendState::Sending { abort, .. } = &doc.state {
            abort.abort();
            doc.state = SendState::Failed("Cancelled".into());
        } else if send && !matches!(doc.state, SendState::Sending { .. }) {
            let mut request = doc.request.clone();
            request.auth = self.project.effective_auth(path.as_deref(), &request.auth);
            let scripts = self
                .project
                .effective_scripts(path.as_deref(), &request.scripts);
            doc.unresolved = request.resolve(&variables).unresolved;
            doc.captured.clear();
            doc.assertions.clear();
            doc.logs.clear();
            let handle = self
                .worker
                .send(&ctx, id, request, variables.clone(), scripts);
            doc.state = SendState::Sending {
                abort: handle.abort,
                stop: Some(handle.stop),
                started: Instant::now(),
                sent: Box::new(doc.request.clone()),
                timestamp: format::unix_now(),
                stream: None,
            };
        }

        ui.separator();
        doc.editor.token = TokenPanel::new(
            &doc.request.auth,
            &variables,
            self.worker.tokens(),
            self.oauth.as_ref(),
        );
        let editor_id = egui::Id::unique(("editor", id));
        doc.editor.websocket = websocket;
        doc.editor.grpc = grpc;
        let mut composed = message(&doc.request.body).to_owned();
        vertical_split(
            ui,
            egui::Id::unique("response-split"),
            &mut self.response_split,
            |ui| editor::request_editor(ui, editor_id, &mut doc.request, &mut doc.editor),
            |ui| {
                ui.add_space(6.0);
                if websocket {
                    if !doc.unresolved.is_empty() && doc.socket.is_some() {
                        let names = doc.unresolved.join(", ");
                        ui.colored_label(
                            ui.visuals().warn_fg_color,
                            format!("⚠ Connected with unresolved variables: {names}"),
                        );
                    }
                    match &mut doc.socket {
                        Some(socket) => match socket.show(ui, &mut composed) {
                            Some(SocketAction::Send) => {
                                let text = variables.interpolate(&composed).text;
                                socket.send(cornu_core::WsMessage::Text(text));
                            }
                            Some(SocketAction::Disconnect) => socket.disconnect(),
                            None => {}
                        },
                        None => {
                            ui.weak("Connect to open the WebSocket (Ctrl+Enter).");
                        }
                    }
                    return;
                }
                if !doc.unresolved.is_empty() && !matches!(doc.state, SendState::Idle) {
                    let names = doc.unresolved.join(", ");
                    ui.colored_label(
                        ui.visuals().warn_fg_color,
                        format!("⚠ Sent with unresolved variables: {names}"),
                    );
                }
                captured_lines(ui, &doc.captured);
                assertion_lines(ui, &doc.assertions);
                log_lines(ui, &doc.logs);
                response_view(ui, &mut doc.state);
            },
        );
        if websocket {
            set_message(&mut doc.request.body, composed);
        }
        if fetch_methods {
            let mut request = doc.request.clone();
            request.auth = self.project.effective_auth(path.as_deref(), &request.auth);
            let request = request.resolve(&variables).request;
            let pending =
                self.worker.run(
                    &ctx,
                    |client| async move { client.grpc_methods(&request).await },
                );
            doc.methods.start(pending, grpc::base(&resolved_url));
        }
        if doc.editor.schema.take_fetch_request() {
            let mut request = doc.request.clone();
            request.auth = self.project.effective_auth(path.as_deref(), &request.auth);
            let request = request.resolve(&variables).request;
            let pending = self.worker.run(&ctx, |client| async move {
                cornu_core::graphql::introspect(&client, &request).await
            });
            doc.editor.schema.start(pending);
        }
        let token = &mut doc.editor.token;
        let token_action = token.action.take().zip(token.config.take());
        if save {
            self.save(id);
        }
        if let Some((action, config)) = token_action {
            self.token_action(&ctx, action, config);
        }
        if run {
            self.open_runner(None, RunTarget::Tab(id));
        }
    }

    fn runner_name(&self, doc: &Document) -> String {
        let Content::Runner(tab) = &doc.content else {
            return String::new();
        };
        let path = doc.path.as_deref().unwrap_or(Path::new(""));
        let workspace = &self.project.workspace;
        match tab.target {
            RunTarget::Folder => workspace
                .folder(path)
                .map_or("Folder".into(), |folder| folder.settings.name.clone()),
            RunTarget::Request => workspace
                .find_request(path)
                .map_or("Request".into(), |entry| entry.request.name.clone()),
            RunTarget::Tab(id) => self
                .documents
                .iter()
                .find(|doc| doc.id == id)
                .and_then(Document::request)
                .map_or("Closed request".into(), |request| {
                    request.title().to_owned()
                }),
        }
    }

    /// The requests a runner would send now, with the path their variables and auth come from.
    fn runner_requests(&self, doc: &Document) -> Vec<(Option<PathBuf>, Request)> {
        let Content::Runner(tab) = &doc.content else {
            return Vec::new();
        };
        let path = doc.path.as_deref().unwrap_or(Path::new(""));
        let workspace = &self.project.workspace;
        match tab.target {
            RunTarget::Folder => workspace
                .folder(path)
                .map(folder_requests)
                .unwrap_or_default()
                .into_iter()
                .map(|entry| (Some(entry.path.clone()), entry.request.clone()))
                .collect(),
            RunTarget::Request => workspace
                .find_request(path)
                .map(|entry| (Some(entry.path.clone()), entry.request.clone()))
                .into_iter()
                .collect(),
            RunTarget::Tab(id) => self
                .documents
                .iter()
                .find(|doc| doc.id == id)
                .and_then(|doc| Some((doc.path.clone(), doc.request()?.request.clone())))
                .into_iter()
                .collect(),
        }
    }

    fn runner_view(&mut self, ui: &mut egui::Ui, id: DocId) {
        let Some(doc) = self.documents.iter().find(|doc| doc.id == id) else {
            return;
        };
        let requests = self.runner_requests(doc);
        let steps: Vec<StepInfo> = requests
            .iter()
            .map(|(path, request)| StepInfo {
                path: path.clone(),
                name: if request.name.is_empty() {
                    "Untitled request".to_owned()
                } else {
                    request.name.clone()
                },
                method: request.method.clone(),
            })
            .collect();
        let active = self.environments.active;
        let environment = self.project.environment(active).map(|env| env.name.clone());
        let Some(Content::Runner(tab)) = self
            .documents
            .iter_mut()
            .find(|doc| doc.id == id)
            .map(|doc| &mut doc.content)
        else {
            return;
        };
        tab.poll();
        let action = tab.show(
            ui,
            egui::Id::unique(("runner", id)),
            &steps,
            environment.as_deref(),
        );
        if let Some(RunnerAction::Start) = action {
            self.start_runner(ui.ctx(), id);
        }
    }

    fn start_runner(&mut self, ctx: &egui::Context, id: DocId) {
        let Some(doc) = self.documents.iter().find(|doc| doc.id == id) else {
            return;
        };
        let requests = self.runner_requests(doc);
        let active = self.environments.active;
        let Some(Content::Runner(tab)) = self
            .documents
            .iter_mut()
            .find(|doc| doc.id == id)
            .map(|doc| &mut doc.content)
        else {
            return;
        };
        let Ok(rows) = tab.data_rows() else {
            return;
        };
        let (names, steps): (Vec<String>, Vec<Step>) = requests
            .into_iter()
            .filter(|(path, _)| !path.as_ref().is_some_and(|p| tab.excluded.contains(p)))
            .map(|(path, mut request)| {
                request.auth = self.project.effective_auth(path.as_deref(), &request.auth);
                let variables = self.project.variables(path.as_deref(), active);
                let name = if request.name.is_empty() {
                    "Untitled request".to_owned()
                } else {
                    request.name.clone()
                };
                let scripts = self
                    .project
                    .effective_scripts(path.as_deref(), &request.scripts);
                (
                    name,
                    Step {
                        request,
                        variables,
                        scripts,
                    },
                )
            })
            .unzip();
        let plan = RunPlan {
            steps,
            rows,
            options: tab.options(),
        };
        let total = plan.total();
        tab.begin(self.worker.start_run(ctx, plan), names, total);
    }

    fn status_bar(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| match &self.notice {
            Some(notice) => {
                let color = if notice.error {
                    ui.visuals().error_fg_color
                } else {
                    ui.visuals().text_color()
                };
                let label = ui.colored_label(color, &notice.message);
                if !notice.details.is_empty() {
                    label.on_hover_ui(|ui| {
                        for detail in &notice.details {
                            ui.label(format!("• {detail}"));
                        }
                    });
                    ui.weak("(hover for details)");
                }
                if ui.small_button("×").on_hover_text("Dismiss").clicked() {
                    self.notice = None;
                }
            }
            None => {
                let modified = self
                    .documents
                    .iter()
                    .filter(|doc| doc.is_modified())
                    .count();
                if modified > 0 {
                    ui.weak(format!("{modified} unsaved request(s)"));
                }
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let hint = format!(
                        "{} commands · {} shortcuts",
                        ui.ctx().format_shortcut(&palette::PALETTE),
                        ui.ctx().format_shortcut(&palette::SHORTCUTS)
                    );
                    if ui
                        .add(
                            egui::Label::new(egui::RichText::new(hint).weak())
                                .sense(egui::Sense::click()),
                        )
                        .clicked()
                    {
                        self.palette.open(Mode::Everything);
                    }
                });
            }
        });
    }

    fn dialogs(&mut self, ctx: &egui::Context) {
        if let Some(id) = self.closing {
            let title = self
                .documents
                .iter()
                .find(|doc| doc.id == id)
                .map(|doc| self.tab_title(doc))
                .unwrap_or_default();
            let mut choice = None;
            let modal = egui::Modal::new(egui::Id::unique("close-modified")).show(ctx, |ui| {
                ui.set_max_width(360.0);
                ui.heading("Unsaved changes");
                ui.label(format!(
                    "Save the changes to {}?",
                    title.trim_start_matches("● ")
                ));
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Save").clicked() {
                        choice = Some(Close::Save);
                    }
                    if ui.button("Discard").clicked() {
                        choice = Some(Close::Discard);
                    }
                    if ui.button("Cancel").clicked() {
                        choice = Some(Close::Cancel);
                    }
                });
            });
            if modal.should_close() {
                choice = Some(Close::Cancel);
            }
            match choice {
                Some(Close::Save) => {
                    self.save(id);
                    if !self
                        .documents
                        .iter()
                        .any(|doc| doc.id == id && doc.is_modified())
                    {
                        self.discard(id);
                    }
                    self.closing = None;
                }
                Some(Close::Discard) => {
                    self.discard(id);
                    self.closing = None;
                }
                Some(Close::Cancel) => self.closing = None,
                None => {}
            }
        }

        if let Some(path) = self.deleting.clone() {
            let workspace = &self.project.workspace;
            let (kind, name) = match workspace.folder(&path) {
                Some(folder) => ("folder", folder.settings.name.clone()),
                None => (
                    "request",
                    workspace
                        .find_request(&path)
                        .map(|entry| entry.request.name.clone())
                        .unwrap_or_default(),
                ),
            };
            let mut confirmed = None;
            let modal = egui::Modal::new(egui::Id::unique("confirm-delete")).show(ctx, |ui| {
                ui.set_max_width(360.0);
                ui.heading(format!("Delete {kind}?"));
                if kind == "folder" {
                    ui.label(format!(
                        "\"{name}\" and everything inside it will be deleted."
                    ));
                } else {
                    ui.label(format!("\"{name}\" will be deleted."));
                }
                ui.weak(path.display().to_string());
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("Delete").clicked() {
                        confirmed = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        confirmed = Some(false);
                    }
                });
            });
            if modal.should_close() {
                confirmed = Some(false);
            }
            if let Some(confirmed) = confirmed {
                self.deleting = None;
                if confirmed {
                    self.delete(&path);
                }
            }
        }
    }
}

#[derive(Clone, Copy)]
enum FileImport {
    Postman,
    OpenApi,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum SidebarTab {
    #[default]
    Collection,
    History,
}

struct Notice {
    message: String,
    details: Vec<String>,
    error: bool,
}

impl Notice {
    fn info(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            details: Vec::new(),
            error: false,
        }
    }

    fn error(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            details: Vec::new(),
            error: true,
        }
    }
}

enum Close {
    Save,
    Discard,
    Cancel,
}

fn collect_folders(folder: &cornu_storage::Folder, into: &mut Vec<(String, PathBuf)>) {
    for item in &folder.items {
        if let cornu_storage::Item::Folder(child) = item {
            let name = match child.settings.name.as_str() {
                "" => child
                    .path
                    .file_name()
                    .map_or(String::new(), |name| name.to_string_lossy().into_owned()),
                name => name.to_owned(),
            };
            into.push((name, child.path.clone()));
            collect_folders(child, into);
        }
    }
}

fn shortcuts_window(ctx: &egui::Context, open: &mut bool) {
    egui::Window::new("Keyboard shortcuts")
        .open(open)
        .collapsible(false)
        .resizable(false)
        .show(ctx, |ui| {
            egui::Grid::new("shortcuts")
                .num_columns(2)
                .spacing([24.0, 6.0])
                .striped(true)
                .show(ui, |ui| {
                    for (description, shortcuts) in palette::SHORTCUT_HELP {
                        ui.label(description);
                        let keys: Vec<String> = shortcuts
                            .iter()
                            .map(|shortcut| ctx.format_shortcut(shortcut))
                            .collect();
                        ui.monospace(if keys.is_empty() {
                            "—".to_owned()
                        } else {
                            keys.join("  or  ")
                        });
                        ui.end_row();
                    }
                });
        });
}

fn response_view(ui: &mut egui::Ui, state: &mut SendState) {
    match state {
        SendState::Idle => {
            ui.weak("Send a request to see the response (Ctrl+Enter).");
        }
        SendState::Sending {
            stream: Some(stream),
            stop,
            ..
        } => {
            let (head, events) = &mut **stream;
            ui.horizontal(|ui| {
                ui.spinner();
                if stop.is_some() {
                    ui.colored_label(Color32::from_rgb(80, 170, 90), "● Streaming");
                } else {
                    ui.label("Stopping…");
                }
                ui.separator();
                let status = format!("{} {}", head.status, head.reason().unwrap_or(""));
                ui.label(
                    egui::RichText::new(status)
                        .strong()
                        .color(status_color(head.status)),
                )
                .on_hover_ui(|ui| {
                    for (name, value) in &head.headers {
                        ui.monospace(format!("{name}: {value}"));
                    }
                });
                ui.separator();
                ui.weak(format!("first byte {}", format::duration(head.elapsed)));
            });
            ui.separator();
            events.show(ui);
        }
        SendState::Sending { started, .. } => {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(format!("Sending… {}", format::duration(started.elapsed())));
            });
            ui.ctx().request_repaint();
        }
        SendState::Failed(message) => {
            ui.colored_label(ui.visuals().error_fg_color, message);
        }
        SendState::Done(view) => view.show(ui),
    }
}

fn captured_menu(ui: &mut egui::Ui, captured: &mut Vec<(String, String)>) {
    if captured.is_empty() {
        return;
    }
    let mut clear = false;
    ui.menu_button(format!("⚡ {}", captured.len()), |ui| {
        ui.weak("Captured this session, over every saved variable");
        egui::Grid::new("captured-variables")
            .num_columns(2)
            .striped(true)
            .show(ui, |ui| {
                for (name, value) in captured.iter() {
                    ui.monospace(name);
                    ui.label(format::truncate(value, 60));
                    ui.end_row();
                }
            });
        if ui.button("Clear").clicked() {
            clear = true;
            ui.close();
        }
    })
    .response
    .on_hover_text("Captured variables");
    if clear {
        captured.clear();
    }
}

impl eframe::App for CornuApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        self.collect_completed();
        self.poll_token_flow(ui.ctx());
        self.handle_shortcuts(ui.ctx());

        egui::Panel::left("sidebar")
            .resizable(true)
            .default_size(260.0)
            .min_size(180.0)
            .show(ui, |ui| self.sidebar(ui));

        egui::Panel::top("tabs").show(ui, |ui| {
            ui.horizontal(|ui| {
                let client = &self.project.workspace.tree.settings.client;
                let mut selector_width = if self.project.captured.is_empty() {
                    300.0
                } else {
                    370.0
                };
                if client.insecure {
                    selector_width += 120.0;
                }
                let tabs_width = (ui.available_width() - selector_width).max(120.0);
                let height = ui.spacing().interact_size.y;
                ui.allocate_ui(egui::vec2(tabs_width, height), |ui| self.tab_bar(ui));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    self.environments.selector(ui, &self.project);
                    self.cookies.button(ui, self.worker.cookies());
                    self.client_settings
                        .warning(ui, &self.project.workspace.tree.settings.client);
                    captured_menu(ui, &mut self.project.captured);
                });
            });
        });

        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));

        egui::CentralPanel::default().show(ui, |ui| match self.active {
            Some(id) => self.document_view(ui, id),
            None => {
                ui.centered_and_justified(|ui| ui.weak("No request open"));
            }
        });

        if let Some(error) = self.environments.manager(ui.ctx(), &mut self.project) {
            self.notice = Some(Notice::error(error));
        }
        let on_disk = self.project.is_on_disk();
        self.cookies.show(ui.ctx(), self.worker.cookies(), on_disk);
        self.save_local_state();
        let current = self.project.workspace.tree.settings.client.clone();
        if let Some(options) = self
            .client_settings
            .show(ui.ctx(), &current, self.project.root())
        {
            let result = self.apply_client_options(options);
            self.client_settings.applied(result);
        }
        if let Some(config) = self.client_settings.take_check() {
            let pending =
                self.worker.run(
                    ui.ctx(),
                    |client| async move { client.iap_token(&config).await },
                );
            self.client_settings.start_check(pending);
        }
        self.dialogs(ui.ctx());
        if self.palette.is_open() {
            let entries = self.palette_entries();
            if let Some(command) = self.palette.show(ui.ctx(), &entries) {
                self.run_command(ui.ctx(), command);
            }
        }
        shortcuts_window(ui.ctx(), &mut self.shortcuts_open);
        if let Some(discovered) = self.spec_import.show(ui.ctx(), &self.worker) {
            self.import_collection(ui.ctx(), Ok(discovered.collection));
            if let Some(notice) = &mut self.notice
                && !notice.error
            {
                notice
                    .details
                    .insert(0, format!("Spec found at {}", discovered.url));
            }
        }
    }

    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        let root = self.project.root().map(|root| root.display().to_string());
        storage.set_string(WORKSPACE_KEY, root.unwrap_or_default());
    }
}

pub fn last_workspace(storage: Option<&dyn eframe::Storage>) -> Option<PathBuf> {
    storage
        .and_then(|storage| storage.get_string(WORKSPACE_KEY))
        .filter(|root| !root.is_empty())
        .map(PathBuf::from)
}

/// Taken before the URL field sees it, which would flatten the command onto one line.
fn take_curl_paste(events: &mut Vec<egui::Event>) -> Option<String> {
    let index = events.iter().position(
        |event| matches!(event, egui::Event::Paste(text) if cornu_import::curl::is_curl(text)),
    )?;
    match events.remove(index) {
        egui::Event::Paste(text) => Some(text),
        _ => None,
    }
}

fn import_postman_environment(file: &Path, project: &mut Project) -> Result<String, String> {
    let json = std::fs::read_to_string(file).map_err(|error| error.to_string())?;
    let environment =
        cornu_import::postman::parse_environment(&json).map_err(|error| error.to_string())?;
    let name = environment.name.clone();
    project
        .add_environment(environment)
        .map_err(|error| error.to_string())?;
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(app: &mut CornuApp, ctx: &egui::Context, key: egui::Key, shift: bool) {
        let modifiers = egui::Modifiers {
            shift,
            ..egui::Modifiers::COMMAND
        };
        let input = egui::RawInput {
            events: vec![egui::Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers,
            }],
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| app.handle_shortcuts(ui.ctx()));
        output.textures_delta.clear();
    }

    #[test]
    fn shortcuts_drive_tabs_and_open_the_palette() {
        let ctx = egui::Context::default();
        let mut app = CornuApp::new(Worker::new().unwrap(), None);
        assert_eq!(app.open_tabs.len(), 1);
        let first = app.active;

        press(&mut app, &ctx, egui::Key::N, false);
        assert_eq!(app.open_tabs.len(), 2);
        let second = app.active;
        assert_ne!(first, second);

        press(&mut app, &ctx, egui::Key::PageUp, false);
        assert_eq!(app.active, first);
        press(&mut app, &ctx, egui::Key::Tab, false);
        assert_eq!(app.active, second);
        press(&mut app, &ctx, egui::Key::Tab, true);
        assert_eq!(app.active, first);

        press(&mut app, &ctx, egui::Key::W, false);
        assert_eq!(app.open_tabs.len(), 1);
        assert_eq!(app.active, second);

        press(&mut app, &ctx, egui::Key::E, false);
        assert!(app.palette.is_open());
        press(&mut app, &ctx, egui::Key::N, false);
        assert_eq!(
            app.open_tabs.len(),
            1,
            "shortcuts wait while the palette is open"
        );
    }

    #[test]
    fn the_palette_lists_requests_folders_and_environments() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = CornuApp::new(Worker::new().unwrap(), None);
        app.switch_workspace(Project::create(dir.path()));
        let folder = app
            .project
            .workspace
            .new_folder_path(Path::new(""), "Users");
        std::fs::create_dir_all(dir.path().join(&folder)).unwrap();
        let path = app
            .project
            .workspace
            .new_request_path(&folder, "List users");
        app.project
            .workspace
            .save_request(&cornu_storage::RequestEntry {
                path: path.clone(),
                request: Request::new(Method::Get, "{{base}}/users").with_name("List users"),
            })
            .unwrap();
        app.project
            .add_environment(cornu_core::Environment::new("dev"))
            .unwrap();
        app.switch_workspace(Project::open(dir.path()));

        let entries = app.palette_entries();
        let find = |label: &str| entries.iter().find(|entry| entry.label == label);
        let request = find("List users").unwrap();
        assert_eq!(request.detail, "GET users/list-users");
        assert_eq!(request.command, Command::OpenRequest(path.clone()));
        assert!(find("Folder: users").is_some());
        assert!(find("Close workspace").is_some());

        let ctx = egui::Context::default();
        let environment = find("Environment: dev").unwrap().command.clone();
        app.run_command(&ctx, environment);
        assert_eq!(app.environments.active, Some(0));
        app.active = None;
        assert!(
            !app.palette_entries()
                .iter()
                .any(|entry| entry.command == Command::Send)
        );
        app.run_command(&ctx, Command::OpenRequest(path));
        assert!(
            app.palette_entries()
                .iter()
                .any(|entry| entry.command == Command::Send)
        );
        app.run_command(&ctx, Command::Send);
        assert_eq!(app.request_command, Some(Command::Send));
    }

    #[test]
    fn postman_environment_imports_into_scratch_project() {
        let mut project = Project::scratch();
        let file = Path::new(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../cornu-import/tests/fixtures/postman-environment.json"
        ));
        assert_eq!(
            import_postman_environment(file, &mut project).unwrap(),
            "Pet Store Dev"
        );
        let environment = project.environment(Some(0)).unwrap();
        assert!(environment.variables.iter().any(|kv| kv.secret));

        let error = import_postman_environment(Path::new("missing.json"), &mut project);
        assert!(error.is_err());
        assert_eq!(project.workspace.environments.len(), 1);
    }

    #[test]
    fn only_curl_pastes_are_taken() {
        let command = "curl https://example.com \\\n  -H 'A: 1'".to_owned();
        let mut events = vec![
            egui::Event::Paste("https://plain.example".into()),
            egui::Event::Paste(command.clone()),
            egui::Event::Text("x".into()),
        ];
        assert_eq!(take_curl_paste(&mut events), Some(command));
        assert_eq!(events.len(), 2);
        assert_eq!(take_curl_paste(&mut events), None);
    }

    #[test]
    fn folder_runs_send_every_request_with_list_values_and_folder_auth() {
        use wiremock::matchers::{header, method, path_regex};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let server = runtime.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("GET"))
                .and(path_regex("^/users/(7|8)$"))
                .and(header("authorization", "Bearer folder-token"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
            Mock::given(method("DELETE"))
                .and(header("authorization", "Bearer folder-token"))
                .respond_with(ResponseTemplate::new(204))
                .mount(&server)
                .await;
            server
        });

        let dir = tempfile::tempdir().unwrap();
        let mut workspace = cornu_storage::Workspace::init(dir.path(), "Demo").unwrap();
        let folder = workspace.create_folder(Path::new(""), "Users").unwrap();
        let mut settings = workspace.folder(&folder).unwrap().settings.clone();
        settings.auth = cornu_core::Auth::Bearer {
            token: "{{token}}".into(),
        };
        settings.variables = vec![
            cornu_core::KeyValue::new("token", "folder-token"),
            cornu_core::KeyValue::new("base", server.uri()),
        ];
        workspace.update_folder(&folder, settings).unwrap();
        for (method, name) in [(Method::Get, "Get user"), (Method::Delete, "Delete user")] {
            let request = Request::new(method, "{{base}}/users/{{id}}").with_name(name);
            workspace.create_request(&folder, request).unwrap();
        }

        let mut app = CornuApp::new(Worker::new().unwrap(), Some(dir.path().to_owned()));
        app.apply(&egui::Context::default(), TreeAction::Run(folder.clone()));
        let id = app.active.unwrap();
        fn runner(app: &mut CornuApp, id: DocId) -> &mut RunnerTab {
            let doc = app.documents.iter_mut().find(|doc| doc.id == id).unwrap();
            match &mut doc.content {
                Content::Runner(tab) => tab,
                _ => panic!("not a runner"),
            }
        }
        let list = cornu_core::runner::data::ValueList::new("id", "7\n8");
        runner(&mut app, id).use_lists(vec![list]);
        app.start_runner(&egui::Context::default(), id);

        let started = std::time::Instant::now();
        let runner = runner(&mut app, id);
        while runner.is_running() && started.elapsed() < std::time::Duration::from_secs(5) {
            runner.poll();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        let rows: Vec<_> = runner
            .rows()
            .iter()
            .map(|row| {
                let status = row.outcome.as_ref().map(|r| r.status).unwrap_or(0);
                (
                    row.name.as_str(),
                    row.url.trim_start_matches(&server.uri()),
                    status,
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("Get user", "/users/7", 200),
                ("Delete user", "/users/7", 204),
                ("Get user", "/users/8", 200),
                ("Delete user", "/users/8", 204),
            ]
        );
        assert_eq!(
            app.tab_title(app.documents.iter().find(|d| d.id == id).unwrap()),
            "▶ Users"
        );
    }

    #[test]
    fn event_streams_show_live_and_stop_into_a_response() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let url = runtime.block_on(async {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/events", listener.local_addr().unwrap());
            tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let _ = stream.read(&mut [0; 1024]).await;
                let event = "data: {\"n\":1}\n\n";
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{event}\r\n",
                    event.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                // Never ends on its own.
                let _ = stream.read(&mut [0; 1024]).await;
            });
            url
        });

        let mut app = CornuApp::new(Worker::new().unwrap(), None);
        let request = Request::new(Method::Get, url);
        app.open_draft(request.clone());
        let id = app.active.unwrap();
        let ctx = egui::Context::default();
        let handle = app
            .worker
            .send(&ctx, id, request.clone(), Default::default(), Vec::new());
        fn doc(app: &mut CornuApp) -> &mut RequestDoc {
            let id = app.active.unwrap();
            let doc = app.documents.iter_mut().find(|doc| doc.id == id).unwrap();
            let Content::Request(doc) = &mut doc.content else {
                panic!("not a request")
            };
            doc
        }
        doc(&mut app).state = SendState::Sending {
            abort: handle.abort,
            stop: Some(handle.stop),
            started: Instant::now(),
            sent: Box::new(request),
            timestamp: 0,
            stream: None,
        };
        let wait = |app: &mut CornuApp, done: &dyn Fn(&SendState) -> bool| {
            let started = Instant::now();
            while !done(&doc(app).state) {
                assert!(started.elapsed().as_secs() < 5, "timed out");
                app.collect_completed();
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
        };
        let render = |app: &mut CornuApp| {
            let mut output = ctx.run_ui(Default::default(), |ui| app.request_view(ui, id));
            output.textures_delta.clear();
            format!("{:?}", output.shapes)
        };

        wait(
            &mut app,
            &|state| matches!(state, SendState::Sending { stream: Some(stream), .. } if stream.1.len() == 1),
        );
        let shapes = render(&mut app);
        for expected in ["Streaming", "200 OK", "Stop", "1 event", "\\\"n\\\": 1"] {
            assert!(shapes.contains(expected), "{expected} in {shapes}");
        }

        if let SendState::Sending { stop, .. } = &mut doc(&mut app).state {
            stop.take().unwrap().send(()).unwrap();
        }
        wait(&mut app, &|state| matches!(state, SendState::Done(_)));
        let shapes = render(&mut app);
        assert!(
            shapes.contains("Events (1)") && shapes.contains("Send"),
            "{shapes}"
        );
        let history = app.project.history.entries();
        assert!(matches!(
            history.last().map(|entry| &entry.outcome),
            Some(Outcome::Response { status: 200, .. })
        ));
    }

    #[test]
    fn sent_requests_capture_values_into_session_variables() {
        use cornu_core::{Assertion, Capture};
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let server = runtime.block_on(async {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_json(serde_json::json!({"access_token": "fresh"})),
                )
                .mount(&server)
                .await;
            server
        });

        let mut app = CornuApp::new(Worker::new().unwrap(), None);
        let request = Request::new(Method::Post, format!("{}/login", server.uri()))
            .with_capture(Capture::body("token", "$.access_token"))
            .with_capture(Capture::header("session", "X-Session"))
            .with_assertion(Assertion::status(200))
            .with_assertion(Assertion::body(
                "$.access_token",
                cornu_core::Operator::Equals,
                "stale",
            ));
        app.open_draft(request.clone());
        let id = app.active.unwrap();
        let ctx = egui::Context::default();
        let handle = app
            .worker
            .send(&ctx, id, request.clone(), Default::default(), Vec::new());
        let doc = app.documents.iter_mut().find(|doc| doc.id == id).unwrap();
        let Content::Request(doc) = &mut doc.content else {
            panic!("not a request")
        };
        doc.state = SendState::Sending {
            abort: handle.abort,
            stop: Some(handle.stop),
            started: Instant::now(),
            sent: Box::new(request),
            timestamp: 0,
            stream: None,
        };

        let started = Instant::now();
        while app.project.captured.is_empty() && started.elapsed().as_secs() < 5 {
            app.collect_completed();
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(app.project.captured, [("token".into(), "fresh".into())]);
        assert_eq!(
            app.project.variables(None, None).get("token"),
            Some("fresh")
        );

        let mut output = ctx.run_ui(Default::default(), |ui| app.request_view(ui, id));
        output.textures_delta.clear();
        let shapes = format!("{:?}", output.shapes);
        assert!(shapes.contains("Captured token = fresh"), "{shapes}");
        assert!(shapes.contains("Could not capture session"), "{shapes}");
        assert!(shapes.contains("Tests: 1/2 passed"), "{shapes}");
        assert!(shapes.contains("got fresh"), "{shapes}");
    }

    #[test]
    fn workspace_cookies_are_saved_and_restored() {
        use wiremock::matchers::{header, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let server = runtime.block_on(async {
            let server = MockServer::start().await;
            Mock::given(path("/login"))
                .respond_with(ResponseTemplate::new(204).insert_header("Set-Cookie", "sid=42"))
                .mount(&server)
                .await;
            Mock::given(path("/me"))
                .and(header("cookie", "sid=42"))
                .respond_with(ResponseTemplate::new(200))
                .mount(&server)
                .await;
            server
        });
        let dir = tempfile::tempdir().unwrap();
        cornu_storage::Workspace::init(dir.path(), "Demo").unwrap();
        let ctx = egui::Context::default();
        let send = |app: &CornuApp, url: String| {
            let rx = app.worker.run(&ctx, move |client| async move {
                client
                    .send(&Request::new(Method::Get, url))
                    .await
                    .unwrap()
                    .status
            });
            rx.recv_timeout(std::time::Duration::from_secs(5)).unwrap()
        };

        let mut app = CornuApp::new(Worker::new().unwrap(), Some(dir.path().to_owned()));
        assert_eq!(send(&app, format!("{}/login", server.uri())), 204);
        app.save_local_state();
        assert!(cornu_storage::cookies_path(dir.path()).exists());

        let app = CornuApp::new(Worker::new().unwrap(), Some(dir.path().to_owned()));
        assert_eq!(app.worker.cookies().list()[0].name, "sid");
        assert_eq!(send(&app, format!("{}/me", server.uri())), 200);

        let mut app = app;
        app.close_workspace();
        assert!(
            app.worker.cookies().list().is_empty(),
            "scratch starts empty"
        );
    }

    #[test]
    fn oauth2_tokens_are_fetched_saved_and_restored() {
        use wiremock::matchers::{header, method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let server =
            runtime.block_on(async {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .and(path("/token"))
                    .respond_with(ResponseTemplate::new(200).set_body_json(
                        serde_json::json!({"access_token": "t1", "expires_in": 3600}),
                    ))
                    .expect(1)
                    .mount(&server)
                    .await;
                Mock::given(path("/api"))
                    .and(header("authorization", "Bearer t1"))
                    .respond_with(ResponseTemplate::new(200))
                    .mount(&server)
                    .await;
                server
            });
        let dir = tempfile::tempdir().unwrap();
        cornu_storage::Workspace::init(dir.path(), "Demo").unwrap();
        let ctx = egui::Context::default();
        let config = OAuth2 {
            token_url: format!("{}/token", server.uri()),
            client_id: "app".into(),
            ..Default::default()
        };
        let auth = Auth::OAuth2(config.clone());

        let mut app = CornuApp::new(Worker::new().unwrap(), Some(dir.path().to_owned()));
        app.token_action(&ctx, TokenAction::Get, config.clone());
        let panel = TokenPanel::new(
            &auth,
            &cornu_core::Variables::new(),
            app.worker.tokens(),
            app.oauth.as_ref(),
        );
        assert!(panel.pending);
        for _ in 0..100 {
            app.poll_token_flow(&ctx);
            if app.oauth.is_none() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(20));
        }
        assert_eq!(
            app.notice.as_ref().unwrap().message,
            "OAuth2 token received"
        );
        app.save_local_state();
        assert!(cornu_storage::tokens_path(dir.path()).exists());

        let mut app = CornuApp::new(Worker::new().unwrap(), Some(dir.path().to_owned()));
        assert_eq!(app.worker.tokens().get(&config).unwrap().access_token, "t1");
        let url = format!("{}/api", server.uri());
        let status = app
            .worker
            .run(&ctx, move |client| async move {
                let request = Request::new(Method::Get, url).with_auth(auth);
                client.send(&request).await.unwrap().status
            })
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_eq!(
            status, 200,
            "the restored token is used, no new one is requested"
        );

        app.close_workspace();
        assert!(
            app.worker.tokens().is_empty(),
            "scratch starts without tokens"
        );
    }

    #[test]
    fn client_options_are_applied_saved_and_restored() {
        use wiremock::matchers::path;
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let runtime = tokio::runtime::Runtime::new().unwrap();
        let proxy = runtime.block_on(async {
            let server = MockServer::start().await;
            Mock::given(path("/hello"))
                .respond_with(ResponseTemplate::new(200).set_body_string("via proxy"))
                .mount(&server)
                .await;
            server
        });
        let dir = tempfile::tempdir().unwrap();
        cornu_storage::Workspace::init(dir.path(), "Demo").unwrap();
        let ctx = egui::Context::default();
        let get = |app: &CornuApp| {
            app.worker
                .run(&ctx, |client| async move {
                    let request = Request::new(Method::Get, "http://api.example.invalid/hello");
                    client.send(&request).await.map(|r| r.text().into_owned())
                })
                .recv_timeout(std::time::Duration::from_secs(10))
                .unwrap()
        };
        let options = ClientOptions {
            proxy: cornu_core::ProxyMode::Custom {
                url: proxy.uri(),
                no_proxy: String::new(),
            },
            ..Default::default()
        };

        let mut app = CornuApp::new(Worker::new().unwrap(), Some(dir.path().to_owned()));
        app.apply_client_options(options.clone()).unwrap();
        assert_eq!(get(&app).unwrap(), "via proxy");
        let config = std::fs::read_to_string(dir.path().join(cornu_storage::CONFIG_FILE)).unwrap();
        assert!(config.contains("[client.proxy]"), "{config}");

        let broken = ClientOptions {
            ca_certificate: Some("missing.pem".into()),
            ..Default::default()
        };
        let error = app.apply_client_options(broken).unwrap_err();
        assert!(error.contains("missing.pem"), "{error}");
        assert_eq!(app.project.workspace.tree.settings.client, options);
        assert_eq!(
            get(&app).unwrap(),
            "via proxy",
            "the working client is kept"
        );

        let mut app = CornuApp::new(Worker::new().unwrap(), Some(dir.path().to_owned()));
        assert_eq!(
            get(&app).unwrap(),
            "via proxy",
            "restored with the workspace"
        );
        app.close_workspace();
        assert!(get(&app).is_err(), "scratch goes back to the defaults");
    }
}
