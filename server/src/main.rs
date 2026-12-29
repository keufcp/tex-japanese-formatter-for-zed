mod config;
mod format;

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, PoisonError};

use config::FormatterConfig;
use format::FormatOptions;
use tokio::sync::RwLock;
use tower_lsp::jsonrpc::{Error, ErrorCode, Result};
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer, LspService, Server};

#[derive(Debug, Clone, Default)]
struct DocumentState {
    text: String,
    language_id: Option<String>,
}

#[derive(Debug)]
struct Backend {
    client: Client,
    config: RwLock<FormatterConfig>,
    documents: RwLock<HashMap<Url, DocumentState>>,
    parsing: Parsing,
}

/// `RequestFailed` of LSP 3.17, which tower-lsp 0.20 does not define.
const REQUEST_FAILED: ErrorCode = ErrorCode::ServerError(-32803);

/// The documents being formatted. A parse cannot be stopped, and it runs to
/// the end even if its request is cancelled, so a document stays here until
/// its parse ends.
type Parsing = Arc<Mutex<HashSet<Url>>>;

/// Keeps a document in `Parsing` until it is dropped.
struct ParsingGuard {
    parsing: Parsing,
    uri: Url,
}

impl ParsingGuard {
    /// Returns `None` if the document is already being formatted.
    fn new(parsing: &Parsing, uri: &Url) -> Option<Self> {
        let mut documents = parsing.lock().unwrap_or_else(PoisonError::into_inner);
        documents.insert(uri.clone()).then(|| Self {
            parsing: Arc::clone(parsing),
            uri: uri.clone(),
        })
    }
}

impl Drop for ParsingGuard {
    fn drop(&mut self) {
        let mut documents = self.parsing.lock().unwrap_or_else(PoisonError::into_inner);
        documents.remove(&self.uri);
    }
}

impl Backend {
    async fn update_config(&self, value: serde_json::Value) {
        match FormatterConfig::from_value(&value) {
            Ok(Some(parsed)) => *self.config.write().await = parsed,
            Ok(None) => {}
            Err(error) => {
                self.client
                    .log_message(
                        MessageType::WARNING,
                        format!("ignored invalid settings: {error}"),
                    )
                    .await;
            }
        }
        // Also when no key is known, e.g. only a misspelled one.
        let unknown = FormatterConfig::unknown_keys(&value);
        if !unknown.is_empty() {
            self.client
                .log_message(
                    MessageType::WARNING,
                    format!("ignored unknown settings: {}", unknown.join(", ")),
                )
                .await;
        }
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for Backend {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        if let Some(init_options) = params.initialization_options {
            self.update_config(init_options).await;
        }

        let capabilities = ServerCapabilities {
            text_document_sync: Some(TextDocumentSyncCapability::Kind(TextDocumentSyncKind::FULL)),
            document_formatting_provider: Some(OneOf::Left(true)),

            ..ServerCapabilities::default()
        };

        Ok(InitializeResult {
            capabilities,
            server_info: Some(ServerInfo {
                name: "tex-japanese-formatter-lsp".to_string(),
                version: Some(env!("CARGO_PKG_VERSION").to_string()),
            }),
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        self.client
            .log_message(MessageType::INFO, "tex-japanese-formatter-lsp initialized")
            .await;
    }

    async fn shutdown(&self) -> Result<()> {
        Ok(())
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        self.update_config(params.settings).await;
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let document = params.text_document;
        let mut documents = self.documents.write().await;
        documents.insert(
            document.uri,
            DocumentState {
                text: document.text,
                language_id: Some(document.language_id),
            },
        );
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let mut documents = self.documents.write().await;
        let entry = documents.entry(params.text_document.uri).or_default();
        if let Some(change) = params.content_changes.last() {
            entry.text = change.text.clone();
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let mut documents = self.documents.write().await;
        documents.remove(&params.text_document.uri);
    }

    async fn formatting(&self, params: DocumentFormattingParams) -> Result<Option<Vec<TextEdit>>> {
        let config = self.config.read().await.clone();
        if !config.enabled || !config.format_on_save {
            return Ok(Some(Vec::new()));
        }

        let documents = self.documents.read().await;
        let Some(doc) = documents.get(&params.text_document.uri) else {
            return Ok(Some(Vec::new()));
        };
        let Some(language_id) = doc.language_id.as_deref() else {
            return Ok(Some(Vec::new()));
        };
        if !config
            .target_languages
            .iter()
            .any(|lang| lang == language_id)
        {
            return Ok(Some(Vec::new()));
        }

        let language_id = language_id.to_string();
        let text: Arc<str> = doc.text.as_str().into();
        // Release the lock before parsing, so that document updates are not
        // blocked meanwhile.
        drop(documents);

        // Parsing a large Markdown document can take seconds. Without this
        // check, each save would start another parse while earlier ones still
        // run, and requests waiting for them would fill the few slots in
        // which tower-lsp handles messages (4 by default). A skipped request
        // fails rather than returning no edits, so that the client can tell
        // that the document was not formatted.
        let uri = &params.text_document.uri;
        let Some(guard) = ParsingGuard::new(&self.parsing, uri) else {
            return Err(Error {
                code: REQUEST_FAILED,
                message: format!(
                    "{uri}: skipped formatting, still formatting it for an earlier request"
                )
                .into(),
                data: None,
            });
        };
        // The parse runs off the async runtime, so that the server keeps
        // handling other messages.
        let parsed = Arc::clone(&text);
        let result = tokio::task::spawn_blocking(move || {
            let _guard = guard;
            let text = parsed;
            let options = FormatOptions {
                frontmatter_exclude_keys: &config.frontmatter_exclude_keys,
            };
            format::convertible_ranges(&language_id, &text, &options).map(|conversion| {
                (
                    format::text_edits(&text, &conversion.ranges),
                    conversion.warnings,
                )
            })
        })
        .await
        .unwrap_or_else(|error| Err(format!("formatting failed: {error}")));

        // The edits are for the text when the request arrived. The client may
        // apply them to the current text, where they would replace other
        // characters. The text is compared rather than the version, which may
        // start again from the same number when the document is closed and
        // opened again.
        let documents = self.documents.read().await;
        if documents.get(uri).map(|doc| doc.text.as_str()) != Some(&*text) {
            return Err(Error {
                code: ErrorCode::ContentModified,
                message: format!("{uri}: skipped formatting, the document changed meanwhile")
                    .into(),
                data: None,
            });
        }
        drop(documents);

        match result {
            Ok((edits, warnings)) => {
                for warning in warnings {
                    self.client
                        .log_message(
                            MessageType::WARNING,
                            format!("{}: {warning}", params.text_document.uri),
                        )
                        .await;
                }
                Ok(Some(edits))
            }
            Err(message) => {
                self.client
                    .log_message(
                        MessageType::WARNING,
                        format!(
                            "{}: skipped formatting, {message}",
                            params.text_document.uri
                        ),
                    )
                    .await;
                Ok(Some(Vec::new()))
            }
        }
    }
}

fn main() {
    let runtime = tokio::runtime::Runtime::new().expect("failed to start the async runtime");
    runtime.block_on(serve());
    // Dropping the runtime would wait for the parses still running, which
    // cannot be stopped and may take minutes, so the server would not exit
    // until they end.
    runtime.shutdown_background();
}

async fn serve() {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();

    let (service, socket) = LspService::new(|client| Backend {
        client,
        config: RwLock::new(FormatterConfig::default()),
        documents: RwLock::new(HashMap::new()),
        parsing: Parsing::default(),
    });

    Server::new(stdin, stdout, socket).serve(service).await;
}
