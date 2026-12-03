//! The client of vscode.dev and github.dev: the language server runs in a Web
//! Worker, from the wasm in `pkg-worker`, and the client hands it the Zaka
//! files of the workspace, which it cannot read itself.

use js_sys::Array;
use js_sys::Promise;
use js_sys::Reflect;
use js_sys::Uint8Array;
use serde::Serialize;
use wasm_bindgen::prelude::*;
use wasm_bindgen_futures::JsFuture;

use crate::CLIENT;
use crate::ClientSetup;

/// The Zaka files of the workspace.
const ZAKA_FILES: &str = "**/*.zaka";

#[wasm_bindgen(module = "vscode-languageclient/browser")]
extern "C" {
    /// The LSP client of `vscode-languageclient` for the browser.
    pub type LanguageClient;

    /// Make a client that talks to a worker.
    #[wasm_bindgen(constructor)]
    fn new(id: &str, name: &str, worker: &Worker, client: &JsValue) -> LanguageClient;

    /// Start the server and connect to it.
    #[wasm_bindgen(method)]
    pub fn start(this: &LanguageClient) -> Promise;

    /// Stop the server.
    #[wasm_bindgen(method)]
    pub fn stop(this: &LanguageClient) -> Promise;

    /// Stop the server, then start it again.
    #[wasm_bindgen(method)]
    pub fn restart(this: &LanguageClient) -> Promise;

    /// Send a notification to the server.
    #[wasm_bindgen(method, js_name = sendNotification)]
    fn send_notification(
        this: &LanguageClient, method: &str, params: &JsValue,
    ) -> Promise;
}

#[wasm_bindgen]
extern "C" {
    /// A Web Worker.
    type Worker;

    /// Start a worker from the script at a URL.
    #[wasm_bindgen(constructor)]
    fn new(url: &str) -> Worker;

    /// Data of a file.
    type Blob;

    /// A blob of the parts of a list.
    #[wasm_bindgen(constructor)]
    fn new(parts: &Array) -> Blob;

    /// A URL that reaches a blob.
    #[wasm_bindgen(js_namespace = URL, js_name = createObjectURL)]
    fn object_url(blob: &Blob) -> String;
}

/// The script of the worker: it loads the glue and the wasm of the server
/// from the folder of the extension, then hands each message of the client to
/// it and posts back each message it gives. The URLs are whole, since VS Code
/// starts a worker of an extension from a blob, which has no folder.
const WORKER_SCRIPT: &str = r#"importScripts(GLUE);
const waiting = [];
let server;
self.onmessage = (e) => (server ? take(e.data) : waiting.push(e.data));
function take(message) {
  for (const out of JSON.parse(server.message(JSON.stringify(message)))) self.postMessage(out);
}
wasm_bindgen(WASM).then(() => {
  server = new wasm_bindgen.Server();
  waiting.splice(0).forEach(take);
});
"#;

#[wasm_bindgen(module = "vscode")]
extern "C" {
    /// The address of a file of the editor.
    type Uri;

    /// An address under a folder.
    #[wasm_bindgen(static_method_of = Uri, js_name = joinPath)]
    fn join_path(base: &JsValue, part: &str) -> Uri;

    /// The address as text; `true` leaves it unencoded.
    #[wasm_bindgen(method, js_name = toString)]
    fn text(this: &Uri, skip_encoding: bool) -> String;

    /// The files of the workspace that match a glob.
    #[wasm_bindgen(js_namespace = workspace, js_name = findFiles)]
    fn find_files(include: &str) -> Promise;

    /// The octets of a file.
    #[wasm_bindgen(js_namespace = ["workspace", "fs"], js_name = readFile)]
    fn read_file(uri: &JsValue) -> Promise;

    /// A watcher of the files that match a glob.
    #[wasm_bindgen(js_namespace = workspace, js_name = createFileSystemWatcher)]
    fn watch_files(glob: &str) -> Watcher;

    /// A watcher of files.
    type Watcher;

    /// Run a function on each change of a watched file.
    #[wasm_bindgen(method, js_name = onDidChange)]
    fn on_change(this: &Watcher, run: &JsValue) -> JsValue;

    /// Run a function on each new watched file.
    #[wasm_bindgen(method, js_name = onDidCreate)]
    fn on_create(this: &Watcher, run: &JsValue) -> JsValue;
}

