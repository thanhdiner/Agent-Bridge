// Bootstrap only the pinned Hybrid provider for a browser with isolated contexts.
// Keep the packaged CLI, tool schemas and handlers, and adapt its Chromium
// context binding in memory. The published packages on disk are untouched.
const { createHash } = require('node:crypto');
const { readFileSync } = require('node:fs');
const { createRequire, Module } = require('node:module');
const { dirname } = require('node:path');
const { compileFunction } = require('node:vm');

const [, entry, id, mode, ...args] = process.argv;
if (!id || !['default', 'isolated'].includes(mode))
  throw new Error('Invalid AgentBridge BrowserContext binding');

const cliRequire = createRequire(entry);
const filename = cliRequire.resolve('playwright-core/lib/coreBundle');
const bytes = readFileSync(filename);
const digest = createHash('sha256').update(bytes).digest('hex');
if (cliRequire('./package.json').version !== '0.0.86' ||
    digest !== 'ca14765f60a3bb3976ccd698f2d5dccf440fcec74c1ca0a1d12f637abea48194')
  throw new Error('Unsupported Playwright bundle for AgentBridge BrowserContext binding');

let source = bytes.toString('utf8');
function insert(needle, replacement) {
  const first = source.indexOf(needle);
  if (first < 0 || source.indexOf(needle, first + needle.length) >= 0)
    throw new Error('Ambiguous Playwright BrowserContext integration point');
  source = source.slice(0, first) + replacement + source.slice(first + needle.length);
}

// In connectOverCDP the default context is the context the MCP backend receives.
// Its CDP operations must use the borrowed context ID, including cookies and
// new pages. The real default Chrome context still uses an omitted ID.
insert('browser._defaultContext = new CRBrowserContext(browser, void 0, options.persistent);',
  'browser._defaultContext = new CRBrowserContext(browser, agentBridgeContext.isolated ? agentBridgeContext.id : void 0, options.persistent);');
insert('context = this._defaultContext;\n        }\n        if (targetInfo.type === "other"',
  'context = targetInfo.browserContextId === agentBridgeContext.id ? this._defaultContext : null;\n        }\n        if (targetInfo.type === "other"');

// MCP owns its connection to a borrowed context. Rust owns the context, so
// provider shutdown must neither dispose it nor close its pages.
insert('testDebug3("close browser");\n            await browserContext.close().catch(() => {\n            });',
  'testDebug3("disconnect from AgentBridge browser");');
insert('const crashed = this._currentTab?.crashed;',
  'if (!this._currentTab || this._currentTab.crashed) throw new Error("The expected AgentBridge tab is unavailable");\n        const crashed = this._currentTab?.crashed;');

// A page CDP session can still discover other targets in Chrome. Keep the
// identity probe available without granting browser-wide CDP in scoped mode.
insert('const crBrowser = this._object;\n        return { session: new CDPSessionDispatcher(this, await progress2.race(crBrowser.newBrowserCDPSession())) };',
  'throw new Error("Browser-wide CDP is unavailable in a scoped AgentBridge context");');
insert('return { result: await this._object.send(progress2, params2.method, params2.params) };',
  'if (params2.method !== "Target.getTargetInfo" || Object.keys(params2.params ?? {}).length) throw new Error("Only the current target identity is available through scoped CDP");\n        return { result: await this._object.send(progress2, params2.method, params2.params) };');

const bundle = new Module(filename, module);
bundle.filename = filename;
require.cache[filename] = bundle;
process.argv = [process.execPath, entry, ...args];
compileFunction(source, ['exports', 'require', 'module', '__filename', '__dirname', 'agentBridgeContext'], { filename })(
  bundle.exports, createRequire(filename), bundle, filename, dirname(filename), Object.freeze({ id, isolated: mode === 'isolated' })
);
bundle.loaded = true;
require(entry);
