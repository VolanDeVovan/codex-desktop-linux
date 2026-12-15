#!/usr/bin/env node
"use strict";

const assert = require("node:assert/strict");
const fs = require("node:fs");
const net = require("node:net");
const os = require("node:os");
const path = require("node:path");
const test = require("node:test");
const {
  applyGeneralSettingsPatch,
  applyMainBundlePatch,
  applyRuntimeEntryPatch,
  descriptors,
  matchesGeneralSettingsPageContract,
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
      ["settings", "webview-asset", "optional"],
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

    assert.deepEqual(await call({ action: "open" }), { ok: true });
    for (let i = 0; i < 50 && !host().state.launcher.visible; i++) await new Promise((r) => setTimeout(r, 20));
    assert.equal((await call({ action: "state" })).launcher.visible, true);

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

    // The helper asks for its settings page: the General page opens.
    const friend = net.connect(path.join(state.dir, "settings.sock"));
    friend.write(`${state.token}\nopen-settings\n`);
    assert.equal(await lines(friend), "open");
    assert.equal(scripts.length, 1);
    assert.match(scripts[0], /navigate-to-route.*\/settings\/general-settings/);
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
  for (const label of ["Open Skydive", "Custom instructions", "Open with voice", "Mouse speed", "codex-skydive-linux toggle"]) {
    assert.ok(root.text().includes(label), label);
  }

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

  root.find((element) => element.textContent === "Open").listeners.click();
  await settle();
  assert.deepEqual(requests.at(-1)[1], { action: "open" });
});

function generalSettingsFixture({ page = "s=(0,n.jsxs)(eG.P,{title:t,children:[e,a]})", extra = "" } = {}) {
  return [
    "export const __rspack_esm_id=572868;export const __rspack_esm_ids=[572868];export const __webpack_modules__={qBpP(e,t,a){",
    'var n=a("ABep"),r=a("QosV");',
    "function aG(){let e,t,a,s,i=(0,r.c)(7);return e=(0,n.jsx)(aR,{}),",
    't=(0,n.jsx)(eH.s,{slug:"general-settings"}),',
    'a=(0,n.jsx)(j.m,{name:"toys",children:(0,n.jsx)(tW,{})}),',
    `${page},s}`,
    'function aR(){return(0,n.jsx)(x.A,{id:"settings.general.groupTitle",defaultMessage:"General",description:"Heading for the general settings group"})}',
    extra,
    "}};\n//# sourceMappingURL=572868.js.map",
  ].join("");
}

test("general settings page leads with the Skydive element", () => {
  for (const page of [
    undefined,
    "s=(0,n.jsxs)(eG.P,{overview:o,title:t,children:[e,a]})",
    "s=(0,n.jsxs)(eG.P,{title:t,children:[(0,n.jsx)(codexLinuxCommunityFeaturesInGuiSettings,{}),e,a]})",
  ]) {
    const source = generalSettingsFixture(page ? { page } : {});
    assert.equal(matchesGeneralSettingsPageContract(source), true);
    const patched = twice(applyGeneralSettingsPatch, source);
    assert.match(patched, /children:\[\(0,n\.jsx\)\(codexLinuxSkydiveSettings,\{\}\),/);
    assert.ok(patched.endsWith(';var codexLinuxSkydiveSettings="codex-linux-skydive-settings";\n//# sourceMappingURL=572868.js.map'));
    assert.equal(matchesGeneralSettingsPageContract(patched), true);
  }
});

test("general settings patch coexists with read aloud in either order", () => {
  const source = generalSettingsFixture();
  for (const order of [
    [applyGeneralSettingsPatch, readAloud.applyGeneralSettingsPatch],
    [readAloud.applyGeneralSettingsPatch, applyGeneralSettingsPatch],
  ]) {
    const patched = order.reduce((text, apply) => apply(text), source);
    assert.match(patched, /children:\[\(0,n\.jsx\)\(codexLinuxSkydiveSettings,\{\}\),e,\(0,n\.jsx\)\("div",\{className:"codex-linux-read-aloud-settings-mount"/);
    assert.equal(order.reduce((text, apply) => apply(text), patched), patched);
  }
});

test("general settings patch fails closed when the page contract drifts", () => {
  for (const drifted of [
    generalSettingsFixture({ page: "s=(0,n.jsx)(eG.P,{title:t,children:e})" }),
    generalSettingsFixture({
      extra: 'function aH(){let t=(0,n.jsx)(eH.s,{slug:"general-settings"});return(0,n.jsxs)(eG.P,{title:t,children:[e,a]})}',
    }),
    generalSettingsFixture({ extra: "function aH(){return(0,n.jsx)(codexLinuxSkydiveSettings,{})}" }),
  ]) {
    assert.equal(matchesGeneralSettingsPageContract(drifted), false);
    const { result, seen } = warnings(() => applyGeneralSettingsPatch(drifted));
    assert.equal(result, drifted);
    assert.equal(seen.length, 1);
  }
});
