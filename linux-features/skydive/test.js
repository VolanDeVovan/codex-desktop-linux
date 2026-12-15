#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const {
  applyMainBundlePatch,
  applyRuntimeEntryPatch,
  applySettingsPatch,
  applySidebarButtonPatch,
  descriptors,
  rspackModules,
} = require("./patch.js");
const readAloud = require("../read-aloud/patch.js");

// Current official desktop fetch wrapper shape (26.1209 rspack main chunk).
const MAIN_FIXTURE =
  '"use strict";const tg={ZxX:"/codex/dictation-stream-connect-info"};class Ra{options;constructor(e){this.options=e}createHttpFetchService(e,t){return{fetch:(e,r,i,n)=>this.fetchHttp(e,r,i,n,t())}}async fetchHttp(e,t,r,i,n){if(t.url===tg.ZxX)return this.getDictationStreamConnectInfo(e,t,r);throw Error("HTTP requests must use the desktop network.")}async getDictationStreamConnectInfo(e,t,r){try{if(r.throwIfAborted(),"POST"!==t.method)throw Error("Dictation connection setup requires POST.");return{response:Response.json({websocketUrl:"wss://example.invalid/"})}}catch(t){return{type:"fetch-response",responseType:"error",requestId:e,status:r.aborted?499:432,error:t instanceof Error?t.message:"Failed to prepare dictation stream connection."}}}}';

function warnings(fn) {
  const original = console.warn;
  const seen = [];
  console.warn = (...args) => seen.push(args.join(" "));
  try {
    return { result: fn(), seen };
  } finally {
    console.warn = original;
  }
}

function twice(fn, source) {
  const patched = fn(source);
  assert.notEqual(patched, source);
  assert.equal(fn(patched), patched);
  return patched;
}

test("descriptors follow the feature contract", () => {
  assert.deepEqual(
    descriptors.map((descriptor) => [descriptor.id, descriptor.phase, descriptor.ciPolicy]),
    [
      ["main-handler", "main-bundle", "optional"],
      ["webview-runtime", "webview-asset", "optional"],
      ["settings-section", "extracted-app:post-webview", "optional"],
      ["sidebar-button", "extracted-app:post-webview", "optional"],
    ],
  );
  const feature = JSON.parse(fs.readFileSync(path.join(__dirname, "feature.json"), "utf8"));
  assert.equal(feature.id, "skydive");
  assert.equal(feature.defaultEnabled, false);
});

