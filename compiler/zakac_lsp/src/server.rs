use std::error::Error;
use std::path::Path;

use lsp_server::Connection;
use lsp_server::Message;
use lsp_server::Notification;
use lsp_server::Request;
use lsp_server::Response;
use zakac_cli_common::lints::project_lint_levels;
use zakac_formatter::FmtOptions;
use zakac_formatter::cli::project_options;
use zakac_rust_sugars::do_if;
use zakac_rust_sugars::ret_if;

use crate::session::Session;
use crate::session::capabilities;

/// The error that stops the server.
pub type ServeError = Box<dyn Error + Send + Sync>;

/// Answer an editor over a connection until it shuts the server down.
///
/// # Arguments
///
/// * `connection` - The connection to the editor.
///
/// # Returns
///
/// `Ok` after a clean shutdown, or the error that stopped the server.
pub fn serve(connection: &Connection) -> Result<(), ServeError>
{
    connection.initialize(capabilities())?;
    let mut session = Session::new(project_lint_levels, fmt_options);
    for message in &connection.receiver
    {
        match message
        {
            Message::Request(req) =>
            {
                ret_if!(connection.handle_shutdown(&req)?, Ok(()));
                refresh(connection, &mut session)?;
                connection.sender.send(answer(&session, req).into())?;
            }
            Message::Notification(note) => session.note(&note.method, note.params),
            Message::Response(_) => (),
        }
        // A burst of edits gets one check, once no other message waits.
        do_if!(connection.receiver.is_empty(), refresh(connection, &mut session)?);
    }
    Ok(())
}

/// Check each stale file and send its diagnostics.
///
/// # Arguments
///
/// * `connection` - The connection to the editor.
/// * `session` - What the server holds.
///
/// # Returns
///
/// `Ok`, or the error of a send.
fn refresh(connection: &Connection, session: &mut Session) -> Result<(), ServeError>
{
    for published in session.flush()
    {
        let note =
            Notification::new("textDocument/publishDiagnostics".into(), published);
        connection.sender.send(note.into())?;
    }
    Ok(())
}

/// Answer a request.
///
/// # Arguments
///
/// * `session` - What the server holds.
/// * `req` - The request.
///
/// # Returns
///
/// The response.
fn answer(session: &Session, req: Request) -> Response
{
    match session.answer(&req.method, req.params)
    {
        Ok(value) => Response::new_ok(req.id, value),
        Err((code, message)) => Response::new_err(req.id, code, message),
    }
}

/// The formatter settings of a folder: the `[fmt]` section of the nearest
/// `zakac.toml`.
///
/// # Arguments
///
/// * `folder` - The folder.
///
/// # Returns
///
/// The settings.
fn fmt_options(folder: &Path) -> FmtOptions { project_options(folder) }
