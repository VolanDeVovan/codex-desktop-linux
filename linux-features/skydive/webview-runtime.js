/* Skydive on Linux, settings in the General page. Appended to the webview
   runtime entry as text: no line comments, every statement ends with a
   semicolon or a brace. __SERVICES__ is the module that exports the
   desktop appServices. */
;(() => {
  const VERSION = "codex-linux-skydive-settings-v1";
  if (globalThis.codexLinuxSkydiveVersion === VERSION) return;
  globalThis.codexLinuxSkydiveVersion = VERSION;
  const TAG = "codex-linux-skydive-settings";
  let counter = 0;
  function httpFetch() {
    try {
      return (__SERVICES__)?.appServices?.httpFetch ?? null;
    } catch {
      return null;
    }
  }
  function release(value) {
    try {
      value?.[Symbol.dispose]?.();
    } catch {}
  }
  async function post(body, timeoutMs = 15000) {
    const service = httpFetch();
    if (typeof service?.fetch !== "function") throw Error("HTTP fetch service is unavailable");
    const requestId = "codex-linux-skydive-" + Date.now() + "-" + ++counter;
    let timer;
    const call = service.fetch(requestId, {
      url: "vscode://codex/linux-skydive",
      method: "POST",
      headers: { "Content-Type": "application/json" },
      body: JSON.stringify(body ?? {}),
    });
    const timeout = new Promise((resolve, reject) => {
      timer = setTimeout(() => {
        Promise.resolve(service.cancel?.(requestId)).catch(() => {});
        reject(Error("Skydive did not answer"));
      }, timeoutMs);
    });
    try {
      const reply = await Promise.race([call, timeout]);
      if (reply == null || typeof reply !== "object" || !("response" in reply)) throw Error(reply?.error || "Skydive is unavailable");
      const text = await reply.response.text();
      let parsed = null;
      try {
        parsed = text ? JSON.parse(text) : null;
      } catch {}
      if (!reply.response.ok) throw Error(parsed?.error || "Skydive is unavailable");
      return parsed ?? {};
    } finally {
      clearTimeout(timer);
      Promise.resolve(call).then(release, () => {});
      release(call);
    }
  }
  function node(tag, props = {}, children = []) {
    const element = document.createElement(tag);
    for (const [key, value] of Object.entries(props)) {
      if (key === "className") element.className = value;
      else if (key === "text") element.textContent = value;
      else if (value !== false && value != null) element.setAttribute(key, value === true ? "" : value);
    }
    for (const child of children) if (child) element.appendChild(child);
    return element;
  }
  function installStyle() {
    if (document.getElementById("codex-linux-skydive-style")) return;
    const fg = "var(--text-primary,var(--token-foreground))";
    const dim = "var(--text-secondary,var(--token-description-foreground))";
    const border = "var(--token-border,rgba(127,127,127,.3))";
    const style = node("style", { id: "codex-linux-skydive-style" });
    style.textContent = [
      TAG + "{display:block}",
      ".cls-sd{display:flex;flex-direction:column;gap:8px;margin-bottom:24px}",
      ".cls-sd-title{font-size:15px;font-weight:500;color:" + fg + "}",
      ".cls-sd-group{display:flex;flex-direction:column;border:1px solid " + border + ";border-radius:10px}",
      ".cls-sd-row{display:flex;align-items:center;justify-content:space-between;gap:16px;padding:12px 16px}",
      ".cls-sd-row+.cls-sd-row{border-top:1px solid " + border + "}",
      ".cls-sd-row[data-kind=text]{flex-direction:column;align-items:stretch;gap:8px}",
      ".cls-sd-text{display:flex;flex-direction:column;gap:2px;min-width:0}",
      ".cls-sd-label{font-size:14px;color:" + fg + "}",
      ".cls-sd-hint{font-size:13px;color:" + dim + "}",
      ".cls-sd-error{font-size:13px;color:var(--token-error-foreground,#c00)}",
      ".cls-sd-controls{display:flex;align-items:center;justify-content:flex-end;gap:8px;flex:none}",
      ".cls-sd-button,.cls-sd-select{border:1px solid " + border + ";border-radius:6px;padding:4px 10px;font-size:13px;background:transparent;color:" + fg + ";cursor:pointer}",
      ".cls-sd-button:hover{background:var(--token-list-hover-background,rgba(127,127,127,.12))}",
      ".cls-sd-button:disabled,.cls-sd-select:disabled{opacity:.55;cursor:default}",
      ".cls-sd-area{width:100%;box-sizing:border-box;min-height:168px;resize:vertical;border:1px solid " + border + ";border-radius:8px;padding:8px 10px;background:transparent;color:" + fg + ";font:13px/1.45 ui-monospace,SFMono-Regular,Menlo,monospace}",
      ".cls-sd-area:focus{outline:none;border-color:" + fg + "}",
      ".cls-sd-foot{display:flex;align-items:center;justify-content:space-between;gap:8px}",
      ".cls-sd-code{font:12px ui-monospace,SFMono-Regular,Menlo,monospace;color:" + dim + ";text-align:right;user-select:text}",
      ".cls-sd-switch{position:relative;width:34px;height:20px;flex:none;border:0;border-radius:999px;padding:0;background:" + border + ";cursor:pointer;transition:background .15s}",
      ".cls-sd-switch:after{content:'';position:absolute;top:2px;left:2px;width:16px;height:16px;border-radius:999px;background:#fff;box-shadow:0 1px 2px rgba(0,0,0,.25);transition:transform .15s}",
      /* On: the track takes the text colour itself. The page defines
         --text-primary as currentColor, which on a button is the button's
         own colour, not the text's: the track came out washed out. */
      ".cls-sd-switch{color:inherit}",
      ".cls-sd-switch[aria-checked=true]{background:currentColor}",
      ".cls-sd-switch[aria-checked=true]:after{transform:translateX(14px);background:var(--color-surface,Canvas)}",
    ].join("");
    document.head.appendChild(style);
  }
  function bytes(text) {
    return new TextEncoder().encode(text).length;
  }
  function mount(root) {
    installStyle();
    const group = node("div", { className: "cls-sd-group" });
    const section = node("section", { className: "cls-sd", "aria-label": "Skydive" }, [
      node("div", { className: "cls-sd-title", text: "Skydive" }),
      group,
    ]);
    root.replaceChildren(section);
    let busy = false;
    function row(kind, label, hint, controls, extra = []) {
      const wide = kind === "text";
      const text = node("div", { className: "cls-sd-text" }, [
        node("div", { className: "cls-sd-label", text: label }),
        hint ? node("div", { className: "cls-sd-hint", text: hint }) : null,
        ...(wide ? [] : extra),
      ]);
      return node("div", { className: "cls-sd-row", "data-kind": kind }, [
        text,
        ...(wide ? extra : []),
        controls.length ? node("div", { className: "cls-sd-controls" }, controls) : null,
      ]);
    }
    function button(label, onClick, enabled = true) {
      const element = node("button", { className: "cls-sd-button", type: "button", text: label, disabled: !enabled });
      element.addEventListener("click", onClick);
      return element;
    }
    async function request(body, failure) {
      if (busy) return;
      busy = true;
      try {
        const reply = await post(body);
        if (typeof reply.error === "string") throw Error(reply.error);
        if (Array.isArray(reply.sections)) render(reply.sections);
      } catch (error) {
        failure(error instanceof Error ? error.message : String(error));
      } finally {
        busy = false;
      }
    }
    function control(item) {
      const error = node("div", { className: "cls-sd-error", hidden: true });
      const fail = (message) => {
        error.textContent = message;
        error.hidden = false;
      };
      const change = (value) => request({ action: "settings", id: item.id, value }, fail);
      const enabled = item.enabled !== false;
      if (item.kind === "toggle") {
        const toggle = node("button", {
          className: "cls-sd-switch",
          type: "button",
          role: "switch",
          "aria-label": item.label,
          "aria-checked": String(item.value === "true"),
          disabled: !enabled,
        });
        toggle.addEventListener("click", () => change(item.value === "true" ? "false" : "true"));
        return row(item.kind, item.label, item.hint, [toggle], [error]);
      }
      if (item.kind === "choice") {
        const select = node("select", { className: "cls-sd-select", "aria-label": item.label, disabled: !enabled },
          (item.choices ?? []).map((choice) => node("option", { value: choice.value, text: choice.label, selected: choice.value === item.value })));
        select.addEventListener("change", () => change(select.value));
        return row(item.kind, item.label, item.hint, [select], [error]);
      }
      if (item.kind === "action") {
        return row(item.kind, item.label, item.hint, [button(item.value || item.label, () => change(""), enabled)], [error]);
      }
      if (item.kind === "text") {
        const limit = Number(item.maximum) || 32768;
        const area = node("textarea", { className: "cls-sd-area", "aria-label": item.label, spellcheck: "false", disabled: !enabled });
        area.value = item.value ?? "";
        const count = node("div", { className: "cls-sd-hint" });
        const save = button("Save", () => change(area.value), false);
        const revert = button("Revert", () => {
          area.value = item.value ?? "";
          sync();
        }, false);
        function sync() {
          const size = bytes(area.value);
          const dirty = area.value !== (item.value ?? "");
          count.textContent = size + " / " + limit + " bytes";
          save.disabled = !dirty || size > limit;
          revert.disabled = !dirty;
        }
        area.addEventListener("input", sync);
        sync();
        return row(item.kind, item.label, item.hint, [], [
          area,
          error,
          node("div", { className: "cls-sd-foot" }, [count, node("div", { className: "cls-sd-controls" }, [revert, save])]),
        ]);
      }
      return row(item.kind, item.label, item.hint, [node("div", { className: "cls-sd-code", text: item.value ?? "" })], [error]);
    }
    function render(sections) {
      const open = row("action", "Open Skydive", "Shows the composer at the top of the screen. Ask by voice or type; Skydive sees the screen you share and works your apps.", [
        button("Open", () => post({ action: "open" }).catch(() => {})),
      ]);
      group.replaceChildren(open, ...sections.flatMap((entry) => (entry.controls ?? []).map(control)));
    }
    function unavailable(message) {
      group.replaceChildren(row("info", "Skydive is not available", message, [button("Retry", load)]));
    }
    function load() {
      group.replaceChildren(row("info", "Skydive", "Starting…", []));
      request({ action: "settings", refresh: true }, unavailable);
    }
    load();
  }
  if (!globalThis.customElements || customElements.get(TAG)) return;
  customElements.define(TAG, class extends HTMLElement {
    connectedCallback() {
      if (this.dataset.codexLinuxSkydiveMounted === VERSION) return;
      this.dataset.codexLinuxSkydiveMounted = VERSION;
      mount(this);
    }
  });
})();
