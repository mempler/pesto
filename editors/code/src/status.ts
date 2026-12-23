import * as vscode from 'vscode';
import { BazelWorkspaceMode } from './bazel.js';
import { BinarySource } from './binary.js';
import type { WorkspaceStatus } from './workspaceIndex.js';
import { PESTO_DOCUMENT_SELECTOR } from './util.js';

export class StatusController implements vscode.Disposable {
  private readonly item: vscode.LanguageStatusItem;

  constructor() {
    this.item = vscode.languages.createLanguageStatusItem(
      'pesto.serverStatus',
      PESTO_DOCUMENT_SELECTOR,
    );
    this.item.name = 'Pesto Language Server';
    this.setStarting();
  }

  setUntrusted(): void {
    this.item.text = 'Pesto: Restricted';
    this.item.detail = 'Workspace is untrusted';
    this.item.busy = false;
    this.item.severity = vscode.LanguageStatusSeverity.Warning;
    this.item.command = {
      title: 'Manage Trust',
      command: 'workbench.trust.manage',
    };
  }

  setMissingBinary(reason: string): void {
    this.item.text = 'Pesto: Binary Missing';
    this.item.detail = reason;
    this.item.busy = false;
    this.item.severity = vscode.LanguageStatusSeverity.Error;
    this.item.command = {
      title: 'Show Output',
      command: 'pesto.showOutputChannel',
    };
  }

  setStarting(): void {
    this.item.text = 'Pesto: Starting...';
    this.item.detail = 'Starting Bazel Starlark language server';
    this.item.busy = true;
    this.item.severity = vscode.LanguageStatusSeverity.Information;
    this.item.command = {
      title: 'Show Output',
      command: 'pesto.showOutputChannel',
    };
  }

  setRestarting(): void {
    this.item.text = 'Pesto: Restarting...';
    this.item.detail = 'Restarting Bazel Starlark language server';
    this.item.busy = true;
    this.item.severity = vscode.LanguageStatusSeverity.Information;
    this.item.command = {
      title: 'Show Output',
      command: 'pesto.showOutputChannel',
    };
  }

  setRunning(
    version?: string, source?: BinarySource, mode?: BazelWorkspaceMode,
    root?: string, workspace?: WorkspaceStatus, localOnly = false,
  ): void {
    this.item.text = version ? 'Pesto ' + version : 'Pesto: Ready';
    const modeLabel = mode === 'bzlmod' ? 'Bzlmod' : mode === 'workspace' ? 'WORKSPACE' : undefined;
    const selectedRoot = workspace ? vscode.Uri.parse(workspace.rootUri).fsPath : root;
    this.item.detail = [
      selectedRoot, modeLabel, source,
      workspace && 'Bazel ' + workspace.bazel,
      workspace && 'Index ' + workspace.index,
      workspace?.message,
    ].filter(Boolean).join(' · ');
    this.item.busy = workspace?.index === 'loading' || workspace?.bazel === 'waiting';
    const failed = workspace?.bazel === 'failed';
    const partial = workspace?.index === 'partial' || workspace?.bazel === 'partial';
    this.item.severity = failed || partial
      ? vscode.LanguageStatusSeverity.Warning : vscode.LanguageStatusSeverity.Information;
    this.item.command = !localOnly && (failed || workspace?.bazel === 'partial')
      ? { title: 'Retry Bazel', command: 'pesto.retryWorkspace' }
      : { title: 'Show Output', command: 'pesto.showOutputChannel' };
  }

  setStopped(): void {
    this.item.text = 'Pesto: Stopped';
    this.item.detail = 'Language server is stopped';
    this.item.busy = false;
    this.item.severity = vscode.LanguageStatusSeverity.Warning;
    this.item.command = {
      title: 'Restart Server',
      command: 'pesto.restartServer',
    };
  }

  setError(detail: string): void {
    this.item.text = 'Pesto: Error';
    this.item.detail = detail;
    this.item.busy = false;
    this.item.severity = vscode.LanguageStatusSeverity.Error;
    this.item.command = {
      title: 'Show Output',
      command: 'pesto.showOutputChannel',
    };
  }

  dispose(): void {
    this.item.dispose();
  }
}
