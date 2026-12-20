import * as vscode from 'vscode';
import { BazelWorkspaceMode } from './bazel.js';
import { BinarySource } from './binary.js';
import { STARLARK_DOCUMENT_SELECTOR } from './util.js';

export class StatusController implements vscode.Disposable {
  private readonly item: vscode.LanguageStatusItem;

  constructor() {
    this.item = vscode.languages.createLanguageStatusItem(
      'pesto.serverStatus',
      STARLARK_DOCUMENT_SELECTOR,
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

  setRunning(version?: string, source?: BinarySource, workspaceMode?: BazelWorkspaceMode): void {
    this.item.text = version ? `Pesto ${version}` : 'Pesto: Ready';
    const modeLabel =
      workspaceMode === 'bzlmod'
        ? 'Bzlmod'
        : workspaceMode === 'workspace'
          ? 'WORKSPACE'
          : undefined;
    const details = [modeLabel, source].filter((part): part is string => Boolean(part));
    this.item.detail =
      details.length > 0
        ? `Language server running (${details.join(', ')})`
        : 'Language server running';
    this.item.busy = false;
    this.item.severity = vscode.LanguageStatusSeverity.Information;
    this.item.command = {
      title: 'Show Output',
      command: 'pesto.showOutputChannel',
    };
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
