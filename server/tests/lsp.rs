//! End-to-end tests that drive the language server binary over stdio.

use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long to wait for a message from the server. A server that stops
/// responding makes the test fail instead of hanging.
const RECEIVE_TIMEOUT: Duration = Duration::from_secs(30);

struct Client {
    child: Child,
    /// `None` once the input is closed.
    stdin: Option<ChildStdin>,
    messages: Receiver<Value>,
    next_id: u64,
    /// Messages from the server other than responses to our requests.
    notifications: Vec<Value>,
}

impl Client {
    fn start(initialization_options: Value) -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_tex-japanese-formatter-lsp"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("failed to start server");
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        // Reads on another thread, so that waiting for a message can time out.
        let (sender, messages) = mpsc::channel();
        std::thread::spawn(move || {
            let mut stdout = stdout;
            while let Some(message) = read_message(&mut stdout) {
                if sender.send(message).is_err() {
                    break;
                }
            }
        });
        let mut client = Self {
            child,
            stdin: Some(stdin),
            messages,
            next_id: 1,
            notifications: Vec::new(),
        };

        client.request(
            "initialize",
            json!({
                "processId": null,
                "rootUri": null,
                "capabilities": {},
                "initializationOptions": initialization_options,
            }),
        );
        client.notify("initialized", json!({}));
        client
    }

    fn send(&mut self, message: Value) {
        let body = message.to_string();
        let stdin = self.stdin.as_mut().expect("the input is closed");
        write!(stdin, "Content-Length: {}\r\n\r\n{}", body.len(), body).unwrap();
        stdin.flush().unwrap();
    }

    /// Stops the server as a client does: `shutdown`, `exit`, and then
    /// closing the input.
    fn stop(&mut self) {
        let shutdown = self.send_request("shutdown", json!(null));
        while self.next_reply()["id"] != json!(shutdown) {}
        self.notify("exit", json!(null));
        self.stdin = None;
    }

    fn receive(&mut self) -> Value {
        match self.messages.recv_timeout(RECEIVE_TIMEOUT) {
            Ok(message) => message,
            Err(RecvTimeoutError::Timeout) => {
                panic!("the server did not respond within {RECEIVE_TIMEOUT:?}")
            }
            Err(RecvTimeoutError::Disconnected) => panic!("the server closed its output"),
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        self.send(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    fn request(&mut self, method: &str, params: Value) -> Value {
        let id = self.send_request(method, params);
        loop {
            let response = self.next_response();
            if response["id"] == json!(id) {
                return response["result"].clone();
            }
        }
    }

    /// Sends a request without waiting for the response, and returns its id.
    fn send_request(&mut self, method: &str, params: Value) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.send(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        id
    }

    /// Waits for the next successful response to one of our requests.
    fn next_response(&mut self) -> Value {
        let message = self.next_reply();
        assert!(message.get("error").is_none(), "error: {message}");
        message
    }

    /// Waits for the next response to one of our requests, which may be an
    /// error.
    fn next_reply(&mut self) -> Value {
        loop {
            let message = self.receive();
            if message.get("id").is_some() && message.get("method").is_none() {
                return message;
            }
            self.notifications.push(message);
        }
    }

    /// Waits for a `window/logMessage` warning and returns its message.
    /// Server messages are not ordered with responses, so this sends cheap
    /// requests until the warning arrives, and gives up after a while.
    fn expect_warning(&mut self) -> String {
        for _ in 0..100 {
            let mut warnings = self.take_warnings();
            if !warnings.is_empty() {
                assert_eq!(warnings.len(), 1, "{warnings:?}");
                return warnings.remove(0);
            }
            self.format("file:///unknown.tex");
        }
        panic!("no warning was logged");
    }

    /// Removes and returns the `window/logMessage` warnings received so far.
    /// Messages arrive while waiting for responses to requests.
    fn take_warnings(&mut self) -> Vec<String> {
        let (warnings, rest) = std::mem::take(&mut self.notifications)
            .into_iter()
            .partition(|message: &Value| {
                message["method"] == "window/logMessage" && message["params"]["type"] == 2
            });
        self.notifications = rest;
        warnings
            .iter()
            .map(|message| message["params"]["message"].as_str().unwrap().to_string())
            .collect()
    }

    fn open(&mut self, uri: &str, language_id: &str, text: &str) {
        self.notify(
            "textDocument/didOpen",
            json!({
                "textDocument": { "uri": uri, "languageId": language_id, "version": 1, "text": text }
            }),
        );
    }

    fn change(&mut self, uri: &str, version: i32, text: &str) {
        self.notify(
            "textDocument/didChange",
            json!({
                "textDocument": { "uri": uri, "version": version },
                "contentChanges": [{ "text": text }]
            }),
        );
    }

    fn format(&mut self, uri: &str) -> Vec<Value> {
        let result = self.request("textDocument/formatting", formatting_params(uri));
        result.as_array().cloned().unwrap_or_default()
    }
}

fn formatting_params(uri: &str) -> Value {
    json!({
        "textDocument": { "uri": uri },
        "options": { "tabSize": 4, "insertSpaces": true }
    })
}

/// Reads one LSP message, or returns `None` when the output is closed.
fn read_message(stdout: &mut BufReader<ChildStdout>) -> Option<Value> {
    let mut length = None;
    loop {
        let mut line = String::new();
        if stdout.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end();
        if line.is_empty() {
            break;
        }
        if let Some(value) = line.strip_prefix("Content-Length: ") {
            length = Some(value.parse().unwrap());
        }
    }
    let mut body = vec![0; length?];
    stdout.read_exact(&mut body).ok()?;
    Some(serde_json::from_slice(&body).unwrap())
}

impl Drop for Client {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}

/// Applies LSP edits (UTF-16 positions, lines separated by `\n`).
/// Runs in linear time so that it also works for very long documents.
fn apply(text: &str, edits: &[Value]) -> String {
    let line_starts: Vec<usize> = std::iter::once(0)
        .chain(text.match_indices('\n').map(|(index, _)| index + 1))
        .collect();
    let offset = |position: &Value| -> usize {
        let line = position["line"].as_u64().unwrap() as usize;
        let character = position["character"].as_u64().unwrap() as usize;
        let start = line_starts[line];
        let mut units = 0;
        for (index, c) in text[start..].char_indices() {
            if units == character || c == '\n' {
                return start + index;
            }
            units += c.len_utf16();
        }
        text.len()
    };

    let mut spans: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|edit| {
            let range = &edit["range"];
            (
                offset(&range["start"]),
                offset(&range["end"]),
                edit["newText"].as_str().unwrap(),
            )
        })
        .collect();
    spans.sort_by_key(|span| span.0);

    let mut output = String::with_capacity(text.len());
    let mut cursor = 0;
    for (start, end, new_text) in spans {
        assert!(start >= cursor, "edits overlap");
        output.push_str(&text[cursor..start]);
        output.push_str(new_text);
        cursor = end;
    }
    output.push_str(&text[cursor..]);
    output
}

const MDX: &str = "---\ntitle: 研究、概要。\nslug: 研究、概要\n---\n\nimport { Note } from './note、.js'\n\n# 見出し、です。\n\n<Note title=\"注意、\">\n  中身、`コード、`です。\n</Note>\n\n```js\nconst s = '、。'\n```\n";
const MDX_FORMATTED: &str = "---\ntitle: 研究，概要．\nslug: 研究、概要\n---\n\nimport { Note } from './note、.js'\n\n# 見出し，です．\n\n<Note title=\"注意、\">\n  中身，`コード、`です．\n</Note>\n\n```js\nconst s = '、。'\n```\n";

#[test]
fn formats_mdx_document() {
    let mut client = Client::start(json!({
        "targetLanguages": ["mdx"],
        "frontmatterExcludeKeys": ["slug"]
    }));
    client.open("file:///doc.mdx", "mdx", MDX);
    let edits = client.format("file:///doc.mdx");
    assert_eq!(apply(MDX, &edits), MDX_FORMATTED);

    // Formatting the result again is a no-op.
    client.change("file:///doc.mdx", 2, MDX_FORMATTED);
    assert!(client.format("file:///doc.mdx").is_empty());
}

#[test]
fn default_targets_only_latex() {
    let mut client = Client::start(json!({}));
    client.open("file:///doc.mdx", "mdx", "本文、です。\n");
    assert!(client.format("file:///doc.mdx").is_empty());

    let tex = "\\section{節}\n本文、です。\n";
    client.open("file:///doc.tex", "latex", tex);
    let edits = client.format("file:///doc.tex");
    assert_eq!(apply(tex, &edits), "\\section{節}\n本文，です．\n");
}

#[test]
fn configuration_changes_are_applied() {
    let mut client = Client::start(json!({ "targetLanguages": ["markdown"] }));
    let text = "本文、です。\n";
    client.open("file:///doc.md", "markdown", text);
    assert_eq!(client.format("file:///doc.md").len(), 2);

    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "enabled": false, "targetLanguages": ["markdown"] } }),
    );
    assert!(client.format("file:///doc.md").is_empty());

    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "targetLanguages": ["markdown"] } }),
    );
    assert_eq!(client.format("file:///doc.md").len(), 2);
}