test("main bundle gets one route ahead of the dictation route, once", () => {
  const patched = twice(applyMainBundlePatch, MAIN_FIXTURE);
  assert.match(
    patched,
    /async fetchHttp\(e,t,r,i,n\)\{\/\*codex-linux-skydive-route\*\/if\("vscode:\/\/codex\/linux-skydive"===t\?\.url\)return codexLinuxSkydiveFetch\(e,t,r\);if\(t\.url===tg\.ZxX\)/,
  );
  assert.ok(patched.startsWith('"use strict";var codexLinuxSkydiveRuntime'));
  assert.ok(!patched.includes("\n"), "the injected runtime stays on one line");
  new Function(patched.replace('"use strict";', ""));
});

test("main bundle route coexists with read aloud in either order", () => {
  const source = `let c=require(\`electron\`);${MAIN_FIXTURE.replace('"use strict";', "")}`;
  for (const order of [
    [applyMainBundlePatch, readAloud.applyMainBundlePatch],
    [readAloud.applyMainBundlePatch, applyMainBundlePatch],
  ]) {
    const patched = order.reduce((text, apply) => apply(text), source);
    assert.equal(patched.split("/*codex-linux-skydive-route*/").length, 2);
    assert.equal(patched.split("/*codex-linux-read-aloud-route*/").length, 2);
    assert.equal(order.reduce((text, apply) => apply(text), patched), patched);
  }
});

test("main bundle patch fails closed when the fetch entry drifts", () => {
  for (const drifted of [
    MAIN_FIXTURE.replace("async fetchHttp(e,t,r,i,n){if(t.url===tg.ZxX)", "async fetchHttp(e,t,r,i,n){if(t.url!==tg.ZxX)"),
    MAIN_FIXTURE.replace("{response:Response.json(", "{reply:Response.json("),
    `${MAIN_FIXTURE}/*codex-linux-skydive-route*/`,
  ]) {
    const { result, seen } = warnings(() => applyMainBundlePatch(drifted));
    assert.equal(result, drifted);
    assert.equal(seen.length, 1);
  }
});

// A stand-in for the helper: speaks the settings-socket protocol.
const FAKE_HELPER = `#!/usr/bin/env node
const net = require("node:net");
const socket = net.connect(process.env.SKYDIVE_SETTINGS_SOCKET, () => {
  socket.write(process.env.SKYDIVE_SETTINGS_TOKEN + "\\n");
  socket.write(JSON.stringify({ sequence: -1, visible: false, working: false, settingsReady: true, canReopen: true }) + "\\n");
});
let instructions = "old", buffer = "";
socket.setEncoding("utf8");
socket.on("data", (chunk) => {
  buffer += chunk;
  let end;
  while ((end = buffer.indexOf("\\n")) >= 0) {
    const message = JSON.parse(buffer.slice(0, end));
    buffer = buffer.slice(end + 1);
    if (message.sequence === 0) {
      if (message.open) socket.write(JSON.stringify({ sequence: -1, visible: true, working: false, settingsReady: true, canReopen: true }) + "\\n");
      continue;
    }
    if (message.id === "bad") { socket.write(JSON.stringify({ sequence: message.sequence, error: "This setting is no longer available." }) + "\\n"); continue; }
    if (message.id === "customInstructions") instructions = message.value;
    socket.write(JSON.stringify({ sequence: message.sequence, sections: [{ title: "Skydive", controls: [{ id: "customInstructions", kind: "text", value: instructions, args: process.argv.slice(2), codex: process.env.CODEX_CLI_PATH }] }] }) + "\\n");
  }
});
socket.on("close", () => process.exit(0));
`;

async function withHost(run) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "codex-skydive-test-"));
  const resources = path.join(root, "resources");
  fs.mkdirSync(path.join(resources, "native"), { recursive: true });
  fs.writeFileSync(path.join(resources, "native", "codex-skydive-linux"), FAKE_HELPER, { mode: 0o755 });
  const quit = [];
  const scripts = [];
  const electron = {
    app: { on: (name, fn) => name === "will-quit" && quit.push(fn), whenReady: () => new Promise(() => {}) },
    BrowserWindow: {
      getFocusedWindow: () => null,
      getAllWindows: () => [
        {
          isDestroyed: () => false,
          isVisible: () => true,
          isMinimized: () => false,
          show() {},
          focus() {},
          webContents: { executeJavaScript: (script) => (scripts.push(script), Promise.resolve()) },
        },
      ],
    },
  };
  const fakeProcess = {
    platform: "linux",
    type: "browser",
    resourcesPath: resources,
    env: { ...process.env, HOME: root, XDG_RUNTIME_DIR: root, XDG_STATE_HOME: path.join(root, "state"), XDG_CONFIG_HOME: path.join(root, "config") },
  };
  delete fakeProcess.env.CODEX_CLI_PATH;
  delete fakeProcess.env.CODEX_SKYDIVE_LINUX_HELPER;
  const patched = applyMainBundlePatch(MAIN_FIXTURE).replace('"use strict";', "");
  const { fetch, host } = new Function(
    "require",
    "process",
    `${patched};return{fetch:codexLinuxSkydiveFetch,host:codexLinuxSkydiveHost};`,
  )((name) => (name === "electron" ? electron : require(name)), fakeProcess);
  const call = async (body, method = "POST") => {
    const reply = await fetch("request-1", { method, body: JSON.stringify(body) }, new AbortController().signal);
    return reply.response ? reply.response.json() : reply;
  };
  try {
    await run({ call, host, root, scripts });
  } finally {
    for (const fn of quit) fn();
    fs.rmSync(root, { recursive: true, force: true });
  }
}

