//! The language server of the Zaka extension on vscode.dev: the session of
//! `zakac_lsp` in a Web Worker, which takes and gives JSON-RPC messages as
//! JSON text. wasm-pack builds it for a worker (`--target no-modules`), and
//! the script of the worker that the client writes loads it.
//!
//! The session reads `file:` URIs alone, so a URI of another scheme, such as
//! `vscode-vfs://github/owner/repo/a.zaka`, reaches it as
//! `file:///zaka-web/vscode-vfs/github/owner/repo/a.zaka`, and each URI it
//! gives goes back to the form the client knows.

use serde_json::Map;
use serde_json::Value;
use wasm_bindgen::prelude::*;
use zakac_lsp::session::Session;

/// The folder the URIs of other schemes take as `file:` paths.
const WEB_ROOT: &str = "file:///zaka-web/";

/// The fields whose value is a URI.
const URI_FIELDS: [&str; 2] = ["uri", "targetUri"];

/// The language server of one client.
#[wasm_bindgen]
pub struct Server
{
    /// What the server holds between messages.
    session: Session,
}

#[wasm_bindgen]
impl Server
{
    /// A server with no open file: the projects of the browser take the
    /// default lints and formatter settings.
    ///
    /// # Returns
    ///
    /// The server.
    #[wasm_bindgen(constructor)]
    #[allow(clippy::new_without_default)]
    pub fn new() -> Server
    {
        Server { session: Session::new(|_| Default::default(), |_| Default::default()) }
    }

    /// Handle one message of the client.
    ///
    /// # Arguments
    ///
    /// * `text` - The message, as JSON text.
    ///
    /// # Returns
    ///
    /// The messages to send back, as the JSON text of a list.
    pub fn message(&mut self, text: &str) -> String
    {
        let Ok(mut message) = serde_json::from_str::<Value>(text)
        else
        {
            return "[]".into();
        };
        map_uris(&mut message, &to_file);
        let mut sent = self.session.message(message);
        sent.iter_mut().for_each(|m| map_uris(m, &from_file));
        serde_json::to_string(&sent).unwrap_or_else(|_| "[]".into())
    }
}

/// Rewrite each URI of a message: the value of a URI field, and each name of
/// an object that is a URI, as the `changes` of an edit are.
///
/// # Arguments
///
/// * `value` - The message, or a part of it.
/// * `map` - The rewrite of one URI, `None` for one it leaves as it is.
pub fn map_uris(value: &mut Value, map: &impl Fn(&str) -> Option<String>)
{
    match value
    {
        Value::Array(items) => items.iter_mut().for_each(|v| map_uris(v, map)),
        Value::Object(fields) => map_fields(fields, map),
        _ => (),
    }
}

/// Rewrite the URIs of the fields of an object.
///
/// # Arguments
///
/// * `fields` - The fields.
/// * `map` - The rewrite of one URI.
fn map_fields(fields: &mut Map<String, Value>, map: &impl Fn(&str) -> Option<String>)
{
    let taken = std::mem::take(fields);
    for (name, mut v) in taken
    {
        let uri_field = URI_FIELDS.contains(&name.as_str());
        let mapped = v.as_str().filter(|_| uri_field).and_then(map);
        do_map(&mut v, mapped, map);
        fields.insert(map(&name).unwrap_or(name), v);
    }
}

/// Give a value its rewritten URI, or rewrite the URIs inside it.
///
/// # Arguments
///
/// * `v` - The value.
/// * `mapped` - The rewritten URI, when the value is one.
/// * `map` - The rewrite of one URI.
fn do_map(v: &mut Value, mapped: Option<String>, map: &impl Fn(&str) -> Option<String>)
{
    match mapped
    {
        Some(uri) => *v = Value::String(uri),
        None => map_uris(v, map),
    }
}

/// The `file:` form of a URI of another scheme.
///
/// # Arguments
///
/// * `uri` - The URI.
///
/// # Returns
///
/// The `file:` URI, or `None` for a `file:` URI or no URI at all.
pub fn to_file(uri: &str) -> Option<String>
{
    let (scheme, rest) = uri.split_once("://")?;
    let named = scheme.chars().next().is_some_and(|c| c.is_ascii_lowercase());
    let plain = scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c));
    (named && plain && scheme != "file").then(|| format!("{WEB_ROOT}{scheme}/{rest}"))
}

/// The URI of another scheme that a `file:` URI under `/zaka-web/` stands for.
///
/// # Arguments
///
/// * `uri` - The URI.
///
/// # Returns
///
/// The URI of its own scheme, or `None` for another URI.
pub fn from_file(uri: &str) -> Option<String>
{
    let (scheme, rest) = uri.strip_prefix(WEB_ROOT)?.split_once('/')?;
    Some(format!("{scheme}://{rest}"))
}

#[cfg(test)]
mod tests
{
    use serde_json::json;

    use super::*;

    #[test]
    fn a_uri_of_another_scheme_goes_there_and_back()
    {
        let web = "vscode-vfs://github/owner/repo/lib/a.zaka";
        let file = to_file(web).unwrap();
        assert_eq!(file, "file:///zaka-web/vscode-vfs/github/owner/repo/lib/a.zaka");
        assert_eq!(from_file(&file).as_deref(), Some(web));
        assert_eq!(to_file("file:///a.zaka"), None);
        assert_eq!(from_file("file:///a.zaka"), None);
    }

    #[test]
    fn uri_fields_and_names_are_rewritten_and_text_is_not()
    {
        let web = "vscode-vfs://github/o/r/a.zaka";
        let mut message = json!({ "params": {
            "textDocument": { "uri": web, "text": web },
            "changes": { web: [{ "newText": "x" }] },
        } });
        map_uris(&mut message, &to_file);
        let file = to_file(web).unwrap();
        assert_eq!(message["params"]["textDocument"]["uri"], file.as_str());
        assert_eq!(message["params"]["textDocument"]["text"], web);
        assert!(message["params"]["changes"].get(&file).is_some(), "{message}");
    }

    #[test]
    fn a_server_answers_initialize_as_json_text()
    {
        let mut server = Server::new();
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#;
        let sent: Value = serde_json::from_str(&server.message(init)).unwrap();
        assert_eq!(sent[0]["result"]["capabilities"]["hoverProvider"], true);
    }
}