/// The files of a `zaka/files` notification.
#[derive(Serialize)]
struct Files
{
    /// Each file.
    files: Vec<File>,
}

/// One file the client read.
#[derive(Serialize)]
struct File
{
    /// Its address.
    uri: String,
    /// Its text.
    text: String,
}

/// The client of the Zaka files of each scheme, with the worker of the
/// extension as its server.
///
/// # Arguments
///
/// * `context` - The extension context, which holds the folder of the
///   extension.
///
/// # Returns
///
/// The client, not started.
pub fn client(context: &JsValue) -> Result<LanguageClient, JsValue>
{
    let folder = Reflect::get(context, &"extensionUri".into())?;
    let url = |file: &str| format!("{:?}", Uri::join_path(&folder, file).text(true));
    let script = WORKER_SCRIPT
        .replace("GLUE", &url("pkg-worker/zaka_vscode_worker.js"))
        .replace("WASM", &url("pkg-worker/zaka_vscode_worker_bg.wasm"));
    let blob = Blob::new(&Array::of1(&script.into()));
    let worker = Worker::new(&object_url(&blob));
    let setup = serde_wasm_bindgen::to_value(&ClientSetup::of(None))?;
    Ok(LanguageClient::new("zaka", "Zaka", &worker, &setup))
}

/// Once the client runs, hand the server each Zaka file of the workspace, and
/// each one again when it changes or is made.
///
/// # Arguments
///
/// * `started` - The promise of the start.
///
/// # Returns
///
/// A promise that settles once the client runs and has sent the files.
pub fn after_start(started: Promise) -> Promise
{
    wasm_bindgen_futures::future_to_promise(async move {
        JsFuture::from(started).await?;
        let found = JsFuture::from(find_files(ZAKA_FILES)).await?;
        send_files(found.unchecked_into::<Array>()).await?;
        let watcher = watch_files(ZAKA_FILES);
        let changed = Closure::<dyn Fn(JsValue)>::new(|uri: JsValue| {
            let one = Array::of1(&uri);
            wasm_bindgen_futures::spawn_local(async move { _ = send_files(one).await });
        })
        .into_js_value();
        watcher.on_change(&changed);
        watcher.on_create(&changed);
        Ok(JsValue::UNDEFINED)
    })
}

/// Read files and send them to the server in one `zaka/files` notification.
///
/// # Arguments
///
/// * `uris` - The addresses of the files.
///
/// # Returns
///
/// `Ok`, or the error of a read.
async fn send_files(uris: Array) -> Result<(), JsValue>
{
    let mut files = Vec::new();
    for uri in uris.iter()
    {
        let octets = JsFuture::from(read_file(&uri)).await?;
        let text =
            String::from_utf8_lossy(&Uint8Array::new(&octets).to_vec()).into_owned();
        let uri = uri.unchecked_into::<Uri>().text(false);
        files.push(File { uri, text });
    }
    let params = serde_wasm_bindgen::to_value(&Files { files })?;
    let sent = CLIENT.with(|slot| {
        slot.borrow().as_ref().map(|c| c.send_notification("zaka/files", &params))
    });
    do_send(sent).await
}

/// Wait for a notification to go out.
///
/// # Arguments
///
/// * `sent` - Its promise, or `None` when no client runs.
///
/// # Returns
///
/// `Ok`, or the error of the send.
async fn do_send(sent: Option<Promise>) -> Result<(), JsValue>
{
    let Some(sent) = sent
    else
    {
        return Ok(());
    };
    JsFuture::from(sent).await.map(|_| ())
}
