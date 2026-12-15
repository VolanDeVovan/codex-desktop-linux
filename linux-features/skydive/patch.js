"use strict";

const fs = require("node:fs");
const path = require("node:path");

// Skydive on Linux: the official Linux build ships no Skydive code at all
// (no helper controller, no settings page), so this feature adds its own.
//
// - main bundle: one fetch route for the webview, the settings socket of
//   the macOS helper protocol, and the helper's lifecycle;
// - webview runtime entry: a custom element that draws the settings;
// - General settings page: that element as the first child of the page.

const HANDLER_NAME = "linux-skydive";
const RUNTIME_VERSION = "codex-linux-skydive-settings-v1";
const SETTINGS_ELEMENT = "codex-linux-skydive-settings";
const SETTINGS_COMPONENT = "codexLinuxSkydiveSettings";

function warn(message, patchName) {
  console.warn(`WARN: ${message} - skipping ${patchName}`);
}

function count(source, needle) {
  return source.split(needle).length - 1;
}

// The runtime sources are kept as readable files and injected as one line:
// they hold no line comments and end every statement explicitly.
function inlineSource(file) {
  return fs
    .readFileSync(path.join(__dirname, file), "utf8")
    .replace(/\/\*[\s\S]*?\*\//g, "")
    .split("\n")
    .map((line) => line.trim())
    .filter((line) => line.length > 0)
    .join(" ");
}

// Since 26.1209 webview HTTP requests reach the main process through the
// per-window HTTP fetch service, which calls the fetch wrapper's
// `async fetchHttp(requestId,request,signal,...)`. Its first statement serves
// the dictation route inline and answers with `{response}` or an error
// envelope. Skydive routes its own single URL ahead of that statement. Other
// Linux routes may already sit there as `/*codex-linux-<id>-route*/`
// statements; the entry tolerates them in any order.
const FETCH_ROUTE_URL = `vscode://codex/${HANDLER_NAME}`;
const FETCH_ROUTE_MARKER = "/*codex-linux-skydive-route*/";
const FETCH_ROUTE_HELPER = "function codexLinuxSkydiveFetch(";
const FETCH_REQUEST_ENTRY =
  /async fetchHttp\(([A-Za-z_$][\w$]*),([A-Za-z_$][\w$]*),([A-Za-z_$][\w$]*)(?:,[A-Za-z_$][\w$]*)*\)\{(?=(?:\/\*codex-linux-[a-z-]+-route\*\/[^\n]{0,4000}?)?if\(\2\.url===[A-Za-z_$][\w$]*(?:\.[A-Za-z_$][\w$]*)?\)return this\.getDictationStreamConnectInfo\(\1,\2,\3\);)/g;
const DICTATION_RESPONSE_METHOD =
  /async getDictationStreamConnectInfo\([A-Za-z_$][\w$]*,[A-Za-z_$][\w$]*,[A-Za-z_$][\w$]*\)\{/g;

function findFetchRequestEntry(source) {
  const entries = Array.from(source.matchAll(FETCH_REQUEST_ENTRY));
  const responders = Array.from(source.matchAll(DICTATION_RESPONSE_METHOD));
  if (entries.length !== 1 || responders.length !== 1) return null;
  // The dictation responder must answer with a `{response}` object and the
  // fetch-response error envelope; Skydive answers in the same shapes.
  const responderStart = responders[0].index;
  const responderBody = source.slice(responderStart, responderStart + 2000);
  if (
    !responderBody.includes("{response:Response.json(") ||
    !responderBody.includes('{type:"fetch-response",responseType:"error",')
  ) {
    return null;
  }
  const match = entries[0];
  return { insertAt: match.index + match[0].length, requestIdVar: match[1], requestVar: match[2], signalVar: match[3] };
}

function fetchRouteSource(requestIdVar, requestVar, signalVar) {
  return `${FETCH_ROUTE_MARKER}if(${JSON.stringify(FETCH_ROUTE_URL)}===${requestVar}?.url)return codexLinuxSkydiveFetch(${requestIdVar},${requestVar},${signalVar});`;
}

function applyMainBundlePatch(source) {
  const routeCount = count(source, FETCH_ROUTE_MARKER);
  const helperCount = count(source, FETCH_ROUTE_HELPER);
  if (routeCount === 1 && helperCount === 1) {
    return source;
  }
  if (routeCount !== 0 || helperCount !== 0) {
    warn("Found a partial or duplicate Skydive fetch route", "Skydive main-bundle patch");
    return source;
  }
  const entry = findFetchRequestEntry(source);
  if (entry == null) {
    warn("Could not find unique desktop fetch request entry", "Skydive main-bundle patch");
    return source;
  }
  const routed = `${source.slice(0, entry.insertAt)}${fetchRouteSource(entry.requestIdVar, entry.requestVar, entry.signalVar)}${source.slice(entry.insertAt)}`;
  const helperInsertAt = routed.startsWith(`"use strict";`)
    ? `"use strict";`.length
    : routed.startsWith(`'use strict';`)
      ? `'use strict';`.length
      : 0;
  return routed.slice(0, helperInsertAt) + inlineSource("main-runtime.js") + routed.slice(helperInsertAt);
}

// The webview runtime is appended to the rspack runtime entry chunks: the
// chunks that own the chunked host-message decoder and export the webpack
// require function. Each entry also defines the module exporting the desktop
// `appServices` getter; the runtime resolves it through the entry's own
// require binding at call time.
const RUNTIME_ENTRY_NEEDLES = ["codex-host-chunked-message-v1", "as __webpack_require__}"];
const RUNTIME_ENTRY_EXPORT = /export\{([A-Za-z_$][\w$]*) as __webpack_require__\}/g;
const APP_SERVICES_MODULE =
  /(?<=[{,])([A-Za-z0-9_$]+)\([A-Za-z_$][\w$]*,([A-Za-z_$][\w$]*),([A-Za-z_$][\w$]*)\)\{let [A-Za-z_$][\w$]*(?:,[A-Za-z_$][\w$]*)*;(?:\3\.r\(\2\),)?\3\.d\(\2,\{(?:[A-Za-z_$][\w$]*:\(\)=>[A-Za-z_$][\w$]*,)*appServices:\(\)=>/g;

function runtimeEntryServicesModule(source) {
  const exports = Array.from(source.matchAll(RUNTIME_ENTRY_EXPORT));
  const modules = Array.from(source.matchAll(APP_SERVICES_MODULE));
  if (exports.length !== 1 || modules.length !== 1 || !source.includes(RUNTIME_ENTRY_NEEDLES[0])) return null;
  return `${exports[0][1]}(${JSON.stringify(modules[0][1])})`;
}

function webviewRuntimeSource(servicesModule) {
  return inlineSource("webview-runtime.js").replace("__SERVICES__", () => servicesModule);
}

function applyRuntimeEntryPatch(source) {
  if (source.includes(RUNTIME_VERSION)) return source;
  const servicesModule = runtimeEntryServicesModule(source);
  if (servicesModule == null) {
    warn("Could not find rspack webview runtime entry contract", "Skydive webview runtime patch");
    return source;
  }
  return `${source}\n${webviewRuntimeSource(servicesModule)}`;
}

// Settings: the official General settings page wraps its content in a page
// component titled by the `general-settings` slug. Skydive leads the page
// children with one custom element, named through a module-level binding the
// way other Linux settings features name their components; the webview
// runtime defines the element and owns its DOM.
const GENERAL_SETTINGS_PAGE_NEEDLES = ['slug:"general-settings"', '"settings.general.groupTitle"'];
const GENERAL_SETTINGS_PAGE_TITLE =
  /\(0,([A-Za-z_$][\w$]*)\.jsx\)\([A-Za-z_$][\w$]*(?:\.[A-Za-z_$][\w$]*)?,\{slug:"general-settings"\}\)/g;
const SETTINGS_BINDING = `;var ${SETTINGS_COMPONENT}=${JSON.stringify(SETTINGS_ELEMENT)};`;

function escapeRegExp(value) {
  return value.replace(/[.*+?^${}()|[\]\\]/g, "\\$&");
}

function inspectGeneralSettingsPage(source) {
  const pages = [];
  for (const title of source.matchAll(GENERAL_SETTINGS_PAGE_TITLE)) {
    const jsx = escapeRegExp(title[1]);
    const bodyStart = title.index + title[0].length;
    const nextFunction = source.indexOf("function ", bodyStart);
    const body = source.slice(bodyStart, nextFunction === -1 ? source.length : nextFunction);
    // The page children: Linux settings components first, then the page
    // content and anything other features put after it.
    const pageCall = new RegExp(
      `\\(0,${jsx}\\.jsxs\\)\\([A-Za-z_$][\\w$]*(?:\\.[A-Za-z_$][\\w$]*)?,\\{(?:overview:[A-Za-z_$][\\w$]*,)?title:[A-Za-z_$][\\w$]*,children:\\[((?:\\(0,${jsx}\\.jsx\\)\\(codexLinux[A-Za-z]+,\\{\\}\\),)*)[A-Za-z_$][\\w$]*,`,
      "g",
    );
    for (const call of body.matchAll(pageCall)) {
      pages.push({
        jsx: title[1],
        patched: call[1].includes(`(${SETTINGS_COMPONENT},{})`),
        insertAt: bodyStart + call.index + call[0].indexOf("children:[") + "children:[".length,
      });
    }
  }
  const useCount = count(source, `(${SETTINGS_COMPONENT},{})`);
  const bindingCount = count(source, SETTINGS_BINDING);
  if (pages.length !== 1) return { state: "invalid" };
  const [page] = pages;
  if (page.patched && useCount === 1 && bindingCount === 1) return { state: "patched", page };
  if (!page.patched && useCount === 0 && bindingCount === 0) return { state: "unpatched", page };
  return { state: "invalid" };
}

function matchesGeneralSettingsPageContract(source) {
  return inspectGeneralSettingsPage(source).state !== "invalid";
}

function applyGeneralSettingsPatch(source) {
  const contract = inspectGeneralSettingsPage(source);
  if (contract.state === "patched") return source;
  if (contract.state !== "unpatched") {
    warn("Could not find unique General settings page contract", "Skydive settings patch");
    return source;
  }
  const { insertAt, jsx } = contract.page;
  const mounted = `${source.slice(0, insertAt)}(0,${jsx}.jsx)(${SETTINGS_COMPONENT},{}),${source.slice(insertAt)}`;
  // Keep a trailing source map comment last.
  const map = mounted.lastIndexOf("\n//# sourceMappingURL=");
  return map === -1
    ? `${mounted}\n${SETTINGS_BINDING}`
    : `${mounted.slice(0, map)}\n${SETTINGS_BINDING}${mounted.slice(map)}`;
}

module.exports = {
  applyGeneralSettingsPatch,
  applyMainBundlePatch,
  applyRuntimeEntryPatch,
  matchesGeneralSettingsPageContract,
  descriptors: [
    {
      id: "main-handler",
      phase: "main-bundle",
      order: 20700,
      ciPolicy: "optional",
      apply: applyMainBundlePatch,
    },
    {
      id: "webview-runtime",
      phase: "webview-asset",
      order: 20710,
      ciPolicy: "optional",
      assetNeedles: RUNTIME_ENTRY_NEEDLES,
      missingDescription: "rspack webview runtime entry",
      skipDescription: "Skydive webview runtime patch",
      apply: applyRuntimeEntryPatch,
    },
    {
      id: "settings",
      phase: "webview-asset",
      order: 20720,
      ciPolicy: "optional",
      assetNeedles: GENERAL_SETTINGS_PAGE_NEEDLES,
      assetMatch: matchesGeneralSettingsPageContract,
      missingDescription: "General settings page bundle",
      skipDescription: "Skydive settings patch",
      apply: applyGeneralSettingsPatch,
    },
  ],
};