test("main runtime starts the helper and relays settings over the socket", async () => {
  await withHost(async ({ call, host, root }) => {
    assert.deepEqual(await call({ action: "state" }), {
      version: 0,
      installed: true,
      running: false,
      launcher: { visible: false, working: false, settingsReady: false, canReopen: false },
    });
    const first = await call({ action: "settings", refresh: true });
    const [control] = first.sections[0].controls;
    assert.equal(control.value, "old");
    assert.deepEqual(control.args, ["run", "--background"]);
    assert.equal(control.codex, path.join(root, "resources", "codex"));
    const socketDir = host().state.dir;
    assert.equal(fs.statSync(socketDir).mode & 0o777, 0o700);

    const saved = await call({ action: "settings", id: "customInstructions", value: "Mod+T opens a terminal" });
    assert.equal(saved.sections[0].controls[0].value, "Mod+T opens a terminal");
    assert.deepEqual(await call({ action: "settings", id: "bad", value: "" }), {
      error: "This setting is no longer available.",
    });

    // The sidebar button waits on the version it has; the helper's report
    // of the shown composer answers it.
    const before = await call({ action: "state" });
    assert.equal(before.running, true);
    assert.equal(before.launcher.visible, false);
    const waiting = call({ action: "state", since: before.version });
    let answered = false;
    waiting.then(() => (answered = true));
    await new Promise((r) => setTimeout(r, 50));
    assert.equal(answered, false);
    assert.deepEqual(await call({ action: "open" }), { ok: true });
    const after = await waiting;
    assert.equal(after.launcher.visible, true);
    assert.ok(after.version > before.version);
    assert.equal((await call({ action: "state", since: before.version })).version, after.version);

    assert.equal((await call({ action: "nope" })).error, "Unknown Skydive request");
    assert.equal((await call({ action: "state" }, "GET")).error, "Skydive requests require POST");
  });
});

test("main runtime trusts only the helper that knows the token", async () => {
  await withHost(async ({ call, host, scripts }) => {
    await call({ action: "settings", refresh: true });
    const state = host().state;
    const helper = state.client;
    const lines = (socket) =>
      new Promise((resolve) => {
        socket.on("close", () => resolve("closed"));
        setTimeout(() => resolve("open"), 150);
      });
    const stranger = net.connect(path.join(state.dir, "settings.sock"));
    stranger.write("guess\nopen-settings\n");
    assert.equal(await lines(stranger), "closed");
    assert.equal(state.client, helper);
    assert.deepEqual(scripts, []);

    // The helper asks for its settings page: Settings → Skydive opens.
    const friend = net.connect(path.join(state.dir, "settings.sock"));
    friend.write(`${state.token}\nopen-settings\n`);
    assert.equal(await lines(friend), "open");
    assert.equal(scripts.length, 1);
    assert.match(scripts[0], /navigate-to-route.*"\/settings\/native-companion"/);
    friend.destroy();
  });
});

test("main runtime reports a missing helper", async () => {
  await withHost(async ({ call, root }) => {
    fs.rmSync(path.join(root, "resources", "native", "codex-skydive-linux"));
    assert.equal((await call({ action: "state" })).installed, false);
    assert.equal((await call({ action: "settings", refresh: true })).error, "The Skydive helper is not installed");
  });
});

function runtimeEntryFixture() {
  return 'var e,a,c,u={Gav4(e,a,c){let f="codex-host-chunked-message-v1"},GaA7(e,a,c){let d,f;c.r(a),c.d(a,{appHost:()=>d,appServices:()=>f},{setAppServices:function(e){f=e}})}};var v=function(e){return u[e]};export{v as __webpack_require__};\n//# sourceMappingURL=357055.09aab3f377.js.map';
}

test("webview runtime is appended to the runtime entry, once", () => {
  const patched = twice(applyRuntimeEntryPatch, runtimeEntryFixture());
  assert.match(patched, /return \(v\("GaA7"\)\)\?\.appServices\?\.httpFetch \?\? null;/);
  assert.ok(!patched.includes("__SERVICES__"));
  for (const drifted of [
    runtimeEntryFixture().replace("appServices:()=>f", "services:()=>f"),
    runtimeEntryFixture().replace("export{v as __webpack_require__};", ""),
  ]) {
    const { result, seen } = warnings(() => applyRuntimeEntryPatch(drifted));
    assert.equal(result, drifted);
    assert.equal(seen.length, 1);
  }
});

