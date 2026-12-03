//! The client of VS Code on the desktop: it runs `zakac lsp`, with the command
//! of the `zaka.server.path` setting.

use bon::Builder;
use js_sys::Promise;
use js_sys::Reflect;
use serde::Serialize;
use wasm_bindgen::prelude::*;

use crate::ClientSetup;
use crate::WORKSPACE;
use crate::settings;

#[wasm_bindgen(module = "vscode-languageclient/node")]
extern "C" {
    /// The LSP client of `vscode-languageclient`.
    pub type LanguageClient;

    /// Make a client.
    #[wasm_bindgen(constructor)]
    fn new(id: &str, name: &str, server: &JsValue, client: &JsValue) -> LanguageClient;

    /// Start the server and connect to it.
    #[wasm_bindgen(method)]
    pub fn start(this: &LanguageClient) -> Promise;

    /// Stop the server.
    #[wasm_bindgen(method)]
    pub fn stop(this: &LanguageClient) -> Promise;

    /// Stop the server, then start it again.
    #[wasm_bindgen(method)]
    pub fn restart(this: &LanguageClient) -> Promise;
}

#[wasm_bindgen(module = "path")]
extern "C" {
    /// Whether a path starts at the root of a drive.
    #[wasm_bindgen(js_name = isAbsolute)]
    fn is_absolute(path: &str) -> bool;

    /// A path joined onto a folder.
    fn join(folder: &str, path: &str) -> String;
}

/// How the client starts the server: a command and its arguments.
#[derive(Serialize, Builder)]
struct ServerRun
{
    /// The command.
    command: String,
    /// Its arguments.
    args: [&'static str; 1],
}

/// The client of the Zaka files on the disk, with the command of the
/// `zaka.server.path` setting as its server.
///
/// # Arguments
///
/// * `_context` - The extension context.
///
/// # Returns
///
/// The client, not started.
pub fn client(_context: &JsValue) -> Result<LanguageClient, JsValue>
{
    let command = settings("zaka").get("server.path").as_string();
    let command = command.map_or_else(|| "zakac".into(), in_workspace);
    let run = ServerRun::builder().command(command).args(["lsp"]).build();
    let setup = ClientSetup::of(Some("file"));
    let server = serde_wasm_bindgen::to_value(&run)?;
    let client_setup = serde_wasm_bindgen::to_value(&setup)?;
    Ok(LanguageClient::new("zaka", "Zaka", &server, &client_setup))
}

/// Nothing to do once the client starts on the desktop: the server reads the
/// files from the disk.
///
/// # Arguments
///
/// * `started` - The promise of the start.
///
/// # Returns
///
/// The same promise.
pub fn after_start(started: Promise) -> Promise { started }

/// A command path from the settings: a relative path such as
/// `target/debug/zakac` starts at the first workspace folder; a bare name or
/// an absolute path stands as written.
///
/// # Arguments
///
/// * `path` - The path from the settings.
///
/// # Returns
///
/// The command path.
fn in_workspace(path: String) -> String
{
    let bare = !path.contains(['/', '\\']);
    let folder = (!bare && !is_absolute(&path)).then(first_folder).flatten();
    folder.map(|folder| join(&folder, &path)).unwrap_or(path)
}

/// The disk path of the first workspace folder.
///
/// # Returns
///
/// The path, or `None` when the window has no folder open.
fn first_folder() -> Option<String>
{
    let field = |value: &JsValue, name: &str| Reflect::get(value, &name.into()).ok();
    let folders = WORKSPACE.with(|w| field(w, "workspaceFolders"))?;
    let first = Reflect::get(&folders, &0.into()).ok().filter(|f| !f.is_undefined())?;
    field(&field(&first, "uri")?, "fsPath")?.as_string()
}