#[test]
fn empty_configuration_keeps_current_settings() {
    let mut client = Client::start(json!({ "targetLanguages": ["mdx"] }));
    client.open("file:///doc.mdx", "mdx", "本文、です。\n");

    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": {} }),
    );
    // MDX is still a target; the empty object did not reset to LaTeX only.
    assert_eq!(client.format("file:///doc.mdx").len(), 2);
}

#[test]
fn invalid_settings_are_reported() {
    // `frontmatterExcludeKeys` must be an array.
    let mut client = Client::start(json!({
        "targetLanguages": ["markdown"],
        "frontmatterExcludeKeys": "slug"
    }));
    // The settings were ignored, so only LaTeX is a target.
    client.open("file:///doc.md", "markdown", "本文、です。\n");
    assert!(client.format("file:///doc.md").is_empty());
    assert!(client.expect_warning().contains("ignored invalid settings"));

    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "targetLanguages": ["markdown"] } }),
    );
    assert_eq!(client.format("file:///doc.md").len(), 2);
    assert!(client.take_warnings().is_empty());

    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "enabled": "no", "targetLanguages": ["markdown"] } }),
    );
    // The current settings are kept.
    assert_eq!(client.format("file:///doc.md").len(), 2);
    assert!(client.expect_warning().contains("ignored invalid settings"));
}