// Just enough DOM for the settings element.
function fakeDom() {
  class Element {
    constructor(tag) {
      this.tagName = tag;
      this.children = [];
      this.attributes = {};
      this.dataset = {};
      this.listeners = {};
      this.textContent = "";
      this.value = "";
    }
    setAttribute(name, value) {
      this.attributes[name] = String(value);
      if (name === "disabled") this.disabled = true;
      if (name === "hidden") this.hidden = true;
    }
    appendChild(child) {
      this.children.push(child);
      return child;
    }
    replaceChildren(...children) {
      this.children = children;
    }
    get childNodes() {
      return this.children;
    }
    addEventListener(name, fn) {
      this.listeners[name] = fn;
    }
    find(predicate) {
      if (predicate(this)) return this;
      for (const child of this.children) {
        const hit = child.find(predicate);
        if (hit) return hit;
      }
      return null;
    }
    text() {
      return [this.textContent, ...this.children.map((child) => child.text())].join(" ");
    }
  }
  const defined = {};
  const document = {
    head: new Element("head"),
    createElement: (tag) => new Element(tag),
    getElementById: () => null,
  };
  return { Element, defined, document, customElements: { get: (tag) => defined[tag], define: (tag, cls) => (defined[tag] = cls) } };
}

test("settings element draws the helper's controls and saves changes", async () => {
  const dom = fakeDom();
  const requests = [];
  let instructions = "This is niri.";
  const sections = () => [
    {
      title: "Skydive",
      controls: [
        { id: "customInstructions", label: "Custom instructions", kind: "text", value: instructions, enabled: true, maximum: 32 },
        { id: "openWithVoice", label: "Open with voice", kind: "toggle", value: "false", enabled: true },
        { id: "mouseSpeed", label: "Mouse speed", kind: "choice", value: "balanced", enabled: true, choices: [{ value: "fast", label: "Fast" }, { value: "balanced", label: "Balanced" }] },
        { id: "shortcuts", label: "Shortcuts", kind: "info", value: "codex-skydive-linux toggle", enabled: true },
      ],
    },
  ];
  const services = {
    appServices: {
      httpFetch: {
        fetch: async (id, request) => {
          const body = JSON.parse(request.body);
          requests.push([request.url, body]);
          if (body.id === "customInstructions") instructions = body.value;
          return { response: Response.json(body.id === "openWithVoice" ? { error: "No microphone" } : { sections: sections() }) };
        },
      },
    },
  };
  const source = applyRuntimeEntryPatch(runtimeEntryFixture()).split("\n").at(-1);
  const scope = { customElements: dom.customElements };
  new Function("globalThis", "document", "customElements", "HTMLElement", "v", "TextEncoder", source)(
    scope, dom.document, dom.customElements, dom.Element, () => services, TextEncoder,
  );
  const SettingsElement = dom.defined["codex-linux-skydive-settings"];
  assert.ok(SettingsElement);
  const root = new SettingsElement("codex-linux-skydive-settings");
  root.connectedCallback();
  root.connectedCallback();
  const settle = () => new Promise((resolve) => setTimeout(resolve, 5));
  await settle();
  assert.deepEqual(requests, [["vscode://codex/linux-skydive", { action: "settings", refresh: true }]]);
  for (const label of ["Custom instructions", "Open with voice", "Mouse speed", "codex-skydive-linux toggle"]) {
    assert.ok(root.text().includes(label), label);
  }
  // The page frame carries the title; macOS's page has no Open row either.
  assert.ok(!root.text().includes("Open Skydive"));
  assert.equal(root.find((element) => element.className === "cls-sd-title"), null);

  // Custom instructions: Save is live only for a changed text within the limit.
  const area = root.find((element) => element.tagName === "textarea");
  const save = () => root.find((element) => element.tagName === "button" && element.textContent === "Save");
  assert.equal(area.value, "This is niri.");
  assert.equal(save().disabled, true);
  area.value = "x".repeat(33);
  area.listeners.input();
  assert.equal(save().disabled, true);
  area.value = "Mod+T opens a terminal.";
  area.listeners.input();
  assert.equal(save().disabled, false);
  save().listeners.click();
  await settle();
  assert.deepEqual(requests.at(-1)[1], { action: "settings", id: "customInstructions", value: "Mod+T opens a terminal." });
  assert.equal(root.find((element) => element.tagName === "textarea").value, "Mod+T opens a terminal.");

  // A refused change shows the helper's reason in its row.
  root.find((element) => element.attributes.role === "switch").listeners.click();
  await settle();
  assert.deepEqual(requests.at(-1)[1], { action: "settings", id: "openWithVoice", value: "true" });
  assert.ok(root.text().includes("No microphone"));
});

