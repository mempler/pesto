import * as vscode from 'vscode';
import { PestoClientManager } from './client.js';
import { isPestoDocument, isPestoTextEditor } from './util.js';

export const HIR_SCHEME = 'pesto-hir';
export const SYNTAX_TREE_SCHEME = 'pesto-syntax-tree';
export const BUILTIN_SCHEME = 'pesto-builtin';

const HIR_URI = vscode.Uri.parse(`${HIR_SCHEME}://hir/hir.txt`);
const SYNTAX_TREE_URI = vscode.Uri.parse(`${SYNTAX_TREE_SCHEME}://syntaxtree/tree.rast`);
const REFRESH_DEBOUNCE_MS = 100;

export class PestoInspectionProvider implements vscode.Disposable {
  private readonly disposables: vscode.Disposable[] = [];
  private readonly refreshHir: () => void;
  private readonly refreshSyntaxTree: () => void;
  private lastStarlarkUri: vscode.Uri | undefined;
  private debounceTimer: NodeJS.Timeout | undefined;

  constructor(private readonly clientManager: PestoClientManager) {
    const activeEditor = vscode.window.activeTextEditor;
    if (activeEditor && isPestoTextEditor(activeEditor)) {
      this.lastStarlarkUri = activeEditor.document.uri;
    }

    this.refreshHir = this.registerInspection(HIR_URI);
    this.refreshSyntaxTree = this.registerInspection(SYNTAX_TREE_URI);
    this.disposables.push(
      vscode.window.onDidChangeActiveTextEditor((editor) => {
        if (editor && isPestoTextEditor(editor)) {
          this.lastStarlarkUri = editor.document.uri;
          this.refreshHir();
          this.refreshSyntaxTree();
        }
      }),
      vscode.workspace.onDidChangeTextDocument((event) => {
        if (!isPestoDocument(event.document)) {
          return;
        }
        if (
          this.lastStarlarkUri &&
          event.document.uri.toString() !== this.lastStarlarkUri.toString()
        ) {
          return;
        }
        this.lastStarlarkUri = event.document.uri;
        this.scheduleRefresh();
      }),
    );
  }

  private registerInspection(uri: vscode.Uri): () => void {
    // VS Code only accepts change events for the registered scheme.
    const emitter = new vscode.EventEmitter<vscode.Uri>();
    this.disposables.push(emitter, vscode.workspace.registerTextDocumentContentProvider(uri.scheme, {
      onDidChange: emitter.event,
      provideTextDocumentContent: this.provideTextDocumentContent.bind(this),
    }));
    return () => emitter.fire(uri);
  }

  private scheduleRefresh(): void {
    if (this.debounceTimer) {
      clearTimeout(this.debounceTimer);
    }
    this.debounceTimer = setTimeout(() => {
      this.debounceTimer = undefined;
      this.refreshHir();
      this.refreshSyntaxTree();
    }, REFRESH_DEBOUNCE_MS);
  }

  private async provideTextDocumentContent(
    uri: vscode.Uri,
    token: vscode.CancellationToken,
  ): Promise<string> {
    const targetUri = this.resolveTargetUri();
    if (!targetUri) {
      return '';
    }

    const client = this.clientManager.getClientForUri(targetUri);
    if (!client) {
      return 'Pesto language server is not running.';
    }

    const method = uri.scheme === HIR_SCHEME ? 'pesto/showHir' : 'pesto/showSyntaxTree';
    const result = await client.sendRequest<string>(
      method,
      { textDocument: { uri: targetUri.toString() } },
      token,
    );
    return result ?? '';
  }

  async openHir(): Promise<void> {
    this.captureActiveStarlarkUri();
    await this.openDocument(HIR_URI);
    this.refreshHir();
  }

  async openSyntaxTree(): Promise<void> {
    this.captureActiveStarlarkUri();
    await this.openDocument(SYNTAX_TREE_URI);
    this.refreshSyntaxTree();
  }

  private captureActiveStarlarkUri(): void {
    const activeEditor = vscode.window.activeTextEditor;
    if (activeEditor && isPestoTextEditor(activeEditor)) {
      this.lastStarlarkUri = activeEditor.document.uri;
    }
  }

  private resolveTargetUri(): vscode.Uri | undefined {
    const activeEditor = vscode.window.activeTextEditor;
    if (activeEditor && isPestoTextEditor(activeEditor)) {
      this.lastStarlarkUri = activeEditor.document.uri;
      return activeEditor.document.uri;
    }
    return this.lastStarlarkUri;
  }

  private async openDocument(uri: vscode.Uri): Promise<void> {
    const document = await vscode.workspace.openTextDocument(uri);
    await vscode.window.showTextDocument(document, {
      preserveFocus: true,
      preview: true,
      viewColumn: vscode.ViewColumn.Beside,
    });
  }

  dispose(): void {
    if (this.debounceTimer) {
      clearTimeout(this.debounceTimer);
      this.debounceTimer = undefined;
    }
    for (const disposable of this.disposables) {
      disposable.dispose();
    }
  }
}

export class PestoBuiltinProvider implements vscode.TextDocumentContentProvider, vscode.Disposable {
  private readonly emitter = new vscode.EventEmitter<vscode.Uri>();
  readonly onDidChange = this.emitter.event;
  private readonly disposables: vscode.Disposable[] = [];

  constructor(private readonly clientManager: PestoClientManager) {
    this.disposables.push(
      this.emitter,
      vscode.workspace.registerTextDocumentContentProvider(BUILTIN_SCHEME, this),
    );
  }

  async provideTextDocumentContent(
    uri: vscode.Uri,
    token: vscode.CancellationToken,
  ): Promise<string> {
    const client = this.clientManager.getClientForUri(
      vscode.window.activeTextEditor?.document.uri,
    );
    if (!client) {
      return '# Pesto language server is not running.\n';
    }
    const result = await client.sendRequest<string | null>(
      'pesto/virtualDocument',
      { uri: uri.toString() },
      token,
    );
    return result ?? '';
  }

  refreshOpenDocuments(): void {
    for (const doc of vscode.workspace.textDocuments) {
      if (doc.uri.scheme === BUILTIN_SCHEME) {
        this.emitter.fire(doc.uri);
      }
    }
  }

  dispose(): void {
    for (const disposable of this.disposables) {
      disposable.dispose();
    }
  }
}