#[test]
fn unknown_settings_are_reported() {
    // A misspelled key next to the defaults that the extension adds.
    let mut client = Client::start(json!({
        "enabled": true,
        "formatOnSave": true,
        "targetLanguage": ["markdown"],
        "targetLanguages": ["latex"],
        "frontmatterExcludeKeys": []
    }));
    // The known keys are applied: Markdown is not a target.
    client.open("file:///doc.md", "markdown", "本文、です。\n");
    assert!(client.format("file:///doc.md").is_empty());
    let warning = client.expect_warning();
    assert!(
        warning.contains("ignored unknown settings: targetLanguage"),
        "{warning}"
    );

    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "targetLanguages": ["markdown"], "enable": false } }),
    );
    assert_eq!(client.format("file:///doc.md").len(), 2);
    let warning = client.expect_warning();
    assert!(
        warning.contains("ignored unknown settings: enable"),
        "{warning}"
    );
}

#[test]
fn settings_with_only_unknown_keys_are_reported() {
    // A client other than Zed sends a misspelled key only.
    let mut client = Client::start(json!({ "targetLanguage": ["markdown"] }));
    // The value is ignored, so only LaTeX is a target.
    client.open("file:///doc.md", "markdown", "本文、です。\n");
    assert!(client.format("file:///doc.md").is_empty());
    let warning = client.expect_warning();
    assert!(
        warning.contains("ignored unknown settings: targetLanguage"),
        "{warning}"
    );

    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "targetLanguages": ["markdown"] } }),
    );
    assert_eq!(client.format("file:///doc.md").len(), 2);

    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": { "enable": false } }),
    );
    // The current settings are kept.
    assert_eq!(client.format("file:///doc.md").len(), 2);
    let warning = client.expect_warning();
    assert!(
        warning.contains("ignored unknown settings: enable"),
        "{warning}"
    );

    // An empty object is ignored without a warning.
    client.notify(
        "workspace/didChangeConfiguration",
        json!({ "settings": {} }),
    );
    assert_eq!(client.format("file:///doc.md").len(), 2);
    assert!(client.take_warnings().is_empty());
}