test("sidebar button state follows the helper and its click does the matching action", async () => {
  const requests = [];
  const states = [];
  let answer = null;
  const reply = (body) => ({ response: Response.json(body) });
  const services = {
    appServices: {
      httpFetch: {
        fetch: (id, request) => {
          const body = JSON.parse(request.body);
          requests.push(body);
          if (body.action !== "state") return Promise.resolve(reply({ ok: true }));
          // The main process answers a state request once the version moves.
          return new Promise((resolve) => {
            answer = (state) => resolve(reply(state));
            if (states.length > 0) answer(states.shift());
          });
        },
      },
    },
  };
  const dom = fakeDom();
  const posted = [];
  const scope = { customElements: dom.customElements };
  const source = applyRuntimeEntryPatch(runtimeEntryFixture()).split("\n").at(-1);
  new Function("globalThis", "document", "customElements", "HTMLElement", "v", "TextEncoder", "window", source)(
    scope, dom.document, dom.customElements, dom.Element, () => services, TextEncoder, { postMessage: (...args) => posted.push(args) },
  );
  const launcher = scope.codexLinuxSkydiveLauncher;
  assert.equal(launcher.snapshot(), null);
  let renders = 0;
  const settle = () => new Promise((resolve) => setTimeout(resolve, 5));
  const report = (version, launcherState, installed = true) => {
    answer({ version, installed, running: true, launcher: { settingsReady: true, canReopen: true, ...launcherState } });
  };
  const unsubscribe = launcher.subscribe(() => renders++);
  try {
  await settle();
  assert.deepEqual(requests.at(-1), { action: "state", since: -1 });
  report(1, { visible: false, working: false });
  await settle();
  let shown = launcher.snapshot();
  assert.equal(shown.label, "Open Skydive");
  assert.equal(shown.expanded, false);
  assert.match(shown.icon, /fill-rule="evenodd"/);
  assert.deepEqual(requests.at(-1), { action: "state", since: 1 });
  assert.ok(renders > 0);

  await shown.activate();
  assert.ok(requests.some((body) => body.action === "open"));
  report(2, { visible: true, working: false });
  await settle();
  shown = launcher.snapshot();
  assert.equal(shown.label, "Hide Skydive");
  assert.equal(shown.expanded, true);
  await shown.activate();
  assert.ok(requests.some((body) => body.action === "hide"));

  report(3, { visible: true, working: true });
  await settle();
  shown = launcher.snapshot();
  assert.equal(shown.label, "Stop Skydive");
  assert.equal(shown.expanded, undefined);
  await shown.activate();
  assert.ok(requests.some((body) => body.action === "stop"));

  // The context menu opens Settings → Skydive.
  assert.deepEqual(shown.menu.map((item) => item.message.defaultMessage), ["Skydive settings"]);
  shown.menu[0].onSelect();
  assert.deepEqual(posted, [[{ type: "navigate-to-route", path: "/settings/native-companion" }, "*"]]);

  // No helper installed: no button.
  report(4, { visible: false, working: false }, false);
  await settle();
  assert.equal(launcher.snapshot(), null);
  } finally {
    unsubscribe();
    report(5, { visible: false, working: false });
  }
});

