// The file vscode.dev and github.dev load for the extension: it loads the wasm
// of the Rust client from the folder of the extension, then hands activate
// and deactivate to it. bun bundles it, with the glue, into dist/web.js.
const vscode = require("vscode");
const glue = require("../pkg-web/zaka_vscode.js");

exports.activate = async (context) => {
  const wasm = vscode.Uri.joinPath(context.extensionUri, "pkg-web", "zaka_vscode_bg.wasm");
  await glue.default({ module_or_path: await vscode.workspace.fs.readFile(wasm) });
  return glue.activate(context);
};

exports.deactivate = () => glue.deactivate();
