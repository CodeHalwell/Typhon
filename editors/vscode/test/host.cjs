const assert = require("node:assert/strict");
const { setTimeout: delay } = require("node:timers/promises");
const vscode = require("vscode");

async function eventually(description, check) {
  const deadline = Date.now() + 15000;
  while (Date.now() < deadline) {
    if (await check()) {
      console.log("PASS", description);
      return;
    }
    await delay(100);
  }
  assert.fail("Timed out waiting for " + description);
}

exports.run = async () => {
  const { workspace, window, languages, commands, Uri, Position, WorkspaceEdit } = vscode;
  const src = Uri.joinPath(workspace.workspaceFolders[0].uri, "src");
  const main = await workspace.openTextDocument(Uri.joinPath(src, "main.ty"));
  await window.showTextDocument(main);
  assert.equal(main.languageId, "typhon");
  console.log("Editor", vscode.version, "tyc", workspace.getConfiguration("typhon").get("server.path"));
  const mismatch = () => languages.getDiagnostics(main.uri).some(
    d => d.range.start.line === 2 && d.source === "tyc" && d.code === "tyc::type_mismatch",
  );
  await eventually("tyc reports a type mismatch", mismatch);

  const provider = await workspace.openTextDocument(Uri.joinPath(src, "provider.ty"));
  const edit = new WorkspaceEdit();
  edit.replace(provider.uri, provider.lineAt(0).range, "# Unsaved\nlet y: int = 3");
  edit.replace(main.uri, main.lineAt(2).range, "let n: int = 1");
  assert(await workspace.applyEdit(edit));
  await eventually("fixing the type clears the diagnostic", () => !mismatch());

  async function verifySibling() {
    assert(provider.isDirty);
    const pos = new Position(1, "print(provider.".length);
    await eventually("completion uses unsaved sibling", async () => {
      const result = await commands.executeCommand("vscode.executeCompletionItemProvider", main.uri, pos);
      const labels = result.items.map(item => item.label);
      return labels.includes("y") && !labels.includes("old");
    });
    await eventually("definition jumps to unsaved declaration", async () => {
      const definitions = await commands.executeCommand("vscode.executeDefinitionProvider", main.uri, pos);
      return definitions.some(d => d.uri.toString() === provider.uri.toString()
        && d.range.start.isEqual(new Position(1, 4)));
    });
  }

  await verifySibling();
  await commands.executeCommand("typhon.restartServer");
  // Wait for a fresh response from the restarted server before checking
  // providers again. Registration and document sync happen asynchronously.
  const invalid = new WorkspaceEdit();
  invalid.replace(main.uri, main.lineAt(2).range, 'let n: int = "wrong again"');
  assert(await workspace.applyEdit(invalid));
  await eventually("diagnostics refresh after restart", mismatch);
  await verifySibling();
};