// A cut-down unpacked webview with the upstream sites the two webview
// patches change, in the shapes of ChatGPT 26.1212.
const LABEL_MODULE = (name) =>
  `${name}(e,t,n){var a=n("WO5N");let c=a.z({id:"settings.nav.general-settings",defaultMessage:"General"}),u=a.Y({accessibility:{id:"settings.nav.accessibility",defaultMessage:"Accessibility"},"native-companion":c,family:c,billing:{id:"settings.nav.billing",defaultMessage:"Billing"}});n.d(t,{},{u})}`;
const UPSTREAM_ASSETS = {
  "async/39532.js": `export const __webpack_modules__={${LABEL_MODULE("vMi8")}};`,
  "async/829970.js":
    'export const __webpack_modules__={m4Hc(e,t,n){let H=[{slug:"profile"},{slug:"voice"},{slug:"chronicle"},{slug:"appshots"},{slug:"git-settings"},{slug:"connections"}];n.d(t,{},{H})}};',
  "async/837981.js": `export const __webpack_modules__={${LABEL_MODULE("qUa1")}};`,
  "async/563437.js":
    'export const __webpack_modules__={rhfy(e,t,n){var ec=n("YTz9"),eM=n("Oswc");let eQ={"native-companion":{component:eM.A},gateways:{component:{16:1,20:2}},rosalind:{component:function(e){return(0,ec.jsx)("svg",{className:e.className})}}};n.d(t,{},{Q:eQ})},' +
    'Vis1(e,t,n){var Z=n("GaA7");function f(e,t$,tJ,t1,t0){switch(e.slug){case"family":return{visible:!1,error:!1,pending:!1};case"native-companion":return{visible:t$&&tJ?.settingsReady===!0,pending:Z.appServices?.nightlyCompanion!=null&&(t1||t$&&null==tJ)};case"appshots":return{visible:t0,pending:t1}}}n.d(t,{},{f})}};',
  "async/276681.js":
    'export const __webpack_modules__={n74t(e,t,n){var i=n("v4LA");let o=i.e(async()=>(await Promise.all([n.e(4635),n.e(526419)]).then(()=>n("WBaX"))).GeneralSettings),c={"native-companion":o,gateways:i.e(async()=>(await n.e(978336).then(()=>n("xlEW"))).GatewaysSettings)};n.d(t,{},{c})},' +
    'FTWy(e,t,n){var r=n("YTz9"),d=n("AVZA"),vx=n("IOau"),t9=n("lIR5"),l5=n("rmk3"),te=n("WO5N"),vS=n("ztkB");' +
    'function vI(e){let n=e.label,w=e.onClick,_=!1,T=null,k=n;let f=(0,r.jsx)(v_,{children:(0,r.jsx)(vx.i,{pill:!0,"aria-label":n,disabled:_,"aria-busy":_,onClick:w,children:T})});return(0,r.jsx)(t9.m,{side:"top",content:k,children:f})}' +
    'function v_(e){let{children:s}=e,[o]=(0,d.useState)(0),n=[{id:"remind-me-in-one-hour",message:te.z({id:"appHeader.remindMeInOneHour",defaultMessage:"Remind me in one hour"}),onSelect:()=>{}}];return(0,r.jsx)(l5.t,{items:n,children:s})}' +
    'function vw(e){let{profile:c,usage:d}=e,h=null;return(0,r.jsx)(vS,{alignTrailingWithRows:!0,leading:c,trailing:(0,r.jsxs)(r.Fragment,{children:[d,h]})})}' +
    "n.d(t,{},{vw})}};",
  "async/526419.js":
    'export const __webpack_modules__={WBaX(e,t,a){a.d(t,{$:()=>aC,GeneralSettings:()=>ah});var s=a("YTz9"),ey=a("jxU8"),eT=a("pkoQ"),m=a("Z6be");' +
    'function ah(){let t=(0,s.jsx)(m.A,{id:"settings.overview.general-settings",defaultMessage:"Set your app language and other preferences"}),l=(0,s.jsx)(eT.s,{slug:"general-settings"});return(0,s.jsxs)(ey.P,{overview:t,title:l,children:[(0,s.jsx)(m.A,{id:"settings.general.groupTitle"})]})}function aC(){}}};',
};

