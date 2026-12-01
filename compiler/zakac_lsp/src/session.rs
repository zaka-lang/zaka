//! What the language server holds between messages, and how it answers them,
//! with no transport: the stdio server and the worker of the browser both
//! drive it.

use std::collections::HashMap;
use std::collections::HashSet;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::path::Path;
use std::path::PathBuf;

use gen_lsp_types::CodeActionParams;
use gen_lsp_types::DidChangeTextDocumentParams;
use gen_lsp_types::DidCloseTextDocumentParams;
use gen_lsp_types::DidOpenTextDocumentParams;
use gen_lsp_types::PublishDiagnosticsParams;
use gen_lsp_types::ReferenceParams;
use gen_lsp_types::RenameParams;
use gen_lsp_types::SemanticTokens;
use gen_lsp_types::TextDocumentIdentifier;
use gen_lsp_types::TextDocumentPositionParams;
use gen_lsp_types::Uri;
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;
use serde_json::json;
use zakac_diagnostics::lint::LintLevels;
use zakac_formatter::FmtOptions;
use zakac_rust_sugars::do_for;

use crate::actions::quick_fixes;
use crate::check::Buffers;
use crate::check::FileCheck;
use crate::check::check_file;
use crate::check::uri_path;
use crate::complete::completions;
use crate::format::formatting;
use crate::hints::call_hints;
use crate::hover::hover;
use crate::lines::change_text;
use crate::names::definition;
use crate::names::references;
use crate::names::rename;
use crate::names::rename_range;
use crate::outline::outline;
use crate::tokens::TOKEN_KINDS;
use crate::tokens::semantic_tokens;

/// The error code of a method the server does not know.
pub const METHOD_NOT_FOUND: i32 = -32601;
/// The error code of params that do not match their method.
pub const INVALID_PARAMS: i32 = -32602;
/// The error code of a request the server failed on.
pub const INTERNAL_ERROR: i32 = -32603;
/// The error code of a request the server understood but could not do, such
/// as a rename to a reserved word.
pub const REQUEST_FAILED: i32 = -32803;

/// The error of a request: its code and message.
pub type Refusal = (i32, String);

/// What the server holds between messages.
pub struct Session
{
    /// The text of each open file, and of each file the client gave.
    docs: HashMap<Uri, String>,
    /// The last check of each open file.
    checks: HashMap<Uri, FileCheck>,
    /// The open files whose check is out of date.
    stale: HashSet<Uri>,
    /// The files the client gave that the editor does not hold open.
    given: HashSet<Uri>,
    /// The lint levels of the project of a folder.
    lint_of: fn(&Path) -> LintLevels,
    /// The formatter settings of the project of a folder.
    fmt_of: fn(&Path) -> FmtOptions,
}

impl Session
{
    /// A session with no open file.
    ///
    /// # Arguments
    ///
    /// * `lint_of` - The lint levels of the project of a folder.
    /// * `fmt_of` - The formatter settings of the project of a folder.
    ///
    /// # Returns
    ///
    /// The session.
    pub fn new(
        lint_of: fn(&Path) -> LintLevels, fmt_of: fn(&Path) -> FmtOptions,
    ) -> Self
    {
        #[rustfmt::skip]
        return Session { docs: HashMap::new(), checks: HashMap::new(), stale: HashSet::new(),
            given: HashSet::new(), lint_of, fmt_of };
    }

    /// Follow an open, an edit or a close of a file, or a file the client
    /// gives with `zaka/files`. Each one marks each open file stale, as an
    /// open file can import the file that changed.
    ///
    /// # Arguments
    ///
    /// * `method` - The method of the notification.
    /// * `params` - Its params.
    pub fn note(&mut self, method: &str, params: Value)
    {
        match method
        {
            "textDocument/didOpen" =>
            {
                let Some(p) = read::<DidOpenTextDocumentParams>(params)
                else
                {
                    return;
                };
                self.given.remove(&p.text_document.uri);
                self.docs.insert(p.text_document.uri, p.text_document.text);
            }
            "textDocument/didChange" =>
            {
                let Some(p) = read::<DidChangeTextDocumentParams>(params)
                else
                {
                    return;
                };
                let uri = p.text_document.text_document_identifier.uri;
                // The changes of one message apply in order, each to the text
                // the one before it left.
                let doc = self.docs.entry(uri).or_default();
                do_for!(c in p.content_changes, change_text(doc, c));
            }
            "textDocument/didClose" =>
            {
                let Some(p) = read::<DidCloseTextDocumentParams>(params)
                else
                {
                    return;
                };
                self.docs.remove(&p.text_document.uri);
                self.checks.remove(&p.text_document.uri);
                self.stale.insert(p.text_document.uri);
            }
            "zaka/files" => self.take_files(params),
            _ => return,
        }
        let open = self.docs.keys().filter(|u| !self.given.contains(*u)).cloned();
        let open: Vec<Uri> = open.collect();
        self.stale.extend(open);
    }

