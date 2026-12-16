// The report a script's error carries when a person stops it: by Esc (or a
// Stop from another client), or by a No on one of its permission prompts.
//
// `fda` and its helpers are chunk-8ac98fqe (2.1.337 byte 365188795). The call
// states (`is`) and the text of a finished call (`Xo`, `Xt`, `On`, `jr`) are
// the REPL chunk at 373786394 and 373757125; `rGs`, `beo`, `nGs` and `lo` are
// chunk-a56aexv0 (371688456). It runs over JSON the host built, so `Ul`'s
// proxy and vm-context checks never hold.
(() => {
  const {inspect} = globalThis.__inspect;
  delete globalThis.__inspect;

  // `Ist` (chunk-3xr5683t).
  const Ist = /\r\n?|[\u2028\u2029\u0085\v\f\u001c-\u001e]/g;
  const ITe = {nameChars: 80, inputChars: 200, valueChars: 2000, valuesChars: 8000, valueMinChars: 200, entries: 30, namesPerCount: 5, reportChars: 24000};
  const jyc = "The user doesn't want to proceed with this tool use.";
  // `lxn` (chunk-hbvrr0pn).
  const lxn = "STOP what you are doing and wait for the user to tell you how to proceed.";
  const d = "  ";
  const B = new RegExp(`${Ist.source}|\\n`, "g");
  const v = 100;

  function A(n, t, e) {
    const r = t.find((s) => s.state === "declined");
    const o = n === "refusal" && r !== undefined
      ? `${jyc} ${lxn} The user declined the permission prompt for ${E(r)}, so the script stopped.`
      : `The user interrupted this script, so it stopped. ${lxn}`;
    if (t.length === 0) return T(`${o}\nThe script had not started any tool calls.`, e);
    const i = [o, "Tool calls the script started, in order:"];
    let l = ITe.valuesChars;
    t.slice(0, ITe.entries).forEach((s, b) => {
      const u = `${b + 1}. ${E(s)}`;
      switch (s.state) {
        case "running":
          i.push(`${u} was still running when the script stopped. The script got no result, and the call may have run in part or in full.`);
          return;
        case "waiting":
          i.push(`${u} was waiting to run when the script stopped. The script got no result, and the call may still have run afterwards.`);
          return;
        case "declined":
          i.push(s.ranBefore === true
            ? `${u} ran once in the sandbox, which reported a violation. The user declined to run it again outside the sandbox.`
            : s.rerunByHook === true
              ? `${u} ran, and a plugin's hook then started it again. The user declined that run.`
              : `${u} did not run. The user declined it.`);
          return;
        case "finished":
        case "failed": {
          const c = (s.text ?? "").replace(Ist, "\n");
          if (c === "") {
            i.push(s.state === "failed" ? `${u} failed with no error message.` : `${u} finished. Its result is empty.`);
            return;
          }
          const M = s.state === "finished" ? "result" : "error", N = s.state === "finished" ? "finished" : "failed";
          if (l < ITe.valueMinChars && g(c).length > l) {
            i.push(`${u} ${N}. Its ${M} (${w(c.length)} characters) is not shown, to keep this report short.`);
            return;
          }
          const y = ioo(c, Math.min(ITe.valueChars, l));
          l -= y.length;
          i.push(s.state === "finished" ? `${u} finished. It returned:\n${y}` : `${u} failed with this error:\n${y}`);
        }
      }
    });
    const a = t.slice(ITe.entries);
    if (a.length === 1) i.push(`1 more tool call is not listed: ${k(a)}.`);
    else if (a.length > 1) i.push(`${a.length} more tool calls are not listed: ${k(a)}.`);
    i.push("That is every tool call the script started.");
    return T(i.join("\n"), e);
  }
  function T(n, t) {
    const e = ITe.reportChars;
    if (n.length + t.length <= e) return n + t;
    const r = `\n... [this report was cut at ${w(e)} characters, so its list is incomplete] ...`, o = f(t, Math.floor(e / 4));
    if (n.length + o.length <= e) return n + o;
    return f(n, e - r.length - o.length) + r + o;
  }
  function f(n, t) { const e = n.slice(0, t); return /[\uD800-\uDBFF]$/.test(e) ? e.slice(0, -1) : e; }
  function O(n, t) { const e = t > 0 ? n.slice(-t) : ""; return /^[\uDC00-\uDFFF]/.test(e) ? e.slice(1) : e; }
  function p(n, t) { return n.length > t ? `${f(n, t)}\u2026` : n; }
  function E(n) {
    const t = p(S(JSON.stringify(j(n.toolInput)) ?? ""), ITe.inputChars);
    return `${p(S(n.toolName), ITe.nameChars)}(${t})`;
  }
  const I = 20, C = "(not shown)";
  function j(n) {
    if (typeof n !== "object" || n === null) return R(n);
    if (Array.isArray(n)) return [C];
    const t = {};
    let e = 0;
    for (const r in n) {
      if (e === I) break;
      const o = Object.getOwnPropertyDescriptor(n, r);
      if (o === undefined) continue;
      e++, t[p(r, ITe.inputChars)] = "value" in o ? R(o.value) : C;
    }
    return t;
  }
  function R(n) {
    if (typeof n === "string") return p(n, ITe.inputChars);
    if (n === undefined || n === null || typeof n === "number" || typeof n === "boolean") return n;
    return C;
  }
  function S(n) { return n.replace(B, (t) => [...t].map((e) => `\\u${e.charCodeAt(0).toString(16).padStart(4, "0")}`).join("")); }
  function g(n) { return d + n.replaceAll("\n", `\n${d}`); }
  function ioo(n, t) {
    const e = n.replace(Ist, "\n"), r = g(e);
    if (r.length <= t) return r;
    const o = Math.max(0, t - v), i = Math.floor(o * 0.6), l = D(e, i), h = L(e, o - i), a = e.length - l.length - h.length;
    return `${g(l)}\n${d}... [the middle ${w(a)} of its ${w(e.length)} characters are not shown] ...\n${g(h)}`;
  }
  function m(n) { return n === "\n" ? 1 + d.length : 1; }
  function D(n, t) {
    let e = d.length, r = 0;
    while (r < n.length && e + m(n[r]) <= t) e += m(n[r]), r++;
    return f(n, r);
  }
  function L(n, t) {
    let e = d.length, r = n.length;
    while (r > 0 && e + m(n[r - 1]) <= t) e += m(n[r - 1]), r--;
    return O(n, n.length - r);
  }
  function k(n) {
    const t = [["finished", "finished", "finished"], ["failed", "failed", "failed"], ["running", "was still running", "were still running"], ["waiting", "was waiting to run", "were waiting to run"], ["declined", "was declined", "were declined"]], e = [];
    for (const [r, o, i] of t) {
      const l = new Map;
      for (const a of n) if (a.state === r) {
        const s = p(S(a.toolName), ITe.nameChars);
        l.set(s, (l.get(s) ?? 0) + 1);
      }
      const h = [...l.values()].reduce((a, s) => a + s, 0);
      if (h > 0) {
        const a = [...l].slice(0, ITe.namesPerCount), s = l.size - a.length;
        const b = [...a.map(([u, c]) => `${u} \xD7${c}`), ...s === 1 ? ["1 other tool"] : [], ...s > 1 ? [`${s} other tools`] : []].join(", ");
        e.push(`${h} ${h === 1 ? o : i} (${b})`);
      }
    }
    return e.join(", ");
  }
  // `toLocaleString("en-US")` of the counts and lengths here, all whole and not negative.
  function w(n) { return String(n).replace(/\B(?=(\d{3})+(?!\d))/g, ","); }

  // `is`: each call's state at the stop. A call still at its start ran
  // (`He`) or names a tool the session lacks, and so counts as running.
  function is(calls) {
    return calls.map((c, a) => {
      const m = {toolName: c.toolName, toolInput: c.toolInput}, E = a < ITe.entries;
      switch (c.phase) {
        case "complete": return {...m, state: "finished", ...E && {text: Xo(c)}};
        case "error": return c.declined === true
          ? {...m, state: "declined", ranBefore: c.ranBefore === true, ...c.rerunByHook === true && {rerunByHook: true}}
          : {...m, state: "failed", ...E && {text: c.error ?? ""}};
        case "start": return {...m, state: c.started === true ? "running" : "waiting"};
        case "executing": return {...m, state: "running"};
      }
    });
  }

  // `Xo`: a finished call's result as the script saw it, as text.
  function Xo(c) { return Xt(bn(beo(c, rGs(c, c.result))), 10); }
  const Hu = new Map([["Edit", ["originalFile", "structuredPatch", "gitDiff", "oldString", "newString"]], ["Write", ["originalFile", "structuredPatch", "gitDiff", "content"]], ["NotebookEdit", ["original_file", "updated_file", "old_source"]], ["Bash", ["bashEditDiff"]]]);
  const isObject = (n) => typeof n === "object" && n !== null && !Array.isArray(n);
  function rGs(e, n) {
    const o = Hu.get(e.toolName);
    if (o === undefined || !isObject(n)) return n;
    const {replace_all: s, old_string: a} = e.toolInput ?? {};
    const kept = {};
    for (const key of Object.keys(n)) if (!o.includes(key)) kept[key] = n[key];
    return {...kept, ...s === true && typeof a === "string" && typeof n.originalFile === "string" && {replacements: xCe(n.originalFile, a)}};
  }
  function xCe(t, n) {
    if (n.length === 0) return 0;
    let e = 0, r = t.indexOf(n);
    while (r !== -1) e++, r = t.indexOf(n, r + n.length);
    return e;
  }
  function lo(e, n) { return `[${e.length} base64 chars \u2014 ${n} bytes moved to the REPL result, subject to its per-result ${n} cap]`; }
  const Fu = new Set(["image/jpeg", "image/png", "image/gif", "image/webp"]);
  function keo(e) {
    if (typeof e !== "object" || e === null || !("type" in e) || e.type !== "image" || !("source" in e) || typeof e.source !== "object" || e.source === null) return false;
    const {source: n} = e;
    return "type" in n && n.type === "base64" && "media_type" in n && typeof n.media_type === "string" && Fu.has(n.media_type) && "data" in n && typeof n.data === "string" && n.data.length > 0;
  }
  function oGs(e) { return typeof e === "object" && e !== null && "base64" in e && typeof e.base64 === "string" && e.base64.length > 0 && "mediaType" in e && typeof e.mediaType === "string"; }
  function beo(e, n) {
    if (e.mcpContent === true) return Array.isArray(n) && n.some(keo) ? n.map((o) => keo(o) ? {...o, source: {...o.source, data: lo(o.source.data, "image")}} : o) : n;
    if (e.toolName !== "Read" || n === null || typeof n !== "object" || !("type" in n)) return n;
    if ((n.type === "image" || n.type === "pdf") && "file" in n && typeof n.file === "object" && n.file !== null && "base64" in n.file && typeof n.file.base64 === "string" && n.file.base64.length > 0) {
      if (n.type === "image" && !("type" in n.file && typeof n.file.type === "string")) return n;
      return {...n, file: {...n.file, base64: lo(n.file.base64, n.type === "pdf" ? "document" : "image")}};
    }
    if (n.type === "parts" && "pages" in n && Array.isArray(n.pages) && n.pages.some(oGs)) return {...n, pages: n.pages.map((o) => oGs(o) ? {...o, base64: lo(o.base64, "image")} : o)};
    return n;
  }
  function bn(o) {
    if (o === null || typeof o !== "object" || Array.isArray(o)) return o;
    const e = Object.entries(o), r = e.filter(([, s]) => s !== undefined && typeof s !== "symbol");
    return r.length === e.length ? o : Object.fromEntries(r);
  }
  const Vo = 1000;
  // `$ki`: the longest string `Xt` shows whole.
  const $ki = 30000;
  const Br = new Set(["stdout", "stderr", "error", "result"]);
  function Xt(o, e) {
    if (typeof o === "string" && o.trim() !== "") return o;
    const s = nGs(o);
    if (s !== undefined && s.trim() !== "") return s;
    const c = jr(o);
    if (c !== undefined) return c;
    try {
      let a = o;
      try { a = On(o, e, new Map); } catch {}
      return inspect(a, {colors: false, depth: e, customInspect: false, maxStringLength: $ki, maxArrayLength: Vo});
    } catch {
      return "[non-serializable value]";
    }
  }
  function jr(o) {
    try { return zo(o)?.map(([e, r]) => `${e}:\n${r}`).join("\n\n"); } catch { return undefined; }
  }
  function zo(o) {
    try {
      if (o === null || typeof o !== "object" || Array.isArray(o)) return undefined;
      const e = Object.getPrototypeOf(o);
      if (e === null || Object.getPrototypeOf(e) !== null) return undefined;
      const r = [];
      for (const [s, c] of Object.entries(o)) {
        const a = typeof c === "string" ? c : nGs(c);
        if (a === undefined || Br.has(s)) return undefined;
        r.push([s, a]);
      }
      return r.length === 0 ? undefined : r;
    } catch {
      return undefined;
    }
  }
  // `nGs`: a shell helper's result reads as its combined output.
  function nGs(e) {
    if (e === null || typeof e !== "object") return undefined;
    try {
      const n = (a) => { const u = Object.getOwnPropertyDescriptor(e, a); return u !== undefined && "value" in u ? u.value : undefined; };
      const o = n("output"), s = n("exitCode");
      return typeof o === "string" && typeof n("stdout") === "string" && (typeof s === "number" || s === null) ? o : undefined;
    } catch {
      return undefined;
    }
  }
  function On(o, e, r) {
    if (typeof o === "string") return o;
    if (o === null || typeof o !== "object") return o;
    const c = nGs(o);
    if (c !== undefined) return c;
    const a = r.get(o);
    if (a !== undefined && a.depth >= e) return a.copy;
    const m = Object.getPrototypeOf(o), E = Array.isArray(o), y = E && m !== null ? Object.getPrototypeOf(m) : m;
    if (y === null || Object.getPrototypeOf(y) !== null || Object.getOwnPropertySymbols(o).length > 0) return o;
    if (e < 0) {
      const R = E ? o.length > 0 ? [undefined] : [] : Object.keys(o).length > 0 ? {_: undefined} : {};
      return r.set(o, {copy: R, depth: e}), R;
    }
    if (E) {
      const R = Number.isSafeInteger(o.length) ? o.length : 0, U = [];
      for (let L = 0; L < Math.min(R, Vo); L++) {
        const A = Object.getOwnPropertyDescriptor(o, L);
        if (A === undefined) continue;
        if (!("value" in A)) return o;
        U.push([L, A]);
      }
      const F = [];
      r.set(o, {copy: F, depth: e});
      for (const [L, A] of U) F[L] = On(A.value, e - 1, r);
      return F.length = R, F;
    }
    const S = [];
    for (const R of Object.keys(o)) {
      const U = Object.getOwnPropertyDescriptor(o, R);
      if (U === undefined || !("value" in U)) return o;
      S.push([R, U]);
    }
    const I = {};
    r.set(o, {copy: I, depth: e});
    for (const [R, U] of S) Object.defineProperty(I, R, {value: On(U.value, e - 1, r), enumerable: true, writable: true, configurable: true});
    return I;
  }

  // A key the host reports as `{"$undefined":1}` holds `undefined`, as the script saw it.
  const revive = (v) => {
    if (v === null || typeof v !== "object") return v;
    if (Array.isArray(v)) { for (let i = 0; i < v.length; i++) v[i] = revive(v[i]); return v; }
    for (const key of Object.keys(v)) {
      const item = v[key];
      if (item !== null && typeof item === "object" && !Array.isArray(item) && Object.keys(item).length === 1 && item.$undefined === 1) v[key] = undefined;
      else v[key] = revive(item);
    }
    return v;
  };

  // `fda(by, is(calls), rce(kn(ue)))`: no background MCP calls in this host, and
  // `rce`'s suffix rides the off-by-default `tengu_amber_prism` gate (341503526).
  globalThis.__stopReport = (json) => {
    const {by, calls} = JSON.parse(json);
    for (const call of calls) if ("result" in call) call.result = revive(call.result);
    return A(by, is(calls), "");
  };
})();