function withWebview(assets, run) {
  const root = fs.mkdtempSync(path.join(os.tmpdir(), "codex-skydive-webview-"));
  try {
    for (const [name, text] of Object.entries(assets)) {
      const file = path.join(root, "webview", "assets", name);
      fs.mkdirSync(path.dirname(file), { recursive: true });
      fs.writeFileSync(file, text);
    }
    const read = () => Object.fromEntries(Object.keys(assets).map((name) => [name, fs.readFileSync(path.join(root, "webview", "assets", name), "utf8")]));
    return run({ root, read });
  } finally {
    fs.rmSync(root, { recursive: true, force: true });
  }
}

// Runs one module factory of a patched asset with stand-in imports.
function runModule(source, id, imports) {
  const module = rspackModules(source).find((entry) => entry.id === id);
  const header = source.slice(0, module.start).match(/\(([\w$,]*)\)$/)[1].split(",");
  const exported = {};
  const require = (name) => imports[name] ?? {};
  require.d = (_target, getters, extra) => Object.assign(exported, ...[getters, extra].filter(Boolean).map((map) => Object.fromEntries(Object.entries(map).map(([key, value]) => [key, typeof value === "function" && value.length === 0 ? value() : value]))));
  require.e = () => Promise.resolve();
  new Function(...header, source.slice(module.start + 1, module.end - 1))({}, {}, require);
  return exported;
}

const jsxRuntime = { jsx: (type, props) => ({ type, props }), jsxs: (type, props) => ({ type, props }), Fragment: "Fragment" };

