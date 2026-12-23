import * as vscode from 'vscode';
import type { LanguageClient } from 'vscode-languageclient/node';
import type { PestoClientManager } from './client.js';

export interface WorkspaceStatus {
  rootUri: string;
  bazel: 'waiting' | 'ready' | 'partial' | 'failed';
  message: string;
  index: 'loading' | 'ready' | 'partial' | 'disabled';
  revision: number;
  repositories: string[];
}

export interface Location {
  uri: string;
  range: {
    start: { line: number; character: number };
    end: { line: number; character: number };
  };
}

export interface IndexedTarget {
  repository: string;
  rootUri: string;
  package: string;
  name: string;
  label: string;
  ruleKind?: string;
  location?: Location;
  confirmed: boolean;
}

export interface TypeExplanation {
  inferredType: string;
  evidence: string[];
  declaration?: Location;
  unknownReason?: string;
}

export interface LabelResolution {
  label?: string;
  message: string;
  repositoryUri?: string;
  location?: Location;
}

export interface TargetsRequest {
  repository: string;
  package?: string;
  search?: string;
  offset?: number;
}

export interface TargetsPage {
  packages: string[];
  targets: IndexedTarget[];
  total: number;
  revision: number;
  partial: boolean;
}

export function supportsWorkspaceIndex(client: LanguageClient): boolean {
  return client.initializeResult?.capabilities.experimental?.pestoWorkspaceIndex === true;
}

export function indexClient(manager: PestoClientManager, uri: vscode.Uri): LanguageClient | undefined {
  if (!vscode.workspace.isTrusted || uri.scheme !== 'file') {
    return undefined;
  }
  const client = manager.getClientForUri(uri);
  return client && supportsWorkspaceIndex(client) ? client : undefined;
}

export function cursorParams(editor: vscode.TextEditor) {
  const { line, character } = editor.selection.active;
  return { textDocument: { uri: editor.document.uri.toString() }, position: { line, character } };
}

export function requestPage(client: LanguageClient, params: TargetsRequest): Promise<TargetsPage> {
  return client.sendRequest<TargetsPage>('pesto/targets', { ...params, limit: 100 });
}

export function isTestRule(kind?: string): boolean {
  return kind === 'test_suite' || Boolean(kind?.endsWith('_test'));
}

export function isBinaryRule(kind?: string): boolean {
  return Boolean(kind?.endsWith('_binary'));
}

// A discovered target must be one absolute label, never a flag, target
// pattern, relative path or command. User-entered patterns are independent.
export function validPackage(pkg: string): boolean {
  return pkg === '' || validLabelPath(pkg);
}

function validLabelPath(value: string): boolean {
  return !/[:*\\\s\x00-\x1f]/.test(value) &&
    value.split('/').every((part) => part && part !== '.' && part !== '..' && part !== '...');
}

export function validTargetLabel(label: string): boolean {
  const [pkg, name, ...extra] = label.split(':');
  return !!pkg?.startsWith('//') && validPackage(pkg.slice(2)) && !!name &&
    validLabelPath(name) && extra.length === 0;
}

export function targetInRoot(target: IndexedTarget, root: string): boolean {
  const uri = vscode.Uri.parse(target.rootUri);
  return uri.scheme === 'file' && uri.fsPath === root && validTargetLabel(target.label) &&
    target.label === '//' + target.package + ':' + target.name;
}
