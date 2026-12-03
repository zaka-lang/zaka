//! The Zaka extension for VS Code: it starts the language server and hands
//! the open `.zaka` files to it through `vscode-languageclient`. On the
//! desktop the server is `zakac lsp` (`node.rs`); on vscode.dev it is the
//! server built for the browser, in a Web Worker (`web.rs`, the feature
//! `web`). wasm-pack builds it; VS Code loads the glue it writes.

use std::cell::RefCell;

use bon::Builder;
use js_sys::Array;
use js_sys::Promise;
use js_sys::Reflect;
use serde::Serialize;
use wasm_bindgen::prelude::*;

#[cfg(not(feature = "web"))]
mod node;
#[cfg(feature = "web")]
mod web;

#[cfg(not(feature = "web"))]
use node as side;
#[cfg(feature = "web")]
use web as side;

#[wasm_bindgen(module = "vscode")]
extern "C" {
    /// The settings of a section.
    type Settings;

    /// The settings of `section`.
    #[wasm_bindgen(js_namespace = workspace, js_name = getConfiguration)]
    fn settings(section: &str) -> Settings;

    /// The value of a setting, or `undefined`.
    #[wasm_bindgen(method)]
    fn get(this: &Settings, name: &str) -> JsValue;

    /// Add a command to the editor.
    #[wasm_bindgen(js_namespace = commands, js_name = registerCommand)]
    fn register_command(id: &str, run: &JsValue) -> JsValue;

    /// The workspace of the window.
    #[wasm_bindgen(thread_local_v2, js_name = workspace)]
    static WORKSPACE: JsValue;
}

/// Which files the client hands to the server.
#[derive(Serialize, Builder)]
#[serde(rename_all = "camelCase")]
struct ClientSetup
{
    /// The files: Zaka files.
    document_selector: [FileFilter; 1],
}

impl ClientSetup
{
    /// The setup of the Zaka files of one scheme, or of each one.
    ///
    /// # Arguments
    ///
    /// * `scheme` - The URI scheme, or `None` for each one.
    ///
    /// # Returns
    ///
    /// The setup.
    fn of(scheme: Option<&'static str>) -> ClientSetup
    {
        let filter =
            FileFilter::builder().maybe_scheme(scheme).language("zaka").build();
        ClientSetup::builder().document_selector([filter]).build()
    }
}

/// A filter on the files of the editor.
#[derive(Serialize, Builder)]
struct FileFilter
{
    /// The URI scheme, or none for each one.
    #[serde(skip_serializing_if = "Option::is_none")]
    scheme: Option<&'static str>,
    /// The language id.
    language: &'static str,
}

thread_local! {
    /// The running client, kept to stop it.
    static CLIENT: RefCell<Option<side::LanguageClient>> = const { RefCell::new(None) };
}

/// Start the language server and add the `zaka.restartServer` command.
///
/// # Arguments
///
/// * `context` - The extension context, which disposes of the command.
///
/// # Returns
///
/// A promise that settles once the client runs.
#[wasm_bindgen]
pub fn activate(context: JsValue) -> Result<Promise, JsValue>
{
    let restart = Closure::<dyn Fn() -> JsValue>::new(restart_server).into_js_value();
    let command = register_command("zaka.restartServer", &restart);
    let subscriptions = Reflect::get(&context, &"subscriptions".into())?;
    subscriptions.unchecked_into::<Array>().push(&command);
    let client = side::client(&context)?;
    let started = client.start();
    CLIENT.with(|slot| slot.replace(Some(client)));
    Ok(side::after_start(started))
}

/// Restart the language server, as after a new build of `zakac`.
///
/// # Returns
///
/// A promise that settles once the server runs again, or `undefined` when no
/// client runs.
fn restart_server() -> JsValue
{
    let client = CLIENT.with(|slot| slot.borrow().as_ref().map(|c| c.restart()));
    client.map_or(JsValue::UNDEFINED, Into::into)
}

/// Stop the language server.
///
/// # Returns
///
/// A promise that settles once the server stops, or `undefined` when none
/// runs.
#[wasm_bindgen]
pub fn deactivate() -> JsValue
{
    let client = CLIENT.with(|slot| slot.take());
    client.map_or(JsValue::UNDEFINED, |c| c.stop().into())
}