test("Skydive gets a settings section of its own, once", () => {
  withWebview(UPSTREAM_ASSETS, ({ root, read }) => {
    assert.deepEqual(applySettingsPatch(root), { matched: true, changed: 6 });
    const patched = read();
    assert.deepEqual(applySettingsPatch(root), { matched: true, changed: 0 });
    assert.deepEqual(read(), patched);

    for (const name of ["async/39532.js", "async/837981.js"]) {
      assert.match(patched[name], /"native-companion":\{id:"settings\.nav\.skydive",defaultMessage:"Skydive"\},family:c,/);
    }
    assert.match(patched["async/563437.js"], /case"native-companion":return\{visible:!0,pending:!1\};case"appshots"/);
    assert.match(patched["async/829970.js"], /\{slug:"appshots"\},\{slug:"native-companion"\},\{slug:"git-settings"\}/);
    assert.match(patched["async/276681.js"], /c=\{"native-companion":i\.e\(async\(\)=>\(await Promise\.all\(\[n\.e\(4635\),n\.e\(526419\)\]\)\.then\(\(\)=>n\("WBaX"\)\)\)\.codexLinuxSkydiveSettingsPage\),gateways:/);
    for (const text of Object.values(patched)) new Function(text.replace("export const ", "const "));

    // The icon renders the blossom.
    const icons = runModule(patched["async/563437.js"], "rhfy", { YTz9: jsxRuntime, Oswc: { A: "fallback" } }).Q;
    const icon = icons["native-companion"].component({ className: "size-5" });
    assert.equal(icon.type, "svg");
    assert.equal(icon.props.className, "size-5");
    assert.match(icon.props.dangerouslySetInnerHTML.__html, /stroke="currentColor"/);

    // The page is the settings frame titled by the slug, around the element.
    const general = runModule(patched["async/526419.js"], "WBaX", { YTz9: jsxRuntime, jxU8: { P: "Page" }, pkoQ: { s: "Title" } });
    assert.equal(typeof general.GeneralSettings, "function");
    assert.deepEqual(general.codexLinuxSkydiveSettingsPage(), {
      type: "Page",
      props: {
        title: { type: "Title", props: { slug: "native-companion" } },
        children: { type: "codex-linux-skydive-settings", props: {} },
      },
    });
  });
});

test("the settings section is all or nothing", () => {
  for (const [name, from, to] of [
    ["async/276681.js", ".GeneralSettings),c=", ".GeneralPage),c="],
    ["async/563437.js", 'case"native-companion":return{visible:', 'case"native-companion":return{shown:'],
    ["async/563437.js", '"native-companion":{component:eM.A}', '"native-companion":{icon:eM.A}'],
    ["async/837981.js", '"native-companion":c,family:c', '"native-companion":c,parents:c'],
    ["async/526419.js", 'slug:"general-settings"', 'slug:"general"'],
    ["async/829970.js", '{slug:"appshots"},', ""],
  ]) {
    const drifted = { ...UPSTREAM_ASSETS, [name]: UPSTREAM_ASSETS[name].replace(from, to) };
    withWebview(drifted, ({ root, read }) => {
      const { result, seen } = warnings(() => applySettingsPatch(root));
      assert.equal(result.matched, false, `${name}: ${to}`);
      assert.equal(seen.length, 1);
      assert.deepEqual(read(), drifted);
    });
  }
});

test("the sidebar footer gets the Skydive button right of the profile, once", () => {
  withWebview(UPSTREAM_ASSETS, ({ root, read }) => {
    assert.deepEqual(applySidebarButtonPatch(root), { matched: true, changed: 1 });
    const patched = read();
    assert.deepEqual(applySidebarButtonPatch(root), { matched: true, changed: 0 });
    assert.deepEqual(read(), patched);
    assert.match(patched["async/276681.js"], /children:\[d,h,\(0,r\.jsx\)\(codexLinuxSkydiveLauncher,\{\}\)\]/);

    const imports = {
      YTz9: jsxRuntime,
      AVZA: { useState: (value) => [value, () => {}], useSyncExternalStore: (subscribe, snapshot) => (subscribe(() => {})(), snapshot()) },
      IOau: { i: "IconButton" },
      lIR5: { m: "Tooltip" },
      rmk3: { t: "ContextMenu" },
      ztkB: { j: "FooterRow" },
    };
    const footer = runModule(patched["async/276681.js"], "FTWy", imports).vw({ profile: "profile", usage: "usage" });
    const [, , launcher] = footer.props.trailing.props.children;
    assert.equal(footer.props.leading, "profile");

    // Without the webview runtime the button draws nothing.
    delete globalThis.codexLinuxSkydiveLauncher;
    assert.equal(launcher.type(), null);

    const activate = () => {};
    const menu = [{ id: "skydive-settings" }];
    globalThis.codexLinuxSkydiveLauncher = {
      subscribe: () => () => {},
      snapshot: () => ({ label: "Open Skydive", expanded: false, pending: false, menu, icon: "<path/>", activate }),
    };
    try {
      const tree = launcher.type();
      assert.equal(tree.type, "ContextMenu");
      assert.equal(tree.props.items, menu);
      const tooltip = tree.props.children.props.children;
      assert.deepEqual([tooltip.type, tooltip.props.side, tooltip.props.content], ["Tooltip", "top", "Open Skydive"]);
      const button = tooltip.props.children;
      assert.equal(button.type, "IconButton");
      assert.equal(button.props["aria-label"], "Open Skydive");
      assert.equal(button.props["data-skydive-launcher"], true);
      assert.equal(button.props.pill, true);
      assert.equal(button.props.onClick, activate);
      assert.equal(button.props.children.props.dangerouslySetInnerHTML.__html, "<path/>");
      assert.equal(button.props.children.props.style.scale, "0.666667");
    } finally {
      delete globalThis.codexLinuxSkydiveLauncher;
    }
  });
});

test("the sidebar button patch fails closed when the footer drifts", () => {
  for (const [from, to] of [
    ["alignTrailingWithRows:!0,leading:c,", "leading:c,"],
    ['(0,r.jsx)(t9.m,{side:"top",content:k,children:f})', "f"],
    ["(0,r.jsx)(l5.t,{items:n,children:s})", "s"],
  ]) {
    const drifted = { ...UPSTREAM_ASSETS, "async/276681.js": UPSTREAM_ASSETS["async/276681.js"].replace(from, to) };
    withWebview(drifted, ({ root, read }) => {
      const { result, seen } = warnings(() => applySidebarButtonPatch(root));
      assert.equal(result.matched, false, to);
      assert.equal(seen.length, 1);
      assert.deepEqual(read(), drifted);
    });
  }
});