    /// Take the files of the workspace that the client read, for a client
    /// with no file system the server can reach: `{ "files": [{ "uri", "text"
    /// }] }`. An imported file then reads from them.
    ///
    /// # Arguments
    ///
    /// * `params` - The files.
    fn take_files(&mut self, params: Value)
    {
        let Some(files) = read::<GivenFiles>(params)
        else
        {
            return;
        };
        // A file the editor holds open keeps the text of the editor.
        let open = |f: &GivenFile| {
            self.docs.contains_key(&f.uri) && !self.given.contains(&f.uri)
        };
        let fresh: Vec<GivenFile> =
            files.files.into_iter().filter(|f| !open(f)).collect();
        for f in fresh
        {
            self.given.insert(f.uri.clone());
            self.docs.insert(f.uri, f.text);
        }
    }

    /// Check each stale file; a closed file gets a blank list, which clears
    /// what the editor shows.
    ///
    /// # Returns
    ///
    /// The diagnostics to send, one message for each file.
    pub fn flush(&mut self) -> Vec<PublishDiagnosticsParams>
    {
        let texts =
            self.docs.iter().filter_map(|(u, t)| Some((uri_path(u)?, t.clone())));
        let open: HashMap<PathBuf, String> = texts.collect();
        let mut sent = Vec::new();
        for uri in std::mem::take(&mut self.stale)
        {
            let file = self.docs.get(&uri).and_then(|text| {
                let path = uri_path(&uri)?;
                let lint = path.parent().map(self.lint_of).unwrap_or_default();
                let buffers = Buffers { open: open.clone(), lint };
                Some(check_file(&uri, &path, text, buffers))
            });
            let diagnostics = file.as_ref().map(|a| a.diagnostics.clone());
            #[rustfmt::skip]
            sent.push(PublishDiagnosticsParams { uri: uri.clone(), version: None,
                diagnostics: diagnostics.unwrap_or_default() });
            file.map(|a| self.checks.insert(uri, a));
        }
        sent
    }

    /// Answer a request; a compiler panic while answering becomes an error,
    /// and the server goes on.
    ///
    /// # Arguments
    ///
    /// * `method` - The method of the request.
    /// * `params` - Its params.
    ///
    /// # Returns
    ///
    /// The result, or the error.
    pub fn answer(&self, method: &str, params: Value) -> Result<Value, Refusal>
    {
        let answered =
            catch_unwind(AssertUnwindSafe(|| self.answer_plain(method, params)));
        let failed =
            || (INTERNAL_ERROR, "the server failed on this request".to_string());
        answered.unwrap_or_else(|_| Err(failed()))
    }

    /// Answer a request: colored tokens, a hover, call hints, the outline,
    /// completions, a definition, references, a rename or the quick fixes of
    /// a range; each other method is refused.
    ///
    /// # Arguments
    ///
    /// * `method` - The method of the request.
    /// * `params` - Its params.
    ///
    /// # Returns
    ///
    /// The result, or the error.
    fn answer_plain(&self, method: &str, params: Value) -> Result<Value, Refusal>
    {
        let checks = &self.checks;
        let file = |p: &Doc| checks.get(&p.text_document.uri);
        let doc = read::<Doc>(params.clone());
        let at = read::<TextDocumentPositionParams>(params.clone());
        let found = |p: &TextDocumentPositionParams| checks.get(&p.text_document.uri);
        let result = match method
        {
            // A range request gets the tokens of the whole file, which
            // clients take.
            "textDocument/semanticTokens/full"
            | "textDocument/semanticTokens/range" => doc.map(|d| {
                let data = file(&d).map(semantic_tokens).unwrap_or_default();
                json!(SemanticTokens { result_id: None, data })
            }),
            "textDocument/inlayHint" =>
            {
                doc.map(|d| json!(file(&d).map(call_hints).unwrap_or_default()))
            }
            "textDocument/documentSymbol" =>
            {
                doc.map(|d| json!(file(&d).map(outline).unwrap_or_default()))
            }
            "textDocument/formatting" => doc.map(|d| {
                json!(file(&d).and_then(|f| formatting(f, &self.fmt_options(f))))
            }),
            "textDocument/completion" =>
            {
                at.map(|p| json!(completions(found(&p), p.position)))
            }
            "textDocument/hover" =>
            {
                at.map(|p| json!(found(&p).and_then(|f| hover(f, p.position))))
            }
            "textDocument/definition" =>
            {
                at.map(|p| json!(found(&p).and_then(|f| definition(f, p.position))))
            }
            "textDocument/references" => read::<ReferenceParams>(params).map(|p| {
                let at = p.text_document_position_params;
                let with_decl = p.context.include_declaration;
                let found = checks.get(&at.text_document.uri);
                json!(found.map(|f| references(
                    checks.values(),
                    f,
                    at.position,
                    with_decl
                )))
            }),
            "textDocument/codeAction" => read::<CodeActionParams>(params).map(|p| {
                let found = checks.get(&p.text_document.uri);
                json!(found.map(|f| quick_fixes(f, p.range)).unwrap_or_default())
            }),
            "textDocument/prepareRename" =>
            {
                at.map(|p| json!(found(&p).and_then(|f| rename_range(f, p.position))))
            }
            "textDocument/rename" => return self.rename(params),
            _ => return Err((METHOD_NOT_FOUND, format!("unknown method {method}"))),
        };
        result.ok_or_else(invalid)
    }