#[test]
fn invalid_frontmatter_is_reported() {
    let mut client = Client::start(json!({ "targetLanguages": ["markdown"] }));
    let text = "---\na:\n\t- x、\n---\n本文、です。\n";
    client.open("file:///doc.md", "markdown", text);
    let edits = client.format("file:///doc.md");
    // The body is converted, the frontmatter is left as it is.
    assert_eq!(apply(text, &edits), "---\na:\n\t- x、\n---\n本文，です．\n");
    let warning = client.expect_warning();
    assert!(warning.starts_with("file:///doc.md: "), "{warning}");
    assert!(warning.contains("invalid YAML at line 3"), "{warning}");
}

#[test]
fn failed_parse_without_literal_autolinks_is_reported() {
    let mut client = Client::start(json!({ "targetLanguages": ["mdx"] }));
    let text = "API（https://a.example/q={a b}）を参照、です。\n\n別の段落、です。https://a.example/`a`）後、\n\n本文、です。\n";
    client.open("file:///doc.mdx", "mdx", text);
    let edits = client.format("file:///doc.mdx");
    // The paragraphs with the links are left as they are.
    assert_eq!(
        apply(text, &edits),
        "API（https://a.example/q={a b}）を参照、です。\n\n別の段落、です。https://a.example/`a`）後、\n\n本文，です．\n"
    );
    let warning = client.expect_warning();
    assert!(warning.starts_with("file:///doc.mdx: "), "{warning}");
    assert!(
        warning.contains(
            "unconverted at lines 1, 3, could not parse the document without literal autolinks: 1:30:"
        ),
        "{warning}"
    );
}

#[test]
fn server_keeps_responding_after_a_parser_panic() {
    let mut client = Client::start(json!({ "targetLanguages": ["markdown", "latex"] }));
    // markdown-rs 1.0.0 panics on this unfinished document.
    let text = "- 項目\n  ```\n  x\n1. 番号、\n";
    client.open("file:///broken.md", "markdown", text);
    assert!(client.format("file:///broken.md").is_empty());
    let warning = client.expect_warning();
    assert!(warning.contains("the parser panicked"), "{warning}");

    // Other documents are still formatted.
    let tex = "本文、です。\n";
    client.open("file:///doc.tex", "latex", tex);
    assert_eq!(
        apply(tex, &client.format("file:///doc.tex")),
        "本文，です．\n"
    );
    let markdown = "本文、です。\n";
    client.open("file:///doc.md", "markdown", markdown);
    assert_eq!(
        apply(markdown, &client.format("file:///doc.md")),
        "本文，です．\n"
    );
}

#[test]
fn formats_deeply_nested_document() {
    let mut client = Client::start(json!({ "targetLanguages": ["markdown"] }));
    // Deep enough to overflow the stack of the thread that handles requests,
    // which would abort the server.
    let quote = ">".repeat(10_000);
    let text = format!("{quote} 引用、\n");
    client.open("file:///deep.md", "markdown", &text);
    assert_eq!(
        apply(&text, &client.format("file:///deep.md")),
        format!("{quote} 引用，\n")
    );
}

