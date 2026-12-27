import js from '@eslint/js';
import globals from 'globals';

export default [
  js.configs.recommended,
  {
    languageOptions: {
      ecmaVersion: 2022,
      sourceType: 'module',
      globals: { ...globals.browser, ...globals.webextensions },
    },
    rules: {
      'no-unused-vars': ['error', { argsIgnorePattern: '^_' }],
      eqeqeq: ['error', 'always', { null: 'ignore' }],
      'prefer-const': 'error',
    },
  },
  {
    // Injected with chrome.scripting.executeScript, so it is a classic script.
    files: ['content/**/*.js'],
    languageOptions: { sourceType: 'script' },
  },
  {
    files: ['test/**/*.js', 'scripts/**/*.js', 'bench/**/*.js'],
    languageOptions: { globals: { ...globals.node } },
  },
  {
    // The frames benchmark page's worker scripts, classic scripts in a worker.
    files: ['bench/pages/frames/*.js'],
    languageOptions: { sourceType: 'script', globals: { ...globals.worker, ...globals.serviceworker } },
  },
  {
    // rrweb's own build, copied as it is (see scripts/vendor-rrweb.js).
    ignores: ['vendor/**'],
  },
];
