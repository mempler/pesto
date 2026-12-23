import * as assert from 'node:assert/strict';
import * as path from 'node:path';
import { describe, it } from 'node:test';
import {
  buildCheckArgs,
  buildDapArgs,
  buildServerArgs,
  expandPathVariables,
  PestoServerConfig,
} from '../src/config.js';

function defaultServerConfig(): PestoServerConfig {
  return {
    buildifierLintEnable: false,
    inlayHintsEnable: true,
    semanticTokensEnable: true,
    codeLensEnable: true,
    workspaceIndexingEnable: true,
    bcrNetworkEnable: true,
    inferCtxAttributesEnable: true,
    useCodeFlowAnalysisEnable: true,
    enableLabelCompletions: false,
    gotoDefinitionSkipReExports: false,
    analysisDebounceInterval: 250,
    stubPaths: [],
  };
}

describe('expandPathVariables', () => {
  it('expands home directory tilde', () => {
    assert.equal(expandPathVariables('~', '/ws', '/home/alice'), '/home/alice');
    assert.equal(
      expandPathVariables('~/bin/pesto', '/ws', '/home/alice'),
      path.join('/home/alice', 'bin/pesto'),
    );
  });

  it('expands ${workspaceFolder}', () => {
    assert.equal(
      expandPathVariables('${workspaceFolder}/tools/pesto', '/repo', '/home/alice'),
      '/repo/tools/pesto',
    );
  });

  it('trims whitespace and handles empty strings', () => {
    assert.equal(expandPathVariables('   ', '/repo', '/home/alice'), '');
    assert.equal(expandPathVariables('  /usr/bin/bazel  ', '/repo', '/home/alice'), '/usr/bin/bazel');
  });
});

describe('buildServerArgs', () => {
  it('returns only server subcommand for default config', () => {
    assert.deepEqual(buildServerArgs(defaultServerConfig(), '/ws', '/home/u'), ['server']);
  });

  it('maps every flag accurately when toggled', () => {
    const cfg: PestoServerConfig = {
      bazelPath: '${workspaceFolder}/tools/bazel',
      buildifierPath: '~/bin/buildifier',
      buildifierLintEnable: true,
      inlayHintsEnable: false,
      semanticTokensEnable: false,
      codeLensEnable: false,
      workspaceIndexingEnable: false,
      bcrNetworkEnable: false,
      inferCtxAttributesEnable: false,
      useCodeFlowAnalysisEnable: false,
      enableLabelCompletions: true,
      gotoDefinitionSkipReExports: true,
      analysisDebounceInterval: 100,
      stubPaths: ['${workspaceFolder}/stubs', '~/extra_stubs', '  '],
    };

    assert.deepEqual(buildServerArgs(cfg, '/ws', '/home/u'), [
      'server',
      '--bazel_path',
      '/ws/tools/bazel',
      '--buildifier_path',
      path.join('/home/u', 'bin/buildifier'),
      '--enable_buildifier_lint',
      '--disable_inlay_hints',
      '--disable_semantic_tokens',
      '--disable_code_lens',
      '--disable_workspace_indexing',
      '--disable_bcr_network',
      '--disable_infer_ctx_attributes',
      '--disable_code_flow_analysis',
      '--experimental_enable_label_completions',
      '--experimental_goto_definition_skip_re_exports',
      '--analysis_debounce_interval',
      '100',
      '--stub_paths',
      `/ws/stubs,${path.join('/home/u', 'extra_stubs')}`,
    ]);
  });

  it('normalizes invalid debounce intervals to default', () => {
    const cfg = defaultServerConfig();
    cfg.analysisDebounceInterval = -50;
    assert.deepEqual(buildServerArgs(cfg), ['server']);
  });
});

describe('buildDapArgs', () => {
  it('omits --bazel_path when empty', () => {
    assert.deepEqual(buildDapArgs(undefined), ['dap']);
    assert.deepEqual(buildDapArgs('  '), ['dap']);
  });

  it('includes expanded --bazel_path when provided', () => {
    assert.deepEqual(buildDapArgs('${workspaceFolder}/bazelw', '/ws', '/home/u'), [
      'dap',
      '--bazel_path',
      '/ws/bazelw',
    ]);
  });
});

describe('buildCheckArgs', () => {
  it('forwards the configured Bazel executable', () => {
    const cfg = defaultServerConfig();
    cfg.bazelPath = '${workspaceFolder}/bazelw';
    assert.deepEqual(buildCheckArgs(cfg, ['.'], '/ws'), [
      'check', '--bazel_path', '/ws/bazelw', '.',
    ]);
  });

  it('builds check command with inference flags, stubs, and paths', () => {
    const cfg = defaultServerConfig();
    cfg.inferCtxAttributesEnable = false;
    cfg.useCodeFlowAnalysisEnable = false;
    cfg.stubPaths = ['${workspaceFolder}/stubs'];

    assert.deepEqual(buildCheckArgs(cfg, ['${workspaceFolder}/pkg', ''], '/ws', '/home/u'), [
      'check',
      '--disable_infer_ctx_attributes',
      '--disable_code_flow_analysis',
      '--stub_paths',
      '/ws/stubs',
      '/ws/pkg',
    ]);
  });
});