#[test]
fn other_requests_are_handled_while_formatting() {
    let mut client = Client::start(json!({ "targetLanguages": ["markdown", "latex"] }));
    // A document that takes a few seconds to parse.
    let quote = ">".repeat(20_000);
    let slow = format!("{quote} 引用、\n");
    client.open("file:///slow.md", "markdown", &slow);
    let tex = "本文、です。\n";
    client.open("file:///doc.tex", "latex", tex);

    let slow_id = client.send_request(
        "textDocument/formatting",
        formatting_params("file:///slow.md"),
    );
    let tex_id = client.send_request(
        "textDocument/formatting",
        formatting_params("file:///doc.tex"),
    );
    // The later request is answered while the first is still being parsed.
    let first = client.next_response();
    assert_eq!(first["id"], json!(tex_id));
    let edits = first["result"].as_array().cloned().unwrap();
    assert_eq!(apply(tex, &edits), "本文，です．\n");
    let second = client.next_response();
    assert_eq!(second["id"], json!(slow_id));
    let edits = second["result"].as_array().cloned().unwrap();
    assert_eq!(apply(&slow, &edits), format!("{quote} 引用，\n"));
}

#[test]
fn document_being_formatted_is_not_formatted_again() {
    let mut client = Client::start(json!({ "targetLanguages": ["markdown"] }));
    // A document that takes a few seconds to parse.
    let quote = ">".repeat(20_000);
    let text = format!("{quote} 引用、\n");
    let expected = format!("{quote} 引用，\n");
    client.open("file:///slow.md", "markdown", &text);

    let ids = [
        client.send_request(
            "textDocument/formatting",
            formatting_params("file:///slow.md"),
        ),
        client.send_request(
            "textDocument/formatting",
            formatting_params("file:///slow.md"),
        ),
    ];
    // One of them fails at once with `RequestFailed`, the other is answered
    // after parsing.
    let skipped = client.next_reply();
    assert_eq!(skipped["error"]["code"], json!(-32803), "{skipped}");
    let message = skipped["error"]["message"].as_str().unwrap();
    assert!(message.contains("still formatting it"), "{message}");
    let formatted = client.next_response();
    assert_ne!(skipped["id"], formatted["id"]);
    assert!(
        ids.iter()
            .all(|&id| [&skipped["id"], &formatted["id"]].contains(&&json!(id)))
    );
    let edits = formatted["result"].as_array().cloned().unwrap();
    assert_eq!(apply(&text, &edits), expected);

    // Once the parse has ended, the document is formatted again.
    assert_eq!(apply(&text, &client.format("file:///slow.md")), expected);
}

#[test]
fn cancelled_formatting_counts_until_its_parse_ends() {
    let mut client = Client::start(json!({ "targetLanguages": ["markdown"] }));
    // A document that takes a few seconds to parse.
    let text = format!("{} 引用、\n", ">".repeat(20_000));
    client.open("file:///slow.md", "markdown", &text);
    let parse = parse_time(&mut client, "file:///slow.md");

    let cancelled = client.send_request(
        "textDocument/formatting",
        formatting_params("file:///slow.md"),
    );
    // Let the parse start before cancelling the request.
    std::thread::sleep(parse / 4);
    client.notify("$/cancelRequest", json!({ "id": cancelled }));
    let later = client.send_request(
        "textDocument/formatting",
        formatting_params("file:///slow.md"),
    );

    let responses = [client.next_reply(), client.next_reply()];
    let response = |id: u64| responses.iter().find(|r| r["id"] == json!(id)).unwrap();
    // `RequestCancelled`.
    assert_eq!(response(cancelled)["error"]["code"], json!(-32800));
    // The parse of the cancelled request is still running: `RequestFailed`.
    assert_eq!(response(later)["error"]["code"], json!(-32803));
}

