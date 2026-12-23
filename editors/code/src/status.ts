import * as vscode from 'vscode';
import type { BazelWorkspaceMode } from './bazel.js';
import type { BinarySource } from './binary.js';
import { PESTO_DOCUMENT_SELECTOR } from './util.js';
import type { WorkspaceStatus } from './workspaceIndex.js';

const serverNames: Record<BinarySource, string> = {
  bundled: 'Bundled server',
  config: 'Custom server',
  debug: 'Debug server',
  path: 'Server from PATH',
};

const indexNames: Record<WorkspaceStatus['index'], string> = {
  disabled: 'Indexing off',
  loading: 'Indexing…',
  partial: 'Partial index',
  ready: 'Index ready',
};

export class StatusController implements vscode.Disposable {
  private readonly item: vscode.LanguageStatusItem;

  constructor() {
    this.item = vscode.languages.createLanguageStatusItem('pesto.serverStatus', PESTO_DOCUMENT_SELECTOR);
    this.item.name = 'Pesto Language Server';
    this.setStarting();
  }

  private show(label: string, detail: string, options: {
    version?: string;
    busy?: boolean;
    severity?: vscode.LanguageStatusSeverity;
    command?: vscode.Command;
  } = {}): void {
    const name = options.version ? 'Pesto ' + options.version : 'Pesto';
    this.item.text = name + ' · ' + label;
    this.item.detail = detail;
    this.item.busy = options.busy ?? false;
    this.item.severity = options.severity ?? vscode.LanguageStatusSeverity.Information;
    this.item.command = options.command ?? { title: 'Show Output', command: 'pesto.showOutputChannel' };
  }

  setUntrusted(): void {
    this.show('Restricted Mode', 'Trust this workspace to enable analysis, tasks and debugging.', {
      severity: vscode.LanguageStatusSeverity.Warning,
      command: { title: 'Manage Trust', command: 'workbench.trust.manage' },
    });
  }

  setMissingBinary(reason: string): void {
    this.show('Server not found', reason, { severity: vscode.LanguageStatusSeverity.Error });
  }

  setStarting(): void {
    this.show('Starting…', 'Connecting to the Starlark language server.', { busy: true });
  }

  setRestarting(): void {
    this.show('Restarting…', 'Reconnecting to the Starlark language server.', { busy: true });
  }

  setRunning(
    version?: string, source?: BinarySource, mode?: BazelWorkspaceMode,
    root?: string, workspace?: WorkspaceStatus, localOnly = false,
  ): void {
    if (!vscode.workspace.isTrusted) {
      this.setUntrusted();
      return;
    }

    // Local-only analysis deliberately skips Bazel. Its index can still load
    // or have incomplete coverage independently of Bazel's reported state.
    const bazel = localOnly ? undefined : workspace?.bazel;
    const retry = bazel === 'failed' || bazel === 'partial';
    const index = workspace?.index;
    const indexLabel = index && indexNames[index];
    let label = 'Ready';
    let detail = '';
    if (localOnly) {
      label = 'Local only';
      detail = 'Bazel and registry lookups off';
    } else if (retry) {
      label = bazel === 'failed' ? 'Bazel unavailable' : 'Limited Bazel results';
      detail = workspace?.message || 'Retry Bazel to refresh this workspace.';
    } else if (bazel === 'waiting') {
      label = 'Waiting for Bazel';
      detail = 'Local navigation is available.';
    } else if (index === 'loading' || index === 'partial') {
      label = indexNames[index];
      detail = index === 'partial' ? 'Some references may be missing.' : '';
    }

    const selectedRoot = workspace?.rootUri ? vscode.Uri.parse(workspace.rootUri).fsPath : root;
    const modeLabel = mode === 'bzlmod' ? 'Bzlmod' : mode === 'workspace' ? 'WORKSPACE' : undefined;
    this.show(label, [
      detail,
      bazel === 'ready' && 'Bazel ready',
      indexLabel !== label && indexLabel,
      source && serverNames[source],
      modeLabel,
      selectedRoot && 'Root ' + selectedRoot,
    ].filter(Boolean).join(' · '), {
      version,
      busy: !retry && (index === 'loading' || bazel === 'waiting'),
      severity: retry || index === 'partial'
        ? vscode.LanguageStatusSeverity.Warning : vscode.LanguageStatusSeverity.Information,
      command: retry
        ? { title: 'Retry Bazel', command: 'pesto.retryWorkspace' }
        : { title: 'Workspace Actions…', command: 'pesto.workspaceActions' },
    });
  }

  setStopped(): void {
    this.show('Stopped', 'Restart the server to restore navigation and diagnostics.', {
      severity: vscode.LanguageStatusSeverity.Warning,
      command: { title: 'Restart Server', command: 'pesto.restartServer' },
    });
  }

  setError(detail: string): void {
    this.show('Server error', detail, { severity: vscode.LanguageStatusSeverity.Error });
  }

  dispose(): void {
    this.item.dispose();
  }
}
