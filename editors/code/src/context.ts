import * as path from 'path';
import * as vscode from 'vscode';
import { Executable, LanguageClient, LanguageClientOptions, ServerOptions } from 'vscode-languageclient/node';
import { CommandFactory } from './commands';
import { StarlarkTextEditor, isStarlarkTextEditor } from './util';

/**
 * The `Context` class wraps a `vscode.ExtensionContext and keeps track of the current state
 * of the editor.
 */
export class Context {
  /**
   * The active client connection to the language server.
   */
  private _client!: LanguageClient;

  private _disposables: vscode.Disposable[];

  constructor(readonly extensionContext: vscode.ExtensionContext, private commandFactories: Record<string, CommandFactory>) {
    this._disposables = [];
  }

  get client(): LanguageClient {
    return this._client;
  }

  get disposables(): vscode.Disposable[] {
    return this._disposables;
  }

  /**
   * Initializes the context and establishes 
   */
  async start() {
    // Establish connection to the language server.
    console.log('context: connecting to the language server');
    const client = await this.getOrCreateClient();
    await client.start();

    // Register commands and the Starlark Debug Adapter factory with the VSCode API.
    console.log('context: registering commands');
    this.registerCommands();
    this.registerDebugAdapter();
  }

  private registerDebugAdapter() {
    const disposable = vscode.debug.registerDebugAdapterDescriptorFactory('starlark', {
      createDebugAdapterDescriptor: async () => {
        const serverPath = await this.ensureServerInstalled();
        const config = vscode.workspace.getConfiguration('pesto');
        const bazelPath = config.get<string>('bazelPath');
        const args = ['dap'];
        if (bazelPath) {
          args.push('--bazel_path', bazelPath);
        }
        return new vscode.DebugAdapterExecutable(serverPath, args);
      },
    });
    this.disposables.push(disposable);
  }

  async stop() {
    this.disposables.forEach((disposable) => disposable.dispose());
    return this._client.stop();
  }

  private async getOrCreateClient(): Promise<LanguageClient> {
    if (this._client) {
      return this._client;
    }

    // Determine the path to the server executable, installing it if necessary.
    const serverPath = await this.ensureServerInstalled();

    // Build CLI arguments from VS Code configuration.
    const config = vscode.workspace.getConfiguration('pesto');
    const args: string[] = ['server'];
    const bazelPath = config.get<string>('bazelPath');
    if (bazelPath) {
      args.push('--bazel_path', bazelPath);
    }
    const buildifierPath = config.get<string>('buildifierPath');
    if (buildifierPath) {
      args.push('--buildifier_path', buildifierPath);
    }
    if (config.get<boolean>('buildifierLint.enable')) {
      args.push('--enable_buildifier_lint');
    }
    if (config.get<boolean>('enableLabelCompletions')) {
      args.push('--experimental_enable_label_completions');
    }
    if (config.get<boolean>('gotoDefinitionSkipReExports')) {
      args.push('--experimental_goto_definition_skip_re_exports');
    }
    if (config.get<boolean>('inlayHints.enable') === false) {
      args.push('--disable_inlay_hints');
    }
    if (config.get<boolean>('semanticTokens.enable') === false) {
      args.push('--disable_semantic_tokens');
    }
    if (config.get<boolean>('codeLens.enable') === false) {
      args.push('--disable_code_lens');
    }
    if (config.get<boolean>('workspaceIndexing.enable') === false) {
      args.push('--disable_workspace_indexing');
    }

    // Set up language client/server options.
    const executable: Executable = { command: serverPath, args };
    const serverOptions: ServerOptions = { debug: executable, run: executable };
    const clientOptions: LanguageClientOptions = {
      documentSelector: [{ scheme: 'file', language: 'starlark' }],
      synchronize: {
        fileEvents: vscode.workspace.createFileSystemWatcher(
          '**/{BUILD,BUILD.bazel,MODULE.bazel,*.MODULE.bazel,REPO.bazel,VENDOR.bazel,WORKSPACE,WORKSPACE.bazel,*.bzl,*.scl}',
        ),
      },
    };

    return this._client = new LanguageClient(
      'pesto',
      'Pesto (Bazel Starlark Language Server)',
      serverOptions,
      clientOptions,
    );
  }

  private async ensureServerInstalled(): Promise<string> {
    const config = vscode.workspace.getConfiguration('pesto');
    const configuredPath = config.get<string>('serverPath');
    const defaultServerPath = path.join(this.extensionContext.extensionPath, '/bin/pesto');
    const serverPath = process.env.__PESTO_SERVER_DEBUG
      || configuredPath
      || defaultServerPath;
    console.log('context: using server executable at %s', serverPath);
    return serverPath;
  }

  private registerCommands() {
    // Dispose of any currently active commands.
    this.disposables.forEach((disposable) => disposable.dispose());
    this._disposables = [];

    // Register the commands.
    for (const [name, factory] of Object.entries(this.commandFactories)) {
      const disposable = vscode.commands.registerCommand(name, factory(this));
      this.disposables.push(disposable);
    }
  }

  get activeStarlarkTextEditor(): StarlarkTextEditor | undefined {
    const activeTextEditor = vscode.window.activeTextEditor;
    return activeTextEditor && isStarlarkTextEditor(activeTextEditor) ? activeTextEditor : undefined;
  }
}