/// Formats the document once and returns how long it took. A test that acts
/// while the document is parsed waits for a fraction of this, rather than a
/// fixed time that a fast machine may parse the document in.
fn parse_time(client: &mut Client, uri: &str) -> Duration {
    let start = Instant::now();
    client.format(uri);
    start.elapsed()
}

/// Sends `change` to the server while it parses a formatting request, and
/// returns the response to the request.
fn format_while(client: &mut Client, change: impl FnOnce(&mut Client)) -> Value {
    let parse = parse_time(client, "file:///slow.md");
    let id = client.send_request(
        "textDocument/formatting",
        formatting_params("file:///slow.md"),
    );
    // Let the parse start before the change.
    std::thread::sleep(parse / 4);
    change(client);
    let response = client.next_reply();
    assert_eq!(response["id"], json!(id));
    response
}

#[test]
fn document_changed_while_formatting_is_not_formatted() {
    let mut client = Client::start(json!({ "targetLanguages": ["markdown"] }));
    // A document that takes a few seconds to parse.
    let quote = ">".repeat(20_000);
    let text = format!("{quote} 引用、\n");
    client.open("file:///slow.md", "markdown", &text);

    // Edits for the old text would replace other characters in the new one.
    let changed = format!("前置き\n{text}");
    let response = format_while(&mut client, |client| {
        client.change("file:///slow.md", 2, &changed)
    });
    // `ContentModified`.
    assert_eq!(response["error"]["code"], json!(-32801), "{response}");

    // The new text is formatted at the next request.
    assert_eq!(
        apply(&changed, &client.format("file:///slow.md")),
        format!("前置き\n{quote} 引用，\n")
    );
}

#[test]
fn document_closed_while_formatting_is_not_formatted() {
    let mut client = Client::start(json!({ "targetLanguages": ["markdown"] }));
    // A document that takes a few seconds to parse.
    let text = format!("{} 引用、\n", ">".repeat(20_000));
    client.open("file:///slow.md", "markdown", &text);

    let response = format_while(&mut client, |client| {
        client.notify(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": "file:///slow.md" } }),
        )
    });
    assert_eq!(response["error"]["code"], json!(-32801), "{response}");
}

#[test]
fn document_reopened_while_formatting_is_not_formatted() {
    let mut client = Client::start(json!({ "targetLanguages": ["markdown"] }));
    // A document that takes a few seconds to parse.
    let quote = ">".repeat(20_000);
    let text = format!("{quote} 引用、\n");
    client.open("file:///slow.md", "markdown", &text);

    // Opened again with another text, but with the same version.
    let reopened = format!("前置き\n{text}");
    let response = format_while(&mut client, |client| {
        client.notify(
            "textDocument/didClose",
            json!({ "textDocument": { "uri": "file:///slow.md" } }),
        );
        client.open("file:///slow.md", "markdown", &reopened);
    });
    assert_eq!(response["error"]["code"], json!(-32801), "{response}");

    assert_eq!(
        apply(&reopened, &client.format("file:///slow.md")),
        format!("前置き\n{quote} 引用，\n")
    );
}

