#!/usr/bin/env bun
#MISE description="Build the VS Code extension into a .vsix"
#MISE dir="{{config_root}}/editors/vscode"

# The client of the desktop, the client of the browser and its language
# server in a Web Worker, then the bundle the browser loads and the package.
wasm-pack build --target nodejs --no-pack --release \
  && wasm-pack build --target web --out-dir pkg-web --no-pack --release -- --features web \
  && wasm-pack build worker --target no-modules --out-dir ../pkg-worker --no-pack --release \
  && bun install \
  && bun build web/main.js --target browser --format cjs --external vscode --outfile dist/web.js \
  && bunx @vscode/vsce package