    /// Answer a rename.
    ///
    /// # Arguments
    ///
    /// * `params` - Its params.
    ///
    /// # Returns
    ///
    /// The edit, or the error of a name the rename cannot take.
    fn rename(&self, params: Value) -> Result<Value, Refusal>
    {
        let p = read::<RenameParams>(params).ok_or_else(invalid)?;
        let at = p.text_document_position_params;
        let found = self.checks.get(&at.text_document.uri);
        let edit =
            found.map(|f| rename(self.checks.values(), f, at.position, &p.new_name));
        match edit
        {
            Some(Err(reason)) => Err((REQUEST_FAILED, reason)),
            edit => Ok(json!(edit.and_then(Result::ok))),
        }
    }

    /// The formatter settings of a file: those of the project of its folder.
    ///
    /// # Arguments
    ///
    /// * `file` - The file.
    ///
    /// # Returns
    ///
    /// The settings.
    fn fmt_options(&self, file: &FileCheck) -> FmtOptions
    {
        let path = uri_path(&file.uri);
        path.as_deref().and_then(Path::parent).map(self.fmt_of).unwrap_or_default()
    }

    /// Handle one JSON-RPC message, as the worker of the browser does: a
    /// request gets its response, `initialize` the capabilities and
    /// `shutdown` a blank result; a notification is followed. Each message
    /// that comes after a check sends the diagnostics of the stale files.
    ///
    /// # Arguments
    ///
    /// * `message` - The message.
    ///
    /// # Returns
    ///
    /// The messages to send back.
    pub fn message(&mut self, message: Value) -> Vec<Value>
    {
        let method = message.get("method").and_then(Value::as_str).unwrap_or_default();
        let method = method.to_string();
        let params = message.get("params").cloned().unwrap_or(Value::Null);
        let Some(id) = message.get("id").cloned()
        else
        {
            self.note(&method, params);
            return self.flush().into_iter().map(published).collect();
        };
        let mut sent: Vec<Value> = self.flush().into_iter().map(published).collect();
        let answered = match method.as_str()
        {
            "initialize" => Ok(json!({ "capabilities": capabilities() })),
            "shutdown" => Ok(Value::Null),
            method => self.answer(method, params),
        };
        sent.push(match answered
        {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err((code, message)) => {
                json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
            }
        });
        sent
    }
}

/// What the server can do: the whole text on each change, hover, call
/// hints, colored tokens, the outline, completions, definitions, references,
/// renames, quick fixes and formatting, with positions in UTF-16 columns.
///
/// # Returns
///
/// The capabilities.
pub fn capabilities() -> Value
{
    json!({
        "positionEncoding": "utf-16",
        "textDocumentSync": 2,
        "hoverProvider": true,
        "inlayHintProvider": true,
        "documentSymbolProvider": true,
        "completionProvider": {},
        "definitionProvider": true,
        "referencesProvider": true,
        "renameProvider": { "prepareProvider": true },
        "codeActionProvider": { "codeActionKinds": ["quickfix"] },
        "documentFormattingProvider": true,
        "semanticTokensProvider": {
            "legend": { "tokenTypes": TOKEN_KINDS, "tokenModifiers": [] },
            "full": true,
            "range": true,
        },
    })
}

/// The notification that sends the diagnostics of a file.
///
/// # Arguments
///
/// * `p` - The diagnostics.
///
/// # Returns
///
/// The message.
fn published(p: PublishDiagnosticsParams) -> Value
{
    json!({ "jsonrpc": "2.0", "method": "textDocument/publishDiagnostics", "params": p })
}

/// The error of params that do not match their method.
///
/// # Returns
///
/// The error.
fn invalid() -> Refusal { (INVALID_PARAMS, "invalid params".to_string()) }

/// The file a request is about: the `textDocument` field each request on a
/// file carries.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Doc
{
    /// The file.
    text_document: TextDocumentIdentifier,
}

/// The files of `zaka/files`.
#[derive(Deserialize)]
struct GivenFiles
{
    /// Each file.
    files: Vec<GivenFile>,
}

/// One file of `zaka/files`.
#[derive(Deserialize)]
struct GivenFile
{
    /// Its address.
    uri: Uri,
    /// Its text.
    text: String,
}

/// Read the params of a message.
///
/// # Arguments
///
/// * `value` - The params as JSON.
///
/// # Returns
///
/// The params, or `None` when the JSON does not match.
fn read<P: DeserializeOwned>(value: Value) -> Option<P>
{
    serde_json::from_value(value).ok()
}