#[test]
fn server_exits_without_waiting_for_a_parse() {
    let mut client = Client::start(json!({ "targetLanguages": ["markdown"] }));
    // A document that takes a few seconds to parse.
    let text = format!("{} 引用、\n", ">".repeat(20_000));
    client.open("file:///slow.md", "markdown", &text);
    let parse = parse_time(&mut client, "file:///slow.md");

    client.send_request(
        "textDocument/formatting",
        formatting_params("file:///slow.md"),
    );
    // Let the parse start before stopping the server.
    std::thread::sleep(parse / 4);
    client.stop();

    // The parse would take about three quarters of `parse` more.
    let start = Instant::now();
    while client.child.try_wait().unwrap().is_none() {
        assert!(
            start.elapsed() < parse / 2,
            "the server did not exit while it parsed a document"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn invalid_mdx_is_left_untouched() {
    let mut client = Client::start(json!({ "targetLanguages": ["mdx"] }));
    client.open("file:///broken.mdx", "mdx", "<Note>\n本文、\n");
    assert!(client.format("file:///broken.mdx").is_empty());
}

#[test]
fn formats_markdown_document() {
    let text = concat!(
        "---\ntitle: 研究、概要。\n---\n\n",
        "# 見出し、です。\n\n",
        "本文、`コード、`と[リンク、](https://example.com/、)です。\n\n",
        "<div>\n、\n</div>\n\n",
        "```\nコード、。\n```\n",
    );
    let expected = concat!(
        "---\ntitle: 研究，概要．\n---\n\n",
        "# 見出し，です．\n\n",
        "本文，`コード、`と[リンク，](https://example.com/、)です．\n\n",
        "<div>\n、\n</div>\n\n",
        "```\nコード、。\n```\n",
    );
    let mut client = Client::start(json!({ "targetLanguages": ["markdown"] }));
    client.open("file:///doc.md", "markdown", text);
    let edits = client.format("file:///doc.md");
    assert_eq!(apply(text, &edits), expected);
}

#[test]
fn formats_plaintext_document() {
    // Plain text has no syntax, so everything is converted.
    let text = "本文、です。\n```\nコード、。\n```\n😀、𠮷。\n";
    let expected = "本文，です．\n```\nコード，．\n```\n😀，𠮷．\n";
    let mut client = Client::start(json!({ "targetLanguages": ["plaintext"] }));
    client.open("file:///doc.txt", "plaintext", text);
    let edits = client.format("file:///doc.txt");
    assert_eq!(apply(text, &edits), expected);
}

/// Formats `text`, checks the result against `expected`, then checks that
/// formatting the result again changes nothing.
fn assert_formats_long_document(language_id: &str, uri: &str, text: &str, expected: &str) {
    let mut client = Client::start(json!({ "targetLanguages": [language_id] }));
    client.open(uri, language_id, text);

    let started = std::time::Instant::now();
    let edits = client.format(uri);
    eprintln!(
        "{language_id}: {} bytes, {} edits, {:?}",
        text.len(),
        edits.len(),
        started.elapsed()
    );
    let result = apply(text, &edits);
    assert!(result == expected, "long {language_id} document mismatch");

    client.change(uri, 2, &result);
    assert!(client.format(uri).is_empty());
}

#[test]
fn formats_long_latex_document() {
    let chunk =
        "\\section{節、}\n本文、です。😀𠮷、\n\\begin{verbatim}\n、。\n\\end{verbatim}\n% 注、\n";
    let text = chunk.repeat(30_000); // About 3 MB.
    let expected = text.replace('、', "，").replace('。', "．");
    assert_formats_long_document("latex", "file:///long.tex", &text, &expected);
}

#[test]
fn formats_long_mdx_document() {
    let chunk = concat!(
        "## 節、です。\n\n",
        "本文、`コード、`と$a、b$です。😀\n\n",
        "<Note title=\"注、\">\n  中身、です。\n</Note>\n\n",
        "```js\nconst s = '、。'\n```\n\n",
    );
    let formatted_chunk = concat!(
        "## 節，です．\n\n",
        "本文，`コード、`と$a、b$です．😀\n\n",
        "<Note title=\"注、\">\n  中身，です．\n</Note>\n\n",
        "```js\nconst s = '、。'\n```\n\n",
    );
    let repeat = 5_000; // About 0.8 MB.
    let text = format!("---\ntitle: 題、\n---\n\n{}", chunk.repeat(repeat));
    let expected = format!(
        "---\ntitle: 題，\n---\n\n{}",
        formatted_chunk.repeat(repeat)
    );
    assert_formats_long_document("mdx", "file:///long.mdx", &text, &expected);
}
