// The realm a plugin's test file runs in under `claude plugin test --file`
// (2.1.337 chunk ht42f5zz @351194324): the bare environment's console and
// timers (`ip`: `cr`, `xr`) and the host the kit is installed with (`mr`),
// whose seats load the test's hooks into an engine of their own (`Vs`).
// Evaluated once per file; answers `{ host, thrown, clearAll }`.
//
// Natives and globals the run installs first: __now(), __stderr(text),
// __timerSet(fn, ms, repeats), __timerClear(id), __engineOpen(natives) ->
// { engine, h, Fragment }, __moduleOpen(spec, h, Fragment) -> Promise of a
// namespace, __pluginModule(root) -> { name, id, entry, files } | { error },
// __events (`Sn`), __calls (`Te`), __root, __tmp.
(() => {
  // `Error.prototype.stack` as the reference's runtime spells it: the error's
  // head as it was made, then its frames.
  const frames = Object.getOwnPropertyDescriptor(Error.prototype, "stack");
  Object.defineProperty(Error.prototype, "stack", {
    configurable: true,
    get() {
      const below = frames?.get?.call(this);
      const made = Object.getPrototypeOf(this);
      const name = made === null || made.name === undefined ? "Error" : String(made.name);
      const message = this.message === undefined ? "" : String(this.message);
      const head = message === "" ? name : `${name}: ${message}`;
      return typeof below === "string" && below !== "" ? `${head}\n${below.replace(/\n+$/, "")}` : head;
    },
    set(value) {
      Object.defineProperty(this, "stack", { value, writable: true, configurable: true, enumerable: false });
    },
  });

  // `cr`: each console line goes to stderr.
  const shown = (value) => {
    if (typeof value === "string") return value;
    try {
      const text = JSON.stringify(value);
      return text === undefined ? String(value) : text;
    } catch {
      return String(value);
    }
  };
  const line = (...parts) => __stderr(`${parts.map(shown).join(" ")}\n`);
  globalThis.console = Object.freeze({ log: line, info: line, warn: line, error: line, debug: line });

  // `xr`: timers whose callbacks' throws and rejections are kept (`thrown`).
  const TIMER_MAX_MS = 2147483647;
  const live = new Map();
  const thrown = [];
  let next = 0;
  const textOf = (error) => {
    try {
      return error !== null && typeof error === "object" && typeof error.message === "string" ? error.message : String(error);
    } catch {
      return "a value that does not print";
    }
  };
  const fire = (fn, args) => {
    try {
      Promise.resolve(fn(...args)).catch((error) => thrown.push(textOf(error)));
    } catch (error) {
      thrown.push(textOf(error));
    }
  };
  const timer = (repeats) => (fn, ms, ...args) => {
    if (typeof fn !== "function") throw new TypeError("a timer takes a function");
    const delay = Math.min(Number.isFinite(ms) && Number(ms) > 0 ? Number(ms) : 0, TIMER_MAX_MS);
    next += 1;
    const id = next;
    live.set(id, __timerSet(() => {
      if (!repeats) live.delete(id);
      fire(fn, args);
    }, delay, repeats));
    return id;
  };
  const clear = (id) => {
    const held = typeof id === "number" ? live.get(id) : undefined;
    if (held === undefined) return;
    live.delete(id);
    __timerClear(held);
  };
  globalThis.setTimeout = timer(false);
  globalThis.setInterval = timer(true);
  globalThis.clearTimeout = clear;
  globalThis.clearInterval = clear;

  // `$o`: one zod issue as the seat's refusals word it.
  const issueText = (issue) => {
    const at = issue.path.join(".");
    const lead = at === "" ? "" : `${at}: `;
    if (issue.code === "invalid_union") return lead + issue.errors.map((list) => list.map(issueText).join(", ")).join("; or ");
    if (issue.code === "invalid_value") return `${lead}expected one of ${issue.values.join(", ")}`;
    return `${lead}expected ${issue.expected}`;
  };
  const TIERS = ["prepend", "user", "append", "builtin"];
  const kind = (value) => (Array.isArray(value) ? "array" : value === null ? "null" : typeof value);
  const isRecord = (value) => kind(value) === "object";
  // `gi`: `{ tier, plugins: [{ name, tier, source }], options? }`.
  function specIssues(spec) {
    if (!isRecord(spec)) return [{ code: "invalid_type", expected: "object", path: [] }];
    const issues = [];
    const tier = (value, path) => {
      if (!TIERS.includes(value)) issues.push({ code: "invalid_value", values: TIERS, path });
    };
    tier(spec.tier, ["tier"]);
    if (!Array.isArray(spec.plugins)) issues.push({ code: "invalid_type", expected: "array", path: ["plugins"] });
    else
      spec.plugins.forEach((plugin, at) => {
        if (!isRecord(plugin)) return issues.push({ code: "invalid_type", expected: "object", path: ["plugins", at] });
        if (typeof plugin.name !== "string") issues.push({ code: "invalid_type", expected: "string", path: ["plugins", at, "name"] });
        tier(plugin.tier, ["plugins", at, "tier"]);
        if (typeof plugin.source !== "string") issues.push({ code: "invalid_type", expected: "string", path: ["plugins", at, "source"] });
      });
    if (spec.options !== undefined) {
      if (!isRecord(spec.options)) issues.push({ code: "invalid_type", expected: "record", path: ["options"] });
      else
        for (const [key, value] of Object.entries(spec.options)) {
          const fits = ["string", "number", "boolean"].includes(typeof value) || (Array.isArray(value) && value.every((item) => typeof item === "string"));
          if (!fits)
            issues.push({
              code: "invalid_union",
              path: ["options", key],
              errors: ["string", "number", "boolean", "array"].map((expected) => [{ code: "invalid_type", expected, path: [] }]),
            });
        }
    }
    return issues;
  }
  // `po(gi(), text, "test()")`.
  function specOf(text) {
    let spec = null;
    try {
      spec = typeof text === "string" ? JSON.parse(text) : null;
    } catch {
      spec = null;
    }
    const issues = specIssues(spec);
    if (issues.length > 0) throw new Error(`test(): ${issues.map(issueText).join("; ")}`);
    return spec;
  }
  // `Po`: a helper plugin's `register`, written as a function, as the module
  // its plugin loads.
  function moduleOf(name, source) {
    const named = /^(async\s+)?register\s*\(/.exec(source);
    if (named) return `export ${named[1] ?? ""}function ${source.slice(named[1]?.length ?? 0)}\n`;
    const plain = /^(async\s+)?function\s*[\w$]*\s*\(/.exec(source);
    if (plain) return `export ${plain[1] ?? ""}function register(${source.slice(plain[0].length)}\n`;
    const arrow = /^(async\s*)?(?:\(([^)]*)\)|([\w$]+))\s*=>\s*\{/.exec(source);
    if (arrow) return `export ${arrow[1] !== undefined ? "async " : ""}function register(${arrow[2] ?? arrow[3] ?? ""}) {${source.slice(arrow[0].length)}\n`;
    throw new Error(`test(name, { plugins }): ${name}'s register is written \`register(on) { ... }\``);
  }
  // `ro`: the name the test's own hooks load under.
  const SEAT = "test";
  // `fi`.
  function checkPlugins(plugins) {
    const names = new Set([SEAT]);
    for (const { name, source } of plugins) {
      if (!/^[a-z0-9][a-z0-9-]*$/.test(name)) throw new Error(`test(name, { plugins }): "${name}" is no plugin name (lowercase letters, digits and dashes)`);
      if (names.has(name))
        throw new Error(
          name === SEAT
            ? `test(name, { plugins }): "${name}" is the name the hooks of the test load under; name the plugin otherwise`
            : `test(name, { plugins }): "${name}" is named twice`,
        );
      moduleOf(name, source);
      names.add(name);
    }
  }

  // ---- The seat's engine (`Vs`, `Wt`, `bo`) --------------------------------
  const TIER_ORDER = ["prepend", "user", "append", "builtin"];
  const CLASSIC = new Set((__events.find(([noun]) => noun === "classic")?.[1] ?? []).map(([name]) => name));
  const METHODS = new Map(__events.filter(([noun]) => noun !== "classic").map(([noun, methods]) => [noun, new Set(methods.map(([name]) => name))]));
  const CALLS = new Set(__calls);
  let environments = 0;
  const uuid = () =>
    "xxxxxxxx-xxxx-4xxx-yxxx-xxxxxxxxxxxx".replace(/[xy]/g, (slot) => {
      const at = Math.floor(Math.random() * 16);
      return (slot === "x" ? at : (at % 4) + 8).toString(16);
    });
  // `vmClone`: a value the engine's realm made, copied into this one; what
  // a hook of the test reads is frozen as the engine hands it.
  function cloned(value, isFrozen) {
    const seen = new Map();
    const walk = (item) => {
      if (typeof item !== "object" || item === null) return item;
      if (Object.prototype.toString.call(item) === "[object RegExp]") return new RegExp(item.source, item.flags);
      if (seen.has(item)) return seen.get(item);
      const out = Array.isArray(item) ? [] : {};
      seen.set(item, out);
      for (const key of Object.keys(item)) if (key !== "__proto__") out[key] = walk(item[key]);
      return isFrozen ? Object.freeze(out) : out;
    };
    return walk(value);
  }
  const isGenerator = (fn) => {
    const name = fn?.constructor?.name;
    return name === "AsyncGeneratorFunction" || name === "GeneratorFunction";
  };
  // The seat's signal (`Vs`'s `AbortController`, handed to `bo`): it aborts
  // when the test ends, and each hook of the test reads it as `next.signal`.
  function seatSignal() {
    let aborted = false;
    let reason;
    const listeners = [];
    const signal = Object.freeze({
      get aborted() {
        return aborted;
      },
      get reason() {
        return reason;
      },
      addEventListener: (type, listener) => {
        if (type === "abort" && typeof listener === "function") listeners.push(listener);
      },
      removeEventListener: (type, listener) => {
        const at = listeners.indexOf(listener);
        if (at !== -1) listeners.splice(at, 1);
      },
      throwIfAborted: () => {
        if (aborted) throw reason;
      },
    });
    const abort = (why) => {
      if (aborted) return;
      aborted = true;
      reason = why;
      for (const listener of listeners.splice(0)) {
        try {
          listener(Object.freeze({ type: "abort" }));
        } catch {
          // A listener's throw is its own.
        }
      }
    };
    return { signal, abort };
  }
  // `next` as the test's hook holds it: the engine's, its signal also cut
  // when the seat's is (`wf`'s `$d(g, j)`: the dispatch's signal reaches it).
  function signalled(next, seat) {
    if (typeof next !== "function") return next;
    const own = next.signal;
    let signal = seat;
    if (own !== undefined && own !== null) {
      const both = seatSignal();
      for (const from of [own, seat]) {
        if (from.aborted) both.abort(from.reason);
        else from.addEventListener("abort", () => both.abort(from.reason));
      }
      signal = both.signal;
    }
    const held = (arg) => next(arg);
    const descriptors = Object.getOwnPropertyDescriptors(next);
    for (const key of ["length", "name", "prototype", "signal"]) delete descriptors[key];
    Object.defineProperties(held, descriptors);
    Object.defineProperty(held, "signal", { value: signal, enumerable: true });
    return Object.freeze(held);
  }
  // The seat plugin's hooks run in this realm (`He` loads the seat module in
  // the bare environment): each reads `e` as a value of its own realm.
  const inTest = (seat, hook) =>
    typeof hook !== "function" || isGenerator(hook) ? hook : async ($, e, next) => hook($, cloned(e, true), signalled(next, seat.cut.signal));
  const seatOn = (seat, on) => (pattern, ...rest) => {
    const made = on(pattern, ...(rest.length === 0 ? rest : rest.with(-1, inTest(seat, rest.at(-1)))));
    return Object.freeze({ catch: (handler) => made.catch(inTest(seat, handler)) });
  };
  const textOf = (error) => (error !== null && typeof error === "object" && typeof error.message === "string" ? error.message : String(error));

  // `Vt`: the session's own `state.get` and `state.set`, kept per seat.
  function stateOp(seat, plugin, op, args) {
    const owner = typeof args?.plugin === "string" ? args.plugin : "";
    const slot = JSON.stringify([owner, String(args?.key ?? ""), typeof args?.id === "string" ? args.id : null]);
    const held = seat.values.get(slot);
    if (op === "state.get") return held === undefined || owner === "engine" ? { version: 0 } : { value: held.value, version: held.version };
    if (owner !== plugin) throw new Error(`${plugin}: $.state.set: ${owner}'s value is ${owner}'s to write`);
    const current = held?.version ?? 0;
    if (Number.isInteger(args?.ifVersion) && args.ifVersion !== current) return { isSet: false, version: current };
    seat.values.set(slot, { value: args?.value, version: current + 1 });
    return { isSet: true, version: current + 1 };
  }
  // `Wt` beneath the hooks: what no hook answered. The engine's own floor
  // stores a `session.append` row as raised (`nt`); `state.*` is the
  // session's; anything else has no implementation in a test (`Zhl`).
  const QUIET_OPS = ["hook.passedBy", "ui.person", "ui.asked", "session.waitUntil.release", "registration.dispose"];
  function bottom(seat, plugin, op, args) {
    if (op === "state.get" || op === "state.set") return stateOp(seat, plugin, op, args);
    if (op === "session.append") return { message: args?.message, uuid: typeof args?.uuid === "string" ? args.uuid : uuid() };
    if (op === "row.uuid") return uuid();
    if (op === "session.cwd") return __root;
    if (QUIET_OPS.includes(op) || op.endsWith(".close")) return undefined;
    throw new Error(`no implementation for ${op.replace(/\.start$/, "")}`);
  }
  const outcome = (seat, plugin, op, args) => {
    try {
      const value = bottom(seat, plugin, String(op), args);
      return value === undefined ? {} : { value };
    } catch (error) {
      return { error: textOf(error) };
    }
  };
  // The core of an event the test raised on the engine's `$`.
  function core(seat, event, value) {
    if (event === "session.append") return { message: value?.message, uuid: value?.uuid };
    if (event === "ui.render") return { type: "engine", ref: "engine" };
    if (CALLS.has(event)) {
      const made = bottom(seat, "engine", event, value);
      return event === "store.get" && value?.isVersioned === true ? { value: made?.value, version: made?.version } : { value: made };
    }
    throw new Error(`no implementation for ${event}`);
  }
  // `Rt`: the engine's log lines and hook failures, told when the test
  // ends; a stub of the test's own answered in the wrong shape, or a plugin's
  // drawing a surface refused, fails it (`ft`).
  function natives(seat) {
    return {
      __log: (level, text) => {
        if (level !== "debug" && !/^hooks? (chain )?failed: /.test(String(text))) seat.told.push(String(text));
      },
      __hookFailed: (report) => {
        if (seat.ended) return;
        const { plugin, event, reason, effect, skip } = report;
        const isSkipped = typeof effect === "string" && effect.startsWith("skipped");
        seat.told.push(`${plugin}'s ${event} ${isSkipped ? "hook was skipped" : "hook"}: ${reason}`);
        const isOwn = plugin === SEAT && skip?.kind === "shape";
        const isDrawn = plugin !== SEAT && event === "ui.render" && isSkipped && !/a tree \w+ refuses: /.test(reason);
        if (isOwn || isDrawn) seat.failed ??= { text: reason.startsWith(`${SEAT}: `) ? reason.slice(SEAT.length + 2) : reason, event, ...(isDrawn && { plugin }) };
      },
      __hookNoted: () => {},
      __marksRead: () => {},
      __now: () => __now(),
      __sleep: (ms) =>
        new Promise((resolve) => {
          if (seat.ended) return;
          const held = __timerSet(() => {
            seat.sleeps.delete(held);
            resolve();
          }, ms, false);
          seat.sleeps.add(held);
        }),
      __core: (id, value) => Promise.resolve().then(() => core(seat, seat.raised.get(id), value)),
      __op: (plugin, op, args) => outcome(seat, plugin, op, args),
      __opAsync: (plugin, op, args) => Promise.resolve(outcome(seat, plugin, op, args)),
    };
  }
  // `w`: the plugin under test at the test's tier, the test's helper
  // plugins, and the seat plugin in the builtin tier whose register is the
  // test's own `on()`; seated in tier order, then `$` built (`Ht`, `Pt`).
  async function loadEngine(seat, register) {
    const { spec } = seat;
    const plugin = __pluginModule(__root);
    if (plugin.error !== undefined) throw new Error(plugin.error);
    const names = [plugin.name, ...spec.plugins.map(({ name }) => name), SEAT];
    const twice = names.find((name, at) => names.indexOf(name) !== at);
    if (twice !== undefined) throw new Error(`test(name, { plugins }): ${twice} is loaded twice`);
    const opened = __engineOpen(natives(seat));
    seat.engine = opened.engine;
    const open = (spec) => __moduleOpen(spec, opened.h, opened.Fragment);
    const helper = (name) => `${__tmp}/${name}`;
    const members = [
      { name: plugin.name, tier: spec.tier, root: __root, entry: plugin.entry, pluginId: plugin.id, options: spec.options ?? {}, exports: () => open({ name: plugin.name, files: plugin.files }) },
      ...spec.plugins.map(({ name, tier, source }) => ({
        name, tier, root: helper(name), entry: "./register.js", pluginId: `${name}@claude-plugin-test`, options: {},
        exports: () => open({ name, path: `${helper(name)}/hooks/register.js`, source: moduleOf(name, source) }),
      })),
      { name: SEAT, tier: "builtin", root: helper(SEAT), entry: "./register.js", pluginId: `${SEAT}@builtin`, options: {}, exports: async () => ({ register: (on) => register(seatOn(seat, on)) }) },
    ].sort((one, other) => TIER_ORDER.indexOf(one.tier) - TIER_ORDER.indexOf(other.tier));
    for (const { exports, ...member } of members) {
      try {
        environments += 1;
        await seat.engine.load({ ...member, environmentId: environments, isOfficial: false }, await exports());
      } catch (error) {
        const text = textOf(error);
        throw new Error(`${member.name}: hooks module did not load: ${text.startsWith(`${member.name}: `) ? text.slice(member.name.length + 2) : text}`);
      }
      seat.loaded.push(member.name);
    }
    const built = await seat.engine.build([...seat.loaded]);
    const failed = Array.isArray(built?.failed) ? built.failed : [];
    if (failed.length > 0) throw new Error(failed.map(({ plugin: name, reason }) => `${name}: ${reason}`).join("\n"));
  }
  const raise = (seat, event, e) => {
    seat.next += 1;
    const id = seat.next;
    seat.raised.set(id, event);
    return Promise.resolve(seat.engine.dispatch(id, event, e, undefined, undefined)).finally(() => seat.raised.delete(id));
  };
  // `bo`: a call on the engine's own `$`, as the test makes it.
  async function callOn(seat, event, e) {
    const [noun = "", method = ""] = event.split(".");
    if (noun === "classic") {
      const name = event.slice("classic.".length);
      if (name === "PreToolUse") throw new Error("$.classic.PreToolUse is no call on the engine's $: the engine raises it inside tool.call, so a test calls $.tool.call");
      if (!CLASSIC.has(name)) throw new Error(`$.${event} is no call on the engine's $`);
      // `Ho`
      return raise(seat, event, { session_id: uuid(), transcript_path: "", cwd: __root, ...(isRecord(e) ? e : {}), hook_event_name: name });
    }
    if (!METHODS.get(noun)?.has(method)) throw new Error(`$.${event} is no call on the engine's $`);
    if (e === undefined) throw new Error(`$.${event} in a test takes the whole input of its event, which a mod's call may leave out`);
    const made = await raise(seat, event, e);
    if (CALLS.has(event)) {
      if (isRecord(made) && made.deny !== undefined) throw new Error(`$.${event}: ${made.deny}`);
      return event === "store.get" && isRecord(e) && e.isVersioned === true ? { value: made?.value, version: made?.version } : made?.value;
    }
    if (event === "turn.complete" && isRecord(made)) {
      const { by: _by, ...rest } = made;
      return rest;
    }
    return made;
  }
  // What a seat's engine does not run in this build: a mounted drawing
  // (`wt`, the Client UI registry a mount draws through), and a streamed call.
  const NO_MOUNT = "claude plugin test: this build mounts no drawing for a test's engine, so the test cannot call $.ui.mount";
  const noStream = (event) => `claude plugin test: this build streams no $.${event} through a test's engine`;

  const seats = new Map();
  let opened = 0;
  const seatOf = (id) => {
    const seat = typeof id === "number" ? seats.get(id) : undefined;
    if (!seat) throw new Error("this test has ended");
    return seat;
  };
  // `pr`: what the seat hands `load`.
  const heldBy = (seat) => {
    const { register, holding } = seat !== null && typeof seat === "object" ? seat : {};
    if (typeof holding !== "function") throw new Error("load: { register, holding } from the seat");
    return { register, holding };
  };
  const patternsOf = (text) => {
    let patterns = null;
    try {
      patterns = typeof text === "string" ? JSON.parse(text) : null;
    } catch {
      patterns = null;
    }
    if (!Array.isArray(patterns)) throw new Error("on(): expected array");
    const odd = patterns.findIndex((pattern) => typeof pattern !== "string");
    if (odd !== -1) throw new Error(`on(): ${odd}: expected string`);
    return patterns;
  };
  const loaded = async (seat) => {
    if (seat.loading === undefined) throw new Error("the engine is used before its load");
    await seat.loading;
  };
  const unmounted = async (id) => {
    await loaded(seatOf(id));
    throw new Error(NO_MOUNT);
  };
  // `go`: the one drawn element a press, an input or a pick names, among
  // the trees the test's `$.ui.render` drew (`cM.hostedButtonsOf`).
  function heldOf(seat, { act, tag, plugin, key, requestId, surface: on }) {
    const found = [...seat.drawn.values()].flat()
      .filter((held) => held.plugin === plugin && held.key === key && held.tag === tag && (on === undefined || held.surface === on) && (requestId === undefined || held.requestId === requestId));
    const [first, ...rest] = found;
    if (first === undefined)
      throw new Error(`$.ui.${act}: no ${tag} of ${plugin} keyed ${JSON.stringify(key)} is drawn${on === undefined ? "" : ` on the ${on} surface`}; render or mount the tree that holds it first`);
    if (rest.length > 0)
      throw new Error(`$.ui.${act}: ${plugin} holds ${found.length} ${tag}s keyed ${JSON.stringify(key)}, in ${found.map((held) => `${held.requestId} on ${held.surface}`).join(", ")}; name the requestId or the surface`);
    return first;
  }
  const targetOf = (text) => {
    const target = typeof text === "string" ? JSON.parse(text) : text;
    if (!isRecord(target)) throw new Error("a target is an object");
    return target;
  };
  // `bt`/`LJo`, `pt`/`qM`, `It`/`XM`: the element's own event, raised with
  // what `GM`, `UM` and `YM` hand its hooks; the engine settles before the
  // test reads the answer (`Q`).
  async function act(id, text, which) {
    const seat = seatOf(id);
    await loaded(seat);
    const target = targetOf(text);
    const { plugin, key } = target;
    const tag = which === "press" ? (target.link === undefined ? "Button" : "Markdown") : which === "input" ? "Input" : "Select";
    const held = heldOf(seat, { act: which, tag, plugin, key, requestId: target.requestId, surface: target.surface });
    const at = { plugin, element: key, component: held.component, requestId: held.requestId, surface: held.surface };
    const made =
      which === "press" ? raise(seat, "ui.press", { ...at, ...(target.link !== undefined && { link: { href: target.link.href } }) })
        : which === "input" ? raise(seat, "ui.input", { ...at, kind: target.kind ?? "submit", value: target.text })
          : raise(seat, "ui.select", { ...at, value: target.value });
    const answer = await made;
    await settle();
    return cloned(answer, false);
  }
  // What a drawn tree holds that a person presses, fills or picks.
  function pressablesOf(tree, e) {
    const out = [];
    const visit = (node) => {
      if (!isRecord(node)) return;
      const key = isRecord(node.props) ? node.props.key : undefined;
      if (isRecord(node.press) && typeof node.press.plugin === "string" && typeof key === "string")
        out.push({ tag: node.type, plugin: node.press.plugin, key, component: e.component, requestId: e.requestId, surface: e.surface });
      if (Array.isArray(node.children)) node.children.forEach(visit);
    };
    visit(tree);
    return out;
  }
  // `ao`: the seat ends; its modules unload, its sleeps stop.
  async function close(id) {
    const seat = seatOf(id);
    seats.delete(id);
    if (seat.loading !== undefined) await seat.loading.catch(() => undefined);
    seat.ended = true;
    seat.cut.abort(Object.assign(new Error("This operation was aborted"), { name: "AbortError" }));
    for (const name of seat.loaded) {
      try {
        seat.engine.unload(name);
      } catch {
        // The engine dropped it already.
      }
    }
    for (const held of seat.sleeps) __timerClear(held);
    seat.sleeps.clear();
    const told = seat.told.length === 0 ? "" : `the engine reported:\n${seat.told.map((line) => `  ${line}`).join("\n")}`;
    return { told, advice: [], ...(seat.failed !== undefined && { failed: seat.failed }) };
  }
  // `L`: the engine's work settles, a turn of the loop at a time.
  async function settle() {
    for (let turn = 0; turn < 2; turn += 1) await new Promise((resolve) => __timerSet(resolve, 0, false));
  }
  // `mr`'s host.
  const host = Object.freeze({
    open: (text) => {
      const spec = specOf(text);
      checkPlugins(spec.plugins);
      opened += 1;
      seats.set(opened, { spec, loaded: [], told: [], values: new Map(), raised: new Map(), sleeps: new Set(), drawn: new Map(), cut: seatSignal(), next: 0, ended: false, failed: undefined, engine: undefined, loading: undefined });
      return opened;
    },
    load: (id, patterns, given) => {
      const seat = seatOf(id);
      const { register } = heldBy(given);
      patternsOf(patterns);
      seat.loading ??= loadEngine(seat, register);
      return seat.loading;
    },
    call: async (id, event, e) => {
      const seat = seatOf(id);
      await loaded(seat);
      const made = await callOn(seat, String(event), e);
      if (String(event) === "ui.render" && isRecord(e)) seat.drawn.set(`${e.component}\u0000${e.requestId}`, pressablesOf(made, e));
      return cloned(made, false);
    },
    stream: (id, event) => {
      seatOf(id);
      return (async function* streamed() {
        throw new Error(noStream(String(event)));
      })();
    },
    press: (id, text) => act(id, text, "press"),
    input: (id, text) => act(id, text, "input"),
    select: (id, text) => act(id, text, "select"),
    mount: unmounted,
    mounted: unmounted,
    close,
    settle,
    now: () => __now(),
  });
  return Object.freeze({
    host,
    thrown: () => [...thrown],
    clearAll: () => {
      for (const held of live.values()) __timerClear(held);
      live.clear();
    },
  });
})();
